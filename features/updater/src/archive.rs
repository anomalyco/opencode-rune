//! Safe streaming `.tar.zst` unpacker for macOS and Windows desktop updates.
//!
//! Unpacks POSIX ustar (plus PAX `x`/`g` and GNU `L`/`K` long-name/link) tar streams wrapped in
//! Zstandard (bounded to an 8 MiB window, matching zstd level 19). Refuses path traversal,
//! absolute paths, Windows reserved filenames, symlinks on Windows, symlinks that escape the
//! destination root on Unix, duplicate entries, special device/FIFO nodes, and oversized payloads.

use std::collections::HashSet;
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{BufReader, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

/// Largest zstd window permitted (2^23 = 8 MiB, matching `zstd -19`).
const MAX_WINDOW_LOG: u32 = 23;
const MAX_ENTRY_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_ENTRIES: usize = 32_768;
const MAX_EXTENDED_HEADER_BYTES: u64 = 64 * 1024;
const MAX_TRAILER_BYTES: usize = 64 * 1024;
const IO_BUF_BYTES: usize = 256 * 1024;

/// Unpacks a verified `.tar.zst` file at `archive` into a fresh destination directory `dest`.
pub(crate) fn unpack_tar_zst_file(archive: &Path, dest: &Path) -> Result<(), String> {
    let file = File::open(archive).map_err(|e| format!("could not open update archive: {e}"))?;
    let mut reader = BufReader::with_capacity(IO_BUF_BYTES, file);
    unpack_tar_zst(&mut reader, dest)
}

/// Unpacks a `.tar.zst` stream from `archive` into `dest`.
pub(crate) fn unpack_tar_zst(archive: &mut dyn Read, dest: &Path) -> Result<(), String> {
    let dest_meta = std::fs::symlink_metadata(dest).map_err(|e| format!("could not inspect unpack dir: {e}"))?;
    if dest_meta.file_type().is_symlink() || !dest_meta.is_dir() {
        return Err("unpack destination is not a real directory".into());
    }
    let mut decoder = zstd::stream::read::Decoder::new(archive).map_err(|e| format!("could not initialize zstd decoder: {e}"))?;
    decoder.window_log_max(MAX_WINDOW_LOG).map_err(|e| format!("could not configure zstd window: {e}"))?;

    let mut made_dirs = HashSet::from([dest.to_owned()]);
    let mut buf = vec![0u8; IO_BUF_BYTES];
    let mut header = [0u8; 512];
    let mut overrides = NextEntryOverrides::default();
    let mut total_bytes: u64 = 0;
    let mut entry_count: usize = 0;

    loop {
        if !read_header_block(&mut decoder, &mut header)? {
            break;
        }
        if header.iter().all(|&b| b == 0) {
            drain_trailing_zero_blocks(&mut decoder)?;
            break;
        }
        entry_count += 1;
        if entry_count > MAX_ENTRIES {
            return Err("update archive exceeds maximum entry count".into());
        }
        let raw = parse_raw_header(&header)?;
        match raw.typeflag {
            b'x' => {
                let data = read_bounded_bytes(&mut decoder, raw.size, MAX_EXTENDED_HEADER_BYTES)?;
                skip_padding(&mut decoder, raw.size)?;
                parse_pax_records(&data, &mut overrides)?;
                continue;
            }
            b'g' => {
                let _ = read_bounded_bytes(&mut decoder, raw.size, MAX_EXTENDED_HEADER_BYTES)?;
                skip_padding(&mut decoder, raw.size)?;
                continue;
            }
            b'L' => {
                let data = read_bounded_bytes(&mut decoder, raw.size, MAX_EXTENDED_HEADER_BYTES)?;
                skip_padding(&mut decoder, raw.size)?;
                overrides.path = Some(decode_nul_trimmed(&data, "GNU long path")?);
                continue;
            }
            b'K' => {
                let data = read_bounded_bytes(&mut decoder, raw.size, MAX_EXTENDED_HEADER_BYTES)?;
                skip_padding(&mut decoder, raw.size)?;
                overrides.linkpath = Some(decode_nul_trimmed(&data, "GNU long link")?);
                continue;
            }
            _ => {}
        }

        let ov = std::mem::take(&mut overrides);
        let size = ov.size.unwrap_or(raw.size);
        let raw_path = ov.path.unwrap_or(raw.path);
        let raw_link = ov.linkpath.unwrap_or(raw.linkpath);

        match raw.typeflag {
            b'5' => {
                if size != 0 {
                    return Err("update archive directory entry has non-zero size".into());
                }
                if let Some(rel) = normalize_rel_path(&raw_path, true)? {
                    make_dir(&dest.join(&rel), &mut made_dirs)?;
                }
            }
            b'0' | 0 => {
                if size > MAX_ENTRY_BYTES {
                    return Err("update archive file exceeds size limit".into());
                }
                total_bytes = total_bytes.checked_add(size).filter(|&t| t <= MAX_TOTAL_BYTES).ok_or_else(|| "update archive exceeds total unpacked size limit".to_owned())?;
                let rel = normalize_rel_path(&raw_path, false)?.ok_or_else(|| "update archive contains empty file path".to_owned())?;
                let path = dest.join(&rel);
                let parent = path.parent().ok_or_else(|| "update archive file has no parent directory".to_owned())?;
                make_dir(parent, &mut made_dirs)?;
                let mut options = OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                options.mode(0o644 | (raw.mode & 0o111));
                let mut out = options.open(&path).map_err(|e| format!("could not create {}: {e}", rel.display()))?;
                let mut left = size;
                while left > 0 {
                    let n = left.min(buf.len() as u64) as usize;
                    read_exact_zstd(&mut decoder, &mut buf[..n])?;
                    out.write_all(&buf[..n]).map_err(|e| format!("could not write {}: {e}", rel.display()))?;
                    left -= n as u64;
                }
                out.flush().map_err(|e| format!("could not flush {}: {e}", rel.display()))?;
                skip_padding(&mut decoder, size)?;
            }
            b'2' => {
                if size != 0 {
                    return Err("update archive symlink entry has non-zero size".into());
                }
                extract_symlink(dest, &raw_path, &raw_link, &mut made_dirs)?;
            }
            other => {
                return Err(format!("update archive contains unsupported tar entry type '{}'", char::from(other)));
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn extract_symlink(dest: &Path, raw_path: &str, raw_link: &str, made_dirs: &mut HashSet<PathBuf>) -> Result<(), String> {
    let rel = normalize_rel_path(raw_path, false)?.ok_or_else(|| "update archive contains empty symlink path".to_owned())?;
    validate_relative_symlink(&rel, raw_link)?;
    let path = dest.join(&rel);
    let parent = path.parent().ok_or_else(|| "update archive symlink has no parent directory".to_owned())?;
    make_dir(parent, made_dirs)?;
    if std::fs::symlink_metadata(&path).is_ok() {
        return Err(format!("update archive contains duplicate entry {}", rel.display()));
    }
    std::os::unix::fs::symlink(raw_link, &path).map_err(|e| format!("could not create symlink {}: {e}", rel.display()))
}

#[cfg(not(unix))]
fn extract_symlink(_dest: &Path, raw_path: &str, _raw_link: &str, _made_dirs: &mut HashSet<PathBuf>) -> Result<(), String> {
    Err(format!("update archive contains unsupported symlink entry: {raw_path}"))
}

/// Ensures `raw_link` is a relative symlink whose lexically resolved target stays within the
/// archive root (never absolute, never escaping above the root directory).
#[cfg(unix)]
fn validate_relative_symlink(entry_rel: &Path, raw_link: &str) -> Result<(), String> {
    if raw_link.is_empty() || raw_link.starts_with('/') || raw_link.contains(['\0', '\\']) || raw_link.chars().any(char::is_control) {
        return Err(format!("update archive contains unsafe symlink target: {raw_link:?}"));
    }
    let mut depth: isize = entry_rel.parent().map_or(0, |p| p.components().count() as isize);
    for seg in raw_link.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                depth -= 1;
                if depth < 0 {
                    return Err(format!("update archive symlink escapes root: {} -> {raw_link}", entry_rel.display()));
                }
            }
            _ => depth += 1,
        }
    }
    Ok(())
}

#[derive(Default)]
struct NextEntryOverrides {
    path: Option<String>,
    linkpath: Option<String>,
    size: Option<u64>,
}

struct RawHeader {
    path: String,
    linkpath: String,
    #[cfg_attr(not(unix), allow(dead_code))]
    mode: u32,
    size: u64,
    typeflag: u8,
}

fn parse_raw_header(h: &[u8; 512]) -> Result<RawHeader, String> {
    if &h[257..262] != b"ustar" {
        return Err("update archive is not a valid ustar tar stream".into());
    }
    let stored_sum = parse_octal(&h[148..156]).ok_or_else(|| "update archive has malformed header checksum".to_owned())?;
    let computed_sum: u64 = h.iter().enumerate().map(|(i, &b)| if (148..156).contains(&i) { 32 } else { u64::from(b) }).sum();
    if stored_sum != computed_sum {
        return Err("update archive tar header checksum mismatch".into());
    }
    let mode_u64 = parse_octal(&h[100..108]).ok_or_else(|| "update archive has malformed file mode".to_owned())?;
    let mode = u32::try_from(mode_u64).map_err(|_| "update archive mode out of range".to_owned())?;
    let size = parse_size_field(&h[124..136]).ok_or_else(|| "update archive has malformed file size".to_owned())?;
    let name = parse_str_field(&h[0..100])?;
    let prefix = parse_str_field(&h[345..500])?;
    let path = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
    let linkpath = parse_str_field(&h[157..257])?;
    Ok(RawHeader { path, linkpath, mode, size, typeflag: h[156] })
}

fn parse_str_field(bytes: &[u8]) -> Result<String, String> {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    std::str::from_utf8(&bytes[..end]).map(str::to_owned).map_err(|_| "update archive contains non-UTF-8 path".to_owned())
}

fn parse_octal(bytes: &[u8]) -> Option<u64> {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    let s = std::str::from_utf8(&bytes[..end]).ok()?.trim();
    if s.is_empty() { Some(0) } else { u64::from_str_radix(s, 8).ok() }
}

/// Supports both standard ASCII octal sizes and GNU/POSIX base-256 positive sizes (high bit set).
fn parse_size_field(bytes: &[u8]) -> Option<u64> {
    if bytes.first().is_some_and(|&b| b & 0x80 != 0) {
        // Negative base-256 sizes (bit 6 set) are rejected.
        if bytes[0] & 0x40 != 0 {
            return None;
        }
        let mut val: u64 = u64::from(bytes[0] & 0x3f);
        for &b in &bytes[1..] {
            val = val.checked_shl(8)?.checked_add(u64::from(b))?;
        }
        Some(val)
    } else {
        parse_octal(bytes)
    }
}

fn parse_pax_records(data: &[u8], out: &mut NextEntryOverrides) -> Result<(), String> {
    let mut rest = data;
    while !rest.is_empty() {
        let Some(sp) = rest.iter().position(|&b| b == b' ') else {
            return Err("malformed PAX extended header".into());
        };
        let len_str = std::str::from_utf8(&rest[..sp]).map_err(|_| "malformed PAX record length".to_owned())?;
        let len: usize = len_str.parse().map_err(|_| "invalid PAX record length".to_owned())?;
        if len <= sp + 1 || len > rest.len() || rest[len - 1] != b'\n' {
            return Err("truncated PAX extended header record".into());
        }
        let body = std::str::from_utf8(&rest[sp + 1..len - 1]).map_err(|_| "non-UTF-8 PAX record".to_owned())?;
        if let Some((key, val)) = body.split_once('=') {
            match key {
                "path" => out.path = Some(val.to_owned()),
                "linkpath" => out.linkpath = Some(val.to_owned()),
                "size" => out.size = Some(val.parse::<u64>().map_err(|_| "invalid PAX size".to_owned())?),
                _ => {}
            }
        }
        rest = &rest[len..];
    }
    Ok(())
}

fn decode_nul_trimmed(bytes: &[u8], label: &str) -> Result<String, String> {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    std::str::from_utf8(&bytes[..end]).map(str::to_owned).map_err(|_| format!("update archive contains non-UTF-8 {label}"))
}

/// Validates and normalizes an archive-relative path. Returns `Ok(None)` only for a bare root
/// directory entry (`.` or `./`).
fn normalize_rel_path(raw: &str, is_dir: bool) -> Result<Option<PathBuf>, String> {
    if raw.starts_with('/') || raw.contains(['\0', '\\']) {
        return Err(format!("update archive contains unsafe path: {raw:?}"));
    }
    let mut s = raw;
    while let Some(stripped) = s.strip_prefix("./") {
        s = stripped;
    }
    if is_dir {
        s = s.trim_end_matches('/');
    }
    if s.is_empty() || s == "." {
        return if is_dir { Ok(None) } else { Err(format!("update archive contains unsafe path: {raw:?}")) };
    }
    let mut rel = PathBuf::new();
    for part in s.split('/') {
        if !safe_component(part) {
            return Err(format!("update archive contains unsafe path component in {raw:?}"));
        }
        rel.push(part);
    }
    Ok(Some(rel))
}

fn safe_component(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." || name.ends_with(['.', ' ']) || name.contains(['\\', ':', '<', '>', '"', '|', '?', '*']) || name.chars().any(char::is_control) {
        return false;
    }
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ').to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") {
        return false;
    }
    let port = stem.strip_prefix("COM").or_else(|| stem.strip_prefix("LPT"));
    !port.is_some_and(|n| matches!(n.as_bytes(), [b'0'..=b'9']) || matches!(n, "¹" | "²" | "³"))
}

