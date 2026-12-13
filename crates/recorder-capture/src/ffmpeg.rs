//! Sources decoded by a spawned `ffmpeg` process writing raw RGBA to stdout:
//! media files and webcams (V4L2 on Linux, DirectShow on Windows).

use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use parking_lot::Mutex;
use recorder_core::process::ProcessTree;
use recorder_core::DeviceInfo;

use crate::{ThreadCtx, ThreadedSource};

const DEFAULT_CAM_W: u32 = 1280;
const DEFAULT_CAM_H: u32 = 720;
const DEFAULT_CAM_FPS: u32 = 30;

/// A `Command` for an external tool that never pops up a console on Windows.
pub(crate) fn tool_command(program: &str) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// What to do when ffmpeg exits after having produced frames.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Restart {
    /// Keep showing the last frame (non-looping media).
    Never,
    /// Respawn (device glitches, looping media hiccups).
    Always,
}

/// `-vf` filter that fits the input into exactly `w`x`h` without stretching.
fn fit_filter(w: u32, h: u32) -> String {
    format!("scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1")
}

/// Common output arguments: raw RGBA frames of exactly `w`x`h` on stdout.
fn output_args(w: u32, h: u32) -> Vec<String> {
    [
        "-an",
        "-sn",
        "-vf",
        &fit_filter(w, h),
        "-f",
        "rawvideo",
        "-pix_fmt",
        "rgba",
        "-",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// Spawn a thread that runs ffmpeg with one of `variants` (input arguments),
/// trying the next variant whenever a run produces no frames.
fn spawn_ffmpeg(
    name: &str,
    variants: Vec<Vec<String>>,
    w: u32,
    h: u32,
    restart: Restart,
) -> anyhow::Result<ThreadedSource> {
    let child: Arc<Mutex<Option<(Child, ProcessTree)>>> = Arc::new(Mutex::new(None));
    let child_t = child.clone();
    let label = name.to_owned();
    let src = ThreadedSource::spawn(name, true, move |ctx| {
        run_ffmpeg(ctx, &label, variants, w, h, restart, child_t)
    })?;
    Ok(src.with_on_stop(move || {
        if let Some((c, tree)) = child.lock().as_mut() {
            tree.kill(c);
        }
    }))
}

fn run_ffmpeg(
    ctx: ThreadCtx,
    label: &str,
    variants: Vec<Vec<String>>,
    w: u32,
    h: u32,
    restart: Restart,
    child_slot: Arc<Mutex<Option<(Child, ProcessTree)>>>,
) {
    let frame_bytes = w as usize * h as usize * 4;
    let mut variant = 0usize;
    let mut failures = 0u32;
    while !ctx.stopped() {
        let mut args: Vec<String> = vec![
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-nostdin".into(),
        ];
        args.extend(variants[variant].iter().cloned());
        args.extend(output_args(w, h));
        log::debug!("{label}: ffmpeg {}", args.join(" "));

        let spawned = tool_command("ffmpeg")
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match spawned {
            Ok(c) => c,
            Err(e) => {
                log::error!("{label}: failed to start ffmpeg: {e}");
                if !ctx.sleep(Duration::from_secs(5)) {
                    break;
                }
                continue;
            }
        };
        let mut stdout = child.stdout.take().expect("piped stdout");
        if let Some(stderr) = child.stderr.take() {
            let label = label.to_owned();
            std::thread::spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    log::warn!("{label}: ffmpeg: {line}");
                }
            });
        }
        let tree = ProcessTree::track(&child);
        *child_slot.lock() = Some((child, tree));
        if ctx.stopped() {
            break;
        }

        let mut frames = 0u64;
        loop {
            let mut buf = vec![0u8; frame_bytes];
            if stdout.read_exact(&mut buf).is_err() {
                break;
            }
            frames += 1;
            ctx.publish(w, h, buf);
            if ctx.stopped() {
                break;
            }
        }
        if let Some((mut c, mut tree)) = child_slot.lock().take() {
            tree.kill(&mut c);
        }
        if ctx.stopped() {
            break;
        }

        if frames == 0 {
            failures += 1;
            variant = (variant + 1) % variants.len();
            let backoff = if variant == 0 {
                Duration::from_secs(u64::from(failures.min(5)))
            } else {
                Duration::ZERO
            };
            if restart == Restart::Never && failures as usize >= variants.len() * 2 {
                log::error!("{label}: ffmpeg produced no frames; giving up");
                break;
            }
            if !ctx.sleep(backoff) {
                break;
            }
            continue;
        }
        failures = 0;
        match restart {
            Restart::Never => break,
            Restart::Always => {
                log::info!("{label}: ffmpeg exited after {frames} frames, restarting");
                if !ctx.sleep(Duration::from_millis(500)) {
                    break;
                }
            }
        }
    }
    if let Some((mut c, mut tree)) = child_slot.lock().take() {
        tree.kill(&mut c);
    }
}

