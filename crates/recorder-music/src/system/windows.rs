//! Windows backend: System Media Transport Controls (SMTC) sessions via
//! `GlobalSystemMediaTransportControlsSessionManager`.

use std::time::Duration;

use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session,
    GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
};
use windows::Media::MediaPlaybackAutoRepeatMode as AutoRepeat;
use windows::Storage::Streams::DataReader;

use super::PlayerSnapshot;
use crate::art::ArtCache;
use crate::{PlaybackCommand, Repeat, TrackInfo};

pub struct Backend;

impl Backend {
    pub fn new() -> Self {
        Backend
    }

    pub fn poll(&self, art: &ArtCache) -> Vec<PlayerSnapshot> {
        match poll_sessions(art) {
            Ok(v) => v,
            Err(e) => {
                log::debug!("SMTC poll failed: {e}");
                Vec::new()
            }
        }
    }

    pub fn command(&self, id: &str, cmd: PlaybackCommand) -> anyhow::Result<()> {
        // Run on a fresh (MTA) thread: blocking on WinRT async operations from the
        // UI thread (an STA) is not allowed.
        let id = id.to_string();
        std::thread::spawn(move || run_command(&id, cmd))
            .join()
            .map_err(|_| anyhow::anyhow!("media command thread panicked"))?
    }
}

fn manager() -> windows::core::Result<Manager> {
    Manager::RequestAsync()?.get()
}

fn sessions(mgr: &Manager) -> windows::core::Result<Vec<Session>> {
    let list = mgr.GetSessions()?;
    let n = list.Size()?;
    (0..n).map(|i| list.GetAt(i)).collect()
}

fn run_command(id: &str, cmd: PlaybackCommand) -> anyhow::Result<()> {
    let mgr = manager()?;
    let session = sessions(&mgr)?
        .into_iter()
        .find(|s| s.SourceAppUserModelId().map(|a| a == id).unwrap_or(false))
        .ok_or_else(|| anyhow::anyhow!("media session {id} is gone"))?;
    let ok = match cmd {
        PlaybackCommand::PlayPause => session.TryTogglePlayPauseAsync()?.get()?,
        PlaybackCommand::Next => session.TrySkipNextAsync()?.get()?,
        PlaybackCommand::Previous => session.TrySkipPreviousAsync()?.get()?,
        PlaybackCommand::SetShuffle(on) => session.TryChangeShuffleActiveAsync(on)?.get()?,
        PlaybackCommand::SetRepeat(r) => {
            let mode = match r {
                Repeat::Off => AutoRepeat::None,
                Repeat::All => AutoRepeat::List,
                Repeat::One => AutoRepeat::Track,
            };
            session.TryChangeAutoRepeatModeAsync(mode)?.get()?
        }
        PlaybackCommand::Seek(pos) => {
            // Positions are relative to the timeline start, in 100 ns ticks.
            let start = session.GetTimelineProperties().and_then(|t| t.StartTime()).map(ticks).unwrap_or_default();
            let target = (start + pos).as_nanos() / 100;
            session.TryChangePlaybackPositionAsync(target as i64)?.get()?
        }
        PlaybackCommand::SetVolume(pct) => {
            super::app_volume::set(id, pct as f32 / 100.0)?;
            true
        }
    };
    if !ok {
        anyhow::bail!("{id} rejected the {cmd:?} command");
    }
    Ok(())
}

/// "Spotify.exe" -> "Spotify", "Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic" -> "Microsoft.ZuneMusic"
fn pretty_app_name(aumid: &str) -> String {
    let s = aumid.rsplit('!').next().unwrap_or(aumid);
    let s = s.strip_suffix(".exe").or_else(|| s.strip_suffix(".EXE")).unwrap_or(s);
    match s.to_ascii_lowercase().as_str() {
        "chrome" => "Google Chrome".into(),
        "msedge" => "Microsoft Edge".into(),
        "308046b0af4a39cb" => "Firefox".into(),
        _ => s.to_string(),
    }
}

fn ticks(t: windows::Foundation::TimeSpan) -> Duration {
    Duration::from_nanos((t.Duration.max(0) as u64).saturating_mul(100))
}

