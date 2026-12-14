//! Audio CD playback. CD audio is raw 44.1 kHz / 16-bit stereo PCM, so there's nothing to
//! decode: sectors are read straight from the drive. Windows shows an audio CD's tracks as
//! `Track01.cda` … files (tiny pointers, not audio); JAMP plays those by reading the drive.
//!
//! Disc names come from MusicBrainz via the disc ID, a hash of the CD's track layout.

use std::path::Path;
use std::sync::mpsc::{sync_channel, Receiver, TryRecvError};

use serde_json::Value;

/// One CD sector of audio: 588 stereo frames of 16-bit samples.
pub const SECTOR_BYTES: usize = 2352;
pub const SECTORS_PER_SECOND: u32 = 75;
/// Sectors per drive read (≈ 0.27 s); small enough for every drive's transfer limit.
const SECTORS_PER_READ: u32 = 20;
/// Read-ahead: chunks buffered ahead of playback (≈ 4 s) so a slow drive doesn't skip.
const READ_AHEAD: usize = 16;
/// Gap between the audio session and a data track on enhanced (CD-Extra) discs.
const SESSION_GAP: u32 = 11_400;

// ---------------------------------------------------------------------------------------------
// Table of contents

#[derive(Clone, Debug, PartialEq)]
pub struct TocTrack {
    pub number: u8,
    /// Logical block address of the track start (no 150-sector lead-in).
    pub lba: u32,
    pub audio: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Toc {
    pub first: u8,
    pub last: u8,
    pub tracks: Vec<TocTrack>,
    /// LBA of the lead-out (end of the disc's last session).
    pub leadout: u32,
}

impl Toc {
    /// Start and end (exclusive) LBA of an audio track.
    pub fn track_range(&self, number: u8) -> Option<(u32, u32)> {
        let i = self.tracks.iter().position(|t| t.number == number && t.audio)?;
        let start = self.tracks[i].lba;
        let end = match self.tracks.get(i + 1) {
            Some(next) if next.audio => next.lba,
            // Enhanced CD: the data track sits in a second session after a fixed gap.
            Some(next) => next.lba.saturating_sub(SESSION_GAP),
            None => self.leadout,
        };
        (end > start).then_some((start, end))
    }

    pub fn audio_tracks(&self) -> impl Iterator<Item = &TocTrack> {
        self.tracks.iter().filter(|t| t.audio)
    }

    /// The MusicBrainz disc ID for this CD (audio session only, as MusicBrainz defines it).
    pub fn disc_id(&self) -> String {
        let audio: Vec<&TocTrack> = self.audio_tracks().collect();
        let (first, last) = match (audio.first(), audio.last()) {
            (Some(f), Some(l)) => (f.number, l.number),
            _ => return String::new(),
        };
        // A data track after the audio ends the audio session early.
        let leadout = match self.tracks.iter().find(|t| !t.audio && t.number > last) {
            Some(data) => data.lba.saturating_sub(SESSION_GAP),
            None => self.leadout,
        };
        let offsets: Vec<u32> = audio.iter().map(|t| t.lba + 150).collect();
        disc_id(first, last, leadout + 150, &offsets)
    }

    /// TOC string for MusicBrainz fuzzy lookups: "first last leadout offset1 offset2 …".
    pub fn mb_toc(&self) -> String {
        let audio: Vec<&TocTrack> = self.audio_tracks().collect();
        let (Some(f), Some(l)) = (audio.first(), audio.last()) else { return String::new() };
        let leadout = match self.tracks.iter().find(|t| !t.audio && t.number > l.number) {
            Some(data) => data.lba.saturating_sub(SESSION_GAP),
            None => self.leadout,
        };
        let mut parts = vec![f.number.to_string(), l.number.to_string(), (leadout + 150).to_string()];
        parts.extend(audio.iter().map(|t| (t.lba + 150).to_string()));
        parts.join("+")
    }
}

/// MusicBrainz disc ID: SHA-1 over upper-case hex of the first/last track numbers, the lead-out
/// and 99 track offsets (all including the 150-sector lead-in; missing tracks are 0), encoded
/// in base64 with `.`, `_`, `-` in place of `+`, `/`, `=`.
pub fn disc_id(first: u8, last: u8, leadout: u32, offsets: &[u32]) -> String {
    let mut text = format!("{first:02X}{last:02X}{leadout:08X}");
    for i in 0..99 {
        text.push_str(&format!("{:08X}", offsets.get(i).copied().unwrap_or(0)));
    }
    let digest = sha1_smol::Sha1::from(text.as_bytes()).digest().bytes();
    base64_mb(&digest)
}

fn base64_mb(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789._";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('-');
            }
        }
    }
    out
}

