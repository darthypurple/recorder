//! Audio loop: every ~10 ms mix exactly as many sample frames as the sample
//! clock says are due, push them to outputs and publish meter levels.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{sleep_until, Shared};

const TICK: Duration = Duration::from_millis(10);

pub fn run(shared: Arc<Shared>) {
    let mut epoch_seen = u64::MAX;
    let mut clock_start = Instant::now();
    let mut pts_start = Duration::ZERO;
    let mut rate = 48_000u32;
    let mut produced: u64 = 0;
    let mut next_tick = Instant::now();
    let mut last_levels = Instant::now();

    while !shared.shutdown.load(Ordering::Relaxed) {
        next_tick += TICK;
        let now = Instant::now();
        if next_tick < now {
            next_tick = now + TICK;
        }
        sleep_until(next_tick);

        let epoch = shared.mixer_epoch.load(Ordering::SeqCst);
        let fmt = shared.settings.read().audio;
        if epoch != epoch_seen || fmt.sample_rate != rate {
            epoch_seen = epoch;
            rate = fmt.sample_rate.max(8000);
            clock_start = Instant::now();
            pts_start = clock_start.duration_since(shared.epoch);
            produced = 0;
            continue;
        }

        let elapsed = Instant::now().duration_since(clock_start);
        let target = (elapsed.as_secs_f64() * rate as f64) as u64;
        if target <= produced {
            continue;
        }
        let mut frames = target - produced;
        if frames > rate as u64 / 2 {
            // We stalled badly (suspend, debugger); skip ahead instead of
            // bursting half a second of audio.
            log::warn!("audio clock jumped by {frames} frames; resyncing");
            produced = target - (rate as u64 / 100);
            frames = rate as u64 / 100;
        }
        let pts = pts_start + Duration::from_secs_f64(produced as f64 / rate as f64);
        // Per-source buffers are only needed while an output records separate tracks.
        let want_tracks = shared.outputs.lock().wants_tracks();
        let (master, tracks) = if want_tracks {
            let out = shared.mixer.lock().mix_tracks(frames as usize, pts);
            (out.master, out.tracks)
        } else {
            (shared.mixer.lock().mix(frames as usize, pts), Vec::new())
        };
        produced += frames;
        {
            let outputs = shared.outputs.lock();
            if !outputs.is_empty() {
                outputs.push_audio(&master, &tracks);
            }
        }

        if last_levels.elapsed() >= Duration::from_millis(30) {
            last_levels = Instant::now();
            let (levels, master) = {
                let m = shared.mixer.lock();
                (m.levels(), m.master_levels())
            };
            let mut st = shared.status.lock();
            st.levels = levels.into_iter().collect();
            st.master = master;
        }
    }
    log::debug!("audio thread exiting");
}
