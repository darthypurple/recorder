//! CPU scene compositor: draws scene items (crop, scale, rotate, opacity) onto
//! an opaque canvas, blends transitions and resamples frames.
//!
//! All frames are straight-alpha RGBA8. Rows are processed in parallel with
//! rayon; each item only touches the canvas rows/columns it covers.

mod geometry;
mod render;
mod scale;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use rayon::prelude::*;
use recorder_core::{ItemId, Scene, SceneItem, SourceId, TransitionKind, VideoFrame};

use geometry::ItemGeom;
use render::Prepared;

pub use scale::scale_frame;

/// Worker threads for compositing and scaling: a third of the CPU's threads,
/// 2 to 4. Frames finish well within their time either way, but each extra
/// thread mostly adds hand-off overhead, and the rest of the CPU stays free
/// for the game being recorded.
pub fn worker_threads(available: usize) -> usize {
    (available / 3).clamp(2, 4)
}

/// Sizes the shared worker pool; call once at startup, before any frame is
/// drawn. Returns the thread count in use.
pub fn limit_worker_threads() -> usize {
    let available = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let n = worker_threads(available);
    if let Err(e) = rayon::ThreadPoolBuilder::new()
        .num_threads(n)
        .thread_name(|i| format!("compositor-{i}"))
        .build_global()
    {
        log::debug!("worker pool already set up: {e}");
    }
    rayon::current_num_threads()
}

const BLACK: [u8; 4] = [0, 0, 0, 255];

/// Renders scenes at a fixed canvas (base) resolution.
pub struct Compositor {
    width: u32,
    height: u32,
    /// Last returned canvas buffer; reused once every consumer has dropped it.
    canvas: Option<Arc<Vec<u8>>>,
    /// Same for transition output.
    trans: Option<Arc<Vec<u8>>>,
}

/// Take back a previously returned buffer if nobody else holds it, else allocate.
fn take_buf(slot: &mut Option<Arc<Vec<u8>>>, len: usize) -> Vec<u8> {
    if let Some(arc) = slot.take() {
        if let Ok(v) = Arc::try_unwrap(arc) {
            if v.len() == len {
                return v;
            }
        }
    }
    vec![0u8; len]
}

fn finish(slot: &mut Option<Arc<Vec<u8>>>, buf: Vec<u8>, w: u32, h: u32, pts: Duration) -> VideoFrame {
    let data = Arc::new(buf);
    *slot = Some(data.clone());
    VideoFrame { width: w, height: h, data, pts }
}

#[inline]
fn fill_black(row: &mut [u8]) {
    for p in row.as_chunks_mut::<4>().0 {
        p.copy_from_slice(&BLACK);
    }
}

