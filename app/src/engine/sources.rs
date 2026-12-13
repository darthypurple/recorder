//! Source lifecycle: reconcile live source instances with the collection.
//! Creation happens on worker threads so slow devices or portal dialogs
//! never block the UI or the render loop.

use std::collections::HashMap;
use std::mem::discriminant;
use std::sync::Arc;

use recorder_core::{
    AudioFormat, AudioSource, MixerChannel, SceneCollection, SourceConfig, SourceId, SourceKind,
    VideoSource,
};

use super::{Shared, VideoSlot};

#[derive(Default)]
pub struct SourceManager {
    /// Config each live (or pending) source was created from.
    applied: HashMap<SourceId, SourceConfig>,
    next_gen: u64,
    audio_format: Option<AudioFormat>,
    monitor_device: Option<Option<String>>,
}

impl SourceManager {
    /// Bring live sources in line with the shared collection.
    pub fn sync(&mut self, shared: &Arc<Shared>) {
        let collection = shared.collection.read().clone();
        let wanted: HashMap<SourceId, &SourceConfig> =
            collection.sources.iter().map(|s| (s.id, s)).collect();

        // Removed sources.
        let removed: Vec<SourceId> = self
            .applied
            .keys()
            .filter(|id| !wanted.contains_key(id))
            .copied()
            .collect();
        for id in removed {
            self.applied.remove(&id);
            self.destroy(shared, id);
        }

        // New or changed sources.
        for (id, cfg) in &wanted {
            match self.applied.get(id) {
                Some(old) if old.kind == cfg.kind => {
                    // Only the name (or nothing) changed.
                    if old.name != cfg.name {
                        self.applied.insert(*id, (*cfg).clone());
                    }
                }
                Some(old) => {
                    let same_type = discriminant(&old.kind) == discriminant(&cfg.kind);
                    let updated_in_place = same_type
                        && !cfg.kind.has_audio()
                        && shared
                            .video_sources
                            .lock()
                            .get_mut(id)
                            .is_some_and(|slot| slot.source.update(&cfg.kind).is_ok());
                    self.applied.insert(*id, (*cfg).clone());
                    if !updated_in_place {
                        self.create(shared, (*cfg).clone());
                    }
                }
                None => {
                    self.applied.insert(*id, (*cfg).clone());
                    self.create(shared, (*cfg).clone());
                    if cfg.kind.has_audio() {
                        super::outputs::note_new_audio_source(shared, *id);
                    }
                }
            }
        }

        self.sync_mixer(shared, &collection);
    }

    fn sync_mixer(&mut self, shared: &Shared, collection: &SceneCollection) {
        let mut mixer = shared.mixer.lock();
        for ch in &collection.mixer {
            mixer.set_channel(&effective_channel(collection, ch));
        }
    }

    /// Handle settings changes that affect sources (audio format, monitor device).
    pub fn settings_changed(&mut self, shared: &Arc<Shared>) {
        let settings = shared.settings.read().clone();
        if self.audio_format != Some(settings.audio) {
            let first = self.audio_format.is_none();
            self.audio_format = Some(settings.audio);
            if !first {
                log::info!(
                    "audio format changed to {:?}; rebuilding mixer",
                    settings.audio
                );
                let old = std::mem::replace(
                    &mut *shared.mixer.lock(),
                    recorder_audio::Mixer::new(settings.audio),
                );
                drop_in_background(old);
                shared
                    .mixer_epoch
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.monitor_device = None;
                // Recreate every source with audio in the new format.
                let audio: Vec<SourceConfig> = self
                    .applied
                    .values()
                    .filter(|c| c.kind.has_audio())
                    .cloned()
                    .collect();
                for cfg in audio {
                    self.create(shared, cfg);
                }
                let collection = shared.collection.read().clone();
                self.sync_mixer(shared, &collection);
            }
        }
        if self.monitor_device.as_ref() != Some(&settings.monitor_device) {
            self.monitor_device = Some(settings.monitor_device.clone());
            if let Err(e) = shared
                .mixer
                .lock()
                .set_monitor_device(settings.monitor_device.clone())
            {
                shared.event(
                    super::EventLevel::Warning,
                    format!("Monitoring device: {e:#}"),
                );
            }
        }
    }

    pub fn recreate(&mut self, shared: &Arc<Shared>, id: SourceId) {
        if let Some(cfg) = self.applied.get(&id).cloned() {
            self.create(shared, cfg);
        }
    }

    fn destroy(&mut self, shared: &Shared, id: SourceId) {
        shared.generations.lock().remove(&id);
        let slot = shared.video_sources.lock().remove(&id);
        shared.mixer.lock().remove_source(id);
        {
            let mut st = shared.status.lock();
            st.source_errors.remove(&id);
            st.source_pending.remove(&id);
            st.levels.remove(&id);
        }
        shared.frames.lock().sizes.remove(&id);
        if let Some(slot) = slot {
            drop_in_background(slot);
        }
    }

