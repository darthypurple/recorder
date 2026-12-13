//! "Now Playing" card rendering (album art + template text + progress bar).

use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use ab_glyph::{Font, FontArc, FontVec, GlyphId, PxScale, ScaleFont};
use recorder_core::{MusicProvider, SourceConfig, SourceKind, VideoFrame, VideoSource};

use crate::util::format_template;
use crate::{MusicService, TrackInfo};

const QUERY_INTERVAL: Duration = Duration::from_millis(250);
const NOTHING_PLAYING: &str = "Nothing playing";

// ---------------------------------------------------------------------------
// Fonts
// ---------------------------------------------------------------------------

pub(crate) struct Fonts {
    /// Regular face first, then fallbacks for scripts/symbols it lacks.
    regular: Vec<FontArc>,
    bold: Option<FontArc>,
}

const PRIMARY_FAMILIES: &[&str] = &[
    "Noto Sans",
    "Inter",
    "Cantarell",
    "DejaVu Sans",
    "Liberation Sans",
    "Ubuntu",
    "Roboto",
    "Open Sans",
    "Segoe UI",
    "Arial",
    "Helvetica",
];

const FALLBACK_FAMILIES: &[&str] = &[
    "Noto Sans CJK JP",
    "Noto Sans CJK SC",
    "Source Han Sans",
    "WenQuanYi Micro Hei",
    "Microsoft YaHei",
    "Yu Gothic UI",
    "Malgun Gothic",
    "Noto Sans Arabic",
    "Noto Sans Hebrew",
    "Noto Sans Devanagari",
    "Noto Sans Thai",
    "Segoe UI Symbol",
    "DejaVu Sans",
    "Noto Sans Symbols",
    "Noto Sans Symbols2",
];

fn load_face(db: &fontdb::Database, id: fontdb::ID) -> Option<FontArc> {
    db.with_face_data(id, |data, index| FontVec::try_from_vec_and_index(data.to_vec(), index).ok())
        .flatten()
        .map(FontArc::new)
}

fn query(db: &fontdb::Database, family: fontdb::Family<'_>, weight: fontdb::Weight) -> Option<fontdb::ID> {
    db.query(&fontdb::Query {
        families: &[family],
        weight,
        stretch: fontdb::Stretch::Normal,
        style: fontdb::Style::Normal,
    })
}

fn load_fonts() -> Fonts {
    let mut db = fontdb::Database::new();
    db.load_system_fonts();
    let mut regular = Vec::new();
    let mut bold = None;
    let primary = PRIMARY_FAMILIES
        .iter()
        .find_map(|name| query(&db, fontdb::Family::Name(name), fontdb::Weight::NORMAL).map(|id| (*name, id)));
    match primary {
        Some((name, id)) => {
            regular.extend(load_face(&db, id));
            bold = query(&db, fontdb::Family::Name(name), fontdb::Weight::BOLD)
                .filter(|&b| b != id)
                .and_then(|b| load_face(&db, b));
        }
        None => {
            let id = query(&db, fontdb::Family::SansSerif, fontdb::Weight::NORMAL).or_else(|| db.faces().next().map(|f| f.id));
            regular.extend(id.and_then(|id| load_face(&db, id)));
        }
    }
    let mut seen = std::collections::HashSet::new();
    for name in FALLBACK_FAMILIES {
        if let Some(id) = query(&db, fontdb::Family::Name(name), fontdb::Weight::NORMAL) {
            if seen.insert(id) {
                regular.extend(load_face(&db, id));
            }
        }
    }
    if regular.is_empty() {
        log::warn!("no usable system font found; Now Playing text will not be drawn");
    }
    Fonts { regular, bold }
}

pub(crate) fn fonts() -> &'static Fonts {
    static FONTS: OnceLock<Fonts> = OnceLock::new();
    FONTS.get_or_init(load_fonts)
}

// ---------------------------------------------------------------------------
// Canvas & text
// ---------------------------------------------------------------------------

struct Canvas {
    w: u32,
    h: u32,
    data: Vec<u8>,
}

impl Canvas {
    fn new(w: u32, h: u32) -> Self {
        Self { w, h, data: vec![0; (w * h * 4) as usize] }
    }

