//! Conservative `.ready-*` and legacy `.staged` retention rules shared between the Windows
//! updater (`features/updater`) and setup (`apps/installer`).
//!
//! A staged sibling folder is retired only with positive evidence that it is both unowned and
//! superseded (a readable bundle version `<= current` or superseded by a newer verified target,
//! plus a parsed owner PID confirmed exited — or a legacy unversioned/unowned folder older than
//! [`LEGACY_READY_GRACE`] whose lock is absent/unlocked). Unknown/unparseable owners, unreadable
//! versions on PID-tagged stages, newer versions, and symlinks/reparse points are always retained.
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::io::ErrorKind;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::fs::MetadataExt as _;
use std::path::Path;
use std::time::Duration;

use windows::Win32::Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
use windows::core::HRESULT;

use crate::EXE;

const REPARSE: u32 = 0x0400;

/// Minimum age before an unowned legacy `.ready-<sha256>` or unversioned legacy `.staged` folder
/// may be retired without a live-PID tag.
pub const LEGACY_READY_GRACE: Duration = Duration::from_secs(24 * 60 * 60);

/// Ownership parsed from the suffix after `.<folder>.ready-`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadyOwner {
    /// Modern PID-tagged stage: `<64-hex-sha256>-<pid>-<seq>`.
    Pid { pid: u32 },
    /// Legacy pre-PID stage: exact 64 ASCII hex digits (`<sha256>`).
    LegacySha,
    /// Unrecognized or malformed suffix: must be retained conservatively.
    Unknown,
}

/// Inputs for deciding whether a staged sibling beside the install root is superseded.
pub struct ReadySweepContext<'a> {
    /// Version currently running or freshly installed at `root`.
    pub current_version: &'a str,
    /// Verified pending stage to retain, if any: `(dir_file_name, staged_version)`.
    pub keep_ready: Option<(&'a str, &'a str)>,
    /// PID of the sweeping process.
    pub self_pid: u32,
}

/// ASCII case-insensitive `strip_prefix` safe on arbitrary UTF-8 names.
pub fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let len = prefix.len();
    s.is_char_boundary(len)
        .then(|| s[..len].eq_ignore_ascii_case(prefix).then_some(&s[len..]))
        .flatten()
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Parses the owner tag from the suffix after `.<folder>.ready-`.
pub fn parse_ready_owner(rest: &str) -> ReadyOwner {
    if is_sha256_hex(rest) {
        return ReadyOwner::LegacySha;
    }
    let Some((sha, tail)) = rest.split_once('-') else {
        return ReadyOwner::Unknown;
    };
    if !is_sha256_hex(sha) {
        return ReadyOwner::Unknown;
    }
    let Some((pid_s, seq_s)) = tail.split_once('-') else {
        return ReadyOwner::Unknown;
    };
    let (Ok(pid), Ok(_seq)) = (pid_s.parse::<u32>(), seq_s.parse::<u64>()) else {
        return ReadyOwner::Unknown;
    };
    if pid == 0 {
        return ReadyOwner::Unknown;
    }
    ReadyOwner::Pid { pid }
}

/// True only once `pid` has completely exited (signaled handle or `ERROR_INVALID_PARAMETER`).
/// Returns `false` conservatively on access errors or unknown states.
pub fn process_gone(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // SAFETY: queries synchronization state only and closes any returned handle once.
    match unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) } {
        Ok(h) => {
            // SAFETY: `h` is a valid owned `PROCESS_SYNCHRONIZE` handle; closed immediately after.
            let done = unsafe { WaitForSingleObject(h, 0) == WAIT_OBJECT_0 };
            // SAFETY: `h` is owned by this function and closed once.
            unsafe { CloseHandle(h).ok() };
            done
        }
        Err(e) => e.code() == HRESULT::from_win32(ERROR_INVALID_PARAMETER.0),
    }
}

