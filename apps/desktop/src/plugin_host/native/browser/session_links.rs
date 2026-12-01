//! High-signal links from the active session for the browser New tab page
//! (`packages/gui-plugins/src/browser/session-links.ts`, `opencode#67580`): extracts console
//! artifacts, GitHub links (with live public PR status & title via `github_pr`), local dev URLs,
//! and preview tunnel URLs from recent messages, open browser tabs, and session-scoped visits.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

use mlua::{IntoLua, Lua, Table, Value};
use opencode_kit::model::{Message, Part, ToolStatus};
use rune_luau::Data;
use url::Url;

use super::github_pr;
use super::{Dep, Vmx, cx, map, method, scope, with_app};

const DEFAULT_LIMIT: usize = 8;
const MAX_URL_LENGTH: usize = 2048;
const MAX_CACHED_SESSIONS: usize = 50;
const MAX_CACHED_LINKS: usize = 20;
const COLD_ASSISTANT_LIMIT: usize = 10;

const GENERIC_LABELS: &[&str] = &[
    "here",
    "link",
    "this link",
    "open",
    "view",
    "click here",
    "url",
    "page",
    "preview",
];

const GITHUB_CHROME_PATHS: &[&str] = &[
    "login",
    "signup",
    "logout",
    "settings",
    "notifications",
    "session",
    "sessions",
    "new",
    "marketplace",
    "explore",
    "sponsors",
    "features",
    "pricing",
    "enterprise",
    "topics",
    "trending",
    "collections",
    "events",
    "about",
    "site",
    "security",
    "contact",
    "customer-stories",
    "readme",
    "search",
];

const PREVIEW_SUFFIXES: &[&str] = &[
    ".trycloudflare.com",
    ".cfargotunnel.com",
    ".vercel.app",
    ".pages.dev",
    ".netlify.app",
    ".fly.dev",
    ".onrender.com",
    ".railway.app",
    ".workers.dev",
    ".ngrok-free.app",
    ".ngrok-free.dev",
    ".ngrok.io",
    ".ngrok.app",
    ".loca.lt",
    ".lhr.life",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LinkKind {
    Console,
    GitHub,
    Local,
    Preview,
}

impl LinkKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Console => "console",
            Self::GitHub => "github",
            Self::Local => "local",
            Self::Preview => "preview",
        }
    }
}

#[derive(Clone, Debug)]
struct ClassifiedLink {
    url: String,
    key: String,
    kind: LinkKind,
    title: String,
    detail: String,
    origin: Option<String>,
    fallback_icon: &'static str,
}

#[derive(Clone, Debug)]
struct CachedLink {
    url: String,
    label: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct CachedSession {
    last_message_id: Option<String>,
    last_tail_len: usize,
    links: Vec<CachedLink>,
}

#[derive(Default)]
struct SessionLinksCache {
    order: VecDeque<String>,
    entries: HashMap<String, CachedSession>,
}

fn cache() -> &'static Mutex<SessionLinksCache> {
    static CACHE: OnceLock<Mutex<SessionLinksCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(SessionLinksCache::default()))
}

struct Options<'a> {
    session_id: &'a str,
    server_url: Option<&'a str>,
    builtin_server: bool,
}

struct VisitInput {
    url: String,
    title: String,
    icon: Option<String>,
    session: Option<String>,
}

fn require_builtin_browser(lua: &Lua, what: &str) -> mlua::Result<()> {
    let cap = scope::TabScope::capture(lua);
    if cap.is_builtin_browser && cap.tool_sid.is_none() && cap.in_flight.is_empty() {
        return Ok(());
    }
    Err(mlua::Error::runtime(format!("{what} is restricted to the built-in browser.")))
}

fn normalize_local_host(url: &str) -> String {
    let lower = url.to_ascii_lowercase();
    for prefix in ["http://0.0.0.0", "https://0.0.0.0"] {
        if lower.starts_with(prefix) {
            let rest = &url[prefix.len()..];
            if rest.is_empty() || matches!(rest.as_bytes()[0], b':' | b'/' | b'?' | b'#') {
                return format!("{}localhost{rest}", &url[..prefix.len() - "0.0.0.0".len()]);
            }
        }
    }
    url.to_owned()
}

