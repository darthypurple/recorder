//! Background enumeration of displays, windows, cameras, audio devices,
//! media players and available encoders.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use recorder_core::{DeviceInfo, VideoEncoder};
use recorder_music::MusicService;

#[derive(Clone, Default)]
pub struct Devices {
    pub displays: Vec<DeviceInfo>,
    pub windows: Vec<DeviceInfo>,
    pub webcams: Vec<DeviceInfo>,
    pub inputs: Vec<DeviceInfo>,
    pub outputs: Vec<DeviceInfo>,
    pub players: Vec<DeviceInfo>,
    /// Applications currently producing audio (per-app capture).
    pub applications: Vec<DeviceInfo>,
    /// None until probed.
    pub encoders: Option<Vec<(VideoEncoder, bool)>>,
    pub loaded: bool,
}

#[derive(Clone, Default)]
pub struct DeviceCache {
    data: Arc<Mutex<Devices>>,
    busy: Arc<AtomicBool>,
}

impl DeviceCache {
    pub fn get(&self) -> Devices {
        self.data.lock().clone()
    }

    pub fn busy(&self) -> bool {
        self.busy.load(Ordering::Relaxed)
    }

    pub fn encoder_available(&self, enc: VideoEncoder) -> Option<bool> {
        self.data
            .lock()
            .encoders
            .as_ref()
            .and_then(|v| v.iter().find(|(e, _)| *e == enc).map(|(_, ok)| *ok))
    }

    /// Re-enumerate everything on a background thread.
    pub fn refresh(&self, music: Arc<MusicService>, probe_encoders: bool) {
        if self.busy.swap(true, Ordering::SeqCst) {
            return;
        }
        let data = self.data.clone();
        let busy = self.busy.clone();
        let need_encoders = probe_encoders || data.lock().encoders.is_none();
        let spawned = std::thread::Builder::new()
            .name("device-enum".into())
            .spawn(move || {
                let displays = recorder_capture::list_displays();
                let windows = recorder_capture::list_windows();
                let webcams = recorder_capture::list_webcams();
                let inputs = recorder_audio::list_input_devices();
                let outputs = recorder_audio::list_output_devices();
                let players = music.mpris_players();
                let applications = recorder_audio::list_applications();
                {
                    let mut d = data.lock();
                    d.displays = displays;
                    d.windows = windows;
                    d.webcams = webcams;
                    d.inputs = inputs;
                    d.outputs = outputs;
                    d.players = players;
                    d.applications = applications;
                    d.loaded = true;
                }
                if need_encoders {
                    let enc: Vec<(VideoEncoder, bool)> = VideoEncoder::ALL
                        .iter()
                        .map(|e| (*e, recorder_output::encoder_available(*e)))
                        .collect();
                    data.lock().encoders = Some(enc);
                }
                busy.store(false, Ordering::SeqCst);
            });
        if spawned.is_err() {
            self.busy.store(false, Ordering::SeqCst);
        }
    }
}
