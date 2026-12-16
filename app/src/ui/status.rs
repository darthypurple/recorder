//! Bottom status bar: REC / LIVE timers, bitrate, dropped frames, render time, fps.

use std::time::Duration;

use egui::RichText;

use super::{theme, RecorderApp};
use crate::engine::BACKGROUND_PREVIEW_FPS;

pub fn fmt_duration(d: Duration) -> String {
    let s = d.as_secs();
    format!("{:02}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
}

impl RecorderApp {
    pub fn status_bar(&mut self, ui: &mut egui::Ui) {
        let st = self.status.clone();
        let blink = (ui.input(|i| i.time) * 2.0) as i64 % 2 == 0;
        ui.horizontal_centered(|ui| {
            // Left: transient hint about the current source issues.
            let errors = st.source_errors.len();
            if errors > 0 {
                ui.label(RichText::new(format!("⛔ {errors} source error(s)")).color(theme::DANGER))
                    .on_hover_text(st.source_errors.values().cloned().collect::<Vec<_>>().join("\n"));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 14.0;
                let target = self.settings.video.fps;
                // Measured against what is being drawn on purpose: a preview in
                // the background is drawn slowly, and nothing while hidden.
                let aim = st.fps_target;
                let fps_color = if st.fps + 1.0 < aim as f32 && st.total_frames > 30 {
                    theme::WARN
                } else {
                    ui.visuals().text_color()
                };
                let recording = st.recording.is_some() && !st.recording_paused;
                if recording {
                    // What the recording gets: the preview may be drawn slower.
                    match self.rec_rate.rate {
                        Some(rate) => {
                            let color = if rate + 2.0 < target as f32 { theme::WARN } else { ui.visuals().text_color() };
                            ui.label(RichText::new(format!("{rate:.0} / {target} fps")).monospace().color(color))
                        }
                        None => ui.label(RichText::new(format!("… / {target} fps")).monospace().weak()),
                    }
                    .on_hover_text(format!(
                        "Frames a second going into the recording. While you play, Hug UI's own preview is drawn \
                         only {} times a second to leave the computer to your game; that doesn't affect the recording.",
                        BACKGROUND_PREVIEW_FPS
                    ));
                } else if aim > 0 && aim < target {
                    ui.label(RichText::new(format!("{:.2} / {aim} fps · background", st.fps)).monospace().color(fps_color))
                        .on_hover_text(format!(
                            "Hug UI isn't the active window, so its preview is drawn {aim} times a second to leave \
                             the computer to your game. Recordings still get all {target} frames a second."
                        ));
                } else {
                    ui.label(RichText::new(format!("{:.2} / {} fps", st.fps, target)).monospace().color(fps_color));
                }
                let budget_ms = 1000.0 / target.max(1) as f32;
                let rcolor = if st.render_ms > budget_ms { theme::DANGER } else { ui.visuals().text_color() };
                ui.label(RichText::new(format!("Render {:.1} ms", st.render_ms)).monospace().color(rcolor))
                    .on_hover_text("Average time to compose and scale a frame");
                let dropped: u64 = st.recording.as_ref().map(|o| o.dropped).unwrap_or(0)
                    + st.streaming.as_ref().map(|o| o.dropped).unwrap_or(0);
                let lagged = st.skipped_frames;
                ui.label(RichText::new(format!("Dropped {dropped} · Lagged {lagged}")).monospace())
                    .on_hover_text("Dropped: frames the encoder could not keep up with.\nLagged: frames duplicated because rendering fell behind.");
                ui.separator();
                match st.streaming.as_ref().filter(|_| super::STREAMING_ENABLED) {
                    Some(o) => {
                        let dot = if blink { "●" } else { "○" };
                        ui.label(RichText::new(format!("{:.0} kb/s", o.bitrate_kbps)).monospace());
                        ui.label(
                            RichText::new(format!("{dot} LIVE {}", fmt_duration(o.duration)))
                                .monospace()
                                .strong()
                                .color(theme::LIVE),
                        );
                    }
                    None if super::STREAMING_ENABLED => {
                        ui.label(RichText::new("LIVE 00:00:00").monospace().weak());
                    }
                    None => {}
                }
                match &st.recording {
                    Some(o) => {
                        let (text, color) = if st.recording_paused {
                            (format!("⏸ PAUSED {}", fmt_duration(o.duration)), theme::WARN)
                        } else {
                            (format!("● REC {}", fmt_duration(o.duration)), theme::DANGER)
                        };
                        let resp = ui.label(RichText::new(text).monospace().strong().color(color));
                        if let Some(p) = &o.path {
                            resp.on_hover_text(format!(
                                "{}\n{:.1} MB, {:.0} kb/s",
                                p.display(),
                                o.bytes as f64 / 1e6,
                                o.bitrate_kbps
                            ));
                        }
                    }
                    None => {
                        ui.label(RichText::new("REC 00:00:00").monospace().weak());
                    }
                }
                if st.replay_active {
                    ui.label(RichText::new("⟲ Replay").color(theme::ACCENT));
                }
            });
        });
    }
}
