//! Cover + lyrics resolution. Local sources always win; the network is only touched when the
//! file has nothing embedded (and nothing sits next to it).
//!
//! Lyrics: LRCLIB (free, no key, synced LRC when available).
//! Covers: iTunes Search API, then MusicBrainz + Cover Art Archive.
//! Results (including misses) are cached on disk so each song is looked up once.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::meta::{self, TrackMeta};

const USER_AGENT: &str = concat!(
    "JAMP/",
    env!("CARGO_PKG_VERSION"),
    " ( https://github.com/The1Azreen/Just-Another-Music-Player )"
);
const MISS: &[u8] = b"__none__";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Embedded,
    Local,
    Cache,
    Online,
}

impl Origin {
    pub fn label(self) -> &'static str {
        match self {
            Origin::Embedded => "embedded",
            Origin::Local => "local file",
            Origin::Cache => "cached",
            Origin::Online => "online",
        }
    }
}

pub struct Extras {
    pub path: PathBuf,
    pub cover: Option<(egui::ColorImage, Origin)>,
    pub lyrics: Option<(String, Origin)>,
    /// Where an online cover came from, for things that need a link (Discord).
    pub cover_url: Option<String>,
    /// The cover written to disk as a PNG, for the Windows media card (filled in by the app).
    pub art_file: Option<PathBuf>,
}

pub fn cache_dir() -> PathBuf {
    let dir = crate::portable_dir()
        .map(|d| d.join("cache"))
        .unwrap_or_else(|| dirs::cache_dir().unwrap_or_else(std::env::temp_dir).join("jamp"));
    let _ = std::fs::create_dir_all(dir.join("lyrics"));
    let _ = std::fs::create_dir_all(dir.join("covers"));
    let _ = std::fs::create_dir_all(dir.join("discs"));
    dir
}

pub fn clear_cache() {
    let dir = cache_dir();
    let _ = std::fs::remove_dir_all(&dir);
    cache_dir();
}

/// Drops one track's cached lookups (including "not found"), so the next play asks again.
pub fn forget(meta: &TrackMeta) {
    let dir = cache_dir();
    if let Some(k) = lyrics_key(meta) {
        let _ = std::fs::remove_file(dir.join("lyrics").join(k));
    }
    if let Some(k) = cover_key(meta) {
        let _ = std::fs::remove_file(dir.join("covers").join(&k));
        let _ = std::fs::remove_file(dir.join("covers").join(format!("{k}.url")));
    }
}

/// The service couldn't be reached (offline, timeout, rate-limited, server error). Unlike a
/// definite "not found", this must never be cached, or the track would stay bare forever.
struct Unreachable;

/// `Ok(Some)` found, `Ok(None)` definitely not there, `Err` try again another time.
type Lookup<T> = Result<Option<T>, Unreachable>;

