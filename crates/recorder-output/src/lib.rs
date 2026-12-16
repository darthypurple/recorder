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

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use parking_lot::Mutex;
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

/// Where an output's picture comes from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VideoInput {
    /// Frames delivered with `push_video` (the compositor's picture).
    #[default]
    Frames,
    /// ffmpeg captures a whole monitor itself on the graphics card (Windows Desktop
    /// Duplication) and hands it straight to NVENC, so the picture never passes
    /// through the CPU. NVENC recordings and replay buffers only, and the canvas
    /// must be the monitor's size; a smaller output size is resized on the
    /// graphics card (check [`desktop_resize_works`]). `output_index` is the monitor's output on the
    /// default graphics adapter (see `recorder_capture::gpu_output`). Check
    /// [`desktop_capture_works`] first.
    /// `monitor` is that monitor's Windows handle (HMONITOR), used when Windows
    /// Graphics Capture records it at a smaller size; 0 when unknown.
    Desktop { output_index: u32, monitor: u64, show_cursor: bool },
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
    /// Where the picture comes from.
    pub video_input: VideoInput,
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

/// What an output's ffmpeg is told to do, minus where it writes: enough to start
/// it again for the next part of a paused GPU-captured recording.
struct Plan {
    cfg: OutputConfig,
    codec: &'static str,
    names: Vec<String>,
    mp4_like: bool,
}

impl Plan {
    fn new(cfg: OutputConfig) -> Result<Self> {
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
        if cfg.video_input != VideoInput::Frames {
            if !codec.ends_with("_nvenc") {
                bail!("GPU screen capture needs an NVENC encoder, not {codec}");
            }
            if !matches!(cfg.target, OutputTarget::File(_)) {
                bail!("GPU screen capture is for recordings only");
            }
        }
        Ok(Self { cfg, codec, names, mp4_like })
    }

    fn desktop(&self) -> bool {
        self.cfg.video_input != VideoInput::Frames
    }

    fn frames(&self) -> args::Frames {
        args::Frames::choose(&self.cfg.video, &self.cfg.video_input)
    }

    /// Start ffmpeg writing to `file` (or to the stream URL).
    fn spawn(&self, file: Option<&Path>) -> Result<Pipeline> {
        let cfg = &self.cfg;
        let codec = self.codec;
        let (purpose, muxer, dest) = match (&cfg.target, file) {
            (OutputTarget::File(_), Some(path)) => {
                if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
                    std::fs::create_dir_all(dir)?;
                }
                (Purpose::Record, args::file_muxer_args(cfg.container, codec), path.to_string_lossy().into_owned())
            }
            (OutputTarget::File(path), None) => return self.spawn(Some(path)),
            (OutputTarget::Stream { url }, _) => {
                if url.trim().is_empty() {
                    bail!("stream URL is empty");
                }
                (Purpose::Stream, args::stream_muxer_args(url), url.clone())
            }
        };
        let frames = self.frames();
        Pipeline::spawn(&cfg.video, cfg.audio, self.names.len(), frames.desktop(), |audio_urls| {
            let mut a = args::input_args(&cfg.video, &cfg.video_input, frames, cfg.audio, codec, audio_urls);
            a.extend(args::video_args(&cfg.encoder, codec, cfg.video.fps, purpose, frames));
            a.extend(args::audio_args(&cfg.encoder));
            a.extend(args::audio_track_metadata_args(&self.names, self.mp4_like));
            a.extend(muxer);
            a.push(dest);
            a
        })
    }
}

/// A recording whose picture ffmpeg captures itself. ffmpeg cannot pause its
/// capture, so pausing ends the current part and resuming starts a new one; the
/// parts are joined into one file when the recording stops.
struct Parts {
    plan: Plan,
    /// The finished recording. Also the first part's file.
    path: PathBuf,
    /// Part files in order.
    files: Vec<PathBuf>,
    /// None while paused.
    current: Option<Pipeline>,
    /// Parts still being finalized in the background.
    finishing: Vec<JoinHandle<Result<()>>>,
    /// Totals of the finished parts.
    done: OutputStats,
    /// A new part could not start.
    error: Option<String>,
}

