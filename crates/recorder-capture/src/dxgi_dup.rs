//! Paced DXGI Desktop Duplication.
//!
//! A monitor's duplication offers a new image every time the screen updates:
//! on a 240 Hz monitor with a game running that is 240 a second. Copying each
//! one to the CPU (as a general-purpose capture library does) costs the game
//! GPU time and the CPU about 2 GB/s of copying, though only 60 a second are
//! used. Here an image is only taken once the last one was used, at most
//! `fps` times a second, so the cost follows what the app draws (60 a second
//! while recording, a few for a background preview), not the monitor's
//! refresh rate.

use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use windows::core::Interface;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_FLAG_DO_NOT_WAIT, D3D11_MAP_READ,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, DXGI_FORMAT_R16G16B16A16_FLOAT,
    DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput1, IDXGIOutput5, IDXGIOutputDuplication, IDXGIResource,
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_ERROR_WAS_STILL_DRAWING, DXGI_OUTDUPL_FRAME_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_INFO, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
};

use crate::ThreadCtx;

/// What one attempt to take a frame produced.
enum Grab {
    Frame(u32, u32, Vec<u8>),
    /// The screen did not change within the timeout.
    Unchanged,
    /// The duplication stopped (mode change, secure desktop, driver reset).
    Lost,
}

struct Duplication {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    dup: IDXGIOutputDuplication,
    staging: Option<(ID3D11Texture2D, u32, u32, DXGI_FORMAT)>,
    /// No image has been taken from this duplication yet.
    fresh: bool,
    /// The mouse pointer to draw, when asked for.
    cursor: Option<Cursor>,
    monitor: HMONITOR,
    /// Tone map for an HDR desktop, made on its first image.
    hdr: Option<Box<[u8]>>,
}

