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
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_FLAG_DO_NOT_WAIT, D3D11_MAP_READ,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_ERROR_WAS_STILL_DRAWING, DXGI_OUTDUPL_FRAME_INFO,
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
    _device: ID3D11Device,
    context: ID3D11DeviceContext,
    dup: IDXGIOutputDuplication,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
}

impl Duplication {
    /// Duplicate the output showing the monitor whose HMONITOR, truncated to
    /// 32 bits, is `monitor` (xcap's monitor id).
    fn open(monitor: u32) -> anyhow::Result<Self> {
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
                    let dup = output.cast::<IDXGIOutput1>()?.DuplicateOutput(&device)?;
                    return Ok(Self { _device: device, context, dup, staging: None });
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
            // Only the mouse moved: the image is the same.
            if info.LastPresentTime == 0 {
                let _ = self.dup.ReleaseFrame();
                return Ok(Grab::Unchanged);
            }
            let copied = (|| -> anyhow::Result<(ID3D11Texture2D, u32, u32)> {
                let texture: ID3D11Texture2D = resource.context("no frame")?.cast()?;
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                texture.GetDesc(&mut desc);
                if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM && desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM_SRGB {
                    bail!("screen image is not 8-bit BGRA but format {}", desc.Format.0);
                }
                let staging = match &self.staging {
                    Some((t, w, h)) if (*w, *h) == (desc.Width, desc.Height) => t.clone(),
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
                        self._device.CreateTexture2D(&sd, None, Some(&mut t))?;
                        let t = t.context("no staging texture")?;
                        self.staging = Some((t.clone(), desc.Width, desc.Height));
                        t
                    }
                };
                self.context.CopyResource(&staging, &texture);
                Ok((staging, desc.Width, desc.Height))
            })();
            // Give the screen back at once: the copy is queued on the GPU.
            let _ = self.dup.ReleaseFrame();
            let (staging, w, h) = copied?;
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
            let src = std::slice::from_raw_parts(mapped.pData as *const u8, mapped.RowPitch as usize * (hu - 1) + wu * 4);
            for (y, dst) in rgba.chunks_exact_mut(wu * 4).enumerate() {
                bgra_to_rgba(&src[y * mapped.RowPitch as usize..][..wu * 4], dst);
            }
            self.context.Unmap(&staging, 0);
            Ok(Grab::Frame(w, h, rgba))
        }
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
pub(crate) fn stream(ctx: &ThreadCtx, monitor: u32, fps: u32) -> bool {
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
        let mut dup = match Duplication::open(monitor) {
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
    use super::bgra_to_rgba;
    use recorder_core::VideoSource;
    use std::time::{Duration, Instant};

    /// The paced capture matches a plain screenshot and takes about 60 frames
    /// a second however fast it is asked (a reader at exactly 60 gets slack).
    #[test]
    fn captures_the_screen_about_60_times_a_second() {
        let Some(mon) = xcap::Monitor::all().ok().and_then(|m| m.into_iter().find(|m| m.is_primary().unwrap_or(false)))
        else {
            return;
        };
        let handle = mon.id().unwrap();
        let mut src = crate::ThreadedSource::spawn("test", true, move |ctx| {
            super::stream(&ctx, handle, 60);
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
