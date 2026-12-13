//! Audio mixer dock: meters with peak hold, volume, mute, monitoring, balance.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use egui::{vec2, Color32, Rect, RichText, Sense, Stroke};
use recorder_core::{AudioLevels, SourceId};

use super::{theme, RecorderApp};

const MIN_DB: f32 = -60.0;
const MAX_DB: f32 = 26.0;
const PEAK_HOLD: Duration = Duration::from_millis(1500);

pub(super) fn lin_to_db(v: f32) -> f32 {
    if v <= 1e-6 {
        f32::NEG_INFINITY
    } else {
        20.0 * v.log10()
    }
}

/// Meter position 0..1 for a dB value (linear in dB over -60..0).
fn meter_frac(db: f32) -> f32 {
    ((db - MIN_DB) / -MIN_DB).clamp(0.0, 1.0)
}

impl RecorderApp {
    pub(super) fn update_peak_hold(&mut self, key: Option<SourceId>, levels: &AudioLevels) -> [f32; 2] {
        let now = Instant::now();
        let entry = self
            .peak_hold
            .entry(key)
            .or_insert([(f32::NEG_INFINITY, now); 2]);
        let mut out = [f32::NEG_INFINITY; 2];
        for ch in 0..2 {
            let db = lin_to_db(levels.peak[ch]);
            let (held, at) = entry[ch];
            if db >= held || now.duration_since(at) > PEAK_HOLD {
                entry[ch] = (db, now);
            }
            out[ch] = entry[ch].0;
        }
        out
    }

    /// Which recording track (1-based; track 1 is the full mix) each audio
    /// source goes to: the running recording's layout, otherwise the layout
    /// the next recording will use. `None` when separate tracks are off.
    pub fn audio_track_numbers(&self) -> Option<HashMap<SourceId, usize>> {
        let layout: Vec<SourceId> = if self.status.recording.is_some() {
            if self.status.recording_tracks.is_empty() {
                return None;
            }
            self.status.recording_tracks.clone()
        } else {
            let layout = crate::engine::audio_track_layout(&self.settings, &self.collection, |id| {
                self.status.levels.contains_key(&id) || self.status.source_pending.contains(&id)
            });
            if layout.is_empty() {
                return None;
            }
            layout.into_iter().map(|(id, _)| id).collect()
        };
        Some(layout.into_iter().enumerate().map(|(i, id)| (id, i + 2)).collect())
    }

    pub fn mixer_dock(&mut self, ui: &mut egui::Ui) {
        let channels = self.collection.mixer.clone();
        let tracks = self.audio_track_numbers();
        let recording = self.status.recording.is_some();
        let mut remove_global: Option<SourceId> = None;
        let mut props: Option<SourceId> = None;
        egui::ScrollArea::vertical()
            .id_salt("mixer_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let master = self.status.master;
                let hold = self.update_peak_hold(None, &master);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Master").strong());
                    if tracks.is_some() {
                        track_label(ui, "Track 1", "The full mix is recorded to track 1");
                    }
                    let db = lin_to_db(master.peak[0].max(master.peak[1]));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new(fmt_db(db)).monospace().weak());
                    });
                });
                meter(ui, &master, hold);
                ui.separator();

                if channels.is_empty() {
                    ui.label(
                        RichText::new(
                            "No audio sources. Add an Audio Input/Output, Application Audio or Media Source.",
                        )
                        .weak(),
                    );
                }
                for ch in channels {
                    let Some(src) = self.collection.source(ch.source).cloned() else {
                        continue;
                    };
                    let levels = self
                        .status
                        .levels
                        .get(&ch.source)
                        .copied()
                        .unwrap_or_default();
                    let hold = self.update_peak_hold(Some(ch.source), &levels);
                    let global = !self
                        .collection
                        .scenes
                        .iter()
                        .any(|s| s.items.iter().any(|i| i.source == ch.source));
                    let health = self.source_health(ch.source);
                    let Some(chan) = self
                        .collection
                        .mixer
                        .iter_mut()
                        .find(|m| m.source == ch.source)
                    else {
                        continue;
                    };
                    let header = ui.horizontal(|ui| {
                        let mut name = RichText::new(&src.name).strong();
                        if chan.muted {
                            name = name.weak();
                        }
                        ui.label(name);
                        if let Some(tracks) = &tracks {
                            match tracks.get(&src.id) {
                                Some(n) => track_label(
                                    ui,
                                    &format!("Track {n}"),
                                    &format!(
                                        "Recorded to its own audio track {n} (track 1 is the full mix)"
                                    ),
                                ),
                                None if recording => track_label(
                                    ui,
                                    "Mix only",
                                    "Added after the recording started: it is in the mix (track 1) \
                                     and gets its own track from the next recording",
                                ),
                                None => {}
                            }
                        }
                        if chan.noise_suppression_for(&src.kind) {
                            track_label(
                                ui,
                                "Noise suppression",
                                "Background noise is removed (RNNoise). Toggle in Options.",
                            );
                        }
                        if let super::sources::SourceHealth::Error(e) = health {
                            ui.label(RichText::new("⛔").color(theme::DANGER))
                                .on_hover_text(e);
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.menu_button("Options", |ui| {
                                ui.label(RichText::new("Advanced audio").strong());
                                ui.horizontal(|ui| {
                                    ui.label("Balance");
                                    ui.add(
                                        egui::Slider::new(&mut chan.balance, -1.0..=1.0)
                                            .fixed_decimals(2),
                                    );
                                    if ui.small_button("Center").clicked() {
                                        chan.balance = 0.0;
                                    }
                                });
                                ui.checkbox(&mut chan.monitor, "Monitor (hear locally)");
                                let mut denoise = chan.noise_suppression_for(&src.kind);
                                if ui
                                    .checkbox(&mut denoise, "Noise suppression")
                                    .on_hover_text(
                                        "RNNoise: removes background noise such as fans, \
                                         keyboard and room noise. On by default for microphones.",
                                    )
                                    .changed()
                                {
                                    chan.noise_suppression = Some(denoise);
                                }
                                ui.separator();
                                if ui.button("Properties…").clicked() {
                                    props = Some(src.id);
                                    ui.close();
                                }
                                if global && ui.button("Remove source").clicked() {
                                    remove_global = Some(src.id);
                                    ui.close();
                                }
                            });
                            let mon = ui.selectable_label(chan.monitor, "Monitor").on_hover_text(
                                "Monitor: play this source on the monitoring device",
                            );
                            if mon.clicked() {
                                chan.monitor = !chan.monitor;
                            }
                            let mute_icon = if chan.muted { "Muted" } else { "Mute" };
                            let mute = ui.add(
                                egui::Button::new(RichText::new(mute_icon).color(if chan.muted {
                                    theme::DANGER
                                } else {
                                    ui.visuals().text_color()
                                }))
                                .selected(chan.muted),
                            );
                            if mute.on_hover_text("Mute").clicked() {
                                chan.muted = !chan.muted;
                            }
                        });
                    });
                    header.response.context_menu(|ui| {
                        if ui.button("Properties…").clicked() {
                            props = Some(src.id);
                            ui.close();
                        }
                    });
                    meter(ui, &levels, hold);
                    ui.horizontal(|ui| {
                        let mut vol = if chan.volume_db.is_finite() {
                            chan.volume_db
                        } else {
                            MIN_DB
                        };
                        vol = vol.clamp(MIN_DB, MAX_DB);
                        let slider_w = (ui.available_width() - 90.0).max(60.0);
                        ui.spacing_mut().slider_width = slider_w;
                        let s =
                            ui.add(egui::Slider::new(&mut vol, MIN_DB..=MAX_DB).show_value(false));
                        let d = ui.add(
                            egui::DragValue::new(&mut vol)
                                .range(MIN_DB..=MAX_DB)
                                .speed(0.1)
                                .fixed_decimals(1)
                                .suffix(" dB"),
                        );
                        if s.double_clicked() {
                            vol = 0.0;
                        }
                        if s.changed() || d.changed() || s.double_clicked() {
                            chan.volume_db = if vol <= MIN_DB {
                                f32::NEG_INFINITY
                            } else {
                                vol
                            };
                        }
                    });
                    ui.add_space(4.0);
                }
            });
        if let Some(id) = remove_global {
            self.delete_source(id);
        }
        if let Some(id) = props {
            self.open_properties(id, false);
        }
    }
}

