//! X11 capture via core `GetImage` (+ XFixes cursor overlay).

use std::time::{Duration, Instant};

use recorder_core::DeviceInfo;
use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, ImageFormat, ImageOrder, Window};
use x11rb::rust_connection::RustConnection;

use crate::convert::{blend_argb_premul, to_rgba, PixelLayout};
use crate::{ThreadCtx, ThreadedSource};

const FRAME_INTERVAL: Duration = Duration::from_millis(33);

#[derive(Clone, Debug)]
pub(crate) enum Target {
    /// RandR monitor name; None = primary monitor (or the whole screen).
    Monitor(Option<String>),
    Window(Window),
}

pub(crate) fn parse_window_id(id: &str) -> Option<Window> {
    let id = id.trim();
    match id.strip_prefix("0x").or_else(|| id.strip_prefix("0X")) {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => id.parse().ok(),
    }
}

fn connect() -> anyhow::Result<(RustConnection, Window)> {
    let (conn, screen) = x11rb::connect(None)?;
    let root = conn.setup().roots[screen].root;
    Ok((conn, root))
}

struct MonitorRect {
    name: String,
    primary: bool,
    x: i16,
    y: i16,
    w: u16,
    h: u16,
}

fn monitors(conn: &RustConnection, root: Window) -> anyhow::Result<Vec<MonitorRect>> {
    let reply = conn.randr_get_monitors(root, true)?.reply()?;
    let mut out = Vec::new();
    for m in reply.monitors {
        let name = conn
            .get_atom_name(m.name)?
            .reply()
            .map(|r| String::from_utf8_lossy(&r.name).into_owned())
            .unwrap_or_else(|_| format!("monitor-{}", m.name));
        out.push(MonitorRect {
            name,
            primary: m.primary,
            x: m.x,
            y: m.y,
            w: m.width,
            h: m.height,
        });
    }
    Ok(out)
}

pub(crate) fn list_monitors() -> anyhow::Result<Vec<DeviceInfo>> {
    let (conn, root) = connect()?;
    let mons = monitors(&conn, root)?;
    Ok(mons
        .into_iter()
        .map(|m| DeviceInfo {
            name: format!(
                "{} ({}x{} at {},{}){}",
                m.name,
                m.w,
                m.h,
                m.x,
                m.y,
                if m.primary { " — primary" } else { "" }
            ),
            id: m.name,
        })
        .collect())
}

fn atom(conn: &RustConnection, name: &str) -> anyhow::Result<u32> {
    Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom)
}

fn window_title(conn: &RustConnection, w: Window, net_wm_name: u32, utf8: u32) -> String {
    let get = |prop: u32, ty: u32| {
        conn.get_property(false, w, prop, ty, 0, 1024)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| String::from_utf8_lossy(&r.value).into_owned())
            .filter(|s| !s.is_empty())
    };
    get(net_wm_name, utf8)
        .or_else(|| get(AtomEnum::WM_NAME.into(), AtomEnum::STRING.into()))
        .unwrap_or_else(|| "(untitled)".to_owned())
}

pub(crate) fn list_windows() -> anyhow::Result<Vec<DeviceInfo>> {
    let (conn, root) = connect()?;
    let client_list = atom(&conn, "_NET_CLIENT_LIST")?;
    let net_wm_name = atom(&conn, "_NET_WM_NAME")?;
    let utf8 = atom(&conn, "UTF8_STRING")?;
    let reply = conn
        .get_property(false, root, client_list, AtomEnum::WINDOW, 0, u32::MAX / 4)?
        .reply()?;
    let windows: Vec<Window> = reply.value32().map(|it| it.collect()).unwrap_or_default();
    Ok(windows
        .into_iter()
        .map(|w| DeviceInfo {
            id: format!("0x{w:x}"),
            name: window_title(&conn, w, net_wm_name, utf8),
        })
        .collect())
}

pub(crate) fn start(target: Target, show_cursor: bool) -> anyhow::Result<ThreadedSource> {
    // Connect once up front so obvious failures (no X server) surface immediately.
    let (conn, root) = connect()?;
    ThreadedSource::spawn("x11", true, move |ctx| {
        if let Err(e) = run(&ctx, conn, root, target, show_cursor) {
            log::error!("X11 capture stopped: {e:#}");
        }
    })
}

/// Where to grab from and where that region sits in root coordinates.
struct Region {
    drawable: Window,
    x: i16,
    y: i16,
    w: u16,
    h: u16,
    /// Root-space origin of the region (for cursor placement).
    origin: (i32, i32),
}

fn resolve(conn: &RustConnection, root: Window, target: &Target) -> anyhow::Result<Region> {
    match target {
        Target::Monitor(name) => {
            let mons = monitors(conn, root).unwrap_or_default();
            let m = match name {
                Some(n) => mons.iter().find(|m| &m.name == n),
                None => mons.iter().find(|m| m.primary).or(mons.first()),
            };
            if let Some(m) = m {
                return Ok(Region {
                    drawable: root,
                    x: m.x,
                    y: m.y,
                    w: m.w,
                    h: m.h,
                    origin: (m.x as i32, m.y as i32),
                });
            }
            if name.is_some() {
                anyhow::bail!("monitor {name:?} not found");
            }
            let g = conn.get_geometry(root)?.reply()?;
            Ok(Region {
                drawable: root,
                x: 0,
                y: 0,
                w: g.width,
                h: g.height,
                origin: (0, 0),
            })
        }
        Target::Window(w) => {
            let g = conn.get_geometry(*w)?.reply()?;
            let t = conn.translate_coordinates(*w, root, 0, 0)?.reply()?;
            Ok(Region {
                drawable: *w,
                x: 0,
                y: 0,
                w: g.width,
                h: g.height,
                origin: (t.dst_x as i32, t.dst_y as i32),
            })
        }
    }
}

