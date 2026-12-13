//! Small reusable UI helpers.

use egui::{ColorImage, TextureHandle, TextureOptions};
use recorder_core::{DeviceInfo, VideoFrame};

/// Upload (or update) an RGBA frame into a texture.
pub fn upload_frame(
    ctx: &egui::Context,
    tex: &mut Option<TextureHandle>,
    name: &str,
    frame: &VideoFrame,
) {
    let expected = frame.width as usize * frame.height as usize * 4;
    if frame.width == 0 || frame.height == 0 || frame.data.len() < expected {
        return;
    }
    let max = ctx.input(|i| i.max_texture_side) as u32;
    let image = if frame.width > max || frame.height > max {
        let s = (max as f32 / frame.width.max(frame.height) as f32).min(1.0);
        let w = ((frame.width as f32 * s) as u32).max(1);
        let h = ((frame.height as f32 * s) as u32).max(1);
        let scaled = recorder_compositor::scale_frame(frame, w, h);
        ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &scaled.data[..])
    } else {
        ColorImage::from_rgba_unmultiplied(
            [frame.width as usize, frame.height as usize],
            &frame.data[..expected],
        )
    };
    match tex {
        Some(t) => t.set(image, TextureOptions::LINEAR),
        None => *tex = Some(ctx.load_texture(name, image, TextureOptions::LINEAR)),
    }
}

/// A titled dock panel occupying exactly `rect`; the body gets a clipped child ui.
pub fn dock(ui: &mut egui::Ui, rect: egui::Rect, title: &str, body: impl FnOnce(&mut egui::Ui)) {
    let visuals = ui.visuals().clone();
    let painter = ui.painter_at(rect);
    let header_h = 28.0;
    // Modern card: gently rounded corners on the box and its header.
    const R: u8 = 10;
    painter.rect(
        rect,
        R,
        visuals.extreme_bg_color,
        visuals.widgets.noninteractive.bg_stroke,
        egui::StrokeKind::Inside,
    );
    let header = egui::Rect::from_min_size(rect.min, egui::vec2(rect.width(), header_h));
    painter.rect_filled(
        header.shrink(1.0),
        egui::CornerRadius {
            nw: R - 1,
            ne: R - 1,
            sw: 0,
            se: 0,
        },
        visuals.faint_bg_color,
    );
    painter.text(
        header.left_center() + egui::vec2(14.0, 0.0),
        egui::Align2::LEFT_CENTER,
        title,
        egui::FontId::proportional(13.5),
        visuals.strong_text_color(),
    );
    let body_rect = egui::Rect::from_min_max(
        rect.min + egui::vec2(10.0, header_h + 6.0),
        rect.max - egui::vec2(10.0, 10.0),
    );
    if body_rect.width() <= 0.0 || body_rect.height() <= 0.0 {
        return;
    }
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(title)
            .max_rect(body_rect)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    child.set_clip_rect(body_rect.intersect(ui.clip_rect()));
    body(&mut child);
}

/// A combo box over enumerated devices with a "Default" (None) entry.
pub fn device_combo(
    ui: &mut egui::Ui,
    id: &str,
    value: &mut Option<String>,
    devices: &[DeviceInfo],
    default_label: &str,
) -> bool {
    let mut changed = false;
    let selected = match value {
        None => default_label.to_string(),
        Some(v) => devices
            .iter()
            .find(|d| &d.id == v)
            .map(|d| d.name.clone())
            .unwrap_or_else(|| format!("{v} (not found)")),
    };
    egui::ComboBox::from_id_salt(id)
        .selected_text(selected)
        .width(ui.available_width().min(360.0))
        .show_ui(ui, |ui| {
            if ui
                .selectable_label(value.is_none(), default_label)
                .clicked()
            {
                *value = None;
                changed = true;
            }
            for d in devices {
                let sel = value.as_deref() == Some(d.id.as_str());
                if ui
                    .selectable_label(sel, &d.name)
                    .on_hover_text(&d.id)
                    .clicked()
                {
                    *value = Some(d.id.clone());
                    changed = true;
                }
            }
        });
    changed
}

/// Colour button editing an unmultiplied RGBA array.
pub fn color_edit(ui: &mut egui::Ui, rgba: &mut [u8; 4]) -> bool {
    ui.color_edit_button_srgba_unmultiplied(rgba).changed()
}
