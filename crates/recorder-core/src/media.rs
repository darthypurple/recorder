use std::sync::Arc;
use std::time::Duration;

/// A single video frame, always tightly packed RGBA8 (no row padding).
#[derive(Clone, Debug)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    /// `width * height * 4` bytes, RGBA, row-major, top-left origin.
    pub data: Arc<Vec<u8>>,
    /// Presentation timestamp relative to the engine's start.
    pub pts: Duration,
}

impl VideoFrame {
    pub fn new(width: u32, height: u32, data: Vec<u8>, pts: Duration) -> Self {
        debug_assert_eq!(data.len(), (width * height * 4) as usize);
        Self { width, height, data: Arc::new(data), pts }
    }

    /// A frame filled with one colour.
    pub fn solid(width: u32, height: u32, rgba: [u8; 4], pts: Duration) -> Self {
        let mut data = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..width * height {
            data.extend_from_slice(&rgba);
        }
        Self::new(width, height, data, pts)
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }
}

/// The engine-wide audio format. All audio sources must deliver this format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u16,
}

impl Default for AudioFormat {
    fn default() -> Self {
        Self { sample_rate: 48_000, channels: 2 }
    }
}

/// A chunk of interleaved f32 samples in `[-1.0, 1.0]`.
#[derive(Clone, Debug)]
pub struct AudioBuffer {
    pub format: AudioFormat,
    /// Interleaved samples; `samples.len()` is a multiple of `format.channels`.
    pub samples: Vec<f32>,
    pub pts: Duration,
}

impl AudioBuffer {
    pub fn frames(&self) -> usize {
        self.samples.len() / self.format.channels.max(1) as usize
    }
}

/// Peak/RMS levels for one channel strip, in linear amplitude (0.0..=1.0+).
#[derive(Clone, Copy, Debug, Default)]
pub struct AudioLevels {
    pub peak: [f32; 2],
    pub rms: [f32; 2],
}
