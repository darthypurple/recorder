use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{AudioFormat, VideoFrame};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SourceId(pub Uuid);

impl SourceId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for SourceId {
    fn default() -> Self {
        Self::new()
    }
}

/// What a source is. Video kinds are handled by `recorder-capture`,
/// audio kinds by `recorder-audio`. `MediaFile` has both video and audio.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SourceKind {
    /// Whole monitor. `monitor` is a `DeviceInfo::id` from `list_displays`; None = primary.
    Display { monitor: Option<String>, show_cursor: bool },
    /// A single window, matched by `DeviceInfo::id` from `list_windows`.
    Window { window: Option<String>, show_cursor: bool },
    /// V4L2 / camera device.
    Webcam { device: Option<String>, width: u32, height: u32, fps: u32 },
    /// Still image (png/jpg/gif/webp/bmp).
    Image { path: PathBuf },
    /// Video/audio file decoded via ffmpeg.
    MediaFile { path: PathBuf, looping: bool },
    /// Solid colour rectangle.
    Color { rgba: [u8; 4], width: u32, height: u32 },
    /// Rendered text.
    Text { text: String, font_size: f32, color: [u8; 4], background: [u8; 4] },
    /// SMPTE-ish bars plus a moving element; useful for testing.
    TestPattern { width: u32, height: u32 },
    /// "Now playing" overlay fed by `recorder-music` (Spotify Web API or MPRIS).
    NowPlaying {
        provider: MusicProvider,
        /// Placeholders: {title} {artist} {album} {player}
        template: String,
        show_album_art: bool,
        font_size: f32,
        color: [u8; 4],
        background: [u8; 4],
        width: u32,
    },
    /// Microphone / line-in. `device` from `list_input_devices`; None = default.
    AudioInput { device: Option<String> },
    /// Desktop audio (loopback / monitor of an output). None = default output.
    AudioOutput { device: Option<String> },
    /// Audio from one application only (e.g. Spotify, or the browser playing
    /// YouTube Music). `app` is a `DeviceInfo::id` from
    /// `recorder_audio::list_applications`; None = not chosen yet.
    ApplicationAudio { app: Option<String> },
}

impl SourceKind {
    pub fn has_video(&self) -> bool {
        !matches!(self, SourceKind::AudioInput { .. } | SourceKind::AudioOutput { .. } | SourceKind::ApplicationAudio { .. })
    }

    pub fn has_audio(&self) -> bool {
        matches!(
            self,
            SourceKind::AudioInput { .. }
                | SourceKind::AudioOutput { .. }
                | SourceKind::ApplicationAudio { .. }
                | SourceKind::MediaFile { .. }
        )
    }

    /// Human readable type name for the UI.
    pub fn type_name(&self) -> &'static str {
        match self {
            SourceKind::Display { .. } => "Display Capture",
            SourceKind::Window { .. } => "Window Capture",
            SourceKind::Webcam { .. } => "Video Capture Device",
            SourceKind::Image { .. } => "Image",
            SourceKind::MediaFile { .. } => "Media Source",
            SourceKind::Color { .. } => "Color Source",
            SourceKind::Text { .. } => "Text",
            SourceKind::TestPattern { .. } => "Test Pattern",
            SourceKind::NowPlaying { .. } => "Now Playing (Music)",
            SourceKind::AudioInput { .. } => "Audio Input Capture",
            SourceKind::AudioOutput { .. } => "Audio Output Capture",
            SourceKind::ApplicationAudio { .. } => "Application Audio Capture",
        }
    }
}

/// A configured source. Sources are shared between scenes by id.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SourceConfig {
    pub id: SourceId,
    pub name: String,
    pub kind: SourceKind,
}

/// A selectable device/monitor/window reported by the enumeration functions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    /// Stable identifier stored in `SourceKind`.
    pub id: String,
    /// Display label.
    pub name: String,
}

/// A live video source. Implementations usually own a background thread and
/// hand out the most recent frame; `latest_frame` must never block for long.
pub trait VideoSource: Send {
    /// The newest frame, or None if nothing has arrived yet. Returning the
    /// same frame repeatedly is fine (Arc clone).
    fn latest_frame(&mut self) -> Option<VideoFrame>;
    /// Called when the user edits the source's settings. Return Err if the
    /// change needs the source to be recreated.
    fn update(&mut self, _kind: &SourceKind) -> anyhow::Result<()> {
        anyhow::bail!("recreate")
    }
}

/// A live audio source delivering samples in the engine `AudioFormat`.
pub trait AudioSource: Send {
    /// Append all samples captured since the last call (interleaved, engine
    /// format) to `out`. Must not block.
    fn drain(&mut self, out: &mut Vec<f32>);
    fn format(&self) -> AudioFormat;
}

/// Where "now playing" information comes from.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MusicProvider {
    /// Linked Spotify account via the Spotify Web API.
    Spotify,
    /// Most recently active MPRIS player on the session bus (YouTube Music in
    /// a browser or desktop wrapper, Spotify desktop, VLC, ...).
    #[default]
    Mpris,
    /// A specific MPRIS player; `player` is a case-insensitive substring of
    /// its bus name or identity, e.g. "youtube" or "spotify".
    MprisPlayer { player: String },
}
