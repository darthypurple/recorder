# Recorder

Recorder is an OBS-style recording and streaming studio written in Rust. It
runs on **Linux** (Wayland and X11, PipeWire/PulseAudio) and **Windows**, uses
an egui interface, and encodes with `ffmpeg`.

## Features

- **Scenes and sources.** Build any number of scenes from shared sources. Each
  item can be moved, scaled, cropped, rotated, flipped, hidden and locked, and
  you edit it directly on the preview canvas.
- **Video sources:** display capture, window capture, webcams (V4L2 / DirectShow),
  images, media files (video + audio, optional loop), colour, text, test pattern,
  and a **Now Playing (Music)** overlay.
- **Audio sources:** microphone/line-in, desktop audio (loopback / monitor of an
  output), a single application (for example the music player), and the audio
  track of media files.
- **Multi-track recording:** every audio source is recorded to its own named
  audio track (track 1 is always the full mix), so voice, game, desktop and
  music can be edited separately afterwards.
- **Audio mixer:** per-source meters with green/yellow/red zones and peak hold,
  volume from −60 to +26 dB, mute, monitoring (hear it locally on a chosen device),
  and stereo balance. A master meter shows the mixed output.
- **Noise suppression:** RNNoise (via the pure-Rust `nnnoiseless`) removes fan,
  room and keyboard noise. On by default for microphones; toggle per source in
  the mixer's **Options** menu. Adds 10 ms of latency to that source.
- **Studio mode:** edit the preview, then send it to program with a transition.
  The transitions are cut, fade, slide left/right, swipe and fade-to-black, and
  you can set the duration.
- **Recording:** MKV, MP4, MOV, FLV or TS. Encoders are x264, x265, VAAPI
  H.264/HEVC, NVENC H.264/HEVC and SVT-AV1. Settings shows which ones your
  `ffmpeg` provides. Rate control is CBR, VBR or constant quality, and you can
  set the preset, keyframe interval and audio bitrate. Recordings can be paused
  and resumed.
- **Fast GPU recording (Windows, NVIDIA):** when the scene is one whole screen
  recorded with an NVENC encoder, the graphics card captures and encodes it
  directly, so games lose almost no FPS. A smaller output of the same shape
  (a 1080p screen saved as 720p) is shrunk on the graphics card too. Anything
  else uses the normal path. It can be turned off in Settings → Recording.
- **Streaming** over RTMP(S) or SRT. There are presets for Twitch, YouTube,
  Kick and Facebook, or you can enter a custom server.
- **Replay buffer:** keeps the last N seconds in short temporary files. "Save
  Replay" joins them into one recording.
- **Screenshots** of the program output (PNG).
- **Music integration:** shows the current track from Spotify (linked account)
  or from any system media player. That includes YouTube Music in a browser or
  desktop app. The Music dock next to Sources has album art, previous /
  play-pause / next controls, and one-click buttons for a separate music audio
  track and a Now Playing overlay.
- **Status bar** with REC and LIVE timers, bitrate, dropped and lagged frames,
  render time and FPS. A stats window shows more detail.
- **Hotkeys** for recording, streaming, pause, save replay, screenshot,
  transition and mute-all. They work while the window is focused.
- **Undo/redo** for scene edits. You can also copy and paste transforms.
- **Persistence:** settings and scene collections are JSON files. Changes are
  saved automatically, and the last collection reopens at start.

## Requirements

- Rust (stable; see `rust-toolchain.toml`)
- `ffmpeg` on `PATH` at runtime. To use a different binary, set `RECORDER_FFMPEG=/path/to/ffmpeg`.
- Linux: PipeWire (recommended) or PulseAudio. On Wayland, screen and window
  capture go through `xdg-desktop-portal`, so you need the portal for your
  desktop (`xdg-desktop-portal-gnome`, `-kde`, `-wlr`, `-hyprland`, …).

## Building and running

### Debian / Ubuntu

