//! Index the execute calls whose code can be viewed in a session.

use std::cell::RefCell;

use opencode_kit::model::ToolStatus;

use crate::TimelineHost;
use crate::tools::details::assistant_parts;

/// Sessions whose viewable `execute` call-id index stays warm (matches `projection::KEPT` on
/// native desktop).
#[cfg(not(target_arch = "wasm32"))]
const VIEWABLE_KEPT: usize = 32;
#[cfg(target_arch = "wasm32")]
const VIEWABLE_KEPT: usize = 4;
/// Total heap byte ceiling for cached `VIEWABLE` sets (`2 MiB`); single entries above this cap
/// are skipped rather than pinned in TLS.
const VIEWABLE_MAX_BYTES: usize = 2 << 20;

/// `(source, session)`, transcript version, viewable `execute` call ids (frozen `Box<str>` ids
/// in an `FxHashSet`; call ids come from the app's own server), and retained heap byte count.
struct ViewableEntry {
    source: u64,
    session: String,
    version: u64,
    ids: rustc_hash::FxHashSet<Box<str>>,
    bytes: usize,
}

struct ViewableCache {
    entries: Vec<ViewableEntry>,
    total_bytes: usize,
}

impl ViewableCache {
    const fn new() -> Self {
        Self { entries: Vec::new(), total_bytes: 0 }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.entries.shrink_to_fit();
        self.total_bytes = 0;
    }

    fn remove_at(&mut self, pos: usize) {
        let removed = self.entries.remove(pos);
        self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
    }

    fn retain_matching(&mut self, mut keep: impl FnMut(&mut ViewableEntry) -> bool) {
        let mut total = 0usize;
        self.entries.retain_mut(|entry| {
            if keep(entry) {
                total = total.saturating_add(entry.bytes);
                true
            } else {
                false
            }
        });
        self.total_bytes = total;
    }

    fn trim_to_budget(&mut self, max_entries: usize, max_bytes: usize) {
        while (self.entries.len() > max_entries || self.total_bytes > max_bytes)
            && !self.entries.is_empty()
        {
            self.remove_at(0);
        }
    }
}

fn entry_bytes(session_cap: usize, ids: &rustc_hash::FxHashSet<Box<str>>) -> usize {
    let set_bytes = ids
        .capacity()
        .saturating_mul(std::mem::size_of::<Box<str>>() + 1)
        .saturating_add(ids.iter().fold(0usize, |a, s| a.saturating_add(s.len())));
    session_cap.saturating_add(set_bytes)
}

thread_local! {
    static VIEWABLE: RefCell<ViewableCache> = const { RefCell::new(ViewableCache::new()) };
    static VIEWABLE_REST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn is_viewable_execute(part: &opencode_kit::model::Part) -> Option<&str> {
    match part {
        opencode_kit::model::Part::Tool(t)
            if t.name == "execute" && t.status != ToolStatus::Pending && t.payload.summary().input.has_code =>
        {
            Some(&t.id)
        }
        _ => None,
    }
}

pub(in crate::tools) fn viewable_rest_trim(keep_sessions: Option<&[&str]>) {
    VIEWABLE.with(|cell| {
        let Ok(mut c) = cell.try_borrow_mut() else { return };
        match keep_sessions {
            Some([]) => {
                c.clear();
                return;
            }
            Some(ids) => {
                c.retain_matching(|entry| {
                    let keep = ids.contains(&entry.session.as_str());
                    if keep && entry.ids.capacity() > entry.ids.len().max(16).saturating_mul(2) {
                        entry.ids.shrink_to(entry.ids.len());
                        entry.bytes = entry_bytes(entry.session.capacity(), &entry.ids);
                    }
                    keep
                });
                c.trim_to_budget(VIEWABLE_KEPT, VIEWABLE_MAX_BYTES);
            }
            None => {
                c.trim_to_budget(VIEWABLE_KEPT, VIEWABLE_MAX_BYTES);
            }
        }
        c.entries.shrink_to_fit();
    });
}

pub(in crate::tools) fn forget_viewable_sessions(ids: &[String]) {
    if ids.is_empty() {
        return;
    }
    VIEWABLE.with(|cell| {
        let Ok(mut c) = cell.try_borrow_mut() else { return };
        let before = c.entries.len();
        c.retain_matching(|entry| !ids.iter().any(|id| id == &entry.session));
        if c.entries.len() < before {
            c.entries.shrink_to_fit();
        }
    });
}

pub(in crate::tools) fn viewable_cache_bytes() -> usize {
    VIEWABLE.with(|cell| {
        cell.try_borrow().map_or(0, |c| {
            c.entries
                .capacity()
                .saturating_mul(std::mem::size_of::<ViewableEntry>())
                .saturating_add(c.total_bytes)
        })
    })
}

/// Whether parent `execute` call `id` has finished streaming non-empty code (`canViewExecuteCode`,
/// `packages/session-ui/src/timeline-next/tools/script.tsx:52-56`, `opencode#67515`).
/// Indexed once per `(source_id, session, transcript_version)` so groups with dozens of flattened
/// Code Mode calls pay `O(1)` per lookup instead of `O(calls × messages)`.
pub(in crate::tools) fn can_view_code<S: TimelineHost>(s: &S, session: &str, id: &str) -> bool {
    const KEPT: usize = VIEWABLE_KEPT;
    VIEWABLE_REST.with(|d| {
        if !d.get() {
            d.set(true);
            rune::register_thread_rest_hook(|| viewable_rest_trim(None));
        }
    });
    let source = s.transcript_source_id();
    let Some(ver) = s.transcript_version(session).filter(|_| source != 0) else {
        return s.with_transcript(session, |t| assistant_parts(t).any(|p| is_viewable_execute(p) == Some(id))).unwrap_or(false);
    };
    if let Some(hit) = VIEWABLE.with_borrow_mut(|cache| {
        let pos = cache.entries.iter().position(|e| e.source == source && e.session == session)?;
        if cache.entries[pos].version == ver {
            let hit = cache.entries[pos].ids.contains(id);
            // Most recent last: one in-place rotation instead of a `remove` + `push` pair.
            cache.entries[pos..].rotate_left(1);
            return Some(hit);
        }
        cache.remove_at(pos);
        None
    }) {
        return hit;
    }
    let Some(ids) = s.with_transcript(session, |t| {
        assistant_parts(t).filter_map(is_viewable_execute).map(Box::<str>::from).collect::<rustc_hash::FxHashSet<_>>()
    }) else {
        return false;
    };
    let hit = ids.contains(id);
    if entry_bytes(session.len(), &ids) <= VIEWABLE_MAX_BYTES {
        let session_owned = session.to_owned();
        let bytes = entry_bytes(session_owned.capacity(), &ids);
        if bytes <= VIEWABLE_MAX_BYTES {
            VIEWABLE.with_borrow_mut(|cache| {
                cache.retain_matching(|e| !(e.source == source && e.session == session));
                while (cache.entries.len() >= KEPT || cache.total_bytes.saturating_add(bytes) > VIEWABLE_MAX_BYTES)
                    && !cache.entries.is_empty()
                {
                    cache.remove_at(0);
                }
                cache.total_bytes = cache.total_bytes.saturating_add(bytes);
                cache.entries.push(ViewableEntry {
                    source,
                    session: session_owned,
                    version: ver,
                    ids,
                    bytes,
                });
            });
        }
    }
    hit
}