impl Compositor {
    pub fn new(width: u32, height: u32) -> Self {
        Self { width, height, canvas: None, trans: None }
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        if (width, height) != (self.width, self.height) {
            self.width = width;
            self.height = height;
            self.canvas = None;
            self.trans = None;
        }
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Draw scene items bottom→top onto an opaque black canvas. Items whose
    /// source has no frame in `frames` are skipped.
    pub fn render(&mut self, scene: &Scene, frames: &HashMap<SourceId, VideoFrame>, pts: Duration) -> VideoFrame {
        let (w, h) = (self.width as usize, self.height as usize);
        let mut buf = take_buf(&mut self.canvas, w * h * 4);
        if w > 0 && h > 0 {
            let items: Vec<Prepared> = scene
                .items
                .iter()
                .filter(|it| it.visible)
                .filter_map(|it| Prepared::new(it, frames.get(&it.source)?, w, h))
                .collect();
            buf.par_chunks_mut(w * 4).enumerate().for_each(|(y, row)| {
                fill_black(row);
                for it in &items {
                    if y >= it.y0 && y < it.y1 {
                        it.draw_row(y, row, w);
                    }
                }
            });
        }
        finish(&mut self.canvas, buf, self.width, self.height, pts)
    }

    /// Blend two rendered canvases; `t` in `0..=1` (0 = all `from`, 1 = all `to`).
    /// Inputs of a different size are rescaled to the canvas size.
    pub fn transition(&mut self, from: &VideoFrame, to: &VideoFrame, kind: TransitionKind, t: f32) -> VideoFrame {
        let (w, h) = (self.width, self.height);
        let t = if t.is_nan() { 1.0 } else { t.clamp(0.0, 1.0) };
        let to = scale_frame(to, w, h);
        if kind == TransitionKind::Cut || t >= 1.0 {
            return VideoFrame { pts: to.pts, ..to };
        }
        let from = scale_frame(from, w, h);
        if t <= 0.0 && kind != TransitionKind::FadeToColor {
            return VideoFrame { pts: to.pts, ..from };
        }
        let (wu, hu) = (w as usize, h as usize);
        let stride = wu * 4;
        let mut buf = take_buf(&mut self.trans, stride * hu);
        if wu == 0 || hu == 0 {
            return finish(&mut self.trans, buf, w, h, to.pts);
        }
        let (fd, td) = (&from.data[..], &to.data[..]);
        let rows = buf.par_chunks_mut(stride).enumerate();
        match kind {
            TransitionKind::Cut => unreachable!(),
            TransitionKind::Fade => {
                let k = (t * 256.0).round() as u32;
                rows.for_each(|(y, row)| {
                    let r = y * stride..(y + 1) * stride;
                    lerp_row(row, &fd[r.clone()], &td[r], k);
                });
            }
            TransitionKind::FadeToColor => {
                let (src, k) = if t < 0.5 { (fd, 1.0 - t * 2.0) } else { (td, t * 2.0 - 1.0) };
                let k = (k * 256.0).round() as u32;
                rows.for_each(|(y, row)| {
                    let s = &src[y * stride..(y + 1) * stride];
                    for (d, p) in row.as_chunks_mut::<4>().0.iter_mut().zip(s.as_chunks::<4>().0) {
                        d[0] = ((p[0] as u32 * k) >> 8) as u8;
                        d[1] = ((p[1] as u32 * k) >> 8) as u8;
                        d[2] = ((p[2] as u32 * k) >> 8) as u8;
                        d[3] = 255;
                    }
                });
            }
            TransitionKind::SlideLeft | TransitionKind::SlideRight | TransitionKind::Swipe => {
                let off = ((t * w as f32).round() as usize).min(wu);
                rows.for_each(|(y, row)| {
                    let f = &fd[y * stride..(y + 1) * stride];
                    let n = &td[y * stride..(y + 1) * stride];
                    match kind {
                        // Content moves left: from exits left, to enters from the right.
                        TransitionKind::SlideLeft => {
                            let a = (wu - off) * 4;
                            row[..a].copy_from_slice(&f[off * 4..]);
                            row[a..].copy_from_slice(&n[..off * 4]);
                        }
                        // Content moves right: from exits right, to enters from the left.
                        TransitionKind::SlideRight => {
                            let a = off * 4;
                            row[..a].copy_from_slice(&n[(wu - off) * 4..]);
                            row[a..].copy_from_slice(&f[..(wu - off) * 4]);
                        }
                        // `to` slides in from the right over a stationary `from`.
                        _ => {
                            let a = (wu - off) * 4;
                            row[..a].copy_from_slice(&f[..a]);
                            row[a..].copy_from_slice(&n[..off * 4]);
                        }
                    }
                });
            }
        }
        finish(&mut self.trans, buf, w, h, to.pts)
    }
}

/// `out = a + (b - a) * k / 256` per channel.
fn lerp_row(out: &mut [u8], a: &[u8], b: &[u8], k: u32) {
    let ik = 256 - k;
    for ((o, &x), &y) in out.iter_mut().zip(a).zip(b) {
        *o = ((x as u32 * ik + y as u32 * k + 128) >> 8) as u8;
    }
}

/// Canvas-space corners `[tl, tr, br, bl]` of an item (after crop, scale and
/// rotation) given its source size. Used for UI hit testing / handles.
pub fn item_corners(item: &SceneItem, source_size: (u32, u32)) -> [[f32; 2]; 4] {
    ItemGeom::new(&item.transform, source_size).corners().map(|c| [c[0] as f32, c[1] as f32])
}

/// Topmost visible item whose (rotated) rectangle contains canvas point `p`.
/// Items without a known source size are ignored.
pub fn hit_test(scene: &Scene, sizes: &HashMap<SourceId, (u32, u32)>, p: [f32; 2]) -> Option<ItemId> {
    scene
        .items
        .iter()
        .rev()
        .filter(|it| it.visible)
        .find(|it| {
            sizes
                .get(&it.source)
                .is_some_and(|&sz| ItemGeom::new(&it.transform, sz).contains(p[0] as f64, p[1] as f64))
        })
        .map(|it| it.id)
}

/// Write a frame as an RGBA PNG.
pub fn save_png(frame: &VideoFrame, path: &Path) -> anyhow::Result<()> {
    let len = frame.width as usize * frame.height as usize * 4;
    anyhow::ensure!(frame.data.len() >= len, "frame buffer too small");
    let img = image::RgbaImage::from_raw(frame.width, frame.height, frame.data[..len].to_vec())
        .context("invalid frame dimensions")?;
    img.save_with_format(path, image::ImageFormat::Png)
        .with_context(|| format!("saving PNG to {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests;
