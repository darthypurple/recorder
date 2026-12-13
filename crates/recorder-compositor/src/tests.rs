use super::*;
use recorder_core::{Crop, ScaleFilter, SceneItem, SourceId, Transform};
use std::time::Instant;

const RED: [u8; 4] = [255, 0, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const WHITE: [u8; 4] = [255, 255, 255, 255];

fn frame_fn(w: u32, h: u32, f: impl Fn(u32, u32) -> [u8; 4]) -> VideoFrame {
    let mut d = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            d.extend_from_slice(&f(x, y));
        }
    }
    VideoFrame::new(w, h, d, Duration::ZERO)
}

fn px(f: &VideoFrame, x: u32, y: u32) -> [u8; 4] {
    let i = ((y * f.width + x) * 4) as usize;
    f.data[i..i + 4].try_into().unwrap()
}

fn close(a: [u8; 4], b: [u8; 4], tol: i32) -> bool {
    a.iter().zip(b.iter()).all(|(&x, &y)| (x as i32 - y as i32).abs() <= tol)
}

struct Setup {
    scene: Scene,
    frames: HashMap<SourceId, VideoFrame>,
}

impl Setup {
    fn new() -> Self {
        Self { scene: Scene::new("t"), frames: HashMap::new() }
    }
    fn add(&mut self, frame: VideoFrame, tf: impl FnOnce(&mut SceneItem)) -> ItemId {
        let sid = SourceId::new();
        self.frames.insert(sid, frame);
        let mut it = SceneItem::new(sid);
        tf(&mut it);
        let id = it.id;
        self.scene.items.push(it);
        id
    }
    fn render(&self, w: u32, h: u32) -> VideoFrame {
        Compositor::new(w, h).render(&self.scene, &self.frames, Duration::from_millis(5))
    }
    fn sizes(&self) -> HashMap<SourceId, (u32, u32)> {
        self.frames.iter().map(|(k, v)| (*k, v.size())).collect()
    }
}

fn gradient(w: u32, h: u32) -> VideoFrame {
    frame_fn(w, h, |x, y| [(x * 40) as u8, (y * 40) as u8, ((x + y) * 10) as u8, 255])
}

#[test]
fn empty_scene_is_black() {
    let out = Setup::new().render(8, 6);
    assert_eq!(out.size(), (8, 6));
    assert_eq!(out.pts, Duration::from_millis(5));
    assert!(out.data.chunks(4).all(|p| p == BLACK));
}

#[test]
fn identity_render_both_filters() {
    let src = gradient(5, 4);
    for filter in [ScaleFilter::Nearest, ScaleFilter::Bilinear] {
        let mut s = Setup::new();
        s.add(src.clone(), |it| it.filter = filter);
        let out = s.render(5, 4);
        assert_eq!(out.data, src.data, "{filter:?}");
    }
    // Rotation of 360° goes through the general path's geometry but is still exact.
    let mut s = Setup::new();
    s.add(src.clone(), |it| it.transform.rotation_deg = 360.0);
    assert_eq!(s.render(5, 4).data, src.data);
}

#[test]
fn general_path_identity_matches_exact() {
    // Scale 1.0 but forced through the sampling path via a 1e-7 rotation offset.
    let src = gradient(6, 6);
    for filter in [ScaleFilter::Nearest, ScaleFilter::Bilinear] {
        let mut s = Setup::new();
        s.add(src.clone(), |it| {
            it.filter = filter;
            it.transform.rotation_deg = 1e-5;
        });
        let out = s.render(6, 6);
        for y in 0..6 {
            for x in 0..6 {
                assert!(close(px(&out, x, y), px(&src, x, y), 2), "{filter:?} {x},{y}");
            }
        }
    }
}

#[test]
fn skips_missing_and_invisible() {
    let mut s = Setup::new();
    s.add(VideoFrame::solid(4, 4, RED, Duration::ZERO), |it| it.visible = false);
    s.add(VideoFrame::solid(4, 4, RED, Duration::ZERO), |it| it.opacity = 0.0);
    let id = s.add(VideoFrame::solid(4, 4, RED, Duration::ZERO), |_| {});
    let sid = s.scene.items.iter().find(|i| i.id == id).unwrap().source;
    s.frames.remove(&sid);
    assert!(s.render(4, 4).data.chunks(4).all(|p| p == BLACK));
}

