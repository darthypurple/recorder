//! Music panel: now playing for Spotify and system media, playback
//! controls and the Spotify account link.

use egui::{vec2, RichText};
use recorder_core::{DeviceInfo, MusicProvider, SourceConfig, SourceId, SourceKind};
use recorder_music::{PlaybackCommand, SpotifyStatus, TrackInfo};

use super::{theme, widgets, RecorderApp};
use crate::engine::EventLevel;
use crate::persistence;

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
            if let Some(cmd) = playback_buttons(ui, t.playing) {
                self.music_command(provider.clone(), cmd);
            }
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

/// Prev / Play-Pause / Next as plain text buttons; returns the clicked command.
pub fn playback_buttons(ui: &mut egui::Ui, playing: bool) -> Option<PlaybackCommand> {
    let mut cmd = None;
    ui.horizontal_wrapped(|ui| {
        for (label, c) in [
            ("Prev", PlaybackCommand::Previous),
            (if playing { "Pause" } else { "Play" }, PlaybackCommand::PlayPause),
            ("Next", PlaybackCommand::Next),
        ] {
            if ui.button(label).clicked() {
                cmd = Some(c);
            }
        }
    });
    cmd
}

/// Words to look for in the audio-producing applications when capturing the
/// music player: derived from the player's name, then common players/browsers.
fn player_needles(provider: &MusicProvider, player: Option<&str>) -> Vec<String> {
    const SKIP: &[&str] = &[
        "org", "mpris", "mediaplayer2", "instance", "mozilla", "google", "desktop", "app", "the",
        "media", "player", "music", "web", "browser",
    ];
    let mut out: Vec<String> = Vec::new();
    fn add(out: &mut Vec<String>, s: &str) {
        let s = s.to_lowercase();
        if !s.is_empty() && !out.contains(&s) {
            out.push(s);
        }
    }
    if matches!(provider, MusicProvider::Spotify) {
        add(&mut out, "spotify");
    }
    if let MusicProvider::MprisPlayer { player } = provider {
        add(&mut out, player.trim());
    }
    if let Some(p) = player {
        let lower = p.to_lowercase();
        for word in lower.split(|c: char| !c.is_alphanumeric()) {
            let word = word.trim_end_matches(|c: char| c.is_ascii_digit());
            if word.len() >= 3 && !SKIP.contains(&word) {
                add(&mut out, word);
            }
        }
        if lower.contains("youtube") {
            for b in ["chrome", "chromium", "firefox", "brave", "edge"] {
                add(&mut out, b);
            }
        }
    }
    if out.is_empty() {
        for n in ["spotify", "youtube", "chrome", "chromium", "firefox"] {
            add(&mut out, n);
        }
    }
    out
}

impl RecorderApp {
    /// Global "Music" Application Audio source, if one exists.
    fn music_audio_source(&self) -> Option<SourceId> {
        self.collection
            .sources
            .iter()
            .filter(|s| matches!(s.kind, SourceKind::ApplicationAudio { .. }))
            .find(|s| s.name.starts_with("Music"))
            .or_else(|| {
                self.collection
                    .sources
                    .iter()
                    .find(|s| matches!(s.kind, SourceKind::ApplicationAudio { .. }))
            })
            .map(|s| s.id)
    }

    /// Look for the music player among the audio-producing applications on a
    /// worker thread (enumeration can take a moment); the dock picks it up.
    fn begin_add_music_track(&mut self, needles: Vec<String>) {
        if self.music_app_search.is_some() {
            return;
        }
        let (tx, rx) = crossbeam_channel::bounded(1);
        let spawned = std::thread::Builder::new()
            .name("find-music-app".into())
            .spawn(move || {
                let found = needles
                    .iter()
                    .find_map(|n| recorder_audio::find_application(n));
                let _ = tx.send(found);
            });
        if spawned.is_ok() {
            self.music_app_search = Some(rx);
        }
    }

    fn poll_music_app_search(&mut self) {
        let Some(rx) = &self.music_app_search else { return };
        let found = match rx.try_recv() {
            Ok(found) => found,
            Err(crossbeam_channel::TryRecvError::Empty) => return,
            Err(crossbeam_channel::TryRecvError::Disconnected) => None,
        };
        self.music_app_search = None;
        self.add_music_audio_source(found);
    }

    /// Adds a global (not in any scene, so always live) Application Audio
    /// source named "Music" with its own mixer channel.
    fn add_music_audio_source(&mut self, app: Option<DeviceInfo>) {
        let cfg = SourceConfig {
            id: SourceId::new(),
            name: self.unique_source_name("Music"),
            kind: SourceKind::ApplicationAudio {
                app: app.as_ref().map(|a| a.id.clone()),
            },
        };
        let id = cfg.id;
        let name = cfg.name.clone();
        self.collection.sources.push(cfg);
        persistence::ensure_mixer_channels(&mut self.collection);
        match app {
            Some(a) => self.toast(
                EventLevel::Info,
                format!("Added '{name}': captures {} on its own audio track", a.name),
            ),
            None => {
                self.toast(
                    EventLevel::Info,
                    "Music player not found among apps playing audio: pick it in the list",
                );
                self.open_properties(id, true);
            }
        }
    }

