//! System media sessions: MPRIS on Linux, SMTC on Windows.
//!
//! A background thread polls the platform backend about once a second and caches a
//! snapshot per player; queries only read that cache.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use recorder_core::DeviceInfo;

use crate::art::ArtCache;
use crate::{CachedTrack, PlaybackCommand, TrackInfo};

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod backend;

#[cfg(windows)]
#[path = "windows.rs"]
mod backend;

#[cfg(windows)]
mod app_volume;

#[cfg(not(any(target_os = "linux", windows)))]
mod backend {
    use super::*;
    pub struct Backend;
    impl Backend {
        pub fn new() -> Self {
            Backend
        }
        pub fn poll(&self, _art: &ArtCache) -> Vec<PlayerSnapshot> {
            Vec::new()
        }
        pub fn command(&self, _id: &str, _cmd: PlaybackCommand) -> anyhow::Result<()> {
            anyhow::bail!("system media control is not supported on this platform")
        }
    }
}

const POLL_INTERVAL: Duration = Duration::from_millis(1000);

/// One player as reported by a backend poll.
#[derive(Clone, Debug)]
pub struct PlayerSnapshot {
    /// Stable id: MPRIS bus name / SMTC SourceAppUserModelId.
    pub id: String,
    /// Human-readable name (MPRIS Identity / prettified app id).
    pub identity: String,
    /// Extra text matched by `MprisPlayer` filters (e.g. the page URL on MPRIS).
    pub extra_match: String,
    pub track: TrackInfo,
}

#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub id: String,
    pub identity: String,
    pub extra_match: String,
    pub cached: CachedTrack,
    /// Last time this player started playing or changed track.
    pub last_active: Instant,
}

impl Entry {
    fn matches(&self, filter: &str) -> bool {
        let f = filter.trim().to_lowercase();
        f.is_empty()
            || self.id.to_lowercase().contains(&f)
            || self.identity.to_lowercase().contains(&f)
            || self.extra_match.to_lowercase().contains(&f)
            || self.cached.track.player.to_lowercase().contains(&f)
    }

    fn has_media(&self) -> bool {
        let t = &self.cached.track;
        !t.title.is_empty() || !t.artist.is_empty()
    }
}

/// Choose the player for a query: among players matching `filter` that have media,
/// prefer playing ones, then the most recently active.
pub(crate) fn select<'a>(entries: &'a [Entry], filter: Option<&str>) -> Option<&'a Entry> {
    entries
        .iter()
        .filter(|e| e.has_media() && filter.is_none_or(|f| e.matches(f)))
        .max_by_key(|e| (e.cached.track.playing, e.last_active))
}

/// Merge a fresh poll into the previous entries, maintaining `last_active`.
pub(crate) fn merge(prev: &[Entry], snaps: Vec<PlayerSnapshot>, now: Instant) -> Vec<Entry> {
    snaps
        .into_iter()
        .map(|s| {
            let last_active = match prev.iter().find(|e| e.id == s.id) {
                Some(old) => {
                    let changed = !old.cached.track.same_track(&s.track)
                        && (s.track.playing || old.cached.track.title != s.track.title);
                    let started = s.track.playing && !old.cached.track.playing;
                    if changed || started {
                        now
                    } else {
                        old.last_active
                    }
                }
                // A newly appeared player that is playing counts as active now;
                // a paused one is ranked behind known players.
                None if s.track.playing => now,
                None => now.checked_sub(Duration::from_secs(3600)).unwrap_or(now),
            };
            let mut cached = CachedTrack::new(s.track);
            cached.fetched_at = now;
            Entry { id: s.id, identity: s.identity, extra_match: s.extra_match, cached, last_active }
        })
        .collect()
}

struct Shared {
    entries: Mutex<Vec<Entry>>,
    stop: AtomicBool,
}

pub struct SystemMedia {
    shared: Arc<Shared>,
    backend: Arc<backend::Backend>,
}

impl SystemMedia {
    pub fn new(art: Arc<ArtCache>) -> Self {
        let shared = Arc::new(Shared { entries: Mutex::new(Vec::new()), stop: AtomicBool::new(false) });
        let backend = Arc::new(backend::Backend::new());
        {
            let shared = shared.clone();
            let backend = backend.clone();
            let spawned = std::thread::Builder::new()
                .name("music-system-media".into())
                .spawn(move || poll_loop(&shared, &backend, &art));
            if let Err(e) = spawned {
                log::warn!("could not start system media poller: {e}");
            }
        }
        Self { shared, backend }
    }

    pub fn now_playing(&self, filter: Option<&str>) -> Option<TrackInfo> {
        let entries = self.shared.entries.lock();
        select(&entries, filter).map(|e| e.cached.current())
    }