#[test]
fn translation() {
    let mut s = Setup::new();
    s.add(VideoFrame::solid(2, 2, RED, Duration::ZERO), |it| it.transform.position = [3.0, 1.0]);
    let out = s.render(8, 8);
    for y in 0..8 {
        for x in 0..8 {
            let inside = (3..5).contains(&x) && (1..3).contains(&y);
            assert_eq!(px(&out, x, y), if inside { RED } else { BLACK }, "{x},{y}");
        }
    }
    // Partially off-canvas (negative position) is clipped, not wrapped.
    let mut s = Setup::new();
    s.add(VideoFrame::solid(4, 4, RED, Duration::ZERO), |it| it.transform.position = [-2.0, -3.0]);
    let out = s.render(4, 4);
    assert_eq!(px(&out, 1, 0), RED);
    assert_eq!(px(&out, 2, 0), BLACK);
    assert_eq!(px(&out, 0, 1), BLACK);
}

#[test]
fn scaling_nearest_and_bilinear() {
    let checker = frame_fn(2, 2, |x, y| if (x + y) % 2 == 0 { RED } else { BLUE });
    let mut s = Setup::new();
    s.add(checker, |it| {
        it.filter = ScaleFilter::Nearest;
        it.transform.scale = [2.0, 3.0];
        it.transform.position = [1.0, 0.0];
    });
    let out = s.render(6, 6);
    for y in 0..6 {
        for x in 0..6 {
            let want = if x == 0 || x == 5 {
                BLACK
            } else if ((x - 1) / 2 + y / 3) % 2 == 0 {
                RED
            } else {
                BLUE
            };
            assert_eq!(px(&out, x, y), want, "{x},{y}");
        }
    }

    // Bilinear: uniform colour stays uniform; a horizontal ramp is interpolated.
    let ramp = frame_fn(2, 1, |x, _| if x == 0 { [0, 0, 0, 255] } else { WHITE });
    let mut s = Setup::new();
    s.add(ramp, |it| it.transform.scale = [4.0, 2.0]);
    let out = s.render(8, 2);
    assert_eq!(px(&out, 0, 0), BLACK);
    assert_eq!(px(&out, 7, 1), WHITE);
    let mid: Vec<u8> = (0..8).map(|x| px(&out, x, 0)[0]).collect();
    assert!(mid.windows(2).all(|w| w[0] <= w[1]), "monotonic {mid:?}");
    assert!(mid[3] > 60 && mid[3] < 200, "{mid:?}");
}

#[test]
fn crop_removes_source_edges() {
    // Quadrants: TL red, TR green, BL blue, BR white.
    let src = frame_fn(4, 4, |x, y| match (x < 2, y < 2) {
        (true, true) => RED,
        (false, true) => GREEN,
        (true, false) => BLUE,
        (false, false) => WHITE,
    });
    let mut s = Setup::new();
    s.add(src.clone(), |it| it.transform.crop = Crop { left: 2, right: 0, top: 0, bottom: 2 });
    let out = s.render(4, 4);
    // Drawn size 2x2 at origin = the green quadrant.
    for (x, y) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
        assert_eq!(px(&out, x, y), GREEN);
    }
    assert_eq!(px(&out, 2, 0), BLACK);
    assert_eq!(px(&out, 0, 2), BLACK);

    // Crop + scale, bilinear must not bleed in cropped-away pixels.
    let mut s = Setup::new();
    s.add(src.clone(), |it| {
        it.transform.crop = Crop { left: 0, right: 2, top: 2, bottom: 0 };
        it.transform.scale = [2.0, 2.0];
        it.transform.position = [0.5, 0.0];
    });
    let out = s.render(5, 4);
    for y in 0..4 {
        for x in 0..4 {
            assert_eq!(px(&out, x, y), BLUE, "{x},{y}");
        }
    }
    // Over-cropping draws nothing.
    let mut s = Setup::new();
    s.add(src, |it| it.transform.crop = Crop { left: 3, right: 3, top: 0, bottom: 0 });
    assert!(s.render(4, 4).data.chunks(4).all(|p| p == BLACK));
}

