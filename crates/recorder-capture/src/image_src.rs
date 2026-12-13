//! Still and animated (GIF / WebP) image source.

use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Context;
use image::{AnimationDecoder, ImageFormat};
use recorder_core::{VideoFrame, VideoSource};

pub(crate) struct ImageSource {
    /// Frames with their display duration. A still image has one frame.
    frames: Vec<(VideoFrame, Duration)>,
    total: Duration,
    start: Instant,
}

const MAX_ANIMATION_FRAMES: usize = 2000;

impl ImageSource {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let reader = image::ImageReader::open(path)
            .with_context(|| format!("opening image {}", path.display()))?
            .with_guessed_format()?;
        let format = reader.format();

        let animated = match format {
            Some(ImageFormat::Gif) => {
                let dec = image::codecs::gif::GifDecoder::new(BufReader::new(File::open(path)?))?;
                Some(collect(dec.into_frames())?)
            }
            Some(ImageFormat::WebP) => {
                let dec = image::codecs::webp::WebPDecoder::new(BufReader::new(File::open(path)?))?;
                if dec.has_animation() {
                    Some(collect(dec.into_frames())?)
                } else {
                    None
                }
            }
            _ => None,
        };

        let frames = match animated {
            Some(f) if !f.is_empty() => f,
            _ => {
                let img = reader
                    .decode()
                    .with_context(|| format!("decoding image {}", path.display()))?
                    .to_rgba8();
                let (w, h) = img.dimensions();
                vec![(
                    VideoFrame::new(w, h, img.into_raw(), Duration::ZERO),
                    Duration::ZERO,
                )]
            }
        };
        Ok(Self::from_frames(frames))
    }

    pub(crate) fn from_frames(frames: Vec<(VideoFrame, Duration)>) -> Self {
        let total = frames.iter().map(|(_, d)| *d).sum();
        Self {
            frames,
            total,
            start: Instant::now(),
        }
    }

    fn frame_at(&self, t: Duration) -> &VideoFrame {
        if self.frames.len() == 1 || self.total.is_zero() {
            return &self.frames[0].0;
        }
        let mut rem = Duration::from_nanos((t.as_nanos() % self.total.as_nanos()) as u64);
        for (f, d) in &self.frames {
            if rem < *d {
                return f;
            }
            rem -= *d;
        }
        &self.frames[self.frames.len() - 1].0
    }
}

fn collect(frames: image::Frames<'_>) -> anyhow::Result<Vec<(VideoFrame, Duration)>> {
    let mut out = Vec::new();
    for frame in frames.take(MAX_ANIMATION_FRAMES) {
        let frame = frame?;
        let (num, den) = frame.delay().numer_denom_ms();
        let mut ms = num.checked_div(den).unwrap_or(100);
        if ms < 20 {
            // Browsers treat tiny GIF delays as 100 ms.
            ms = 100;
        }
        let buf = frame.into_buffer();
        let (w, h) = buf.dimensions();
        out.push((
            VideoFrame::new(w, h, buf.into_raw(), Duration::ZERO),
            Duration::from_millis(ms as u64),
        ));
    }
    Ok(out)
}

impl VideoSource for ImageSource {
    fn latest_frame(&mut self) -> Option<VideoFrame> {
        Some(self.frame_at(self.start.elapsed()).clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_png() {
        let dir =
            std::env::temp_dir().join(format!("recorder-capture-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.png");
        let img = image::RgbaImage::from_pixel(5, 3, image::Rgba([10, 20, 30, 255]));
        img.save(&path).unwrap();
        let mut s = ImageSource::open(&path).unwrap();
        let f = s.latest_frame().unwrap();
        assert_eq!(f.size(), (5, 3));
        assert_eq!(&f.data[..4], &[10, 20, 30, 255]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn animation_timing() {
        let a = VideoFrame::solid(1, 1, [1, 0, 0, 255], Duration::ZERO);
        let b = VideoFrame::solid(1, 1, [2, 0, 0, 255], Duration::ZERO);
        let s = ImageSource::from_frames(vec![
            (a, Duration::from_millis(100)),
            (b, Duration::from_millis(50)),
        ]);
        assert_eq!(s.frame_at(Duration::from_millis(10)).data[0], 1);
        assert_eq!(s.frame_at(Duration::from_millis(120)).data[0], 2);
        assert_eq!(s.frame_at(Duration::from_millis(160)).data[0], 1); // wrapped
    }
}
