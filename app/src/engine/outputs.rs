//! Recording / streaming / replay buffer management.

use std::path::PathBuf;

use recorder_core::{AudioBuffer, Container, RecordingSettings, Settings, VideoFrame};
use recorder_output::{recording_path, Output, OutputConfig, OutputTarget, ReplayBuffer};

use super::{EventLevel, OutputStatus, Shared};

/// Outputs currently receiving frames. Locked briefly by the video/audio
/// threads to push data.
#[derive(Default)]
pub struct ActiveOutputs {
    pub recording: Option<Output>,
    pub recording_path: Option<PathBuf>,
    pub recording_paused: bool,
    pub streaming: Option<Output>,
    pub replay: Option<ReplayBuffer>,
}

impl ActiveOutputs {
    pub fn push_video(&self, frame: &VideoFrame) {
        if let Some(o) = &self.recording {
            if !self.recording_paused {
                o.push_video(frame);
            }
        }
        if let Some(o) = &self.streaming {
            o.push_video(frame);
        }
        if let Some(r) = &self.replay {
            r.push_video(frame);
        }
    }

    pub fn push_audio(&self, buf: &AudioBuffer) {
        if let Some(o) = &self.recording {
            if !self.recording_paused {
                o.push_audio(buf);
            }
        }
        if let Some(o) = &self.streaming {
            o.push_audio(buf);
        }
        if let Some(r) = &self.replay {
            r.push_audio(buf);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.recording.is_none() && self.streaming.is_none() && self.replay.is_none()
    }
}

fn ensure_dir(dir: &std::path::Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)
        .map_err(|e| anyhow::anyhow!("cannot create output folder {}: {e}", dir.display()))
}

pub fn start_recording(shared: &Shared) {
    if shared.outputs.lock().recording.is_some() {
        return;
    }
    let settings = shared.settings.read().clone();
    let result = (|| -> anyhow::Result<(Output, PathBuf)> {
        ensure_dir(&settings.recording.directory)?;
        let path = recording_path(&settings.recording);
        let cfg = OutputConfig {
            target: OutputTarget::File(path.clone()),
            container: settings.recording.container,
            encoder: settings.recording.encoder.clone(),
            video: settings.video.clone(),
            audio: settings.audio,
        };
        Ok((Output::start(cfg)?, path))
    })();
    match result {
        Ok((out, path)) => {
            let mut o = shared.outputs.lock();
            o.recording = Some(out);
            o.recording_path = Some(path.clone());
            o.recording_paused = false;
            drop(o);
            shared.event(EventLevel::Info, format!("Recording to {}", path.display()));
        }
        Err(e) => shared.event(
            EventLevel::Error,
            format!("Could not start recording: {e:#}"),
        ),
    }
}

pub fn stop_recording(shared: &Shared, reason: Option<String>) {
    let (out, path) = {
        let mut o = shared.outputs.lock();
        o.recording_paused = false;
        (o.recording.take(), o.recording_path.take())
    };
    let Some(out) = out else { return };
    if let Some(r) = reason {
        shared.event(EventLevel::Error, format!("Recording stopped: {r}"));
    }
    match out.stop() {
        Ok(()) => {
            if let Some(p) = path {
                shared.event(
                    EventLevel::Info,
                    format!("Recording saved: {}", p.display()),
                );
            }
        }
        Err(e) => shared.event(
            EventLevel::Error,
            format!("Recording finalize failed: {e:#}"),
        ),
    }
}

pub fn set_paused(shared: &Shared, paused: bool) {
    let mut o = shared.outputs.lock();
    if let Some(rec) = &o.recording {
        rec.pause(paused);
        o.recording_paused = paused;
    }
}

pub fn stream_url(settings: &Settings) -> anyhow::Result<String> {
    let server = settings.streaming.server.trim();
    if server.is_empty() {
        anyhow::bail!("no stream server configured (Settings → Stream)");
    }
    let key = settings.streaming.stream_key.trim();
    if key.is_empty() {
        Ok(server.to_string())
    } else {
        Ok(format!("{}/{}", server.trim_end_matches('/'), key))
    }
}

pub fn start_streaming(shared: &Shared) {
    if shared.outputs.lock().streaming.is_some() {
        return;
    }
    let settings = shared.settings.read().clone();
    let result = (|| -> anyhow::Result<Output> {
        let url = stream_url(&settings)?;
        let container = if url.starts_with("srt://") || url.starts_with("udp://") {
            Container::Ts
        } else {
            Container::Flv
        };
        let cfg = OutputConfig {
            target: OutputTarget::Stream { url },
            container,
            encoder: settings.streaming.encoder.clone(),
            video: settings.video.clone(),
            audio: settings.audio,
        };
        Output::start(cfg)
    })();
    match result {
        Ok(out) => {
            shared.outputs.lock().streaming = Some(out);
            shared.event(EventLevel::Info, "Streaming started");
        }
        Err(e) => shared.event(
            EventLevel::Error,
            format!("Could not start streaming: {e:#}"),
        ),
    }
}

pub fn stop_streaming(shared: &Shared, reason: Option<String>) {
    let out = shared.outputs.lock().streaming.take();
    let Some(out) = out else { return };
    match reason {
        Some(r) => shared.event(EventLevel::Error, format!("Stream stopped: {r}")),
        None => shared.event(EventLevel::Info, "Streaming stopped"),
    }
    if let Err(e) = out.stop() {
        log::warn!("stream stop: {e:#}");
    }
}

