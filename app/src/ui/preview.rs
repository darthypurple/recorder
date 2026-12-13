//! Central preview/program canvases and interactive scene editing.

use egui::{pos2, vec2, Align2, Color32, CursorIcon, FontId, Pos2, Rect, Sense, Stroke, TextureId};
use recorder_core::{ItemId, SceneId, SceneItem, Transform, TransitionKind};

use super::{theme, RecorderApp};

const HANDLE_RADIUS: f32 = 4.5;
const HANDLE_GRAB: f32 = 9.0;
const SNAP_PX: f32 = 8.0;
const SELECT_COLOR: Color32 = Color32::from_rgb(0xff, 0x3b, 0x3b);

/// Handle position as fractions of the item's width/height.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Handle {
    pub hx: f32,
    pub hy: f32,
}

impl Handle {
    const ALL: [Handle; 8] = [
        Handle { hx: 0.0, hy: 0.0 },
        Handle { hx: 0.5, hy: 0.0 },
        Handle { hx: 1.0, hy: 0.0 },
        Handle { hx: 1.0, hy: 0.5 },
        Handle { hx: 1.0, hy: 1.0 },
        Handle { hx: 0.5, hy: 1.0 },
        Handle { hx: 0.0, hy: 1.0 },
        Handle { hx: 0.0, hy: 0.5 },
    ];

    fn is_corner(&self) -> bool {
        self.hx != 0.5 && self.hy != 0.5
    }

    fn cursor(&self) -> CursorIcon {
        match (self.hx, self.hy) {
            (0.5, _) => CursorIcon::ResizeVertical,
            (_, 0.5) => CursorIcon::ResizeHorizontal,
            (x, y) if (x == 0.0) == (y == 0.0) => CursorIcon::ResizeNwSe,
            _ => CursorIcon::ResizeNeSw,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum DragKind {
    Move,
    Scale(Handle),
    Crop(Handle),
}

#[derive(Clone, Debug)]
pub struct DragState {
    pub scene: SceneId,
    pub item: ItemId,
    pub kind: DragKind,
    pub start: [f32; 2],
    pub transform: Transform,
    pub src: (u32, u32),
}

/// Axis-aligned item rectangle in canvas space (ignores rotation).
#[derive(Clone, Copy, Debug)]
pub struct ItemRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    /// Cropped source size.
    pub cw: f32,
    pub ch: f32,
}

pub fn item_rect(t: &Transform, src: (u32, u32)) -> ItemRect {
    let cw = src.0.saturating_sub(t.crop.left + t.crop.right) as f32;
    let ch = src.1.saturating_sub(t.crop.top + t.crop.bottom) as f32;
    ItemRect {
        x: t.position[0],
        y: t.position[1],
        w: cw * t.scale[0].abs(),
        h: ch * t.scale[1].abs(),
        cw,
        ch,
    }
}

pub fn fit_to_screen(item: &mut SceneItem, src: (u32, u32), canvas: (f32, f32)) {
    let r = item_rect(&item.transform, src);
    if r.cw <= 0.0 || r.ch <= 0.0 {
        return;
    }
    let s = (canvas.0 / r.cw).min(canvas.1 / r.ch);
    let t = &mut item.transform;
    t.scale = [s * t.scale[0].signum(), s * t.scale[1].signum()];
    t.rotation_deg = 0.0;
    t.position = [(canvas.0 - r.cw * s) / 2.0, (canvas.1 - r.ch * s) / 2.0];
}

pub fn stretch_to_screen(item: &mut SceneItem, src: (u32, u32), canvas: (f32, f32)) {
    let r = item_rect(&item.transform, src);
    if r.cw <= 0.0 || r.ch <= 0.0 {
        return;
    }
    let t = &mut item.transform;
    t.scale = [
        canvas.0 / r.cw * t.scale[0].signum(),
        canvas.1 / r.ch * t.scale[1].signum(),
    ];
    t.rotation_deg = 0.0;
    t.position = [0.0, 0.0];
}

pub fn center_on_screen(item: &mut SceneItem, src: (u32, u32), canvas: (f32, f32)) {
    let r = item_rect(&item.transform, src);
    item.transform.position = [(canvas.0 - r.w) / 2.0, (canvas.1 - r.h) / 2.0];
}

/// Operations on the selected scene item.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ItemOp {
    Fit,
    Stretch,
    Center,
    Reset,
    RotateCw,
    RotateCcw,
    FlipH,
    FlipV,
    Up,
    Down,
    Top,
    Bottom,
    ToggleVisible,
    ToggleLock,
    Remove,
}

impl RecorderApp {
    fn canvas_size(&self) -> (f32, f32) {
        (
            self.settings.video.base_width.max(1) as f32,
            self.settings.video.base_height.max(1) as f32,
        )
    }

