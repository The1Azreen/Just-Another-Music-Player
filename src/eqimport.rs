//! Reads headphone EQ exported by other apps into a correction profile:
//! - Equalizer APO / Peace configs and AutoEq `ParametricEQ.txt` / `FixedBandEQ.txt`
//!   (`Preamp:` and `Filter:` lines, REW's filter export too);
//! - GraphicEQ curves (AutoEq `GraphicEQ.txt`, Wavelet, `GraphicEQ:` lines in APO configs);
//! - EasyEffects presets (JSON);
//! - plain frequency / gain tables (CSV, TSV, REW / Squiglink exports, AutoEq's CSV).
//!
//! Curves are turned into peaking filters by `eq::fit_curve`.

use crate::eq::{fit_curve, Filter, FilterKind};

#[derive(Debug)]
pub struct Imported {
    pub preamp_db: f32,
    pub filters: Vec<Filter>,
    /// Lines / bands JAMP can't apply (low-pass, notch, the right channel's own filters...).
    pub skipped: usize,
    /// For curves: how closely the fitted filters follow it (worst error, dB).
    pub fit_error_db: Option<f32>,
    pub format: &'static str,
}

pub fn parse(text: &str) -> Result<Imported, String> {
    let text = text.trim_start_matches('\u{feff}');
    let trimmed = text.trim_start();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return easy_effects(trimmed);
    }
    if let Some(found) = apo(text)? {
        return Ok(found);
    }
    if let Some(found) = table(text)? {
        return Ok(found);
    }
    Err("no EQ found. Supported: Equalizer APO / AutoEq ParametricEQ (\"Filter 1: ON PK Fc 100 Hz Gain -3 dB Q 1.0\"), \
         GraphicEQ / Wavelet, EasyEffects presets and frequency,gain CSV tables"
        .into())
}

fn number(s: Option<&str>) -> Option<f32> {
    s?.trim().trim_end_matches([',', ';']).parse::<f32>().ok().filter(|v| v.is_finite())
}

/// Equalizer APO's config language (also Peace, AutoEq, REW). None when it has none of it.
fn apo(text: &str) -> Result<Option<Imported>, String> {
    let mut preamp = 0.0;
    let mut filters = Vec::new();
    let mut curve: Vec<(f32, f32)> = Vec::new();
    let mut skipped = 0;
    let mut found = false;
    // `Channel: R` (etc.) makes the lines that follow apply to other channels only; JAMP uses
    // one profile for both ears, so it follows the left / all-channel lines.
    let mut this_channel = true;
    for line in text.lines().map(str::trim) {
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("channel:") {
            this_channel = rest.split_whitespace().any(|c| matches!(c, "all" | "l" | "1"));
            continue;
        }
        if let Some(rest) = lower.strip_prefix("preamp:") {
            let v = number(rest.split_whitespace().next()).ok_or("couldn't read the preamp")?;
            if this_channel {
                preamp += v; // several Preamp lines add up
            }
            found = true;
            continue;
        }
        if let Some(rest) = line.get("graphiceq:".len()..).filter(|_| lower.starts_with("graphiceq:")) {
            found = true;
            if !this_channel {
                skipped += 1;
                continue;
            }
            for pair in rest.split(';') {
                let mut w = pair.split_whitespace();
                if let (Some(f), Some(g)) = (number(w.next()), number(w.next())) {
                    curve.push((f, g));
                }
            }
            continue;
        }
        if !lower.starts_with("filter") {
            continue;
        }
        let words: Vec<&str> = line.split_whitespace().collect();
        let Some(on) = words.iter().position(|w| w.eq_ignore_ascii_case("on") || w.eq_ignore_ascii_case("off")) else {
            continue;
        };
        found = true;
        if words[on].eq_ignore_ascii_case("off") {
            continue;
        }
        let kind = match words.get(on + 1).map(|w| w.to_ascii_uppercase()).as_deref() {
            Some("PK" | "PEQ" | "MODAL") => FilterKind::Peak,
            Some("LS" | "LSC" | "LSQ") => FilterKind::LowShelf,
            Some("HS" | "HSC" | "HSQ") => FilterKind::HighShelf,
            Some("NONE") | None => continue, // REW's unused slots
            _ => {
                skipped += 1; // low/high-pass, notch, all-pass... not used by correction profiles
                continue;
            }
        };
        if !this_channel {
            skipped += 1;
            continue;
        }
        let after = |key: &str| words.iter().position(|w| w.eq_ignore_ascii_case(key)).and_then(|i| number(words.get(i + 1).copied()));
        let (Some(freq), Some(gain_db)) = (after("Fc"), after("Gain")) else {
            skipped += 1;
            continue;
        };
        // Q, or a bandwidth in octaves ("BW Oct 1.0")
        let bw_q = words
            .iter()
            .position(|w| w.eq_ignore_ascii_case("BW"))
            .and_then(|i| number(words.get(i + 2).copied()))
            .filter(|n| *n > 0.0)
            .map(|n| 2f32.powf(n / 2.0) / (2f32.powf(n) - 1.0));
        let q = after("Q").or(bw_q).unwrap_or(std::f32::consts::FRAC_1_SQRT_2);
        if freq <= 0.0 || q <= 0.0 {
            skipped += 1;
            continue;
        }
        filters.push(Filter { kind, freq, gain_db, q });
    }
    if !found {
        return Ok(None);
    }
    let mut fit_error_db = None;
    let mut format = "Equalizer APO";
    if !curve.is_empty() {
        let (pre, fitted, worst) = fit_curve(&curve).ok_or("the GraphicEQ curve needs at least two points")?;
        preamp += pre;
        filters.extend(fitted);
        fit_error_db = Some(worst);
        format = "GraphicEQ";
    }
    if filters.is_empty() && preamp == 0.0 {
        return Err("no filters found (all were off or of unsupported types)".into());
    }
    Ok(Some(Imported { preamp_db: preamp, filters, skipped, fit_error_db, format }))
}