impl Duplication {
    /// Duplicate the output showing the monitor whose HMONITOR, truncated to
    /// 32 bits, is `monitor` (xcap's monitor id).
    fn open(monitor: u32, show_cursor: bool) -> anyhow::Result<Self> {
        // SAFETY: COM calls on objects this function owns; out-pointers are locals.
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
            let mut a = 0;
            while let Ok(adapter) = factory.EnumAdapters1(a) {
                let mut o = 0;
                while let Ok(output) = adapter.EnumOutputs(o) {
                    o += 1;
                    let desc = output.GetDesc()?;
                    if desc.Monitor.0 as usize as u32 != monitor {
                        continue;
                    }
                    if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY && desc.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED {
                        bail!("rotated monitors are not handled here");
                    }
                    let mut device = None;
                    let mut context = None;
                    D3D11CreateDevice(
                        &adapter,
                        D3D_DRIVER_TYPE_UNKNOWN,
                        HMODULE::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        None,
                        D3D11_SDK_VERSION,
                        Some(&mut device),
                        None,
                        Some(&mut context),
                    )?;
                    let device = device.context("no Direct3D device")?;
                    let context = context.context("no Direct3D context")?;
                    // An HDR desktop arrives as 16-bit float (scRGB) and is
                    // tone-mapped below. DuplicateOutput1 (Windows 10 1703, a
                    // per-monitor DPI-aware process, as the app is) says so;
                    // plain DuplicateOutput is the fallback.
                    let dup = match output.cast::<IDXGIOutput5>().and_then(|o5| {
                        o5.DuplicateOutput1(&device, 0, &[DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT])
                    }) {
                        Ok(dup) => dup,
                        Err(_) => output.cast::<IDXGIOutput1>()?.DuplicateOutput(&device)?,
                    };
                    return Ok(Self {
                        device,
                        context,
                        dup,
                        staging: None,
                        fresh: true,
                        cursor: show_cursor.then(Cursor::default),
                        monitor: desc.Monitor,
                        hdr: None,
                    });
                }
                a += 1;
            }
        }
        bail!("monitor {monitor} has no Desktop Duplication output")
    }

    /// Take the current screen image, waiting up to `timeout` for a change.
    fn grab(&mut self, ctx: &ThreadCtx, timeout: Duration) -> anyhow::Result<Grab> {
        // SAFETY: COM calls on owned objects. The mapped pointer is read only
        // between Map and Unmap, within RowPitch * height bytes.
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            match self.dup.AcquireNextFrame(timeout.as_millis() as u32, &mut info, &mut resource) {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(Grab::Unchanged),
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => return Ok(Grab::Lost),
                Err(e) => return Err(e.into()),
            }
            let pointer_changed = match &mut self.cursor {
                Some(cursor) => match cursor.update(&self.dup, &info) {
                    Ok(changed) => changed,
                    Err(e) => {
                        log::debug!("mouse pointer not read: {e:#}");
                        false
                    }
                },
                None => false,
            };
            // Nothing new to show (only an unseen mouse moved). The first
            // image is always taken, so a still screen shows at once.
            if info.LastPresentTime == 0 && !pointer_changed && !self.fresh {
                let _ = self.dup.ReleaseFrame();
                return Ok(Grab::Unchanged);
            }
            self.fresh = false;
            let copied = (|| -> anyhow::Result<(ID3D11Texture2D, u32, u32, bool)> {
                let texture: ID3D11Texture2D = resource.context("no frame")?.cast()?;
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                texture.GetDesc(&mut desc);
                if ![DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, DXGI_FORMAT_R16G16B16A16_FLOAT]
                    .contains(&desc.Format)
                {
                    bail!("screen images in format {} are not handled", desc.Format.0);
                }
                let staging = match &self.staging {
                    Some((t, w, h, f)) if (*w, *h, *f) == (desc.Width, desc.Height, desc.Format) => t.clone(),
                    _ => {
                        let sd = D3D11_TEXTURE2D_DESC {
                            Width: desc.Width,
                            Height: desc.Height,
                            MipLevels: 1,
                            ArraySize: 1,
                            Format: desc.Format,
                            SampleDesc: desc.SampleDesc,
                            Usage: D3D11_USAGE_STAGING,
                            BindFlags: 0,
                            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                            MiscFlags: 0,
                        };
                        let mut t = None;
                        self.device.CreateTexture2D(&sd, None, Some(&mut t))?;
                        let t = t.context("no staging texture")?;
                        self.staging = Some((t.clone(), desc.Width, desc.Height, desc.Format));
                        t
                    }
                };
                self.context.CopyResource(&staging, &texture);
                Ok((staging, desc.Width, desc.Height, desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT))
            })();
            // Give the screen back at once: the copy is queued on the GPU.
            let _ = self.dup.ReleaseFrame();
            let (staging, w, h, hdr) = copied?;
            if hdr && self.hdr.is_none() {
                let white = sdr_white_nits(self.monitor);
                log::info!("screen is in HDR; showing it as SDR with white at {white:.0} nits");
                self.hdr = Some(hdr_tone_map(white));
            }
            self.context.Flush();
            // Wait for the copy without blocking inside the driver.
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            let waited = Instant::now();
            loop {
                match self.context.Map(&staging, 0, D3D11_MAP_READ, D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32, Some(&mut mapped)) {
                    Ok(()) => break,
                    Err(e) if e.code() == DXGI_ERROR_WAS_STILL_DRAWING => {
                        if ctx.stopped() || waited.elapsed() > Duration::from_millis(500) {
                            return Ok(Grab::Unchanged);
                        }
                        std::thread::sleep(Duration::from_micros(500));
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            let (wu, hu) = (w as usize, h as usize);
            let mut rgba = vec![0u8; wu * hu * 4];
            let bpp = if hdr { 8 } else { 4 };
            let pitch = mapped.RowPitch as usize;
            let src = std::slice::from_raw_parts(mapped.pData as *const u8, pitch * (hu - 1) + wu * bpp);
            for (y, dst) in rgba.chunks_exact_mut(wu * 4).enumerate() {
                let row = &src[y * pitch..][..wu * bpp];
                match (&self.hdr, hdr) {
                    (Some(map), true) => scrgb_to_rgba(row, dst, map),
                    _ => bgra_to_rgba(row, dst),
                }
            }
            self.context.Unmap(&staging, 0);
            if let Some(cursor) = &self.cursor {
                cursor.draw(&mut rgba, w, h);
            }
            Ok(Grab::Frame(w, h, rgba))
        }
    }
}

/// The mouse pointer as Desktop Duplication reports it.
#[derive(Default)]
struct Cursor {
    visible: bool,
    /// Top-left corner of the shape on the screen image.
    x: i32,
    y: i32,
    kind: u32,
    width: u32,
    /// Rows of the image; a monochrome shape has twice as many in `shape`.
    height: u32,
    pitch: usize,
    shape: Vec<u8>,
}

const SHAPE_MONOCHROME: u32 = DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32;
const SHAPE_COLOR: u32 = DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32;
const SHAPE_MASKED_COLOR: u32 = DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32;

impl Cursor {
    /// Take in a frame's pointer news. Returns whether the drawn pointer changed.
    ///
    /// # Safety
    /// `info` must come from the frame currently acquired from `dup`.
    unsafe fn update(&mut self, dup: &IDXGIOutputDuplication, info: &DXGI_OUTDUPL_FRAME_INFO) -> anyhow::Result<bool> {
        let mut changed = false;
        if info.LastMouseUpdateTime != 0 {
            let p = info.PointerPosition;
            let visible = p.Visible.as_bool();
            changed = visible != self.visible || (visible && (p.Position.x, p.Position.y) != (self.x, self.y));
            self.visible = visible;
            self.x = p.Position.x;
            self.y = p.Position.y;
        }
        if info.PointerShapeBufferSize > 0 {
            let mut shape = vec![0u8; info.PointerShapeBufferSize as usize];
            let mut needed = 0;
            let mut sinfo = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
            // SAFETY: the buffer holds the size the frame info gave.
            unsafe {
                dup.GetFramePointerShape(shape.len() as u32, shape.as_mut_ptr().cast(), &mut needed, &mut sinfo)?;
            }
            shape.truncate(needed as usize);
            self.kind = sinfo.Type;
            self.width = sinfo.Width;
            self.height = if sinfo.Type == SHAPE_MONOCHROME { sinfo.Height / 2 } else { sinfo.Height };
            self.pitch = sinfo.Pitch as usize;
            self.shape = shape;
            changed |= self.visible;
        }
        Ok(changed)
    }

    /// Draw the pointer onto a packed RGBA screen image.
    fn draw(&self, rgba: &mut [u8], width: u32, height: u32) {
        if !self.visible || self.shape.is_empty() {
            return;
        }
        let (w, h) = (width as i64, height as i64);
        for row in 0..self.height as usize {
            let sy = self.y as i64 + row as i64;
            if !(0..h).contains(&sy) {
                continue;
            }
            for col in 0..self.width as usize {
                let sx = self.x as i64 + col as i64;
                if !(0..w).contains(&sx) {
                    continue;
                }
                let i = ((sy * w + sx) * 4) as usize;
                let Some(px) = rgba.get_mut(i..i + 4) else { continue };
                match self.kind {
                    SHAPE_COLOR | SHAPE_MASKED_COLOR => {
                        let Some(s) = self.shape.get(row * self.pitch + col * 4..row * self.pitch + col * 4 + 4) else {
                            continue;
                        };
                        // The shape is BGRA; the image RGBA.
                        let c = [s[2], s[1], s[0]];
                        if self.kind == SHAPE_COLOR {
                            let a = u16::from(s[3]);
                            for k in 0..3 {
                                px[k] = ((u16::from(c[k]) * a + u16::from(px[k]) * (255 - a) + 127) / 255) as u8;
                            }
                        } else if s[3] == 0 {
                            px[..3].copy_from_slice(&c);
                        } else {
                            for k in 0..3 {
                                px[k] ^= c[k];
                            }
                        }
                    }
                    SHAPE_MONOCHROME => {
                        let bit = 0x80 >> (col % 8);
                        let and = self.shape.get(row * self.pitch + col / 8).is_some_and(|b| b & bit != 0);
                        let xor = self
                            .shape
                            .get((row + self.height as usize) * self.pitch + col / 8)
                            .is_some_and(|b| b & bit != 0);
                        for v in &mut px[..3] {
                            if !and {
                                *v = 0;
                            }
                            if xor {
                                *v ^= 0xff;
                            }
                        }
                    }
                    _ => return,
                }
            }
        }
    }
}

/// Where SDR white sits on an HDR desktop, in nits (scRGB 1.0 is 80 nits).
/// Windows' "SDR content brightness" setting moves it.
fn sdr_white_nits(monitor: HMONITOR) -> f32 {
    use windows::Win32::Devices::Display::{
        DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
        DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
        DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
        DISPLAYCONFIG_SDR_WHITE_LEVEL, DISPLAYCONFIG_SOURCE_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
    };
    use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS};
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFOEXW};

    const UNIT_NITS: f32 = 80.0;
    fn trim(v: &[u16]) -> &[u16] {
        &v[..v.iter().position(|&u| u == 0).unwrap_or(v.len())]
    }
    // SAFETY: display configuration queries into buffers sized as asked;
    // every struct passed carries its own size in its header.
    unsafe {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if !GetMonitorInfoW(monitor, (&mut info as *mut MONITORINFOEXW).cast()).as_bool() {
            return UNIT_NITS;
        }
        let device = trim(&info.szDevice);
        let mut path = None;
        // The display layout can change between the two calls: retry a few times.
        for _ in 0..10 {
            let (mut np, mut nm) = (0, 0);
            if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm) != ERROR_SUCCESS {
                return UNIT_NITS;
            }
            let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
            let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
            let status =
                QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), None);
            if status == ERROR_INSUFFICIENT_BUFFER {
                continue;
            }
            if status != ERROR_SUCCESS {
                return UNIT_NITS;
            }
            paths.truncate(np as usize);
            path = paths.into_iter().find(|p| {
                let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                    header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                        r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                        size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                        adapterId: p.sourceInfo.adapterId,
                        id: p.sourceInfo.id,
                    },
                    viewGdiDeviceName: [0; 32],
                };
                DisplayConfigGetDeviceInfo(&mut name.header) == 0 && trim(&name.viewGdiDeviceName) == device
            });
            break;
        }
        let Some(path) = path else { return UNIT_NITS };
        let mut level = DISPLAYCONFIG_SDR_WHITE_LEVEL {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                size: size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
                adapterId: path.targetInfo.adapterId,
                id: path.targetInfo.id,
            },
            SDRWhiteLevel: 0,
        };
        if DisplayConfigGetDeviceInfo(&mut level.header) != 0 || level.SDRWhiteLevel == 0 {
            return UNIT_NITS;
        }
        // In thousandths of 80 nits.
        UNIT_NITS * level.SDRWhiteLevel as f32 / 1000.0
    }
}

