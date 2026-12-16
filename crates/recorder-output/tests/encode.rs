//! End-to-end tests driving the real ffmpeg binary.

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use recorder_core::{AudioBuffer, AudioFormat, Container, EncoderSettings, VideoEncoder, VideoFrame, VideoSettings};
use recorder_output::{
    best_encoder, desktop_capture_works, desktop_resize_works, encoder_works, Output, OutputConfig, OutputTarget, ReplayBuffer, VideoInput,
};

const W: u32 = 320;
const H: u32 = 240;
const FPS: u32 = 30;

fn config(target: OutputTarget, container: Container) -> OutputConfig {
    OutputConfig {
        target,
        container,
        encoder: EncoderSettings { preset: "ultrafast".into(), ..Default::default() },
        video: VideoSettings { base_width: W, base_height: H, output_width: W, output_height: H, fps: FPS },
        audio: AudioFormat::default(),
        audio_tracks: Vec::new(),
        video_input: VideoInput::Frames,
    }
}

fn frame(i: u32) -> VideoFrame {
    let mut data = vec![0u8; (W * H * 4) as usize];
    for (p, px) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let x = p as u32 % W;
        px.copy_from_slice(&[((x + i * 4) % 256) as u8, (i * 8 % 256) as u8, 128, 255]);
    }
    VideoFrame::new(W, H, data, Duration::from_secs_f64(i as f64 / FPS as f64))
}

/// 10 ms of a 440 Hz sine starting at sample-frame `start`.
fn sine(start: usize) -> AudioBuffer {
    let fmt = AudioFormat::default();
    let n = fmt.sample_rate as usize / 100;
    let mut samples = Vec::with_capacity(n * 2);
    for i in 0..n {
        let t = (start + i) as f32 / fmt.sample_rate as f32;
        let v = (t * 440.0 * std::f32::consts::TAU).sin() * 0.3;
        samples.extend_from_slice(&[v, v]);
    }
    AudioBuffer { format: fmt, samples, pts: Duration::from_secs_f64(start as f64 / fmt.sample_rate as f64) }
}