/// A frequency / gain table. With a header row it picks the EQ column (AutoEq's CSV has
/// several); otherwise the first two numbers on each line.
fn table(text: &str) -> Result<Option<Imported>, String> {
    let split = |line: &str| -> Vec<String> {
        line.split([',', ';', '\t', ' ']).map(str::trim).filter(|w| !w.is_empty()).map(str::to_string).collect()
    };
    let mut column = 1;
    let mut points = Vec::new();
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with(['#', '*', '/']) {
            continue;
        }
        let cells = split(line);
        let nums: Vec<Option<f32>> = cells.iter().map(|c| number(Some(c))).collect();
        if nums.first().copied().flatten().is_none() {
            // a header: prefer the column that holds an EQ rather than a measurement
            let names: Vec<String> = cells.iter().map(|c| c.to_ascii_lowercase()).collect();
            if let Some(i) = ["equalization", "eq", "gain", "fixed_band_eq", "parametric_eq"]
                .iter()
                .find_map(|want| names.iter().position(|n| n == want))
            {
                column = i;
            }
            continue;
        }
        if let (Some(Some(f)), Some(Some(g))) = (nums.first(), nums.get(column)) {
            points.push((*f, *g));
        }
    }
    if points.len() < 5 {
        return Ok(None);
    }
    let (preamp_db, filters, worst) = fit_curve(&points).ok_or("the curve needs at least two points")?;
    Ok(Some(Imported { preamp_db, filters, skipped: 0, fit_error_db: Some(worst), format: "frequency response table" }))
}

