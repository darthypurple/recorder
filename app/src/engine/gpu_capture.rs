//! Fast GPU recording: when the picture being recorded is nothing but one whole
//! monitor, ffmpeg captures that monitor itself on the graphics card and hands
//! it straight to NVENC, the way NVIDIA's and AMD's own recorders do. The
//! picture never passes through the CPU, so recording costs a game almost
//! nothing. A smaller output size (say a 1080p screen saved as 720p) is
//! shrunk on the graphics card too. Anything else (overlays, several sources,
//! an output of another shape) is recorded through the compositor as before.

use recorder_capture::GpuOutput;
use recorder_core::{Crop, SceneCollection, Settings, SourceKind, VideoEncoder};
use recorder_output::VideoInput;

/// How the recording and Instant Replay get their picture right now.
pub fn choose(settings: &Settings, collection: &SceneCollection) -> VideoInput {
    let v = &settings.video;
    let nvenc = matches!(settings.recording.encoder.encoder, VideoEncoder::NvencH264 | VideoEncoder::NvencHevc);
    if !settings.recording.gpu_capture || !nvenc {
        return VideoInput::Frames;
    }
    let resized = (v.base_width, v.base_height) != (v.output_width, v.output_height);
    if resized && !(same_shape((v.base_width, v.base_height), (v.output_width, v.output_height)) && recorder_output::desktop_resize_works()) {
        return VideoInput::Frames;
    }
    match whole_monitor(collection, (v.base_width, v.base_height), recorder_capture::gpu_output) {
        Some(input) if recorder_output::desktop_capture_works() => input,
        _ => VideoInput::Frames,
    }
}

/// Whether `output` is `canvas` shrunk evenly (within 1%, so 1366x768 counts
/// as 16:9), with the even sides video needs. The compositor handles other
/// shapes.
fn same_shape(canvas: (u32, u32), output: (u32, u32)) -> bool {
    let (cw, ch) = (u64::from(canvas.0), u64::from(canvas.1));
    let (ow, oh) = (u64::from(output.0), u64::from(output.1));
    ow > 0 && oh > 0 && ow <= cw && oh <= ch && ow % 2 == 0 && oh % 2 == 0 && (ow * ch).abs_diff(oh * cw) * 100 <= ow * ch
}

/// The program scene shows exactly one monitor, untouched and filling the
/// canvas exactly, and nothing else that draws.
fn whole_monitor(
    collection: &SceneCollection,
    canvas: (u32, u32),
    gpu_output: impl Fn(Option<&str>) -> Option<GpuOutput>,
) -> Option<VideoInput> {
    let scene = collection.scene(collection.program_scene?)?;
    let mut drawn = scene.items.iter().filter(|i| i.visible).filter_map(|i| {
        let src = collection.source(i.source)?;
        src.kind.has_video().then_some((i, &src.kind))
    });
    let (item, kind) = drawn.next()?;
    if drawn.next().is_some() {
        return None;
    }
    let SourceKind::Display { monitor, show_cursor } = kind else { return None };
    let t = &item.transform;
    let untouched = item.opacity >= 0.999
        && t.rotation_deg.abs() < 0.01
        && t.crop == Crop::default()
        && t.position[0].abs() < 0.5
        && t.position[1].abs() < 0.5
        && (t.scale[0] - 1.0).abs() < 0.001
        && (t.scale[1] - 1.0).abs() < 0.001;
    if !untouched {
        return None;
    }
    let out = gpu_output(monitor.as_deref())?;
    ((out.width, out.height) == canvas)
        .then_some(VideoInput::Desktop { output_index: out.index, monitor: out.monitor, show_cursor: *show_cursor })
}

#[cfg(test)]
mod tests {
    use super::*;
    use recorder_core::{SceneItem, SourceConfig, SourceId};

    fn monitor(m: Option<&str>) -> Option<GpuOutput> {
        match m {
            None | Some("main") => Some(GpuOutput { index: 0, monitor: 0, width: 1920, height: 1080 }),
            Some("side") => Some(GpuOutput { index: 1, monitor: 0, width: 2560, height: 1440 }),
            _ => None,
        }
    }

