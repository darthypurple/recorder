//! The egui application: OBS-like layout with preview, docks, dialogs.

mod backdrop;
mod bubbles;
mod perf;
mod clips;
mod controls;
mod devices;
mod hotkeys;
mod mixer;
mod music;
mod player;
mod preview;
mod properties;
mod scenes;
mod settings;
mod simple;
mod sources;
mod status;
mod theme;
mod visibility;
mod widgets;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{Color32, Id, RichText, TextureHandle};
use recorder_core::{
    ItemId, MusicSettings, SceneCollection, SceneId, Settings, SourceId, Transform,
};
use recorder_music::MusicService;

use crate::engine::{Command, Engine, EngineStatus, EventLevel, Frames};
use crate::persistence;

pub use devices::DeviceCache;

/// Streaming is hidden for now: Recorder is recording-only. Flip to re-enable the
/// streaming controls, settings tab, hotkey and status readout.
pub const STREAMING_ENABLED: bool = false;
const AUTOSAVE_DELAY: Duration = Duration::from_millis(1500);
const UNDO_LIMIT: usize = 100;

pub struct Toast {
    pub level: EventLevel,
    pub text: String,
    pub created: Instant,
}

/// Something that needs a one-line text input (rename etc.).
pub enum RenameTarget {
    Scene(SceneId),
    Source(SourceId),
    NewScene,
    NewCollection,
    SaveCollectionAs,
}

pub struct RenameDialog {
    pub target: RenameTarget,
    pub text: String,
    pub focus: bool,
}

/// Measures a recording's frames a second from its growing frame count.
///
/// ffmpeg reports its count about twice a second, so the rate is taken between
/// the moments the count changed, over at least two seconds.
#[derive(Default)]
pub struct RateMeter {
    /// The count and when it last changed.
    last: Option<(Instant, u64)>,
    /// The start of the current measurement.
    from: Option<(Instant, u64)>,
    pub rate: Option<f32>,
}

impl RateMeter {
    const WINDOW: Duration = Duration::from_secs(2);

    /// `frames` is None while nothing is recording (or it is paused).
    pub fn update(&mut self, frames: Option<u64>, now: Instant) {
        let Some(n) = frames else {
            *self = Self::default();
            return;
        };
        match self.last {
            Some((_, f)) if n == f => return,
            Some((_, f)) if n < f => {
                *self = Self::default();
            }
            _ => {}
        }
        self.last = Some((now, n));
        match self.from {
            None => self.from = Some((now, n)),
            Some((t, f)) => {
                let dt = now.duration_since(t);
                if dt >= Self::WINDOW {
                    self.rate = Some((n - f) as f32 / dt.as_secs_f32());
                    self.from = Some((now, n));
                }
            }
        }
    }
}

pub struct RecorderApp {
    pub settings: Settings,
    pub collection: SceneCollection,
    pub engine: Engine,
    pub music: Arc<MusicService>,
    pub devices: DeviceCache,

    /// Refreshed at the start of every frame.
    pub status: EngineStatus,
    /// Frames a second the running recording gets.
    pub rec_rate: RateMeter,
    pub frames: Frames,

    // Change tracking / undo.
    committed: SceneCollection,
    undo: Vec<SceneCollection>,
    redo: Vec<SceneCollection>,
    last_sent: SceneCollection,
    dirty_since: Option<Instant>,

    // Selection & editing.
    pub selected_item: Option<ItemId>,
    pub transform_clipboard: Option<Transform>,
    /// Items to fit to the canvas once their source size is known.
    pub pending_fit: HashSet<ItemId>,
    /// Source and canvas size each screen/window capture was last fitted at;
    /// a change re-fits it so recordings always show the whole capture.
    capture_fit: HashMap<SourceId, (Size, Size)>,
    pub drag: Option<preview::DragState>,

    // Textures.
    program_tex: Option<TextureHandle>,
    preview_tex: Option<TextureHandle>,
    tex_serial: u64,
    /// When the preview picture last changed, to pick the redraw rate.
    picture_changed: Option<Instant>,
    /// The window was minimized or covered last frame (for logging changes).
    was_hidden: bool,
    was_focused: bool,
    pub art_textures: HashMap<String, (String, TextureHandle)>,

    // Dialogs & panels.
    pub properties: Option<properties::PropertiesDialog>,
    pub settings_dialog: Option<settings::SettingsDialog>,
    pub rename: Option<RenameDialog>,
    pub show_about: bool,
    pub show_music: bool,
    /// Provider shown in the Music dock.
    pub music_dock_provider: recorder_core::MusicProvider,
    /// Running "find the music player app" lookup (Music dock).
    pub music_app_search: Option<crossbeam_channel::Receiver<Option<recorder_core::DeviceInfo>>>,
    pub show_stats: bool,
    confirm_exit: bool,
    allow_close: bool,
    pub toasts: Vec<Toast>,
    pub peak_hold: HashMap<Option<SourceId>, [(f32, Instant); 2]>,
    last_music_check: Instant,
    pub music_client_id: String,
    applied_theme: Option<recorder_core::Theme>,
    pub no_frame_since: HashMap<SourceId, Instant>,
    /// Messages from background helper threads (music commands, Spotify link).
    pub bg_tx: crossbeam_channel::Sender<(EventLevel, String)>,
    bg_rx: crossbeam_channel::Receiver<(EventLevel, String)>,
    /// Minimal-screen state: current page, clips library, disk space.
    simple: simple::SimpleState,
}