#[test]
fn opacity_and_alpha_blending() {
    for filter in [ScaleFilter::Nearest, ScaleFilter::Bilinear] {
        let mut s = Setup::new();
        s.add(VideoFrame::solid(2, 2, WHITE, Duration::ZERO), |it| {
            it.opacity = 0.5;
            it.filter = filter;
        });
        assert!(close(px(&s.render(2, 2), 0, 0), [128, 128, 128, 255], 1));

        let mut s = Setup::new();
        s.add(VideoFrame::solid(2, 2, [255, 255, 255, 128], Duration::ZERO), |it| it.filter = filter);
        assert!(close(px(&s.render(2, 2), 1, 1), [128, 128, 128, 255], 1));

        // Both: 0.5 * 128/255 ≈ 25%. Over red background.
        let mut s = Setup::new();
        s.add(VideoFrame::solid(2, 2, RED, Duration::ZERO), |_| {});
        s.add(VideoFrame::solid(2, 2, [0, 0, 255, 128], Duration::ZERO), |it| {
            it.opacity = 0.5;
            it.filter = filter;
        });
        let p = px(&s.render(2, 2), 0, 0);
        assert!(close(p, [191, 0, 64, 255], 2), "{filter:?} {p:?}");

        // Fully transparent source changes nothing.
        let mut s = Setup::new();
        s.add(VideoFrame::solid(2, 2, GREEN, Duration::ZERO), |_| {});
        s.add(VideoFrame::solid(2, 2, [255, 0, 0, 0], Duration::ZERO), |it| it.filter = filter);
        assert_eq!(px(&s.render(2, 2), 0, 0), GREEN);
    }
}

#[test]
fn bilinear_uses_premultiplied_alpha() {
    // Transparent red next to opaque white: interpolation must not darken/redden.
    let src = frame_fn(2, 1, |x, _| if x == 0 { [255, 0, 0, 0] } else { WHITE });
    let mut s = Setup::new();
    s.add(VideoFrame::solid(8, 1, [0, 0, 255, 255], Duration::ZERO), |_| {});
    s.add(src, |it| it.transform.scale = [4.0, 1.0]);
    let out = s.render(8, 1);
    for x in 0..8 {
        let p = px(&out, x, 0);
        // Red channel never exceeds green: no colour bleeding from the invisible pixel.
        assert!(p[0] as i32 <= p[1] as i32 + 1, "{x}: {p:?}");
    }
}

#[test]
fn z_order() {
    let mut s = Setup::new();
    s.add(VideoFrame::solid(4, 4, RED, Duration::ZERO), |_| {});
    s.add(VideoFrame::solid(2, 2, BLUE, Duration::ZERO), |it| it.transform.position = [1.0, 1.0]);
    let out = s.render(4, 4);
    assert_eq!(px(&out, 1, 1), BLUE);
    assert_eq!(px(&out, 0, 0), RED);
    s.scene.items.reverse();
    let out = s.render(4, 4);
    assert_eq!(px(&out, 1, 1), RED);
}

#[test]
fn rotation_90_corners_and_pixels() {
    let mut item = SceneItem::new(SourceId::new());
    item.transform.rotation_deg = 90.0;
    let c = item_corners(&item, (4, 2));
    let want = [[3.0, -1.0], [3.0, 3.0], [1.0, 3.0], [1.0, -1.0]];
    for (a, b) in c.iter().zip(want.iter()) {
        assert!((a[0] - b[0]).abs() < 1e-4 && (a[1] - b[1]).abs() < 1e-4, "{c:?}");
    }
    // Unrotated corners include crop and scale.
    let mut item2 = SceneItem::new(SourceId::new());
    item2.transform = Transform {
        position: [10.0, 20.0],
        scale: [2.0, 0.5],
        rotation_deg: 0.0,
        crop: Crop { left: 1, right: 1, top: 2, bottom: 0 },
    };
    assert_eq!(item_corners(&item2, (6, 10)), [[10.0, 20.0], [18.0, 20.0], [18.0, 24.0], [10.0, 24.0]]);

    // Distinct pixel per source location: rotate a 4x2 source clockwise.
    let src = frame_fn(4, 2, |x, y| [(x * 60 + 10) as u8, (y * 100 + 50) as u8, 7, 255]);
    for filter in [ScaleFilter::Nearest, ScaleFilter::Bilinear] {
        let mut s = Setup::new();
        s.add(src.clone(), |it| {
            it.filter = filter;
            it.transform.position = [2.0, 1.0];
            it.transform.rotation_deg = 90.0;
        });
        let out = s.render(8, 6);
        // Rotated rect occupies x 3..5, y 0..4.
        // Clockwise: source (sx, sy) -> canvas (4 - sy, sx).
        for sy in 0..2 {
            for sx in 0..4 {
                assert_eq!(px(&out, 4 - sy, sx), px(&src, sx, sy), "{filter:?} src {sx},{sy}");
            }
        }
        assert_eq!(px(&out, 2, 1), BLACK);
        assert_eq!(px(&out, 5, 1), BLACK);
        assert_eq!(px(&out, 3, 4), BLACK);
    }
}