```sh
sudo apt-get install -y build-essential pkg-config clang libclang-dev ffmpeg \
  libasound2-dev libpipewire-0.3-dev libdbus-1-dev libv4l-dev \
  libxkbcommon-dev libwayland-dev libx11-dev libxcursor-dev libxi-dev \
  libxrandr-dev libxcb1-dev libxcb-shm0-dev libxcb-randr0-dev libxext-dev \
  libgbm-dev libegl-dev libdrm-dev pipewire-bin
cargo run --release
```

### Fedora

```sh
sudo dnf install -y gcc pkgconf-pkg-config clang clang-devel ffmpeg \
  alsa-lib-devel pipewire-devel pipewire-utils dbus-devel libv4l-devel \
  libxkbcommon-devel wayland-devel libX11-devel libXcursor-devel libXi-devel \
  libXrandr-devel libxcb-devel libXext-devel mesa-libgbm-devel mesa-libEGL-devel libdrm-devel
cargo run --release
```

(Full `ffmpeg` with x264/x265 comes from RPM Fusion.)

### Arch Linux

```sh
sudo pacman -S --needed base-devel pkgconf clang ffmpeg alsa-lib pipewire \
  dbus v4l-utils libxkbcommon wayland libx11 libxcursor libxi libxrandr libxcb \
  libxext mesa libdrm
cargo run --release
```

### NixOS / Nix

The repository ships a `shell.nix` with every native dependency:

```sh
nix-shell --run 'cargo run --release'
```

### Windows

1. Install Rust from <https://rustup.rs> (MSVC toolchain).
2. Install ffmpeg and make sure it is on `PATH`, for example:
   ```powershell
   winget install Gyan.FFmpeg
   ```
   (or `choco install ffmpeg`). Open a new terminal afterwards so `PATH` updates.
3. Build and run:
   ```powershell
   cargo run --release
   ```

Release builds on Windows don't open a console window. Set `RUST_LOG=debug`
and run a debug build to see logs.

## Usage tips

- **Preview editing:** click an item to select it and drag to move it. Drag a
  red corner handle to scale; hold **Shift** to scale freely without keeping
  the aspect ratio. Hold **Alt** while dragging a handle to crop. **Arrow
  keys** nudge the item by 1 px, or 10 px with Shift. **Delete** removes it.
  **Ctrl+F**, **Ctrl+S**, **Ctrl+D** and **Ctrl+R** fit, stretch, center and
  reset it. Hold **Ctrl** while dragging to turn off snapping. Right-click an
  item for more options (transform, order, hide, lock, properties).
- **Sources that need input** show a spinner while they start, ⚠ when no frames
  arrive ("no signal", for example when a portal dialog was cancelled), and ⛔
  with the error on hover when they fail. Open the source's properties to pick
  a device or click Retry.
- Audio sources that belong to scenes are only heard while they are visible in
  the program scene. Global sources (the default Desktop Audio and Mic/Aux) are
  always live.
- Video and audio format settings can't change while recording, streaming or
  the replay buffer is running.

## Linking Spotify

Recorder uses your own Spotify developer app. It uses PKCE, so no client secret
is needed.

1. Go to <https://developer.spotify.com/dashboard> and create an app.
2. Add the redirect URI **`http://127.0.0.1:8899/callback`** and enable the Web API.
3. Copy the app's **Client ID**.
4. In Recorder, open **Tools → Music / Link Spotify** (or **Settings → Music**),
   paste the Client ID and click **Link Spotify**. Approve access in the
   browser that opens. The status changes to "Linked as …".
5. Add a **Now Playing (Music)** source and choose the provider **Spotify**.

The refresh token is stored in `settings.json`. **Unlink** removes it.

## YouTube Music and other players

Play YouTube Music in your browser or a desktop wrapper. It shows up under
**System media**:

- **Linux:** through MPRIS on the session D-Bus. Chrome, Chromium and Firefox
  export media sessions, and so do Spotify desktop, VLC and mpv (with
  mpv-mpris).
- **Windows:** through the system media session (SMTC), the same source the
  Windows volume flyout uses.

