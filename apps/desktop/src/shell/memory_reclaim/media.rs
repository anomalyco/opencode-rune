//! Active-route Markdown media scanner for `memory_reclaim`.
//!
//! `Diagrams::rest()` clears all non-open `seen` snapshots (breaking expand until next layout) and
//! `rune_kit::math::Client::rest()` clears every cached `Ready` bitmap when all windows rest.
//! Scanning only the currently displayed session transcript (skipping non-media fenced code blocks
//! and inline code spans) lets both caches reclaim while background tabs remain open without
//! flickering visible equations or breaking expand buttons on the active session.

use opencode_kit::model::{Message, Part, Transcript};

/// Whether the currently displayed session transcript may paint mermaid diagrams or math formulas.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ActiveMedia {
    pub(super) has_mermaid: bool,
    pub(super) has_math: bool,
}

impl ActiveMedia {
    pub(super) const BOTH: Self = Self { has_mermaid: true, has_math: true };

    pub(super) fn merge(&mut self, other: Self) {
        self.has_mermaid |= other.has_mermaid;
        self.has_math |= other.has_math;
    }

    /// Scans the active route session (and any held `opening.from` session) on `active_server`.
    /// Returns `true` when `active_server` owns `route_id`.
    pub(super) fn scan_server(
        &mut self,
        active_server: &opencode_kit::servers::ServerKey,
        route_id: Option<&str>,
        opening_from: Option<&(opencode_kit::servers::ServerKey, String)>,
        opening: Option<&crate::session_pages::Opening>,
        transcripts: &std::collections::HashMap<String, Transcript>,
        check_mermaid: bool,
    ) -> bool {
        let mut saw_route = false;
        if let Some(rid) = route_id {
            saw_route = true;
            match transcripts.get(rid) {
                Some(t) => self.scan_transcript(t, check_mermaid, true),
                None => self.merge(Self::BOTH),
            }
        }
        let cross = opening_from.filter(|(srv, _)| srv == active_server).map(|(_, id)| id.as_str());
        let local = opening.and_then(|o| match &o.from {
            crate::Route::Session { server, id } if server == active_server => Some(id.as_str()),
            _ => None,
        });
        for held in [cross, local].into_iter().flatten() {
            if Some(held) != route_id
                && let Some(t) = transcripts.get(held)
            {
                self.scan_transcript(t, check_mermaid, true);
            }
        }
        saw_route
    }

    pub(super) fn scan_transcript(&mut self, transcript: &Transcript, check_mermaid: bool, check_math: bool) {
        let want_mermaid = check_mermaid && !self.has_mermaid;
        let want_math = check_math && !self.has_math;
        if !want_mermaid && !want_math {
            return;
        }
        for msg in &transcript.messages {
            match msg {
                Message::Assistant(a) => self.scan_parts(&a.parts, check_mermaid, check_math),
                Message::Note { step, .. } => self.scan_parts(&step.parts, check_mermaid, check_math),
                Message::Compaction(c) => self.scan_body(&c.summary, check_mermaid, check_math),
                Message::User { .. } | Message::Notice(_) => {}
            }
            if (!check_mermaid || self.has_mermaid) && (!check_math || self.has_math) {
                return;
            }
        }
    }

    fn scan_parts(&mut self, parts: &[Part], check_mermaid: bool, check_math: bool) {
        for part in parts {
            let body = match part {
                Part::Text { text } | Part::Reasoning { text, .. } => text.as_str(),
                Part::Tool { .. } => continue,
            };
            self.scan_body(body, check_mermaid, check_math);
            if (!check_mermaid || self.has_mermaid) && (!check_math || self.has_math) {
                return;
            }
        }
    }

