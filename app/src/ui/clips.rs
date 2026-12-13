//! Clips library: recordings, saved replays and screenshots found in the
//! recordings folder, newest first, as a grid of thumbnail cards. Thumbnails
//! and lengths come from ffmpeg on a background thread.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crossbeam_channel::{Receiver, Sender};
use egui::{pos2, vec2, Color32, CornerRadius, FontId, Rect, RichText, Sense, Stroke, TextureHandle};

use super::theme;

const THUMB_W: usize = 320;
const THUMB_H: usize = 180;
const CARD_W: f32 = 248.0;
const GAP: f32 = 14.0;
/// How often the folder is re-read while the Clips page is open.
const RESCAN: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Recording,
    Replay,
    Screenshot,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Kind::Recording => "Recording",
            Kind::Replay => "Replay",
            Kind::Screenshot => "Screenshot",
        }
    }

    fn color(self) -> Color32 {
        match self {
            Kind::Recording => Color32::from_rgb(0x5a, 0x5f, 0x6e),
            Kind::Replay => theme::accent(),
            Kind::Screenshot => Color32::from_rgb(0x3d, 0x7d, 0xd8),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Filter {
    #[default]
    All,
    Recordings,
    Replays,
    Screenshots,
}

impl Filter {
    const ALL: [Filter; 4] = [Filter::All, Filter::Recordings, Filter::Replays, Filter::Screenshots];

    fn label(self) -> &'static str {
        match self {
            Filter::All => "All",
            Filter::Recordings => "Recordings",
            Filter::Replays => "Replays",
            Filter::Screenshots => "Screenshots",
        }
    }

    fn keeps(self, k: Kind) -> bool {
        match self {
            Filter::All => true,
            Filter::Recordings => k == Kind::Recording,
            Filter::Replays => k == Kind::Replay,
            Filter::Screenshots => k == Kind::Screenshot,
        }
    }
}

#[derive(Clone, Debug)]
struct Clip {
    path: PathBuf,
    name: String,
    kind: Kind,
    size: u64,
    modified: SystemTime,
}

impl Clip {
    /// Still being written (a recording in progress): no thumbnail yet.
    fn busy(&self) -> bool {
        self.modified.elapsed().map(|d| d < Duration::from_secs(3)).unwrap_or(false)
    }
}

/// What the worker found for one file.
struct Probe {
    image: Option<egui::ColorImage>,
    duration: Option<Duration>,
}

struct Worker {
    tx: Sender<PathBuf>,
    rx: Receiver<(PathBuf, Probe)>,
}

#[derive(Default)]
pub struct ClipsLib {
    clips: Vec<Clip>,
    dirs: Vec<PathBuf>,
    scanned: Option<Instant>,
    filter: Filter,
    textures: HashMap<PathBuf, TextureHandle>,
    durations: HashMap<PathBuf, Duration>,
    /// File size each path had when its thumbnail was requested.
    requested: HashMap<PathBuf, u64>,
    worker: Option<Worker>,
}

impl ClipsLib {
    fn rescan(&mut self, dirs: &[PathBuf]) {
        self.dirs = dirs.to_vec();
        self.scanned = Some(Instant::now());
        let mut clips = Vec::new();
        for rd in dirs.iter().filter_map(|d| std::fs::read_dir(d).ok()) {
            for e in rd.flatten() {
                let Ok(meta) = e.metadata() else { continue };
                if !meta.is_file() {
                    continue;
                }
                let path = e.path();
                let Some(kind) = kind_of(&path) else { continue };
                clips.push(Clip {
                    name: path
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    path,
                    kind,
                    size: meta.len(),
                    modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                });
            }
        }
        clips.sort_by_key(|c| std::cmp::Reverse(c.modified));
        self.clips = clips;
    }

    fn request(&mut self, ctx: &egui::Context, clip: &Clip) {
        if clip.busy() || self.requested.get(&clip.path) == Some(&clip.size) {
            return;
        }
        self.requested.insert(clip.path.clone(), clip.size);
        let worker = self.worker.get_or_insert_with(|| spawn_worker(ctx.clone()));
        let _ = worker.tx.send(clip.path.clone());
    }

    fn collect(&mut self, ctx: &egui::Context) {
        let Some(w) = &self.worker else { return };
        while let Ok((path, probe)) = w.rx.try_recv() {
            if let Some(img) = probe.image {
                let tex = ctx.load_texture(
                    format!("clip:{}", path.display()),
                    img,
                    egui::TextureOptions::LINEAR,
                );
                self.textures.insert(path.clone(), tex);
            }
            if let Some(d) = probe.duration {
                self.durations.insert(path, d);
            }
        }
    }
}

fn kind_of(path: &Path) -> Option<Kind> {
    let ext = path.extension()?.to_string_lossy().to_ascii_lowercase();
    let name = path.file_name()?.to_string_lossy();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" => Some(Kind::Screenshot),
        "mp4" | "mkv" | "mov" | "flv" | "ts" | "webm" => Some(if name.starts_with("Replay ") {
            Kind::Replay
        } else {
            Kind::Recording
        }),
        _ => None,
    }
}