Choose **System media (any player)** to follow whichever player is active. To
pin one player, choose **Specific player** and enter part of its name (for
example `youtube`, `firefox`, `spotify`).

## Multi-track audio and the music track

With **Settings → Output / Recording → Separate audio track per source** (on by
default), each recording carries:

- **Track 1 "Mix":** everything you hear, exactly like a single-track recording.
- **Track 2, 3, …:** one track per audio source, after its volume fader and
  mute, named after the source ("Mic/Aux", "Desktop Audio", "Music", …), in the
  order of the Audio Mixer.

Each mixer strip shows which track it records to ("Track 3"). The track list is
fixed when a recording starts; a source added during a recording is in the mix
and gets its own track from the next recording. MKV, MP4 and MOV keep all
tracks (MKV is recommended); FLV holds only the mix, and streams always carry
only the mix. Many video players only play track 1. Editors such as DaVinci
Resolve, Kdenlive, Shotcut and Premiere import every track.

**Music on its own track.** In the **Music** dock (next to Sources), click
**Add music audio track**. Recorder looks for the player that is playing (for
example Spotify, or the browser playing YouTube Music) and adds a global
**Application Audio Capture** source named "Music" that captures only that
application. If the player isn't found, its properties open so you can pick the
application from the list; start playing audio in the app if it isn't listed.
You can also add one from **Sources → Add → Application Audio Capture**.

- **Linux:** per-application capture through PipeWire (the app's playback
  stream). PulseAudio-only systems can't capture single applications.
- **Windows:** per-process loopback capture, which needs Windows 10 version
  2004 or newer.

Desktop audio still contains the music too, so the music is on two tracks. In
the editor, mute one of them: mute "Music" to drop the music, or mute "Desktop
Audio" to keep only the music and your other tracks. While recording you can
also lower the Music fader so the music does not drown out your voice in the
mix.

## Hotkeys

Configure them in **Settings → Hotkeys**: click a binding, then press the key
combination (Esc cancels). The available actions are Start/Stop Recording,
Start/Stop Streaming, Pause/Resume Recording, Save Replay, Screenshot,
Transition (studio mode) and Mute/Unmute All. Hotkeys only work while the
Recorder window is focused. A binding without modifiers is ignored while you
type in a text field. **Ctrl+Z** and **Ctrl+Y** undo and redo scene edits.

## Configuration files

| Platform | Location |
|---|---|
| Linux | `~/.config/recorder/` (`$XDG_CONFIG_HOME/recorder`) |
| Windows | `%APPDATA%\darthypurple\Recorder\config\` |

- `settings.json`: video, audio, output, stream, hotkey, theme and music settings.
- `scenes/<name>.json`: scene collections (File → New/Open/Save As, plus import/export).

Recordings, replays and screenshots go to the recording folder. It defaults to
your Videos folder, and you can open it with **File → Open Recordings Folder**.

Logging uses `env_logger`. For example, `RUST_LOG=debug cargo run`.

## Crate layout

| Crate | Purpose |
|---|---|
| `crates/recorder-core` | Shared data model (scenes, sources, settings) and the `VideoSource`/`AudioSource` traits |
| `crates/recorder-capture` | Video sources: screen/window capture (PipeWire portal, X11, Windows Graphics Capture/GDI), webcams, images, media, colour, text, test pattern |
| `crates/recorder-audio` | Audio capture (PipeWire/Pulse/ALSA, WASAPI incl. loopback), media audio, mixer with meters and monitoring |
| `crates/recorder-compositor` | CPU scene compositor, transitions, scaling, hit testing, PNG export |
| `crates/recorder-output` | ffmpeg-based recording, streaming and replay buffer |
| `crates/recorder-music` | Now-playing data from the Spotify Web API and MPRIS/SMTC, Now Playing overlay source |
| `app` (`recorder` binary) | eframe/egui UI and the engine (source lifecycle, video thread at the configured FPS, audio thread every 10 ms, outputs) |

See [ARCHITECTURE.md](ARCHITECTURE.md) for the API contracts between crates.

## License

GPL-3.0-or-later.
