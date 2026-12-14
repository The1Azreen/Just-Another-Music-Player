//! Equalization, run on the audio thread over each decoded chunk:
//! - headphone correction: an AutoEq / Equalizer APO parametric profile (peaks and shelves)
//!   that flattens a particular headphone or IEM, applied first;
//! - crossfeed (headphones only), which blends a little of each channel into the other so
//!   hard-panned stereo sounds less "inside your head";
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

/// Rate the fitted filters are designed against (they're stored rate-independently); the
/// most common one for music.
const FIT_RATE: u32 = 44_100;
/// Fitted error is judged up to here: above it a GraphicEQ is usually just a roll-off, and
/// peaking filters this close to Nyquist can't follow it anyway.
const FIT_CHECK_MAX: f64 = 16_000.0;

/// Turns a target curve (frequency Hz, gain dB), e.g. a GraphicEQ, into a preamp plus peaking
/// filters on a 1/6-octave grid, fitted by least squares. Returns (preamp, filters, worst error
/// in dB between 20 Hz and 16 kHz).
pub fn fit_curve(points: &[(f32, f32)]) -> Option<(f32, Vec<Filter>, f32)> {
    let mut pts: Vec<(f64, f64)> =
        points.iter().filter(|(f, g)| *f > 0.0 && f.is_finite() && g.is_finite()).map(|(f, g)| ((*f as f64).ln(), *g as f64)).collect();
    pts.sort_by(|a, b| a.0.total_cmp(&b.0));
    pts.dedup_by(|a, b| a.0 == b.0);
    if pts.len() < 2 {
        return None;
    }
    // straight lines between points on a log-frequency axis, held flat past either end
    let target = |f: f64| -> f64 {
        let x = f.ln();
        let i = pts.partition_point(|p| p.0 < x);
        if i == 0 {
            return pts[0].1;
        }
        if i == pts.len() {
            return pts[i - 1].1;
        }
        let (a, b) = (pts[i - 1], pts[i]);
        a.1 + (b.1 - a.1) * (x - a.0) / (b.0 - a.0)
    };
    // Bands every 1/6 octave, each 1/3 octave wide so neighbours blend without ripple; the
    // lowest sit below 20 Hz so the bottom of the range is shaped as well as the middle.
    let centers: Vec<f64> = (0..).map(|k| 12.6 * 2f64.powf(k as f64 / 6.0)).take_while(|f| *f < 19_500.0).collect();
    let q = 1.0 / (2f64.powf(1.0 / 6.0) - 2f64.powf(-1.0 / 6.0));
    let grid: Vec<f64> = (0..).map(|i| 10.0 * 2f64.powf(i as f64 / 48.0)).take_while(|f| *f <= 20_000.0).collect();
    let wanted: Vec<f64> = grid.iter().map(|f| target(*f)).collect();
    // The top octave barely counts: there a GraphicEQ is mostly a roll-off the filters can't
    // follow, and chasing it would bend everything else.
    let weight: Vec<f64> = grid.iter().map(|f| if *f < 20.0 { 0.1 } else if *f <= FIT_CHECK_MAX { 1.0 } else { 0.02 }).collect();
    let n = centers.len() + 1; // unknowns: the preamp, then one gain per band
    let mut x = vec![0.0f64; n];
    x[0] = target(1000.0);
    let band_db = |c: f64, g: f64| -> Vec<f64> {
        let coef = [peaking(c, g, q, FIT_RATE as f64)];
        grid.iter().map(|f| chain_db(&coef, *f as f32, FIT_RATE)).collect()
    };
    let response = |x: &[f64]| -> Vec<f64> {
        let coefs: Vec<Coef> = centers.iter().zip(&x[1..]).filter(|(_, g)| **g != 0.0).map(|(c, g)| peaking(*c, *g, q, FIT_RATE as f64)).collect();
        grid.iter().map(|f| x[0] + chain_db(&coefs, *f as f32, FIT_RATE)).collect()
    };
    // Gauss-Newton: linearise each band around its current gain, solve least squares for the
    // step, repeat. A small penalty on the band gains (not the preamp) keeps neighbours from
    // fighting each other with huge opposite gains.
    const RIDGE: f64 = 0.02;
    for _ in 0..12 {
        let now = response(&x);
        let resid: Vec<f64> = wanted.iter().zip(&now).map(|(w, r)| w - r).collect();
        let jac: Vec<Vec<f64>> = std::iter::once(vec![1.0; grid.len()])
            .chain(centers.iter().zip(&x[1..]).map(|(c, g)| {
                let (hi, lo) = (band_db(*c, g + 0.25), band_db(*c, g - 0.25));
                hi.iter().zip(&lo).map(|(h, l)| (h - l) / 0.5).collect()
            }))
            .collect();
        let mut ata = vec![vec![0.0f64; n]; n];
        for r in 0..n {
            for c in r..n {
                let v: f64 = jac[r].iter().zip(&jac[c]).zip(&weight).map(|((a, b), w)| a * b * w).sum();
                ata[r][c] = v;
                ata[c][r] = v;
            }
            if r > 0 {
                ata[r][r] += RIDGE;
            }
        }
        let atb: Vec<f64> = (0..n)
            .map(|k| jac[k].iter().zip(&resid).zip(&weight).map(|((j, e), w)| j * e * w).sum::<f64>() - if k > 0 { RIDGE * x[k] } else { 0.0 })
            .collect();
        let step = solve(ata, atb)?;
        let moved = step.iter().fold(0.0f64, |m, d| m.max(d.abs()));
        for (v, d) in x.iter_mut().zip(step) {
            *v += d;
        }
        for g in &mut x[1..] {
            *g = g.clamp(-24.0, 24.0);
        }
        if moved < 0.001 {
            break;
        }
    }
    let now = response(&x);
    let worst = grid
        .iter()
        .zip(wanted.iter().zip(&now))
        .filter(|(f, _)| (20.0..=FIT_CHECK_MAX).contains(*f))
        .map(|(_, (w, r))| (w - r).abs())
        .fold(0.0, f64::max);
    let filters = centers
        .iter()
        .zip(&x[1..])
        .filter(|(_, g)| g.abs() >= 0.05)
        .map(|(f, g)| Filter { kind: FilterKind::Peak, freq: *f as f32, gain_db: *g as f32, q: q as f32 })
        .collect();
    Some((x[0] as f32, filters, worst as f32))
}