pub fn start_replay(shared: &Shared) {
    if shared.outputs.lock().replay.is_some() {
        return;
    }
    let settings = shared.settings.read().clone();
    let cfg = OutputConfig {
        target: OutputTarget::File(settings.recording.directory.join("replay")),
        container: settings.recording.container,
        encoder: settings.recording.encoder.clone(),
        video: settings.video.clone(),
        audio: settings.audio,
    };
    match ReplayBuffer::start(cfg, settings.replay_buffer.max_seconds.max(1)) {
        Ok(rb) => {
            shared.outputs.lock().replay = Some(rb);
            shared.event(
                EventLevel::Info,
                format!(
                    "Replay buffer started ({} s)",
                    settings.replay_buffer.max_seconds
                ),
            );
        }
        Err(e) => shared.event(
            EventLevel::Error,
            format!("Could not start replay buffer: {e:#}"),
        ),
    }
}

pub fn stop_replay(shared: &Shared) {
    let rb = shared.outputs.lock().replay.take();
    if let Some(rb) = rb {
        if let Err(e) = rb.stop() {
            log::warn!("replay buffer stop: {e:#}");
        }
        shared.event(EventLevel::Info, "Replay buffer stopped");
    }
}

pub fn save_replay(shared: &Shared) {
    let settings = shared.settings.read().clone();
    let rs = RecordingSettings {
        filename_format: format!("Replay {}", settings.recording.filename_format),
        ..settings.recording.clone()
    };
    let path = recording_path(&rs);
    let res = (|| -> anyhow::Result<()> {
        ensure_dir(&settings.recording.directory)?;
        // Take the buffer out while saving so the video/audio threads never
        // wait on disk I/O.
        let Some(rb) = shared.outputs.lock().replay.take() else {
            anyhow::bail!("replay buffer is not running")
        };
        let r = rb.save(&path);
        shared.outputs.lock().replay = Some(rb);
        r
    })();
    match res {
        Ok(()) => shared.event(
            EventLevel::Info,
            format!("Replay saved: {}", path.display()),
        ),
        Err(e) => shared.event(EventLevel::Error, format!("Could not save replay: {e:#}")),
    }
}

pub fn screenshot(shared: &Shared) {
    let settings = shared.settings.read().clone();
    let frame = shared.frames.lock().program.clone();
    let Some(frame) = frame else {
        shared.event(EventLevel::Warning, "No frame rendered yet");
        return;
    };
    let name = format!(
        "Screenshot {}.png",
        chrono::Local::now().format("%Y-%m-%d %H-%M-%S")
    );
    let path = settings.recording.directory.join(name);
    let res = ensure_dir(&settings.recording.directory)
        .and_then(|_| recorder_compositor::save_png(&frame, &path));
    match res {
        Ok(()) => shared.event(
            EventLevel::Info,
            format!("Screenshot saved: {}", path.display()),
        ),
        Err(e) => shared.event(EventLevel::Error, format!("Screenshot failed: {e:#}")),
    }
}

/// Copies stats into the status snapshot and stops outputs that report an error.
pub fn poll(shared: &Shared) {
    let mut rec_err = None;
    let mut stream_err = None;
    let (rec, stream, replay, paused) = {
        let o = shared.outputs.lock();
        let rec = o.recording.as_ref().map(|r| {
            let s = r.stats();
            rec_err = s.error.clone();
            OutputStatus {
                duration: s.duration,
                frames: s.frames,
                dropped: s.dropped,
                bitrate_kbps: s.bitrate_kbps,
                bytes: s.bytes,
                path: o.recording_path.clone(),
            }
        });
        let stream = o.streaming.as_ref().map(|r| {
            let s = r.stats();
            stream_err = s.error.clone();
            OutputStatus {
                duration: s.duration,
                frames: s.frames,
                dropped: s.dropped,
                bitrate_kbps: s.bitrate_kbps,
                bytes: s.bytes,
                path: None,
            }
        });
        (rec, stream, o.replay.is_some(), o.recording_paused)
    };
    {
        let mut st = shared.status.lock();
        st.recording = rec;
        st.streaming = stream;
        st.replay_active = replay;
        st.recording_paused = paused;
    }
    if let Some(e) = rec_err {
        stop_recording(shared, Some(e));
    }
    if let Some(e) = stream_err {
        stop_streaming(shared, Some(e));
    }
    // Replay buffer encoder died?
    let dead_replay = {
        let mut o = shared.outputs.lock();
        let dead = o.replay.as_ref().is_some_and(|r| !r.is_running());
        if dead {
            o.replay.take().map(|r| (r.stats().error, r))
        } else {
            None
        }
    };
    if let Some((err, rb)) = dead_replay {
        let msg = err.unwrap_or_else(|| "encoder exited".into());
        shared.event(EventLevel::Error, format!("Replay buffer stopped: {msg}"));
        let _ = rb.stop();
        shared.status.lock().replay_active = false;
    }
}

pub fn stop_all(shared: &Shared) {
    stop_recording(shared, None);
    stop_streaming(shared, None);
    stop_replay(shared);
}
