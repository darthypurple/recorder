//! Per-source properties dialog. Edits apply live (debounced); Cancel reverts.

use std::time::{Duration, Instant};

use egui::RichText;
use recorder_core::{MusicProvider, SourceConfig, SourceId, SourceKind};
use recorder_music::PlaybackCommand;

use super::widgets::{color_edit, device_combo};
use super::{theme, RecorderApp};
use crate::engine::Command;

const APPLY_DEBOUNCE: Duration = Duration::from_millis(350);

pub struct PropertiesDialog {
    pub source: SourceId,
    pub draft: SourceConfig,
    pub original: SourceConfig,
    /// The source was just added; Cancel removes it again.
    pub is_new: bool,
    pub last_edit: Option<Instant>,
}

const IMAGE_EXT: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "bmp"];
const MEDIA_EXT: &[&str] = &[
    "mp4", "mkv", "mov", "webm", "avi", "flv", "ts", "m4v", "mp3", "wav", "flac", "ogg", "opus",
    "m4a", "aac",
];

impl RecorderApp {
    pub fn open_properties(&mut self, id: SourceId, is_new: bool) {
        let Some(cfg) = self.collection.source(id).cloned() else {
            return;
        };
        self.properties = Some(PropertiesDialog {
            source: id,
            draft: cfg.clone(),
            original: cfg,
            is_new,
            last_edit: None,
        });
        self.devices.refresh(self.music.clone(), false);
    }

    /// Run a playback command on a background thread (Spotify calls can block).
    pub fn music_command(&self, provider: MusicProvider, cmd: PlaybackCommand) {
        let music = self.music.clone();
        let tx = self.bg_tx.clone();
        let _ = std::thread::Builder::new()
            .name("music-cmd".into())
            .spawn(move || {
                if let Err(e) = music.command(&provider, cmd) {
                    let _ = tx.send((
                        crate::engine::EventLevel::Error,
                        format!("Playback control failed: {e:#}"),
                    ));
                }
            });
    }

