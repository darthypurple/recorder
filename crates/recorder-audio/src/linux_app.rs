//! Per-application audio capture on PipeWire.
//!
//! Applications are found through `pw-dump`: every node with `media.class =
//! Stream/Output/Audio` is one playback stream of some application. Streams are
//! grouped into applications by `application.process.binary` (falling back to
//! `application.name`), which stays the same when the application restarts or
//! re-creates its stream, unlike node ids/serials.
//!
//! Capture links a `pw-cat --record` stream directly to the application's
//! output stream node (`--target <object.serial>`); PipeWire then delivers that
//! stream's post-volume signal, converted to the engine format. A background
//! thread re-resolves the application's streams every couple of seconds and
//! attaches/detaches `pw-cat` processes as streams come and go, so the source
//! simply produces nothing (the mixer pads silence) while the app is silent or
//! not running, and picks it up again when it starts playing.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Context;
use recorder_core::{AudioFormat, AudioSource, DeviceInfo};
use serde_json::Value;

use crate::linux::run_json;
use crate::process::{find_program, spawn_pcm_source};

pub const APP_PREFIX: &str = "pw-app:";

/// How often the application's streams are re-resolved.
const RESOLVE_INTERVAL: Duration = Duration::from_secs(2);
const STARTUP_CHECK: Duration = Duration::from_millis(100);

/// Binaries shared by many unrelated applications; for these the application
/// name identifies the app instead (e.g. Discord/Vesktop/Spotify-on-Electron).
const GENERIC_BINARIES: &[&str] = &[
    "electron", "python", "python3", "java", "node", "bun", "deno", "wine", "wine64", "wine-preloader",
    "wine64-preloader", "mono", "dotnet", "bwrap", "flatpak", "bash", "sh",
];

/// One playback stream of an application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppStream {
    /// Application key (the part of the id after `pw-app:`).
    pub key: String,
    /// Display name.
    pub name: String,
    /// Value for `pw-cat --target` (object.serial, or the node id on old PipeWire).
    pub target: String,
}

fn prop<'a>(props: &'a Value, key: &str) -> Option<&'a str> {
    props.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

fn is_generic(binary: &str) -> bool {
    let b = binary.to_ascii_lowercase();
    GENERIC_BINARIES.contains(&b.as_str()) || b.starts_with("python")
}

/// All application playback streams in a `pw-dump` document, excluding our own.
pub fn parse_app_streams(v: &Value, own_pid: u32) -> Vec<AppStream> {
    let Some(arr) = v.as_array() else { return Vec::new() };
    let mut out = Vec::new();
    for o in arr {
        if o.get("type").and_then(Value::as_str) != Some("PipeWire:Interface:Node") {
            continue;
        }
        let Some(props) = o.get("info").and_then(|i| i.get("props")) else { continue };
        if prop(props, "media.class") != Some("Stream/Output/Audio") {
            continue;
        }
        if prop(props, "node.name").is_some_and(|n| n.starts_with("recorder-")) {
            continue;
        }
        let pid = props.get("application.process.id").and_then(|p| {
            p.as_u64().or_else(|| p.as_str().and_then(|s| s.parse().ok()))
        });
        if pid == Some(own_pid as u64) {
            continue;
        }
        let app_name = prop(props, "application.name");
        let binary = prop(props, "application.process.binary");
        let key = match (binary, app_name) {
            (Some(b), Some(n)) if is_generic(b) => n,
            (Some(b), _) => b,
            (None, Some(n)) => n,
            (None, None) => match prop(props, "node.name") {
                Some(n) => n,
                None => continue,
            },
        };
        let name = app_name.or(binary).unwrap_or(key);
        let target = match props.get("object.serial").or_else(|| o.get("id")) {
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::String(s)) => s.clone(),
            _ => continue,
        };
        out.push(AppStream { key: key.to_string(), name: name.to_string(), target });
    }
    out
}

fn current_streams() -> Option<Vec<AppStream>> {
    let v = run_json("pw-dump", &[])?;
    Some(parse_app_streams(&v, std::process::id()))
}

/// Applications with at least one playback stream, sorted by name.
pub fn apps_from_streams(streams: &[AppStream]) -> Vec<DeviceInfo> {
    let mut by_key: BTreeMap<&str, &str> = BTreeMap::new();
    for s in streams {
        by_key.entry(&s.key).or_insert(&s.name);
    }
    let mut out: Vec<DeviceInfo> =
        by_key.into_iter().map(|(k, n)| DeviceInfo { id: format!("{APP_PREFIX}{k}"), name: n.to_string() }).collect();
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.id.cmp(&b.id)));
    out
}

pub fn list_applications() -> Vec<DeviceInfo> {
    current_streams().map(|s| apps_from_streams(&s)).unwrap_or_default()
}

