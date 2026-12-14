//! Loudness scanning for files without ReplayGain tags: EBU R128 / ITU-R BS.1770 integrated
//! loudness, measured on a worker thread and cached per file (the files are never modified).
//!
//! Each scan keeps a histogram of its 400 ms block loudnesses, so an album's loudness can be
//! worked out exactly from its tracks' scans, as if the album had been measured in one go.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};

/// ReplayGain 2.0's reference level: a track measured at -18 LUFS gets 0 dB of gain.
pub const REFERENCE_LUFS: f64 = -18.0;
/// Blocks quieter than this are silence and don't count (the absolute gate).
const ABSOLUTE_GATE: f64 = -70.0;
/// Histogram resolution, in LU.
const BIN: f64 = 0.05;
const BINS: usize = 1600; // -70 .. +10 LUFS

#[derive(Clone, Debug, PartialEq)]
pub struct Loudness {
    /// Integrated loudness, LUFS.
    pub lufs: f64,
    /// Highest sample value (linear, 1.0 = full scale).
    pub peak: f32,
    /// (bin, number of blocks) for every gated-in 400 ms block.
    hist: Vec<(u16, u32)>,
}

impl Loudness {
    /// The ReplayGain gain for this track, in dB.
    pub fn gain_db(&self) -> f32 {
        (REFERENCE_LUFS - self.lufs) as f32
    }

    pub fn info(&self) -> crate::replaygain::Info {
        crate::replaygain::Info { track_gain: Some(self.gain_db()), track_peak: Some(self.peak), ..Default::default() }
    }
}

fn bin_lufs(bin: u16) -> f64 {
    ABSOLUTE_GATE + (bin as f64 + 0.5) * BIN
}

fn energy(lufs: f64) -> f64 {
    10f64.powf((lufs + 0.691) / 10.0)
}

/// BS.1770 gated integrated loudness of a set of blocks.
fn integrated(hist: impl Iterator<Item = (u16, u32)> + Clone) -> Option<f64> {
    let mean = |min: f64| {
        let (sum, n) = hist
            .clone()
            .filter(|(b, _)| bin_lufs(*b) >= min)
            .fold((0.0, 0u64), |(s, n), (b, c)| (s + energy(bin_lufs(b)) * c as f64, n + c as u64));
        (n > 0).then(|| -0.691 + 10.0 * (sum / n as f64).log10())
    };
    let ungated = mean(ABSOLUTE_GATE)?;
    mean(ungated - 10.0) // the relative gate: ignore the quiet passages
}

/// An album's (gain dB, peak), from all of its tracks' scans.
pub fn album(tracks: &[&Loudness]) -> Option<(f32, f32)> {
    let mut merged = vec![0u32; BINS];
    for t in tracks {
        for (b, c) in &t.hist {
            merged[*b as usize] += c;
        }
    }
    let lufs = integrated(merged.iter().enumerate().filter(|(_, c)| **c > 0).map(|(b, c)| (b as u16, *c)))?;
    let peak = tracks.iter().fold(0.0f32, |m, t| m.max(t.peak));
    Some(((REFERENCE_LUFS - lufs) as f32, peak))
}

// ---------------------------------------------------------------------------------------------
// The meter

#[derive(Clone, Copy)]
struct Biquad {
    b: [f64; 3],
    a: [f64; 2],
}

/// BS.1770's K-weighting (a high shelf for the head, then a high-pass), for any sample rate.
fn k_weighting(rate: f64) -> [Biquad; 2] {
    let pi = std::f64::consts::PI;
    let (f0, g, q) = (1681.974450955533, 3.999843853973347, 0.7071752369554196);
    let k = (pi * f0 / rate).tan();
    let vh = 10f64.powf(g / 20.0);
    let vb = vh.powf(0.4996667741545416);
    let a0 = 1.0 + k / q + k * k;
    let shelf = Biquad {
        b: [(vh + vb * k / q + k * k) / a0, 2.0 * (k * k - vh) / a0, (vh - vb * k / q + k * k) / a0],
        a: [2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0],
    };
    let (f0, q) = (38.13547087602444, 0.5003270373238773);
    let k = (pi * f0 / rate).tan();
    let a0 = 1.0 + k / q + k * k;
    let highpass = Biquad { b: [1.0, -2.0, 1.0], a: [2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0] };
    [shelf, highpass]
}

