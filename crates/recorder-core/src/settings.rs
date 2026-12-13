use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::AudioFormat;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoSettings {
    /// Canvas resolution that scenes are composed at.
    pub base_width: u32,
    pub base_height: u32,
    /// Resolution sent to encoders (scaled from base).
    pub output_width: u32,
    pub output_height: u32,
    pub fps: u32,
}

impl Default for VideoSettings {
    fn default() -> Self {
        Self { base_width: 1920, base_height: 1080, output_width: 1920, output_height: 1080, fps: 60 }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Container {
    #[default]
    Mkv,
    Mp4,
    Mov,
    Flv,
    Ts,
}

impl Container {
    pub const ALL: [Container; 5] = [Container::Mkv, Container::Mp4, Container::Mov, Container::Flv, Container::Ts];

    pub fn extension(&self) -> &'static str {
        match self {
            Container::Mkv => "mkv",
            Container::Mp4 => "mp4",
            Container::Mov => "mov",
            Container::Flv => "flv",
            Container::Ts => "ts",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoEncoder {
    /// libx264 (software)
    #[default]
    X264,
    /// libx265 (software)
    X265,
    /// h264_vaapi (Intel/AMD)
    VaapiH264,
    /// hevc_vaapi
    VaapiHevc,
    /// h264_nvenc
    NvencH264,
    /// hevc_nvenc
    NvencHevc,
    /// libsvtav1
    SvtAv1,
}

impl VideoEncoder {
    pub const ALL: [VideoEncoder; 7] = [
        VideoEncoder::X264,
        VideoEncoder::X265,
        VideoEncoder::VaapiH264,
        VideoEncoder::VaapiHevc,
        VideoEncoder::NvencH264,
        VideoEncoder::NvencHevc,
        VideoEncoder::SvtAv1,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            VideoEncoder::X264 => "x264 (software H.264)",
            VideoEncoder::X265 => "x265 (software HEVC)",
            VideoEncoder::VaapiH264 => "VAAPI H.264 (hardware)",
            VideoEncoder::VaapiHevc => "VAAPI HEVC (hardware)",
            VideoEncoder::NvencH264 => "NVENC H.264 (NVIDIA)",
            VideoEncoder::NvencHevc => "NVENC HEVC (NVIDIA)",
            VideoEncoder::SvtAv1 => "SVT-AV1 (software AV1)",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RateControl {
    /// Constant quality; value in `quality` (CRF/CQP, lower = better).
    #[default]
    Quality,
    /// Constant bitrate in `bitrate_kbps`.
    Cbr,
    /// Variable bitrate targeting `bitrate_kbps`.
    Vbr,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EncoderSettings {
    pub encoder: VideoEncoder,
    pub rate_control: RateControl,
    pub bitrate_kbps: u32,
    pub quality: u32,
    /// Encoder preset name, e.g. "veryfast" for x264.
    pub preset: String,
    /// Keyframe interval in seconds.
    pub keyframe_sec: u32,
    pub audio_bitrate_kbps: u32,
}

impl Default for EncoderSettings {
    fn default() -> Self {
        Self {
            encoder: VideoEncoder::X264,
            rate_control: RateControl::Quality,
            bitrate_kbps: 6000,
            quality: 20,
            preset: "veryfast".into(),
            keyframe_sec: 2,
            audio_bitrate_kbps: 160,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecordingSettings {
    pub directory: PathBuf,
    pub container: Container,
    /// strftime-style pattern, e.g. "%Y-%m-%d %H-%M-%S".
    pub filename_format: String,
    pub encoder: EncoderSettings,
    /// Record each audio source to its own named track (track 1 is always the
    /// full mix), so they can be edited separately afterwards.
    pub separate_audio_tracks: bool,
    /// Fast GPU recording: when the picture is one whole monitor at the canvas
    /// size and the encoder is NVENC, let ffmpeg capture the monitor on the
    /// graphics card instead of going through the compositor.
    pub gpu_capture: bool,
}

impl Default for RecordingSettings {
    fn default() -> Self {
        let directory = std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join("Videos"))
            .unwrap_or_else(|| PathBuf::from("."));
        Self {
            directory,
            container: Container::Mkv,
            filename_format: "%Y-%m-%d %H-%M-%S".into(),
            encoder: EncoderSettings::default(),
            separate_audio_tracks: true,
            gpu_capture: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamSettings {
    /// Preset name such as "Twitch", "YouTube", or "Custom".
    pub service: String,
    /// rtmp(s)://... or srt://...
    pub server: String,
    pub stream_key: String,
    pub encoder: EncoderSettings,
}

impl Default for StreamSettings {
    fn default() -> Self {
        Self {
            service: "Custom".into(),
            server: String::new(),
            stream_key: String::new(),
            encoder: EncoderSettings {
                rate_control: RateControl::Cbr,
                bitrate_kbps: 4500,
                ..EncoderSettings::default()
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReplayBufferSettings {
    pub enabled: bool,
    pub max_seconds: u32,
    /// Where saved replays go; None = the recording folder.
    pub directory: Option<PathBuf>,
}

impl ReplayBufferSettings {
    /// The folder saved replays go to.
    pub fn save_dir(&self, recording: &RecordingSettings) -> PathBuf {
        self.directory.clone().unwrap_or_else(|| recording.directory.clone())
    }
}

impl Default for ReplayBufferSettings {
    fn default() -> Self {
        Self { enabled: true, max_seconds: 120, directory: None }
    }
}

/// Hotkey bindings as egui-style strings like "Ctrl+Shift+R". Empty = unbound.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Hotkeys {
    pub toggle_recording: String,
    pub toggle_streaming: String,
    pub pause_recording: String,
    pub save_replay: String,
    pub screenshot: String,
    pub transition: String,
    pub mute_all: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Theme {
    #[default]
    Dark,
    Light,
    System,
}

/// Application settings: saved as JSON in the config dir.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub video: VideoSettings,
    pub audio: AudioFormat,
    /// Device for audio monitoring; None = default output.
    pub monitor_device: Option<String>,
    pub recording: RecordingSettings,
    pub streaming: StreamSettings,
    pub replay_buffer: ReplayBufferSettings,
    pub hotkeys: Hotkeys,
    pub music: MusicSettings,
    pub theme: Theme,
    /// App colour as a hue (0..1) from Settings → General; None = automatic
    /// (colours follow the background).
    pub ui_hue: Option<f32>,
    pub studio_mode: bool,
    /// Name of the last opened scene collection.
    pub last_collection: Option<String>,
}

/// Linked music accounts.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MusicSettings {
    /// Client ID of the user's own Spotify developer app (PKCE, no secret).
    pub spotify_client_id: String,
    /// Refresh token after linking; empty = not linked.
    pub spotify_refresh_token: String,
    /// Display name of the linked Spotify account.
    pub spotify_account: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replays_default_to_the_recording_folder() {
        let rec = RecordingSettings { directory: PathBuf::from("/videos"), ..Default::default() };
        let mut rb = ReplayBufferSettings::default();
        assert_eq!(rb.save_dir(&rec), PathBuf::from("/videos"));
        rb.directory = Some(PathBuf::from("/clips"));
        assert_eq!(rb.save_dir(&rec), PathBuf::from("/clips"));
        // Settings saved before this option existed still load.
        let old: ReplayBufferSettings = serde_json::from_str(r#"{"enabled":true,"max_seconds":60}"#).unwrap();
        assert_eq!(old.directory, None);
    }
}
