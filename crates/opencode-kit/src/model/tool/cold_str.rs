//! Compact on-demand zstd/deflate string storage for settled [`super::ToolPayload`] fields.
//!
//! Settled strings (`>= 2048 B`) that shrink below `7/8` of their raw length are compressed once
//! (`zstd -1` on native, `flate2` fast deflate on `wasm32`, matching [`crate::model::cold_chunks`])
//! while keeping O(1) `raw_len` reads without decompression. Unsettled/streaming calls stay
//! `Plain`, so `session.tool.progress` never recompresses per delta.

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::Arc;

use super::codemode::{is_shared_raw_json, shared_raw_json};

/// Minimum uncompressed byte length before attempting compression.
const COLD_STR_MIN_BYTES: usize = 2048;

/// Compact string slot: `Empty`, zero-copy `Plain(Arc<str>)`, or zstd/deflate `Compressed`.
#[derive(Clone, Debug)]
pub(crate) enum ColdStr {
    Empty,
    Plain(Arc<str>),
    Compressed { raw_len: u32, data: Arc<[u8]> },
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<ColdStr>() <= 24);

fn compress_if_smaller(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.len() < COLD_STR_MIN_BYTES {
        return None;
    }
    let max_compressed = ((bytes.len() as u64) * 7 / 8) as usize;
    #[cfg(not(target_arch = "wasm32"))]
    {
        let compressed = zstd::bulk::compress(bytes, 1).ok()?;
        (compressed.len() < max_compressed).then_some(compressed)
    }
    #[cfg(target_arch = "wasm32")]
    {
        use std::io::Write as _;
        let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
        enc.write_all(bytes).ok()?;
        let compressed = enc.finish().ok()?;
        (compressed.len() < max_compressed).then_some(compressed)
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn decompress_to_string(data: &[u8], raw_len: usize) -> Option<String> {
    let out = zstd::bulk::decompress(data, raw_len).ok()?;
    if out.len() != raw_len {
        return None;
    }
    String::from_utf8(out).ok()
}

#[cfg(target_arch = "wasm32")]
fn decompress_to_string(data: &[u8], raw_len: usize) -> Option<String> {
    use std::io::Read as _;
    let mut out = Vec::with_capacity(raw_len);
    flate2::read::DeflateDecoder::new(data)
        .take((raw_len as u64).saturating_add(1))
        .read_to_end(&mut out)
        .ok()?;
    if out.len() != raw_len {
        return None;
    }
    String::from_utf8(out).ok()
}

impl ColdStr {
    #[inline]
    pub(crate) fn from_arc(arc: Arc<str>) -> Self {
        if arc.is_empty() { Self::Empty } else { Self::Plain(arc) }
    }

    #[inline]
    pub(crate) fn from_raw_json_plain(s: &str) -> Self {
        if s.is_empty() { Self::Empty } else { Self::Plain(shared_raw_json(s)) }
    }

    #[inline]
    pub(crate) fn from_boxed_plain(b: Box<str>) -> Self {
        if b.is_empty() { Self::Empty } else { Self::Plain(Arc::from(&*b)) }
    }

    pub(crate) fn compress_str(s: &str) -> Self {
        if s.is_empty() {
            return Self::Empty;
        }
        if let Ok(raw_len) = u32::try_from(s.len())
            && let Some(c) = compress_if_smaller(s.as_bytes())
        {
            return Self::Compressed { raw_len, data: Arc::from(c) };
        }
        Self::Plain(Arc::from(s))
    }

    pub(crate) fn compress_raw_json(s: &str) -> Self {
        if s.is_empty() {
            return Self::Empty;
        }
        if s.len() < COLD_STR_MIN_BYTES {
            return Self::Plain(shared_raw_json(s));
        }
        if let Ok(raw_len) = u32::try_from(s.len())
            && let Some(c) = compress_if_smaller(s.as_bytes())
        {
            return Self::Compressed { raw_len, data: Arc::from(c) };
        }
        Self::Plain(shared_raw_json(s))
    }

    #[inline]
    pub(crate) fn can_compress(&self) -> bool {
        matches!(self, Self::Plain(s) if s.len() >= COLD_STR_MIN_BYTES && !is_shared_raw_json(s))
    }

    pub(crate) fn compress_in_place(&mut self) -> bool {
        let Self::Plain(s) = self else {
            return false;
        };
        if s.len() < COLD_STR_MIN_BYTES || is_shared_raw_json(s) {
            return false;
        }
        let Ok(raw_len) = u32::try_from(s.len()) else {
            return false;
        };
        let Some(c) = compress_if_smaller(s.as_bytes()) else {
            return false;
        };
        *self = Self::Compressed { raw_len, data: Arc::from(c) };
        true
    }

    #[inline]
    pub(crate) fn as_cow(&self) -> Cow<'_, str> {
        match self {
            Self::Empty => Cow::Borrowed(""),
            Self::Plain(s) => Cow::Borrowed(s),
            Self::Compressed { raw_len, data } => {
                Cow::Owned(decompress_to_string(data, *raw_len as usize).unwrap_or_default())
            }
        }
    }

    #[inline]
    pub(crate) fn raw_len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Plain(s) => s.len(),
            Self::Compressed { raw_len, .. } => *raw_len as usize,
        }
    }

    #[inline]
    pub(crate) fn resident_bytes(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Plain(s) => if is_shared_raw_json(s) { 0 } else { s.len() },
            Self::Compressed { data, .. } => data.len(),
        }
    }

    #[inline]
    pub(crate) fn resident_bytes_dedup(&self, seen: &mut HashSet<usize>) -> usize {
        match self {
            Self::Empty => 0,
            Self::Plain(s) => {
                if s.is_empty() || is_shared_raw_json(s) {
                    0
                } else if seen.insert(Arc::as_ptr(s).cast::<()>() as usize) {
                    s.len()
                } else {
                    0
                }
            }
            Self::Compressed { data, .. } => {
                if data.is_empty() {
                    0
                } else if seen.insert(Arc::as_ptr(data).cast::<()>() as usize) {
                    data.len()
                } else {
                    0
                }
            }
        }
    }

    #[inline]
    pub(crate) fn is_compressed(&self) -> bool {
        matches!(self, Self::Compressed { .. })
    }
}

impl PartialEq for ColdStr {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Empty, Self::Empty) => true,
            (Self::Plain(a), Self::Plain(b)) => Arc::ptr_eq(a, b) || a == b,
            (
                Self::Compressed { raw_len: la, data: da },
                Self::Compressed { raw_len: lb, data: db },
            ) => {
                la == lb
                    && (Arc::ptr_eq(da, db) || da == db || *self.as_cow() == *other.as_cow())
            }
            _ => self.raw_len() == other.raw_len() && *self.as_cow() == *other.as_cow(),
        }
    }
}

impl Eq for ColdStr {}
