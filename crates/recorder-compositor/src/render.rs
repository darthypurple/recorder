//! Per-row item rasterisation onto an opaque RGBA canvas.

use recorder_core::{ScaleFilter, SceneItem, VideoFrame};

use crate::geometry::ItemGeom;

const FX_ONE: f64 = 4_294_967_296.0; // 32.32 fixed point

/// Exact `x / 255` (rounded) for `x` in `0..=65535`.
#[inline(always)]
pub(crate) fn div255(x: u32) -> u32 {
    let x = x + 128;
    (x + (x >> 8)) >> 8
}

/// Straight-alpha source pixel "over" an opaque destination.
/// `op` is opacity in `0..=256`.
#[inline(always)]
fn blend_straight(d: &mut [u8], s: &[u8], op: u32) {
    let ae = (s[3] as u32 * op + 128) >> 8;
    if ae == 0 {
        return;
    }
    if ae >= 255 {
        d[0] = s[0];
        d[1] = s[1];
        d[2] = s[2];
        return;
    }
    let ia = 255 - ae;
    d[0] = div255(s[0] as u32 * ae + d[0] as u32 * ia) as u8;
    d[1] = div255(s[1] as u32 * ae + d[1] as u32 * ia) as u8;
    d[2] = div255(s[2] as u32 * ae + d[2] as u32 * ia) as u8;
}

/// An item ready to draw: geometry, source pixels and the canvas rows it covers.
pub(crate) struct Prepared<'a> {
    g: ItemGeom,
    src: &'a [u8],
    sw: usize,
    pub y0: usize,
    pub y1: usize,
    /// Opacity in `0..=256`.
    op: u32,
    bilinear: bool,
    /// 1:1 integer placement: canvas = source + (dx, dy).
    exact: Option<(i64, i64)>,
}

impl<'a> Prepared<'a> {
    pub fn new(item: &SceneItem, frame: &'a VideoFrame, cw: usize, ch: usize) -> Option<Self> {
        if !item.visible || frame.width == 0 || frame.height == 0 {
            return None;
        }
        let need = frame.width as usize * frame.height as usize * 4;
        if frame.data.len() < need {
            log::debug!("compositor: skipping frame with short buffer");
            return None;
        }
        let op = (item.opacity.clamp(0.0, 1.0) * 256.0).round() as u32;
        if op == 0 {
            return None;
        }
        let t = &item.transform;
        let g = ItemGeom::new(t, frame.size());
        if g.is_empty() {
            return None;
        }
        let corners = g.corners();
        let (mut miny, mut maxy) = (f64::INFINITY, f64::NEG_INFINITY);
        let (mut minx, mut maxx) = (f64::INFINITY, f64::NEG_INFINITY);
        for c in corners {
            miny = miny.min(c[1]);
            maxy = maxy.max(c[1]);
            minx = minx.min(c[0]);
            maxx = maxx.max(c[0]);
        }
        if maxx <= 0.0 || minx >= cw as f64 {
            return None;
        }
        let y0 = miny.floor().max(0.0) as usize;
        let y1 = (maxy.ceil().max(0.0) as usize).min(ch);
        if y1 <= y0 {
            return None;
        }
        let px = t.position[0];
        let py = t.position[1];
        let exact = (g.axis_aligned
            && t.scale == [1.0, 1.0]
            && px.fract() == 0.0
            && py.fract() == 0.0)
            .then(|| (px as i64 - g.src_x0 as i64, py as i64 - g.src_y0 as i64));
        Some(Self {
            g,
            src: &frame.data[..need],
            sw: frame.width as usize,
            y0,
            y1,
            op,
            bilinear: item.filter == ScaleFilter::Bilinear,
            exact,
        })
    }

    /// Draw this item's contribution to canvas row `y`.
    #[inline]
    pub fn draw_row(&self, y: usize, row: &mut [u8], width: usize) {
        if let Some((dx, dy)) = self.exact {
            self.draw_row_exact(y, row, width, dx, dy);
        } else if self.bilinear {
            self.draw_row_bilinear(y, row, width);
        } else {
            self.draw_row_nearest(y, row, width);
        }
    }

