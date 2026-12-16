//! Settings window with tabs; edits a draft that is applied on Apply/OK.

use egui::RichText;
use recorder_core::{Container, EncoderSettings, RateControl, Settings, Theme, VideoEncoder};

use super::hotkeys::{pressed_combos, HotkeyAction};
use super::widgets::device_combo;
use super::{theme, RecorderApp};
use crate::engine::Command;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsTab {
    General,
    Stream,
    Output,
    ReplayBuffer,
    Audio,
    Video,
    Hotkeys,
    Music,
}

impl SettingsTab {
    const ALL: [SettingsTab; 8] = [
        SettingsTab::General,
        SettingsTab::Stream,
        SettingsTab::Output,
        SettingsTab::ReplayBuffer,
        SettingsTab::Audio,
        SettingsTab::Video,
        SettingsTab::Hotkeys,
        SettingsTab::Music,
    ];

    fn label(&self) -> &'static str {
        match self {
            SettingsTab::General => "General",
            SettingsTab::Stream => "Stream",
            SettingsTab::Output => "Output / Recording",
            SettingsTab::ReplayBuffer => "Replay Buffer",
            SettingsTab::Audio => "Audio",
            SettingsTab::Video => "Video",
            SettingsTab::Hotkeys => "Hotkeys",
            SettingsTab::Music => "Music",
        }
    }
}

pub struct SettingsDialog {
    pub draft: Settings,
    pub tab: SettingsTab,
    pub show_key: bool,
    /// Hotkey currently being captured.
    pub capture: Option<HotkeyAction>,
    pub message: Option<String>,
}

impl SettingsDialog {
    pub fn new(s: &Settings) -> Self {
        Self {
            draft: s.clone(),
            tab: SettingsTab::General,
            show_key: false,
            capture: None,
            message: None,
        }
    }
}

const RESOLUTIONS: &[(u32, u32)] = &[
    (1280, 720),
    (1600, 900),
    (1920, 1080),
    (2560, 1440),
    (3840, 2160),
    (1080, 1920),
];

const X264_PRESETS: &[&str] = &[
    "ultrafast",
    "superfast",
    "veryfast",
    "faster",
    "fast",
    "medium",
    "slow",
    "slower",
];
const NVENC_PRESETS: &[&str] = &["p1", "p2", "p3", "p4", "p5", "p6", "p7"];
const SVT_PRESETS: &[&str] = &["4", "6", "8", "10", "12"];

