//! Linux PipeWire / PulseAudio integration via command-line tools:
//! `pw-dump` / `pactl` for enumeration, `pw-cat --record` / `ffmpeg -f pulse` for
//! capture (including monitors of output sinks = desktop audio) and `pw-cat`
//! for monitoring playback to a specific sink.
//!
//! Device id prefixes:
//! * `pw-node:<node.name>` — PipeWire node (sink or source)
//! * `pa:<name>`           — PulseAudio sink/source name (when only pactl exists)

use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{bail, Context};
use recorder_core::{AudioFormat, AudioSource, DeviceInfo};
use serde_json::Value;

use crate::process::{configure_command, ffmpeg_pcm_out_args, find_program, spawn_pcm_source};

pub const PW_PREFIX: &str = "pw-node:";
pub const PA_PREFIX: &str = "pa:";

const STARTUP_CHECK: Duration = Duration::from_millis(200);

pub(crate) fn run_json(program: &str, args: &[&str]) -> Option<Value> {
    let path = find_program(program)?;
    let mut cmd = Command::new(path);
    cmd.args(args).stdin(Stdio::null()).stderr(Stdio::null());
    configure_command(&mut cmd);
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

#[derive(Debug, Clone, PartialEq, Eq, Copy)]
enum Kind {
    Sink,
    Source,
}

/// Parse `pw-dump` output into (sinks or sources), default first.
fn parse_pw_dump(v: &Value, kind: Kind) -> Vec<DeviceInfo> {
    let class = match kind {
        Kind::Sink => "Audio/Sink",
        Kind::Source => "Audio/Source",
    };
    let default_key = match kind {
        Kind::Sink => "default.audio.sink",
        Kind::Source => "default.audio.source",
    };
    let Some(arr) = v.as_array() else { return Vec::new() };
    let mut default_name: Option<String> = None;
    let mut out = Vec::new();
    for o in arr {
        let ty = o.get("type").and_then(Value::as_str).unwrap_or("");
        if ty == "PipeWire:Interface:Metadata" {
            if let Some(md) = o.get("metadata").and_then(Value::as_array) {
                for m in md {
                    if m.get("key").and_then(Value::as_str) == Some(default_key) {
                        let val = m.get("value");
                        let name = val
                            .and_then(|v| v.get("name"))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .or_else(|| {
                                // value may be a JSON string
                                val.and_then(Value::as_str)
                                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                                    .and_then(|v| v.get("name").and_then(Value::as_str).map(str::to_string))
                            });
                        if name.is_some() {
                            default_name = name;
                        }
                    }
                }
            }
            continue;
        }
        if ty != "PipeWire:Interface:Node" {
            continue;
        }
        let Some(props) = o.get("info").and_then(|i| i.get("props")) else { continue };
        if props.get("media.class").and_then(Value::as_str) != Some(class) {
            continue;
        }
        let Some(name) = props.get("node.name").and_then(Value::as_str) else { continue };
        let desc = props
            .get("node.description")
            .or_else(|| props.get("node.nick"))
            .and_then(Value::as_str)
            .unwrap_or(name);
        out.push(DeviceInfo { id: format!("{PW_PREFIX}{name}"), name: desc.to_string() });
    }
    if let Some(def) = default_name {
        let id = format!("{PW_PREFIX}{def}");
        if let Some(pos) = out.iter().position(|d| d.id == id) {
            let d = out.remove(pos);
            out.insert(0, d);
        }
    }
    out
}

fn parse_pactl(v: &Value, kind: Kind) -> Vec<DeviceInfo> {
    let Some(arr) = v.as_array() else { return Vec::new() };
    arr.iter()
        .filter_map(|o| {
            let name = o.get("name")?.as_str()?;
            // Skip monitor sources in the input list; desktop audio is offered via sinks.
            if kind == Kind::Source && (name.ends_with(".monitor") || o.get("monitor_of_sink").and_then(Value::as_str).is_some_and(|s| s != "n/a")) {
                return None;
            }
            let desc = o.get("description").and_then(Value::as_str).unwrap_or(name);
            Some(DeviceInfo { id: format!("{PA_PREFIX}{name}"), name: desc.to_string() })
        })
        .collect()
}

fn list(kind: Kind) -> Option<Vec<DeviceInfo>> {
    if let Some(v) = run_json("pw-dump", &[]) {
        let l = parse_pw_dump(&v, kind);
        if !l.is_empty() {
            return Some(l);
        }
    }
    let what = if kind == Kind::Sink { "sinks" } else { "sources" };
    let v = run_json("pactl", &["-f", "json", "list", what])?;
    let l = parse_pactl(&v, kind);
    (!l.is_empty()).then_some(l)
}

/// PipeWire/Pulse input sources, or None if neither is reachable.
pub fn list_sources() -> Option<Vec<DeviceInfo>> {
    list(Kind::Source)
}

/// PipeWire/Pulse output sinks (desktop audio candidates), or None.
pub fn list_sinks() -> Option<Vec<DeviceInfo>> {
    list(Kind::Sink)
}

fn pw_record(target: Option<&str>, capture_sink: bool, fmt: AudioFormat, label: &str) -> anyhow::Result<Box<dyn AudioSource>> {
    // `pw-cat --record` rather than `pw-record`: on PipeWire 1.6 the latter
    // was observed to deliver only silence in raw stdout mode.
    let prog = find_program("pw-cat").context("pw-cat not found")?;
    let mut args: Vec<String> = vec![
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
        format!(
            "{{ node.name=recorder-{label} media.name=\"Recorder {label}\"{} }}",
            if capture_sink { " stream.capture.sink=true" } else { "" }
        ),
    ];
    if let Some(t) = target {
        args.extend(["--target".into(), t.into()]);
    }
    args.push("-".into());
    spawn_pcm_source(&prog, &args, fmt, label, STARTUP_CHECK)
}

fn ffmpeg_pulse(input: &str, fmt: AudioFormat, label: &str) -> anyhow::Result<Box<dyn AudioSource>> {
    let prog = find_program("ffmpeg").context("ffmpeg not found")?;
    let mut args: Vec<String> = ["-nostdin", "-hide_banner", "-loglevel", "error", "-fragment_size", "1920", "-f", "pulse", "-i"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    args.push(input.to_string());
    args.extend(ffmpeg_pcm_out_args(fmt));
    spawn_pcm_source(&prog, &args, fmt, label, STARTUP_CHECK)
}

/// Desktop audio: capture the monitor of an output sink.
/// `device`: None = default sink, `pw-node:NAME`, or `pa:NAME`.
pub fn desktop_capture(device: Option<&str>, fmt: AudioFormat) -> anyhow::Result<Box<dyn AudioSource>> {
    let (pw_target, pulse_input) = match device {
        None => (None, "@DEFAULT_MONITOR@".to_string()),
        Some(d) if d.starts_with(PW_PREFIX) => {
            let n = &d[PW_PREFIX.len()..];
            (Some(n), format!("{n}.monitor"))
        }
        Some(d) if d.starts_with(PA_PREFIX) => {
            let n = &d[PA_PREFIX.len()..];
            return ffmpeg_pulse(&format!("{n}.monitor"), fmt, "desktop-audio");
        }
        Some(d) => bail!("not a PipeWire/Pulse sink id: {d}"),
    };
    match pw_record(pw_target, true, fmt, "desktop-audio") {
        Ok(s) => Ok(s),
        Err(e) => {
            log::warn!("pw-cat desktop capture failed ({e:#}); trying ffmpeg pulse");
            ffmpeg_pulse(&pulse_input, fmt, "desktop-audio")
        }
    }
}

/// Capture a PipeWire/Pulse input source by id (`pw-node:` / `pa:`), or the
/// default source when `device` is None.
pub fn source_capture(device: Option<&str>, fmt: AudioFormat) -> anyhow::Result<Box<dyn AudioSource>> {
    let (pw_target, pulse_input) = match device {
        None => (None, "default".to_string()),
        Some(d) if d.starts_with(PW_PREFIX) => {
            let n = &d[PW_PREFIX.len()..];
            (Some(n), n.to_string())
        }
        Some(d) if d.starts_with(PA_PREFIX) => return ffmpeg_pulse(&d[PA_PREFIX.len()..], fmt, "audio-input"),
        Some(d) => bail!("not a PipeWire/Pulse source id: {d}"),
    };
    match pw_record(pw_target, false, fmt, "audio-input") {
        Ok(s) => Ok(s),
        Err(e) => {
            log::warn!("pw-cat input capture failed ({e:#}); trying ffmpeg pulse");
            ffmpeg_pulse(&pulse_input, fmt, "audio-input")
        }
    }
}

/// Monitoring playback to a specific PipeWire sink via `pw-cat --playback`.
/// Returns a child that reads f32le PCM in `fmt` from stdin.
pub fn pw_playback(target: &str, fmt: AudioFormat) -> anyhow::Result<std::process::Child> {
    let name = target.strip_prefix(PW_PREFIX).unwrap_or(target);
    let prog = find_program("pw-cat").context("pw-cat not found")?;
    let mut cmd = Command::new(prog);
    cmd.args([
        "--playback",
        "--raw",
        "--format",
        "f32",
        "--rate",
        &fmt.sample_rate.to_string(),
        "--channels",
        &fmt.channels.to_string(),
        "--latency",
        "20ms",
        "-P",
        "{ node.name=recorder-monitor media.name=\"Recorder monitor\" }",
        "--target",
        name,
        "-",
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    configure_command(&mut cmd);
    Ok(cmd.spawn()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pw_dump() {
        let v: Value = serde_json::from_str(
            r#"[
            {"id":1,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Audio/Sink","node.name":"a","node.description":"Speakers A"}}},
            {"id":2,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Audio/Sink","node.name":"b","node.description":"Headset B"}}},
            {"id":3,"type":"PipeWire:Interface:Node","info":{"props":{"media.class":"Audio/Source","node.name":"mic","node.description":"Mic"}}},
            {"id":4,"type":"PipeWire:Interface:Metadata","metadata":[{"subject":0,"key":"default.audio.sink","type":"Spa:String:JSON","value":{"name":"b"}}]}
        ]"#,
        )
        .unwrap();
        let sinks = parse_pw_dump(&v, Kind::Sink);
        assert_eq!(sinks.len(), 2);
        assert_eq!(sinks[0], DeviceInfo { id: "pw-node:b".into(), name: "Headset B".into() });
        let srcs = parse_pw_dump(&v, Kind::Source);
        assert_eq!(srcs, vec![DeviceInfo { id: "pw-node:mic".into(), name: "Mic".into() }]);
    }

    #[test]
    fn parses_pactl() {
        let v: Value = serde_json::from_str(
            r#"[{"name":"alsa_input.x","description":"Mic"},{"name":"alsa_output.y.monitor","description":"Monitor of Y","monitor_of_sink":"alsa_output.y"}]"#,
        )
        .unwrap();
        let srcs = parse_pactl(&v, Kind::Source);
        assert_eq!(srcs, vec![DeviceInfo { id: "pa:alsa_input.x".into(), name: "Mic".into() }]);
    }
}
