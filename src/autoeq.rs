//! Finding headphone correction profiles in AutoEq (github.com/jaakkopasanen/AutoEq): thousands
//! of headphones and IEMs measured by oratory1990, Crinacle and others, with ready-made
//! parametric EQ profiles. Only touched when you search; the list is cached for a week.

use std::time::{Duration, SystemTime};

use crate::eq::{self, Correction};

const RESULTS: &str = "https://raw.githubusercontent.com/jaakkopasanen/AutoEq/master/results";
const INDEX_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub name: String,
    /// Who measured it, e.g. "oratory1990" or "crinacle on GRAS 43AG-7".
    pub source: String,
    /// URL-encoded folder under `results/`, e.g. "oratory1990/over-ear/Sennheiser%20HD%20560S".
    path: String,
}

/// Parses AutoEq's results/INDEX.md: lines like
/// `- [Sennheiser HD 560S](./oratory1990/over-ear/Sennheiser%20HD%20560S) by oratory1990`.
pub fn parse_index(md: &str) -> Vec<Entry> {
    md.lines()
        .filter_map(|line| {
            let rest = line.trim().strip_prefix("- [")?;
            let (name, rest) = rest.split_once("](")?;
            let (path, rest) = rest.split_once(')')?;
            let source = rest.trim().strip_prefix("by ").unwrap_or("").trim();
            Some(Entry {
                name: name.to_string(),
                source: source.to_string(),
                path: path.trim_start_matches("./").to_string(),
            })
        })
        .collect()
}

/// Lower-case, without spaces or dashes, so "hd560s" finds "HD 560S" and "hd-560s".
fn squash(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// Entries matching every word of `query`, best first (names starting with the query, then
/// oratory1990's measurements, then shorter names). At most `limit`.
pub fn search<'a>(entries: &'a [Entry], query: &str, limit: usize) -> Vec<&'a Entry> {
    let words: Vec<String> = query.split_whitespace().map(squash).filter(|w| !w.is_empty()).collect();
    if words.is_empty() {
        return Vec::new();
    }
    let whole = squash(query);
    let mut hits: Vec<&Entry> = entries
        .iter()
        .filter(|e| {
            let name = squash(&e.name);
            words.iter().all(|w| name.contains(w.as_str()))
        })
        .collect();
    hits.sort_by_key(|e| {
        let name = squash(&e.name);
        (
            !name.starts_with(&whole) && !name.contains(&whole),
            !e.source.starts_with("oratory1990"),
            e.name.len(),
        )
    });
    hits.truncate(limit);
    hits
}

/// The headphone list, from the cache when it's under a week old, otherwise downloaded.
pub fn load_index() -> Result<Vec<Entry>, String> {
    let file = crate::online::cache_dir().join("autoeq-index.md");
    let fresh = std::fs::metadata(&file)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age < INDEX_MAX_AGE);
    if fresh {
        if let Ok(md) = std::fs::read_to_string(&file) {
            let entries = parse_index(&md);
            if !entries.is_empty() {
                return Ok(entries);
            }
        }
    }
    let bytes = crate::online::download(&format!("{RESULTS}/INDEX.md"))?;
    let md = String::from_utf8_lossy(&bytes).into_owned();
    let entries = parse_index(&md);
    if entries.is_empty() {
        return Err("AutoEq's headphone list came back empty".into());
    }
    let _ = std::fs::write(&file, md);
    Ok(entries)
}

/// Downloads an entry's parametric EQ profile.
pub fn fetch_profile(entry: &Entry) -> Result<Correction, String> {
    let folder = entry.path.rsplit('/').next().unwrap_or("");
    let url = format!("{RESULTS}/{}/{folder}%20ParametricEQ.txt", entry.path);
    let bytes = crate::online::download(&url)?;
    let (preamp_db, filters, _) = eq::parse_parametric(&String::from_utf8_lossy(&bytes))?;
    Ok(Correction { name: entry.name.clone(), source: entry.source.clone(), preamp_db, filters, device: None })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "# Index
This is a list of all equalization profiles.

- [HIFIMAN HE560](./oratory1990/over-ear/HIFIMAN%20HE560) by oratory1990
- [Sennheiser HD 560 Ovation II](./Innerfidelity/over-ear/Sennheiser%20HD%20560%20Ovation%20II) by Innerfidelity
- [Sennheiser HD 560S](./crinacle/GRAS%2043AG-7%20over-ear/Sennheiser%20HD%20560S) by crinacle on GRAS 43AG-7
- [Sennheiser HD 560S](./oratory1990/over-ear/Sennheiser%20HD%20560S) by oratory1990
- [1MORE Aero (ANC Off)](./HypetheSonics/GRAS%20RA0045%20in-ear/1MORE%20Aero%20(ANC%20Off)) by HypetheSonics on GRAS RA0045
";

    #[test]
    fn parses_the_index() {
        let e = parse_index(SAMPLE);
        assert_eq!(e.len(), 5);
        assert_eq!(e[3].name, "Sennheiser HD 560S");
        assert_eq!(e[3].source, "oratory1990");
        assert_eq!(e[3].path, "oratory1990/over-ear/Sennheiser%20HD%20560S");
        assert_eq!(e[4].name, "1MORE Aero (ANC Off)");
    }

    #[test]
    fn finds_headphones_however_they_are_typed() {
        let e = parse_index(SAMPLE);
        for q in ["hd 560s", "HD560S", "sennheiser 560s", "hd-560s"] {
            let hits = search(&e, q, 10);
            assert_eq!(hits.len(), 2, "query {q:?}");
            assert!(hits.iter().all(|h| h.name == "Sennheiser HD 560S"));
            assert_eq!(hits[0].source, "oratory1990", "oratory1990 ranks first");
        }
        assert!(search(&e, "", 10).is_empty());
        assert_eq!(search(&e, "560", 10).len(), 4);
    }
}