    fn draw_row_exact(&self, y: usize, row: &mut [u8], width: usize, dx: i64, dy: i64) {
        let g = &self.g;
        let sy = y as i64 - dy;
        if sy < g.src_y0 as i64 || sy >= g.src_y1 as i64 {
            return;
        }
        let xs = (g.src_x0 as i64 + dx).max(0);
        let xe = (g.src_x1 as i64 + dx).min(width as i64);
        if xe <= xs {
            return;
        }
        let (xs, xe) = (xs as usize, xe as usize);
        let sx0 = (xs as i64 - dx) as usize;
        let n = xe - xs;
        let s0 = (sy as usize * self.sw + sx0) * 4;
        let src = &self.src[s0..s0 + n * 4];
        let dst = &mut row[xs * 4..xe * 4];
        if self.op == 256 {
            for (d, s) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0) {
                if s[3] == 255 {
                    d[..3].copy_from_slice(&s[..3]);
                } else {
                    blend_straight(d, s, 256);
                }
            }
        } else {
            for (d, s) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0) {
                blend_straight(d, s, self.op);
            }
        }
    }

    /// Fixed-point source coordinates for the first pixel of the row span and
    /// their per-pixel increments. `offset` is subtracted (0.5 for bilinear).
    #[inline]
    fn row_setup(&self, y: usize, width: usize, offset: f64) -> Option<(usize, usize, i64, i64, i64, i64)> {
        let g = &self.g;
        let py = y as f64 + 0.5;
        let (xs, xe) = g.row_span(py, width)?;
        let (lx, ly) = g.to_local(xs as f64 + 0.5, py);
        let u = g.u_base + lx * g.u_scale - offset;
        let v = g.v_base + ly * g.v_scale - offset;
        let du = g.cos * g.u_scale;
        let dv = -g.sin * g.v_scale;
        Some((xs, xe, (u * FX_ONE) as i64, (v * FX_ONE) as i64, (du * FX_ONE) as i64, (dv * FX_ONE) as i64))
    }

    fn draw_row_nearest(&self, y: usize, row: &mut [u8], width: usize) {
        let Some((xs, xe, mut u, mut v, du, dv)) = self.row_setup(y, width, 0.0) else {
            return;
        };
        let g = &self.g;
        let (x0, x1, y0, y1) = (g.src_x0 as i64, g.src_x1 as i64 - 1, g.src_y0 as i64, g.src_y1 as i64 - 1);
        let sw = self.sw;
        for d in row[xs * 4..xe * 4].as_chunks_mut::<4>().0 {
            let ix = (u >> 32).clamp(x0, x1) as usize;
            let iy = (v >> 32).clamp(y0, y1) as usize;
            let si = (iy * sw + ix) * 4;
            blend_straight(d, &self.src[si..si + 4], self.op);
            u += du;
            v += dv;
        }
    }

    fn draw_row_bilinear(&self, y: usize, row: &mut [u8], width: usize) {
        let Some((xs, xe, mut u, mut v, du, dv)) = self.row_setup(y, width, 0.5) else {
            return;
        };
        let g = &self.g;
        let (x0, x1, y0, y1) = (g.src_x0 as i64, g.src_x1 as i64 - 1, g.src_y0 as i64, g.src_y1 as i64 - 1);
        let sw = self.sw;
        let src = self.src;
        let op = self.op;
        for d in row[xs * 4..xe * 4].as_chunks_mut::<4>().0 {
            let iu = u >> 32;
            let iv = v >> 32;
            let fu = ((u >> 24) & 255) as u32;
            let fv = ((v >> 24) & 255) as u32;
            u += du;
            v += dv;
            let xa = iu.clamp(x0, x1) as usize;
            let xb = (iu + 1).clamp(x0, x1) as usize;
            let ya = iv.clamp(y0, y1) as usize * sw;
            let yb = (iv + 1).clamp(y0, y1) as usize * sw;
            let p00 = &src[(ya + xa) * 4..(ya + xa) * 4 + 4];
            let p01 = &src[(ya + xb) * 4..(ya + xb) * 4 + 4];
            let p10 = &src[(yb + xa) * 4..(yb + xa) * 4 + 4];
            let p11 = &src[(yb + xb) * 4..(yb + xb) * 4 + 4];
            let (a00, a01, a10, a11) = (p00[3] as u32, p01[3] as u32, p10[3] as u32, p11[3] as u32);
            let iu8 = 256 - fu;
            let iv8 = 256 - fv;
            // alpha * 256 scale (0..=65280)
            let at = a00 * iu8 + a01 * fu;
            let ab = a10 * iu8 + a11 * fu;
            let a16 = (at * iv8 + ab * fv) >> 8;
            let ae = (a16 * op + 32768) >> 16;
            if ae == 0 {
                continue;
            }
            let ia = 255 - ae.min(255);
            for c in 0..3 {
                // premultiplied colour in 255*255 scale
                let t = (p00[c] as u32 * a00 * iu8 + p01[c] as u32 * a01 * fu) >> 8;
                let b = (p10[c] as u32 * a10 * iu8 + p11[c] as u32 * a11 * fu) >> 8;
                let pc = (t * iv8 + b * fv) >> 8;
                let out = ((pc * op) >> 8) + d[c] as u32 * ia;
                d[c] = div255(out.min(65535)).min(255) as u8;
            }
        }
    }
}
