//! Album-art fetching/decoding with a small URL-keyed cache.

use std::collections::HashMap;
use std::time::Duration;

use parking_lot::Mutex;
use recorder_core::VideoFrame;

/// Decoded art is downscaled so its longest side is at most this many pixels.
const MAX_ART_SIDE: u32 = 320;
const MAX_ART_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ENTRIES: usize = 48;

/// Cache of decoded art keyed by URL (or any other stable key). Failed loads are
/// cached as `None` so a broken URL is not refetched every poll.
pub struct ArtCache {
    map: Mutex<HashMap<String, Option<VideoFrame>>>,
}

impl ArtCache {
    pub fn new() -> Self {
        Self { map: Mutex::new(HashMap::new()) }
    }

    /// Cached result for `key`: `None` = not cached yet, `Some(None)` = failed before.
    pub fn peek(&self, key: &str) -> Option<Option<VideoFrame>> {
        self.map.lock().get(key).cloned()
    }

    pub fn insert(&self, key: &str, frame: Option<VideoFrame>) {
        let mut map = self.map.lock();
        if map.len() >= MAX_ENTRIES {
            map.clear();
        }
        map.insert(key.to_string(), frame);
    }

    /// Fetch (blocking) and decode art from a `file://` or `http(s)://` URL, cached.
    pub fn get_url(&self, url: &str) -> Option<VideoFrame> {
        if let Some(hit) = self.peek(url) {
            return hit;
        }
        let frame = match load_url(url) {
            Ok(f) => Some(f),
            Err(e) => {
                log::debug!("album art {url}: {e:#}");
                None
            }
        };
        self.insert(url, frame.clone());
        frame
    }

    /// Decode art from raw bytes, cached under `key`. Failures are not cached (a
    /// thumbnail often appears shortly after the metadata), so they are retried.
    #[cfg_attr(not(windows), allow(dead_code))] // used by the Windows backend
    pub fn get_bytes(&self, key: &str, load: impl FnOnce() -> anyhow::Result<Vec<u8>>) -> Option<VideoFrame> {
        if let Some(Some(hit)) = self.peek(key) {
            return Some(hit);
        }
        match load().and_then(|b| decode(&b)) {
            Ok(frame) => {
                self.insert(key, Some(frame.clone()));
                Some(frame)
            }
            Err(e) => {
                log::debug!("album art: {e:#}");
                None
            }
        }
    }
}

fn load_url(url: &str) -> anyhow::Result<VideoFrame> {
    let bytes = if let Some(path) = url.strip_prefix("file://") {
        // file:///path or file://localhost/path
        let path = path.strip_prefix("localhost").unwrap_or(path);
        let path = crate::util::percent_decode(path, false);
        #[cfg(windows)]
        let path = path.trim_start_matches('/').to_string();
        std::fs::read(path)?
    } else if url.starts_with("http://") || url.starts_with("https://") {
        crate::util::http_get_bytes(url, MAX_ART_BYTES)?
    } else if url.starts_with('/') {
        std::fs::read(url)?
    } else {
        anyhow::bail!("unsupported art URL scheme");
    };
    decode(&bytes)
}

/// Decode an encoded image into an RGBA frame no larger than `MAX_ART_SIDE`.
pub fn decode(bytes: &[u8]) -> anyhow::Result<VideoFrame> {
    let img = image::load_from_memory(bytes)?;
    let img = if img.width() > MAX_ART_SIDE || img.height() > MAX_ART_SIDE {
        img.resize(MAX_ART_SIDE, MAX_ART_SIDE, image::imageops::FilterType::Triangle)
    } else {
        img
    };
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    Ok(VideoFrame::new(w, h, rgba.into_raw(), Duration::ZERO))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_bytes(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba([10, 20, 30, 255]));
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn decode_downscales() {
        let f = decode(&png_bytes(640, 320)).unwrap();
        assert_eq!((f.width, f.height), (320, 160));
        assert_eq!(&f.data[..4], &[10, 20, 30, 255]);
    }

    #[test]
    fn file_url_and_failure_cache() {
        let dir = std::env::temp_dir().join(format!("recorder-music-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("cover art.png");
        std::fs::write(&p, png_bytes(4, 4)).unwrap();
        let url = format!("file://{}", crate::util::percent_encode(p.to_str().unwrap()).replace("%2F", "/"));
        let cache = ArtCache::new();
        assert_eq!(cache.get_url(&url).unwrap().width, 4);
        assert!(cache.get_url("file:///definitely/missing.png").is_none());
        assert_eq!(cache.peek("file:///definitely/missing.png").map(|o| o.is_none()), Some(true));
        std::fs::remove_dir_all(dir).ok();
    }
}