pub struct Meter {
    channels: usize,
    weights: Vec<f64>,
    filters: [Biquad; 2],
    /// per channel, per filter: transposed direct form II memory
    state: Vec<[[f64; 2]; 2]>,
    /// frames per 100 ms step
    step: usize,
    pos: usize,
    acc: f64,
    /// the last four 100 ms energies make one 400 ms block
    steps: [f64; 4],
    seen: usize,
    hist: Vec<u32>,
    peak: f32,
}

impl Meter {
    pub fn new(rate: u32, channels: u16) -> Meter {
        let channels = channels.max(1) as usize;
        let weights = match channels {
            1 => vec![2.0], // mono plays from both speakers: measure it as dual mono
            6 => vec![1.0, 1.0, 1.0, 0.0, 1.41, 1.41], // 5.1: no LFE, surrounds weighted up
            n => vec![1.0; n],
        };
        Meter {
            channels,
            weights,
            filters: k_weighting(rate.max(1) as f64),
            state: vec![[[0.0; 2]; 2]; channels],
            step: (rate as usize / 10).max(1),
            pos: 0,
            acc: 0.0,
            steps: [0.0; 4],
            seen: 0,
            hist: vec![0; BINS],
            peak: 0.0,
        }
    }

    /// Adds interleaved samples.
    pub fn push(&mut self, samples: &[f32]) {
        for frame in samples.chunks_exact(self.channels) {
            for (ch, s) in frame.iter().enumerate() {
                self.peak = self.peak.max(s.abs());
                let mut x = *s as f64;
                for (f, z) in self.filters.iter().zip(self.state[ch].iter_mut()) {
                    let y = f.b[0] * x + z[0];
                    z[0] = f.b[1] * x - f.a[0] * y + z[1];
                    z[1] = f.b[2] * x - f.a[1] * y;
                    x = y;
                }
                self.acc += self.weights[ch] * x * x;
            }
            self.pos += 1;
            if self.pos == self.step {
                self.steps[self.seen % 4] = self.acc / self.step as f64;
                self.seen += 1;
                self.pos = 0;
                self.acc = 0.0;
                if self.seen >= 4 {
                    let block = -0.691 + 10.0 * (self.steps.iter().sum::<f64>() / 4.0).log10();
                    if block >= ABSOLUTE_GATE {
                        let bin = ((block - ABSOLUTE_GATE) / BIN) as usize;
                        self.hist[bin.min(BINS - 1)] += 1;
                    }
                }
            }
        }
    }

    /// None when there's nothing to measure (shorter than 0.4 s, or silent).
    pub fn finish(self) -> Option<Loudness> {
        let hist: Vec<(u16, u32)> = self.hist.iter().enumerate().filter(|(_, c)| **c > 0).map(|(b, c)| (b as u16, *c)).collect();
        let lufs = integrated(hist.iter().copied())?;
        Some(Loudness { lufs, peak: self.peak, hist })
    }
}

/// Decodes `path` and measures it. None if it can't be read, is silent, or `cancel` is set.
pub fn measure(path: &Path, cancel: &AtomicBool) -> Option<Loudness> {
    if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("cda")) {
        return None; // reading a whole CD track would fight playback for the drive
    }
    let (mut backend, first, channels, rate, ..) = crate::audio::open_backend(path, 0.0).ok()?;
    let mut meter = Meter::new(rate, channels);
    let mut chunk = first;
    loop {
        meter.push(&chunk);
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        match backend.next_chunk() {
            Some(c) => chunk = c,
            None => break,
        }
    }
    meter.finish()
}

// ---------------------------------------------------------------------------------------------
// Cache

fn cache_file(path: &Path) -> Option<PathBuf> {
    let key = crate::waveform::file_key(path)?;
    let dir = crate::online::cache_dir().join("loudness");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join(key))
}

