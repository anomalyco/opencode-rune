//! Secret, token, auth-header, private-IP, private-domain, and email scrubbers for [`super::redact`].

use super::redact::{is_word_boundary_before, next_char_len};

#[inline]
fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'+' | b'/' | b'=' | b'~')
}

/// Replaces `-----BEGIN ... PRIVATE KEY----- ... -----END ... PRIVATE KEY-----` blocks.
pub(super) fn scrub_pem_blocks(input: &str) -> String {
    const BEGIN: &str = "-----BEGIN ";
    const PRIV: &str = "PRIVATE KEY-----";
    const END_PREFIX: &str = "-----END ";
    if !input.contains(BEGIN) {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find(BEGIN) {
        out.push_str(&rest[..start]);
        let after = &rest[start..];
        let header_end =
            after.floor_char_boundary(after.find('\n').unwrap_or(after.len()).min(128));
        if after[..header_end].contains(PRIV) {
            out.push_str("<REDACTED_PRIVATE_KEY>");
            let search_end =
                after.floor_char_boundary(after.len().min(16 * 1024)).max(header_end);
            if let Some(end_pos) = after[header_end..search_end].find(END_PREFIX) {
                let tail_start = header_end + end_pos;
                let line_end = after[tail_start..]
                    .find("-----")
                    .and_then(|p| {
                        after[tail_start + p + 5..]
                            .find("-----")
                            .map(|q| tail_start + p + 10 + q)
                    })
                    .unwrap_or(search_end);
                let resume = after.floor_char_boundary(line_end.min(after.len()));
                rest = &after[resume..];
            } else {
                rest = "";
            }
        } else {
            out.push_str(BEGIN);
            rest = &after[BEGIN.len()..];
        }
    }
    out.push_str(rest);
    out
}

/// Scrubs HTTP auth/cookie headers, `Bearer`/`Basic` tokens, and sensitive key=value / JSON pairs.
pub(super) fn scrub_headers_and_kv(input: &str) -> String {
    const LINE_HEADERS: &[&str] = &["proxy-authorization", "authorization", "set-cookie", "cookie"];
    const KV_KEYS: &[(&str, bool, &str)] = &[
        ("x-api-key", false, "<REDACTED>"),
        ("x-auth-token", false, "<REDACTED>"),
        ("x-csrf-token", false, "<REDACTED>"),
        ("x-session-token", false, "<REDACTED>"),
        ("api_key", false, "<REDACTED>"),
        ("api-key", false, "<REDACTED>"),
        ("apikey", false, "<REDACTED>"),
        ("access_token", false, "<REDACTED>"),
        ("access-token", false, "<REDACTED>"),
        ("refresh_token", false, "<REDACTED>"),
        ("refresh-token", false, "<REDACTED>"),
        ("id_token", false, "<REDACTED>"),
        ("auth_token", false, "<REDACTED>"),
        ("bearer_token", false, "<REDACTED>"),
        ("session_token", false, "<REDACTED>"),
        ("session_id", false, "<REDACTED>"),
        ("session-id", false, "<REDACTED>"),
        ("client_secret", false, "<REDACTED>"),
        ("client-secret", false, "<REDACTED>"),
        ("private_key", false, "<REDACTED>"),
        ("private-key", false, "<REDACTED>"),
        ("access_key", false, "<REDACTED>"),
        ("access-key", false, "<REDACTED>"),
        ("secret_key", false, "<REDACTED>"),
        ("secret-key", false, "<REDACTED>"),
        ("signing_key", false, "<REDACTED>"),
        ("credential", false, "<REDACTED>"),
        ("credentials", false, "<REDACTED>"),
        ("passphrase", false, "<REDACTED>"),
        ("password", false, "<REDACTED>"),
        ("passwd", false, "<REDACTED>"),
        ("jwt", false, "<REDACTED>"),
        ("secret", true, "<REDACTED>"),
        ("token", true, "<REDACTED>"),
        ("hostname", false, "<redacted-host>"),
        ("mainpid", false, "<REDACTED>"),
        ("main_pid", false, "<REDACTED>"),
        ("main-pid", false, "<REDACTED>"),
        ("pid", false, "<REDACTED>"),
    ];

    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let mut copy_from = 0;
    while i < bytes.len() {
        if is_word_boundary_before(bytes, i)
            && let Some(scheme_len) = match_auth_scheme(bytes, i)
        {
            let val_start = i + scheme_len;
            let mut val_end = val_start;
            while val_end < bytes.len() && is_token_byte(bytes[val_end]) {
                val_end += 1;
            }
            if val_end - val_start >= 8 && &input[val_start..val_end] != "<REDACTED>" {
                out.push_str(&input[copy_from..val_start]);
                out.push_str("<REDACTED>");
                i = val_end;
                copy_from = i;
                continue;
            }
        }

        if is_word_boundary_before(bytes, i)
            && let Some(hdr_len) = match_any_ci(bytes, i, LINE_HEADERS)
            && let Some((val_start, val_end, closed_quote)) =
                scan_kv_value(bytes, i + hdr_len, true)
        {
            let cur = &input[val_start..val_end];
            if !cur.is_empty() && cur != "<REDACTED>" {
                out.push_str(&input[copy_from..val_start]);
                out.push_str("<REDACTED>");
                i = if closed_quote { (val_end + 1).min(bytes.len()) } else { val_end };
                copy_from = val_end;
                continue;
            }
        }

        if is_word_boundary_before(bytes, i) {
            let mut handled = false;
            for &(key, allow_scalar, placeholder) in KV_KEYS {
                let kb = key.as_bytes();
                if i + kb.len() <= bytes.len()
                    && bytes[i..i + kb.len()].eq_ignore_ascii_case(kb)
                    && let Some((val_start, val_end, closed_quote)) =
                        scan_kv_value(bytes, i + kb.len(), false)
                {
                    let cur = &input[val_start..val_end];
                    let skip_scalar = !closed_quote && allow_scalar && is_benign_scalar(cur);
                    if !cur.is_empty()
                        && cur != placeholder
                        && cur != "<REDACTED>"
                        && !skip_scalar
                    {
                        out.push_str(&input[copy_from..val_start]);
                        out.push_str(placeholder);
                        i = if closed_quote { (val_end + 1).min(bytes.len()) } else { val_end };
                        copy_from = val_end;
                        handled = true;
                    }
                    break;
                }
            }
            if handled {
                continue;
            }
        }

        i += next_char_len(bytes, i);
    }
    out.push_str(&input[copy_from..]);
    out
}

fn match_auth_scheme(bytes: &[u8], i: usize) -> Option<usize> {
    for prefix in [b"Bearer ".as_slice(), b"Basic ".as_slice()] {
        if i + prefix.len() <= bytes.len()
            && bytes[i..i + prefix.len()].eq_ignore_ascii_case(prefix)
        {
            return Some(prefix.len());
        }
    }
    None
}

fn match_any_ci(bytes: &[u8], i: usize, keys: &[&str]) -> Option<usize> {
    for &k in keys {
        let kb = k.as_bytes();
        if i + kb.len() <= bytes.len() && bytes[i..i + kb.len()].eq_ignore_ascii_case(kb) {
            return Some(kb.len());
        }
    }
    None
}

/// After a matched key ending at `after_key`, checks for optional closing quote, `:`/`=`, and
/// extracts `(val_start, val_end, has_closing_quote)`.
fn scan_kv_value(bytes: &[u8], after_key: usize, to_eol: bool) -> Option<(usize, usize, bool)> {
    let mut p = after_key;
    if p < bytes.len() && matches!(bytes[p], b'"' | b'\'') {
        p += 1;
    }
    while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
        p += 1;
    }
    if p >= bytes.len() || !matches!(bytes[p], b':' | b'=') {
        return None;
    }
    p += 1;
    while p < bytes.len() && matches!(bytes[p], b' ' | b'\t') {
        p += 1;
    }
    if p >= bytes.len() {
        return None;
    }
    if matches!(bytes[p], b'"' | b'\'') {
        let quote = bytes[p];
        let start = p + 1;
        let mut end = start;
        while end < bytes.len() {
            if bytes[end] == b'\\' && end + 1 < bytes.len() {
                end += 1 + next_char_len(bytes, end + 1);
                continue;
            }
            if bytes[end] == quote || matches!(bytes[end], b'\r' | b'\n') {
                break;
            }
            end += next_char_len(bytes, end);
        }
        let closed = bytes.get(end) == Some(&quote);
        Some((start, end, closed))
    } else {
        let start = p;
        let mut end = start;
        while end < bytes.len() {
            let b = bytes[end];
            if matches!(b, b'\r' | b'\n') {
                break;
            }
            if !to_eol
                && (b <= b' '
                    || matches!(b, b'&' | b',' | b';' | b')' | b']' | b'}' | b'"' | b'\''))
            {
                break;
            }
            end += next_char_len(bytes, end);
        }
        Some((start, end, false))
    }
}

