//! Background picture: an animated GIF or a still picture (PNG, JPEG, WebP…).
//! The file the user picks is copied to `<config>/background.gif` whatever
//! its format (ffmpeg reads it by its content); its frames are decoded with
//! ffmpeg on a background thread and shown behind the UI at full brightness,
//! scaled to cover the window (View → Background → Dim the background adds
//! a dark wash). Small pictures are upscaled carefully to full-screen size.
//! Out of the box the bundled beach GIF is used; choosing "Night sky"
//! leaves a `background.night` marker so the painted sky is kept instead.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crossbeam_channel::Receiver;
use egui::{pos2, Color32, Rect, TextureHandle};

use crate::persistence;

/// Frames are upscaled to this long side for a sharp full-screen picture...
const TARGET_SIDE: f32 = 1920.0;
/// ...unless all frames together would need more memory than this.
const MAX_BYTES: f32 = 400.0 * 1024.0 * 1024.0;

const DIM: &str = "backdrop_dim";

/// Whether the GIF is shown under a dark wash; remembered between runs.
pub fn dimmed(ctx: &egui::Context) -> bool {
    ctx.data_mut(|d| d.get_persisted::<bool>(egui::Id::unique(DIM)).unwrap_or(false))
}

pub fn set_dimmed(ctx: &egui::Context, on: bool) {
    ctx.data_mut(|d| d.insert_persisted(egui::Id::unique(DIM), on));
}

pub fn gif_path() -> PathBuf {
    persistence::config_dir().join("background.gif")
}

/// The default background, shipped inside the app.
const BUNDLED: &[u8] = include_bytes!("../../assets/backgrounds/beach.gif");

/// Present when the user picked the painted night sky over any GIF.
fn night_marker() -> PathBuf {
    persistence::config_dir().join("background.night")
}

/// Whether the current background GIF is the bundled beach one.
pub fn is_default() -> bool {
    std::fs::metadata(gif_path()).is_ok_and(|m| m.len() == BUNDLED.len() as u64)
}

/// Switch to the painted night sky and remember that choice.
pub fn use_night_sky() -> std::io::Result<()> {
    let _ = std::fs::remove_file(gif_path());
    if let Some(dir) = night_marker().parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(night_marker(), b"")
}

/// Go back to the bundled beach GIF.
pub fn use_default() -> std::io::Result<()> {
    write_gif(BUNDLED)
}

fn write_gif(bytes: &[u8]) -> std::io::Result<()> {
    let dst = gif_path();
    if let Some(dir) = dst.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let _ = std::fs::remove_file(night_marker());
    std::fs::write(dst, bytes)
}

/// What the background looks like at a glance, remembered between runs so
/// the first frames after start-up use its colours instead of the night sky.
#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
struct Look {
    hue: Option<f32>,
    /// Average colour of the top and bottom halves of the first frame.
    top: [u8; 3],
    bottom: [u8; 3],
}

/// The bundled beach GIF's look, for the very first start.
const BEACH_LOOK: Look = Look { hue: Some(BEACH_HUE), top: BEACH_TOP, bottom: BEACH_BOTTOM };
const BEACH_HUE: f32 = 0.559;
const BEACH_TOP: [u8; 3] = [140, 222, 254];
const BEACH_BOTTOM: [u8; 3] = [86, 221, 252];

const LOOK: &str = "backdrop_look";

fn saved_look(ctx: &egui::Context) -> Option<Look> {
    ctx.data_mut(|d| d.get_persisted::<Look>(egui::Id::unique(LOOK)))
}

fn save_look(ctx: &egui::Context, look: Look) {
    ctx.data_mut(|d| d.insert_persisted(egui::Id::unique(LOOK), look));
}

