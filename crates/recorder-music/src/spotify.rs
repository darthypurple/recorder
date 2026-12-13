//! Spotify Web API provider (Authorization Code flow with PKCE, no client secret).
//!
//! The user creates their own app at <https://developer.spotify.com/dashboard>, adds
//! [`SPOTIFY_REDIRECT_URI`] as a redirect URI, and pastes the app's Client ID into
//! Recorder. Only the refresh token and account name are persisted (via
//! `MusicSettings`); access tokens live in memory.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use parking_lot::Mutex;
use recorder_core::MusicSettings;
use serde::Deserialize;
use sha2::Digest as _;

use crate::art::ArtCache;
use crate::util::{self, HttpReply};
use crate::{CachedTrack, PlaybackCommand, QueueItem, Repeat, SpotifyStatus, TrackInfo};

/// Port of the one-shot local OAuth callback server.
pub const SPOTIFY_CALLBACK_PORT: u16 = 8899;
/// Redirect URI that must be registered (exactly) in the user's Spotify app settings.
pub const SPOTIFY_REDIRECT_URI: &str = "http://127.0.0.1:8899/callback";
/// OAuth scopes requested when linking.
pub const SPOTIFY_SCOPES: &str = "user-read-currently-playing user-read-playback-state user-modify-playback-state";

const AUTHORIZE_URL: &str = "https://accounts.spotify.com/authorize";
const TOKEN_URL: &str = "https://accounts.spotify.com/api/token";
const API_BASE: &str = "https://api.spotify.com/v1";

const LINK_TIMEOUT: Duration = Duration::from_secs(300);
const POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Only poll while someone asked for Spotify data within this window.
const LAZY_WINDOW: Duration = Duration::from_secs(10);
/// How often the queue is re-read while the track stays the same.
const QUEUE_INTERVAL: Duration = Duration::from_secs(8);
/// Queue entries kept (Spotify pads short queues with repeats).
const QUEUE_MAX: usize = 20;
/// Covers fetched for this many upcoming entries.
const QUEUE_ART: usize = 12;
/// Cached track older than this is considered stale.
const STALE_AFTER: Duration = Duration::from_secs(15);
/// Refresh the access token this long before it expires.
const REFRESH_MARGIN: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------
// Pure helpers (unit tested)
// ---------------------------------------------------------------------------

/// `n` random bytes, base64url without padding (PKCE verifier / state).
pub(crate) fn random_token(n: usize) -> String {
    let mut buf = vec![0u8; n];
    if getrandom::getrandom(&mut buf).is_err() {
        // Extremely unlikely; fall back to hashing time + address entropy.
        let seed = format!("{:?}{:p}", std::time::SystemTime::now(), &buf);
        buf = sha2::Sha512::digest(seed.as_bytes()).to_vec();
        buf.truncate(n.min(64));
    }
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf)
}

/// PKCE S256 code challenge: base64url(sha256(verifier)), no padding.
pub(crate) fn pkce_challenge(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(verifier.as_bytes()))
}

pub(crate) fn authorize_url(client_id: &str, challenge: &str, state: &str) -> String {
    format!(
        "{AUTHORIZE_URL}?{}",
        util::encode_query(&[
            ("client_id", client_id),
            ("response_type", "code"),
            ("redirect_uri", SPOTIFY_REDIRECT_URI),
            ("code_challenge_method", "S256"),
            ("code_challenge", challenge),
            ("state", state),
            ("scope", SPOTIFY_SCOPES),
        ])
    )
}

#[derive(Debug, Deserialize)]
pub(crate) struct TokenResponse {
    pub access_token: String,
    #[serde(default = "default_expiry")]
    pub expires_in: u64,
    #[serde(default)]
    pub refresh_token: Option<String>,
}

fn default_expiry() -> u64 {
    3600
}

pub(crate) fn parse_token(body: &str) -> anyhow::Result<TokenResponse> {
    serde_json::from_str(body).map_err(|e| anyhow::anyhow!("invalid token response: {e}"))
}

/// Human-readable message from a Spotify error body. Handles both the accounts
/// service shape (`{"error":"x","error_description":"y"}`) and the Web API shape
/// (`{"error":{"status":403,"message":"...","reason":"..."}}`).
pub(crate) fn parse_error(status: u16, body: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
    let err = &v["error"];
    let (msg, reason) = if let Some(code) = err.as_str() {
        (v["error_description"].as_str().unwrap_or(code).to_string(), code.to_string())
    } else {
        (
            err["message"].as_str().unwrap_or_default().to_string(),
            err["reason"].as_str().unwrap_or_default().to_string(),
        )
    };
    match (status, reason.as_str()) {
        (_, "PREMIUM_REQUIRED") => "Spotify Premium is required to control playback".into(),
        (_, "NO_ACTIVE_DEVICE") | (404, _) => {
            "No active Spotify device - start playing in a Spotify app first".into()
        }
        _ if !msg.is_empty() => format!("Spotify error {status}: {msg}"),
        _ => format!("Spotify error {status}"),
    }
}

