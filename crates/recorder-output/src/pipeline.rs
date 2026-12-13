//! One ffmpeg encoder process fed by a video writer thread and one writer thread per
//! audio track.
//!
//! * Video: raw RGBA frames on ffmpeg's stdin.
//! * Audio: each track is interleaved f32le over its own localhost TCP connection
//!   (`-i tcp://127.0.0.1:PORT`, one listener per track).
//!   This works identically on Linux and Windows. ffmpeg connects as a client; each
//!   connection is queued in the listen backlog so ffmpeg never blocks waiting for us,
//!   and the track's writer thread accepts it whenever it gets there.
//!
//! `push_*` never block: they `try_send` into bounded channels. Video frames that don't
//! fit are dropped (and counted); the video writer re-times by PTS and repeats the
//! previous frame to fill gaps so output stays constant-frame-rate and in sync with
//! audio. Audio that doesn't fit is replaced by an equal amount of silence, and a track
//! that stops receiving audio while others continue is padded with silence so ffmpeg
//! (which interleaves all inputs) never stalls waiting for it.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use recorder_core::process::{join_bounded, ProcessTree};
use crossbeam_channel::{bounded, Receiver, RecvTimeoutError, Sender, TrySendError};
use parking_lot::Mutex;
use recorder_core::{AudioBuffer, AudioFormat, VideoFrame, VideoSettings};

use crate::OutputStats;

const VIDEO_QUEUE: usize = 8;
/// ~5 s of 10 ms mixer buffers.
const AUDIO_QUEUE: usize = 500;
const STDERR_LINES: usize = 40;
const STOP_TIMEOUT: Duration = Duration::from_secs(15);
const ACCEPT_TIMEOUT: Duration = Duration::from_secs(20);
/// A track this far behind the furthest track (no pushes while others get audio) is
/// padded with silence.
const MAX_TRACK_LAG_MS: u64 = 500;

