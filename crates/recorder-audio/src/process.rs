//! Audio sources backed by a child process writing raw interleaved f32le PCM
//! (in the engine format) to stdout: ffmpeg, pw-record, ...

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use recorder_core::{AudioFormat, AudioSource};

use recorder_core::process::{join_bounded, ProcessTree};
use crate::ring::{push_frames, sample_ring, RingSource, RING_SECONDS};

/// Locate an executable on PATH.
pub fn find_program(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{name}.exe"));
            if exe.is_file() {
                return Some(exe);
            }
        }
    }
    None
}

/// Platform tweaks for spawned helper processes (no console window on Windows).
pub fn configure_command(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

/// Owns the child process and its reader threads; kills the child (and anything
/// it started) on drop.
pub struct ChildGuard {
    child: Child,
    tree: ProcessTree,
    threads: Vec<JoinHandle<()>>,
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.tree.kill(&mut self.child);
        join_bounded(std::mem::take(&mut self.threads), THREAD_JOIN_TIMEOUT);
    }
}

/// How long to wait for reader threads after killing a helper process.
const THREAD_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

pub type ProcessSource = RingSource<ChildGuard>;

/// Spawn `program args...`, read f32le PCM in `fmt` from its stdout into a
/// ring and return it as an `AudioSource`.
///
/// Waits up to `startup_check` for the process to fail early (bad device,
/// missing file, ...) so callers can fall back to another backend.
pub fn spawn_pcm_source(
    program: &Path,
    args: &[String],
    fmt: AudioFormat,
    label: &str,
    startup_check: Duration,
) -> anyhow::Result<Box<dyn AudioSource>> {
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    configure_command(&mut cmd);
    let mut child = cmd.spawn().with_context(|| format!("spawning {}", program.display()))?;
    let tree = ProcessTree::track(&child);
    log::info!("{label}: started {} {}", program.display(), args.join(" "));

    let mut stdout = child.stdout.take().context("no stdout")?;
    let mut stderr = child.stderr.take().context("no stderr")?;
    let (mut prod, cons) = sample_ring(fmt, RING_SECONDS);
    let channels = fmt.channels.max(1) as usize;

    let err_text = Arc::new(Mutex::new(String::new()));
    let err_text2 = err_text.clone();
    let label_err = label.to_string();
    let err_thread = std::thread::Builder::new()
        .name(format!("{label}-stderr"))
        .spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr.read_to_end(&mut buf);
            let s = String::from_utf8_lossy(&buf).trim().to_string();
            if !s.is_empty() {
                log::warn!("{label_err}: {s}");
                if let Ok(mut e) = err_text2.lock() {
                    *e = s;
                }
            }
        })?;

    let label_out = label.to_string();
    let out_thread = std::thread::Builder::new()
        .name(format!("{label}-pcm"))
        .spawn(move || {
            let mut bytes = vec![0u8; 16 * 1024];
            let frame_bytes = 4 * channels;
            let mut pending: Vec<u8> = Vec::with_capacity(frame_bytes);
            let mut samples: Vec<f32> = Vec::with_capacity(bytes.len() / 4 + 1);
            let mut dropped = 0usize;
            loop {
                let n = match stdout.read(&mut bytes) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                pending.extend_from_slice(&bytes[..n]);
                // Only whole frames; carry the remainder to the next read.
                let whole = pending.len() / frame_bytes * frame_bytes;
                samples.clear();
                samples.extend(
                    pending[..whole]
                        .as_chunks::<4>().0.iter()
                        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])),
                );
                pending.drain(..whole);
                dropped += push_frames(&mut prod, &samples, channels);
            }
            if dropped > 0 {
                log::debug!("{label_out}: dropped {dropped} frames (ring full)");
            }
            log::info!("{label_out}: stream ended");
        })?;

    let mut guard = ChildGuard { child, tree, threads: vec![out_thread, err_thread] };

    let deadline = Instant::now() + startup_check;
    while Instant::now() < deadline {
        if let Some(status) = guard.child.try_wait()? {
            // Give the stderr thread a moment to capture the message.
            join_bounded(std::mem::take(&mut guard.threads), THREAD_JOIN_TIMEOUT);
            let msg = err_text.lock().map(|e| e.clone()).unwrap_or_default();
            bail!("{label}: {} exited early ({status}): {msg}", program.display());
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    Ok(Box::new(ProcessSource::new(cons, fmt, guard)))
}

/// `ffmpeg -re [-stream_loop -1] -i path -vn -f f32le -ac C -ar R -`
pub fn media_file_source(path: &Path, looping: bool, fmt: AudioFormat) -> anyhow::Result<Box<dyn AudioSource>> {
    if !path.exists() {
        bail!("media file not found: {}", path.display());
    }
    let ffmpeg = find_program("ffmpeg").context("ffmpeg not found on PATH")?;
    let mut args: Vec<String> = ["-nostdin", "-hide_banner", "-loglevel", "error", "-re"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    if looping {
        args.extend(["-stream_loop".into(), "-1".into()]);
    }
    args.extend(["-i".into(), path.to_string_lossy().into_owned()]);
    args.extend(ffmpeg_pcm_out_args(fmt));
    spawn_pcm_source(&ffmpeg, &args, fmt, "media-audio", Duration::from_millis(150))
}

/// Output arguments for raw f32le PCM in `fmt` on stdout.
pub fn ffmpeg_pcm_out_args(fmt: AudioFormat) -> Vec<String> {
    vec![
        "-vn".into(),
        "-f".into(),
        "f32le".into(),
        "-ac".into(),
        fmt.channels.to_string(),
        "-ar".into(),
        fmt.sample_rate.to_string(),
        "-".into(),
    ]
}
