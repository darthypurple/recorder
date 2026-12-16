//! Minimal main screen (the default). A slim nav rail on the left switches
//! between the Record page (logo, preview, audio pickers, volume faders,
//! Instant Replay and the record button) and the Clips library; a status
//! strip runs along the bottom. View → Advanced Layout switches back to the
//! scenes / sources / mixer docks.

use std::time::{Duration, Instant};

use egui::{pos2, vec2, Color32, FontId, Rect, RichText, Sense, Stroke};
use recorder_core::{SourceId, SourceKind};

use super::clips;
use super::status::fmt_duration;
use super::widgets::device_combo;
use super::{theme, RecorderApp};
use crate::engine::Command;

const RAIL_W: f32 = 76.0;
const STRIP_H: f32 = 28.0;
const REPLAY_LENGTHS: [u32; 5] = [15, 30, 60, 120, 300];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Page {
    #[default]
    Record,
    Clips,
    Performance,
}

/// State for the minimal screen that lives only while the app runs.
#[derive(Default)]
pub struct SimpleState {
    pub page: Page,
    /// Record page boxes can be moved and resized.
    pub edit_layout: bool,
    pub clips: clips::ClipsLib,
    pub perf: super::perf::Perf,
    pub backdrop: super::backdrop::Backdrop,
    pub player: super::player::PlayerState,
    /// Free space on the recordings drive, refreshed every few seconds.
    disk: Option<(Instant, Option<u64>)>,
}

/// "30 s", "2 min".
fn len_label(secs: u32) -> String {
    if secs >= 60 && secs.is_multiple_of(60) {
        format!("{} min", secs / 60)
    } else {
        format!("{secs} s")
    }
}

/// Bytes free on the drive holding `dir` (or its nearest existing parent).
#[cfg(windows)]
fn disk_free(dir: &std::path::Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let mut p = dir;
    while !p.exists() {
        p = p.parent()?;
    }
    let wide: Vec<u16> = p.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut free = 0u64;
    // SAFETY: `wide` is NUL-terminated and outlives the call; the other
    // out-pointers may be null.
    let ok = unsafe {
        GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut())
    };
    (ok != 0).then_some(free)
}

#[cfg(not(windows))]
fn disk_free(_: &std::path::Path) -> Option<u64> {
    None
}

#[derive(Clone, Copy)]
enum Icon {
    Record,
    Clips,
    Performance,
    Settings,
}

/// One nav rail entry: a drawn icon over a small label.
fn rail_item(ui: &mut egui::Ui, icon: Icon, label: &str, selected: bool, dot: Option<Color32>) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(RAIL_W - 14.0, 58.0), Sense::click());
    let p = ui.painter();
    let hovered = resp.hovered();
    if selected {
        p.rect_filled(rect, 8, Color32::from_white_alpha(16));
        let bar = Rect::from_min_size(pos2(rect.left() - 7.0, rect.top() + 14.0), vec2(3.0, 30.0));
        p.rect_filled(bar, 2, theme::accent());
    } else if hovered {
        p.rect_filled(rect, 8, Color32::from_white_alpha(8));
    }
    let col = if selected {
        Color32::WHITE
    } else if hovered {
        Color32::from_gray(220)
    } else {
        Color32::from_gray(205)
    };
    let c = pos2(rect.center().x, rect.top() + 22.0);
    match icon {
        Icon::Record => {
            p.circle_stroke(c, 9.0, Stroke::new(1.6, col));
            p.circle_filled(c, 5.0, if selected { theme::DANGER } else { col });
        }
        Icon::Clips => {
            for (dx, dy) in [(-5.0, -5.0), (5.0, -5.0), (-5.0, 5.0), (5.0, 5.0)] {
                p.rect_filled(Rect::from_center_size(c + vec2(dx, dy), vec2(8.0, 8.0)), 2, col);
            }
        }
        Icon::Performance => {
            // A small bar chart.
            for (dx, h) in [(-6.0, 8.0), (0.0, 16.0), (6.0, 11.0)] {
                let bar = Rect::from_min_max(pos2(c.x + dx - 2.0, c.y + 8.0 - h), pos2(c.x + dx + 2.0, c.y + 8.0));
                p.rect_filled(bar, 1, col);
            }
        }
        Icon::Settings => {
            p.text(c, egui::Align2::CENTER_CENTER, "⚙", FontId::proportional(19.0), col);
        }
    }
    if let Some(d) = dot {
        p.circle_filled(c + vec2(12.0, -9.0), 4.0, d);
    }
    p.text(
        pos2(rect.center().x, rect.bottom() - 12.0),
        egui::Align2::CENTER_CENTER,
        label,
        FontId::proportional(11.5),
        col,
    );
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Small on/off switch.
fn toggle_switch(ui: &mut egui::Ui, on: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(40.0, 22.0), Sense::click());
    let t = ui.ctx().animate_bool_responsive(resp.id, on);
    let bg = if on { theme::accent() } else { Color32::from_gray(60) };
    ui.painter().rect_filled(rect, 11, bg);
    let x = egui::lerp((rect.left() + 11.0)..=(rect.right() - 11.0), t);
    ui.painter().circle_filled(pos2(x, rect.center().y), 8.0, Color32::WHITE);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Lays out a row of roughly `width` pixels centred in the available space.
