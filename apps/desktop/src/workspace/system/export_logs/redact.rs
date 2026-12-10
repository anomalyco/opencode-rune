//! Central export-time anonymizer and secret scrubber for `Export Logs`.
//!
//! Every text log, JSONL file, structured diagnostic JSON, and manifest path passes through
//! [`Redactor`] before bytes enter the `.zip` archive. Pure-Rust linear byte/ASCII scanning:
//! zero regex dependencies, zero ReDoS surface, zero `unsafe`, and UTF-8 boundary safe.

use std::path::Path;

use serde_json::{Map, Value};

use super::redact_secrets;

/// Deterministic export-time scrubber configured with the current user's home directory.
pub(super) struct Redactor {
    /// Home path variants ordered longest-first (raw, slash/backslash, JSON-escaped, percent-encoded).
    home_variants: Vec<String>,
}

impl Redactor {
    /// Builds a [`Redactor`] seeded with the current OS home directory.
    pub(super) fn new(home: &str) -> Self {
        let trimmed = home.trim_end_matches(['/', '\\']);
        let mut variants = Vec::new();
        if trimmed.len() >= 3 {
            let fwd = trimmed.replace('\\', "/");
            let back = trimmed.replace('/', "\\");
            let back_escaped = back.replace('\\', "\\\\");
            push_unique(&mut variants, back_escaped);
            push_unique(&mut variants, back);
            push_unique(&mut variants, fwd.clone());
            push_unique(&mut variants, percent_encode_path(&fwd));
            push_unique(&mut variants, percent_encode_path(&trimmed.replace('/', "\\")));
            variants.sort_by(|a, b| b.len().cmp(&a.len()));
        }
        Self { home_variants: variants }
    }

    /// Formats `path` with the user's home directory and any OS username segments anonymized.
    pub(super) fn redact_path(&self, path: &Path) -> String {
        self.redact_str(&path.to_string_lossy())
    }

    /// Runs the full ordered scrubbing pipeline over arbitrary UTF-8 text.
    pub(super) fn redact_str(&self, input: &str) -> String {
        if input.is_empty() {
            return String::new();
        }
        let s = redact_secrets::scrub_pem_blocks(input);
        let s = self.scrub_home_paths(&s);
        let s = scrub_generic_user_paths(&s);
        let s = scrub_urls_and_git(&s);
        let s = redact_secrets::scrub_headers_and_kv(&s);
        let s = redact_secrets::scrub_known_tokens(&s);
        redact_secrets::scrub_network_and_emails(&s)
    }

