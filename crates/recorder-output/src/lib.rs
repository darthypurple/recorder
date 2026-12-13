//! Recording, streaming and replay-buffer outputs for Recorder.
//!
//! Every output drives an `ffmpeg` subprocess (no ffmpeg bindings): raw RGBA video is
//! written to ffmpeg's stdin and interleaved f32le audio (one or more tracks, see
//! [`OutputConfig::audio_tracks`]) is sent over localhost TCP sockets,
//! so the same code works on Linux and Windows. `ffmpeg` (or `ffmpeg.exe`) must be
//! on `PATH`; set `RECORDER_FFMPEG` to override the binary.
//!
//! The engine is expected to deliver constant-frame-rate video (`push_video` once per
//! tick) and continuous audio (`push_audio` from the mixer). Frames are re-timed by their
//! PTS: if frames get dropped because the encoder falls behind, the previous frame is
//! repeated so audio and video stay in sync.

mod args;
mod pipeline;
mod replay;

use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::Result;
use recorder_core::{
    AudioBuffer, AudioFormat, Container, EncoderSettings, RecordingSettings, VideoEncoder, VideoFrame,
    VideoSettings,
};

use args::Purpose;
use pipeline::Pipeline;
pub use replay::ReplayBuffer;

/// Where an [`Output`] writes to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutputTarget {
    /// A file; the muxer is chosen from [`OutputConfig::container`].
    File(PathBuf),
    /// A full stream URL. For RTMP services this is `server + "/" + stream_key`
    /// (see [`stream_services`]; the app combines them). `rtmp(s)://` is muxed as FLV,
    /// anything else (e.g. `srt://`) as MPEG-TS.
    Stream { url: String },
}

#[derive(Clone, Debug)]
pub struct OutputConfig {
    pub target: OutputTarget,
    /// Ignored for streams.
    pub container: Container,
    pub encoder: EncoderSettings,
    /// `output_width × output_height @ fps` is what `push_video` must deliver.
    pub video: VideoSettings,
    pub audio: AudioFormat,
    /// Names of the audio tracks, in order; track 0 is the full mix. Empty => a single
    /// unnamed track (fed by `push_audio`). Each name becomes the track's title (and
    /// `handler_name` in MP4/MOV); track 0 is the default track. FLV (RTMP streams and
    /// `.flv` files) can carry only one audio track, so only track 0 is kept there.
    pub audio_tracks: Vec<String>,
}

/// Live statistics of an output.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OutputStats {
    /// Media time written so far (excludes paused time).
    pub duration: Duration,
    /// Video frames delivered to the encoder (including repeats that fill gaps).
    pub frames: u64,
    /// Video frames dropped because the encoder could not keep up (or had the wrong size).
    pub dropped: u64,
    /// Output bitrate reported by ffmpeg.
    pub bitrate_kbps: f64,
    /// Bytes written by ffmpeg.
    pub bytes: u64,
    /// Set when ffmpeg died unexpectedly (e.g. stream disconnected); includes its last messages.
    pub error: Option<String>,
    /// Last lines ffmpeg printed to stderr (warnings/errors), newline separated.
    pub stderr_tail: String,
}

/// One running ffmpeg encoder (recording or stream).
pub struct Output {
    pipe: Pipeline,
}