/// Feed `seconds` of synthetic A/V in real time-ish (paced, like the engine).
fn feed(seconds: f64, mut push_v: impl FnMut(&VideoFrame), mut push_a: impl FnMut(&AudioBuffer)) {
    let start = Instant::now();
    let frames = (seconds * FPS as f64) as u32;
    let audio_chunks = (seconds * 100.0) as usize;
    let (mut vi, mut ai) = (0u32, 0usize);
    while vi < frames || ai < audio_chunks {
        let now = start.elapsed().as_secs_f64();
        while vi < frames && vi as f64 / FPS as f64 <= now {
            push_v(&frame(vi));
            vi += 1;
        }
        while ai < audio_chunks && ai as f64 / 100.0 <= now {
            push_a(&sine(ai * 480));
            ai += 1;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn ffprobe(path: &Path, args: &[&str]) -> String {
    let out = Command::new("ffprobe")
        .args(["-v", "error"])
        .args(args)
        .arg(path)
        .output()
        .expect("ffprobe on PATH");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// The names of an MP4/MOV file's top-level boxes, in order.
fn top_level_boxes(path: &Path) -> Vec<String> {
    let data = std::fs::read(path).unwrap();
    let mut names = Vec::new();
    let mut at = 0usize;
    while at + 8 <= data.len() {
        let mut size = u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as usize;
        names.push(String::from_utf8_lossy(&data[at + 4..at + 8]).into_owned());
        if size == 1 {
            size = u64::from_be_bytes(data[at + 8..at + 16].try_into().unwrap()) as usize;
        }
        if size < 8 {
            break;
        }
        at += size;
    }
    names
}

/// A stopped MP4/MOV recording is an ordinary file with its index first, so
/// players can skip through it (it is written fragmented while recording).
fn assert_seekable(path: &Path) {
    let boxes = top_level_boxes(path);
    assert!(!boxes.iter().any(|b| b == "moof"), "still fragmented: {boxes:?}");
    let moov = boxes.iter().position(|b| b == "moov").expect("an index (moov)");
    let mdat = boxes.iter().position(|b| b == "mdat").expect("media data (mdat)");
    assert!(moov < mdat, "index after the media: {boxes:?}");
    let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains("indexing"))
        .collect();
    assert!(leftovers.is_empty(), "temporary files left: {leftovers:?}");
}

fn check_media(path: &Path, expect_secs: f64, tol: f64) {
    let codecs = ffprobe(path, &["-show_entries", "stream=codec_type", "-of", "csv=p=0"]);
    assert!(codecs.lines().any(|l| l == "video"), "no video stream in {codecs:?}");
    assert!(codecs.lines().any(|l| l == "audio"), "no audio stream in {codecs:?}");
    let dur: f64 = ffprobe(path, &["-show_entries", "format=duration", "-of", "csv=p=0"]).parse().unwrap();
    let streams = ffprobe(path, &["-show_entries", "stream=codec_type,start_time,duration", "-of", "csv=p=0"]);
    eprintln!("{}: format duration {dur}s; streams: {}", path.display(), streams.replace('\n', " | "));
    assert!((dur - expect_secs).abs() <= tol, "duration {dur} not ≈ {expect_secs}");
}

#[test]
fn records_two_seconds_mkv() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("out.mkv");
    let out = Output::start(config(OutputTarget::File(path.clone()), Container::Mkv)).unwrap();
    feed(2.0, |f| out.push_video(f), |a| out.push_audio(a));
    let stats = out.stats();
    assert!(stats.error.is_none(), "{:?}", stats.error);
    assert!(stats.frames >= 55, "frames {}", stats.frames);
    out.stop().unwrap();
    check_media(&path, 2.0, 0.15);
}

#[test]
fn records_mp4_with_pause() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("out.mp4");
    let out = Output::start(config(OutputTarget::File(path.clone()), Container::Mp4)).unwrap();
    let start = Instant::now();
    // 1 s recorded, 0.5 s paused, 1 s recorded => ~2 s file.
    let mut vi = 0u32;
    let mut ai = 0usize;
    while start.elapsed() < Duration::from_millis(2500) {
        let now = start.elapsed().as_secs_f64();
        out.pause((1.0..1.5).contains(&now));
        while vi as f64 / FPS as f64 <= now {
            out.push_video(&frame(vi));
            vi += 1;
        }
        while ai as f64 / 100.0 <= now {
            out.push_audio(&sine(ai * 480));
            ai += 1;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    out.stop().unwrap();
    check_media(&path, 2.0, 0.2);
    assert_seekable(&path);
}

#[test]
fn bad_destination_reports_error() {
    // An unwritable stream URL: ffmpeg fails, stop() must return the error.
    let cfg = config(OutputTarget::Stream { url: "rtmp://127.0.0.1:1/app/key".into() }, Container::Flv);
    let out = Output::start(cfg).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut i = 0;
    while out.stats().error.is_none() && Instant::now() < deadline {
        out.push_video(&frame(i));
        // ffmpeg 6/7 only open the output once every input has data, so feed audio too.
        out.push_audio(&sine(i as usize * 480));
        i += 1;
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(out.stats().error.is_some());
    assert!(out.stop().is_err());
}

#[test]
fn replay_buffer_saves_last_seconds() {
    let dir = tempfile::tempdir().unwrap();
    let rb = ReplayBuffer::start(config(OutputTarget::File("ignored".into()), Container::Mkv), 4).unwrap();
    feed(7.0, |f| rb.push_video(f), |a| rb.push_audio(a));
    let path = dir.path().join("replay.mp4");
    rb.save(&path).unwrap();
    // 4 s requested, saved as whole 2 s segments including the partial newest one.
    check_media(&path, 5.0, 1.6);
    let mkv = dir.path().join("replay.mkv");
    rb.save(&mkv).unwrap();
    check_media(&mkv, 5.0, 1.6);
    rb.stop().unwrap();
}

/// Per audio stream: (title, handler_name, seconds of audio by counting AAC packets).
fn audio_tracks(path: &Path) -> Vec<(String, String, f64)> {
    let out = ffprobe(
        path,
        &[
            "-count_packets",
            "-select_streams",
            "a",
            "-show_entries",
            "stream=index,sample_rate,nb_read_packets:stream_tags=title,handler_name",
            "-of",
            "json",
        ],
    );
    // Minimal JSON digging without a JSON dependency: one object per stream.
    let mut res = Vec::new();
    for chunk in out.split("\"index\"").skip(1) {
        let field = |k: &str| -> String {
            chunk
                .split(&format!("\"{k}\": "))
                .nth(1)
                .map(|r| r.trim_start_matches('"').split(['"', ',', '\n']).next().unwrap_or("").to_string())
                .unwrap_or_default()
        };
        let rate: f64 = field("sample_rate").parse().unwrap_or(48_000.0);
        let packets: f64 = field("nb_read_packets").parse().unwrap_or(0.0);
        res.push((field("title"), field("handler_name"), packets * 1024.0 / rate));
    }
    res
}

/// A different tone per track so a mix-up would be audible in manual checks.
fn tone(start: usize, freq: f32) -> AudioBuffer {
    let mut b = sine(start);
    let rate = b.format.sample_rate as f32;
    for (i, f) in b.samples.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let v = ((start + i) as f32 / rate * freq * std::f32::consts::TAU).sin() * 0.2;
        *f = [v, v];
    }
    b
}

fn record_tracks(container: Container, ext: &str) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(format!("tracks.{ext}"));
    let mut cfg = config(OutputTarget::File(path.clone()), container);
    cfg.audio_tracks = vec!["Mix".into(), "Mic".into(), "Spotify".into()];
    let out = Output::start(cfg).unwrap();
    let mut chunk = 0usize;
    feed(
        2.0,
        |f| out.push_video(f),
        |a| {
            out.push_audio(a);
            out.push_audio_track(1, &tone(chunk * 480, 300.0));
            out.push_audio_track(2, &tone(chunk * 480, 600.0));
            out.push_audio_track(3, a); // out of range: ignored
            chunk += 1;
        },
    );
    let stats = out.stats();
    assert!(stats.error.is_none(), "{:?}", stats.error);
    out.stop().unwrap();
    check_media(&path, 2.0, 0.2);
    if container != Container::Mkv {
        assert_seekable(&path);
    }
    let tracks = audio_tracks(&path);
    eprintln!("{ext} tracks: {tracks:?}");
    assert_eq!(tracks.len(), 3, "{tracks:?}");
    for ((title, handler, secs), want) in tracks.iter().zip(["Mix", "Mic", "Spotify"]) {
        if container == Container::Mkv {
            assert_eq!(title, want);
        } else {
            assert!(title == want || handler == want, "{title:?}/{handler:?} != {want}");
            assert_eq!(handler, want);
        }
        assert!((secs - 2.0).abs() < 0.2, "track {want}: {secs}s");
    }
    let disp = ffprobe(&path, &["-select_streams", "a", "-show_entries", "stream_disposition=default", "-of", "csv=p=0"]);
    assert_eq!(disp.lines().collect::<Vec<_>>(), ["1", "0", "0"], "dispositions");
}

#[test]
fn records_three_named_tracks_mkv() {
    record_tracks(Container::Mkv, "mkv");
}

#[test]
fn records_three_named_tracks_mp4() {
    record_tracks(Container::Mp4, "mp4");
}

#[test]
fn unfed_track_is_padded_with_silence() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pad.mkv");
    let mut cfg = config(OutputTarget::File(path.clone()), Container::Mkv);
    cfg.audio_tracks = vec!["Mix".into(), "Idle".into()];
    let out = Output::start(cfg).unwrap();
    feed(2.0, |f| out.push_video(f), |a| out.push_audio(a));
    assert!(out.stats().error.is_none(), "{:?}", out.stats().error);
    out.stop().unwrap();
    check_media(&path, 2.0, 0.3);
    let tracks = audio_tracks(&path);
    assert_eq!(tracks.len(), 2);
    // The idle track trails by at most the padding threshold (0.5 s).
    assert!(tracks[1].2 > 1.4, "{tracks:?}");
}

#[test]
fn flv_keeps_only_the_mix() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("one.flv");
    let mut cfg = config(OutputTarget::File(path.clone()), Container::Flv);
    cfg.audio_tracks = vec!["Mix".into(), "Mic".into()];
    let out = Output::start(cfg).unwrap();
    feed(1.0, |f| out.push_video(f), |a| {
        out.push_audio(a);
        out.push_audio_track(1, a);
    });
    out.stop().unwrap();
    assert_eq!(audio_tracks(&path).len(), 1);
}