/// Does stream `s` belong to the application `app` (an id, with or without prefix)?
fn matches(s: &AppStream, app: &str) -> bool {
    let key = app.strip_prefix(APP_PREFIX).unwrap_or(app);
    s.key == key
}

type Attached = Vec<(String, Box<dyn AudioSource>)>;

/// A stream counts as playing if it delivered audio this recently; quieter
/// streams no longer hold back the others.
const STREAM_IDLE: Duration = Duration::from_millis(150);
/// Per-stream backlog limit (oldest audio is dropped beyond it).
const STREAM_MAX_BACKLOG: Duration = Duration::from_millis(300);

/// Audio received from one attached stream, waiting to be summed.
struct Pending {
    buf: VecDeque<f32>,
    last_data: Instant,
}

/// `AudioSource` summing every currently attached stream of one application.
///
/// Each stream is its own `pw-cat` process delivering chunks on its own
/// schedule, so audio is buffered per stream and only the span every playing
/// stream has delivered is summed. (Summing whatever each delivered in one
/// call put the streams' chunks one after another instead of on top of each
/// other, doubling the audio and making the mixer trim it: choppy sound.)
struct AppSource {
    fmt: AudioFormat,
    attached: Arc<Mutex<Attached>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    scratch: Vec<f32>,
    pending: BTreeMap<String, Pending>,
}

impl AudioSource for AppSource {
    fn drain(&mut self, out: &mut Vec<f32>) {
        let Ok(mut attached) = self.attached.try_lock() else { return };
        let now = Instant::now();
        let ch = self.fmt.channels.max(1) as usize;
        let max_backlog =
            (self.fmt.sample_rate as f32 * STREAM_MAX_BACKLOG.as_secs_f32()) as usize * ch;
        // Collect what each stream delivered since the last call.
        for (target, src) in attached.iter_mut() {
            self.scratch.clear();
            src.drain(&mut self.scratch);
            let p = self
                .pending
                .entry(target.clone())
                .or_insert_with(|| Pending { buf: VecDeque::new(), last_data: now });
            if !self.scratch.is_empty() {
                p.buf.extend(self.scratch.iter().copied());
                p.last_data = now;
            }
            if p.buf.len() > max_backlog {
                let excess = (p.buf.len() - max_backlog) / ch * ch;
                p.buf.drain(..excess);
            }
        }
        // Forget streams that were detached.
        self.pending.retain(|t, _| attached.iter().any(|(a, _)| a == t));
        drop(attached);

        // Sum only the span every playing stream has already delivered.
        let playing = |p: &Pending| now.duration_since(p.last_data) < STREAM_IDLE;
        let ready = self
            .pending
            .values()
            .filter(|p| playing(p))
            .map(|p| p.buf.len())
            .min()
            .unwrap_or(0)
            / ch
            * ch;
        if ready == 0 {
            return;
        }
        let start = out.len();
        out.resize(start + ready, 0.0);
        for p in self.pending.values_mut() {
            let take = ready.min(p.buf.len());
            for (o, s) in out[start..start + take].iter_mut().zip(p.buf.drain(..take)) {
                *o += s;
            }
        }
    }

    fn format(&self) -> AudioFormat {
        self.fmt
    }
}

