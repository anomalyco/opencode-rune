//! Lossless GFM Markdown table readability pass for `TableLook::ConsoleV2`.
//!
//! Runs outside fenced code blocks with a zero-allocation fast path when a reply contains no
//! table:
//! - Binds a non-breaking space (`\u{00A0}`) between numeric values and common engineering units
//!   inside table cells so `224 MB` or `4.79 ms` never splits across wrapped lines.
//! - Promotes plain unaligned (`---`) column separators to right-aligned (`---:`) when at least
//!   65 % of non-empty body cells in that column are compact numeric, unit, delta, or dash values.

use std::borrow::Cow;

use opencode_ui::readability::{TableLook, table_look};

const UNITS: &[&str] = &[
    "KiB", "MiB", "GiB", "TiB", "KB", "MB", "GB", "TB", "ms", "µs", "us", "ns", "sec", "min",
    "hr", "px", "pt", "fps", "Hz", "s", "B",
];

/// Returns `src` enhanced for Markdown table readability when [`TableLook::ConsoleV2`] is active.
pub(crate) fn enhance_tables(src: &str) -> Cow<'_, str> {
    if table_look() != TableLook::ConsoleV2 || !src.contains('|') || !src.contains("--") {
        return Cow::Borrowed(src);
    }
    let lines: Vec<&str> = src.split('\n').collect();
    let mut out: Option<Vec<String>> = None;
    let mut in_fence = false;
    let mut i = 0;

    while i < lines.len() {
        let raw = lines[i];
        let trimmed = raw.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            if let Some(buf) = out.as_mut() {
                buf.push(raw.to_owned());
            }
            i += 1;
            continue;
        }
        if !in_fence && i + 1 < lines.len() && raw.contains('|') && is_sep_line(lines[i + 1]) {
            let mut end = i + 2;
            while end < lines.len() {
                let l = lines[end];
                let t = l.trim();
                if t.is_empty() || !l.contains('|') || t.starts_with("```") || t.starts_with("~~~") {
                    break;
                }
                end += 1;
            }
            if end > i + 2 {
                let (new_head, new_sep, new_body, changed) = rewrite_table(raw, lines[i + 1], &lines[i + 2..end]);
                if changed {
                    let buf = out.get_or_insert_with(|| lines[..i].iter().map(|s| (*s).to_owned()).collect());
                    buf.push(new_head);
                    buf.push(new_sep);
                    buf.extend(new_body);
                    i = end;
                    continue;
                }
            }
        }
        if let Some(buf) = out.as_mut() {
            buf.push(raw.to_owned());
        }
        i += 1;
    }

    match out {
        Some(buf) => Cow::Owned(buf.join("\n")),
        None => Cow::Borrowed(src),
    }
}

fn is_sep_line(line: &str) -> bool {
    let s = line.trim().trim_end_matches('\r');
    if !s.contains('|') || !s.contains('-') {
        return false;
    }
    let inner = s.strip_prefix('|').unwrap_or(s);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    let mut cols = 0usize;
    for part in inner.split('|') {
        let p = part.trim();
        if p.len() < 2 {
            return false;
        }
        let body = p.strip_prefix(':').unwrap_or(p);
        let body = body.strip_suffix(':').unwrap_or(body);
        if body.is_empty() || !body.bytes().all(|b| b == b'-') {
            return false;
        }
        cols += 1;
    }
    cols >= 2
}

fn split_cells(line: &str) -> Vec<&str> {
    let s = line.trim().trim_end_matches('\r');
    let inner = s.strip_prefix('|').unwrap_or(s);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    let mut cells = Vec::new();
    let bytes = inner.as_bytes();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'|' && (i == 0 || bytes[i - 1] != b'\\') {
            cells.push(inner[start..i].trim());
            start = i + 1;
        }
        i += 1;
    }
    cells.push(inner[start..].trim());
    cells
}

