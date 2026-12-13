//! Scenes dock and scene transitions dock.

use egui::{RichText, Sense};
use recorder_core::{ItemId, Scene, SceneId};

use super::{theme, RecorderApp, RenameDialog, RenameTarget};

impl RecorderApp {
    pub fn scenes_dock(&mut self, ui: &mut egui::Ui) {
        let current = self.current_scene_id();
        let program = self.collection.program_scene;
        let studio = self.settings.studio_mode;
        let mut switch_to: Option<SceneId> = None;
        let mut action: Option<(SceneAction, SceneId)> = None;

        let list_h = (ui.available_height() - 30.0).max(40.0);
        egui::ScrollArea::vertical()
            .id_salt("scenes_scroll")
            .max_height(list_h)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.with_layout(egui::Layout::top_down_justified(egui::Align::Min), |ui| {
                    for scene in &self.collection.scenes {
                        let selected = Some(scene.id) == current;
                        let mut text = RichText::new(&scene.name);
                        if studio && Some(scene.id) == program {
                            text = text.color(theme::LIVE);
                        }
                        let resp = ui.selectable_label(selected, text).interact(Sense::click());
                        if resp.clicked() {
                            switch_to = Some(scene.id);
                        }
                        if resp.double_clicked() {
                            action = Some((SceneAction::Rename, scene.id));
                        }
                        resp.context_menu(|ui| {
                            for (label, a) in [
                                ("Rename", SceneAction::Rename),
                                ("Duplicate", SceneAction::Duplicate),
                                ("Move Up", SceneAction::Up),
                                ("Move Down", SceneAction::Down),
                                ("Remove", SceneAction::Remove),
                            ] {
                                if ui.button(label).clicked() {
                                    action = Some((a, scene.id));
                                    ui.close();
                                }
                            }
                        });
                    }
                });
            });

        ui.separator();
        ui.horizontal(|ui| {
            if ui.button("➕").on_hover_text("Add scene").clicked() {
                self.rename = Some(RenameDialog {
                    target: RenameTarget::NewScene,
                    text: self.unique_scene_name("Scene"),
                    focus: true,
                });
            }
            let enabled = current.is_some();
            if let Some(id) = current {
                if ui
                    .add_enabled(
                        enabled && self.collection.scenes.len() > 1,
                        egui::Button::new("➖"),
                    )
                    .on_hover_text("Remove scene")
                    .clicked()
                {
                    action = Some((SceneAction::Remove, id));
                }
                if ui.button("⏶").on_hover_text("Move up").clicked() {
                    action = Some((SceneAction::Up, id));
                }
                if ui.button("⏷").on_hover_text("Move down").clicked() {
                    action = Some((SceneAction::Down, id));
                }
                if ui.button("📋").on_hover_text("Duplicate").clicked() {
                    action = Some((SceneAction::Duplicate, id));
                }
            }
        });

        if let Some(id) = switch_to {
            if Some(id) != current {
                self.set_current_scene(id);
            }
        }
        if let Some((a, id)) = action {
            self.scene_action(a, id);
        }
    }

    fn scene_action(&mut self, a: SceneAction, id: SceneId) {
        let Some(idx) = self.collection.scenes.iter().position(|s| s.id == id) else {
            return;
        };
        match a {
            SceneAction::Rename => {
                self.rename = Some(RenameDialog {
                    target: RenameTarget::Scene(id),
                    text: self.collection.scenes[idx].name.clone(),
                    focus: true,
                });
            }
            SceneAction::Duplicate => {
                let src = &self.collection.scenes[idx];
                let mut copy = Scene::new(self.unique_scene_name(&src.name));
                copy.items = src.items.clone();
                for it in &mut copy.items {
                    it.id = ItemId::new();
                }
                let new_id = copy.id;
                self.collection.scenes.insert(idx + 1, copy);
                self.set_current_scene(new_id);
            }
            SceneAction::Up => {
                if idx > 0 {
                    self.collection.scenes.swap(idx, idx - 1);
                }
            }
            SceneAction::Down => {
                if idx + 1 < self.collection.scenes.len() {
                    self.collection.scenes.swap(idx, idx + 1);
                }
            }
            SceneAction::Remove => {
                if self.collection.scenes.len() <= 1 {
                    return;
                }
                self.collection.scenes.remove(idx);
                let fallback = self.collection.scenes[idx.min(self.collection.scenes.len() - 1)].id;
                if self.collection.program_scene == Some(id) {
                    self.collection.program_scene = Some(fallback);
                }
                if self.collection.preview_scene == Some(id) {
                    self.collection.preview_scene = Some(fallback);
                }
                self.selected_item = None;
            }
        }
    }

    pub fn transitions_dock(&mut self, ui: &mut egui::Ui) {
        let w = ui.available_width();
        ui.label("Transition");
        self.transition_kind_combo(ui, "dock_transition_kind", w);
        ui.add_space(4.0);
        ui.label("Duration");
        ui.add(
            egui::DragValue::new(&mut self.collection.transition_ms)
                .range(0..=10_000)
                .speed(10)
                .suffix(" ms"),
        );
        if self.settings.studio_mode {
            ui.add_space(6.0);
            if ui
                .add(egui::Button::new("Transition").min_size(egui::vec2(w, 26.0)))
                .clicked()
            {
                self.do_transition();
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum SceneAction {
    Rename,
    Duplicate,
    Up,
    Down,
    Remove,
}
