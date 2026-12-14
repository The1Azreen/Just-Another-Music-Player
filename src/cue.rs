//! CUE sheets: an album ripped as one big file (`Album.flac` + `Album.cue`) plays as separate
//! tracks.
//!
//! Each CUE track becomes a virtual playlist entry, `Album.cue|03`. (`|` can't appear in a
//! Windows file name, so it never collides with a real file.) Decoding, tags, the waveform and
//! loudness scans resolve it to a time range of the real audio file.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use crate::meta::TrackMeta;
use crate::replaygain::{parse_gain, parse_peak};

const SEP: char = '|';

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Sheet {
    pub title: String,
    pub performer: String,
    pub date: Option<u32>,
    pub album_gain: Option<f32>,
    pub album_peak: Option<f32>,
    pub tracks: Vec<Track>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Track {
    pub number: u32,
    /// The audio file it's in (resolved; may not exist).
    pub file: PathBuf,
    pub title: String,
    pub performer: String,
    /// INDEX 01, seconds into `file`.
    pub start: f64,
    /// Where the next track in the same file starts; None = to the end of the file.
    pub end: Option<f64>,
    pub gain: Option<f32>,
    pub peak: Option<f32>,
}

/// `TITLE "Some Name"` → `Some Name`; unquoted values are taken as they are.
fn value(rest: &str) -> String {
    let rest = rest.trim();
    match rest.strip_prefix('"') {
        Some(inner) => inner.rsplit_once('"').map_or(inner, |(v, _)| v).to_string(),
        None => rest.to_string(),
    }
}

/// `mm:ss:ff` (75 frames a second) → seconds.
fn time(s: &str) -> Option<f64> {
    let mut parts = s.trim().split(':').map(|p| p.parse::<u32>().ok());
    let (m, sec, f) = (parts.next()??, parts.next()??, parts.next()??);
    (sec < 60 && f < 75).then(|| m as f64 * 60.0 + sec as f64 + f as f64 / 75.0)
}

/// Finds the audio file a FILE line names. Rips often get converted after the CUE was written
/// (`Album.wav` → `Album.flac`), so the same name with another audio extension also counts.
fn find_audio(dir: &Path, name: &str) -> PathBuf {
    let named = dir.join(name.replace('\\', "/"));
    if named.is_file() {
        return named;
    }
    for ext in crate::audio::AUDIO_EXTENSIONS {
        let other = named.with_extension(ext);
        if other.is_file() {
            return other;
        }
    }
    named
}

/// Parses a CUE sheet; FILE names are resolved against `dir`. Data tracks are left out.
pub fn parse(text: &str, dir: &Path) -> Sheet {
    let mut sheet = Sheet::default();
    let mut file: Option<PathBuf> = None;
    // (track, is audio)
    let mut current: Option<(Track, bool)> = None;
    let mut tracks = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        let (cmd, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        match cmd.to_ascii_uppercase().as_str() {
            "FILE" => {
                // FILE "name with spaces.flac" WAVE — the type comes after the (quoted) name
                let rest = rest.trim();
                let name = match rest.strip_prefix('"') {
                    Some(inner) => inner.split_once('"').map_or(inner, |(n, _)| n).to_string(),
                    None => rest.rsplit_once(char::is_whitespace).map_or(rest, |(n, _)| n).to_string(),
                };
                file = Some(find_audio(dir, &name));
            }
            "TRACK" => {
                if let Some(t) = current.take() {
                    tracks.push(t);
                }
                let mut words = rest.split_whitespace();
                let number = words.next().and_then(|n| n.parse().ok()).unwrap_or(tracks.len() as u32 + 1);
                let audio = words.next().is_none_or(|kind| kind.eq_ignore_ascii_case("AUDIO"));
                let track = Track { number, file: file.clone().unwrap_or_default(), ..Default::default() };
                current = Some((track, audio));
            }
            "TITLE" => match &mut current {
                Some((t, _)) => t.title = value(rest),
                None => sheet.title = value(rest),
            },
            "PERFORMER" => match &mut current {
                Some((t, _)) => t.performer = value(rest),
                None => sheet.performer = value(rest),
            },
            "INDEX" => {
                let mut words = rest.split_whitespace();
                if let (Some("01"), Some(at), Some((t, _))) = (words.next(), words.next().and_then(time), current.as_mut()) {
                    t.start = at;
                }
            }
            "REM" => {
                let (key, val) = rest.trim().split_once(char::is_whitespace).unwrap_or((rest.trim(), ""));
                let val = value(val);
                let track = current.as_mut().map(|(t, _)| t);
                match (key.to_ascii_uppercase().as_str(), track) {
                    ("DATE", None) => sheet.date = val.get(..4).and_then(|y| y.parse().ok()),
                    ("REPLAYGAIN_ALBUM_GAIN", _) => sheet.album_gain = parse_gain(&val),
                    ("REPLAYGAIN_ALBUM_PEAK", _) => sheet.album_peak = parse_peak(&val),
                    ("REPLAYGAIN_TRACK_GAIN", Some(t)) => t.gain = parse_gain(&val),
                    ("REPLAYGAIN_TRACK_PEAK", Some(t)) => t.peak = parse_peak(&val),
                    _ => {}
                }
            }
            _ => {}
        }
    }
    if let Some(t) = current.take() {
        tracks.push(t);
    }
    // A track runs until the next one starts, if that's in the same file (any pregap belongs
    // to the track before it, as players usually do it).
    for i in 0..tracks.len() {
        if let Some((next, _)) = tracks.get(i + 1).filter(|(n, _)| n.file == tracks[i].0.file) {
            let start = next.start;
            tracks[i].0.end = Some(start).filter(|e| *e > tracks[i].0.start);
        }
    }
    sheet.tracks = tracks.into_iter().filter(|(t, audio)| *audio && !t.file.as_os_str().is_empty()).map(|(t, _)| t).collect();
    sheet
}

/// Text in UTF-8 / UTF-16, or else a legacy code page (Shift-JIS is common for Japanese rips).
pub fn decode_text(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(b"\xEF\xBB\xBF") {
        return String::from_utf8_lossy(rest).into_owned();
    }
    if let Some(rest) = bytes.strip_prefix(b"\xFF\xFE") {
        let units: Vec<u16> = rest.chunks(2).filter(|c| c.len() == 2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        return String::from_utf16_lossy(&units);
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    #[cfg(windows)]
    {
        // Shift-JIS when it decodes cleanly into mostly Japanese text, else the system code
        // page if the bytes are valid in it, else Latin-1 (old Western playlists).
        if let Some(s) = code_page(bytes, 932).filter(|s| looks_japanese(s)) {
            return s;
        }
        if let Some(s) = code_page(bytes, 0) {
            return s;
        }
    }
    bytes.iter().map(|&b| b as char).collect() // Latin-1
}

#[cfg(windows)]
fn code_page(bytes: &[u8], cp: u32) -> Option<String> {
    use windows::Win32::Globalization::{MultiByteToWideChar, MB_ERR_INVALID_CHARS};
    let flags = MB_ERR_INVALID_CHARS; // fail rather than guess
    let len = unsafe { MultiByteToWideChar(cp, flags, bytes, None) };
    if len <= 0 {
        return None;
    }
    let mut wide = vec![0u16; len as usize];
    let n = unsafe { MultiByteToWideChar(cp, flags, bytes, Some(&mut wide)) };
    (n > 0).then(|| String::from_utf16_lossy(&wide[..n as usize]))
}

#[cfg(windows)]
fn looks_japanese(s: &str) -> bool {
    let non_ascii: Vec<char> = s.chars().filter(|c| !c.is_ascii()).collect();
    let japanese = non_ascii
        .iter()
        .filter(|c| matches!(**c as u32, 0x3000..=0x30FF | 0x4E00..=0x9FFF | 0xFF00..=0xFFEF))
        .count();
    !non_ascii.is_empty() && japanese * 10 >= non_ascii.len() * 8
}

// ---------------------------------------------------------------------------------------------
// Virtual tracks

pub fn virtual_path(cue: &Path, number: u32) -> PathBuf {
    let mut s = cue.as_os_str().to_owned();
    s.push(format!("{SEP}{number:02}"));
    PathBuf::from(s)
}

/// `Album.cue|03` → (`Album.cue`, 3).
pub fn split(path: &Path) -> Option<(PathBuf, u32)> {
    let s = path.to_str()?;
    let (cue, n) = s.rsplit_once(SEP)?;
    let n = n.parse().ok()?;
    cue.to_ascii_lowercase().ends_with(".cue").then(|| (PathBuf::from(cue), n))
}

pub fn is_virtual(path: &Path) -> bool {
    split(path).is_some()
}

type Cached = (Option<SystemTime>, Arc<Sheet>);

/// Parsed sheets, re-read when the .cue file changes.
pub fn load(cue: &Path) -> Option<Arc<Sheet>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Cached>>> = OnceLock::new();
    let modified = std::fs::metadata(cue).ok()?.modified().ok();
    let cache = CACHE.get_or_init(Default::default);
    if let Some((m, sheet)) = cache.lock().ok()?.get(cue) {
        if *m == modified {
            return Some(sheet.clone());
        }
    }
    let bytes = std::fs::read(cue).ok()?;
    let sheet = Arc::new(parse(&decode_text(&bytes), cue.parent().unwrap_or(Path::new("."))));
    cache.lock().ok()?.insert(cue.to_path_buf(), (modified, sheet.clone()));
    Some(sheet)
}

/// The sheet and track a virtual path points at.
pub fn resolve(path: &Path) -> Option<(Arc<Sheet>, usize)> {
    let (cue, n) = split(path)?;
    let sheet = load(&cue)?;
    let i = sheet.tracks.iter().position(|t| t.number == n)?;
    Some((sheet, i))
}

/// The real file behind a playlist entry: the audio file for a CUE track, else the path itself.
pub fn real_file(path: &Path) -> PathBuf {
    match resolve(path) {
        Some((sheet, i)) => sheet.tracks[i].file.clone(),
        None => path.to_path_buf(),
    }
}

/// Does a playlist entry (real or virtual) still exist?
pub fn exists(path: &Path) -> bool {
    match split(path) {
        Some(_) => resolve(path).is_some_and(|(sheet, i)| sheet.tracks[i].file.is_file()),
        None => path.exists(),
    }
}

/// A sheet's tracks as playlist entries (only those whose audio file is there).
pub fn expand(cue: &Path) -> Vec<PathBuf> {
    let Some(sheet) = load(cue) else { return Vec::new() };
    sheet.tracks.iter().filter(|t| t.file.is_file()).map(|t| virtual_path(cue, t.number)).collect()
}

/// The CUE sheets in a folder that split a file up, each with the audio files it covers. A
/// second sheet for the same files (`Album.cue` and `Album (UTF-8).cue`) is left out.
pub fn sheets_in(dir: &Path) -> Vec<(PathBuf, HashSet<PathBuf>)> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut cues: Vec<PathBuf> =
        rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("cue"))).collect();
    cues.sort();
    let mut covered = HashSet::new();
    let mut out = Vec::new();
    for cue in cues {
        let Some(sheet) = load(&cue) else { continue };
        let files: HashSet<PathBuf> = sheet.tracks.iter().map(|t| t.file.clone()).filter(|f| f.is_file()).collect();
        if files.is_empty() || files.iter().all(|f| covered.contains(f)) {
            continue;
        }
        covered.extend(files.iter().cloned());
        out.push((cue, files));
    }
    out
}