/// Replaces ASCII spaces with non-breaking spaces inside short header cells (<= 16 visible chars)
/// so compact labels like ``Avg `work` `` stay on one line while longer descriptive headers wrap.
fn bind_short_header_cells(line: &str) -> String {
    let cr = line.ends_with('\r');
    let cells = split_cells(line);
    let mut out_cells = Vec::with_capacity(cells.len());
    let mut any = false;
    for cell in cells {
        let vis = strip_inline(cell).chars().count();
        if vis > 0 && vis <= 16 && cell.contains(' ') {
            out_cells.push(cell.replace(' ', "\u{00A0}"));
            any = true;
        } else {
            let u = bind_units_in_line(cell);
            if u != cell {
                any = true;
            }
            out_cells.push(u);
        }
    }
    if !any {
        return line.to_owned();
    }
    let mut out = format!("| {} |", out_cells.join(" | "));
    if cr {
        out.push('\r');
    }
    out
}

fn rewrite_table(head_line: &str, sep_line: &str, body_lines: &[&str]) -> (String, String, Vec<String>, bool) {
    let new_head = bind_short_header_cells(head_line);
    let mut changed = new_head != head_line;
    let cr = sep_line.ends_with('\r');
    let sep_cells = split_cells(sep_line);
    let ncols = sep_cells.len();
    let parsed_body: Vec<Vec<&str>> = body_lines.iter().map(|l| split_cells(l)).collect();

    let mut new_sep_cells = Vec::with_capacity(ncols);
    for (ci, raw_sep) in sep_cells.iter().enumerate() {
        let t = raw_sep.trim();
        let explicit = t.starts_with(':') || t.ends_with(':');
        if !explicit && is_numeric_column(&parsed_body, ci) {
            new_sep_cells.push(format!("{t}:"));
            changed = true;
        } else {
            new_sep_cells.push(t.to_owned());
        }
    }

    let mut new_body = Vec::with_capacity(body_lines.len());
    for line in body_lines {
        let bound = bind_units_in_line(line);
        if bound != *line {
            changed = true;
        }
        new_body.push(bound);
    }

    let mut sep_out = format!("| {} |", new_sep_cells.join(" | "));
    if cr {
        sep_out.push('\r');
    }
    (new_head, sep_out, new_body, changed)
}

fn is_numeric_column(rows: &[Vec<&str>], ci: usize) -> bool {
    let mut non_empty = 0usize;
    let mut num_like = 0usize;
    let mut has_digit = false;

    for row in rows {
        let cell = row.get(ci).copied().unwrap_or("");
        let plain = strip_inline(cell);
        if plain.is_empty() {
            continue;
        }
        if plain.chars().count() > 24 {
            return false;
        }
        non_empty += 1;
        if matches!(plain.as_str(), "—" | "–" | "-" | "n/a" | "N/A" | "never" | "none") {
            num_like += 1;
            continue;
        }
        let first = plain.chars().next().unwrap_or(' ');
        let starts_num = first.is_ascii_digit()
            || matches!(first, '+' | '-' | '−' | '~' | '≈' | '<' | '>' | '≤' | '≥' | '$' | '€' | '£');
        let cell_has_digit = plain.bytes().any(|b| b.is_ascii_digit());
        if starts_num && cell_has_digit {
            num_like += 1;
            has_digit = true;
        }
    }
    non_empty > 0 && has_digit && num_like * 100 >= non_empty * 65
}

fn strip_inline(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if !matches!(ch, '`' | '*') {
            out.push(ch);
        }
    }
    out.trim().to_owned()
}

fn bind_units_in_line(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len() + 8);
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b' ' && i > 0 && bytes[i - 1].is_ascii_digit() {
            let rest = &line[i + 1..];
            if starts_with_unit(rest) {
                out.push('\u{00A0}');
                i += 1;
                continue;
            }
        }
        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn starts_with_unit(rest: &str) -> bool {
    for unit in UNITS {
        if let Some(after) = rest.strip_prefix(unit) {
            let next = after.chars().next();
            if next.is_none_or(|c| !c.is_alphanumeric() && c != '_') {
                return true;
            }
        }
    }
    false
}