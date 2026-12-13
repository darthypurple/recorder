//! Performance page: live CPU, memory and graphics card use of Hug UI, its
//! ffmpeg encoders and the whole PC, plus how the video pipeline keeps up.
//!
//! A background thread samples once a second, and only while the page is
//! open, so the numbers cost nothing the rest of the time.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{pos2, vec2, Color32, RichText, Sense, Stroke};
use parking_lot::Mutex;

use super::theme;

/// Seconds of history the graphs show.
const HISTORY: usize = 60;
const SAMPLE_EVERY: Duration = Duration::from_secs(1);
/// The sampler sleeps once the page has not been drawn for this long.
const IDLE_AFTER: Duration = Duration::from_secs(3);
const MIN_CARD_W: f32 = 300.0;

/// One graphics card reading from `nvidia-smi`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Gpu {
    pub name: String,
    /// Overall 3D/compute load, percent.
    pub util: f32,
    /// Video encoder (NVENC) load, percent.
    pub enc_util: f32,
    pub mem_used_mb: u64,
    pub mem_total_mb: u64,
    pub temp_c: f32,
}

#[derive(Clone, Default)]
pub struct Snapshot {
    /// When the first reading arrived; `None` until then.
    pub at: Option<Instant>,
    pub cpu_name: String,
    pub threads: usize,
    /// Hug UI itself: memory in bytes and CPU as a share of the whole PC.
    pub app_mem: u64,
    pub app_cpu: f32,
    /// ffmpeg encoders and other child processes, added together.
    pub enc_count: usize,
    pub enc_mem: u64,
    pub enc_cpu: f32,
    pub sys_cpu: f32,
    pub sys_mem_used: u64,
    pub sys_mem_total: u64,
    pub gpu: Option<Gpu>,
    pub hist_app_cpu: VecDeque<f32>,
    pub hist_sys_cpu: VecDeque<f32>,
    /// Hug UI plus encoders, MB.
    pub hist_app_mem: VecDeque<f32>,
    pub hist_sys_mem: VecDeque<f32>,
    pub hist_gpu: VecDeque<f32>,
    pub hist_enc: VecDeque<f32>,
}

fn push(h: &mut VecDeque<f32>, v: f32) {
    if h.len() == HISTORY {
        h.pop_front();
    }
    h.push_back(v);
}

/// Owns the sampler thread; lives in the app state.
#[derive(Default)]
pub struct Perf {
    shared: Arc<Mutex<Snapshot>>,
    seen: Arc<Mutex<Option<Instant>>>,
    started: bool,
}

impl Perf {
    /// Marks the page as visible (starting the sampler the first time) and
    /// returns the latest readings.
    pub fn snapshot(&mut self) -> Snapshot {
        *self.seen.lock() = Some(Instant::now());
        if !self.started {
            self.started = true;
            let shared = self.shared.clone();
            let seen = self.seen.clone();
            let spawned = std::thread::Builder::new()
                .name("perf-sampler".into())
                .spawn(move || sampler(&shared, &seen));
            if let Err(e) = spawned {
                log::warn!("performance sampler failed to start: {e}");
            }
        }
        self.shared.lock().clone()
    }
}