#[derive(Debug, Deserialize)]
struct Image {
    url: String,
    #[serde(default)]
    width: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct Named {
    #[serde(default)]
    name: String,
}

#[derive(Debug, Deserialize)]
struct Album {
    #[serde(default)]
    name: String,
    #[serde(default)]
    images: Vec<Image>,
}

#[derive(Debug, Deserialize)]
struct Show {
    #[serde(default)]
    name: String,
    #[serde(default)]
    publisher: String,
    #[serde(default)]
    images: Vec<Image>,
}

#[derive(Debug, Deserialize)]
struct Item {
    #[serde(default)]
    name: String,
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default)]
    artists: Vec<Named>,
    #[serde(default)]
    album: Option<Album>,
    // Podcast episodes
    #[serde(default)]
    show: Option<Show>,
    #[serde(default)]
    images: Vec<Image>,
}

#[derive(Debug, Deserialize)]
struct CurrentlyPlaying {
    #[serde(default)]
    is_playing: bool,
    #[serde(default)]
    progress_ms: Option<u64>,
    #[serde(default)]
    item: Option<Item>,
    #[serde(default)]
    currently_playing_type: Option<String>,
    // Only in `/v1/me/player` replies:
    #[serde(default)]
    shuffle_state: Option<bool>,
    #[serde(default)]
    repeat_state: Option<String>,
    #[serde(default)]
    device: Option<Device>,
}

#[derive(Debug, Deserialize)]
struct Device {
    #[serde(default)]
    volume_percent: Option<u32>,
}

/// Pick the image closest to ~300 px wide.
fn best_image(images: &[Image]) -> Option<String> {
    images
        .iter()
        .min_by_key(|i| (i.width.unwrap_or(300) as i64 - 300).abs())
        .map(|i| i.url.clone())
}

/// Artist line, album/show name and cover URL of a track or episode.
fn item_details(item: &Item) -> (String, String, Option<String>) {
    match (&item.album, &item.show) {
        (Some(album), _) => (
            item.artists.iter().map(|a| a.name.as_str()).filter(|n| !n.is_empty()).collect::<Vec<_>>().join(", "),
            album.name.clone(),
            best_image(&album.images),
        ),
        (None, Some(show)) => (
            show.publisher.clone(),
            show.name.clone(),
            best_image(&item.images).or_else(|| best_image(&show.images)),
        ),
        (None, None) => (String::new(), String::new(), best_image(&item.images)),
    }
}

#[derive(Debug, Deserialize)]
struct QueueReply {
    #[serde(default)]
    queue: Vec<Item>,
}

/// Parse a `/v1/me/player/queue` 200 body into the upcoming tracks.
pub(crate) fn parse_queue(body: &str) -> anyhow::Result<Vec<QueueItem>> {
    let q: QueueReply = serde_json::from_str(body)?;
    Ok(q.queue
        .iter()
        .filter(|i| !i.name.is_empty())
        .take(QUEUE_MAX)
        .map(|i| {
            let (artist, _, art_url) = item_details(i);
            QueueItem {
                title: i.name.clone(),
                artist,
                art_url,
                art: None,
                length: i.duration_ms.filter(|&d| d > 0).map(Duration::from_millis),
            }
        })
        .collect())
}

