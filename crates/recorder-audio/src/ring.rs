//! Lock-free SPSC sample ring used between capture threads/callbacks and the
//! engine's audio thread, plus the generic `AudioSource` built on top of it.

use recorder_core::{AudioFormat, AudioSource};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};

/// Capture rings hold about one second of audio.
pub const RING_SECONDS: f32 = 1.0;

pub type SampleProd = HeapProd<f32>;
pub type SampleCons = HeapCons<f32>;

/// Create a ring able to hold `seconds` of audio in `fmt`.
pub fn sample_ring(fmt: AudioFormat, seconds: f32) -> (SampleProd, SampleCons) {
    let ch = fmt.channels.max(1) as usize;
    let frames = ((fmt.sample_rate as f32 * seconds) as usize).max(64);
    HeapRb::<f32>::new(frames * ch).split()
}

/// Push whole frames only. When the ring is full (consumer not draining) the
/// newest frames that do not fit are dropped; the mixer separately bounds
/// latency by discarding stale buffered audio, so the net effect when the
/// engine resumes is that old audio is skipped. Returns frames dropped.
pub fn push_frames(prod: &mut SampleProd, samples: &[f32], channels: usize) -> usize {
    let ch = channels.max(1);
    let vacant = prod.vacant_len() / ch * ch;
    let n = samples.len().min(vacant) / ch * ch;
    prod.push_slice(&samples[..n]);
    (samples.len() - n) / ch
}

/// Pop whole frames, appending to `out`. Never blocks.
pub fn pop_frames(cons: &mut SampleCons, out: &mut Vec<f32>, channels: usize, max: usize) -> usize {
    let ch = channels.max(1);
    let n = cons.occupied_len().min(max) / ch * ch;
    if n == 0 {
        return 0;
    }
    let (a, b) = cons.as_slices();
    let take_a = n.min(a.len());
    out.extend_from_slice(&a[..take_a]);
    out.extend_from_slice(&b[..n - take_a]);
    cons.skip(n);
    n
}

/// An `AudioSource` that drains a ring filled by some producer. `K` keeps the
/// producer alive (cpal stream, child process, ...) and tears it down on drop.
pub struct RingSource<K: Send> {
    cons: SampleCons,
    fmt: AudioFormat,
    _keepalive: K,
}

impl<K: Send> RingSource<K> {
    pub fn new(cons: SampleCons, fmt: AudioFormat, keepalive: K) -> Self {
        Self { cons, fmt, _keepalive: keepalive }
    }
}

impl<K: Send> AudioSource for RingSource<K> {
    fn drain(&mut self, out: &mut Vec<f32>) {
        pop_frames(&mut self.cons, out, self.fmt.channels as usize, usize::MAX);
    }

    fn format(&self) -> AudioFormat {
        self.fmt
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_frames_and_overflow() {
        let fmt = AudioFormat { sample_rate: 100, channels: 2 };
        let (mut p, mut c) = sample_ring(fmt, 1.0); // 100 frames = 200 samples
        let data: Vec<f32> = (0..300).map(|i| i as f32).collect();
        let dropped = push_frames(&mut p, &data, 2);
        assert_eq!(dropped, 50);
        let mut out = Vec::new();
        assert_eq!(pop_frames(&mut c, &mut out, 2, usize::MAX), 200);
        assert_eq!(out, data[..200].to_vec());
        // odd sample counts never split a frame
        push_frames(&mut p, &[1.0, 2.0, 3.0], 2);
        out.clear();
        pop_frames(&mut c, &mut out, 2, usize::MAX);
        assert_eq!(out, vec![1.0, 2.0]);
    }
}