#[test]
fn replay_buffer_keeps_all_tracks() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(OutputTarget::File("ignored".into()), Container::Mkv);
    cfg.audio_tracks = vec!["Mix".into(), "Music".into()];
    let rb = ReplayBuffer::start(cfg, 2).unwrap();
    let mut chunk = 0usize;
    feed(
        4.0,
        |f| rb.push_video(f),
        |a| {
            rb.push_audio(a);
            rb.push_audio_track(1, &tone(chunk * 480, 500.0));
            chunk += 1;
        },
    );
    for ext in ["mkv", "mp4"] {
        let path = dir.path().join(format!("replay.{ext}"));
        rb.save(&path).unwrap();
        check_media(&path, 3.0, 1.6);
        let tracks = audio_tracks(&path);
        eprintln!("replay {ext}: {tracks:?}");
        assert_eq!(tracks.len(), 2, "{tracks:?}");
        if ext == "mkv" {
            assert_eq!(tracks[0].0, "Mix");
            assert_eq!(tracks[1].0, "Music");
        } else {
            assert_eq!(tracks[1].1, "Music");
        }
        assert!((tracks[0].2 - tracks[1].2).abs() < 0.2, "{tracks:?}");
    }
    rb.stop().unwrap();
}

#[test]
fn picks_a_working_default_encoder() {
    // x264 always works; whatever best_encoder picks must actually encode.
    assert!(encoder_works(VideoEncoder::X264));
    let best = best_encoder();
    eprintln!("best encoder here: {best:?}");
    assert!(encoder_works(best));
}

