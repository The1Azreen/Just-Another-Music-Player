//! Equalization, run on the audio thread over each decoded chunk:
//! - headphone correction: an AutoEq / Equalizer APO parametric profile (peaks and shelves)
//!   that flattens a particular headphone or IEM, applied first;
//! - the 10-band graphic EQ for taste, on top.
//!
//! Filters are RBJ Audio EQ Cookbook biquads. With neither in use the audio passes through
//! bit-for-bit untouched.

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
// Headphone correction profiles

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FilterKind {
    Peak,
    LowShelf,
    HighShelf,
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Filter {
    pub kind: FilterKind,
    pub freq: f32,
    pub gain_db: f32,
    pub q: f32,
}

/// A correction profile for one headphone / IEM.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Correction {
    pub name: String,
    /// Who measured it ("oratory1990", "crinacle on GRAS 43AG-7", "imported file", ...).
    pub source: String,
    pub preamp_db: f32,
    pub filters: Vec<Filter>,
    /// Only used on this output device; None = on every output.
    pub device: Option<String>,
}

/// Reads the AutoEq / Equalizer APO parametric format:
/// `Preamp: -6.6 dB` and `Filter 1: ON PK Fc 105 Hz Gain 9.0 dB Q 0.70` lines.
/// Returns the preamp, the filters, and how many lines were skipped as unsupported.
pub fn parse_parametric(text: &str) -> Result<(f32, Vec<Filter>, usize), String> {
    let mut preamp = 0.0;
    let mut filters = Vec::new();
    let mut skipped = 0;
    let mut saw_preamp = false;
    for line in text.lines().map(str::trim) {
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("preamp:") {
            preamp = number(rest.split_whitespace().next()).ok_or("couldn't read the preamp")?;
            saw_preamp = true;
            continue;
        }
        if !lower.starts_with("filter") {
            continue;
        }
        let words: Vec<&str> = line.split_whitespace().collect();
        let Some(on) = words.iter().position(|w| w.eq_ignore_ascii_case("on") || w.eq_ignore_ascii_case("off")) else {
            continue;
        };
        if words[on].eq_ignore_ascii_case("off") {
            continue;
        }
        let kind = match words.get(on + 1).map(|w| w.to_ascii_uppercase()).as_deref() {
            Some("PK" | "PEQ" | "MODAL") => FilterKind::Peak,
            Some("LS" | "LSC" | "LSQ") => FilterKind::LowShelf,
            Some("HS" | "HSC" | "HSQ") => FilterKind::HighShelf,
            _ => {
                skipped += 1; // low/high-pass, notch, all-pass... not used by correction profiles
                continue;
            }
        };
        let after = |key: &str| words.iter().position(|w| w.eq_ignore_ascii_case(key)).and_then(|i| number(words.get(i + 1).copied()));
        let (Some(freq), Some(gain_db)) = (after("Fc"), after("Gain")) else {
            skipped += 1;
            continue;
        };
        let q = after("Q").unwrap_or(std::f32::consts::FRAC_1_SQRT_2);
        if freq <= 0.0 || q <= 0.0 {
            skipped += 1;
            continue;
        }
        filters.push(Filter { kind, freq, gain_db, q });
    }
    if filters.is_empty() && !saw_preamp {
        return Err("no parametric EQ filters found (expected lines like \"Filter 1: ON PK Fc 100 Hz Gain -3 dB Q 1.0\")".into());
    }
    Ok((preamp, filters, skipped))
}

fn number(s: Option<&str>) -> Option<f32> {
    s?.trim().trim_end_matches(',').parse::<f32>().ok().filter(|v| v.is_finite())
}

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
fn peaking(freq: f64, gain_db: f64, q: f64, rate: f64) -> Coef {
    let a = 10f64.powf(gain_db / 40.0);
    let w0 = 2.0 * std::f64::consts::PI * freq / rate;
    let (sin, cos) = w0.sin_cos();
    let alpha = sin / (2.0 * q);
    let a0 = 1.0 + alpha / a;
    Coef {
        b0: (1.0 + alpha * a) / a0,
        b1: -2.0 * cos / a0,
        b2: (1.0 - alpha * a) / a0,
        a1: -2.0 * cos / a0,
        a2: (1.0 - alpha / a) / a0,
    }
}