/// Build a `Command` for ffmpeg (no console window on Windows).
pub(crate) fn ffmpeg_command() -> Command {
    let bin = std::env::var_os("RECORDER_FFMPEG").unwrap_or_else(|| "ffmpeg".into());
    #[allow(unused_mut)]
    let mut cmd = Command::new(bin);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

struct VideoMsg {
    data: Arc<Vec<u8>>,
    pts: Duration,
}

#[derive(Default)]
struct Progress {
    bytes: u64,
    bitrate_kbps: f64,
    encoded_frames: u64,
}

#[derive(Default)]
struct PauseState {
    paused: bool,
    resync: bool,
    last_pts: Option<Duration>,
    /// Total time removed from the timeline by pauses.
    offset: Duration,
}

struct Shared {
    fps: u32,
    width: u32,
    height: u32,
    pushed: AtomicU64,
    dropped: AtomicU64,
    written: AtomicU64,
    /// Per audio track: samples of silence the writer must insert before its next data.
    pending_silence: Vec<AtomicU64>,
    /// Per audio track: samples accounted so far (queued + substituted silence).
    audio_pushed: Vec<AtomicU64>,
    /// Lag (in samples) after which a silent track is padded to catch up.
    max_track_lag: u64,
    /// ffmpeg captures the picture itself, starting only once it is running: audio
    /// queued before ffmpeg connected is dropped so sound and picture start together.
    live_audio: bool,
    /// With `live_audio`: how many samples per track to drop, fixed when the first
    /// audio connection is made (`u64::MAX` until then).
    audio_start: AtomicU64,
    /// Audio writers that have finished (closed their connection).
    audio_closed: AtomicUsize,
    tracks: usize,
    stopping: AtomicBool,
    pause: Mutex<PauseState>,
    progress: Mutex<Progress>,
    stderr: Mutex<VecDeque<String>>,
    error: Mutex<Option<String>>,
    exit: Mutex<Option<ExitStatus>>,
}

impl Shared {
    fn stderr_tail(&self) -> String {
        let lines = self.stderr.lock();
        let n = lines.len();
        lines.iter().skip(n.saturating_sub(12)).cloned().collect::<Vec<_>>().join("\n")
    }
    fn set_error(&self, msg: String) {
        let mut e = self.error.lock();
        if e.is_none() {
            log::error!("{msg}");
            *e = Some(msg);
        }
    }
}

pub(crate) struct Pipeline {
    shared: Arc<Shared>,
    child: Arc<Mutex<Child>>,
    /// Kills ffmpeg together with anything it started (Windows launcher shims).
    tree: Mutex<ProcessTree>,
    video_tx: Option<Sender<VideoMsg>>,
    audio_tx: Vec<Sender<Vec<f32>>>,
    out_of_range_logged: AtomicBool,
    audio_format: AudioFormat,
    threads: Vec<JoinHandle<()>>,
    finished: bool,
}

impl Pipeline {
    /// Spawn ffmpeg with `tracks` (at least 1) audio inputs. `build_args(audio_urls)`
    /// returns the complete argument list; `audio_urls[i]` is track `i`'s input.
    /// `live_audio`: ffmpeg captures the picture itself (no `push_video`), so audio
    /// starts when ffmpeg is ready rather than when the output was created.
    pub(crate) fn spawn(
        video: &VideoSettings,
        audio: AudioFormat,
        tracks: usize,
        live_audio: bool,
        build_args: impl FnOnce(&[String]) -> Vec<String>,
    ) -> Result<Self> {
        if video.output_width == 0 || video.output_height == 0 || video.fps == 0 {
            bail!("invalid video settings {}x{}@{}", video.output_width, video.output_height, video.fps);
        }
        if audio.channels == 0 || audio.sample_rate == 0 {
            bail!("invalid audio format {audio:?}");
        }
        let tracks = tracks.max(1);
        let mut listeners = Vec::with_capacity(tracks);
        let mut urls = Vec::with_capacity(tracks);
        for _ in 0..tracks {
            let l = TcpListener::bind("127.0.0.1:0").context("binding audio socket")?;
            urls.push(format!("tcp://127.0.0.1:{}", l.local_addr()?.port()));
            listeners.push(l);
        }
        let args = build_args(&urls);
        log::info!("starting ffmpeg {}", args.join(" "));

        let mut child = ffmpeg_command()
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("failed to start ffmpeg (is it installed and on PATH?)")?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");

        let shared = Arc::new(Shared {
            fps: video.fps,
            width: video.output_width,
            height: video.output_height,
            pushed: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            written: AtomicU64::new(0),
            pending_silence: (0..tracks).map(|_| AtomicU64::new(0)).collect(),
            audio_pushed: (0..tracks).map(|_| AtomicU64::new(0)).collect(),
            max_track_lag: (audio.sample_rate as u64 * audio.channels as u64) * MAX_TRACK_LAG_MS / 1000,
            live_audio,
            audio_start: AtomicU64::new(u64::MAX),
            audio_closed: AtomicUsize::new(0),
            tracks,
            stopping: AtomicBool::new(false),
            pause: Mutex::new(PauseState::default()),
            progress: Mutex::new(Progress::default()),
            stderr: Mutex::new(VecDeque::new()),
            error: Mutex::new(None),
            exit: Mutex::new(None),
        });
        let tree = Mutex::new(ProcessTree::track(&child));
        let child = Arc::new(Mutex::new(child));
        let (video_tx, video_rx) = bounded(VIDEO_QUEUE);

        let spawn = |name: &str, f: Box<dyn FnOnce() + Send>| {
            std::thread::Builder::new().name(format!("ffmpeg-{name}")).spawn(f).expect("spawn thread")
        };
        let mut threads = Vec::new();
        {
            let s = shared.clone();
            threads.push(spawn("video", Box::new(move || video_writer(s, stdin, video_rx))));
        }
        let mut audio_tx = Vec::with_capacity(tracks);
        for (i, listener) in listeners.into_iter().enumerate() {
            let (tx, rx) = bounded(AUDIO_QUEUE);
            audio_tx.push(tx);
            let s = shared.clone();
            threads.push(spawn(&format!("audio{i}"), Box::new(move || audio_writer(s, i, listener, rx))));
        }
        {
            let s = shared.clone();
            threads.push(spawn("progress", Box::new(move || progress_reader(s, stdout))));
        }
        {
            let s = shared.clone();
            threads.push(spawn("stderr", Box::new(move || stderr_reader(s, stderr))));
        }
        {
            let s = shared.clone();
            let c = child.clone();
            threads.push(spawn("watch", Box::new(move || watcher(s, c))));
        }

        Ok(Self {
            shared,
            child,
            tree,
            video_tx: Some(video_tx),
            audio_tx,
            out_of_range_logged: AtomicBool::new(false),
            audio_format: audio,
            threads,
            finished: false,
        })
    }

    pub(crate) fn push_video(&self, frame: &VideoFrame) {
        let Some(tx) = &self.video_tx else { return };
        let s = &self.shared;
        if frame.width != s.width || frame.height != s.height || frame.data.len() != (s.width * s.height * 4) as usize {
            log::warn!(
                "output: dropping {}x{} frame, encoder expects {}x{}",
                frame.width,
                frame.height,
                s.width,
                s.height
            );
            s.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let pts = {
            let mut p = s.pause.lock();
            if p.paused {
                return;
            }
            if p.resync {
                p.resync = false;
                if let Some(last) = p.last_pts {
                    let frame_dur = Duration::from_secs_f64(1.0 / s.fps as f64);
                    p.offset += frame.pts.saturating_sub(last).saturating_sub(frame_dur);
                }
            }
            p.last_pts = Some(frame.pts);
            frame.pts.saturating_sub(p.offset)
        };
        s.pushed.fetch_add(1, Ordering::Relaxed);
        if let Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) =
            tx.try_send(VideoMsg { data: frame.data.clone(), pts })
        {
            s.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(crate) fn push_audio(&self, track: usize, buf: &AudioBuffer) {
        let Some(tx) = self.audio_tx.get(track) else {
            if !self.audio_tx.is_empty() && !self.out_of_range_logged.swap(true, Ordering::Relaxed) {
                log::debug!("output: ignoring audio for track {track} (output has {} tracks)", self.audio_tx.len());
            }
            return;
        };
        let s = &self.shared;
        if s.pause.lock().paused || buf.samples.is_empty() {
            return;
        }
        if buf.format != self.audio_format {
            log::warn!("output: audio format {:?} != {:?}, dropping", buf.format, self.audio_format);
            return;
        }
        let len = buf.samples.len() as u64;
        if let Err(TrySendError::Full(_)) = tx.try_send(buf.samples.clone()) {
            // Keep the timeline intact: the writer inserts the same amount of silence.
            s.pending_silence[track].fetch_add(len, Ordering::Relaxed);
        }
        let reached = s.audio_pushed[track].fetch_add(len, Ordering::Relaxed) + len;
        // ffmpeg interleaves all audio inputs, so a track that stopped receiving audio
        // would eventually stall the whole encode: pad such tracks with silence.
        let ch = self.audio_format.channels as u64;
        for (j, pushed) in s.audio_pushed.iter().enumerate() {
            let have = pushed.load(Ordering::Relaxed);
            if j != track && reached > have + s.max_track_lag {
                let deficit = (reached - have) / ch * ch;
                pushed.fetch_add(deficit, Ordering::Relaxed);
                s.pending_silence[j].fetch_add(deficit, Ordering::Relaxed);
            }
        }
    }

    pub(crate) fn pause(&self, paused: bool) {
        let mut p = self.shared.pause.lock();
        if p.paused && !paused {
            p.resync = true;
        }
        p.paused = paused;
    }

    pub(crate) fn stats(&self) -> OutputStats {
        let s = &self.shared;
        let written = s.written.load(Ordering::Relaxed);
        let prog = s.progress.lock();
        let mut error = s.error.lock().clone();
        if error.is_none() {
            if let Some(st) = *s.exit.lock() {
                if !s.stopping.load(Ordering::Relaxed) {
                    error = Some(format!("ffmpeg exited ({st})"));
                }
            }
        }
        // Frames ffmpeg captures itself are only known from its progress reports.
        let frames = written.max(prog.encoded_frames);
        OutputStats {
            duration: Duration::from_secs_f64(frames as f64 / s.fps as f64),
            frames,
            dropped: s.dropped.load(Ordering::Relaxed),
            bitrate_kbps: prog.bitrate_kbps,
            bytes: prog.bytes,
            error,
            stderr_tail: s.stderr_tail(),
        }
    }

    pub(crate) fn is_alive(&self) -> bool {
        self.shared.exit.lock().is_none()
    }

    /// Close inputs, wait for ffmpeg (killing it after a timeout), join threads.
    pub(crate) fn finish(&mut self) -> Result<()> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        self.shared.stopping.store(true, Ordering::SeqCst);
        // Dropping the senders lets the writers drain their queues and close the pipes,
        // which makes ffmpeg see EOF and finalize the file.
        self.video_tx = None;
        self.audio_tx.clear();

        let deadline = Instant::now() + STOP_TIMEOUT;
        let mut killed = false;
        while self.shared.exit.lock().is_none() {
            if Instant::now() > deadline {
                log::warn!("ffmpeg did not exit within {STOP_TIMEOUT:?}; killing it");
                self.tree.lock().kill(&mut self.child.lock());
                killed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        // Bounded: a reader stuck on a pipe held by an orphaned process must not hang stop().
        join_bounded(std::mem::take(&mut self.threads), Duration::from_secs(5));
        let status = *self.shared.exit.lock();
        let tail = self.shared.stderr_tail();
        if killed {
            bail!("ffmpeg had to be killed after {STOP_TIMEOUT:?}\n{tail}");
        }
        match status {
            Some(st) if st.success() => Ok(()),
            Some(st) => Err(anyhow!("ffmpeg failed ({st})\n{tail}")),
            None => Err(anyhow!("ffmpeg exit status unknown\n{tail}")),
        }
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        if let Err(e) = self.finish() {
            log::warn!("output dropped without stop(): {e:#}");
        }
    }
}

fn video_writer(s: Arc<Shared>, mut stdin: ChildStdin, rx: Receiver<VideoMsg>) {
    let fps = s.fps as f64;
    let frame_dur = Duration::from_secs_f64(1.0 / fps);
    let max_gap = (s.fps as u64) * 2; // don't fill gaps longer than 2 s with repeats
    let mut base: Option<Duration> = None;
    let mut written: u64 = 0;
    let mut last: Option<Arc<Vec<u8>>> = None;

    for msg in rx.iter() {
        let b = *base.get_or_insert(msg.pts);
        let target = (msg.pts.saturating_sub(b).as_secs_f64() * fps).round() as u64;
        if target < written {
            continue; // early / duplicate frame
        }
        let mut gap = target - written;
        if gap > max_gap {
            // Long stall (e.g. engine hiccup): re-anchor instead of emitting seconds of repeats.
            base = Some(msg.pts.saturating_sub(frame_dur * written as u32));
            gap = 0;
        }
        let fill = last.clone().unwrap_or_else(|| msg.data.clone());
        let mut ok = true;
        for _ in 0..gap {
            ok = stdin.write_all(&fill).is_ok();
            if !ok {
                break;
            }
        }
        ok = ok && stdin.write_all(&msg.data).is_ok();
        if !ok {
            if !s.stopping.load(Ordering::Relaxed) {
                log::warn!("ffmpeg video pipe closed");
            }
            break;
        }
        written += gap + 1;
        s.written.store(written, Ordering::Relaxed);
        last = Some(msg.data);
    }
    if s.live_audio {
        // ffmpeg captures the picture itself and would never stop: once the audio
        // is all sent, ask it to finish the file.
        let deadline = Instant::now() + Duration::from_secs(3);
        while s.audio_closed.load(Ordering::SeqCst) < s.tracks && s.exit.lock().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = stdin.write_all(b"q");
        let _ = stdin.flush();
    }
    drop(stdin);
}

fn accept_with_timeout(s: &Shared, listener: &TcpListener) -> Option<TcpStream> {
    if listener.set_nonblocking(true).is_err() {
        return listener.accept().ok().map(|(c, _)| c);
    }
    let deadline = Instant::now() + ACCEPT_TIMEOUT;
    loop {
        match listener.accept() {
            Ok((c, _)) => {
                let _ = c.set_nonblocking(false);
                let _ = c.set_nodelay(true);
                return Some(c);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if s.exit.lock().is_some() || Instant::now() > deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => {
                log::warn!("audio socket accept failed: {e}");
                return None;
            }
        }
    }
}

fn audio_writer(s: Arc<Shared>, track: usize, listener: TcpListener, rx: Receiver<Vec<f32>>) {
    let Some(mut conn) = accept_with_timeout(&s, &listener) else {
        if s.exit.lock().is_none() {
            s.set_error(format!("ffmpeg never connected to audio input {track}"));
        }
        s.audio_closed.fetch_add(1, Ordering::SeqCst);
        return;
    };
    drop(listener);
    // Audio queued before ffmpeg was ready to capture the picture is dropped. The
    // first track to connect fixes the amount for all, so the tracks stay in step.
    let mut skip = 0;
    if s.live_audio {
        let now = s.audio_pushed[track].load(Ordering::Relaxed);
        let _ = s.audio_start.compare_exchange(u64::MAX, now, Ordering::SeqCst, Ordering::SeqCst);
        skip = s.audio_start.load(Ordering::SeqCst) as usize;
    }
    let mut bytes: Vec<u8> = Vec::new();
    loop {
        let samples = match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(v) => v,
            // Nothing queued: still flush silence owed to this track (see push_audio).
            Err(RecvTimeoutError::Timeout) => Vec::new(),
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let mut silence = s.pending_silence[track].swap(0, Ordering::Relaxed) as usize;
        let mut samples = samples.as_slice();
        if skip > 0 {
            let n = skip.min(silence);
            silence -= n;
            let m = (skip - n).min(samples.len());
            samples = &samples[m..];
            skip -= n + m;
        }
        if samples.is_empty() && silence == 0 {
            continue;
        }
        bytes.clear();
        bytes.resize(silence * 4, 0);
        bytes.reserve(samples.len() * 4);
        for v in samples {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        if conn.write_all(&bytes).is_err() {
            if !s.stopping.load(Ordering::Relaxed) {
                log::warn!("ffmpeg audio socket {track} closed");
            }
            break;
        }
    }
    let _ = conn.flush();
    let _ = conn.shutdown(std::net::Shutdown::Write);
    s.audio_closed.fetch_add(1, Ordering::SeqCst);
}

fn parse_bitrate(v: &str) -> Option<f64> {
    v.trim().trim_end_matches("kbits/s").trim().parse().ok()
}

fn progress_reader(s: Arc<Shared>, stdout: impl Read) {
    for line in BufReader::new(stdout).lines() {
        let Ok(line) = line else { break };
        let Some((k, v)) = line.split_once('=') else { continue };
        let mut p = s.progress.lock();
        match k.trim() {
            "total_size" => p.bytes = v.trim().parse().unwrap_or(p.bytes),
            "bitrate" => {
                if let Some(b) = parse_bitrate(v) {
                    p.bitrate_kbps = b;
                }
            }
            "frame" => p.encoded_frames = v.trim().parse().unwrap_or(p.encoded_frames),
            _ => {}
        }
    }
}

fn stderr_reader(s: Arc<Shared>, stderr: impl Read) {
    let mut reader = BufReader::new(stderr);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let line = String::from_utf8_lossy(&buf).trim_end().to_string();
                if line.is_empty() {
                    continue;
                }
                log::debug!("ffmpeg: {line}");
                let mut l = s.stderr.lock();
                if l.len() >= STDERR_LINES {
                    l.pop_front();
                }
                l.push_back(line);
            }
        }
    }
}

fn watcher(s: Arc<Shared>, child: Arc<Mutex<Child>>) {
    loop {
        let res = child.lock().try_wait();
        match res {
            Ok(Some(st)) => {
                *s.exit.lock() = Some(st);
                if !s.stopping.load(Ordering::SeqCst) {
                    // Give the stderr reader a moment to collect the final message.
                    std::thread::sleep(Duration::from_millis(100));
                    s.set_error(format!("ffmpeg exited unexpectedly ({st}): {}", s.stderr_tail()));
                }
                return;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => {
                s.set_error(format!("waiting for ffmpeg failed: {e}"));
                let _ = child.lock().kill();
                *s.exit.lock() = child.lock().wait().ok();
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn bitrate_parse() {
        assert_eq!(super::parse_bitrate("1234.5kbits/s"), Some(1234.5));
        assert_eq!(super::parse_bitrate("N/A"), None);
    }
}
