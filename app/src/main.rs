//! Recorder: an OBS-style recording and streaming studio.

// Hide the console window on Windows release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod engine;
mod persistence;
mod priority;
mod ui;

/// The "H" mark shown in the title bar and taskbar.
fn app_icon() -> egui::IconData {
    const PNG: &[u8] = include_bytes!("../assets/brand/hug-h.png");
    let img = image::load_from_memory(PNG).expect("bundled icon is a valid PNG").to_rgba8();
    egui::IconData { width: img.width(), height: img.height(), rgba: img.into_raw() }
}

/// A downloaded copy ships ffmpeg and ffprobe beside the app: put that
/// folder first on this process's program search path so every helper that
/// runs them finds that copy, wherever the user unpacked it. Without one, the
/// system's ffmpeg (on PATH) is used as before.
fn use_bundled_ffmpeg() {
    let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(std::path::Path::to_path_buf)) else {
        return;
    };
    let exe = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    if !dir.join(exe).is_file() {
        return;
    }
    let mut paths = vec![dir.clone()];
    if let Some(old) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&old));
    }
    if let Ok(joined) = std::env::join_paths(paths) {
        // Called first thing in main, before any other thread exists.
        std::env::set_var("PATH", joined);
    }
    if std::env::var_os("RECORDER_FFMPEG").is_none() {
        std::env::set_var("RECORDER_FFMPEG", dir.join(exe));
    }
}

fn main() -> eframe::Result {
    use_bundled_ffmpeg();
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(
        "info,wgpu_core=warn,wgpu_hal=warn,naga=warn,zbus=warn,tracing=warn,egui_glow=warn",
    ))
    .format_timestamp_millis()
    .init();
    log::info!(
        "Recorder {} starting; config in {}",
        env!("CARGO_PKG_VERSION"),
        persistence::config_dir().display()
    );
    priority::below_games();
    let workers = recorder_compositor::limit_worker_threads();
    log::info!("compositor uses {workers} worker threads");
    // Find out now (it takes a moment) whether recordings can convert colours
    // on the graphics card, so the first recording starts without waiting.
    std::thread::spawn(|| {
        recorder_output::gpu_colour_conversion();
        // Likewise whether recordings can capture the screen on the graphics card.
        recorder_output::desktop_capture_works();
        recorder_output::desktop_resize_works();
    });

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Hug UI")
            .with_app_id("recorder")
            .with_inner_size([1440.0, 900.0])
            .with_min_inner_size([1024.0, 640.0])
            .with_icon(app_icon()),
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    eframe::run_native(
        "Recorder",
        options,
        Box::new(|cc| Ok(Box::new(ui::RecorderApp::new(cc)))),
    )
}