/// Low / high shelf biquad (Q form, as Equalizer APO and AutoEq use), normalised so a0 = 1.
fn shelf(high: bool, freq: f64, gain_db: f64, q: f64, rate: f64) -> Coef {
    let a = 10f64.powf(gain_db / 40.0);
    let w0 = 2.0 * std::f64::consts::PI * freq / rate;
    let (sin, cos) = w0.sin_cos();
    let alpha = sin / (2.0 * q);
    let k = 2.0 * a.sqrt() * alpha;
    let (s, c) = if high { (-1.0, cos) } else { (1.0, cos) }; // sign flips between low and high
    let a0 = (a + 1.0) + s * (a - 1.0) * c + k;
    Coef {
        b0: a * ((a + 1.0) - s * (a - 1.0) * c + k) / a0,
        b1: s * 2.0 * a * ((a - 1.0) - s * (a + 1.0) * c) / a0,
        b2: a * ((a + 1.0) - s * (a - 1.0) * c - k) / a0,
        a1: -s * 2.0 * ((a - 1.0) + s * (a + 1.0) * c) / a0,
        a2: ((a + 1.0) + s * (a - 1.0) * c - k) / a0,
    }
}

fn filter_coef(f: &Filter, rate: u32) -> Option<Coef> {
    let r = rate as f64;
    if f.gain_db == 0.0 || f.freq as f64 >= r * 0.49 {
        return None;
    }
    let (freq, gain, q) = (f.freq as f64, f.gain_db as f64, f.q as f64);
    Some(match f.kind {
        FilterKind::Peak => peaking(freq, gain, q, r),
        FilterKind::LowShelf => shelf(false, freq, gain, q, r),
        FilterKind::HighShelf => shelf(true, freq, gain, q, r),
    })
}

/// Bands that actually do something at this sample rate (non-zero, below Nyquist).
fn active_bands(settings: &EqSettings, rate: u32) -> Vec<Coef> {
    BANDS
        .iter()
        .zip(settings.gains_db)
        .filter(|(f, g)| *g != 0.0 && (**f as f64) < rate as f64 * 0.45)
        .map(|(f, g)| peaking(*f as f64, g as f64, Q, rate as f64))
        .collect()
}

/// Summed magnitude of a chain of biquads at `freq`, in dB.
fn chain_db(coefs: &[Coef], freq: f32, rate: u32) -> f64 {
    let w = 2.0 * std::f64::consts::PI * freq as f64 / rate as f64;
    let (c1, s1) = (w.cos(), -w.sin()); // e^-jw
    let (c2, s2) = ((2.0 * w).cos(), -(2.0 * w).sin()); // e^-2jw
    coefs
        .iter()
        .map(|c| {
            let (nr, ni) = (c.b0 + c.b1 * c1 + c.b2 * c2, c.b1 * s1 + c.b2 * s2);
            let (dr, di) = (1.0 + c.a1 * c1 + c.a2 * c2, c.a1 * s1 + c.a2 * s2);
            10.0 * ((nr * nr + ni * ni) / (dr * dr + di * di)).log10()
        })
        .sum()
}

/// The graphic EQ's total effect at `freq`, in dB, as drawn by the response curve.
pub fn response_db(settings: &EqSettings, freq: f32, rate: u32) -> f32 {
    (settings.pre_gain_db() as f64 + chain_db(&active_bands(settings, rate), freq, rate)) as f32
}

/// A correction profile's effect at `freq`, in dB (with or without its preamp).
pub fn correction_db(c: &Correction, freq: f32, rate: u32, with_preamp: bool) -> f32 {
    let coefs: Vec<Coef> = c.filters.iter().filter_map(|f| filter_coef(f, rate)).collect();
    let pre = if with_preamp { c.preamp_db as f64 } else { 0.0 };
    (pre + chain_db(&coefs, freq, rate)) as f32
}

// ---------------------------------------------------------------------------------------------
// Shared settings + per-stream processor

/// Settings shared between the UI and every playing stream. Streams notice a change through
/// the version number at their next chunk.
pub struct Eq {
    settings: Mutex<(EqSettings, Option<Correction>)>,
    version: AtomicU64,
}

impl Eq {
    pub fn new() -> Arc<Eq> {
        Arc::new(Eq { settings: Mutex::new((EqSettings::default(), None)), version: AtomicU64::new(1) })
    }

    pub fn set(&self, s: &EqSettings) {
        if let Ok(mut g) = self.settings.lock() {
            g.0 = s.clone();
        }
        self.version.fetch_add(1, Ordering::Release);
    }

