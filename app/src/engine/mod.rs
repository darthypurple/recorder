//! The engine: owns live sources, renders scenes on a video thread, mixes
//! audio on an audio thread and drives the ffmpeg outputs.
//!
//! The UI owns the authoritative [`SceneCollection`] and [`Settings`] and
//! pushes copies into the engine; the engine publishes frames, levels and
//! status that the UI reads every frame.

mod audio;
mod control;
mod gpu_capture;
mod outputs;
mod sources;
mod video;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};
use parking_lot::{Mutex, RwLock};
use recorder_audio::Mixer;
use recorder_core::{AudioLevels, SceneCollection, Settings, SourceId, VideoFrame, VideoSource};
use recorder_music::MusicService;

pub use outputs::{audio_track_layout, supports_multitrack, ActiveOutputs};

/// Commands sent from the UI to the engine control thread.
#[derive(Debug)]
pub enum Command {
    /// The collection in [`Shared::collection`] changed; reconcile sources.
    SyncSources,
    /// The settings in [`Shared::settings`] changed.
    SettingsChanged,
    StartRecording,
    StopRecording,
    SetRecordingPaused(bool),
    StartStreaming,
    StopStreaming,
    StartReplayBuffer,
    StopReplayBuffer,
    SaveReplay,
    Screenshot,
    /// Recreate one source even if its config did not change (e.g. "retry").
    RecreateSource(SourceId),
    /// Stop everything and reply when done.
    Shutdown(Sender<()>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventLevel {
    Info,
    Warning,
    Error,
}

/// Notifications for the UI (shown as toasts).
#[derive(Clone, Debug)]
pub struct EngineEvent {
    pub level: EventLevel,
    pub text: String,
}

/// Snapshot of one running output.
#[derive(Clone, Debug, Default)]
pub struct OutputStatus {
    pub duration: Duration,
    pub frames: u64,
    pub dropped: u64,
    pub bitrate_kbps: f64,
    pub bytes: u64,
    pub path: Option<PathBuf>,
}

/// Engine state read by the UI each frame.
#[derive(Clone, Debug, Default)]
pub struct EngineStatus {
    pub recording: Option<OutputStatus>,
    pub recording_paused: bool,
    pub streaming: Option<OutputStatus>,
    pub replay_active: bool,
    /// Measured rendered frames per second.
    pub fps: f32,
    /// Frames a second being drawn on purpose right now: the canvas rate, a
    /// few for a preview in a window without focus, 0 while nothing needs
    /// pictures (the window is hidden and nothing records frames).
    pub fps_target: u32,
    /// Average time to compose + scale one frame.
    pub render_ms: f32,
    /// Frames that had to be duplicated because rendering fell behind.
    pub skipped_frames: u64,
    pub total_frames: u64,
    pub source_errors: HashMap<SourceId, String>,
    /// Sources currently being created on a worker thread.
    pub source_pending: HashSet<SourceId>,
    pub levels: HashMap<SourceId, AudioLevels>,
    pub master: AudioLevels,
    /// Source of each extra audio track of the running recording (entry `i` is
    /// track `i + 2` counting from 1; track 1 is the mix). Empty = single track.
    pub recording_tracks: Vec<SourceId>,
}

impl EngineStatus {
    pub fn any_output_active(&self) -> bool {
        self.recording.is_some() || self.streaming.is_some() || self.replay_active
    }
}

/// Latest rendered frames for the UI.
#[derive(Clone, Default)]
pub struct Frames {
    /// Program canvas (base resolution).
    pub program: Option<VideoFrame>,
    /// Preview canvas in studio mode.
    pub preview: Option<VideoFrame>,
    /// Size of every source's latest frame.
    pub sizes: HashMap<SourceId, (u32, u32)>,
    /// Incremented each published frame.
    pub serial: u64,
}

pub(crate) struct VideoSlot {
    pub source: Box<dyn VideoSource>,
}

/// State shared between the UI handle and the engine threads.
pub struct Shared {
    pub collection: RwLock<Arc<SceneCollection>>,
    pub settings: RwLock<Arc<Settings>>,
    pub studio_mode: AtomicBool,
    pub(crate) video_sources: Mutex<HashMap<SourceId, VideoSlot>>,
    pub(crate) mixer: Mutex<Mixer>,
    pub(crate) outputs: Mutex<ActiveOutputs>,
    /// Bumped whenever the mixer is rebuilt (audio clock restarts).
    pub(crate) mixer_epoch: AtomicU64,
    /// Per-source creation generation; workers only install their result
    /// if the generation still matches.
    pub(crate) generations: Mutex<HashMap<SourceId, u64>>,
    pub frames: Mutex<Frames>,
    pub status: Mutex<EngineStatus>,
    pub(crate) shutdown: AtomicBool,
    pub(crate) events: Sender<EngineEvent>,
    /// Common time origin for audio and video timestamps.
    pub(crate) epoch: Instant,
    /// Until when (ms after `epoch`) someone wants rendered pictures although
    /// no output needs them: the visible window's preview, a screenshot.
    frames_wanted_until: AtomicU64,
    /// Whether the window showing the preview has focus. Without it (a game
    /// is being played) the preview is drawn at a few frames a second.
    preview_focused: AtomicBool,
    pub(crate) music: Arc<MusicService>,
}

/// How often the video loop must draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Want {
    /// Not at all: nothing shows or records the picture.
    None,
    /// A few times a second, for a preview in a window without focus.
    Preview,
    /// Every frame.
    Every,
}

/// Frames a second drawn for a preview in a window without focus.
pub(crate) const BACKGROUND_PREVIEW_FPS: u32 = 10;

impl Shared {
    /// Keep rendering (and capturing) for at least `dur` even if no output
    /// needs frames.
    pub(crate) fn want_frames(&self, dur: Duration) {
        let until = (self.epoch.elapsed() + dur).as_millis() as u64;
        self.frames_wanted_until.fetch_max(until, Ordering::Relaxed);
    }

