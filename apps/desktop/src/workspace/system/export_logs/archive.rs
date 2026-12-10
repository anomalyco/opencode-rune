//! Archive builder, bounded redacted log collector, and PKZIP 2.0 writer for `Export Logs`.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use net_trust::sidecar::is_reparse_or_symlink;
use serde_json::{Value, json};

use super::diagnostics::{self, DiagnosticBundle};
use super::trace_sanitize::sanitize_perf_v1_trace;
use super::redact::Redactor;

/// Files older than 24 hours stay out (`EXPORT_WINDOW`).
const WINDOW_MS: i64 = 24 * 60 * 60 * 1000;
/// Per-file tail cap (`10 MiB`) so exporting never hangs or bloats.
const MAX_FILE: u64 = 10 * 1024 * 1024;
/// Hard total compressed ZIP cap (`50 MiB`).
const MAX_ARCHIVE_BYTES: u64 = 50 * 1024 * 1024;
/// Maximum number of recent `opencode-perf-*.json` traces bundled from Downloads.
const MAX_DOWNLOAD_PERF_TRACES: usize = 10;

pub(super) struct ExportInputs {
    pub(super) now: i64,
    pub(super) iso: String,
    pub(super) attempt: u64,
    pub(super) downloads: PathBuf,
    pub(super) data_dir: Option<PathBuf>,
    pub(super) logs_dir: Option<PathBuf>,
    pub(super) engine_profile: Option<PathBuf>,
    pub(super) home: String,
    pub(super) bundle: DiagnosticBundle,
}

/// Resolves deduplicated local server log folders: `$XDG_DATA_HOME/opencode/log`,
/// `<home>/.local/share/opencode/log`, and `<data>/opencode/log` (isolated server runs).
pub(super) fn server_log_roots(data_dir: Option<&Path>, home: &str) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut push = |candidate: PathBuf| {
        if !roots.iter().any(|existing| existing == &candidate) {
            roots.push(candidate);
        }
    };
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME")
        && !xdg.is_empty()
    {
        push(PathBuf::from(xdg).join("opencode").join("log"));
    }
    if !home.is_empty() {
        push(Path::new(home).join(".local").join("share").join("opencode").join("log"));
    }
    if let Some(data) = data_dir {
        push(data.join("opencode").join("log"));
    }
    roots
}

pub(super) fn write_archive(inputs: ExportInputs) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(&inputs.downloads)?;
    let downloads = inputs.downloads.clone();
    let stamp_str = stamp(&inputs.iso);
    let output = unique_output(&downloads, &stamp_str);
    let temp = downloads.join(format!(
        ".opencode-debug-{stamp_str}-{}-{}.zip.part",
        std::process::id(),
        inputs.attempt,
    ));
    let write_result = write_zip(&temp, inputs);
    if let Err(e) = write_result {
        drop(std::fs::remove_file(&temp));
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&temp, &output) {
        let fallback = unique_output(&downloads, &stamp_str);
        if fallback != output && std::fs::rename(&temp, &fallback).is_ok() {
            return Ok(fallback);
        }
        drop(std::fs::remove_file(&temp));
        return Err(e);
    }
    Ok(output)
}

fn unique_output(downloads: &Path, stamp_str: &str) -> PathBuf {
    let base = ["opencode-debug-", stamp_str].concat();
    let first = downloads.join([base.as_str(), ".zip"].concat());
    if !first.exists() {
        return first;
    }
    for n in 2..=999 {
        let candidate = downloads.join(format!("{base}-{n}.zip"));
        if !candidate.exists() {
            return candidate;
        }
    }
    downloads.join(format!("{base}-{}.zip", std::process::id()))
}

