//! Bounded, allocation-free panic diagnostic formatter for `<logs>/last-fault.txt`.
//!
//! Writes a single bounded line containing the build version, UTC timestamp, sanitized source
//! location (`file:line:col`), and truncated single-line panic message so `Export Logs`
//! (`lastFaultLogPresent`) always captures main-thread Rust panics across macOS, Linux, and
//! Windows without leaking local user home directories or session content.
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicU32, Ordering};

const MAX_LINE_BYTES: usize = 512;
const MAX_FILE_BYTES: usize = 160;
const MAX_MSG_BYTES: usize = 256;
const MAX_PANIC_LOGS: u32 = 8;

static PANIC_LOGS: AtomicU32 = AtomicU32::new(0);

/// Fixed-capacity stack buffer reserving the final byte for `'\n'`.
struct FixedBuf {
    buf: [u8; MAX_LINE_BYTES],
    len: usize,
}

impl FixedBuf {
    fn new() -> Self {
        Self { buf: [0; MAX_LINE_BYTES], len: 0 }
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        let cap = MAX_LINE_BYTES - 1;
        let take = bytes.len().min(cap.saturating_sub(self.len));
        self.buf[self.len..self.len + take].copy_from_slice(&bytes[..take]);
        self.len += take;
    }

    fn push_str(&mut self, s: &str) {
        self.push_bytes(s.as_bytes());
    }

    fn push_u64(&mut self, mut v: u64) {
        let mut digits = [0u8; 20];
        let mut at = digits.len();
        loop {
            at -= 1;
            digits[at] = b'0' + (v % 10) as u8;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        self.push_bytes(&digits[at..]);
    }

    fn push_padded(&mut self, v: i64, width: usize) {
        let mut digits = [b'0'; 20];
        let mut left = v.max(0) as u64;
        let mut at = digits.len();
        loop {
            at -= 1;
            digits[at] = b'0' + (left % 10) as u8;
            left /= 10;
            if left == 0 {
                break;
            }
        }
        let start = at.min(digits.len().saturating_sub(width));
        self.push_bytes(&digits[start..]);
    }

    fn push_iso_utc(&mut self, ms: i64) {
        let ms = ms.max(0);
        let (days, rem) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
        // Howard Hinnant's civil_from_days.
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = yoe + era * 400 + i64::from(m <= 2);
        self.push_padded(y, 4);
        self.push_bytes(b"-");
        self.push_padded(m, 2);
        self.push_bytes(b"-");
        self.push_padded(d, 2);
        self.push_bytes(b"T");
        self.push_padded(rem / 3_600_000, 2);
        self.push_bytes(b":");
        self.push_padded(rem / 60_000 % 60, 2);
        self.push_bytes(b":");
        self.push_padded(rem / 1000 % 60, 2);
        self.push_bytes(b".");
        self.push_padded(rem % 1000, 3);
        self.push_bytes(b"Z");
    }

    fn push_sanitized(&mut self, s: &str, max_bytes: usize) {
        let mut written = 0usize;
        let mut enc = [0u8; 4];
        for ch in s.chars() {
            let clean = if ch.is_control() { ' ' } else { ch };
            let bytes = clean.encode_utf8(&mut enc).as_bytes();
            if written + bytes.len() > max_bytes {
                self.push_bytes(b"...");
                return;
            }
            self.push_bytes(bytes);
            written += bytes.len();
        }
    }

    fn finish(mut self) -> ([u8; MAX_LINE_BYTES], usize) {
        self.buf[self.len] = b'\n';
        self.len += 1;
        (self.buf, self.len)
    }
}

/// Strips any local home/prefix from an absolute compile-time panic file path so `<logs>/last-fault.txt`
/// retains `crate/src/file.rs` without exposing local usernames.
fn sanitize_location_file(raw: &str) -> &str {
    for marker in [
        ".cargo/registry/src/",
        ".cargo\\registry\\src\\",
        ".cargo/git/checkouts/",
        ".cargo\\git\\checkouts\\",
    ] {
        if let Some(pos) = raw.find(marker) {
            let tail = &raw[pos + marker.len()..];
            if let Some(sep) = tail.find(['/', '\\']) {
                return &tail[sep + 1..];
            }
            return tail;
        }
    }
    let is_abs = raw.starts_with('/')
        || raw.starts_with('\\')
        || (raw.as_bytes().get(1) == Some(&b':') && raw.as_bytes().first().is_some_and(u8::is_ascii_alphabetic));
    if !is_abs {
        return raw;
    }
    for anchor in ["/apps/", "\\apps\\", "/crates/", "\\crates\\", "/features/", "\\features\\", "/src/", "\\src\\"] {
        if let Some(pos) = raw.rfind(anchor) {
            return &raw[pos + 1..];
        }
    }
    // Fallback: keep at most the last 3 path components so local home folders are never written.
    let mut cuts = 0usize;
    for (idx, b) in raw.bytes().enumerate().rev() {
        if b == b'/' || b == b'\\' {
            cuts += 1;
            if cuts == 3 {
                return &raw[idx + 1..];
            }
        }
    }
    raw
}

pub(super) fn write_panic(info: &std::panic::PanicHookInfo<'_>) {
    let ok = PANIC_LOGS.fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
        (n < MAX_PANIC_LOGS).then_some(n + 1)
    });
    if ok.is_err() {
        return;
    }
    let msg = if let Some(s) = info.payload().downcast_ref::<&str>() {
        *s
    } else if let Some(s) = info.payload().downcast_ref::<String>() {
        s.as_str()
    } else {
        "<non-string panic payload>"
    };
    let mut out = FixedBuf::new();
    out.push_str("opencode-rune ");
    out.push_str(crate::updater::build_version());
    out.push_str(": panic [");
    out.push_iso_utc(crate::wall_ms());
    out.push_str("] at ");
    match info.location() {
        Some(loc) => {
            out.push_sanitized(sanitize_location_file(loc.file()), MAX_FILE_BYTES);
            out.push_bytes(b":");
            out.push_u64(u64::from(loc.line()));
            out.push_bytes(b":");
            out.push_u64(u64::from(loc.column()));
        }
        None => out.push_str("<unknown>"),
    }
    out.push_str(": ");
    out.push_sanitized(msg, MAX_MSG_BYTES);
    let (buf, len) = out.finish();
    super::os::write_fault_log_file(&buf[..len]);
}