/// Solves a small dense linear system (Gaussian elimination with partial pivoting).
fn solve(mut a: Vec<Vec<f64>>, mut b: Vec<f64>) -> Option<Vec<f64>> {
    let n = b.len();
    for col in 0..n {
        let pivot = (col..n).max_by(|i, j| a[*i][col].abs().total_cmp(&a[*j][col].abs()))?;
        if a[pivot][col].abs() < 1e-12 {
            return None;
        }
        a.swap(col, pivot);
        b.swap(col, pivot);
        for row in col + 1..n {
            let f = a[row][col] / a[col][col];
            if f == 0.0 {
                continue;
            }
            let (top, bottom) = a.split_at_mut(row);
            for (x, p) in bottom[0][col..].iter_mut().zip(&top[col][col..]) {
                *x -= f * p;
            }
            b[row] -= f * b[col];
        }
    }
    let mut x = vec![0.0; n];
    for row in (0..n).rev() {
        let s: f64 = (row + 1..n).map(|k| a[row][k] * x[k]).sum();
        x[row] = (b[row] - s) / a[row][row];
    }
    Some(x)
}

// ---------------------------------------------------------------------------------------------
// Crossfeed

/// Crossfeed strength: Bauer stereophonic-to-binaural (bs2b) presets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Crossfeed {
    #[default]
    Off,
    /// bs2b default: 700 Hz, 4.5 dB.
    Light,
    /// Chu Moy: 700 Hz, 6 dB.
    Medium,
    /// Jan Meier: 650 Hz, 9.5 dB.
    Strong,
}

impl Crossfeed {
    pub const ALL: [Crossfeed; 4] = [Crossfeed::Off, Crossfeed::Light, Crossfeed::Medium, Crossfeed::Strong];

    pub fn label(self) -> &'static str {
        match self {
            Crossfeed::Off => "Off",
            Crossfeed::Light => "Light",
            Crossfeed::Medium => "Medium",
            Crossfeed::Strong => "Strong",
        }
    }

    pub fn describe(self) -> &'static str {
        match self {
            Crossfeed::Off => "Channels stay fully separate.",
            Crossfeed::Light => "Subtle: 700 Hz, 4.5 dB (bs2b default).",
            Crossfeed::Medium => "Like a Chu Moy amp: 700 Hz, 6 dB.",
            Crossfeed::Strong => "Like a Jan Meier amp: 650 Hz, 9.5 dB.",
        }
    }

    /// (cut-off Hz, feed level dB)
    fn params(self) -> Option<(f64, f64)> {
        match self {
            Crossfeed::Off => None,
            Crossfeed::Light => Some((700.0, 4.5)),
            Crossfeed::Medium => Some((700.0, 6.0)),
            Crossfeed::Strong => Some((650.0, 9.5)),
        }
    }
}

