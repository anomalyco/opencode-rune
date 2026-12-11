//! Compact synchronous draft text storage (`DraftText`) and 2x-hysteresis collection shrink
//! helpers for `opencode-feature-restore`.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::hash::Hash;

use opencode_kit::model::ProseText;

const DRAFT_COMPRESS_MIN_BYTES: usize = 2048;
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Stable FNV-1a 64-bit hash matching [`ProseText::content_hash`] for canonical draft stamping.
#[inline]
pub(crate) fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h = FNV_OFFSET;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

/// Compact synchronous draft text storage backed by [`ProseText`]: uncompressed `String` below
/// 2 KiB, and `zstd -1` (native) / fast `flate2` deflate (`wasm32`) once settled for inactive
/// drafts `>= 2 KiB`. Reads and writes are 100% synchronous with zero async hydration races.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DraftText(ProseText);

impl DraftText {
    /// Stores `text` uncompressed for fast active tab-switch parking.
    #[inline]
    pub fn live(text: String) -> Self {
        Self(ProseText::live(text))
    }

    /// Stores `text` settled immediately (compressing `>= 2 KiB` via zstd/deflate).
    #[inline]
    pub fn settled(text: &str) -> Self {
        Self(ProseText::settled(text))
    }

    /// Compresses `>= 2 KiB` live text or shrinks doubling slack on shorter strings.
    /// Returns `true` when a `>= 2 KiB` compression attempt ran so callers can release TLS zstd
    /// contexts once per batch.
    pub fn settle(&mut self) -> bool {
        if !self.can_trim() {
            return false;
        }
        let ran_codec = self.0.len() >= DRAFT_COMPRESS_MIN_BYTES;
        self.0.settle();
        ran_codec
    }

    /// Returns `true` when [`Self::settle`] will compress or shrink this slot.
    pub(crate) fn can_trim(&self) -> bool {
        if self.0.is_settled() {
            return false;
        }
        let len = self.0.len();
        if len >= DRAFT_COMPRESS_MIN_BYTES {
            return true;
        }
        let cap = self.0.heap_bytes();
        let slack = cap.saturating_sub(len);
        slack >= 4096 || (slack >= 256 && cap >= len.saturating_mul(2))
    }

    #[inline]
    pub fn as_cow(&self) -> Cow<'_, str> {
        self.0.as_cow()
    }

    #[inline]
    pub fn into_string(&self) -> String {
        self.0.as_cow().into_owned()
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[inline]
    pub fn is_blank(&self) -> bool {
        self.0.is_blank()
    }

    #[inline]
    pub fn content_hash(&self) -> u64 {
        self.0.content_hash()
    }

    #[inline]
    pub fn heap_bytes(&self) -> usize {
        self.0.heap_bytes()
    }

    #[inline]
    pub fn resident_bytes_dedup(&self, seen: &mut HashSet<usize>) -> usize {
        self.0.resident_bytes_dedup(seen)
    }
}

impl From<String> for DraftText {
    #[inline]
    fn from(text: String) -> Self {
        Self::live(text)
    }
}

impl From<&str> for DraftText {
    #[inline]
    fn from(text: &str) -> Self {
        Self::settled(text)
    }
}

pub(crate) fn map_has_slack<K, V>(map: &HashMap<K, V>) -> bool {
    if map.is_empty() {
        map.capacity() > 0
    } else {
        map.capacity() > map.len().saturating_mul(2).max(16)
    }
}

pub(crate) fn shrink_map_2x<K: Eq + Hash, V>(map: &mut HashMap<K, V>) -> bool {
    if !map_has_slack(map) {
        return false;
    }
    if map.is_empty() {
        map.shrink_to_fit();
    } else {
        map.shrink_to(map.len());
    }
    true
}

pub(crate) fn set_has_slack<K>(set: &HashSet<K>) -> bool {
    if set.is_empty() {
        set.capacity() > 0
    } else {
        set.capacity() > set.len().saturating_mul(2).max(16)
    }
}

pub(crate) fn shrink_set_2x<K: Eq + Hash>(set: &mut HashSet<K>) -> bool {
    if !set_has_slack(set) {
        return false;
    }
    if set.is_empty() {
        set.shrink_to_fit();
    } else {
        set.shrink_to(set.len());
    }
    true
}

pub(crate) fn vec_has_slack<T>(vec: &Vec<T>) -> bool {
    if vec.is_empty() {
        vec.capacity() > 0
    } else {
        vec.capacity() > vec.len().saturating_mul(2).max(8)
    }
}

pub(crate) fn shrink_vec_2x<T>(vec: &mut Vec<T>) -> bool {
    if !vec_has_slack(vec) {
        return false;
    }
    if vec.is_empty() {
        vec.shrink_to_fit();
    } else {
        vec.shrink_to(vec.len().saturating_mul(2));
    }
    true
}