impl RecorderApp {
    pub fn settings_window(&mut self, ctx: &egui::Context) {
        let Some(mut dlg) = self.settings_dialog.take() else {
            return;
        };
        let mut open = true;
        let mut action: Option<&str> = None;

        // Hotkey capture consumes the next key press.
        if let Some(a) = dlg.capture {
            let esc = ctx.input(|i| i.key_pressed(egui::Key::Escape));
            if esc {
                dlg.capture = None;
            } else if let Some(combo) = pressed_combos(ctx).into_iter().next() {
                *a.binding(&mut dlg.draft.hotkeys) = combo;
                dlg.capture = None;
            }
        }

        egui::Window::new("Settings")
            .id(egui::Id::unique("settings_window"))
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_size([760.0, 520.0])
            .min_width(620.0)
            .show(ctx, |ui| {
                egui::Panel::bottom("settings_buttons").show(ui, |ui| {
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if let Some(m) = &dlg.message {
                            ui.label(RichText::new(m).color(theme::WARN));
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("Apply").clicked() {
                                action = Some("apply");
                            }
                            if ui.button("Cancel").clicked() {
                                action = Some("cancel");
                            }
                            if ui.button("OK").clicked() {
                                action = Some("ok");
                            }
                        });
                    });
                });
                egui::Panel::left("settings_tabs")
                    .resizable(false)
                    .exact_size(160.0)
                    .show(ui, |ui| {
                        for t in SettingsTab::ALL {
                            if t == SettingsTab::Stream && !super::STREAMING_ENABLED {
                                continue;
                            }
                            if ui
                                .add_sized(
                                    [150.0, 26.0],
                                    egui::Button::selectable(dlg.tab == t, t.label()),
                                )
                                .clicked()
                            {
                                dlg.tab = t;
                            }
                        }
                    });
                egui::CentralPanel::default().show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| match dlg.tab {
                            SettingsTab::General => general_tab(ui, &mut dlg),
                            SettingsTab::Stream => self.stream_tab(ui, &mut dlg),
                            SettingsTab::Output => self.output_tab(ui, &mut dlg),
                            SettingsTab::ReplayBuffer => replay_tab(ui, &mut dlg),
                            SettingsTab::Audio => self.audio_tab(ui, &mut dlg),
                            SettingsTab::Video => video_tab(ui, &mut dlg),
                            SettingsTab::Hotkeys => hotkeys_tab(ui, &mut dlg),
                            SettingsTab::Music => self.music_link_ui(ui),
                        });
                });
            });

        if !open {
            action = Some("cancel");
        }
        match action {
            Some("cancel") => {}
            Some(a) => {
                let ok = self.try_apply_settings(&mut dlg);
                if a == "apply" || !ok {
                    self.settings_dialog = Some(dlg);
                }
            }
            None => self.settings_dialog = Some(dlg),
        }
    }

    /// Apply the draft; refuses format changes while outputs run.
    fn try_apply_settings(&mut self, dlg: &mut SettingsDialog) -> bool {
        let mut draft = dlg.draft.clone();
        // Music settings are owned by the MusicService.
        draft.music = self.music.settings();
        draft.last_collection = self.settings.last_collection.clone();
        // A file or stream in progress can't switch format; the replay buffer
        // can, by restarting it (its buffered footage is in the old format).
        let format_changed = draft.video != self.settings.video || draft.audio != self.settings.audio;
        let busy = self.status.recording.is_some() || self.status.streaming.is_some();
        let restart_replay = format_changed && !busy && self.status.replay_active;
        let mut ok = true;
        if format_changed && busy {
            draft.video = self.settings.video.clone();
            draft.audio = self.settings.audio;
            dlg.draft.video = draft.video.clone();
            dlg.draft.audio = draft.audio;
            dlg.message = Some(
                "Video/audio format can't change while recording or streaming. Stop first, then apply."
                    .into(),
            );
            ok = false;
        } else {
            dlg.message = None;
        }
        if restart_replay {
            self.engine.send(Command::StopReplayBuffer);
        }
        if draft.video.output_width % 2 == 1 {
            draft.video.output_width += 1;
        }
        if draft.video.output_height % 2 == 1 {
            draft.video.output_height += 1;
        }
        self.apply_settings(draft);
        if restart_replay {
            // Commands run in order, so this starts with the new settings.
            self.engine.send(Command::StartReplayBuffer);
            self.toast(
                crate::engine::EventLevel::Info,
                "Instant Replay restarted for the new video/audio format",
            );
        }
        ok
    }

    fn stream_tab(&mut self, ui: &mut egui::Ui, dlg: &mut SettingsDialog) {
        let s = &mut dlg.draft.streaming;
        ui.heading("Stream");
        egui::Grid::new("stream_grid")
            .num_columns(2)
            .spacing([12.0, 8.0])
            .show(ui, |ui| {
                ui.label("Service");
                let services = recorder_output::stream_services();
                egui::ComboBox::from_id_salt("stream_service")
                    .selected_text(&s.service)
                    .width(260.0)
                    .show_ui(ui, |ui| {
                        for (name, server) in &services {
                            if ui.selectable_label(s.service == *name, *name).clicked() {
                                s.service = name.to_string();
                                if !server.is_empty() {
                                    s.server = server.to_string();
                                }
                            }
                        }
                    });
                ui.end_row();
                ui.label("Server");
                ui.add(
                    egui::TextEdit::singleline(&mut s.server)
                        .desired_width(380.0)
                        .hint_text("rtmp://… or srt://…"),
                );
                ui.end_row();
                ui.label("Stream key");
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut s.stream_key)
                            .password(!dlg.show_key)
                            .desired_width(300.0),
                    );
                    if ui
                        .button(if dlg.show_key { "Hide" } else { "Show" })
                        .clicked()
                    {
                        dlg.show_key = !dlg.show_key;
                    }
                });
                ui.end_row();
            });
        ui.add_space(10.0);
        ui.heading("Streaming encoder");
        self.encoder_editor(ui, "stream_enc", &mut dlg.draft.streaming.encoder, true);
    }

    fn output_tab(&mut self, ui: &mut egui::Ui, dlg: &mut SettingsDialog) {
        let r = &mut dlg.draft.recording;
        ui.heading("Recording");
        egui::Grid::new("rec_grid")
            .num_columns(2)
            .spacing([12.0, 8.0])
            .show(ui, |ui| {
                ui.label("Recording path");
                ui.horizontal(|ui| {
                    let mut s = r.directory.to_string_lossy().into_owned();
                    if ui
                        .add(egui::TextEdit::singleline(&mut s).desired_width(320.0))
                        .changed()
                    {
                        r.directory = s.into();
                    }
                    if ui.button("Browse…").clicked() {
                        let mut d = rfd::FileDialog::new();
                        if r.directory.is_dir() {
                            d = d.set_directory(&r.directory);
                        }
                        if let Some(p) = d.pick_folder() {
                            r.directory = p;
                        }
                    }
                });
                ui.end_row();
                ui.label("Container");
                egui::ComboBox::from_id_salt("rec_container")
                    .selected_text(container_label(r.container))
                    .show_ui(ui, |ui| {
                        for c in Container::ALL {
                            ui.selectable_value(&mut r.container, c, container_label(c));
                        }
                    });
                ui.end_row();
                ui.label("Filename format");
                ui.vertical(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut r.filename_format).desired_width(320.0));
                    let example = recorder_output::recording_path(r);
                    ui.label(
                        RichText::new(format!("e.g. {}", example.display()))
                            .weak()
                            .small(),
                    );
                    ui.label(
                        RichText::new(
                            "strftime: %Y year, %m month, %d day, %H hour, %M minute, %S second",
                        )
                        .weak()
                        .small(),
                    );
                });
                ui.end_row();
            });
        if r.container == Container::Mp4 || r.container == Container::Mov {
            ui.label(
                RichText::new("Tip: MKV survives crashes; MP4/MOV files are unreadable if recording is interrupted.")
                    .color(theme::WARN)
                    .small(),
            );
        }
        ui.add_space(8.0);
        ui.checkbox(
            &mut r.separate_audio_tracks,
            "Separate audio track per source (track 1 = full mix)",
        );
        ui.indent("multitrack_note", |ui| {
            let note = if crate::engine::supports_multitrack(r.container) {
                "Each audio source (mic, desktop audio, music, ...) is recorded to its own named \
                 track so you can edit it separately afterwards. MP4/MKV/MOV keep all tracks; \
                 many players only play track 1."
            } else {
                "FLV holds only one audio track: choose MKV, MP4 or MOV to keep all tracks."
            };
            let color = if r.separate_audio_tracks && !crate::engine::supports_multitrack(r.container) {
                theme::WARN
            } else {
                ui.visuals().weak_text_color()
            };
            ui.label(RichText::new(note).color(color).small());
        });
        ui.add_space(8.0);
        ui.checkbox(&mut r.gpu_capture, "Fast GPU recording");
        ui.indent("gpu_capture_note", |ui| {
            ui.label(
                RichText::new(
                    "When your scene is one whole screen and you record with an NVIDIA (NVENC) \
                     encoder, the graphics card records it directly, like the NVIDIA App does, so \
                     games lose almost no FPS. A smaller output size of the same shape (1080p \
                     saved as 720p) is shrunk on the graphics card too. Overlays, cropping or an \
                     output of another shape use the normal path.",
                )
                .weak()
                .small(),
            );
        });
        ui.add_space(10.0);
        ui.heading("Recording encoder");
        self.encoder_editor(ui, "rec_enc", &mut dlg.draft.recording.encoder, false);
    }

    fn encoder_editor(
        &mut self,
        ui: &mut egui::Ui,
        id: &str,
        e: &mut EncoderSettings,
        streaming: bool,
    ) {
        let devices = self.devices.get();
        egui::Grid::new(id)
            .num_columns(2)
            .spacing([12.0, 8.0])
            .show(ui, |ui| {
                ui.label("Encoder");
                let label = |enc: VideoEncoder| -> String {
                    match devices
                        .encoders
                        .as_ref()
                        .and_then(|v| v.iter().find(|(x, _)| *x == enc))
                    {
                        Some((_, true)) => enc.label().to_string(),
                        Some((_, false)) => format!("{} (unavailable)", enc.label()),
                        None => format!("{} (probing…)", enc.label()),
                    }
                };
                egui::ComboBox::from_id_salt(format!("{id}_encoder"))
                    .selected_text(label(e.encoder))
                    .width(300.0)
                    .show_ui(ui, |ui| {
                        for enc in VideoEncoder::ALL {
                            let avail = self.devices.encoder_available(enc) != Some(false);
                            let resp = ui.add_enabled(
                                avail,
                                egui::Button::selectable(e.encoder == enc, label(enc)),
                            );
                            if resp.clicked() {
                                e.encoder = enc;
                                e.preset = default_preset(enc).to_string();
                            }
                        }
                    });
                ui.end_row();
                ui.label("Rate control");
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut e.rate_control, RateControl::Cbr, "CBR");
                    ui.selectable_value(&mut e.rate_control, RateControl::Vbr, "VBR");
                    ui.selectable_value(
                        &mut e.rate_control,
                        RateControl::Quality,
                        "Quality (CRF/CQP)",
                    );
                });
                ui.end_row();
                if e.rate_control == RateControl::Quality {
                    ui.label("Quality");
                    ui.horizontal(|ui| {
                        ui.add(egui::Slider::new(&mut e.quality, 0..=51));
                        ui.label(
                            RichText::new("lower = better, 18–23 typical")
                                .weak()
                                .small(),
                        );
                    });
                } else {
                    ui.label("Bitrate");
                    ui.add(
                        egui::DragValue::new(&mut e.bitrate_kbps)
                            .range(200..=100_000)
                            .speed(50)
                            .suffix(" kb/s"),
                    );
                }
                ui.end_row();
                ui.label("Preset");
                let presets = presets_for(e.encoder);
                egui::ComboBox::from_id_salt(format!("{id}_preset"))
                    .selected_text(&e.preset)
                    .show_ui(ui, |ui| {
                        for p in presets {
                            ui.selectable_value(&mut e.preset, p.to_string(), *p);
                        }
                    });
                ui.end_row();
                ui.label("Keyframe interval");
                ui.add(
                    egui::DragValue::new(&mut e.keyframe_sec)
                        .range(1..=20)
                        .suffix(" s"),
                );
                ui.end_row();
                ui.label("Audio bitrate");
                egui::ComboBox::from_id_salt(format!("{id}_abr"))
                    .selected_text(format!("{} kb/s", e.audio_bitrate_kbps))
                    .show_ui(ui, |ui| {
                        for b in [64, 96, 128, 160, 192, 256, 320] {
                            ui.selectable_value(&mut e.audio_bitrate_kbps, b, format!("{b} kb/s"));
                        }
                    });
                ui.end_row();
            });
        if streaming && e.rate_control == RateControl::Quality {
            ui.label(
                RichText::new("Most streaming services require CBR.")
                    .color(theme::WARN)
                    .small(),
            );
        }
    }

    fn audio_tab(&mut self, ui: &mut egui::Ui, dlg: &mut SettingsDialog) {
        let devices = self.devices.get();
        ui.heading("Audio");
        egui::Grid::new("audio_grid")
            .num_columns(2)
            .spacing([12.0, 8.0])
            .show(ui, |ui| {
                ui.label("Sample rate");
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut dlg.draft.audio.sample_rate, 44_100, "44.1 kHz");
                    ui.selectable_value(&mut dlg.draft.audio.sample_rate, 48_000, "48 kHz");
                });
                ui.end_row();
                ui.label("Channels");
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut dlg.draft.audio.channels, 1, "Mono");
                    ui.selectable_value(&mut dlg.draft.audio.channels, 2, "Stereo");
                });
                ui.end_row();
                ui.label("Monitoring device");
                ui.horizontal(|ui| {
                    device_combo(
                        ui,
                        "monitor_dev",
                        &mut dlg.draft.monitor_device,
                        &devices.outputs,
                        "Default output",
                    );
                    if ui.button("⟳").on_hover_text("Refresh devices").clicked() {
                        self.devices.refresh(self.music.clone(), false);
                    }
                });
                ui.end_row();
            });
        if self.status.any_output_active() {
            ui.label(
                RichText::new("Sample rate and channels are locked while outputs are active.")
                    .color(theme::WARN),
            );
        }
    }
}

