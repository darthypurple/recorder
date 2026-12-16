//! Per-application audio capture on Windows.
//!
//! * Enumeration: audio sessions on the default render device
//!   (`IAudioSessionManager2` / `IAudioSessionEnumerator`) → owning process id →
//!   executable name. Ids are `exe:<name.exe>` (lower-case), stable across
//!   restarts of the application.
//! * Capture: WASAPI process loopback (`AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`
//!   through `ActivateAudioInterfaceAsync`, including the target's process tree;
//!   Windows 10 2004 / build 19041 or later) via the `wasapi` crate. The pid is
//!   resolved from the exe name (topmost process of that name, preferring the one
//!   whose tree owns an audio session) and re-resolved when the process exits.
//!   While the application is not running or silent the source delivers nothing
//!   and the mixer pads silence.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use recorder_core::{AudioFormat, AudioSource, DeviceInfo};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};

use crate::ring::{push_frames, sample_ring, RingSource, RING_SECONDS};

pub const APP_PREFIX: &str = "exe:";

/// How often a missing/exited target process is looked up again.
const RESOLVE_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
struct Proc {
    pid: u32,
    parent: u32,
    /// Lower-case executable file name, e.g. `spotify.exe`.
    exe: String,
}

fn processes() -> Vec<Proc> {
    let mut out = Vec::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return out };
        let mut e = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut ok = Process32FirstW(snap, &mut e).is_ok();
        while ok {
            let len = e.szExeFile.iter().position(|c| *c == 0).unwrap_or(e.szExeFile.len());
            let exe = String::from_utf16_lossy(&e.szExeFile[..len]).to_lowercase();
            out.push(Proc { pid: e.th32ProcessID, parent: e.th32ParentProcessID, exe });
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    out
}

/// Walk up from `pid` while the parent runs the same executable.
fn root_of(pid: u32, procs: &HashMap<u32, &Proc>) -> u32 {
    let mut cur = pid;
    for _ in 0..64 {
        let Some(p) = procs.get(&cur) else { break };
        match procs.get(&p.parent) {
            Some(parent) if parent.exe == p.exe && parent.pid != cur => cur = parent.pid,
            _ => break,
        }
    }
    cur
}

struct Session {
    pid: u32,
    display_name: String,
}

/// Sessions on the default render device. Runs on its own MTA thread so the
/// caller's COM apartment (often an STA UI thread) does not matter.
fn sessions() -> Vec<Session> {
    let res = std::thread::Builder::new().name("audio-sessions".into()).spawn(|| -> Vec<Session> {
        let _ = wasapi::initialize_mta();
        let run = || -> Result<Vec<Session>, wasapi::WasapiError> {
            let dev = wasapi::DeviceEnumerator::new()?.get_default_device(wasapi::Direction::Render)?;
            let mgr = dev.get_iaudiosessionmanager()?;
            let en = mgr.get_audiosessionenumerator()?;
            let mut out = Vec::new();
            for s in &en {
                let Ok(s) = s else { continue };
                if matches!(s.get_state(), Ok(wasapi::SessionState::Expired)) {
                    continue;
                }
                let Ok(pid) = s.get_process_id() else { continue };
                let display_name = s.get_display_name().unwrap_or_default();
                out.push(Session { pid, display_name });
            }
            Ok(out)
        };
        run().unwrap_or_else(|e| {
            log::warn!("enumerating audio sessions failed: {e}");
            Vec::new()
        })
    });
    match res {
        Ok(h) => h.join().unwrap_or_default(),
        Err(_) => Vec::new(),
    }
}

fn pretty_name(exe: &str, display: &str) -> String {
    let d = display.trim();
    if !d.is_empty() && !d.starts_with('@') {
        return d.to_string();
    }
    let stem = exe.strip_suffix(".exe").unwrap_or(exe);
    let mut c = stem.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => exe.to_string(),
    }
}

pub fn list_applications() -> Vec<DeviceInfo> {
    let procs = processes();
    let by_pid: HashMap<u32, &Proc> = procs.iter().map(|p| (p.pid, p)).collect();
    let own = std::process::id();
    let mut seen: HashMap<String, String> = HashMap::new();
    for s in sessions() {
        if s.pid == 0 || s.pid == own {
            continue; // system sounds / ourselves
        }
        let Some(p) = by_pid.get(&s.pid) else { continue };
        let name = pretty_name(&p.exe, &s.display_name);
        seen.entry(p.exe.clone()).or_insert(name);
    }
    let mut out: Vec<DeviceInfo> =
        seen.into_iter().map(|(exe, name)| DeviceInfo { id: format!("{APP_PREFIX}{exe}"), name }).collect();
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.id.cmp(&b.id)));
    out
}

