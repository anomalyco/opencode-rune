//! Per-window cached `(session_id -> parent_id)` lookup snapshots for `rune` client MCP routing.
//!
//! Avoids rebuilding and synchronously freeing a multi-thousand-entry `HashMap` on every route
//! switch, metadata-only `sessions` version bump (`time.viewed`, title, cost, busy/idle), or
//! small burst of newly created subagent/session rows arriving over SSE.

use std::collections::hash_map::Entry;
use std::sync::{Arc, Mutex};

use opencode_kit::model::SessionInfo;
use opencode_kit::servers::ServerKey;
use rustc_hash::{FxHashMap, FxHashSet};

use super::{EndpointKey, RuneMcpHost};

/// Minimum entry count before freeing an unshared parent map is moved off the UI thread.
const RETIRE_MIN_LEN: usize = 256;
/// Maximum added/re-parented/removed entries held in the incremental overlay before compacting into `base`.
/// Bounded to 64 so the read-only scan tracks seen overlay entries in a single `u64` bitmask.
const MAX_OVERLAY: usize = 64;

/// Maps each session ID to `(dense_index, parent_id)`.
///
/// The dense index in `0..map.len()` lets [`diff`] verify an exact bijection against a new
/// `&[SessionInfo]` slice so duplicate session IDs cannot produce a false cache hit.
pub(super) type ParentsMap = FxHashMap<Arc<str>, (usize, Option<Box<str>>)>;

/// Incremental per-session delta against [`KnownParents::base`], supporting both added/re-parented
/// rows (`Set`) and small removals (`Removed` tombstones) without rebuilding the full base map.
#[derive(Clone, PartialEq, Eq)]
enum ParentOverlay {
    Removed,
    Set(Option<Box<str>>),
}

/// Immutable shared snapshot of `(session_id -> parent_id)` pairs with a small incremental
/// overlay so spawning, re-parenting, or pruning a few sessions does not clone and rehash every
/// known session.
#[derive(Clone)]
pub(super) struct KnownParents {
    base: Arc<ParentsMap>,
    overlay: Option<Arc<[(Arc<str>, ParentOverlay)]>>,
    /// False in the common append-only case (no session re-parented or removed from `base`),
    /// letting `diff` and `for_each` skip scanning `overlay` for unchanged `base` entries.
    has_base_override: bool,
}

impl KnownParents {
    fn from_base(map: ParentsMap) -> Self {
        Self { base: Arc::new(map), overlay: None, has_base_override: false }
    }

    pub(super) fn same_snapshot(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.base, &other.base)
            && match (&self.overlay, &other.overlay) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            }
    }

    pub(super) fn contains_key(&self, sid: &str) -> bool {
        if let Some(ov) = self.overlay.as_deref()
            && let Some((_, state)) = ov.iter().find(|(k, _)| &**k == sid)
        {
            return matches!(state, ParentOverlay::Set(_));
        }
        self.base.contains_key(sid)
    }

    pub(super) fn for_each<'a>(&'a self, mut f: impl FnMut(&'a str, Option<&'a str>)) {
        let ov = self.overlay.as_deref().unwrap_or(&[]);
        if self.has_base_override && !ov.is_empty() {
            for (k, (_, v)) in self.base.iter() {
                if !ov.iter().any(|(ok, _)| ok == k) {
                    f(k.as_ref(), v.as_deref());
                }
            }
        } else {
            for (k, (_, v)) in self.base.iter() {
                f(k.as_ref(), v.as_deref());
            }
        }
        for (k, state) in ov {
            if let ParentOverlay::Set(v) = state {
                f(k.as_ref(), v.as_deref());
            }
        }
    }
}

struct CachedEntry {
    server: ServerKey,
    endpoint: EndpointKey,
    version: (u64, u64),
    map: KnownParents,
}

#[derive(Default)]
struct ScanScratch {
    /// Reusable bitset for [`diff`] so read-only scans allocate 0 bytes in steady state.
    seen: Vec<u64>,
    /// Reusable slice-index scratch buffer for incremental overlay additions/re-parents (at most `MAX_OVERLAY`).
    pending: Vec<usize>,
    /// Reusable key scratch buffer for tombstoned `base` removals (at most `MAX_OVERLAY`; cleared on commit).
    removed: Vec<Arc<str>>,
}