    /// Recursively scrubs every string value (and path/URL-like object key) in a JSON tree.
    pub(super) fn redact_json(&self, value: &mut Value) {
        match value {
            Value::String(s) => {
                let cleaned = self.redact_str(s);
                if cleaned != *s {
                    *s = cleaned;
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.redact_json(item);
                }
            }
            Value::Object(map) => {
                let mut rebuilt = Map::with_capacity(map.len());
                for (k, mut v) in std::mem::take(map) {
                    let clean_key = if key_may_contain_pii(&k) { self.redact_str(&k) } else { k };
                    self.redact_json(&mut v);
                    rebuilt.insert(clean_key, v);
                }
                *map = rebuilt;
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }

    /// Redacts a raw log file read from disk before archiving.
    ///
    /// Returns `None` if the payload looks binary (contains a NUL byte in the first 8 KiB) so
    /// unredacted binary dumps never bypass the text scrubber.
    pub(super) fn redact_log_file(
        &self,
        zip_name: &str,
        raw: &[u8],
        was_truncated: bool,
    ) -> Option<Vec<u8>> {
        let probe_len = raw.len().min(8 * 1024);
        if raw[..probe_len].contains(&0) {
            return None;
        }
        let mut slice = raw;
        if was_truncated {
            while let Some(&b) = slice.first()
                && (b & 0xC0) == 0x80
            {
                slice = &slice[1..];
            }
            let scan = slice.len().min(64 * 1024);
            if let Some(nl) = slice[..scan].iter().position(|&b| b == b'\n') {
                slice = &slice[nl + 1..];
            }
        }
        let text = String::from_utf8_lossy(slice);
        let cleaned = if is_browser_page_log(zip_name) {
            self.redact_browser_jsonl(&text, true)
        } else if is_browser_tunnel_log(zip_name) {
            self.redact_browser_jsonl(&text, false)
        } else {
            self.redact_str(&text)
        };
        Some(cleaned.into_bytes())
    }

    fn redact_browser_jsonl(&self, text: &str, page_log: bool) -> String {
        let mut out = String::with_capacity(text.len());
        for line in text.lines() {
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(mut val) = serde_json::from_str::<Value>(line) {
                if let Some(obj) = val.as_object_mut() {
                    if page_log {
                        if obj.contains_key("origin") {
                            obj.insert("origin".into(), Value::String("<origin>".into()));
                        }
                        for key in ["url", "target", "href"] {
                            if obj.contains_key(key) {
                                obj.insert(key.into(), Value::String("<redacted-url>".into()));
                            }
                        }
                        obj.remove("title");
                        obj.remove("headers");
                    } else {
                        for key in ["server", "host", "origin", "target", "url"] {
                            if let Some(Value::String(v)) = obj.get(key) {
                                let replacement = if is_loopback_value(v) {
                                    self.redact_str(v)
                                } else {
                                    "<redacted-host>".to_owned()
                                };
                                obj.insert(key.into(), Value::String(replacement));
                            }
                        }
                    }
                }
                self.redact_json(&mut val);
                if let Ok(serialized) = serde_json::to_string(&val) {
                    out.push_str(&serialized);
                    out.push('\n');
                    continue;
                }
            }
            out.push_str(&self.redact_str(line));
            out.push('\n');
        }
        out
    }

    fn scrub_home_paths(&self, input: &str) -> String {
        if self.home_variants.is_empty() {
            return input.to_owned();
        }
        let bytes = input.as_bytes();
        let mut out = String::with_capacity(input.len());
        let mut i = 0;
        let mut copy_from = 0;
        while i < bytes.len() {
            let mut matched = None;
            for v in &self.home_variants {
                let vb = v.as_bytes();
                if i + vb.len() <= bytes.len()
                    && bytes[i..i + vb.len()].eq_ignore_ascii_case(vb)
                    && is_path_end_boundary(bytes, i + vb.len())
                {
                    matched = Some(vb.len());
                    break;
                }
            }
            if let Some(len) = matched {
                out.push_str(&input[copy_from..i]);
                out.push_str("<HOME>");
                i += len;
                copy_from = i;
            } else {
                i += next_char_len(bytes, i);
            }
        }
        out.push_str(&input[copy_from..]);
        out
    }
}

fn push_unique(list: &mut Vec<String>, item: String) {
    if !item.is_empty() && !list.iter().any(|existing| existing.eq_ignore_ascii_case(&item)) {
        list.push(item);
    }
}

fn percent_encode_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    for b in s.bytes() {
        match b {
            b'/' => out.push_str("%2F"),
            b'\\' => out.push_str("%5C"),
            b':' => out.push_str("%3A"),
            b' ' => out.push_str("%20"),
            0x21..=0x7E => out.push(b as char),
            _ => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0F) as usize] as char);
            }
        }
    }
    out
}

fn is_browser_page_log(zip_name: &str) -> bool {
    zip_name == "desktop/browser-page.log" || zip_name == "desktop/browser-page.prev.log"
}

fn is_browser_tunnel_log(zip_name: &str) -> bool {
    zip_name == "desktop/browser-tunnel.log" || zip_name == "desktop/browser-tunnel.prev.log"
}

fn is_loopback_value(v: &str) -> bool {
    let trimmed = v.trim();
    if trimmed.eq_ignore_ascii_case("localhost")
        || trimmed == "127.0.0.1"
        || trimmed == "::1"
        || trimmed == "[::1]"
    {
        return true;
    }
    if let Some((_, rest)) = trimmed.split_once("://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        return is_loopback_host(extract_bare_host(host_port));
    }
    is_loopback_host(extract_bare_host(trimmed))
}

fn key_may_contain_pii(k: &str) -> bool {
    k.contains('/') || k.contains('\\') || k.contains("://") || k.contains('@')
}

