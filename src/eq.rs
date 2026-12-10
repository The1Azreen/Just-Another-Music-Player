//! 10-band graphic equalizer: one peaking biquad per band (RBJ Audio EQ Cookbook), run on the
//! audio thread over each decoded chunk. Bands at 0 dB are skipped, so a flat or disabled EQ
//! leaves the audio bit-for-bit untouched.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub const BANDS: [f32; 10] = [31.0, 62.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0];
pub const BAND_LABELS: [&str; 10] = ["31", "62", "125", "250", "500", "1k", "2k", "4k", "8k", "16k"];
pub const MAX_DB: f32 = 12.0;
/// Octave-wide bands.
const Q: f64 = std::f64::consts::SQRT_2;

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct EqSettings {
    pub enabled: bool,
    pub preamp_db: f32,
    pub gains_db: [f32; 10],
    /// Lower the level by the largest boost so boosted bands can't clip.
    pub prevent_clipping: bool,
    pub preset: String,
}

impl Default for EqSettings {
    fn default() -> Self {
        EqSettings { enabled: false, preamp_db: 0.0, gains_db: [0.0; 10], prevent_clipping: true, preset: "Flat".into() }
    }
}

impl EqSettings {
    /// Overall gain applied before the bands, in dB.
    pub fn pre_gain_db(&self) -> f32 {
        let headroom = if self.prevent_clipping { self.gains_db.iter().fold(0.0f32, |m, g| m.max(*g)) } else { 0.0 };
        self.preamp_db - headroom
    }

    fn is_flat(&self) -> bool {
        self.preamp_db == 0.0 && self.gains_db.iter().all(|g| *g == 0.0)
    }
}

