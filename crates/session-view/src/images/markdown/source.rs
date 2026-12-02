//! Source classification and path-shape matching for `MdStore`.
//!
//! Uses `opencode_kit::path::{absolute, windows, same, contains}` so case folding follows the
//! path's shape (drive letter or UNC) regardless of the client's OS.

/// What a markdown picture is fetched from.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum Source {
    File { directory: String, path: String },
    Web(String),
}

/// Image extensions Desktop reads (`runtime/server/image.ts`).
const IMAGE_TYPES: [&str; 9] = ["png", "jpeg", "jpg", "gif", "webp", "svg", "avif", "bmp", "ico"];

pub(super) fn source_mime(source: &Source) -> &'static str {
    let name = match source {
        Source::File { path, .. } => path.as_str(),
        Source::Web(url) => url.split(['?', '#']).next().unwrap_or(""),
    };
    match name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).as_deref() {
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("apng") => "image/apng",
        Some("svg") => "image/svg+xml",
        Some("jpg" | "jpeg") => "image/jpeg",
        _ => "image/png",
    }
}

/// Joins `directory` and `path` via `opencode_kit::path::absolute` and collapses `.`/`..`
/// while preserving POSIX, Windows drive, and UNC roots so `opencode_kit::path::{same,contains}`
/// fold case strictly by path shape regardless of the client OS.
pub(super) fn clean_path(directory: &str, path: &str) -> String {
    let joined = if path.is_empty() {
        directory.to_owned()
    } else if directory.is_empty() {
        path.to_owned()
    } else {
        opencode_kit::path::absolute(directory, path)
    };
    let slash = joined.replace('\\', "/");
    let (prefix, rest) = if let Some(r) = slash.strip_prefix("//") {
        ("//", r)
    } else if opencode_kit::path::windows(&slash) && slash.len() >= 2 {
        let len = if slash.as_bytes().get(2) == Some(&b'/') { 3 } else { 2 };
        (&slash[..len], &slash[len..])
    } else if let Some(r) = slash.strip_prefix('/') {
        ("/", r)
    } else {
        ("", slash.as_str())
    };
    let mut parts: Vec<&str> = Vec::new();
    for seg in rest.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    format!("{prefix}{}", parts.join("/"))
}

/// Whether `source` names the file at `target` (already cleaned via `clean_path`).
pub(super) fn source_matches_file(source: &Source, target: &str) -> bool {
    let Source::File { directory, path } = source else { return false };
    opencode_kit::path::same(&clean_path(directory, path), target)
}

/// Whether `source` is a local file inside `dir` (already cleaned via `clean_path`).
pub(super) fn source_in_directory(source: &Source, dir: &str) -> bool {
    let Source::File { directory, path } = source else { return false };
    opencode_kit::path::contains(dir, &clean_path(directory, path))
}

/// What image `src` reads: a public web URL as is; a verified local path (or `file:` URL)
/// through the server, in its own directory when absolute, else in the session's. Refuses raw
/// UNC/device paths and non-public web URLs before enqueuing any zero-click fetch.
pub(super) fn image_source(directory: Option<&str>, src: &str) -> Option<Source> {
    let raw = src.trim();
    if raw.is_empty() || browser_policy::is_raw_unc_href(raw) {
        return None;
    }
    let value = raw.replace(['\\'], "/").replace("%5C", "/").replace("%5c", "/");
    let lower = value.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return browser_policy::is_public_http_url(raw).then(|| Source::Web(raw.to_owned()));
    }
    if value.is_empty() || value.starts_with("//") || value.chars().any(char::is_control) {
        return None;
    }
    let path = match lower.strip_prefix("file://") {
        Some(_) => {
            let rest = &value[7..];
            let (host, path) = rest.split_once('/').map_or((rest, ""), |(h, p)| (h, p));
            if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
                return None;
            }
            let path = format!("/{path}");
            if path.len() > 3 && path.as_bytes()[2] == b':' { path[1..].to_owned() } else { path }
        }
        None => value,
    };
    let path = decode(&path)?;
    if browser_policy::is_raw_unc_href(&path) || browser_policy::is_unc_or_device_path(&path) {
        return None;
    }
    let drive = path.len() > 2 && path.as_bytes()[1] == b':' && path.as_bytes()[0].is_ascii_alphabetic() && matches!(path.as_bytes()[2], b'/' | b'\\');
    if !drive && path.split_once(':').is_some_and(|(scheme, _)| !scheme.is_empty() && scheme.chars().all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))) {
        return None;
    }
    let ext = path.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase())?;
    if !IMAGE_TYPES.contains(&ext.as_str()) {
        return None;
    }
    if drive || path.starts_with('/') {
        let (dir, name) = path.rsplit_once('/')?;
        let dir = if dir.is_empty() || dir.ends_with(':') { format!("{dir}/") } else { dir.to_owned() };
        return Some(Source::File { directory: dir, path: name.to_owned() });
    }
    Some(Source::File { directory: directory?.to_owned(), path })
}

/// The host to ask a favicon for: a public name, not GitHub's (it keeps its mark), nor a
/// reserved, local, credentialed, or private one (`publicFaviconHost`, `privateFaviconSuffix`).
pub(super) fn favicon_host(url: &str) -> Option<String> {
    if !browser_policy::is_public_http_url(url) {
        return None;
    }
    let rest = url.split_once("://").filter(|(s, _)| s.eq_ignore_ascii_case("http") || s.eq_ignore_ascii_case("https"))?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.split(':').next()?.to_ascii_lowercase();
    if host == "github.com" || host == "home.arpa" || host.ends_with(".home.arpa") {
        return None;
    }
    const PRIVATE: [&str; 9] = [".alt", ".example", ".internal", ".invalid", ".local", ".localhost", ".onion", ".test", ".ts.net"];
    if PRIVATE.iter().any(|s| host.ends_with(s)) {
        return None;
    }
    let labels: Vec<&str> = host.split('.').collect();
    let tld = labels.last()?;
    let public = labels.len() >= 2
        && (2..=63).contains(&tld.len())
        && tld.chars().all(|c| c.is_ascii_lowercase())
        && labels.iter().all(|l| !l.is_empty() && l.len() <= 63 && !l.starts_with('-') && !l.ends_with('-') && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
    public.then(|| authority.to_ascii_lowercase())
}

pub(super) fn encode(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let v = u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?, 16).ok()?;
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok().filter(|p| !p.chars().any(char::is_control) && !p.starts_with("//"))
}