fn centered_row(ui: &mut egui::Ui, width: f32, add: impl FnOnce(&mut egui::Ui)) {
    ui.horizontal(|ui| {
        ui.add_space(((ui.available_width() - width) / 2.0).max(0.0));
        add(ui);
    });
}

const ADVANCED: &str = "layout_advanced";
const MIN_DB: f32 = -60.0;
const MAX_DB: f32 = 26.0;

/// Whether the advanced (dock) layout is on; remembered between runs.
pub fn advanced(ctx: &egui::Context) -> bool {
    ctx.data_mut(|d| {
        d.get_persisted::<bool>(egui::Id::unique(ADVANCED))
            .unwrap_or(false)
    })
}

pub fn set_advanced(ctx: &egui::Context, on: bool) {
    ctx.data_mut(|d| d.insert_persisted(egui::Id::unique(ADVANCED), on));
}

/// The white "H" mark (the app icon's letter, without its tile), fitted
/// inside `rect`, with a soft shadow so it reads on bright backgrounds too.
fn logo_in(ui: &mut egui::Ui, rect: Rect) {
    const PNG: &[u8] = include_bytes!("../../assets/brand/hug-h-mark.png");
    let ctx = ui.ctx().clone();
    let id = egui::Id::unique("hug_ui_logo_texture");
    let tex = ctx.data_mut(|d| d.get_temp::<Option<egui::TextureHandle>>(id)).unwrap_or_else(|| {
        let tex = image::load_from_memory(PNG).ok().map(|img| {
            let img = img.to_rgba8();
            let size = [img.width() as usize, img.height() as usize];
            ctx.load_texture(
                "hug_ui_logo",
                egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw()),
                egui::TextureOptions {
                    mipmap_mode: Some(egui::TextureFilter::Linear),
                    ..egui::TextureOptions::LINEAR
                },
            )
        });
        ctx.data_mut(|d| d.insert_temp(id, tex.clone()));
        tex
    });
    let p = ui.painter();
    let Some(tex) = tex else {
        p.text(rect.center(), egui::Align2::CENTER_CENTER, "H", FontId::proportional(32.0), Color32::WHITE);
        return;
    };
    let img = tex.resolution_vec2();
    let scale = (rect.width() / img.x).min(rect.height() / img.y);
    let r = Rect::from_center_size(rect.center(), img * scale);
    let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
    p.image(tex.id(), r.translate(vec2(2.0, 3.0)), uv, Color32::from_black_alpha(110));
    p.image(tex.id(), r, uv, Color32::WHITE);
}

