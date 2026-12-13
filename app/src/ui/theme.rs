//! Visual theme: a polished dark theme (default) plus a light variant.

use egui::{Color32, CornerRadius, Stroke, Visuals};
use recorder_core::Theme;

pub const ACCENT: Color32 = Color32::from_rgb(0x8b, 0x5c, 0xf6);

/// Colours the dark theme is built from. They follow the background: the
/// night sky has its own purple set, and a GIF background gets a set built
/// from its main hue (see [`Palette::from_hue`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    /// Highlights: selection, toggles, the rail marker, replay button.
    pub accent: Color32,
    /// Darkest tint: panels, menus, see-through boxes.
    pub deep: Color32,
    /// Control fill: buttons, combo boxes.
    pub mid: Color32,
    /// Outlines and hovered controls.
    pub line: Color32,
}

impl Palette {
    pub const NIGHT: Palette = Palette {
        accent: Color32::from_rgb(0xc0, 0x4f, 0xd0),
        deep: Color32::from_rgb(0x12, 0x08, 0x1c),
        mid: Color32::from_rgb(0x2a, 0x1a, 0x3a),
        line: Color32::from_rgb(0x9a, 0x7c, 0xb8),
    };

    /// A palette around one hue (0..1), dark enough for white text.
    pub fn from_hue(h: f32) -> Palette {
        // Gamma (perceptual) space, so "0.13 value" really looks that dark.
        let c = |s: f32, v: f32| Color32::from(egui::ecolor::HsvaGamma { h, s, v, a: 1.0 });
        Palette {
            accent: c(0.78, 0.70),
            deep: c(0.70, 0.13),
            mid: c(0.55, 0.27),
            line: c(0.32, 0.78),
        }
    }
}

static PALETTE: std::sync::RwLock<Palette> = std::sync::RwLock::new(Palette::NIGHT);

pub fn palette() -> Palette {
    *PALETTE.read().unwrap_or_else(|e| e.into_inner())
}

/// Sets the palette; true if it changed (the visuals then need re-applying).
pub fn set_palette(p: Palette) -> bool {
    let mut cur = PALETTE.write().unwrap_or_else(|e| e.into_inner());
    let changed = *cur != p;
    *cur = p;
    changed
}

pub fn accent() -> Color32 {
    palette().accent
}

/// The app colour picked in Settings → General, as a hue (0..1). None means
/// automatic: colours follow the background.
static UI_HUE: std::sync::RwLock<Option<f32>> = std::sync::RwLock::new(None);

pub fn ui_hue() -> Option<f32> {
    *UI_HUE.read().unwrap_or_else(|e| e.into_inner())
}

/// Sets the chosen hue; true if it changed.
pub fn set_ui_hue(h: Option<f32>) -> bool {
    let mut cur = UI_HUE.write().unwrap_or_else(|e| e.into_inner());
    let changed = *cur != h;
    *cur = h;
    changed
}

/// Recolours one of the night sky's built-in purple colours to the chosen hue,
/// keeping its brightness and saturation. Unchanged when the hue is automatic.
fn sky_tint(c: Color32) -> Color32 {
    match ui_hue() {
        None => c,
        Some(h) => {
            let mut x = egui::ecolor::HsvaGamma::from(c);
            x.h = h;
            Color32::from(x)
        }
    }
}

/// See-through tinted fill behind boxes so white text reads on any background.
pub fn glass() -> Color32 {
    let d = palette().deep;
    Color32::from_rgba_unmultiplied(d.r(), d.g(), d.b(), 230)
}

/// The deep tint at a given opacity, for the rail, strip and cards.
pub fn deep_alpha(a: u8) -> Color32 {
    let d = palette().deep;
    Color32::from_rgba_unmultiplied(d.r(), d.g(), d.b(), a)
}
pub const DANGER: Color32 = Color32::from_rgb(0xdc, 0x35, 0x45);
pub const WARN: Color32 = Color32::from_rgb(0xf0, 0xad, 0x2e);
pub const OK: Color32 = Color32::from_rgb(0x3c, 0xc0, 0x6a);
pub const LIVE: Color32 = Color32::from_rgb(0xe8, 0x3e, 0x8c);

