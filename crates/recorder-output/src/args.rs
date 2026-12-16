//! Pure ffmpeg command-line construction (no process spawning here, so it is unit-testable).

use anyhow::{bail, Result};
use recorder_core::{AudioFormat, Container, EncoderSettings, RateControl, VideoEncoder, VideoSettings};

use crate::VideoInput;

/// Which kind of output the arguments are for. Affects tuning and muxer flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Purpose {
    Record,
    Stream,
    Replay,
}

/// Map an encoder choice to a concrete ffmpeg codec name.
///
/// `available` reports whether ffmpeg lists a codec (see [`crate::encoder_available`]); it
/// is only consulted where a platform fallback is needed (VAAPI is Linux-only, so on
/// Windows the VAAPI choices map to Intel QSV or AMD AMF if ffmpeg has them).
pub(crate) fn resolve_codec(enc: VideoEncoder, windows: bool, available: impl Fn(&str) -> bool) -> Result<&'static str> {
    Ok(match enc {
        VideoEncoder::X264 => "libx264",
        VideoEncoder::X265 => "libx265",
        VideoEncoder::NvencH264 => "h264_nvenc",
        VideoEncoder::NvencHevc => "hevc_nvenc",
        VideoEncoder::SvtAv1 => "libsvtav1",
        VideoEncoder::VaapiH264 | VideoEncoder::VaapiHevc if windows => {
            let (qsv, amf) = if enc == VideoEncoder::VaapiH264 {
                ("h264_qsv", "h264_amf")
            } else {
                ("hevc_qsv", "hevc_amf")
            };
            if available(qsv) {
                qsv
            } else if available(amf) {
                amf
            } else {
                bail!(
                    "VAAPI is not available on Windows and ffmpeg has neither {qsv} (Intel QSV) nor {amf} (AMD AMF); \
                     choose x264/x265, NVENC or SVT-AV1 instead"
                )
            }
        }
        VideoEncoder::VaapiH264 => "h264_vaapi",
        VideoEncoder::VaapiHevc => "hevc_vaapi",
    })
}

fn is_hevc(codec: &str) -> bool {
    codec.starts_with("hevc") || codec == "libx265"
}

/// Global options that must precede the inputs.
pub(crate) fn pre_input_args(codec: &str) -> Vec<String> {
    if codec.ends_with("_vaapi") {
        let dev = std::env::var("RECORDER_VAAPI_DEVICE").unwrap_or_else(|_| "/dev/dri/renderD128".into());
        vec!["-vaapi_device".into(), dev]
    } else {
        Vec::new()
    }
}

/// How frames reach NVENC. With `gpu` the RGBA frames are uploaded and
/// converted to video colours on the graphics card (CUDA), which frees most of
/// the CPU time ffmpeg would spend converting; the result is labelled as the
/// standard limited-range BT.601 it is. Without it ffmpeg converts on the CPU.
pub(crate) fn nvenc_input_args(gpu: bool) -> &'static [&'static str] {
    if gpu {
        &["-vf", "hwupload_cuda,scale_cuda=format=nv12"]
    } else {
        &["-pix_fmt", "yuv420p"]
    }
}

/// Labels for limited-range BT.601, the video colours NVENC and `scale_cuda`
/// convert screen pictures to.
const BT601_LABELS: &str = "setparams=range=tv:colorspace=smpte170m:color_primaries=smpte170m:color_trc=smpte170m";

/// Frames captured on the graphics card (`ddagrab`) go to NVENC as they are; it
/// converts them to limited-range BT.601 itself. The frames say "full-range RGB",
/// which would end up in the file's labels, so they are relabelled to match.
pub(crate) const DESKTOP_NVENC_ARGS: &[&str] = &["-vf", BT601_LABELS];

/// The CUDA device a resized screen capture uses (see [`Frames::DesktopResized`]).
const CUDA_DEVICE: &str = "hug_cuda";

/// Global options that give a resized screen capture its CUDA device.
pub(crate) fn desktop_resize_device_args() -> [String; 4] {
    ["-init_hw_device".into(), format!("cuda={CUDA_DEVICE}"), "-filter_hw_device".into(), CUDA_DEVICE.into()]
}

