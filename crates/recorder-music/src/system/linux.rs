//! MPRIS backend (D-Bus session bus, via zbus blocking API).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use zbus::blocking::Connection;
use zbus::zvariant::{OwnedValue, Value};

use super::PlayerSnapshot;
use crate::art::ArtCache;
use crate::{PlaybackCommand, TrackInfo};

const PREFIX: &str = "org.mpris.MediaPlayer2.";
const OBJECT_PATH: &str = "/org/mpris/MediaPlayer2";
const ROOT_IFACE: &str = "org.mpris.MediaPlayer2";
const PLAYER_IFACE: &str = "org.mpris.MediaPlayer2.Player";
const PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";
const RECONNECT_BACKOFF: Duration = Duration::from_secs(10);

pub struct Backend {
    conn: Mutex<Option<Connection>>,
    last_connect_attempt: Mutex<Option<Instant>>,
    identities: Mutex<HashMap<String, String>>,
}

impl Backend {
    pub fn new() -> Self {
        Self { conn: Mutex::new(None), last_connect_attempt: Mutex::new(None), identities: Mutex::new(HashMap::new()) }
    }

    /// Shared session-bus connection; None (with backoff) if there is no session bus.
    fn connection(&self) -> Option<Connection> {
        let mut conn = self.conn.lock();
        if let Some(c) = conn.as_ref() {
            return Some(c.clone());
        }
        let mut last = self.last_connect_attempt.lock();
        if last.is_some_and(|t| t.elapsed() < RECONNECT_BACKOFF) {
            return None;
        }
        *last = Some(Instant::now());
        let built = zbus::blocking::connection::Builder::session()
            .and_then(|b| b.method_timeout(Duration::from_millis(1500)).build());
        match built {
            Ok(c) => {
                *conn = Some(c.clone());
                Some(c)
            }
            Err(e) => {
                log::info!("MPRIS unavailable (no D-Bus session bus): {e}");
                None
            }
        }
    }

    fn drop_connection(&self) {
        *self.conn.lock() = None;
    }

    pub fn poll(&self, art: &ArtCache) -> Vec<PlayerSnapshot> {
        let Some(conn) = self.connection() else { return Vec::new() };
        let names = match list_players(&conn) {
            Ok(n) => n,
            Err(e) => {
                log::debug!("MPRIS ListNames failed: {e}");
                self.drop_connection();
                return Vec::new();
            }
        };
        self.identities.lock().retain(|k, _| names.contains(k));
        let mut out = Vec::with_capacity(names.len());
        for name in names {
            let props = match get_all(&conn, &name, PLAYER_IFACE) {
                Ok(p) => p,
                Err(e) => {
                    log::debug!("MPRIS {name}: {e}");
                    continue;
                }
            };
            let identity = self.identity(&conn, &name);
            let mut snap = snapshot_from_props(&name, &identity, &props);
            if let Some(url) = &snap.track.art_url {
                snap.track.art = art.peek(url).flatten();
            }
            out.push(snap);
        }
        out
    }

    fn identity(&self, conn: &Connection, name: &str) -> String {
        if let Some(id) = self.identities.lock().get(name) {
            return id.clone();
        }
        let id = get_property(conn, name, ROOT_IFACE, "Identity")
            .ok()
            .and_then(|v| value_str(&v))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| fallback_identity(name));
        self.identities.lock().insert(name.to_string(), id.clone());
        id
    }

    pub fn command(&self, id: &str, cmd: PlaybackCommand) -> anyhow::Result<()> {
        let conn = self.connection().ok_or_else(|| anyhow::anyhow!("D-Bus session bus is not available"))?;
        let method = match cmd {
            PlaybackCommand::PlayPause => "PlayPause",
            PlaybackCommand::Next => "Next",
            PlaybackCommand::Previous => "Previous",
            other => anyhow::bail!("{other:?} is not supported for MPRIS players yet"),
        };
        conn.call_method(Some(id), OBJECT_PATH, Some(PLAYER_IFACE), method, &())
            .map_err(|e| anyhow::anyhow!("{method} on {id} failed: {e}"))?;
        Ok(())
    }
}

fn list_players(conn: &Connection) -> zbus::Result<Vec<String>> {
    let reply = conn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "ListNames",
        &(),
    )?;
    let names: Vec<String> = reply.body().deserialize()?;
    let mut players: Vec<String> = names
        .into_iter()
        // playerctld is a proxy that mirrors another player; listing it would duplicate entries.
        .filter(|n| n.starts_with(PREFIX) && n != "org.mpris.MediaPlayer2.playerctld").collect();
    players.sort();
    Ok(players)
}

fn get_all(conn: &Connection, dest: &str, iface: &str) -> zbus::Result<HashMap<String, OwnedValue>> {
    let reply = conn.call_method(Some(dest), OBJECT_PATH, Some(PROPS_IFACE), "GetAll", &(iface,))?;
    reply.body().deserialize()
}

fn get_property(conn: &Connection, dest: &str, iface: &str, prop: &str) -> zbus::Result<OwnedValue> {
    let reply = conn.call_method(Some(dest), OBJECT_PATH, Some(PROPS_IFACE), "Get", &(iface, prop))?;
    reply.body().deserialize()
}

