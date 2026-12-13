//! Controls dock: start/stop outputs, studio mode, settings, exit.

use egui::{vec2, Color32, RichText};

use super::{theme, RecorderApp};
use crate::engine::{Command, EventLevel};

impl RecorderApp {
    pub fn toggle_streaming(&mut self) {
        if self.status.streaming.is_some() {
            self.engine.send(Command::StopStreaming);
        } else if self.settings.streaming.server.trim().is_empty() {
            self.toast(
                EventLevel::Warning,
                "Set a stream server and key in Settings → Stream first.",
            );
            self.open_settings();
            if let Some(d) = &mut self.settings_dialog {
                d.tab = super::settings::SettingsTab::Stream;
            }
        } else {
            self.engine.send(Command::StartStreaming);
        }
    }

    pub fn toggle_recording(&mut self) {
        if self.status.recording.is_some() {
            self.engine.send(Command::StopRecording);
        } else {
            self.engine.send(Command::StartRecording);
        }
    }

    pub fn toggle_pause(&mut self) {
        if self.status.recording.is_some() {
            self.engine
                .send(Command::SetRecordingPaused(!self.status.recording_paused));
        }
    }

    pub fn toggle_replay(&mut self) {
        if self.status.replay_active {
            self.engine.send(Command::StopReplayBuffer);
        } else {
            self.engine.send(Command::StartReplayBuffer);
        }
    }

    pub fn save_replay(&mut self) {
        if self.status.replay_active {
            self.engine.send(Command::SaveReplay);
        } else {
            self.toast(EventLevel::Warning, "Replay buffer is not running.");
        }
    }

    pub fn controls_dock(&mut self, ui: &mut egui::Ui) {
        let w = ui.available_width();
        let h = 24.0;
        let big = |text: &str, active: bool, color: Color32| {
            let mut rt = RichText::new(text).strong();
            if active {
                rt = rt.color(Color32::WHITE);
            }
            let mut b = egui::Button::new(rt).min_size(vec2(w, h));
            if active {
                b = b.fill(color);
            }
            b
        };
        egui::ScrollArea::vertical()
            .id_salt("controls_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let streaming = self.status.streaming.is_some();
                if super::STREAMING_ENABLED
                    && ui
                    .add(big(
                        if streaming {
                            "Stop Streaming"
                        } else {
                            "Start Streaming"
                        },
                        streaming,
                        theme::LIVE,
                    ))
                    .clicked()
                {
                    self.toggle_streaming();
                }
                let recording = self.status.recording.is_some();
                if ui
                    .add(big(
                        if recording {
                            "Stop Recording"
                        } else {
                            "Start Recording"
                        },
                        recording,
                        theme::DANGER,
                    ))
                    .clicked()
                {
                    self.toggle_recording();
                }
                let paused = self.status.recording_paused;
                if ui
                    .add_enabled(
                        recording,
                        big(
                            if paused {
                                "Resume Recording"
                            } else {
                                "Pause Recording"
                            },
                            paused,
                            theme::WARN,
                        ),
                    )
                    .clicked()
                {
                    self.toggle_pause();
                }
                let replay = self.status.replay_active;
                {
                    let label = if replay {
                        "Stop Replay Buffer"
                    } else {
                        "Start Replay Buffer"
                    };
                    let mut b = egui::Button::new(label).min_size(vec2(w, h));
                    if replay {
                        b = b.fill(theme::ACCENT.linear_multiply(0.7));
                    }
                    if ui.add(b).clicked() {
                        self.toggle_replay();
                    }
                    if ui
                        .add_enabled(
                            replay,
                            egui::Button::new("💾 Save Replay").min_size(vec2(w, h)),
                        )
                        .clicked()
                    {
                        self.save_replay();
                    }
                }
                if ui
                    .add(egui::Button::new("📷 Screenshot").min_size(vec2(w, h)))
                    .clicked()
                {
                    self.engine.send(Command::Screenshot);
                }
                let studio = self.settings.studio_mode;
                let mut b = egui::Button::new("Studio Mode").min_size(vec2(w, h));
                if studio {
                    b = b.fill(theme::ACCENT.linear_multiply(0.7));
                }
                if ui.add(b).clicked() {
                    self.set_studio_mode(!studio);
                }
                if ui
                    .add(egui::Button::new("⚙ Settings").min_size(vec2(w, h)))
                    .clicked()
                {
                    self.open_settings();
                }
                if ui
                    .add(egui::Button::new("Exit").min_size(vec2(w, h)))
                    .clicked()
                {
                    let ctx = ui.ctx().clone();
                    self.request_exit(&ctx);
                }
            });
    }
}