fn parse_comparable_version(v: &str) -> Option<([u32; 3], Option<(&str, u64)>)> {
    let trimmed = v.trim();
    let v = trimmed.strip_prefix('v').unwrap_or(trimmed);
    let (core, pre) = match v.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (v, None),
    };
    let mut parts = core.split('.').map(|p| p.parse::<u32>().ok());
    let nums = [parts.next()??, parts.next()??, parts.next()??];
    if parts.next().is_some() {
        return None;
    }
    let pre = match pre {
        None => None,
        Some(rest) => {
            let (tag, num) = rest.rsplit_once(['-', '.'])?;
            if tag.is_empty() {
                return None;
            }
            Some((tag, num.parse::<u64>().ok()?))
        }
    };
    Some((nums, pre))
}

/// True when `candidate` is positively known to be equal to or older than `reference`.
/// Returns `false` conservatively for newer, incomparable, or unparseable version strings.
pub fn is_superseded_version(candidate: &str, reference: &str) -> bool {
    let (candidate, reference) = (candidate.trim(), reference.trim());
    if candidate.is_empty() || reference.is_empty() {
        return false;
    }
    if candidate == reference {
        return true;
    }
    let (Some((s_core, s_pre)), Some((c_core, c_pre))) = (parse_comparable_version(candidate), parse_comparable_version(reference)) else {
        return false;
    };
    match (s_pre, c_pre) {
        (None, None) => s_core <= c_core,
        (Some((st, sn)), Some((ct, cn))) if st.eq_ignore_ascii_case(ct) => (s_core, sn) <= (c_core, cn),
        _ => false,
    }
}

fn is_reparse_or_symlink(meta: &std::fs::Metadata) -> bool {
    meta.file_type().is_symlink() || meta.file_attributes() & REPARSE != 0
}

fn is_older_than(meta: &std::fs::Metadata, grace: Duration) -> bool {
    meta.modified().is_ok_and(|at| at.elapsed().is_ok_and(|age| age >= grace))
}