/// A flat picture of one colour.
fn flat(i: u32, rgb: [u8; 3]) -> VideoFrame {
    let mut data = vec![0u8; (W * H * 4) as usize];
    for px in data.as_chunks_mut::<4>().0 {
        px.copy_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
    }
    VideoFrame::new(W, H, data, Duration::from_secs_f64(i as f64 / FPS as f64))
}

/// The middle pixel of the first frame, decoded as a player would.
fn centre_rgb(path: &Path) -> [u8; 3] {
    let out = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-frames:v", "1", "-vf", "crop=2:2", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
        .output()
        .expect("ffmpeg on PATH");
    assert!(out.stdout.len() >= 3, "no frame decoded from {}", path.display());
    [out.stdout[0], out.stdout[1], out.stdout[2]]
}

#[test]
fn nvenc_records_with_correct_colours() {
    if !encoder_works(VideoEncoder::NvencH264) {
        eprintln!("skipped: NVENC does not work on this machine");
        return;
    }
    let colour = [200, 60, 30];
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(OutputTarget::File(dir.path().join("x")), Container::Mkv);
    cfg.encoder = EncoderSettings { encoder: VideoEncoder::NvencH264, ..Default::default() };

    // A recording and an Instant Replay save, both through the real pipeline.
    let path = dir.path().join("nvenc.mkv");
    cfg.target = OutputTarget::File(path.clone());
    let out = Output::start(cfg.clone()).unwrap();
    let rb = ReplayBuffer::start(cfg, 4).unwrap();
    let mut i = 0;
    feed(
        2.5,
        |_| {
            let f = flat(i, colour);
            out.push_video(&f);
            rb.push_video(&f);
            i += 1;
        },
        |a| {
            out.push_audio(a);
            rb.push_audio(a);
        },
    );
    assert!(out.stats().error.is_none(), "{:?}", out.stats().error);
    out.stop().unwrap();
    let replay = dir.path().join("replay.mkv");
    rb.save(&replay).unwrap();
    rb.stop().unwrap();

    for p in [&path, &replay] {
        let codec = ffprobe(p, &["-select_streams", "v", "-show_entries", "stream=codec_name,pix_fmt", "-of", "csv=p=0"]);
        assert_eq!(codec, "h264,yuv420p", "{}", p.display());
        let tags = ffprobe(p, &["-select_streams", "v", "-show_entries", "stream=color_range,color_space", "-of", "csv=p=0"]);
        eprintln!("{}: colours labelled {tags}", p.display());
        // Never the bogus RGB label NVENC gives raw RGBA input.
        assert!(!tags.contains("gbr") && !tags.contains("pc"), "{}: {tags}", p.display());
        let got = centre_rgb(p);
        for c in 0..3 {
            assert!(got[c].abs_diff(colour[c]) <= 4, "{}: colour {got:?}, expected {colour:?}", p.display());
        }
    }
    check_media(&path, 2.5, 0.2);
}

