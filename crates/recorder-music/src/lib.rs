//! "Now playing" integration for Recorder.
//!
//! Providers:
//! * **System media sessions** ([`MusicProvider::Mpris`] / [`MusicProvider::MprisPlayer`]):
//!   - Linux: MPRIS players on the D-Bus session bus. This covers YouTube Music in
//!     Chrome/Chromium/Firefox tabs (browsers export media sessions over MPRIS),
//!     desktop wrappers (YouTube Music Desktop, th-ch/youtube-music), Spotify desktop,
//!     VLC, mpv (with mpris plugin), ...
//!   - Windows: the System Media Transport Controls session manager (SMTC), which
//!     exposes the same set of apps (Spotify desktop, browsers playing YouTube Music, ...).
//!     The "player id" used for substring matching is the session's
//!     `SourceAppUserModelId`.
//! * **Spotify Web API** ([`MusicProvider::Spotify`]): the user links their account with the
//!   Authorization Code + PKCE flow using the Client ID of their *own* Spotify developer app
//!   (no client secret is ever needed or stored). The app must have
//!   [`SPOTIFY_REDIRECT_URI`] registered as a redirect URI.
//!
//! [`create_now_playing_source`] renders a "Now Playing" card as a [`VideoSource`].

mod art;
mod render;
mod spotify;
mod system;
mod util;

use std::sync::Arc;
use std::time::{Duration, Instant};

use recorder_core::{DeviceInfo, MusicProvider, MusicSettings, SourceConfig, VideoFrame, VideoSource};

pub use spotify::{SPOTIFY_CALLBACK_PORT, SPOTIFY_REDIRECT_URI, SPOTIFY_SCOPES};

/// Metadata of the currently playing track.
#[derive(Clone, Debug, Default)]
pub struct TrackInfo {
    pub title: String,
    pub artist: String,
    pub album: String,
    /// Player name, e.g. "Spotify", "YouTube Music", "Chromium".
    pub player: String,
    pub art_url: Option<String>,
    /// Decoded album art (RGBA), if available.
    pub art: Option<VideoFrame>,
    pub playing: bool,
    pub position: Duration,
    pub length: Option<Duration>,
    /// Shuffle on/off, if the player reports it.
    pub shuffle: Option<bool>,
    /// Repeat mode, if the player reports it.
    pub repeat: Option<Repeat>,
    /// Player volume 0..=1, if it can be read (and so set).
    pub volume: Option<f32>,
}

/// One upcoming track in the Spotify queue.
#[derive(Clone, Debug, Default)]
pub struct QueueItem {
    pub title: String,
    pub artist: String,
    pub art_url: Option<String>,
    /// Decoded cover, once fetched.
    pub art: Option<VideoFrame>,
    pub length: Option<Duration>,
}

/// Repeat modes, as offered by Spotify and Windows media sessions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Repeat {
    #[default]
    Off,
    /// Repeat the playlist / album.
    All,
    /// Repeat the current track.
    One,
}

impl Repeat {
    /// Off -> All -> One -> Off, like most players' repeat button.
    pub fn next(self) -> Repeat {
        match self {
            Repeat::Off => Repeat::All,
            Repeat::All => Repeat::One,
            Repeat::One => Repeat::Off,
        }
    }
}

impl TrackInfo {
    /// Same track & state, ignoring the playback position and decoded art.
    pub fn same_track(&self, other: &TrackInfo) -> bool {
        self.title == other.title
            && self.artist == other.artist
            && self.album == other.album
            && self.player == other.player
            && self.art_url == other.art_url
            && self.playing == other.playing
            && self.length == other.length
    }
}

/// Transport control commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackCommand {
    PlayPause,
    Next,
    Previous,
    SetShuffle(bool),
    SetRepeat(Repeat),
    /// Jump to this position in the current track.
    Seek(Duration),
    /// Volume in percent, 0..=100.
    SetVolume(u8),
}

/// State of the Spotify account link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpotifyStatus {
    NotLinked,
    /// Waiting for the user to approve access in the browser.
    Linking,
    Linked { account: String },
    Error(String),
}

/// A snapshot as cached by a poller, with the instant it was taken so the
/// playback position can be extrapolated.
#[derive(Clone, Debug)]
pub(crate) struct CachedTrack {
    pub track: TrackInfo,
    pub fetched_at: Instant,
}

