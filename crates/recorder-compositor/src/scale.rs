//! Separable triangle-filter resampling (bilinear when upscaling, area-like
//! averaging when downscaling).

use rayon::prelude::*;
use recorder_core::VideoFrame;

const WBITS: u32 = 14;
const WONE: i32 = 1 << WBITS;

/// Filter taps for one axis.
struct Axis {
    /// (first source index, tap count, offset into `weights`)
    taps: Vec<(usize, usize, usize)>,
    weights: Vec<i32>,
}

impl Axis {
    fn new(src: usize, dst: usize) -> Self {
        let scale = src as f64 / dst as f64;
        let support = scale.max(1.0);
        let mut taps = Vec::with_capacity(dst);
        let mut weights = Vec::new();
        let mut tmp = Vec::new();
        for i in 0..dst {
            let center = (i as f64 + 0.5) * scale;
            let lo = ((center - support).floor().max(0.0) as usize).min(src - 1);
            let hi = ((center + support).ceil() as usize).clamp(lo + 1, src);
            tmp.clear();
            let mut sum = 0.0;
            for j in lo..hi {
                let d = ((j as f64 + 0.5) - center).abs() / support;
                let w = (1.0 - d).max(0.0);
                tmp.push(w);
                sum += w;
            }
            let off = weights.len();
            if sum <= 0.0 {
                // Degenerate: nearest sample.
                let j = (center as usize).min(src - 1);
                taps.push((j, 1, off));
                weights.push(WONE);
                continue;
            }
            let mut acc = 0;
            let mut best = (0usize, 0i32);
            for (k, w) in tmp.iter().enumerate() {
                let q = (w / sum * WONE as f64).round() as i32;
                if q > best.1 {
                    best = (k, q);
                }
                weights.push(q);
                acc += q;
            }
            weights[off + best.0] += WONE - acc;
            taps.push((lo, hi - lo, off));
        }
        Self { taps, weights }
    }
}

#[inline]
fn clamp_u8(acc: i32) -> u8 {
    ((acc + (WONE >> 1)) >> WBITS).clamp(0, 255) as u8
}

/// Resample `frame` to `width` x `height`. Returns a cheap clone when the size
/// already matches.
pub fn scale_frame(frame: &VideoFrame, width: u32, height: u32) -> VideoFrame {
    if frame.width == width && frame.height == height {
        return frame.clone();
    }
    let (dw, dh) = (width as usize, height as usize);
    let (sw, sh) = (frame.width as usize, frame.height as usize);
    if dw == 0 || dh == 0 || sw == 0 || sh == 0 || frame.data.len() < sw * sh * 4 {
        return VideoFrame::solid(width, height, [0, 0, 0, 255], frame.pts);
    }
    let src = &frame.data[..];

    // Horizontal pass: sh rows of dw pixels.
    let tmp: Vec<u8> = if dw == sw {
        src[..sw * sh * 4].to_vec()
    } else {
        let ax = Axis::new(sw, dw);
        let mut tmp = vec![0u8; dw * sh * 4];
        tmp.par_chunks_mut(dw * 4).enumerate().for_each(|(y, out)| {
            let row = &src[y * sw * 4..(y + 1) * sw * 4];
            for (x, o) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let (start, n, off) = ax.taps[x];
                let mut acc = [0i32; 4];
                for k in 0..n {
                    let w = ax.weights[off + k];
                    let p = &row[(start + k) * 4..(start + k) * 4 + 4];
                    acc[0] += p[0] as i32 * w;
                    acc[1] += p[1] as i32 * w;
                    acc[2] += p[2] as i32 * w;
                    acc[3] += p[3] as i32 * w;
                }
                for c in 0..4 {
                    o[c] = clamp_u8(acc[c]);
                }
            }
        });
        tmp
    };

    if dh == sh {
        return VideoFrame::new(width, height, tmp, frame.pts);
    }

    // Vertical pass.
    let ay = Axis::new(sh, dh);
    let stride = dw * 4;
    let mut out = vec![0u8; dw * dh * 4];
    out.par_chunks_mut(stride).enumerate().for_each_init(
        || vec![0i32; stride],
        |acc, (y, orow)| {
            acc.iter_mut().for_each(|a| *a = 0);
            let (start, n, off) = ay.taps[y];
            for k in 0..n {
                let w = ay.weights[off + k];
                let r = &tmp[(start + k) * stride..(start + k + 1) * stride];
                for (a, &p) in acc.iter_mut().zip(r) {
                    *a += p as i32 * w;
                }
            }
            for (o, &a) in orow.iter_mut().zip(acc.iter()) {
                *o = clamp_u8(a);
            }
        },
    );
    VideoFrame::new(width, height, out, frame.pts)
}
