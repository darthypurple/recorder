//! Recording / streaming / replay buffer management.

use std::path::PathBuf;

use std::collections::HashSet;

use recorder_core::{
    AudioBuffer, Container, RecordingSettings, SceneCollection, Settings, SourceId, VideoFrame,
};
use recorder_output::{recording_path, Output, OutputConfig, OutputTarget, ReplayBuffer, VideoInput};

use super::{gpu_capture, EventLevel, OutputStatus, Shared};

/// Outputs currently receiving frames. Locked briefly by the video/audio
/// threads to push data.
#[derive(Default)]
pub struct ActiveOutputs {
    pub recording: Option<Output>,
    pub recording_path: Option<PathBuf>,
    pub recording_paused: bool,
    pub streaming: Option<Output>,
    pub replay: Option<ReplayBuffer>,
    /// Source feeding each extra audio track of the recording: entry `i` is
    /// track `i + 1` (track 0 is the full mix). Empty = single mixed track.
    pub recording_tracks: Vec<SourceId>,
    /// Same for the replay buffer.
    pub replay_tracks: Vec<SourceId>,
    /// The "new source gets its own track next time" notice was already shown
    /// for the running outputs.
    pub late_source_notified: bool,
    /// The screen that the running recording / replay buffer capture on the
    /// graphics card, if they do (see `gpu_capture`).
    pub recording_gpu: Option<VideoInput>,
    pub replay_gpu: Option<VideoInput>,
    /// The "scene changes don't show in this GPU recording" notice was shown.
    pub gpu_scene_notified: bool,
}

impl ActiveOutputs {
    pub fn push_video(&self, frame: &VideoFrame) {
        if let Some(o) = &self.recording {
            if !self.recording_paused {
                o.push_video(frame);
            }
        }
        if let Some(o) = &self.streaming {
            o.push_video(frame);
        }
        if let Some(r) = &self.replay {
            r.push_video(frame);
        }
    }

    /// True when some output records per-source tracks (the audio thread then
    /// asks the mixer for each source's signal, not just the master bus).
    pub fn wants_tracks(&self) -> bool {
        (self.recording.is_some() && !self.recording_tracks.is_empty())
            || (self.replay.is_some() && !self.replay_tracks.is_empty())
    }