    /// How the video loop must render this tick.
    pub(crate) fn frames_wanted(&self) -> Want {
        if self.outputs.lock().wants_frames() {
            Want::Every
        } else if self.frames_wanted_until.load(Ordering::Relaxed) <= self.epoch.elapsed().as_millis() as u64 {
            Want::None
        } else if self.preview_focused.load(Ordering::Relaxed) {
            Want::Every
        } else {
            Want::Preview
        }
    }

    pub(crate) fn event(&self, level: EventLevel, text: impl Into<String>) {
        let text = text.into();
        match level {
            EventLevel::Info => log::info!("{text}"),
            EventLevel::Warning => log::warn!("{text}"),
            EventLevel::Error => log::error!("{text}"),
        }
        let _ = self.events.send(EngineEvent { level, text });
    }
}

/// UI-side handle to the engine.
pub struct Engine {
    tx: Sender<Command>,
    shared: Arc<Shared>,
    events: Receiver<EngineEvent>,
    control: Option<JoinHandle<()>>,
}

impl Engine {
    pub fn start(
        settings: &Settings,
        collection: &SceneCollection,
        music: Arc<MusicService>,
    ) -> Self {
        let (tx, rx) = crossbeam_channel::unbounded();
        let (ev_tx, ev_rx) = crossbeam_channel::unbounded();
        let shared = Arc::new(Shared {
            collection: RwLock::new(Arc::new(collection.clone())),
            settings: RwLock::new(Arc::new(settings.clone())),
            studio_mode: AtomicBool::new(settings.studio_mode),
            video_sources: Mutex::new(HashMap::new()),
            mixer: Mutex::new(Mixer::new(settings.audio)),
            outputs: Mutex::new(ActiveOutputs::default()),
            mixer_epoch: AtomicU64::new(0),
            generations: Mutex::new(HashMap::new()),
            frames: Mutex::new(Frames::default()),
            status: Mutex::new(EngineStatus::default()),
            shutdown: AtomicBool::new(false),
            events: ev_tx,
            epoch: Instant::now(),
            frames_wanted_until: AtomicU64::new(0),
            preview_focused: AtomicBool::new(true),
            music,
        });
        let control = {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("engine-control".into())
                .spawn(move || control::run(shared, rx))
                .expect("spawn engine control thread")
        };
        let engine = Self {
            tx,
            shared,
            events: ev_rx,
            control: Some(control),
        };
        engine.send(Command::SettingsChanged);
        engine.send(Command::SyncSources);
        engine
    }