/// Parses the drive's CDROM_TOC structure (as returned by IOCTL_CDROM_READ_TOC, MSF addresses).
pub fn parse_toc(raw: &[u8]) -> Option<Toc> {
    let (first, last) = (*raw.get(2)?, *raw.get(3)?);
    if first == 0 || last < first {
        return None;
    }
    let mut tracks = Vec::new();
    let mut leadout = None;
    for entry in raw.get(4..)?.chunks_exact(8).take((last - first) as usize + 2) {
        let control = entry[1] & 0x0F;
        let number = entry[2];
        let (m, s, f) = (entry[5] as u32, entry[6] as u32, entry[7] as u32);
        let lba = ((m * 60 + s) * 75 + f).checked_sub(150)?;
        if number == 0xAA {
            leadout = Some(lba);
        } else {
            tracks.push(TocTrack { number, lba, audio: control & 0x04 == 0 });
        }
    }
    Some(Toc { first, last, tracks, leadout: leadout? })
}

/// The track number stored in a Windows `TrackNN.cda` file.
pub fn cda_track(bytes: &[u8]) -> Option<u8> {
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"CDDA" {
        return None;
    }
    let track = u16::from_le_bytes([bytes[22], bytes[23]]);
    u8::try_from(track).ok().filter(|t| (1..=99).contains(t))
}

/// The drive letter a `.cda` path lives on.
pub fn drive_letter(path: &Path) -> Option<char> {
    let s = path.to_str()?;
    let c = s.chars().next()?.to_ascii_uppercase();
    (c.is_ascii_alphabetic() && s[1..].starts_with(':')).then_some(c)
}

/// Interleaved little-endian 16-bit PCM to f32.
pub fn pcm_to_f32(bytes: &[u8]) -> Vec<f32> {
    bytes.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0).collect()
}

// ---------------------------------------------------------------------------------------------
// Disc names (MusicBrainz)

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DiscInfo {
    pub album: String,
    pub album_artist: String,
    pub year: Option<u32>,
    /// (title, artist) per track number, 1-based index into the medium.
    pub tracks: Vec<(String, String)>,
}

fn credit(v: &Value) -> String {
    v.as_array()
        .map(|parts| {
            parts
                .iter()
                .map(|p| format!("{}{}", p["name"].as_str().unwrap_or(""), p["joinphrase"].as_str().unwrap_or("")))
                .collect::<String>()
        })
        .unwrap_or_default()
}

/// Picks the release and medium matching `disc_id` from a MusicBrainz /discid reply.
pub fn parse_disc_reply(json: &Value, disc_id: &str) -> Option<DiscInfo> {
    let releases = json["releases"].as_array()?;
    // Prefer the medium that actually lists this disc ID; fall back to the first release.
    let (release, medium) = releases
        .iter()
        .find_map(|r| {
            let m = r["media"].as_array()?.iter().find(|m| {
                m["discs"].as_array().is_some_and(|d| d.iter().any(|d| d["id"].as_str() == Some(disc_id)))
            })?;
            Some((r, m))
        })
        .or_else(|| {
            let r = releases.first()?;
            Some((r, r["media"].as_array()?.first()?))
        })?;
    let album_artist = credit(&release["artist-credit"]);
    let tracks = medium["tracks"]
        .as_array()?
        .iter()
        .map(|t| {
            let title = t["title"].as_str().or(t["recording"]["title"].as_str()).unwrap_or("").to_string();
            let artist = match credit(&t["artist-credit"]) {
                a if a.is_empty() => album_artist.clone(),
                a => a,
            };
            (title, artist)
        })
        .collect();
    Some(DiscInfo {
        album: release["title"].as_str().unwrap_or("").to_string(),
        album_artist,
        year: release["date"].as_str().and_then(|d| d.get(..4)).and_then(|y| y.parse().ok()),
        tracks,
    })
}

