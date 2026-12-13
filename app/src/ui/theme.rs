//! Visual theme: a polished dark theme (default) plus a light variant.

use egui::{Color32, CornerRadius, Stroke, Visuals};
use recorder_core::Theme;

pub const ACCENT: Color32 = Color32::from_rgb(0x8b, 0x5c, 0xf6);
pub const DANGER: Color32 = Color32::from_rgb(0xdc, 0x35, 0x45);
pub const WARN: Color32 = Color32::from_rgb(0xf0, 0xad, 0x2e);
pub const OK: Color32 = Color32::from_rgb(0x3c, 0xc0, 0x6a);
pub const LIVE: Color32 = Color32::from_rgb(0xe8, 0x3e, 0x8c);

fn dark_visuals() -> Visuals {
    let mut v = Visuals::dark();
    let bg0 = Color32::from_rgb(0x15, 0x16, 0x1b);
    let bg1 = Color32::from_rgb(0x1d, 0x1f, 0x26);
    let bg2 = Color32::from_rgb(0x27, 0x2a, 0x33);
    let bg3 = Color32::from_rgb(0x33, 0x37, 0x42);
    v.panel_fill = bg1;
    v.window_fill = bg1;
    v.extreme_bg_color = bg0;
    v.faint_bg_color = Color32::from_rgb(0x22, 0x24, 0x2c);
    v.window_stroke = Stroke::new(1.0, bg3);
    v.window_corner_radius = CornerRadius::same(8);
    v.menu_corner_radius = CornerRadius::same(6);
    v.selection.bg_fill = ACCENT.linear_multiply(0.55);
    v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
    v.hyperlink_color = Color32::from_rgb(0xa7, 0x8b, 0xfa);

    let r = CornerRadius::same(4);
    v.widgets.noninteractive.bg_fill = bg1;
    v.widgets.noninteractive.weak_bg_fill = bg1;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, bg3);
    v.widgets.noninteractive.corner_radius = r;
    v.widgets.inactive.bg_fill = bg2;
    v.widgets.inactive.weak_bg_fill = bg2;
    v.widgets.inactive.corner_radius = r;
    v.widgets.hovered.bg_fill = bg3;
    v.widgets.hovered.weak_bg_fill = bg3;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT.linear_multiply(0.7));
    v.widgets.hovered.corner_radius = r;
    v.widgets.active.bg_fill = ACCENT.linear_multiply(0.8);
    v.widgets.active.weak_bg_fill = ACCENT.linear_multiply(0.8);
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

pub fn apply(ctx: &egui::Context, theme: Theme) {
    ctx.set_visuals_of(egui::Theme::Dark, dark_visuals());
    ctx.set_visuals_of(egui::Theme::Light, light_visuals());
    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = egui::vec2(6.0, 5.0);
        style.spacing.button_padding = egui::vec2(8.0, 3.0);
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
        Color32::from_rgb(0x10, 0x11, 0x15)
    } else {
        Color32::from_rgb(0xc8, 0xca, 0xd0)
    }
}
