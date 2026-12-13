//! The engine: owns live sources, renders scenes on a video thread, mixes
//! audio on an audio thread and drives the ffmpeg outputs.
//!
//! The UI owns the authoritative [`SceneCollection`] and [`Settings`] and
//! pushes copies into the engine; the engine publishes frames, levels and
//! status that the UI reads every frame.

mod audio;
mod control;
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

pub use outputs::ActiveOutputs;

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
    pub(crate) music: Arc<MusicService>,
}

impl Shared {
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
}
