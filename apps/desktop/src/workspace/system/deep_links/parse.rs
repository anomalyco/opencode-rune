//! Parsing and local-path validation for `opencode-rune://` deep links
//! (`packages/app/src/shell/deep-links/machine.ts`, `opencode#65803`, `opencode#64180`).

/// An absolute folder on this computer: `/…` or `C:\…`. Rejects relative paths, `.`/`..`
/// segments, UNC/network shares (`\\host\share`, `//host/share`, `/net/<host>`), and control or
/// bidirectional characters (`packages/app/src/shell/deep-links/machine.ts:117-131`).
pub(crate) fn is_local_directory(directory: &str) -> bool {
    if directory.is_empty() {
        return false;
    }
    if directory.chars().any(|c| {
        c <= '\u{001f}'
            || c == '\u{007f}'
            || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    }) {
        return false;
    }
    let bytes = directory.as_bytes();
    if bytes.len() >= 2 && matches!(bytes[0], b'/' | b'\\') && matches!(bytes[1], b'/' | b'\\') {
        return false;
    }
    let unix_abs = bytes[0] == b'/';
    let win_abs = bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'/' | b'\\');
    if !unix_abs && !win_abs {
        return false;
    }
    let mut segments = directory.split(['/', '\\']);
    let first = segments.next();
    let second = segments.next();
    if first.is_some_and(|s| s == "." || s == "..") || second.is_some_and(|s| s == "." || s == "..") {
        return false;
    }
    if segments.any(|s| s == "." || s == "..") {
        return false;
    }
    if unix_abs && second.is_some_and(|s| s.eq_ignore_ascii_case("net")) {
        return false;
    }
    true
}

const MAX_SESSION_ID_LENGTH: usize = 256;

/// A session link (`parseSessionLink`, `machine.ts:155-168`, `opencode#64180`, `opencode#67608`):
/// `<own>://session/<id>[?server=<url>]` (the link form) or the jump list's
/// `<own>://session?id=<id>[&server=<url>]`. `server` is still as written: the caller resolves it
/// against the servers the app already lists.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct SessionLink {
    pub id: String,
    pub server: Option<String>,
    /// `session/<id>` rather than the jump list's `session?id=<id>`.
    pub from_path: bool,
}

pub(super) fn session_link(url: &str, own: &str) -> Option<SessionLink> {
    let (scheme, rest) = url.trim().split_once("://")?;
    if !scheme.eq_ignore_ascii_case(own) {
        return None;
    }
    let rest = rest.split('#').next().unwrap_or(rest);
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let param = |name: &str| query.split('&').find_map(|pair| pair.strip_prefix(name).and_then(|v| v.strip_prefix('='))).map(unpercent);
    let server = param("server").filter(|server| !server.trim().is_empty());
    if let Some((head, id)) = path.split_once('/')
        && head.eq_ignore_ascii_case("session")
    {
        let id = unpercent_path(id.trim_end_matches('/'));
        return path_session_id(&id).then_some(SessionLink { id, server, from_path: true });
    }
    if path.trim_end_matches('/') == "session" {
        let id = param("id")?;
        return query_session_id(&id).then_some(SessionLink { id, server, from_path: false });
    }
    None
}

/// The link form's id: `^ses[A-Za-z0-9._-]+$`, at most 256 bytes, no `..` traversal segment
/// (`parseSessionLink`, `machine.ts:155-168`, `opencode#67608`).
fn path_session_id(id: &str) -> bool {
    id.len() <= MAX_SESSION_ID_LENGTH
        && !id.contains("..")
        && id.strip_prefix("ses").is_some_and(|tail| {
            !tail.is_empty()
                && tail.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        })
}

/// The jump list's `session?id=<id>`: any non-empty id, at most 256 bytes, no control characters.
fn query_session_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_SESSION_ID_LENGTH && !id.chars().any(char::is_control)
}