    fn add_now_playing_overlay(&mut self, provider: MusicProvider) {
        let base = (self.settings.video.base_width, self.settings.video.base_height);
        let Some(mut kind) = super::sources::default_kinds(base)
            .into_iter()
            .find(|k| matches!(k, SourceKind::NowPlaying { .. }))
        else {
            return;
        };
        if let SourceKind::NowPlaying { provider: p, .. } = &mut kind {
            *p = provider;
        }
        let cfg = SourceConfig {
            id: SourceId::new(),
            name: self.unique_source_name(kind.type_name()),
            kind,
        };
        let id = cfg.id;
        self.collection.sources.push(cfg);
        self.add_item_for_source(id);
        // add_item_for_source fits new items to the canvas; an overlay keeps its own size.
        if let Some(item) = self.selected_item {
            self.pending_fit.remove(&item);
        }
        self.toast(
            EventLevel::Info,
            "Added Now Playing overlay (double-click it in Sources to style it)",
        );
    }

    /// Music dock (next to Sources): now playing, playback controls and
    /// shortcuts for the music audio track and the overlay.
    pub fn music_dock(&mut self, ui: &mut egui::Ui) {
        self.poll_music_app_search();
        if self.music_app_search.is_some() {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
        }
        egui::ScrollArea::vertical()
            .id_salt("music_dock_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let p = &mut self.music_dock_provider;
                    if ui
                        .selectable_label(!matches!(p, MusicProvider::Spotify), "System media")
                        .on_hover_text("Any player that publishes media info (YouTube Music in a browser, Spotify app, VLC, ...)")
                        .clicked()
                    {
                        *p = MusicProvider::Mpris;
                    }
                    if ui
                        .selectable_label(matches!(p, MusicProvider::Spotify), "Spotify")
                        .on_hover_text("Linked Spotify account")
                        .clicked()
                    {
                        *p = MusicProvider::Spotify;
                    }
                });
                let provider = self.music_dock_provider.clone();
                let track = self.music.now_playing(&provider);
                let key = format!("dock_art_{provider:?}");
                match &track {
                    Some(t) => {
                        let art = self.art_texture(ui.ctx(), &key, t);
                        ui.horizontal(|ui| {
                            let size = vec2(44.0, 44.0);
                            match art {
                                Some(id) => {
                                    ui.add(egui::Image::new((id, size)).corner_radius(3));
                                }
                                None => {
                                    let (r, _) = ui.allocate_exact_size(size, egui::Sense::hover());
                                    ui.painter().rect_filled(r, 3.0, ui.visuals().faint_bg_color);
                                }
                            }
                            ui.vertical(|ui| {
                                ui.add(
                                    egui::Label::new(RichText::new(&t.title).strong()).truncate(),
                                );
                                ui.add(egui::Label::new(&t.artist).truncate());
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(format!(
                                            "{} · {}",
                                            t.player,
                                            if t.playing { "playing" } else { "paused" }
                                        ))
                                        .weak()
                                        .small(),
                                    )
                                    .truncate(),
                                );
                            });
                        });
                    }
                    None => {
                        let msg = match provider {
                            MusicProvider::Spotify => match self.music.spotify_status() {
                                SpotifyStatus::Linked { .. } => "Nothing playing on Spotify.",
                                _ => "Spotify is not linked: click Spotify... below.",
                            },
                            _ => "No media player is playing.",
                        };
                        ui.label(RichText::new(msg).weak());
                    }
                }
                if let Some(cmd) = playback_buttons(ui, track.as_ref().is_some_and(|t| t.playing)) {
                    self.music_command(provider.clone(), cmd);
                }
                ui.separator();

                // Music audio track.
                match self.music_audio_source() {
                    Some(id) => {
                        let name = self
                            .collection
                            .source(id)
                            .map(|s| s.name.clone())
                            .unwrap_or_default();
                        let track_no = self
                            .audio_track_numbers()
                            .and_then(|m| m.get(&id).copied());
                        let txt = match track_no {
                            Some(n) => format!("'{name}' records to track {n}"),
                            None => format!("Music audio: '{name}'"),
                        };
                        ui.add(egui::Label::new(RichText::new(txt).small()).truncate());
                        if ui
                            .button("Music audio settings")
                            .on_hover_text("Choose which application's sound is the music track")
                            .clicked()
                        {
                            self.open_properties(id, false);
                        }
                    }
                    None => {
                        let searching = self.music_app_search.is_some();
                        let label = if searching { "Looking for player..." } else { "Add music audio track" };
                        if ui
                            .add_enabled(!searching, egui::Button::new(label))
                            .on_hover_text(
                                "Capture only the music player's sound as its own source, so the \
                                 recording gets a separate music track you can edit",
                            )
                            .clicked()
                        {
                            let needles = player_needles(
                                &provider,
                                track.as_ref().map(|t| t.player.as_str()),
                            );
                            self.begin_add_music_track(needles);
                        }
                    }
                }
                if ui
                    .button("Add Now Playing overlay")
                    .on_hover_text("Show the current song in the current scene")
                    .clicked()
                {
                    self.add_now_playing_overlay(provider.clone());
                }
                if ui
                    .button("Spotify...")
                    .on_hover_text("Link your Spotify account and see both players")
                    .clicked()
                {
                    self.show_music = true;
                }
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn needles_from_player_names() {
        let n = player_needles(&MusicProvider::Mpris, Some("Mozilla Firefox"));
        assert_eq!(n, vec!["firefox"]);
        let n = player_needles(&MusicProvider::Mpris, Some("chromium.instance12345"));
        assert_eq!(n, vec!["chromium"]);
        let n = player_needles(&MusicProvider::Spotify, Some("Spotify"));
        assert_eq!(n, vec!["spotify"]);
        let n = player_needles(&MusicProvider::Mpris, Some("YouTube Music"));
        assert_eq!(n[0], "youtube");
        assert!(n.contains(&"chrome".to_string()));
        assert!(!player_needles(&MusicProvider::Mpris, None).is_empty());
    }
}