fn look_of(rgba: &[u8], w: usize) -> Look {
    let half = rgba.len() / 2 / (w * 4) * (w * 4);
    let avg = |px: &[u8]| {
        let mut sum = [0u64; 3];
        let mut n = 0u64;
        for p in px.as_chunks::<4>().0.iter().step_by(7) {
            for i in 0..3 {
                sum[i] += p[i] as u64;
            }
            n += 1;
        }
        sum.map(|s| (s / n.max(1)) as u8)
    };
    Look { hue: main_hue(rgba), top: avg(&rgba[..half]), bottom: avg(&rgba[half..]) }
}

struct Decoded {
    /// True for the quick single-frame preview sent before the full decode.
    preview: bool,
    hue: Option<f32>,
    w: usize,
    h: usize,
    frame_time: f32,
    frames: Vec<Vec<u8>>,
}

#[derive(Default)]
pub struct Backdrop {
    frames: Vec<TextureHandle>,
    size: egui::Vec2,
    frame_time: f32,
    loading: Option<Receiver<Result<Decoded, String>>>,
    /// Colours built from the GIF's main hue.
    pub palette: Option<super::theme::Palette>,
    /// Set once a load was attempted, so a missing or bad file isn't retried
    /// every frame.
    tried: bool,
    pub error: Option<String>,
}

impl Backdrop {
    /// Forget the current GIF and load `background.gif` again on next paint.
    pub fn reload(&mut self) {
        *self = Self::default();
    }

    pub fn active(&self) -> bool {
        !self.frames.is_empty()
    }

    /// Paints the GIF over `rect`. Returns false when there is none (yet), so
    /// the caller can paint the night sky instead.
    pub fn paint(&mut self, ctx: &egui::Context, painter: &egui::Painter, rect: Rect) -> bool {
        if !self.tried {
            self.tried = true;
            let path = gif_path();
            // First run: start with the bundled beach background.
            if !path.exists() && !night_marker().exists() {
                if let Err(e) = write_gif(BUNDLED) {
                    log::warn!("could not set up the default background: {e}");
                }
            }
            if path.exists() {
                let (tx, rx) = crossbeam_channel::bounded(2);
                let ctx2 = ctx.clone();
                std::thread::Builder::new()
                    .name("backdrop-gif".into())
                    .spawn(move || {
                        // First frame only, quickly, so the background shows
                        // at once; then every frame, upscaled.
                        if let Ok(first) = decode(&path, true) {
                            let _ = tx.send(Ok(first));
                            ctx2.request_repaint();
                        }
                        let _ = tx.send(decode(&path, false));
                        ctx2.request_repaint();
                    })
                    .ok();
                self.loading = Some(rx);
            }
        }
        if let Some(rx) = &self.loading {
            if let Ok(res) = rx.try_recv() {
                if !matches!(&res, Ok(d) if d.preview) {
                    self.loading = None;
                }
                match res {
                    Ok(d) => {
                        if d.preview {
                            save_look(ctx, look_of(&d.frames[0], d.w));
                        }
                        self.palette = d.hue.map(super::theme::Palette::from_hue);
                        self.size = egui::vec2(d.w as f32, d.h as f32);
                        self.frame_time = d.frame_time;
                        self.frames = d
                            .frames
                            .iter()
                            .enumerate()
                            .map(|(i, px)| {
                                ctx.load_texture(
                                    format!("backdrop-{i}"),
                                    egui::ColorImage::from_rgba_unmultiplied([d.w, d.h], px),
                                    egui::TextureOptions::LINEAR,
                                )
                            })
                            .collect();
                    }
                    Err(e) => {
                        log::warn!("background picture: {e}");
                        self.error = Some(e);
                    }
                }
            }
        }
        if self.frames.is_empty() {
            // Still decoding: paint the GIF's remembered colours rather than
            // flashing the night sky and its purple theme.
            let look = saved_look(ctx).or_else(|| is_default().then_some(BEACH_LOOK));
            if let (Some(_), Some(look)) = (&self.loading, look) {
                self.palette = look.hue.map(super::theme::Palette::from_hue);
                let [t, b] = [look.top, look.bottom].map(|c| Color32::from_rgb(c[0], c[1], c[2]));
                let mut mesh = egui::Mesh::default();
                mesh.colored_vertex(rect.left_top(), t);
                mesh.colored_vertex(rect.right_top(), t);
                mesh.colored_vertex(rect.right_bottom(), b);
                mesh.colored_vertex(rect.left_bottom(), b);
                mesh.add_triangle(0, 1, 2);
                mesh.add_triangle(0, 2, 3);
                painter.add(mesh);
                return true;
            }
            return false;
        }

        let t = ctx.input(|i| i.time) as f32;
        let idx = (t / self.frame_time) as usize % self.frames.len();
        // Cover: scale to fill, crop the overflow evenly.
        let img = self.size.x / self.size.y;
        let view = rect.width() / rect.height().max(1.0);
        let uv = if view > img {
            let h = img / view;
            Rect::from_min_max(pos2(0.0, (1.0 - h) / 2.0), pos2(1.0, (1.0 + h) / 2.0))
        } else {
            let w = view / img;
            Rect::from_min_max(pos2((1.0 - w) / 2.0, 0.0), pos2((1.0 + w) / 2.0, 1.0))
        };
        painter.image(self.frames[idx].id(), rect, uv, Color32::WHITE);
        if dimmed(ctx) {
            painter.rect_filled(rect, 0, Color32::from_rgba_unmultiplied(12, 4, 20, 150));
        }
        // A still picture needs no redrawing of its own.
        if self.frames.len() > 1 {
            ctx.request_repaint_after(Duration::from_secs_f32(self.frame_time));
        }
        true
    }
}