thread_local! {
    /// Set while drawing inside a Record-page box, which paints its own
    /// background: cards then skip theirs.
    static BARE_GROUPS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn group(ui: &mut egui::Ui, width: f32, title: &str, add: impl FnOnce(&mut egui::Ui)) {
    if BARE_GROUPS.get() {
        ui.set_width(width);
        ui.vertical_centered(|ui| {
            ui.label(RichText::new(title).strong());
            ui.add_space(4.0);
            add(ui);
        });
        return;
    }
    egui::Frame::new()
        .fill(theme::glass())
        .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
        .corner_radius(10)
        .inner_margin(12)
        .show(ui, |ui| {
            ui.set_width(width - 24.0);
            ui.vertical_centered(|ui| {
                ui.label(RichText::new(title).strong());
                ui.add_space(4.0);
                add(ui);
            });
        });
}

impl RecorderApp {
    /// First audio source in the mixer that is a microphone (`input`) or
    /// desktop audio (`!input`).
    fn simple_audio_source(&self, input: bool) -> Option<SourceId> {
        self.collection.mixer.iter().map(|m| m.source).find(|id| {
            matches!(
                (self.collection.source(*id).map(|s| &s.kind), input),
                (Some(SourceKind::AudioInput { .. }), true)
                    | (Some(SourceKind::AudioOutput { .. }), false)
            )
        })
    }

    fn simple_device(&mut self, ui: &mut egui::Ui, label: &str, id: Option<SourceId>) {
        ui.label(label);
        let Some(id) = id else {
            ui.label(RichText::new("No source yet (View → Advanced Layout)").weak());
            return;
        };
        let devices = self.devices.get();
        let Some(src) = self.collection.source_mut(id) else {
            return;
        };
        let salt = format!("simple_dev_{label}");
        match &mut src.kind {
            SourceKind::AudioInput { device } => {
                device_combo(ui, &salt, device, &devices.inputs, "Default input");
            }
            SourceKind::AudioOutput { device } => {
                device_combo(
                    ui,
                    &salt,
                    device,
                    &devices.outputs,
                    "Default output (desktop audio)",
                );
            }
            _ => {}
        }
    }

    /// A vertical volume fader with its value, plus mute and "hear it"
    /// toggles, for one mixer channel.
    fn simple_volume(&mut self, ui: &mut egui::Ui, label: &str, id: Option<SourceId>) {
        ui.vertical_centered(|ui| {
            ui.label(RichText::new(label).strong());
            let chan = id.and_then(|id| self.collection.mixer.iter_mut().find(|m| m.source == id));
            let Some(chan) = chan else {
                ui.label(RichText::new("No source").weak());
                return;
            };
            let mut vol = if chan.volume_db.is_finite() {
                chan.volume_db
            } else {
                MIN_DB
            }
            .clamp(MIN_DB, MAX_DB);
            ui.add_space(4.0);
            ui.spacing_mut().slider_width = 150.0;
            // A vertical slider hugs the left edge; pad it to the column centre.
            let thumb = ui.spacing().interact_size.y;
            let s = ui
                .horizontal(|ui| {
                    ui.add_space(((ui.available_width() - thumb) / 2.0).max(0.0));
                    ui.add(
                        egui::Slider::new(&mut vol, MIN_DB..=MAX_DB)
                            .vertical()
                            .show_value(false),
                    )
                })
                .inner
                .on_hover_text("Double-click to reset to 0 dB");
            if s.double_clicked() {
                vol = 0.0;
            }
            if s.changed() || s.double_clicked() {
                chan.volume_db = if vol <= MIN_DB {
                    f32::NEG_INFINITY
                } else {
                    vol
                };
            }
            let value = if vol <= MIN_DB {
                "-inf dB".to_string()
            } else {
                format!("{vol:.0} dB")
            };
            ui.label(RichText::new(value).weak());
            ui.add_space(4.0);
            ui.checkbox(&mut chan.muted, "Mute");
            ui.checkbox(&mut chan.monitor, "Hear it")
                .on_hover_text("Play this audio on your monitoring device");
        });
    }

    /// If the scene has video items but all of them are hidden, the preview
    /// (and recording) is black: say so and offer to show them again.
    fn simple_hidden_notice(&mut self, ui: &mut egui::Ui) {
        let Some(scene) = self.current_scene() else {
            return;
        };
        let video: Vec<(recorder_core::ItemId, bool)> = scene
            .items
            .iter()
            .filter(|i| {
                self.collection
                    .source(i.source)
                    .is_some_and(|s| s.kind.has_video())
            })
            .map(|i| (i.id, i.visible))
            .collect();
        if video.is_empty() || video.iter().any(|(_, visible)| *visible) {
            return;
        }
        ui.add_space(6.0);
        ui.label(RichText::new("Your screen capture is hidden, so nothing is shown or recorded.").color(theme::WARN));
        if ui.button("Show it").clicked() {
            if let Some(scene) = self.current_scene_mut() {
                for item in &mut scene.items {
                    if video.iter().any(|(id, _)| *id == item.id) {
                        item.visible = true;
                    }
                }
            }
        }
    }

    pub fn simple_screen(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let full = ui.max_rect();
        let painter = ui.painter().clone();
        self.paint_background(&ctx, &painter, full);
        let rail = Rect::from_min_max(full.min, pos2(full.left() + RAIL_W, full.bottom()));
        let strip = Rect::from_min_max(pos2(rail.right(), full.bottom() - STRIP_H), full.max);
        // Now-playing bar above the strip while some player has a track.
        let track = self.bar_track();
        let bar_h = if track.is_some() { super::player::BAR_H } else { 0.0 };
        let player = Rect::from_min_max(pos2(rail.right(), strip.top() - bar_h), pos2(full.right(), strip.top()));
        let body = Rect::from_min_max(pos2(rail.right(), full.top()), pos2(full.right(), player.top()));
        let child = |ui: &mut egui::Ui, salt: &str, rect: Rect, layout: egui::Layout| {
            ui.new_child(egui::UiBuilder::new().id_salt(salt).max_rect(rect).layout(layout))
        };

        let mut r = child(ui, "simple_rail", rail, egui::Layout::top_down(egui::Align::Center));
        self.nav_rail(&mut r);
        let mut s = child(ui, "simple_strip", strip, egui::Layout::left_to_right(egui::Align::Center));
        self.status_strip(&mut s);
        if let Some((provider, t)) = track {
            let mut pl = child(ui, "simple_player", player, egui::Layout::left_to_right(egui::Align::Center));
            self.player_bar(&mut pl, provider, t);
        }
        let mut b = child(ui, "simple_body", body, egui::Layout::top_down(egui::Align::Min));
        b.set_clip_rect(body);
        match self.simple.page {
            Page::Record => self.record_page(&mut b),
            Page::Clips => {
                let mut dirs = vec![self.settings.recording.directory.clone()];
                let replays = self.settings.replay_buffer.save_dir(&self.settings.recording);
                if !dirs.contains(&replays) {
                    dirs.push(replays);
                }
                if let clips::PageAction::OpenFolder = clips::page(&mut b, &mut self.simple.clips, &dirs) {
                    self.open_recordings_folder();
                }
            }
            Page::Performance => {
                let info = self.perf_info();
                super::perf::page(&mut b, &mut self.simple.perf, &info);
            }
        }
    }

    /// The animated GIF background if one is set, else the night sky.
    pub fn paint_background(&mut self, ctx: &egui::Context, painter: &egui::Painter, rect: Rect) {
        // The colour picked in Settings → General (previewed live while the
        // Settings window is open); automatic follows the background.
        let hue = match &self.settings_dialog {
            Some(dlg) => dlg.draft.ui_hue,
            None => self.settings.ui_hue,
        };
        let hue_changed = theme::set_ui_hue(hue);
        let gif = self.simple.backdrop.paint(ctx, painter, rect);
        if !gif {
            theme::paint_night_sky(ctx, painter, rect);
        }
        let want = match (hue, gif, self.simple.backdrop.palette) {
            (Some(h), _, _) => theme::Palette::from_hue(h),
            (None, true, Some(p)) => p,
            _ => theme::Palette::NIGHT,
        };
        if theme::set_palette(want) || hue_changed {
            self.applied_theme = None;
            ctx.request_repaint();
        }
    }

    /// View → Background submenu.
    pub fn background_menu(&mut self, ui: &mut egui::Ui) {
        let gif = self.simple.backdrop.active() || super::backdrop::gif_path().exists();
        let beach = gif && super::backdrop::is_default();
        if ui.radio(beach, "Beach (default)").clicked() {
            if let Err(e) = super::backdrop::use_default() {
                self.toast(crate::engine::EventLevel::Error, format!("Could not set the background: {e}"));
            }
            self.simple.backdrop.reload();
            ui.close();
        }
        if ui.radio(!gif, "Night sky").clicked() {
            let _ = super::backdrop::use_night_sky();
            self.simple.backdrop.reload();
            ui.close();
        }
        if ui
            .radio(gif && !beach, "Picture or GIF…")
            .on_hover_text("Pick a picture or an animated GIF to show behind the app")
            .clicked()
        {
            ui.close();
            if let Some(file) = rfd::FileDialog::new()
                .add_filter("Pictures and GIFs", &["gif", "png", "jpg", "jpeg", "webp", "bmp"])
                .pick_file()
            {
                match super::backdrop::install(&file) {
                    Ok(()) => self.simple.backdrop.reload(),
                    Err(e) => self.toast(
                        crate::engine::EventLevel::Error,
                        format!("Could not use {}: {e}", file.display()),
                    ),
                }
            }
        }
        if gif {
            ui.separator();
            let mut dim = super::backdrop::dimmed(ui.ctx());
            if ui.checkbox(&mut dim, "Dim the background").changed() {
                super::backdrop::set_dimmed(ui.ctx(), dim);
            }
        }
        if let Some(e) = &self.simple.backdrop.error {
            ui.label(RichText::new(format!("Background failed: {e}")).small().color(theme::WARN));
        }
    }

    /// What the Performance page shows about the video pipeline.
    fn perf_info(&mut self) -> super::perf::VideoInfo {
        let st = &self.status;
        let v = &self.settings.video;
        let dir = self.settings.recording.directory.clone();
        let fresh = self.simple.disk.map(|(t, _)| t.elapsed() < Duration::from_secs(10)).unwrap_or(false);
        if !fresh {
            self.simple.disk = Some((Instant::now(), disk_free(&dir)));
        }
        // While recording, what the recording gets; otherwise what is being
        // drawn on purpose (fewer in the background).
        let recording = st.recording.is_some() && !st.recording_paused;
        super::perf::VideoInfo {
            fps: if recording { self.rec_rate.rate.unwrap_or(v.fps as f32) } else { st.fps },
            target_fps: if recording || st.fps_target == 0 { v.fps } else { st.fps_target },
            render_ms: st.render_ms,
            skipped: st.skipped_frames,
            total: st.total_frames,
            canvas: (v.base_width, v.base_height),
            output: (v.output_width, v.output_height),
            encoder: self.settings.recording.encoder.encoder.label(),
            recording: st
                .recording
                .as_ref()
                .map(|r| (r.dropped, r.frames)),
            disk_free: self.simple.disk.and_then(|(_, f)| f),
        }
    }

    fn nav_rail(&mut self, ui: &mut egui::Ui) {
        let rect = ui.max_rect();
        ui.painter().rect_filled(rect, 0, theme::deep_alpha(215));
        ui.painter().vline(
            rect.right() - 0.5,
            rect.y_range(),
            Stroke::new(1.0, Color32::from_white_alpha(22)),
        );
        ui.add_space(10.0);
        let page = self.simple.page;
        let rec_dot = self.status.recording.is_some().then_some(theme::DANGER);
        if rail_item(ui, Icon::Record, "Record", page == Page::Record, rec_dot).clicked() {
            self.simple.page = Page::Record;
        }
        ui.add_space(6.0);
        if rail_item(ui, Icon::Clips, "Clips", page == Page::Clips, None).clicked() {
            self.simple.page = Page::Clips;
        }
        ui.add_space(6.0);
        if rail_item(ui, Icon::Performance, "Performance", page == Page::Performance, None).clicked() {
            self.simple.page = Page::Performance;
        }
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
            ui.add_space(10.0);
            if rail_item(ui, Icon::Settings, "Settings", false, None).clicked() {
                self.open_settings();
            }
        });
    }

    /// Bottom strip: replay state and free disk space on the left, then the
    /// usual REC timer, dropped frames, render time and fps.
    fn status_strip(&mut self, ui: &mut egui::Ui) {
        let rect = ui.max_rect();
        ui.painter().rect_filled(rect, 0, theme::deep_alpha(225));
        ui.painter().hline(
            rect.x_range(),
            rect.top() + 0.5,
            Stroke::new(1.0, Color32::from_white_alpha(22)),
        );
        let mut ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect.shrink2(vec2(12.0, 0.0)))
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        let secs = self.settings.replay_buffer.max_seconds;
        if self.status.replay_active {
            ui.label(
                RichText::new(format!("● Replay {}", len_label(secs)))
                    .monospace()
                    .color(theme::accent()),
            )
            .on_hover_text("Instant Replay is keeping the last moments in memory");
        } else {
            ui.label(RichText::new("Replay off").monospace().weak());
        }
        let dir = self.settings.recording.directory.clone();
        let fresh = self.simple.disk.map(|(t, _)| t.elapsed() < Duration::from_secs(10)).unwrap_or(false);
        if !fresh {
            self.simple.disk = Some((Instant::now(), disk_free(&dir)));
        }
        if let Some((_, Some(free))) = self.simple.disk {
            ui.separator();
            let color = if free < 5_000_000_000 { theme::WARN } else { ui.visuals().text_color() };
            ui.label(RichText::new(format!("{} free", clips::fmt_size(free))).monospace().color(color))
                .on_hover_text(format!("Space left where recordings are saved:\n{}", dir.display()));
        }
        self.status_bar(&mut ui);
    }

    /// ShadowPlay-style Instant Replay card: on/off, buffer length and a
    /// save button.
    fn simple_replay_card(&mut self, ui: &mut egui::Ui, width: f32) {
        let on = self.status.replay_active;
        let secs = self.settings.replay_buffer.max_seconds;
        let hotkey = self.settings.hotkeys.save_replay.clone();
        let (mut toggle, mut new_len, mut save) = (false, None, false);
        let replay_dir = self.settings.replay_buffer.save_dir(&self.settings.recording);
        let mut change_dir = false;
        group(ui, width, "Instant Replay", |ui| {
            centered_row(ui, 200.0, |ui| {
                toggle = toggle_switch(ui, on).clicked();
                let state = if on {
                    RichText::new("On").strong().color(theme::accent())
                } else {
                    RichText::new("Off").weak()
                };
                ui.label(state);
                ui.label(RichText::new("· keeps the last").weak());
            });
            ui.add_space(6.0);
            centered_row(ui, 250.0, |ui| {
                for s in REPLAY_LENGTHS {
                    if ui.selectable_label(secs == s, len_label(s)).clicked() && secs != s {
                        new_len = Some(s);
                    }
                }
            });
            ui.add_space(8.0);
            let btn = egui::Button::new(
                RichText::new(format!("Save last {}", len_label(secs)))
                    .strong()
                    .color(Color32::WHITE),
            )
            .fill(theme::accent())
            .min_size(vec2(220.0, 36.0))
            .corner_radius(8);
            let hint = if on { "Saves to your Clips" } else { "Turn Instant Replay on first" };
            save = ui.add_enabled(on, btn).on_hover_text(hint).on_disabled_hover_text(hint).clicked();
            ui.add_space(4.0);
            let tip = if hotkey.is_empty() {
                "Tip: set a Save Replay hotkey in Settings → Hotkeys".to_owned()
            } else {
                format!("Hotkey: {hotkey}")
            };
            ui.label(RichText::new(tip).small().weak());
            ui.add_space(4.0);
            let folder = replay_dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| replay_dir.display().to_string());
            centered_row(ui, 230.0, |ui| {
                ui.label(RichText::new(format!("Saves to: {folder}")).small())
                    .on_hover_text(replay_dir.display().to_string());
                if ui.small_button("Change…").on_hover_text("Choose where instant replays are saved").clicked() {
                    change_dir = true;
                }
            });
        });

        if toggle {
            self.toggle_replay();
            let mut s = self.settings.clone();
            s.replay_buffer.enabled = !on;
            self.apply_settings(s);
        }
        if let Some(n) = new_len {
            let mut s = self.settings.clone();
            s.replay_buffer.max_seconds = n;
            self.apply_settings(s);
            if on {
                // The buffer length is read at start: restart it.
                self.engine.send(Command::StopReplayBuffer);
                self.engine.send(Command::StartReplayBuffer);
            }
        }
        if save {
            self.save_replay();
        }
        if change_dir {
            if let Some(dir) = super::settings::pick_replay_folder(&replay_dir) {
                let mut s = self.settings.clone();
                s.replay_buffer.directory = Some(dir);
                self.apply_settings(s);
            }
        }
    }

    fn record_page(&mut self, ui: &mut egui::Ui) {
        // The boxes are laid out on a page at least this big; smaller
        // windows scroll instead of piling the boxes on top of each other.
        const MIN_PAGE: egui::Vec2 = vec2(1200.0, 800.0);
        let avail = ui.max_rect().size();
        let size = vec2(avail.x.max(MIN_PAGE.x), avail.y.max(MIN_PAGE.y));
        egui::ScrollArea::both()
            .id_salt("record_page_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let (page, _) = ui.allocate_exact_size(size, Sense::hover());
                self.record_boxes(ui, page);
            });
    }

    fn record_boxes(&mut self, ui: &mut egui::Ui, page: Rect) {
        use super::bubbles::{self, Bubble};
        let mic = self.simple_audio_source(true);
        let game = self.simple_audio_source(false);
        let ctx = ui.ctx().clone();
        let mut layout = bubbles::load(&ctx);
        let edit = self.simple.edit_layout;
        let stroke = ui.visuals().widgets.noninteractive.bg_stroke;

        for b in Bubble::ALL {
            let rect = layout.rect(b, page);
            if b.framed() {
                ui.painter().rect(rect, 12, theme::glass(), stroke, egui::StrokeKind::Inside);
            }
            let pad = match b {
                Bubble::Logo => vec2(0.0, 0.0),
                Bubble::Preview => vec2(8.0, 8.0),
                Bubble::Record => vec2(0.0, 0.0),
                _ => vec2(12.0, 10.0),
            };
            let inner = rect.shrink2(pad);
            let mut child = ui.new_child(
                egui::UiBuilder::new()
                    .id_salt(("bubble", b))
                    .max_rect(inner)
                    .layout(egui::Layout::top_down(egui::Align::Center)),
            );
            child.set_clip_rect(rect.intersect(ui.clip_rect()));
            if edit {
                // Controls rest while the boxes are being arranged.
                child.disable();
            }
            let w = inner.width();
            BARE_GROUPS.set(true);
            match b {
                Bubble::Logo => logo_in(&mut child, inner),
                Bubble::Preview => {
                    // Largest 16:9 picture that fits, centred.
                    let size = if inner.width() / inner.height() > 16.0 / 9.0 {
                        vec2(inner.height() * 16.0 / 9.0, inner.height())
                    } else {
                        vec2(inner.width(), inner.width() * 9.0 / 16.0)
                    };
                    let pic = Rect::from_center_size(inner.center(), size);
                    let mut pv = child.new_child(egui::UiBuilder::new().id_salt("preview_pic").max_rect(pic));
                    // View-only: no dragging, right-click Hide or Delete key
                    // here, since sources aren't shown.
                    let tex = self.program_tex.as_ref().map(|t| t.id());
                    self.canvas(&mut pv, tex, false);
                    let notice = Rect::from_min_max(pos2(inner.left(), inner.bottom() - 60.0), inner.max);
                    let mut nv = child.new_child(
                        egui::UiBuilder::new()
                            .id_salt("preview_notice")
                            .max_rect(notice)
                            .layout(egui::Layout::bottom_up(egui::Align::Center)),
                    );
                    self.simple_hidden_notice(&mut nv);
                }
                _ => {
                    egui::ScrollArea::vertical()
                        .id_salt(("bubble_scroll", b))
                        .auto_shrink([false, false])
                        .show(&mut child, |ui| {
                            ui.set_width(w);
                            ui.vertical_centered(|ui| match b {
                                Bubble::Devices => {
                                    self.simple_video_picker(ui);
                                    ui.add_space(4.0);
                                    self.simple_device(ui, "Microphone", mic);
                                    ui.add_space(4.0);
                                    self.simple_device(ui, "Game audio", game);
                                }
                                Bubble::Record => {
                                    self.simple_record_button(ui);
                                    ui.add_space(10.0);
                                    centered_row(ui, 210.0, |ui| {
                                        if ui.button("📷 Screenshot").clicked() {
                                            self.engine.send(Command::Screenshot);
                                        }
                                        if ui.button("View clips").clicked() {
                                            self.simple.page = Page::Clips;
                                        }
                                    });
                                }
                                Bubble::Volume => group(ui, w, "Recording volume", |ui| {
                                    ui.columns(2, |c| {
                                        self.simple_volume(&mut c[0], "Mic", mic);
                                        self.simple_volume(&mut c[1], "Game", game);
                                    });
                                }),
                                Bubble::Replay => self.simple_replay_card(ui, w),
                                Bubble::Sources => self.simple_audio_sources_card(ui, w),
                                Bubble::Logo | Bubble::Preview => {}
                            });
                        });
                }
            }
            BARE_GROUPS.set(false);
        }
        if edit {
            let mut changed = false;
            for b in Bubble::ALL {
                changed |= bubbles::edit_handles(ui, page, &mut layout, b);
            }
            if changed {
                bubbles::save(&ctx, &layout);
            }
        }
        self.layout_toolbar(ui, page, layout.is_default());
    }

    /// "Edit layout" in the page corner; while editing, a bar with Reset and Done.
    fn layout_toolbar(&mut self, ui: &mut egui::Ui, page: Rect, is_default: bool) {
        let ctx = ui.ctx().clone();
        if !self.simple.edit_layout {
            egui::Area::new(egui::Id::unique("edit_layout_button"))
                .order(egui::Order::Foreground)
                .fixed_pos(page.left_top() + vec2(10.0, 10.0))
                .show(&ctx, |ui| {
                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                    let b = egui::Button::new(RichText::new("Edit layout").size(12.5)).fill(theme::glass());
                    if ui.add(b).on_hover_text("Move and resize the boxes on this page").clicked() {
                        self.simple.edit_layout = true;
                    }
                });
            return;
        }
        egui::Area::new(egui::Id::unique("edit_layout_bar"))
            .order(egui::Order::Foreground)
            .fixed_pos(page.left_top() + vec2(10.0, 10.0))
            .show(&ctx, |ui| {
                egui::Frame::new()
                    .fill(theme::deep_alpha(240))
                    .stroke(Stroke::new(1.5, theme::accent()))
                    .corner_radius(10)
                    .inner_margin(egui::Margin::symmetric(14, 8))
                    .show(ui, |ui| {
                        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Drag a box to move it, drag a corner or edge to resize")
                                    .color(Color32::WHITE),
                            );
                            ui.add_space(10.0);
                            if ui.add_enabled(!is_default, egui::Button::new("Reset")).clicked() {
                                super::bubbles::save(&ctx, &Default::default());
                            }
                            let done = egui::Button::new(RichText::new("Done").strong().color(Color32::WHITE))
                                .fill(theme::accent());
                            if ui.add(done).clicked() {
                                self.simple.edit_layout = false;
                            }
                        });
                    });
            });
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.simple.edit_layout = false;
        }
    }

    fn simple_record_button(&mut self, ui: &mut egui::Ui) {
        let st = &self.status;
        let recording = st.recording.is_some();
        let paused = st.recording_paused;
        let time = st
            .recording
            .as_ref()
            .map(|o| fmt_duration(o.duration))
            .unwrap_or_default();
        let (text, fill) = match (recording, paused) {
            (false, _) => ("Start recording".to_string(), theme::DANGER),
            (true, false) => (format!("Stop   {time}"), theme::DANGER),
            (true, true) => (format!("Paused   {time}"), theme::WARN),
        };
        let b = egui::Button::new(
            RichText::new(text)
                .size(15.0)
                .strong()
                .color(Color32::WHITE),
        )
        .fill(fill)
        .min_size(vec2(260.0, 44.0))
        .corner_radius(8);
        if ui.add(b).clicked() {
            self.toggle_recording();
        }
        if recording {
            ui.add_space(6.0);
            let label = if paused { "Resume" } else { "Pause" };
            if ui.button(label).clicked() {
                self.toggle_pause();
            }
            ui.ctx().request_repaint();
        }
    }
}

