//! Replay buffer: ffmpeg continuously encodes into ~2 s MPEG-TS segments in a private
//! temp directory; old segments are pruned so only the last `max_seconds` (+ slack) are
//! kept. `save()` byte-concatenates the newest segments (TS is designed for that) and
//! remuxes them with `-c copy` into the requested container (chosen by file extension).

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use parking_lot::Mutex;
use recorder_core::{AudioBuffer, VideoFrame};

use crate::args::{self, Purpose};
use crate::pipeline::{ffmpeg_command, Pipeline};
use crate::{resolve_codec, OutputConfig, OutputStats};

const SEGMENT_SEC: u32 = 2;
const TS_PACKET: usize = 188;

pub struct ReplayBuffer {
    pipe: Pipeline,
    /// ffmpeg captures the screen itself; `push_video` is ignored.
    desktop: bool,
    dir: PathBuf,
    max_seconds: u32,
    /// Audio track names (MPEG-TS segments cannot store titles; applied on save).
    tracks: Vec<String>,
    /// Held while pruning or collecting segments so `save` never races a deletion.
    lock: Arc<Mutex<()>>,
    stop_flag: Arc<AtomicBool>,
    pruner: Option<JoinHandle<()>>,
}

fn list_segments(dir: &Path) -> Vec<PathBuf> {
    let mut segs: Vec<PathBuf> = fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("seg") && n.ends_with(".ts"))
                })
                .collect()
        })
        .unwrap_or_default();
    segs.sort(); // zero-padded names sort chronologically
    segs
}

impl ReplayBuffer {
    /// Start buffering. `cfg.target` and `cfg.container` are ignored.
    pub fn start(cfg: OutputConfig, max_seconds: u32) -> Result<Self> {
        let max_seconds = max_seconds.max(SEGMENT_SEC);
        let codec = resolve_codec(cfg.encoder.encoder)?;
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("recorder-replay-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let pattern = dir.join("seg%08d.ts").to_string_lossy().into_owned();

        let frames = args::Frames::choose(&cfg.video, &cfg.video_input);
        let desktop = frames.desktop();
        if desktop && !codec.ends_with("_nvenc") {
            let _ = fs::remove_dir_all(&dir);
            bail!("GPU screen capture needs an NVENC encoder, not {codec}");
        }
        let tracks = cfg.audio_tracks.clone();
        let pipe = Pipeline::spawn(&cfg.video, cfg.audio, tracks.len(), desktop, |audio_urls| {
            let mut a = args::input_args(&cfg.video, &cfg.video_input, frames, cfg.audio, codec, audio_urls);
            a.extend(args::video_args(&cfg.encoder, codec, cfg.video.fps, Purpose::Replay, frames));
            a.extend(args::audio_args(&cfg.encoder));
            a.extend(
                [
                    "-f",
                    "segment",
                    "-segment_time",
                    &SEGMENT_SEC.to_string(),
                    "-segment_format",
                    "mpegts",
                    "-reset_timestamps",
                    "0",
                ]
                .iter()
                .map(|s| s.to_string()),
            );
            a.push(pattern);
            a
        });
        let pipe = match pipe {
            Ok(p) => p,
            Err(e) => {
                let _ = fs::remove_dir_all(&dir);
                return Err(e);
            }
        };

        let lock = Arc::new(Mutex::new(()));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let keep = (max_seconds.div_ceil(SEGMENT_SEC) + 3) as usize;
        let pruner = {
            let (dir, lock, stop) = (dir.clone(), lock.clone(), stop_flag.clone());
            std::thread::Builder::new().name("replay-prune".into()).spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    {
                        let _g = lock.lock();
                        let segs = list_segments(&dir);
                        for old in segs.iter().take(segs.len().saturating_sub(keep)) {
                            let _ = fs::remove_file(old);
                        }
                    }
                    for _ in 0..10 {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            })?
        };

        Ok(Self { pipe, desktop, dir, max_seconds, tracks, lock, stop_flag, pruner: Some(pruner) })
    }

    /// Whether this buffer takes frames from `push_video` (false when ffmpeg
    /// captures the screen itself).
    pub fn wants_frames(&self) -> bool {
        !self.desktop
    }

    pub fn push_video(&self, f: &VideoFrame) {
        if !self.desktop {
            self.pipe.push_video(f);
        }
    }

    /// Queue audio for track 0 (the mix).
    pub fn push_audio(&self, b: &AudioBuffer) {
        self.pipe.push_audio(0, b);
    }

    /// Queue audio for track `track` (index into `OutputConfig::audio_tracks`);
    /// out-of-range tracks are ignored. See [`crate::Output::push_audio_track`].
    pub fn push_audio_track(&self, track: usize, b: &AudioBuffer) {
        self.pipe.push_audio(track, b);
    }

    pub fn stats(&self) -> OutputStats {
        self.pipe.stats()
    }

    /// Write the last ~`max_seconds` (rounded up to whole 2 s segments) to `path`.
    /// The container is chosen by ffmpeg from the extension (mkv, mp4, mov, flv, ts...).
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(e) = self.pipe.stats().error {
            bail!("replay buffer encoder failed: {e}");
        }
        let concat = self.dir.join(format!("save-{}.ts", std::process::id()));
        {
            let _g = self.lock.lock();
            let segs = list_segments(&self.dir);
            // Newest segment is still being written; include it (truncated to whole TS
            // packets) so the clip reaches "now".
            let n = (self.max_seconds.div_ceil(SEGMENT_SEC) + 1) as usize;
            let chosen = &segs[segs.len().saturating_sub(n)..];
            if chosen.is_empty() {
                bail!("replay buffer is empty");
            }
            let mut out = fs::File::create(&concat)?;
            let mut buf = Vec::new();
            for seg in chosen {
                buf.clear();
                match fs::File::open(seg) {
                    Ok(mut f) => {
                        f.read_to_end(&mut buf)?;
                    }
                    Err(_) => continue,
                }
                let whole = buf.len() - buf.len() % TS_PACKET;
                out.write_all(&buf[..whole])?;
            }
            out.flush()?;
        }

        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            fs::create_dir_all(dir)?;
        }
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
        let mut cmd = ffmpeg_command();
        cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-fflags", "+genpts", "-i"])
            .arg(&concat)
            .args(["-c", "copy"]);
        if ext == "flv" {
            // FLV holds a single audio track: keep the mix.
            cmd.args(["-map", "0:v", "-map", "0:a:0?"]);
            cmd.args(args::audio_track_metadata_args(&self.tracks[..self.tracks.len().min(1)], false));
        } else {
            cmd.args(["-map", "0"]);
            cmd.args(args::audio_track_metadata_args(&self.tracks, ext == "mp4" || ext == "mov"));
        }
        if ext == "mp4" || ext == "mov" {
            cmd.args(["-movflags", "+faststart"]);
        }
        if ext.is_empty() {
            cmd.args(["-f", "matroska"]);
        }
        cmd.arg(path);
        let out = cmd.output().context("running ffmpeg to save replay");
        let _ = fs::remove_file(&concat);
        let out = out?;
        if !out.status.success() {
            bail!("saving replay failed ({}): {}", out.status, String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }

    pub fn stop(mut self) -> Result<()> {
        self.shutdown()
    }

    fn shutdown(&mut self) -> Result<()> {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(p) = self.pruner.take() {
            let _ = p.join();
        }
        let res = self.pipe.finish();
        let _ = fs::remove_dir_all(&self.dir);
        res
    }

    /// Whether the encoder process is still running.
    pub fn is_running(&self) -> bool {
        self.pipe.is_alive()
    }
}

impl Drop for ReplayBuffer {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}