fn bare(url: &str) -> String {
    let mut s = url.trim();
    if let Some(rest) = s.strip_prefix("https://").or_else(|| s.strip_prefix("http://")) {
        s = rest;
    }
    if let Some(rest) = s.strip_prefix("www.") {
        s = rest;
    }
    if let Some(stripped) = s.strip_suffix('/')
        && !stripped.contains('/')
    {
        return stripped.to_owned();
    }
    s.to_owned()
}

fn page_key(url: &str) -> Option<String> {
    let mut parsed = Url::parse(url).ok()?;
    parsed.set_fragment(None);
    let scheme = parsed.scheme().to_ascii_lowercase();
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let port = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
    let path = parsed.path().trim_end_matches('/');
    let query = parsed.query().map(|q| format!("?{q}")).unwrap_or_default();
    Some(format!("{scheme}://{host}{port}{path}{query}"))
}

fn artifact_link(url: &str, server_url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    let srv = Url::parse(server_url).ok()?;
    if parsed.origin() != srv.origin() {
        return None;
    }
    let path = parsed.path();
    let rest = path
        .strip_prefix("/api/artifact/")
        .or_else(|| path.strip_prefix("/artifact/"))?;
    (!rest.is_empty()).then(|| format!("artifact://{rest}"))
}

fn session_link_key(url: &str, server_url: Option<&str>) -> String {
    if let Some(srv) = server_url
        && let Some(art) = artifact_link(url, srv)
    {
        return art;
    }
    let norm = normalize_local_host(url);
    page_key(&norm).unwrap_or(norm)
}

fn clean_raw_url(raw: &str) -> String {
    let mut value = raw.trim();
    while !value.is_empty() {
        let last = value.as_bytes()[value.len() - 1];
        if matches!(last, b'.' | b',' | b';' | b':' | b'!' | b'?' | b'\'' | b'"' | b']' | b'>' | b'`') {
            value = &value[..value.len() - 1];
            continue;
        }
        if last == b')' {
            let opens = value.bytes().filter(|&b| b == b'(').count();
            let closes = value.bytes().filter(|&b| b == b')').count();
            if closes > opens {
                value = &value[..value.len() - 1];
                continue;
            }
        }
        break;
    }
    value.to_owned()
}

fn file_name_from_path(value: &str) -> String {
    let cut = value.split(['?', '#']).next().unwrap_or(value).trim_end_matches('/');
    let seg = cut.rsplit('/').next().unwrap_or(cut);
    decode_uri_safe(seg)
}

fn decode_uri_safe(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(v) = u8::from_str_radix(hex, 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_owned())
}

fn is_local_host(host: &str) -> bool {
    if matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]" | "0.0.0.0")
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".ts.net")
    {
        return true;
    }
    let parts: Vec<&str> = host.split('.').collect();
    if parts.len() != 4 {
        return false;
    }
    let Ok(a) = parts[0].parse::<u8>() else { return false };
    let Ok(b) = parts[1].parse::<u8>() else { return false };
    let Ok(_) = parts[2].parse::<u8>() else { return false };
    let Ok(_) = parts[3].parse::<u8>() else { return false };
    (a == 100 && (64..=127).contains(&b))
        || a == 10
        || (a == 192 && b == 168)
        || (a == 172 && (16..=31).contains(&b))
}

fn is_preview_host(host: &str) -> bool {
    PREVIEW_SUFFIXES.iter().any(|s| host.ends_with(s) && host.len() > s.len())
}