    pub fn item_op(&mut self, item_id: ItemId, op: ItemOp) {
        let canvas = self.canvas_size();
        let Some(scene_id) = self.current_scene_id() else {
            return;
        };
        let sizes = self.frames.sizes.clone();
        let Some(scene) = self.collection.scene_mut(scene_id) else {
            return;
        };
        let Some(idx) = scene.items.iter().position(|i| i.id == item_id) else {
            return;
        };
        let src = sizes
            .get(&scene.items[idx].source)
            .copied()
            .unwrap_or((canvas.0 as u32, canvas.1 as u32));
        let n = scene.items.len();
        match op {
            ItemOp::Fit => fit_to_screen(&mut scene.items[idx], src, canvas),
            ItemOp::Stretch => stretch_to_screen(&mut scene.items[idx], src, canvas),
            ItemOp::Center => center_on_screen(&mut scene.items[idx], src, canvas),
            ItemOp::Reset => scene.items[idx].transform = Transform::default(),
            ItemOp::RotateCw | ItemOp::RotateCcw => {
                let t = &mut scene.items[idx].transform;
                let d = if op == ItemOp::RotateCw { 90.0 } else { -90.0 };
                t.rotation_deg = (t.rotation_deg + d).rem_euclid(360.0);
            }
            ItemOp::FlipH => scene.items[idx].transform.scale[0] *= -1.0,
            ItemOp::FlipV => scene.items[idx].transform.scale[1] *= -1.0,
            ItemOp::Up => {
                if idx + 1 < n {
                    scene.items.swap(idx, idx + 1);
                }
            }
            ItemOp::Down => {
                if idx > 0 {
                    scene.items.swap(idx, idx - 1);
                }
            }
            ItemOp::Top => {
                let it = scene.items.remove(idx);
                scene.items.push(it);
            }
            ItemOp::Bottom => {
                let it = scene.items.remove(idx);
                scene.items.insert(0, it);
            }
            ItemOp::ToggleVisible => scene.items[idx].visible = !scene.items[idx].visible,
            ItemOp::ToggleLock => scene.items[idx].locked = !scene.items[idx].locked,
            ItemOp::Remove => {
                scene.items.remove(idx);
                if self.selected_item == Some(item_id) {
                    self.selected_item = None;
                }
            }
        }
    }

    pub fn remove_selected_item(&mut self) {
        if let Some(id) = self.selected_item {
            self.remove_item_and_orphan(id);
        }
    }

    pub fn copy_transform(&mut self) {
        if let Some(id) = self.selected_item {
            self.transform_clipboard = self
                .current_scene()
                .and_then(|s| s.items.iter().find(|i| i.id == id))
                .map(|i| i.transform);
        }
    }

    pub fn paste_transform(&mut self) {
        let (Some(id), Some(t)) = (self.selected_item, self.transform_clipboard) else {
            return;
        };
        if let Some(item) = self
            .current_scene_mut()
            .and_then(|s| s.items.iter_mut().find(|i| i.id == id))
        {
            item.transform = t;
        }
    }

