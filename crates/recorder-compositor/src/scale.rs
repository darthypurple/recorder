//! Separable triangle-filter resampling (bilinear when upscaling, area-like
//! averaging when downscaling).

use rayon::prelude::*;
use recorder_core::VideoFrame;

const WBITS: u32 = 14;
const WONE: i32 = 1 << WBITS;
/// Rows per parallel task: enough work per task that handing it to a thread
/// costs less than doing it.
const ROWS_PER_TASK: usize = 16;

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

/// One output row of the horizontal pass.
#[inline(always)]
fn h_row(row: &[u8], out: &mut [u8], ax: &Axis) {
    for (o, &(start, n, off)) in out.as_chunks_mut::<4>().0.iter_mut().zip(&ax.taps) {
        let px = row[start * 4..(start + n) * 4].as_chunks::<4>().0;
        let ws = &ax.weights[off..off + n];
        let mut acc = [0i32; 4];
        for (p, &w) in px.iter().zip(ws) {
            acc[0] += p[0] as i32 * w;
            acc[1] += p[1] as i32 * w;
            acc[2] += p[2] as i32 * w;
            acc[3] += p[3] as i32 * w;
        }
        *o = acc.map(clamp_u8);
    }
}

/// One output row of the vertical pass: `rows` are the source rows it blends.
#[inline(always)]
fn v_row<'a>(rows: impl Iterator<Item = &'a [u8]>, ws: &[i32], acc: &mut [i32], out: &mut [u8]) {
    acc.fill(0);
    for (r, &w) in rows.zip(ws) {
        for (a, &p) in acc.iter_mut().zip(r) {
            *a += p as i32 * w;
        }
    }
    for (o, &a) in out.iter_mut().zip(acc.iter()) {
        *o = clamp_u8(a);
    }
}

// The same two loops compiled for AVX2 (8 values per instruction), chosen at
// run time on CPUs that have it. Integer maths, so the pixels are identical.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn h_row_avx2(row: &[u8], out: &mut [u8], ax: &Axis) {
    h_row(row, out, ax)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn v_row_avx2<'a>(rows: impl Iterator<Item = &'a [u8]>, ws: &[i32], acc: &mut [i32], out: &mut [u8]) {
    v_row(rows, ws, acc, out)
}

fn has_avx2() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("avx2")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// Resample `frame` to `width` x `height`. Returns a cheap clone when the size
/// already matches.
pub fn scale_frame(frame: &VideoFrame, width: u32, height: u32) -> VideoFrame {
    scale_frame_with(frame, width, height, has_avx2())
}

fn scale_frame_with(frame: &VideoFrame, width: u32, height: u32, avx2: bool) -> VideoFrame {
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
        tmp.par_chunks_mut(dw * 4).with_min_len(ROWS_PER_TASK).enumerate().for_each(|(y, out)| {
            let row = &src[y * sw * 4..(y + 1) * sw * 4];
            #[cfg(target_arch = "x86_64")]
            if avx2 {
                // SAFETY: only called when the CPU reports AVX2.
                unsafe { h_row_avx2(row, out, &ax) };
                return;
            }
            h_row(row, out, &ax);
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
    out.par_chunks_mut(stride).with_min_len(ROWS_PER_TASK).enumerate().for_each_init(
        || vec![0i32; stride],
        |acc, (y, orow)| {
            let (start, n, off) = ay.taps[y];
            let rows = tmp[start * stride..(start + n) * stride].chunks_exact(stride);
            let ws = &ay.weights[off..off + n];
            #[cfg(target_arch = "x86_64")]
            if avx2 {
                // SAFETY: only called when the CPU reports AVX2.
                unsafe { v_row_avx2(rows, ws, acc, orow) };
                return;
            }
            v_row(rows, ws, acc, orow);
        },
    );
    VideoFrame::new(width, height, out, frame.pts)
}

#[cfg(test)]
mod exact_tests {
    use super::*;
    use std::time::Duration;

    /// The scaler as it was before the speed-up, kept to prove the new one
    /// gives exactly the same pixels.
    fn reference(frame: &VideoFrame, width: u32, height: u32) -> VideoFrame {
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

    fn noise(w: u32, h: u32, seed: u32) -> VideoFrame {
        let mut x = seed.wrapping_mul(2_654_435_761) | 1;
        let px = (0..w * h * 4)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect();
        VideoFrame::new(w, h, px, Duration::ZERO)
    }

    #[test]
    fn same_pixels_as_before() {
        let sizes = [
            ((1920, 1080), (1280, 720)),
            ((1920, 1080), (2560, 1440)),
            ((1920, 1080), (854, 480)),
            ((1280, 720), (1920, 1080)),
            ((333, 257), (101, 77)),
            ((64, 48), (640, 33)),
            ((7, 5), (3, 11)),
            ((1, 1), (5, 4)),
            ((40, 30), (40, 17)),
            ((40, 30), (17, 30)),
        ];
        for (i, ((sw, sh), (dw, dh))) in sizes.into_iter().enumerate() {
            let f = noise(sw, sh, i as u32 + 1);
            let b = reference(&f, dw, dh);
            let paths: &[bool] = if has_avx2() { &[false, true] } else { &[false] };
            for &avx2 in paths {
                let a = scale_frame_with(&f, dw, dh, avx2);
                assert_eq!((a.width, a.height), (b.width, b.height));
                assert!(a.data == b.data, "{sw}x{sh} -> {dw}x{dh} differs (avx2: {avx2})");
            }
        }
    }
}