/// Tags for a CUE track: the sheet's titles over the audio file's own properties.
pub fn read_meta(path: &Path) -> Option<TrackMeta> {
    let (sheet, i) = resolve(path)?;
    let t = &sheet.tracks[i];
    let file = crate::meta::read_meta(&t.file);
    let file_rg = file.replaygain;
    let duration = t.end.or(file.duration).map(|end| end - t.start).filter(|d| *d > 0.0);
    let artist = [&t.performer, &sheet.performer, &file.artist].into_iter().find(|s| !s.trim().is_empty()).cloned().unwrap_or_default();
    Some(TrackMeta {
        title: if t.title.is_empty() { format!("Track {:02}", t.number) } else { t.title.clone() },
        artist,
        album: if sheet.title.is_empty() { file.album.clone() } else { sheet.title.clone() },
        year: sheet.date.or(file.year),
        track_no: Some(t.number),
        duration,
        tagged: true,
        replaygain: crate::replaygain::Info {
            track_gain: t.gain,
            track_peak: t.peak,
            // a whole-album file's own "track" gain is really the album's
            album_gain: sheet.album_gain.or(file_rg.album_gain).or(file_rg.track_gain),
            album_peak: sheet.album_peak.or(file_rg.album_peak).or(file_rg.track_peak),
        },
        ..file
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHEET: &str = r#"REM GENRE "J-Pop"
REM DATE 2023-05-01
REM REPLAYGAIN_ALBUM_GAIN -8.50 dB
REM REPLAYGAIN_ALBUM_PEAK 0.988
PERFORMER "Aiobahn feat. KOTOKO"
TITLE "Night Sky FM"
FILE "Night Sky FM.wav" WAVE
  TRACK 01 AUDIO
    TITLE "Neon Skyline"
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    TITLE "Cassette Dreams"
    PERFORMER "Azure Tapes"
    REM REPLAYGAIN_TRACK_GAIN -7.25 dB
    INDEX 00 03:29:70
    INDEX 01 03:31:15
  TRACK 03 MODE1/2352
    INDEX 01 07:00:00
FILE other.flac WAVE
  TRACK 04 AUDIO
    INDEX 01 00:00:00
"#;

    #[test]
    fn parses_sheets() {
        let s = parse(SHEET, Path::new("music"));
        assert_eq!((s.title.as_str(), s.performer.as_str(), s.date), ("Night Sky FM", "Aiobahn feat. KOTOKO", Some(2023)));
        assert_eq!((s.album_gain, s.album_peak), (Some(-8.5), Some(0.988)));
        assert_eq!(s.tracks.len(), 3, "the data track is left out");
        let (a, b, c) = (&s.tracks[0], &s.tracks[1], &s.tracks[2]);
        assert_eq!((a.number, a.title.as_str(), a.start), (1, "Neon Skyline", 0.0));
        assert_eq!(a.end, Some(211.2), "ends where track 2's INDEX 01 is (its pregap stays with track 1)");
        assert_eq!((b.performer.as_str(), b.gain, b.start), ("Azure Tapes", Some(-7.25), 211.2));
        assert_eq!(b.end, Some(420.0), "runs to the data track's start, still in the same file");
        assert_eq!(b.file, Path::new("music").join("Night Sky FM.wav"));
        assert_eq!((c.number, c.end), (4, None), "the last track in a file runs to its end");
        assert_eq!(c.file, Path::new("music").join("other.flac"));
    }

    #[test]
    fn virtual_paths_round_trip() {
        let v = virtual_path(Path::new(r"D:\Music\Album.cue"), 7);
        assert_eq!(v, PathBuf::from(r"D:\Music\Album.cue|07"));
        assert_eq!(split(&v), Some((PathBuf::from(r"D:\Music\Album.cue"), 7)));
        assert_eq!(split(Path::new(r"D:\Music\song.flac")), None);
        assert_eq!(split(Path::new(r"D:\Music\a|b.flac")), None);
        assert_eq!(v.parent(), Some(Path::new(r"D:\Music")), "same folder as the album");
    }

    #[test]
    fn reads_times_and_text() {
        assert_eq!(time("01:02:15"), Some(62.2));
        assert_eq!(time("00:60:00"), None);
        assert_eq!(value(r#""quoted name" trailing"#), "quoted name");
        assert_eq!(decode_text("ÄÖ".as_bytes()), "ÄÖ");
        assert_eq!(decode_text(b"\xEF\xBB\xBFhi"), "hi");
        #[cfg(windows)]
        {
            // "夜空" in Shift-JIS
            assert_eq!(decode_text(b"TITLE \"\x96\xe9\x8b\xf3\""), "TITLE \"夜空\"");
        }
    }
}