/// A recording of the primary monitor captured by ffmpeg on the graphics card,
/// with the audio still coming from `push_audio`. None when this PC cannot.
fn desktop_config(path: &Path, container: Container) -> Option<OutputConfig> {
    if !desktop_capture_works() {
        eprintln!("skipped: no GPU screen capture with NVENC here");
        return None;
    }
    let out = recorder_capture::gpu_output(None)?;
    let mut cfg = config(OutputTarget::File(path.to_path_buf()), container);
    cfg.encoder = EncoderSettings { encoder: VideoEncoder::NvencH264, ..Default::default() };
    cfg.video = VideoSettings {
        base_width: out.width,
        base_height: out.height,
        output_width: out.width,
        output_height: out.height,
        fps: FPS,
    };
    cfg.video_input = VideoInput::Desktop { output_index: out.index, monitor: out.monitor, show_cursor: true };
    Some(cfg)
}

fn video_info(path: &Path) -> String {
    ffprobe(path, &["-select_streams", "v", "-show_entries", "stream=codec_name,width,height,color_range,color_space", "-of", "csv=p=0"])
}

/// Screen captures running at once (with a game on screen, say) can starve
/// each other of frames: these tests take turns.
fn one_screen_capture_at_a_time() -> std::sync::MutexGuard<'static, ()> {
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    TURN.lock().unwrap_or_else(|e| e.into_inner())
}

#[test]
fn desktop_capture_records_the_screen() {
    let _turn = one_screen_capture_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("desktop.mp4");
    let Some(cfg) = desktop_config(&path, Container::Mp4) else { return };
    let (w, h) = (cfg.video.output_width, cfg.video.output_height);
    let out = Output::start(cfg).unwrap();
    assert!(!out.wants_frames());
    feed(3.0, |f| out.push_video(f), |a| out.push_audio(a));
    let stats = out.stats();
    assert!(stats.error.is_none(), "{:?}", stats.error);
    out.stop().unwrap();
    assert_eq!(video_info(&path), format!("h264,{w},{h},tv,smpte170m"));
    // Audio is aligned to when the capture started, so the two run the same length.
    check_media(&path, 3.0, 0.4);
}

/// [`desktop_config`] saved at two thirds of the screen's size (1080p as 720p),
/// shrunk on the graphics card. None when this PC cannot.
fn resized_desktop_config(path: &Path, container: Container) -> Option<OutputConfig> {
    if !desktop_resize_works() {
        eprintln!("skipped: no GPU resize of the screen capture here");
        return None;
    }
    let mut cfg = desktop_config(path, container)?;
    cfg.video.output_width = cfg.video.base_width * 2 / 3 / 2 * 2;
    cfg.video.output_height = cfg.video.base_height * 2 / 3 / 2 * 2;
    Some(cfg)
}