#[inline]
pub(super) fn next_char_len(bytes: &[u8], i: usize) -> usize {
    let b = bytes[i];
    if b < 0x80 {
        1
    } else if b & 0xE0 == 0xC0 {
        2.min(bytes.len() - i)
    } else if b & 0xF0 == 0xE0 {
        3.min(bytes.len() - i)
    } else {
        4.min(bytes.len() - i)
    }
}

#[inline]
fn is_path_end_boundary(bytes: &[u8], at: usize) -> bool {
    match bytes.get(at) {
        None => true,
        Some(&b) => matches!(
            b,
            b'/' | b'\\' | b'"' | b'\'' | b',' | b';' | b')' | b']' | b'}' | b'?' | b'#' | b'%'
                | b'<' | b'>' | b' ' | b'\t' | b'\r' | b'\n'
        ),
    }
}

#[inline]
pub(super) fn is_word_boundary_before(bytes: &[u8], at: usize) -> bool {
    at == 0 || !is_ident_byte(bytes[at - 1])
}

#[inline]
pub(super) fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[inline]
fn is_url_delim(b: u8) -> bool {
    b <= b' ' || matches!(b, b'"' | b'\'' | b'`' | b'<' | b'>' | b')' | b']' | b'}' | b',' | b';')
}

/// Scrubs any remaining `/Users/<seg>`, `/home/<seg>`, `<Drive>:\Users\<seg>`,
/// `<Drive>:/Users/<seg>`, `<Drive>:\\Users\\<seg>`, and percent-encoded variants to `<USER>`.
fn scrub_generic_user_paths(input: &str) -> String {
    const PREFIXES: &[(&str, bool)] = &[
        ("/Users/", true),
        ("/home/", true),
        ("%2FUsers%2F", false),
        ("%2Fhome%2F", false),
        ("%5CUsers%5C", false),
    ];
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let mut copy_from = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic()
            && let Some(prefix_len) = match_win_users_prefix(bytes, i)
            && is_word_boundary_before(bytes, i)
        {
            let seg_start = i + prefix_len;
            let seg_end = scan_path_segment(bytes, seg_start);
            let seg = &input[seg_start..seg_end];
            if !seg.is_empty() && seg != "<USER>" && seg != "<HOME>" {
                out.push_str(&input[copy_from..seg_start]);
                out.push_str("<USER>");
                i = seg_end;
                copy_from = i;
                continue;
            }
        }
        let mut hit = None;
        for &(prefix, check_before) in PREFIXES {
            let pb = prefix.as_bytes();
            if i + pb.len() <= bytes.len()
                && bytes[i..i + pb.len()].eq_ignore_ascii_case(pb)
                && (!check_before || i == 0 || !is_ident_byte(bytes[i - 1]))
            {
                hit = Some(pb.len());
                break;
            }
        }
        if let Some(prefix_len) = hit {
            let seg_start = i + prefix_len;
            let seg_end = scan_path_segment(bytes, seg_start);
            let seg = &input[seg_start..seg_end];
            if !seg.is_empty() && seg != "<USER>" && seg != "<HOME>" {
                out.push_str(&input[copy_from..seg_start]);
                out.push_str("<USER>");
                i = seg_end;
                copy_from = i;
                continue;
            }
        }
        i += next_char_len(bytes, i);
    }
    out.push_str(&input[copy_from..]);
    out
}

fn match_win_users_prefix(bytes: &[u8], i: usize) -> Option<usize> {
    if bytes.get(i + 1) != Some(&b':') {
        return None;
    }
    const TAILS: &[&[u8]] = &[b"\\\\Users\\\\", b"\\Users\\", b"/Users/"];
    for &tail in TAILS {
        let end = i + 2 + tail.len();
        if end <= bytes.len() && bytes[i + 2..end].eq_ignore_ascii_case(tail) {
            return Some(2 + tail.len());
        }
    }
    None
}

fn scan_path_segment(bytes: &[u8], start: usize) -> usize {
    let mut j = start;
    while j < bytes.len() && !is_path_end_boundary(bytes, j) {
        j += next_char_len(bytes, j);
    }
    j
}

