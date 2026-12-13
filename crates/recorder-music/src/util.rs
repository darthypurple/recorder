//! Small helpers: percent-encoding, template formatting, HTTP plumbing.

use std::io::Read;
use std::time::Duration;

use crate::TrackInfo;

/// Percent-encode everything except RFC 3986 unreserved characters.
pub fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Decode `%XX` escapes; when `plus_is_space`, `+` becomes a space (form/query encoding).
pub fn percent_decode(s: &str, plus_is_space: bool) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
                match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(v) => {
                        out.push(v);
                        i += 3;
                        continue;
                    }
                    None => out.push(b'%'),
                }
            }
            b'+' if plus_is_space => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Build `a=b&c=d` with percent-encoded keys and values.
pub fn encode_query(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Parse `a=b&c=d` (no leading `?`) into decoded pairs.
pub fn parse_query(q: &str) -> Vec<(String, String)> {
    q.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (percent_decode(k, true), percent_decode(v, true))
        })
        .collect()
}

/// Expand `{title} {artist} {album} {player}` in `template`. Both real newlines and
/// the two-character sequence `\n` start a new line. Lines that end up blank
/// (e.g. `{album}` for a track without album) are dropped.
pub fn format_template(template: &str, t: &TrackInfo) -> Vec<String> {
    let expanded = template
        .replace("\\n", "\n")
        .replace("{title}", &t.title)
        .replace("{artist}", &t.artist)
        .replace("{album}", &t.album)
        .replace("{player}", &t.player);
    expanded
        .lines()
        .map(|l| l.trim_end().to_string())
        .filter(|l| !l.trim().is_empty())
        .collect()
}

/// A drained HTTP response (any status).
#[derive(Debug)]
pub struct HttpReply {
    pub status: u16,
    pub body: String,
    pub retry_after: Option<u64>,
}

pub fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .user_agent(concat!("Recorder/", env!("CARGO_PKG_VERSION")))
        .build()
}

/// Turn a ureq result into a reply; HTTP error statuses are not errors here.
pub fn exec(r: Result<ureq::Response, ureq::Error>) -> anyhow::Result<HttpReply> {
    let resp = match r {
        Ok(r) => r,
        Err(ureq::Error::Status(_, r)) => r,
        Err(e) => return Err(anyhow::anyhow!("network error: {e}")),
    };
    let status = resp.status();
    let retry_after = resp.header("Retry-After").and_then(|v| v.trim().parse().ok());
    let mut body = String::new();
    resp.into_reader().take(4 * 1024 * 1024).read_to_string(&mut body).ok();
    Ok(HttpReply { status, body, retry_after })
}

/// GET raw bytes (bounded) from an http(s) URL.
pub fn http_get_bytes(url: &str, max: u64) -> anyhow::Result<Vec<u8>> {
    let resp = agent().get(url).call().map_err(|e| anyhow::anyhow!("GET {url}: {e}"))?;
    let mut buf = Vec::new();
    resp.into_reader().take(max).read_to_end(&mut buf)?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_roundtrip() {
        let s = "http://127.0.0.1:8899/callback?x=a b&ü";
        let e = percent_encode(s);
        assert_eq!(&e[..20], "http%3A%2F%2F127.0.0");
        assert!(!e.contains(' '));
        assert_eq!(percent_decode(&e, false), s);
        assert_eq!(percent_decode("a+b%20c%zz%4", true), "a b c%zz%4");
        assert_eq!(percent_decode("/tmp/My%20Song.png", false), "/tmp/My Song.png");
    }

    #[test]
    fn query_parse() {
        let q = parse_query("code=AQB%2Fx-y&state=abc&error=");
        assert_eq!(q[0], ("code".into(), "AQB/x-y".into()));
        assert_eq!(q[1], ("state".into(), "abc".into()));
        assert_eq!(q[2], ("error".into(), "".into()));
        assert_eq!(encode_query(&[("a", "b c"), ("d", "e&f")]), "a=b%20c&d=e%26f");
    }

    #[test]
    fn template() {
        let t = TrackInfo {
            title: "Song".into(),
            artist: "Band".into(),
            album: "".into(),
            player: "Spotify".into(),
            ..Default::default()
        };
        assert_eq!(format_template("{title} - {artist}", &t), vec!["Song - Band"]);
        assert_eq!(format_template("{title}\\n{artist}\n{album}\n({player})", &t), vec!["Song", "Band", "(Spotify)"]);
        assert_eq!(format_template("Now: {title}{unknown}", &t), vec!["Now: Song{unknown}"]);
    }
}