fn is_benign_scalar(s: &str) -> bool {
    s.eq_ignore_ascii_case("true")
        || s.eq_ignore_ascii_case("false")
        || s.eq_ignore_ascii_case("null")
        || s.eq_ignore_ascii_case("none")
        || s.bytes().all(|b| b.is_ascii_digit())
}

/// Scrubs known API key / credential prefixes and JWTs anywhere in text.
pub(super) fn scrub_known_tokens(input: &str) -> String {
    const PREFIX_RULES: &[(&str, usize)] = &[
        ("github_pat_", 12),
        ("sk-ant-", 12),
        ("sk-proj-", 12),
        ("sk-live-", 12),
        ("pk_live_", 12),
        ("sk_live_", 12),
        ("rk_live_", 12),
        ("whsec_", 12),
        ("glpat-", 12),
        ("ghp_", 12),
        ("gho_", 12),
        ("ghu_", 12),
        ("ghs_", 12),
        ("ghr_", 12),
        ("xoxb-", 10),
        ("xoxa-", 10),
        ("xoxp-", 10),
        ("xoxr-", 10),
        ("xoxs-", 10),
        ("AIza", 20),
        ("npm_", 12),
        ("hf_", 12),
        ("sk-", 12),
    ];

    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let mut copy_from = 0;
    while i < bytes.len() {
        if is_word_boundary_before(bytes, i) {
            if let Some(jwt_end) = match_jwt(bytes, i) {
                out.push_str(&input[copy_from..i]);
                out.push_str("<REDACTED_JWT>");
                i = jwt_end;
                copy_from = i;
                continue;
            }
            if (bytes[i..].starts_with(b"AKIA") || bytes[i..].starts_with(b"ASIA"))
                && i + 20 <= bytes.len()
                && bytes[i + 4..i + 20]
                    .iter()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                && !bytes.get(i + 20).is_some_and(u8::is_ascii_alphanumeric)
            {
                out.push_str(&input[copy_from..i]);
                out.push_str("<REDACTED_TOKEN>");
                i += 20;
                copy_from = i;
                continue;
            }
            let mut matched = None;
            for &(prefix, min_tail) in PREFIX_RULES {
                let pb = prefix.as_bytes();
                if bytes[i..].starts_with(pb) {
                    let mut end = i + pb.len();
                    while end < bytes.len()
                        && (bytes[end].is_ascii_alphanumeric()
                            || matches!(bytes[end], b'_' | b'-'))
                    {
                        end += 1;
                    }
                    if end - (i + pb.len()) >= min_tail {
                        matched = Some(end);
                        break;
                    }
                }
            }
            if let Some(end) = matched {
                out.push_str(&input[copy_from..i]);
                out.push_str("<REDACTED_TOKEN>");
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

fn match_jwt(bytes: &[u8], start: usize) -> Option<usize> {
    if !bytes[start..].starts_with(b"eyJ") {
        return None;
    }
    let seg1_end = scan_b64url(bytes, start);
    if seg1_end - start < 7 || bytes.get(seg1_end) != Some(&b'.') {
        return None;
    }
    let seg2_start = seg1_end + 1;
    if !bytes[seg2_start..].starts_with(b"eyJ") {
        return None;
    }
    let seg2_end = scan_b64url(bytes, seg2_start);
    if seg2_end - seg2_start < 7 || bytes.get(seg2_end) != Some(&b'.') {
        return None;
    }
    let seg3_start = seg2_end + 1;
    let seg3_end = scan_b64url(bytes, seg3_start);
    (seg3_end - seg3_start >= 8).then_some(seg3_end)
}

fn scan_b64url(bytes: &[u8], start: usize) -> usize {
    let mut p = start;
    while p < bytes.len()
        && (bytes[p].is_ascii_alphanumeric() || matches!(bytes[p], b'-' | b'_'))
    {
        p += 1;
    }
    p
}

/// Scrubs private/LAN/Tailscale IPs, private domains (`*.ts.net`, `*.local`, `*.internal`, ...),
/// and email addresses.
pub(super) fn scrub_network_and_emails(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let mut copy_from = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit()
            && (i == 0 || !matches!(bytes[i - 1], b'0'..=b'9' | b'.'))
            && let Some(end) = match_private_ipv4(bytes, i)
        {
            out.push_str(&input[copy_from..i]);
            out.push_str("<redacted-ip>");
            i = end;
            copy_from = i;
            continue;
        }
        if is_word_boundary_before(bytes, i)
            && let Some(end) = match_private_ipv6(bytes, i)
        {
            out.push_str(&input[copy_from..i]);
            out.push_str("<redacted-ip>");
            i = end;
            copy_from = i;
            continue;
        }
        if bytes[i].is_ascii_alphanumeric() && is_word_boundary_before(bytes, i) {
            if let Some(end) = match_email(bytes, i) {
                out.push_str(&input[copy_from..i]);
                out.push_str("<email>");
                i = end;
                copy_from = i;
                continue;
            }
            if let Some(end) = match_private_domain(bytes, i) {
                out.push_str(&input[copy_from..i]);
                out.push_str("<redacted-host>");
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

fn match_private_ipv4(bytes: &[u8], start: usize) -> Option<usize> {
    let mut p = start;
    let mut octets = [0u16; 4];
    for (idx, slot) in octets.iter_mut().enumerate() {
        if idx > 0 {
            if bytes.get(p) != Some(&b'.') {
                return None;
            }
            p += 1;
        }
        let digit_start = p;
        let mut val = 0u16;
        while p < bytes.len() && bytes[p].is_ascii_digit() {
            val = val.saturating_mul(10).saturating_add(u16::from(bytes[p] - b'0'));
            p += 1;
            if p - digit_start > 3 {
                return None;
            }
        }
        if p == digit_start || val > 255 {
            return None;
        }
        *slot = val;
    }
    if bytes.get(p).is_some_and(|b| b.is_ascii_digit() || *b == b'.') {
        return None;
    }
    let is_private = match octets {
        [10, _, _, _] => true,
        [192, 168, _, _] => true,
        [172, b, _, _] if (16..=31).contains(&b) => true,
        [100, b, _, _] if (64..=127).contains(&b) => true,
        [169, 254, _, _] => true,
        _ => false,
    };
    is_private.then_some(p)
}

fn match_private_ipv6(bytes: &[u8], start: usize) -> Option<usize> {
    let rest = &bytes[start..];
    let is_link_local = rest.len() >= 6
        && rest[..5].eq_ignore_ascii_case(b"fe80:")
        && (rest[5] == b':' || rest[5].is_ascii_hexdigit());
    let is_ula = rest.len() >= 6
        && (rest[..2].eq_ignore_ascii_case(b"fc") || rest[..2].eq_ignore_ascii_case(b"fd"))
        && rest[2].is_ascii_hexdigit()
        && rest[3].is_ascii_hexdigit()
        && rest[4] == b':';
    if !is_link_local && !is_ula {
        return None;
    }
    let mut p = start;
    let mut colons = 0usize;
    while p < bytes.len() && (bytes[p].is_ascii_hexdigit() || bytes[p] == b':') {
        if bytes[p] == b':' {
            colons += 1;
        }
        p += 1;
    }
    if colons < 2 {
        return None;
    }
    if bytes.get(p) == Some(&b'%') && p + 1 < bytes.len() {
        let mut z = p + 1;
        while z < bytes.len()
            && (bytes[z].is_ascii_alphanumeric() || matches!(bytes[z], b'-' | b'_' | b'.'))
        {
            z += 1;
        }
        if z > p + 1 {
            p = z;
        }
    }
    Some(p)
}

fn match_private_domain(bytes: &[u8], start: usize) -> Option<usize> {
    const SUFFIXES: &[&[u8]] = &[
        b".ts.net",
        b".local",
        b".internal",
        b".lan",
        b".corp",
        b".home.arpa",
    ];
    let mut p = start;
    while p < bytes.len()
        && (bytes[p].is_ascii_alphanumeric() || matches!(bytes[p], b'-' | b'.'))
    {
        p += 1;
    }
    let slice = &bytes[start..p];
    if slice.len() < 7 || !slice.contains(&b'.') {
        return None;
    }
    SUFFIXES
        .iter()
        .any(|suf| {
            slice.len() > suf.len() && slice[slice.len() - suf.len()..].eq_ignore_ascii_case(suf)
        })
        .then_some(p)
}

fn match_email(bytes: &[u8], start: usize) -> Option<usize> {
    let mut p = start;
    while p < bytes.len()
        && (bytes[p].is_ascii_alphanumeric()
            || matches!(bytes[p], b'.' | b'_' | b'%' | b'+' | b'-'))
    {
        p += 1;
    }
    if p == start || bytes.get(p) != Some(&b'@') {
        return None;
    }
    let domain_start = p + 1;
    p = domain_start;
    let mut last_dot = None;
    while p < bytes.len()
        && (bytes[p].is_ascii_alphanumeric() || matches!(bytes[p], b'.' | b'-'))
    {
        if bytes[p] == b'.' {
            last_dot = Some(p);
        }
        p += 1;
    }
    let dot = last_dot?;
    let tld_len = p.saturating_sub(dot + 1);
    (dot > domain_start && tld_len >= 2 && bytes[dot + 1..p].iter().all(u8::is_ascii_alphabetic))
        .then_some(p)
}
