//! Linux screen capture: xdg-desktop-portal + PipeWire on Wayland, X11 otherwise.

pub(crate) mod portal;
mod x11;

use recorder_core::{DeviceInfo, SourceConfig, VideoSource};

use crate::PORTAL_DEVICE_ID;

use portal::PortalTarget;

/// True when running inside a Wayland session (X11 capture only sees XWayland
/// clients there, so the portal is used instead).
pub(crate) fn is_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|v| v.eq_ignore_ascii_case("wayland"))
}

fn use_portal(id: Option<&str>) -> bool {
    id == Some(PORTAL_DEVICE_ID) || is_wayland()
}

pub fn create_display(
    cfg: &SourceConfig,
    monitor: Option<&str>,
    show_cursor: bool,
) -> anyhow::Result<Box<dyn VideoSource>> {
    if use_portal(monitor) {
        Ok(Box::new(portal::start(
            cfg.id,
            PortalTarget::Monitor,
            show_cursor,
        )?))
    } else {
        Ok(Box::new(x11::start(
            x11::Target::Monitor(monitor.map(str::to_owned)),
            show_cursor,
        )?))
    }
}

pub fn create_window(
    cfg: &SourceConfig,
    window: Option<&str>,
    show_cursor: bool,
) -> anyhow::Result<Box<dyn VideoSource>> {
    if use_portal(window) {
        return Ok(Box::new(portal::start(
            cfg.id,
            PortalTarget::Window,
            show_cursor,
        )?));
    }
    let id = window.ok_or_else(|| anyhow::anyhow!("no window selected"))?;
    let xid =
        x11::parse_window_id(id).ok_or_else(|| anyhow::anyhow!("invalid X11 window id {id:?}"))?;
    Ok(Box::new(x11::start(x11::Target::Window(xid), show_cursor)?))
}

fn portal_entry(what: &str) -> DeviceInfo {
    DeviceInfo {
        id: PORTAL_DEVICE_ID.to_owned(),
        name: format!("Portal: choose {what} at start"),
    }
}

pub fn list_displays() -> Vec<DeviceInfo> {
    if is_wayland() {
        return vec![portal_entry("screen")];
    }
    match x11::list_monitors() {
        Ok(list) if !list.is_empty() => list,
        Ok(_) => vec![portal_entry("screen")],
        Err(e) => {
            log::warn!("X11 monitor enumeration failed: {e}");
            vec![portal_entry("screen")]
        }
    }
}

pub fn list_windows() -> Vec<DeviceInfo> {
    if is_wayland() {
        return vec![portal_entry("window")];
    }
    match x11::list_windows() {
        Ok(list) => list,
        Err(e) => {
            log::warn!("X11 window enumeration failed: {e}");
            vec![portal_entry("window")]
        }
    }
}