fn write_zip(dest: &Path, inputs: ExportInputs) -> std::io::Result<()> {
    let ExportInputs {
        now,
        iso,
        attempt: _,
        downloads,
        data_dir,
        logs_dir,
        engine_profile,
        home,
        bundle,
    } = inputs;

    let redactor = Redactor::new(&home);
    let data_dir = data_dir.as_deref();
    let logs_dir = logs_dir.as_deref();
    let data_logs_dir = data_dir.map(|d| d.join("logs"));
    let server_logs = server_log_roots(data_dir, &home);

    let cutoff = now - WINDOW_MS;
    let mut files = Vec::new();
    if let Some(dir) = logs_dir {
        collect(dir, "desktop", &[], cutoff, &mut files);
    }
    if let Some(ref mem_dir) = data_logs_dir
        && logs_dir != Some(mem_dir.as_path())
    {
        collect_memory_logs(mem_dir, "desktop", cutoff, &mut files);
    }
    for (i, dir) in server_logs.iter().enumerate() {
        collect(dir, &format!("server-{}", i + 1), &[], cutoff, &mut files);
    }
    // Host-side browser engine lifecycle logs only (never Chromium debug.log / engine-stderr.log).
    if let Some(profile) = engine_profile.as_deref() {
        collect_named(
            profile,
            "browser-engine",
            &["engine-host.log", "engine-host.prev.log"],
            cutoff,
            &mut files,
        );
    }
    // Newest logs first so the 50 MiB total archive cap always preserves the freshest diagnostics.
    files.sort_by(|a, b| b.modified_ms.cmp(&a.modified_ms).then_with(|| a.rel.cmp(&b.rel)));

    let mut perf_traces = Vec::new();
    collect_perf_traces(&downloads, cutoff, &mut perf_traces);

    let mut zip = Zip::new(BufWriter::new(File::create(dest)?), dos_time(&iso));
    let mut used_names: HashSet<String> = HashSet::from(["manifest.json".to_owned()]);
    let mut included: Vec<String> = Vec::new();
    let mut truncated: Vec<String> = Vec::new();
    let mut skipped: Vec<Value> = Vec::new();
    let mut redacted_files_count: usize = 0;
    let mut excluded_binary_count: usize = 0;

    // Write structured diagnostic JSONs first so they are always present even under tight size caps.
    let structured = diagnostics::finalize(bundle, &iso, data_dir, logs_dir, &redactor);
    for (name, bytes) in structured {
        used_names.insert(name.to_owned());
        zip.add(name, &bytes)?;
        included.push(name.to_owned());
        redacted_files_count += 1;
    }

    // Bundle recent `opencode-perf-*.json` (`rune.perf.v1`) traces saved via the Perf Panel's
    // download button, validating schema/allowlist and scrubbing every string through `Redactor`.
    for (idx, trace) in perf_traces.iter().take(MAX_DOWNLOAD_PERF_TRACES).enumerate() {
        let entry_name = sanitize_perf_trace_entry(&trace.file_name, idx, &mut used_names);
        if zip.bytes_written() >= MAX_ARCHIVE_BYTES {
            skipped.push(json!({ "file": entry_name, "reason": "archive_size_cap" }));
            continue;
        }
        match read_verified_perf_trace(&trace.path, &redactor) {
            Ok(Some(bytes)) => {
                zip.add(&entry_name, &bytes)?;
                included.push(entry_name);
                redacted_files_count += 1;
            }
            Ok(None) => {
                skipped.push(json!({ "file": entry_name, "reason": "invalid_or_oversized_perf_trace" }));
            }
            Err(e) => {
                skipped.push(json!({
                    "file": entry_name,
                    "error": redactor.redact_str(&e.to_string()),
                }));
            }
        }
    }

    // Reserve one slot for `manifest.json` so `Zip::count` (u16) never overflows.
    let max_log_files = usize::from(u16::MAX).saturating_sub(included.len() + 1);
    for f in files.iter().take(max_log_files) {
        let entry_name = sanitize_zip_entry(&f.prefix, &f.rel, &redactor, &mut used_names);
        if zip.bytes_written() >= MAX_ARCHIVE_BYTES {
            skipped.push(json!({ "file": entry_name, "reason": "archive_size_cap" }));
            continue;
        }
        match read_tail(&f.path) {
            Ok(Some((raw, was_truncated))) => {
                let Some(cleaned) = redactor.redact_log_file(&entry_name, &raw, was_truncated) else {
                    excluded_binary_count += 1;
                    skipped.push(json!({ "file": entry_name, "reason": "binary_excluded" }));
                    continue;
                };
                if was_truncated {
                    truncated.push(entry_name.clone());
                }
                zip.add(&entry_name, &cleaned)?;
                included.push(entry_name);
                redacted_files_count += 1;
            }
            Ok(None) => {
                skipped.push(json!({ "file": entry_name, "reason": "non_regular_or_symlink" }));
            }
            Err(e) => {
                skipped.push(json!({
                    "file": entry_name,
                    "error": redactor.redact_str(&e.to_string()),
                }));
            }
        }
    }

    included.push("manifest.json".to_owned());
    let mut manifest = json!({
        "schema": "opencode.debug.manifest.v2",
        "generated": iso,
        "version": crate::updater::build_version(),
        "channel": crate::updater::build_channel(),
        "commit": crate::updater::build_commit(),
        "name": "OpenCode (Rune)",
        "packaged": !cfg!(debug_assertions),
        "platform": platform(),
        "arch": arch(),
        "redaction_applied": true,
        "redaction_summary": {
            "rules": [
                "home_and_user_paths",
                "pem_private_keys",
                "auth_headers_and_cookies",
                "api_keys_tokens_and_jwts",
                "key_aware_json_redaction",
                "url_userinfo_query_secrets_and_remote_hosts",
                "private_ips_domains_and_emails",
                "browser_jsonl_origins_and_tunnel_hosts",
                "sanitized_zip_entry_names",
                "allowlisted_perf_traces",
                "binary_files_excluded"
            ],
            "redactedFilesCount": redacted_files_count,
            "excludedBinaryCount": excluded_binary_count,
        },
        "limits": {
            "windowHours": 24,
            "maxFileBytes": MAX_FILE,
            "maxArchiveBytes": MAX_ARCHIVE_BYTES,
        },
        "userData": data_dir.map(|d| redactor.redact_path(d)),
        "logs": logs_dir.map(|d| redactor.redact_path(d)),
        "dataLogs": data_logs_dir.as_deref().map(|d| redactor.redact_path(d)),
        "serverLogs": server_logs.iter().map(|d| redactor.redact_path(d)).collect::<Vec<_>>(),
        "included": included,
        "truncated": truncated,
        "skipped": skipped,
    });
    redactor.redact_json(&mut manifest);
    zip.add(
        "manifest.json",
        serde_json::to_string_pretty(&manifest).unwrap_or_default().as_bytes(),
    )?;
    zip.finish()
}