/// Scrubs URL userinfo, sensitive query parameters, non-localhost remote URLs, and `git@host:repo`.
fn scrub_urls_and_git(input: &str) -> String {
    const SCHEMES: &[&str] = &["https://", "http://", "wss://", "ws://", "ssh://", "ftp://"];
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let mut copy_from = 0;
    while i < bytes.len() {
        if i + 4 < bytes.len()
            && bytes[i..i + 4].eq_ignore_ascii_case(b"git@")
            && is_word_boundary_before(bytes, i)
        {
            let mut end = i + 4;
            while end < bytes.len() && !is_url_delim(bytes[end]) {
                end += next_char_len(bytes, end);
            }
            if end > i + 4 && input[i + 4..end].contains(':') {
                out.push_str(&input[copy_from..i]);
                out.push_str("git@<redacted-host>:<redacted-path>");
                i = end;
                copy_from = i;
                continue;
            }
        }
        let mut scheme_hit = None;
        for &scheme in SCHEMES {
            let sb = scheme.as_bytes();
            if i + sb.len() <= bytes.len()
                && bytes[i..i + sb.len()].eq_ignore_ascii_case(sb)
                && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
            {
                scheme_hit = Some(scheme);
                break;
            }
        }
        if let Some(scheme) = scheme_hit {
            let mut end = i + scheme.len();
            while end < bytes.len() && !is_url_delim(bytes[end]) {
                end += next_char_len(bytes, end);
            }
            if end > i + scheme.len() {
                let raw_url = &input[i..end];
                let redacted = redact_single_url(scheme, &raw_url[scheme.len()..]);
                out.push_str(&input[copy_from..i]);
                out.push_str(&redacted);
                i = end;
                copy_from = i;
                continue;
            }
        }
        i += next_char_len(bytes, i);
    }
    out.push_str(&input[copy_from..]);
    out
}

fn redact_single_url(scheme: &str, rest: &str) -> String {
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    let tail = &rest[auth_end..];
    let (has_userinfo, host_port) = match authority.rsplit_once('@') {
        Some((_, hp)) => (true, hp),
        None => (false, authority),
    };
    let bare = extract_bare_host(host_port);
    if is_loopback_host(bare) {
        let mut out = String::with_capacity(scheme.len() + rest.len());
        out.push_str(scheme);
        if has_userinfo {
            out.push_str("<REDACTED>@");
        }
        out.push_str(host_port);
        out.push_str(&scrub_query_params(tail));
        out
    } else {
        let mut out = String::with_capacity(scheme.len() + 16);
        out.push_str(scheme);
        out.push_str("<redacted-host>");
        out
    }
}

fn extract_bare_host(host_port: &str) -> &str {
    if let Some(after_bracket) = host_port.strip_prefix('[') {
        after_bracket.split(']').next().unwrap_or(host_port)
    } else {
        host_port.rsplit_once(':').map_or(host_port, |(h, _)| h)
    }
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

fn scrub_query_params(tail: &str) -> String {
    const SENSITIVE_PARAMS: &[&str] = &[
        "token",
        "key",
        "api_key",
        "apikey",
        "auth",
        "code",
        "sig",
        "signature",
        "password",
        "passwd",
        "secret",
        "ticket",
        "access_token",
        "refresh_token",
        "x-amz-signature",
        "x-amz-credential",
        "x-amz-security-token",
    ];
    let Some(qpos) = tail.find('?') else {
        return tail.to_owned();
    };
    let (path, after_q) = tail.split_at(qpos + 1);
    let (query, frag) = match after_q.find('#') {
        Some(f) => (&after_q[..f], &after_q[f..]),
        None => (after_q, ""),
    };
    let mut out = String::with_capacity(tail.len());
    out.push_str(path);
    for (idx, part) in query.split('&').enumerate() {
        if idx > 0 {
            out.push('&');
        }
        if let Some((k, _)) = part.split_once('=')
            && SENSITIVE_PARAMS.iter().any(|p| k.eq_ignore_ascii_case(p))
        {
            out.push_str(k);
            out.push_str("=<REDACTED>");
        } else {
            out.push_str(part);
        }
    }
    out.push_str(frag);
    out
}