/// Windows Graphics Capture of monitor output `index` (as `ddagrab` numbers
/// them), resized to `width`x`height` by Windows on the graphics card as it is
/// captured, so the smaller picture goes to NVENC without a copy. It captures
/// up to twice `fps` and the output filter keeps exactly `fps`, so a frame
/// that arrives a little late doesn't become a repeated one.
/// `monitor` is its Windows handle (HMONITOR); 0 picks it by number instead.
pub(crate) fn wgc_capture_source(index: u32, monitor: u64, fps: u32, show_cursor: bool, width: u32, height: u32) -> String {
    let monitor = if monitor != 0 { format!("hmonitor={monitor}") } else { format!("monitor_idx={index}") };
    let fps = fps.max(1);
    format!(
        "gfxcapture={monitor}:max_framerate={}:capture_cursor={}:width={width}:height={height}:resize_mode=scale:scale_mode=bicubic",
        (fps * 2).min(240),
        u8::from(show_cursor)
    )
}

/// NVENC's filter for [`wgc_capture_source`] frames: a steady `fps`, labelled
/// with the colours NVENC converts them to.
pub(crate) fn wgc_filter(fps: u32) -> String {
    format!("fps={},{BT601_LABELS}", fps.max(1))
}

/// Shrinks a screen captured on the graphics card to `width`x`height` and turns
/// it into video colours on the graphics card (CUDA). ffmpeg's Direct3D
/// resize (`scale_d3d11`) cannot create its pictures here, so each frame is
/// copied once to memory and straight back onto the card for CUDA; the CPU
/// does no per-pixel work, which keeps this far cheaper than the compositor.
/// Used where Windows Graphics Capture isn't available.
pub(crate) fn desktop_resize_filter(width: u32, height: u32) -> String {
    format!("hwdownload,format=bgra,hwupload,scale_cuda={width}:{height}:format=nv12:interp_algo=lanczos,{BT601_LABELS}")
}

/// Where an output's frames come from, as far as its ffmpeg command is concerned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Frames {
    /// Raw pictures piped in from the compositor.
    Piped,
    /// ffmpeg's own GPU screen capture, at the screen's size.
    Desktop,
    /// ffmpeg's own GPU screen capture, shrunk on the graphics card (CUDA) to this size.
    DesktopResized(u32, u32),
    /// Windows Graphics Capture of the screen, resized to this size as it is
    /// captured. Preferred for smaller recordings: it takes the least from a game.
    DesktopWgc(u32, u32),
}

impl Frames {
    /// `wgc`: whether Windows Graphics Capture works here ([`crate::wgc_resize_works`]).
    pub(crate) fn of(video: &VideoSettings, input: &VideoInput, wgc: bool) -> Self {
        let size = (video.output_width, video.output_height);
        match input {
            VideoInput::Frames => Frames::Piped,
            VideoInput::Desktop { .. } if (video.base_width, video.base_height) == size => Frames::Desktop,
            VideoInput::Desktop { .. } if wgc => Frames::DesktopWgc(size.0, size.1),
            VideoInput::Desktop { .. } => Frames::DesktopResized(size.0, size.1),
        }
    }

    /// [`Frames::of`], testing for Windows Graphics Capture only when the
    /// recording would use it (a screen recorded smaller than it is), so other
    /// recordings never wait for that test.
    pub(crate) fn choose(video: &VideoSettings, input: &VideoInput) -> Self {
        let resized = matches!(input, VideoInput::Desktop { .. })
            && (video.base_width, video.base_height) != (video.output_width, video.output_height);
        Self::of(video, input, resized && crate::wgc_resize_works())
    }

    pub(crate) fn desktop(self) -> bool {
        self != Frames::Piped
    }
}

/// ffmpeg's own GPU screen capture of Desktop Duplication output `index`.
pub(crate) fn desktop_capture_source(index: u32, fps: u32, show_cursor: bool) -> String {
    format!("ddagrab=output_idx={index}:framerate={}:draw_mouse={}", fps.max(1), u8::from(show_cursor))
}

fn k(kbps: u32) -> String {
    format!("{kbps}k")
}