// ---------------------------------------------------------------------------------------------
// Reading audio

/// Something sectors can be read from: the real drive, or a fake one in tests.
pub trait SectorSource: Send + 'static {
    fn read(&mut self, lba: u32, count: u32, out: &mut [u8]) -> std::io::Result<()>;
}

/// Feeds playback from a background thread that reads ahead of it.
pub struct CdBackend {
    rx: Receiver<Vec<f32>>,
    padding: bool,
}

/// Filler handed out while the drive catches up: 256 stereo frames (~6 ms).
const FILLER_SAMPLES: usize = 512;

impl crate::audio::Backend for CdBackend {
    /// Never waits on the drive (this runs on the audio thread): while it spins up or falls
    /// behind, playback gets a few milliseconds of silence that doesn't count as played.
    fn next_chunk(&mut self) -> Option<Vec<f32>> {
        match self.rx.try_recv() {
            Ok(chunk) => {
                self.padding = false;
                Some(chunk)
            }
            Err(TryRecvError::Empty) => {
                self.padding = true;
                Some(vec![0.0; FILLER_SAMPLES])
            }
            Err(TryRecvError::Disconnected) => None,
        }
    }

    fn is_padding(&self) -> bool {
        self.padding
    }
}

/// Starts reading `start..end` (LBAs) on a background thread. A failed read is retried once,
/// then replaced by silence so a scratch is a short dropout rather than the end of the track.
pub fn start_reader(mut src: impl SectorSource, start: u32, end: u32) -> CdBackend {
    let (tx, rx) = sync_channel(READ_AHEAD);
    std::thread::spawn(move || {
        let mut lba = start;
        let mut buf = vec![0u8; SECTORS_PER_READ as usize * SECTOR_BYTES];
        while lba < end {
            let count = SECTORS_PER_READ.min(end - lba);
            let bytes = &mut buf[..count as usize * SECTOR_BYTES];
            if src.read(lba, count, bytes).is_err() && src.read(lba, count, bytes).is_err() {
                bytes.fill(0);
            }
            if tx.send(pcm_to_f32(bytes)).is_err() {
                return; // playback stopped or moved on
            }
            lba += count;
        }
    });
    CdBackend { rx, padding: false }
}

/// Opens a `.cda` track for playback from `start` seconds. Returns the backend, its first chunk
/// and the exact start position (whole sectors).
pub fn open(path: &Path, start: f64) -> Result<(CdBackend, Vec<f32>, f64), String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let track = cda_track(&bytes).ok_or("not a CD track (.cda) file")?;
    let letter = drive_letter(path).ok_or("can't tell which drive the CD is in")?;
    let mut drive = drive::Drive::open(letter)?;
    let toc = drive.read_toc()?;
    let (first, end) = toc.track_range(track).ok_or("that track isn't on the disc in the drive")?;
    let skip = ((start.max(0.0) * SECTORS_PER_SECOND as f64) as u32).min(end - first - 1);
    // Returns at once: the drive may take seconds to spin up, and the reader thread deals with
    // that while playback waits on filler silence (never the window).
    let backend = start_reader(drive, first + skip, end);
    Ok((backend, Vec::new(), skip as f64 / SECTORS_PER_SECOND as f64))
}