fn sampler(shared: &Mutex<Snapshot>, seen: &Mutex<Option<Instant>>) {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System};
    let Ok(mut sys) = System::new() else {
        log::warn!("performance: system information unavailable");
        return;
    };
    let me = sysinfo::get_current_pid().ok();
    // `None` until tried; `Some(false)` once nvidia-smi is known missing.
    let mut has_smi: Option<bool> = None;
    let mut tick = 0u64;
    loop {
        let visible = seen
            .lock()
            .map(|t| t.elapsed() < IDLE_AFTER)
            .unwrap_or(false);
        if !visible {
            std::thread::sleep(Duration::from_millis(250));
            continue;
        }
        let started = Instant::now();
        sys.refresh_cpu_usage();
        sys.refresh_memory();
        sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing().with_cpu().with_memory(),
        );
        let threads = sys.cpus().len().max(1);
        let share = |cpu: f32| cpu / threads as f32;

        let (mut app_mem, mut app_cpu) = (0, 0.0);
        let (mut enc_count, mut enc_mem, mut enc_cpu) = (0, 0, 0.0);
        if let Some(me) = me {
            if let Some(p) = sys.process(me) {
                app_mem = p.memory();
                app_cpu = share(p.cpu_usage());
            }
            // Everything started by Hug UI (ffmpeg encoders, probes), at any depth.
            let mut family = vec![me];
            let mut grew = true;
            while grew {
                grew = false;
                for (pid, p) in sys.processes() {
                    if !family.contains(pid) && p.parent().is_some_and(|pp| family.contains(&pp)) {
                        family.push(*pid);
                        grew = true;
                        // Only the encoders, not e.g. an Explorer window from "Open folder".
                        if is_ffmpeg(p.name()) {
                            enc_count += 1;
                            enc_mem += p.memory();
                            enc_cpu += share(p.cpu_usage());
                        }
                    }
                }
            }
        }

        // nvidia-smi takes ~50 ms; every other second is plenty.
        let gpu = if has_smi != Some(false) && tick.is_multiple_of(2) {
            let g = query_gpu();
            if has_smi.is_none() {
                has_smi = Some(g.is_some());
            }
            Some(g)
        } else {
            None
        };

        {
            let mut s = shared.lock();
            if s.at.is_none() {
                s.at = Some(Instant::now());
                s.cpu_name = sys
                    .cpus()
                    .first()
                    .map(|c| c.brand().trim().to_owned())
                    .unwrap_or_default();
            }
            s.threads = threads;
            s.app_mem = app_mem;
            s.app_cpu = app_cpu;
            s.enc_count = enc_count;
            s.enc_mem = enc_mem;
            s.enc_cpu = enc_cpu;
            s.sys_cpu = sys.global_cpu_usage();
            s.sys_mem_used = sys.used_memory();
            s.sys_mem_total = sys.total_memory();
            if let Some(g) = gpu {
                s.gpu = g;
            }
            let (a, c, m) = (
                s.app_cpu + s.enc_cpu,
                s.sys_cpu,
                (s.app_mem + s.enc_mem) as f32 / 1e6,
            );
            let sm = s.sys_mem_used as f32 / 1e6;
            push(&mut s.hist_app_cpu, a);
            push(&mut s.hist_sys_cpu, c);
            push(&mut s.hist_app_mem, m);
            push(&mut s.hist_sys_mem, sm);
            let (gu, ge) = s
                .gpu
                .as_ref()
                .map(|g| (g.util, g.enc_util))
                .unwrap_or_default();
            push(&mut s.hist_gpu, gu);
            push(&mut s.hist_enc, ge);
        }
        tick += 1;
        std::thread::sleep(SAMPLE_EVERY.saturating_sub(started.elapsed()));
    }
}

/// True for ffmpeg's process name ("ffmpeg.exe" on Windows, "ffmpeg" elsewhere).
fn is_ffmpeg(name: &std::ffi::OsStr) -> bool {
    let n = name.to_string_lossy().to_ascii_lowercase();
    n == "ffmpeg" || n == "ffmpeg.exe"
}

