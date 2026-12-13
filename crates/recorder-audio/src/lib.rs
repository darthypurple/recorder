//! Audio capture, mixing and monitoring for Recorder.
//!
//! * Microphones / line-in: cpal (ALSA on Linux, WASAPI on Windows), or
//!   PipeWire/Pulse nodes via `pw-cat --record` / `ffmpeg -f pulse` on Linux.
//! * Desktop audio: on Linux the monitor of an output sink (`pw-cat --record` with
//!   `stream.capture.sink=true`, falling back to `ffmpeg -f pulse
//!   -i <sink>.monitor`); on Windows WASAPI loopback through cpal.
//! * Media files: `ffmpeg -re ... -f f32le -`.
//! * Application audio: on Linux the application's PipeWire playback stream
//!   node(s) via `pw-cat --record --target <serial>`; on Windows WASAPI process
//!   loopback (`wasapi` crate).
//!
//! Every source converts to the engine `AudioFormat` and buffers into a
//! lock-free ring that `AudioSource::drain` empties without blocking.

mod cpal_io;
mod denoise;
mod dsp;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod linux_app;
mod mixer;
mod process;
mod ring;
#[cfg(windows)]
mod windows_app;

use std::path::Path;

use recorder_core::{AudioFormat, AudioSource, DeviceInfo, SourceConfig, SourceKind};

pub use dsp::{db_to_linear, linear_to_db};
pub use mixer::{MixOutput, Mixer};

/// Selectable capture devices for `SourceKind::AudioInput`.
pub fn list_input_devices() -> Vec<DeviceInfo> {
    #[cfg(target_os = "linux")]
    if let Some(l) = linux::list_sources() {
        return l;
    }
    cpal_io::list_cpal_inputs()
}

/// Selectable outputs for `SourceKind::AudioOutput` (desktop audio) and for
/// `Mixer::set_monitor_device`.
pub fn list_output_devices() -> Vec<DeviceInfo> {
    #[cfg(target_os = "linux")]
    if let Some(l) = linux::list_sinks() {
        return l;
    }
    cpal_io::list_cpal_outputs()
}

/// Applications currently producing audio, for `SourceKind::ApplicationAudio`.
/// Ids are stable across stream/application restarts: Linux
/// `pw-app:<application.process.binary or application.name>`, Windows
/// `exe:<name.exe>`. Empty where unsupported (no PipeWire, macOS).
pub fn list_applications() -> Vec<DeviceInfo> {
    #[cfg(target_os = "linux")]
    {
        linux_app::list_applications()
    }
    #[cfg(windows)]
    {
        windows_app::list_applications()
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        Vec::new()
    }
}

/// First application whose id or name contains `needle` (case-insensitive),
/// e.g. "spotify", "chrome", "firefox".
pub fn find_application(needle: &str) -> Option<DeviceInfo> {
    find_in(list_applications(), needle)
}

fn find_in(apps: Vec<DeviceInfo>, needle: &str) -> Option<DeviceInfo> {
    let n = needle.trim().to_lowercase();
    if n.is_empty() {
        return None;
    }
    apps.into_iter().find(|a| a.id.to_lowercase().contains(&n) || a.name.to_lowercase().contains(&n))
}

/// Create a live audio source for `AudioInput` / `AudioOutput` /
/// `ApplicationAudio` kinds; `Ok(None)` for everything else (media files:
/// `create_media_audio_source`).
///
/// Application audio never fails just because the application is not playing:
/// it delivers nothing (the mixer pads silence) until the app produces audio,
/// and re-attaches when the app restarts. With `app: None` it stays silent.
pub fn create_audio_source(cfg: &SourceConfig, fmt: AudioFormat) -> anyhow::Result<Option<Box<dyn AudioSource>>> {
    let fmt = sanitize(fmt);
    match &cfg.kind {
        SourceKind::AudioInput { device } => create_input(device.as_deref(), fmt).map(Some),
        SourceKind::AudioOutput { device } => create_desktop(device.as_deref(), fmt).map(Some),
        SourceKind::ApplicationAudio { app } => create_app(app.as_deref(), fmt).map(Some),
        _ => Ok(None),
    }
}

/// Produces no samples; the mixer pads it with silence.
struct NullSource(AudioFormat);

impl AudioSource for NullSource {
    fn drain(&mut self, _out: &mut Vec<f32>) {}
    fn format(&self) -> AudioFormat {
        self.0
    }
}