fn container_label(c: Container) -> String {
    format!("{} (.{})", format!("{c:?}").to_uppercase(), c.extension())
}

fn presets_for(enc: VideoEncoder) -> &'static [&'static str] {
    match enc {
        VideoEncoder::X264 | VideoEncoder::X265 => X264_PRESETS,
        VideoEncoder::NvencH264 | VideoEncoder::NvencHevc => NVENC_PRESETS,
        VideoEncoder::SvtAv1 => SVT_PRESETS,
        VideoEncoder::VaapiH264 | VideoEncoder::VaapiHevc => &["default"],
    }
}

fn default_preset(enc: VideoEncoder) -> &'static str {
    match enc {
        VideoEncoder::X264 | VideoEncoder::X265 => "veryfast",
        VideoEncoder::NvencH264 | VideoEncoder::NvencHevc => "p4",
        VideoEncoder::SvtAv1 => "8",
        VideoEncoder::VaapiH264 | VideoEncoder::VaapiHevc => "default",
    }
}

fn general_tab(ui: &mut egui::Ui, dlg: &mut SettingsDialog) {
    ui.heading("General");
    egui::Grid::new("general_grid")
        .num_columns(2)
        .spacing([12.0, 8.0])
        .show(ui, |ui| {
            ui.label("Colour");
            ui.vertical(|ui| {
                ui.horizontal_wrapped(|ui| {
                    let auto = color_swatch(
                        ui,
                        super::theme::Palette::NIGHT.accent,
                        dlg.draft.ui_hue.is_none(),
                        "Automatic: colours follow the background",
                    );
                    if auto.clicked() {
                        dlg.draft.ui_hue = None;
                    }
                    for (name, hue) in COLOR_PRESETS {
                        let selected = dlg.draft.ui_hue.is_some_and(|h| (h - hue).abs() < 0.002);
                        let accent = super::theme::Palette::from_hue(hue).accent;
                        if color_swatch(ui, accent, selected, name).clicked() {
                            dlg.draft.ui_hue = Some(hue);
                        }
                    }
                });
                let label = match dlg.draft.ui_hue {
                    None => "Automatic (follows the background)".to_owned(),
                    Some(h) => COLOR_PRESETS
                        .iter()
                        .find(|(_, p)| (h - p).abs() < 0.002)
                        .map(|(n, _)| (*n).to_owned())
                        .unwrap_or_else(|| "Custom".to_owned()),
                };
                ui.label(RichText::new(label).weak());
                ui.horizontal(|ui| {
                    ui.label("Custom");
                    let mut h = dlg.draft.ui_hue.unwrap_or(0.80);
                    if ui
                        .add(egui::Slider::new(&mut h, 0.0..=1.0).show_value(false))
                        .on_hover_text("Pick any colour")
                        .changed()
                    {
                        dlg.draft.ui_hue = Some(h);
                    }
                });
            });
            // The colours are built for the dark look; keep it.
            dlg.draft.theme = Theme::Dark;
            ui.end_row();
            ui.label("Studio mode");
            ui.checkbox(
                &mut dlg.draft.studio_mode,
                "Enable studio mode (preview + program)",
            );
            ui.end_row();
        });
    ui.add_space(8.0);
    ui.label(
        RichText::new(format!(
            "Config folder: {}",
            crate::persistence::config_dir().display()
        ))
        .weak(),
    );
}

