//! Music panel: now playing for Spotify and system media, playback
//! controls and the Spotify account link.

use egui::{vec2, RichText};
use recorder_core::MusicProvider;
use recorder_music::{PlaybackCommand, SpotifyStatus, TrackInfo};

use super::{theme, widgets, RecorderApp};
use crate::engine::EventLevel;

fn fmt_pos(d: std::time::Duration) -> String {
    let s = d.as_secs();
    format!("{}:{:02}", s / 60, s % 60)
}

impl RecorderApp {
    pub fn music_window(&mut self, ctx: &egui::Context) {
        if !self.show_music {
            return;
        }
        let mut open = true;
        egui::Window::new("Music")
            .id(egui::Id::unique("music_window"))
            .open(&mut open)
            .default_width(460.0)
            .resizable(true)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().auto_shrink([false, true]).show(ui, |ui| {
                    ui.heading("Spotify");
                    self.now_playing_card(ui, MusicProvider::Spotify);
                    ui.add_space(8.0);
                    ui.heading("System media");
                    ui.label(
                        RichText::new(
                            "Any player that publishes media info (MPRIS on Linux, media session on Windows). \
                             YouTube Music: play it in your browser or desktop app; it appears here.",
                        )
                        .weak(),
                    );
                    self.now_playing_card(ui, MusicProvider::Mpris);
                    ui.add_space(8.0);
                    ui.separator();
                    self.music_link_ui(ui);
                });
            });
        self.show_music = open;
    }

    pub(super) fn art_texture(
        &mut self,
        ctx: &egui::Context,
        key: &str,
        track: &TrackInfo,
    ) -> Option<egui::TextureId> {
        let art = track.art.as_ref()?;
        let tag = format!(
            "{}|{}|{}x{}",
            track.art_url.clone().unwrap_or_default(),
            track.title,
            art.width,
            art.height
        );
        match self.art_textures.get(key) {
            Some((t, tex)) if *t == tag => Some(tex.id()),
            _ => {
                let mut tex = None;
                widgets::upload_frame(ctx, &mut tex, key, art);
                let tex = tex?;
                let id = tex.id();
                self.art_textures.insert(key.to_string(), (tag, tex));
                Some(id)
            }
        }
    }

    fn now_playing_card(&mut self, ui: &mut egui::Ui, provider: MusicProvider) {
        let track = self.music.now_playing(&provider);
        let key = format!("art_{provider:?}");
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let Some(t) = track else {
                let msg = match provider {
                    MusicProvider::Spotify => match self.music.spotify_status() {
                        SpotifyStatus::Linked { .. } => "Nothing playing on Spotify.",
                        _ => "Spotify is not linked (see below).",
                    },
                    _ => "No media player is playing.",
                };
                ui.label(RichText::new(msg).weak());
                return;
            };
            let art = self.art_texture(ui.ctx(), &key, &t);
            ui.horizontal(|ui| {
                match art {
                    Some(id) => {
                        ui.add(egui::Image::new((id, vec2(72.0, 72.0))).corner_radius(4));
                    }
                    None => {
                        let (r, _) = ui.allocate_exact_size(vec2(72.0, 72.0), egui::Sense::hover());
                        ui.painter()
                            .rect_filled(r, 4.0, ui.visuals().faint_bg_color);
                        ui.painter().text(
                            r.center(),
                            egui::Align2::CENTER_CENTER,
                            "♪",
                            egui::FontId::proportional(28.0),
                            ui.visuals().weak_text_color(),
                        );
                    }
                }
                ui.vertical(|ui| {
                    ui.label(RichText::new(&t.title).strong().size(15.0));
                    ui.label(&t.artist);
                    if !t.album.is_empty() {
                        ui.label(RichText::new(&t.album).weak());
                    }
                    let pos = match t.length {
                        Some(len) => format!("{} / {}", fmt_pos(t.position), fmt_pos(len)),
                        None => fmt_pos(t.position),
                    };
                    ui.label(
                        RichText::new(format!(
                            "{} · {} · {pos}",
                            t.player,
                            if t.playing { "playing" } else { "paused" }
                        ))
                        .weak()
                        .small(),
                    );
                    if let Some(len) = t.length.filter(|l| !l.is_zero()) {
                        let frac = (t.position.as_secs_f32() / len.as_secs_f32()).clamp(0.0, 1.0);
                        ui.add(
                            egui::ProgressBar::new(frac)
                                .desired_height(4.0)
                                .desired_width(220.0),
                        );
                    }
                });
            });
            ui.horizontal(|ui| {
                for (label, cmd) in [
                    ("⏮", PlaybackCommand::Previous),
                    (
                        if t.playing { "⏸" } else { "▶" },
                        PlaybackCommand::PlayPause,
                    ),
                    ("⏭", PlaybackCommand::Next),
                ] {
                    if ui.button(RichText::new(label).size(16.0)).clicked() {
                        self.music_command(provider.clone(), cmd);
                    }
                }
            });
        });
    }

    /// Spotify account link UI (also used in Settings → Music).
    pub fn music_link_ui(&mut self, ui: &mut egui::Ui) {
        ui.heading("Link Spotify");
        let status = self.music.spotify_status();
        let (txt, color) = match &status {
            SpotifyStatus::NotLinked => ("Not linked".to_string(), ui.visuals().weak_text_color()),
            SpotifyStatus::Linking => (
                "Linking… finish the authorization in your browser".to_string(),
                theme::WARN,
            ),
            SpotifyStatus::Linked { account } => (format!("Linked as {account}"), theme::OK),
            SpotifyStatus::Error(e) => (format!("Error: {e}"), theme::DANGER),
        };
        ui.horizontal(|ui| {
            ui.label("Status:");
            ui.label(RichText::new(txt).color(color).strong());
        });
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label("Client ID");
            ui.add(
                egui::TextEdit::singleline(&mut self.music_client_id)
                    .desired_width(300.0)
                    .hint_text("from developer.spotify.com/dashboard"),
            );
        });
        ui.horizontal(|ui| {
            let linked = matches!(status, SpotifyStatus::Linked { .. });
            let can_link = !self.music_client_id.trim().is_empty();
            if ui
                .add_enabled(
                    can_link,
                    egui::Button::new(if linked {
                        "Re-link Spotify"
                    } else {
                        "Link Spotify"
                    }),
                )
                .clicked()
            {
                let id = self.music_client_id.trim().to_string();
                let music = self.music.clone();
                let tx = self.bg_tx.clone();
                // Binding the callback port may take a moment; keep the UI responsive.
                let _ = std::thread::Builder::new()
                    .name("spotify-link".into())
                    .spawn(move || match music.spotify_begin_link(&id) {
                        Ok(url) => {
                            if let Err(e) = open::that_detached(&url) {
                                let _ = tx.send((
                                    EventLevel::Warning,
                                    format!("Open this URL in your browser: {url} ({e})"),
                                ));
                            }
                        }
                        Err(e) => {
                            let _ =
                                tx.send((EventLevel::Error, format!("Spotify link failed: {e:#}")));
                        }
                    });
            }
            if ui
                .add_enabled(
                    linked || matches!(status, SpotifyStatus::Error(_)),
                    egui::Button::new("Unlink"),
                )
                .clicked()
            {
                self.music.spotify_unlink();
            }
        });
        ui.add_space(6.0);
        egui::CollapsingHeader::new("How to link Spotify").default_open(!matches!(status, SpotifyStatus::Linked { .. })).show(ui, |ui| {
            ui.label("1. Open the Spotify developer dashboard and create an app:");
            ui.hyperlink("https://developer.spotify.com/dashboard");
            ui.label("2. In the app settings, add this Redirect URI:");
            ui.horizontal(|ui| {
                ui.label(RichText::new(recorder_music::SPOTIFY_REDIRECT_URI).monospace().strong());
                if ui.small_button("Copy").clicked() {
                    ui.ctx().copy_text(recorder_music::SPOTIFY_REDIRECT_URI.to_string());
                }
            });
            ui.label("3. Tick \"Web API\", save, then copy the Client ID into the field above.");
            ui.label("4. Click \"Link Spotify\" and approve access in the browser window that opens.");
            ui.label(RichText::new("No client secret is needed (PKCE). The refresh token is stored in settings.json.").weak());
        });
        ui.add_space(6.0);
        ui.label(
            RichText::new("YouTube Music: play YouTube Music in your browser or desktop app; it appears under System media.")
                .weak(),
        );
    }
}
