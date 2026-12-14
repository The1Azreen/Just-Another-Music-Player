//! `.m3u` / `.m3u8` playlist files: reading other players' playlists and saving JAMP's own.

use std::path::{Path, PathBuf};

use crate::meta::TrackMeta;

/// Tracks a playlist file lists, and how many of them don't exist on this machine.
pub struct Loaded {
    pub tracks: Vec<PathBuf>,
    pub missing: usize,
}

/// Reads an `.m3u` / `.m3u8`. Accepts UTF-8 (with or without a BOM) and falls back to Windows'
/// legacy encoding for old `.m3u` files; handles CRLF/LF, relative paths, `#` comments and
/// `file:///` URLs.
pub fn read(path: &Path, is_audio: impl Fn(&Path) -> bool) -> Loaded {
    let Ok(bytes) = std::fs::read(path) else { return Loaded { tracks: Vec::new(), missing: 0 } };
    let text = decode(&bytes);
    let base = path.parent().unwrap_or(Path::new("."));
    let mut out = Loaded { tracks: Vec::new(), missing: 0 };
    for entry in entries(&text) {
        let full = if entry.is_absolute() { entry } else { base.join(entry) };
        if !is_audio(&full) {
            continue;
        }
        if full.exists() {
            out.tracks.push(full);
        } else {
            out.missing += 1;
        }
    }
    out
}

fn decode(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        // Not UTF-8: an old .m3u in Windows-1252 / Latin-1. Latin-1 maps every byte, which is
        // right for the accented letters such files usually contain.
        Err(_) => bytes.iter().map(|&b| b as char).collect(),
    }
}

/// The track lines of a playlist, as paths (not yet resolved against the playlist's folder).
fn entries(text: &str) -> Vec<PathBuf> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| match l.strip_prefix("file://") {
            // file:///C:/Music/a%20b.flac  or  file:///home/me/a.flac
            Some(rest) => {
                let rest = percent_decode(rest);
                let windows_drive = rest.len() > 2 && rest.as_bytes()[0] == b'/' && rest.as_bytes()[2] == b':';
                PathBuf::from(if windows_drive { rest[1..].to_string() } else { rest })
            }
            None => PathBuf::from(l),
        })
        .collect()
}

fn percent_decode(s: &str) -> String {
    let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(hi << 4 | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Writes an extended `.m3u8` (UTF-8). Tracks inside the playlist's folder are stored relative
/// to it, so a music folder can move (or go to another PC) together with its playlist.
pub fn write(path: &Path, tracks: &[(PathBuf, Option<&TrackMeta>)]) -> std::io::Result<()> {
    let base = path.parent().unwrap_or(Path::new(""));
    let mut text = String::from("#EXTM3U\n");
    for (track, meta) in tracks {
        if let Some(m) = meta {
            let secs = m.duration.map(|d| d.round() as i64).unwrap_or(-1);
            let name = m.display_title().replace(['\r', '\n'], " ");
            text.push_str(&format!("#EXTINF:{secs},{name}\n"));
        }
        let shown = match track.strip_prefix(base) {
            Ok(rel) if !base.as_os_str().is_empty() => rel.to_path_buf(),
            _ => track.clone(),
        };
        text.push_str(&shown.to_string_lossy());
        text.push('\n');
    }
    std::fs::write(path, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("jamp-pl-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("sub")).unwrap();
        d
    }

    fn audio(p: &Path) -> bool {
        p.extension().is_some_and(|e| e == "flac" || e == "mp3")
    }

    #[test]
    fn reads_relative_absolute_urls_and_reports_missing() {
        let d = tmp_dir("read");
        for f in ["a.flac", "sub/b c.mp3", "z.flac"] {
            std::fs::write(d.join(f), b"x").unwrap();
        }
        let abs = d.join("z.flac");
        let url = format!("file:///{}", d.join("sub").join("b c.mp3").to_string_lossy().replace('\\', "/").replace(' ', "%20"));
        let text = format!(
            "\u{FEFF}#EXTM3U\r\n#EXTINF:10,Someone - A\r\na.flac\r\n\r\n{url}\r\n{}\r\nnot-here.flac\r\nnotes.txt\r\n",
            abs.display()
        );
        let pl = d.join("list.m3u8");
        std::fs::write(&pl, text).unwrap();
        let got = read(&pl, audio);
        let names: Vec<String> = got.tracks.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["a.flac", "b c.mp3", "z.flac"], "BOM, CRLF, file:// with %20 and absolute paths");
        assert_eq!(got.missing, 1, "not-here.flac counted; the .txt line isn't audio");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn legacy_encoding_still_loads() {
        let d = tmp_dir("latin1");
        std::fs::write(d.join("Café.flac"), b"x").unwrap();
        // "Café.flac" with é as the single Windows-1252 byte 0xE9 (invalid UTF-8)
        let pl = d.join("old.m3u");
        std::fs::write(&pl, b"Caf\xE9.flac\n").unwrap();
        assert_eq!(read(&pl, audio).tracks.len(), 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn saved_playlists_load_back_and_use_relative_paths() {
        let d = tmp_dir("roundtrip");
        let inside = d.join("sub").join("song.flac");
        let elsewhere = tmp_dir("elsewhere").join("far.mp3");
        std::fs::write(&inside, b"x").unwrap();
        std::fs::write(&elsewhere, b"x").unwrap();
        let meta = TrackMeta { title: "Song".into(), artist: "Band".into(), duration: Some(201.4), ..Default::default() };
        let pl = d.join("mine.m3u8");
        write(&pl, &[(inside.clone(), Some(&meta)), (elsewhere.clone(), None)]).unwrap();

        let text = std::fs::read_to_string(&pl).unwrap();
        assert!(text.starts_with("#EXTM3U\n#EXTINF:201,Band - Song\n"));
        let rel = Path::new("sub").join("song.flac");
        assert!(text.lines().any(|l| Path::new(l) == rel), "inside the folder -> relative");
        assert!(text.lines().any(|l| Path::new(l) == elsewhere), "outside -> absolute");

        assert_eq!(read(&pl, audio).tracks, vec![inside, elsewhere], "loads back in order");
        let _ = std::fs::remove_dir_all(&d);
    }
}