fn replay_tab(ui: &mut egui::Ui, dlg: &mut SettingsDialog) {
    ui.heading("Replay Buffer");
    let r = &mut dlg.draft.replay_buffer;
    ui.checkbox(
        &mut r.enabled,
        "Start the replay buffer automatically when Recorder starts",
    );
    ui.horizontal(|ui| {
        ui.label("Maximum replay time");
        ui.add(
            egui::DragValue::new(&mut r.max_seconds)
                .range(5..=3600)
                .suffix(" s"),
        );
    });
    ui.add_space(6.0);
    let recording_dir = dlg.draft.recording.directory.clone();
    let r = &mut dlg.draft.replay_buffer;
    ui.horizontal(|ui| {
        ui.label("Save replays to");
        let shown = match &r.directory {
            Some(d) => d.display().to_string(),
            None => format!("{} (recording folder)", recording_dir.display()),
        };
        ui.label(RichText::new(shown).monospace());
    });
    ui.horizontal(|ui| {
        if ui.button("Browse…").clicked() {
            if let Some(p) = pick_replay_folder(r.directory.as_ref().unwrap_or(&recording_dir)) {
                r.directory = Some(p);
            }
        }
        if ui
            .add_enabled(r.directory.is_some(), egui::Button::new("Use recording folder"))
            .clicked()
        {
            r.directory = None;
        }
    });
    ui.label(
        RichText::new("The replay buffer keeps the last N seconds in memory; \"Save Replay\" writes them to this folder using the recording encoder settings. Saved replays show up under Clips.")
            .weak(),
    );
}

