//! RNNoise noise suppression (via the pure-Rust `nnnoiseless` port), one model
//! state per channel. RNNoise works on 10 ms frames of 48 kHz audio, so input
//! is buffered into 480-sample frames and the filter adds 10 ms of latency.

use nnnoiseless::DenoiseState;

const FRAME: usize = DenoiseState::FRAME_SIZE;
/// RNNoise expects 16-bit sample magnitudes rather than [-1, 1].
const SCALE: f32 = 32_767.0;

pub struct Denoiser {
    channels: usize,
    states: Vec<Box<DenoiseState<'static>>>,
    /// Interleaved samples not yet forming a whole frame.
    pending: Vec<f32>,
    frame_in: Vec<f32>,
    frame_out: Vec<f32>,
}

impl Denoiser {
    /// Only 48 kHz is supported; returns None for other sample rates.
    pub fn new(sample_rate: u32, channels: u16) -> Option<Self> {
        if sample_rate != 48_000 || channels == 0 {
            return None;
        }
        let channels = channels as usize;
        Some(Self {
            channels,
            states: (0..channels).map(|_| DenoiseState::new()).collect(),
            pending: Vec::new(),
            frame_in: vec![0.0; FRAME],
            frame_out: vec![0.0; FRAME],
        })
    }

    /// Denoise interleaved `input`, appending whole processed frames to `out`.
    /// Leftover samples are kept for the next call.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        self.pending.extend_from_slice(input);
        let block = FRAME * self.channels;
        let whole = self.pending.len() / block * block;
        let start = out.len();
        out.resize(start + whole, 0.0);
        for (b, chunk) in self.pending[..whole].chunks_exact(block).enumerate() {
            let dst = &mut out[start + b * block..start + (b + 1) * block];
            for (c, state) in self.states.iter_mut().enumerate() {
                for (i, s) in self.frame_in.iter_mut().enumerate() {
                    *s = chunk[i * self.channels + c] * SCALE;
                }
                state.process_frame(&mut self.frame_out, &self.frame_in);
                for (i, s) in self.frame_out.iter().enumerate() {
                    dst[i * self.channels + c] = (s / SCALE).clamp(-1.0, 1.0);
                }
            }
        }
        self.pending.drain(..whole);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|s| s * s).sum::<f32>() / x.len().max(1) as f32).sqrt()
    }

    #[test]
    fn rejects_unsupported_rates() {
        assert!(Denoiser::new(44_100, 2).is_none());
        assert!(Denoiser::new(48_000, 2).is_some());
    }

    #[test]
    fn buffers_partial_frames_and_keeps_length() {
        let mut d = Denoiser::new(48_000, 2).unwrap();
        let mut out = Vec::new();
        d.process(&vec![0.0; 300 * 2], &mut out);
        assert!(out.is_empty(), "less than one frame must be held back");
        d.process(&vec![0.0; 700 * 2], &mut out);
        assert_eq!(out.len(), 960 * 2, "two whole stereo frames");
    }

    #[test]
    fn suppresses_steady_noise() {
        // Deterministic low-frequency "rumble" (fan / room noise) for 2 s. RNNoise
        // removes this kind of noise; it deliberately leaves pure tones alone.
        let mut seed = 0x1234_5678u32;
        let mut level = 0.0f32;
        let noise: Vec<f32> = (0..48_000 * 2)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                level = (level + (seed as f32 / u32::MAX as f32 - 0.5) * 0.02) * 0.995;
                level
            })
            .collect();
        let mut d = Denoiser::new(48_000, 1).unwrap();
        let mut out = Vec::new();
        d.process(&noise, &mut out);
        // Compare the second half, after the model has adapted.
        let half = out.len() / 2;
        let before = rms(&noise[half..out.len()]);
        let after = rms(&out[half..]);
        assert!(after < before * 0.1, "noise rms {before} -> {after}");
    }
}