fn github_title(repo: &str, segments: &[&str]) -> String {
    let section = segments.get(2).copied();
    let id = segments.get(3).copied();
    let all_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    match (section, id) {
        (Some("pull"), Some(n)) if all_digits(n) => format!("PR #{n} \u{00b7} {repo}"),
        (Some("issues"), Some(n)) if all_digits(n) => format!("Issue #{n} \u{00b7} {repo}"),
        (Some("discussions"), Some(n)) if all_digits(n) => format!("Discussion #{n} \u{00b7} {repo}"),
        (Some("actions"), Some("runs")) => format!("Actions run \u{00b7} {repo}"),
        (Some("actions"), _) => format!("Actions \u{00b7} {repo}"),
        (Some("commit"), Some(sha)) if !sha.is_empty() => format!("Commit {} \u{00b7} {repo}", &sha[..sha.len().min(7)]),
        (Some("releases"), Some("tag")) if segments.get(4).is_some_and(|t| !t.is_empty()) => {
            format!("Release {} \u{00b7} {repo}", decode_uri_safe(segments[4]))
        }
        (Some("compare"), _) => format!("Compare \u{00b7} {repo}"),
        (Some("blob" | "tree"), _) if segments.len() > 4 => {
            format!("{} \u{00b7} {repo}", decode_uri_safe(segments[segments.len() - 1]))
        }
        _ => repo.to_owned(),
    }
}

fn classify_session_link(raw: &str, opts: &Options<'_>) -> Option<ClassifiedLink> {
    let cleaned = clean_raw_url(raw);
    if cleaned.is_empty() || cleaned.len() > MAX_URL_LENGTH {
        return None;
    }
    let address = opts
        .server_url
        .and_then(|srv| artifact_link(&cleaned, srv))
        .unwrap_or(cleaned);
    if let Some(rest) = address.strip_prefix("artifact://") {
        let name = file_name_from_path(rest);
        return Some(ClassifiedLink {
            key: address.clone(),
            url: address.clone(),
            kind: LinkKind::Console,
            title: if name.is_empty() { "Artifact".into() } else { name },
            detail: address,
            origin: None,
            fallback_icon: "file-document",
        });
    }
    if let Some(rest) = address.strip_prefix("workspace://") {
        let prefix = format!("workspace://{}/", opts.session_id);
        if !opts.session_id.is_empty() && !address.starts_with(&prefix) {
            return None;
        }
        return Some(ClassifiedLink {
            key: address.clone(),
            url: address.clone(),
            kind: LinkKind::Local,
            title: file_name_from_path(rest),
            detail: address,
            origin: None,
            fallback_icon: "file-document",
        });
    }
    if let Some(rest) = address.strip_prefix("file://") {
        if !opts.builtin_server {
            return None;
        }
        return Some(ClassifiedLink {
            key: address.clone(),
            url: address.clone(),
            kind: LinkKind::Local,
            title: file_name_from_path(rest),
            detail: address,
            origin: None,
            fallback_icon: "file-document",
        });
    }
    let normalized = normalize_local_host(&address);
    let parsed = Url::parse(&normalized).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") || !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let key = page_key(&normalized)?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    let detail = bare(&normalized);
    let segments: Vec<&str> = parsed.path().split('/').filter(|s| !s.is_empty()).collect();
    if (host == "opncd.ai" || host.ends_with(".opncd.ai")) && !segments.is_empty() {
        return Some(ClassifiedLink {
            url: normalized,
            key,
            kind: LinkKind::Console,
            title: "Artifact".into(),
            detail,
            origin: None,
            fallback_icon: "file-document",
        });
    }
    if (host == "github.com" || host == "www.github.com")
        && segments.len() >= 2
        && !GITHUB_CHROME_PATHS.contains(&segments[0].to_ascii_lowercase().as_str())
    {
        let repo = format!("{}/{}", segments[0], segments[1]);
        let title = github_title(&repo, &segments);
        return Some(ClassifiedLink {
            url: normalized,
            key,
            kind: LinkKind::GitHub,
            title,
            detail,
            origin: None,
            fallback_icon: "github",
        });
    }
    let origin = Some(parsed.origin().ascii_serialization());
    if is_local_host(&host) {
        return Some(ClassifiedLink {
            url: normalized,
            key,
            kind: LinkKind::Local,
            title: String::new(),
            detail,
            origin,
            fallback_icon: "outline-globe",
        });
    }
    if is_preview_host(&host) {
        return Some(ClassifiedLink {
            url: normalized,
            key,
            kind: LinkKind::Preview,
            title: String::new(),
            detail,
            origin,
            fallback_icon: "outline-globe",
        });
    }
    None
}

