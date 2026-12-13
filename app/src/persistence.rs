//! Loading and saving settings and scene collections as JSON under the
//! platform configuration directory.

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use recorder_core::{
    MixerChannel, Scene, SceneCollection, SceneItem, Settings, SourceConfig, SourceId, SourceKind,
};

/// Root configuration directory, e.g. `~/.config/recorder` on Linux or
/// `%APPDATA%\darthypurple\Recorder\config` on Windows.
pub fn config_dir() -> PathBuf {
    directories::ProjectDirs::from("com", "darthypurple", "Recorder")
        .map(|d| d.config_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from(".recorder"))
}

pub fn settings_path() -> PathBuf {
    config_dir().join("settings.json")
}

pub fn scenes_dir() -> PathBuf {
    config_dir().join("scenes")
}

/// Turns a collection name into a safe file stem.
pub fn sanitize_name(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let s = s.trim().trim_matches('.').to_string();
    if s.is_empty() {
        "Untitled".into()
    } else {
        s
    }
}

pub fn collection_path(name: &str) -> PathBuf {
    scenes_dir().join(format!("{}.json", sanitize_name(name)))
}

/// Default video directory for recordings on this platform.
pub fn default_video_dir() -> PathBuf {
    directories::UserDirs::new()
        .and_then(|u| u.video_dir().map(Path::to_path_buf))
        .or_else(|| directories::UserDirs::new().map(|u| u.home_dir().join("Videos")))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn write_atomic(path: &Path, data: &[u8]) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, data).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("renaming to {}", path.display()))?;
    Ok(())
}

/// Loads settings; returns defaults (with a platform video directory) when
/// the file does not exist or cannot be parsed. The bool is true on first run.
pub fn load_settings() -> (Settings, bool) {
    let path = settings_path();
    match std::fs::read(&path) {
        Ok(bytes) => match serde_json::from_slice::<Settings>(&bytes) {
            Ok(s) => (s, false),
            Err(e) => {
                log::error!("Failed to parse {}: {e}; using defaults", path.display());
                (default_settings(), false)
            }
        },
        Err(_) => (first_run_settings(), true),
    }
}

pub fn default_settings() -> Settings {
    let mut s = Settings::default();
    s.recording.directory = default_video_dir();
    s
}

/// Settings for a first launch: the defaults (1080p60, Instant Replay on for
/// 120 s, one track per audio source) plus the best encoder this machine
/// has, so recording costs games as little as possible.
pub fn first_run_settings() -> Settings {
    let mut s = default_settings();
    s.recording.encoder.encoder = recorder_output::best_encoder();
    log::info!("first run: recording with {}", s.recording.encoder.encoder.label());
    s
}

pub fn save_settings(settings: &Settings) -> anyhow::Result<()> {
    let json = serde_json::to_vec_pretty(settings)?;
    write_atomic(&settings_path(), &json)
}

pub fn load_collection_file(path: &Path) -> anyhow::Result<SceneCollection> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let mut c: SceneCollection =
        serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display()))?;
    repair_collection(&mut c);
    Ok(c)
}

pub fn save_collection_file(c: &SceneCollection, path: &Path) -> anyhow::Result<()> {
    let json = serde_json::to_vec_pretty(c)?;
    write_atomic(path, &json)
}

pub fn save_collection(c: &SceneCollection) -> anyhow::Result<()> {
    save_collection_file(c, &collection_path(&c.name))
}

/// Names of all saved scene collections.
pub fn list_collections() -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(scenes_dir())
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
                .filter_map(|e| {
                    e.path()
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                })
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// Makes a loaded collection internally consistent: valid scene ids,
/// mixer channels for every audio source, no dangling items.
pub fn repair_collection(c: &mut SceneCollection) {
    if c.scenes.is_empty() {
        c.scenes.push(Scene::new("Scene"));
    }
    let first = c.scenes[0].id;
    if c.program_scene.is_none_or(|id| c.scene(id).is_none()) {
        c.program_scene = Some(first);
    }
    if c.preview_scene.is_none_or(|id| c.scene(id).is_none()) {
        c.preview_scene = c.program_scene;
    }
    let ids: Vec<SourceId> = c.sources.iter().map(|s| s.id).collect();
    for scene in &mut c.scenes {
        scene.items.retain(|i| ids.contains(&i.source));
    }
    ensure_mixer_channels(c);
}

pub fn ensure_mixer_channels(c: &mut SceneCollection) {
    let audio: Vec<SourceId> = c
        .sources
        .iter()
        .filter(|s| s.kind.has_audio())
        .map(|s| s.id)
        .collect();
    c.mixer.retain(|m| audio.contains(&m.source));
    for id in audio {
        if !c.mixer.iter().any(|m| m.source == id) {
            c.mixer.push(MixerChannel::new(id));
        }
    }
}

/// First-run collection: one scene with display capture, desktop audio and mic.
pub fn default_collection() -> SceneCollection {
    let mut c = SceneCollection {
        name: "Default".into(),
        ..SceneCollection::default()
    };
    let display = SourceConfig {
        id: SourceId::new(),
        name: "Display Capture".into(),
        kind: SourceKind::Display {
            monitor: None,
            show_cursor: true,
        },
    };
    let desktop = SourceConfig {
        id: SourceId::new(),
        name: "Desktop Audio".into(),
        kind: SourceKind::AudioOutput { device: None },
    };
    let mic = SourceConfig {
        id: SourceId::new(),
        name: "Mic/Aux".into(),
        kind: SourceKind::AudioInput { device: None },
    };
    let scene = &mut c.scenes[0];
    scene.items.push(SceneItem::new(display.id));
    c.sources = vec![display, desktop, mic];
    ensure_mixer_channels(&mut c);
    c
}

/// Empty collection with one scene.
pub fn new_collection(name: &str) -> SceneCollection {
    SceneCollection {
        name: name.into(),
        ..SceneCollection::default()
    }
}
