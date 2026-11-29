//! Streams an embedded `.tar.zst` payload directly from the setup executable into the staging
//! folder without writing a temporary archive to disk.

use std::collections::HashSet;
use std::fs::{DirBuilder, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// Zstandard frame magic number (little-endian `0xFD2FB528`).
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
/// Largest zstd window permitted (2^23 = 8 MiB, matching `zstd -19`).
const MAX_WINDOW_LOG: u32 = 23;
const MAX_ENTRY_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_ENTRIES: usize = 32_768;
const MAX_EXTENDED_HEADER_BYTES: u64 = 64 * 1024;
const MAX_TRAILER_BYTES: usize = 64 * 1024;
const IO_BUF_BYTES: usize = 256 * 1024;

pub fn is_zstd(bytes: &[u8]) -> bool {
    bytes.starts_with(&ZSTD_MAGIC)
}

pub fn tar_zst(bytes: &[u8], dest: &Path) -> Result<(), String> {
    let mut decoder = zstd::stream::read::Decoder::new(bytes).map_err(|e| format!("couldn't start zstd decoder: {e}"))?;
    decoder.window_log_max(MAX_WINDOW_LOG).map_err(|e| format!("couldn't configure zstd decoder: {e}"))?;

    let mut made_dirs = HashSet::from([dest.to_owned()]);
    let mut buf = vec![0u8; IO_BUF_BYTES];
    let mut header = [0u8; 512];
    let mut next_path: Option<String> = None;
    let mut next_size: Option<u64> = None;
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
            return Err("the app payload exceeds the maximum entry count".into());
        }
        let raw = parse_raw_header(&header)?;
        match raw.typeflag {
            b'x' => {
                let data = read_bounded(&mut decoder, raw.size, MAX_EXTENDED_HEADER_BYTES)?;
                skip_padding(&mut decoder, raw.size)?;
                parse_pax(&data, &mut next_path, &mut next_size)?;
                continue;
            }
            b'g' => {
                let _ = read_bounded(&mut decoder, raw.size, MAX_EXTENDED_HEADER_BYTES)?;
                skip_padding(&mut decoder, raw.size)?;
                continue;
            }
            b'L' => {
                let data = read_bounded(&mut decoder, raw.size, MAX_EXTENDED_HEADER_BYTES)?;
                skip_padding(&mut decoder, raw.size)?;
                let end = data.iter().position(|&b| b == 0).unwrap_or(data.len());
                next_path = Some(std::str::from_utf8(&data[..end]).map(str::to_owned).map_err(|_| "non-UTF-8 path in app payload".to_owned())?);
                continue;
            }
            _ => {}
        }

        let path_str = next_path.take().unwrap_or(raw.path);
        let size = next_size.take().unwrap_or(raw.size);

        match raw.typeflag {
            b'5' => {
                if size != 0 {
                    return Err("directory entry has non-zero size".into());
                }
                if let Some(rel) = normalize_rel_path(&path_str, true)? {
                    make_dir(&dest.join(&rel), &mut made_dirs)?;
                }
            }
            b'0' | 0 => {
                if size > MAX_ENTRY_BYTES {
                    return Err("file in app payload exceeds size limit".into());
                }
                total_bytes = total_bytes.checked_add(size).filter(|&t| t <= MAX_TOTAL_BYTES).ok_or_else(|| "app payload exceeds total size limit".to_owned())?;
                let rel = normalize_rel_path(&path_str, false)?.ok_or_else(|| "empty file path in app payload".to_owned())?;
                let path = dest.join(&rel);
                let parent = path.parent().ok_or_else(|| "app payload file has no parent folder".to_owned())?;
                make_dir(parent, &mut made_dirs)?;
                let mut out = OpenOptions::new().write(true).create_new(true).open(&path).map_err(|e| format!("couldn't write {}: {e}", rel.display()))?;
                let mut left = size;
                while left > 0 {
                    let n = left.min(buf.len() as u64) as usize;
                    read_exact_zstd(&mut decoder, &mut buf[..n])?;
                    out.write_all(&buf[..n]).map_err(|e| format!("couldn't write {}: {e}", rel.display()))?;
                    left -= n as u64;
                }
                out.flush().map_err(|e| format!("couldn't flush {}: {e}", rel.display()))?;
                skip_padding(&mut decoder, size)?;
            }
            other => return Err(format!("unsupported tar entry type '{}' in app payload", char::from(other))),
        }
    }
    Ok(())
}

struct RawHeader {
    path: String,
    size: u64,
    typeflag: u8,
}