/// Copies `src` to the config folder as the background GIF.
pub fn install(src: &Path) -> std::io::Result<()> {
    write_gif(&std::fs::read(src)?)
}

fn ffmpeg() -> std::process::Command {
    let bin = std::env::var_os("RECORDER_FFMPEG").unwrap_or_else(|| "ffmpeg".into());
    #[allow(unused_mut)]
    let mut cmd = std::process::Command::new(bin);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Size and frame rate from ffmpeg's log line
/// "Stream #0:0: Video: gif, bgra, 500x280, 33.33 fps, ...".
fn parse_stream(log: &str) -> Option<(u32, u32, f32)> {
    let line = log.lines().find(|l| l.contains("Video:"))?;
    let mut size = None;
    let mut fps = None;
    for part in line.split(',').map(str::trim) {
        let first = part.split_whitespace().next().unwrap_or("");
        if size.is_none() {
            if let Some((w, h)) = first.split_once('x') {
                if let (Ok(w), Ok(h)) = (w.parse(), h.parse()) {
                    size = Some((w, h));
                }
            }
        }
        if part.ends_with(" fps") {
            fps = first.parse::<f32>().ok();
        }
    }
    let (w, h) = size?;
    Some((w, h, fps.filter(|f| *f > 0.0).unwrap_or(25.0)))
}

fn decode(path: &Path, preview: bool) -> Result<Decoded, String> {
    let probe = ffmpeg()
        .args(["-hide_banner", "-nostdin", "-i"])
        .arg(path)
        .output()
        .map_err(|e| format!("could not run ffmpeg: {e}"))?;
    let (sw, sh, fps) = parse_stream(&String::from_utf8_lossy(&probe.stderr))
        .ok_or("ffmpeg could not read the picture")?;
    let count = if preview { 1 } else { count_frames(path).unwrap_or(100).max(1) };
    let (w, h) = if preview { (sw as usize, sh as usize) } else { target_size(sw, sh, count as f32) };
    let mut cmd = ffmpeg();
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-i"]).arg(path);
    if preview {
        cmd.args(["-frames:v", "1"]);
    } else {
        cmd.args(["-vf", &upscale_filter(sw, w, h, count == 1)]);
    }
    let out = cmd
        .args(["-f", "rawvideo", "-pix_fmt", "rgba", "-"])
        .output()
        .map_err(|e| format!("could not run ffmpeg: {e}"))?;
    let len = w * h * 4;
    let frames: Vec<Vec<u8>> = out.stdout.chunks_exact(len).map(<[u8]>::to_vec).collect();
    if frames.is_empty() {
        return Err("the picture has no frames".into());
    }
    let hue = main_hue(&frames[0]);
    Ok(Decoded { preview, hue, w, h, frame_time: 1.0 / fps, frames })
}

/// The most common clearly-coloured hue (0..1) in an RGBA frame, weighting
/// each sampled pixel by how colourful and bright it is. None for grey images.
fn main_hue(rgba: &[u8]) -> Option<f32> {
    const BINS: usize = 36;
    let mut weight = [0f32; BINS];
    let mut sum_sin = [0f32; BINS];
    let mut sum_cos = [0f32; BINS];
    for px in rgba.as_chunks::<4>().0.iter().step_by(13) {
        let c = Color32::from_rgb(px[0], px[1], px[2]);
        let hsva = egui::ecolor::HsvaGamma::from(c);
        let w = hsva.s * hsva.v;
        if hsva.s < 0.2 || hsva.v < 0.15 {
            continue;
        }
        let b = ((hsva.h * BINS as f32) as usize).min(BINS - 1);
        let a = hsva.h * std::f32::consts::TAU;
        weight[b] += w;
        sum_sin[b] += a.sin() * w;
        sum_cos[b] += a.cos() * w;
    }
    // Pick the strongest bin together with its neighbours, then average the
    // hue angle inside it.
    let score = |i: usize| weight[(i + BINS - 1) % BINS] + weight[i] + weight[(i + 1) % BINS];
    let best = (0..BINS).max_by(|a, b| score(*a).total_cmp(&score(*b)))?;
    if score(best) <= 0.0 {
        return None;
    }
    let ids = [(best + BINS - 1) % BINS, best, (best + 1) % BINS];
    let (s, c) = ids.iter().fold((0.0, 0.0), |(s, c), i| (s + sum_sin[*i], c + sum_cos[*i]));
    Some((s.atan2(c) / std::f32::consts::TAU).rem_euclid(1.0))
}

/// Output size: the long side at TARGET_SIDE (never smaller than the GIF),
/// shrunk if every frame at that size would not fit in MAX_BYTES.
fn target_size(sw: u32, sh: u32, frames: f32) -> (usize, usize) {
    let (sw, sh) = (sw.max(1) as f32, sh.max(1) as f32);
    let mut scale = (TARGET_SIDE / sw.max(sh)).max(1.0);
    let bytes = |s: f32| sw * s * sh * s * 4.0 * frames;
    if bytes(scale) > MAX_BYTES {
        scale = (MAX_BYTES / bytes(1.0)).sqrt().max(0.25);
    }
    let even = |v: f32| ((v as usize) / 2 * 2).max(2);
    (even(sw * scale), even(sh * scale))
}

/// GIFs are small and dithered: smooth the dither, upscale with xBR (keeps
/// cartoon edges crisp), then lanczos to the exact size and a light sharpen.
/// A still picture is upscaled with lanczos, then smoothed with edge-keeping
/// bilateral filters (they remove dither and compression grain from flat and
/// graded areas without blurring outlines) and lightly sharpened.
fn upscale_filter(src_w: u32, w: usize, h: usize, still: bool) -> String {
    let factor = w as f32 / src_w.max(1) as f32;
    if still && factor > 1.05 {
        return format!(
            "format=rgb24,scale={w}:{h}:flags=lanczos+accurate_rnd+full_chroma_int,\
             bilateral=sigmaS=4:sigmaR=0.1,bilateral=sigmaS=3:sigmaR=0.07,unsharp=7:7:0.5:5:5:0"
        );
    }
    let xbr = if factor >= 3.0 {
        "xbr=4,"
    } else if factor >= 1.5 {
        "xbr=2,"
    } else {
        ""
    };
    if factor > 1.05 {
        format!("format=rgb24,hqdn3d=8:6:8:6,{xbr}scale={w}:{h}:flags=lanczos,unsharp=5:5:0.5")
    } else {
        format!("scale={w}:{h}:flags=lanczos")
    }
}

fn count_frames(path: &Path) -> Option<u32> {
    // ffprobe sits next to ffmpeg; fall back to a guess if it is missing.
    let mut cmd = std::process::Command::new("ffprobe");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd
        .args(["-v", "error", "-count_frames", "-select_streams", "v:0"])
        .args(["-show_entries", "stream=nb_read_frames", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::{
        decode, look_of, main_hue, parse_stream, target_size, upscale_filter, BEACH_BOTTOM, BEACH_HUE, BEACH_TOP,
        BUNDLED,
    };

    /// The start-up colours for the bundled beach must match the GIF.
    /// Needs ffmpeg; skipped without it.
    #[test]
    fn bundled_beach_look_matches() {
        let dir = std::env::temp_dir().join(format!("recorder-beach-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("beach.gif");
        std::fs::write(&path, BUNDLED).unwrap();
        let Ok(d) = decode(&path, true) else {
            eprintln!("ffmpeg not available; skipping");
            return;
        };
        let look = look_of(&d.frames[0], d.w);
        let _ = std::fs::remove_dir_all(&dir);
        println!("hue {:?} top {:?} bottom {:?}", look.hue, look.top, look.bottom);
        assert_eq!((d.w, d.h), (500, 281));
        assert!((look.hue.unwrap() - BEACH_HUE).abs() < 0.01);
        let close = |a: [u8; 3], b: [u8; 3]| a.iter().zip(b).all(|(x, y)| x.abs_diff(y) <= 3);
        assert!(close(look.top, BEACH_TOP) && close(look.bottom, BEACH_BOTTOM));
    }

    #[test]
    fn finds_the_main_hue() {
        // Mostly sky blue with some white and a little red.
        let mut px = Vec::new();
        for i in 0..1000 {
            let c: [u8; 4] = match i % 10 {
                0 => [255, 255, 255, 255],
                1 => [220, 30, 30, 255],
                _ => [60, 190, 240, 255],
            };
            px.extend_from_slice(&c);
        }
        // Same (gamma) colour space the palette is built in.
        let want = egui::ecolor::HsvaGamma::from(egui::Color32::from_rgb(60, 190, 240)).h;
        let h = main_hue(&px).unwrap();
        assert!((h - want).abs() < 0.01, "hue {h} vs {want}");
        assert_eq!(main_hue(&[128, 128, 128, 255].repeat(100)), None);
    }

    #[test]
    fn upscales_small_gifs_within_budget() {
        assert_eq!(target_size(500, 281, 14.0), (1920, 1078));
        let (w, h) = target_size(500, 280, 78.0);
        assert!(w < 1920 && w * h * 4 * 78 <= 400 * 1024 * 1024);
        assert_eq!(target_size(3000, 2000, 10.0), (3000, 2000));
        assert!(upscale_filter(500, 1920, 1078, false).contains("xbr=4"));
        assert_eq!(upscale_filter(1920, 1920, 1080, false), "scale=1920:1080:flags=lanczos");
        // A small still picture: edge-keeping smoothing, no GIF dither filters.
        let still = upscale_filter(557, 1920, 1078, true);
        assert!(still.contains("bilateral") && !still.contains("xbr") && !still.contains("hqdn3d"), "{still}");
        assert!(!still.contains(char::is_whitespace), "{still}");
        assert_eq!(upscale_filter(1920, 1920, 1080, true), "scale=1920:1080:flags=lanczos");
    }

    #[test]
    fn reads_gif_stream_line() {
        let log = "Input #0, gif, from 'a.gif':\n  Duration: 00:00:02.34, start: 0.000000, bitrate: 9358 kb/s\n  Stream #0:0: Video: gif, bgra, 500x280, 33.33 fps, 33.33 tbr, 100 tbn";
        assert_eq!(parse_stream(log), Some((500, 280, 33.33)));
    }
}