/// Folder picker for saved replays, starting in `start` when it exists.
pub(super) fn pick_replay_folder(start: &std::path::Path) -> Option<std::path::PathBuf> {
    let mut d = rfd::FileDialog::new().set_title("Save instant replays to");
    if start.is_dir() {
        d = d.set_directory(start);
    }
    d.pick_folder()
}

fn video_tab(ui: &mut egui::Ui, dlg: &mut SettingsDialog) {
    let v = &mut dlg.draft.video;
    ui.heading("Video");
    egui::Grid::new("video_grid")
        .num_columns(2)
        .spacing([12.0, 8.0])
        .show(ui, |ui| {
            ui.label("Video quality");
            quality_picker(ui, v);
            ui.end_row();
            ui.label("Base (canvas) resolution");
            res_editor(ui, "base_res", &mut v.base_width, &mut v.base_height);
            ui.end_row();
            ui.label("Output (scaled) resolution");
            ui.horizontal(|ui| {
                res_editor(ui, "out_res", &mut v.output_width, &mut v.output_height);
                if ui.small_button("Same as base").clicked() {
                    v.output_width = v.base_width;
                    v.output_height = v.base_height;
                }
            });
            ui.end_row();
            ui.label("FPS");
            ui.horizontal(|ui| {
                for f in [24, 30, 48, 60] {
                    ui.selectable_value(&mut v.fps, f, f.to_string());
                }
                ui.label("Custom:");
                ui.add(egui::DragValue::new(&mut v.fps).range(1..=240));
            });
            ui.end_row();
        });
}