impl RecorderApp {
    /// Every audio source with a live meter, its recording track and a mute
    /// button, so it's clear what Instant Replay and recordings will capture.
    fn simple_audio_sources_card(&mut self, ui: &mut egui::Ui, width: f32) {
        let channels = self.collection.mixer.clone();
        let tracks = self.audio_track_numbers();
        let mut toggle_mute: Option<SourceId> = None;
        let mut remove: Option<SourceId> = None;
        let mut add_app: Option<recorder_core::DeviceInfo> = None;
        let mut refresh_apps = false;
        let apps = self.devices.get().applications;
        let added: Vec<String> = self
            .collection
            .sources
            .iter()
            .filter_map(|s| match &s.kind {
                SourceKind::ApplicationAudio { app: Some(a) } => Some(a.clone()),
                _ => None,
            })
            .collect();
        group(ui, width, "Audio Sources", |ui| {
            if channels.is_empty() {
                ui.label(RichText::new("No audio sources yet").weak());
            }
            ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                for ch in &channels {
                    let Some(src) = self.collection.source(ch.source).cloned() else {
                        continue;
                    };
                    let levels = self.status.levels.get(&ch.source).copied().unwrap_or_default();
                    let hold = self.update_peak_hold(Some(ch.source), &levels);
                    let health = self.source_health(ch.source);

                    ui.horizontal(|ui| {
                        let mut name = RichText::new(&src.name).strong();
                        if ch.muted {
                            name = name.weak();
                        }
                        ui.label(name);
                        ui.label(RichText::new(audio_kind_label(&src.kind)).small().weak());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let label = if ch.muted { "Muted" } else { "Mute" };
                            let mut text = RichText::new(label);
                            if ch.muted {
                                text = text.color(theme::DANGER);
                            }
                            if ui
                                .add(egui::Button::new(text).selected(ch.muted))
                                .on_hover_text("Mute or unmute this source in recordings and replays")
                                .clicked()
                            {
                                toggle_mute = Some(ch.source);
                            }
                            if matches!(src.kind, SourceKind::ApplicationAudio { .. })
                                && ui
                                    .button("Remove")
                                    .on_hover_text("Stop capturing this app")
                                    .clicked()
                            {
                                remove = Some(ch.source);
                            }
                        });
                    });
                    super::mixer::meter(ui, &levels, hold);
                    ui.horizontal_wrapped(|ui| {
                        let mut tags: Vec<String> = Vec::new();
                        if let Some(n) = tracks.as_ref().and_then(|t| t.get(&ch.source)) {
                            tags.push(format!("Track {n}"));
                        }
                        if ch.noise_suppression_for(&src.kind) {
                            tags.push("Noise suppression".into());
                        }
                        match &health {
                            super::sources::SourceHealth::Error(_) => tags.push("Error".into()),
                            super::sources::SourceHealth::Pending => tags.push("Starting…".into()),
                            _ => {}
                        }
                        if !tags.is_empty() {
                            let tag = ui.label(RichText::new(tags.join(" · ")).small().weak());
                            if let super::sources::SourceHealth::Error(e) = &health {
                                tag.on_hover_text(e);
                            }
                        }
                    });
                    ui.add_space(6.0);
                }
            });
            ui.menu_button("Add app audio", |ui| {
                ui.label(RichText::new("Apps playing audio right now").small().weak());
                let mut any = false;
                for app in &apps {
                    if added.contains(&app.id) {
                        continue;
                    }
                    any = true;
                    if ui.button(&app.name).clicked() {
                        add_app = Some(app.clone());
                        ui.close();
                    }
                }
                if !any {
                    ui.label(
                        RichText::new("None found: start playing audio in the app (e.g. join a Discord call), then refresh")
                            .weak(),
                    );
                }
                ui.separator();
                if ui.button("Refresh list").clicked() {
                    refresh_apps = true;
                }
            })
            .response
            .on_hover_text("Capture one app (Discord, Vesktop, a game, a browser…) on its own track");
            ui.add_space(4.0);
            if tracks.is_some() {
                ui.label(
                    RichText::new("Track 1 is the full mix; each source also gets its own track")
                        .small()
                        .weak(),
                );
            }
        });

        if let Some(id) = toggle_mute {
            if let Some(m) = self.collection.mixer.iter_mut().find(|m| m.source == id) {
                m.muted = !m.muted;
            }
        }
        if let Some(id) = remove {
            self.delete_source(id);
        }
        if refresh_apps {
            self.devices.refresh(self.music.clone(), false);
        }
        if let Some(app) = add_app {
            let cfg = recorder_core::SourceConfig {
                id: SourceId::new(),
                name: self.unique_source_name(&app.name),
                kind: SourceKind::ApplicationAudio { app: Some(app.id.clone()) },
            };
            self.collection.sources.push(cfg);
            crate::persistence::ensure_mixer_channels(&mut self.collection);
        }
    }
}