/// Parse a `/v1/me/player/currently-playing` (or `/v1/me/player`) 200 body.
/// Returns None when nothing usable is playing (e.g. an ad, or no item).
pub(crate) fn parse_currently_playing(body: &str) -> anyhow::Result<Option<TrackInfo>> {
    let cp: CurrentlyPlaying = serde_json::from_str(body)?;
    let Some(item) = cp.item else {
        if cp.currently_playing_type.as_deref() == Some("ad") && cp.is_playing {
            return Ok(Some(TrackInfo {
                title: "Advertisement".into(),
                player: "Spotify".into(),
                playing: true,
                ..Default::default()
            }));
        }
        return Ok(None);
    };
    let (artist, album, art_url) = item_details(&item);
    let repeat = cp.repeat_state.as_deref().map(|r| match r {
        "track" => Repeat::One,
        "context" => Repeat::All,
        _ => Repeat::Off,
    });
    Ok(Some(TrackInfo {
        title: item.name,
        artist,
        album,
        player: "Spotify".into(),
        art_url,
        art: None,
        playing: cp.is_playing,
        position: Duration::from_millis(cp.progress_ms.unwrap_or(0)),
        length: item.duration_ms.filter(|&d| d > 0).map(Duration::from_millis),
        shuffle: cp.shuffle_state,
        repeat,
        volume: cp.device.and_then(|d| d.volume_percent).map(|v| v.min(100) as f32 / 100.0),
    }))
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn callback_page(title: &str, message: &str) -> String {
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Recorder - {t}</title>\
         <style>body{{font-family:system-ui,sans-serif;background:#121212;color:#eee;display:flex;\
         align-items:center;justify-content:center;height:100vh;margin:0}}main{{text-align:center}}\
         h1{{color:#1db954}}</style></head><body><main><h1>{t}</h1><p>{m}</p></main></body></html>",
        t = html_escape(title),
        m = html_escape(message)
    )
}

// ---------------------------------------------------------------------------
// Service
// ---------------------------------------------------------------------------

struct State {
    client_id: String,
    refresh_token: String,
    account: String,
    access: Option<(String, Instant)>,
    status: SpotifyStatus,
    /// Bumped on every link attempt / unlink so stale background work is discarded.
    generation: u64,
    /// Verify a restored refresh token (and fetch the account name) at startup.
    validate_pending: bool,
    track: Option<CachedTrack>,
    last_requested: Option<Instant>,
    next_poll: Instant,
    queue: Vec<QueueItem>,
    /// Track title the queue was read for, and when.
    queue_for: Option<(String, Instant)>,
}

struct Inner {
    state: Mutex<State>,
    /// Serialises token refreshes.
    refresh_lock: Mutex<()>,
    stop: AtomicBool,
    art: Arc<ArtCache>,
    agent: ureq::Agent,
}

pub struct Spotify {
    inner: Arc<Inner>,
}

impl Spotify {
    pub fn new(settings: MusicSettings, art: Arc<ArtCache>) -> Self {
        Self::build(settings, art, true)
    }

    /// `start_poller = false` is used by tests so no network traffic can happen.
    fn build(settings: MusicSettings, art: Arc<ArtCache>, start_poller: bool) -> Self {
        let linked = !settings.spotify_refresh_token.is_empty() && !settings.spotify_client_id.is_empty();
        let status = if linked {
            SpotifyStatus::Linked {
                account: if settings.spotify_account.is_empty() {
                    "Spotify".into()
                } else {
                    settings.spotify_account.clone()
                },
            }
        } else {
            SpotifyStatus::NotLinked
        };
        let inner = Arc::new(Inner {
            state: Mutex::new(State {
                client_id: settings.spotify_client_id,
                refresh_token: if linked { settings.spotify_refresh_token } else { String::new() },
                account: settings.spotify_account,
                access: None,
                status,
                generation: 0,
                validate_pending: linked,
                track: None,
                last_requested: None,
                next_poll: Instant::now(),
                queue: Vec::new(),
                queue_for: None,
            }),
            refresh_lock: Mutex::new(()),
            stop: AtomicBool::new(false),
            art,
            agent: util::agent(),
        });
        if start_poller {
            let thread_inner = inner.clone();
            let spawned =
                std::thread::Builder::new().name("music-spotify".into()).spawn(move || poll_loop(&thread_inner));
            if let Err(e) = spawned {
                log::warn!("could not start Spotify poller: {e}");
            }
        }
        Self { inner }
    }

    pub fn status(&self) -> SpotifyStatus {
        self.inner.state.lock().status.clone()
    }

    pub fn settings(&self) -> MusicSettings {
        let s = self.inner.state.lock();
        MusicSettings {
            spotify_client_id: s.client_id.clone(),
            spotify_refresh_token: s.refresh_token.clone(),
            spotify_account: if s.refresh_token.is_empty() { String::new() } else { s.account.clone() },
        }
    }

    pub fn unlink(&self) {
        let mut s = self.inner.state.lock();
        s.generation += 1;
        s.refresh_token.clear();
        s.account.clear();
        s.access = None;
        s.track = None;
        s.validate_pending = false;
        s.status = SpotifyStatus::NotLinked;
    }

    pub fn queue(&self) -> Vec<QueueItem> {
        let s = self.inner.state.lock();
        if s.refresh_token.is_empty() {
            return Vec::new();
        }
        s.queue.clone()
    }

    pub fn now_playing(&self) -> Option<TrackInfo> {
        let mut s = self.inner.state.lock();
        let now = Instant::now();
        let idle = s.last_requested.is_none_or(|t| now.duration_since(t) > LAZY_WINDOW);
        s.last_requested = Some(now);
        if idle && s.next_poll > now {
            s.next_poll = now;
        }
        s.track.as_ref().filter(|t| t.fetched_at.elapsed() < STALE_AFTER).map(|t| t.current())
    }

    pub fn begin_link(&self, client_id: &str) -> anyhow::Result<String> {
        let client_id = client_id.trim().to_string();
        if client_id.is_empty() || !client_id.chars().all(|c| c.is_ascii_alphanumeric()) {
            anyhow::bail!("enter the Client ID of your Spotify app (from developer.spotify.com/dashboard)");
        }
        let verifier = random_token(64);
        let challenge = pkce_challenge(&verifier);
        let state_param = random_token(16);
        let generation = {
            let mut s = self.inner.state.lock();
            s.generation += 1;
            s.status = SpotifyStatus::Linking;
            s.generation
        };
        // A previous attempt's server notices the generation bump within ~250 ms.
        let mut server = None;
        let mut last_err = String::new();
        for _ in 0..10 {
            match tiny_http::Server::http(("127.0.0.1", SPOTIFY_CALLBACK_PORT)) {
                Ok(srv) => {
                    server = Some(srv);
                    break;
                }
                Err(e) => {
                    last_err = e.to_string();
                    std::thread::sleep(Duration::from_millis(150));
                }
            }
        }
        let Some(server) = server else {
            let msg = format!(
                "could not listen on 127.0.0.1:{SPOTIFY_CALLBACK_PORT} for the Spotify callback \
                 (is another program using that port?): {last_err}"
            );
            let mut s = self.inner.state.lock();
            if s.generation == generation {
                s.status = SpotifyStatus::Error(msg.clone());
            }
            anyhow::bail!(msg);
        };
        let url = authorize_url(&client_id, &challenge, &state_param);
        let inner = self.inner.clone();
        std::thread::Builder::new().name("spotify-oauth-callback".into()).spawn(move || {
            link_thread(&inner, server, generation, client_id, verifier, state_param)
        })?;
        Ok(url)
    }

    pub fn command(&self, cmd: PlaybackCommand) -> anyhow::Result<()> {
        let inner = &self.inner;
        if inner.state.lock().refresh_token.is_empty() {
            anyhow::bail!("Spotify is not linked");
        }
        let token = inner.access_token()?;
        let (method, path): (&str, String) = match cmd {
            PlaybackCommand::Next => ("POST", "/me/player/next".into()),
            PlaybackCommand::Previous => ("POST", "/me/player/previous".into()),
            PlaybackCommand::SetShuffle(on) => ("PUT", format!("/me/player/shuffle?state={on}")),
            PlaybackCommand::SetRepeat(r) => {
                let state = match r {
                    Repeat::Off => "off",
                    Repeat::All => "context",
                    Repeat::One => "track",
                };
                ("PUT", format!("/me/player/repeat?state={state}"))
            }
            PlaybackCommand::Seek(pos) => ("PUT", format!("/me/player/seek?position_ms={}", pos.as_millis())),
            PlaybackCommand::SetVolume(pct) => ("PUT", format!("/me/player/volume?volume_percent={}", pct.min(100))),
            PlaybackCommand::PlayPause => {
                let cached = inner
                    .state
                    .lock()
                    .track
                    .as_ref()
                    .filter(|t| t.fetched_at.elapsed() < Duration::from_secs(5))
                    .map(|t| t.track.playing);
                let playing = match cached {
                    Some(p) => p,
                    None => {
                        let r = inner.api_get(&token, "/me/player")?;
                        match r.status {
                            200 => serde_json::from_str::<serde_json::Value>(&r.body)
                                .ok()
                                .and_then(|v| v["is_playing"].as_bool())
                                .unwrap_or(false),
                            204 => anyhow::bail!(parse_error(404, "")),
                            s => anyhow::bail!(parse_error(s, &r.body)),
                        }
                    }
                };
                ("PUT", if playing { "/me/player/pause" } else { "/me/player/play" }.into())
            }
        };
        let req = inner.agent.request(method, &format!("{API_BASE}{path}")).set("Authorization", &format!("Bearer {token}"));
        let r = util::exec(req.send_bytes(&[]))?;
        if !(200..300).contains(&r.status) {
            if r.status == 401 {
                inner.state.lock().access = None;
            }
            anyhow::bail!(parse_error(r.status, &r.body));
        }
        let mut s = inner.state.lock();
        if cmd == PlaybackCommand::PlayPause {
            if let Some(t) = s.track.as_mut() {
                let cur = t.current();
                t.track.position = cur.position;
                t.track.playing = !t.track.playing;
                t.fetched_at = Instant::now();
            }
        }
        s.next_poll = Instant::now() + Duration::from_millis(400);
        Ok(())
    }
}

impl Drop for Spotify {
    fn drop(&mut self) {
        self.inner.stop.store(true, Ordering::Relaxed);
        // Make a pending callback server exit too.
        self.inner.state.lock().generation += 1;
    }
}

impl Inner {
    fn api_get(&self, token: &str, path: &str) -> anyhow::Result<HttpReply> {
        util::exec(self.agent.get(&format!("{API_BASE}{path}")).set("Authorization", &format!("Bearer {token}")).call())
    }

    fn token_request(&self, form: &[(&str, &str)]) -> anyhow::Result<Result<TokenResponse, (u16, String)>> {
        let r = util::exec(self.agent.post(TOKEN_URL).send_form(form))?;
        if r.status == 200 {
            Ok(Ok(parse_token(&r.body)?))
        } else {
            Ok(Err((r.status, r.body)))
        }
    }

    /// A valid access token, refreshing it if it expires soon.
    fn access_token(&self) -> anyhow::Result<String> {
        let valid = |s: &State| {
            s.access.as_ref().filter(|(_, exp)| *exp > Instant::now() + REFRESH_MARGIN).map(|(t, _)| t.clone())
        };
        if let Some(t) = valid(&self.state.lock()) {
            return Ok(t);
        }
        let _guard = self.refresh_lock.lock();
        let (refresh, client_id, generation) = {
            let s = self.state.lock();
            if let Some(t) = valid(&s) {
                return Ok(t);
            }
            if s.refresh_token.is_empty() {
                anyhow::bail!("Spotify is not linked");
            }
            (s.refresh_token.clone(), s.client_id.clone(), s.generation)
        };
        let res = self.token_request(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", &refresh),
            ("client_id", &client_id),
        ])?;
        let mut s = self.state.lock();
        if s.generation != generation {
            anyhow::bail!("Spotify link changed");
        }
        match res {
            Ok(tok) => {
                if let Some(new_refresh) = tok.refresh_token.filter(|r| !r.is_empty()) {
                    s.refresh_token = new_refresh;
                }
                s.access = Some((tok.access_token.clone(), Instant::now() + Duration::from_secs(tok.expires_in)));
                if !matches!(s.status, SpotifyStatus::Linked { .. }) {
                    let account = if s.account.is_empty() { "Spotify".to_string() } else { s.account.clone() };
                    s.status = SpotifyStatus::Linked { account };
                }
                Ok(tok.access_token)
            }
            Err((status, body)) => {
                let msg = parse_error(status, &body);
                if status == 400 || status == 401 {
                    // invalid_grant / invalid_client: the stored link is dead.
                    s.refresh_token.clear();
                    s.access = None;
                    s.track = None;
                    s.status =
                        SpotifyStatus::Error(format!("Spotify link expired or was revoked - please link again ({msg})"));
                }
                anyhow::bail!(msg)
            }
        }
    }

    fn fetch_account(&self, token: &str) -> Option<String> {
        let r = self.api_get(token, "/me").ok()?;
        if r.status != 200 {
            return None;
        }
        let v: serde_json::Value = serde_json::from_str(&r.body).ok()?;
        v["display_name"].as_str().filter(|s| !s.is_empty()).or_else(|| v["id"].as_str()).map(str::to_string)
    }

    fn set_account(&self, generation: u64, account: String) {
        let mut s = self.state.lock();
        if s.generation == generation && !s.refresh_token.is_empty() {
            s.account = account.clone();
            s.status = SpotifyStatus::Linked { account };
        }
    }

    /// One currently-playing poll. Returns when to poll next.
    fn poll_once(&self) -> Duration {
        let generation = self.state.lock().generation;
        let token = match self.access_token() {
            Ok(t) => t,
            Err(e) => {
                log::debug!("Spotify token: {e:#}");
                return Duration::from_secs(10);
            }
        };
        // `/me/player` is the currently-playing reply plus shuffle, repeat and
        // device volume.
        let r = match self.api_get(&token, "/me/player?additional_types=episode") {
            Ok(r) => r,
            Err(e) => {
                log::debug!("Spotify poll: {e:#}");
                return Duration::from_secs(5);
            }
        };
        let (track, next) = match r.status {
            200 => match parse_currently_playing(&r.body) {
                Ok(t) => (t, POLL_INTERVAL),
                Err(e) => {
                    log::debug!("Spotify currently-playing parse error: {e}");
                    (None, POLL_INTERVAL)
                }
            },
            204 => (None, POLL_INTERVAL),
            401 => {
                self.state.lock().access = None;
                return Duration::from_millis(500);
            }
            429 => {
                let wait = r.retry_after.unwrap_or(5).clamp(1, 600);
                log::info!("Spotify rate limit hit; retrying in {wait}s");
                return Duration::from_secs(wait);
            }
            s => {
                log::debug!("{}", parse_error(s, &r.body));
                return Duration::from_secs(5);
            }
        };
        let art_url = track.as_ref().and_then(|t| t.art_url.clone());
        let mut track = track;
        if let (Some(t), Some(url)) = (track.as_mut(), art_url.as_ref()) {
            t.art = self.art.peek(url).flatten();
        }
        let needs_art = art_url.as_ref().is_some_and(|u| self.art.peek(u).is_none());
        {
            let mut s = self.state.lock();
            if s.generation != generation {
                return POLL_INTERVAL;
            }
            s.track = Some(CachedTrack::new(track.unwrap_or_default())).filter(|c| !c.track.title.is_empty());
        }
        if let (true, Some(url)) = (needs_art, art_url) {
            if let Some(frame) = self.art.get_url(&url) {
                let mut s = self.state.lock();
                if let Some(t) = s.track.as_mut().filter(|t| t.track.art_url.as_deref() == Some(url.as_str())) {
                    t.track.art = Some(frame);
                }
            }
        }
        self.poll_queue(&token, generation);
        next
    }

    /// Re-reads the queue when the track changed or it is QUEUE_INTERVAL old.
    fn poll_queue(&self, token: &str, generation: u64) {
        let title = {
            let s = self.state.lock();
            let title = s.track.as_ref().map(|t| t.track.title.clone()).unwrap_or_default();
            let fresh = s.queue_for.as_ref().is_some_and(|(t, at)| *t == title && at.elapsed() < QUEUE_INTERVAL);
            if fresh {
                return;
            }
            title
        };
        let mut queue = match self.api_get(token, "/me/player/queue") {
            Ok(r) if r.status == 200 => parse_queue(&r.body).unwrap_or_else(|e| {
                log::debug!("Spotify queue parse error: {e}");
                Vec::new()
            }),
            Ok(r) => {
                log::debug!("Spotify queue: {}", parse_error(r.status, &r.body));
                Vec::new()
            }
            Err(e) => {
                log::debug!("Spotify queue: {e:#}");
                return;
            }
        };
        // Covers for the first entries (cached, so cheap after the first time).
        for item in queue.iter_mut().take(QUEUE_ART) {
            if let Some(url) = &item.art_url {
                item.art = self.art.get_url(url);
            }
        }
        let mut s = self.state.lock();
        if s.generation == generation {
            s.queue = queue;
            s.queue_for = Some((title, Instant::now()));
        }
    }
}

fn poll_loop(inner: &Inner) {
    while !inner.stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(200));
        let (validate, due, generation) = {
            let s = inner.state.lock();
            let linked = !s.refresh_token.is_empty();
            let wanted = s.last_requested.is_some_and(|t| t.elapsed() < LAZY_WINDOW);
            (linked && s.validate_pending, linked && wanted && Instant::now() >= s.next_poll, s.generation)
        };
        if validate {
            inner.state.lock().validate_pending = false;
            match inner.access_token() {
                Ok(token) => {
                    if let Some(account) = inner.fetch_account(&token) {
                        inner.set_account(generation, account);
                    }
                }
                Err(e) => log::info!("restoring Spotify link: {e:#}"),
            }
        }
        if due {
            let wait = inner.poll_once();
            inner.state.lock().next_poll = Instant::now() + wait;
        }
    }
}

