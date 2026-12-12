//! Single-use Stage A boot-packet handoff across an update restart.
//!
//! On `FlushReason::UpdateRestart`, the writer serializes the current `RNB2` [`BootPacket`] bytes
//! without mutating SQLite and writes them atomically beside the database (`<db>-handoff`), stamped
//! with magic, version, `xxh3` checksum, and `(db_len, db_mtime_ns, wal_len, wal_mtime_ns)`.
//!
//! On launch, Stage A reads, validates, and immediately unlinks `<db>-handoff` before
//! `boot_record::read_raw`, serving Stage A in `< 0.3 ms` even when `<db>-wal` holds frames while
//! Stage B opens SQLite off the UI thread. Any missing, corrupt, oversized, or stale file is
//! ignored and unlinked so boot falls back cleanly to `boot_record::read_raw` and Stage B.

use std::fs::Metadata;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::boot_packet::BootPacket;

const MAGIC: &[u8; 4] = b"RNH1";
const VERSION: u32 = 1;
/// Header layout (56 bytes, LE):
/// `[0..4]` magic, `[4..8]` version, `[8..16]` xxh3_64 of `[16..]`,
/// `[16..24]` db_len, `[24..32]` db_mtime_ns, `[32..40]` wal_len, `[40..48]` wal_mtime_ns,
/// `[48..52]` payload_len, `[52..56]` reserved (`0`).
const HEADER_LEN: usize = 56;
/// Reject oversized or corrupted handoff files before reading them into memory.
const MAX_HANDOFF_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    db_len: u64,
    db_mtime_ns: u64,
    wal_len: u64,
    wal_mtime_ns: u64,
}

impl FileStamp {
    fn of(db: &Path) -> Option<Self> {
        let db_meta = std::fs::metadata(db).ok()?;
        let db_mtime_ns = mtime_ns(&db_meta)?;
        let (wal_len, wal_mtime_ns) = match std::fs::metadata(suffix_path(db, "-wal")) {
            Ok(m) => (m.len(), mtime_ns(&m)?),
            Err(e) if e.kind() == ErrorKind::NotFound => (0, 0),
            Err(_) => return None,
        };
        Some(Self { db_len: db_meta.len(), db_mtime_ns, wal_len, wal_mtime_ns })
    }
}

fn mtime_ns(meta: &Metadata) -> Option<u64> {
    let dur = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    u64::try_from(dur.as_nanos()).ok()
}

fn suffix_path(db: &Path, suffix: &str) -> PathBuf {
    let mut s = db.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

/// Atomically writes `<db>-handoff` stamped with the live `(db, wal)` metadata.
pub(crate) fn write(db: &Path, payload: &[u8]) -> bool {
    if payload.len() > MAX_HANDOFF_BYTES.saturating_sub(HEADER_LEN) {
        return false;
    }
    let Ok(payload_len) = u32::try_from(payload.len()) else {
        return false;
    };
    let Some(stamp) = FileStamp::of(db) else {
        return false;
    };
    let mut buf = vec![0u8; HEADER_LEN + payload.len()];
    buf[..4].copy_from_slice(MAGIC);
    buf[4..8].copy_from_slice(&VERSION.to_le_bytes());
    buf[16..24].copy_from_slice(&stamp.db_len.to_le_bytes());
    buf[24..32].copy_from_slice(&stamp.db_mtime_ns.to_le_bytes());
    buf[32..40].copy_from_slice(&stamp.wal_len.to_le_bytes());
    buf[40..48].copy_from_slice(&stamp.wal_mtime_ns.to_le_bytes());
    buf[48..52].copy_from_slice(&payload_len.to_le_bytes());
    buf[52..56].copy_from_slice(&0u32.to_le_bytes());
    buf[HEADER_LEN..].copy_from_slice(payload);
    let sum = twox_hash::XxHash3_64::oneshot(&buf[16..]);
    buf[8..16].copy_from_slice(&sum.to_le_bytes());

    let tmp = suffix_path(db, &format!("-handoff.{}.tmp", std::process::id()));
    let dest = suffix_path(db, "-handoff");
    if std::fs::write(&tmp, &buf).is_err() || std::fs::rename(&tmp, &dest).is_err() {
        drop(std::fs::remove_file(&tmp));
        return false;
    }
    true
}

/// Reads, validates, and immediately unlinks `<db>-handoff` (single-use).
pub(crate) fn take(db: &Path) -> Option<BootPacket> {
    let path = suffix_path(db, "-handoff");
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    if meta.len() < HEADER_LEN as u64 || meta.len() > MAX_HANDOFF_BYTES as u64 {
        drop(std::fs::remove_file(&path));
        return None;
    }
    let bytes = std::fs::read(&path).ok();
    // Single-use: unlink immediately regardless of whether validation succeeds.
    drop(std::fs::remove_file(&path));
    let bytes = bytes?;
    if bytes.len() < HEADER_LEN || bytes.len() > MAX_HANDOFF_BYTES || &bytes[..4] != MAGIC {
        return None;
    }
    let u32_at = |at: usize| bytes.get(at..at + 4).and_then(|b| b.try_into().ok()).map(u32::from_le_bytes);
    let u64_at = |at: usize| bytes.get(at..at + 8).and_then(|b| b.try_into().ok()).map(u64::from_le_bytes);
    if u32_at(4) != Some(VERSION) || u32_at(52) != Some(0) {
        return None;
    }
    let payload_len = usize::try_from(u32_at(48)?).ok()?;
    if payload_len != bytes.len() - HEADER_LEN {
        return None;
    }
    if twox_hash::XxHash3_64::oneshot(&bytes[16..]) != u64_at(8)? {
        return None;
    }
    let stored_stamp = FileStamp {
        db_len: u64_at(16)?,
        db_mtime_ns: u64_at(24)?,
        wal_len: u64_at(32)?,
        wal_mtime_ns: u64_at(40)?,
    };
    if FileStamp::of(db) != Some(stored_stamp) {
        return None;
    }
    BootPacket::parse(bytes[HEADER_LEN..].to_vec())
}

/// Removes any pending `<db>-handoff` file (e.g. when `repage` rewrites the database).
pub(crate) fn remove(db: &Path) {
    drop(std::fs::remove_file(suffix_path(db, "-handoff")));
}