fn read_thumbnail(props: &windows::Media::Control::GlobalSystemMediaTransportControlsSessionMediaProperties) -> anyhow::Result<Vec<u8>> {
    let stream = props.Thumbnail()?.OpenReadAsync()?.get()?;
    let size = u32::try_from(stream.Size()?.min(16 * 1024 * 1024))?;
    let reader = DataReader::CreateDataReader(&stream)?;
    let loaded = reader.LoadAsync(size)?.get()?;
    let mut buf = vec![0u8; loaded as usize];
    reader.ReadBytes(&mut buf)?;
    Ok(buf)
}

fn poll_sessions(art: &ArtCache) -> windows::core::Result<Vec<PlayerSnapshot>> {
    let mgr = manager()?;
    let mut out = Vec::new();
    for s in sessions(&mgr)? {
        let id = s.SourceAppUserModelId().map(|a| a.to_string()).unwrap_or_default();
        let identity = pretty_app_name(&id);
        let Ok(props) = s.TryGetMediaPropertiesAsync().and_then(|op| op.get()) else { continue };
        let title = props.Title().map(|h| h.to_string()).unwrap_or_default();
        let artist = props.Artist().map(|h| h.to_string()).unwrap_or_default();
        let album = props.AlbumTitle().map(|h| h.to_string()).unwrap_or_default();
        let info = s.GetPlaybackInfo().ok();
        let playing = info
            .as_ref()
            .and_then(|i| i.PlaybackStatus().ok())
            .map(|st| st == Status::Playing)
            .unwrap_or(false);
        let shuffle = info.as_ref().and_then(|i| i.IsShuffleActive().ok()).and_then(|v| v.Value().ok());
        let repeat = info
            .as_ref()
            .and_then(|i| i.AutoRepeatMode().ok())
            .and_then(|v| v.Value().ok())
            .map(|m| match m {
                AutoRepeat::Track => Repeat::One,
                AutoRepeat::List => Repeat::All,
                _ => Repeat::Off,
            });
        let volume = super::app_volume::get(&id);
        let (position, length) = match s.GetTimelineProperties() {
            Ok(tl) => {
                let pos = tl.Position().map(ticks).unwrap_or_default();
                let start = tl.StartTime().map(ticks).unwrap_or_default();
                let end = tl.EndTime().map(ticks).unwrap_or_default();
                let len = end.checked_sub(start).filter(|d| !d.is_zero());
                (pos.saturating_sub(start), len)
            }
            Err(_) => (Duration::ZERO, None),
        };
        let art_frame = if title.is_empty() {
            None
        } else {
            let key = format!("smtc:{id}\u{1}{title}\u{1}{artist}\u{1}{album}");
            art.get_bytes(&key, || read_thumbnail(&props))
        };
        out.push(PlayerSnapshot {
            id: id.clone(),
            identity: identity.clone(),
            extra_match: String::new(),
            track: TrackInfo {
                title,
                artist,
                album,
                player: identity,
                art_url: None,
                art: art_frame,
                playing,
                position,
                length,
                shuffle,
                repeat,
                volume,
            },
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_names() {
        assert_eq!(pretty_app_name("Spotify.exe"), "Spotify");
        assert_eq!(pretty_app_name("Chrome"), "Google Chrome");
        assert_eq!(pretty_app_name("Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic"), "Microsoft.ZuneMusic");
    }
}

#[cfg(test)]
mod live {
    /// Prints the media sessions Windows reports right now. Run by hand:
    /// `cargo test -p recorder-music live_sessions -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_sessions() {
        let art = crate::art::ArtCache::new();
        for s in super::poll_sessions(&art).unwrap() {
            let t = &s.track;
            println!(
                "{} | {:?} by {:?} | playing {} | {:?}/{:?} | shuffle {:?} repeat {:?} volume {:?} | art {}",
                s.id, t.title, t.artist, t.playing, t.position, t.length, t.shuffle, t.repeat, t.volume, t.art.is_some()
            );
        }
    }
}