// ---------------------------------------------------------------------------
// Media files
// ---------------------------------------------------------------------------

/// Probe the display size of the first video stream (rotation applied).
pub(crate) fn probe_video_size(path: &Path) -> anyhow::Result<(u32, u32)> {
    let out = tool_command("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height:stream_tags=rotate:stream_side_data=rotation",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .context("running ffprobe (is ffmpeg installed?)")?;
    if !out.status.success() {
        anyhow::bail!(
            "ffprobe failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    parse_probe(&String::from_utf8_lossy(&out.stdout))
        .ok_or_else(|| anyhow::anyhow!("{} has no video stream", path.display()))
}

pub(crate) fn parse_probe(s: &str) -> Option<(u32, u32)> {
    let (mut w, mut h, mut rot) = (None, None, 0i64);
    for line in s.lines() {
        let Some((k, v)) = line.trim().split_once('=') else {
            continue;
        };
        match k {
            "width" => w = v.trim().parse::<u32>().ok(),
            "height" => h = v.trim().parse::<u32>().ok(),
            "rotation" | "TAG:rotate" => {
                rot = v
                    .trim()
                    .parse::<f64>()
                    .map(|r| r.round() as i64)
                    .unwrap_or(0)
            }
            _ => {}
        }
    }
    let (w, h) = (w.filter(|&w| w > 0)?, h.filter(|&h| h > 0)?);
    // Even dimensions keep scalers happy.
    let (w, h) = if rot.rem_euclid(180) == 90 {
        (h, w)
    } else {
        (w, h)
    };
    Some((w.max(2) & !1, h.max(2) & !1))
}

pub(crate) fn media_file(path: &Path, looping: bool) -> anyhow::Result<ThreadedSource> {
    if !path.exists() {
        anyhow::bail!("media file not found: {}", path.display());
    }
    let (w, h) = probe_video_size(path)?;
    let mut input: Vec<String> = vec!["-re".into()];
    if looping {
        input.extend(["-stream_loop".into(), "-1".into()]);
    }
    input.extend(["-i".into(), path.to_string_lossy().into_owned()]);
    let restart = if looping {
        Restart::Always
    } else {
        Restart::Never
    };
    spawn_ffmpeg("media", vec![input], w, h, restart)
}

// ---------------------------------------------------------------------------
// Webcams
// ---------------------------------------------------------------------------

pub(crate) fn webcam(
    device: Option<&str>,
    width: u32,
    height: u32,
    fps: u32,
) -> anyhow::Result<ThreadedSource> {
    let w = if width == 0 {
        DEFAULT_CAM_W
    } else {
        width.max(2) & !1
    };
    let h = if height == 0 {
        DEFAULT_CAM_H
    } else {
        height.max(2) & !1
    };
    let fps = if fps == 0 { DEFAULT_CAM_FPS } else { fps };
    let device = match device.filter(|d| !d.is_empty()) {
        Some(d) => d.to_owned(),
        None => list_webcams()
            .into_iter()
            .next()
            .map(|d| d.id)
            .ok_or_else(|| anyhow::anyhow!("no webcam found"))?,
    };
    spawn_ffmpeg(
        "webcam",
        webcam_variants(&device, w, h, fps),
        w,
        h,
        Restart::Always,
    )
}

/// Input argument variants, from most to least specific. If the camera does
/// not support the requested mode the next variant lets it pick its own and
/// the output filter scales to the requested size.
fn webcam_variants(device: &str, w: u32, h: u32, fps: u32) -> Vec<Vec<String>> {
    let size = format!("{w}x{h}");
    let fps = fps.to_string();
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    #[cfg(windows)]
    {
        let input = format!("video={device}");
        vec![
            s(&[
                "-f",
                "dshow",
                "-rtbufsize",
                "64M",
                "-video_size",
                &size,
                "-framerate",
                &fps,
                "-i",
                &input,
            ]),
            s(&[
                "-f",
                "dshow",
                "-rtbufsize",
                "64M",
                "-video_size",
                &size,
                "-i",
                &input,
            ]),
            s(&["-f", "dshow", "-rtbufsize", "64M", "-i", &input]),
        ]
    }
    #[cfg(not(windows))]
    {
        vec![
            s(&[
                "-f",
                "v4l2",
                "-input_format",
                "mjpeg",
                "-video_size",
                &size,
                "-framerate",
                &fps,
                "-i",
                device,
            ]),
            s(&[
                "-f",
                "v4l2",
                "-video_size",
                &size,
                "-framerate",
                &fps,
                "-i",
                device,
            ]),
            s(&["-f", "v4l2", "-i", device]),
        ]
    }
}

#[cfg(not(windows))]
pub(crate) fn list_webcams() -> Vec<DeviceInfo> {
    let mut nodes: Vec<(u32, String)> = std::fs::read_dir("/dev")
        .map(|rd| {
            rd.filter_map(Result::ok)
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    let n = name.strip_prefix("video")?.parse::<u32>().ok()?;
                    Some((n, name))
                })
                .collect()
        })
        .unwrap_or_default();
    nodes.sort();
    nodes
        .into_iter()
        .filter_map(|(_, node)| {
            let sys = Path::new("/sys/class/video4linux").join(&node);
            // Many cameras expose extra metadata nodes; capture nodes have index 0.
            if let Ok(idx) = std::fs::read_to_string(sys.join("index")) {
                if idx.trim() != "0" {
                    return None;
                }
            }
            let label = std::fs::read_to_string(sys.join("name"))
                .map(|s| s.trim().to_owned())
                .unwrap_or_else(|_| node.clone());
            Some(DeviceInfo {
                id: format!("/dev/{node}"),
                name: format!("{label} (/dev/{node})"),
            })
        })
        .collect()
}

#[cfg(windows)]
pub(crate) fn list_webcams() -> Vec<DeviceInfo> {
    let out = tool_command("ffmpeg")
        .args([
            "-hide_banner",
            "-list_devices",
            "true",
            "-f",
            "dshow",
            "-i",
            "dummy",
        ])
        .stdin(Stdio::null())
        .output();
    match out {
        Ok(o) => parse_dshow_devices(&String::from_utf8_lossy(&o.stderr))
            .into_iter()
            .map(|n| DeviceInfo {
                id: n.clone(),
                name: n,
            })
            .collect(),
        Err(e) => {
            log::warn!("listing DirectShow devices failed: {e}");
            Vec::new()
        }
    }
}

/// Extract video device names from `ffmpeg -list_devices true -f dshow` output.
/// Handles both the modern `"Name" (video)` format and the older sectioned one.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn parse_dshow_devices(stderr: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_video_section = false;
    for line in stderr.lines() {
        if line.contains("DirectShow video devices") {
            in_video_section = true;
            continue;
        }
        if line.contains("DirectShow audio devices") {
            in_video_section = false;
            continue;
        }
        if line.contains("Alternative name") {
            continue;
        }
        let Some(start) = line.find('"') else {
            continue;
        };
        let Some(len) = line[start + 1..].find('"') else {
            continue;
        };
        let name = &line[start + 1..start + 1 + len];
        let rest = &line[start + 1 + len + 1..];
        let is_video = if rest.contains("(video)") {
            true
        } else if rest.contains("(audio)") || rest.contains("(none)") {
            false
        } else {
            in_video_section
        };
        if is_video && !name.is_empty() && !out.iter().any(|n| n == name) {
            out.push(name.to_owned());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_parsing() {
        assert_eq!(parse_probe("width=1920\nheight=1080\n"), Some((1920, 1080)));
        assert_eq!(
            parse_probe("width=1920\nheight=1080\nrotation=-90\n"),
            Some((1080, 1920))
        );
        assert_eq!(parse_probe("width=101\nheight=51\n"), Some((100, 50)));
        assert_eq!(parse_probe("width=N/A\n"), None);
    }

    #[test]
    fn dshow_parsing() {
        let modern = r#"[dshow @ 0001] "Integrated Camera" (video)
[dshow @ 0001]   Alternative name "@device_pnp_\\?\usb#vid"
[dshow @ 0001] "Microphone (Realtek)" (audio)
[dshow @ 0001] "OBS Virtual Camera" (video)"#;
        assert_eq!(
            parse_dshow_devices(modern),
            vec!["Integrated Camera", "OBS Virtual Camera"]
        );
        let old = r#"[dshow @ 01] DirectShow video devices (some may be both video and audio devices)
[dshow @ 01]  "USB Cam"
[dshow @ 01] DirectShow audio devices
[dshow @ 01]  "Mic""#;
        assert_eq!(parse_dshow_devices(old), vec!["USB Cam"]);
    }

    #[test]
    fn media_file_plays_with_ffmpeg() {
        // Integration test: only runs when ffmpeg is available.
        if tool_command("ffmpeg").arg("-version").output().is_err() {
            return;
        }
        let dir =
            std::env::temp_dir().join(format!("recorder-capture-media-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("clip.mkv");
        let ok = tool_command("ffmpeg")
            .args([
                "-y",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=64x48:rate=10",
                "-t",
                "1",
            ])
            .arg(&path)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            return;
        }
        let mut src = media_file(&path, true).unwrap();
        let mut got = None;
        for _ in 0..50 {
            if let Some(f) = recorder_core::VideoSource::latest_frame(&mut src) {
                got = Some(f);
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let f = got.expect("media source produced a frame");
        assert_eq!(f.size(), (64, 48));
        drop(src);
        let _ = std::fs::remove_dir_all(dir);
    }
}