fn dark_visuals() -> Visuals {
    let mut v = Visuals::dark();
    // Tinted from the background's palette: deep panels, mid controls,
    // lighter outlines, and the palette accent for highlights.
    let p = palette();
    let accent = p.accent;
    let bg1 = p.deep;
    let bg2 = p.mid;
    let bg3 = p.line;
    v.panel_fill = bg1;
    v.window_fill = bg1;
    v.extreme_bg_color = bg1.linear_multiply(0.6);
    v.faint_bg_color = bg1.linear_multiply(0.8);
    v.window_stroke = Stroke::new(1.5, bg3);
    // High-contrast text: labels near white, dimmed text still clearly legible.
    v.weak_text_color = Some(Color32::from_gray(205));
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, Color32::from_gray(240));
    v.widgets.inactive.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    v.widgets.hovered.fg_stroke = Stroke::new(1.5, Color32::WHITE);
    v.widgets.active.fg_stroke = Stroke::new(1.5, Color32::WHITE);
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, bg3.gamma_multiply(0.7));
    v.window_corner_radius = CornerRadius::same(10);
    v.menu_corner_radius = CornerRadius::same(8);
    v.selection.bg_fill = accent;
    v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
    v.hyperlink_color = accent.gamma_multiply(1.4);

    // Flat controls with gently rounded corners.
    let r = CornerRadius::same(6);
    v.widgets.noninteractive.bg_fill = bg1;
    v.widgets.noninteractive.weak_bg_fill = bg1;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.5, bg3);
    v.widgets.noninteractive.corner_radius = r;
    v.widgets.inactive.bg_fill = bg2;
    v.widgets.inactive.weak_bg_fill = bg2;
    v.widgets.inactive.corner_radius = r;
    v.widgets.hovered.bg_fill = bg3;
    v.widgets.hovered.weak_bg_fill = bg3;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, accent);
    v.widgets.hovered.corner_radius = r;
    v.widgets.active.bg_fill = accent;
    v.widgets.active.weak_bg_fill = accent;
    v.widgets.active.corner_radius = r;
    v.widgets.open.bg_fill = bg3;
    v.widgets.open.weak_bg_fill = bg3;
    v.widgets.open.corner_radius = r;
    v
}

fn light_visuals() -> Visuals {
    let mut v = Visuals::light();
    v.selection.bg_fill = ACCENT.linear_multiply(0.45);
    v.hyperlink_color = ACCENT;
    v.window_corner_radius = CornerRadius::same(8);
    v
}

/// Inter (SIL OFL 1.1, see assets/fonts/OFL.txt): a sharp modern face for
/// all proportional text. Numbers in timers keep egui's monospace font, and
/// egui's defaults stay as fallbacks for symbols and emoji.
pub fn install_fonts(ctx: &egui::Context) {
    const NAME: &str = "Inter";
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        NAME.to_owned(),
        std::sync::Arc::new(egui::FontData::from_static(include_bytes!(
            "../../assets/fonts/Inter.ttf"
        ))),
    );
    fonts
        .families
        .entry(egui::FontFamily::Proportional)
        .or_default()
        .insert(0, NAME.to_owned());
    add_system_fallbacks(&mut fonts);
    add_logo_font(&mut fonts);
    ctx.set_fonts(fonts);
}

/// Font family for the double-struck ("blackboard bold") wordmark.
pub const LOGO_FAMILY: &str = "logo";
static LOGO_FONT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether a font with double-struck letters was found for the logo.
pub fn has_logo_font() -> bool {
    LOGO_FONT.load(std::sync::atomic::Ordering::Relaxed)
}