fn encode(l: &Option<Loudness>) -> String {
    match l {
        None => "jamp-loudness 1\nnone\n".into(),
        Some(l) => {
            let hist: Vec<String> = l.hist.iter().map(|(b, c)| format!("{b}:{c}")).collect();
            format!("jamp-loudness 1\n{}\n{}\n{}\n", l.lufs, l.peak, hist.join(" "))
        }
    }
}

/// Some(result) for a well-formed cache file (the result itself may be "nothing to measure").
fn decode(text: &str) -> Option<Option<Loudness>> {
    let mut lines = text.lines();
    if lines.next()? != "jamp-loudness 1" {
        return None;
    }
    let first = lines.next()?;
    if first == "none" {
        return Some(None);
    }
    let lufs = first.parse().ok()?;
    let peak = lines.next()?.parse().ok()?;
    let hist = lines
        .next()
        .unwrap_or("")
        .split_whitespace()
        .map(|p| {
            let (b, c) = p.split_once(':')?;
            Some((b.parse::<u16>().ok().filter(|b| (*b as usize) < BINS)?, c.parse().ok()?))
        })
        .collect::<Option<Vec<_>>>()?;
    Some(Some(Loudness { lufs, peak, hist }))
}

/// The cached scan, otherwise measures the file and caches the result. The outer None means
/// it couldn't be scanned (cancelled or unreadable); the inner None, nothing to measure.
pub fn load(path: &Path, cancel: &AtomicBool) -> Option<Option<Loudness>> {
    let file = cache_file(path);
    if let Some(found) = file.as_ref().and_then(|f| std::fs::read_to_string(f).ok()).and_then(|t| decode(&t)) {
        return Some(found);
    }
    if !crate::cue::exists(path) {
        return None;
    }
    let result = measure(path, cancel);
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    if let Some(f) = file {
        let _ = std::fs::write(f, encode(&result));
    }
    Some(result)
}

// ---------------------------------------------------------------------------------------------
// Background scanner

pub type Scanned = (PathBuf, Option<Arc<Loudness>>);

struct Shared {
    queue: Mutex<VecDeque<PathBuf>>,
    wake: Condvar,
    cancel: AtomicBool,
    busy: AtomicUsize,
}

/// One worker thread scanning files in order; urgent requests jump the queue.
pub struct Scanner {
    shared: Arc<Shared>,
    tx: Sender<Scanned>,
    pub rx: Receiver<Scanned>,
    started: bool,
}

impl Scanner {
    pub fn new() -> Scanner {
        let (tx, rx) = channel();
        let shared = Arc::new(Shared { queue: Mutex::new(VecDeque::new()), wake: Condvar::new(), cancel: AtomicBool::new(false), busy: AtomicUsize::new(0) });
        Scanner { shared, tx, rx, started: false }
    }

    pub fn request(&mut self, path: PathBuf, urgent: bool, ctx: &egui::Context) {
        if !self.started {
            self.started = true;
            let (shared, tx, ctx) = (self.shared.clone(), self.tx.clone(), ctx.clone());
            std::thread::spawn(move || loop {
                let path = {
                    let Ok(mut q) = shared.queue.lock() else { return };
                    loop {
                        if let Some(p) = q.pop_front() {
                            break p;
                        }
                        let Ok(g) = shared.wake.wait(q) else { return };
                        q = g;
                    }
                };
                shared.busy.store(1, Ordering::Release);
                shared.cancel.store(false, Ordering::Relaxed);
                if let Some(result) = load(&path, &shared.cancel) {
                    if tx.send((path, result.map(Arc::new))).is_err() {
                        return;
                    }
                    ctx.request_repaint();
                }
                shared.busy.store(0, Ordering::Release);
            });
        }
        if let Ok(mut q) = self.shared.queue.lock() {
            if let Some(i) = q.iter().position(|p| *p == path) {
                if !urgent {
                    return;
                }
                q.remove(i);
            }
            if urgent {
                q.push_front(path);
            } else {
                q.push_back(path);
            }
        }
        self.shared.wake.notify_one();
    }