    pub fn players(&self) -> Vec<DeviceInfo> {
        self.shared
            .entries
            .lock()
            .iter()
            .map(|e| DeviceInfo { id: e.id.clone(), name: e.identity.clone() })
            .collect()
    }

    pub fn command(&self, filter: Option<&str>, cmd: PlaybackCommand) -> anyhow::Result<()> {
        let id = {
            let entries = self.shared.entries.lock();
            let chosen = select(&entries, filter).or_else(|| {
                // Fall back to any matching player, even one without metadata.
                entries.iter().find(|e| filter.is_none_or(|f| e.matches(f)))
            });
            match chosen {
                Some(e) => e.id.clone(),
                None => match filter {
                    Some(f) => anyhow::bail!("no media player matching \"{f}\" is running"),
                    None => anyhow::bail!("no media player is running"),
                },
            }
        };
        self.backend.command(&id, cmd)
    }
}

impl Drop for SystemMedia {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
    }
}

fn poll_loop(shared: &Shared, backend: &backend::Backend, art: &ArtCache) {
    while !shared.stop.load(Ordering::Relaxed) {
        let started = Instant::now();
        let snaps = backend.poll(art);
        let pending: Vec<String> = snaps
            .iter()
            .filter(|s| s.track.art.is_none())
            .filter_map(|s| s.track.art_url.clone())
            .filter(|u| art.peek(u).is_none())
            .collect();
        {
            let mut entries = shared.entries.lock();
            let merged = merge(&entries, snaps, Instant::now());
            *entries = merged;
        }
        // Fetch missing art after publishing metadata so text shows up immediately.
        for url in pending {
            if shared.stop.load(Ordering::Relaxed) {
                return;
            }
            if let Some(frame) = art.get_url(&url) {
                for e in shared.entries.lock().iter_mut() {
                    if e.cached.track.art_url.as_deref() == Some(url.as_str()) {
                        e.cached.track.art = Some(frame.clone());
                    }
                }
            }
        }
        let spent = started.elapsed();
        let mut left = POLL_INTERVAL.saturating_sub(spent);
        while !left.is_zero() && !shared.stop.load(Ordering::Relaxed) {
            let step = left.min(Duration::from_millis(100));
            std::thread::sleep(step);
            left -= step;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(id: &str, identity: &str, title: &str, playing: bool) -> PlayerSnapshot {
        PlayerSnapshot {
            id: id.into(),
            identity: identity.into(),
            extra_match: String::new(),
            track: TrackInfo { title: title.into(), player: identity.into(), playing, ..Default::default() },
        }
    }

    #[test]
    fn selection_prefers_playing_then_recent() {
        let t0 = Instant::now();
        let e = merge(
            &[],
            vec![
                snap("org.mpris.MediaPlayer2.vlc", "VLC media player", "A", false),
                snap("org.mpris.MediaPlayer2.spotify", "Spotify", "B", true),
                snap("org.mpris.MediaPlayer2.chromium.instance1", "Chromium", "", false),
            ],
            t0,
        );
        assert_eq!(select(&e, None).unwrap().identity, "Spotify");
        assert_eq!(select(&e, Some("VLC")).unwrap().cached.track.title, "A");
        assert!(select(&e, Some("chromium")).is_none(), "no metadata => not selectable");
        assert!(select(&e, Some("nope")).is_none());

        // Spotify pauses, VLC starts playing later => VLC wins.
        let t1 = t0 + Duration::from_secs(5);
        let e = merge(
            &e,
            vec![
                snap("org.mpris.MediaPlayer2.vlc", "VLC media player", "A", true),
                snap("org.mpris.MediaPlayer2.spotify", "Spotify", "B", false),
            ],
            t1,
        );
        assert_eq!(select(&e, None).unwrap().identity, "VLC media player");
        // Both paused => most recently active (VLC) wins.
        let t2 = t1 + Duration::from_secs(5);
        let e = merge(
            &e,
            vec![
                snap("org.mpris.MediaPlayer2.vlc", "VLC media player", "A", false),
                snap("org.mpris.MediaPlayer2.spotify", "Spotify", "B", false),
            ],
            t2,
        );
        assert_eq!(select(&e, None).unwrap().identity, "VLC media player");
    }

    #[test]
    fn extra_match_finds_youtube_music_tab() {
        let mut s = snap("org.mpris.MediaPlayer2.firefox.instance_1_2", "Mozilla Firefox", "Song", true);
        s.extra_match = "https://music.youtube.com/watch?v=x".into();
        let e = merge(&[], vec![s], Instant::now());
        assert!(select(&e, Some("youtube")).is_some());
        assert!(select(&e, Some("FIREFOX")).is_some());
    }
}
