//! Video render loop: constant frame rate composition, transitions, scaling
//! and delivery to outputs.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use recorder_compositor::{scale_frame, Compositor};
use recorder_core::{Scene, SceneCollection, SceneId, SourceId, TransitionKind, VideoFrame};

use super::{sleep_until, Shared, Want, BACKGROUND_PREVIEW_FPS};

struct ActiveTransition {
    from: SceneId,
    kind: TransitionKind,
    start: Instant,
    duration: Duration,
}

fn render_scene(
    compositor: &mut Compositor,
    collection: &SceneCollection,
    id: Option<SceneId>,
    frames: &HashMap<SourceId, VideoFrame>,
    pts: Duration,
    empty: &Scene,
) -> VideoFrame {
    let scene = id.and_then(|id| collection.scene(id)).unwrap_or(empty);
    compositor.render(scene, frames, pts)
}

/// Identity of everything a rendered frame depends on. When it matches the
/// previous tick the last frame is reused unchanged instead of being drawn
/// again: identical pixels, no work.
#[derive(PartialEq)]
struct RenderKey {
    collection: SceneCollection,
    studio: bool,
    canvas: (u32, u32),
    /// Each source's current frame buffer, by address and size. Sources hand
    /// back the same buffer until they have a new picture.
    frames: Vec<(SourceId, usize, u32, u32)>,
}

impl RenderKey {
    fn new(
        collection: &SceneCollection,
        studio: bool,
        canvas: (u32, u32),
        frames: &HashMap<SourceId, VideoFrame>,
    ) -> Self {
        let mut f: Vec<_> = frames
            .iter()
            .map(|(id, fr)| (*id, Arc::as_ptr(&fr.data) as usize, fr.width, fr.height))
            .collect();
        f.sort_unstable_by_key(|e| e.0);
        Self { collection: collection.clone(), studio, canvas, frames: f }
    }
}

/// The last rendered frames, kept for reuse.
struct LastRender {
    key: RenderKey,
    program: VideoFrame,
    preview: Option<VideoFrame>,
    /// `program` scaled to the output size, made on first need.
    scaled: Option<VideoFrame>,
}

/// `program` at the output size: itself, the cached copy, or a new scale.
fn output_frame(program: &VideoFrame, cache: &mut Option<VideoFrame>, ow: u32, oh: u32) -> VideoFrame {
    if program.width == ow && program.height == oh {
        return program.clone();
    }
    match cache {
        Some(f) if f.width == ow && f.height == oh => f.clone(),
        _ => {
            let f = scale_frame(program, ow, oh);
            *cache = Some(f.clone());
            f
        }
    }
}

