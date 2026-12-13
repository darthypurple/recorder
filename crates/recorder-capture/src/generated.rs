//! Synthetic sources: solid colour and test pattern.

use std::time::{Duration, Instant};

use recorder_core::{SourceKind, VideoFrame, VideoSource};

const DEFAULT_W: u32 = 1280;
const DEFAULT_H: u32 = 720;

fn dims(w: u32, h: u32) -> (u32, u32) {
    (
        if w == 0 { DEFAULT_W } else { w.min(16384) },
        if h == 0 { DEFAULT_H } else { h.min(16384) },
    )
}

// ---------------------------------------------------------------------------
// Color
// ---------------------------------------------------------------------------

pub(crate) struct ColorSource {
    frame: VideoFrame,
}

impl ColorSource {
    pub fn new(rgba: [u8; 4], width: u32, height: u32) -> Self {
        let (w, h) = dims(width, height);
        Self {
            frame: VideoFrame::solid(w, h, rgba, Duration::ZERO),
        }
    }
}

impl VideoSource for ColorSource {
    fn latest_frame(&mut self) -> Option<VideoFrame> {
        Some(self.frame.clone())
    }

    fn update(&mut self, kind: &SourceKind) -> anyhow::Result<()> {
        match kind {
            SourceKind::Color {
                rgba,
                width,
                height,
            } => {
                *self = Self::new(*rgba, *width, *height);
                Ok(())
            }
            _ => anyhow::bail!("recreate"),
        }
    }
}

// ---------------------------------------------------------------------------
// Test pattern
// ---------------------------------------------------------------------------

pub(crate) struct TestPatternSource {
    width: u32,
    height: u32,
    base: Vec<u8>,
    start: Instant,
    last: Option<(Instant, VideoFrame)>,
}

const MIN_FRAME_INTERVAL: Duration = Duration::from_millis(15);

impl TestPatternSource {
    pub fn new(width: u32, height: u32) -> Self {
        let (w, h) = dims(width, height);
        Self {
            width: w,
            height: h,
            base: render_bars(w, h),
            start: Instant::now(),
            last: None,
        }
    }

    fn render(&self, t: Duration) -> VideoFrame {
        render_test_pattern(&self.base, self.width, self.height, t)
    }
}

impl VideoSource for TestPatternSource {
    fn latest_frame(&mut self) -> Option<VideoFrame> {
        let now = Instant::now();
        if let Some((at, f)) = &self.last {
            if now.duration_since(*at) < MIN_FRAME_INTERVAL {
                return Some(f.clone());
            }
        }
        let f = self.render(now - self.start);
        self.last = Some((now, f.clone()));
        Some(f)
    }