    pub fn send(&self, cmd: Command) {
        if self.tx.send(cmd).is_err() {
            log::warn!("engine control thread is gone");
        }
    }

    /// Publish a new collection to the engine (cheap; call on every change).
    pub fn set_collection(&self, c: &SceneCollection) {
        *self.shared.collection.write() = Arc::new(c.clone());
        self.send(Command::SyncSources);
    }

    pub fn set_settings(&self, s: &Settings) {
        *self.shared.settings.write() = Arc::new(s.clone());
        self.send(Command::SettingsChanged);
    }

    pub fn set_studio_mode(&self, on: bool) {
        self.shared.studio_mode.store(on, Ordering::Relaxed);
    }

    pub fn status(&self) -> EngineStatus {
        self.shared.status.lock().clone()
    }

    pub fn frames(&self) -> Frames {
        self.shared.frames.lock().clone()
    }

    /// The window is on screen: keep the picture coming for a second. Without
    /// these calls (window minimized or covered) the engine stops capturing and
    /// drawing whatever no recording needs.
    /// The preview is on screen: keep drawing it for a second. `focused` says
    /// whether its window has focus; without it the preview is drawn slowly
    /// so a game in front gets the computer.
    pub fn want_frames(&self, focused: bool) {
        self.shared.preview_focused.store(focused, Ordering::Relaxed);
        self.shared.want_frames(Duration::from_secs(1));
    }

    pub fn poll_events(&self) -> Vec<EngineEvent> {
        self.events.try_iter().collect()
    }