pub fn run(shared: Arc<Shared>) {
    let empty = Scene::new("empty");
    let mut compositor: Option<(Compositor, u32, u32)> = None;
    let mut frames: HashMap<SourceId, VideoFrame> = HashMap::new();

    // Clock: frame k of the current timeline is due at base_time + k / fps.
    let mut fps = 0u32;
    let mut base_time = Instant::now();
    let mut base_pts = base_time.duration_since(shared.epoch);
    let mut k: u64 = 0;

    let mut last_program: Option<SceneId> = None;
    let mut transition: Option<ActiveTransition> = None;

    let mut skipped: u64 = 0;
    let mut total: u64 = 0;
    let mut serial: u64 = 0;
    let mut last: Option<LastRender> = None;
    let mut fps_window = (Instant::now(), 0u32);
    let mut last_want = Want::None;
    let mut render_acc = (Duration::ZERO, 0u32);
    let mut seen: Option<(Arc<SceneCollection>, Arc<recorder_core::Settings>)> = None;

    while !shared.shutdown.load(Ordering::Relaxed) {
        let settings = shared.settings.read().clone();
        let v = &settings.video;
        let want_fps = v.fps.clamp(1, 240);
        if want_fps != fps {
            // Restart the timeline, keeping timestamps monotonic.
            if fps != 0 {
                base_pts += Duration::from_secs_f64(k as f64 / fps as f64);
            }
            fps = want_fps;
            base_time = Instant::now();
            k = 0;
        }
        let interval = 1.0 / fps as f64;
        let due = base_time + Duration::from_secs_f64(k as f64 * interval);
        sleep_until(due);
        if shared.shutdown.load(Ordering::Relaxed) {
            break;
        }
        // A recording that captures the screen on the graphics card can't follow
        // scene changes: tell the user when one happens.
        {
            let now = (shared.collection.read().clone(), shared.settings.read().clone());
            let changed = seen.as_ref().is_some_and(|(c, s)| !Arc::ptr_eq(c, &now.0) || !Arc::ptr_eq(s, &now.1));
            seen = Some(now);
            if changed {
                super::outputs::check_gpu_scene(&shared);
            }
        }
        // Nobody needs a picture (the window is hidden and every output captures
        // on the graphics card, or nothing records): skip capturing and drawing.
        // Sources stop capturing when they're not asked for frames.
        // A preview in a window without focus (a game is being played) is
        // drawn a few times a second unless an output takes every frame.
        let want = shared.frames_wanted();
        let step = (fps / BACKGROUND_PREVIEW_FPS).max(1);
        if want != last_want {
            last_want = want;
            let mut st = shared.status.lock();
            st.fps_target = match want {
                Want::None => 0,
                Want::Preview => fps / step,
                Want::Every => fps,
            };
            if want == Want::None {
                st.fps = 0.0;
            }
            // Measure the new rate from now on.
            fps_window = (Instant::now(), 0);
        }
        let skip = match want {
            Want::None => true,
            Want::Preview => !k.is_multiple_of(u64::from(step)),
            Want::Every => false,
        };
        if skip {
            k += 1;
            continue;
        }

        let t0 = Instant::now();
        let pts = base_pts + Duration::from_secs_f64(k as f64 * interval);

        let (bw, bh) = (v.base_width.max(2), v.base_height.max(2));
        match &mut compositor {
            Some((_, w, h)) if *w == bw && *h == bh => {}
            Some((c, w, h)) => {
                c.resize(bw, bh);
                *w = bw;
                *h = bh;
            }
            None => compositor = Some((Compositor::new(bw, bh), bw, bh)),
        }
        let Some((comp, _, _)) = compositor.as_mut() else {
            continue;
        };

        // Gather the newest frame of every video source.
        let mut sizes = HashMap::new();
        {
            let mut sources = shared.video_sources.lock();
            frames.retain(|id, _| sources.contains_key(id));
            for (id, slot) in sources.iter_mut() {
                if let Some(f) = slot.source.latest_frame() {
                    frames.insert(*id, f);
                }
            }
        }
        for (id, f) in &frames {
            sizes.insert(*id, (f.width, f.height));
        }

        let collection = shared.collection.read().clone();
        let studio = shared.studio_mode.load(Ordering::Relaxed);

        // Detect program scene switches → start a transition.
        if collection.program_scene != last_program {
            if let (Some(prev), Some(_)) = (last_program, collection.program_scene) {
                if collection.transition != TransitionKind::Cut && collection.transition_ms > 0 {
                    transition = Some(ActiveTransition {
                        from: prev,
                        kind: collection.transition,
                        start: t0,
                        duration: Duration::from_millis(collection.transition_ms as u64),
                    });
                } else {
                    transition = None;
                }
            }
            last_program = collection.program_scene;
        }

        let key = RenderKey::new(&collection, studio, (bw, bh), &frames);
        let reuse = transition.is_none() && last.as_ref().is_some_and(|l| l.key == key);
        let changed = !reuse;
        if !reuse {
            let program_raw = render_scene(
                comp,
                &collection,
                collection.program_scene,
                &frames,
                pts,
                &empty,
            );
            let mut program = program_raw.clone();
            if let Some(tr) = &transition {
                let t = t0.duration_since(tr.start).as_secs_f32()
                    / tr.duration.as_secs_f32().max(0.001);
                if t >= 1.0 {
                    transition = None;
                } else {
                    let from = render_scene(comp, &collection, Some(tr.from), &frames, pts, &empty);
                    program = comp.transition(&from, &program_raw, tr.kind, t.clamp(0.0, 1.0));
                }
            }

            let preview = if studio {
                if collection.preview_scene == collection.program_scene {
                    Some(program_raw)
                } else {
                    Some(render_scene(
                        comp,
                        &collection,
                        collection.preview_scene,
                        &frames,
                        pts,
                        &empty,
                    ))
                }
            } else {
                None
            };
            // Mid-transition frames are never reused: `reuse` above requires
            // no transition in progress.
            last = Some(LastRender { key, program, preview, scaled: None });
        }
        let Some(cur) = last.as_mut() else {
            continue;
        };
        let mut program = cur.program.clone();
        program.pts = pts;
        let preview = cur.preview.clone();

        // Scale to output resolution and deliver, only when something records.
        let (ow, oh) = (v.output_width.max(2), v.output_height.max(2));
        let mut out = None;
        {
            let outputs = shared.outputs.lock();
            if outputs.wants_frames() {
                let mut f = output_frame(&cur.program, &mut cur.scaled, ow, oh);
                f.pts = pts;
                outputs.push_video(&f);
                out = Some(f);
            }
        }
        k += 1;
        total += 1;

        // Fell behind by more than a frame: duplicate to keep CFR in sync
        // with the audio clock.
        let now = Instant::now();
        let behind = now.duration_since(base_time).as_secs_f64() / interval;
        let behind = behind.floor() as u64;
        if behind > k {
            let missing = (behind - k).min(fps as u64 * 2);
            let outputs = shared.outputs.lock();
            for i in 0..missing {
                if let Some(out) = &out {
                    let mut dup = out.clone();
                    dup.pts = base_pts + Duration::from_secs_f64((k + i) as f64 * interval);
                    outputs.push_video(&dup);
                }
            }
            drop(outputs);
            skipped += missing;
            k = behind;
        }

        let render_time = now.duration_since(t0);
        render_acc.0 += render_time;
        render_acc.1 += 1;
        fps_window.1 += 1;

        // A new serial makes the UI upload the picture again; skip it when
        // the picture is the same.
        if changed {
            serial += 1;
            let mut f = shared.frames.lock();
            f.program = Some(program);
            f.preview = preview;
            f.sizes = sizes;
            f.serial = serial;
        }

        let elapsed = now.duration_since(fps_window.0);
        if elapsed >= Duration::from_millis(500) {
            let measured = fps_window.1 as f32 / elapsed.as_secs_f32();
            let avg_ms = render_acc.0.as_secs_f32() * 1000.0 / render_acc.1.max(1) as f32;
            {
                let mut st = shared.status.lock();
                st.fps = measured;
                st.render_ms = avg_ms;
                st.skipped_frames = skipped;
                st.total_frames = total;
            }
            fps_window = (now, 0);
            render_acc = (Duration::ZERO, 0);
        }
    }
    log::debug!("video thread exiting");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reuses_only_when_nothing_changed() {
        let collection = SceneCollection::default();
        let id = SourceId::new();
        let frame = VideoFrame::solid(4, 2, [1, 2, 3, 255], Duration::ZERO);
        let mut frames = HashMap::from([(id, frame.clone())]);
        let a = RenderKey::new(&collection, false, (1920, 1080), &frames);

        // Same buffer handed back again (and a new timestamp): reuse.
        frames.insert(id, VideoFrame { pts: Duration::from_secs(1), ..frame.clone() });
        assert!(a == RenderKey::new(&collection, false, (1920, 1080), &frames));

        // A new picture from the source: draw again.
        frames.insert(id, VideoFrame::solid(4, 2, [1, 2, 3, 255], Duration::ZERO));
        assert!(a != RenderKey::new(&collection, false, (1920, 1080), &frames));

        // Canvas size or studio mode changed: draw again.
        frames.insert(id, frame);
        assert!(a == RenderKey::new(&collection, false, (1920, 1080), &frames));
        assert!(a != RenderKey::new(&collection, false, (1280, 720), &frames));
        assert!(a != RenderKey::new(&collection, true, (1920, 1080), &frames));
    }

    #[test]
    fn scales_once_per_picture() {
        let program = VideoFrame::solid(64, 36, [9, 9, 9, 255], Duration::ZERO);
        let mut cache = None;
        let a = output_frame(&program, &mut cache, 32, 18);
        let b = output_frame(&program, &mut cache, 32, 18);
        assert_eq!((a.width, a.height), (32, 18));
        assert!(Arc::ptr_eq(&a.data, &b.data), "second call reuses the scaled frame");
        let same = output_frame(&program, &mut cache, 64, 36);
        assert!(Arc::ptr_eq(&same.data, &program.data), "no scaling at the canvas size");
    }
}