fn run(
    ctx: &ThreadCtx,
    conn: RustConnection,
    root: Window,
    target: Target,
    show_cursor: bool,
) -> anyhow::Result<()> {
    let cursor_ok = show_cursor
        && conn
            .xfixes_query_version(5, 0)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();
    let lsb = conn.setup().image_byte_order == ImageOrder::LSB_FIRST;
    let mut region: Option<(Region, Instant)> = None;

    while !ctx.stopped() {
        let tick = Instant::now();
        // Re-resolve geometry periodically (window moves/resizes, monitor changes).
        if region
            .as_ref()
            .is_none_or(|(_, at)| at.elapsed() > Duration::from_millis(500))
        {
            match resolve(&conn, root, &target) {
                Ok(r) => region = Some((r, Instant::now())),
                Err(e) => {
                    log::debug!("X11 capture target unavailable: {e}");
                    region = None;
                    if !ctx.sleep(Duration::from_secs(1)) {
                        break;
                    }
                    continue;
                }
            }
        }
        let Some((r, _)) = region.as_ref() else {
            continue;
        };
        if r.w == 0 || r.h == 0 {
            ctx.sleep(Duration::from_millis(250));
            continue;
        }

        let img = match conn
            .get_image(ImageFormat::Z_PIXMAP, r.drawable, r.x, r.y, r.w, r.h, !0)?
            .reply()
        {
            Ok(img) => img,
            Err(e) => {
                // Unmapped/minimised windows fail; retry later.
                log::debug!("GetImage failed: {e}");
                region = None;
                ctx.sleep(Duration::from_millis(250));
                continue;
            }
        };
        let format = conn
            .setup()
            .pixmap_formats
            .iter()
            .find(|f| f.depth == img.depth);
        let Some(format) = format.filter(|f| f.bits_per_pixel == 32) else {
            anyhow::bail!("unsupported X11 pixmap depth {}", img.depth);
        };
        let pad = (format.scanline_pad as usize / 8).max(1);
        let stride = (r.w as usize * 4).div_ceil(pad) * pad;
        let layout = if lsb {
            PixelLayout::Bgrx
        } else {
            PixelLayout::Xrgb
        };
        let (w, h) = (r.w as u32, r.h as u32);
        let Some(mut rgba) = to_rgba(&img.data, w, h, stride, layout) else {
            anyhow::bail!("short GetImage reply");
        };

        if cursor_ok {
            if let Ok(Ok(c)) = conn.xfixes_get_cursor_image().map(|c| c.reply()) {
                let cx = c.x as i32 - c.xhot as i32 - r.origin.0;
                let cy = c.y as i32 - c.yhot as i32 - r.origin.1;
                blend_argb_premul(
                    &mut rgba,
                    w,
                    h,
                    &c.cursor_image,
                    c.width as u32,
                    c.height as u32,
                    cx,
                    cy,
                );
            }
        }
        ctx.publish(w, h, rgba);

        let spent = tick.elapsed();
        if spent < FRAME_INTERVAL && !ctx.sleep(FRAME_INTERVAL - spent) {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_ids() {
        assert_eq!(parse_window_id("0x1a00007"), Some(0x1a00007));
        assert_eq!(parse_window_id("1234"), Some(1234));
        assert_eq!(parse_window_id("portal"), None);
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;

    /// Needs a running X server (or XWayland): `cargo test -- --ignored x11_live`.
    #[test]
    #[ignore]
    fn x11_live_capture() {
        let mons = list_monitors().unwrap();
        eprintln!("monitors: {mons:?}");
        eprintln!("windows: {}", list_windows().map(|w| w.len()).unwrap_or(0));
        let mut src = start(Target::Monitor(None), true).unwrap();
        let mut frame = None;
        for _ in 0..50 {
            frame = recorder_core::VideoSource::latest_frame(&mut src);
            if frame.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let f = frame.expect("frame");
        eprintln!("captured {}x{}", f.width, f.height);
        assert_eq!(f.data.len(), (f.width * f.height * 4) as usize);
    }
}

#[cfg(test)]
mod live_window_tests {
    use super::*;

    /// Captures the first top-level X11 window: `cargo test -- --ignored x11_live_window`.
    #[test]
    #[ignore]
    fn x11_live_window_capture() {
        let wins = list_windows().unwrap();
        let Some(w) = wins.first() else { return };
        eprintln!("window: {w:?}");
        let mut src = start(Target::Window(parse_window_id(&w.id).unwrap()), true).unwrap();
        let mut frame = None;
        for _ in 0..50 {
            frame = recorder_core::VideoSource::latest_frame(&mut src);
            if frame.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let f = frame.expect("frame");
        eprintln!("captured {}x{}", f.width, f.height);
        assert!(f.data.iter().any(|&b| b != 0));
    }
}

/// Name of the monitor whose top-left corner is at `(x, y)` (e.g. "DP-1"), if
/// the X server (XWayland on Wayland) reports one there.
pub(crate) fn monitor_at(x: i32, y: i32) -> Option<String> {
    let (conn, root) = connect().ok()?;
    monitors(&conn, root)
        .ok()?
        .into_iter()
        .find(|m| i32::from(m.x) == x && i32::from(m.y) == y)
        .map(|m| m.name)
}