    fn scan_body(&mut self, body: &str, check_mermaid: bool, check_math: bool) {
        let need_mermaid = check_mermaid && !self.has_mermaid
            && (body.contains("```") || body.contains("~~~"))
            && body.as_bytes().windows(7).any(|w| w.eq_ignore_ascii_case(b"mermaid"));
        let need_math = check_math && !self.has_math && rune_kit::math::may_have_math(body);
        if !need_mermaid && !need_math {
            return;
        }
        let mut fence: Option<(u8, usize)> = None;
        let mut saw_solo_dollar = false;
        for line in body.lines() {
            let trimmed = strip_blockquote_prefix(line).trim_start_matches([' ', '\t']);
            if let Some((ch, min_len)) = fence {
                let run = leading_run(trimmed.as_bytes(), ch);
                if run >= min_len && trimmed[run..].trim().is_empty() {
                    fence = None;
                }
                continue;
            }
            if let Some((ch, len, info)) = parse_fence_open(trimmed) {
                let lang = info
                    .trim_start_matches([' ', '\t'])
                    .split(|c: char| c.is_whitespace() || c == ',')
                    .next()
                    .unwrap_or("");
                if need_mermaid && lang.eq_ignore_ascii_case("mermaid") {
                    self.has_mermaid = true;
                }
                if need_math && rune_kit::math::is_math_fence(Some(lang)) {
                    self.has_math = true;
                }
                fence = Some((ch, len));
                if (!need_mermaid || self.has_mermaid) && (!need_math || self.has_math) {
                    return;
                }
                continue;
            }
            if need_math && !self.has_math {
                let t = trimmed.trim_end();
                if t == "$" {
                    if saw_solo_dollar {
                        self.has_math = true;
                    } else {
                        saw_solo_dollar = true;
                    }
                } else if line_may_have_inline_math(t) {
                    self.has_math = true;
                }
                if (!need_mermaid || self.has_mermaid) && self.has_math {
                    return;
                }
            }
        }
    }
}

fn strip_blockquote_prefix(mut line: &str) -> &str {
    loop {
        let rest = line.trim_start_matches([' ', '\t']);
        let Some(after) = rest.strip_prefix('>') else {
            return rest;
        };
        line = after;
    }
}

fn leading_run(bytes: &[u8], ch: u8) -> usize {
    bytes.iter().take_while(|&&b| b == ch).count()
}

fn parse_fence_open(trimmed: &str) -> Option<(u8, usize, &str)> {
    let bytes = trimmed.as_bytes();
    let &ch = bytes.first()?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let len = leading_run(bytes, ch);
    if len < 3 {
        return None;
    }
    let info = &trimmed[len..];
    if ch == b'`' && info.contains('`') {
        return None;
    }
    Some((ch, len, info))
}

/// Conservative check for inline/display math on one non-code line outside backtick code spans.
fn line_may_have_inline_math(line: &str) -> bool {
    let b = line.as_bytes();
    let n = b.len();
    let mut i = 0;
    let mut open_dollar = false;
    let mut open_paren = false;
    while i < n {
        match b[i] {
            b'\\' => {
                if i + 1 < n {
                    match b[i + 1] {
                        b'[' => return true,
                        b'(' => open_paren = true,
                        b')' if open_paren => return true,
                        _ => {}
                    }
                    i += 2;
                } else {
                    i += 1;
                }
            }
            b'`' => {
                let run = leading_run(&b[i..], b'`');
                if let Some(close) = find_closing_backticks(b, i + run, run) {
                    i = close;
                } else {
                    i += run;
                }
            }
            b'$' => {
                if i + 1 < n && b[i + 1] == b'$' {
                    return true;
                }
                let prev_non_ws = i > 0 && !b[i - 1].is_ascii_whitespace();
                let next_non_ws = i + 1 < n && !b[i + 1].is_ascii_whitespace();
                if open_dollar && prev_non_ws {
                    return true;
                }
                if next_non_ws {
                    open_dollar = true;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    false
}

fn find_closing_backticks(b: &[u8], mut i: usize, want: usize) -> Option<usize> {
    while i < b.len() {
        if b[i] == b'`' {
            let run = leading_run(&b[i..], b'`');
            if run == want {
                return Some(i + run);
            }
            i += run;
        } else {
            i += 1;
        }
    }
    None
}