/// Quick picks for the recorded video size, by height.
const QUALITIES: &[(u32, &str)] = &[
    (480, "480p"),
    (720, "720p"),
    (1080, "1080p"),
    (1440, "1440p"),
    (2160, "4K"),
];

/// Output width for a quality `height`, keeping the canvas shape and rounded
/// to an even number (video encoders need even sizes).
fn quality_width(base_w: u32, base_h: u32, height: u32) -> u32 {
    let w = (base_w.max(1) as f64 * height as f64 / base_h.max(1) as f64).round() as u32;
    (w + 1) & !1
}

/// One-click output resolution: 480p, 720p, 1080p, 1440p or 4K. Sizes above
/// the canvas are greyed out, since upscaling adds no detail.
fn quality_picker(ui: &mut egui::Ui, v: &mut recorder_core::VideoSettings) {
    ui.horizontal(|ui| {
        for &(h, name) in QUALITIES {
            let w = quality_width(v.base_width, v.base_height, h);
            let on = v.output_width == w && v.output_height == h;
            let fits = h <= v.base_height;
            let r = ui
                .add_enabled(fits, egui::Button::selectable(on, name))
                .on_hover_text(format!("Record at {w}×{h}"))
                .on_disabled_hover_text(format!(
                    "Higher than your {}p canvas: raise the base resolution first",
                    v.base_height
                ));
            if r.clicked() {
                v.output_width = w;
                v.output_height = h;
            }
        }
    });
}