#[test]
fn rotation_45_covers_diamond() {
    let mut s = Setup::new();
    s.add(VideoFrame::solid(10, 10, WHITE, Duration::ZERO), |it| {
        it.transform.position = [5.0, 5.0];
        it.transform.rotation_deg = 45.0;
        it.filter = ScaleFilter::Nearest;
    });
    let out = s.render(20, 20);
    assert_eq!(px(&out, 10, 10), WHITE); // centre
    assert_eq!(px(&out, 5, 5), BLACK); // original corner now outside
    assert_eq!(px(&out, 10, 4), WHITE); // diamond top extends above original rect
    assert_eq!(px(&out, 10, 2), BLACK);
}

#[test]
fn hit_test_overlapping() {
    let mut s = Setup::new();
    let a = s.add(VideoFrame::solid(100, 100, RED, Duration::ZERO), |_| {});
    let b = s.add(VideoFrame::solid(20, 20, BLUE, Duration::ZERO), |it| it.transform.position = [40.0, 40.0]);
    let sizes = s.sizes();
    assert_eq!(hit_test(&s.scene, &sizes, [50.0, 50.0]), Some(b));
    assert_eq!(hit_test(&s.scene, &sizes, [10.0, 10.0]), Some(a));
    assert_eq!(hit_test(&s.scene, &sizes, [150.0, 10.0]), None);
    s.scene.items[1].visible = false;
    assert_eq!(hit_test(&s.scene, &sizes, [50.0, 50.0]), Some(a));
    s.scene.items[1].visible = true;
    s.scene.items.reverse();
    assert_eq!(hit_test(&s.scene, &sizes, [50.0, 50.0]), Some(a));

    // Rotated item: corner of the unrotated box is not a hit, diamond tip is.
    let mut s = Setup::new();
    let r = s.add(VideoFrame::solid(10, 10, RED, Duration::ZERO), |it| {
        it.transform.position = [5.0, 5.0];
        it.transform.rotation_deg = 45.0;
    });
    let sizes = s.sizes();
    assert_eq!(hit_test(&s.scene, &sizes, [5.5, 5.5]), None);
    assert_eq!(hit_test(&s.scene, &sizes, [10.0, 3.5]), Some(r));
    // Unknown size -> ignored.
    assert_eq!(hit_test(&s.scene, &HashMap::new(), [10.0, 10.0]), None);
}

#[test]
fn transitions_endpoints() {
    let from = VideoFrame::solid(8, 4, RED, Duration::from_millis(1));
    let to = VideoFrame::solid(8, 4, BLUE, Duration::from_millis(2));
    let mut c = Compositor::new(8, 4);
    for kind in TransitionKind::ALL {
        let a = c.transition(&from, &to, kind, 0.0);
        let b = c.transition(&from, &to, kind, 1.0);
        let want0 = if kind == TransitionKind::Cut { BLUE } else { RED };
        assert!(a.data.chunks(4).all(|p| p == want0), "{kind:?} t=0");
        assert!(b.data.chunks(4).all(|p| p == BLUE), "{kind:?} t=1");
        assert_eq!(b.pts, to.pts);
        assert_eq!(a.size(), (8, 4));
    }
}

