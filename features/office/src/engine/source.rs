//! Where a new office engine comes from and which engines this build accepts: the two inputs a
//! release sets, [`SOURCE`] and [`TRUST`], and the release this platform picks from the source's
//! index. Mirrors `crates/browser-pane/src/source.rs`.

use std::io::Read;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;

use super::installer::{Distrust, Fault, OFFICE_ENGINE_REVISION, TRUST_MARKER, Version};

/// The index's URL: `https://`, `http://` (loopback only, unless the trust rule is a publisher or
/// hashes), or `file:`. Set when the app is built (`OPENCODE_OFFICE_ENGINE_SOURCE`).
pub const SOURCE: &str = match option_env!("OPENCODE_OFFICE_ENGINE_SOURCE") {
    Some(s) => s,
    None => DEV_SOURCE,
};

/// Which archives install (`OPENCODE_OFFICE_ENGINE_TRUST`, set when the app is built):
/// - `publisher:<name>`: every program and library in it is signed by `<name>` (Windows: a
///   trusted Authenticode signature; macOS: the Developer ID team).
/// - `sha256:<hex>[,<hex>...]`: the archive is one of these.
/// - `local`: whatever a loopback or `file:` source lists, checked against the index's size and
///   SHA-256 (a development build serving its own package).
pub const TRUST: &str = match option_env!("OPENCODE_OFFICE_ENGINE_TRUST") {
    Some(t) => t,
    None => DEV_TRUST,
};

#[cfg(any(all(windows, not(debug_assertions)), target_os = "macos", all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64"))))]
const RELEASE_SOURCE: &str = "https://anoma.ly/release/opencode-rune/office-engine/stable.json";

/// Windows debug builds read the local dev package server (`bun apps/office-engine/scripts/serve.ts`).
#[cfg(all(windows, debug_assertions))]
const DEV_SOURCE: &str = "http://127.0.0.1:47982/index.json";
#[cfg(all(windows, debug_assertions))]
const DEV_TRUST: &str = "local";

/// Windows release builds verify the engine executable against Anomaly's Authenticode signer.
#[cfg(all(windows, not(debug_assertions)))]
const DEV_SOURCE: &str = RELEASE_SOURCE;
#[cfg(all(windows, not(debug_assertions)))]
const DEV_TRUST: &str = "publisher:Anomaly Innovations, Inc https://anoma.ly/";

/// macOS (arm64 and x64) verifies the engine bundle against the Developer ID team (`SEER_TEAM_ID`).
#[cfg(target_os = "macos")]
const DEV_SOURCE: &str = RELEASE_SOURCE;
#[cfg(target_os = "macos")]
const DEV_TRUST: &str = "publisher:5NZ4Q7NXJ4";

/// Linux x86_64 archives are unsigned; release CI pins `OPENCODE_OFFICE_ENGINE_TRUST=sha256:<hex>`.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const DEV_SOURCE: &str = RELEASE_SOURCE;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const DEV_TRUST: &str = "";

/// Linux aarch64 archives are unsigned; release CI pins `OPENCODE_OFFICE_ENGINE_TRUST=sha256:<hex>`.
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const DEV_SOURCE: &str = RELEASE_SOURCE;
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const DEV_TRUST: &str = "";

/// Targets without a published office engine.
#[cfg(not(any(windows, target_os = "macos", all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))))]
const DEV_SOURCE: &str = "";
#[cfg(not(any(windows, target_os = "macos", all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))))]
const DEV_TRUST: &str = "";

/// This platform's target in the release index.
const TARGET: &str = if cfg!(all(windows, target_arch = "aarch64")) {
    "windows-arm64"
} else if cfg!(windows) {
    "windows-x64"
} else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    "macos-arm64"
} else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
    "macos-x64"
} else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
    "linux-x64"
} else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
    "linux-arm64"
} else {
    "unsupported"
};

/// How an archive earns its install.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Trust {
    Local,
    Sha256(Vec<String>),
    Publisher(String),
}

/// The release the index offers this platform.
#[derive(Clone, Debug)]
pub(crate) struct Release {
    pub version: Version,
    pub url: String,
    pub size: u64,
    pub sha256: String,
    pub trust: Trust,
}

#[allow(clippy::disallowed_methods)]
fn inputs() -> (String, String) {
    let runtime = |name: &str| cfg!(debug_assertions).then(|| std::env::var_os(name)).flatten().and_then(|v| v.into_string().ok());
    (
        runtime("OPENCODE_OFFICE_ENGINE_SOURCE").unwrap_or_else(|| SOURCE.to_owned()),
        runtime("OPENCODE_OFFICE_ENGINE_TRUST").unwrap_or_else(|| TRUST.to_owned()),
    )
}

/// Whether this build has both a source and a trust rule to download an office engine.
pub fn configured() -> bool {
    let (source, trust) = inputs();
    TARGET != "unsupported" && !source.trim().is_empty() && !trust.trim().is_empty()
}

/// The configured source URL (for diagnostics and `--office-check`).
pub fn source_url() -> String {
    inputs().0
}