#[derive(Default)]
pub(super) struct ParentsCache {
    entries: Vec<CachedEntry>,
    scratch: ScanScratch,
}

impl ParentsCache {
    fn get(&self, server: &ServerKey, endpoint: &EndpointKey, version: (u64, u64)) -> Option<KnownParents> {
        self.entries
            .iter()
            .find(|e| e.server == *server && e.endpoint == *endpoint && e.version == version)
            .map(|e| e.map.clone())
    }

    fn begin_scan(&mut self, server: &ServerKey) -> (Option<KnownParents>, ScanScratch) {
        let prev = self.entries.iter().find(|e| e.server == *server).map(|e| e.map.clone());
        (prev, std::mem::take(&mut self.scratch))
    }

    fn commit(
        &mut self,
        server: ServerKey,
        endpoint: EndpointKey,
        version: (u64, u64),
        map: &KnownParents,
        mut scratch: ScanScratch,
    ) -> Option<KnownParents> {
        scratch.removed.clear();
        self.scratch = scratch;
        if let Some(slot) = self.entries.iter_mut().find(|e| e.server == server) {
            slot.endpoint = endpoint;
            slot.version = version;
            if slot.map.same_snapshot(map) {
                None
            } else {
                Some(std::mem::replace(&mut slot.map, map.clone()))
            }
        } else {
            self.entries.push(CachedEntry { server, endpoint, version, map: map.clone() });
            None
        }
    }

    fn retain_servers(&mut self, keep: &FxHashSet<ServerKey>, retired: &mut Vec<ParentsMap>) {
        let mut i = 0;
        while i < self.entries.len() {
            if keep.contains(&self.entries[i].server) {
                i += 1;
            } else {
                collect_retirable(self.entries.swap_remove(i).map, retired);
            }
        }
    }

    /// Drops all cached entries and scratch buffers, queuing any unshared large maps.
    pub(super) fn clear(&mut self, retired: &mut Vec<ParentsMap>) {
        for entry in self.entries.drain(..) {
            collect_retirable(entry.map, retired);
        }
        self.scratch = ScanScratch::default();
    }
}

/// Returns `(snapshot, changed)` for `(server, endpoint, version)`, reusing the cached snapshot
/// when either the version key matches (O(1), zero reads) or a read-only bijection scan finds
/// identical `(id, parent)` pairs after a metadata-only `sessions` version bump. When at most
/// `MAX_OVERLAY` sessions were added, re-parented, or removed from `base`, shares the existing
/// `base` `Arc` with a small tombstoned overlay instead of rebuilding the full map.
pub(super) fn resolve(
    host: &dyn RuneMcpHost,
    server: &ServerKey,
    endpoint: EndpointKey,
    keep: Option<&FxHashSet<ServerKey>>,
    retired: &mut Vec<ParentsMap>,
) -> (KnownParents, bool) {
    let version = host.sessions_version();
    let cache = &host.rune_mcp().parents;
    let cached = cache.borrow().get(server, &endpoint, version);
    if let Some(cached) = cached {
        if let Some(keep) = keep {
            let needs_prune = cache.borrow().entries.iter().any(|e| !keep.contains(&e.server));
            if needs_prune {
                cache.borrow_mut().retain_servers(keep, retired);
            }
        }
        return (cached, false);
    }
    let (prev_map, mut scratch) = cache.borrow_mut().begin_scan(server);
    let sessions = host.sessions();
    let (next, changed) = match prev_map {
        Some(prev) => match diff(&prev, sessions, &mut scratch) {
            Diff::Unchanged => (prev, false),
            Diff::Overlay { has_base_override } => {
                let total = scratch.pending.len() + scratch.removed.len();
                let overlay = (total > 0).then(|| {
                    let mut entries = Vec::with_capacity(total);
                    for &i in &scratch.pending {
                        entries.push((
                            sessions[i].id.clone_arc(),
                            ParentOverlay::Set(sessions[i].parent.clone()),
                        ));
                    }
                    for k in scratch.removed.drain(..) {
                        entries.push((k, ParentOverlay::Removed));
                    }
                    Arc::<[_]>::from(entries)
                });
                (KnownParents { base: Arc::clone(&prev.base), overlay, has_base_override }, true)
            }
            Diff::Rebuild => {
                drop(prev);
                (build(sessions), true)
            }
        },
        None => (build(sessions), true),
    };
    let mut cache_mut = cache.borrow_mut();
    if let Some(old) = cache_mut.commit(server.clone(), endpoint, version, &next, scratch) {
        collect_retirable(old, retired);
    }
    if let Some(keep) = keep
        && cache_mut.entries.iter().any(|e| !keep.contains(&e.server))
    {
        cache_mut.retain_servers(keep, retired);
    }
    (next, changed)
}