/// An EasyEffects preset: the (left channel's) bands of its equalizer plugin.
fn easy_effects(text: &str) -> Result<Imported, String> {
    use serde_json::Value;
    let root: Value = serde_json::from_str(text).map_err(|e| format!("not valid JSON ({e})"))?;
    // find the equalizer: an object with "left": { "band0": ... }
    fn find(v: &Value) -> Option<&serde_json::Map<String, Value>> {
        match v {
            Value::Object(m) => {
                if m.get("left").and_then(|l| l.get("band0")).is_some() {
                    return Some(m);
                }
                m.values().find_map(find)
            }
            Value::Array(a) => a.iter().find_map(find),
            _ => None,
        }
    }
    let eq = find(&root).ok_or("no equalizer found in this JSON (expected an EasyEffects preset)")?;
    let num = |v: Option<&Value>| v.and_then(Value::as_f64).map(|n| n as f32);
    let preamp = num(eq.get("input-gain")).unwrap_or(0.0) + num(eq.get("output-gain")).unwrap_or(0.0);
    let left = &eq["left"];
    let count = eq.get("num-bands").and_then(Value::as_u64).unwrap_or(u64::MAX);
    let mut filters = Vec::new();
    let mut skipped = 0;
    for i in 0..count.min(64) {
        let Some(band) = left.get(format!("band{i}")) else { break };
        if band.get("mute").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let kind = match band.get("type").and_then(Value::as_str).unwrap_or("Bell") {
            "Bell" => FilterKind::Peak,
            "Lo-shelf" => FilterKind::LowShelf,
            "Hi-shelf" => FilterKind::HighShelf,
            "Off" => continue,
            _ => {
                skipped += 1;
                continue;
            }
        };
        let (Some(freq), Some(gain_db)) = (num(band.get("frequency")), num(band.get("gain"))) else {
            skipped += 1;
            continue;
        };
        let q = num(band.get("q")).filter(|q| *q > 0.0).unwrap_or(std::f32::consts::FRAC_1_SQRT_2);
        if freq > 0.0 {
            filters.push(Filter { kind, freq, gain_db, q });
        }
    }
    if filters.is_empty() {
        return Err("the EasyEffects equalizer has no bands JAMP can use".into());
    }
    Ok(Imported { preamp_db: preamp, filters, skipped, fit_error_db: None, format: "EasyEffects" })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eq::{correction_db, Correction};

    #[test]
    fn reads_autoeq_parametric_profiles() {
        let p = parse(crate::eq::tests::HD560S).unwrap();
        assert_eq!((p.preamp_db, p.filters.len(), p.skipped, p.format), (-6.6, 10, 0, "Equalizer APO"));
        assert_eq!(p.filters[0], Filter { kind: FilterKind::LowShelf, freq: 105.0, gain_db: 9.0, q: 0.70 });
        assert_eq!(p.filters[5].kind, FilterKind::HighShelf);
        // OFF filters and unsupported types are skipped, not fatal
        let p = parse("Filter 1: OFF PK Fc 100 Hz Gain 3 dB Q 1\nFilter 2: ON LP Fc 20000 Hz\nFilter 3: ON PK Fc 1000 Hz Gain -2 dB Q 1.4").unwrap();
        assert_eq!((p.filters.len(), p.skipped), (1, 1));
        assert!(parse("just some text").is_err());
    }

    #[test]
    fn reads_apo_and_rew_quirks() {
        let text = "\u{feff}# Peace config\nPreamp: -3 dB\nPreamp: -1.5 dB\nInclude: other.txt\n\
            Filter: ON PK Fc 200 Hz Gain 2 dB BW Oct 1.0\n\
            Filter  2: ON  None\n\
            Filter  3: ON  PK       Fc   63.50 Hz  Gain  -3.50 dB  Q  4.000\n\
            Channel: R\nFilter: ON PK Fc 5000 Hz Gain 6 dB Q 2\nChannel: all\nFilter: ON HS Fc 8000 Hz Gain -2 dB\n";
        let p = parse(text).unwrap();
        assert_eq!(p.preamp_db, -4.5);
        assert_eq!(p.filters.len(), 3, "{:?}", p.filters);
        assert!((p.filters[0].q - 1.414).abs() < 0.01, "1 octave = Q 1.41, got {}", p.filters[0].q);
        assert_eq!(p.filters[1], Filter { kind: FilterKind::Peak, freq: 63.5, gain_db: -3.5, q: 4.0 });
        assert_eq!(p.filters[2].kind, FilterKind::HighShelf);
        assert_eq!(p.skipped, 1, "the right-channel-only filter");
    }

    /// AutoEq's GraphicEQ.txt for the HD 560S (oratory1990), verbatim.
    const HD560S_GRAPHIC: &str = "GraphicEQ: 20 -0.2; 21 -0.2; 22 -0.2; 23 -0.2; 24 -0.2; 26 -0.4; 27 -0.6; 29 -0.9; 30 -1.1; 32 -1.4; 34 -1.7; 36 -2.0; 38 -2.2; 40 -2.4; 43 -2.7; 45 -2.9; 48 -3.1; 50 -3.2; 53 -3.4; 56 -3.5; 59 -3.6; 63 -3.6; 66 -3.7; 70 -3.9; 74 -4.0; 78 -4.0; 83 -4.1; 87 -4.3; 92 -4.5; 97 -4.8; 103 -5.2; 109 -5.4; 115 -5.7; 121 -5.9; 128 -6.1; 136 -6.3; 143 -6.4; 151 -6.5; 160 -6.7; 169 -6.8; 178 -6.9; 188 -7.0; 199 -7.0; 210 -7.1; 222 -7.0; 235 -7.0; 248 -6.9; 262 -6.7; 277 -6.6; 292 -6.5; 309 -6.3; 326 -6.3; 345 -6.2; 364 -6.1; 385 -6.1; 406 -6.1; 429 -6.1; 453 -6.1; 479 -6.1; 506 -6.1; 534 -6.1; 565 -6.1; 596 -6.1; 630 -6.0; 665 -6.0; 703 -6.0; 743 -6.0; 784 -6.3; 829 -6.6; 875 -6.8; 924 -7.0; 977 -7.2; 1032 -7.4; 1090 -7.5; 1151 -7.6; 1216 -7.6; 1284 -7.5; 1357 -7.4; 1433 -7.2; 1514 -6.9; 1599 -6.4; 1689 -6.0; 1784 -5.7; 1885 -5.5; 1991 -5.5; 2103 -5.7; 2221 -5.9; 2347 -6.1; 2479 -6.1; 2618 -6.2; 2766 -6.5; 2921 -6.8; 3086 -6.9; 3260 -6.7; 3443 -6.3; 3637 -5.5; 3842 -5.1; 4058 -6.3; 4287 -7.9; 4528 -8.0; 4783 -7.2; 5052 -6.7; 5337 -6.8; 5637 -7.0; 5955 -6.6; 6290 -5.5; 6644 -4.5; 7018 -4.2; 7414 -4.0; 7831 -3.5; 8272 -2.9; 8738 -2.5; 9230 -2.3; 9749 -2.3; 10298 -2.4; 10878 -3.0; 11490 -3.8; 12137 -4.7; 12821 -5.8; 13543 -7.0; 14305 -8.4; 15110 -10.0; 15961 -11.8; 16860 -13.7; 17809 -15.8; 18812 -18.1; 19871 -20.5";

    #[test]
    fn reads_graphic_eq_curves() {
        let p = parse(HD560S_GRAPHIC).unwrap();
        assert_eq!(p.format, "GraphicEQ");
        let worst = p.fit_error_db.unwrap();
        assert!(worst < 1.0, "fitted within {worst:.2} dB");
        let c = Correction { preamp_db: p.preamp_db, filters: p.filters, ..Default::default() };
        // the curve's own points
        for (f, want) in [(20.0, -0.2), (50.0, -3.2), (103.0, -5.2), (188.0, -7.0)] {
            let got = correction_db(&c, f, 44_100, true);
            assert!((got - want).abs() < 0.5, "{f} Hz: {got:.2} dB, GraphicEQ says {want}");
        }
    }

    #[test]
    fn reads_tables() {
        // AutoEq CSV: uses the equalization column, not the raw measurement
        let mut csv = String::from("frequency,raw,error,equalization\n");
        for i in 0..50 {
            let f = 20.0 * 1000f32.powf(i as f32 / 49.0);
            csv += &format!("{f:.1},{:.1},0,{:.1}\n", 40.0, if f < 1000.0 { 3.0 } else { -2.0 });
        }
        let p = parse(&csv).unwrap();
        let c = Correction { preamp_db: p.preamp_db, filters: p.filters, ..Default::default() };
        assert!((correction_db(&c, 100.0, 44_100, true) - 3.0).abs() < 0.5);
        assert!((correction_db(&c, 8000.0, 44_100, true) + 2.0).abs() < 0.5);
        // bare two-column, tab separated
        let tsv: String = (0..20).map(|i| format!("{}\t{}\n", 20 * (i + 1) * (i + 1), -1.0)).collect();
        let p = parse(&tsv).unwrap();
        assert!((p.preamp_db + 1.0).abs() < 0.01 && p.filters.is_empty(), "flat -1 dB is just a preamp");
    }

    #[test]
    fn reads_easy_effects_presets() {
        let json = r#"{"output":{"blocklist":[],"equalizer#0":{"bypass":false,"input-gain":-6.6,"output-gain":0.0,
            "left":{"band0":{"frequency":105.0,"gain":9.0,"mode":"RLC (BT)","mute":false,"q":0.7,"slope":"x1","solo":false,"type":"Lo-shelf"},
                    "band1":{"frequency":8983.0,"gain":4.4,"mute":false,"q":2.63,"type":"Bell"},
                    "band2":{"frequency":10000.0,"gain":-3.9,"mute":false,"q":0.7,"type":"Hi-shelf"},
                    "band3":{"frequency":20000.0,"gain":0.0,"mute":false,"q":0.7,"type":"Lo-pass"},
                    "band4":{"frequency":1000.0,"gain":5.0,"mute":true,"q":1.0,"type":"Bell"},
                    "band5":{"frequency":2000.0,"gain":5.0,"mute":false,"q":1.0,"type":"Bell"}},
            "right":{},"mode":"IIR","num-bands":5,"split-channels":false},"plugins_order":["equalizer#0"]}}"#;
        let p = parse(json).unwrap();
        assert_eq!(p.format, "EasyEffects");
        assert_eq!(p.preamp_db, -6.6);
        let kinds: Vec<_> = p.filters.iter().map(|f| f.kind).collect();
        assert_eq!(kinds, [FilterKind::LowShelf, FilterKind::Peak, FilterKind::HighShelf], "muted / past num-bands left out");
        assert_eq!(p.skipped, 1, "the low-pass");
        assert!(parse("{\"not\": \"an eq\"}").is_err());
    }
}