#[test]
fn transitions_midpoints() {
    let from = VideoFrame::solid(8, 2, RED, Duration::ZERO);
    let to = VideoFrame::solid(8, 2, BLUE, Duration::ZERO);
    let mut c = Compositor::new(8, 2);
    let f = c.transition(&from, &to, TransitionKind::Fade, 0.5);
    assert!(close(px(&f, 3, 1), [128, 0, 128, 255], 1));
    let f = c.transition(&from, &to, TransitionKind::FadeToColor, 0.5);
    assert!(f.data.chunks(4).all(|p| p == BLACK));
    let f = c.transition(&from, &to, TransitionKind::FadeToColor, 0.25);
    assert!(close(px(&f, 0, 0), [128, 0, 0, 255], 1));

    let row = |f: &VideoFrame| (0..8).map(|x| px(f, x, 0)).collect::<Vec<_>>();
    let f = c.transition(&from, &to, TransitionKind::SlideLeft, 0.25);
    assert_eq!(row(&f), [vec![RED; 6], vec![BLUE; 2]].concat());
    let f = c.transition(&from, &to, TransitionKind::SlideRight, 0.25);
    assert_eq!(row(&f), [vec![BLUE; 2], vec![RED; 6]].concat());
    let f = c.transition(&from, &to, TransitionKind::Swipe, 0.5);
    assert_eq!(row(&f), [vec![RED; 4], vec![BLUE; 4]].concat());

    // SlideLeft actually moves content: a marker column shifts left.
    let marked = frame_fn(8, 2, |x, _| if x == 5 { GREEN } else { RED });
    let f = c.transition(&marked, &to, TransitionKind::SlideLeft, 0.25);
    assert_eq!(px(&f, 3, 0), GREEN);
    // Swipe keeps `from` stationary.
    let f = c.transition(&marked, &to, TransitionKind::Swipe, 0.25);
    assert_eq!(px(&f, 5, 0), GREEN);
}

#[test]
fn transition_mismatched_sizes() {
    let from = VideoFrame::solid(4, 2, RED, Duration::ZERO);
    let to = VideoFrame::solid(16, 8, BLUE, Duration::ZERO);
    let mut c = Compositor::new(8, 4);
    let f = c.transition(&from, &to, TransitionKind::Fade, 0.5);
    assert_eq!(f.size(), (8, 4));
    assert!(f.data.chunks(4).all(|p| close(p.try_into().unwrap(), [128, 0, 128, 255], 1)));
    assert_eq!(c.transition(&from, &to, TransitionKind::Cut, 0.2).size(), (8, 4));
}

#[test]
fn scale_frame_behaviour() {
    let f = gradient(10, 10);
    let same = scale_frame(&f, 10, 10);
    assert!(Arc::ptr_eq(&same.data, &f.data));

    let up = scale_frame(&VideoFrame::solid(3, 5, GREEN, Duration::ZERO), 17, 9);
    assert_eq!(up.size(), (17, 9));
    assert!(up.data.chunks(4).all(|p| p == GREEN));

    // 8x downscale of a 1px checkerboard averages to mid grey.
    let checker = frame_fn(64, 64, |x, y| if (x + y) % 2 == 0 { WHITE } else { [0, 0, 0, 255] });
    let down = scale_frame(&checker, 8, 8);
    assert!(down.data.chunks(4).all(|p| close(p.try_into().unwrap(), [128, 128, 128, 255], 3)), "{:?}", &down.data[..8]);

    // Only one axis changes.
    let wide = scale_frame(&gradient(4, 4), 8, 4);
    assert_eq!(wide.size(), (8, 4));
    assert_eq!(px(&wide, 0, 2)[1], px(&gradient(4, 4), 0, 2)[1]);

    let empty = scale_frame(&f, 0, 0);
    assert_eq!(empty.size(), (0, 0));
}

#[test]
fn canvas_buffer_is_reused() {
    let mut s = Setup::new();
    s.add(VideoFrame::solid(4, 4, RED, Duration::ZERO), |_| {});
    let mut c = Compositor::new(4, 4);
    let a = c.render(&s.scene, &s.frames, Duration::ZERO);
    let ptr = a.data.as_ptr();
    drop(a);
    let b = c.render(&s.scene, &s.frames, Duration::ZERO);
    assert_eq!(b.data.as_ptr(), ptr);
    // While held, a new buffer is used and the held frame is untouched.
    s.scene.items[0].visible = false;
    let c2 = c.render(&s.scene, &s.frames, Duration::ZERO);
    assert_ne!(c2.data.as_ptr(), b.data.as_ptr());
    assert_eq!(px(&b, 0, 0), RED);
    assert_eq!(px(&c2, 0, 0), BLACK);
    c.resize(2, 2);
    assert_eq!(c.render(&s.scene, &s.frames, Duration::ZERO).size(), (2, 2));
}