#[test]
fn desktop_capture_records_smaller_than_the_screen() {
    let _turn = one_screen_capture_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("small.mov");
    let Some(mut cfg) = resized_desktop_config(&path, Container::Mov) else { return };
    cfg.audio_tracks = vec!["Mix".into(), "Mic".into()];
    let (w, h) = (cfg.video.output_width, cfg.video.output_height);
    let out = Output::start(cfg).unwrap();
    assert!(!out.wants_frames());
    feed(3.0, |_| {}, |a| {
        out.push_audio(a);
        out.push_audio_track(1, a);
    });
    assert!(out.stats().error.is_none(), "{:?}", out.stats().error);
    out.stop().unwrap();
    assert_eq!(video_info(&path), format!("h264,{w},{h},tv,smpte170m"));
    assert_seekable(&path);
    let names: Vec<_> = audio_tracks(&path).into_iter().map(|t| t.1).collect();
    assert_eq!(names, ["Mix", "Mic"], "track names kept");
    // Windows Graphics Capture sends its first picture when the screen next
    // changes, which on a still test screen can take up to a second (a game
    // changes it every frame). The recording starts with that picture.
    check_media(&path, 2.6, 0.7);
}

#[test]
fn desktop_capture_replay_buffer_smaller_than_the_screen() {
    let _turn = one_screen_capture_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    let Some(cfg) = resized_desktop_config(&dir.path().join("x"), Container::Mkv) else { return };
    let (w, h) = (cfg.video.output_width, cfg.video.output_height);
    let rb = ReplayBuffer::start(cfg, 4).unwrap();
    // A second longer than the full-size test: the first picture can take
    // that long on a still screen (see `desktop_capture_records_smaller_than_the_screen`).
    feed(6.0, |_| {}, |a| rb.push_audio(a));
    let path = dir.path().join("replay.mp4");
    rb.save(&path).unwrap();
    rb.stop().unwrap();
    assert!(video_info(&path).starts_with(&format!("h264,{w},{h},tv,")), "{}", video_info(&path));
    check_media(&path, 4.5, 1.6);
}

#[test]
fn desktop_capture_pause_joins_parts() {
    let _turn = one_screen_capture_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paused.mkv");
    let Some(mut cfg) = desktop_config(&path, Container::Mkv) else { return };
    cfg.audio_tracks = vec!["Mix".into(), "Mic".into()];
    let out = Output::start(cfg).unwrap();
    let both = |a: &AudioBuffer| {
        out.push_audio(a);
        out.push_audio_track(1, a);
    };
    feed(2.0, |_| {}, both);
    out.pause(true);
    let paused_at = out.stats().duration;
    feed(1.5, |_| {}, both); // not recorded
    assert_eq!(out.stats().duration, paused_at, "duration does not grow while paused");
    out.pause(false);
    feed(2.0, |_| {}, both);
    assert!(out.stats().error.is_none(), "{:?}", out.stats().error);
    out.stop().unwrap();

    let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(left, ["paused.mkv"], "parts are removed after joining");
    check_media(&path, 4.0, 0.6);
    let names: Vec<_> = audio_tracks(&path).into_iter().map(|t| t.0).collect();
    assert_eq!(names, ["Mix", "Mic"]);
}

#[test]
fn desktop_capture_replay_buffer() {
    let _turn = one_screen_capture_at_a_time();
    let dir = tempfile::tempdir().unwrap();
    let Some(cfg) = desktop_config(&dir.path().join("x"), Container::Mkv) else { return };
    let rb = ReplayBuffer::start(cfg, 4).unwrap();
    assert!(!rb.wants_frames());
    feed(5.0, |_| {}, |a| rb.push_audio(a));
    let path = dir.path().join("replay.mp4");
    rb.save(&path).unwrap();
    rb.stop().unwrap();
    // Saved through MPEG-TS segments, which keep only the H.264 stream's own
    // label: bt470bg there, the same BT.601 colours as smpte170m.
    let info = video_info(&path);
    assert!(info.ends_with("tv,smpte170m") || info.ends_with("tv,bt470bg"), "{info}");
    check_media(&path, 4.5, 1.6);
}