/// Track metadata for a `.cda` file: duration from the disc, names from the disc cache.
pub fn read_meta(path: &Path) -> Option<crate::meta::TrackMeta> {
    let track = cda_track(&std::fs::read(path).ok()?)?;
    let toc = drive::Drive::open(drive_letter(path)?).ok()?.read_toc().ok()?;
    let (start, end) = toc.track_range(track)?;
    let mut m = crate::meta::TrackMeta {
        title: format!("Track {track:02}"),
        album: "Audio CD".into(),
        track_no: Some(track as u32),
        duration: Some((end - start) as f64 / SECTORS_PER_SECOND as f64),
        bitrate_kbps: Some(1411),
        sample_rate: Some(44_100),
        channels: Some(2),
        codec: "CD".into(),
        ..Default::default()
    };
    if let Some(info) = crate::online::cached_disc(&toc.disc_id()) {
        let index = toc.audio_tracks().position(|t| t.number == track)?;
        if let Some((title, artist)) = info.tracks.get(index) {
            m.title = title.clone();
            m.artist = artist.clone();
            m.album = info.album.clone();
            m.year = info.year;
            m.tagged = true;
        }
    }
    Some(m)
}

/// Reads a drive's table of contents (for the disc ID lookup).
pub fn read_toc(letter: char) -> Result<Toc, String> {
    drive::Drive::open(letter)?.read_toc()
}

