//! Pure DSP helpers: dB conversion, channel remixing, streaming resampling,
//! panning, soft clipping and level metering. No I/O here, so everything is
//! unit-testable.

use recorder_core::{AudioFormat, AudioLevels};

/// Convert decibels to linear amplitude. `-inf` (or anything ≤ -144 dB) is 0.
pub fn db_to_linear(db: f32) -> f32 {
    if db.is_nan() || db <= -144.0 {
        0.0
    } else {
        10f32.powf(db / 20.0)
    }
}

/// Convert linear amplitude to decibels. Silence maps to `-inf`.
pub fn linear_to_db(lin: f32) -> f32 {
    if lin.is_nan() || lin <= 0.0 {
        f32::NEG_INFINITY
    } else {
        20.0 * lin.log10()
    }
}

/// Remix one interleaved frame from `inp` (len = input channels) into `out`
/// (len = output channels).
///
/// * same count: copy
/// * N → mono: average of all inputs
/// * mono → N: duplicate
/// * otherwise: copy the overlapping channels, silence the rest
#[inline]
pub fn remix_frame(inp: &[f32], out: &mut [f32]) {
    let (ic, oc) = (inp.len(), out.len());
    if ic == oc {
        out.copy_from_slice(inp);
    } else if oc == 1 {
        out[0] = inp.iter().sum::<f32>() / ic.max(1) as f32;
    } else if ic == 1 {
        out.fill(inp[0]);
    } else {
        for (i, o) in out.iter_mut().enumerate() {
            *o = if i < ic { inp[i] } else { 0.0 };
        }
    }
}

/// Remix a whole interleaved buffer from `in_ch` to `out_ch` channels.
pub fn remix(input: &[f32], in_ch: usize, out_ch: usize, out: &mut Vec<f32>) {
    if in_ch == 0 || out_ch == 0 {
        return;
    }
    if in_ch == out_ch {
        out.extend_from_slice(input);
        return;
    }
    let frames = input.len() / in_ch;
    let start = out.len();
    out.resize(start + frames * out_ch, 0.0);
    for (f, chunk) in input.chunks_exact(in_ch).enumerate() {
        remix_frame(chunk, &mut out[start + f * out_ch..start + (f + 1) * out_ch]);
    }
}

/// Streaming converter: channel remix followed by linear-interpolation
/// sample-rate conversion. State is carried across calls so arbitrary chunk
/// sizes produce a continuous output stream.
#[derive(Debug, Clone)]
pub struct Resampler {
    in_rate: u32,
    in_ch: usize,
    out_rate: u32,
    out_ch: usize,
    /// in_rate / out_rate
    step: f64,
    /// Position of the next output sample, in input frames, relative to `prev`
    /// (index 0 = `prev`, index 1 = first frame of the next input chunk).
    pos: f64,
    prev: Vec<f32>,
    have_prev: bool,
    scratch: Vec<f32>,
}

impl Resampler {
    pub fn new(in_rate: u32, in_ch: u16, out: AudioFormat) -> Self {
        let in_rate = in_rate.max(1);
        let out_rate = out.sample_rate.max(1);
        let out_ch = out.channels.max(1) as usize;
        Self {
            in_rate,
            in_ch: in_ch.max(1) as usize,
            out_rate,
            out_ch,
            step: in_rate as f64 / out_rate as f64,
            pos: 0.0,
            prev: vec![0.0; out_ch],
            have_prev: false,
            scratch: Vec::new(),
        }
    }

    pub fn is_passthrough(&self) -> bool {
        self.in_rate == self.out_rate && self.in_ch == self.out_ch
    }

    /// Convert `input` (interleaved, input format) and append to `out`.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if self.is_passthrough() {
            out.extend_from_slice(input);
            return;
        }
        let oc = self.out_ch;
        // 1) channel remix into scratch
        let mut remixed = std::mem::take(&mut self.scratch);
        remixed.clear();
        remix(input, self.in_ch, oc, &mut remixed);
        if self.in_rate == self.out_rate {
            out.extend_from_slice(&remixed);
            self.scratch = remixed;
            return;
        }
        let n = remixed.len() / oc;
        if n == 0 {
            self.scratch = remixed;
            return;
        }
        // 2) linear interpolation over the virtual stream [prev, remixed...]
        let mut offset = 0usize; // first usable index in `remixed` if no prev yet
        if !self.have_prev {
            self.prev.copy_from_slice(&remixed[..oc]);
            self.have_prev = true;
            self.pos = 0.0;
            offset = 1;
        }
        let len = n + 1 - offset; // virtual stream length incl. prev
        let prev = &self.prev;
        let frame = |idx: usize, ch: usize| -> f32 {
            if idx == 0 {
                prev[ch]
            } else {
                remixed[(idx - 1 + offset) * oc + ch]
            }
        };
        let mut pos = self.pos;
        while (pos as usize) + 1 < len {
            let i = pos as usize;
            let t = (pos - i as f64) as f32;
            for ch in 0..oc {
                let a = frame(i, ch);
                let b = frame(i + 1, ch);
                out.push(a + (b - a) * t);
            }
            pos += self.step;
        }
        self.pos = pos - (len - 1) as f64;
        let last = (n - 1) * oc;
        self.prev.copy_from_slice(&remixed[last..last + oc]);
        self.scratch = remixed;
    }
}