enum Diff {
    Unchanged,
    Overlay { has_base_override: bool },
    Rebuild,
}

/// Compares `sessions` against `cached` with zero allocations on steady-state bumps. Duplicate
/// IDs, empty resets, or more than `MAX_OVERLAY` total added/re-parented/removed rows fall back
/// to `Diff::Rebuild`.
fn diff(cached: &KnownParents, sessions: &[SessionInfo], scratch: &mut ScanScratch) -> Diff {
    let base = &cached.base;
    let base_len = base.len();
    if sessions.is_empty() {
        return if base_len == 0 && cached.overlay.is_none() {
            Diff::Unchanged
        } else {
            Diff::Rebuild
        };
    }
    if base_len == 0 || sessions.len().abs_diff(base_len) > MAX_OVERLAY {
        return Diff::Rebuild;
    }
    let words = base_len.div_ceil(64);
    if scratch.seen.len() < words {
        scratch.seen.resize(words, 0);
    }
    scratch.seen[..words].fill(0);
    scratch.pending.clear();
    scratch.removed.clear();

    let prev_ov = cached.overlay.as_deref().unwrap_or(&[]);
    let mut seen_ov: u64 = 0;
    let mut seen_base = 0usize;
    let mut overlay_changed = false;
    let mut next_has_base_override = false;

    for (i, info) in sessions.iter().enumerate() {
        if let Some((idx, base_parent)) = base.get(info.id.as_str()) {
            let idx = *idx;
            let word = idx >> 6;
            let bit = 1u64 << (idx & 63);
            if scratch.seen[word] & bit != 0 {
                return Diff::Rebuild;
            }
            scratch.seen[word] |= bit;
            seen_base += 1;

            if !cached.has_base_override {
                if *base_parent != info.parent {
                    if scratch.pending.len() >= MAX_OVERLAY {
                        return Diff::Rebuild;
                    }
                    scratch.pending.push(i);
                    overlay_changed = true;
                    next_has_base_override = true;
                }
            } else if let Some(ov_idx) = prev_ov.iter().position(|(k, _)| k == &info.id) {
                seen_ov |= 1u64 << ov_idx;
                if *base_parent != info.parent {
                    if scratch.pending.len() >= MAX_OVERLAY {
                        return Diff::Rebuild;
                    }
                    scratch.pending.push(i);
                    next_has_base_override = true;
                    if !matches!(&prev_ov[ov_idx].1, ParentOverlay::Set(prev_p) if prev_p == &info.parent) {
                        overlay_changed = true;
                    }
                } else {
                    overlay_changed = true;
                }
            } else if *base_parent != info.parent {
                if scratch.pending.len() >= MAX_OVERLAY {
                    return Diff::Rebuild;
                }
                scratch.pending.push(i);
                overlay_changed = true;
                next_has_base_override = true;
            }
        } else {
            if scratch.pending.iter().any(|&j| sessions[j].id == info.id) || scratch.pending.len() >= MAX_OVERLAY {
                return Diff::Rebuild;
            }
            scratch.pending.push(i);
            if let Some(ov_idx) = prev_ov.iter().position(|(k, _)| k == &info.id) {
                seen_ov |= 1u64 << ov_idx;
                if !matches!(&prev_ov[ov_idx].1, ParentOverlay::Set(prev_p) if prev_p == &info.parent) {
                    overlay_changed = true;
                }
            } else {
                overlay_changed = true;
            }
        }
    }

    let removed_base = base_len - seen_base;
    if scratch.pending.len() + removed_base > MAX_OVERLAY {
        return Diff::Rebuild;
    }
    if removed_base > 0 {
        next_has_base_override = true;
        let mut matched_prev_removed = 0usize;
        if cached.has_base_override {
            for (ov_idx, (k, state)) in prev_ov.iter().enumerate() {
                if matches!(state, ParentOverlay::Removed)
                    && let Some((idx, _)) = base.get(k.as_ref())
                {
                    let idx = *idx;
                    let word = idx >> 6;
                    let bit = 1u64 << (idx & 63);
                    if scratch.seen[word] & bit == 0 {
                        seen_ov |= 1u64 << ov_idx;
                        scratch.seen[word] |= bit;
                        matched_prev_removed += 1;
                        scratch.removed.push(Arc::clone(k));
                    }
                }
            }
        }
        if matched_prev_removed < removed_base {
            overlay_changed = true;
            for (k, (idx, _)) in base.iter() {
                let idx = *idx;
                let word = idx >> 6;
                let bit = 1u64 << (idx & 63);
                if scratch.seen[word] & bit == 0 {
                    scratch.removed.push(Arc::clone(k));
                    if scratch.removed.len() == removed_base {
                        break;
                    }
                }
            }
        }
    }

    if seen_ov.count_ones() as usize != prev_ov.len() {
        overlay_changed = true;
    }
    if overlay_changed {
        Diff::Overlay { has_base_override: next_has_base_override }
    } else {
        Diff::Unchanged
    }
}