fn strip_fenced_code(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut fence: Option<char> = None;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if let Some(ch) = fence {
            if (ch == '`' && trimmed.starts_with("```")) || (ch == '~' && trimmed.starts_with("~~~")) {
                fence = None;
            }
            continue;
        }
        if trimmed.starts_with("```") {
            fence = Some('`');
            continue;
        }
        if trimmed.starts_with("~~~") {
            fence = Some('~');
            continue;
        }
        out.push_str(line);
    }
    out
}

fn clean_label(label: &str, url: &str) -> Option<String> {
    let trimmed: String = label.chars().filter(|&c| !matches!(c, '`' | '*' | '_' | '~')).collect();
    let trimmed = trimmed.trim();
    if trimmed.is_empty() || GENERIC_LABELS.contains(&trimmed.to_ascii_lowercase().as_str()) {
        return None;
    }
    let stripped = bare(trimmed).trim_end_matches('/').to_ascii_lowercase();
    let target = bare(&clean_raw_url(url)).trim_end_matches('/').to_ascii_lowercase();
    (stripped != target).then(|| trimmed.to_owned())
}

fn extract_text_links(text: &str) -> Vec<(String, Option<String>)> {
    if text.is_empty() {
        return Vec::new();
    }
    let stripped = strip_fenced_code(text);
    let bytes = stripped.as_bytes();
    let mut found: Vec<(usize, String, Option<String>)> = Vec::new();
    let mut covered: Vec<(usize, usize)> = Vec::new();
    // 1. Markdown links: [label](scheme://...)
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            if let Some(close_br) = stripped[i + 1..].find(']') {
                let label_end = i + 1 + close_br;
                let label = &stripped[i + 1..label_end];
                if label.len() <= 200
                    && !label.contains('\n')
                    && bytes.get(label_end + 1) == Some(&b'(')
                {
                    let url_start = label_end + 2;
                    let mut depth = 0usize;
                    let mut end = url_start;
                    while end < bytes.len() {
                        let b = bytes[end];
                        if b.is_ascii_whitespace() || matches!(b, b'<' | b'>') {
                            break;
                        }
                        if b == b'(' {
                            depth += 1;
                        } else if b == b')' {
                            if depth == 0 {
                                break;
                            }
                            depth -= 1;
                        }
                        end += 1;
                    }
                    if bytes.get(end) == Some(&b')') {
                        let url = &stripped[url_start..end];
                        let lower = url.to_ascii_lowercase();
                        if lower.starts_with("http://")
                            || lower.starts_with("https://")
                            || lower.starts_with("artifact://")
                            || lower.starts_with("workspace://")
                            || lower.starts_with("file://")
                        {
                            covered.push((i, end + 1));
                            found.push((i, url.to_owned(), clean_label(label, url)));
                            i = end + 1;
                            continue;
                        }
                    }
                }
            }
        }
        i += 1;
    }
    // 2. Bare URLs
    let schemes = ["https://", "http://", "artifact://", "workspace://", "file://"];
    let mut pos = 0;
    while pos < bytes.len() {
        let Some(next) = schemes
            .iter()
            .filter_map(|sc| stripped[pos..].find(sc).map(|off| pos + off))
            .min()
        else {
            break;
        };
        let prev_ok = next == 0 || !matches!(bytes[next - 1], b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'@');
        let mut end = next;
        while end < bytes.len() {
            let b = bytes[end];
            if b.is_ascii_whitespace() || matches!(b, b'<' | b'>' | b'`' | b'"' | b'\'' | b']' | b'\\') {
                break;
            }
            end += 1;
        }
        if prev_ok && !covered.iter().any(|&(a, b)| next >= a && next < b) {
            found.push((next, stripped[next..end].to_owned(), None));
        }
        pos = end.max(next + 1);
    }
    found.sort_by_key(|(idx, _, _)| *idx);
    found.into_iter().map(|(_, u, l)| (u, l)).collect()
}