    pub fn properties_window(&mut self, ctx: &egui::Context) {
        let Some(mut dlg) = self.properties.take() else {
            return;
        };
        if self.collection.source(dlg.source).is_none() {
            return; // source deleted meanwhile
        }
        let mut open = true;
        let mut result: Option<bool> = None; // Some(true)=OK, Some(false)=Cancel
        let title = format!("Properties for '{}'", dlg.original.name);
        egui::Window::new(title)
            .id(egui::Id::unique("source_properties"))
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(520.0)
            .min_width(420.0)
            .show(ctx, |ui| {
                let before = dlg.draft.clone();
                egui::Grid::new("props_name").num_columns(2).show(ui, |ui| {
                    ui.label("Name");
                    ui.add(egui::TextEdit::singleline(&mut dlg.draft.name).desired_width(300.0));
                    ui.end_row();
                    ui.label("Type");
                    ui.label(dlg.draft.kind.type_name());
                    ui.end_row();
                });
                ui.separator();
                egui::ScrollArea::vertical()
                    .max_height(460.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        self.kind_editor(ui, &mut dlg.draft.kind);
                    });
                if dlg.draft != before {
                    dlg.last_edit = Some(Instant::now());
                }

                // Status of the live instance.
                ui.separator();
                match self.source_health(dlg.source) {
                    super::sources::SourceHealth::Ok => {
                        let size = self.frames.sizes.get(&dlg.source);
                        let txt = match size {
                            Some((w, h)) => format!("✔ Active — {w}×{h}"),
                            None => "✔ Active".into(),
                        };
                        ui.label(RichText::new(txt).color(theme::OK));
                    }
                    super::sources::SourceHealth::Pending => {
                        ui.horizontal(|ui| {
                            ui.add(egui::Spinner::new().size(12.0));
                            ui.label("Starting…");
                        });
                    }
                    super::sources::SourceHealth::NoSignal => {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("⚠ No signal yet").color(theme::WARN));
                            if ui.button("Retry").clicked() {
                                self.engine.send(Command::RecreateSource(dlg.source));
                            }
                        });
                    }
                    super::sources::SourceHealth::Error(e) => {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new(format!("⛔ {e}")).color(theme::DANGER));
                            if ui.button("Retry").clicked() {
                                self.engine.send(Command::RecreateSource(dlg.source));
                            }
                        });
                    }
                }
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui.button("OK").clicked() {
                        result = Some(true);
                    }
                    if ui.button("Cancel").clicked() {
                        result = Some(false);
                    }
                    if ui.button("Defaults").clicked() {
                        let base = (
                            self.settings.video.base_width,
                            self.settings.video.base_height,
                        );
                        if let Some(k) = super::sources::default_kinds(base).into_iter().find(|k| {
                            std::mem::discriminant(k) == std::mem::discriminant(&dlg.draft.kind)
                        }) {
                            dlg.draft.kind = k;
                            dlg.last_edit = Some(Instant::now());
                        }
                    }
                });
            });
        if !open && result.is_none() {
            result = Some(false);
        }

        // Debounced live apply.
        if dlg.last_edit.is_some_and(|t| t.elapsed() > APPLY_DEBOUNCE) || result == Some(true) {
            dlg.last_edit = None;
            if let Some(src) = self.collection.source_mut(dlg.source) {
                if *src != dlg.draft {
                    *src = dlg.draft.clone();
                }
            }
        }
        match result {
            Some(true) => {}
            Some(false) => {
                if dlg.is_new {
                    self.delete_source(dlg.source);
                } else if let Some(src) = self.collection.source_mut(dlg.source) {
                    *src = dlg.original.clone();
                }
            }
            None => self.properties = Some(dlg),
        }
    }

    fn refresh_button(&self, ui: &mut egui::Ui) {
        let busy = self.devices.busy();
        if ui
            .add_enabled(
                !busy,
                egui::Button::new(if busy { "Refreshing…" } else { "Refresh" }),
            )
            .clicked()
        {
            self.devices.refresh(self.music.clone(), false);
        }
    }

    fn kind_editor(&mut self, ui: &mut egui::Ui, kind: &mut SourceKind) {
        let dev = self.devices.get();
        match kind {
            SourceKind::Display {
                monitor,
                show_cursor,
            } => {
                ui.horizontal(|ui| {
                    ui.label("Display");
                    device_combo(
                        ui,
                        "prop_display",
                        monitor,
                        &dev.displays,
                        "Primary display",
                    );
                    self.refresh_button(ui);
                });
                if dev
                    .displays
                    .iter()
                    .any(|d| d.id == recorder_capture::PORTAL_DEVICE_ID)
                {
                    ui.label(
                        RichText::new("On Wayland the desktop portal asks which screen to share when the source starts.")
                            .weak(),
                    );
                }
                ui.checkbox(show_cursor, "Capture cursor");
            }
            SourceKind::Window {
                window,
                show_cursor,
            } => {
                ui.horizontal(|ui| {
                    ui.label("Window");
                    device_combo(ui, "prop_window", window, &dev.windows, "(select a window)");
                    self.refresh_button(ui);
                });
                if dev
                    .windows
                    .iter()
                    .any(|d| d.id == recorder_capture::PORTAL_DEVICE_ID)
                {
                    ui.label(
                        RichText::new("On Wayland the desktop portal asks which window to share when the source starts.")
                            .weak(),
                    );
                }
                ui.checkbox(show_cursor, "Capture cursor");
            }
            SourceKind::Webcam {
                device,
                width,
                height,
                fps,
            } => {
                ui.horizontal(|ui| {
                    ui.label("Device");
                    device_combo(ui, "prop_webcam", device, &dev.webcams, "Default camera");
                    self.refresh_button(ui);
                });
                ui.horizontal(|ui| {
                    ui.label("Resolution");
                    egui::ComboBox::from_id_salt("webcam_res")
                        .selected_text(format!("{width}×{height}"))
                        .show_ui(ui, |ui| {
                            for (w, h) in [
                                (640, 480),
                                (800, 600),
                                (1280, 720),
                                (1920, 1080),
                                (2560, 1440),
                                (3840, 2160),
                            ] {
                                if ui
                                    .selectable_label(
                                        *width == w && *height == h,
                                        format!("{w}×{h}"),
                                    )
                                    .clicked()
                                {
                                    *width = w;
                                    *height = h;
                                }
                            }
                        });
                    ui.add(egui::DragValue::new(width).range(16..=7680));
                    ui.label("×");
                    ui.add(egui::DragValue::new(height).range(16..=4320));
                });
                ui.horizontal(|ui| {
                    ui.label("FPS");
                    for f in [15, 24, 30, 60] {
                        ui.selectable_value(fps, f, f.to_string());
                    }
                    ui.add(egui::DragValue::new(fps).range(1..=240));
                });
            }
            SourceKind::Image { path } => {
                file_picker(ui, path, "Image files", IMAGE_EXT);
            }
            SourceKind::MediaFile { path, looping } => {
                file_picker(ui, path, "Media files", MEDIA_EXT);
                ui.checkbox(looping, "Loop");
            }
            SourceKind::Color {
                rgba,
                width,
                height,
            } => {
                ui.horizontal(|ui| {
                    ui.label("Colour");
                    color_edit(ui, rgba);
                });
                size_editor(
                    ui,
                    width,
                    height,
                    (
                        self.settings.video.base_width,
                        self.settings.video.base_height,
                    ),
                );
            }
            SourceKind::Text {
                text,
                font_size,
                color,
                background,
            } => {
                ui.label("Text");
                ui.add(
                    egui::TextEdit::multiline(text)
                        .desired_rows(4)
                        .desired_width(f32::INFINITY),
                );
                ui.horizontal(|ui| {
                    ui.label("Font size");
                    ui.add(
                        egui::DragValue::new(font_size)
                            .range(6.0..=512.0)
                            .speed(0.5),
                    );
                    ui.label("Colour");
                    color_edit(ui, color);
                    ui.label("Background");
                    color_edit(ui, background);
                });
            }
            SourceKind::TestPattern { width, height } => {
                size_editor(
                    ui,
                    width,
                    height,
                    (
                        self.settings.video.base_width,
                        self.settings.video.base_height,
                    ),
                );
            }
            SourceKind::NowPlaying {
                provider,
                template,
                show_album_art,
                font_size,
                color,
                background,
                width,
            } => {
                self.now_playing_editor(
                    ui,
                    provider,
                    template,
                    show_album_art,
                    font_size,
                    color,
                    background,
                    width,
                );
            }
            SourceKind::AudioInput { device } => {
                ui.horizontal(|ui| {
                    ui.label("Device");
                    device_combo(ui, "prop_ain", device, &dev.inputs, "Default input");
                    self.refresh_button(ui);
                });
            }
            SourceKind::AudioOutput { device } => {
                ui.horizontal(|ui| {
                    ui.label("Device");
                    device_combo(
                        ui,
                        "prop_aout",
                        device,
                        &dev.outputs,
                        "Default output (desktop audio)",
                    );
                    self.refresh_button(ui);
                });
            }
            SourceKind::ApplicationAudio { app } => {
                ui.horizontal(|ui| {
                    ui.label("Application");
                    device_combo(
                        ui,
                        "prop_app_audio",
                        app,
                        &dev.applications,
                        "(select an application)",
                    );
                    self.refresh_button(ui);
                });
                if dev.loaded && dev.applications.is_empty() {
                    ui.label(
                        RichText::new("No application is playing audio right now.")
                            .color(theme::WARN),
                    );
                }
                ui.label(
                    RichText::new(
                        "Start playing audio in the app if it isn't listed, then click Refresh.",
                    )
                    .weak(),
                );
                ui.label(
                    RichText::new(
                        "Only this application's sound is captured. It is silent while the app \
                         is not playing and reconnects when the app restarts.",
                    )
                    .weak(),
                );
                #[cfg(target_os = "windows")]
                ui.label(
                    RichText::new("Needs Windows 10 version 2004 or newer.")
                        .weak()
                        .small(),
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn now_playing_editor(
        &mut self,
        ui: &mut egui::Ui,
        provider: &mut MusicProvider,
        template: &mut String,
        show_album_art: &mut bool,
        font_size: &mut f32,
        color: &mut [u8; 4],
        background: &mut [u8; 4],
        width: &mut u32,
    ) {
        let dev = self.devices.get();
        ui.label(RichText::new("Provider").strong());
        let is_specific = matches!(provider, MusicProvider::MprisPlayer { .. });
        if ui
            .radio(
                matches!(provider, MusicProvider::Spotify),
                "Spotify (linked account)",
            )
            .clicked()
        {
            *provider = MusicProvider::Spotify;
        }
        if ui
            .radio(
                matches!(provider, MusicProvider::Mpris),
                "System media (any player)",
            )
            .clicked()
        {
            *provider = MusicProvider::Mpris;
        }
        if ui.radio(is_specific, "Specific player").clicked() && !is_specific {
            *provider = MusicProvider::MprisPlayer {
                player: dev
                    .players
                    .first()
                    .map(|p| p.id.clone())
                    .unwrap_or_else(|| "youtube".into()),
            };
        }
        if let MusicProvider::MprisPlayer { player } = provider {
            ui.horizontal(|ui| {
                ui.add_space(20.0);
                egui::ComboBox::from_id_salt("np_player")
                    .selected_text(
                        dev.players.iter().find(|p| &p.id == player).map(|p| p.name.clone()).unwrap_or(player.clone()),
                    )
                    .show_ui(ui, |ui| {
                        for p in &dev.players {
                            if ui.selectable_label(&p.id == player, &p.name).clicked() {
                                *player = p.id.clone();
                            }
                        }
                    });
                ui.add(egui::TextEdit::singleline(player).desired_width(140.0).hint_text("name contains…"))
                    .on_hover_text("Case-insensitive part of the player's name, e.g. \"youtube\", \"spotify\", \"vlc\"");
                self.refresh_button(ui);
            });
        }
        if matches!(provider, MusicProvider::Spotify) {
            let st = self.music.spotify_status();
            let txt = match st {
                recorder_music::SpotifyStatus::Linked { account } => format!("Linked as {account}"),
                recorder_music::SpotifyStatus::Linking => "Linking…".into(),
                recorder_music::SpotifyStatus::NotLinked => {
                    "Not linked — use Tools → Music to link Spotify".into()
                }
                recorder_music::SpotifyStatus::Error(e) => format!("Error: {e}"),
            };
            ui.horizontal(|ui| {
                ui.label(RichText::new(txt).weak());
                if ui.small_button("Open Music panel").clicked() {
                    self.show_music = true;
                }
            });
        } else {
            ui.label(
                RichText::new("YouTube Music: play it in your browser or desktop app; it appears under System media.")
                    .weak(),
            );
        }
        ui.separator();
        ui.label(RichText::new("Template").strong());
        ui.add(
            egui::TextEdit::multiline(template)
                .desired_rows(2)
                .desired_width(f32::INFINITY),
        );
        ui.label(
            RichText::new("Placeholders: {title}  {artist}  {album}  {player}")
                .weak()
                .small(),
        );
        ui.checkbox(show_album_art, "Show album art");
        ui.horizontal(|ui| {
            ui.label("Font size");
            ui.add(
                egui::DragValue::new(font_size)
                    .range(6.0..=256.0)
                    .speed(0.5),
            );
            ui.label("Width");
            ui.add(egui::DragValue::new(width).range(64..=7680).suffix(" px"));
        });
        ui.horizontal(|ui| {
            ui.label("Text colour");
            color_edit(ui, color);
            ui.label("Background");
            color_edit(ui, background);
        });
        ui.separator();
        ui.label(RichText::new("Now playing").strong());
        let track = self.music.now_playing(provider);
        match &track {
            Some(t) => {
                let preview = template
                    .replace("{title}", &t.title)
                    .replace("{artist}", &t.artist)
                    .replace("{album}", &t.album)
                    .replace("{player}", &t.player);
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.label(RichText::new(preview).size(15.0));
                    ui.label(
                        RichText::new(format!(
                            "{} · {}",
                            t.player,
                            if t.playing { "playing" } else { "paused" }
                        ))
                        .weak(),
                    );
                });
            }
            None => {
                ui.label(RichText::new("Nothing playing (or player not found).").weak());
            }
        }
        if let Some(cmd) =
            super::music::playback_buttons(ui, track.as_ref().is_some_and(|t| t.playing))
        {
            self.music_command(provider.clone(), cmd);
        }
    }
}

fn file_picker(ui: &mut egui::Ui, path: &mut std::path::PathBuf, filter_name: &str, ext: &[&str]) {
    ui.horizontal(|ui| {
        ui.label("File");
        let mut s = path.to_string_lossy().into_owned();
        if ui
            .add(egui::TextEdit::singleline(&mut s).desired_width(300.0))
            .changed()
        {
            *path = s.into();
        }
        if ui.button("Browse…").clicked() {
            let mut dlg = rfd::FileDialog::new()
                .add_filter(filter_name, ext)
                .add_filter("All files", &["*"]);
            if let Some(dir) = path.parent().filter(|d| d.is_dir()) {
                dlg = dlg.set_directory(dir);
            }
            if let Some(p) = dlg.pick_file() {
                *path = p;
            }
        }
    });
    if !path.as_os_str().is_empty() && !path.exists() {
        ui.label(RichText::new("File not found").color(theme::WARN));
    }
}

fn size_editor(ui: &mut egui::Ui, width: &mut u32, height: &mut u32, base: (u32, u32)) {
    ui.horizontal(|ui| {
        ui.label("Size");
        ui.add(egui::DragValue::new(width).range(1..=16384));
        ui.label("×");
        ui.add(egui::DragValue::new(height).range(1..=16384));
        if ui.small_button("Canvas size").clicked() {
            *width = base.0;
            *height = base.1;
        }
    });
}