/// Builds a new parent map with exact capacity and last-write-wins semantics on duplicate IDs.
fn build(sessions: &[SessionInfo]) -> KnownParents {
    let mut map: ParentsMap = FxHashMap::with_capacity_and_hasher(sessions.len(), Default::default());
    for info in sessions {
        let next_idx = map.len();
        match map.entry(info.id.clone_arc()) {
            Entry::Occupied(mut e) => e.get_mut().1 = info.parent.clone(),
            Entry::Vacant(e) => {
                e.insert((next_idx, info.parent.clone()));
            }
        }
    }
    KnownParents::from_base(map)
}

/// Unwraps `known.base` if it is the sole remaining reference and queues large maps for off-UI disposal.
pub(super) fn collect_retirable(known: KnownParents, retired: &mut Vec<ParentsMap>) {
    if let Ok(map) = Arc::try_unwrap(known.base)
        && map.len() >= RETIRE_MIN_LEN
    {
        retired.push(map);
    }
}

pub(super) fn resolve_root<'a>(sid: &'a str, parents: &FxHashMap<&'a str, Option<&'a str>>) -> &'a str {
    let mut cur = sid;
    for _ in 0..32 {
        match parents.get(cur).copied().flatten() {
            Some(p) if !p.is_empty() && p != cur => cur = p,
            _ => break,
        }
    }
    cur
}

pub(super) fn fetch_chain(
    server: &opencode_kit::client::Server,
    sid: &str,
    cache: &Mutex<super::router::ParentCache>,
) {
    let ep = server.endpoint_key();
    let mut cur = sid.to_owned();
    for _ in 0..8 {
        let key = (ep.clone(), cur.clone());
        if let Some(cached) = super::lock(cache).get(&key).cloned() {
            match cached {
                Some(next) => {
                    cur = next;
                    continue;
                }
                None => break,
            }
        }
        let Ok(v) = server.get_timeout(&format!("/api/session/{cur}"), std::time::Duration::from_millis(750)) else {
            break;
        };
        let data = v.get("data").unwrap_or(&v);
        let parent = data["parentID"].as_str().filter(|s| !s.is_empty()).map(str::to_owned);
        {
            let mut guard = super::lock(cache);
            if guard.len() > 512 {
                guard.clear();
            }
            guard.insert(key, parent.clone());
        }
        match parent {
            Some(next) if next != cur => cur = next,
            _ => break,
        }
    }
}