/// Width and height in pixels.
type Size = (u32, u32);

impl RecorderApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let (mut settings, first_run) = persistence::load_settings();
        let collection = Self::initial_collection(&mut settings, first_run);
        let music = Arc::new(MusicService::new(settings.music.clone()));
        let engine = Engine::start(&settings, &collection, music.clone());
        let devices = DeviceCache::default();
        devices.refresh(music.clone(), true);

        let mut pending_fit = HashSet::new();
        if first_run {
            for scene in &collection.scenes {
                pending_fit.extend(scene.items.iter().map(|i| i.id));
            }
        }

        if settings.replay_buffer.enabled {
            engine.send(Command::StartReplayBuffer);
        }
        let (bg_tx, bg_rx) = crossbeam_channel::unbounded();
        theme::install_fonts(&cc.egui_ctx);
        theme::apply(&cc.egui_ctx, settings.theme);
        let _ = persistence::save_settings(&settings);
        let music_dock_provider = if matches!(
            music.spotify_status(),
            recorder_music::SpotifyStatus::Linked { .. }
        ) {
            recorder_core::MusicProvider::Spotify
        } else {
            recorder_core::MusicProvider::Mpris
        };
        let _ = persistence::save_collection(&collection);

        Self {
            music_client_id: settings.music.spotify_client_id.clone(),
            committed: collection.clone(),
            last_sent: collection.clone(),
            collection,
            engine,
            music,
            devices,
            status: EngineStatus::default(),
            rec_rate: RateMeter::default(),
            frames: Frames::default(),
            undo: Vec::new(),
            redo: Vec::new(),
            dirty_since: None,
            selected_item: None,
            transform_clipboard: None,
            pending_fit,
            capture_fit: HashMap::new(),
            drag: None,
            program_tex: None,
            preview_tex: None,
            tex_serial: 0,
            picture_changed: None,
            was_hidden: false,
            was_focused: true,
            art_textures: HashMap::new(),
            properties: None,
            settings_dialog: None,
            rename: None,
            show_about: false,
            show_music: false,
            music_dock_provider,
            music_app_search: None,
            show_stats: false,
            confirm_exit: false,
            allow_close: false,
            toasts: Vec::new(),
            peak_hold: HashMap::new(),
            last_music_check: Instant::now(),
            applied_theme: Some(settings.theme),
            no_frame_since: HashMap::new(),
            bg_tx,
            bg_rx,
            simple: Default::default(),
            settings,
        }
    }

    fn initial_collection(settings: &mut Settings, first_run: bool) -> SceneCollection {
        if let Some(name) = settings.last_collection.clone() {
            match persistence::load_collection_file(&persistence::collection_path(&name)) {
                Ok(c) => return c,
                Err(e) => log::warn!("could not load last collection '{name}': {e:#}"),
            }
        }
        if !first_run {
            if let Some(name) = persistence::list_collections().into_iter().next() {
                if let Ok(c) =
                    persistence::load_collection_file(&persistence::collection_path(&name))
                {
                    settings.last_collection = Some(c.name.clone());
                    return c;
                }
            }
        }
        let c = persistence::default_collection();
        settings.last_collection = Some(c.name.clone());
        c
    }

    // ----------------------------------------------------------------- helpers

    pub fn toast(&mut self, level: EventLevel, text: impl Into<String>) {
        let text = text.into();
        if level == EventLevel::Error {
            log::error!("{text}");
        }
        self.toasts.push(Toast {
            level,
            text,
            created: Instant::now(),
        });
        if self.toasts.len() > 6 {
            self.toasts.remove(0);
        }
    }

    /// Scene being edited: preview in studio mode, program otherwise.
    pub fn current_scene_id(&self) -> Option<SceneId> {
        if self.settings.studio_mode {
            self.collection
                .preview_scene
                .or(self.collection.program_scene)
        } else {
            self.collection.program_scene
        }
    }

    pub fn set_current_scene(&mut self, id: SceneId) {
        if self.settings.studio_mode {
            self.collection.preview_scene = Some(id);
        } else {
            self.collection.program_scene = Some(id);
            self.collection.preview_scene = Some(id);
        }
        self.selected_item = None;
    }

    /// Studio mode: send preview to program (swap).
    pub fn do_transition(&mut self) {
        if !self.settings.studio_mode {
            return;
        }
        let (p, v) = (self.collection.program_scene, self.collection.preview_scene);
        if p != v {
            self.collection.program_scene = v;
            self.collection.preview_scene = p;
            self.selected_item = None;
        }
    }

    pub fn set_studio_mode(&mut self, on: bool) {
        self.settings.studio_mode = on;
        self.engine.set_studio_mode(on);
        // Entering or leaving studio mode starts with preview == program.
        self.collection.preview_scene = self.collection.program_scene;
        self.save_settings();
    }

    pub fn save_settings(&mut self) {
        if let Err(e) = persistence::save_settings(&self.settings) {
            self.toast(EventLevel::Error, format!("Could not save settings: {e:#}"));
        }
    }

    pub fn apply_settings(&mut self, new: Settings) {
        let theme_changed = new.theme != self.settings.theme;
        let studio_changed = new.studio_mode != self.settings.studio_mode;
        self.settings = new;
        self.engine.set_settings(&self.settings);
        if studio_changed {
            let on = self.settings.studio_mode;
            self.set_studio_mode(on);
        }
        if theme_changed {
            self.applied_theme = None;
        }
        self.save_settings();
    }

    pub fn save_collection_now(&mut self) {
        self.dirty_since = None;
        if let Err(e) = persistence::save_collection(&self.collection) {
            self.toast(
                EventLevel::Error,
                format!("Could not save scene collection: {e:#}"),
            );
        }
    }

    /// Replace the whole collection (File → Open / New).
    pub fn load_collection(&mut self, mut c: SceneCollection) {
        self.save_collection_now();
        persistence::repair_collection(&mut c);
        self.settings.last_collection = Some(c.name.clone());
        self.collection = c;
        self.committed = self.collection.clone();
        self.undo.clear();
        self.redo.clear();
        self.selected_item = None;
        self.properties = None;
        self.save_settings();
        self.save_collection_now();
    }

    fn undo_relevant_eq(a: &SceneCollection, b: &SceneCollection) -> bool {
        a.sources == b.sources && a.scenes == b.scenes
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty() || !Self::undo_relevant_eq(&self.collection, &self.committed)
    }

    pub fn undo(&mut self) {
        self.commit();
        if let Some(prev) = self.undo.pop() {
            self.redo.push(self.committed.clone());
            self.restore_edit_state(prev);
        }
    }

    pub fn redo(&mut self) {
        self.commit();
        if let Some(next) = self.redo.pop() {
            self.undo.push(self.committed.clone());
            self.restore_edit_state(next);
        }
    }

    /// Restore sources and scenes, keeping the scene selection and mixer.
    fn restore_edit_state(&mut self, snap: SceneCollection) {
        self.collection.sources = snap.sources;
        self.collection.scenes = snap.scenes;
        persistence::repair_collection(&mut self.collection);
        self.committed = self.collection.clone();
        if let Some(sel) = self.selected_item {
            let exists = self
                .current_scene()
                .is_some_and(|s| s.items.iter().any(|i| i.id == sel));
            if !exists {
                self.selected_item = None;
            }
        }
    }

    fn commit(&mut self) {
        if !Self::undo_relevant_eq(&self.collection, &self.committed) {
            self.undo.push(std::mem::replace(
                &mut self.committed,
                self.collection.clone(),
            ));
            if self.undo.len() > UNDO_LIMIT {
                self.undo.remove(0);
            }
            self.redo.clear();
        } else if self.collection != self.committed {
            self.committed = self.collection.clone();
        }
    }

    pub fn current_scene(&self) -> Option<&recorder_core::Scene> {
        self.current_scene_id()
            .and_then(|id| self.collection.scene(id))
    }

    pub fn current_scene_mut(&mut self) -> Option<&mut recorder_core::Scene> {
        let id = self.current_scene_id()?;
        self.collection.scene_mut(id)
    }

    pub fn request_exit(&mut self, ctx: &egui::Context) {
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    pub fn open_recordings_folder(&mut self) {
        let dir: PathBuf = self.settings.recording.directory.clone();
        let _ = std::fs::create_dir_all(&dir);
        if let Err(e) = open::that_detached(&dir) {
            self.toast(
                EventLevel::Error,
                format!("Could not open {}: {e}", dir.display()),
            );
        }
    }

    // --------------------------------------------------------------- per frame

    /// Whether the canvas preview is on screen: the window is not minimized
    /// and the Record page (or the advanced layout) is showing.
    fn preview_visible(&self, ctx: &egui::Context) -> bool {
        let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        !minimized && (simple::advanced(ctx) || self.simple.page == simple::Page::Record)
    }

    /// How soon to draw the window again. At the video frame rate while the
    /// preview is moving; 30 per second while it is still (enough for the
    /// audio meters); 10 per second on other pages and 2 while minimized,
    /// where only the status line changes. Mouse and keyboard input always
    /// redraw at once.
    fn redraw_interval(&self, ctx: &egui::Context) -> Duration {
        let fps = self.settings.video.fps.clamp(1, 120) as f64;
        let per_sec = if ctx.input(|i| i.viewport().minimized.unwrap_or(false)) {
            2.0
        } else if !self.preview_visible(ctx) || !self.was_focused {
            10.0
        } else if self.picture_changed.is_some_and(|t| t.elapsed() < Duration::from_millis(500)) {
            fps
        } else {
            fps.min(30.0)
        };
        Duration::from_secs_f64(1.0 / per_sec)
    }

    fn refresh_engine_state(&mut self, ctx: &egui::Context) {
        self.status = self.engine.status();
        let counting = self.status.recording.as_ref().filter(|_| !self.status.recording_paused);
        self.rec_rate.update(counting.map(|r| r.frames), Instant::now());
        self.frames = self.engine.frames();
        for ev in self.engine.poll_events() {
            self.toast(ev.level, ev.text);
        }
        while let Ok((level, text)) = self.bg_rx.try_recv() {
            self.toast(level, text);
        }
        // Upload a new picture only when it changed and is on screen; it is
        // picked up as soon as the preview shows again.
        if self.frames.serial != self.tex_serial && self.preview_visible(ctx) {
            self.tex_serial = self.frames.serial;
            self.picture_changed = Some(Instant::now());
            if let Some(f) = &self.frames.program {
                widgets::upload_frame(ctx, &mut self.program_tex, "program", f);
            }
            if let Some(f) = &self.frames.preview {
                widgets::upload_frame(ctx, &mut self.preview_tex, "preview", f);
            }
        }
        self.apply_pending_fits();
        self.keep_captures_fitted();
    }

    /// Screen and window captures change size when the captured window is
    /// resized (or a game switches between windowed and fullscreen). Re-fit
    /// them to the canvas whenever their size or the canvas size changes, so
    /// the recording shows the whole capture instead of a shrunken or cropped
    /// picture.
    fn keep_captures_fitted(&mut self) {
        let canvas = (self.settings.video.base_width, self.settings.video.base_height);
        let sizes = self.frames.sizes.clone();
        for src in &self.collection.sources {
            if !matches!(src.kind, recorder_core::SourceKind::Display { .. } | recorder_core::SourceKind::Window { .. }) {
                continue;
            }
            let Some(&size) = sizes.get(&src.id) else { continue };
            if size.0 == 0 || size.1 == 0 {
                continue;
            }
            let prev = self.capture_fit.insert(src.id, (size, canvas));
            if prev == Some((size, canvas)) {
                continue;
            }
            for scene in &mut self.collection.scenes {
                for item in scene.items.iter_mut().filter(|i| i.source == src.id) {
                    preview::fit_to_screen(item, size, (canvas.0 as f32, canvas.1 as f32));
                }
            }
        }
    }

    fn apply_pending_fits(&mut self) {
        if self.pending_fit.is_empty() {
            return;
        }
        let (bw, bh) = (
            self.settings.video.base_width as f32,
            self.settings.video.base_height as f32,
        );
        let sizes = self.frames.sizes.clone();
        let mut done = Vec::new();
        let mut alive = HashSet::new();
        for scene in &mut self.collection.scenes {
            for item in &mut scene.items {
                if !self.pending_fit.contains(&item.id) {
                    continue;
                }
                alive.insert(item.id);
                if let Some(&(w, h)) = sizes.get(&item.source) {
                    if w > 0 && h > 0 && (w as f32 > bw || h as f32 > bh) {
                        preview::fit_to_screen(item, (w, h), (bw, bh));
                    }
                    done.push(item.id);
                }
            }
        }
        for id in done {
            self.pending_fit.remove(&id);
        }
        self.pending_fit.retain(|id| alive.contains(id));
    }

    fn after_frame(&mut self, ctx: &egui::Context) {
        if self.collection != self.last_sent {
            self.engine.set_collection(&self.collection);
            self.last_sent = self.collection.clone();
            self.dirty_since = Some(Instant::now());
        }
        let pointer_down = ctx.input(|i| i.pointer.any_down());
        if !pointer_down && self.drag.is_none() {
            self.commit();
        }
        if self
            .dirty_since
            .is_some_and(|t| t.elapsed() > AUTOSAVE_DELAY)
            && !pointer_down
        {
            self.save_collection_now();
        }
        // Persist music settings (refresh tokens) when they change.
        if self.last_music_check.elapsed() > Duration::from_secs(1) {
            self.last_music_check = Instant::now();
            let ms: MusicSettings = self.music.settings();
            if ms != self.settings.music {
                self.settings.music = ms;
                self.save_settings();
            }
        }
        let now = Instant::now();
        self.toasts.retain(|t| {
            let life = if t.level == EventLevel::Error { 12 } else { 6 };
            now.duration_since(t.created) < Duration::from_secs(life)
        });
    }

    fn handle_close_request(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.viewport().close_requested()) && !self.allow_close {
            if self.status.recording.is_some() || self.status.streaming.is_some() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.confirm_exit = true;
            } else {
                self.allow_close = true;
            }
        }
    }

    fn exit_dialog(&mut self, ctx: &egui::Context) {
        if !self.confirm_exit {
            return;
        }
        let what = match (
            self.status.recording.is_some(),
            self.status.streaming.is_some(),
        ) {
            (true, true) => "recording and streaming",
            (true, false) => "recording",
            _ => "streaming",
        };
        let modal = egui::Modal::new(Id::unique("confirm_exit")).show(ctx, |ui| {
            ui.set_width(360.0);
            ui.heading("Exit Recorder?");
            ui.add_space(6.0);
            ui.label(format!(
                "You are currently {what}. Exiting will stop it and finalize the files."
            ));
            ui.add_space(10.0);
            let mut close = false;
            ui.horizontal(|ui| {
                if ui
                    .add(
                        egui::Button::new(RichText::new("Stop and Exit").color(Color32::WHITE))
                            .fill(theme::DANGER),
                    )
                    .clicked()
                {
                    self.allow_close = true;
                    self.confirm_exit = false;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                if ui.button("Cancel").clicked() {
                    close = true;
                }
            });
            close
        });
        if modal.inner || modal.should_close() {
            self.confirm_exit = false;
        }
    }

    fn about_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_about;
        egui::Window::new("About Recorder")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.heading(format!("Recorder {}", env!("CARGO_PKG_VERSION")));
                ui.label("An OBS-style recording studio written in Rust.");
                ui.add_space(4.0);
                ui.label("Linux (Wayland/X11) and Windows. Encoding via ffmpeg.");
                ui.hyperlink_to("Source code", env!("CARGO_PKG_REPOSITORY"));
                ui.label("License: GPL-3.0-or-later");
            });
        self.show_about = open;
    }

    fn stats_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_stats;
        let st = self.status.clone();
        let target_fps = self.settings.video.fps;
        egui::Window::new("Stats")
            .open(&mut open)
            .default_width(320.0)
            .show(ctx, |ui| {
                egui::Grid::new("stats_grid")
                    .num_columns(2)
                    .striped(true)
                    .show(ui, |ui| {
                        ui.label("FPS");
                        ui.label(format!("{:.2} / {}", st.fps, target_fps));
                        ui.end_row();
                        ui.label("Average render time");
                        ui.label(format!("{:.2} ms", st.render_ms));
                        ui.end_row();
                        ui.label("Frames rendered");
                        ui.label(st.total_frames.to_string());
                        ui.end_row();
                        ui.label("Frames duplicated (lagged)");
                        let pct = if st.total_frames > 0 {
                            st.skipped_frames as f64 * 100.0
                                / (st.total_frames + st.skipped_frames) as f64
                        } else {
                            0.0
                        };
                        ui.label(format!("{} ({pct:.1}%)", st.skipped_frames));
                        ui.end_row();
                        for (label, o) in
                            [("Recording", &st.recording), ("Streaming", &st.streaming)]
                                .into_iter()
                                .filter(|(l, _)| STREAMING_ENABLED || *l != "Streaming")
                        {
                            ui.label(RichText::new(label).strong());
                            ui.label(if o.is_some() { "active" } else { "inactive" });
                            ui.end_row();
                            if let Some(o) = o {
                                ui.label("  Duration");
                                ui.label(status::fmt_duration(o.duration));
                                ui.end_row();
                                ui.label("  Bitrate");
                                ui.label(format!("{:.0} kb/s", o.bitrate_kbps));
                                ui.end_row();
                                ui.label("  Frames / dropped");
                                ui.label(format!("{} / {}", o.frames, o.dropped));
                                ui.end_row();
                                ui.label("  Output size");
                                ui.label(format!("{:.1} MB", o.bytes as f64 / 1_000_000.0));
                                ui.end_row();
                            }
                        }
                        ui.label("Replay buffer");
                        ui.label(if st.replay_active {
                            "active"
                        } else {
                            "inactive"
                        });
                        ui.end_row();
                    });
            });
        self.show_stats = open;
    }

    fn toasts_overlay(&mut self, ctx: &egui::Context) {
        if self.toasts.is_empty() {
            return;
        }
        let mut dismiss = None;
        egui::Area::new(Id::unique("toasts"))
            .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-12.0, -40.0))
            .order(egui::Order::Foreground)
            .interactable(true)
            .show(ctx, |ui| {
                ui.set_max_width(420.0);
                for (i, t) in self.toasts.iter().enumerate() {
                    let (accent, icon) = match t.level {
                        EventLevel::Info => (theme::ACCENT, "ℹ"),
                        EventLevel::Warning => (theme::WARN, "⚠"),
                        EventLevel::Error => (theme::DANGER, "⛔"),
                    };
                    let resp = egui::Frame::popup(ui.style())
                        .stroke(egui::Stroke::new(1.0, accent))
                        .inner_margin(egui::Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new(icon).color(accent).strong());
                                ui.label(&t.text);
                            });
                        })
                        .response
                        .interact(egui::Sense::click())
                        .on_hover_text("Click to dismiss");
                    if resp.clicked() {
                        dismiss = Some(i);
                    }
                    ui.add_space(4.0);
                }
            });
        if let Some(i) = dismiss {
            self.toasts.remove(i);
        }
    }

    fn rename_dialog(&mut self, ctx: &egui::Context) {
        let Some(dlg) = &mut self.rename else { return };
        let title = match dlg.target {
            RenameTarget::Scene(_) => "Rename Scene",
            RenameTarget::Source(_) => "Rename Source",
            RenameTarget::NewScene => "Add Scene",
            RenameTarget::NewCollection => "New Scene Collection",
            RenameTarget::SaveCollectionAs => "Save Scene Collection As",
        };
        let mut result: Option<bool> = None;
        let modal = egui::Modal::new(Id::unique("rename_dialog")).show(ctx, |ui| {
            ui.set_width(320.0);
            ui.heading(title);
            ui.add_space(6.0);
            let r = ui.add(egui::TextEdit::singleline(&mut dlg.text).desired_width(f32::INFINITY));
            if dlg.focus {
                r.request_focus();
                dlg.focus = false;
            }
            if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                result = Some(true);
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("OK").clicked() {
                    result = Some(true);
                }
                if ui.button("Cancel").clicked() {
                    result = Some(false);
                }
            });
        });
        if modal.should_close() && result.is_none() {
            result = Some(false);
        }
        let Some(ok) = result else { return };
        let Some(dlg) = self.rename.take() else {
            return;
        };
        let name = dlg.text.trim().to_string();
        if !ok || name.is_empty() {
            return;
        }
        match dlg.target {
            RenameTarget::Scene(id) => {
                if let Some(s) = self.collection.scene_mut(id) {
                    s.name = name;
                }
            }
            RenameTarget::Source(id) => {
                if let Some(s) = self.collection.source_mut(id) {
                    s.name = name;
                }
            }
            RenameTarget::NewScene => {
                let scene = recorder_core::Scene::new(name);
                let id = scene.id;
                self.collection.scenes.push(scene);
                self.set_current_scene(id);
            }
            RenameTarget::NewCollection => {
                let c = persistence::new_collection(&name);
                self.load_collection(c);
            }
            RenameTarget::SaveCollectionAs => {
                self.collection.name = name;
                self.settings.last_collection = Some(self.collection.name.clone());
                self.save_settings();
                self.save_collection_now();
                self.toast(
                    EventLevel::Info,
                    format!("Saved scene collection '{}'", self.collection.name),
                );
            }
        }
    }

    pub fn unique_scene_name(&self, base: &str) -> String {
        unique_name(base, self.collection.scenes.iter().map(|s| s.name.as_str()))
    }

    pub fn unique_source_name(&self, base: &str) -> String {
        unique_name(
            base,
            self.collection.sources.iter().map(|s| s.name.as_str()),
        )
    }

    fn menu_bar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("File", |ui| {
                if ui.button("New Scene Collection…").clicked() {
                    self.rename = Some(RenameDialog {
                        target: RenameTarget::NewCollection,
                        text: "Untitled".into(),
                        focus: true,
                    });
                    ui.close();
                }
                ui.menu_button("Open Scene Collection", |ui| {
                    for name in persistence::list_collections() {
                        let current = persistence::sanitize_name(&self.collection.name) == name;
                        if ui.selectable_label(current, &name).clicked() {
                            match persistence::load_collection_file(&persistence::collection_path(
                                &name,
                            )) {
                                Ok(c) => self.load_collection(c),
                                Err(e) => self.toast(EventLevel::Error, format!("{e:#}")),
                            }
                            ui.close();
                        }
                    }
                    ui.separator();
                    if ui.button("Import from file…").clicked() {
                        ui.close();
                        if let Some(path) = rfd::FileDialog::new()
                            .add_filter("Scene collection", &["json"])
                            .pick_file()
                        {
                            match persistence::load_collection_file(&path) {
                                Ok(c) => self.load_collection(c),
                                Err(e) => self.toast(EventLevel::Error, format!("{e:#}")),
                            }
                        }
                    }
                });
                if ui.button("Save Scene Collection").clicked() {
                    self.save_collection_now();
                    self.toast(
                        EventLevel::Info,
                        format!("Saved '{}'", self.collection.name),
                    );
                    ui.close();
                }
                if ui.button("Save Scene Collection As…").clicked() {
                    self.rename = Some(RenameDialog {
                        target: RenameTarget::SaveCollectionAs,
                        text: self.collection.name.clone(),
                        focus: true,
                    });
                    ui.close();
                }
                if ui.button("Export Scene Collection…").clicked() {
                    ui.close();
                    if let Some(path) = rfd::FileDialog::new()
                        .add_filter("Scene collection", &["json"])
                        .set_file_name(format!(
                            "{}.json",
                            persistence::sanitize_name(&self.collection.name)
                        ))
                        .save_file()
                    {
                        if let Err(e) = persistence::save_collection_file(&self.collection, &path) {
                            self.toast(EventLevel::Error, format!("{e:#}"));
                        }
                    }
                }
                ui.separator();
                if ui.button("Open Recordings Folder").clicked() {
                    self.open_recordings_folder();
                    ui.close();
                }
                if ui.button("Open Config Folder").clicked() {
                    let _ = open::that_detached(persistence::config_dir());
                    ui.close();
                }
                ui.separator();
                if ui.button("Settings…").clicked() {
                    self.open_settings();
                    ui.close();
                }
                ui.separator();
                if ui.button("Exit").clicked() {
                    ui.close();
                    self.request_exit(&ctx);
                }
            });
            ui.menu_button("Edit", |ui| {
                if ui
                    .add_enabled(
                        self.can_undo(),
                        egui::Button::new("Undo").shortcut_text("Ctrl+Z"),
                    )
                    .clicked()
                {
                    self.undo();
                    ui.close();
                }
                if ui
                    .add_enabled(
                        !self.redo.is_empty(),
                        egui::Button::new("Redo").shortcut_text("Ctrl+Y"),
                    )
                    .clicked()
                {
                    self.redo();
                    ui.close();
                }
                ui.separator();
                let has_sel = self.selected_item.is_some();
                if ui
                    .add_enabled(has_sel, egui::Button::new("Copy Transform"))
                    .clicked()
                {
                    self.copy_transform();
                    ui.close();
                }
                if ui
                    .add_enabled(
                        has_sel && self.transform_clipboard.is_some(),
                        egui::Button::new("Paste Transform"),
                    )
                    .clicked()
                {
                    self.paste_transform();
                    ui.close();
                }
                ui.separator();
                if ui
                    .add_enabled(
                        has_sel,
                        egui::Button::new("Remove Selected Item").shortcut_text("Del"),
                    )
                    .clicked()
                {
                    self.remove_selected_item();
                    ui.close();
                }
            });
            ui.menu_button("View", |ui| {
                let mut studio = self.settings.studio_mode;
                if ui.checkbox(&mut studio, "Studio Mode").changed() {
                    self.set_studio_mode(studio);
                    ui.close();
                }
                ui.checkbox(&mut self.show_stats, "Stats");
                ui.checkbox(&mut self.show_music, "Music Panel");
                ui.menu_button("Background", |ui| self.background_menu(ui));
                ui.separator();
                let mut adv = simple::advanced(&ctx);
                if ui
                    .checkbox(&mut adv, "Advanced Layout")
                    .on_hover_text("Scenes, sources and the full audio mixer")
                    .changed()
                {
                    simple::set_advanced(&ctx, adv);
                    ui.close();
                }
            });
            ui.menu_button("Tools", |ui| {
                if ui.button("Music / Link Spotify…").clicked() {
                    self.show_music = true;
                    ui.close();
                }
                if ui.button("Refresh Devices").clicked() {
                    self.devices.refresh(self.music.clone(), true);
                    ui.close();
                }
            });
            ui.menu_button("Help", |ui| {
                if ui.button("About").clicked() {
                    self.show_about = true;
                    ui.close();
                }
                if ui.button("Project Website").clicked() {
                    let _ = open::that_detached(env!("CARGO_PKG_REPOSITORY"));
                    ui.close();
                }
                if ui.button("Open Log Instructions").clicked() {
                    self.toast(
                        EventLevel::Info,
                        "Run with RUST_LOG=debug to see detailed logs in the terminal.",
                    );
                    ui.close();
                }
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(RichText::new(format!("Collection: {}", self.collection.name)).weak());
            });
        });
    }

    pub fn open_settings(&mut self) {
        if self.settings_dialog.is_none() {
            self.settings_dialog = Some(settings::SettingsDialog::new(&self.settings));
            self.devices.refresh(self.music.clone(), false);
        }
    }
}