/// Cambria Math (face 1 of cambria.ttc, shipped with Windows) has the
/// double-struck alphabet. It is read from the system, not bundled.
#[cfg_attr(not(windows), allow(unused_variables))]
fn add_logo_font(fonts: &mut egui::FontDefinitions) {
    #[cfg(windows)]
    {
        let path = std::env::var_os("WINDIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| "C:\\Windows".into())
            .join("Fonts")
            .join("cambria.ttc");
        if let Ok(bytes) = std::fs::read(path) {
            let mut data = egui::FontData::from_owned(bytes);
            data.index = 1;
            fonts.font_data.insert("system:cambria-math".into(), std::sync::Arc::new(data));
            fonts.families.insert(
                egui::FontFamily::Name(LOGO_FAMILY.into()),
                vec!["system:cambria-math".into(), "Inter".into()],
            );
            LOGO_FONT.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Japanese / Chinese and Korean glyphs (song titles, file names) from the
/// fonts Windows ships, used only for characters Inter doesn't have. The
/// first font found in each group is used.
fn add_system_fallbacks(fonts: &mut egui::FontDefinitions) {
    #[cfg(windows)]
    {
        let dir = std::env::var_os("WINDIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| "C:\\Windows".into())
            .join("Fonts");
        let groups: [&[&str]; 2] = [
            &["YuGothM.ttc", "meiryo.ttc", "msyh.ttc", "msgothic.ttc"],
            &["malgun.ttf", "malgunsl.ttf"],
        ];
        for group in groups {
            let Some((file, bytes)) = group
                .iter()
                .find_map(|f| std::fs::read(dir.join(f)).ok().map(|b| (*f, b)))
            else {
                continue;
            };
            let name = format!("system:{file}");
            fonts.font_data.insert(name.clone(), std::sync::Arc::new(egui::FontData::from_owned(bytes)));
            for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
                fonts.families.entry(family).or_default().push(name.clone());
            }
        }
    }
    #[cfg(not(windows))]
    let _ = fonts;
}

pub fn apply(ctx: &egui::Context, theme: Theme) {
    ctx.set_visuals_of(egui::Theme::Dark, dark_visuals());
    ctx.set_visuals_of(egui::Theme::Light, light_visuals());
    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = egui::vec2(6.0, 5.0);
        style.spacing.button_padding = egui::vec2(10.0, 4.0);
        style.spacing.interact_size.y = 22.0;
    });
    ctx.set_theme(match theme {
        Theme::Dark => egui::ThemePreference::Dark,
        Theme::Light => egui::ThemePreference::Light,
        Theme::System => egui::ThemePreference::System,
    });
}

/// Background behind the preview canvas.
pub fn canvas_bg(ctx: &egui::Context) -> Color32 {
    if ctx.global_style().visuals.dark_mode {
        Color32::BLACK
    } else {
        Color32::from_rgb(0xc8, 0xca, 0xd0)
    }
}

/// Cheap, stable pseudo-random value in 0..1 for star placement.
fn hash01(i: u32) -> f32 {
    let mut x = i.wrapping_mul(0x9E37_79B1) ^ 0x85EB_CA6B;
    x ^= x >> 15;
    x = x.wrapping_mul(0x2C1B_3C6D);
    x ^= x >> 12;
    (x & 0xFFFF) as f32 / 65535.0
}

/// Night-sky backdrop for `rect` (dark theme only): a deep purple sky, a
/// softly twinkling starfield, a glowing pink moon low on the right and dark
/// clouds drifting across its lower half. Drawn with shapes, no image file.
pub fn paint_night_sky(ctx: &egui::Context, painter: &egui::Painter, rect: egui::Rect) {
    if !ctx.global_style().visuals.dark_mode || rect.width() < 1.0 || rect.height() < 1.0 {
        return;
    }
    let t = ctx.input(|i| i.time) as f32;
    let (w, h) = (rect.width(), rect.height());

    // Sky: purple at the top fading to near-black at the bottom.
    let top = sky_tint(Color32::from_rgb(0x1c, 0x0c, 0x28));
    let bottom = sky_tint(Color32::from_rgb(0x06, 0x03, 0x0a));
    let mut sky = egui::Mesh::default();
    sky.colored_vertex(rect.left_top(), top);
    sky.colored_vertex(rect.right_top(), top);
    sky.colored_vertex(rect.right_bottom(), bottom);
    sky.colored_vertex(rect.left_bottom(), bottom);
    sky.add_triangle(0, 1, 2);
    sky.add_triangle(0, 2, 3);
    painter.add(egui::Shape::mesh(sky));

    // Starfield: density scales with area; each star twinkles slowly.
    let count = ((w * h) / 2200.0).min(900.0) as u32;
    for i in 0..count {
        let x = rect.left() + hash01(i * 3) * w;
        let y = rect.top() + hash01(i * 3 + 1) * h;
        let b = hash01(i * 3 + 2);
        let twinkle = 0.7 + 0.3 * (t * 1.3 + b * 40.0).sin();
        let alpha = ((35.0 + 200.0 * b * b) * twinkle) as u8;
        let tint = 215 + (40.0 * hash01(i * 7 + 5)) as u8;
        painter.circle_filled(
            egui::pos2(x, y),
            0.5 + 1.3 * b * b,
            sky_tint(Color32::from_rgba_unmultiplied(255, tint, 255, alpha)),
        );
    }

    // Moon, low on the right where the layout leaves open sky.
    let r = (h * 0.12).min(w * 0.09).max(24.0);
    let c = egui::pos2(rect.left() + w * 0.84, rect.top() + h * 0.74);
    for i in 0..16 {
        let k = i as f32 / 16.0;
        painter.circle_filled(
            c,
            r * (1.0 + 1.8 * (1.0 - k)),
            sky_tint(Color32::from_rgba_unmultiplied(220, 80, 235, (2.0 + 7.0 * k * k) as u8)),
        );
    }
    painter.circle_filled(c, r, sky_tint(Color32::from_rgb(0xee, 0xa6, 0xf2)));
    painter.circle_filled(
        c + egui::vec2(-0.18, -0.18) * r,
        r * 0.72,
        sky_tint(Color32::from_rgba_unmultiplied(255, 228, 255, 90)),
    );
    // A few soft maria so it reads as a moon, not a dot.
    for (dx, dy, rr) in [
        (0.25, -0.30, 0.22),
        (-0.30, 0.10, 0.18),
        (0.05, 0.35, 0.14),
        (0.40, 0.20, 0.10),
    ] {
        painter.circle_filled(
            c + egui::vec2(dx, dy) * r,
            r * rr,
            sky_tint(Color32::from_rgba_unmultiplied(200, 110, 215, 70)),
        );
    }

    // Clouds: dark puffs across the moon's lower half with a pink rim, and a
    // low bank along the bottom. They drift a little over time.
    let drift = (t * 0.07).sin() * r * 0.15;
    let dark = sky_tint(Color32::from_rgba_unmultiplied(0x0b, 0x05, 0x12, 240));
    let rim = sky_tint(Color32::from_rgba_unmultiplied(225, 110, 235, 70));
    let puffs = [
        (-2.4, 0.55, 0.45),
        (-1.8, 0.45, 0.55),
        (-1.1, 0.50, 0.60),
        (-0.4, 0.62, 0.55),
        (0.3, 0.58, 0.62),
        (1.0, 0.70, 0.50),
        (1.6, 0.66, 0.45),
        (2.2, 0.80, 0.40),
    ];
    for (dx, dy, rr) in puffs {
        let p = c + egui::vec2(dx * r + drift, dy * r);
        painter.circle_filled(p + egui::vec2(0.0, -2.5), r * rr, rim);
    }
    for (dx, dy, rr) in puffs {
        let p = c + egui::vec2(dx * r + drift, dy * r);
        painter.circle_filled(p, r * rr, dark);
        painter.circle_filled(p + egui::vec2(0.0, r * rr * 0.6), r * rr * 1.1, dark);
    }
    let bank = h * 0.07;
    let mut x = rect.left() - bank;
    let mut i = 0u32;
    while x < rect.right() + bank {
        let rr = bank * (0.7 + 0.6 * hash01(1000 + i));
        painter.circle_filled(egui::pos2(x - drift * 0.5, rect.bottom() - bank * 0.2), rr, dark);
        x += bank * 0.9;
        i += 1;
    }
}
