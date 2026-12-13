//! End-to-end tests driving the real ffmpeg binary.

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use recorder_core::{AudioBuffer, AudioFormat, Container, EncoderSettings, VideoFrame, VideoSettings};
use recorder_output::{Output, OutputConfig, OutputTarget, ReplayBuffer};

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
