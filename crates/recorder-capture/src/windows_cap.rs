//! Windows screen/window capture via `xcap` (polling, ~60 fps).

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

pub fn create_display(
    _cfg: &SourceConfig,
    monitor: Option<&str>,
    show_cursor: bool,
) -> anyhow::Result<Box<dyn VideoSource>> {
    if show_cursor {
        log::debug!("cursor capture is not supported by the Windows capture backend");
    }
    let id = monitor
        .filter(|m| *m != crate::PORTAL_DEVICE_ID)
        .map(str::to_owned);
    // Validate up front so a bad id errors immediately.
    find_monitor(id.as_deref())?;
    Ok(Box::new(ThreadedSource::spawn(
        "display",
        true,
        move |ctx| {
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