pub fn unique_name<'a>(base: &str, existing: impl Iterator<Item = &'a str> + Clone) -> String {
    if !existing.clone().any(|n| n == base) {
        return base.to_string();
    }
    (2..)
        .map(|i| format!("{base} {i}"))
        .find(|cand| !existing.clone().any(|n| n == cand))
        .unwrap_or_else(|| base.to_string())
}

impl eframe::App for RecorderApp {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.applied_theme != Some(self.settings.theme) {
            theme::apply(&ctx, self.settings.theme);
            self.applied_theme = Some(self.settings.theme);
        }
        self.refresh_engine_state(&ctx);
        // While the window is on screen the engine keeps capturing and drawing
        // for the preview, sizes and meters; hidden (minimized, or a full-screen
        // game in front), it captures only what a recording needs. egui's own
        // minimized flag isn't reliable here, so ask the window system too.
        let hidden = visibility::window_hidden(frame).unwrap_or(false)
            || ctx.input(|i| {
                let v = i.viewport();
                v.minimized == Some(true) || v.occluded == Some(true)
            });
        if hidden != self.was_hidden {
            log::debug!("window {}", if hidden { "hidden" } else { "shown" });
            self.was_hidden = hidden;
        }
        // Without focus (a game on another monitor, say) the preview is drawn
        // a few times a second, leaving the computer to the game.
        let focused = visibility::window_focused(frame)
            .unwrap_or_else(|| ctx.input(|i| i.viewport().focused.unwrap_or(true)));
        if focused != self.was_focused {
            log::debug!("window {}", if focused { "focused" } else { "in the background" });
            self.was_focused = focused;
        }
        if !hidden {
            self.engine.want_frames(focused);
        }
        self.handle_close_request(&ctx);
        self.handle_hotkeys(&ctx);