/// Video encoder options (codec, rate control, preset, GOP, pixel format).
/// `frames`: where the pictures come from (screen capture is NVENC only).
pub(crate) fn video_args(enc: &EncoderSettings, codec: &str, fps: u32, purpose: Purpose, frames: Frames) -> Vec<String> {
    let mut a: Vec<String> = Vec::new();
    let mut push = |items: &[&str]| a.extend(items.iter().map(|s| s.to_string()));
    let br = enc.bitrate_kbps.max(100);
    let q = enc.quality.to_string();
    let stream = purpose == Purpose::Stream;

    match codec {
        "libx264" | "libx265" => {
            let preset = if enc.preset.trim().is_empty() { "veryfast" } else { enc.preset.trim() };
            push(&["-c:v", codec, "-preset", preset]);
            match enc.rate_control {
                RateControl::Quality => push(&["-crf", &q]),
                RateControl::Cbr => push(&["-b:v", &k(br), "-maxrate", &k(br), "-bufsize", &k(br * 2)]),
                RateControl::Vbr => push(&["-b:v", &k(br), "-maxrate", &k(br * 3 / 2), "-bufsize", &k(br * 2)]),
            }
            if stream {
                push(&["-tune", "zerolatency"]);
            }
            push(&["-pix_fmt", "yuv420p"]);
        }
        c if c.ends_with("_vaapi") => {
            push(&["-vf", "format=nv12,hwupload", "-c:v", codec]);
            match enc.rate_control {
                RateControl::Quality => push(&["-rc_mode", "CQP", "-qp", &q]),
                RateControl::Cbr => {
                    push(&["-rc_mode", "CBR", "-b:v", &k(br), "-maxrate", &k(br), "-bufsize", &k(br * 2)])
                }
                RateControl::Vbr => push(&["-rc_mode", "VBR", "-b:v", &k(br), "-maxrate", &k(br * 3 / 2)]),
            }
        }
        c if c.ends_with("_nvenc") => {
            push(&["-c:v", codec, "-preset", "p4"]);
            if stream {
                push(&["-tune", "ll"]);
            }
            match enc.rate_control {
                RateControl::Quality => push(&["-rc", "vbr", "-cq", &q, "-b:v", "0"]),
                RateControl::Cbr => push(&["-rc", "cbr", "-b:v", &k(br), "-maxrate", &k(br), "-bufsize", &k(br * 2)]),
                RateControl::Vbr => {
                    push(&["-rc", "vbr", "-b:v", &k(br), "-maxrate", &k(br * 3 / 2), "-bufsize", &k(br * 2)])
                }
            }
            match frames {
                Frames::Piped => push(nvenc_input_args(crate::gpu_colour_conversion())),
                Frames::Desktop => push(DESKTOP_NVENC_ARGS),
                Frames::DesktopResized(w, h) => push(&["-vf", &desktop_resize_filter(w, h)]),
                Frames::DesktopWgc(..) => push(&["-vf", &wgc_filter(fps)]),
            }
        }
        c if c.ends_with("_qsv") => {
            push(&["-c:v", codec, "-preset", "veryfast"]);
            match enc.rate_control {
                RateControl::Quality => push(&["-global_quality", &q]),
                RateControl::Cbr => push(&["-b:v", &k(br), "-maxrate", &k(br), "-bufsize", &k(br * 2)]),
                RateControl::Vbr => push(&["-b:v", &k(br), "-maxrate", &k(br * 3 / 2)]),
            }
            push(&["-pix_fmt", "nv12"]);
        }
        c if c.ends_with("_amf") => {
            push(&["-c:v", codec, "-quality", "balanced"]);
            match enc.rate_control {
                RateControl::Quality => push(&["-rc", "cqp", "-qp_i", &q, "-qp_p", &q]),
                RateControl::Cbr => push(&["-rc", "cbr", "-b:v", &k(br), "-maxrate", &k(br), "-bufsize", &k(br * 2)]),
                RateControl::Vbr => push(&["-rc", "vbr_peak", "-b:v", &k(br), "-maxrate", &k(br * 3 / 2)]),
            }
            push(&["-pix_fmt", "nv12"]);
        }
        _ => {
            // libsvtav1 (and any unknown codec: best-effort generic options)
            push(&["-c:v", codec]);
            if codec == "libsvtav1" {
                push(&["-preset", "8"]);
            }
            match enc.rate_control {
                RateControl::Quality => push(&["-crf", &q]),
                RateControl::Cbr | RateControl::Vbr => push(&["-b:v", &k(br)]),
            }
            push(&["-pix_fmt", "yuv420p"]);
        }
    }

    let gop_sec = if purpose == Purpose::Replay { 2 } else { enc.keyframe_sec.max(1) };
    a.push("-g".into());
    a.push((fps.max(1) * gop_sec).to_string());
    if purpose == Purpose::Replay {
        // Segments can only be cut on keyframes; force one every 2 s regardless of codec.
        a.push("-force_key_frames".into());
        a.push("expr:gte(t,n_forced*2)".into());
    }
    a
}

