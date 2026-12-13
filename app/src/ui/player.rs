//! Now-playing bar along the bottom of the main screen: cover, title and
//! artist on the left; shuffle, previous, play/pause, next and repeat with a
//! seekable progress bar in the middle; player volume on the right.
//! Prefers linked Spotify, then the Spotify app's media session, then any
//! other player that publishes media info.

use std::time::{Duration, Instant};

use egui::{pos2, vec2, Align2, Color32, FontId, Pos2, Rect, Sense, Shape, Stroke};
use recorder_core::MusicProvider;
use recorder_music::{PlaybackCommand, Repeat, SpotifyStatus, TrackInfo};

use super::{theme, RecorderApp};

pub const BAR_H: f32 = 78.0;
/// How long a clicked shuffle/repeat state is shown before the player's own
/// report (polled about once a second) takes over again.
const OPTIMISTIC: Duration = Duration::from_millis(2500);

/// Bar state kept between frames.
#[derive(Default)]
pub struct PlayerState {
    /// Progress (0..1) while the seek bar is being dragged.
    seek: Option<f32>,
    /// Volume (0..1) while the volume bar is being dragged, and when last sent.
    volume: Option<f32>,
    volume_sent: Option<Instant>,
    /// Volume to go back to when un-muting.
    unmute_to: Option<f32>,
    shuffle: Option<(bool, Instant)>,
    repeat: Option<(Repeat, Instant)>,
}

fn fmt_time(d: Duration) -> String {
    let s = d.as_secs();
    format!("{}:{:02}", s / 60, s % 60)
}

fn recent<T: Copy>(v: Option<(T, Instant)>) -> Option<T> {
    v.filter(|(_, t)| t.elapsed() < OPTIMISTIC).map(|(v, _)| v)
}