fn res_editor(ui: &mut egui::Ui, id: &str, w: &mut u32, h: &mut u32) {
    ui.horizontal(|ui| {
        let custom = !RESOLUTIONS.contains(&(*w, *h));
        egui::ComboBox::from_id_salt(id)
            .selected_text(if custom {
                format!("{w}×{h} (custom)")
            } else {
                format!("{w}×{h}")
            })
            .show_ui(ui, |ui| {
                for (rw, rh) in RESOLUTIONS {
                    if ui
                        .selectable_label(*w == *rw && *h == *rh, format!("{rw}×{rh}"))
                        .clicked()
                    {
                        *w = *rw;
                        *h = *rh;
                    }
                }
            });
        ui.add(egui::DragValue::new(w).range(16..=7680));
        ui.label("×");
        ui.add(egui::DragValue::new(h).range(16..=4320));
    });
}

fn hotkeys_tab(ui: &mut egui::Ui, dlg: &mut SettingsDialog) {
    ui.heading("Hotkeys");
    ui.label(RichText::new("Hotkeys work while the Recorder window is focused. Click a binding, then press the key combination (Esc cancels).").weak());
    ui.add_space(6.0);
    egui::Grid::new("hotkeys_grid")
        .num_columns(3)
        .spacing([12.0, 6.0])
        .striped(true)
        .show(ui, |ui| {
            for a in HotkeyAction::ALL.into_iter().filter(HotkeyAction::enabled) {
                ui.label(a.label());
                let capturing = dlg.capture == Some(a);
                let current = a.binding(&mut dlg.draft.hotkeys).clone();
                let text = if capturing {
                    RichText::new("Press keys…").color(theme::ACCENT)
                } else if current.is_empty() {
                    RichText::new("(none)").weak()
                } else {
                    RichText::new(current).monospace()
                };
                if ui
                    .add_sized([180.0, 22.0], egui::Button::selectable(capturing, text))
                    .clicked()
                {
                    dlg.capture = if capturing { None } else { Some(a) };
                }
                if ui.small_button("Clear").clicked() {
                    a.binding(&mut dlg.draft.hotkeys).clear();
                }
                ui.end_row();
            }
        });
}

/// Named app colours for Settings → General, as hues (0..1).
const COLOR_PRESETS: [(&str, f32); 9] = [
    ("Purple", 0.80),
    ("Pink", 0.90),
    ("Red", 0.995),
    ("Orange", 0.07),
    ("Gold", 0.13),
    ("Green", 0.36),
    ("Teal", 0.47),
    ("Blue", 0.60),
    ("Indigo", 0.69),
];

/// A round colour swatch button; `selected` draws a white ring around it.
fn color_swatch(ui: &mut egui::Ui, color: egui::Color32, selected: bool, tip: &str) -> egui::Response {
    let size = egui::vec2(26.0, 26.0);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    let c = rect.center();
    let painter = ui.painter();
    if selected {
        painter.circle_stroke(c, 12.5, egui::Stroke::new(2.0, egui::Color32::WHITE));
    } else if resp.hovered() {
        painter.circle_stroke(c, 12.5, egui::Stroke::new(1.0, egui::Color32::from_gray(180)));
    }
    painter.circle_filled(c, 9.5, color);
    resp.on_hover_text(tip)
}

#[cfg(test)]
mod quality_tests {
    use super::quality_width;

    #[test]
    fn quality_keeps_the_canvas_shape_with_even_widths() {
        assert_eq!(quality_width(1920, 1080, 720), 1280);
        assert_eq!(quality_width(1920, 1080, 480), 854);
        assert_eq!(quality_width(1920, 1080, 2160), 3840);
        assert_eq!(quality_width(2560, 1080, 720), 1708);
        assert_eq!(quality_width(1080, 1920, 720), 406);
    }
}