/// bs2b's filters: each ear hears its own channel through a gentle high-boost, plus the other
/// channel low-passed and `feed` dB quieter, the way speakers reach both ears.
#[derive(Clone, Debug)]
struct Bs2b {
    a0_lo: f64,
    b1_lo: f64,
    a0_hi: f64,
    a1_hi: f64,
    b1_hi: f64,
    gain: f64,
    lo: [f64; 2],
    hi: [f64; 2],
    asis: [f64; 2],
}

impl Bs2b {
    fn new(cutoff: f64, feed_db: f64, rate: u32) -> Bs2b {
        let gb_lo = feed_db * -5.0 / 6.0 - 3.0;
        let gb_hi = feed_db / 6.0 - 3.0;
        let g_lo = 10f64.powf(gb_lo / 20.0);
        let g_hi = 1.0 - 10f64.powf(gb_hi / 20.0);
        let fc_hi = cutoff * 2f64.powf((gb_lo - 20.0 * g_hi.log10()) / 12.0);
        let x_lo = (-2.0 * std::f64::consts::PI * cutoff / rate as f64).exp();
        let x_hi = (-2.0 * std::f64::consts::PI * fc_hi / rate as f64).exp();
        Bs2b {
            a0_lo: g_lo * (1.0 - x_lo),
            b1_lo: x_lo,
            a0_hi: 1.0 - g_hi * (1.0 - x_hi),
            a1_hi: -x_hi,
            b1_hi: x_hi,
            gain: 1.0 / (1.0 - g_hi + g_lo),
            lo: [0.0; 2],
            hi: [0.0; 2],
            asis: [0.0; 2],
        }
    }

    fn run(&mut self, l: f64, r: f64) -> (f64, f64) {
        for (ch, x) in [l, r].into_iter().enumerate() {
            self.lo[ch] = self.a0_lo * x + self.b1_lo * self.lo[ch];
            self.hi[ch] = self.a0_hi * x + self.a1_hi * self.asis[ch] + self.b1_hi * self.hi[ch];
            self.asis[ch] = x;
        }
        ((self.hi[0] + self.lo[1]) * self.gain, (self.hi[1] + self.lo[0]) * self.gain)
    }
}

// ---------------------------------------------------------------------------------------------
// Shared settings + per-stream processor

/// Settings shared between the UI and every playing stream. Streams notice a change through
/// the version number at their next chunk.
#[derive(Clone, Default)]
struct Shared {
    eq: EqSettings,
    correction: Option<Correction>,
    crossfeed: Crossfeed,
}

pub struct Eq {
    settings: Mutex<Shared>,
    version: AtomicU64,
}

impl Eq {
    pub fn new() -> Arc<Eq> {
        Arc::new(Eq { settings: Mutex::new(Shared::default()), version: AtomicU64::new(1) })
    }

    pub fn set(&self, s: &EqSettings) {
        if let Ok(mut g) = self.settings.lock() {
            g.eq = s.clone();
        }
        self.version.fetch_add(1, Ordering::Release);
    }

    /// The headphone correction to apply (None = off).
    pub fn set_correction(&self, c: Option<&Correction>) {
        if let Ok(mut g) = self.settings.lock() {
            g.correction = c.cloned();
        }
        self.version.fetch_add(1, Ordering::Release);
    }