fn spawn_worker(ctx: egui::Context) -> Worker {
    let (tx, req_rx) = crossbeam_channel::unbounded::<PathBuf>();
    let (done_tx, rx) = crossbeam_channel::unbounded();
    std::thread::Builder::new()
        .name("clip-thumbs".into())
        .spawn(move || {
            for path in req_rx {
                let probe = probe(&path);
                if done_tx.send((path, probe)).is_err() {
                    break;
                }
                ctx.request_repaint();
            }
        })
        .expect("spawn thumbnail thread");
    Worker { tx, rx }
}

/// One frame (1 s in for videos), letterboxed to 320x180 RGBA, plus the
/// length ffmpeg reports.
fn probe(path: &Path) -> Probe {
    let video = kind_of(path) != Some(Kind::Screenshot);
    let mut out = run_ffmpeg(path, video);
    if video && out.as_ref().map(|o| o.0.is_none()).unwrap_or(true) {
        // Shorter than a second: take the first frame instead.
        out = run_ffmpeg(path, false);
    }
    let (image, duration) = out.unwrap_or((None, None));
    Probe {
        image,
        duration: if video { duration } else { None },
    }
}

fn run_ffmpeg(path: &Path, seek: bool) -> Option<(Option<egui::ColorImage>, Option<Duration>)> {
    let bin = std::env::var_os("RECORDER_FFMPEG").unwrap_or_else(|| "ffmpeg".into());
    let mut cmd = std::process::Command::new(bin);
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "info"]);
    if seek {
        cmd.args(["-ss", "1"]);
    }
    cmd.arg("-i").arg(path).args([
        "-frames:v",
        "1",
        "-vf",
        "scale=320:180:force_original_aspect_ratio=decrease,pad=320:180:(ow-iw)/2:(oh-ih)/2:color=black",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "rgba",
        "-",
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd.output().ok()?;
    let image = (out.stdout.len() == THUMB_W * THUMB_H * 4)
        .then(|| egui::ColorImage::from_rgba_unmultiplied([THUMB_W, THUMB_H], &out.stdout));
    let duration = parse_duration(&String::from_utf8_lossy(&out.stderr));
    Some((image, duration))
}

/// Reads "Duration: 00:01:23.45" from ffmpeg's log.
fn parse_duration(log: &str) -> Option<Duration> {
    let s = log.split("Duration: ").nth(1)?;
    let hms = s.split(',').next()?.trim();
    let mut parts = hms.split(':');
    let h: f64 = parts.next()?.parse().ok()?;
    let m: f64 = parts.next()?.parse().ok()?;
    let sec: f64 = parts.next()?.parse().ok()?;
    Some(Duration::from_secs_f64(h * 3600.0 + m * 60.0 + sec))
}

fn fmt_len(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

pub fn fmt_size(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1e9 {
        format!("{:.1} GB", b / 1e9)
    } else if b >= 1e6 {
        format!("{:.1} MB", b / 1e6)
    } else {
        format!("{:.0} KB", b / 1e3)
    }
}

fn show_in_folder(path: &Path) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer")
            .arg(format!("/select,{}", path.display()))
            .spawn();
    }
    #[cfg(not(windows))]
    if let Some(dir) = path.parent() {
        let _ = open::that_detached(dir);
    }
}

