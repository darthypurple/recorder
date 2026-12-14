//! Engine control thread: handles UI commands, owns the render/audio threads.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::{Receiver, RecvTimeoutError};

use super::sources::SourceManager;
use super::{audio, outputs, video, Command, Shared};

pub fn run(shared: Arc<Shared>, rx: Receiver<Command>) {
    let video = {
        let shared = shared.clone();
        std::thread::Builder::new()
            .name("engine-video".into())
            .spawn(move || video::run(shared))
            .expect("spawn video thread")
    };
    let audio = {
        let shared = shared.clone();
        std::thread::Builder::new()
            .name("engine-audio".into())
            .spawn(move || {
                crate::priority::audio_thread();
                audio::run(shared)
            })
            .expect("spawn audio thread")
    };

    let mut sources = SourceManager::default();
    let mut done_tx = None;
    loop {
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(cmd) => {
                // Coalesce bursts of sync requests (e.g. while dragging).
                let mut cmds = vec![cmd];
                cmds.extend(rx.try_iter());
                let mut synced = false;
                let mut settings = false;
                for cmd in cmds {
                    match cmd {
                        Command::SyncSources => {
                            if !synced {
                                sources.sync(&shared);
                                synced = true;
                            }
                        }
                        Command::SettingsChanged => {
                            if !settings {
                                sources.settings_changed(&shared);
                                settings = true;
                            }
                        }
                        Command::StartRecording => outputs::start_recording(&shared),
                        Command::StopRecording => outputs::stop_recording(&shared, None),
                        Command::SetRecordingPaused(p) => outputs::set_paused(&shared, p),
                        Command::StartStreaming => outputs::start_streaming(&shared),
                        Command::StopStreaming => outputs::stop_streaming(&shared, None),
                        Command::StartReplayBuffer => outputs::start_replay(&shared),
                        Command::StopReplayBuffer => outputs::stop_replay(&shared),
                        Command::SaveReplay => outputs::save_replay(&shared),
                        Command::Screenshot => outputs::screenshot(&shared),
                        Command::RecreateSource(id) => sources.recreate(&shared, id),
                        Command::Shutdown(tx) => done_tx = Some(tx),
                    }
                }
                outputs::poll(&shared);
            }
            Err(RecvTimeoutError::Timeout) => outputs::poll(&shared),
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if done_tx.is_some() {
            break;
        }
    }

    log::info!("engine shutting down");
    outputs::stop_all(&shared);
    shared.shutdown.store(true, Ordering::SeqCst);
    let _ = video.join();
    let _ = audio.join();
    sources.destroy_all(&shared);
    if let Some(tx) = done_tx {
        let _ = tx.send(());
    }
}