/// Opens a regular, non-symlink file once without following final-component links (`O_NOFOLLOW |
/// O_NONBLOCK` on Unix; `FILE_FLAG_OPEN_REPARSE_POINT` + handle reparse check on Windows).
fn open_regular_nofollow(path: &Path) -> std::io::Result<Option<(File, u64)>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT (0x0020_0000): opens the link itself instead of following.
        opts.custom_flags(0x0020_0000);
    }
    let file = match opts.open(path) {
        Ok(f) => f,
        #[cfg(unix)]
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Ok(None),
        #[cfg(windows)]
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return Ok(None),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.file_type().is_file() || meta.file_type().is_symlink() {
        return Ok(None);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Ok(None);
        }
    }
    Ok(Some((file, meta.len())))
}

/// Reads a bounded regular file via a single nofollow open (used for `last-exit.bin`).
pub(super) fn read_small_file_nofollow(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let (file, len) = open_regular_nofollow(path).ok()??;
    if len > max_bytes {
        return None;
    }
    let mut buf = Vec::with_capacity((len as usize).min(4096));
    file.take(max_bytes.saturating_add(1)).read_to_end(&mut buf).ok()?;
    ((buf.len() as u64) <= max_bytes).then_some(buf)
}

/// Reads up to the last `MAX_FILE` bytes of `path` via a single nofollow handle.
fn read_tail(path: &Path) -> std::io::Result<Option<(Vec<u8>, bool)>> {
    let Some((mut file, len)) = open_regular_nofollow(path)? else {
        return Ok(None);
    };
    let offset = len.saturating_sub(MAX_FILE);
    if offset > 0 {
        file.seek(SeekFrom::Start(offset))?;
    }
    let mut data = Vec::with_capacity((len.min(MAX_FILE) as usize).min(1024 * 1024));
    file.take(MAX_FILE).read_to_end(&mut data)?;
    Ok(Some((data, offset > 0)))
}