#[cfg(windows)]
mod drive {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, HANDLE};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::IO::DeviceIoControl;

    use super::{parse_toc, SectorSource, Toc, SECTOR_BYTES};

    const IOCTL_CDROM_READ_TOC: u32 = 0x0002_4000;
    const IOCTL_CDROM_RAW_READ: u32 = 0x0002_403E;
    const CDDA: u32 = 2;

    #[repr(C)]
    struct RawReadInfo {
        disk_offset: i64,
        sector_count: u32,
        track_mode: u32,
    }

    pub struct Drive(HANDLE);
    // The handle is only ever used by one thread at a time (moved into the reader).
    unsafe impl Send for Drive {}

    impl Drive {
        pub fn open(letter: char) -> Result<Drive, String> {
            let path = HSTRING::from(format!(r"\\.\{letter}:"));
            let handle = unsafe {
                CreateFileW(&path, GENERIC_READ.0, FILE_SHARE_READ | FILE_SHARE_WRITE, None, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, None)
            }
            .map_err(|e| format!("can't open drive {letter}: ({e})"))?;
            Ok(Drive(handle))
        }

        pub fn read_toc(&mut self) -> Result<Toc, String> {
            let mut raw = [0u8; 804];
            let mut got = 0u32;
            unsafe {
                DeviceIoControl(self.0, IOCTL_CDROM_READ_TOC, None, 0, Some(raw.as_mut_ptr().cast()), raw.len() as u32, Some(&mut got), None)
            }
            .map_err(|e| format!("no readable disc in the drive ({e})"))?;
            let toc = parse_toc(&raw[..got as usize]).ok_or("couldn't read the disc's track list")?;
            if toc.audio_tracks().next().is_none() {
                return Err("the disc in the drive isn't an audio CD".into());
            }
            Ok(toc)
        }
    }

    impl SectorSource for Drive {
        fn read(&mut self, lba: u32, count: u32, out: &mut [u8]) -> std::io::Result<()> {
            let info = RawReadInfo { disk_offset: lba as i64 * 2048, sector_count: count, track_mode: CDDA };
            let mut got = 0u32;
            unsafe {
                DeviceIoControl(
                    self.0,
                    IOCTL_CDROM_RAW_READ,
                    Some((&info as *const RawReadInfo).cast()),
                    std::mem::size_of::<RawReadInfo>() as u32,
                    Some(out.as_mut_ptr().cast()),
                    out.len() as u32,
                    Some(&mut got),
                    None,
                )
            }
            .map_err(|e| std::io::Error::other(e.to_string()))?;
            if (got as usize) < count as usize * SECTOR_BYTES {
                return Err(std::io::Error::other("short read"));
            }
            Ok(())
        }
    }

    impl Drop for Drive {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

#[cfg(not(windows))]
mod drive {
    use super::{SectorSource, Toc};

    pub struct Drive;

    impl Drive {
        pub fn open(_letter: char) -> Result<Drive, String> {
            Err("audio CDs are supported on Windows only".into())
        }

        pub fn read_toc(&mut self) -> Result<Toc, String> {
            Err("audio CDs are supported on Windows only".into())
        }
    }

    impl SectorSource for Drive {
        fn read(&mut self, _: u32, _: u32, _: &mut [u8]) -> std::io::Result<()> {
            Err(std::io::Error::other("unsupported"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disc_ids_match_musicbrainz_examples() {
        // From musicbrainz.org/doc/Disc_ID_Calculation
        assert_eq!(
            disc_id(1, 6, 95462, &[150, 15363, 32314, 46592, 63414, 80489]),
            "49HHV7Eb8UKF3aQiNmu1GR8vKTY-"
        );
        // From the MusicBrainz web service docs (discid lookup example)
        let offsets = [150, 22767, 41887, 58317, 72102, 91375, 104652, 115380, 132165, 143932, 159870, 174597];
        assert_eq!(disc_id(1, 12, 267257, &offsets), "I5l9cCSFccLKFEKS.7wqSZAorPU-");
    }

    /// Builds a CDROM_TOC as the drive returns it (MSF addresses include the 2 s lead-in).
    fn raw_toc(tracks: &[(u8, u32, bool)], leadout: u32) -> Vec<u8> {
        let msf = |lba: u32| {
            let a = lba + 150;
            [0u8, (a / 4500) as u8, (a / 75 % 60) as u8, (a % 75) as u8]
        };
        let mut raw = vec![0, 0, tracks[0].0, tracks.last().unwrap().0];
        for &(n, lba, audio) in tracks.iter().chain([(0xAA, leadout, true)].iter()) {
            raw.extend_from_slice(&[0, if audio { 0x10 } else { 0x14 }, n, 0]);
            raw.extend_from_slice(&msf(lba));
        }
        raw
    }

    #[test]
    fn toc_parses_and_gives_the_disc_id() {
        let raw = raw_toc(&[(1, 0, true), (2, 15213, true), (3, 32164, true), (4, 46442, true), (5, 63264, true), (6, 80339, true)], 95312);
        let toc = parse_toc(&raw).unwrap();
        assert_eq!(toc.tracks.len(), 6);
        assert_eq!(toc.track_range(2), Some((15213, 32164)));
        assert_eq!(toc.track_range(6), Some((80339, 95312)));
        assert_eq!(toc.disc_id(), "49HHV7Eb8UKF3aQiNmu1GR8vKTY-");
        assert_eq!(toc.mb_toc(), "1+6+95462+150+15363+32314+46592+63414+80489");
    }

    #[test]
    fn enhanced_cd_data_track_is_excluded() {
        // two audio tracks, then a data track in a second session
        let raw = raw_toc(&[(1, 0, true), (2, 20000, true), (3, 52000, false)], 90000);
        let toc = parse_toc(&raw).unwrap();
        assert_eq!(toc.track_range(2), Some((20000, 52000 - SESSION_GAP)));
        assert_eq!(toc.track_range(3), None, "data tracks aren't playable");
        assert_eq!(toc.mb_toc(), format!("1+2+{}+150+20150", 52000 - SESSION_GAP + 150));
    }

    #[test]
    fn reads_cda_files() {
        let mut cda = Vec::new();
        cda.extend_from_slice(b"RIFF");
        cda.extend_from_slice(&36u32.to_le_bytes());
        cda.extend_from_slice(b"CDDAfmt ");
        cda.extend_from_slice(&24u32.to_le_bytes());
        cda.extend_from_slice(&1u16.to_le_bytes()); // version
        cda.extend_from_slice(&7u16.to_le_bytes()); // track 7
        cda.resize(44, 0);
        assert_eq!(cda_track(&cda), Some(7));
        assert_eq!(cda_track(b"RIFF....WAVEfmt "), None);
        assert_eq!(drive_letter(Path::new(r"g:\Track07.cda")), Some('G'));
        assert_eq!(pcm_to_f32(&[0x00, 0x40, 0x00, 0xC0]), vec![0.5, -0.5]);
    }

    struct FakeDisc {
        fail_at: Option<u32>,
    }

    impl SectorSource for FakeDisc {
        fn read(&mut self, lba: u32, count: u32, out: &mut [u8]) -> std::io::Result<()> {
            if self.fail_at.is_some_and(|f| (lba..lba + count).contains(&f)) {
                return Err(std::io::Error::other("scratch"));
            }
            // each sample encodes its sector number, so order and coverage can be checked
            for (i, s) in out.chunks_exact_mut(SECTOR_BYTES).enumerate() {
                let v = ((lba + i as u32) as i16).to_le_bytes();
                for pair in s.chunks_exact_mut(2) {
                    pair.copy_from_slice(&v);
                }
            }
            Ok(())
        }
    }

    fn drain(mut b: CdBackend) -> Vec<f32> {
        use crate::audio::Backend;
        let mut out = Vec::new();
        while let Some(c) = b.next_chunk() {
            if !b.is_padding() {
                out.extend(c);
            }
        }
        out
    }

    struct SlowDisc;

    impl SectorSource for SlowDisc {
        fn read(&mut self, lba: u32, count: u32, out: &mut [u8]) -> std::io::Result<()> {
            std::thread::sleep(std::time::Duration::from_millis(300)); // a drive spinning up
            FakeDisc { fail_at: None }.read(lba, count, out)
        }
    }

    #[test]
    fn a_slow_drive_never_blocks_and_filler_is_marked() {
        use crate::audio::Backend;
        let mut b = start_reader(SlowDisc, 0, 20);
        let t = std::time::Instant::now();
        let first = b.next_chunk().unwrap();
        assert!(t.elapsed() < std::time::Duration::from_millis(50), "next_chunk waited on the drive");
        assert!(b.is_padding() && first.iter().all(|s| *s == 0.0), "filler while the drive spins up");
        std::thread::sleep(std::time::Duration::from_millis(500));
        let real = b.next_chunk().unwrap();
        assert!(!b.is_padding() && real.len() == 20 * SECTOR_BYTES / 2, "then the real audio");
    }

    #[test]
    fn reader_covers_the_range_in_order() {
        let samples = drain(start_reader(FakeDisc { fail_at: None }, 100, 145));
        let per_sector = SECTOR_BYTES / 2;
        assert_eq!(samples.len(), 45 * per_sector, "exactly sectors 100..145");
        let sector_of = |i: usize| (samples[i] * 32768.0).round() as u32;
        assert_eq!(sector_of(0), 100);
        assert_eq!(sector_of(samples.len() - 1), 144);
        assert!((0..45).all(|k| sector_of(k * per_sector) == 100 + k as u32));
        assert_eq!(588 * 2, per_sector, "588 stereo frames per sector");
    }

    #[test]
    fn unreadable_sectors_become_silence_not_the_end() {
        let samples = drain(start_reader(FakeDisc { fail_at: Some(125) }, 100, 160));
        let per_sector = SECTOR_BYTES / 2;
        assert_eq!(samples.len(), 60 * per_sector, "the track still plays to the end");
        let sector = |k: usize| (samples[k * per_sector] * 32768.0).round() as u32;
        assert_eq!(sector(20), 0, "the failed read is silent");
        assert_eq!(sector(19), 119);
        assert_eq!(sector(40), 140, "reading continues after the bad spot");
    }

    #[test]
    fn picks_names_for_this_disc() {
        let reply: Value = serde_json::json!({
            "releases": [{
                "title": "Some Album", "date": "1994-03-21",
                "artist-credit": [{"name": "Band", "joinphrase": ""}],
                "media": [
                    {"discs": [{"id": "other-disc"}], "tracks": [{"title": "Wrong"}]},
                    {"discs": [{"id": "THIS-DISC"}], "tracks": [
                        {"title": "Opening", "artist-credit": []},
                        {"title": "Duet", "artist-credit": [{"name": "Band", "joinphrase": " feat. "}, {"name": "Guest", "joinphrase": ""}]}
                    ]}
                ]
            }]
        });
        let info = parse_disc_reply(&reply, "THIS-DISC").unwrap();
        assert_eq!(info.album, "Some Album");
        assert_eq!(info.year, Some(1994));
        assert_eq!(info.tracks[0], ("Opening".to_string(), "Band".to_string()));
        assert_eq!(info.tracks[1].1, "Band feat. Guest");
    }
}