impl Drop for AppSource {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn spawn_stream_capture(prog: &std::path::Path, target: &str, fmt: AudioFormat) -> anyhow::Result<Box<dyn AudioSource>> {
    let args: Vec<String> = vec![
        "--record".into(),
        "--raw".into(),
        "--format".into(),
        "f32".into(),
        "--rate".into(),
        fmt.sample_rate.to_string(),
        "--channels".into(),
        fmt.channels.to_string(),
        "--latency".into(),
        "20ms".into(),
        "-P".into(),
        // dont-reconnect: when the app's stream goes away the session manager must
        // not move us to the default source (that would record the microphone).
        "{ node.name=recorder-app-audio media.name=\"Recorder application audio\" node.dont-reconnect=true }"
            .into(),
        "--target".into(),
        target.into(),
        "-".into(),
    ];
    spawn_pcm_source(prog, &args, fmt, "app-audio", STARTUP_CHECK)
}

/// Capture one application's audio (`app` = `pw-app:<key>` from `list_applications`).
pub fn app_capture(app: &str, fmt: AudioFormat) -> anyhow::Result<Box<dyn AudioSource>> {
    let prog = find_program("pw-cat").context("pw-cat not found (PipeWire is required for application audio)")?;
    find_program("pw-dump").context("pw-dump not found (PipeWire is required for application audio)")?;
    let attached: Arc<Mutex<Attached>> = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let app_id = app.to_string();
    let thread = {
        let (attached, stop) = (attached.clone(), stop.clone());
        std::thread::Builder::new().name("app-audio-resolve".into()).spawn(move || {
            let mut logged_absent = false;
            while !stop.load(Ordering::Relaxed) {
                if let Some(streams) = current_streams() {
                    let wanted: Vec<String> =
                        streams.iter().filter(|s| matches(s, &app_id)).map(|s| s.target.clone()).collect();
                    // Detach streams that disappeared (dropping kills pw-cat).
                    let gone: Attached = {
                        let mut a = attached.lock().unwrap_or_else(|e| e.into_inner());
                        let (keep, gone) = std::mem::take(&mut *a).into_iter().partition(|(t, _)| wanted.contains(t));
                        *a = keep;
                        gone
                    };
                    for (t, _) in &gone {
                        log::info!("{app_id}: stream {t} gone");
                    }
                    drop(gone);
                    let have: Vec<String> =
                        attached.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|(t, _)| t.clone()).collect();
                    for t in wanted.iter().filter(|t| !have.contains(t)) {
                        match spawn_stream_capture(&prog, t, fmt) {
                            Ok(src) => {
                                log::info!("{app_id}: attached to stream {t}");
                                attached.lock().unwrap_or_else(|e| e.into_inner()).push((t.clone(), src));
                            }
                            Err(e) => log::warn!("{app_id}: cannot capture stream {t}: {e:#}"),
                        }
                    }
                    let empty = wanted.is_empty();
                    if empty && !logged_absent {
                        log::info!("{app_id}: application is not playing; waiting for it");
                    }
                    logged_absent = empty;
                }
                let mut slept = Duration::ZERO;
                while slept < RESOLVE_INTERVAL && !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(50));
                    slept += Duration::from_millis(50);
                }
            }
        })?
    };
    Ok(Box::new(AppSource {
        fmt,
        attached,
        stop,
        thread: Some(thread),
        scratch: Vec::new(),
        pending: BTreeMap::new(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DUMP: &str = r#"[
        {"id":140,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Stream/Output/Audio","object.serial":2692,"node.name":"vesktop","application.name":"vesktop","application.process.binary":"electron","application.process.id":3532}}},
        {"id":109,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Stream/Output/Audio","object.serial":2822,"node.name":"Google Chrome","application.name":"Google Chrome","application.process.binary":"chrome","application.process.id":81986}}},
        {"id":110,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Stream/Output/Audio","object.serial":2823,"node.name":"Google Chrome","application.name":"Google Chrome","application.process.binary":"chrome","application.process.id":81986}}},
        {"id":111,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Stream/Output/Audio","object.serial":2900,"node.name":"spotify","application.name":"spotify"}}},
        {"id":112,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Stream/Input/Audio","object.serial":2901,"node.name":"vesktop","application.name":"vesktop","application.process.binary":"electron"}}},
        {"id":113,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Stream/Output/Audio","object.serial":2902,"node.name":"recorder-monitor"}}},
        {"id":114,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Stream/Output/Audio","object.serial":2903,"node.name":"x","application.name":"Me","application.process.id":42}}},
        {"id":115,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Audio/Sink","node.name":"alsa_output.x"}}}
    ]"#;

    /// Plays a very quiet (-54 dBFS) tone as a fake application through
    /// `pw-cat --playback`, captures it, restarts the "app" and checks that the
    /// source re-attaches. Needs PipeWire: `cargo test -- --ignored live_app`.
    #[test]
    #[ignore]
    fn live_app_capture_reattaches() {
        use std::io::Write;
        use std::process::{Command, Stdio};
        const AMP: f32 = 0.002;
        fn play() -> std::process::Child {
            let mut c = Command::new("pw-cat")
                .args(["--playback", "--raw", "--format", "f32", "--rate", "48000", "--channels", "2", "-P"])
                .arg("{ application.name=\"Recorder Test Tone\" application.process.binary=recorder-test-tone node.name=rtt-tone }")
                .arg("-")
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdin = c.stdin.take().unwrap();
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                for i in 0..48_000 * 10 {
                    let v = (i as f32 * 1000.0 / 48_000.0 * std::f32::consts::TAU).sin() * AMP;
                    buf.extend_from_slice(&v.to_le_bytes());
                    buf.extend_from_slice(&v.to_le_bytes());
                }
                let _ = stdin.write_all(&buf);
            });
            c
        }
        let peak_after = |src: &mut Box<dyn AudioSource>, ms: u64| {
            let mut out = Vec::new();
            src.drain(&mut out);
            out.clear();
            std::thread::sleep(Duration::from_millis(ms));
            src.drain(&mut out);
            (out.len() / 2, out.iter().fold(0f32, |m, v| m.max(v.abs())))
        };
        let fmt = AudioFormat::default();
        let mut src = app_capture("pw-app:recorder-test-tone", fmt).unwrap();
        let (n, peak) = peak_after(&mut src, 500);
        println!("before app starts: {n} frames, peak {peak}");
        assert_eq!(peak, 0.0);

        let mut p = play();
        std::thread::sleep(Duration::from_millis(500));
        let apps = list_applications();
        println!("apps: {apps:?}");
        assert!(apps.iter().any(|a| a.id == "pw-app:recorder-test-tone" && a.name == "Recorder Test Tone"));
        std::thread::sleep(Duration::from_millis(2200));
        let (n, peak) = peak_after(&mut src, 800);
        println!("playing: {n} frames, peak {peak}");
        assert!(n > 48_000 / 2, "{n} frames");
        assert!((peak - AMP).abs() < AMP * 0.2, "peak {peak}");

        let _ = p.kill();
        let _ = p.wait();
        std::thread::sleep(Duration::from_millis(2500));
        let (n, peak) = peak_after(&mut src, 300);
        println!("app stopped: {n} frames, peak {peak}");
        assert_eq!(peak, 0.0, "must not fall back to another source");

        let mut p = play();
        std::thread::sleep(Duration::from_millis(2500));
        let (n, peak) = peak_after(&mut src, 800);
        println!("app restarted: {n} frames, peak {peak}");
        assert!((peak - AMP).abs() < AMP * 0.2, "peak {peak}");
        let _ = p.kill();
        let _ = p.wait();
    }

    #[test]
    fn parses_and_groups_streams() {
        let v: Value = serde_json::from_str(DUMP).unwrap();
        let streams = parse_app_streams(&v, 42);
        assert_eq!(streams.len(), 4, "{streams:?}");
        assert_eq!(streams[0], AppStream { key: "vesktop".into(), name: "vesktop".into(), target: "2692".into() });
        assert_eq!(streams[1].key, "chrome");
        assert_eq!(streams[2].target, "2823");
        assert_eq!(streams[3].key, "spotify");
        let apps = apps_from_streams(&streams);
        assert_eq!(
            apps,
            vec![
                DeviceInfo { id: "pw-app:chrome".into(), name: "Google Chrome".into() },
                DeviceInfo { id: "pw-app:spotify".into(), name: "spotify".into() },
                DeviceInfo { id: "pw-app:vesktop".into(), name: "vesktop".into() },
            ]
        );
        assert!(matches(&streams[1], "pw-app:chrome"));
        assert!(matches(&streams[1], "chrome"));
        assert!(!matches(&streams[1], "pw-app:chromium"));
    }
}

#[cfg(test)]
mod summing_tests {
    use std::collections::{BTreeMap, VecDeque};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    use recorder_core::{AudioFormat, AudioSource};

    use super::{AppSource, Attached};

    /// Delivers a scripted chunk (possibly empty) on each drain call.
    struct Scripted {
        chunks: VecDeque<Vec<f32>>,
    }

    impl AudioSource for Scripted {
        fn drain(&mut self, out: &mut Vec<f32>) {
            if let Some(c) = self.chunks.pop_front() {
                out.extend(c);
            }
        }
        fn format(&self) -> AudioFormat {
            AudioFormat { sample_rate: 48_000, channels: 1 }
        }
    }

    fn source(streams: Vec<Vec<Vec<f32>>>) -> AppSource {
        let attached: Attached = streams
            .into_iter()
            .enumerate()
            .map(|(i, chunks)| {
                (i.to_string(), Box::new(Scripted { chunks: chunks.into() }) as Box<dyn AudioSource>)
            })
            .collect();
        AppSource {
            fmt: AudioFormat { sample_rate: 48_000, channels: 1 },
            attached: Arc::new(Mutex::new(attached)),
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
            scratch: Vec::new(),
            pending: BTreeMap::new(),
        }
    }

    #[test]
    fn streams_delivering_at_different_times_are_summed_not_concatenated() {
        // Stream A delivers on even calls, stream B on odd calls: 4 samples
        // of real time each, values 1.0 and 10.0.
        let a = vec![vec![1.0; 4], vec![], vec![1.0; 4], vec![]];
        let b = vec![vec![], vec![10.0; 4], vec![], vec![10.0; 4]];
        let mut src = source(vec![a, b]);
        let mut out = Vec::new();
        for _ in 0..4 {
            src.drain(&mut out);
        }
        // 8 samples of real time came in, so 8 go out, each the sum.
        assert_eq!(out, vec![11.0; 8]);
    }

    #[test]
    fn a_single_stream_passes_straight_through() {
        let mut src = source(vec![vec![vec![0.5; 3], vec![0.25; 2]]]);
        let mut out = Vec::new();
        src.drain(&mut out);
        src.drain(&mut out);
        assert_eq!(out, vec![0.5, 0.5, 0.5, 0.25, 0.25]);
    }
}