fn create_app(app: Option<&str>, fmt: AudioFormat) -> anyhow::Result<Box<dyn AudioSource>> {
    let Some(app) = app.map(str::trim).filter(|a| !a.is_empty()) else {
        return Ok(Box::new(NullSource(fmt)));
    };
    #[cfg(target_os = "linux")]
    {
        linux_app::app_capture(app, fmt)
    }
    #[cfg(windows)]
    {
        windows_app::app_capture(app, fmt)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        log::warn!("application audio capture is not supported on this platform ({app})");
        Ok(Box::new(NullSource(fmt)))
    }
}

/// Audio track of a media file, decoded in real time by ffmpeg.
pub fn create_media_audio_source(path: &Path, looping: bool, fmt: AudioFormat) -> anyhow::Result<Box<dyn AudioSource>> {
    process::media_file_source(path, looping, sanitize(fmt))
}

fn sanitize(fmt: AudioFormat) -> AudioFormat {
    AudioFormat { sample_rate: fmt.sample_rate.max(1), channels: fmt.channels.max(1) }
}

fn create_input(device: Option<&str>, fmt: AudioFormat) -> anyhow::Result<Box<dyn AudioSource>> {
    #[cfg(target_os = "linux")]
    {
        if let Some(d) = device {
            if d.starts_with(linux::PW_PREFIX) || d.starts_with(linux::PA_PREFIX) {
                return linux::source_capture(Some(d), fmt);
            }
        }
        if device.is_none() {
            return match cpal_io::find_device(None, false).and_then(|d| cpal_io::cpal_input_source(&d, false, fmt)) {
                Ok(s) => Ok(s),
                Err(e) => {
                    log::warn!("default ALSA input failed ({e:#}); trying PipeWire/Pulse");
                    linux::source_capture(None, fmt)
                }
            };
        }
    }
    let dev = cpal_io::find_device(device, false)?;
    cpal_io::cpal_input_source(&dev, false, fmt)
}