/// FNV-1a, so cache file names stay stable across builds.
fn key(parts: &[&str]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for p in parts {
        for b in p.trim().to_lowercase().bytes().chain([0u8]) {
            h ^= b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    format!("{h:016x}")
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(5))
        .timeout(Duration::from_secs(12))
        .user_agent(USER_AGENT)
        .build()
}

fn decode_cover(bytes: &[u8]) -> Option<egui::ColorImage> {
    let img = image::load_from_memory(bytes).ok()?;
    // Covers can be 3000px; nothing here draws them larger than ~512.
    let img = if img.width() > 512 || img.height() > 512 {
        img.thumbnail(512, 512)
    } else {
        img
    };
    let rgba = img.to_rgba8();
    Some(egui::ColorImage::from_rgba_unmultiplied(
        [rgba.width() as usize, rgba.height() as usize],
        rgba.as_raw(),
    ))
}

/// Runs on a worker thread.
pub fn resolve(path: &Path, meta: &TrackMeta, allow_online: bool) -> Extras {
    let lyrics = meta::embedded_lyrics(path)
        .map(|l| (l, Origin::Embedded))
        .or_else(|| meta::sidecar_lyrics(path).map(|l| (l, Origin::Local)))
        .or_else(|| cached_or_fetch("lyrics", &lyrics_key(meta), allow_online, || fetch_lyrics(meta))
            .and_then(|(b, o)| String::from_utf8(b).ok().map(|s| (s, o))));

    let ck = cover_key(meta);
    let mut cover_url = None;
    let cover = meta::embedded_cover(path)
        .and_then(|b| decode_cover(&b))
        .map(|c| (c, Origin::Embedded))
        .or_else(|| meta::folder_cover(path).and_then(|b| decode_cover(&b)).map(|c| (c, Origin::Local)))
        .or_else(|| {
            cached_or_fetch("covers", &ck, allow_online, || fetch_cover(meta, &mut cover_url))
                .and_then(|(b, o)| decode_cover(&b).map(|c| (c, o)))
        });
    if matches!(cover, Some((_, Origin::Online | Origin::Cache))) {
        if let Some(k) = &ck {
            let url_file = cache_dir().join("covers").join(format!("{k}.url"));
            match &cover_url {
                Some(u) => {
                    let _ = std::fs::write(&url_file, u);
                }
                None => cover_url = std::fs::read_to_string(&url_file).ok(),
            }
        }
    }

    Extras { path: path.to_path_buf(), cover, lyrics, cover_url, art_file: None }
}

/// Names for a CD from the disc cache (no network).
pub fn cached_disc(disc_id: &str) -> Option<crate::cdda::DiscInfo> {
    if disc_id.is_empty() {
        return None;
    }
    let bytes = std::fs::read(cache_dir().join("discs").join(disc_id)).ok()?;
    if bytes == MISS {
        return None;
    }
    crate::cdda::parse_disc_reply(&serde_json::from_slice(&bytes).ok()?, disc_id)
}

/// Looks a CD up on MusicBrainz by disc ID (falling back to a fuzzy match on its track layout)
/// and caches the reply. True when new names were fetched, so the playlist should refresh.
pub fn lookup_disc(toc: &crate::cdda::Toc, allow_online: bool) -> bool {
    let id = toc.disc_id();
    if id.is_empty() {
        return false;
    }
    let key = Some(id.clone());
    let fetched = cached_or_fetch("discs", &key, allow_online, || {
        let url = format!("https://musicbrainz.org/ws/2/discid/{id}");
        let reply = get_json(&agent(), &url, &[("toc", &toc.mb_toc()), ("inc", "recordings artist-credits"), ("fmt", "json")])?;
        Ok(reply.filter(|v| crate::cdda::parse_disc_reply(v, &id).is_some()).map(|v| v.to_string().into_bytes()))
    });
    matches!(fetched, Some((_, Origin::Online)))
}

fn lyrics_key(meta: &TrackMeta) -> Option<String> {
    (!meta.artist.is_empty() && !meta.title.is_empty()).then(|| key(&[&meta.artist, &meta.title]))
}

fn cover_key(meta: &TrackMeta) -> Option<String> {
    if meta.artist.is_empty() {
        return None;
    }
    let what = if meta.album.is_empty() { &meta.title } else { &meta.album };
    (!what.is_empty()).then(|| key(&[&meta.artist, what]))
}

fn cached_or_fetch(
    kind: &str,
    key: &Option<String>,
    allow_online: bool,
    fetch: impl FnOnce() -> Lookup<Vec<u8>>,
) -> Option<(Vec<u8>, Origin)> {
    let key = key.as_ref()?;
    let file = cache_dir().join(kind).join(key);
    if let Ok(bytes) = std::fs::read(&file) {
        return (bytes != MISS).then_some((bytes, Origin::Cache));
    }
    if !allow_online {
        return None;
    }
    match fetch() {
        Ok(Some(bytes)) => {
            let _ = std::fs::write(&file, &bytes);
            Some((bytes, Origin::Online))
        }
        Ok(None) => {
            let _ = std::fs::write(&file, MISS);
            None
        }
        Err(Unreachable) => None,
    }
}

fn get(agent: &ureq::Agent, url: &str, query: &[(&str, &str)]) -> Lookup<ureq::Response> {
    let mut req = agent.get(url);
    for (k, v) in query {
        req = req.query(k, v);
    }
    match req.call() {
        Ok(resp) => Ok(Some(resp)),
        // The service answered: there's nothing there.
        Err(ureq::Error::Status(400 | 404 | 410, _)) => Ok(None),
        // Offline, timed out, rate-limited (429) or a server error: ask again next time.
        Err(_) => Err(Unreachable),
    }
}

fn get_json(agent: &ureq::Agent, url: &str, query: &[(&str, &str)]) -> Lookup<Value> {
    match get(agent, url, query)? {
        Some(resp) => resp.into_json().map(Some).map_err(|_| Unreachable),
        None => Ok(None),
    }
}

/// Downloads a URL the user explicitly asked for (e.g. an AutoEq profile).
pub fn download(url: &str) -> Result<Vec<u8>, String> {
    match get_bytes(&agent(), url) {
        Ok(Some(bytes)) => Ok(bytes),
        Ok(None) => Err("not found on the server".into()),
        Err(Unreachable) => Err("couldn't reach the server (offline?)".into()),
    }
}

fn get_bytes(agent: &ureq::Agent, url: &str) -> Lookup<Vec<u8>> {
    let Some(resp) = get(agent, url, &[])? else { return Ok(None) };
    let mut buf = Vec::new();
    resp.into_reader().take(20 * 1024 * 1024).read_to_end(&mut buf).map_err(|_| Unreachable)?;
    Ok((!buf.is_empty()).then_some(buf))
}

fn lyrics_from(v: &Value) -> Option<String> {
    ["syncedLyrics", "plainLyrics"]
        .iter()
        .find_map(|k| v.get(*k).and_then(Value::as_str).filter(|s| !s.trim().is_empty()))
        .map(str::to_string)
}

fn fetch_lyrics(meta: &TrackMeta) -> Lookup<Vec<u8>> {
    let agent = agent();
    let dur = meta.duration.map(|d| format!("{}", d.round() as u64)).unwrap_or_default();
    let mut q = vec![("artist_name", meta.artist.as_str()), ("track_name", meta.title.as_str())];
    if !meta.album.is_empty() {
        q.push(("album_name", meta.album.as_str()));
    }
    if !dur.is_empty() {
        q.push(("duration", dur.as_str()));
    }
    if let Some(l) = get_json(&agent, "https://lrclib.net/api/get", &q)?.as_ref().and_then(lyrics_from) {
        return Ok(Some(l.into_bytes()));
    }
    // Fuzzy fallback: album names and durations often disagree between releases.
    let Some(results) = get_json(
        &agent,
        "https://lrclib.net/api/search",
        &[("artist_name", &meta.artist), ("track_name", &meta.title)],
    )?
    else {
        return Ok(None);
    };
    let Some(arr) = results.as_array() else { return Ok(None) };
    let best = arr
        .iter()
        .filter(|r| lyrics_from(r).is_some())
        .min_by_key(|r| {
            let d = r.get("duration").and_then(Value::as_f64).unwrap_or(0.0);
            let synced = r.get("syncedLyrics").and_then(Value::as_str).is_some();
            ((d - meta.duration.unwrap_or(d)).abs() as i64) * 2 + if synced { 0 } else { 1 }
        });
    Ok(best.and_then(lyrics_from).map(String::into_bytes))
}

fn fetch_cover(meta: &TrackMeta, url_out: &mut Option<String>) -> Lookup<Vec<u8>> {
    let agent = agent();
    let (entity, term) = if meta.album.is_empty() {
        ("song", format!("{} {}", meta.artist, meta.title))
    } else {
        ("album", format!("{} {}", meta.artist, meta.album))
    };
    let itunes = get_json(
        &agent,
        "https://itunes.apple.com/search",
        &[("term", &term), ("entity", entity), ("limit", "5"), ("media", "music")],
    )?;
    let artist_lc = meta.artist.to_lowercase();
    if let Some(url) = itunes.as_ref().and_then(|v| v.get("results")?.as_array().cloned()).and_then(|rs| {
        rs.iter()
            .find(|r| {
                r.get("artistName")
                    .and_then(Value::as_str)
                    .is_some_and(|a| a.to_lowercase().contains(&artist_lc) || artist_lc.contains(&a.to_lowercase()))
            })
            .and_then(|r| r.get("artworkUrl100")?.as_str().map(str::to_string))
    }) {
        let big = url.replace("100x100bb", "600x600bb");
        if let Some(b) = get_bytes(&agent, &big)? {
            *url_out = Some(big);
            return Ok(Some(b));
        }
    }

    let release = if meta.album.is_empty() { &meta.title } else { &meta.album };
    let Some(mb) = get_json(
        &agent,
        "https://musicbrainz.org/ws/2/release/",
        &[
            ("query", &format!("release:\"{}\" AND artist:\"{}\"", release.replace('"', ""), meta.artist.replace('"', ""))),
            ("fmt", "json"),
            ("limit", "3"),
        ],
    )?
    else {
        return Ok(None);
    };
    let Some(releases) = mb.get("releases").and_then(Value::as_array) else { return Ok(None) };
    for rel in releases {
        let Some(id) = rel.get("id").and_then(Value::as_str) else { continue };
        let url = format!("https://coverartarchive.org/release/{id}/front-500");
        // A 404 here just means this release has no art; try the next one.
        if let Some(b) = get_bytes(&agent, &url)? {
            *url_out = Some(url);
            return Ok(Some(b));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(artist: &str, title: &str, album: &str, dur: f64) -> TrackMeta {
        TrackMeta { artist: artist.into(), title: title.into(), album: album.into(), duration: Some(dur), ..Default::default() }
    }

    #[test]
    fn cache_keys_ignore_case_and_whitespace() {
        assert_eq!(key(&["Daft Punk ", "One More Time"]), key(&["daft punk", "one more time"]));
        assert_ne!(key(&["ab", "c"]), key(&["a", "bc"]));
    }

    #[test]
    fn unreachable_lookups_are_not_cached() {
        let key = Some(format!("test-unreachable-{}", std::process::id()));
        let file = cache_dir().join("lyrics").join(key.as_ref().unwrap());
        assert!(cached_or_fetch("lyrics", &key, true, || Err(Unreachable)).is_none());
        assert!(!file.exists(), "a network failure was cached as a permanent miss");
        assert!(cached_or_fetch("lyrics", &key, true, || Ok(None)).is_none());
        assert_eq!(std::fs::read(&file).unwrap(), MISS);
        let _ = std::fs::remove_file(&file);
    }

    /// Hits the real services: `cargo test -- --ignored`
    #[test]
    #[ignore]
    fn fetches_lyrics_and_cover_online() {
        let m = song("Daft Punk", "One More Time", "Discovery", 320.0);
        let lyr = fetch_lyrics(&m).ok().flatten().expect("lyrics");
        assert!(String::from_utf8(lyr).unwrap().contains("One more time"));
        let mut url = None;
        let cover = fetch_cover(&m, &mut url).ok().flatten().expect("cover");
        assert!(url.is_some_and(|u| u.starts_with("https://")));
        assert!(decode_cover(&cover).is_some());
    }
}