/// Opens an `opencode-perf-*.json` trace once with nofollow, reads strictly at most `MAX_FILE`,
/// validates `schema == "rune.perf.v1"`, filters to an explicit field allowlist, and scrubs it.
fn read_verified_perf_trace(path: &Path, redactor: &Redactor) -> std::io::Result<Option<Vec<u8>>> {
    let Some((file, len)) = open_regular_nofollow(path)? else {
        return Ok(None);
    };
    if len > MAX_FILE {
        return Ok(None);
    }
    let mut raw = Vec::with_capacity((len as usize).min(1024 * 1024));
    file.take(MAX_FILE.saturating_add(1)).read_to_end(&mut raw)?;
    if (raw.len() as u64) > MAX_FILE {
        return Ok(None);
    }
    let Ok(val) = serde_json::from_slice::<Value>(&raw) else {
        return Ok(None);
    };
    let Some(clean) = sanitize_perf_v1_trace(val, redactor) else {
        return Ok(None);
    };
    Ok(Some(serde_json::to_string(&clean).unwrap_or_default().into_bytes()))
}

struct Entry {
    prefix: String,
    rel: Vec<String>,
    path: PathBuf,
    modified_ms: i64,
}

struct PerfTraceEntry {
    file_name: String,
    path: PathBuf,
    modified_ms: i64,
}

fn collect(dir: &Path, prefix: &str, rel_dir: &[String], cutoff: i64, out: &mut Vec<Entry>) {
    if is_reparse_or_symlink(dir) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let path = e.path();
        if is_reparse_or_symlink(&path) {
            continue;
        }
        let Ok(ft) = e.file_type() else { continue };
        let file_name = e.file_name().to_string_lossy().into_owned();
        if ft.is_dir() {
            let mut next_rel = rel_dir.to_vec();
            next_rel.push(file_name);
            collect(&path, prefix, &next_rel, cutoff, out);
            continue;
        }
        if !ft.is_file() || should_skip(&file_name) {
            continue;
        }
        let Ok(meta) = e.metadata() else { continue };
        let modified_ms = modified_millis(&meta);
        if modified_ms < cutoff {
            continue;
        }
        let mut rel = rel_dir.to_vec();
        rel.push(file_name);
        out.push(Entry { prefix: prefix.to_owned(), rel, path, modified_ms });
    }
}

/// Collects `memory-*.jsonl` diagnostic logs from `<data>/logs` (missed by `dirs::logs()`).
fn collect_memory_logs(dir: &Path, prefix: &str, cutoff: i64, out: &mut Vec<Entry>) {
    if is_reparse_or_symlink(dir) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let path = e.path();
        if is_reparse_or_symlink(&path) {
            continue;
        }
        let Ok(ft) = e.file_type() else { continue };
        if !ft.is_file() {
            continue;
        }
        let file_name = e.file_name().to_string_lossy().into_owned();
        if !(file_name.starts_with("memory-") && file_name.ends_with(".jsonl")) {
            continue;
        }
        let Ok(meta) = e.metadata() else { continue };
        let modified_ms = modified_millis(&meta);
        if modified_ms < cutoff {
            continue;
        }
        let rel = vec![file_name];
        if !out.iter().any(|existing| existing.prefix == prefix && existing.rel == rel) {
            out.push(Entry { prefix: prefix.to_owned(), rel, path, modified_ms });
        }
    }
}

/// Collects recent `opencode-perf-*.json` traces from Downloads (non-recursive, newest first).
fn collect_perf_traces(downloads: &Path, cutoff: i64, out: &mut Vec<PerfTraceEntry>) {
    if is_reparse_or_symlink(downloads) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(downloads) else { return };
    for e in entries.flatten() {
        let path = e.path();
        if is_reparse_or_symlink(&path) {
            continue;
        }
        let Ok(ft) = e.file_type() else { continue };
        if !ft.is_file() {
            continue;
        }
        let file_name = e.file_name().to_string_lossy().into_owned();
        if !(file_name.starts_with("opencode-perf-") && file_name.ends_with(".json")) {
            continue;
        }
        let Ok(meta) = e.metadata() else { continue };
        let modified_ms = modified_millis(&meta);
        if modified_ms < cutoff || meta.len() > MAX_FILE {
            continue;
        }
        out.push(PerfTraceEntry { file_name, path, modified_ms });
    }
    out.sort_by(|a, b| b.modified_ms.cmp(&a.modified_ms).then_with(|| a.file_name.cmp(&b.file_name)));
}