fn create_desktop(device: Option<&str>, fmt: AudioFormat) -> anyhow::Result<Box<dyn AudioSource>> {
    #[cfg(target_os = "linux")]
    {
        let is_pw = device.is_none_or(|d| d.starts_with(linux::PW_PREFIX) || d.starts_with(linux::PA_PREFIX));
        if is_pw {
            return linux::desktop_capture(device, fmt);
        }
        // Some other ALSA device id (e.g. snd-aloop): capture it as an input.
        let dev = cpal_io::find_device(device, false)?;
        cpal_io::cpal_input_source(&dev, false, fmt)
    }
    #[cfg(not(target_os = "linux"))]
    {
        // WASAPI: an input stream on an output device is a loopback capture.
        let dev = cpal_io::find_device(device, true)?;
        cpal_io::cpal_input_source(&dev, true, fmt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use recorder_core::SourceId;
    use std::time::Duration;

    #[test]
    fn non_audio_kinds_return_none() {
        let cfg = SourceConfig {
            id: SourceId::new(),
            name: "c".into(),
            kind: SourceKind::Color { rgba: [0; 4], width: 1, height: 1 },
        };
        assert!(create_audio_source(&cfg, AudioFormat::default()).unwrap().is_none());
    }

    #[test]
    fn find_application_matches_id_or_name() {
        let apps = vec![
            DeviceInfo { id: "pw-app:chrome".into(), name: "Google Chrome".into() },
            DeviceInfo { id: "pw-app:spotify".into(), name: "Spotify".into() },
        ];
        assert_eq!(find_in(apps.clone(), "SPOT").unwrap().id, "pw-app:spotify");
        assert_eq!(find_in(apps.clone(), "google").unwrap().id, "pw-app:chrome");
        assert_eq!(find_in(apps.clone(), "chrome").unwrap().id, "pw-app:chrome");
        assert!(find_in(apps.clone(), "firefox").is_none());
        assert!(find_in(apps, " ").is_none());
    }

    #[test]
    fn unset_application_is_silent_not_an_error() {
        let cfg = SourceConfig { id: SourceId::new(), name: "a".into(), kind: SourceKind::ApplicationAudio { app: None } };
        let mut src = create_audio_source(&cfg, AudioFormat::default()).unwrap().unwrap();
        let mut out = Vec::new();
        src.drain(&mut out);
        assert!(out.is_empty());
    }

    /// Decode a generated sine file through ffmpeg in real time.
    #[test]
    fn media_source_decodes() {
        let Some(ffmpeg) = process::find_program("ffmpeg") else {
            eprintln!("ffmpeg not on PATH, skipping");
            return;
        };
        let dir = std::env::temp_dir().join(format!("recorder-audio-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("sine.wav");
        let ok = std::process::Command::new(ffmpeg)
            .args(["-y", "-loglevel", "error", "-f", "lavfi", "-i", "sine=frequency=440:duration=1:sample_rate=44100"])
            .arg(&wav)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(ok, "ffmpeg failed to make test file");
        let fmt = AudioFormat::default();
        let mut src = create_media_audio_source(&wav, true, fmt).unwrap();
        assert_eq!(src.format(), fmt);
        std::thread::sleep(Duration::from_millis(500));
        let mut out = Vec::new();
        src.drain(&mut out);
        assert_eq!(out.len() % 2, 0);
        assert!(out.len() > 48_000 / 10, "only {} samples", out.len());
        let peak = out.iter().fold(0f32, |m, v| m.max(v.abs()));
        assert!(peak > 0.05, "silent output");
        drop(src);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(create_media_audio_source(&dir.join("missing.wav"), false, fmt).is_err());
    }

    /// Requires real hardware / a running sound server: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn live_capture_smoke() {
        let fmt = AudioFormat::default();
        println!("inputs: {:?}", list_input_devices());
        println!("outputs: {:?}", list_output_devices());
        for kind in [SourceKind::AudioOutput { device: None }, SourceKind::AudioInput { device: None }] {
            let cfg = SourceConfig { id: SourceId::new(), name: "t".into(), kind: kind.clone() };
            let mut src = create_audio_source(&cfg, fmt).unwrap().unwrap();
            std::thread::sleep(Duration::from_millis(500));
            let mut out = Vec::new();
            src.drain(&mut out);
            let peak = out.iter().fold(0f32, |m, v| m.max(v.abs()));
            println!("{kind:?}: {} frames in 500ms, peak {peak:.4}", out.len() / 2);
            assert!(out.len() / 2 > 48_000 / 4);
        }
        for d in list_output_devices().into_iter().chain(list_input_devices()).take(6) {
            let kind = if list_output_devices().contains(&d) {
                SourceKind::AudioOutput { device: Some(d.id.clone()) }
            } else {
                SourceKind::AudioInput { device: Some(d.id.clone()) }
            };
            let cfg = SourceConfig { id: SourceId::new(), name: "t".into(), kind };
            match create_audio_source(&cfg, fmt) {
                Ok(Some(mut s)) => {
                    std::thread::sleep(Duration::from_millis(300));
                    let mut out = Vec::new();
                    s.drain(&mut out);
                    let peak = out.iter().fold(0f32, |m, v| m.max(v.abs()));
                    println!("{} ({}): {} frames, peak {peak:.4}", d.name, d.id, out.len() / 2);
                }
                other => println!("{} ({}): failed {:?}", d.name, d.id, other.err()),
            }
        }
    }
}

#[cfg(test)]
mod live_mixer_tests {
    use super::*;
    use recorder_core::{MixerChannel, SourceId};
    use std::time::Duration;

    struct Silence(AudioFormat);
    impl AudioSource for Silence {
        fn drain(&mut self, out: &mut Vec<f32>) {
            out.extend(std::iter::repeat_n(0.0, 480 * self.0.channels as usize));
        }
        fn format(&self) -> AudioFormat {
            self.0
        }
    }

    /// Opens monitoring outputs (plays silence). `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn live_monitor_smoke() {
        let fmt = AudioFormat::default();
        let mut devices: Vec<Option<String>> = vec![None];
        devices.extend(list_output_devices().into_iter().map(|d| Some(d.id)));
        for dev in devices {
            let mut m = Mixer::new(fmt);
            let id = SourceId::new();
            m.add_source(id, Box::new(Silence(fmt)));
            let mut ch = MixerChannel::new(id);
            ch.monitor = true;
            m.set_channel(&ch);
            let r = m.set_monitor_device(dev.clone());
            for i in 0..30 {
                m.mix(480, Duration::from_millis(i * 10));
                std::thread::sleep(Duration::from_millis(10));
            }
            println!("monitor {dev:?}: {:?}", r.err());
        }
    }
}