    /// Stops outputs (finalizing files), sources and threads. Blocks up to
    /// `timeout`.
    pub fn shutdown(&mut self, timeout: Duration) {
        let Some(handle) = self.control.take() else {
            return;
        };
        let (done_tx, done_rx) = crossbeam_channel::bounded(1);
        self.send(Command::Shutdown(done_tx));
        if done_rx.recv_timeout(timeout).is_err() {
            log::warn!("engine shutdown timed out");
            return;
        }
        let _ = handle.join();
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.shutdown(Duration::from_secs(10));
    }
}

/// Sleeps until `deadline` with sub-millisecond precision (coarse sleep, then spin).
pub(crate) fn sleep_until(deadline: Instant) {
    loop {
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        let left = deadline - now;
        if left > Duration::from_millis(2) {
            std::thread::sleep(left - Duration::from_millis(1));
        } else if left > Duration::from_micros(200) {
            std::thread::yield_now();
        } else {
            std::hint::spin_loop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use recorder_core::{MusicSettings, SceneItem, SourceConfig, SourceKind};

    /// With the window hidden and nothing recording, nothing is captured or
    /// drawn; asking for frames (as the visible window does) starts it.
    #[test]
    fn draws_only_when_someone_needs_pictures() {
        let mut collection = SceneCollection::default();
        let src = SourceConfig {
            id: SourceId::new(),
            name: "bars".into(),
            kind: SourceKind::TestPattern { width: 64, height: 36 },
        };
        collection.scenes[0].items.push(SceneItem::new(src.id));
        collection.sources.push(src);
        let music = Arc::new(MusicService::new(MusicSettings::default()));
        let mut engine = Engine::start(&Settings::default(), &collection, music);
        std::thread::sleep(Duration::from_millis(600));
        assert!(engine.frames().program.is_none(), "drew with nobody looking");
        engine.want_frames(true);
        std::thread::sleep(Duration::from_millis(600));
        assert!(engine.frames().program.is_some(), "no picture once asked");
        engine.shutdown(Duration::from_secs(5));
    }

    /// End-to-end: test pattern → compositor → ffmpeg recording on disk.
    #[test]
    fn records_test_pattern() {
        if std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_err()
        {
            eprintln!("ffmpeg not found; skipping");
            return;
        }
        let dir = std::env::temp_dir().join(format!("recorder-test-{}", std::process::id()));
        let settings = Settings {
            video: recorder_core::VideoSettings {
                base_width: 640,
                base_height: 360,
                output_width: 320,
                output_height: 180,
                fps: 30,
            },
            recording: recorder_core::RecordingSettings {
                directory: dir.clone(),
                filename_format: "test".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut collection = SceneCollection::default();
        let src = SourceConfig {
            id: SourceId::new(),
            name: "bars".into(),
            kind: SourceKind::TestPattern {
                width: 640,
                height: 360,
            },
        };
        collection.scenes[0].items.push(SceneItem::new(src.id));
        collection.sources.push(src);
        let music = Arc::new(MusicService::new(MusicSettings::default()));
        let mut engine = Engine::start(&settings, &collection, music);
        // As the visible window does: without it nothing is drawn until an output needs it.
        engine.want_frames(true);
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            engine.frames().program.is_some(),
            "no program frame rendered"
        );
        engine.send(Command::StartReplayBuffer);
        engine.send(Command::StartRecording);
        std::thread::sleep(Duration::from_secs(5));
        let st = engine.status();
        assert!(
            st.recording.is_some(),
            "recording did not start: {:?}",
            engine.poll_events()
        );
        engine.send(Command::StopRecording);
        engine.send(Command::SaveReplay);
        engine.send(Command::Screenshot);
        std::thread::sleep(Duration::from_millis(2500));
        let events: Vec<String> = engine.poll_events().into_iter().map(|e| e.text).collect();
        engine.shutdown(Duration::from_secs(10));
        let file = dir.join("test.mkv");
        let len = std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
        let names: Vec<String> = std::fs::read_dir(&dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(len > 1000, "recording file missing or empty ({len} bytes)");
        assert!(
            names.iter().any(|n| n.starts_with("Screenshot")),
            "no screenshot: {names:?} {events:?}"
        );
        assert!(
            names.iter().any(|n| n.starts_with("Replay")),
            "no replay: {names:?} {events:?}"
        );
    }

    fn ffmpeg_available() -> bool {
        let ok = |bin: &str| {
            std::process::Command::new(bin)
                .arg("-version")
                .output()
                .is_ok_and(|o| o.status.success())
        };
        ok("ffmpeg") && ok("ffprobe")
    }

    /// Writes a few seconds of a sine tone to a WAV file.
    fn sine_wav(path: &std::path::Path, freq: u32) {
        let st = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg(format!("sine=frequency={freq}:duration=8"))
            .args(["-ac", "2", "-ar", "48000"])
            .arg(path)
            .status()
            .expect("run ffmpeg");
        assert!(st.success(), "ffmpeg could not generate {}", path.display());
    }

    /// (title, codec) of every audio stream in `file`.
    fn audio_streams(file: &std::path::Path) -> Vec<String> {
        let out = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "a",
                "-show_entries",
                "stream=index,codec_name:stream_tags=title",
                "-of",
                "csv=p=0",
            ])
            .arg(file)
            .output()
            .expect("run ffprobe");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect()
    }

    /// Peak level (dB) of audio stream `index` of `file`, via ffmpeg volumedetect.
    fn max_volume(file: &std::path::Path, index: usize) -> f32 {
        let out = std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-nostats", "-i"])
            .arg(file)
            .args(["-map", &format!("0:a:{index}"), "-af", "volumedetect", "-f", "null", "-"])
            .output()
            .expect("run ffmpeg");
        String::from_utf8_lossy(&out.stderr)
            .lines()
            .find_map(|l| {
                let v = l.split("max_volume:").nth(1)?;
                v.trim().trim_end_matches("dB").trim().parse().ok()
            })
            .unwrap_or(f32::NEG_INFINITY)
    }

    /// Two audio sources + separate tracks on → the MKV has the mix plus one
    /// named track per source, in mixer order.
    #[test]
    fn records_one_track_per_audio_source() {
        if !ffmpeg_available() {
            eprintln!("ffmpeg/ffprobe not found; skipping");
            return;
        }
        let dir =
            std::env::temp_dir().join(format!("recorder-multitrack-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let tone_a = dir.join("tone-a.wav");
        let tone_b = dir.join("tone-b.wav");
        sine_wav(&tone_a, 440);
        sine_wav(&tone_b, 660);

        let settings = Settings {
            video: recorder_core::VideoSettings {
                base_width: 320,
                base_height: 180,
                output_width: 320,
                output_height: 180,
                fps: 30,
            },
            recording: recorder_core::RecordingSettings {
                directory: dir.clone(),
                filename_format: "multitrack".into(),
                container: recorder_core::Container::Mkv,
                separate_audio_tracks: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut collection = SceneCollection::default();
        let bars = SourceConfig {
            id: SourceId::new(),
            name: "bars".into(),
            kind: SourceKind::TestPattern {
                width: 320,
                height: 180,
            },
        };
        let voice = SourceConfig {
            id: SourceId::new(),
            name: "Voice".into(),
            kind: SourceKind::MediaFile {
                path: tone_a.clone(),
                looping: true,
            },
        };
        let music = SourceConfig {
            id: SourceId::new(),
            name: "Music".into(),
            kind: SourceKind::MediaFile {
                path: tone_b.clone(),
                looping: true,
            },
        };
        collection.scenes[0].items.push(SceneItem::new(bars.id));
        // "Voice" is a scene item, "Music" is global (in no scene, always live).
        collection.scenes[0].items.push(SceneItem::new(voice.id));
        collection.sources.extend([bars, voice.clone(), music.clone()]);
        crate::persistence::ensure_mixer_channels(&mut collection);
        assert_eq!(collection.mixer.len(), 2);

        let service = Arc::new(MusicService::new(MusicSettings::default()));
        let mut engine = Engine::start(&settings, &collection, service);
        // Let the sources start.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let st = engine.status();
            if st.source_pending.is_empty()
                && st.levels.contains_key(&voice.id)
                && st.levels.contains_key(&music.id)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        engine.send(Command::StartRecording);
        std::thread::sleep(Duration::from_millis(500));
        let st = engine.status();
        assert!(
            st.recording.is_some(),
            "recording did not start: {:?}",
            engine.poll_events()
        );
        assert_eq!(st.recording_tracks, vec![voice.id, music.id]);
        std::thread::sleep(Duration::from_secs(3));
        engine.send(Command::StopRecording);
        std::thread::sleep(Duration::from_millis(500));
        let events: Vec<String> = engine.poll_events().into_iter().map(|e| e.text).collect();
        engine.shutdown(Duration::from_secs(10));

        let file = dir.join("multitrack.mkv");
        let streams = audio_streams(&file);
        eprintln!("ffprobe audio streams of {}:", file.display());
        for s in &streams {
            eprintln!("  {s}");
        }
        let peaks: Vec<f32> = (0..streams.len()).map(|i| max_volume(&file, i)).collect();
        eprintln!("  max volume per audio track (dB): {peaks:?}");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(streams.len(), 3, "expected mix + 2 tracks: {streams:?} {events:?}");
        assert!(
            peaks.iter().all(|db| *db > -30.0),
            "a track is silent: {peaks:?}"
        );
        let titles: Vec<&str> = streams
            .iter()
            .map(|s| s.rsplit(',').next().unwrap_or(""))
            .collect();
        assert_eq!(titles, ["Mix", "Voice", "Music"], "{streams:?}");
    }

    #[test]
    fn track_layout_follows_mixer_order_and_settings() {
        let mut collection = SceneCollection::default();
        let mk = |name: &str, kind: SourceKind| SourceConfig {
            id: SourceId::new(),
            name: name.into(),
            kind,
        };
        let mic = mk("Mic", SourceKind::AudioInput { device: None });
        let cam = mk("Cam", SourceKind::TestPattern { width: 8, height: 8 });
        let music = mk("Music", SourceKind::ApplicationAudio { app: None });
        let dead = mk("Broken", SourceKind::AudioOutput { device: None });
        collection
            .sources
            .extend([mic.clone(), cam, music.clone(), dead.clone()]);
        crate::persistence::ensure_mixer_channels(&mut collection);
        let mut settings = Settings::default();
        let live = |id: SourceId| id != dead.id;
        let layout = audio_track_layout(&settings, &collection, live);
        let names: Vec<&str> = layout.iter().map(|(_, n)| n.as_str()).collect();
        assert_eq!(names, ["Mic", "Music"]);
        settings.recording.container = recorder_core::Container::Flv;
        assert!(audio_track_layout(&settings, &collection, live).is_empty());
        settings.recording.container = recorder_core::Container::Mp4;
        settings.recording.separate_audio_tracks = false;
        assert!(audio_track_layout(&settings, &collection, live).is_empty());
    }
}