    fn update(&mut self, kind: &SourceKind) -> anyhow::Result<()> {
        match kind {
            SourceKind::TestPattern { width, height } => {
                let start = self.start;
                *self = Self::new(*width, *height);
                self.start = start;
                Ok(())
            }
            _ => anyhow::bail!("recreate"),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn fill_rect(buf: &mut [u8], w: u32, h: u32, x: i64, y: i64, rw: i64, rh: i64, c: [u8; 4]) {
    let x0 = x.clamp(0, w as i64) as usize;
    let y0 = y.clamp(0, h as i64) as usize;
    let x1 = (x + rw).clamp(0, w as i64) as usize;
    let y1 = (y + rh).clamp(0, h as i64) as usize;
    for yy in y0..y1 {
        let row = &mut buf[yy * w as usize * 4..(yy + 1) * w as usize * 4];
        for px in row[x0 * 4..x1 * 4].as_chunks_mut::<4>().0 {
            px.copy_from_slice(&c);
        }
    }
}

/// Static part: SMPTE-style colour bars, a reverse-bar strip and a grey ramp.
pub(crate) fn render_bars(w: u32, h: u32) -> Vec<u8> {
    let mut buf = vec![0u8; w as usize * h as usize * 4];
    const TOP: [[u8; 4]; 7] = [
        [192, 192, 192, 255],
        [192, 192, 0, 255],
        [0, 192, 192, 255],
        [0, 192, 0, 255],
        [192, 0, 192, 255],
        [192, 0, 0, 255],
        [0, 0, 192, 255],
    ];
    const MID: [[u8; 4]; 7] = [
        [0, 0, 192, 255],
        [19, 19, 19, 255],
        [192, 0, 192, 255],
        [19, 19, 19, 255],
        [0, 192, 192, 255],
        [19, 19, 19, 255],
        [192, 192, 192, 255],
    ];
    let top_h = h as i64 * 2 / 3;
    let mid_h = h as i64 / 12;
    for i in 0..7i64 {
        let x0 = i * w as i64 / 7;
        let x1 = (i + 1) * w as i64 / 7;
        fill_rect(&mut buf, w, h, x0, 0, x1 - x0, top_h, TOP[i as usize]);
        fill_rect(&mut buf, w, h, x0, top_h, x1 - x0, mid_h, MID[i as usize]);
    }
    // Grey ramp across the bottom.
    let ramp_y = (top_h + mid_h) as usize;
    for y in ramp_y..h as usize {
        for x in 0..w as usize {
            let v = (x * 255 / (w as usize).max(1)) as u8;
            let i = (y * w as usize + x) * 4;
            buf[i..i + 4].copy_from_slice(&[v, v, v, 255]);
        }
    }
    buf
}

/// Bars plus a bouncing box and a running clock / frame ticker.
pub(crate) fn render_test_pattern(base: &[u8], w: u32, h: u32, t: Duration) -> VideoFrame {
    let mut buf = base.to_vec();
    let secs = t.as_secs_f64();

    // Bouncing box.
    let size = (w.min(h) / 8).max(4) as i64;
    let span_x = (w as i64 - size).max(1);
    let span_y = (h as i64 * 2 / 3 - size).max(1);
    let bounce = |pos: f64, span: i64| {
        let p = (pos as i64).rem_euclid(span * 2);
        if p > span {
            span * 2 - p
        } else {
            p
        }
    };
    let bx = bounce(secs * w as f64 / 4.0, span_x);
    let by = bounce(secs * h as f64 / 3.0, span_y);
    fill_rect(&mut buf, w, h, bx, by, size, size, [255, 255, 255, 255]);
    fill_rect(
        &mut buf,
        w,
        h,
        bx + size / 4,
        by + size / 4,
        size / 2,
        size / 2,
        [235, 40, 40, 255],
    );

    // Clock: HH:MM:SS.mmm, plus a sweeping ticker bar.
    let total_ms = t.as_millis() as u64;
    let text = format!(
        "{:02}:{:02}:{:02}.{:03}",
        total_ms / 3_600_000,
        (total_ms / 60_000) % 60,
        (total_ms / 1000) % 60,
        total_ms % 1000
    );
    let scale = (h / 120).max(1) as i64;
    let text_w = text.len() as i64 * 6 * scale;
    let tx = (w as i64 - text_w) / 2;
    let ty = h as i64 * 2 / 3 + (h as i64 / 12 - 7 * scale) / 2;
    fill_rect(
        &mut buf,
        w,
        h,
        tx - 2 * scale,
        ty - 2 * scale,
        text_w + 3 * scale,
        11 * scale,
        [0, 0, 0, 255],
    );
    draw_text_5x7(&mut buf, w, h, tx, ty, scale, &text, [255, 255, 255, 255]);

    let tick_w = (w as i64 / 30).max(2);
    let tick_x = ((secs.fract()) * (w as i64 - tick_w) as f64) as i64;
    fill_rect(
        &mut buf,
        w,
        h,
        tick_x,
        h as i64 - (h as i64 / 40).max(2),
        tick_w,
        (h as i64 / 40).max(2),
        [255, 220, 0, 255],
    );

    VideoFrame::new(w, h, buf, t)
}

/// 5x7 bitmap glyphs for digits, ':' and '.'. Each row is 5 bits (MSB = left).
fn glyph(c: char) -> [u8; 7] {
    match c {
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        ':' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        _ => [0; 7],
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_text_5x7(
    buf: &mut [u8],
    w: u32,
    h: u32,
    x: i64,
    y: i64,
    scale: i64,
    text: &str,
    c: [u8; 4],
) {
    for (i, ch) in text.chars().enumerate() {
        let g = glyph(ch);
        let gx = x + i as i64 * 6 * scale;
        for (row, bits) in g.iter().enumerate() {
            for col in 0..5 {
                if bits & (0x10 >> col) != 0 {
                    fill_rect(
                        buf,
                        w,
                        h,
                        gx + col * scale,
                        y + row as i64 * scale,
                        scale,
                        scale,
                        c,
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_frame_size_and_content() {
        let mut s = ColorSource::new([1, 2, 3, 4], 16, 8);
        let f = s.latest_frame().unwrap();
        assert_eq!(f.size(), (16, 8));
        assert_eq!(f.data.len(), 16 * 8 * 4);
        assert!(f.data.as_chunks::<4>().0.iter().all(|p| p == &[1, 2, 3, 4]));
        s.update(&SourceKind::Color {
            rgba: [9, 9, 9, 9],
            width: 4,
            height: 4,
        })
        .unwrap();
        let f = s.latest_frame().unwrap();
        assert_eq!(f.size(), (4, 4));
        assert_eq!(&f.data[..4], &[9, 9, 9, 9]);
    }

    #[test]
    fn color_zero_size_uses_default() {
        let mut s = ColorSource::new([0; 4], 0, 0);
        assert_eq!(s.latest_frame().unwrap().size(), (DEFAULT_W, DEFAULT_H));
    }

    #[test]
    fn test_pattern_sizes_and_motion() {
        let base = render_bars(320, 240);
        assert_eq!(base.len(), 320 * 240 * 4);
        let a = render_test_pattern(&base, 320, 240, Duration::from_millis(0));
        let b = render_test_pattern(&base, 320, 240, Duration::from_millis(1500));
        assert_eq!(a.size(), (320, 240));
        assert_eq!(a.data.len(), 320 * 240 * 4);
        assert_ne!(a.data, b.data, "pattern should animate");
        // Top-left bar is grey.
        assert_eq!(&base[..4], &[192, 192, 192, 255]);
    }

    #[test]
    fn test_pattern_tiny_and_update() {
        let mut s = TestPatternSource::new(3, 2);
        assert_eq!(s.latest_frame().unwrap().size(), (3, 2));
        s.update(&SourceKind::TestPattern {
            width: 64,
            height: 48,
        })
        .unwrap();
        assert_eq!(s.latest_frame().unwrap().size(), (64, 48));
    }
}
