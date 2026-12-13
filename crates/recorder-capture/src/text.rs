//! Text source rendered with `ab_glyph` using a system sans-serif font.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use ab_glyph::{point, Font, FontVec, PxScale, ScaleFont};
use recorder_core::{SourceKind, VideoFrame, VideoSource};

/// Families tried (in order) after the generic sans-serif query fails.
const FALLBACK_FAMILIES: &[&str] = &[
    "DejaVu Sans",
    "Noto Sans",
    "Liberation Sans",
    "Cantarell",
    "Ubuntu",
    "Roboto",
    "Segoe UI",
    "Arial",
    "Helvetica",
    "FreeSans",
];

static SYSTEM_FONT: OnceLock<Option<Arc<FontVec>>> = OnceLock::new();

/// Load (once) a sans-serif font from the system font directories.
pub(crate) fn system_font() -> anyhow::Result<Arc<FontVec>> {
    SYSTEM_FONT
        .get_or_init(load_system_font)
        .clone()
        .ok_or_else(|| anyhow::anyhow!("no usable system font found for text rendering"))
}

fn load_system_font() -> Option<Arc<FontVec>> {
    let mut db = fontdb::Database::new();
    db.load_system_fonts();

    let load = |id: fontdb::ID| -> Option<FontVec> {
        db.with_face_data(id, |data, index| {
            FontVec::try_from_vec_and_index(data.to_vec(), index).ok()
        })
        .flatten()
    };
    let query = |family: fontdb::Family| {
        db.query(&fontdb::Query {
            families: &[family],
            ..Default::default()
        })
    };

    let mut candidates: Vec<fontdb::ID> = Vec::new();
    candidates.extend(query(fontdb::Family::SansSerif));
    for name in FALLBACK_FAMILIES {
        candidates.extend(query(fontdb::Family::Name(name)));
    }
    // Last resort: any regular-weight upright face, then any face at all.
    candidates.extend(
        db.faces()
            .filter(|f| f.style == fontdb::Style::Normal && f.weight == fontdb::Weight::NORMAL)
            .map(|f| f.id),
    );
    candidates.extend(db.faces().map(|f| f.id));

    for id in candidates {
        if let Some(font) = load(id) {
            return Some(Arc::new(font));
        }
    }
    log::error!(
        "text source: no system fonts found ({} faces scanned)",
        db.len()
    );
    None
}

/// Render (multi-line) text into a packed RGBA buffer: `color` text over a
/// `background` box with a small padding.
pub(crate) fn render_text(
    font: &FontVec,
    text: &str,
    font_size: f32,
    color: [u8; 4],
    background: [u8; 4],
) -> VideoFrame {
    let size = if font_size.is_finite() && font_size > 0.0 {
        font_size.min(1000.0)
    } else {
        32.0
    };
    let scale = PxScale::from(size);
    let sf = font.as_scaled(scale);
    let pad = (size * 0.15).ceil();
    let line_h = sf.ascent() - sf.descent() + sf.line_gap();

    let lines: Vec<&str> = text.split('\n').map(|l| l.trim_end_matches('\r')).collect();

    // Lay out glyphs.
    let mut glyphs = Vec::new();
    let mut max_w = 0f32;
    for (li, line) in lines.iter().enumerate() {
        let baseline = pad + sf.ascent() + li as f32 * line_h;
        let mut x = pad;
        let mut prev = None;
        for ch in line.chars() {
            let id = sf.glyph_id(ch);
            if let Some(p) = prev {
                x += sf.kern(p, id);
            }
            glyphs.push(id.with_scale_and_position(scale, point(x, baseline)));
            x += sf.h_advance(id);
            prev = Some(id);
        }
        max_w = max_w.max(x - pad);
    }

    let width = ((max_w + 2.0 * pad).ceil() as u32).clamp(1, 16384);
    let height =
        ((lines.len() as f32 * line_h - sf.line_gap() + 2.0 * pad).ceil() as u32).clamp(1, 16384);
    let (w, h) = (width as usize, height as usize);

    // Coverage accumulation, then compose over the background.
    let mut cov = vec![0f32; w * h];
    for g in glyphs {
        if let Some(og) = font.outline_glyph(g) {
            let b = og.px_bounds();
            og.draw(|gx, gy, c| {
                let x = b.min.x as i64 + gx as i64;
                let y = b.min.y as i64 + gy as i64;
                if x >= 0 && y >= 0 && (x as usize) < w && (y as usize) < h {
                    let v = &mut cov[y as usize * w + x as usize];
                    *v = (*v + c).min(1.0);
                }
            });
        }
    }

    let mut data = Vec::with_capacity(w * h * 4);
    let bg_a = background[3] as f32 / 255.0;
    let fg_a = color[3] as f32 / 255.0;
    for c in cov {
        let sa = fg_a * c;
        let out_a = sa + bg_a * (1.0 - sa);
        if out_a <= 0.0 {
            data.extend_from_slice(&[0, 0, 0, 0]);
            continue;
        }
        let mix = |i: usize| {
            ((color[i] as f32 * sa + background[i] as f32 * bg_a * (1.0 - sa)) / out_a)
                .round()
                .clamp(0.0, 255.0) as u8
        };
        data.extend_from_slice(&[mix(0), mix(1), mix(2), (out_a * 255.0).round() as u8]);
    }
    VideoFrame::new(width, height, data, Duration::ZERO)
}