/// The Clips page.
/// `dirs`: every folder clips are saved to (recordings, and replays when
/// they go elsewhere); all are listed together, newest first.
pub fn page(ui: &mut egui::Ui, lib: &mut ClipsLib, dirs: &[PathBuf]) -> PageAction {
    let ctx = ui.ctx().clone();
    let stale = lib.dirs != dirs || lib.scanned.map(|t| t.elapsed() >= RESCAN).unwrap_or(true);
    if stale {
        lib.rescan(dirs);
    }
    lib.collect(&ctx);
    ctx.request_repaint_after(RESCAN);
    let mut action = PageAction::None;

    egui::Frame::new().inner_margin(egui::Margin::symmetric(24, 18)).show(ui, |ui| {
        // Header on a dark see-through bar: title and count, filters on the right.
        let glass = theme::glass();
        egui::Frame::new()
            .fill(glass)
            .corner_radius(10)
            .inner_margin(egui::Margin::symmetric(14, 10))
            .show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Clips").size(26.0).strong().color(Color32::WHITE));
            let shown = lib.clips.iter().filter(|c| lib.filter.keeps(c.kind)).count();
            ui.label(RichText::new(format!("{shown}")).size(15.0).weak());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Open folder").clicked() {
                    action = PageAction::OpenFolder;
                }
                if ui.button("Refresh").on_hover_text("Read the folder again").clicked() {
                    lib.rescan(dirs);
                }
                ui.add_space(8.0);
                for f in Filter::ALL.iter().rev() {
                    ui.selectable_value(&mut lib.filter, *f, f.label());
                }
            });
        });
        let folders: Vec<String> = dirs.iter().map(|d| d.display().to_string()).collect();
        ui.label(RichText::new(folders.join("  ·  ")).small().weak());
            });
        ui.add_space(12.0);

        let clips: Vec<Clip> = lib.clips.iter().filter(|c| lib.filter.keeps(c.kind)).cloned().collect();
        if clips.is_empty() {
            ui.add_space(60.0);
            egui::Frame::new().fill(glass).corner_radius(10).inner_margin(16).show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.label(RichText::new("Nothing here yet").size(18.0).color(Color32::WHITE));
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Recordings, saved replays and screenshots show up here.").weak(),
                );
            });
            });
            return;
        }

        egui::ScrollArea::vertical()
            .id_salt("clips_grid")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let avail = ui.available_width();
                let cols = (((avail + GAP) / (CARD_W + GAP)).floor() as usize).max(1);
                let card_w = ((avail - GAP * (cols as f32 - 1.0)) / cols as f32).min(320.0);
                for row in clips.chunks(cols) {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = GAP;
                        for clip in row {
                            lib.request(&ctx, clip);
                            card(ui, lib, clip, card_w);
                        }
                    });
                    ui.add_space(GAP);
                }
            });
    });
    action
}

pub enum PageAction {
    None,
    OpenFolder,
}