fn collect_named(dir: &Path, prefix: &str, names: &[&str], cutoff: i64, out: &mut Vec<Entry>) {
    if is_reparse_or_symlink(dir) {
        return;
    }
    for &file_name in names {
        let path = dir.join(file_name);
        if is_reparse_or_symlink(&path) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
        if !meta.file_type().is_file() {
            continue;
        }
        let modified_ms = modified_millis(&meta);
        if modified_ms < cutoff {
            continue;
        }
        out.push(Entry {
            prefix: prefix.to_owned(),
            rel: vec![file_name.to_owned()],
            path,
            modified_ms,
        });
    }
}

/// Sanitizes a log ZIP entry path into strict safe ASCII (`[A-Za-z0-9._-/]`), scrubbing any
/// embedded hostnames/usernames/IPs/emails and guaranteeing uniqueness.
fn sanitize_zip_entry(
    prefix: &str,
    rel: &[String],
    redactor: &Redactor,
    used: &mut HashSet<String>,
) -> String {
    let mut parts = Vec::with_capacity(rel.len() + 1);
    parts.push(prefix.to_owned());
    for seg in rel {
        if let Some(clean) = sanitize_zip_segment(seg, redactor) {
            parts.push(clean);
        }
    }
    if parts.len() == 1 {
        parts.push("log.txt".to_owned());
    }
    unique_zip_entry(parts.join("/"), used)
}

/// Sanitizes a `Downloads/opencode-perf-*.json` entry name: allows only clean
/// `opencode-perf-<digits-and-dashes>.json`, replacing any other filename with a synthetic name.
fn sanitize_perf_trace_entry(
    file_name: &str,
    idx: usize,
    used: &mut HashSet<String>,
) -> String {
    let safe_base = file_name
        .strip_prefix("opencode-perf-")
        .and_then(|s| s.strip_suffix(".json"))
        .filter(|mid| {
            !mid.is_empty()
                && mid.len() <= 32
                && mid.bytes().all(|b| b.is_ascii_digit() || b == b'-')
        })
        .map_or_else(
            || format!("opencode-perf-trace-{}.json", idx + 1),
            |_| file_name.to_owned(),
        );
    unique_zip_entry(["perf/traces/", &safe_base].concat(), used)
}

fn sanitize_zip_segment(raw: &str, redactor: &Redactor) -> Option<String> {
    let scrubbed = redactor.redact_str(raw);
    let mut out = String::with_capacity(scrubbed.len().min(64));
    let mut prev_underscore = false;
    for b in scrubbed.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.') {
            out.push(b as char);
            prev_underscore = false;
        } else if !prev_underscore {
            out.push('_');
            prev_underscore = true;
        }
        if out.len() >= 64 {
            break;
        }
    }
    while out.contains("..") {
        out = out.replace("..", "_");
    }
    let trimmed = out.trim_matches(['.', '_']);
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn unique_zip_entry(candidate: String, used: &mut HashSet<String>) -> String {
    if used.insert(candidate.clone()) {
        return candidate;
    }
    let (dir, file) = match candidate.rsplit_once('/') {
        Some((d, f)) => (Some(d), f),
        None => (None, candidate.as_str()),
    };
    let (stem, ext) = match file.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, format!(".{e}")),
        _ => (file, String::new()),
    };
    for n in 2..=9999 {
        let next = match dir {
            Some(d) => format!("{d}/{stem}-{n}{ext}"),
            None => format!("{stem}-{n}{ext}"),
        };
        if used.insert(next.clone()) {
            return next;
        }
    }
    candidate
}

fn modified_millis(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i64)
}

fn should_skip(file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();
    lower.ends_with(".heapsnapshot")
        || lower.ends_with(".lock")
        || lower.ends_with(".dmp")
        || lower.ends_with(".sqlite")
        || lower.ends_with(".sqlite-wal")
        || lower.ends_with(".sqlite-shm")
        || lower.ends_with(".sqlite-journal")
        || lower == "service.json"
        || lower == "debug.log"
        || lower == "engine-stderr.log"
        || lower == "engine-stderr.prev.log"
}