pub const PRESETS: &[(&str, [f32; 10])] = &[
    ("Flat", [0.0; 10]),
    ("Bass Boost", [6.0, 5.0, 4.0, 2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
    ("Treble Boost", [0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 2.0, 4.0, 5.0, 6.0]),
    ("Rock", [5.0, 4.0, 3.0, 1.0, -1.0, -1.0, 1.0, 3.0, 4.0, 5.0]),
    ("Pop", [-1.0, 1.0, 3.0, 4.0, 3.0, 0.0, -1.0, -1.0, 0.0, 1.0]),
    ("Jazz", [3.0, 2.0, 1.0, 2.0, -1.0, -1.0, 0.0, 1.0, 2.0, 3.0]),
    ("Classical", [4.0, 3.0, 2.0, 1.0, 0.0, 0.0, 0.0, 1.0, 2.0, 3.0]),
    ("Electronic", [5.0, 4.0, 1.0, 0.0, -2.0, 1.0, 0.0, 1.0, 4.0, 5.0]),
    ("Vocal", [-2.0, -2.0, -1.0, 1.0, 3.0, 4.0, 3.0, 1.0, 0.0, -1.0]),
    ("Acoustic", [3.0, 3.0, 2.0, 1.0, 1.0, 1.0, 2.0, 2.0, 2.0, 1.0]),
];

// ---------------------------------------------------------------------------------------------
// Filter maths

#[derive(Clone, Copy, Debug)]
struct Coef {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}

/// Peaking EQ biquad, normalised so a0 = 1.
fn peaking(freq: f64, gain_db: f64, rate: f64) -> Coef {
    let a = 10f64.powf(gain_db / 40.0);
    let w0 = 2.0 * std::f64::consts::PI * freq / rate;
    let (sin, cos) = w0.sin_cos();
    let alpha = sin / (2.0 * Q);
    let a0 = 1.0 + alpha / a;
    Coef {
        b0: (1.0 + alpha * a) / a0,
        b1: -2.0 * cos / a0,
        b2: (1.0 - alpha * a) / a0,
        a1: -2.0 * cos / a0,
        a2: (1.0 - alpha / a) / a0,
    }
}

/// Bands that actually do something at this sample rate (non-zero, below Nyquist).
fn active_bands(settings: &EqSettings, rate: u32) -> Vec<Coef> {
    BANDS
        .iter()
        .zip(settings.gains_db)
        .filter(|(f, g)| *g != 0.0 && (**f as f64) < rate as f64 * 0.45)
        .map(|(f, g)| peaking(*f as f64, g as f64, rate as f64))
        .collect()
}

/// The EQ's total effect at `freq`, in dB, as drawn by the response curve.
pub fn response_db(settings: &EqSettings, freq: f32, rate: u32) -> f32 {
    let w = 2.0 * std::f64::consts::PI * freq as f64 / rate as f64;
    let (c1, s1) = (w.cos(), -w.sin()); // e^-jw
    let (c2, s2) = ((2.0 * w).cos(), -(2.0 * w).sin()); // e^-2jw
    let mut db = settings.pre_gain_db() as f64;
    for c in active_bands(settings, rate) {
        let (nr, ni) = (c.b0 + c.b1 * c1 + c.b2 * c2, c.b1 * s1 + c.b2 * s2);
        let (dr, di) = (1.0 + c.a1 * c1 + c.a2 * c2, c.a1 * s1 + c.a2 * s2);
        db += 10.0 * ((nr * nr + ni * ni) / (dr * dr + di * di)).log10();
    }
    db as f32
}

// ---------------------------------------------------------------------------------------------
// Shared settings + per-stream processor

/// Settings shared between the UI and every playing stream. Streams notice a change through
/// the version number at their next chunk.
pub struct Eq {
    settings: Mutex<EqSettings>,
    version: AtomicU64,
}

impl Eq {
    pub fn new() -> Arc<Eq> {
        Arc::new(Eq { settings: Mutex::new(EqSettings::default()), version: AtomicU64::new(1) })
    }

    pub fn set(&self, s: &EqSettings) {
        if let Ok(mut g) = self.settings.lock() {
            *g = s.clone();
        }
        self.version.fetch_add(1, Ordering::Release);
    }
}

pub struct EqProcessor {
    shared: Arc<Eq>,
    version: u64,
    rate: u32,
    channels: usize,
    gain: f64,
    bands: Vec<Coef>,
    /// Filter memory per band, per channel (transposed direct form II).
    state: Vec<Vec<[f64; 2]>>,
    active: bool,
}

impl EqProcessor {
    pub fn new(shared: Arc<Eq>, rate: u32, channels: u16) -> Self {
        let mut p = EqProcessor {
            shared,
            version: 0,
            rate,
            channels: channels.max(1) as usize,
            gain: 1.0,
            bands: Vec::new(),
            state: Vec::new(),
            active: false,
        };
        p.sync();
        p
    }

    fn sync(&mut self) {
        let v = self.shared.version.load(Ordering::Acquire);
        if v == self.version {
            return;
        }
        self.version = v;
        let Ok(s) = self.shared.settings.lock().map(|g| g.clone()) else { return };
        self.active = s.enabled && !s.is_flat();
        self.gain = 10f64.powf(s.pre_gain_db() as f64 / 20.0);
        self.bands = if self.active { active_bands(&s, self.rate) } else { Vec::new() };
        // Keep filter memory when only the gains moved, so slider drags don't click.
        if self.state.len() != self.bands.len() {
            self.state = vec![vec![[0.0; 2]; self.channels]; self.bands.len()];
        }
    }

    /// Equalizes an interleaved chunk in place.
    pub fn process(&mut self, buf: &mut [f32]) {
        self.sync();
        if !self.active {
            return;
        }
        for frame in buf.chunks_mut(self.channels) {
            for (ch, sample) in frame.iter_mut().enumerate() {
                let mut x = *sample as f64 * self.gain;
                for (c, st) in self.bands.iter().zip(self.state.iter_mut()) {
                    let z = &mut st[ch];
                    let y = c.b0 * x + z[0];
                    z[0] = c.b1 * x - c.a1 * y + z[1];
                    z[1] = c.b2 * x - c.a2 * y;
                    x = y;
                }
                *sample = x.clamp(-1.0, 1.0) as f32;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(freq: f32, rate: u32, secs: f32) -> Vec<f32> {
        (0..(rate as f32 * secs) as usize)
            .flat_map(|i| {
                let v = 0.25 * (2.0 * std::f32::consts::PI * freq * i as f32 / rate as f32).sin();
                [v, v]
            })
            .collect()
    }

    fn rms_db(buf: &[f32]) -> f32 {
        let tail = &buf[buf.len() / 2..]; // skip the filter's settling time
        10.0 * (tail.iter().map(|s| s * s).sum::<f32>() / tail.len() as f32).log10()
    }

    fn run(settings: &EqSettings, freq: f32) -> f32 {
        let eq = Eq::new();
        eq.set(settings);
        let mut p = EqProcessor::new(eq, 44_100, 2);
        let mut buf = tone(freq, 44_100, 1.0);
        let before = rms_db(&buf);
        p.process(&mut buf);
        rms_db(&buf) - before
    }

    #[test]
    fn flat_or_disabled_is_untouched() {
        let mut s = EqSettings { enabled: true, ..Default::default() };
        let mut buf = tone(1000.0, 44_100, 0.1);
        let orig = buf.clone();
        let eq = Eq::new();
        eq.set(&s);
        EqProcessor::new(eq.clone(), 44_100, 2).process(&mut buf);
        assert_eq!(buf, orig, "flat EQ must be bit-exact");
        s.enabled = false;
        s.gains_db[5] = 12.0;
        eq.set(&s);
        EqProcessor::new(eq, 44_100, 2).process(&mut buf);
        assert_eq!(buf, orig, "disabled EQ must be bit-exact");
    }

    #[test]
    fn boosts_and_cuts_the_right_band() {
        let mut s = EqSettings { enabled: true, prevent_clipping: false, ..Default::default() };
        s.gains_db[5] = 9.0; // 1 kHz
        let at_band = run(&s, 1000.0);
        let far_away = run(&s, 62.0);
        assert!((at_band - 9.0).abs() < 0.5, "1 kHz boosted by {at_band:.2} dB");
        assert!(far_away.abs() < 0.5, "62 Hz changed by {far_away:.2} dB");
        assert!((response_db(&s, 1000.0, 44_100) - 9.0).abs() < 0.1);
        s.gains_db[5] = -9.0;
        assert!((run(&s, 1000.0) + 9.0).abs() < 0.5);
    }

    #[test]
    fn prevent_clipping_lowers_level_by_the_biggest_boost() {
        let mut s = EqSettings { enabled: true, prevent_clipping: true, ..Default::default() };
        s.gains_db[5] = 6.0;
        assert!((run(&s, 1000.0) - 0.0).abs() < 0.5, "boosted band should land back near 0 dB");
        assert!((run(&s, 62.0) + 6.0).abs() < 0.5, "the rest drops by the 6 dB headroom");
    }
}