fn link_thread(
    inner: &Inner,
    server: tiny_http::Server,
    generation: u64,
    client_id: String,
    verifier: String,
    expected_state: String,
) {
    let deadline = Instant::now() + LINK_TIMEOUT;
    let current = |inner: &Inner| inner.state.lock().generation == generation && !inner.stop.load(Ordering::Relaxed);
    let fail = |msg: String| {
        let mut s = inner.state.lock();
        if s.generation == generation {
            s.status = SpotifyStatus::Error(msg);
        }
    };
    let respond = |req: tiny_http::Request, code: u16, title: &str, msg: &str| {
        let header = tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"text/html; charset=utf-8"[..])
            .expect("static header");
        let resp = tiny_http::Response::from_string(callback_page(title, msg)).with_status_code(code).with_header(header);
        if let Err(e) = req.respond(resp) {
            log::debug!("Spotify callback response: {e}");
        }
    };
    loop {
        if !current(inner) {
            return;
        }
        if Instant::now() > deadline {
            fail("Timed out waiting for Spotify authorization".into());
            return;
        }
        let req = match server.recv_timeout(Duration::from_millis(250)) {
            Ok(Some(r)) => r,
            Ok(None) => continue,
            Err(e) => {
                fail(format!("Spotify callback server failed: {e}"));
                return;
            }
        };
        let url = req.url().to_string();
        let (path, query) = url.split_once('?').unwrap_or((url.as_str(), ""));
        if path != "/callback" {
            respond(req, 404, "Not found", "This server only handles the Spotify login callback.");
            continue;
        }
        let params = util::parse_query(query);
        let get = |k: &str| params.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone());
        if get("state").as_deref() != Some(expected_state.as_str()) {
            respond(req, 400, "Link failed", "The login response did not match this request. Please try linking again from Recorder.");
            continue;
        }
        if let Some(err) = get("error") {
            let msg = if err == "access_denied" {
                "Spotify access was denied".to_string()
            } else {
                format!("Spotify authorization failed: {err}")
            };
            respond(req, 200, "Link cancelled", &format!("{msg}. You can close this tab."));
            fail(msg);
            return;
        }
        let Some(code) = get("code") else {
            respond(req, 400, "Link failed", "No authorization code was received.");
            continue;
        };
        let result = inner.token_request(&[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", SPOTIFY_REDIRECT_URI),
            ("client_id", &client_id),
            ("code_verifier", &verifier),
        ]);
        let tok = match result {
            Ok(Ok(t)) => t,
            Ok(Err((status, body))) => {
                let msg = parse_error(status, &body);
                respond(req, 200, "Link failed", &format!("{msg}. Please try again from Recorder."));
                fail(msg);
                return;
            }
            Err(e) => {
                let msg = format!("{e:#}");
                respond(req, 200, "Link failed", &format!("{msg}. Please try again from Recorder."));
                fail(msg);
                return;
            }
        };
        let account = inner.fetch_account(&tok.access_token).unwrap_or_else(|| "Spotify".into());
        {
            let mut s = inner.state.lock();
            if s.generation != generation {
                drop(s);
                respond(req, 200, "Link cancelled", "This link attempt was superseded. You can close this tab.");
                return;
            }
            s.client_id = client_id;
            s.refresh_token = tok.refresh_token.unwrap_or_default();
            s.access = Some((tok.access_token, Instant::now() + Duration::from_secs(tok.expires_in)));
            s.account = account.clone();
            s.track = None;
            s.validate_pending = false;
            s.next_poll = Instant::now();
            s.status = if s.refresh_token.is_empty() {
                SpotifyStatus::Error("Spotify did not return a refresh token".into())
            } else {
                SpotifyStatus::Linked { account: account.clone() }
            };
        }
        respond(
            req,
            200,
            "Spotify linked",
            &format!("Recorder is now linked to {account}. You can close this tab."),
        );
        return;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_queue() {
        let body = r#"{"currently_playing": {"name": "Now"}, "queue": [
            {"name": "King For A Day", "duration_ms": 236000,
             "artists": [{"name": "Pierce The Veil"}, {"name": "Kellin Quinn"}],
             "album": {"name": "Collide", "images": [{"url": "https://i/640", "width": 640}, {"url": "https://i/300", "width": 300}]}},
            {"name": "", "artists": []},
            {"name": "Episode", "duration_ms": 60000, "show": {"name": "Show", "publisher": "Pub", "images": []}, "images": [{"url": "https://e", "width": 300}]}
        ]}"#;
        let q = parse_queue(body).unwrap();
        assert_eq!(q.len(), 2);
        assert_eq!(q[0].title, "King For A Day");
        assert_eq!(q[0].artist, "Pierce The Veil, Kellin Quinn");
        assert_eq!(q[0].art_url.as_deref(), Some("https://i/300"));
        assert_eq!(q[0].length, Some(Duration::from_secs(236)));
        assert_eq!(q[1].artist, "Pub");
        assert_eq!(parse_queue(r#"{"queue": []}"#).unwrap().len(), 0);
    }

    #[test]
    fn pkce_challenge_matches_reference() {
        // Reference value computed independently with `sha256sum | base64url`.
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mJ92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "ngF5GsXcbwljx6u133FFr3Xht9xooA_DuaX_3QwODtc"
        );
    }

    #[test]
    fn verifier_shape() {
        let v = random_token(64);
        assert!((43..=128).contains(&v.len()), "PKCE verifier length {}", v.len());
        assert!(v.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        assert_ne!(v, random_token(64));
    }

    #[test]
    fn authorize_url_contents() {
        let u = authorize_url("abc123", "CHAL", "st");
        assert!(u.starts_with("https://accounts.spotify.com/authorize?client_id=abc123&response_type=code&"));
        assert!(u.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A8899%2Fcallback"));
        assert!(u.contains("code_challenge_method=S256&code_challenge=CHAL&state=st"));
        assert!(u.contains(
            "scope=user-read-currently-playing%20user-read-playback-state%20user-modify-playback-state"
        ));
    }

    #[test]
    fn token_parsing() {
        let t = parse_token(
            r#"{"access_token":"AT","token_type":"Bearer","scope":"x","expires_in":3600,"refresh_token":"RT"}"#,
        )
        .unwrap();
        assert_eq!((t.access_token.as_str(), t.expires_in, t.refresh_token.as_deref()), ("AT", 3600, Some("RT")));
        let t = parse_token(r#"{"access_token":"AT2","token_type":"Bearer","expires_in":10}"#).unwrap();
        assert!(t.refresh_token.is_none());
        assert!(parse_token("garbage").is_err());
    }

    #[test]
    fn error_parsing() {
        assert_eq!(
            parse_error(400, r#"{"error":"invalid_grant","error_description":"Refresh token revoked"}"#),
            "Spotify error 400: Refresh token revoked"
        );
        assert_eq!(
            parse_error(403, r#"{"error":{"status":403,"message":"Player command failed: Premium required","reason":"PREMIUM_REQUIRED"}}"#),
            "Spotify Premium is required to control playback"
        );
        assert!(parse_error(404, r#"{"error":{"status":404,"message":"Player command failed: No active device found","reason":"NO_ACTIVE_DEVICE"}}"#).starts_with("No active Spotify device"));
        assert_eq!(parse_error(500, ""), "Spotify error 500");
    }

    const SAMPLE_TRACK: &str = r#"{
      "timestamp": 1700000000000,
      "context": null,
      "progress_ms": 42500,
      "item": {
        "album": {
          "album_type": "album",
          "name": "In Rainbows",
          "images": [
            {"height": 640, "url": "https://i.scdn.co/image/big", "width": 640},
            {"height": 300, "url": "https://i.scdn.co/image/mid", "width": 300},
            {"height": 64, "url": "https://i.scdn.co/image/small", "width": 64}
          ]
        },
        "artists": [{"name": "Radiohead", "type": "artist"}, {"name": "Guest", "type": "artist"}],
        "duration_ms": 238000,
        "name": "Weird Fishes/Arpeggi",
        "type": "track"
      },
      "currently_playing_type": "track",
      "actions": {"disallows": {"resuming": true}},
      "is_playing": true
    }"#;

    #[test]
    fn currently_playing_track() {
        let t = parse_currently_playing(SAMPLE_TRACK).unwrap().unwrap();
        assert_eq!(t.title, "Weird Fishes/Arpeggi");
        assert_eq!(t.artist, "Radiohead, Guest");
        assert_eq!(t.album, "In Rainbows");
        assert_eq!(t.player, "Spotify");
        assert_eq!(t.art_url.as_deref(), Some("https://i.scdn.co/image/mid"));
        assert!(t.playing);
        assert_eq!(t.position, Duration::from_millis(42_500));
        assert_eq!(t.length, Some(Duration::from_secs(238)));
    }

    #[test]
    fn currently_playing_episode_and_empty() {
        let ep = r#"{"is_playing":false,"progress_ms":1000,"currently_playing_type":"episode",
            "item":{"name":"Ep 1","duration_ms":60000,"type":"episode",
              "images":[{"url":"https://i.scdn.co/ep","width":640}],
              "show":{"name":"The Show","publisher":"Pod Co","images":[]}}}"#;
        let t = parse_currently_playing(ep).unwrap().unwrap();
        assert_eq!((t.title.as_str(), t.artist.as_str(), t.album.as_str()), ("Ep 1", "Pod Co", "The Show"));
        assert_eq!(t.art_url.as_deref(), Some("https://i.scdn.co/ep"));
        assert!(!t.playing);

        let none = r#"{"is_playing":true,"item":null,"currently_playing_type":"unknown"}"#;
        assert!(parse_currently_playing(none).unwrap().is_none());
        let ad = r#"{"is_playing":true,"item":null,"currently_playing_type":"ad"}"#;
        assert_eq!(parse_currently_playing(ad).unwrap().unwrap().title, "Advertisement");
    }

    #[test]
    fn callback_page_escapes() {
        let p = callback_page("Done", "<script>x</script> & close");
        assert!(p.contains("&lt;script&gt;x&lt;/script&gt; &amp; close"));
    }

    #[test]
    fn restore_and_unlink_without_network() {
        // Not linked: nothing is polled and settings round-trip.
        let art = Arc::new(ArtCache::new());
        let sp = Spotify::build(
            MusicSettings { spotify_client_id: "cid".into(), ..Default::default() },
            art.clone(),
            false,
        );
        assert_eq!(sp.status(), SpotifyStatus::NotLinked);
        assert!(sp.now_playing().is_none());
        assert!(sp.command(PlaybackCommand::Next).is_err());
        assert_eq!(sp.settings().spotify_client_id, "cid");
        assert!(sp.begin_link("bad id!").is_err());

        // A stored refresh token restores the Linked state optimistically (the
        // poller, which would validate it over the network, is not started here).
        let sp = Spotify::build(
            MusicSettings {
                spotify_client_id: "cid".into(),
                spotify_refresh_token: "rt".into(),
                spotify_account: "Alice".into(),
            },
            art,
            false,
        );
        assert_eq!(sp.status(), SpotifyStatus::Linked { account: "Alice".into() });
        assert_eq!(sp.settings().spotify_refresh_token, "rt");
        sp.unlink();
        assert_eq!(sp.status(), SpotifyStatus::NotLinked);
        let s = sp.settings();
        assert!(s.spotify_refresh_token.is_empty() && s.spotify_account.is_empty());
        assert_eq!(s.spotify_client_id, "cid");
    }
}