    /// Drops everything waiting and stops the scan in progress.
    pub fn clear(&self) {
        if let Ok(mut q) = self.shared.queue.lock() {
            q.clear();
        }
        self.shared.cancel.store(true, Ordering::Relaxed);
    }

    /// Files waiting or being scanned.
    pub fn pending(&self) -> usize {
        self.shared.queue.lock().map(|q| q.len()).unwrap_or(0) + self.shared.busy.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(amp_dbfs: f64, freq: f64, rate: u32, secs: f64, channels: usize) -> Vec<f32> {
        let a = 10f64.powf(amp_dbfs / 20.0);
        (0..(rate as f64 * secs) as usize)
            .flat_map(|i| {
                let v = (a * (2.0 * std::f64::consts::PI * freq * i as f64 / rate as f64).sin()) as f32;
                std::iter::repeat_n(v, channels)
            })
            .collect()
    }

    fn lufs(samples: &[f32], rate: u32, channels: u16) -> f64 {
        let mut m = Meter::new(rate, channels);
        m.push(samples);
        m.finish().unwrap().lufs
    }

    #[test]
    fn measures_the_ebu_reference_tone() {
        // EBU Tech 3341 test 1/2: a 1 kHz sine at -23 dBFS in both channels reads -23.0 LUFS
        for rate in [44_100, 48_000, 96_000] {
            for level in [-23.0, -33.0] {
                let got = lufs(&sine(level, 1000.0, rate, 20.0, 2), rate, 2);
                assert!((got - level).abs() < 0.1, "{rate} Hz, {level} dBFS: measured {got:.2} LUFS");
            }
        }
        // mono counts as dual mono
        let mono = lufs(&sine(-23.0, 1000.0, 48_000, 10.0, 1), 48_000, 1);
        assert!((mono + 23.0).abs() < 0.1, "mono measured {mono:.2}");
    }

    #[test]
    fn gates_out_silence_and_quiet_passages() {
        // EBU Tech 3341 test 3 style: -36 / -23 / -36 dBFS for 10 / 60 / 10 s reads -23 LUFS
        let rate = 48_000;
        let mut s = sine(-36.0, 1000.0, rate, 10.0, 2);
        s.extend(sine(-23.0, 1000.0, rate, 60.0, 2));
        s.extend(sine(-36.0, 1000.0, rate, 10.0, 2));
        s.extend(vec![0.0; rate as usize * 20]); // and silence
        let got = lufs(&s, rate, 2);
        assert!((got + 23.0).abs() < 0.1, "measured {got:.2}");
        let mut m = Meter::new(rate, 2);
        m.push(&vec![0.0; rate as usize * 4]);
        assert!(m.finish().is_none(), "silence has no loudness");
    }

    #[test]
    fn gains_peaks_and_albums() {
        let rate = 48_000;
        let mut m = Meter::new(rate, 2);
        m.push(&sine(-20.0, 1000.0, rate, 10.0, 2));
        let loud = m.finish().unwrap();
        assert!((loud.gain_db() - 2.0).abs() < 0.1, "-20 LUFS needs +2 dB to reach -18, got {}", loud.gain_db());
        assert!((loud.peak - 0.1).abs() < 0.001);
        let mut m = Meter::new(rate, 2);
        m.push(&sine(-30.0, 1000.0, rate, 10.0, 2));
        let quiet = m.finish().unwrap();
        // an album of the two, equally long: energy average of -20 and -30, both within the gate
        let (gain, peak) = album(&[&loud, &quiet]).unwrap();
        let want = REFERENCE_LUFS - (-0.691 + 10.0 * ((energy(-20.0) + energy(-30.0)) / 2.0).log10());
        assert!((gain as f64 - want).abs() < 0.1, "album gain {gain:.2}, want {want:.2}");
        assert_eq!(peak, loud.peak);
        // the cache format round-trips
        assert_eq!(decode(&encode(&Some(loud.clone()))), Some(Some(loud)));
        assert_eq!(decode(&encode(&None)), Some(None));
        assert_eq!(decode("garbage"), None);
    }
}