/// The pid to capture for `exe` (lower-case), or None if it is not running.
fn resolve_pid(exe: &str) -> Option<u32> {
    let procs = processes();
    let by_pid: HashMap<u32, &Proc> = procs.iter().map(|p| (p.pid, p)).collect();
    // Prefer the tree that owns an audio session (e.g. Chrome's audio service
    // is a child of the main browser process).
    for s in sessions() {
        if by_pid.get(&s.pid).is_some_and(|p| p.exe == exe) {
            return Some(root_of(s.pid, &by_pid));
        }
    }
    procs.iter().find(|p| p.exe == exe).map(|p| root_of(p.pid, &by_pid))
}

fn process_alive(pid: u32, exe: &str) -> bool {
    processes().iter().any(|p| p.pid == pid && p.exe == exe)
}

struct ThreadGuard {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for ThreadGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Capture one application's audio (`app` = `exe:<name.exe>`).
pub fn app_capture(app: &str, fmt: AudioFormat) -> anyhow::Result<Box<dyn AudioSource>> {
    let exe = app.strip_prefix(APP_PREFIX).unwrap_or(app).to_lowercase();
    let (mut prod, cons) = sample_ring(fmt, RING_SECONDS);
    let stop = Arc::new(AtomicBool::new(false));
    let thread = {
        let stop = stop.clone();
        std::thread::Builder::new().name("app-audio".into()).spawn(move || {
            let _ = wasapi::initialize_mta();
            // Ahead of the game whose sound this records: a late read loses sound.
            // SAFETY: changes the calling thread's own priority.
            unsafe {
                use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL};
                if SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL).is_err() {
                    log::debug!("app audio: could not raise the capture thread's priority");
                }
            }
            let mut last_attempt: Option<Instant> = None;
            let mut logged_absent = false;
            while !stop.load(Ordering::Relaxed) {
                if last_attempt.is_some_and(|t| t.elapsed() < RESOLVE_INTERVAL) {
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
                last_attempt = Some(Instant::now());
                let Some(pid) = resolve_pid(&exe) else {
                    if !logged_absent {
                        log::info!("app audio: {exe} is not running; waiting for it");
                        logged_absent = true;
                    }
                    continue;
                };
                logged_absent = false;
                log::info!("app audio: capturing {exe} (pid {pid}, process tree)");
                if let Err(e) = capture_process(pid, &exe, fmt, &mut prod, &stop) {
                    log::warn!("app audio: capturing {exe} (pid {pid}) failed: {e}");
                }
            }
        })?
    };
    Ok(Box::new(RingSource::new(cons, fmt, ThreadGuard { stop, thread: Some(thread) })))
}

/// Run a process-loopback capture until `stop` or until the process exits.
fn capture_process(
    pid: u32,
    exe: &str,
    fmt: AudioFormat,
    prod: &mut crate::ring::SampleProd,
    stop: &AtomicBool,
) -> Result<(), wasapi::WasapiError> {
    let channels = fmt.channels.max(1) as usize;
    let wave = wasapi::WaveFormat::new(32, 32, wasapi::SampleType::Float, fmt.sample_rate as usize, channels, None);
    let mut client = wasapi::AudioClient::new_application_loopback_client(pid, true)?;
    let mode = wasapi::StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 0 };
    client.initialize_client(&wave, wasapi::Direction::Capture, mode, None)?;
    let event = client.set_get_eventhandle()?;
    let capture = client.get_audiocaptureclient()?;
    client.start_stream()?;
    let mut bytes: VecDeque<u8> = VecDeque::new();
    let mut samples: Vec<f32> = Vec::new();
    let mut last_check = Instant::now();
    let result = loop {
        if stop.load(Ordering::Relaxed) {
            break Ok(());
        }
        if last_check.elapsed() >= RESOLVE_INTERVAL {
            last_check = Instant::now();
            if !process_alive(pid, exe) {
                log::info!("app audio: {exe} (pid {pid}) exited");
                break Ok(());
            }
        }
        // No events arrive while the application is silent; just poll `stop`.
        if event.wait_for_event(100).is_err() {
            continue;
        }
        loop {
            // Errors (e.g. the target process went away) end this capture; the
            // client is released on drop and the caller re-resolves the process.
            if capture.get_next_packet_size()?.unwrap_or(0) == 0 {
                break;
            }
            capture.read_from_device_to_deque(&mut bytes)?;
        }
        let whole = bytes.len() / (4 * channels) * (4 * channels);
        samples.clear();
        let raw: Vec<u8> = bytes.drain(..whole).collect();
        samples.extend(raw.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)));
        push_frames(prod, &samples, channels);
    };
    let _ = client.stop_stream();
    result
}