/// A round hover-highlighted hit area; returns its response.
fn hit(ui: &mut egui::Ui, id: &str, c: Pos2, r: f32) -> egui::Response {
    let rect = Rect::from_center_size(c, vec2(r * 2.0, r * 2.0));
    let resp = ui.interact(rect, ui.scope_id().with(id), Sense::click());
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn icon_color(resp: &egui::Response, active: bool) -> Color32 {
    if active {
        theme::accent().gamma_multiply(1.5)
    } else if resp.hovered() {
        Color32::WHITE
    } else {
        Color32::from_gray(205)
    }
}

fn tri(p: &egui::Painter, pts: [Pos2; 3], c: Color32) {
    p.add(Shape::convex_polygon(pts.to_vec(), c, Stroke::NONE));
}

fn draw_skip(p: &egui::Painter, c: Pos2, forward: bool, col: Color32) {
    let s = if forward { 1.0 } else { -1.0 };
    tri(
        p,
        [c + vec2(-6.0 * s, -7.0), c + vec2(5.0 * s, 0.0), c + vec2(-6.0 * s, 7.0)],
        col,
    );
    let x = c.x + 6.5 * s;
    p.line_segment([pos2(x, c.y - 7.0), pos2(x, c.y + 7.0)], Stroke::new(2.2, col));
}

fn draw_shuffle(p: &egui::Painter, c: Pos2, col: Color32) {
    let st = Stroke::new(1.8, col);
    p.line_segment([c + vec2(-9.0, -5.0), c + vec2(6.0, 5.0)], st);
    p.line_segment([c + vec2(-9.0, 5.0), c + vec2(6.0, -5.0)], st);
    for dy in [-5.0, 5.0] {
        tri(p, [c + vec2(5.0, dy - 3.5), c + vec2(10.0, dy), c + vec2(5.0, dy + 3.5)], col);
    }
}

fn draw_repeat(p: &egui::Painter, c: Pos2, col: Color32, one: bool) {
    let r = Rect::from_center_size(c, vec2(17.0, 11.0));
    p.rect_stroke(r, 4, Stroke::new(1.8, col), egui::StrokeKind::Middle);
    // Arrowhead on the top edge, pointing right.
    let a = pos2(r.center().x + 2.0, r.top());
    tri(p, [a + vec2(-1.0, -4.0), a + vec2(4.0, 0.0), a + vec2(-1.0, 4.0)], col);
    if one {
        let b = c + vec2(9.0, -8.0);
        p.circle_filled(b, 5.5, theme::palette().deep);
        p.text(b, Align2::CENTER_CENTER, "1", FontId::proportional(9.0), col);
    }
}

fn draw_speaker(p: &egui::Painter, c: Pos2, col: Color32, level: f32) {
    p.add(Shape::convex_polygon(
        vec![
            c + vec2(-8.0, -3.0),
            c + vec2(-4.0, -3.0),
            c + vec2(1.0, -7.5),
            c + vec2(1.0, 7.5),
            c + vec2(-4.0, 3.0),
            c + vec2(-8.0, 3.0),
        ],
        col,
        Stroke::NONE,
    ));
    let st = Stroke::new(1.6, col);
    if level <= 0.0 {
        p.line_segment([c + vec2(4.0, -4.0), c + vec2(10.0, 4.0)], st);
        p.line_segment([c + vec2(4.0, 4.0), c + vec2(10.0, -4.0)], st);
        return;
    }
    let arcs = if level > 0.5 { 2 } else { 1 };
    for i in 0..arcs {
        let radius = 5.0 + 4.0 * i as f32;
        let pts: Vec<Pos2> = (0..=8)
            .map(|k| {
                let a = -0.9 + 1.8 * k as f32 / 8.0;
                c + vec2(1.5 + radius * a.cos(), radius * a.sin())
            })
            .collect();
        p.add(Shape::line(pts, st));
    }
}

/// A thin horizontal bar (progress or volume) that can be clicked or dragged.
/// Returns the new fraction while dragging/clicked, and whether the drag ended.
fn bar(ui: &mut egui::Ui, id: &str, rect: Rect, frac: f32) -> (Option<f32>, bool) {
    let resp = ui
        .interact(rect.expand2(vec2(0.0, 8.0)), ui.scope_id().with(id), Sense::click_and_drag())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    let active = resp.hovered() || resp.dragged();
    let mut value = None;
    if resp.dragged() || resp.clicked() || resp.drag_stopped() {
        if let Some(pos) = resp.interact_pointer_pos() {
            value = Some(((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0));
        }
    }
    let f = value.unwrap_or(frac).clamp(0.0, 1.0);
    let p = ui.painter();
    let track = Rect::from_center_size(rect.center(), vec2(rect.width(), 4.0));
    p.rect_filled(track, 2, Color32::from_white_alpha(60));
    let filled = Rect::from_min_max(track.min, pos2(track.left() + track.width() * f, track.bottom()));
    p.rect_filled(filled, 2, if active { theme::accent().gamma_multiply(1.5) } else { Color32::WHITE });
    if active {
        p.circle_filled(pos2(filled.right(), track.center().y), 6.0, Color32::WHITE);
    }
    (value, resp.drag_stopped() || resp.clicked())
}

impl RecorderApp {
    /// What the bar shows: linked Spotify first, then the Spotify app's media
    /// session, then any player.
    pub fn bar_track(&self) -> Option<(MusicProvider, TrackInfo)> {
        if matches!(self.music.spotify_status(), SpotifyStatus::Linked { .. }) {
            if let Some(t) = self.music.now_playing(&MusicProvider::Spotify) {
                return Some((MusicProvider::Spotify, t));
            }
        }
        let spotify_app = MusicProvider::MprisPlayer { player: "Spotify".into() };
        [spotify_app, MusicProvider::Mpris]
            .into_iter()
            .find_map(|p| self.music.now_playing(&p).filter(|t| !t.title.is_empty()).map(|t| (p, t)))
    }

    pub fn player_bar(&mut self, ui: &mut egui::Ui, provider: MusicProvider, t: TrackInfo) {
        let rect = ui.max_rect();
        let ctx = ui.ctx().clone();
        ctx.request_repaint_after(Duration::from_millis(250));
        {
            let p = ui.painter();
            p.rect_filled(rect, 0, theme::deep_alpha(240));
            p.hline(rect.x_range(), rect.top() + 0.5, Stroke::new(1.0, theme::palette().line));
        }

        // Left: cover, title, artist, player.
        let art_rect = Rect::from_min_size(pos2(rect.left() + 14.0, rect.center().y - 27.0), vec2(54.0, 54.0));
        match self.art_texture(&ctx, "art_bar", &t) {
            Some(id) => {
                ui.painter().add(
                    egui::epaint::RectShape::filled(art_rect, 6, Color32::WHITE)
                        .with_texture(id, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0))),
                );
            }
            None => {
                let p = ui.painter();
                p.rect_filled(art_rect, 6, theme::palette().mid);
                p.text(art_rect.center(), Align2::CENTER_CENTER, "♪", FontId::proportional(24.0), Color32::from_gray(210));
            }
        }
        let center_x = rect.center().x;
        let text_x = art_rect.right() + 12.0;
        let text_w = (center_x - 150.0 - text_x).max(60.0);
        let line = |text: &str, size: f32, color: Color32, y: f32| {
            let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), FontId::proportional(size), color);
            job.wrap = egui::text::TextWrapping::truncate_at_width(text_w);
            let g = ui.painter().layout_job(job);
            ui.painter().galley(pos2(text_x, y), g, color);
        };
        line(&t.title, 14.5, Color32::WHITE, rect.center().y - 24.0);
        line(&t.artist, 12.5, Color32::from_gray(210), rect.center().y - 4.0);
        line(&t.player, 11.0, theme::accent().gamma_multiply(1.6), rect.center().y + 13.0);

        // Middle: transport buttons.
        let row_y = rect.top() + 27.0;
        let shuffle = recent(self.simple.player.shuffle).or(t.shuffle);
        let repeat = recent(self.simple.player.repeat).or(t.repeat);
        let mut cmds: Vec<PlaybackCommand> = Vec::new();

        if let Some(on) = shuffle {
            let c = pos2(center_x - 96.0, row_y);
            let r = hit(ui, "shuffle", c, 15.0).on_hover_text(if on { "Shuffle: on" } else { "Shuffle: off" });
            let col = icon_color(&r, on);
            draw_shuffle(ui.painter(), c, col);
            if on {
                ui.painter().circle_filled(c + vec2(0.0, 12.0), 2.0, col);
            }
            if r.clicked() {
                self.simple.player.shuffle = Some((!on, Instant::now()));
                cmds.push(PlaybackCommand::SetShuffle(!on));
            }
        }
        let c = pos2(center_x - 48.0, row_y);
        let r = hit(ui, "prev", c, 15.0).on_hover_text("Previous");
        draw_skip(ui.painter(), c, false, icon_color(&r, false));
        if r.clicked() {
            cmds.push(PlaybackCommand::Previous);
        }
        let c = pos2(center_x, row_y);
        let r = hit(ui, "play", c, 18.0).on_hover_text(if t.playing { "Pause" } else { "Play" });
        {
            let p = ui.painter();
            let rad = if r.hovered() { 18.5 } else { 17.0 };
            p.circle_filled(c, rad, Color32::WHITE);
            let ink = theme::palette().deep;
            if t.playing {
                for dx in [-4.0, 4.0] {
                    p.rect_filled(Rect::from_center_size(c + vec2(dx, 0.0), vec2(4.0, 13.0)), 1, ink);
                }
            } else {
                tri(p, [c + vec2(-4.5, -7.5), c + vec2(8.0, 0.0), c + vec2(-4.5, 7.5)], ink);
            }
        }
        if r.clicked() {
            cmds.push(PlaybackCommand::PlayPause);
        }
        let c = pos2(center_x + 48.0, row_y);
        let r = hit(ui, "next", c, 15.0).on_hover_text("Next");
        draw_skip(ui.painter(), c, true, icon_color(&r, false));
        if r.clicked() {
            cmds.push(PlaybackCommand::Next);
        }
        if let Some(mode) = repeat {
            let c = pos2(center_x + 96.0, row_y);
            let tip = match mode {
                Repeat::Off => "Repeat: off",
                Repeat::All => "Repeat: all",
                Repeat::One => "Repeat: this song",
            };
            let r = hit(ui, "repeat", c, 15.0).on_hover_text(tip);
            let col = icon_color(&r, mode != Repeat::Off);
            draw_repeat(ui.painter(), c, col, mode == Repeat::One);
            if mode != Repeat::Off {
                ui.painter().circle_filled(c + vec2(0.0, 12.0), 2.0, col);
            }
            if r.clicked() {
                let next = mode.next();
                self.simple.player.repeat = Some((next, Instant::now()));
                cmds.push(PlaybackCommand::SetRepeat(next));
            }
        }

        // Middle: progress with times either side.
        if let Some(len) = t.length.filter(|l| !l.is_zero()) {
            let w = (rect.width() * 0.36).clamp(180.0, 560.0);
            let y = rect.top() + 58.0;
            let bar_rect = Rect::from_center_size(pos2(center_x, y), vec2(w, 12.0));
            let played = (t.position.as_secs_f32() / len.as_secs_f32()).clamp(0.0, 1.0);
            let shown = self.simple.player.seek.unwrap_or(played);
            let (v, done) = bar(ui, "seek", bar_rect, shown);
            if let Some(v) = v {
                self.simple.player.seek = Some(v);
            }
            if done {
                if let Some(v) = self.simple.player.seek.take() {
                    cmds.push(PlaybackCommand::Seek(len.mul_f32(v)));
                }
            }
            let pos = len.mul_f32(self.simple.player.seek.unwrap_or(played));
            let p = ui.painter();
            let font = FontId::proportional(11.5);
            let col = Color32::from_gray(215);
            p.text(pos2(bar_rect.left() - 10.0, y), Align2::RIGHT_CENTER, fmt_time(pos), font.clone(), col);
            p.text(pos2(bar_rect.right() + 10.0, y), Align2::LEFT_CENTER, fmt_time(len), font, col);
        }

        // Right: player volume.
        if let Some(reported) = t.volume {
            let vol = self.simple.player.volume.unwrap_or(reported);
            let bar_rect = Rect::from_min_size(pos2(rect.right() - 128.0, rect.center().y - 6.0), vec2(108.0, 12.0));
            let c = pos2(bar_rect.left() - 22.0, rect.center().y);
            let r = hit(ui, "mute", c, 14.0).on_hover_text(if vol > 0.0 { "Mute" } else { "Unmute" });
            draw_speaker(ui.painter(), c, icon_color(&r, false), vol);
            let mut send = None;
            if r.clicked() {
                if vol > 0.0 {
                    self.simple.player.unmute_to = Some(vol);
                    send = Some(0.0);
                } else {
                    send = Some(self.simple.player.unmute_to.take().unwrap_or(0.5));
                }
                self.simple.player.volume = send;
            }
            let (v, done) = bar(ui, "volume", bar_rect, vol);
            if let Some(v) = v {
                self.simple.player.volume = Some(v);
                let due = self.simple.player.volume_sent.is_none_or(|t| t.elapsed() > Duration::from_millis(150));
                if due || done {
                    send = Some(v);
                }
            }
            if let Some(v) = send {
                self.simple.player.volume_sent = Some(Instant::now());
                cmds.push(PlaybackCommand::SetVolume((v * 100.0).round() as u8));
            }
            // Let the player's report take over once it has caught up.
            if !r.clicked()
                && v.is_none()
                && self.simple.player.volume_sent.is_some_and(|t| t.elapsed() > OPTIMISTIC)
            {
                self.simple.player.volume = None;
            }
        }

        for cmd in cmds {
            self.music_command(provider.clone(), cmd);
        }
    }
}
