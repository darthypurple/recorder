//! Windows screen and window capture. Screens use our own paced DXGI Desktop
//! Duplication (`dxgi_dup`), falling back to `xcap`'s for screens it can't
//! read (HDR, rotated) and to GDI copies; windows are copied with `xcap`.

use std::time::{Duration, Instant};

use recorder_core::{DeviceInfo, SourceConfig, VideoSource};

use crate::{ThreadCtx, ThreadedSource};

const FRAME_INTERVAL: Duration = Duration::from_millis(16);

pub fn list_displays() -> Vec<DeviceInfo> {
    match xcap::Monitor::all() {
        Ok(mons) => mons
            .iter()
            .filter_map(|m| {
                let id = m.id().ok()?;
                let name = m
                    .friendly_name()
                    .or_else(|_| m.name())
                    .unwrap_or_else(|_| format!("Monitor {id}"));
                let (w, h) = (m.width().unwrap_or(0), m.height().unwrap_or(0));
                let primary = if m.is_primary().unwrap_or(false) {
                    " — primary"
                } else {
                    ""
                };
                Some(DeviceInfo {
                    id: id.to_string(),
                    name: format!("{name} ({w}x{h}){primary}"),
                })
            })
            .collect(),
        Err(e) => {
            log::warn!("monitor enumeration failed: {e}");
            Vec::new()
        }
    }
}

pub fn list_windows() -> Vec<DeviceInfo> {
    match xcap::Window::all() {
        Ok(wins) => wins
            .iter()
            .filter(|w| !w.is_minimized().unwrap_or(false))
            .filter_map(|w| {
                let id = w.id().ok()?;
                let title = w.title().unwrap_or_default();
                if title.is_empty() {
                    return None;
                }
                let app = w.app_name().unwrap_or_default();
                let name = if app.is_empty() {
                    title
                } else {
                    format!("[{app}] {title}")
                };
                Some(DeviceInfo {
                    id: id.to_string(),
                    name,
                })
            })
            .collect(),
        Err(e) => {
            log::warn!("window enumeration failed: {e}");
            Vec::new()
        }
    }
}

fn find_monitor(id: Option<&str>) -> anyhow::Result<xcap::Monitor> {
    let mons = xcap::Monitor::all()?;
    let found = match id {
        Some(id) => mons
            .into_iter()
            .find(|m| m.id().ok().map(|i| i.to_string()).as_deref() == Some(id)),
        None => {
            let mut mons = mons;
            let idx = mons
                .iter()
                .position(|m| m.is_primary().unwrap_or(false))
                .unwrap_or(0);
            (!mons.is_empty()).then(|| mons.swap_remove(idx))
        }
    };
    found.ok_or_else(|| anyhow::anyhow!("monitor {id:?} not found"))
}

fn find_window(id: &str) -> anyhow::Result<xcap::Window> {
    xcap::Window::all()?
        .into_iter()
        .find(|w| w.id().ok().map(|i| i.to_string()).as_deref() == Some(id))
        .ok_or_else(|| anyhow::anyhow!("window {id} not found"))
}

fn poll_loop(ctx: &ThreadCtx, mut grab: impl FnMut() -> anyhow::Result<xcap::image::RgbaImage>) {
    while !ctx.stopped() {
        if !ctx.wanted() {
            // Nobody needs pictures right now: don't copy any.
            if !ctx.sleep(Duration::from_millis(50)) {
                break;
            }
            continue;
        }
        let tick = Instant::now();
        match grab() {
            Ok(img) => {
                let (w, h) = img.dimensions();
                ctx.publish(w, h, img.into_raw());
            }
            Err(e) => {
                log::debug!("capture failed: {e}");
                if !ctx.sleep(Duration::from_millis(500)) {
                    break;
                }
                continue;
            }
        }
        let spent = tick.elapsed();
        if spent < FRAME_INTERVAL && !ctx.sleep(FRAME_INTERVAL - spent) {
            break;
        }
    }
}