fn parse_raw_header(h: &[u8; 512]) -> Result<RawHeader, String> {
    if &h[257..262] != b"ustar" {
        return Err("app payload is not a valid ustar archive".into());
    }
    let stored = parse_octal(&h[148..156]).ok_or_else(|| "malformed tar header checksum".to_owned())?;
    let sum: u64 = h.iter().enumerate().map(|(i, &b)| if (148..156).contains(&i) { 32 } else { u64::from(b) }).sum();
    if stored != sum {
        return Err("tar header checksum mismatch in app payload".into());
    }
    let size = parse_size(&h[124..136]).ok_or_else(|| "malformed tar entry size".to_owned())?;
    let name = parse_str(&h[0..100])?;
    let prefix = parse_str(&h[345..500])?;
    let path = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
    Ok(RawHeader { path, size, typeflag: h[156] })
}

fn parse_str(bytes: &[u8]) -> Result<String, String> {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    std::str::from_utf8(&bytes[..end]).map(str::to_owned).map_err(|_| "non-UTF-8 path in app payload".to_owned())
}

fn parse_octal(bytes: &[u8]) -> Option<u64> {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    let s = std::str::from_utf8(&bytes[..end]).ok()?.trim();
    if s.is_empty() { Some(0) } else { u64::from_str_radix(s, 8).ok() }
}

fn parse_size(bytes: &[u8]) -> Option<u64> {
    if bytes.first().is_some_and(|&b| b & 0x80 != 0) {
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

fn parse_pax(data: &[u8], next_path: &mut Option<String>, next_size: &mut Option<u64>) -> Result<(), String> {
    let mut rest = data;
    while !rest.is_empty() {
        let Some(sp) = rest.iter().position(|&b| b == b' ') else { return Err("malformed PAX header".into()) };
        let len: usize = std::str::from_utf8(&rest[..sp]).ok().and_then(|s| s.parse().ok()).ok_or_else(|| "invalid PAX record length".to_owned())?;
        if len <= sp + 1 || len > rest.len() || rest[len - 1] != b'\n' {
            return Err("truncated PAX record".into());
        }
        let body = std::str::from_utf8(&rest[sp + 1..len - 1]).map_err(|_| "non-UTF-8 PAX record".to_owned())?;
        if let Some((key, val)) = body.split_once('=') {
            match key {
                "path" => *next_path = Some(val.to_owned()),
                "size" => *next_size = Some(val.parse::<u64>().map_err(|_| "invalid PAX size".to_owned())?),
                _ => {}
            }
        }
        rest = &rest[len..];
    }
    Ok(())
}

fn normalize_rel_path(raw: &str, is_dir: bool) -> Result<Option<PathBuf>, String> {
    if raw.starts_with('/') || raw.contains(['\0', '\\']) {
        return Err(format!("unsafe path in app payload: {raw:?}"));
    }
    let mut s = raw;
    while let Some(stripped) = s.strip_prefix("./") {
        s = stripped;
    }
    if is_dir {
        s = s.trim_end_matches('/');
    }
    if s.is_empty() || s == "." {
        return if is_dir { Ok(None) } else { Err(format!("unsafe path in app payload: {raw:?}")) };
    }
    let mut rel = PathBuf::new();
    for part in s.split('/') {
        if !safe_component(part) {
            return Err(format!("unsafe path component in app payload: {raw:?}"));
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
    let parent = path.parent().ok_or_else(|| "cannot create folder without parent".to_owned())?;
    make_dir(parent, made_dirs)?;
    DirBuilder::new().recursive(false).create(path).map_err(|e| format!("couldn't create {}: {e}", path.display()))?;
    made_dirs.insert(path.to_owned());
    Ok(())
}

fn read_header_block(r: &mut dyn Read, header: &mut [u8; 512]) -> Result<bool, String> {
    let mut filled = 0;
    while filled < header.len() {
        match r.read(&mut header[filled..]) {
            Ok(0) if filled == 0 => return Ok(false),
            Ok(0) => return Err("app payload ended mid-header".into()),
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("couldn't decompress the app: {e}")),
        }
    }
    Ok(true)
}

fn read_exact_zstd(r: &mut dyn Read, buf: &mut [u8]) -> Result<(), String> {
    let mut filled = 0;
    while filled < buf.len() {
        match r.read(&mut buf[filled..]) {
            Ok(0) => return Err("app payload ended unexpectedly".into()),
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("couldn't decompress the app: {e}")),
        }
    }
    Ok(())
}

fn read_bounded(r: &mut dyn Read, size: u64, limit: u64) -> Result<Vec<u8>, String> {
    if size > limit {
        return Err("extended header in app payload exceeds limit".into());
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

fn drain_trailing_zero_blocks(r: &mut dyn Read) -> Result<(), String> {
    let mut buf = [0u8; 4096];
    let mut drained = 0usize;
    loop {
        match r.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                drained += n;
                if drained > MAX_TRAILER_BYTES || buf[..n].iter().any(|&b| b != 0) {
                    return Err("app payload has unexpected trailing data".into());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("couldn't finish decompressing the app: {e}")),
        }
    }
}