impl CachedTrack {
    pub fn new(track: TrackInfo) -> Self {
        Self { track, fetched_at: Instant::now() }
    }

    /// The track with its position advanced by the time elapsed since the fetch.
    pub fn current(&self) -> TrackInfo {
        let mut t = self.track.clone();
        if t.playing {
            t.position += self.fetched_at.elapsed();
            if let Some(len) = t.length {
                t.position = t.position.min(len);
            }
        }
        t
    }
}

/// Owns the background pollers for all music providers. Cheap to query; share it in an `Arc`.
pub struct MusicService {
    system: system::SystemMedia,
    spotify: spotify::Spotify,
}

impl MusicService {
    pub fn new(settings: MusicSettings) -> Self {
        let art = Arc::new(art::ArtCache::new());
        Self {
            system: system::SystemMedia::new(art.clone()),
            spotify: spotify::Spotify::new(settings, art),
        }
    }

    /// Current track for `provider`, or None if nothing is available.
    pub fn now_playing(&self, provider: &MusicProvider) -> Option<TrackInfo> {
        match provider {
            MusicProvider::Spotify => self.spotify.now_playing(),
            MusicProvider::Mpris => self.system.now_playing(None),
            MusicProvider::MprisPlayer { player } => self.system.now_playing(Some(player)),
        }
    }

    pub fn command(&self, provider: &MusicProvider, cmd: PlaybackCommand) -> anyhow::Result<()> {
        match provider {
            MusicProvider::Spotify => self.spotify.command(cmd),
            MusicProvider::Mpris => self.system.command(None, cmd),
            MusicProvider::MprisPlayer { player } => self.system.command(Some(player), cmd),
        }
    }

    /// System media players currently available (MPRIS bus names on Linux, SMTC
    /// app ids on Windows). Empty if the platform service is unavailable.
    pub fn mpris_players(&self) -> Vec<DeviceInfo> {
        self.system.players()
    }

    /// Starts Spotify OAuth (PKCE) and returns the URL to open in a browser. A
    /// one-shot server on [`SPOTIFY_REDIRECT_URI`] finishes the flow in the background.
    pub fn spotify_begin_link(&self, client_id: &str) -> anyhow::Result<String> {
        self.spotify.begin_link(client_id)
    }

    pub fn spotify_status(&self) -> SpotifyStatus {
        self.spotify.status()
    }

    /// Upcoming tracks in the linked Spotify account's queue (empty if not
    /// linked or nothing is queued). Refreshed in the background.
    pub fn spotify_queue(&self) -> Vec<QueueItem> {
        self.spotify.queue()
    }

    pub fn spotify_unlink(&self) {
        self.spotify.unlink()
    }

    /// Current settings, including the (possibly rotated) refresh token to persist.
    pub fn settings(&self) -> MusicSettings {
        self.spotify.settings()
    }
}

/// Video source for `SourceKind::NowPlaying`, rendered from [`MusicService`] data.
/// Returns `Ok(None)` for every other source kind.
pub fn create_now_playing_source(
    cfg: &SourceConfig,
    service: Arc<MusicService>,
) -> anyhow::Result<Option<Box<dyn VideoSource>>> {
    render::create(cfg, service)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn service_is_send_sync() {
        assert_send_sync::<MusicService>();
        assert_send_sync::<Arc<MusicService>>();
    }

    #[test]
    fn position_extrapolation_is_clamped() {
        let mut c = CachedTrack::new(TrackInfo {
            playing: true,
            position: Duration::from_secs(10),
            length: Some(Duration::from_secs(11)),
            ..Default::default()
        });
        c.fetched_at -= Duration::from_secs(5);
        assert_eq!(c.current().position, Duration::from_secs(11));
        c.track.playing = false;
        assert_eq!(c.current().position, Duration::from_secs(10));
    }

    #[test]
    fn non_now_playing_kinds_return_none() {
        let svc = Arc::new(MusicService::new(MusicSettings::default()));
        let cfg = SourceConfig {
            id: recorder_core::SourceId::new(),
            name: "c".into(),
            kind: recorder_core::SourceKind::Color { rgba: [0; 4], width: 1, height: 1 },
        };
        assert!(create_now_playing_source(&cfg, svc).unwrap().is_none());
    }
}