    pub fn set_crossfeed(&self, c: Crossfeed) {
        if let Ok(mut g) = self.settings.lock() {
            g.crossfeed = c;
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
    crossfeed: Option<(Crossfeed, Bs2b)>,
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
            crossfeed: None,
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
        let Ok(Shared { eq: s, correction, crossfeed }) = self.shared.settings.lock().map(|g| g.clone()) else { return };
        // Crossfeed only means something for stereo.
        match crossfeed.params().filter(|_| self.channels == 2) {
            None => self.crossfeed = None,
            Some(_) if self.crossfeed.as_ref().is_some_and(|(c, _)| *c == crossfeed) => {} // keep its memory
            Some((cutoff, feed)) => self.crossfeed = Some((crossfeed, Bs2b::new(cutoff, feed, self.rate))),
        }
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
        self.active = correction.is_some() || graphic || self.crossfeed.is_some();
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
            let mut crossed = None;
            if let (Some((_, cf)), [l, r]) = (self.crossfeed.as_mut(), &*frame) {
                let (l, r) = cf.run(*l as f64, *r as f64);
                crossed = Some([l, r]);
            }
            for (ch, sample) in frame.iter_mut().enumerate() {
                let mut x = crossed.map_or(*sample as f64, |c| c[ch]) * self.gain;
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
pub(crate) mod tests {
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
    pub(crate) const HD560S: &str = "Preamp: -6.6 dB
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

    pub(crate) fn hd560s() -> Correction {
        let p = crate::eqimport::parse(HD560S).unwrap();
        assert_eq!(p.skipped, 0);
        Correction { name: "Sennheiser HD 560S".into(), preamp_db: p.preamp_db, filters: p.filters, ..Default::default() }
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

    fn stereo(l_amp: f32, r_amp: f32, freq: f32, rate: u32) -> Vec<f32> {
        (0..rate as usize)
            .flat_map(|i| {
                let v = (2.0 * std::f32::consts::PI * freq * i as f32 / rate as f32).sin();
                [l_amp * v, r_amp * v]
            })
            .collect()
    }

    fn channel_db(buf: &[f32], ch: usize) -> f32 {
        let tail: Vec<f32> = buf[buf.len() / 2..].iter().skip(ch).step_by(2).copied().collect();
        10.0 * (tail.iter().map(|s| s * s).sum::<f32>() / tail.len() as f32).log10()
    }

    fn crossfed(c: Crossfeed, buf: &mut [f32]) {
        let eq = Eq::new();
        eq.set_crossfeed(c);
        EqProcessor::new(eq, 44_100, 2).process(buf);
    }

    #[test]
    fn crossfeed_feeds_bass_across_but_not_treble() {
        for (c, feed) in [(Crossfeed::Light, 4.5), (Crossfeed::Medium, 6.0), (Crossfeed::Strong, 9.5)] {
            // hard-left bass reaches the right ear `feed` dB down
            let mut buf = stereo(0.5, 0.0, 60.0, 44_100);
            crossfed(c, &mut buf);
            let across = channel_db(&buf, 0) - channel_db(&buf, 1);
            assert!((across - feed).abs() < 0.6, "{c:?}: bass {across:.2} dB across, want {feed}");
            // treble barely crosses
            let mut buf = stereo(0.5, 0.0, 10_000.0, 44_100);
            crossfed(c, &mut buf);
            assert!(channel_db(&buf, 0) - channel_db(&buf, 1) > 20.0, "{c:?}: treble leaks across");
            // a centred (mono) bass note keeps its level
            let mut buf = stereo(0.5, 0.5, 60.0, 44_100);
            let before = channel_db(&buf, 0);
            crossfed(c, &mut buf);
            assert!((channel_db(&buf, 0) - before).abs() < 0.3, "{c:?}: mono bass level changed");
        }
        // off, or a mono stream, stays bit-exact
        let mut buf = stereo(0.5, 0.0, 60.0, 44_100);
        let orig = buf.clone();
        crossfed(Crossfeed::Off, &mut buf);
        assert_eq!(buf, orig);
        let eq = Eq::new();
        eq.set_crossfeed(Crossfeed::Strong);
        let mut mono = tone(440.0, 44_100, 0.1);
        let orig = mono.clone();
        EqProcessor::new(eq, 44_100, 1).process(&mut mono);
        assert_eq!(mono, orig);
    }

    #[test]
    fn fits_a_graphic_eq_curve_with_filters() {
        // AutoEq's own curve for the HD 560S (equalization column) as a GraphicEQ would carry it
        let c = hd560s();
        let points: Vec<(f32, f32)> =
            (0..=120).map(|i| 20.0 * 1000f32.powf(i as f32 / 120.0)).map(|f| (f, correction_db(&c, f, 44_100, true))).collect();
        let (preamp, filters, worst) = fit_curve(&points).unwrap();
        assert!(worst < 1.0, "fit is off by up to {worst:.2} dB");
        let fitted = Correction { preamp_db: preamp, filters, ..Default::default() };
        for f in [30.0, 100.0, 1000.0, 3000.0, 9000.0, 15000.0] {
            let (want, got) = (correction_db(&c, f, 44_100, true), correction_db(&fitted, f, 44_100, true));
            assert!((want - got).abs() < 0.6, "{f} Hz: fitted {got:.2} dB, profile {want:.2} dB");
        }
        assert_eq!(fit_curve(&[(1000.0, 3.0)]), None, "one point is not a curve");
    }
}
