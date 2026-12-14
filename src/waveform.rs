//! A loudness outline of a whole track for the waveform seek bar: the file is decoded once on
//! a worker thread and reduced to `BINS` peak values (0..1), cached per file.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// Resolution of a stored waveform (the seek bar is never wider than this many bars).
pub const BINS: usize = 1000;
/// Frames folded into one peak while decoding, before the final reduction to BINS.
const BLOCK: usize = 1024;

/// Reduces per-block peaks to exactly `bins` values (max of each span), normalised so the
/// loudest point is 1. Empty input gives no waveform.
pub fn reduce(blocks: &[f32], bins: usize) -> Option<Vec<f32>> {
    if blocks.is_empty() || bins == 0 {
        return None;
    }
    let peaks: Vec<f32> = (0..bins)
        .map(|i| {
            let a = i * blocks.len() / bins;
            let b = ((i + 1) * blocks.len() / bins).max(a + 1).min(blocks.len());
            blocks[a..b].iter().fold(0.0f32, |m, v| m.max(*v))
        })
        .collect();
    let max = peaks.iter().fold(0.0f32, |m, v| m.max(*v));
    if max <= 0.0 {
        return Some(vec![0.0; bins]); // silent track: a flat line
    }
    Some(peaks.iter().map(|p| p / max).collect())
}

/// Decodes `path` and returns its waveform, or None (CD track, unreadable, or `cancel` set).
pub fn compute(path: &Path, cancel: &AtomicBool) -> Option<Vec<f32>> {
    // Reading a whole CD track just to draw it would fight with playback for the drive.
    if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("cda")) {
        return None;
    }
    let (mut backend, first, channels, ..) = crate::audio::open_backend(path, 0.0).ok()?;
    let ch = channels.max(1) as usize;
    let mut blocks = Vec::new();
    let (mut peak, mut frames) = (0.0f32, 0usize);
    let mut chunk = first;
    loop {
        for frame in chunk.chunks(ch) {
            peak = frame.iter().fold(peak, |m, s| m.max(s.abs()));
            frames += 1;
            if frames == BLOCK {
                blocks.push(peak);
                peak = 0.0;
                frames = 0;
            }
        }
        if cancel.load(Ordering::Relaxed) {
            return None; // the user moved on to another track
        }
        match backend.next_chunk() {
            Some(c) => chunk = c,
            None => break,
        }
    }
    if frames > 0 {
        blocks.push(peak);
    }
    reduce(&blocks, BINS)
}

/// Cache key for anything worked out from a file's audio: the path plus size and modification
/// time, so an edited file is recomputed.
pub fn file_key(path: &Path) -> Option<String> {
    // (a CUE track: its album file's details, plus the track number in `path`)
    let meta = std::fs::metadata(crate::cue::real_file(path)).ok()?;
    let modified = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in path.to_string_lossy().bytes().chain(meta.len().to_le_bytes()).chain(modified.to_le_bytes()) {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    Some(format!("{h:016x}"))
}

fn cache_file(path: &Path) -> Option<std::path::PathBuf> {
    let key = file_key(path)?;
    let dir = crate::online::cache_dir().join("waveforms");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join(key))
}

/// The cached waveform if there is one, otherwise computes and caches it.
pub fn load(path: &Path, cancel: &AtomicBool) -> Option<Vec<f32>> {
    let file = cache_file(path);
    if let Some(bytes) = file.as_ref().and_then(|f| std::fs::read(f).ok()).filter(|b| b.len() == BINS) {
        return Some(bytes.iter().map(|b| *b as f32 / 255.0).collect());
    }
    let wave = compute(path, cancel)?;
    if let Some(f) = file {
        let _ = std::fs::write(f, wave.iter().map(|v| (v * 255.0).round() as u8).collect::<Vec<u8>>());
    }
    Some(wave)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reduces_to_bins_and_normalises() {
        let blocks: Vec<f32> = (0..10_000).map(|i| if i >= 5_000 { 0.5 } else { 0.1 }).collect();
        let w = reduce(&blocks, 100).unwrap();
        assert_eq!(w.len(), 100);
        assert!((w[99] - 1.0).abs() < 1e-6, "loudest part normalised to 1");
        assert!((w[0] - 0.2).abs() < 1e-6, "quiet first half keeps its relative level");
        assert_eq!(reduce(&[], 100), None);
        assert_eq!(reduce(&[0.0; 50], 10), Some(vec![0.0; 10]), "silence stays flat");
        // fewer blocks than bins still fills every bin
        assert_eq!(reduce(&[0.3, 0.6], 8).unwrap().len(), 8);
    }

    #[test]
    fn keeps_short_peaks() {
        // a single loud click among 99 999 quiet blocks must survive the reduction
        let mut blocks = vec![0.05f32; 100_000];
        blocks[73_500] = 1.0;
        let w = reduce(&blocks, BINS).unwrap();
        assert_eq!(w.iter().filter(|v| **v == 1.0).count(), 1);
        assert_eq!(w.iter().position(|v| *v == 1.0), Some(735));
    }
}
