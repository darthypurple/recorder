//! Recorder: an OBS-style recording and streaming studio.

// Hide the console window on Windows release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod engine;
mod persistence;
mod priority;
mod ui;

fn main() -> eframe::Result {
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
    });

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Hug UI")
            .with_app_id("recorder")
            .with_inner_size([1440.0, 900.0])
            .with_min_inner_size([1024.0, 640.0]),
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    eframe::run_native(
        "Recorder",
        options,
        Box::new(|cc| Ok(Box::new(ui::RecorderApp::new(cc)))),
    )
}