fn query_gpu() -> Option<Gpu> {
    let mut cmd = std::process::Command::new("nvidia-smi");
    cmd.args([
        "--query-gpu=name,utilization.gpu,utilization.encoder,memory.used,memory.total,temperature.gpu",
        "--format=csv,noheader,nounits",
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse_gpu(String::from_utf8_lossy(&out.stdout).lines().next()?)
}

/// Parses one `nvidia-smi --format=csv,noheader,nounits` line. Fields the
/// card does not report ("[N/A]") read as zero.
fn parse_gpu(line: &str) -> Option<Gpu> {
    let f: Vec<&str> = line.split(',').map(str::trim).collect();
    if f.len() < 6 || f[0].is_empty() {
        return None;
    }
    let num = |s: &str| s.parse::<f32>().unwrap_or(0.0);
    Some(Gpu {
        name: f[0].to_owned(),
        util: num(f[1]),
        enc_util: num(f[2]),
        mem_used_mb: num(f[3]) as u64,
        mem_total_mb: num(f[4]) as u64,
        temp_c: num(f[5]),
    })
}

/// Bytes as "512 MB" or "1.25 GB".
pub fn fmt_mem(b: u64) -> String {
    let mb = b as f64 / 1_048_576.0;
    if mb < 1000.0 {
        format!("{mb:.0} MB")
    } else {
        format!("{:.2} GB", mb / 1024.0)
    }
}

/// What the video pipeline is doing, read from the engine by the caller.
pub struct VideoInfo {
    pub fps: f32,
    pub target_fps: u32,
    pub render_ms: f32,
    pub skipped: u64,
    pub total: u64,
    pub canvas: (u32, u32),
    pub output: (u32, u32),
    pub encoder: &'static str,
    /// Dropped and total frames of the running recording.
    pub recording: Option<(u64, u64)>,
    pub disk_free: Option<u64>,
}

pub fn page(ui: &mut egui::Ui, perf: &mut Perf, v: &VideoInfo) {
    let s = perf.snapshot();
    ui.ctx().request_repaint_after(SAMPLE_EVERY);
    let glass = theme::glass();

    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
    egui::Frame::new().inner_margin(egui::Margin::symmetric(24, 18)).show(ui, |ui| {
        egui::Frame::new()
            .fill(glass)
            .corner_radius(10)
            .inner_margin(egui::Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Performance").size(26.0).strong().color(Color32::WHITE));
                    ui.add_space(8.0);
                    let (msg, col) = health(&s, v);
                    ui.label(RichText::new(msg).size(15.0).color(col));
                });
                ui.label(RichText::new("Live readings, updated every second").small().weak());
            });
        ui.add_space(12.0);

        if s.at.is_none() {
            ui.label(RichText::new("Taking the first readingâ€¦").weak());
            return;
        }

        let mut cards: Vec<(&str, CardBody<'_>)> = Vec::new();
        cards.push(("Hug UI", Box::new(|ui| {
                big(ui, &fmt_mem(s.app_mem + s.enc_mem), "memory in use");
                row(ui, "App", &fmt_mem(s.app_mem));
                let enc = if s.enc_count == 0 {
                    "not running".to_owned()
                } else {
                    fmt_mem(s.enc_mem)
                };
                row(ui, "Encoders (ffmpeg)", &enc)
                    .on_hover_text("ffmpeg runs while you record or Instant Replay is on");
                row(ui, "CPU", &format!("{:.1}%", s.app_cpu + s.enc_cpu));
                ui.add_space(4.0);
                graph(ui, &s.hist_app_mem, None, theme::accent(), "MB");
        })));

        cards.push(("Processor", Box::new(|ui| {
                big(ui, &format!("{:.0}%", s.sys_cpu), "whole PC");
                row(ui, "Hug UI share", &format!("{:.1}%", s.app_cpu + s.enc_cpu));
                row(ui, "Threads", &s.threads.to_string());
                ui.label(RichText::new(&s.cpu_name).small().weak());
                ui.add_space(4.0);
                graph2(ui, &s.hist_sys_cpu, &s.hist_app_cpu, 100.0, "%");
        })));

        cards.push(("Memory (RAM)", Box::new(|ui| {
                let pct = pct(s.sys_mem_used, s.sys_mem_total);
                big(ui, &format!("{pct:.0}%"), "of RAM used");
                row(ui, "Used", &fmt_mem(s.sys_mem_used));
                row(ui, "Total", &fmt_mem(s.sys_mem_total));
                row(ui, "Free", &fmt_mem(s.sys_mem_total.saturating_sub(s.sys_mem_used)));
                ui.add_space(4.0);
                graph(ui, &s.hist_sys_mem, Some(s.sys_mem_total as f32 / 1e6), theme::accent(), "MB");
        })));

        cards.push(("Graphics card", Box::new(|ui| match &s.gpu {
                Some(g) => {
                    big(ui, &format!("{:.0}%", g.util), "GPU load");
                    row(ui, "Video encoder (NVENC)", &format!("{:.0}%", g.enc_util));
                    row(
                        ui,
                        "Video memory",
                        &format!("{:.1} / {:.1} GB", g.mem_used_mb as f32 / 1024.0, g.mem_total_mb as f32 / 1024.0),
                    );
                    row(ui, "Temperature", &format!("{:.0} Â°C", g.temp_c));
                    ui.label(RichText::new(&g.name).small().weak());
                    ui.add_space(4.0);
                    graph2(ui, &s.hist_gpu, &s.hist_enc, 100.0, "%");
                }
                None => {
                    ui.label(RichText::new("No NVIDIA card readings").weak());
                    ui.label(
                        RichText::new("GPU numbers come from nvidia-smi, which comes with the NVIDIA driver.")
                            .small()
                            .weak(),
                    );
                }
        })));

        cards.push(("Video", Box::new(|ui| {
                let behind = v.fps + 1.0 < v.target_fps as f32;
                ui.horizontal(|ui| {
                    let col = if behind { theme::WARN } else { Color32::WHITE };
                    ui.label(RichText::new(format!("{:.0}", v.fps)).size(28.0).strong().color(col));
                    ui.label(RichText::new(format!("/ {} fps", v.target_fps)).weak());
                });
                let budget = 1000.0 / v.target_fps.max(1) as f32;
                row(ui, "Frame time", &format!("{:.1} ms of {budget:.1} ms", v.render_ms))
                    .on_hover_text("Time to build one frame. It has to fit in the budget to hold the frame rate.");
                let skip_pct = if v.total > 0 { v.skipped as f64 * 100.0 / v.total as f64 } else { 0.0 };
                row(ui, "Skipped (lag)", &format!("{} ({skip_pct:.1}%)", v.skipped))
                    .on_hover_text("Frames repeated because the PC could not build them in time");
                row(ui, "Canvas", &format!("{}Ã—{}", v.canvas.0, v.canvas.1));
                row(ui, "Recorded at", &format!("{}Ã—{}", v.output.0, v.output.1));
                row(ui, "Encoder", v.encoder);
        })));


        // A grid that fills the width: as many columns as fit.
        let gap = 12.0;
        let avail = ui.available_width();
        let cols = (((avail + gap) / (MIN_CARD_W + gap)).floor() as usize).clamp(1, cards.len());
        let w = ((avail - gap * (cols - 1) as f32) / cols as f32).floor();
        let mut cards = cards.into_iter().peekable();
        while cards.peek().is_some() {
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for (title, add) in cards.by_ref().take(cols) {
                    card(ui, w, title, add);
                }
            });
            ui.add_space(gap);
        }
    });
    });
}

