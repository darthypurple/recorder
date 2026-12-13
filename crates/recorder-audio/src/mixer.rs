//! The audio mixer: per-source gain/mute/balance, master bus with soft
//! limiting, post-fader metering and local monitoring output.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use recorder_core::{AudioBuffer, AudioFormat, AudioLevels, AudioSource, MixerChannel, SourceId};
use ringbuf::traits::Observer;

use crate::cpal_io::{self, StreamGuard};
use crate::denoise::Denoiser;
use crate::dsp::{db_to_linear, pan_gains, soft_clip, Meter, Resampler};
use crate::ring::{push_frames, SampleProd};

/// Buffered audio beyond this is considered stale and discarded.
const MAX_SOURCE_LATENCY: f32 = 0.200;
/// After discarding stale audio, keep this much cushion (plus one block).
const TRIM_TARGET: f32 = 0.040;
/// Upper bound on audio queued towards the monitoring device.
const MAX_MONITOR_QUEUE: f32 = 0.120;

struct Channel {
    id: SourceId,
    src: Box<dyn AudioSource>,
    /// Converts sources that do not deliver the engine format.
    conv: Option<Resampler>,
    fifo: VecDeque<f32>,
    drained: Vec<f32>,
    converted: Vec<f32>,
    block: Vec<f32>,
    meter: Meter,
    settings: MixerChannel,
    /// Present while noise suppression is on (and the format supports it).
    denoiser: Option<Denoiser>,
    denoised: Vec<f32>,
    /// Already warned that noise suppression can't run at this sample rate.
    denoise_warned: bool,
}

enum MonitorSink {
    Cpal { prod: SampleProd, _guard: StreamGuard, max_queued: usize },
    #[cfg(target_os = "linux")]
    Process(ProcessSink),
}

#[cfg(target_os = "linux")]
struct ProcessSink {
    tx: Option<std::sync::mpsc::SyncSender<Vec<f32>>>,
    child: std::process::Child,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(target_os = "linux")]