impl Output {
    pub fn start(cfg: OutputConfig) -> Result<Output> {
        let codec = resolve_codec(cfg.encoder.encoder)?;
        let flv = match &cfg.target {
            OutputTarget::File(_) => cfg.container == Container::Flv,
            OutputTarget::Stream { url } => args::stream_muxer_args(url).ends_with(&["flv".to_string()]),
        };
        let mp4_like = matches!(cfg.target, OutputTarget::File(_)) && matches!(cfg.container, Container::Mp4 | Container::Mov);
        let mut names = cfg.audio_tracks.clone();
        if flv && names.len() > 1 {
            log::info!("FLV carries one audio track; recording only \"{}\"", names[0]);
            names.truncate(1);
        }
        let (purpose, muxer, dest) = match &cfg.target {
            OutputTarget::File(path) => {
                if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
                    std::fs::create_dir_all(dir)?;
                }
                (Purpose::Record, args::file_muxer_args(cfg.container, codec), path.to_string_lossy().into_owned())
            }
            OutputTarget::Stream { url } => {
                if url.trim().is_empty() {
                    anyhow::bail!("stream URL is empty");
                }
                (Purpose::Stream, args::stream_muxer_args(url), url.clone())
            }
        };
        let pipe = Pipeline::spawn(&cfg.video, cfg.audio, names.len(), |audio_urls| {
            let mut a = args::input_args(&cfg.video, cfg.audio, codec, audio_urls);
            a.extend(args::video_args(&cfg.encoder, codec, cfg.video.fps, purpose));
            a.extend(args::audio_args(&cfg.encoder));
            a.extend(args::audio_track_metadata_args(&names, mp4_like));
            a.extend(muxer);
            a.push(dest);
            a
        })?;
        Ok(Output { pipe })
    }

    /// Queue a frame (must be `output_width × output_height`). Never blocks; drops when behind.
    pub fn push_video(&self, frame: &VideoFrame) {
        self.pipe.push_video(frame);
    }

    /// Queue audio for track 0 (the mix) in the configured format. Never blocks.
    pub fn push_audio(&self, buf: &AudioBuffer) {
        self.pipe.push_audio(0, buf);
    }

    /// Queue audio for track `track` (index into [`OutputConfig::audio_tracks`]).
    /// Out-of-range tracks (including tracks dropped for FLV) are ignored. Every track
    /// should receive the same amount of audio; a track that stops receiving audio
    /// while others continue is padded with silence. Never blocks.
    pub fn push_audio_track(&self, track: usize, buf: &AudioBuffer) {
        self.pipe.push_audio(track, buf);
    }

    /// While paused, pushes are discarded and the paused interval is cut from the output.
    pub fn pause(&self, paused: bool) {
        self.pipe.pause(paused);
    }

    pub fn stats(&self) -> OutputStats {
        self.pipe.stats()
    }

    /// Flush queued data, let ffmpeg finalize the file and wait for it (killed after 15 s).
    /// Returns an error containing ffmpeg's last messages if it failed.
    pub fn stop(mut self) -> Result<()> {
        self.pipe.finish()
    }
}

/// Expand `settings.filename_format` (strftime) into a full path in `settings.directory`
/// with the container's extension. Creates the directory and never returns an existing
/// file: " (2)", " (3)", ... is appended on collision.
pub fn recording_path(settings: &RecordingSettings) -> PathBuf {
    use std::fmt::Write;
    let now = chrono::Local::now();
    let mut name = String::new();
    let fmt = if settings.filename_format.trim().is_empty() { "%Y-%m-%d %H-%M-%S" } else { &settings.filename_format };
    if write!(name, "{}", now.format(fmt)).is_err() {
        name.clear();
        let _ = write!(name, "{}", now.format("%Y-%m-%d %H-%M-%S"));
    }
    let name: String = name
        .chars()
        .map(|c| if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') { '-' } else { c })
        .collect();
    let name = if name.trim().is_empty() { "recording".to_string() } else { name.trim().to_string() };
    let ext = settings.container.extension();
    let _ = std::fs::create_dir_all(&settings.directory);
    let mut path = settings.directory.join(format!("{name}.{ext}"));
    let mut n = 2;
    while path.exists() {
        path = settings.directory.join(format!("{name} ({n}).{ext}"));
        n += 1;
    }
    path
}

/// Built-in streaming services as `(name, server)`. The stream URL is
/// `server + "/" + stream_key` (the app combines them). "Custom" has an empty server.
pub fn stream_services() -> Vec<(&'static str, &'static str)> {
    vec![
        ("Twitch", "rtmp://live.twitch.tv/app"),
        ("YouTube", "rtmp://a.rtmp.youtube.com/live2"),
        ("Kick", "rtmps://fa723fc1b171.global-contribute.live-video.net/app"),
        ("Facebook", "rtmps://live-api-s.facebook.com:443/rtmp"),
        ("Custom", ""),
    ]
}

fn ffmpeg_encoders() -> &'static [String] {
    static ENCODERS: OnceLock<Vec<String>> = OnceLock::new();
    ENCODERS.get_or_init(|| {
        let out = match pipeline::ffmpeg_command().args(["-hide_banner", "-encoders"]).output() {
            Ok(o) => o,
            Err(e) => {
                log::warn!("could not run ffmpeg -encoders: {e}");
                return Vec::new();
            }
        };
        parse_encoders(&String::from_utf8_lossy(&out.stdout))
    })
}

fn parse_encoders(text: &str) -> Vec<String> {
    text.lines()
        .skip_while(|l| !l.trim_start().starts_with("---"))
        .skip(1)
        .filter_map(|l| l.split_whitespace().nth(1).map(str::to_string))
        .collect()
}

fn ffmpeg_has(codec: &str) -> bool {
    ffmpeg_encoders().iter().any(|e| e == codec)
}

fn resolve_codec(enc: VideoEncoder) -> Result<&'static str> {
    args::resolve_codec(enc, cfg!(windows), ffmpeg_has)
}

/// GPU encoders worth trying for the default, best first. On Windows the VAAPI
/// entry maps to Intel QuickSync or AMD AMF (see `resolve_codec`).
const GPU_ENCODERS: [VideoEncoder; 2] = [VideoEncoder::NvencH264, VideoEncoder::VaapiH264];