/// Short type label for an audio source.
fn audio_kind_label(kind: &SourceKind) -> &'static str {
    match kind {
        SourceKind::AudioInput { .. } => "Microphone",
        SourceKind::AudioOutput { .. } => "Desktop audio",
        SourceKind::ApplicationAudio { .. } => "App audio",
        SourceKind::MediaFile { .. } => "Media file",
        _ => "Audio",
    }
}

impl RecorderApp {
    /// The screen/window capture that recordings use: the first Display or
    /// Window capture in the program scene (else anywhere in the collection).
    fn simple_video_source(&self) -> Option<SourceId> {
        let is_capture = |id: &SourceId| {
            matches!(
                self.collection.source(*id).map(|s| &s.kind),
                Some(SourceKind::Display { .. } | SourceKind::Window { .. })
            )
        };
        self.collection
            .program_scene
            .and_then(|id| self.collection.scene(id))
            .and_then(|s| s.items.iter().map(|i| i.source).find(|id| is_capture(id)))
            .or_else(|| self.collection.sources.iter().map(|s| s.id).find(|id| is_capture(id)))
    }

    /// "Video" picker: which screen or window gets recorded. On Wayland the
    /// desktop's share prompt does the choosing, so this offers to reopen it.
    fn simple_video_picker(&mut self, ui: &mut egui::Ui) {
        ui.label("Video");
        let Some(id) = self.simple_video_source() else {
            ui.label(RichText::new("No screen capture yet (View → Advanced Layout)").weak());
            return;
        };
        let devices = self.devices.get();
        let Some(src) = self.collection.source_mut(id) else {
            return;
        };
        let portal_only = devices.displays.iter().all(|d| d.id == "portal");
        let selected = match &src.kind {
            SourceKind::Display { monitor, .. } => match monitor.as_deref() {
                None => "Main screen".to_owned(),
                Some(m) => devices
                    .displays
                    .iter()
                    .find(|d| d.id == m)
                    .map(|d| format!("Screen: {}", d.name))
                    .unwrap_or_else(|| format!("Screen: {m}")),
            },
            SourceKind::Window { window, .. } => match window.as_deref() {
                None => "Window (not chosen)".to_owned(),
                Some(w) => devices
                    .windows
                    .iter()
                    .find(|d| d.id == w)
                    .map(|d| format!("Window: {}", d.name))
                    .unwrap_or_else(|| "Window (closed?)".to_owned()),
            },
            _ => return,
        };
        let show_cursor = match &src.kind {
            SourceKind::Display { show_cursor, .. } | SourceKind::Window { show_cursor, .. } => *show_cursor,
            _ => true,
        };
        if portal_only {
            // Wayland: the share prompt picks; just show what is being shared.
            let shared = recorder_capture::screen_choice(id)
                .unwrap_or_else(|| "Waiting for the share prompt…".to_owned());
            ui.label(RichText::new(shared).strong());
            if ui
                .button("Pick screen…")
                .on_hover_text("Opens the screen-share prompt again so you can choose another screen or window")
                .clicked()
            {
                recorder_capture::forget_screen_choice(id);
                self.engine.send(Command::RecreateSource(id));
            }
            return;
        }
        let mut choice: Option<SourceKind> = None;
        egui::ComboBox::from_id_salt("simple_video")
            .selected_text(selected)
            .width(ui.available_width().min(360.0))
            .show_ui(ui, |ui| {
                let is_display = matches!(src.kind, SourceKind::Display { .. });
                let current_monitor = match &src.kind {
                    SourceKind::Display { monitor, .. } => monitor.clone(),
                    _ => None,
                };
                let current_window = match &src.kind {
                    SourceKind::Window { window, .. } => window.clone(),
                    _ => None,
                };
                if ui.selectable_label(is_display && current_monitor.is_none(), "Main screen").clicked()
                {
                    choice = Some(SourceKind::Display { monitor: None, show_cursor });
                }
                for d in &devices.displays {
                    let sel = is_display && current_monitor.as_deref() == Some(d.id.as_str());
                    let label = format!("Screen: {}", d.name);
                    if ui.selectable_label(sel, label).clicked() {
                        choice = Some(SourceKind::Display { monitor: Some(d.id.clone()), show_cursor });
                    }
                }
                let windows: Vec<_> = devices.windows.iter().filter(|w| w.id != "portal").collect();
                if !windows.is_empty() {
                    ui.separator();
                    for w in windows {
                        let sel = current_window.as_deref() == Some(w.id.as_str());
                        if ui.selectable_label(sel, format!("Window: {}", w.name)).clicked() {
                            choice = Some(SourceKind::Window { window: Some(w.id.clone()), show_cursor });
                        }
                    }
                }
            });
        if let Some(kind) = choice {
            if kind != src.kind {
                src.kind = kind;
            }
        }
    }
}
