//! Item placement math shared by rendering, hit testing and UI handles.

use recorder_core::Transform;

/// Resolved geometry of one scene item for a given source size.
///
/// Local space: `(0,0)` is the drawn rectangle's top-left before rotation,
/// `(w,h)` its bottom-right. Canvas = local rotated (clockwise, y down) around
/// the rectangle centre and translated so the unrotated top-left sits at
/// `position`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ItemGeom {
    /// Drawn size (absolute, after crop and scale).
    pub w: f64,
    pub h: f64,
    /// Canvas-space centre of the drawn rectangle.
    pub cx: f64,
    pub cy: f64,
    pub cos: f64,
    pub sin: f64,
    /// Source coordinate = base + local * scale (per axis), in source pixels.
    pub u_base: f64,
    pub u_scale: f64,
    pub v_base: f64,
    pub v_scale: f64,
    /// Cropped source rectangle `[x0, x1) x [y0, y1)` in source pixels.
    pub src_x0: i32,
    pub src_x1: i32,
    pub src_y0: i32,
    pub src_y1: i32,
    /// Exactly zero rotation.
    pub axis_aligned: bool,
}

/// sin/cos of a clockwise angle in degrees, snapped for multiples of 90°.
fn sin_cos_deg(deg: f32) -> (f64, f64) {
    let d = (deg as f64).rem_euclid(360.0);
    if d == 0.0 {
        (0.0, 1.0)
    } else if d == 90.0 {
        (1.0, 0.0)
    } else if d == 180.0 {
        (0.0, -1.0)
    } else if d == 270.0 {
        (-1.0, 0.0)
    } else {
        d.to_radians().sin_cos()
    }
}

impl ItemGeom {
    pub fn new(t: &Transform, src: (u32, u32)) -> Self {
        let (sw, sh) = (src.0 as i64, src.1 as i64);
        let c = t.crop;
        let x0 = (c.left as i64).min(sw);
        let x1 = (sw - c.right as i64).max(x0);
        let y0 = (c.top as i64).min(sh);
        let y1 = (sh - c.bottom as i64).max(y0);
        let cw = (x1 - x0) as f64;
        let ch = (y1 - y0) as f64;
        let sx = t.scale[0] as f64;
        let sy = t.scale[1] as f64;
        let w = cw * sx.abs();
        let h = ch * sy.abs();
        let (sin, cos) = sin_cos_deg(t.rotation_deg);
        let (u_base, u_scale) = if sx == 0.0 {
            (x0 as f64, 0.0)
        } else if sx > 0.0 {
            (x0 as f64, 1.0 / sx)
        } else {
            (x1 as f64, 1.0 / sx)
        };
        let (v_base, v_scale) = if sy == 0.0 {
            (y0 as f64, 0.0)
        } else if sy > 0.0 {
            (y0 as f64, 1.0 / sy)
        } else {
            (y1 as f64, 1.0 / sy)
        };
        Self {
            w,
            h,
            cx: t.position[0] as f64 + w * 0.5,
            cy: t.position[1] as f64 + h * 0.5,
            cos,
            sin,
            u_base,
            u_scale,
            v_base,
            v_scale,
            src_x0: x0 as i32,
            src_x1: x1 as i32,
            src_y0: y0 as i32,
            src_y1: y1 as i32,
            axis_aligned: sin == 0.0 && cos == 1.0,
        }
    }

    /// True when nothing would be drawn.
    pub fn is_empty(&self) -> bool {
        !(self.w > 0.0 && self.h > 0.0) || self.src_x1 <= self.src_x0 || self.src_y1 <= self.src_y0
    }

    /// Local (unrotated, top-left origin) -> canvas.
    pub fn to_canvas(self, lx: f64, ly: f64) -> [f64; 2] {
        let dx = lx - self.w * 0.5;
        let dy = ly - self.h * 0.5;
        [self.cx + dx * self.cos - dy * self.sin, self.cy + dx * self.sin + dy * self.cos]
    }

    /// Canvas -> local.
    pub fn to_local(self, px: f64, py: f64) -> (f64, f64) {
        let dx = px - self.cx;
        let dy = py - self.cy;
        (dx * self.cos + dy * self.sin + self.w * 0.5, -dx * self.sin + dy * self.cos + self.h * 0.5)
    }

    pub fn contains(&self, px: f64, py: f64) -> bool {
        if self.is_empty() {
            return false;
        }
        let (lx, ly) = self.to_local(px, py);
        (0.0..=self.w).contains(&lx) && (0.0..=self.h).contains(&ly)
    }

    /// `[tl, tr, br, bl]` in canvas space.
    pub fn corners(&self) -> [[f64; 2]; 4] {
        [
            self.to_canvas(0.0, 0.0),
            self.to_canvas(self.w, 0.0),
            self.to_canvas(self.w, self.h),
            self.to_canvas(0.0, self.h),
        ]
    }

    /// Range of canvas columns (pixel centres `x + 0.5`) covered on the row
    /// whose centre is `py`, as a half-open range clipped to `0..width`.
    pub fn row_span(&self, py: f64, width: usize) -> Option<(usize, usize)> {
        let dyc = py - self.cy;
        // lx(px) = a1*px + b1, ly(px) = a2*px + b2
        let a1 = self.cos;
        let b1 = -self.cx * self.cos + dyc * self.sin + self.w * 0.5;
        let a2 = -self.sin;
        let b2 = self.cx * self.sin + dyc * self.cos + self.h * 0.5;
        let (mut lo, mut hi) = (f64::NEG_INFINITY, f64::INFINITY);
        for (a, b, len) in [(a1, b1, self.w), (a2, b2, self.h)] {
            if a.abs() < 1e-12 {
                if !(b >= 0.0 && b < len) {
                    return None;
                }
            } else {
                let t0 = -b / a;
                let t1 = (len - b) / a;
                lo = lo.max(t0.min(t1));
                hi = hi.min(t0.max(t1));
            }
        }
        if hi <= lo {
            return None;
        }
        let xs = (lo - 0.5).ceil().max(0.0);
        let xe = (hi - 0.5).ceil().min(width as f64);
        if xe <= xs {
            return None;
        }
        Some((xs as usize, xe as usize))
    }
}