fn card(ui: &mut egui::Ui, lib: &ClipsLib, clip: &Clip, w: f32) {
    let thumb_h = w * 9.0 / 16.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, thumb_h + 54.0), Sense::click());
    let p = ui.painter_at(rect.expand(2.0));
    let hovered = resp.hovered();
    let r = CornerRadius::same(8);

    p.rect_filled(rect, r, theme::deep_alpha(225));
    let thumb = Rect::from_min_size(rect.min, vec2(w, thumb_h));
    let tr = CornerRadius { nw: 8, ne: 8, sw: 0, se: 0 };
    match lib.textures.get(&clip.path) {
        Some(tex) => {
            p.add(
                egui::epaint::RectShape::filled(thumb, tr, Color32::WHITE)
                    .with_texture(tex.id(), Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0))),
            );
        }
        None => {
            p.rect_filled(thumb, tr, theme::palette().mid);
            let msg = if clip.busy() { "Recording…" } else { "Loading…" };
            p.text(thumb.center(), egui::Align2::CENTER_CENTER, msg, FontId::proportional(12.0), Color32::from_gray(120));
        }
    }

    // Kind badge, top left.
    let font = FontId::proportional(11.0);
    let g = p.layout_no_wrap(clip.kind.label().to_owned(), font.clone(), Color32::WHITE);
    let badge = Rect::from_min_size(thumb.min + vec2(8.0, 8.0), g.size() + vec2(12.0, 4.0));
    p.rect_filled(badge, 4, clip.kind.color());
    p.galley(badge.min + vec2(6.0, 2.0), g, Color32::WHITE);

    // Length, bottom right.
    if let Some(d) = lib.durations.get(&clip.path) {
        let g = p.layout_no_wrap(fmt_len(*d), font, Color32::WHITE);
        let size = g.size() + vec2(10.0, 4.0);
        let b = Rect::from_min_size(thumb.max - size - vec2(8.0, 8.0), size);
        p.rect_filled(b, 4, Color32::from_black_alpha(190));
        p.galley(b.min + vec2(5.0, 2.0), g, Color32::WHITE);
    }

    if hovered {
        // Play mark in the middle of the thumbnail.
        let c = thumb.center();
        p.circle_filled(c, 20.0, Color32::from_black_alpha(150));
        if clip.kind != Kind::Screenshot {
            p.add(egui::Shape::convex_polygon(
                vec![c + vec2(-6.0, -9.0), c + vec2(10.0, 0.0), c + vec2(-6.0, 9.0)],
                Color32::WHITE,
                Stroke::NONE,
            ));
        } else {
            p.circle_stroke(c, 8.0, Stroke::new(2.0, Color32::WHITE));
        }
    }

    // Name and details.
    let text_x = rect.left() + 10.0;
    let name = p.layout_job({
        let mut job = egui::text::LayoutJob::simple_singleline(
            clip.name.clone(),
            FontId::proportional(13.0),
            Color32::from_gray(235),
        );
        job.wrap = egui::text::TextWrapping::truncate_at_width(w - 20.0);
        job
    });
    p.galley(pos2(text_x, thumb.bottom() + 9.0), name, Color32::from_gray(235));
    let when = chrono::DateTime::<chrono::Local>::from(clip.modified).format("%Y-%m-%d %H:%M");
    p.text(
        pos2(text_x, thumb.bottom() + 30.0),
        egui::Align2::LEFT_TOP,
        format!("{when}  ·  {}", fmt_size(clip.size)),
        FontId::proportional(11.5),
        Color32::from_gray(200),
    );

    let border = if hovered {
        Stroke::new(1.5, theme::accent())
    } else {
        Stroke::new(1.5, theme::palette().line)
    };
    p.rect_stroke(rect, r, border, egui::StrokeKind::Inside);

    let resp = resp.on_hover_text(clip.path.display().to_string());
    if resp.clicked() {
        let _ = open::that_detached(&clip.path);
    }
    resp.context_menu(|ui| {
        if ui.button("Open").clicked() {
            let _ = open::that_detached(&clip.path);
            ui.close();
        }
        if ui.button("Show in folder").clicked() {
            show_in_folder(&clip.path);
            ui.close();
        }
        if ui.button("Copy path").clicked() {
            ui.ctx().copy_text(clip.path.display().to_string());
            ui.close();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_ffmpeg_duration() {
        let log = "Input #0, matroska,webm, from 'a.mkv':\n  Duration: 00:08:32.57, start: 0.000000, bitrate: 6000 kb/s";
        assert_eq!(parse_duration(log), Some(Duration::from_secs_f64(512.57)));
        assert_eq!(parse_duration("no duration here"), None);
        assert_eq!(fmt_len(Duration::from_secs(512)), "8:32");
        assert_eq!(fmt_len(Duration::from_secs(3725)), "1:02:05");
    }

    #[test]
    fn sorts_files_into_kinds() {
        assert_eq!(kind_of(Path::new("Replay 2026-12-13 10-00-00.mp4")), Some(Kind::Replay));
        assert_eq!(kind_of(Path::new("2026-12-13 10-00-00.MKV")), Some(Kind::Recording));
        assert_eq!(kind_of(Path::new("Screenshot 2026-12-13.png")), Some(Kind::Screenshot));
        assert_eq!(kind_of(Path::new("desktop.ini")), None);
        assert!(Filter::Replays.keeps(Kind::Replay) && !Filter::Replays.keeps(Kind::Recording));
    }
}