    /// Straight-alpha "source over" with extra coverage.
    fn blend(&mut self, x: i32, y: i32, c: [u8; 4], cov: f32) {
        if x < 0 || y < 0 || x >= self.w as i32 || y >= self.h as i32 {
            return;
        }
        let sa = c[3] as f32 / 255.0 * cov.clamp(0.0, 1.0);
        if sa <= 0.0 {
            return;
        }
        let i = ((y as u32 * self.w + x as u32) * 4) as usize;
        let px = &mut self.data[i..i + 4];
        let da = px[3] as f32 / 255.0;
        let oa = sa + da * (1.0 - sa);
        for k in 0..3 {
            px[k] = ((c[k] as f32 * sa + px[k] as f32 * da * (1.0 - sa)) / oa).round() as u8;
        }
        px[3] = (oa * 255.0).round() as u8;
    }

    /// Filled rectangle with anti-aliased rounded corners.
    fn rounded_rect(&mut self, x0: i32, y0: i32, w: i32, h: i32, r: f32, c: [u8; 4]) {
        for y in y0.max(0)..(y0 + h).min(self.h as i32) {
            for x in x0.max(0)..(x0 + w).min(self.w as i32) {
                let cov = rounded_coverage((x - x0) as f32 + 0.5, (y - y0) as f32 + 0.5, w as f32, h as f32, r);
                self.blend(x, y, c, cov);
            }
        }
    }

    fn into_frame(self) -> VideoFrame {
        VideoFrame::new(self.w, self.h, self.data, Duration::ZERO)
    }
}

/// Coverage of pixel centre (px, py) inside a w×h rect with corner radius r.
fn rounded_coverage(px: f32, py: f32, w: f32, h: f32, r: f32) -> f32 {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    if r < 0.5 {
        return 1.0;
    }
    let cx = px.clamp(r, w - r);
    let cy = py.clamp(r, h - r);
    let d = ((px - cx).powi(2) + (py - cy).powi(2)).sqrt();
    (r - d + 0.5).clamp(0.0, 1.0)
}

fn glyph_for(fonts: &[FontArc], c: char) -> Option<(&FontArc, GlyphId)> {
    fonts
        .iter()
        .find_map(|f| {
            let id = f.glyph_id(c);
            (id.0 != 0).then_some((f, id))
        })
        .or_else(|| fonts.first().map(|f| (f, f.glyph_id(c))))
}

/// Width of `text` at `px` pixels.
fn measure(fonts: &[FontArc], text: &str, px: f32) -> f32 {
    let mut w = 0.0;
    let mut prev: Option<(usize, GlyphId)> = None;
    for c in text.chars() {
        let Some((font, id)) = glyph_for(fonts, c) else { continue };
        let fi = font_index(fonts, font);
        let scaled = font.as_scaled(PxScale::from(px));
        if let Some((pfi, pid)) = prev {
            if pfi == fi {
                w += scaled.kern(pid, id);
            }
        }
        w += scaled.h_advance(id);
        prev = Some((fi, id));
    }
    w
}

fn font_index(fonts: &[FontArc], f: &FontArc) -> usize {
    fonts.iter().position(|x| std::ptr::eq(x, f)).unwrap_or(0)
}