fn extract_message_links(m: &Message) -> Vec<(String, Option<String>)> {
    match m {
        Message::User { text, .. } => extract_text_links(text),
        Message::Assistant(a) => {
            let mut out = Vec::new();
            for part in &a.parts {
                match part {
                    Part::Text { text } => out.extend(extract_text_links(text)),
                    Part::Tool { status, input, .. }
                        if !matches!(status, ToolStatus::Pending | ToolStatus::Error) =>
                    {
                        if let Some(url) = input.get("url").and_then(serde_json::Value::as_str) {
                            out.push((url.to_owned(), None));
                        }
                    }
                    _ => {}
                }
            }
            out
        }
        _ => Vec::new(),
    }
}

fn message_tail_len(m: Option<&Message>) -> usize {
    match m {
        Some(Message::User { text, .. }) => text.len(),
        Some(Message::Assistant(a)) => a
            .parts
            .iter()
            .map(|p| match p {
                Part::Text { text } => text.len(),
                _ => 0,
            })
            .sum(),
        _ => 0,
    }
}

fn cold_slice(messages: &[Message]) -> &[Message] {
    let mut seen = 0usize;
    for (idx, m) in messages.iter().enumerate().rev() {
        if !matches!(m, Message::Assistant(_)) {
            continue;
        }
        seen += 1;
        if seen < COLD_ASSISTANT_LIMIT {
            continue;
        }
        let start = if idx > 0 && matches!(messages[idx - 1], Message::User { .. }) {
            idx - 1
        } else {
            idx
        };
        return &messages[start..];
    }
    messages
}

fn sync_cached_links(session_key: &str, messages: &[Message], opts: &Options<'_>) -> Vec<CachedLink> {
    if messages.is_empty() {
        let guard = cache().lock().unwrap_or_else(|e| e.into_inner());
        return guard.entries.get(session_key).map(|e| e.links.clone()).unwrap_or_default();
    }
    let last_id = messages.last().map(|m| m.id().to_owned());
    let tail_len = message_tail_len(messages.last());
    let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = guard.entries.get(session_key)
        && existing.last_message_id == last_id
        && existing.last_tail_len == tail_len
    {
        return existing.links.clone();
    }
    let existing = guard.entries.get(session_key).cloned();
    let slice = match existing.as_ref().and_then(|e| e.last_message_id.as_deref()) {
        Some(prev_id) => match messages.iter().position(|m| m.id() == prev_id) {
            Some(idx) => &messages[idx..],
            None => cold_slice(messages),
        },
        None => cold_slice(messages),
    };
    let mut order: Vec<String> = Vec::new();
    let mut map_links: HashMap<String, CachedLink> = HashMap::new();
    let mut upsert = |raw: &str, label: Option<String>| {
        let Some(c) = classify_session_link(raw, opts) else { return };
        let prev_label = map_links.remove(&c.key).and_then(|p| p.label);
        order.retain(|k| k != &c.key);
        order.push(c.key.clone());
        map_links.insert(c.key, CachedLink { url: c.url, label: label.or(prev_label) });
    };
    if let Some(prev) = &existing {
        for item in prev.links.iter().rev() {
            upsert(&item.url, item.label.clone());
        }
    }
    for msg in slice {
        for (url, label) in extract_message_links(msg) {
            upsert(&url, label);
        }
    }
    let next_links: Vec<CachedLink> = order
        .into_iter()
        .rev()
        .take(MAX_CACHED_LINKS)
        .filter_map(|k| map_links.remove(&k))
        .collect();
    guard.entries.insert(
        session_key.to_owned(),
        CachedSession { last_message_id: last_id, last_tail_len: tail_len, links: next_links.clone() },
    );
    guard.order.retain(|k| k != session_key);
    guard.order.push_front(session_key.to_owned());
    while guard.order.len() > MAX_CACHED_SESSIONS {
        if let Some(evicted) = guard.order.pop_back() {
            guard.entries.remove(&evicted);
        }
    }
    next_links
}

