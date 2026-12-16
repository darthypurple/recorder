//! Video sources for Recorder: screen/window capture, webcams, images, media
//! files, colour, text and test patterns.
//!
//! Every source hands out packed RGBA8 [`VideoFrame`]s through the
//! [`VideoSource`] trait. Live sources own a background thread that stores the
//! newest frame in a shared slot; the thread stops when the source is dropped.

// Pixel conversion is only needed by the Linux portal/X11 backends.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod convert;
mod ffmpeg;
mod generated;
mod image_src;
mod text;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod dxgi_dup;
#[cfg(windows)]
mod windows_cap;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Instant;

use parking_lot::Mutex;
use recorder_core::{DeviceInfo, SourceConfig, SourceKind, VideoFrame, VideoSource};

/// Create the video part of a source. Returns `Ok(None)` for kinds whose
/// video is produced elsewhere (or that have no video at all).
pub fn create_video_source(cfg: &SourceConfig) -> anyhow::Result<Option<Box<dyn VideoSource>>> {
    let src: Box<dyn VideoSource> = match &cfg.kind {
        SourceKind::Display {
            monitor,
            show_cursor,
        } => screen::create_display(cfg, monitor.as_deref(), *show_cursor)?,
        SourceKind::Window {
            window,
            show_cursor,
        } => screen::create_window(cfg, window.as_deref(), *show_cursor)?,
        SourceKind::Webcam {
            device,
            width,
            height,
            fps,
        } => Box::new(ffmpeg::webcam(device.as_deref(), *width, *height, *fps)?),
        SourceKind::Image { path } => Box::new(image_src::ImageSource::open(path)?),
        SourceKind::MediaFile { path, looping } => Box::new(ffmpeg::media_file(path, *looping)?),
        SourceKind::Color {
            rgba,
            width,
            height,
        } => Box::new(generated::ColorSource::new(*rgba, *width, *height)),
        SourceKind::Text {
            text,
            font_size,
            color,
            background,
        } => Box::new(text::TextSource::new(
            text,
            *font_size,
            *color,
            *background,
        )?),
        SourceKind::TestPattern { width, height } => {
            Box::new(generated::TestPatternSource::new(*width, *height))
        }
        SourceKind::NowPlaying { .. }
        | SourceKind::AudioInput { .. }
        | SourceKind::AudioOutput { .. }
        | SourceKind::ApplicationAudio { .. } => return Ok(None),
    };
    Ok(Some(src))
}

/// Monitors that can be captured. On Wayland this is a single "portal" entry
/// (the user picks the monitor in the desktop's dialog when capture starts).
pub fn list_displays() -> Vec<DeviceInfo> {
    screen::list_displays()
}

/// Windows that can be captured. On Wayland this is a single "portal" entry.
pub fn list_windows() -> Vec<DeviceInfo> {
    screen::list_windows()
}

/// What screen or window is being shared for capture `id`, as chosen in the
/// Wayland share prompt (e.g. "Screen: DP-1 (2560×1440)"). None elsewhere or
/// before the prompt was answered.
pub fn screen_choice(id: recorder_core::SourceId) -> Option<String> {
    #[cfg(target_os = "linux")]
    return linux::portal::current_selection(id);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = id;
        None
    }
}

/// Make the next start of screen/window capture `id` ask again which screen
/// or window to share (Wayland share prompt). No-op where no prompt is used.
pub fn forget_screen_choice(id: recorder_core::SourceId) {
    #[cfg(target_os = "linux")]
    linux::portal::forget_selection(id);
    #[cfg(not(target_os = "linux"))]
    let _ = id;
}

/// A monitor as the graphics card's own screen capture sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuOutput {
    /// Output number on the default graphics adapter (ffmpeg `ddagrab`'s `output_idx`).
    pub index: u32,
    /// The monitor's Windows handle (HMONITOR), for Windows Graphics Capture.
    pub monitor: u64,
    pub width: u32,
    pub height: u32,
}

/// Where the graphics card can capture `monitor` (a `list_displays` id; None =
/// primary) without the picture passing through the CPU. Windows only.
pub fn gpu_output(monitor: Option<&str>) -> Option<GpuOutput> {
    #[cfg(windows)]
    return windows_cap::gpu_output(monitor);
    #[cfg(not(windows))]
    {
        let _ = monitor;
        None
    }
}

/// Camera devices (V4L2 nodes on Linux, DirectShow devices on Windows).
pub fn list_webcams() -> Vec<DeviceInfo> {
    ffmpeg::list_webcams()
}

/// Id of the "choose in the portal dialog" pseudo device offered on Wayland.
pub const PORTAL_DEVICE_ID: &str = "portal";

// ---------------------------------------------------------------------------
// Platform dispatch for screen capture
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod screen {
    pub use crate::linux::{create_display, create_window, list_displays, list_windows};
}

#[cfg(windows)]
mod screen {
    pub use crate::windows_cap::{create_display, create_window, list_displays, list_windows};
}

#[cfg(not(any(target_os = "linux", windows)))]
mod screen {
    use recorder_core::{DeviceInfo, SourceConfig, VideoSource};