/// Whether `enc` really encodes on this machine: a short test encode through
/// the same arguments a recording uses, not just "ffmpeg was built with it"
/// (NVENC is compiled into most ffmpeg builds whether or not there is an
/// NVIDIA GPU).
pub fn encoder_works(enc: VideoEncoder) -> bool {
    let Ok(codec) = resolve_codec(enc) else { return false };
    if !ffmpeg_has(codec) {
        return false;
    }
    let settings = EncoderSettings { encoder: enc, ..EncoderSettings::default() };
    let mut cmd = pipeline::ffmpeg_command();
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin"])
        .args(args::pre_input_args(codec))
        .args(["-f", "lavfi", "-i", "color=c=black:s=320x240:r=30", "-frames:v", "10"])
        .args(args::video_args(&settings, codec, 30, Purpose::Record))
        .args(["-f", "null", "-"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let Ok(mut child) = cmd.spawn() else { return false };
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// Whether NVENC recordings can have their colours converted on the graphics
/// card (CUDA upload + `scale_cuda`) instead of the CPU. Tested once with a
/// short encode; call early from a background thread so the first recording
/// does not wait for it. Off when there is no NVIDIA GPU, an older driver or
/// an ffmpeg without CUDA filters, and then recordings convert on the CPU as
/// before.
pub fn gpu_colour_conversion() -> bool {
    static WORKS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *WORKS.get_or_init(|| {
        if !ffmpeg_has("h264_nvenc") {
            return false;
        }
        let mut cmd = pipeline::ffmpeg_command();
        cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin"])
            .args(["-f", "lavfi", "-i", "color=c=black:s=320x240:r=30,format=rgba", "-frames:v", "3"])
            .args(args::nvenc_input_args(true))
            .args(["-c:v", "h264_nvenc", "-f", "null", "-"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let works = run_with_timeout(cmd, Duration::from_secs(10));
        log::info!("NVENC colour conversion on the {}", if works { "GPU (CUDA)" } else { "CPU" });
        works
    })
}

/// Runs `cmd` and reports success, killing it after `limit`.
fn run_with_timeout(mut cmd: std::process::Command, limit: Duration) -> bool {
    let Ok(mut child) = cmd.spawn() else { return false };
    let deadline = std::time::Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// The encoder new installs default to: the first GPU encoder that works
/// here (so recording barely affects games), else x264 on the CPU.
pub fn best_encoder() -> VideoEncoder {
    GPU_ENCODERS.into_iter().find(|e| encoder_works(*e)).unwrap_or(VideoEncoder::X264)
}

/// Whether ffmpeg lists the encoder (probed once). For hardware encoders this means
/// "compiled in", not necessarily "usable on this GPU". On Windows the VAAPI entries
/// report Intel QSV / AMD AMF availability, which they map to.
pub fn encoder_available(enc: VideoEncoder) -> bool {
    resolve_codec(enc).map(ffmpeg_has).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_encoder_list() {
        let txt = "Encoders:\n V..... = Video\n ------\n V....D libx264              libx264 H.264\n A....D aac   AAC\n";
        assert_eq!(parse_encoders(txt), ["libx264", "aac"]);
    }

    #[test]
    fn services() {
        let s = stream_services();
        assert_eq!(s[0], ("Twitch", "rtmp://live.twitch.tv/app"));
        assert!(s.iter().any(|(n, u)| *n == "Custom" && u.is_empty()));
    }

    #[test]
    fn recording_path_expands_and_dedups() {
        let dir = tempfile::tempdir().unwrap();
        let settings = RecordingSettings {
            directory: dir.path().join("sub"),
            container: Container::Mp4,
            filename_format: "rec %Y".into(),
            encoder: EncoderSettings::default(),
            separate_audio_tracks: true,
        };
        let p = recording_path(&settings);
        let year = chrono::Local::now().format("%Y").to_string();
        assert_eq!(p, dir.path().join("sub").join(format!("rec {year}.mp4")));
        assert!(dir.path().join("sub").is_dir());
        std::fs::write(&p, b"x").unwrap();
        let p2 = recording_path(&settings);
        assert_eq!(p2, dir.path().join("sub").join(format!("rec {year} (2).mp4")));

        // Invalid strftime falls back instead of panicking; separators are sanitized.
        let bad = RecordingSettings { filename_format: "%Q %D".into(), ..settings };
        let p3 = recording_path(&bad);
        assert_eq!(p3.parent().unwrap(), dir.path().join("sub"));
    }

    #[test]
    fn x264_is_available() {
        assert!(encoder_available(VideoEncoder::X264));
    }
}