    /// Spawn a worker that creates the source's video and audio parts.
    fn create(&mut self, shared: &Arc<Shared>, cfg: SourceConfig) {
        self.next_gen += 1;
        let generation = self.next_gen;
        shared.generations.lock().insert(cfg.id, generation);
        {
            let mut st = shared.status.lock();
            st.source_pending.insert(cfg.id);
            st.source_errors.remove(&cfg.id);
        }
        let fmt = shared.settings.read().audio;
        let shared = shared.clone();
        let name = format!("src-{}", cfg.name.chars().take(10).collect::<String>());
        let spawn = std::thread::Builder::new().name(name).spawn(move || {
            create_worker(&shared, cfg, generation, fmt);
        });
        if let Err(e) = spawn {
            log::error!("failed to spawn source worker: {e}");
        }
    }

    pub fn destroy_all(&mut self, shared: &Shared) {
        let ids: Vec<SourceId> = self.applied.keys().copied().collect();
        for id in ids {
            self.destroy(shared, id);
        }
        self.applied.clear();
    }
}

fn create_video(
    cfg: &SourceConfig,
    shared: &Shared,
) -> anyhow::Result<Option<Box<dyn VideoSource>>> {
    match &cfg.kind {
        SourceKind::NowPlaying { .. } => {
            recorder_music::create_now_playing_source(cfg, shared.music.clone())
        }
        SourceKind::AudioInput { .. }
        | SourceKind::AudioOutput { .. }
        | SourceKind::ApplicationAudio { .. } => Ok(None),
        _ => recorder_capture::create_video_source(cfg),
    }
}

fn create_audio(
    cfg: &SourceConfig,
    fmt: AudioFormat,
) -> anyhow::Result<Option<Box<dyn AudioSource>>> {
    match &cfg.kind {
        SourceKind::MediaFile { path, looping } => {
            recorder_audio::create_media_audio_source(path, *looping, fmt).map(Some)
        }
        SourceKind::AudioInput { .. }
        | SourceKind::AudioOutput { .. }
        | SourceKind::ApplicationAudio { .. } => {
            recorder_audio::create_audio_source(cfg, fmt)
        }
        _ => Ok(None),
    }
}

fn create_worker(shared: &Arc<Shared>, cfg: SourceConfig, generation: u64, fmt: AudioFormat) {
    let id = cfg.id;
    log::info!("creating source '{}' ({})", cfg.name, cfg.kind.type_name());
    let video = if cfg.kind.has_video() {
        Some(create_video(&cfg, shared))
    } else {
        None
    };
    let audio = if cfg.kind.has_audio() {
        Some(create_audio(&cfg, fmt))
    } else {
        None
    };

    let mut errors = Vec::new();
    // Install results only if no newer creation was started meanwhile.
    let gens = shared.generations.lock();
    if gens.get(&id) != Some(&generation) {
        drop(gens);
        log::debug!("discarding stale source instance for '{}'", cfg.name);
        return;
    }
    match video {
        Some(Ok(Some(src))) => {
            let old = shared
                .video_sources
                .lock()
                .insert(id, VideoSlot { source: src });
            if let Some(old) = old {
                drop_in_background(old);
            }
        }
        Some(Ok(None)) => {
            shared.video_sources.lock().remove(&id);
        }
        Some(Err(e)) => {
            shared.video_sources.lock().remove(&id);
            errors.push(format!("{e:#}"));
        }
        None => {}
    }
    match audio {
        Some(Ok(Some(src))) => {
            let mut mixer = shared.mixer.lock();
            mixer.remove_source(id);
            mixer.add_source(id, src);
            let collection = shared.collection.read().clone();
            if let Some(ch) = collection.mixer.iter().find(|m| m.source == id) {
                mixer.set_channel(&effective_channel(&collection, ch));
            }
        }
        Some(Ok(None)) => shared.mixer.lock().remove_source(id),
        Some(Err(e)) => {
            shared.mixer.lock().remove_source(id);
            errors.push(format!("audio: {e:#}"));
        }
        None => {}
    }
    drop(gens);
    let mut st = shared.status.lock();
    st.source_pending.remove(&id);
    if errors.is_empty() {
        st.source_errors.remove(&id);
    } else {
        let msg = errors.join("; ");
        log::warn!("source '{}' failed: {msg}", cfg.name);
        st.source_errors.insert(id, msg);
    }
}

/// Like OBS: a source that belongs to scenes is only heard while it is a
/// visible item of the program scene. Sources in no scene (global desktop
/// audio / mic) are always live.
pub fn effective_channel(collection: &SceneCollection, ch: &MixerChannel) -> MixerChannel {
    let mut ch = ch.clone();
    // The mixer only sees a concrete on/off, so resolve the automatic default here.
    if let Some(src) = collection.source(ch.source) {
        ch.noise_suppression = Some(ch.noise_suppression_for(&src.kind));
    }
    let in_any_scene = collection
        .scenes
        .iter()
        .any(|s| s.items.iter().any(|i| i.source == ch.source));
    if in_any_scene {
        let live = collection
            .program_scene
            .and_then(|id| collection.scene(id))
            .is_some_and(|s| s.items.iter().any(|i| i.source == ch.source && i.visible));
        if !live {
            ch.muted = true;
        }
    }
    ch
}

/// Dropping capture sources may join threads; never do it on a hot path.
fn drop_in_background<T: Send + 'static>(value: T) {
    let _ = std::thread::Builder::new()
        .name("drop".into())
        .spawn(move || drop(value));
}