/// For every 16-bit float value, the 8-bit sRGB value it shows as when SDR
/// white is `white_nits` (brighter HDR highlights clip to white).
fn hdr_tone_map(white_nits: f32) -> Box<[u8]> {
    let scale = 80.0 / white_nits.max(1.0);
    (0..=u16::MAX)
        .map(|bits| {
            let v = (half_to_f32(bits) * scale).clamp(0.0, 1.0);
            let v = if v.is_nan() { 0.0 } else { v };
            let s = if v <= 0.003_130_8 { v * 12.92 } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 };
            (s * 255.0 + 0.5) as u8
        })
        .collect()
}

fn half_to_f32(h: u16) -> f32 {
    let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exp = i32::from((h >> 10) & 0x1f);
    let frac = f32::from(h & 0x3ff);
    match exp {
        0 => sign * frac * 2f32.powi(-24),
        31 => {
            if frac == 0.0 {
                sign * f32::INFINITY
            } else {
                f32::NAN
            }
        }
        _ => sign * (1.0 + frac / 1024.0) * 2f32.powi(exp - 15),
    }
}

/// 16-bit float RGBA (scRGB, linear) to 8-bit sRGB RGBA through `map`.
fn scrgb_to_rgba(src: &[u8], dst: &mut [u8], map: &[u8]) {
    for (s, d) in src.as_chunks::<8>().0.iter().zip(dst.as_chunks_mut::<4>().0) {
        d[0] = map[usize::from(u16::from_le_bytes([s[0], s[1]]))];
        d[1] = map[usize::from(u16::from_le_bytes([s[2], s[3]]))];
        d[2] = map[usize::from(u16::from_le_bytes([s[4], s[5]]))];
        d[3] = 255;
    }
}