    pub fn create_display(
        _: &SourceConfig,
        _: Option<&str>,
        _: bool,
    ) -> anyhow::Result<Box<dyn VideoSource>> {
        anyhow::bail!("display capture is not supported on this platform")
    }
    pub fn create_window(
        _: &SourceConfig,
        _: Option<&str>,
        _: bool,
    ) -> anyhow::Result<Box<dyn VideoSource>> {
        anyhow::bail!("window capture is not supported on this platform")
    }
    pub fn list_displays() -> Vec<DeviceInfo> {
        Vec::new()
    }
    pub fn list_windows() -> Vec<DeviceInfo> {
        Vec::new()
    }
}

// ---------------------------------------------------------------------------
// Shared background-thread plumbing
// ---------------------------------------------------------------------------

/// Slot holding the newest frame produced by a background thread.
pub(crate) type FrameSlot = Arc<Mutex<Option<VideoFrame>>>;

/// Context handed to a capture thread.
#[derive(Clone)]
pub(crate) struct ThreadCtx {
    pub slot: FrameSlot,
    pub stop: Arc<AtomicBool>,
    pub start: Instant,
    /// When a frame was last asked for (ms after `start`).
    pub read_at: Arc<AtomicU64>,
    /// When the newest frame was published (ms after `start`).
    pub published_at: Arc<AtomicU64>,
}

/// A capture that nobody has asked for a frame for this long may stop
/// capturing until it is asked again.
const IDLE_AFTER_MS: u64 = 1000;

impl ThreadCtx {
    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Whether frames were asked for recently. Expensive captures pause while
    /// they are not (the window is hidden and no recording needs them).
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn wanted(&self) -> bool {
        let now = self.start.elapsed().as_millis() as u64;
        now.saturating_sub(self.read_at.load(Ordering::Relaxed)) < IDLE_AFTER_MS
    }

    /// Whether the newest frame has been asked for since it was published.
    /// Captures that cost much per frame take the next one only then, so they
    /// run no faster than whoever uses them.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn frame_taken(&self) -> bool {
        self.read_at.load(Ordering::Relaxed) >= self.published_at.load(Ordering::Relaxed)
    }

    /// Publish a packed RGBA frame.
    pub fn publish(&self, width: u32, height: u32, data: Vec<u8>) {
        if width == 0 || height == 0 || data.len() != (width as usize) * (height as usize) * 4 {
            return;
        }
        let now = self.start.elapsed();
        let frame = VideoFrame::new(width, height, data, now);
        *self.slot.lock() = Some(frame);
        self.published_at.store(now.as_millis() as u64, Ordering::Relaxed);
    }

    /// Sleep up to `dur`, waking early if the source is stopped. Returns
    /// `false` if stopped.
    pub fn sleep(&self, dur: std::time::Duration) -> bool {
        let end = Instant::now() + dur;
        loop {
            if self.stopped() {
                return false;
            }
            let now = Instant::now();
            if now >= end {
                return true;
            }
            std::thread::sleep((end - now).min(std::time::Duration::from_millis(50)));
        }
    }
}

/// A [`VideoSource`] backed by a background thread writing into a [`FrameSlot`].
pub(crate) struct ThreadedSource {
    ctx: ThreadCtx,
    handle: Option<JoinHandle<()>>,
    /// Called on drop before joining, to unblock the thread (e.g. kill ffmpeg).
    on_stop: Option<Box<dyn FnOnce() + Send>>,
    /// Whether to wait for the thread on drop. Threads that may sit in a
    /// blocking call we cannot interrupt (portal dialogs) are detached instead;
    /// they observe the stop flag and exit on their own.
    join_on_drop: bool,
}

impl ThreadedSource {
    pub fn spawn<F>(name: &str, join_on_drop: bool, f: F) -> anyhow::Result<Self>
    where
        F: FnOnce(ThreadCtx) + Send + 'static,
    {
        let ctx = ThreadCtx {
            slot: Arc::new(Mutex::new(None)),
            stop: Arc::new(AtomicBool::new(false)),
            start: Instant::now(),
            read_at: Arc::new(AtomicU64::new(0)),
            published_at: Arc::new(AtomicU64::new(0)),
        };
        let thread_ctx = ctx.clone();
        let handle = std::thread::Builder::new()
            .name(format!("capture-{name}"))
            .spawn(move || f(thread_ctx))?;
        Ok(Self {
            ctx,
            handle: Some(handle),
            on_stop: None,
            join_on_drop,
        })
    }

    pub fn with_on_stop(mut self, f: impl FnOnce() + Send + 'static) -> Self {
        self.on_stop = Some(Box::new(f));
        self
    }
}

impl VideoSource for ThreadedSource {
    fn latest_frame(&mut self) -> Option<VideoFrame> {
        self.ctx.read_at.store(self.ctx.start.elapsed().as_millis() as u64, Ordering::Relaxed);
        self.ctx.slot.lock().clone()
    }
}

impl Drop for ThreadedSource {
    fn drop(&mut self) {
        self.ctx.stop.store(true, Ordering::SeqCst);
        if let Some(f) = self.on_stop.take() {
            f();
        }
        if let Some(h) = self.handle.take() {
            if self.join_on_drop {
                let _ = h.join();
            }
        }
    }
}