pub(crate) fn audio_args(enc: &EncoderSettings) -> Vec<String> {
    vec!["-c:a".into(), "aac".into(), "-b:a".into(), k(enc.audio_bitrate_kbps.max(32))]
}

/// Muxer selection for a file target.
pub(crate) fn file_muxer_args(container: Container, codec: &str) -> Vec<String> {
    let mut a: Vec<String> = Vec::new();
    let fmt = match container {
        Container::Mkv => "matroska",
        Container::Mp4 => "mp4",
        Container::Mov => "mov",
        Container::Flv => "flv",
        Container::Ts => "mpegts",
    };
    if matches!(container, Container::Mp4 | Container::Mov) {
        // Fragmented MP4/MOV: a crash or power loss still leaves a playable file
        // (a classic MP4 has its index written only at the very end).
        a.extend(["-movflags".into(), "+frag_keyframe+empty_moov+default_base_moof".into()]);
        if is_hevc(codec) {
            a.extend(["-tag:v".into(), "hvc1".into()]);
        }
    }
    a.extend(["-f".into(), fmt.into()]);
    a
}

/// Muxer selection for a stream URL: FLV for rtmp(s), MPEG-TS for srt/udp/others.
pub(crate) fn stream_muxer_args(url: &str) -> Vec<String> {
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("rtmp://") || lower.starts_with("rtmps://") {
        vec!["-flvflags".into(), "no_duration_filesize".into(), "-f".into(), "flv".into()]
    } else {
        vec!["-f".into(), "mpegts".into()]
    }
}

