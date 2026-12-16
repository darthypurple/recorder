# Recorder architecture

Recorder is an OBS-style recording and streaming studio written in Rust.

```
            ┌────────────── app (eframe/egui UI + engine) ───────────────┐
            │  Engine: video tick thread @ fps, audio tick thread @ 10ms │
            └──┬──────────┬──────────────┬──────────────┬────────────┬───┘
   recorder-capture  recorder-audio  recorder-compositor  recorder-output  recorder-music
   (video sources)   (audio + mixer) (scene → frame)      (ffmpeg encode)  (Spotify/MPRIS)
            └──────────┴──────── recorder-core (types & traits) ──────────────┘
```

All crates depend only on `recorder-core` (plus external crates), never on each
other, except `app` which depends on everything. **Do not change
`recorder-core` signatures**; if you need something, add it inside your own crate.

Platform: **Linux and Windows** are both first-class. Linux: Wayland + X11, PipeWire/PulseAudio/ALSA.
Windows: DXGI Desktop Duplication (screens; GDI as a fallback and for windows), ffmpeg `ddagrab` for fast GPU recording (smaller outputs: Windows Graphics Capture via `gfxcapture`, resized as captured; `scale_cuda` where that's unavailable), WASAPI (incl. loopback), SMTC for media sessions.
Gate platform code with `#[cfg(target_os = ...)]` and platform deps with
`[target.'cfg(...)'.dependencies]`. CI builds both (`.github/workflows/ci.yml`);
locally `cargo check --target x86_64-pc-windows-gnu` cross-checks Windows.
Linux dev on NixOS: build inside
`nix-shell` (see `shell.nix`). `ffmpeg` is on PATH at runtime.

## Public API contracts

### recorder-capture
```rust
pub fn create_video_source(cfg: &SourceConfig) -> anyhow::Result<Option<Box<dyn VideoSource>>>;
// Returns Ok(None) for kinds without video handled elsewhere (AudioInput, AudioOutput, NowPlaying).
pub fn list_displays() -> Vec<DeviceInfo>;
pub fn list_windows() -> Vec<DeviceInfo>;
pub fn list_webcams() -> Vec<DeviceInfo>;
```
Handles Display, Window, Webcam, Image, MediaFile (video part), Color, Text, TestPattern.

### recorder-audio
```rust
pub fn list_input_devices() -> Vec<DeviceInfo>;
pub fn list_output_devices() -> Vec<DeviceInfo>;
pub fn create_audio_source(cfg: &SourceConfig, fmt: AudioFormat) -> anyhow::Result<Option<Box<dyn AudioSource>>>;
// Handles AudioInput, AudioOutput (desktop audio / monitor), Ok(None) otherwise.
// MediaFile audio: create_media_audio_source(path, looping, fmt).
pub fn create_media_audio_source(path: &Path, looping: bool, fmt: AudioFormat) -> anyhow::Result<Box<dyn AudioSource>>;

pub struct Mixer;
impl Mixer {
    pub fn new(fmt: AudioFormat) -> Self;
    pub fn add_source(&mut self, id: SourceId, src: Box<dyn AudioSource>);
    pub fn remove_source(&mut self, id: SourceId);
    pub fn set_channel(&mut self, ch: &MixerChannel);       // volume/mute/balance/monitor
    pub fn set_monitor_device(&mut self, device: Option<String>) -> anyhow::Result<()>;
    /// Pull `frames` sample-frames from every source, mix, return the master bus.
    pub fn mix(&mut self, frames: usize, pts: Duration) -> AudioBuffer;
    pub fn levels(&self) -> Vec<(SourceId, AudioLevels)>;  // post-fader, decaying peaks
    pub fn master_levels(&self) -> AudioLevels;
}
pub fn db_to_linear(db: f32) -> f32;
pub fn linear_to_db(lin: f32) -> f32;
```

### recorder-compositor
```rust
pub struct Compositor;
impl Compositor {
    pub fn new(width: u32, height: u32) -> Self;
    pub fn resize(&mut self, width: u32, height: u32);
    /// Draw scene items bottom→top. Missing frames are skipped.
    pub fn render(&mut self, scene: &Scene, frames: &HashMap<SourceId, VideoFrame>, pts: Duration) -> VideoFrame;
    /// Blend two rendered canvases; t in 0..=1.
    pub fn transition(&mut self, from: &VideoFrame, to: &VideoFrame, kind: TransitionKind, t: f32) -> VideoFrame;
}
pub fn scale_frame(frame: &VideoFrame, width: u32, height: u32) -> VideoFrame;
/// Canvas-space bounding quad of an item given its source size (for UI hit testing / handles).
pub fn item_corners(item: &SceneItem, source_size: (u32, u32)) -> [[f32; 2]; 4];
/// Topmost visible item under canvas point `p`.
pub fn hit_test(scene: &Scene, sizes: &HashMap<SourceId, (u32, u32)>, p: [f32; 2]) -> Option<ItemId>;
pub fn save_png(frame: &VideoFrame, path: &Path) -> anyhow::Result<()>;
```

### recorder-output
```rust
pub enum OutputTarget { File(PathBuf), Stream { url: String } }
pub struct OutputConfig { pub target: OutputTarget, pub container: Container, pub encoder: EncoderSettings,
                          pub video: VideoSettings, pub audio: AudioFormat }
pub struct Output;               // one ffmpeg process
impl Output {
    pub fn start(cfg: OutputConfig) -> anyhow::Result<Output>;
    pub fn push_video(&self, frame: &VideoFrame);      // frame is output_width × output_height, non-blocking (drops when behind)
    pub fn push_audio(&self, buf: &AudioBuffer);       // non-blocking
    pub fn pause(&self, paused: bool);                 // recording pause
    pub fn stats(&self) -> OutputStats;                // duration, frames, dropped, bitrate_kbps, bytes, error: Option<String>
    pub fn stop(self) -> anyhow::Result<()>;           // flush & wait for ffmpeg
}
pub fn recording_path(settings: &RecordingSettings) -> PathBuf; // expands filename_format
pub struct ReplayBuffer;  // in-memory ring of encoded segments
impl ReplayBuffer {
    pub fn start(cfg: OutputConfig, max_seconds: u32) -> anyhow::Result<Self>; // target ignored
    pub fn push_video(&self, f: &VideoFrame); pub fn push_audio(&self, b: &AudioBuffer);
    pub fn save(&self, path: &Path) -> anyhow::Result<()>;
    pub fn stop(self) -> anyhow::Result<()>;
}
pub fn stream_services() -> Vec<(&'static str, &'static str)>; // ("Twitch", "rtmp://live.twitch.tv/app"), ...
pub fn encoder_available(enc: VideoEncoder) -> bool;           // probe ffmpeg -encoders
```

### recorder-music
```rust
pub struct TrackInfo { pub title: String, pub artist: String, pub album: String, pub player: String,
                       pub art_url: Option<String>, pub art: Option<VideoFrame>, pub playing: bool,
                       pub position: Duration, pub length: Option<Duration> }
pub enum PlaybackCommand { PlayPause, Next, Previous }

pub struct MusicService;          // owns background poller threads
impl MusicService {
    pub fn new(settings: MusicSettings) -> Self;
    pub fn now_playing(&self, provider: &MusicProvider) -> Option<TrackInfo>;
    pub fn command(&self, provider: &MusicProvider, cmd: PlaybackCommand) -> anyhow::Result<()>;
    pub fn mpris_players(&self) -> Vec<DeviceInfo>;
    /// Starts Spotify OAuth (PKCE) — returns the URL to open in a browser; a localhost
    /// callback server finishes the flow in the background.
    pub fn spotify_begin_link(&self, client_id: &str) -> anyhow::Result<String>;
    pub fn spotify_status(&self) -> SpotifyStatus;   // NotLinked | Linking | Linked{account} | Error(String)
    pub fn spotify_unlink(&self);
    pub fn settings(&self) -> MusicSettings;          // includes refresh token to persist
}
/// Video source for SourceKind::NowPlaying, rendered from MusicService data.
pub fn create_now_playing_source(cfg: &SourceConfig, service: Arc<MusicService>) -> anyhow::Result<Option<Box<dyn VideoSource>>>;
```

## Multi-track audio + application audio (v0.2)

Recordings carry one audio track per audio source so they can be edited later.
Track 1 (index 0) is always the full mix; tracks 2.. are each audio source,
post-fader, named after the source. Controlled by
`RecordingSettings::separate_audio_tracks` (default true). Music gets its own
track by capturing the music player's audio with `SourceKind::ApplicationAudio`.

### recorder-audio additions
```rust
/// Applications currently producing audio. Ids are stable across stream restarts:
/// Linux "pw-app:<application.process.binary or application.name>", Windows "exe:<name.exe>".
pub fn list_applications() -> Vec<DeviceInfo>;
/// First application whose id or name contains `needle` (case-insensitive), e.g. "spotify", "chrome", "firefox".
pub fn find_application(needle: &str) -> Option<DeviceInfo>;
// create_audio_source also handles SourceKind::ApplicationAudio (silence until the app plays; re-attaches if the app restarts).

pub struct MixOutput { pub master: AudioBuffer, pub tracks: Vec<(SourceId, AudioBuffer)> }
impl Mixer {
    /// Like `mix`, plus each source's post-fader signal (muted => silence), one entry per added source.
    pub fn mix_tracks(&mut self, frames: usize, pts: Duration) -> MixOutput;
}
```

### recorder-output additions
```rust
pub struct OutputConfig { /* ... */ pub audio_tracks: Vec<String> } // names; empty => single unnamed track. [0] is the mix.
impl Output { pub fn push_audio_track(&self, track: usize, buf: &AudioBuffer); } // push_audio == track 0
impl ReplayBuffer { pub fn push_audio_track(&self, track: usize, buf: &AudioBuffer); }
```
FLV (streaming) carries only track 0.