fn make_dir(path: &Path, made_dirs: &mut HashSet<PathBuf>) -> Result<(), String> {
    if made_dirs.contains(path) {
        return Ok(());
    }
    let parent = path.parent().ok_or_else(|| "cannot create directory without parent".to_owned())?;
    make_dir(parent, made_dirs)?;
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o755);
    match builder.recursive(false).create(path) {
        Ok(()) => {
            made_dirs.insert(path.to_owned());
            Ok(())
        }
        Err(e) => Err(format!("could not create directory {}: {e}", path.display())),
    }
}

fn read_header_block(r: &mut dyn Read, header: &mut [u8; 512]) -> Result<bool, String> {
    let mut filled = 0;
    while filled < header.len() {
        match r.read(&mut header[filled..]) {
            Ok(0) if filled == 0 => return Ok(false),
            Ok(0) => return Err("update archive ended mid-header".into()),
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("could not decompress update archive: {e}")),
        }
    }
    Ok(true)
}

fn read_exact_zstd(r: &mut dyn Read, buf: &mut [u8]) -> Result<(), String> {
    let mut filled = 0;
    while filled < buf.len() {
        match r.read(&mut buf[filled..]) {
            Ok(0) => return Err("update archive ended unexpectedly".into()),
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("could not decompress update archive: {e}")),
        }
    }
    Ok(())
}

fn read_bounded_bytes(r: &mut dyn Read, size: u64, limit: u64) -> Result<Vec<u8>, String> {
    if size > limit {
        return Err("update archive extended header exceeds size limit".into());
    }
    let mut data = vec![0u8; size as usize];
    read_exact_zstd(r, &mut data)?;
    Ok(data)
}

fn skip_padding(r: &mut dyn Read, size: u64) -> Result<(), String> {
    let pad = (512 - size % 512) % 512;
    if pad == 0 {
        return Ok(());
    }
    let mut discard = [0u8; 512];
    read_exact_zstd(r, &mut discard[..pad as usize])
}

/// Drains trailing tar zero-blocks and verifies the zstd frame finishes cleanly (including its
/// content checksum when present).
fn drain_trailing_zero_blocks(r: &mut dyn Read) -> Result<(), String> {
    let mut buf = [0u8; 4096];
    let mut drained = 0usize;
    loop {
        match r.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                drained += n;
                if drained > MAX_TRAILER_BYTES || buf[..n].iter().any(|&b| b != 0) {
                    return Err("update archive has unexpected trailing data".into());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("could not finish decompressing update archive: {e}")),
        }
    }
}