fn dir_lock_free(dir: &Path) -> bool {
    let lock = dir.join(".lock");
    match std::fs::symlink_metadata(&lock) {
        Ok(m) if is_reparse_or_symlink(&m) => return false,
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => return true,
        Err(_) => return false,
    }
    match std::fs::OpenOptions::new().read(true).write(true).open(&lock) {
        Ok(file) => file.try_lock().is_ok(),
        Err(e) if e.kind() == ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

fn version_superseded_in_ctx(candidate: &str, ctx: &ReadySweepContext<'_>) -> bool {
    is_superseded_version(candidate, ctx.current_version)
        || ctx.keep_ready.is_some_and(|(_, keep_ver)| is_superseded_version(candidate, keep_ver))
}

/// Conservative check for retiring a `.<folder>.ready-<rest>` sibling directory.
pub fn should_retire_ready(entry_name: &str, path: &Path, rest: &str, ctx: &ReadySweepContext<'_>) -> bool {
    if ctx.keep_ready.is_some_and(|(keep_name, _)| keep_name.eq_ignore_ascii_case(entry_name)) {
        return false;
    }
    let Ok(meta) = std::fs::symlink_metadata(path) else { return false };
    if is_reparse_or_symlink(&meta) || !meta.is_dir() {
        return false;
    }
    match parse_ready_owner(rest) {
        ReadyOwner::Unknown => false,
        ReadyOwner::Pid { pid } => {
            if pid != ctx.self_pid && !process_gone(pid) {
                return false;
            }
            if !dir_lock_free(path) {
                return false;
            }
            let Some(cand_ver) = bundle_version(path) else { return false };
            version_superseded_in_ctx(&cand_ver, ctx)
        }
        ReadyOwner::LegacySha => {
            if !is_older_than(&meta, LEGACY_READY_GRACE) || !dir_lock_free(path) {
                return false;
            }
            match bundle_version(path) {
                Some(cand_ver) => version_superseded_in_ctx(&cand_ver, ctx),
                None => true,
            }
        }
    }
}

/// Conservative check for retiring a legacy `.<folder>.staged` sibling directory.
pub fn should_retire_legacy_staged(path: &Path, ctx: &ReadySweepContext<'_>) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else { return false };
    if is_reparse_or_symlink(&meta) || !meta.is_dir() || !dir_lock_free(path) {
        return false;
    }
    match bundle_version(path) {
        Some(cand_ver) => version_superseded_in_ctx(&cand_ver, ctx),
        None => is_older_than(&meta, LEGACY_READY_GRACE),
    }
}

/// Reads `ProductVersion` (falling back to `FileVersion`) from `dir\opencode-desktop.exe`'s PE
/// version resource without executing the binary or following symlinks/reparse points.
pub fn bundle_version(dir: &Path) -> Option<String> {
    let dir_meta = std::fs::symlink_metadata(dir).ok()?;
    if is_reparse_or_symlink(&dir_meta) || !dir_meta.is_dir() {
        return None;
    }
    let exe = dir.join(EXE);
    let exe_meta = std::fs::symlink_metadata(&exe).ok()?;
    if is_reparse_or_symlink(&exe_meta) || !exe_meta.is_file() {
        return None;
    }
    read_pe_version(&exe)
}

#[link(name = "version")]
unsafe extern "system" {
    fn GetFileVersionInfoSizeW(file: *const u16, handle: *mut u32) -> u32;
    fn GetFileVersionInfoW(file: *const u16, handle: u32, len: u32, data: *mut c_void) -> i32;
    fn VerQueryValueW(block: *const c_void, sub_block: *const u16, buffer: *mut *const c_void, len: *mut u32) -> i32;
}

fn read_pe_version(exe: &Path) -> Option<String> {
    let wide: Vec<u16> = exe.as_os_str().encode_wide().chain([0]).collect();
    let mut dummy = 0u32;
    // SAFETY: `wide` is a NUL-terminated UTF-16 path; `dummy` is a valid writable out-param.
    let size = unsafe { GetFileVersionInfoSizeW(wide.as_ptr(), &mut dummy) };
    if size == 0 || size > 4 * 1024 * 1024 {
        return None;
    }
    let mut data = vec![0u8; size as usize];
    // SAFETY: `wide` is NUL-terminated and `data` owns `size` writable bytes.
    if unsafe { GetFileVersionInfoW(wide.as_ptr(), 0, size, data.as_mut_ptr().cast()) } == 0 {
        return None;
    }
    let mut langs = query_translations(&data);
    if !langs.contains(&(0x0409, 0x04B0)) {
        langs.push((0x0409, 0x04B0));
    }
    for (lang, cp) in langs {
        for field in ["ProductVersion", "FileVersion"] {
            let sub = format!(r"\StringFileInfo\{lang:04x}{cp:04x}\{field}");
            if let Some(ver) = query_version_string(&data, &sub) {
                return Some(ver);
            }
        }
    }
    None
}

fn query_bytes<'a>(data: &'a [u8], sub_block: &str, unit_bytes: usize) -> Option<&'a [u8]> {
    let query: Vec<u16> = sub_block.encode_utf16().chain([0]).collect();
    let mut ptr: *const c_void = core::ptr::null();
    let mut len = 0u32;
    // SAFETY: `data` is an initialized version-info block from `GetFileVersionInfoW` and `query`
    // is NUL-terminated; `VerQueryValueW` writes a pointer within `data` and its length.
    if unsafe { VerQueryValueW(data.as_ptr().cast(), query.as_ptr(), &mut ptr, &mut len) } == 0 || ptr.is_null() || len == 0 {
        return None;
    }
    let base = data.as_ptr().addr();
    let end = base.checked_add(data.len())?;
    let start = ptr.addr();
    let byte_len = (len as usize).checked_mul(unit_bytes)?;
    if start < base || start.checked_add(byte_len)? > end {
        return None;
    }
    let off = start - base;
    Some(&data[off..off + byte_len])
}

fn query_translations(data: &[u8]) -> Vec<(u16, u16)> {
    let Some(raw) = query_bytes(data, r"\VarFileInfo\Translation", 1) else {
        return Vec::new();
    };
    raw.chunks_exact(4)
        .map(|c| (u16::from_le_bytes([c[0], c[1]]), u16::from_le_bytes([c[2], c[3]])))
        .collect()
}

fn query_version_string(data: &[u8], sub_block: &str) -> Option<String> {
    let raw = query_bytes(data, sub_block, 2)?;
    let units: Vec<u16> = raw.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    let nul = units.iter().position(|&u| u == 0).unwrap_or(units.len());
    let text = String::from_utf16(&units[..nul]).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}