        egui::Panel::top("menu_bar").show(ui, |ui| self.menu_bar(ui));
        if !simple::advanced(&ctx) {
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::new()
                        .fill(theme::canvas_bg(&ctx))
                        .inner_margin(0),
                )
                .show(ui, |ui| self.simple_screen(ui));
        } else {
            egui::Panel::bottom("status_bar")
                .exact_size(26.0)
                .show(ui, |ui| self.status_bar(ui));
            egui::Panel::bottom("docks")
                .resizable(true)
                .default_size(250.0)
                .size_range(150.0..=600.0)
                .show(ui, |ui| self.docks(ui));
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::new()
                        .fill(theme::canvas_bg(&ctx))
                        .inner_margin(6),
                )
                .show(ui, |ui| {
                    // Background goes down first so the preview covers the middle.
                    let painter = ui.painter().clone();
                    self.paint_background(&ctx, &painter, ui.max_rect());
                    self.central(ui)
                });
        }

        self.properties_window(&ctx);
        self.settings_window(&ctx);
        self.music_window(&ctx);
        self.about_window(&ctx);
        self.stats_window(&ctx);
        self.rename_dialog(&ctx);
        self.exit_dialog(&ctx);
        self.toasts_overlay(&ctx);

        self.after_frame(&ctx);
        ctx.request_repaint_after(self.redraw_interval(&ctx));
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        log::info!("exiting: saving state and stopping outputs");
        if self.collection != self.last_sent {
            self.engine.set_collection(&self.collection);
        }
        self.settings.music = self.music.settings();
        let _ = persistence::save_settings(&self.settings);
        let _ = persistence::save_collection(&self.collection);
        self.engine.send(Command::StopRecording);
        self.engine.shutdown(Duration::from_secs(20));
    }
}