#[test]
fn save_png_roundtrip() {
    let f = gradient(7, 3);
    let path = std::env::temp_dir().join(format!("recorder-compositor-test-{}.png", std::process::id()));
    save_png(&f, &path).unwrap();
    let img = image::open(&path).unwrap().to_rgba8();
    std::fs::remove_file(&path).ok();
    assert_eq!(img.dimensions(), (7, 3));
    assert_eq!(img.as_raw(), &*f.data);
}

#[test]
#[ignore]
fn bench_1080p_three_layers() {
    let (w, h) = (1920u32, 1080u32);
    let mut s = Setup::new();
    // Full-screen display capture (1:1 fast path).
    s.add(gradient(w, h), |_| {});
    // 720p webcam scaled down, bilinear, semi-transparent.
    s.add(gradient(1280, 720), |it| {
        it.transform.position = [1200.0, 600.0];
        it.transform.scale = [0.5, 0.5];
        it.opacity = 0.9;
    });
    // Rotated overlay with alpha, upscaled.
    s.add(frame_fn(640, 360, |x, y| [x as u8, y as u8, 128, ((x + y) % 256) as u8]), |it| {
        it.transform.position = [300.0, 200.0];
        it.transform.scale = [1.5, 1.5];
        it.transform.rotation_deg = 15.0;
    });
    let mut c = Compositor::new(w, h);
    let iters = 200;
    for _ in 0..10 {
        drop(c.render(&s.scene, &s.frames, Duration::ZERO));
    }
    let t0 = Instant::now();
    for _ in 0..iters {
        drop(c.render(&s.scene, &s.frames, Duration::ZERO));
    }
    let ms = t0.elapsed().as_secs_f64() * 1000.0 / iters as f64;
    println!("render 1080p, 3 layers: {ms:.3} ms/frame");

    // Same scene with all items forced through the bilinear sampling path.
    let mut s2 = Setup { scene: s.scene.clone(), frames: s.frames.clone() };
    s2.scene.items[0].transform.scale = [1.0001, 1.0001];
    let t0 = Instant::now();
    for _ in 0..iters {
        drop(c.render(&s2.scene, &s2.frames, Duration::ZERO));
    }
    let ms = t0.elapsed().as_secs_f64() * 1000.0 / iters as f64;
    println!("render 1080p, 3 layers (full-screen bilinear): {ms:.3} ms/frame");

    let frame = c.render(&s.scene, &s.frames, Duration::ZERO);
    let other = VideoFrame::solid(w, h, BLUE, Duration::ZERO);
    let t0 = Instant::now();
    for i in 0..iters {
        drop(c.transition(&frame, &other, TransitionKind::Fade, i as f32 / iters as f32 * 0.98 + 0.01));
    }
    let ms = t0.elapsed().as_secs_f64() * 1000.0 / iters as f64;
    println!("fade transition 1080p: {ms:.3} ms/frame");

    let t0 = Instant::now();
    for _ in 0..iters / 4 {
        drop(scale_frame(&frame, 1280, 720));
    }
    let ms = t0.elapsed().as_secs_f64() * 1000.0 / (iters / 4) as f64;
    println!("scale_frame 1080p->720p: {ms:.3} ms/frame");

    let t0 = Instant::now();
    for _ in 0..iters / 4 {
        drop(scale_frame(&frame, 320, 180));
    }
    let ms = t0.elapsed().as_secs_f64() * 1000.0 / (iters / 4) as f64;
    println!("scale_frame 1080p->180p thumbnail: {ms:.3} ms/frame");
}

#[test]
fn worker_threads_leave_most_of_the_cpu_free() {
    use crate::worker_threads;
    assert_eq!(worker_threads(12), 4);
    assert_eq!(worker_threads(16), 4);
    assert_eq!(worker_threads(8), 2);
    assert_eq!(worker_threads(4), 2);
    assert_eq!(worker_threads(1), 2);
}