/// What a card draws inside its frame.
type CardBody<'a> = Box<dyn FnOnce(&mut egui::Ui) + 'a>;

fn pct(used: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        used as f64 * 100.0 / total as f64
    }
}

/// One-line verdict for the header: the most pressing problem, if any.
fn health(s: &Snapshot, v: &VideoInfo) -> (String, Color32) {
    let warn = |m: &str| (format!("Â· {m}"), theme::WARN);
    if s.at.is_none() {
        return (String::new(), Color32::WHITE);
    }
    if let Some((dropped, frames)) = v.recording {
        if frames > 0 && dropped * 100 > frames {
            return warn("the encoder is dropping frames");
        }
    }
    // The measured rate reads 0 for the first moment; judge it after ~2 s.
    let warmed_up = v.total >= u64::from(v.target_fps) * 2;
    if warmed_up && v.fps + 1.0 < v.target_fps as f32 {
        return warn("video is running below its frame rate");
    }
    if pct(s.sys_mem_used, s.sys_mem_total) > 90.0 {
        return warn("RAM is almost full");
    }
    if s.sys_cpu > 90.0 {
        return warn("the processor is maxed out");
    }
    if s.gpu
        .as_ref()
        .is_some_and(|g| g.util > 95.0 || g.enc_util > 90.0)
    {
        return warn("the graphics card is maxed out");
    }
    if v.disk_free.is_some_and(|f| f < 5_000_000_000) {
        return warn("disk space is low");
    }
    (
        "Â· everything is running smoothly".into(),
        Color32::from_rgb(120, 220, 150),
    )
}

fn card(ui: &mut egui::Ui, width: f32, title: &str, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(theme::glass())
        .corner_radius(10)
        .inner_margin(14)
        .show(ui, |ui| {
            ui.set_width(width - 28.0);
            ui.set_min_height(244.0);
            ui.vertical(|ui| {
                ui.label(
                    RichText::new(title.to_uppercase())
                        .small()
                        .strong()
                        .color(theme::accent()),
                );
                ui.add_space(2.0);
                add(ui);
            });
        });
}

fn big(ui: &mut egui::Ui, value: &str, caption: &str) {
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(value)
                .size(28.0)
                .strong()
                .color(Color32::WHITE),
        );
        ui.label(RichText::new(caption).weak());
    });
}

fn row(ui: &mut egui::Ui, label: &str, value: &str) -> egui::Response {
    ui.horizontal(|ui| {
        ui.label(RichText::new(label).weak());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(RichText::new(value).monospace().color(Color32::WHITE));
        });
    })
    .response
}