/// Whether `server=` names the same server as `listed` (`normalizeServerUrl`, `registry.tsx:12-19`):
/// trimmed, `http://` when it names no scheme, no trailing `/`, with scheme and authority folded as
/// a host is; the path stays exact.
pub(super) fn same_server_url(server: &str, listed: &str) -> bool {
    fn parts(url: &str) -> Option<(String, String)> {
        let trimmed = url.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
            return None;
        }
        let (scheme, rest) = trimmed.split_once("://").unwrap_or(("http", trimmed));
        let scheme = scheme.to_ascii_lowercase();
        if scheme != "http" && scheme != "https" {
            return None;
        }
        let rest = rest.trim_end_matches('/');
        let (authority, path) = match rest.split_once('/') {
            Some((authority, path)) => (authority, format!("/{path}")),
            None => (rest, String::new()),
        };
        if authority.is_empty() {
            return None;
        }
        Some((format!("{scheme}://{}", authority.to_ascii_lowercase()), path))
    }
    matches!((parts(server), parts(listed)), (Some(server), Some(listed)) if server == listed)
}

/// The folder (and `new-session`'s prompt) a project link on the app's scheme `own` names:
/// `open-project?directory=`, `new-session?directory=&prompt=`, or the older `open?project=`.
pub(super) fn project(url: &str, own: &str) -> Option<(String, Option<String>)> {
    let (scheme, rest) = url.trim().split_once("://")?;
    if !scheme.eq_ignore_ascii_case(own) {
        return None;
    }
    let (host, query) = rest.split_once('?')?;
    let param = |name: &str| query.split('&').find_map(|pair| pair.strip_prefix(name).and_then(|v| v.strip_prefix('='))).map(unpercent);
    let (dir, prompt) = match host.trim_end_matches('/') {
        "open" => (param("project")?, None),
        "open-project" => (param("directory")?, None),
        "new-session" => (param("directory")?, param("prompt").filter(|p| !p.is_empty())),
        _ => return None,
    };
    is_local_directory(&dir).then_some((dir, prompt))
}

/// The jump list's entries (`jump_list`), besides `open?project=` and `session` (`session_link`).
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Jump {
    NewWindow,
    NewSession,
}

pub(super) fn jump(url: &str, own: &str) -> Option<Jump> {
    let (scheme, rest) = url.trim().split_once("://")?;
    if !scheme.eq_ignore_ascii_case(own) {
        return None;
    }
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    match path.trim_end_matches('/') {
        "new-window" => Some(Jump::NewWindow),
        "new-session" if !query.split('&').any(|pair| pair.starts_with("directory=")) => Some(Jump::NewSession),
        _ => None,
    }
}

/// The window a `<own>://console/authorized?window=<id>` link names.
pub(super) fn console_return(url: &str, own: &str) -> Option<String> {
    let (scheme, rest) = url.trim().split_once("://")?;
    if !scheme.eq_ignore_ascii_case(own) {
        return None;
    }
    let (path, query) = rest.split_once('?')?;
    if path != "console/authorized" {
        return None;
    }
    let id = query.split('&').find_map(|pair| pair.strip_prefix("window=")).map(unpercent)?;
    (!id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control)).then_some(id)
}

/// A query value: `%XX` escapes and `+` for a space, as `URLSearchParams` reads it.
fn unpercent(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = (b[i] == b'%' && i + 2 < b.len())
            .then(|| std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()))
            .flatten();
        match (b[i], hex) {
            (_, Some(v)) => {
                out.push(v);
                i += 3;
            }
            (b'+', None) => {
                out.push(b' ');
                i += 1;
            }
            (c, None) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A path segment: `%XX` escapes only, a literal `+` stays (a path never reads `+` as a space).
fn unpercent_path(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = (b[i] == b'%' && i + 2 < b.len())
            .then(|| std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()))
            .flatten();
        match hex {
            Some(v) => {
                out.push(v);
                i += 3;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