impl RecorderApp {
    fn docks(&mut self, ui: &mut egui::Ui) {
        // Take exactly the panel's space so the resizable panel never grows by itself.
        // Allocating anything smaller than the full rect makes the panel record a
        // smaller size each frame, so it creeps back down after being dragged up.
        let full = ui.available_rect_before_wrap();
        ui.allocate_rect(full, egui::Sense::hover());
        let area = full.shrink2(egui::vec2(0.0, 2.0));
        let spacing = 6.0;
        // Scenes, Sources, Music, Audio Mixer, Scene Transitions, Controls.
        let widths = [0.12, 0.17, 0.19, 0.26, 0.11, 0.15];
        let usable = area.width() - spacing * (widths.len() as f32 - 1.0);
        let mut x = area.left();
        for (i, w) in widths.iter().enumerate() {
            let width = if i + 1 == widths.len() {
                area.right() - x
            } else {
                (usable * w).floor()
            };
            let rect = egui::Rect::from_min_size(
                egui::pos2(x, area.top()),
                egui::vec2(width, area.height()),
            );
            x += width + spacing;
            match i {
                0 => widgets::dock(ui, rect, "Scenes", |ui| self.scenes_dock(ui)),
                1 => widgets::dock(ui, rect, "Sources", |ui| self.sources_dock(ui)),
                2 => widgets::dock(ui, rect, "Music", |ui| self.music_dock(ui)),
                3 => widgets::dock(ui, rect, "Audio Mixer", |ui| self.mixer_dock(ui)),
                4 => widgets::dock(ui, rect, "Scene Transitions", |ui| {
                    self.transitions_dock(ui)
                }),
                _ => widgets::dock(ui, rect, "Controls", |ui| self.controls_dock(ui)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::RateMeter;
    use std::time::{Duration, Instant};

    /// ffmpeg reports its frame count twice a second; the meter reads it every
    /// UI frame and must show the real rate, not the jitter between reports.
    #[test]
    fn rate_meter_measures_between_reports() {
        let t0 = Instant::now();
        let mut m = RateMeter::default();
        let mut shown = Vec::new();
        for ms in (0..6000u64).step_by(16) {
            // Counts as ffmpeg reports them: 30 frames per half second, 60 fps.
            let reported = ms / 500 * 30;
            m.update(Some(reported), t0 + Duration::from_millis(ms));
            if let Some(r) = m.rate {
                shown.push(r);
            }
        }
        assert!(!shown.is_empty());
        for r in shown {
            assert!((r - 60.0).abs() < 0.5, "{r}");
        }
        m.update(None, t0 + Duration::from_secs(7));
        assert_eq!(m.rate, None, "cleared when the recording stops");
    }
}