/// "org.mpris.MediaPlayer2.chromium.instance123" -> "chromium"
fn fallback_identity(bus_name: &str) -> String {
    bus_name.trim_start_matches(PREFIX).split('.').next().unwrap_or(bus_name).to_string()
}

fn value_str(v: &Value<'_>) -> Option<String> {
    match v {
        Value::Str(s) => Some(s.as_str().to_string()),
        Value::ObjectPath(p) => Some(p.as_str().to_string()),
        Value::Value(inner) => value_str(inner),
        _ => None,
    }
}

fn value_strs(v: &Value<'_>) -> Vec<String> {
    match v {
        Value::Array(a) => a.iter().filter_map(value_str).collect(),
        Value::Value(inner) => value_strs(inner),
        other => value_str(other).into_iter().collect(),
    }
}

fn value_i64(v: &Value<'_>) -> Option<i64> {
    match v {
        Value::I64(x) => Some(*x),
        Value::U64(x) => i64::try_from(*x).ok(),
        Value::I32(x) => Some(i64::from(*x)),
        Value::U32(x) => Some(i64::from(*x)),
        Value::F64(x) => Some(*x as i64),
        Value::Value(inner) => value_i64(inner),
        _ => None,
    }
}

fn value_dict(v: &Value<'_>) -> HashMap<String, Value<'static>> {
    match v {
        Value::Dict(d) => d
            .iter()
            .filter_map(|(k, v)| Some((value_str(k)?, v.try_to_owned().ok()?.into())))
            .collect(),
        Value::Value(inner) => value_dict(inner),
        _ => HashMap::new(),
    }
}

fn micros(us: i64) -> Duration {
    Duration::from_micros(us.max(0) as u64)
}

/// Build a snapshot from the `org.mpris.MediaPlayer2.Player` properties.
pub(crate) fn snapshot_from_props(name: &str, identity: &str, props: &HashMap<String, OwnedValue>) -> PlayerSnapshot {
    let meta = props.get("Metadata").map(|m| value_dict(m)).unwrap_or_default();
    let get_str = |k: &str| meta.get(k).and_then(value_str).unwrap_or_default();
    let url = get_str("xesam:url");
    let player = if url.contains("music.youtube.com") { "YouTube Music".to_string() } else { identity.to_string() };
    let status = props.get("PlaybackStatus").and_then(|v| value_str(v)).unwrap_or_default();
    let art_url = Some(get_str("mpris:artUrl")).filter(|s| !s.is_empty());
    let track = TrackInfo {
        title: get_str("xesam:title"),
        artist: meta.get("xesam:artist").map(value_strs).unwrap_or_default().join(", "),
        album: get_str("xesam:album"),
        player,
        art_url,
        art: None,
        playing: status == "Playing",
        position: props.get("Position").and_then(|v| value_i64(v)).map(micros).unwrap_or_default(),
        length: meta.get("mpris:length").and_then(value_i64).filter(|&l| l > 0).map(micros),
        shuffle: None,
        repeat: None,
        volume: None,
    };
    PlayerSnapshot { id: name.to_string(), identity: identity.to_string(), extra_match: url, track }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sample_metadata() {
        let mut meta: HashMap<&str, Value<'_>> = HashMap::new();
        meta.insert("xesam:title", Value::from("Paranoid Android"));
        meta.insert("xesam:artist", Value::from(vec!["Radiohead", "Someone"]));
        meta.insert("xesam:album", Value::from("OK Computer"));
        meta.insert("mpris:length", Value::from(383_000_000i64));
        meta.insert("mpris:artUrl", Value::from("https://lh3.googleusercontent.com/x"));
        meta.insert("xesam:url", Value::from("https://music.youtube.com/watch?v=abc"));

        let mut props: HashMap<String, OwnedValue> = HashMap::new();
        props.insert("Metadata".into(), Value::from(meta).try_into().unwrap());
        props.insert("PlaybackStatus".into(), Value::from("Playing").try_into().unwrap());
        props.insert("Position".into(), Value::from(12_500_000i64).try_into().unwrap());

        let s = snapshot_from_props("org.mpris.MediaPlayer2.chromium.instance42", "Chromium", &props);
        assert_eq!(s.track.title, "Paranoid Android");
        assert_eq!(s.track.artist, "Radiohead, Someone");
        assert_eq!(s.track.album, "OK Computer");
        assert_eq!(s.track.player, "YouTube Music");
        assert!(s.track.playing);
        assert_eq!(s.track.position, Duration::from_millis(12_500));
        assert_eq!(s.track.length, Some(Duration::from_secs(383)));
        assert_eq!(s.track.art_url.as_deref(), Some("https://lh3.googleusercontent.com/x"));
        assert_eq!(fallback_identity(&s.id), "chromium");
    }

    #[test]
    fn empty_props_are_tolerated() {
        let s = snapshot_from_props("org.mpris.MediaPlayer2.vlc", "VLC", &HashMap::new());
        assert!(s.track.title.is_empty() && !s.track.playing && s.track.length.is_none());
    }
}