    /// Push the master bus to track 0 of every output and each source's
    /// post-fader signal to its own track. A track whose source produced no
    /// buffer this tick (removed, failed, recreating) gets silence so all of
    /// an output's tracks stay in step.
    pub fn push_audio(&self, master: &AudioBuffer, tracks: &[(SourceId, AudioBuffer)]) {
        let recording = self.recording.as_ref().filter(|_| !self.recording_paused);
        let rec_layout: &[SourceId] = if recording.is_some() { &self.recording_tracks } else { &[] };
        let replay_layout: &[SourceId] = if self.replay.is_some() { &self.replay_tracks } else { &[] };
        let find = |id: &SourceId| tracks.iter().find(|(s, _)| s == id).map(|(_, b)| b);
        let silence = rec_layout
            .iter()
            .chain(replay_layout)
            .any(|id| find(id).is_none())
            .then(|| AudioBuffer {
                format: master.format,
                samples: vec![0.0; master.samples.len()],
                pts: master.pts,
            });
        let track_buf = |id: &SourceId| -> &AudioBuffer {
            find(id).or(silence.as_ref()).unwrap_or(master)
        };
        if let Some(o) = recording {
            o.push_audio(master);
            for (i, id) in rec_layout.iter().enumerate() {
                o.push_audio_track(i + 1, track_buf(id));
            }
        }
        if let Some(o) = &self.streaming {
            // Streams carry only the mix.
            o.push_audio(master);
        }
        if let Some(r) = &self.replay {
            r.push_audio(master);
            for (i, id) in replay_layout.iter().enumerate() {
                r.push_audio_track(i + 1, track_buf(id));
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.recording.is_none() && self.streaming.is_none() && self.replay.is_none()
    }

    /// Whether any output takes the compositor's frames (outputs that capture
    /// the screen on the graphics card don't).
    pub fn wants_frames(&self) -> bool {
        self.recording.as_ref().is_some_and(Output::wants_frames)
            || self.streaming.is_some()
            || self.replay.as_ref().is_some_and(ReplayBuffer::wants_frames)
    }

    /// The GPU screen capture the running recording or replay buffer uses.
    pub fn gpu_input(&self) -> Option<VideoInput> {
        self.recording.as_ref().and(self.recording_gpu).or(self.replay.as_ref().and(self.replay_gpu))
    }
}

fn ensure_dir(dir: &std::path::Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)
        .map_err(|e| anyhow::anyhow!("cannot create output folder {}: {e}", dir.display()))
}

/// Whether a container can hold more than one audio track.
pub fn supports_multitrack(container: Container) -> bool {
    !matches!(container, Container::Flv)
}

/// Sources that get their own audio track, in mixer order: every mixer
/// channel whose source exists, has audio and is live (`is_live`: it has an
/// audio instance or is still starting). Entry `i` is track `i + 1`; track 0
/// is the mix. Empty when separate tracks are off or the container cannot
/// hold them.
pub fn audio_track_layout(
    settings: &Settings,
    collection: &SceneCollection,
    is_live: impl Fn(SourceId) -> bool,
) -> Vec<(SourceId, String)> {
    if !settings.recording.separate_audio_tracks
        || !supports_multitrack(settings.recording.container)
    {
        return Vec::new();
    }
    collection
        .mixer
        .iter()
        .filter_map(|ch| collection.source(ch.source))
        .filter(|s| s.kind.has_audio() && is_live(s.id))
        .map(|s| (s.id, s.name.clone()))
        .collect()
}

/// Track layout for an output starting now: (names incl. "Mix" first, source of each extra track).
fn current_track_layout(shared: &Shared, settings: &Settings) -> (Vec<String>, Vec<SourceId>) {
    let collection = shared.collection.read().clone();
    let mut live: HashSet<SourceId> = shared
        .mixer
        .lock()
        .levels()
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    live.extend(shared.status.lock().source_pending.iter().copied());
    let layout = audio_track_layout(settings, &collection, |id| live.contains(&id));
    if layout.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let mut names = vec!["Mix".to_string()];
    names.extend(layout.iter().map(|(_, n)| n.clone()));
    (names, layout.into_iter().map(|(id, _)| id).collect())
}

/// An audio source was added while outputs are running: tell the user (once
/// per recording) that it is only in the mix until the next recording.
pub fn note_new_audio_source(shared: &Shared, id: SourceId) {
    let notify = {
        let mut o = shared.outputs.lock();
        let missing = |out: bool, layout: &[SourceId]| {
            out && !layout.is_empty() && !layout.contains(&id)
        };
        let notify = !o.late_source_notified
            && (missing(o.recording.is_some(), &o.recording_tracks)
                || missing(o.replay.is_some(), &o.replay_tracks));
        if notify {
            o.late_source_notified = true;
        }
        notify
    };
    if notify {
        shared.event(
            EventLevel::Info,
            "New source will be on its own track from the next recording",
        );
    }
}

pub fn start_recording(shared: &Shared) {
    if shared.outputs.lock().recording.is_some() {
        return;
    }
    let settings = shared.settings.read().clone();
    let (track_names, track_sources) = current_track_layout(shared, &settings);
    let result = (|| -> anyhow::Result<(Output, PathBuf, VideoInput)> {
        ensure_dir(&settings.recording.directory)?;
        let path = recording_path(&settings.recording);
        let cfg = OutputConfig {
            target: OutputTarget::File(path.clone()),
            container: settings.recording.container,
            encoder: settings.recording.encoder.clone(),
            video: settings.video.clone(),
            audio: settings.audio,
            audio_tracks: track_names,
            video_input: gpu_capture::choose(&settings, &shared.collection.read()),
        };
        let (out, input) = start_with_fallback(cfg, Output::start)?;
        Ok((out, path, input))
    })();
    match result {
        Ok((out, path, input)) => {
            let tracks = track_sources.len();
            let mut o = shared.outputs.lock();
            o.recording = Some(out);
            o.recording_gpu = (input != VideoInput::Frames).then_some(input);
            o.gpu_scene_notified = false;
            o.recording_path = Some(path.clone());
            o.recording_paused = false;
            o.recording_tracks = track_sources;
            o.late_source_notified = false;
            drop(o);
            let mut detail = match tracks {
                0 => String::new(),
                1 => " (mix + 1 source track)".into(),
                n => format!(" (mix + {n} source tracks)"),
            };
            if input != VideoInput::Frames {
                detail.push_str(" — fast GPU recording");
            }
            shared.event(
                EventLevel::Info,
                format!("Recording to {}{detail}", path.display()),
            );
        }
        Err(e) => shared.event(
            EventLevel::Error,
            format!("Could not start recording: {e:#}"),
        ),
    }
}

pub fn stop_recording(shared: &Shared, reason: Option<String>) {
    let (out, path) = {
        let mut o = shared.outputs.lock();
        o.recording_paused = false;
        o.recording_tracks.clear();
        o.recording_gpu = None;
        (o.recording.take(), o.recording_path.take())
    };
    let Some(out) = out else { return };
    if let Some(r) = reason {
        shared.event(EventLevel::Error, format!("Recording stopped: {r}"));
    }
    match out.stop() {
        Ok(()) => {
            if let Some(p) = path {
                shared.event(
                    EventLevel::Info,
                    format!("Recording saved: {}", p.display()),
                );
            }
        }
        Err(e) => shared.event(
            EventLevel::Error,
            format!("Recording finalize failed: {e:#}"),
        ),
    }
}

pub fn set_paused(shared: &Shared, paused: bool) {
    let mut o = shared.outputs.lock();
    if let Some(rec) = &o.recording {
        rec.pause(paused);
        o.recording_paused = paused;
    }
}

pub fn stream_url(settings: &Settings) -> anyhow::Result<String> {
    let server = settings.streaming.server.trim();
    if server.is_empty() {
        anyhow::bail!("no stream server configured (Settings → Stream)");
    }
    let key = settings.streaming.stream_key.trim();
    if key.is_empty() {
        Ok(server.to_string())
    } else {
        Ok(format!("{}/{}", server.trim_end_matches('/'), key))
    }
}

pub fn start_streaming(shared: &Shared) {
    if shared.outputs.lock().streaming.is_some() {
        return;
    }
    let settings = shared.settings.read().clone();
    let result = (|| -> anyhow::Result<Output> {
        let url = stream_url(&settings)?;
        let container = if url.starts_with("srt://") || url.starts_with("udp://") {
            Container::Ts
        } else {
            Container::Flv
        };
        let cfg = OutputConfig {
            target: OutputTarget::Stream { url },
            container,
            encoder: settings.streaming.encoder.clone(),
            video: settings.video.clone(),
            audio: settings.audio,
            audio_tracks: Vec::new(),
            video_input: VideoInput::Frames,
        };
        Output::start(cfg)
    })();
    match result {
        Ok(out) => {
            shared.outputs.lock().streaming = Some(out);
            shared.event(EventLevel::Info, "Streaming started");
        }
        Err(e) => shared.event(
            EventLevel::Error,
            format!("Could not start streaming: {e:#}"),
        ),
    }
}

pub fn stop_streaming(shared: &Shared, reason: Option<String>) {
    let out = shared.outputs.lock().streaming.take();
    let Some(out) = out else { return };
    match reason {
        Some(r) => shared.event(EventLevel::Error, format!("Stream stopped: {r}")),
        None => shared.event(EventLevel::Info, "Streaming stopped"),
    }
    if let Err(e) = out.stop() {
        log::warn!("stream stop: {e:#}");
    }
}

pub fn start_replay(shared: &Shared) {
    if shared.outputs.lock().replay.is_some() {
        return;
    }
    let settings = shared.settings.read().clone();
    let (track_names, track_sources) = current_track_layout(shared, &settings);
    let cfg = OutputConfig {
        target: OutputTarget::File(settings.recording.directory.join("replay")),
        container: settings.recording.container,
        encoder: settings.recording.encoder.clone(),
        video: settings.video.clone(),
        audio: settings.audio,
        audio_tracks: track_names,
        video_input: gpu_capture::choose(&settings, &shared.collection.read()),
    };
    let max_seconds = settings.replay_buffer.max_seconds.max(1);
    match start_with_fallback(cfg, |cfg| ReplayBuffer::start(cfg, max_seconds)) {
        Ok((rb, input)) => {
            let mut o = shared.outputs.lock();
            o.replay = Some(rb);
            o.replay_gpu = (input != VideoInput::Frames).then_some(input);
            o.gpu_scene_notified = false;
            o.replay_tracks = track_sources;
            drop(o);
            shared.event(
                EventLevel::Info,
                format!(
                    "Replay buffer started ({} s)",
                    settings.replay_buffer.max_seconds
                ),
            );
        }
        Err(e) => shared.event(
            EventLevel::Error,
            format!("Could not start replay buffer: {e:#}"),
        ),
    }
}

pub fn stop_replay(shared: &Shared) {
    let rb = {
        let mut o = shared.outputs.lock();
        o.replay_tracks.clear();
        o.replay_gpu = None;
        o.replay.take()
    };
    if let Some(rb) = rb {
        if let Err(e) = rb.stop() {
            log::warn!("replay buffer stop: {e:#}");
        }
        shared.event(EventLevel::Info, "Replay buffer stopped");
    }
}

pub fn save_replay(shared: &Shared) {
    let settings = shared.settings.read().clone();
    let dir = settings.replay_buffer.save_dir(&settings.recording);
    let rs = RecordingSettings {
        filename_format: format!("Replay {}", settings.recording.filename_format),
        directory: dir.clone(),
        ..settings.recording.clone()
    };
    let res = (|| -> anyhow::Result<std::path::PathBuf> {
        ensure_dir(&dir)?;
        let path = recording_path(&rs);
        // Take the buffer out while saving so the video/audio threads never
        // wait on disk I/O.
        let Some(rb) = shared.outputs.lock().replay.take() else {
            anyhow::bail!("replay buffer is not running")
        };
        let r = rb.save(&path);
        shared.outputs.lock().replay = Some(rb);
        r.map(|()| path)
    })();
    match res {
        Ok(path) => shared.event(
            EventLevel::Info,
            format!("Replay saved: {}", path.display()),
        ),
        Err(e) => shared.event(EventLevel::Error, format!("Could not save replay: {e:#}")),
    }
}

/// Start an output, and if capturing on the graphics card fails, start it
/// again through the compositor. Returns the output and how it gets its picture.
fn start_with_fallback<T>(
    cfg: OutputConfig,
    start: impl Fn(OutputConfig) -> anyhow::Result<T>,
) -> anyhow::Result<(T, VideoInput)> {
    let input = cfg.video_input;
    if input == VideoInput::Frames {
        return Ok((start(cfg)?, input));
    }
    match start(cfg.clone()) {
        Ok(out) => Ok((out, input)),
        Err(e) => {
            log::warn!("fast GPU recording failed to start, using the compositor: {e:#}");
            let cfg = OutputConfig { video_input: VideoInput::Frames, ..cfg };
            Ok((start(cfg)?, VideoInput::Frames))
        }
    }
}

/// While a recording captures the screen on the graphics card it shows only
/// that screen. Tell the user once if the scene or settings change to
/// something it can't show (it applies from the next recording).
pub fn check_gpu_scene(shared: &Shared) {
    let Some(input) = shared.outputs.lock().gpu_input() else { return };
    let settings = shared.settings.read().clone();
    let now = gpu_capture::choose(&settings, &shared.collection.read());
    if now != input {
        let mut o = shared.outputs.lock();
        if o.gpu_scene_notified {
            return;
        }
        o.gpu_scene_notified = true;
        drop(o);
        shared.event(
            EventLevel::Warning,
            "Fast GPU recording shows only your screen: this change will be in the next recording or replay, not the current one",
        );
    }
}

pub fn screenshot(shared: &Shared) {
    let settings = shared.settings.read().clone();
    // While the window is hidden nothing may be drawing: wake the capture and
    // wait for a fresh picture.
    let idle = shared.frames_wanted() != super::Want::Every;
    let before = shared.frames.lock().serial;
    shared.want_frames(std::time::Duration::from_secs(2));
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
    while idle && shared.frames.lock().serial == before && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    let frame = shared.frames.lock().program.clone();
    let Some(frame) = frame else {
        shared.event(EventLevel::Warning, "No frame rendered yet");
        return;
    };
    let name = format!(
        "Screenshot {}.png",
        chrono::Local::now().format("%Y-%m-%d %H-%M-%S")
    );
    let path = settings.recording.directory.join(name);
    let res = ensure_dir(&settings.recording.directory)
        .and_then(|_| recorder_compositor::save_png(&frame, &path));
    match res {
        Ok(()) => shared.event(
            EventLevel::Info,
            format!("Screenshot saved: {}", path.display()),
        ),
        Err(e) => shared.event(EventLevel::Error, format!("Screenshot failed: {e:#}")),
    }
}

/// Copies stats into the status snapshot and stops outputs that report an error.
pub fn poll(shared: &Shared) {
    let mut rec_err = None;
    let mut stream_err = None;
    let (rec, stream, replay, paused, rec_tracks) = {
        let o = shared.outputs.lock();
        let rec = o.recording.as_ref().map(|r| {
            let s = r.stats();
            rec_err = s.error.clone();
            OutputStatus {
                duration: s.duration,
                frames: s.frames,
                dropped: s.dropped,
                bitrate_kbps: s.bitrate_kbps,
                bytes: s.bytes,
                path: o.recording_path.clone(),
            }
        });
        let stream = o.streaming.as_ref().map(|r| {
            let s = r.stats();
            stream_err = s.error.clone();
            OutputStatus {
                duration: s.duration,
                frames: s.frames,
                dropped: s.dropped,
                bitrate_kbps: s.bitrate_kbps,
                bytes: s.bytes,
                path: None,
            }
        });
        let rec_tracks = if o.recording.is_some() {
            o.recording_tracks.clone()
        } else {
            Vec::new()
        };
        (rec, stream, o.replay.is_some(), o.recording_paused, rec_tracks)
    };
    {
        let mut st = shared.status.lock();
        st.recording = rec;
        st.streaming = stream;
        st.replay_active = replay;
        st.recording_paused = paused;
        st.recording_tracks = rec_tracks;
    }
    if let Some(e) = rec_err {
        stop_recording(shared, Some(e));
    }
    if let Some(e) = stream_err {
        stop_streaming(shared, Some(e));
    }
    // Replay buffer encoder died?
    let dead_replay = {
        let mut o = shared.outputs.lock();
        let dead = o.replay.as_ref().is_some_and(|r| !r.is_running());
        if dead {
            o.replay.take().map(|r| (r.stats().error, r))
        } else {
            None
        }
    };
    if let Some((err, rb)) = dead_replay {
        let msg = err.unwrap_or_else(|| "encoder exited".into());
        shared.event(EventLevel::Error, format!("Replay buffer stopped: {msg}"));
        let _ = rb.stop();
        {
            let mut o = shared.outputs.lock();
            o.replay_tracks.clear();
            o.replay_gpu = None;
        }
        shared.status.lock().replay_active = false;
    }
}

pub fn stop_all(shared: &Shared) {
    stop_recording(shared, None);
    stop_streaming(shared, None);
    stop_replay(shared);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn cfg(input: VideoInput) -> OutputConfig {
        OutputConfig {
            target: OutputTarget::File("x.mkv".into()),
            container: Container::Mkv,
            encoder: Default::default(),
            video: Default::default(),
            audio: Default::default(),
            audio_tracks: Vec::new(),
            video_input: input,
        }
    }

    #[test]
    fn gpu_capture_falls_back_to_the_compositor() {
        let gpu = VideoInput::Desktop { output_index: 0, monitor: 0, show_cursor: true };
        let tried = RefCell::new(Vec::new());
        let start = |c: OutputConfig| {
            tried.borrow_mut().push(c.video_input);
            if c.video_input == VideoInput::Frames { Ok(()) } else { anyhow::bail!("no ddagrab") }
        };
        let ((), used) = start_with_fallback(cfg(gpu), start).unwrap();
        assert_eq!(used, VideoInput::Frames);
        assert_eq!(*tried.borrow(), [gpu, VideoInput::Frames]);

        // Working GPU capture is used as is; the normal path is tried once.
        let ((), used) = start_with_fallback(cfg(gpu), |_| Ok(())).unwrap();
        assert_eq!(used, gpu);
        let calls = RefCell::new(0);
        let r = start_with_fallback(cfg(VideoInput::Frames), |_| -> anyhow::Result<()> {
            *calls.borrow_mut() += 1;
            anyhow::bail!("disk full")
        });
        assert!(r.is_err());
        assert_eq!(*calls.borrow(), 1);
    }
}