    /// The headphone correction to apply (None = off).
    pub fn set_correction(&self, c: Option<&Correction>) {
        if let Ok(mut g) = self.settings.lock() {
            g.1 = c.cloned();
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
        let Ok((s, correction)) = self.shared.settings.lock().map(|g| g.clone()) else { return };
        // Correction first (it flattens the headphone), then the graphic EQ for taste.
        let graphic = s.enabled && !s.is_flat();
        let mut gain_db = 0.0;
        let mut bands = Vec::new();
        if let Some(c) = &correction {
            gain_db += c.preamp_db as f64;
            bands.extend(c.filters.iter().filter_map(|f| filter_coef(f, self.rate)));
        }
        if graphic {
            gain_db += s.pre_gain_db() as f64;
            bands.extend(active_bands(&s, self.rate));
        }
        self.active = correction.is_some() || graphic;
        self.gain = 10f64.powf(gain_db / 20.0);
        self.bands = bands;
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

    /// AutoEq's oratory1990 profile for the Sennheiser HD 560S, verbatim.
    const HD560S: &str = "Preamp: -6.6 dB
Filter 1: ON LSC Fc 105 Hz Gain 9.0 dB Q 0.70
Filter 2: ON PK Fc 8983 Hz Gain 4.4 dB Q 2.63
Filter 3: ON PK Fc 54 Hz Gain -5.4 dB Q 0.48
Filter 4: ON PK Fc 1148 Hz Gain -1.5 dB Q 2.38
Filter 5: ON PK Fc 491 Hz Gain 0.6 dB Q 1.23
Filter 6: ON HSC Fc 10000 Hz Gain -3.9 dB Q 0.70
Filter 7: ON PK Fc 7451 Hz Gain 2.0 dB Q 3.91
Filter 8: ON PK Fc 4502 Hz Gain -1.7 dB Q 6.00
Filter 9: ON PK Fc 1937 Hz Gain 0.9 dB Q 3.93
Filter 10: ON PK Fc 5639 Hz Gain -0.9 dB Q 6.00
";

    fn hd560s() -> Correction {
        let (preamp_db, filters, skipped) = parse_parametric(HD560S).unwrap();
        assert_eq!(skipped, 0);
        Correction { name: "Sennheiser HD 560S".into(), preamp_db, filters, ..Default::default() }
    }

    #[test]
    fn parses_autoeq_parametric_profiles() {
        let c = hd560s();
        assert_eq!(c.preamp_db, -6.6);
        assert_eq!(c.filters.len(), 10);
        assert_eq!(c.filters[0], Filter { kind: FilterKind::LowShelf, freq: 105.0, gain_db: 9.0, q: 0.70 });
        assert_eq!(c.filters[5].kind, FilterKind::HighShelf);
        // OFF filters and unsupported types are skipped, not fatal
        let (_, f, skipped) = parse_parametric("Filter 1: OFF PK Fc 100 Hz Gain 3 dB Q 1\nFilter 2: ON LP Fc 20000 Hz\nFilter 3: ON PK Fc 1000 Hz Gain -2 dB Q 1.4").unwrap();
        assert_eq!((f.len(), skipped), (1, 1));
        assert!(parse_parametric("just some text").is_err());
    }

    #[test]
    fn matches_autoeqs_own_curve_for_the_hd560s() {
        // AutoEq's "parametric_eq" column (filters only, no preamp) from the profile's CSV.
        let expected = [
            (20.0, 6.57), (54.1, 2.91), (105.4, 0.91), (492.6, 0.24), (1147.7, -1.44),
            (4486.0, -1.61), (9002.3, 3.37), (10043.6, 0.81), (16032.2, -3.73),
        ];
        let c = hd560s();
        for (freq, want) in expected {
            let got = correction_db(&c, freq, 44_100, false);
            assert!((got - want).abs() < 0.15, "{freq} Hz: JAMP {got:.2} dB, AutoEq {want:.2} dB");
        }
    }

    #[test]
    fn correction_runs_on_the_audio_too() {
        let eq = Eq::new();
        eq.set_correction(Some(&hd560s()));
        // at 20 Hz the profile (with its -6.6 dB preamp) should come to about 6.57 - 6.6 = 0 dB;
        // at 16 kHz about -3.73 - 6.6 = -10.3 dB
        for (freq, want) in [(1000.0, correction_db(&hd560s(), 1000.0, 44_100, true)), (8000.0, correction_db(&hd560s(), 8000.0, 44_100, true))] {
            let mut p = EqProcessor::new(eq.clone(), 44_100, 2);
            let mut buf = tone(freq, 44_100, 1.0);
            let before = rms_db(&buf);
            p.process(&mut buf);
            let got = rms_db(&buf) - before;
            assert!((got - want).abs() < 0.3, "{freq} Hz tone changed {got:.2} dB, curve says {want:.2}");
        }
        // switching it off restores bit-exact pass-through
        eq.set_correction(None);
        let mut buf = tone(1000.0, 44_100, 0.1);
        let orig = buf.clone();
        EqProcessor::new(eq, 44_100, 2).process(&mut buf);
        assert_eq!(buf, orig);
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