/// Constant-power pan gains for `balance` in -1..=1, normalised so centre is
/// unity on both sides (hard pan gives +3 dB on the kept side).
pub fn pan_gains(balance: f32) -> (f32, f32) {
    let b = if balance.is_finite() { balance.clamp(-1.0, 1.0) } else { 0.0 };
    if b == 0.0 {
        return (1.0, 1.0);
    }
    let angle = (b + 1.0) * std::f32::consts::FRAC_PI_4;
    let s = std::f32::consts::SQRT_2;
    (angle.cos() * s, angle.sin() * s)
}

/// Soft-knee limiter: linear below -1 dBFS, then tanh-compresses towards 1.0.
/// Output is always strictly within (-1, 1).
#[inline]
pub fn soft_clip(x: f32) -> f32 {
    const T: f32 = 0.891_250_9; // -1 dBFS
    let a = x.abs();
    if a <= T {
        x
    } else {
        let y = T + (1.0 - T) * ((a - T) / (1.0 - T)).tanh();
        y.min(0.999_999).copysign(x)
    }
}

/// Peak / RMS meter with peak decay (~20 dB/s) and RMS smoothing (~300 ms).
#[derive(Debug, Clone, Copy, Default)]
pub struct Meter {
    peak: [f32; 2],
    rms_sq: [f32; 2],
}

/// dB per second the displayed peak falls.
pub const PEAK_DECAY_DB_PER_SEC: f32 = 20.0;
const RMS_TIME_CONSTANT: f32 = 0.3;

impl Meter {
    /// Feed one block of interleaved samples (`channels` wide) at `rate`.
    pub fn update(&mut self, samples: &[f32], channels: usize, rate: u32) {
        let channels = channels.max(1);
        let frames = samples.len() / channels;
        if frames == 0 {
            return;
        }
        let dt = frames as f32 / rate.max(1) as f32;
        let decay = db_to_linear(-PEAK_DECAY_DB_PER_SEC * dt);
        let alpha = (-dt / RMS_TIME_CONSTANT).exp();
        let mut pk = [0f32; 2];
        let mut sq = [0f32; 2];
        for frame in samples.chunks_exact(channels) {
            for m in 0..2 {
                let v = frame[m.min(channels - 1)];
                pk[m] = pk[m].max(v.abs());
                sq[m] += v * v;
            }
        }
        for m in 0..2 {
            self.peak[m] = pk[m].max(self.peak[m] * decay);
            let ms = sq[m] / frames as f32;
            self.rms_sq[m] = alpha * self.rms_sq[m] + (1.0 - alpha) * ms;
        }
    }

    pub fn levels(&self) -> AudioLevels {
        AudioLevels {
            peak: self.peak,
            rms: [self.rms_sq[0].sqrt(), self.rms_sq[1].sqrt()],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f32, b: f32, eps: f32) -> bool {
        (a - b).abs() <= eps
    }

    #[test]
    fn db_roundtrip() {
        assert_eq!(db_to_linear(0.0), 1.0);
        assert!(approx(db_to_linear(-6.0206), 0.5, 1e-4));
        assert!(approx(db_to_linear(20.0), 10.0, 1e-4));
        assert_eq!(db_to_linear(f32::NEG_INFINITY), 0.0);
        assert_eq!(linear_to_db(0.0), f32::NEG_INFINITY);
        assert!(approx(linear_to_db(1.0), 0.0, 1e-6));
        assert!(approx(linear_to_db(0.5), -6.0206, 1e-3));
        for db in [-60.0f32, -20.0, -3.0, 0.0, 6.0, 26.0] {
            assert!(approx(linear_to_db(db_to_linear(db)), db, 1e-3));
        }
    }

    #[test]
    fn remix_cases() {
        let mut out = Vec::new();
        remix(&[0.2, 0.4, -1.0, 1.0], 2, 1, &mut out);
        assert!(approx(out[0], 0.3, 1e-6) && approx(out[1], 0.0, 1e-6));
        out.clear();
        remix(&[0.5, -0.5], 1, 2, &mut out);
        assert_eq!(out, vec![0.5, 0.5, -0.5, -0.5]);
        out.clear();
        remix(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0], 6, 2, &mut out);
        assert_eq!(out, vec![1.0, 2.0]);
        out.clear();
        remix(&[1.0, 2.0], 2, 4, &mut out);
        assert_eq!(out, vec![1.0, 2.0, 0.0, 0.0]);
    }