fn pick_title(detail: &str, candidates: &[Option<&str>]) -> String {
    let norm_detail = detail.trim_end_matches('/').to_ascii_lowercase();
    for cand in candidates.iter().flatten() {
        let trimmed = cand.trim();
        if trimmed.is_empty() {
            continue;
        }
        if bare(trimmed).trim_end_matches('/').to_ascii_lowercase() == norm_detail {
            continue;
        }
        return trimmed.to_owned();
    }
    String::new()
}

fn parse_visits(val: Option<Value>) -> Vec<VisitInput> {
    let Some(Value::Table(tbl)) = val else { return Vec::new() };
    let mut out = Vec::new();
    for entry in tbl.sequence_values::<Table>().flatten() {
        let url: String = entry.raw_get("url").unwrap_or_default();
        if url.is_empty() {
            continue;
        }
        let title: String = entry.raw_get("title").unwrap_or_default();
        let icon: Option<String> = entry.raw_get::<Option<String>>("icon").ok().flatten().filter(|s| !s.is_empty());
        let session: Option<String> = entry.raw_get::<Option<String>>("session").ok().flatten().filter(|s| !s.is_empty());
        out.push(VisitInput { url, title, icon, session });
    }
    out
}

/// Attaches `Browser:SessionLinks(sid, visits)` and `Browser:SessionLinkKey(url)` for the
/// built-in browser plugin.
pub(super) fn service_methods(lua: &Lua, _vmx: &std::rc::Rc<Vmx>, t: &Table) -> mlua::Result<()> {
    method(lua, t, "SessionLinkKey", |lua, url: String| {
        require_builtin_browser(lua, "Browser:SessionLinkKey")?;
        with_app("Browser:SessionLinkKey", |app| {
            let server_url = match &*app.source {
                crate::Source::Live { server, .. } => Some(server.base.as_str()),
                crate::Source::Fixture => None,
            };
            Ok(session_link_key(&url, server_url))
        })
    })?;
    method(lua, t, "SessionLinks", |lua, (sid, visits_val): (String, Option<Value>)| {
        require_builtin_browser(lua, "Browser:SessionLinks")?;
        cx::read(Dep::Browser);
        if !sid.is_empty() {
            cx::read(Dep::Session(sid.clone()));
        }
        let visits = parse_visits(visits_val);
        let rows: Vec<Data> = with_app("Browser:SessionLinks", |app| {
            if sid.is_empty() {
                return Ok(Vec::new());
            }
            let active_server = crate::servers::runtime::active(app);
            let builtin_server = active_server.is_sidecar();
            let server_url = match &*app.source {
                crate::Source::Live { server, .. } => Some(server.base.clone()),
                crate::Source::Fixture => None,
            };
            let session_key = format!("{}:{sid}", active_server.as_str());
            let opts = Options {
                session_id: &sid,
                server_url: server_url.as_deref(),
                builtin_server,
            };
            let messages: &[Message] = rune::Tracked::untracked(&app.transcripts)
                .get(&sid)
                .map(|t| t.messages.as_slice())
                .unwrap_or(&[]);
            let cached = sync_cached_links(&session_key, messages, &opts);

            struct Cand {
                base: ClassifiedLink,
                label: Option<String>,
                tab_title: Option<String>,
                tab_icon: Option<String>,
            }
            let mut order: Vec<String> = Vec::new();
            let mut cands: HashMap<String, Cand> = HashMap::new();
            let mut record = |raw: &str, label: Option<String>, tab_title: Option<String>, tab_icon: Option<String>| {
                let Some(c) = classify_session_link(raw, &opts) else { return };
                let prev = cands.remove(&c.key);
                order.retain(|k| k != &c.key);
                order.push(c.key.clone());
                let (pl, pt, pi) = match prev {
                    Some(p) => (p.label, p.tab_title, p.tab_icon),
                    None => (None, None, None),
                };
                cands.insert(
                    c.key.clone(),
                    Cand {
                        base: c,
                        label: label.or(pl),
                        tab_title: tab_title.or(pt),
                        tab_icon: tab_icon.or(pi),
                    },
                );
            };
            for item in cached.iter().rev() {
                record(&item.url, item.label.clone(), None, None);
            }
            let ws_prefix = format!("workspace://{sid}/");
            for v in visits.iter().rev() {
                let belongs = v.session.as_deref() == Some(session_key.as_str())
                    || v.session.as_deref() == Some(sid.as_str())
                    || v.url.starts_with(&ws_prefix);
                if belongs {
                    record(&v.url, None, (!v.title.is_empty()).then(|| v.title.clone()), v.icon.clone());
                }
            }
            if let Some(tab_ids) = app.workspace_panes.browser.session_tabs.get(&sid) {
                for &tid in tab_ids {
                    if let Some(tab) = app.workspace_panes.browser.host.tab(tid) {
                        record(
                            &tab.url,
                            None,
                            (!tab.title.is_empty()).then(|| tab.title.clone()),
                            tab.favicon.clone().filter(|s| !s.is_empty()),
                        );
                    }
                }
            }
            let mut visit_by_key: HashMap<String, &VisitInput> = HashMap::new();
            let mut icon_by_origin: HashMap<String, String> = HashMap::new();
            for v in &visits {
                let k = session_link_key(&v.url, opts.server_url);
                visit_by_key.entry(k).or_insert(v);
                if let Some(icon) = &v.icon
                    && let Ok(parsed) = Url::parse(&normalize_local_host(&v.url))
                {
                    icon_by_origin
                        .entry(parsed.origin().ascii_serialization())
                        .or_insert_with(|| icon.clone());
                }
            }
            let newest: Vec<Cand> = order.into_iter().rev().filter_map(|k| cands.remove(&k)).collect();
            let (gh, rest): (Vec<Cand>, Vec<Cand>) = newest.into_iter().partition(|c| c.base.kind == LinkKind::GitHub);
            let live = app.live();
            let waker = (*app.waker).clone();
            let mut out = Vec::new();
            for item in gh.into_iter().chain(rest).take(DEFAULT_LIMIT) {
                let pr_info = if item.base.kind == LinkKind::GitHub {
                    if live {
                        github_pr::load(&item.base.url, waker.clone());
                    }
                    github_pr::read(&item.base.url)
                } else {
                    None
                };
                let visit = visit_by_key.get(&item.base.key).copied();
                let origin_icon = match item.base.kind {
                    LinkKind::Local | LinkKind::Preview => {
                        item.base.origin.as_ref().and_then(|o| icon_by_origin.get(o).cloned())
                    }
                    _ => None,
                };
                let title = pick_title(
                    &item.base.detail,
                    &[
                        visit.map(|v| v.title.as_str()),
                        item.tab_title.as_deref(),
                        item.label.as_deref(),
                        Some(item.base.title.as_str()),
                    ],
                );
                let icon = visit
                    .and_then(|v| v.icon.clone())
                    .or(item.tab_icon)
                    .or(origin_icon)
                    .unwrap_or_default();
                let mut fields = vec![
                    ("url", Data::String(item.base.url)),
                    ("key", Data::String(item.base.key)),
                    ("kind", Data::String(item.base.kind.as_str().into())),
                    ("title", Data::String(title)),
                    ("detail", Data::String(item.base.detail)),
                    ("icon", Data::String(icon)),
                    ("fallbackIcon", Data::String(item.base.fallback_icon.into())),
                ];
                if let Some(pr) = pr_info {
                    fields.push(("prStatus", Data::String(pr.status.as_str().into())));
                    if let Some(pr_title) = pr.title {
                        fields.push(("prTitle", Data::String(pr_title)));
                    }
                }
                out.push(map(fields));
            }
            Ok(out)
        })?;
        let tbl = lua.create_table()?;
        for (i, row) in rows.into_iter().enumerate() {
            tbl.raw_set(i + 1, row.into_lua(lua)?)?;
        }
        Ok(tbl)
    })?;
    Ok(())
}