/// Reads the index and picks this platform's release: one the build accepts from a trusted source.
pub(crate) fn latest() -> Result<Release, Fault> {
    let (source, trust) = inputs();
    let source = source.trim();
    if source.is_empty() || trust.trim().is_empty() {
        return Err(Fault::NotPublished);
    }
    let trust = parse_trust(&trust).ok_or(Fault::Untrusted(Distrust::Rule))?;
    if trust == Trust::Local && !is_local(source) {
        return Err(Fault::Untrusted(Distrust::Rule));
    }
    let index: Value = serde_json::from_slice(&fetch_small(source)?).map_err(|_| Fault::Unexpected { host: Fault::host(source) })?;
    let release = &index["release"];
    let version = release["version"].as_str().and_then(Version::parse).ok_or(Fault::NotPublished)?;
    let target = &release["targets"][TARGET];
    let (Some(url), Some(size), Some(sha256)) = (target["url"].as_str(), target["size"].as_u64(), target["sha256"].as_str()) else {
        return Err(Fault::NotPublished);
    };
    if !version.accepted() {
        return Err(Fault::Incompatible { expected: OFFICE_ENGINE_REVISION, served: version });
    }
    let sha256 = sha256.to_ascii_lowercase();
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Fault::Untrusted(Distrust::Rule));
    }
    if let Trust::Sha256(allowed) = &trust
        && !allowed.contains(&sha256)
    {
        return Err(Fault::Untrusted(Distrust::Rule));
    }
    Ok(Release { version, url: resolve(source, url), size, sha256, trust })
}

pub(crate) fn marker(trust: &Trust, sha256: &str) -> String {
    match trust {
        Trust::Local => "local".to_owned(),
        Trust::Sha256(_) => format!("sha256:{sha256}"),
        Trust::Publisher(name) => format!("publisher:{name}"),
    }
}

pub(crate) fn accepts_install(version_dir: &std::path::Path) -> bool {
    let Some(trust) = parse_trust(&inputs().1) else { return false };
    let marker = std::fs::read_to_string(version_dir.join(TRUST_MARKER)).ok();
    match (marker.as_deref().map(str::trim), &trust) {
        (_, Trust::Local) => true,
        (None, _) => false,
        (Some(m), Trust::Sha256(allowed)) => m.strip_prefix("sha256:").is_some_and(|h| allowed.iter().any(|a| a == h)),
        (Some(m), Trust::Publisher(name)) => m.strip_prefix("publisher:") == Some(name.as_str()),
    }
}

fn parse_trust(rule: &str) -> Option<Trust> {
    let rule = rule.trim();
    if rule == "local" {
        return Some(Trust::Local);
    }
    if let Some(hashes) = rule.strip_prefix("sha256:") {
        let list: Vec<String> = hashes.split(',').map(|h| h.trim().to_ascii_lowercase()).filter(|h| h.len() == 64).collect();
        return (!list.is_empty()).then_some(Trust::Sha256(list));
    }
    rule.strip_prefix("publisher:").map(str::trim).filter(|p| !p.is_empty()).map(|p| Trust::Publisher(p.to_owned()))
}

fn is_local(url: &str) -> bool {
    if url.starts_with("file:") {
        return true;
    }
    let Some(rest) = url.strip_prefix("http://") else { return false };
    let host = rest.split(['/', '?']).next().unwrap_or_default();
    let host = host.rsplit_once(':').filter(|(h, port)| !h.is_empty() && port.bytes().all(|b| b.is_ascii_digit())).map_or(host, |(h, _)| h);
    matches!(host, "127.0.0.1" | "localhost" | "[::1]")
}

fn resolve(index: &str, url: &str) -> String {
    if url.contains("://") || url.starts_with("file:") {
        return url.to_owned();
    }
    if let Some(path) = url.strip_prefix('/') {
        let origin_end = index.find("://").map_or(0, |i| i + 3);
        let origin = index[origin_end..].find('/').map_or(index, |slash| &index[..origin_end + slash]);
        return format!("{origin}/{path}");
    }
    let dir = index.rfind('/').map_or(index, |slash| &index[..=slash]);
    format!("{dir}{url}")
}

pub(crate) fn file_path(url: &str) -> Option<PathBuf> {
    let rest = url.strip_prefix("file:")?;
    let rest = rest.strip_prefix("//").unwrap_or(rest);
    let rest = if cfg!(windows) { rest.strip_prefix('/').filter(|r| r.as_bytes().get(1) == Some(&b':')).unwrap_or(rest) } else { rest };
    Some(PathBuf::from(percent_decode(rest)))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%'
            && let (Some(h), Some(l)) = (bytes.get(i + 1).copied().and_then(hex), bytes.get(i + 2).copied().and_then(hex))
        {
            out.push((h * 16 + l) as u8);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn fetch_small(url: &str) -> Result<Vec<u8>, Fault> {
    let mut body = Vec::new();
    if let Some(path) = file_path(url) {
        std::fs::File::open(path).and_then(|f| f.take(1 << 20).read_to_end(&mut body)).map_err(|_| Fault::NotPublished)?;
        return Ok(body);
    }
    let agent = super::download::agent(Duration::from_secs(15));
    let mut resp = agent.get(url).call().map_err(|e| super::download::request_fault(url, e))?;
    resp.body_mut().as_reader().take(1 << 20).read_to_end(&mut body).map_err(|e| super::download::io_fault(url, &e))?;
    Ok(body)
}