/// `20261108T031502`: the UTC time without separators (`stamp()`).
fn stamp(iso: &str) -> String {
    let prefix = &iso[..iso.floor_char_boundary(iso.len().min(19))];
    let mut out = String::with_capacity(prefix.len());
    for b in prefix.bytes() {
        if b != b'-' && b != b':' {
            out.push(b as char);
        }
    }
    out
}

/// The UTC time `iso` as a zip entry's DOS time and date.
fn dos_time(iso: &str) -> [u16; 2] {
    let n = |r: std::ops::Range<usize>| iso.get(r).and_then(|s| s.parse::<u16>().ok()).unwrap_or(0);
    let (y, mo, d, h, mi, s) =
        (n(0..4).max(1980), n(5..7), n(8..10), n(11..13), n(14..16), n(17..19));
    [h << 11 | mi << 5 | (s / 2), (y - 1980) << 9 | mo << 5 | d]
}

/// Node's `process.platform` and `process.arch` names, as Desktop's manifest has them.
pub(super) fn platform() -> &'static str {
    match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    }
}

pub(super) fn arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    }
}

/// A zip writer for deflated entries (PKZIP 2.0, no data descriptors, so every unzipper and
/// macOS Archive Utility read it).
struct Zip<W: Write> {
    out: W,
    time: [u16; 2],
    at: u64,
    central: Vec<u8>,
    count: u16,
}

impl<W: Write> Zip<W> {
    fn new(out: W, time: [u16; 2]) -> Self {
        Zip { out, time, at: 0, central: Vec::new(), count: 0 }
    }

    fn bytes_written(&self) -> u64 {
        self.at
    }

    fn add(&mut self, name: &str, data: &[u8]) -> std::io::Result<()> {
        let mut enc =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(data)?;
        let packed = enc.finish()?;
        let crc = crc32fast::hash(data);
        let (name, offset) = (name.as_bytes(), u32::try_from(self.at).unwrap_or(u32::MAX));
        let sizes = [
            u32::try_from(packed.len()).unwrap_or(u32::MAX),
            u32::try_from(data.len()).unwrap_or(u32::MAX),
        ];
        let time = self.time;
        let common = |h: &mut Vec<u8>| {
            h.extend_from_slice(&20u16.to_le_bytes());
            h.extend_from_slice(&(1u16 << 11).to_le_bytes());
            h.extend_from_slice(&8u16.to_le_bytes());
            h.extend_from_slice(&time[0].to_le_bytes());
            h.extend_from_slice(&time[1].to_le_bytes());
            h.extend_from_slice(&crc.to_le_bytes());
            h.extend_from_slice(&sizes[0].to_le_bytes());
            h.extend_from_slice(&sizes[1].to_le_bytes());
            h.extend_from_slice(&(name.len() as u16).to_le_bytes());
            h.extend_from_slice(&0u16.to_le_bytes());
        };
        let mut local = Vec::with_capacity(30 + name.len());
        local.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        common(&mut local);
        local.extend_from_slice(name);
        self.out.write_all(&local)?;
        self.out.write_all(&packed)?;
        self.at += (local.len() + packed.len()) as u64;
        let c = &mut self.central;
        c.reserve(46 + name.len());
        c.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        c.extend_from_slice(&20u16.to_le_bytes());
        common(c);
        c.extend_from_slice(&[0u8; 10]);
        c.extend_from_slice(&offset.to_le_bytes());
        c.extend_from_slice(name);
        self.count += 1;
        Ok(())
    }

    fn finish(mut self) -> std::io::Result<()> {
        let size = self.central.len() as u32;
        self.out.write_all(&self.central)?;
        let mut end = [0u8; 22];
        end[0..4].copy_from_slice(&0x0605_4b50u32.to_le_bytes());
        end[8..10].copy_from_slice(&self.count.to_le_bytes());
        end[10..12].copy_from_slice(&self.count.to_le_bytes());
        end[12..16].copy_from_slice(&size.to_le_bytes());
        end[16..20].copy_from_slice(&u32::try_from(self.at).unwrap_or(u32::MAX).to_le_bytes());
        self.out.write_all(&end)?;
        self.out.flush()
    }
}