    pub fn central(&mut self, ui: &mut egui::Ui) {
        if self.settings.studio_mode {
            let total = ui.available_size();
            let mid_w = 150.0;
            let side_w = ((total.x - mid_w) / 2.0 - 8.0).max(100.0);
            ui.horizontal_top(|ui| {
                ui.allocate_ui_with_layout(
                    vec2(side_w, total.y),
                    egui::Layout::top_down(egui::Align::Center),
                    |ui| {
                        let label = format!(
                            "Preview — {}",
                            self.scene_name(self.collection.preview_scene)
                        );
                        ui.label(egui::RichText::new(label).strong());
                        let tex = self.preview_tex.as_ref().map(|t| t.id());
                        self.canvas(ui, tex, true);
                    },
                );
                ui.allocate_ui_with_layout(
                    vec2(mid_w, total.y),
                    egui::Layout::top_down(egui::Align::Center),
                    |ui| {
                        ui.add_space((total.y / 2.0 - 70.0).max(0.0));
                        self.transition_controls(ui, mid_w - 12.0);
                    },
                );
                ui.allocate_ui_with_layout(
                    vec2(side_w, total.y),
                    egui::Layout::top_down(egui::Align::Center),
                    |ui| {
                        let label = format!(
                            "Program — {}",
                            self.scene_name(self.collection.program_scene)
                        );
                        ui.label(egui::RichText::new(label).strong().color(theme::LIVE));
                        let tex = self.program_tex.as_ref().map(|t| t.id());
                        self.canvas(ui, tex, false);
                    },
                );
            });
        } else {
            let tex = self.program_tex.as_ref().map(|t| t.id());
            self.canvas(ui, tex, true);
        }
    }

    fn scene_name(&self, id: Option<SceneId>) -> String {
        id.and_then(|id| self.collection.scene(id))
            .map(|s| s.name.clone())
            .unwrap_or_default()
    }

    /// Transition button + kind/duration for studio mode.
    pub fn transition_controls(&mut self, ui: &mut egui::Ui, width: f32) {
        let btn = egui::Button::new(egui::RichText::new("Transition ➡").strong().size(15.0))
            .min_size(vec2(width, 34.0))
            .fill(theme::ACCENT.linear_multiply(0.7));
        if ui
            .add(btn)
            .on_hover_text("Send preview to program")
            .clicked()
        {
            self.do_transition();
        }
        ui.add_space(6.0);
        self.transition_kind_combo(ui, "studio_transition_kind", width);
        ui.add(
            egui::DragValue::new(&mut self.collection.transition_ms)
                .range(0..=10_000)
                .speed(10)
                .suffix(" ms"),
        );
    }

    pub fn transition_kind_combo(&mut self, ui: &mut egui::Ui, id: &str, width: f32) {
        egui::ComboBox::from_id_salt(id)
            .selected_text(self.collection.transition.label())
            .width(width)
            .show_ui(ui, |ui| {
                for k in TransitionKind::ALL {
                    ui.selectable_value(&mut self.collection.transition, k, k.label());
                }
            });
    }