    fn add(c: &mut SceneCollection, kind: SourceKind) -> usize {
        let id = SourceId::new();
        c.sources.push(SourceConfig { id, name: "s".into(), kind });
        let scene = c.program_scene.unwrap();
        let scene = c.scenes.iter_mut().find(|s| s.id == scene).unwrap();
        scene.items.push(SceneItem::new(id));
        scene.items.len() - 1
    }

    fn item(c: &mut SceneCollection, i: usize) -> &mut SceneItem {
        let scene = c.program_scene.unwrap();
        &mut c.scenes.iter_mut().find(|s| s.id == scene).unwrap().items[i]
    }

    fn display(m: Option<&str>) -> SourceKind {
        SourceKind::Display { monitor: m.map(Into::into), show_cursor: true }
    }

    const HD: (u32, u32) = (1920, 1080);
    const DESKTOP0: Option<VideoInput> = Some(VideoInput::Desktop { output_index: 0, monitor: 0, show_cursor: true });

    #[test]
    fn one_whole_monitor_is_captured_on_the_gpu() {
        let mut c = SceneCollection::default();
        add(&mut c, display(None));
        assert_eq!(whole_monitor(&c, HD, monitor), DESKTOP0);
        // Audio sources draw nothing and don't matter.
        add(&mut c, SourceKind::AudioOutput { device: None });
        add(&mut c, SourceKind::AudioInput { device: None });
        assert_eq!(whole_monitor(&c, HD, monitor), DESKTOP0);
        // The cursor setting is passed on.
        c.sources[0].kind = SourceKind::Display { monitor: None, show_cursor: false };
        assert_eq!(whole_monitor(&c, HD, monitor), Some(VideoInput::Desktop { output_index: 0, monitor: 0, show_cursor: false }));
    }

    #[test]
    fn smaller_outputs_of_the_same_shape_can_be_resized_on_the_gpu() {
        assert!(same_shape(HD, (1280, 720)));
        assert!(same_shape(HD, (1366, 768)), "close enough to 16:9");
        assert!(same_shape((2560, 1440), (1920, 1080)));
        assert!(!same_shape(HD, (1280, 1024)), "another shape");
        assert!(!same_shape((1280, 720), HD), "bigger than the screen");
        assert!(!same_shape(HD, (853, 480)), "odd width");
        assert!(!same_shape(HD, (0, 0)));
    }

    #[test]
    fn second_monitor_uses_its_own_output() {
        let mut c = SceneCollection::default();
        add(&mut c, display(Some("side")));
        assert_eq!(whole_monitor(&c, (2560, 1440), monitor), Some(VideoInput::Desktop { output_index: 1, monitor: 0, show_cursor: true }));
        assert_eq!(whole_monitor(&c, HD, monitor), None, "canvas is not the monitor's size");
        c.sources[0].kind = display(Some("unplugged"));
        assert_eq!(whole_monitor(&c, HD, monitor), None);
    }

    #[test]
    fn anything_else_on_the_picture_uses_the_compositor() {
        let mut c = SceneCollection::default();
        add(&mut c, display(None));
        let overlay = add(&mut c, SourceKind::Text {
            text: "hi".into(),
            font_size: 20.0,
            color: [255; 4],
            background: [0; 4],
        });
        assert_eq!(whole_monitor(&c, HD, monitor), None, "an overlay");
        item(&mut c, overlay).visible = false;
        assert_eq!(whole_monitor(&c, HD, monitor), DESKTOP0, "a hidden overlay is fine");

        let edits: [fn(&mut SceneItem); 5] = [
            |i| i.transform.scale = [0.5, 0.5],
            |i| i.transform.position = [10.0, 0.0],
            |i| i.transform.rotation_deg = 90.0,
            |i| i.transform.crop.left = 8,
            |i| i.opacity = 0.5,
        ];
        for edit in edits {
            let mut c2 = c.clone();
            edit(item(&mut c2, 0));
            assert_eq!(whole_monitor(&c2, HD, monitor), None);
        }

        let mut w = SceneCollection::default();
        add(&mut w, SourceKind::Window { window: Some("1".into()), show_cursor: true });
        assert_eq!(whole_monitor(&w, HD, monitor), None, "window capture");
        assert_eq!(whole_monitor(&SceneCollection::default(), HD, monitor), None, "empty scene");
    }
}