impl Parts {
    fn pause(&mut self, paused: bool) {
        if paused {
            if let Some(mut pipe) = self.current.take() {
                let st = pipe.stats();
                self.done.duration += st.duration;
                self.done.frames += st.frames;
                self.done.bytes += st.bytes;
                // Finalizing takes a moment; don't hold up the caller (the engine's
                // audio and video threads wait on it).
                self.finishing.push(std::thread::spawn(move || pipe.finish()));
            }
        } else if self.current.is_none() && self.error.is_none() {
            let file = part_path(&self.path, self.files.len() + 1);
            match self.plan.spawn(Some(&file)) {
                Ok(pipe) => {
                    self.current = Some(pipe);
                    self.files.push(file);
                }
                Err(e) => self.error = Some(format!("could not resume recording: {e:#}")),
            }
        }
    }

    fn stats(&self) -> OutputStats {
        let mut s = match &self.current {
            Some(p) => p.stats(),
            None => OutputStats::default(),
        };
        s.duration += self.done.duration;
        s.frames += self.done.frames;
        s.bytes += self.done.bytes;
        if s.error.is_none() {
            s.error.clone_from(&self.error);
        }
        s
    }

    fn finish(mut self) -> Result<()> {
        let mut result = match self.current.take() {
            Some(mut p) => p.finish(),
            None => Ok(()),
        };
        for h in self.finishing.drain(..) {
            let r = h.join().unwrap_or_else(|_| Err(anyhow::anyhow!("finishing a part panicked")));
            if result.is_ok() {
                result = r;
            }
        }
        if let Some(e) = self.error.take() {
            log::warn!("{e}");
        }
        if self.files.len() > 1 {
            // The first part was written under the final name; move it aside and join.
            let first = part_path(&self.path, 1);
            std::fs::rename(&self.path, &first).with_context(|| format!("renaming {}", self.path.display()))?;
            self.files[0] = first;
            join_parts(&self.plan, &self.files, &self.path)?;
            for f in &self.files {
                let _ = std::fs::remove_file(f);
            }
        }
        result
    }
}

/// `clip.mkv` → `clip.part2.mkv`.
fn part_path(path: &Path, n: usize) -> PathBuf {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let name = match path.extension() {
        Some(ext) => format!("{stem}.part{n}.{}", ext.to_string_lossy()),
        None => format!("{stem}.part{n}"),
    };
    path.with_file_name(name)
}

