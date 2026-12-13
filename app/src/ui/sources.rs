//! Sources dock: the items of the current scene.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use egui::{RichText, Sense};
use recorder_core::{ItemId, MusicProvider, SceneItem, SourceConfig, SourceId, SourceKind};

use super::preview::ItemOp;
use super::{theme, RecorderApp, RenameDialog, RenameTarget};
use crate::persistence;

/// Grace period before a video source without frames is flagged "no signal".
const NO_SIGNAL_AFTER: Duration = Duration::from_secs(4);

/// Default configuration for each addable source type.
pub fn default_kinds(base: (u32, u32)) -> Vec<SourceKind> {
    vec![
        SourceKind::Display {
            monitor: None,
            show_cursor: true,
        },
        SourceKind::Window {
            window: None,
            show_cursor: true,
        },
        SourceKind::Webcam {
            device: None,
            width: 1280,
            height: 720,
            fps: 30,
        },
        SourceKind::Image {
            path: PathBuf::new(),
        },
        SourceKind::MediaFile {
            path: PathBuf::new(),
            looping: true,
        },
        SourceKind::Color {
            rgba: [88, 64, 170, 255],
            width: base.0,
            height: base.1,
        },
        SourceKind::Text {
            text: "Text".into(),
            font_size: 64.0,
            color: [255, 255, 255, 255],
            background: [0, 0, 0, 0],
        },
        SourceKind::TestPattern {
            width: base.0,
            height: base.1,
        },
        SourceKind::NowPlaying {
            provider: MusicProvider::Mpris,
            template: "♪ {title} — {artist}".into(),
            show_album_art: true,
            font_size: 32.0,
            color: [255, 255, 255, 255],
            background: [0, 0, 0, 160],
            width: 640,
        },
        SourceKind::AudioInput { device: None },
        SourceKind::AudioOutput { device: None },
    ]
}

/// Source health shown next to its name.
pub enum SourceHealth {
    Ok,
    Pending,
    NoSignal,
    Error(String),
}

impl RecorderApp {
    pub fn source_health(&mut self, id: SourceId) -> SourceHealth {
        if let Some(e) = self.status.source_errors.get(&id) {
            return SourceHealth::Error(e.clone());
        }
        if self.status.source_pending.contains(&id) {
            self.no_frame_since.insert(id, Instant::now());
            return SourceHealth::Pending;
        }
        let has_video = self
            .collection
            .source(id)
            .is_some_and(|s| s.kind.has_video());
        if !has_video || self.frames.sizes.contains_key(&id) {
            self.no_frame_since.remove(&id);
            return SourceHealth::Ok;
        }
        let since = *self.no_frame_since.entry(id).or_insert_with(Instant::now);
        if since.elapsed() > NO_SIGNAL_AFTER {
            SourceHealth::NoSignal
        } else {
            SourceHealth::Pending
        }
    }

    /// Menu listing every source type, plus existing sources.
    pub fn add_source_menu(&mut self, ui: &mut egui::Ui) {
        let base = (
            self.settings.video.base_width,
            self.settings.video.base_height,
        );
        for kind in default_kinds(base) {
            let audio_only = !kind.has_video();
            if audio_only && matches!(kind, SourceKind::AudioInput { .. }) {
                ui.separator();
            }
            if ui.button(kind.type_name()).clicked() {
                self.add_new_source(kind);
                ui.close();
            }
        }
        ui.separator();
        let in_scene: Vec<SourceId> = self
            .current_scene()
            .map(|s| s.items.iter().map(|i| i.source).collect())
            .unwrap_or_default();
        let existing: Vec<(SourceId, String)> = self
            .collection
            .sources
            .iter()
            .filter(|s| !in_scene.contains(&s.id))
            .map(|s| (s.id, format!("{}  ({})", s.name, s.kind.type_name())))
            .collect();
        ui.add_enabled_ui(!existing.is_empty(), |ui| {
            ui.menu_button("Add Existing", |ui| {
                for (id, label) in existing {
                    if ui.button(label).clicked() {
                        self.add_item_for_source(id);
                        ui.close();
                    }
                }
            });
        });
    }

    pub fn add_new_source(&mut self, kind: SourceKind) {
        let name = self.unique_source_name(kind.type_name());
        let cfg = SourceConfig {
            id: SourceId::new(),
            name,
            kind,
        };
        let id = cfg.id;
        self.collection.sources.push(cfg);
        persistence::ensure_mixer_channels(&mut self.collection);
        self.add_item_for_source(id);
        self.open_properties(id, true);
    }

    pub fn add_item_for_source(&mut self, id: SourceId) {
        let item = SceneItem::new(id);
        let item_id = item.id;
        if let Some(scene) = self.current_scene_mut() {
            scene.items.push(item);
            self.selected_item = Some(item_id);
            self.pending_fit.insert(item_id);
        }
    }

    pub fn begin_rename_source(&mut self, id: SourceId) {
        if let Some(s) = self.collection.source(id) {
            self.rename = Some(RenameDialog {
                target: RenameTarget::Source(id),
                text: s.name.clone(),
                focus: true,
            });
        }
    }

    /// Remove a scene item; delete its source when no scene uses it anymore.
    pub fn remove_item_and_orphan(&mut self, item_id: ItemId) {
        let source = self
            .current_scene()
            .and_then(|s| s.items.iter().find(|i| i.id == item_id))
            .map(|i| i.source);
        self.item_op(item_id, ItemOp::Remove);
        if let Some(src) = source {
            let used = self
                .collection
                .scenes
                .iter()
                .any(|s| s.items.iter().any(|i| i.source == src));
            if !used {
                self.delete_source(src);
            }
        }
    }