/// Streams the monitor through xcap's DXGI recorder until the source stops.
/// Returns false if streaming could not start at all (the caller then falls
/// back to GDI). A lost session (resolution change, secure desktop, driver
/// reset) is restarted.
fn stream_display(ctx: &ThreadCtx, id: Option<&str>) -> bool {
    use std::sync::mpsc::RecvTimeoutError;
    let mut started_once = false;
    while !ctx.stopped() {
        // Nobody needs pictures (window hidden, recording captures on the
        // graphics card): hold no capture session and copy nothing.
        if !ctx.wanted() {
            if !ctx.sleep(Duration::from_millis(50)) {
                break;
            }
            continue;
        }
        let session = find_monitor(id).and_then(|m| {
            let opts = xcap::VideoRecorderOptions::default().fps(60);
            let (rec, rx) = m.video_recorder_with_options(opts)?;
            rec.start()?;
            Ok((rec, rx))
        });
        let (rec, rx) = match session {
            Ok(s) => s,
            Err(e) if !started_once => {
                log::debug!("DXGI capture failed to start: {e}");
                return false;
            }
            Err(e) => {
                log::debug!("DXGI capture restart failed: {e}");
                if !ctx.sleep(Duration::from_millis(500)) {
                    break;
                }
                continue;
            }
        };
        if !started_once {
            log::info!("screen capture: DXGI desktop duplication");
        } else {
            log::debug!("screen capture running");
        }
        started_once = true;
        let mut idle = false;
        loop {
            if ctx.stopped() {
                break;
            }
            if !ctx.wanted() {
                log::debug!("screen capture paused: nothing needs it");
                idle = true;
                break;
            }
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(f) => {
                    if !f.raw.is_empty() {
                        ctx.publish(f.width, f.height, f.raw);
                    } else if let Some(hdr) = f.hdr {
                        let img = hdr.to_sdr();
                        let (w, h) = img.dimensions();
                        ctx.publish(w, h, img.into_raw());
                    }
                }
                // Nothing changed on screen; the last frame stays published.
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    log::debug!("DXGI capture session ended; restarting");
                    break;
                }
            }
        }
        let _ = rec.stop();
        if !idle && !ctx.stopped() && !ctx.sleep(Duration::from_millis(200)) {
            break;
        }
    }
    true
}

pub fn create_display(
    _cfg: &SourceConfig,
    monitor: Option<&str>,
    show_cursor: bool,
) -> anyhow::Result<Box<dyn VideoSource>> {
    let id = monitor
        .filter(|m| *m != crate::PORTAL_DEVICE_ID)
        .map(str::to_owned);
    // Validate up front so a bad id errors immediately.
    find_monitor(id.as_deref())?;
    Ok(Box::new(ThreadedSource::spawn(
        "display",
        true,
        move |ctx| {
            // Stream frames with DXGI Desktop Duplication: complete frames
            // straight from the compositor, including GPU-drawn games and
            // video. Per-frame GDI copies (below) can catch those mid-update
            // or black, which made the preview flicker.
            // Our own paced duplication copies only the frames used;
            // xcap's (which copies every screen update) handles rotated and
            // HDR screens.
            let handle = find_monitor(id.as_deref()).ok().and_then(|m| m.id().ok());
            if handle.is_some_and(|h| crate::dxgi_dup::stream(&ctx, h, 60, show_cursor)) {
                return;
            }
            if show_cursor {
                log::debug!("this screen capture can't show the mouse pointer");
            }
            if stream_display(&ctx, id.as_deref()) {
                return;
            }
            log::warn!("DXGI screen capture unavailable; using GDI copies");
            // xcap handles are not Send; look the monitor up on the capture thread.
            let mut mon = None;
            poll_loop(&ctx, || {
                if mon.is_none() {
                    mon = Some(find_monitor(id.as_deref())?);
                }
                let r = mon.as_ref().expect("set above").capture_image();
                if r.is_err() {
                    mon = None;
                }
                Ok(r?)
            })
        },
    )?))
}

pub fn create_window(
    _cfg: &SourceConfig,
    window: Option<&str>,
    _show_cursor: bool,
) -> anyhow::Result<Box<dyn VideoSource>> {
    let id = window
        .filter(|w| *w != crate::PORTAL_DEVICE_ID)
        .ok_or_else(|| anyhow::anyhow!("no window selected"))?
        .to_owned();
    find_window(&id)?;
    Ok(Box::new(ThreadedSource::spawn(
        "window",
        true,
        move |ctx| {
            let mut win = None;
            poll_loop(&ctx, || {
                if win.is_none() {
                    win = Some(find_window(&id)?);
                }
                let r = win.as_ref().expect("set above").capture_image();
                if r.is_err() {
                    win = None;
                }
                Ok(r?)
            })
        },
    )?))
}

/// The Desktop Duplication output showing `monitor` (None = primary), numbered
/// the way ffmpeg's `ddagrab` numbers them: the outputs of the default graphics
/// adapter. None when the monitor is on another adapter, is rotated, or is unknown.
pub fn gpu_output(monitor: Option<&str>) -> Option<crate::GpuOutput> {
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED};
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};

    let id = monitor.filter(|m| *m != crate::PORTAL_DEVICE_ID);
    // xcap's monitor id is the HMONITOR handle, truncated to 32 bits.
    let handle = find_monitor(id).ok()?.id().ok()?;
    // SAFETY: plain DXGI enumeration calls on objects owned by this function.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let adapter = factory.EnumAdapters1(0).ok()?;
        let mut index = 0;
        while let Ok(output) = adapter.EnumOutputs(index) {
            let desc = output.GetDesc().ok()?;
            if desc.Monitor.0 as usize as u32 == handle {
                if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY && desc.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED {
                    return None;
                }
                let r = desc.DesktopCoordinates;
                return Some(crate::GpuOutput {
                    index,
                    monitor: desc.Monitor.0 as usize as u64,
                    width: (r.right - r.left).max(0) as u32,
                    height: (r.bottom - r.top).max(0) as u32,
                });
            }
            index += 1;
        }
    }
    None
}