    pub(super) fn canvas(&mut self, ui: &mut egui::Ui, tex: Option<TextureId>, interactive: bool) {
        let (bw, bh) = self.canvas_size();
        let avail = ui.available_size();
        let sense = if interactive {
            Sense::click_and_drag()
        } else {
            Sense::hover()
        };
        let (resp, painter) = ui.allocate_painter(avail, sense);
        let full = resp.rect;
        let scale = (full.width() / bw).min(full.height() / bh).max(0.0001);
        let rect = Rect::from_center_size(full.center(), vec2(bw * scale, bh * scale));
        painter.rect_filled(rect, 0.0, Color32::BLACK);
        match tex {
            Some(t) => {
                painter.image(
                    t,
                    rect,
                    Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
            None => {
                painter.text(
                    rect.center(),
                    Align2::CENTER_CENTER,
                    "Waiting for video…",
                    FontId::proportional(16.0),
                    Color32::GRAY,
                );
            }
        }
        if interactive {
            self.canvas_interaction(ui, &resp, &painter, rect, scale);
        }
    }

    fn canvas_interaction(
        &mut self,
        ui: &mut egui::Ui,
        resp: &egui::Response,
        painter: &egui::Painter,
        rect: Rect,
        scale: f32,
    ) {
        let Some(scene_id) = self.current_scene_id() else {
            return;
        };
        let (bw, bh) = self.canvas_size();
        let to_screen = |p: [f32; 2]| pos2(rect.min.x + p[0] * scale, rect.min.y + p[1] * scale);
        let to_canvas = |p: Pos2| [(p.x - rect.min.x) / scale, (p.y - rect.min.y) / scale];
        let sizes = self.frames.sizes.clone();
        let mods = ui.input(|i| i.modifiers);
        let painter = painter.with_clip_rect(rect.expand(HANDLE_GRAB));

        // Drop a stale selection.
        if let Some(sel) = self.selected_item {
            if !self
                .current_scene()
                .is_some_and(|s| s.items.iter().any(|i| i.id == sel))
            {
                self.selected_item = None;
            }
        }

        let selected: Option<SceneItem> = self.selected_item.and_then(|id| {
            self.current_scene()
                .and_then(|s| s.items.iter().find(|i| i.id == id).cloned())
        });

        // Handle under the pointer for the selected item.
        let handle_at = |pos: Pos2| -> Option<(Handle, SceneItem, (u32, u32))> {
            let item = selected.as_ref()?;
            if item.locked || item.transform.rotation_deg.rem_euclid(360.0) != 0.0 {
                return None;
            }
            let src = *sizes.get(&item.source)?;
            let r = item_rect(&item.transform, src);
            Handle::ALL.iter().find_map(|h| {
                let hp = to_screen([r.x + h.hx * r.w, r.y + h.hy * r.h]);
                (hp.distance(pos) <= HANDLE_GRAB).then(|| (*h, item.clone(), src))
            })
        };

        // Cursor feedback.
        if let Some(hover) = resp.hover_pos() {
            if let Some(d) = &self.drag {
                match d.kind {
                    DragKind::Move => ui.ctx().set_cursor_icon(CursorIcon::Grabbing),
                    DragKind::Scale(h) | DragKind::Crop(h) => ui.ctx().set_cursor_icon(h.cursor()),
                }
            } else if let Some((h, _, _)) = handle_at(hover) {
                ui.ctx().set_cursor_icon(if mods.alt {
                    CursorIcon::Crosshair
                } else {
                    h.cursor()
                });
            }
        }

        // Start interaction.
        if resp.drag_started_by(egui::PointerButton::Primary) {
            let origin = ui
                .input(|i| i.pointer.press_origin())
                .or(resp.interact_pointer_pos());
            if let Some(pos) = origin {
                if let Some((h, item, src)) = handle_at(pos) {
                    self.drag = Some(DragState {
                        scene: scene_id,
                        item: item.id,
                        kind: if mods.alt {
                            DragKind::Crop(h)
                        } else {
                            DragKind::Scale(h)
                        },
                        start: to_canvas(pos),
                        transform: item.transform,
                        src,
                    });
                } else {
                    let hit = self
                        .current_scene()
                        .and_then(|s| recorder_compositor::hit_test(s, &sizes, to_canvas(pos)));
                    // Keep dragging the selected item if the press is inside it.
                    let target = match (selected.as_ref(), hit) {
                        (Some(sel), _) if point_in_item(sel, &sizes, to_canvas(pos)) => {
                            Some(sel.id)
                        }
                        (_, h) => h,
                    };
                    self.selected_item = target;
                    if let Some(item) = target.and_then(|id| {
                        self.current_scene()
                            .and_then(|s| s.items.iter().find(|i| i.id == id))
                    }) {
                        if !item.locked {
                            let src = sizes
                                .get(&item.source)
                                .copied()
                                .unwrap_or((bw as u32, bh as u32));
                            self.drag = Some(DragState {
                                scene: scene_id,
                                item: item.id,
                                kind: DragKind::Move,
                                start: to_canvas(pos),
                                transform: item.transform,
                                src,
                            });
                        }
                    }
                }
            }
        } else if resp.clicked() || resp.secondary_clicked() {
            if let Some(pos) = resp.interact_pointer_pos() {
                let p = to_canvas(pos);
                let keep = resp.secondary_clicked()
                    && selected
                        .as_ref()
                        .is_some_and(|s| point_in_item(s, &sizes, p));
                if !keep {
                    self.selected_item = self
                        .current_scene()
                        .and_then(|s| recorder_compositor::hit_test(s, &sizes, p));
                }
            }
        }

        // Continue interaction.
        if let (Some(drag), Some(pos)) = (self.drag.clone(), resp.interact_pointer_pos()) {
            if resp.dragged() {
                let p = to_canvas(pos);
                let snap = if mods.ctrl { 0.0 } else { SNAP_PX / scale };
                if let Some(item) = self
                    .collection
                    .scene_mut(drag.scene)
                    .and_then(|s| s.items.iter_mut().find(|i| i.id == drag.item))
                {
                    apply_drag(item, &drag, p, mods.shift, snap, (bw, bh));
                }
            }
        }
        if resp.drag_stopped() || (self.drag.is_some() && !ui.input(|i| i.pointer.primary_down())) {
            self.drag = None;
        }

        // Context menu.
        resp.context_menu(|ui| self.canvas_context_menu(ui));

        // Keyboard: nudge / delete / transform shortcuts.
        let canvas_focus = resp.hovered() || self.drag.is_some() || self.selected_item.is_some();
        if canvas_focus && !ui.ctx().egui_wants_keyboard_input() && self.no_modal_open() {
            self.canvas_keys(ui);
        }

        // Overlay: outlines of all visible items when hovering, selection box with handles.
        let hover_canvas = resp.hover_pos().map(to_canvas);
        if let Some(scene) = self.current_scene() {
            let hovered_id =
                hover_canvas.and_then(|p| recorder_compositor::hit_test(scene, &sizes, p));
            for item in &scene.items {
                let Some(&src) = sizes.get(&item.source) else {
                    continue;
                };
                let selected = Some(item.id) == self.selected_item;
                let hovered = Some(item.id) == hovered_id;
                if !selected && !hovered {
                    continue;
                }
                let corners = recorder_compositor::item_corners(item, src);
                let pts: Vec<Pos2> = corners.iter().map(|c| to_screen(*c)).collect();
                let color = if selected {
                    SELECT_COLOR
                } else {
                    Color32::from_rgba_unmultiplied(255, 255, 255, 110)
                };
                painter.add(egui::Shape::closed_line(
                    pts.clone(),
                    Stroke::new(if selected { 1.5 } else { 1.0 }, color),
                ));
                if selected {
                    if item.locked {
                        painter.text(
                            pts[0] + vec2(4.0, 4.0),
                            Align2::LEFT_TOP,
                            "🔒",
                            FontId::proportional(14.0),
                            SELECT_COLOR,
                        );
                    } else if item.transform.rotation_deg.rem_euclid(360.0) == 0.0 {
                        let r = item_rect(&item.transform, src);
                        for h in Handle::ALL {
                            let hp = to_screen([r.x + h.hx * r.w, r.y + h.hy * r.h]);
                            painter.circle_filled(hp, HANDLE_RADIUS, SELECT_COLOR);
                            painter.circle_stroke(
                                hp,
                                HANDLE_RADIUS,
                                Stroke::new(1.0, Color32::WHITE),
                            );
                        }
                        // Size readout while dragging.
                        if self.drag.is_some() {
                            let t = &item.transform;
                            let txt = format!(
                                "{:.0}×{:.0} @ {:.0},{:.0}  crop L{} R{} T{} B{}",
                                r.w,
                                r.h,
                                r.x,
                                r.y,
                                t.crop.left,
                                t.crop.right,
                                t.crop.top,
                                t.crop.bottom
                            );
                            painter.text(
                                rect.left_bottom() + vec2(6.0, -6.0),
                                Align2::LEFT_BOTTOM,
                                txt,
                                FontId::monospace(12.0),
                                Color32::WHITE,
                            );
                        }
                    }
                }
            }
        }
    }

    pub fn no_modal_open(&self) -> bool {
        self.rename.is_none()
            && !self.confirm_exit
            && self
                .settings_dialog
                .as_ref()
                .is_none_or(|d| d.capture.is_none())
    }

    fn canvas_keys(&mut self, ui: &mut egui::Ui) {
        use egui::{Key, Modifiers};
        let Some(sel) = self.selected_item else {
            return;
        };
        let (dx, dy, del, fit, stretch, center, reset) = ui.input_mut(|i| {
            let step = if i.modifiers.shift { 10.0 } else { 1.0 };
            let mut dx = 0.0;
            let mut dy = 0.0;
            if i.consume_key(Modifiers::NONE, Key::ArrowLeft)
                || i.consume_key(Modifiers::SHIFT, Key::ArrowLeft)
            {
                dx -= step;
            }
            if i.consume_key(Modifiers::NONE, Key::ArrowRight)
                || i.consume_key(Modifiers::SHIFT, Key::ArrowRight)
            {
                dx += step;
            }
            if i.consume_key(Modifiers::NONE, Key::ArrowUp)
                || i.consume_key(Modifiers::SHIFT, Key::ArrowUp)
            {
                dy -= step;
            }
            if i.consume_key(Modifiers::NONE, Key::ArrowDown)
                || i.consume_key(Modifiers::SHIFT, Key::ArrowDown)
            {
                dy += step;
            }
            let del = i.consume_key(Modifiers::NONE, Key::Delete);
            let fit = i.consume_key(Modifiers::COMMAND, Key::F);
            let stretch = i.consume_key(Modifiers::COMMAND, Key::S);
            let center = i.consume_key(Modifiers::COMMAND, Key::D);
            let reset = i.consume_key(Modifiers::COMMAND, Key::R);
            (dx, dy, del, fit, stretch, center, reset)
        });
        if dx != 0.0 || dy != 0.0 {
            if let Some(item) = self
                .current_scene_mut()
                .and_then(|s| s.items.iter_mut().find(|i| i.id == sel))
            {
                if !item.locked {
                    item.transform.position[0] += dx;
                    item.transform.position[1] += dy;
                }
            }
        }
        if del {
            self.remove_item_and_orphan(sel);
        }
        if fit {
            self.item_op(sel, ItemOp::Fit);
        }
        if stretch {
            self.item_op(sel, ItemOp::Stretch);
        }
        if center {
            self.item_op(sel, ItemOp::Center);
        }
        if reset {
            self.item_op(sel, ItemOp::Reset);
        }
    }

    fn canvas_context_menu(&mut self, ui: &mut egui::Ui) {
        let Some(sel) = self.selected_item else {
            ui.label(egui::RichText::new("No source selected").weak());
            ui.separator();
            ui.menu_button("Add Source", |ui| self.add_source_menu(ui));
            return;
        };
        let Some(item) = self
            .current_scene()
            .and_then(|s| s.items.iter().find(|i| i.id == sel))
            .cloned()
        else {
            return;
        };
        let name = self
            .collection
            .source(item.source)
            .map(|s| s.name.clone())
            .unwrap_or_default();
        ui.label(egui::RichText::new(name).strong());
        ui.separator();
        let mut op = None;
        ui.menu_button("Transform", |ui| {
            let entries = [
                ("Fit to Screen", "Ctrl+F", ItemOp::Fit),
                ("Stretch to Screen", "Ctrl+S", ItemOp::Stretch),
                ("Center to Screen", "Ctrl+D", ItemOp::Center),
                ("Reset Transform", "Ctrl+R", ItemOp::Reset),
            ];
            for (label, sc, o) in entries {
                if ui.add(egui::Button::new(label).shortcut_text(sc)).clicked() {
                    op = Some(o);
                    ui.close();
                }
            }
            ui.separator();
            for (label, o) in [
                ("Rotate 90° CW", ItemOp::RotateCw),
                ("Rotate 90° CCW", ItemOp::RotateCcw),
                ("Flip Horizontal", ItemOp::FlipH),
                ("Flip Vertical", ItemOp::FlipV),
            ] {
                if ui.button(label).clicked() {
                    op = Some(o);
                    ui.close();
                }
            }
            ui.separator();
            if ui.button("Copy Transform").clicked() {
                self.copy_transform();
                ui.close();
            }
            if ui
                .add_enabled(
                    self.transform_clipboard.is_some(),
                    egui::Button::new("Paste Transform"),
                )
                .clicked()
            {
                self.paste_transform();
                ui.close();
            }
        });
        ui.menu_button("Order", |ui| {
            for (label, o) in [
                ("Move Up", ItemOp::Up),
                ("Move Down", ItemOp::Down),
                ("Move to Top", ItemOp::Top),
                ("Move to Bottom", ItemOp::Bottom),
            ] {
                if ui.button(label).clicked() {
                    op = Some(o);
                    ui.close();
                }
            }
        });
        ui.separator();
        if ui
            .button(if item.visible { "Hide" } else { "Show" })
            .clicked()
        {
            op = Some(ItemOp::ToggleVisible);
            ui.close();
        }
        if ui
            .button(if item.locked { "Unlock" } else { "Lock" })
            .clicked()
        {
            op = Some(ItemOp::ToggleLock);
            ui.close();
        }
        ui.add_enabled(false, egui::Button::new("Filters (not available)"));
        ui.separator();
        if ui.button("Rename…").clicked() {
            self.begin_rename_source(item.source);
            ui.close();
        }
        if ui.button("Properties…").clicked() {
            self.open_properties(item.source, false);
            ui.close();
        }
        if ui.button("Remove").clicked() {
            op = Some(ItemOp::Remove);
            ui.close();
        }
        match op {
            Some(ItemOp::Remove) => self.remove_item_and_orphan(sel),
            Some(op) => self.item_op(sel, op),
            None => {}
        }
    }
}

fn point_in_item(
    item: &SceneItem,
    sizes: &std::collections::HashMap<recorder_core::SourceId, (u32, u32)>,
    p: [f32; 2],
) -> bool {
    let Some(&src) = sizes.get(&item.source) else {
        return false;
    };
    let c = recorder_compositor::item_corners(item, src);
    // Point-in-convex-quad via cross product signs.
    let mut sign = 0.0f32;
    for i in 0..4 {
        let a = c[i];
        let b = c[(i + 1) % 4];
        let cross = (b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0]);
        if cross != 0.0 {
            if sign == 0.0 {
                sign = cross.signum();
            } else if cross.signum() != sign {
                return false;
            }
        }
    }
    true
}

/// Apply a drag gesture to an item.
fn apply_drag(
    item: &mut SceneItem,
    drag: &DragState,
    p: [f32; 2],
    shift: bool,
    snap: f32,
    canvas: (f32, f32),
) {
    let st = drag.transform;
    let dx = p[0] - drag.start[0];
    let dy = p[1] - drag.start[1];
    match drag.kind {
        DragKind::Move => {
            let r = item_rect(&st, drag.src);
            let mut x = st.position[0] + dx;
            let mut y = st.position[1] + dy;
            if snap > 0.0 && st.rotation_deg.rem_euclid(360.0) == 0.0 {
                x = snap_axis(x, r.w, canvas.0, snap);
                y = snap_axis(y, r.h, canvas.1, snap);
            }
            item.transform.position = [x, y];
        }
        DragKind::Scale(h) => {
            let r = item_rect(&st, drag.src);
            if r.cw <= 0.0 || r.ch <= 0.0 {
                return;
            }
            // Anchor is the opposite handle.
            let ax = r.x + (1.0 - h.hx) * r.w;
            let ay = r.y + (1.0 - h.hy) * r.h;
            let mut w = r.w;
            let mut hgt = r.h;
            if h.hx != 0.5 {
                w = if h.hx == 1.0 { p[0] - ax } else { ax - p[0] }.max(1.0);
            }
            if h.hy != 0.5 {
                hgt = if h.hy == 1.0 { p[1] - ay } else { ay - p[1] }.max(1.0);
            }
            if h.is_corner() && !shift && r.w > 0.0 && r.h > 0.0 {
                let fx = w / r.w;
                let fy = hgt / r.h;
                let f = if (fx - 1.0).abs() > (fy - 1.0).abs() {
                    fx
                } else {
                    fy
                };
                w = r.w * f;
                hgt = r.h * f;
            }
            let t = &mut item.transform;
            t.scale = [
                w / r.cw * st.scale[0].signum(),
                hgt / r.ch * st.scale[1].signum(),
            ];
            t.position[0] = match h.hx {
                1.0 => ax,
                0.0 => ax - w,
                _ => r.x + (r.w - w) / 2.0,
            };
            t.position[1] = match h.hy {
                1.0 => ay,
                0.0 => ay - hgt,
                _ => r.y + (r.h - hgt) / 2.0,
            };
        }
        DragKind::Crop(h) => {
            let sx = st.scale[0].abs().max(1e-4);
            let sy = st.scale[1].abs().max(1e-4);
            let (sw, sh) = (drag.src.0 as i64, drag.src.1 as i64);
            let c0 = st.crop;
            let t = &mut item.transform;
            if h.hx == 0.0 {
                let max = (sw - c0.right as i64 - 1).max(0);
                let l = (c0.left as i64 + (dx / sx).round() as i64).clamp(0, max);
                t.crop.left = l as u32;
                t.position[0] = st.position[0] + (l - c0.left as i64) as f32 * sx;
            } else if h.hx == 1.0 {
                let max = (sw - c0.left as i64 - 1).max(0);
                let r = (c0.right as i64 - (dx / sx).round() as i64).clamp(0, max);
                t.crop.right = r as u32;
            }
            if h.hy == 0.0 {
                let max = (sh - c0.bottom as i64 - 1).max(0);
                let tp = (c0.top as i64 + (dy / sy).round() as i64).clamp(0, max);
                t.crop.top = tp as u32;
                t.position[1] = st.position[1] + (tp - c0.top as i64) as f32 * sy;
            } else if h.hy == 1.0 {
                let max = (sh - c0.top as i64 - 1).max(0);
                let b = (c0.bottom as i64 - (dy / sy).round() as i64).clamp(0, max);
                t.crop.bottom = b as u32;
            }
        }
    }
}

/// Snap an item's start coordinate so its edges/centre stick to the canvas edges/centre.
fn snap_axis(pos: f32, size: f32, canvas: f32, snap: f32) -> f32 {
    let candidates = [
        (pos, 0.0),                       // left edge → 0
        (pos + size, canvas),             // right edge → canvas
        (pos + size / 2.0, canvas / 2.0), // centre → centre
    ];
    let mut best = pos;
    let mut best_d = snap;
    for (edge, target) in candidates {
        let d = (edge - target).abs();
        if d < best_d {
            best_d = d;
            best = pos + (target - edge);
        }
    }
    best
}