    pub fn delete_source(&mut self, id: SourceId) {
        self.collection.sources.retain(|s| s.id != id);
        for scene in &mut self.collection.scenes {
            scene.items.retain(|i| i.source != id);
        }
        persistence::ensure_mixer_channels(&mut self.collection);
        if self.properties.as_ref().is_some_and(|p| p.source == id) {
            self.properties = None;
        }
    }

    pub fn sources_dock(&mut self, ui: &mut egui::Ui) {
        let Some(scene) = self.current_scene().cloned() else {
            ui.label("No scene");
            return;
        };
        let mut op: Option<(ItemId, ItemOp)> = None;
        let mut remove: Option<ItemId> = None;
        let mut props: Option<SourceId> = None;
        let mut rename: Option<SourceId> = None;
        let mut retry: Option<SourceId> = None;

        let list_h = (ui.available_height() - 30.0).max(40.0);
        egui::ScrollArea::vertical()
            .id_salt("sources_scroll")
            .max_height(list_h)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if scene.items.is_empty() {
                    ui.add_space(8.0);
                    ui.label(RichText::new("No sources. Click ➕ to add one.").weak());
                }
                // Top-most item first, like OBS.
                for item in scene.items.iter().rev() {
                    let Some(src) = self.collection.source(item.source).cloned() else { continue };
                    let health = self.source_health(src.id);
                    ui.horizontal(|ui| {
                        let eye = if item.visible { "👁" } else { "–" };
                        if ui.small_button(eye).on_hover_text("Show/hide").clicked() {
                            op = Some((item.id, ItemOp::ToggleVisible));
                        }
                        let lock = if item.locked { "🔒" } else { "🔓" };
                        if ui.small_button(lock).on_hover_text("Lock/unlock").clicked() {
                            op = Some((item.id, ItemOp::ToggleLock));
                        }
                        let selected = self.selected_item == Some(item.id);
                        let mut text = RichText::new(&src.name);
                        if !item.visible {
                            text = text.weak();
                        }
                        let w = (ui.available_width() - 22.0).max(40.0);
                        let resp = ui
                            .add_sized([w, 20.0], egui::Button::selectable(selected, text))
                            .interact(Sense::click())
                            .on_hover_text(src.kind.type_name());
                        if resp.clicked() {
                            self.selected_item = Some(item.id);
                        }
                        if resp.double_clicked() {
                            props = Some(src.id);
                        }
                        resp.context_menu(|ui| {
                            if ui.button("Properties…").clicked() {
                                props = Some(src.id);
                                ui.close();
                            }
                            if ui.button("Rename…").clicked() {
                                rename = Some(src.id);
                                ui.close();
                            }
                            ui.separator();
                            for (label, o) in [
                                ("Move Up", ItemOp::Up),
                                ("Move Down", ItemOp::Down),
                                ("Move to Top", ItemOp::Top),
                                ("Move to Bottom", ItemOp::Bottom),
                                ("Fit to Screen", ItemOp::Fit),
                                ("Center", ItemOp::Center),
                                ("Reset Transform", ItemOp::Reset),
                            ] {
                                if ui.button(label).clicked() {
                                    op = Some((item.id, o));
                                    ui.close();
                                }
                            }
                            ui.separator();
                            if ui.button("Recreate Source").clicked() {
                                retry = Some(src.id);
                                ui.close();
                            }
                            if ui.button("Remove").clicked() {
                                remove = Some(item.id);
                                ui.close();
                            }
                        });
                        match health {
                            SourceHealth::Ok => {}
                            SourceHealth::Pending => {
                                ui.add(egui::Spinner::new().size(12.0));
                            }
                            SourceHealth::NoSignal => {
                                ui.label(RichText::new("⚠").color(theme::WARN))
                                    .on_hover_text("No signal: the source has not produced any frames. Open properties to pick a device, or the capture was cancelled.");
                            }
                            SourceHealth::Error(e) => {
                                ui.label(RichText::new("⛔").color(theme::DANGER)).on_hover_text(e);
                            }
                        }
                    });
                }
            });

        ui.separator();
        ui.horizontal(|ui| {
            ui.menu_button("➕", |ui| self.add_source_menu(ui))
                .response
                .on_hover_text("Add source");
            let sel = self
                .selected_item
                .filter(|id| scene.items.iter().any(|i| i.id == *id));
            ui.add_enabled_ui(sel.is_some(), |ui| {
                if ui.button("➖").on_hover_text("Remove source").clicked() {
                    remove = sel;
                }
                if ui.button("⚙").on_hover_text("Properties").clicked() {
                    props = sel
                        .and_then(|id| scene.items.iter().find(|i| i.id == id))
                        .map(|i| i.source);
                }
                if ui.button("⏶").on_hover_text("Move up").clicked() {
                    op = sel.map(|id| (id, ItemOp::Up));
                }
                if ui.button("⏷").on_hover_text("Move down").clicked() {
                    op = sel.map(|id| (id, ItemOp::Down));
                }
            });
        });

        if let Some((id, o)) = op {
            self.item_op(id, o);
        }
        if let Some(id) = remove {
            self.remove_item_and_orphan(id);
        }
        if let Some(id) = props {
            self.open_properties(id, false);
        }
        if let Some(id) = rename {
            self.begin_rename_source(id);
        }
        if let Some(id) = retry {
            self.engine.send(crate::engine::Command::RecreateSource(id));
        }
    }
}