    #[test]
    fn resampler_passthrough() {
        let mut r = Resampler::new(48_000, 2, AudioFormat::default());
        assert!(r.is_passthrough());
        let mut out = Vec::new();
        r.process(&[0.1, 0.2, 0.3, 0.4], &mut out);
        assert_eq!(out, vec![0.1, 0.2, 0.3, 0.4]);
    }

    #[test]
    fn resampler_rate_ratio_and_continuity() {
        // 44.1k mono ramp → 48k stereo, fed in uneven chunks.
        let fmt = AudioFormat { sample_rate: 48_000, channels: 2 };
        let mut r = Resampler::new(44_100, 1, fmt);
        let input: Vec<f32> = (0..44_100).map(|i| i as f32 / 44_100.0).collect();
        let mut out = Vec::new();
        let mut i = 0;
        for (k, sz) in [1usize, 7, 100, 333, 4096].iter().cycle().enumerate() {
            if i >= input.len() || k > 100_000 {
                break;
            }
            let end = (i + sz).min(input.len());
            r.process(&input[i..end], &mut out);
            i = end;
        }
        let frames = out.len() / 2;
        assert!((frames as i64 - 48_000).abs() <= 2, "frames = {frames}");
        // Stereo duplicated, monotonic ramp (continuity across chunk borders).
        for f in out.as_chunks::<2>().0 {
            assert_eq!(f[0], f[1]);
        }
        for w in out.as_chunks::<2>().0.iter().collect::<Vec<_>>().windows(2) {
            let d = w[1][0] - w[0][0];
            assert!((-1e-6..3.0 / 44_100.0).contains(&d), "jump {d}");
        }
    }

    #[test]
    fn resampler_downsample_sine_amplitude() {
        let fmt = AudioFormat { sample_rate: 48_000, channels: 1 };
        let mut r = Resampler::new(96_000, 1, fmt);
        let input: Vec<f32> = (0..96_000)
            .map(|i| (i as f32 * 2.0 * std::f32::consts::PI * 440.0 / 96_000.0).sin())
            .collect();
        let mut out = Vec::new();
        for c in input.chunks(480) {
            r.process(c, &mut out);
        }
        assert!((out.len() as i64 - 48_000).abs() <= 2);
        let peak = out.iter().fold(0f32, |m, v| m.max(v.abs()));
        assert!(peak > 0.98 && peak <= 1.0001, "peak {peak}");
    }

    #[test]
    fn pan_law() {
        let (l, r) = pan_gains(0.0);
        assert!(approx(l, 1.0, 1e-5) && approx(r, 1.0, 1e-5));
        let (l, r) = pan_gains(-1.0);
        assert!(approx(l, std::f32::consts::SQRT_2, 1e-5) && approx(r, 0.0, 1e-5));
        let (l, r) = pan_gains(1.0);
        assert!(approx(l, 0.0, 1e-5) && approx(r, std::f32::consts::SQRT_2, 1e-5));
        // constant power: l² + r² == 2 everywhere
        for b in [-0.7f32, -0.2, 0.3, 0.9] {
            let (l, r) = pan_gains(b);
            assert!(approx(l * l + r * r, 2.0, 1e-4));
        }
    }

    #[test]
    fn soft_clip_bounds() {
        assert_eq!(soft_clip(0.5), 0.5);
        assert_eq!(soft_clip(-0.8), -0.8);
        for x in [0.95f32, 1.0, 2.0, 10.0, 1e6] {
            let y = soft_clip(x);
            assert!(y > 0.89 && y < 1.0, "{x} -> {y}");
            assert_eq!(soft_clip(-x), -y);
        }
        // monotonic
        assert!(soft_clip(1.5) > soft_clip(1.2));
    }

    #[test]
    fn meter_peak_rms_and_decay() {
        let mut m = Meter::default();
        // 100 ms full-scale square wave on L, silence on R.
        let block: Vec<f32> = (0..4800).flat_map(|i| [if i % 2 == 0 { 1.0 } else { -1.0 }, 0.0]).collect();
        m.update(&block, 2, 48_000);
        let lv = m.levels();
        assert!(approx(lv.peak[0], 1.0, 1e-6));
        assert_eq!(lv.peak[1], 0.0);
        assert!(lv.rms[0] > 0.2 && lv.rms[0] <= 1.0);
        // feed 1 s of silence → peak falls ~20 dB
        let silence = vec![0.0; 48_000 * 2];
        for c in silence.chunks(960) {
            m.update(c, 2, 48_000);
        }
        let db = linear_to_db(m.levels().peak[0]);
        assert!(approx(db, -20.0, 0.5), "peak after 1s: {db} dB");
        assert!(m.levels().rms[0] < 0.15);
    }

    #[test]
    fn meter_mono_feeds_both() {
        let mut m = Meter::default();
        m.update(&[0.5, -0.25], 1, 48_000);
        let lv = m.levels();
        assert_eq!(lv.peak, [0.5, 0.5]);
    }
}