/// Shorten `text` with an ellipsis so it fits in `max` pixels.
fn fit_text(fonts: &[FontArc], text: &str, px: f32, max: f32) -> String {
    if measure(fonts, text, px) <= max {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let (mut lo, mut hi) = (0usize, chars.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let candidate: String = chars[..mid].iter().collect::<String>().trim_end().to_string() + "…";
        if measure(fonts, &candidate, px) <= max {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo == 0 {
        return String::new();
    }
    chars[..lo].iter().collect::<String>().trim_end().to_string() + "…"
}

fn draw_text(canvas: &mut Canvas, fonts: &[FontArc], text: &str, px: f32, x: f32, baseline: f32, color: [u8; 4]) {
    let mut pen = x;
    let mut prev: Option<(usize, GlyphId)> = None;
    for c in text.chars() {
        let Some((font, id)) = glyph_for(fonts, c) else { continue };
        let fi = font_index(fonts, font);
        let scaled = font.as_scaled(PxScale::from(px));
        if let Some((pfi, pid)) = prev {
            if pfi == fi {
                pen += scaled.kern(pid, id);
            }
        }
        let glyph = id.with_scale_and_position(px, ab_glyph::point(pen, baseline));
        if let Some(outline) = font.outline_glyph(glyph) {
            let b = outline.px_bounds();
            outline.draw(|gx, gy, cov| {
                canvas.blend(b.min.x as i32 + gx as i32, b.min.y as i32 + gy as i32, color, cov);
            });
        }
        pen += scaled.h_advance(id);
        prev = Some((fi, id));
    }
}

/// Ascent and line height of the primary font at `px`.
fn metrics(font: Option<&FontArc>, px: f32) -> (f32, f32) {
    match font {
        Some(f) => {
            let s = f.as_scaled(PxScale::from(px));
            (s.ascent(), (s.ascent() - s.descent() + s.line_gap()).max(px))
        }
        None => (px * 0.8, px * 1.2),
    }
}

// ---------------------------------------------------------------------------
// Card
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CardStyle {
    pub template: String,
    pub show_album_art: bool,
    pub font_size: f32,
    pub color: [u8; 4],
    pub background: [u8; 4],
    pub width: u32,
}

fn with_alpha(c: [u8; 4], f: f32) -> [u8; 4] {
    [c[0], c[1], c[2], (c[3] as f32 * f).round() as u8]
}

fn cover_square(art: &VideoFrame, side: u32) -> Option<image::RgbaImage> {
    let img = image::RgbaImage::from_raw(art.width, art.height, art.data.to_vec())?;
    let s = img.width().min(img.height());
    if s == 0 || side == 0 {
        return None;
    }
    let cropped = image::imageops::crop_imm(&img, (img.width() - s) / 2, (img.height() - s) / 2, s, s).to_image();
    Some(image::imageops::resize(&cropped, side, side, image::imageops::FilterType::Triangle))
}

/// Render the card for `track` (None = nothing playing).
pub(crate) fn render_card(style: &CardStyle, track: Option<&TrackInfo>, fonts: &Fonts) -> VideoFrame {
    let fs = if style.font_size.is_finite() { style.font_size.clamp(6.0, 300.0) } else { 32.0 };
    let width = style.width.clamp(64, 8192);
    let pad = (fs * 0.5).round().max(4.0);
    let regular: &[FontArc] = &fonts.regular;
    let bold_set: Vec<FontArc>;
    let title_fonts: &[FontArc] = match &fonts.bold {
        Some(b) => {
            bold_set = std::iter::once(b.clone()).chain(regular.iter().cloned()).collect();
            &bold_set
        }
        None => regular,
    };

    // (text, px, color, fonts)
    let mut lines: Vec<(String, f32, [u8; 4], &[FontArc])> = Vec::new();
    match track {
        Some(t) => {
            for (i, l) in format_template(&style.template, t).into_iter().enumerate() {
                if i == 0 {
                    lines.push((l, fs, style.color, title_fonts));
                } else {
                    lines.push((l, (fs * 0.8).round(), with_alpha(style.color, 0.8), regular));
                }
            }
        }
        None => lines.push((NOTHING_PLAYING.into(), (fs * 0.8).round(), with_alpha(style.color, 0.6), regular)),
    }
    if lines.is_empty() {
        // Template expanded to nothing (e.g. only {album} on a track without album).
        lines.push((track.map(|t| t.title.clone()).unwrap_or_default(), fs, style.color, title_fonts));
    }

    let line_metrics: Vec<(f32, f32)> = lines.iter().map(|(_, px, _, f)| metrics(f.first(), *px)).collect();
    let text_h: f32 = line_metrics.iter().map(|m| m.1).sum();
    let progress = track.and_then(|t| {
        let len = t.length?.as_secs_f32();
        (len > 0.0).then(|| (t.position.as_secs_f32() / len).clamp(0.0, 1.0))
    });
    let bar_h = (fs * 0.12).round().max(2.0);
    let content_h = text_h + if progress.is_some() { pad * 0.6 + bar_h } else { 0.0 };
    let art_side = if style.show_album_art && track.is_some() { content_h.max(fs * 2.5).round() } else { 0.0 };
    let height = (content_h.max(art_side) + 2.0 * pad).round().max(1.0) as u32;

    let mut canvas = Canvas::new(width, height);
    let radius = pad * 0.8;
    canvas.rounded_rect(0, 0, width as i32, height as i32, radius, style.background);

    let mut text_x = pad;
    if art_side > 0.0 {
        let side = art_side as u32;
        let ax = pad as i32;
        let ay = ((height as f32 - art_side) / 2.0).round() as i32;
        let r = (art_side * 0.06).max(2.0);
        match track.and_then(|t| t.art.as_ref()).and_then(|a| cover_square(a, side)) {
            Some(img) => {
                for (x, y, p) in img.enumerate_pixels() {
                    let cov = rounded_coverage(x as f32 + 0.5, y as f32 + 0.5, art_side, art_side, r);
                    canvas.blend(ax + x as i32, ay + y as i32, p.0, cov);
                }
            }
            None => canvas.rounded_rect(ax, ay, side as i32, side as i32, r, with_alpha(style.color, 0.15)),
        }
        text_x += art_side + pad;
    }
    let avail = (width as f32 - text_x - pad).max(0.0);

    let mut y = ((height as f32 - content_h) / 2.0).max(0.0);
    for ((text, px, color, fset), (ascent, lh)) in lines.iter().zip(&line_metrics) {
        let fitted = fit_text(fset, text, *px, avail);
        draw_text(&mut canvas, fset, &fitted, *px, text_x, (y + ascent).round(), *color);
        y += lh;
    }

    if let Some(p) = progress {
        let by = (y + pad * 0.6).round() as i32;
        let bw = avail.round() as i32;
        let br = bar_h / 2.0;
        canvas.rounded_rect(text_x as i32, by, bw, bar_h as i32, br, with_alpha(style.color, 0.25));
        let filled = (avail * p).round() as i32;
        if filled > 0 {
            canvas.rounded_rect(text_x as i32, by, filled, bar_h as i32, br, style.color);
        }
    }
    canvas.into_frame()
}

// ---------------------------------------------------------------------------
// Video source
// ---------------------------------------------------------------------------

#[derive(PartialEq)]
struct RenderKey {
    style: CardStyle,
    track: Option<(String, String, String, String, bool, Option<Duration>)>,
    art: usize,
    /// Progress quantised to ~1/400 so the bar moves smoothly without per-frame redraws.
    progress: Option<u32>,
}

fn key_for(style: &CardStyle, track: Option<&TrackInfo>) -> RenderKey {
    RenderKey {
        style: style.clone(),
        track: track.map(|t| (t.title.clone(), t.artist.clone(), t.album.clone(), t.player.clone(), t.playing, t.length)),
        art: track.and_then(|t| t.art.as_ref()).map_or(0, |a| Arc::as_ptr(&a.data) as usize),
        progress: track.and_then(|t| {
            let len = t.length?.as_secs_f64();
            (len > 0.0).then(|| ((t.position.as_secs_f64() / len).clamp(0.0, 1.0) * 400.0) as u32)
        }),
    }
}

struct NowPlayingSource {
    service: Arc<MusicService>,
    provider: MusicProvider,
    style: CardStyle,
    last_query: Option<Instant>,
    track: Option<TrackInfo>,
    key: Option<RenderKey>,
    frame: Option<VideoFrame>,
}

fn parse_kind(kind: &SourceKind) -> Option<(MusicProvider, CardStyle)> {
    match kind {
        SourceKind::NowPlaying { provider, template, show_album_art, font_size, color, background, width } => Some((
            provider.clone(),
            CardStyle {
                template: template.clone(),
                show_album_art: *show_album_art,
                font_size: *font_size,
                color: *color,
                background: *background,
                width: *width,
            },
        )),
        _ => None,
    }
}

impl VideoSource for NowPlayingSource {
    fn latest_frame(&mut self) -> Option<VideoFrame> {
        if self.last_query.is_none_or(|t| t.elapsed() >= QUERY_INTERVAL) {
            self.last_query = Some(Instant::now());
            self.track = self.service.now_playing(&self.provider);
        }
        let key = key_for(&self.style, self.track.as_ref());
        if self.key.as_ref() != Some(&key) || self.frame.is_none() {
            self.frame = Some(render_card(&self.style, self.track.as_ref(), fonts()));
            self.key = Some(key);
        }
        self.frame.clone()
    }

    fn update(&mut self, kind: &SourceKind) -> anyhow::Result<()> {
        let (provider, style) = parse_kind(kind).ok_or_else(|| anyhow::anyhow!("recreate"))?;
        if provider != self.provider {
            self.provider = provider;
            self.last_query = None;
        }
        self.style = style;
        self.key = None;
        Ok(())
    }
}

pub(crate) fn create(cfg: &SourceConfig, service: Arc<MusicService>) -> anyhow::Result<Option<Box<dyn VideoSource>>> {
    let Some((provider, style)) = parse_kind(&cfg.kind) else { return Ok(None) };
    Ok(Some(Box::new(NowPlayingSource {
        service,
        provider,
        style,
        last_query: None,
        track: None,
        key: None,
        frame: None,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn style() -> CardStyle {
        CardStyle {
            template: "{title}\\n{artist}".into(),
            show_album_art: true,
            font_size: 24.0,
            color: [255, 255, 255, 255],
            background: [0, 0, 0, 160],
            width: 400,
        }
    }

    fn opaque_pixels(f: &VideoFrame, x0: u32, x1: u32) -> usize {
        let mut n = 0;
        for y in 0..f.height {
            for x in x0..x1.min(f.width) {
                let i = ((y * f.width + x) * 4) as usize;
                if f.data[i] > 200 && f.data[i + 3] > 200 {
                    n += 1;
                }
            }
        }
        n
    }

    #[test]
    fn renders_card_with_art_and_text() {
        let art = VideoFrame::solid(64, 32, [200, 30, 30, 255], Duration::ZERO);
        let t = TrackInfo {
            title: "A very long song title that certainly does not fit in the card width".into(),
            artist: "Artist".into(),
            art: Some(art),
            length: Some(Duration::from_secs(100)),
            position: Duration::from_secs(50),
            playing: true,
            ..Default::default()
        };
        let f = render_card(&style(), Some(&t), fonts());
        assert_eq!(f.width, 400);
        assert_eq!(f.data.len(), (f.width * f.height * 4) as usize);
        assert!(f.height >= 60, "height {}", f.height);
        // Art square: red pixel near the left, vertically centred.
        let pad = 12;
        let i = (((f.height / 2) * f.width + pad + 10) * 4) as usize;
        assert_eq!(&f.data[i..i + 3], &[200, 30, 30]);
        // Corner of the rounded background is transparent.
        assert_eq!(f.data[3], 0);
        // Text drawn (white pixels right of the art), only if a system font exists.
        if !fonts().regular.is_empty() {
            assert!(opaque_pixels(&f, 100, 400) > 50);
        }
    }

    #[test]
    fn nothing_playing_card() {
        let f = render_card(&style(), None, fonts());
        assert_eq!(f.width, 400);
        assert!(f.height > 0 && f.height < 60);
    }

    #[test]
    fn ellipsis_fits() {
        let fonts = &fonts().regular;
        if fonts.is_empty() {
            return;
        }
        let s = fit_text(fonts, "Hello wonderful world of music", 20.0, 80.0);
        assert!(s.ends_with('…'));
        assert!(measure(fonts, &s, 20.0) <= 80.0);
        assert_eq!(fit_text(fonts, "Hi", 20.0, 80.0), "Hi");
    }

    #[test]
    fn rounded_coverage_corners() {
        assert_eq!(rounded_coverage(0.5, 0.5, 100.0, 100.0, 10.0), 0.0);
        assert_eq!(rounded_coverage(50.0, 50.0, 100.0, 100.0, 10.0), 1.0);
        assert_eq!(rounded_coverage(0.5, 50.0, 100.0, 100.0, 10.0), 1.0);
    }

    #[test]
    fn source_rerenders_only_on_change() {
        let svc = Arc::new(MusicService::new(recorder_core::MusicSettings::default()));
        let cfg = SourceConfig {
            id: recorder_core::SourceId::new(),
            name: "np".into(),
            kind: SourceKind::NowPlaying {
                provider: MusicProvider::MprisPlayer { player: "no-such-player-xyz".into() },
                template: "{title}".into(),
                show_album_art: false,
                font_size: 20.0,
                color: [255; 4],
                background: [0, 0, 0, 128],
                width: 300,
            },
        };
        let mut src = create(&cfg, svc).unwrap().unwrap();
        let a = src.latest_frame().unwrap();
        let b = src.latest_frame().unwrap();
        assert!(Arc::ptr_eq(&a.data, &b.data), "unchanged state must not re-render");
        let mut kind = cfg.kind.clone();
        if let SourceKind::NowPlaying { width, .. } = &mut kind {
            *width = 200;
        }
        src.update(&kind).unwrap();
        assert_eq!(src.latest_frame().unwrap().width, 200);
        assert!(src.update(&SourceKind::TestPattern { width: 1, height: 1 }).is_err());
    }
}