pub(crate) struct TextSource {
    font: Arc<FontVec>,
    params: (String, f32, [u8; 4], [u8; 4]),
    frame: VideoFrame,
}

impl TextSource {
    pub fn new(
        text: &str,
        font_size: f32,
        color: [u8; 4],
        background: [u8; 4],
    ) -> anyhow::Result<Self> {
        let font = system_font()?;
        let frame = render_text(&font, text, font_size, color, background);
        Ok(Self {
            font,
            params: (text.to_owned(), font_size, color, background),
            frame,
        })
    }
}

impl VideoSource for TextSource {
    fn latest_frame(&mut self) -> Option<VideoFrame> {
        Some(self.frame.clone())
    }

    fn update(&mut self, kind: &SourceKind) -> anyhow::Result<()> {
        let SourceKind::Text {
            text,
            font_size,
            color,
            background,
        } = kind
        else {
            anyhow::bail!("recreate");
        };
        let new = (text.clone(), *font_size, *color, *background);
        if new != self.params {
            self.frame = render_text(&self.font, text, *font_size, *color, *background);
            self.params = new;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_non_empty_text() {
        let Ok(font) = system_font() else {
            eprintln!("skipping: no system font available");
            return;
        };
        let f = render_text(
            &font,
            "Hello\nWorld!",
            32.0,
            [255, 255, 255, 255],
            [0, 0, 0, 0],
        );
        assert_eq!(f.data.len(), (f.width * f.height * 4) as usize);
        assert!(
            f.width > 40 && f.height > 50,
            "two lines at 32px: {}x{}",
            f.width,
            f.height
        );
        assert!(
            f.data.as_chunks::<4>().0.iter().any(|p| p[3] > 200),
            "some glyph pixels should be opaque"
        );

        let one = render_text(&font, "Hello", 32.0, [255; 4], [0; 4]);
        assert!(one.height < f.height, "multi-line text is taller");
    }

    #[test]
    fn background_fills_and_update_changes_frame() {
        if system_font().is_err() {
            return;
        }
        let mut s = TextSource::new("A", 20.0, [255, 0, 0, 255], [0, 0, 255, 255]).unwrap();
        let f = s.latest_frame().unwrap();
        // Corner is pure background.
        assert_eq!(&f.data[..4], &[0, 0, 255, 255]);
        s.update(&SourceKind::Text {
            text: "A much longer line".into(),
            font_size: 20.0,
            color: [255, 0, 0, 255],
            background: [0, 0, 255, 255],
        })
        .unwrap();
        assert!(s.latest_frame().unwrap().width > f.width);
    }

    #[test]
    fn empty_text_is_valid_frame() {
        if let Ok(font) = system_font() {
            let f = render_text(&font, "", 24.0, [255; 4], [0; 4]);
            assert!(f.width >= 1 && f.height >= 1);
        }
    }
}