impl Drop for ProcessSink {
    fn drop(&mut self) {
        self.tx.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Monitor {
    fmt: AudioFormat,
    resampler: Resampler,
    sink: MonitorSink,
    buf: Vec<f32>,
}

impl Monitor {
    fn open(device: Option<&str>, engine: AudioFormat) -> anyhow::Result<Self> {
        #[cfg(target_os = "linux")]
        if let Some(d) = device.filter(|d| d.starts_with(crate::linux::PW_PREFIX)) {
            return Self::open_pw(d, engine);
        }
        let dev = cpal_io::find_device(device, true)?;
        let (fmt, prod, guard) = cpal_io::cpal_output(&dev, engine)?;
        let max_queued = (fmt.sample_rate as f32 * MAX_MONITOR_QUEUE) as usize * fmt.channels as usize;
        Ok(Self {
            fmt,
            resampler: Resampler::new(engine.sample_rate, engine.channels, fmt),
            sink: MonitorSink::Cpal { prod, _guard: guard, max_queued },
            buf: Vec::new(),
        })
    }

    #[cfg(target_os = "linux")]
    fn open_pw(device: &str, engine: AudioFormat) -> anyhow::Result<Self> {
        use std::io::Write;
        let mut child = crate::linux::pw_playback(device, engine)?;
        let mut stdin = child.stdin.take().ok_or_else(|| anyhow::anyhow!("no stdin"))?;
        // ~10 ms blocks → at most MAX_MONITOR_QUEUE queued.
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<f32>>(12);
        let thread = std::thread::Builder::new().name("audio-monitor".into()).spawn(move || {
            let mut bytes = Vec::new();
            while let Ok(block) = rx.recv() {
                bytes.clear();
                for s in &block {
                    bytes.extend_from_slice(&s.to_le_bytes());
                }
                if stdin.write_all(&bytes).is_err() {
                    break;
                }
            }
        })?;
        log::info!("monitoring to PipeWire sink {device}");
        Ok(Self {
            fmt: engine,
            resampler: Resampler::new(engine.sample_rate, engine.channels, engine),
            sink: MonitorSink::Process(ProcessSink { tx: Some(tx), child, thread: Some(thread) }),
            buf: Vec::new(),
        })
    }

    fn push(&mut self, samples: &[f32]) {
        self.buf.clear();
        self.resampler.process(samples, &mut self.buf);
        match &mut self.sink {
            MonitorSink::Cpal { prod, max_queued, .. } => {
                if prod.occupied_len() < *max_queued {
                    push_frames(prod, &self.buf, self.fmt.channels as usize);
                }
            }
            #[cfg(target_os = "linux")]
            MonitorSink::Process(p) => {
                if let Some(tx) = &p.tx {
                    let _ = tx.try_send(self.buf.clone());
                }
            }
        }
    }
}

/// Result of [`Mixer::mix_tracks`].
#[derive(Clone, Debug)]
pub struct MixOutput {
    /// Identical to what [`Mixer::mix`] returns.
    pub master: AudioBuffer,
    /// Post-fader signal of every source, in the order the sources were added.
    pub tracks: Vec<(SourceId, AudioBuffer)>,
}

/// Mixes all audio sources into the master bus. Owned by the engine's audio
/// thread (it is `Send`, not `Sync`).
pub struct Mixer {
    fmt: AudioFormat,
    channels: Vec<Channel>,
    settings: HashMap<SourceId, MixerChannel>,
    master: Meter,
    monitor_device: Option<String>,
    monitor: Option<Monitor>,
    monitor_failed: bool,
    mon_bus: Vec<f32>,
}

impl Mixer {
    pub fn new(fmt: AudioFormat) -> Self {
        let fmt = AudioFormat { sample_rate: fmt.sample_rate.max(1), channels: fmt.channels.max(1) };
        Self {
            fmt,
            channels: Vec::new(),
            settings: HashMap::new(),
            master: Meter::default(),
            monitor_device: None,
            monitor: None,
            monitor_failed: false,
            mon_bus: Vec::new(),
        }
    }

    pub fn add_source(&mut self, id: SourceId, src: Box<dyn AudioSource>) {
        self.remove_source(id);
        let sf = src.format();
        let conv = (sf != self.fmt).then(|| Resampler::new(sf.sample_rate, sf.channels, self.fmt));
        let settings = self.settings.get(&id).cloned().unwrap_or_else(|| MixerChannel::new(id));
        self.channels.push(Channel {
            id,
            src,
            conv,
            fifo: VecDeque::new(),
            drained: Vec::new(),
            converted: Vec::new(),
            block: Vec::new(),
            meter: Meter::default(),
            settings,
            denoiser: None,
            denoised: Vec::new(),
            denoise_warned: false,
        });
    }

    pub fn remove_source(&mut self, id: SourceId) {
        self.channels.retain(|c| c.id != id);
    }

    /// Volume / mute / balance / monitor for one source. May be called before
    /// the source is added; the settings are applied when it arrives.
    pub fn set_channel(&mut self, ch: &MixerChannel) {
        self.settings.insert(ch.source, ch.clone());
        if let Some(c) = self.channels.iter_mut().find(|c| c.id == ch.source) {
            if ch.monitor && !c.settings.monitor {
                self.monitor_failed = false; // retry opening the device
            }
            c.settings = ch.clone();
        }
    }

    /// Choose the monitoring output (an id from `list_output_devices`, or a
    /// cpal device id/name); None = system default output.
    pub fn set_monitor_device(&mut self, device: Option<String>) -> anyhow::Result<()> {
        self.monitor = None;
        self.monitor_failed = false;
        self.monitor_device = device;
        if self.any_monitored() {
            self.monitor = Some(Monitor::open(self.monitor_device.as_deref(), self.fmt)?);
        }
        Ok(())
    }

    fn any_monitored(&self) -> bool {
        self.channels.iter().any(|c| c.settings.monitor)
    }

    /// Pull `frames` sample-frames from every source, mix, return the master bus.
    pub fn mix(&mut self, frames: usize, pts: Duration) -> AudioBuffer {
        self.mix_inner(frames, pts, None)
    }

    /// Like [`Mixer::mix`], plus each source's post-fader signal (gain, balance
    /// and mute applied; muted => silence), one entry per added source in add
    /// order. Tracks are meant for later editing, so they only pass through the
    /// soft limiter (transparent below −1 dBFS), not the master bus.
    pub fn mix_tracks(&mut self, frames: usize, pts: Duration) -> MixOutput {
        let mut tracks = Vec::with_capacity(self.channels.len());
        let master = self.mix_inner(frames, pts, Some(&mut tracks));
        MixOutput { master, tracks }
    }

    fn mix_inner(
        &mut self,
        frames: usize,
        pts: Duration,
        mut tracks: Option<&mut Vec<(SourceId, AudioBuffer)>>,
    ) -> AudioBuffer {
        let ch = self.fmt.channels as usize;
        let rate = self.fmt.sample_rate;
        let n = frames * ch;
        let max_fifo = n + (rate as f32 * MAX_SOURCE_LATENCY) as usize * ch;
        let trim_to = n + (rate as f32 * TRIM_TARGET) as usize * ch;

        let monitoring = self.any_monitored();
        if monitoring && self.monitor.is_none() && !self.monitor_failed {
            match Monitor::open(self.monitor_device.as_deref(), self.fmt) {
                Ok(m) => self.monitor = Some(m),
                Err(e) => {
                    log::warn!("cannot open monitoring device: {e:#}");
                    self.monitor_failed = true;
                }
            }
        } else if !monitoring && self.monitor.is_some() {
            self.monitor = None;
        }
        let monitoring = monitoring && self.monitor.is_some();
        if monitoring {
            self.mon_bus.clear();
            self.mon_bus.resize(n, 0.0);
        }

        let mut master = vec![0.0f32; n];
        for c in &mut self.channels {
            c.drained.clear();
            c.src.drain(&mut c.drained);
            let engine_fmt: &[f32] = match &mut c.conv {
                Some(conv) => {
                    c.converted.clear();
                    conv.process(&c.drained, &mut c.converted);
                    &c.converted
                }
                None => &c.drained,
            };
            if c.settings.noise_suppression == Some(true) {
                if c.denoiser.is_none() && !c.denoise_warned {
                    c.denoiser = Denoiser::new(rate, self.fmt.channels);
                    if c.denoiser.is_none() {
                        log::warn!("noise suppression needs 48 kHz audio; engine runs at {rate} Hz");
                        c.denoise_warned = true;
                    }
                }
            } else {
                c.denoiser = None;
            }
            match &mut c.denoiser {
                Some(d) => {
                    c.denoised.clear();
                    d.process(engine_fmt, &mut c.denoised);
                    c.fifo.extend(c.denoised.iter().copied());
                }
                None => c.fifo.extend(engine_fmt.iter().copied()),
            }
            // Bound latency: drop stale audio (oldest first), frame aligned.
            if c.fifo.len() > max_fifo {
                let excess = (c.fifo.len() - trim_to) / ch * ch;
                c.fifo.drain(..excess);
            }
            // Pull exactly `frames`, padding underruns with silence.
            let take = n.min(c.fifo.len() / ch * ch);
            c.block.clear();
            c.block.extend(c.fifo.drain(..take));
            c.block.resize(n, 0.0);

            apply_fader(&mut c.block, ch, &c.settings);
            c.meter.update(&c.block, ch, rate);
            if let Some(t) = tracks.as_deref_mut() {
                let samples = c.block.iter().map(|s| soft_clip(*s)).collect();
                t.push((c.id, AudioBuffer { format: self.fmt, samples, pts }));
            }
            for (m, s) in master.iter_mut().zip(&c.block) {
                *m += *s;
            }
            if monitoring && c.settings.monitor {
                for (m, s) in self.mon_bus.iter_mut().zip(&c.block) {
                    *m += *s;
                }
            }
        }

        for s in &mut master {
            *s = soft_clip(*s);
        }
        self.master.update(&master, ch, rate);

        if monitoring {
            for s in &mut self.mon_bus {
                *s = soft_clip(*s);
            }
            if let Some(m) = &mut self.monitor {
                m.push(&self.mon_bus);
            }
        }

        AudioBuffer { format: self.fmt, samples: master, pts }
    }

    /// Post-fader levels per source, with decaying peaks.
    pub fn levels(&self) -> Vec<(SourceId, AudioLevels)> {
        self.channels.iter().map(|c| (c.id, c.meter.levels())).collect()
    }

    pub fn master_levels(&self) -> AudioLevels {
        self.master.levels()
    }
}

/// Apply gain, mute and balance in place.
fn apply_fader(block: &mut [f32], channels: usize, s: &MixerChannel) {
    let gain = if s.muted { 0.0 } else { db_to_linear(s.volume_db) };
    if channels >= 2 {
        let (l, r) = pan_gains(s.balance);
        let (gl, gr) = (gain * l, gain * r);
        for frame in block.chunks_exact_mut(channels) {
            frame[0] *= gl;
            frame[1] *= gr;
            for x in &mut frame[2..] {
                *x *= gain;
            }
        }
    } else {
        for x in block.iter_mut() {
            *x *= gain;
        }
    }
}

#[allow(dead_code)]
fn assert_send() {
    fn is_send<T: Send>() {}
    is_send::<Mixer>();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// Test source fed through a shared queue.
    struct QueueSource {
        q: Arc<Mutex<Vec<f32>>>,
        fmt: AudioFormat,
    }
    impl AudioSource for QueueSource {
        fn drain(&mut self, out: &mut Vec<f32>) {
            out.append(&mut self.q.lock().unwrap());
        }
        fn format(&self) -> AudioFormat {
            self.fmt
        }
    }

    fn source(fmt: AudioFormat) -> (Box<dyn AudioSource>, Arc<Mutex<Vec<f32>>>) {
        let q = Arc::new(Mutex::new(Vec::new()));
        (Box::new(QueueSource { q: q.clone(), fmt }), q)
    }

    const FMT: AudioFormat = AudioFormat { sample_rate: 48_000, channels: 2 };

    fn approx(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-4
    }

    #[test]
    fn sums_sources_with_gain() {
        let mut m = Mixer::new(FMT);
        let (a, qa) = source(FMT);
        let (b, qb) = source(FMT);
        let (ia, ib) = (SourceId::new(), SourceId::new());
        m.add_source(ia, a);
        m.add_source(ib, b);
        let mut cb = MixerChannel::new(ib);
        cb.volume_db = -6.0206;
        m.set_channel(&cb);
        qa.lock().unwrap().extend(std::iter::repeat_n(0.2, 960));
        qb.lock().unwrap().extend(std::iter::repeat_n(0.4, 960));
        let out = m.mix(480, Duration::from_millis(10));
        assert_eq!(out.samples.len(), 960);
        assert_eq!(out.frames(), 480);
        assert_eq!(out.pts, Duration::from_millis(10));
        assert!(out.samples.iter().all(|s| approx(*s, 0.4)));
    }

    #[test]
    fn mute_and_balance() {
        let mut m = Mixer::new(FMT);
        let (a, qa) = source(FMT);
        let id = SourceId::new();
        let mut c = MixerChannel::new(id);
        c.muted = true;
        m.set_channel(&c); // before add: must still apply
        m.add_source(id, a);
        qa.lock().unwrap().extend(std::iter::repeat_n(0.5, 96));
        let out = m.mix(48, Duration::ZERO);
        assert!(out.samples.iter().all(|s| *s == 0.0));
        assert_eq!(m.levels()[0].1.peak, [0.0, 0.0]);

        c.muted = false;
        c.balance = -1.0;
        m.set_channel(&c);
        qa.lock().unwrap().extend(std::iter::repeat_n(0.5, 96));
        let out = m.mix(48, Duration::ZERO);
        for f in out.samples.as_chunks::<2>().0 {
            assert!(approx(f[0], soft_clip(0.5 * std::f32::consts::SQRT_2)));
            assert!(approx(f[1], 0.0));
        }
    }

    #[test]
    fn underrun_pads_with_silence_and_keeps_order() {
        let mut m = Mixer::new(FMT);
        let (a, qa) = source(FMT);
        m.add_source(SourceId::new(), a);
        qa.lock().unwrap().extend([0.1, 0.1, 0.2, 0.2, 0.3, 0.3]); // 3 frames
        let out = m.mix(5, Duration::ZERO);
        assert_eq!(out.samples, vec![0.1, 0.1, 0.2, 0.2, 0.3, 0.3, 0.0, 0.0, 0.0, 0.0]);
        // Excess is carried over to the next block, not lost.
        qa.lock().unwrap().extend(std::iter::repeat_n(0.5, 14)); // 7 frames
        let out = m.mix(4, Duration::ZERO);
        assert!(out.samples.iter().all(|s| *s == 0.5));
        let out = m.mix(4, Duration::ZERO);
        assert_eq!(&out.samples[..6], &[0.5; 6]);
        assert_eq!(&out.samples[6..], &[0.0, 0.0]);
    }

    #[test]
    fn excess_latency_is_dropped() {
        let mut m = Mixer::new(FMT);
        let (a, qa) = source(FMT);
        m.add_source(SourceId::new(), a);
        // 1 s of old audio (0.1) followed by one fresh block (0.9).
        {
            let mut q = qa.lock().unwrap();
            q.extend(std::iter::repeat_n(0.1, 48_000 * 2));
            q.extend(std::iter::repeat_n(0.9, 480 * 2));
        }
        m.mix(480, Duration::ZERO);
        let fifo_frames = m.channels[0].fifo.len() / 2;
        assert!(fifo_frames <= (48_000.0 * TRIM_TARGET) as usize, "fifo {fifo_frames}");
        // The newest audio survived.
        assert_eq!(*m.channels[0].fifo.back().unwrap(), 0.9);
    }

    #[test]
    fn converts_foreign_format_sources() {
        let mut m = Mixer::new(FMT);
        let mono = AudioFormat { sample_rate: 48_000, channels: 1 };
        let (a, qa) = source(mono);
        m.add_source(SourceId::new(), a);
        qa.lock().unwrap().extend(std::iter::repeat_n(0.25, 480));
        let out = m.mix(480, Duration::ZERO);
        assert!(out.samples.iter().all(|s| approx(*s, 0.25)));
    }

    #[test]
    fn master_is_limited_and_metered() {
        let mut m = Mixer::new(FMT);
        for _ in 0..4 {
            let (a, q) = source(FMT);
            q.lock().unwrap().extend(std::iter::repeat_n(0.9, 960));
            m.add_source(SourceId::new(), a);
        }
        let out = m.mix(480, Duration::ZERO);
        assert!(out.samples.iter().all(|s| *s < 1.0 && *s > 0.89));
        let lv = m.master_levels();
        assert!(lv.peak[0] > 0.89 && lv.peak[0] < 1.0);
        assert_eq!(m.levels().len(), 4);
        for (_, l) in m.levels() {
            assert!(approx(l.peak[0], 0.9) && approx(l.peak[1], 0.9));
        }
        // peaks decay once sources go quiet
        for _ in 0..50 {
            m.mix(480, Duration::ZERO);
        }
        let db = crate::linear_to_db(m.levels()[0].1.peak[0]);
        assert!((db - (crate::linear_to_db(0.9) - 10.0)).abs() < 0.5, "{db}");
    }

    #[test]
    fn tracks_sum_to_master_and_keep_order() {
        let mut m = Mixer::new(FMT);
        let ids: Vec<SourceId> = (0..3).map(|_| SourceId::new()).collect();
        let mut queues = Vec::new();
        for id in &ids {
            let (s, q) = source(FMT);
            m.add_source(*id, s);
            queues.push(q);
        }
        let mut c1 = MixerChannel::new(ids[1]);
        c1.volume_db = -6.0206;
        c1.balance = 0.5;
        m.set_channel(&c1);
        for (i, q) in queues.iter().enumerate() {
            q.lock().unwrap().extend((0..960).map(|k| 0.05 * (i + 1) as f32 * if k % 3 == 0 { -1.0 } else { 1.0 }));
        }
        let out = m.mix_tracks(480, Duration::from_millis(20));
        assert_eq!(out.master.pts, Duration::from_millis(20));
        assert_eq!(out.tracks.iter().map(|t| t.0).collect::<Vec<_>>(), ids);
        for (_, t) in &out.tracks {
            assert_eq!(t.samples.len(), 960);
            assert_eq!(t.format, FMT);
            assert_eq!(t.pts, Duration::from_millis(20));
        }
        for i in 0..960 {
            let sum: f32 = out.tracks.iter().map(|t| t.1.samples[i]).sum();
            assert!(approx(sum, out.master.samples[i]), "{i}: {sum} vs {}", out.master.samples[i]);
        }
        // Track 1 carries its fader (gain + balance), track 0 is untouched.
        let (l, r) = pan_gains(0.5);
        assert!(approx(out.tracks[1].1.samples[1], 0.1 * 0.5 * r));
        assert!(approx(out.tracks[1].1.samples[2], 0.1 * 0.5 * l));
        assert!(approx(out.tracks[0].1.samples[1], 0.05));
    }

    #[test]
    fn mix_equals_mix_tracks_master() {
        let mk = || {
            let mut m = Mixer::new(FMT);
            let mut qs = Vec::new();
            for _ in 0..2 {
                let (s, q) = source(FMT);
                q.lock().unwrap().extend(std::iter::repeat_n(0.7, 960));
                m.add_source(SourceId::new(), s);
                qs.push(q);
            }
            (m, qs)
        };
        let (mut a, _qa) = mk();
        let (mut b, _qb) = mk();
        let ma = a.mix(480, Duration::ZERO);
        let mb = b.mix_tracks(480, Duration::ZERO);
        assert_eq!(ma.samples, mb.master.samples);
        assert_eq!(a.master_levels().peak, b.master_levels().peak);
        assert_eq!(a.levels()[0].1.peak, b.levels()[0].1.peak);
    }

    #[test]
    fn muted_track_is_silent_and_removal_drops_track() {
        let mut m = Mixer::new(FMT);
        let (a, qa) = source(FMT);
        let (b, qb) = source(FMT);
        let (ia, ib) = (SourceId::new(), SourceId::new());
        m.add_source(ia, a);
        m.add_source(ib, b);
        let mut ca = MixerChannel::new(ia);
        ca.muted = true;
        m.set_channel(&ca);
        qa.lock().unwrap().extend(std::iter::repeat_n(0.5, 96));
        qb.lock().unwrap().extend(std::iter::repeat_n(0.25, 96));
        let out = m.mix_tracks(48, Duration::ZERO);
        assert_eq!(out.tracks.len(), 2);
        assert!(out.tracks[0].1.samples.iter().all(|s| *s == 0.0));
        assert!(out.tracks[1].1.samples.iter().all(|s| approx(*s, 0.25)));
        m.remove_source(ia);
        let out = m.mix_tracks(48, Duration::ZERO);
        assert_eq!(out.tracks.len(), 1);
        assert_eq!(out.tracks[0].0, ib);
        let mut m = Mixer::new(FMT);
        assert!(m.mix_tracks(10, Duration::ZERO).tracks.is_empty());
    }

    #[test]
    fn remove_source() {
        let mut m = Mixer::new(FMT);
        let (a, _q) = source(FMT);
        let id = SourceId::new();
        m.add_source(id, a);
        m.remove_source(id);
        assert!(m.levels().is_empty());
        assert_eq!(m.mix(10, Duration::ZERO).samples, vec![0.0; 20]);
    }
}