/// A filled line graph of the last minute. `max` fixes the top of the scale;
/// `None` scales to the highest value shown.
fn graph(ui: &mut egui::Ui, data: &VecDeque<f32>, max: Option<f32>, col: Color32, unit: &str) {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 44.0), Sense::hover());
    let p = ui.painter_at(rect);
    p.rect_filled(rect, 4, Color32::from_black_alpha(60));
    let top = max.unwrap_or_else(|| data.iter().copied().fold(1.0, f32::max) * 1.15);
    let pts = line(rect, data, top);
    if pts.len() > 1 {
        // The area under a line graph is not convex, so fill it one convex
        // strip per segment.
        let fill = col.gamma_multiply(0.18);
        for w in pts.windows(2) {
            let strip = vec![
                w[0],
                w[1],
                pos2(w[1].x, rect.bottom()),
                pos2(w[0].x, rect.bottom()),
            ];
            p.add(egui::Shape::convex_polygon(strip, fill, Stroke::NONE));
        }
        p.add(egui::Shape::line(pts, Stroke::new(1.5, col)));
    }
    if let Some(last) = data.back() {
        resp.on_hover_text(format!("Now {last:.0} {unit} Â· last {} s", data.len()));
    }
}

/// Two lines on one graph: the whole (accent) and a part of it (white).
fn graph2(ui: &mut egui::Ui, whole: &VecDeque<f32>, part: &VecDeque<f32>, max: f32, unit: &str) {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 44.0), Sense::hover());
    let p = ui.painter_at(rect);
    p.rect_filled(rect, 4, Color32::from_black_alpha(60));
    for (data, col) in [
        (whole, theme::accent()),
        (part, Color32::from_white_alpha(200)),
    ] {
        let pts = line(rect, data, max);
        if pts.len() > 1 {
            p.add(egui::Shape::line(pts, Stroke::new(1.5, col)));
        }
    }
    if let (Some(a), Some(b)) = (whole.back(), part.back()) {
        resp.on_hover_text(format!(
            "Now {a:.0}{unit} (bright line {b:.0}{unit}) Â· last {} s",
            whole.len()
        ));
    }
}

/// Points for `data`, newest at the right edge, one step per second.
fn line(rect: egui::Rect, data: &VecDeque<f32>, top: f32) -> Vec<egui::Pos2> {
    let step = rect.width() / (HISTORY - 1) as f32;
    let start = rect.right() - step * (data.len().saturating_sub(1)) as f32;
    data.iter()
        .enumerate()
        .map(|(i, v)| {
            let t = (v / top.max(0.001)).clamp(0.0, 1.0);
            pos2(
                start + step * i as f32,
                rect.bottom() - 2.0 - t * (rect.height() - 4.0),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_nvidia_smi_lines() {
        let g = parse_gpu("NVIDIA GeForce RTX 3060, 12, 5, 1500, 8192, 54").unwrap();
        assert_eq!(g.name, "NVIDIA GeForce RTX 3060");
        assert_eq!((g.util, g.enc_util, g.temp_c), (12.0, 5.0, 54.0));
        assert_eq!((g.mem_used_mb, g.mem_total_mb), (1500, 8192));
        let na = parse_gpu("Some GPU, [N/A], [N/A], 100, 2048, 40").unwrap();
        assert_eq!((na.util, na.enc_util), (0.0, 0.0));
        assert!(parse_gpu("").is_none());
        assert!(parse_gpu("only, three, fields").is_none());
    }

    #[test]
    fn counts_only_ffmpeg_as_encoders() {
        use std::ffi::OsStr;
        assert!(is_ffmpeg(OsStr::new("ffmpeg.exe")));
        assert!(is_ffmpeg(OsStr::new("FFMPEG.EXE")));
        assert!(is_ffmpeg(OsStr::new("ffmpeg")));
        assert!(!is_ffmpeg(OsStr::new("explorer.exe")));
        assert!(!is_ffmpeg(OsStr::new("ffprobe.exe")));
    }

    #[test]
    fn formats_memory() {
        assert_eq!(fmt_mem(512 * 1_048_576), "512 MB");
        assert_eq!(fmt_mem(2 * 1_073_741_824 + 268_435_456), "2.25 GB");
    }

    #[test]
    fn history_keeps_the_last_minute() {
        let mut h = VecDeque::new();
        for i in 0..100 {
            push(&mut h, i as f32);
        }
        assert_eq!(h.len(), HISTORY);
        assert_eq!(h.front(), Some(&40.0));
    }
}