/// Small weak "Track N" tag next to a strip name.
fn track_label(ui: &mut egui::Ui, text: &str, hover: &str) {
    ui.label(RichText::new(text).small().weak())
        .on_hover_text(hover);
}

pub fn fmt_db(db: f32) -> String {
    if db.is_finite() {
        format!("{db:>6.1} dB")
    } else {
        "  -inf dB".into()
    }
}

/// Two stacked horizontal bars (L/R) with green/yellow/red zones and peak hold.
pub(super) fn meter(ui: &mut egui::Ui, levels: &AudioLevels, hold_db: [f32; 2]) {
    let width = ui.available_width();
    let bar_h = 5.0;
    let (rect, _) = ui.allocate_exact_size(vec2(width, bar_h * 2.0 + 2.0), Sense::hover());
    let painter = ui.painter_at(rect);
    let zones = [
        (MIN_DB, -20.0, Color32::from_rgb(0x2f, 0xb3, 0x4f)),
        (-20.0, -9.0, Color32::from_rgb(0xe0, 0xc0, 0x2a)),
        (-9.0, 0.0, Color32::from_rgb(0xe0, 0x3a, 0x3a)),
    ];
    for ch in 0..2 {
        let y0 = rect.top() + ch as f32 * (bar_h + 2.0);
        let bar = Rect::from_min_size(egui::pos2(rect.left(), y0), vec2(width, bar_h));
        let peak_db = lin_to_db(levels.peak[ch]);
        let rms_db = lin_to_db(levels.rms[ch]);
        let peak_x = bar.left() + meter_frac(peak_db) * width;
        let rms_x = bar.left() + meter_frac(rms_db) * width;
        for (a, b, color) in zones {
            let xa = bar.left() + meter_frac(a) * width;
            let xb = bar.left() + meter_frac(b) * width;
            // Dim background zone.
            painter.rect_filled(
                Rect::from_x_y_ranges(xa..=xb, bar.y_range()),
                0.0,
                color.linear_multiply(0.18),
            );
            // Peak (medium) and RMS (bright).
            let pe = peak_x.min(xb);
            if pe > xa {
                painter.rect_filled(
                    Rect::from_x_y_ranges(xa..=pe, bar.y_range()),
                    0.0,
                    color.linear_multiply(0.6),
                );
            }
            let re = rms_x.min(xb);
            if re > xa {
                painter.rect_filled(Rect::from_x_y_ranges(xa..=re, bar.y_range()), 0.0, color);
            }
        }
        if hold_db[ch].is_finite() && hold_db[ch] > MIN_DB {
            let hx = bar.left() + meter_frac(hold_db[ch]) * width;
            let c = if hold_db[ch] > -9.0 {
                zones[2].2
            } else if hold_db[ch] > -20.0 {
                zones[1].2
            } else {
                zones[0].2
            };
            painter.line_segment(
                [egui::pos2(hx, bar.top()), egui::pos2(hx, bar.bottom())],
                Stroke::new(2.0, c),
            );
        }
    }
}