/// Join recorded parts into `dest` without re-encoding. On failure the parts
/// are kept.
fn join_parts(plan: &Plan, parts: &[PathBuf], dest: &Path) -> Result<()> {
    let list = dest.with_extension("parts.txt");
    let text: String = parts
        .iter()
        .map(|p| format!("file '{}'\n", p.to_string_lossy().replace('\\', "/").replace('\'', "'\\''")))
        .collect();
    std::fs::write(&list, text).with_context(|| format!("writing {}", list.display()))?;
    let out = pipeline::ffmpeg_command()
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y", "-f", "concat", "-safe", "0", "-i"])
        .arg(&list)
        .args(["-map", "0", "-c", "copy"])
        .args(args::audio_track_metadata_args(&plan.names, plan.mp4_like))
        .args(args::file_muxer_args(plan.cfg.container, plan.codec))
        .arg(dest)
        .stdin(std::process::Stdio::null())
        .output()
        .context("failed to start ffmpeg to join the recording's parts")?;
    let _ = std::fs::remove_file(&list);
    if !out.status.success() {
        bail!(
            "joining the recording's parts failed; they are kept next to it\n{}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

enum Running {
    Frames(Pipeline),
    Desktop(Box<Mutex<Parts>>),
}

/// One running ffmpeg encoder (recording or stream).
pub struct Output {
    running: Running,
    /// An MP4/MOV recording to turn into a seekable file once it is stopped.
    seekable: Option<Seekable>,
}

/// A recorded MP4/MOV file. It is written fragmented, so a crash still leaves
/// a playable file; but fragments carry no index of the whole video, and many
/// players (Windows' own among them) then can't skip through it. Once the
/// recording is stopped it is copied, without re-encoding, into an ordinary
/// file with its index at the front.
struct Seekable {
    path: PathBuf,
    container: Container,
    codec: &'static str,
}

impl Seekable {
    fn finalize(&self) -> Result<()> {
        let ext = self.path.extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default();
        let tmp = self.path.with_extension(format!("indexing.{ext}"));
        let fmt = if self.container == Container::Mov { "mov" } else { "mp4" };
        let mut cmd = pipeline::ffmpeg_command();
        cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y", "-i"])
            .arg(&self.path)
            .args(["-map", "0", "-c", "copy", "-map_metadata", "0", "-movflags", "+faststart"]);
        if self.codec.starts_with("hevc") || self.codec == "libx265" {
            cmd.args(["-tag:v", "hvc1"]);
        }
        let out = cmd
            .args(["-f", fmt])
            .arg(&tmp)
            .stdin(std::process::Stdio::null())
            .output()
            .context("failed to start ffmpeg to index the recording")?;
        if !out.status.success() {
            let _ = std::fs::remove_file(&tmp);
            bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
        }
        std::fs::rename(&tmp, &self.path).with_context(|| format!("replacing {}", self.path.display()))
    }
}

impl Output {
    pub fn start(cfg: OutputConfig) -> Result<Output> {
        let plan = Plan::new(cfg)?;
        let pipe = plan.spawn(None)?;
        let seekable = match &plan.cfg.target {
            OutputTarget::File(path) if matches!(plan.cfg.container, Container::Mp4 | Container::Mov) => Some(Seekable {
                path: path.clone(),
                container: plan.cfg.container,
                codec: plan.codec,
            }),
            _ => None,
        };
        let running = match &plan.cfg.target {
            OutputTarget::File(path) if plan.desktop() => Running::Desktop(Box::new(Mutex::new(Parts {
                path: path.clone(),
                files: vec![path.clone()],
                current: Some(pipe),
                finishing: Vec::new(),
                done: OutputStats::default(),
                error: None,
                plan,
            }))),
            _ => Running::Frames(pipe),
        };
        Ok(Output { running, seekable })
    }

    /// Whether this output takes frames from `push_video` (false when ffmpeg
    /// captures the screen itself).
    pub fn wants_frames(&self) -> bool {
        matches!(self.running, Running::Frames(_))
    }

    /// Queue a frame (must be `output_width × output_height`). Never blocks; drops when behind.
    /// Ignored when ffmpeg captures the screen itself.
    pub fn push_video(&self, frame: &VideoFrame) {
        if let Running::Frames(p) = &self.running {
            p.push_video(frame);
        }
    }

    /// Queue mixer audio for track 0 (the full mix). Never blocks.
    pub fn push_audio(&self, buf: &AudioBuffer) {
        self.push_audio_track(0, buf);
    }

    /// Queue audio for track `track` (0 = the mix, then one per
    /// [`OutputConfig::audio_tracks`] entry). Never blocks; ignored for
    /// tracks the output does not have.
    pub fn push_audio_track(&self, track: usize, buf: &AudioBuffer) {
        match &self.running {
            Running::Frames(p) => p.push_audio(track, buf),
            Running::Desktop(parts) => {
                if let Some(p) = &parts.lock().current {
                    p.push_audio(track, buf);
                }
            }
        }
    }

    /// Pause/resume: paused time is cut out of the recording.
    pub fn pause(&self, paused: bool) {
        match &self.running {
            Running::Frames(p) => p.pause(paused),
            Running::Desktop(parts) => parts.lock().pause(paused),
        }
    }

    pub fn stats(&self) -> OutputStats {
        match &self.running {
            Running::Frames(p) => p.stats(),
            Running::Desktop(parts) => parts.lock().stats(),
        }
    }

    /// Stop and finalize. Blocks until ffmpeg exits (up to a timeout, then kills it).
    /// Returns an error containing ffmpeg's last messages if it failed.
    pub fn stop(self) -> Result<()> {
        match self.running {
            Running::Frames(mut p) => p.finish(),
            Running::Desktop(parts) => parts.into_inner().finish(),
        }?;
        if let Some(s) = &self.seekable {
            // The fragmented file plays as it is: keep it if indexing fails.
            match s.finalize() {
                Ok(()) => log::info!("indexed {} for seeking", s.path.display()),
                Err(e) => log::warn!("could not index {} for seeking; it plays, but may not skip: {e:#}", s.path.display()),
            }
        }
        Ok(())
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
        .args(args::video_args(&settings, codec, 30, Purpose::Record, args::Frames::Piped))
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

/// Whether ffmpeg can capture the screen on the graphics card and hand it
/// straight to NVENC ([`VideoInput::Desktop`]). Tested once with a short
/// capture; call early from a background thread so the first recording does
/// not wait for it.
pub fn desktop_capture_works() -> bool {
    static WORKS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *WORKS.get_or_init(|| {
        if !cfg!(windows) || !ffmpeg_has("h264_nvenc") {
            return false;
        }
        let mut cmd = pipeline::ffmpeg_command();
        cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-f", "lavfi", "-i"])
            .arg(args::desktop_capture_source(0, 30, false))
            .args(["-frames:v", "3"])
            .args(args::DESKTOP_NVENC_ARGS)
            .args(["-c:v", "h264_nvenc", "-f", "null", "-"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let works = run_with_timeout(cmd, Duration::from_secs(10));
        log::info!("GPU screen capture for NVENC {}", if works { "available" } else { "unavailable" });
        works
    })
}

/// Whether a recording smaller than the screen can still be captured and
/// shrunk on the graphics card: with Windows Graphics Capture
/// ([`wgc_resize_works`]), else with CUDA. Tested once, like
/// [`desktop_capture_works`].
pub fn desktop_resize_works() -> bool {
    wgc_resize_works() || cuda_resize_works()
}

/// Whether ffmpeg's Windows Graphics Capture (`gfxcapture`) can capture the
/// screen resized and hand it to NVENC. It takes less from a game than any
/// other way here (Windows resizes the picture as it captures it).
pub fn wgc_resize_works() -> bool {
    static WORKS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *WORKS.get_or_init(|| {
        if !cfg!(windows) || !ffmpeg_has("h264_nvenc") {
            return false;
        }
        let mut cmd = pipeline::ffmpeg_command();
        cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-f", "lavfi", "-i"])
            .arg(args::wgc_capture_source(0, 0, 30, false, 640, 360))
            .args(["-frames:v", "3", "-vf"])
            .arg(args::wgc_filter(30))
            .args(["-c:v", "h264_nvenc", "-f", "null", "-"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let works = run_with_timeout(cmd, Duration::from_secs(10));
        log::info!("Windows Graphics Capture at a smaller size {}", if works { "available" } else { "unavailable" });
        works
    })
}

/// Whether the DXGI screen capture can be shrunk with CUDA instead.
fn cuda_resize_works() -> bool {
    static WORKS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *WORKS.get_or_init(|| {
        if !desktop_capture_works() {
            return false;
        }
        let mut cmd = pipeline::ffmpeg_command();
        cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin"])
            .args(args::desktop_resize_device_args())
            .args(["-f", "lavfi", "-i"])
            .arg(args::desktop_capture_source(0, 30, false))
            .args(["-frames:v", "3", "-vf"])
            .arg(args::desktop_resize_filter(640, 360))
            .args(["-c:v", "h264_nvenc", "-f", "null", "-"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let works = run_with_timeout(cmd, Duration::from_secs(10));
        log::info!("GPU screen capture at a smaller size {}", if works { "available (CUDA)" } else { "unavailable" });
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
            gpu_capture: true,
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
