//! ReplayGain: plays every track at a consistent loudness using the gain values taggers store
//! in the file (REPLAYGAIN_* in FLAC/Ogg/ID3/APE/MP4, R128_* in Opus).

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Mode {
    Off,
    /// Each track at the same loudness.
    #[default]
    Track,
    /// Albums keep their internal dynamics (quiet intros stay quiet).
    Album,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Settings {
    pub mode: Mode,
    /// Added to the stored gain of tagged files.
    pub preamp_db: f32,
    /// Applied to files without ReplayGain tags, so they sit near tagged ones.
    pub untagged_db: f32,
    /// Never boost past the track's stored peak.
    pub prevent_clipping: bool,
    /// Measure the loudness of files without tags (see `loudness`).
    pub scan: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { mode: Mode::Track, preamp_db: 0.0, untagged_db: 0.0, prevent_clipping: true, scan: true }
    }
}

/// The values stored in one file's tags.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Info {
    pub track_gain: Option<f32>,
    pub track_peak: Option<f32>,
    pub album_gain: Option<f32>,
    pub album_peak: Option<f32>,
}

/// Parses "-7.89 dB", "+1.2dB" or "3".
pub fn parse_gain(s: &str) -> Option<f32> {
    let t = s.trim();
    let t = t.strip_suffix("dB").or_else(|| t.strip_suffix("db")).or_else(|| t.strip_suffix("DB")).unwrap_or(t);
    t.trim().trim_start_matches('+').parse::<f32>().ok().filter(|g| g.is_finite() && g.abs() < 64.0)
}

/// Parses a linear peak such as "0.988525".
pub fn parse_peak(s: &str) -> Option<f32> {
    s.trim().parse::<f32>().ok().filter(|p| p.is_finite() && *p > 0.0 && *p < 16.0)
}

/// Opus stores R128 gains as Q7.8 fixed point relative to -23 LUFS; ReplayGain's reference is
/// 5 dB louder (-18 LUFS), so the same file needs 5 dB more gain on the ReplayGain scale.
pub fn parse_r128(s: &str) -> Option<f32> {
    let q: i32 = s.trim().parse().ok()?;
    Some(q as f32 / 256.0 + 5.0)
}

/// The gain to apply to a track, in dB.
pub fn gain_db(info: &Info, settings: &Settings) -> f32 {
    let (gain, peak) = match settings.mode {
        Mode::Off => return 0.0,
        Mode::Track => (info.track_gain.or(info.album_gain), info.track_peak.or(info.album_peak)),
        Mode::Album => (info.album_gain.or(info.track_gain), info.album_peak.or(info.track_peak)),
    };
    let Some(gain) = gain else { return settings.untagged_db };
    let mut db = gain + settings.preamp_db;
    if settings.prevent_clipping {
        if let Some(peak) = peak {
            // keep peak * 10^(db/20) <= 1
            db = db.min(-20.0 * peak.log10());
        }
    }
    db
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tag_values() {
        assert_eq!(parse_gain("-7.89 dB"), Some(-7.89));
        assert_eq!(parse_gain("+1.5dB"), Some(1.5));
        assert_eq!(parse_gain(" 3 "), Some(3.0));
        assert_eq!(parse_gain("loud"), None);
        assert_eq!(parse_peak("0.988525"), Some(0.988525));
        assert_eq!(parse_peak("-1"), None);
        // -2560 / 256 = -10 dB at -23 LUFS = -5 dB on the ReplayGain scale
        assert_eq!(parse_r128("-2560"), Some(-5.0));
    }

    #[test]
    fn picks_mode_with_fallbacks() {
        let both = Info { track_gain: Some(-8.0), album_gain: Some(-6.0), ..Default::default() };
        let s = |mode| Settings { mode, prevent_clipping: false, ..Default::default() };
        assert_eq!(gain_db(&both, &s(Mode::Track)), -8.0);
        assert_eq!(gain_db(&both, &s(Mode::Album)), -6.0);
        assert_eq!(gain_db(&both, &s(Mode::Off)), 0.0);
        let track_only = Info { track_gain: Some(-8.0), ..Default::default() };
        assert_eq!(gain_db(&track_only, &s(Mode::Album)), -8.0, "album falls back to track");
        let untagged = Settings { untagged_db: -6.0, ..s(Mode::Track) };
        assert_eq!(gain_db(&Info::default(), &untagged), -6.0);
    }

    #[test]
    fn prevent_clipping_respects_the_peak() {
        // +6 dB on a track peaking at 0.8 would clip; it may only rise to 1/0.8 (+1.94 dB)
        let info = Info { track_gain: Some(6.0), track_peak: Some(0.8), ..Default::default() };
        let on = Settings { prevent_clipping: true, ..Default::default() };
        assert!((gain_db(&info, &on) - 1.938).abs() < 0.01);
        let off = Settings { prevent_clipping: false, ..on };
        assert_eq!(gain_db(&info, &off), 6.0);
        // cuts are never limited
        let quiet = Info { track_gain: Some(-9.0), track_peak: Some(1.0), ..Default::default() };
        assert_eq!(gain_db(&quiet, &Settings::default()), -9.0);
    }
}