/// Common leading options + the inputs (raw RGBA video on stdin, then one f32le audio
/// input per entry of `audio_urls`) + the stream mapping (video, then the audio tracks
/// in order).
pub(crate) fn input_args(
    video: &VideoSettings,
    input: &VideoInput,
    frames: Frames,
    audio: AudioFormat,
    codec: &str,
    audio_urls: &[String],
) -> Vec<String> {
    let mut a: Vec<String> = [
        "-hide_banner",
        "-loglevel",
        "warning",
        "-nostats",
        "-progress",
        "pipe:1",
        "-y",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    if *input == VideoInput::Frames {
        // A screen capture never ends by itself, so those outputs are stopped by
        // typing q on stdin; frames from the pipe end with the pipe.
        a.insert(1, "-nostdin".into());
    }
    a.extend(pre_input_args(codec));
    // All inputs are raw with their format given explicitly, so skip stream analysis.
    // Older ffmpeg (6/7) otherwise spends seconds probing the real-time audio sockets
    // without reading stdin, which stalls the video writer and drops frames.
    let no_probe = || ["-probesize".to_string(), "32".into(), "-analyzeduration".into(), "0".into()];
    match input {
        VideoInput::Frames => {
            a.extend(no_probe());
            a.extend([
                "-f".to_string(),
                "rawvideo".into(),
                "-pix_fmt".into(),
                "rgba".into(),
                "-s".into(),
                format!("{}x{}", video.output_width, video.output_height),
                "-framerate".into(),
                video.fps.max(1).to_string(),
                "-i".into(),
                "pipe:0".into(),
            ]);
        }
        VideoInput::Desktop { output_index, monitor, show_cursor } => {
            let src = match frames {
                Frames::DesktopWgc(w, h) => wgc_capture_source(*output_index, *monitor, video.fps, *show_cursor, w, h),
                Frames::DesktopResized(..) => {
                    a.extend(desktop_resize_device_args());
                    desktop_capture_source(*output_index, video.fps, *show_cursor)
                }
                _ => desktop_capture_source(*output_index, video.fps, *show_cursor),
            };
            a.extend(["-f".to_string(), "lavfi".into(), "-i".into(), src]);
        }
    }
    for url in audio_urls {
        a.extend(no_probe());
        a.extend([
            "-f".to_string(),
            "f32le".into(),
            "-ar".into(),
            audio.sample_rate.to_string(),
            "-ac".into(),
            audio.channels.to_string(),
            "-i".into(),
            url.clone(),
        ]);
    }
    a.extend(["-map".to_string(), "0:v:0".into()]);
    for i in 0..audio_urls.len() {
        a.extend(["-map".to_string(), format!("{}:a:0", i + 1)]);
    }
    a
}

/// Per-track output metadata: a title for every named track (plus `handler_name`,
/// which is what MP4/MOV players show), and with several tracks only the first one
/// (the mix) is flagged default so players play the mix.
pub(crate) fn audio_track_metadata_args(names: &[String], mp4_like: bool) -> Vec<String> {
    let mut a = Vec::new();
    for (i, name) in names.iter().enumerate() {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        a.extend([format!("-metadata:s:a:{i}"), format!("title={name}")]);
        if mp4_like {
            a.extend([format!("-metadata:s:a:{i}"), format!("handler_name={name}")]);
        }
    }
    if names.len() > 1 {
        for i in 0..names.len() {
            a.extend([format!("-disposition:a:{i}"), if i == 0 { "default".into() } else { "0".into() }]);
        }
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has_pair(a: &[String], k: &str, v: &str) -> bool {
        a.windows(2).any(|w| w[0] == k && w[1] == v)
    }

    #[test]
    fn codec_resolution() {
        assert_eq!(resolve_codec(VideoEncoder::X264, false, |_| false).unwrap(), "libx264");
        assert_eq!(resolve_codec(VideoEncoder::VaapiHevc, false, |_| false).unwrap(), "hevc_vaapi");
        assert_eq!(resolve_codec(VideoEncoder::VaapiH264, true, |c| c == "h264_amf").unwrap(), "h264_amf");
        assert_eq!(resolve_codec(VideoEncoder::VaapiH264, true, |_| true).unwrap(), "h264_qsv");
        assert!(resolve_codec(VideoEncoder::VaapiHevc, true, |_| false).is_err());
    }

    #[test]
    fn x264_quality_record() {
        let enc = EncoderSettings::default();
        let a = video_args(&enc, "libx264", 30, Purpose::Record, Frames::Piped);
        assert!(has_pair(&a, "-c:v", "libx264"));
        assert!(has_pair(&a, "-preset", "veryfast"));
        assert!(has_pair(&a, "-crf", "20"));
        assert!(has_pair(&a, "-g", "60"));
        assert!(has_pair(&a, "-pix_fmt", "yuv420p"));
        assert!(!a.contains(&"zerolatency".to_string()));
    }

    #[test]
    fn x264_cbr_stream() {
        let enc = EncoderSettings { rate_control: RateControl::Cbr, bitrate_kbps: 4500, ..Default::default() };
        let a = video_args(&enc, "libx264", 60, Purpose::Stream, Frames::Piped);
        assert!(has_pair(&a, "-b:v", "4500k"));
        assert!(has_pair(&a, "-maxrate", "4500k"));
        assert!(has_pair(&a, "-bufsize", "9000k"));
        assert!(has_pair(&a, "-tune", "zerolatency"));
        assert!(has_pair(&a, "-g", "120"));
    }

    #[test]
    fn hardware_and_av1() {
        let enc = EncoderSettings::default();
        let v = video_args(&enc, "h264_vaapi", 30, Purpose::Record, Frames::Piped);
        assert!(has_pair(&v, "-vf", "format=nv12,hwupload"));
        assert!(has_pair(&v, "-qp", "20"));
        assert_eq!(pre_input_args("h264_vaapi")[0], "-vaapi_device");
        assert!(pre_input_args("libx264").is_empty());
        assert!(has_pair(&nvenc_input_args(true).iter().map(|s| s.to_string()).collect::<Vec<_>>(), "-vf", "hwupload_cuda,scale_cuda=format=nv12"));
        assert!(has_pair(&nvenc_input_args(false).iter().map(|s| s.to_string()).collect::<Vec<_>>(), "-pix_fmt", "yuv420p"));
        let n = video_args(&enc, "hevc_nvenc", 30, Purpose::Record, Frames::Piped);
        assert!(has_pair(&n, "-preset", "p4"));
        assert!(has_pair(&n, "-cq", "20"));
        let s = video_args(&enc, "libsvtav1", 30, Purpose::Record, Frames::Piped);
        assert!(has_pair(&s, "-preset", "8"));
        assert!(has_pair(&s, "-crf", "20"));
        let r = video_args(&enc, "libx264", 30, Purpose::Replay, Frames::Piped);
        assert!(has_pair(&r, "-force_key_frames", "expr:gte(t,n_forced*2)"));
    }

    #[test]
    fn desktop_capture_input() {
        let v = VideoSettings { output_width: 1920, output_height: 1080, fps: 60, ..Default::default() };
        let input = VideoInput::Desktop { output_index: 1, monitor: 0, show_cursor: true };
        let a = input_args(&v, &input, Frames::of(&v, &input, false), AudioFormat::default(), "h264_nvenc", &["tcp://127.0.0.1:5".into()]);
        assert!(has_pair(&a, "-f", "lavfi"));
        assert!(has_pair(&a, "-i", "ddagrab=output_idx=1:framerate=60:draw_mouse=1"));
        assert!(!a.iter().any(|x| x == "pipe:0"), "nothing is piped in");
        assert!(has_pair(&a, "-map", "0:v:0") && has_pair(&a, "-map", "1:a:0"));
        assert!(!a.iter().any(|x| x == "-nostdin"), "stopped with q on stdin");

        let enc = EncoderSettings::default();
        let n = video_args(&enc, "h264_nvenc", 60, Purpose::Record, Frames::Desktop);
        assert!(has_pair(&n, "-vf", DESKTOP_NVENC_ARGS[1]));
        assert!(!n.iter().any(|x| x.contains("hwupload") || x == "-pix_fmt"), "{n:?}");
    }

    #[test]
    fn desktop_capture_resized_on_the_gpu() {
        let v = VideoSettings {
            base_width: 1920,
            base_height: 1080,
            output_width: 1280,
            output_height: 720,
            fps: 60,
        };
        let input = VideoInput::Desktop { output_index: 0, monitor: 65537, show_cursor: true };
        assert_eq!(Frames::of(&v, &input, false), Frames::DesktopResized(1280, 720));
        assert_eq!(Frames::of(&v, &VideoInput::Frames, true), Frames::Piped);
        let full = VideoSettings { output_width: 1920, output_height: 1080, ..v.clone() };
        assert_eq!(Frames::of(&full, &input, true), Frames::Desktop);

        let a = input_args(&v, &input, Frames::of(&v, &input, false), AudioFormat::default(), "h264_nvenc", &[]);
        let dev = a.iter().position(|x| x == "-init_hw_device").expect("a CUDA device");
        assert!(dev < a.iter().position(|x| x == "-i").unwrap(), "the device comes before the input");
        assert!(has_pair(&a, "-filter_hw_device", CUDA_DEVICE));
        assert!(!input_args(&full, &input, Frames::Desktop, AudioFormat::default(), "h264_nvenc", &[]).iter().any(|x| x == "-init_hw_device"));

        let n = video_args(&EncoderSettings::default(), "h264_nvenc", 60, Purpose::Record, Frames::DesktopResized(1280, 720));
        let vf = &n[n.iter().position(|x| x == "-vf").unwrap() + 1];
        assert!(vf.starts_with("hwdownload,format=bgra,hwupload,scale_cuda=1280:720:format=nv12"), "{vf}");
        assert!(vf.ends_with(BT601_LABELS), "labelled as the colours it holds: {vf}");

        // With Windows Graphics Capture, Windows resizes as it captures.
        let wgc = Frames::of(&v, &input, true);
        assert_eq!(wgc, Frames::DesktopWgc(1280, 720));
        let a = input_args(&v, &input, wgc, AudioFormat::default(), "h264_nvenc", &[]);
        let src = &a[a.iter().position(|x| x == "-i").unwrap() + 1];
        assert!(src.starts_with("gfxcapture=hmonitor=65537:"), "{src}");
        assert!(src.contains(":max_framerate=120:capture_cursor=1:width=1280:height=720:resize_mode=scale"), "{src}");
        assert!(!a.iter().any(|x| x == "-init_hw_device"), "no CUDA device: {a:?}");
        let n = video_args(&EncoderSettings::default(), "h264_nvenc", 60, Purpose::Record, wgc);
        assert!(has_pair(&n, "-vf", &format!("fps=60,{BT601_LABELS}")), "{n:?}");
    }

    #[test]
    fn muxers() {
        let mp4 = file_muxer_args(Container::Mp4, "libx265");
        assert!(has_pair(&mp4, "-f", "mp4"));
        assert!(has_pair(&mp4, "-tag:v", "hvc1"));
        assert!(mp4.iter().any(|s| s.contains("frag_keyframe")));
        assert!(has_pair(&file_muxer_args(Container::Mkv, "libx264"), "-f", "matroska"));
        assert!(has_pair(&file_muxer_args(Container::Ts, "libx264"), "-f", "mpegts"));
        assert!(has_pair(&stream_muxer_args("rtmps://x/app/key"), "-f", "flv"));
        assert!(has_pair(&stream_muxer_args("srt://host:9000"), "-f", "mpegts"));
        assert_eq!(audio_args(&EncoderSettings::default()), ["-c:a", "aac", "-b:a", "160k"]);
    }

    #[test]
    fn inputs() {
        let v = VideoSettings { output_width: 320, output_height: 240, fps: 30, ..Default::default() };
        let a = input_args(&v, &VideoInput::Frames, Frames::Piped, AudioFormat::default(), "libx264", &["tcp://127.0.0.1:5".into()]);
        assert!(has_pair(&a, "-s", "320x240"));
        assert!(has_pair(&a, "-i", "pipe:0"));
        assert!(has_pair(&a, "-i", "tcp://127.0.0.1:5"));
        assert!(has_pair(&a, "-ar", "48000"));
        assert!(has_pair(&a, "-ac", "2"));
        assert!(has_pair(&a, "-map", "1:a:0"));
        assert!(!has_pair(&a, "-map", "2:a:0"));
    }

    #[test]
    fn multi_track_inputs() {
        let v = VideoSettings { output_width: 320, output_height: 240, fps: 30, ..Default::default() };
        let urls: Vec<String> = (1..=3).map(|p| format!("tcp://127.0.0.1:{p}")).collect();
        let a = input_args(&v, &VideoInput::Frames, Frames::Piped, AudioFormat::default(), "libx264", &urls);
        // Every input (video + 3 audio) gets the no-probe options right before it.
        assert_eq!(a.iter().filter(|s| *s == "-probesize").count(), 4);
        assert_eq!(a.iter().filter(|s| *s == "-analyzeduration").count(), 4);
        for (i, u) in urls.iter().enumerate() {
            let pos = a.iter().position(|s| s == u).unwrap();
            assert_eq!(a[pos - 1], "-i");
            assert!(a[..pos].ends_with(&[
                "-probesize".into(), "32".into(), "-analyzeduration".into(), "0".into(),
                "-f".into(), "f32le".into(), "-ar".into(), "48000".into(), "-ac".into(), "2".into(), "-i".into(),
            ]));
            assert!(has_pair(&a, "-map", &format!("{}:a:0", i + 1)));
        }
        let maps: Vec<&String> = a.windows(2).filter(|w| w[0] == "-map").map(|w| &w[1]).collect();
        assert_eq!(maps, ["0:v:0", "1:a:0", "2:a:0", "3:a:0"]);
    }

    #[test]
    fn track_metadata() {
        let names: Vec<String> = ["Mix", "Mic", "Spotify"].iter().map(|s| s.to_string()).collect();
        let m = audio_track_metadata_args(&names, false);
        assert!(has_pair(&m, "-metadata:s:a:0", "title=Mix"));
        assert!(has_pair(&m, "-metadata:s:a:2", "title=Spotify"));
        assert!(!m.iter().any(|s| s.starts_with("handler_name")));
        assert!(has_pair(&m, "-disposition:a:0", "default"));
        assert!(has_pair(&m, "-disposition:a:1", "0"));
        assert!(has_pair(&m, "-disposition:a:2", "0"));
        let m = audio_track_metadata_args(&names, true);
        assert!(has_pair(&m, "-metadata:s:a:1", "handler_name=Mic"));
        // A single track gets its title but no disposition changes; none => nothing.
        let one = audio_track_metadata_args(&names[..1], true);
        assert!(has_pair(&one, "-metadata:s:a:0", "title=Mix"));
        assert!(!one.iter().any(|s| s.starts_with("-disposition")));
        assert!(audio_track_metadata_args(&[], true).is_empty());
    }
}
