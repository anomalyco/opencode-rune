//! The model picker's order: newest models first, and how search breaks ties.

use opencode_kit::model::Model;

use super::ModelPrefs;

/// The row to keep when a provider lists one model under two ids (an alias and its version, as
/// Claude's `opus` and `claude-opus-5-5`): the session's model, then a favorite, then a recent
/// pick, then the better search match.
pub(super) fn row_pref(m: &Model, score: i64, current: &str, prefs: &ModelPrefs) -> (u8, i64) {
    let rank = if m.key == current { 3 } else if prefs.is_favorite(&m.key) { 2 }
        else if prefs.recent.iter().any(|k| *k == m.key) { 1 } else { 0 };
    (rank, score)
}

/// Where `search::score`'s match kinds begin (`model_search.rs:10-14`: a prefix scores 20_000, a
/// substring 10_000, letters in order under 5_000) and the most its name-length bonus adds
/// (`200 - len`, `model_search.rs:52-54`).
const PREFIX_SCORE: i64 = 20_000;
const CONTAINS_SCORE: i64 = 10_000;
const LENGTH_BONUS: i64 = 200;

/// A match's kind: 2 for a prefix, 1 for a substring, 0 for letters in order.
pub(super) fn match_kind(score: i64) -> u8 {
    if score >= PREFIX_SCORE { 2 } else if score >= CONTAINS_SCORE { 1 } else { 0 }
}

/// Two matches of one kind closer than the name-length bonus differ only by the shorter name
/// (20194 against 20192 is a tie, not a better match), so the newest model leads.
pub(super) fn tied(a: i64, b: i64) -> bool {
    (a - b).abs() < LENGTH_BONUS
}

/// Newest first: the server's release date when it gives one (0 is no date), else the versions
/// the names spell out. Model names in order: families by name, each family's newest version
/// first, so "Opus 5.5" leads "Opus 5" and "Opus 4.8". Versions are runs of digits and dots.
pub(super) fn newest_first(a: &Model, b: &Model) -> std::cmp::Ordering {
    if a.released != b.released {
        return b.released.cmp(&a.released);
    }
    name_version_first(&a.name, &b.name)
}

fn name_version_first(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    #[derive(PartialEq)]
    enum Tok { Text(String), Num(Vec<u64>) }
    fn toks(s: &str) -> Vec<Tok> {
        let mut out = Vec::new();
        let mut chars = s.chars().peekable();
        while let Some(&c) = chars.peek() {
            if c.is_ascii_digit() {
                let mut run = String::new();
                while let Some(&d) = chars.peek() {
                    if !(d.is_ascii_digit() || d == '.') { break; }
                    run.push(d);
                    chars.next();
                }
                out.push(Tok::Num(run.split('.').filter(|p| !p.is_empty()).filter_map(|p| p.parse().ok()).collect()));
            } else {
                let mut run = String::new();
                while let Some(&d) = chars.peek() {
                    if d.is_ascii_digit() { break; }
                    run.extend(d.to_lowercase());
                    chars.next();
                }
                out.push(Tok::Text(run));
            }
        }
        out
    }
    let (ta, tb) = (toks(a), toks(b));
    for (x, y) in ta.iter().zip(&tb) {
        let o = match (x, y) {
            (Tok::Text(x), Tok::Text(y)) => x.cmp(y),
            (Tok::Num(x), Tok::Num(y)) => y.cmp(x),
            (Tok::Num(_), Tok::Text(_)) => Ordering::Less,
            (Tok::Text(_), Tok::Num(_)) => Ordering::Greater,
        };
        if o != Ordering::Equal { return o; }
    }
    ta.len().cmp(&tb.len()).then_with(|| rune::text::compare_names(a, b))
}