/// Swap blue and red, opaque alpha (the desktop's alpha is undefined).
fn bgra_to_rgba(src: &[u8], dst: &mut [u8]) {
    for (s, d) in src.as_chunks::<4>().0.iter().zip(dst.as_chunks_mut::<4>().0) {
        let p = u32::from_le_bytes(*s);
        let p = (p & 0x0000_ff00) | ((p >> 16) & 0xff) | ((p & 0xff) << 16) | 0xff00_0000;
        d.copy_from_slice(&p.to_le_bytes());
    }
}

/// Streams the monitor at up to `fps` frames a second until the source stops.
/// Returns false if duplication could not start at all, so the caller can use
/// another method. A lost duplication is reopened.
pub(crate) fn stream(ctx: &ThreadCtx, monitor: u32, fps: u32, show_cursor: bool) -> bool {
    let interval = Duration::from_secs_f64(1.0 / f64::from(fps.max(1)));
    let mut started_once = false;
    let mut any_frame = false;
    while !ctx.stopped() {
        // Nobody needs pictures: hold no duplication and copy nothing.
        if !ctx.wanted() {
            if !ctx.sleep(Duration::from_millis(50)) {
                break;
            }
            continue;
        }
        let mut dup = match Duplication::open(monitor, show_cursor) {
            Ok(d) => d,
            Err(e) if !started_once => {
                log::debug!("paced screen capture failed to start: {e:#}");
                return false;
            }
            Err(e) => {
                log::debug!("screen capture restart failed: {e:#}");
                if !ctx.sleep(Duration::from_millis(500)) {
                    break;
                }
                continue;
            }
        };
        if started_once {
            log::debug!("screen capture running");
        } else {
            log::info!("screen capture: DXGI desktop duplication, at most {fps} fps");
        }
        started_once = true;
        let mut next = Instant::now();
        loop {
            if ctx.stopped() {
                return true;
            }
            if !ctx.wanted() {
                log::debug!("screen capture paused: nothing needs it");
                break;
            }
            // Take the next image just after the last one was used: it is
            // then ready well before the next is asked for, and nothing is
            // copied that nobody uses. Never faster than `fps`, however
            // often the screen updates.
            let now = Instant::now();
            if now < next {
                if !ctx.sleep(next - now) {
                    return true;
                }
                continue;
            }
            if !ctx.frame_taken() {
                if !ctx.sleep(Duration::from_millis(1)) {
                    return true;
                }
                continue;
            }
            let started = Instant::now();
            match dup.grab(ctx, Duration::from_millis(100)) {
                Ok(Grab::Frame(w, h, data)) => {
                    any_frame = true;
                    ctx.publish(w, h, data);
                    // Some slack so a reader at exactly `fps` is never kept waiting.
                    next = started + interval * 9 / 10;
                }
                // The last frame stays published.
                Ok(Grab::Unchanged) => {}
                Ok(Grab::Lost) => {
                    log::debug!("screen capture session ended; restarting");
                    break;
                }
                // A screen this can't read (HDR, say): let another method try.
                Err(e) if !any_frame => {
                    log::debug!("paced screen capture can't read this screen: {e:#}");
                    return false;
                }
                Err(e) => {
                    log::debug!("screen capture failed: {e:#}");
                    break;
                }
            }
        }
        drop(dup);
        if !ctx.stopped() && !ctx.sleep(Duration::from_millis(100)) {
            break;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::{bgra_to_rgba, Cursor, SHAPE_COLOR, SHAPE_MASKED_COLOR, SHAPE_MONOCHROME};

    /// As the app is (eframe declares it): needed for 8-bit images of an
    /// HDR desktop.
    fn per_monitor_dpi_aware() {
        use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
        // SAFETY: sets this test process's DPI awareness; fails harmlessly if already set.
        let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    }

    fn screen() -> Vec<u8> {
        // 3x2 RGBA, every pixel (100, 150, 200).
        [100, 150, 200, 255].repeat(6)
    }

    fn px(img: &[u8], x: usize, y: usize) -> [u8; 3] {
        let i = (y * 3 + x) * 4;
        [img[i], img[i + 1], img[i + 2]]
    }

    #[test]
    fn colour_pointer_blends_and_clips() {
        // 2x1 BGRA: opaque red, then half-transparent blue; placed at the
        // right edge so its second pixel falls off the image.
        let c = Cursor {
            visible: true,
            x: 2,
            y: 1,
            kind: SHAPE_COLOR,
            width: 2,
            height: 1,
            pitch: 8,
            shape: vec![0, 0, 255, 255, 255, 0, 0, 128],
        };
        let mut img = screen();
        c.draw(&mut img, 3, 2);
        assert_eq!(px(&img, 2, 1), [255, 0, 0]);
        assert_eq!(px(&img, 1, 1), [100, 150, 200]);
        let c = Cursor { x: 0, y: 0, ..c };
        let mut img = screen();
        c.draw(&mut img, 3, 2);
        assert_eq!(px(&img, 1, 0), [50, 75, 228]);
        // Hidden: nothing drawn.
        let c = Cursor { visible: false, ..c };
        let mut img = screen();
        c.draw(&mut img, 3, 2);
        assert_eq!(img, screen());
    }

    #[test]
    fn masked_pointer_replaces_or_inverts() {
        let c = Cursor {
            visible: true,
            x: 0,
            y: 0,
            kind: SHAPE_MASKED_COLOR,
            width: 2,
            height: 1,
            pitch: 8,
            // Replace with green; XOR with white.
            shape: vec![0, 255, 0, 0, 255, 255, 255, 255],
        };
        let mut img = screen();
        c.draw(&mut img, 3, 2);
        assert_eq!(px(&img, 0, 0), [0, 255, 0]);
        assert_eq!(px(&img, 1, 0), [155, 105, 55]);
    }

    #[test]
    fn monochrome_pointer_uses_and_then_xor() {
        // 3x1 pointer: AND row then XOR row, one byte each.
        // Pixel 0: AND 0, XOR 0 -> black. Pixel 1: AND 1, XOR 1 -> inverted.
        // Pixel 2: AND 1, XOR 0 -> unchanged.
        let c = Cursor {
            visible: true,
            x: 0,
            y: 1,
            kind: SHAPE_MONOCHROME,
            width: 3,
            height: 1,
            pitch: 1,
            shape: vec![0b0110_0000, 0b0100_0000],
        };
        let mut img = screen();
        c.draw(&mut img, 3, 2);
        assert_eq!(px(&img, 0, 1), [0, 0, 0]);
        assert_eq!(px(&img, 1, 1), [155, 105, 55]);
        assert_eq!(px(&img, 2, 1), [100, 150, 200]);
    }
    use recorder_core::VideoSource;
    use std::time::{Duration, Instant};

    /// The paced capture matches a plain screenshot and takes about 60 frames
    /// a second however fast it is asked (a reader at exactly 60 gets slack).
    #[test]
    fn captures_the_screen_about_60_times_a_second() {
        per_monitor_dpi_aware();
        let Some(mon) = xcap::Monitor::all().ok().and_then(|m| m.into_iter().find(|m| m.is_primary().unwrap_or(false)))
        else {
            return;
        };
        let handle = mon.id().unwrap();
        let mut src = crate::ThreadedSource::spawn("test", true, move |ctx| {
            super::stream(&ctx, handle, 60, false);
        })
        .unwrap();
        let start = Instant::now();
        let mut frame = None;
        let mut seen = 0;
        let mut last = None;
        // Ask far more often than 60 times a second.
        while start.elapsed() < Duration::from_secs(2) {
            if let Some(f) = src.latest_frame() {
                if last != Some(f.pts) {
                    if start.elapsed() > Duration::from_secs(1) {
                        seen += 1;
                    }
                    last = Some(f.pts);
                }
                frame = Some(f);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let Some(frame) = frame else {
            // No GPU desktop (remote session, say): nothing to compare.
            return;
        };
        assert!(seen <= 68, "{seen} frames in a second");
        let shot = mon.capture_image().unwrap();
        assert_eq!((frame.width, frame.height), shot.dimensions());
        let diff: u64 = frame
            .data
            .iter()
            .zip(shot.as_raw())
            .enumerate()
            .filter(|(i, _)| i % 4 != 3)
            .map(|(_, (a, b))| u64::from(a.abs_diff(*b)))
            .sum();
        let mean = diff as f64 / (frame.width as f64 * frame.height as f64 * 3.0);
        assert!(mean < 6.0, "differs from a screenshot by {mean:.1} on average");
    }

    #[test]
    fn swaps_red_and_blue() {
        let mut out = [0u8; 8];
        bgra_to_rgba(&[1, 2, 3, 0, 10, 20, 30, 7], &mut out);
        assert_eq!(out, [3, 2, 1, 255, 30, 20, 10, 255]);
    }
}
