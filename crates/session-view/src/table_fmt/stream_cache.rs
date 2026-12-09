//! Settled-prefix TLS cache for streaming GFM table enhancement.
//!
//! While a reply streams, keeps the exact source prefix up to the last immutable newline/closed
//! table plus its sorted edits and pre-applied output buffer (`OutBuf::Unedited` allocates zero
//! bytes until an edit actually lands). On each appended token, only the unsettled tail is scanned
//! and written into the reusable output buffer.

use std::cell::RefCell;

use opencode_ui::readability::table_look;

use super::{
    Edit, EnhancedView, FenceState, ScanStep, append_edited_slice, extra_bytes, scan_from,
};

/// Hard cap on the streaming source prefix retained in TLS for settled-prefix reuse.
const MAX_STREAM_CACHE_BYTES: usize = 128 * 1024;

/// Explicit buffer state for the cached settled prefix output (`Unedited` allocates zero bytes).
enum OutBuf {
    Unedited,
    Edited { buf: String, settled_len: usize },
}

struct ActiveStream {
    settled_src: String,
    settled_fence: FenceState,
    edits: Vec<Edit>,
    settled_edits_len: usize,
    out: OutBuf,
}

impl ActiveStream {
    fn heap_bytes(&self) -> usize {
        let out_bytes = match &self.out {
            OutBuf::Unedited => 0,
            OutBuf::Edited { buf, .. } => buf.capacity(),
        };
        std::mem::size_of::<Self>()
            .saturating_add(self.settled_src.capacity())
            .saturating_add(self.edits.capacity().saturating_mul(std::mem::size_of::<Edit>()))
            .saturating_add(out_bytes)
    }

    fn matches_prefix(&self, src: &str) -> bool {
        !self.settled_src.is_empty()
            && src.len() >= self.settled_src.len()
            && src.as_bytes().starts_with(self.settled_src.as_bytes())
    }

    fn advance_settled(&mut self, src: &str, step: ScanStep) {
        let old_settled = self.settled_src.len();
        if step.settled_cursor <= old_settled {
            return;
        }
        self.settled_src.push_str(&src[old_settled..step.settled_cursor]);
        self.settled_fence = step.settled_fence;
        if step.settled_edits_len > 0 {
            let new_edits = &self.edits[self.settled_edits_len..step.settled_edits_len];
            match &mut self.out {
                OutBuf::Unedited => {
                    let extra = extra_bytes(new_edits);
                    let mut buf = String::with_capacity(step.settled_cursor + extra);
                    buf.push_str(&src[..old_settled]);
                    append_edited_slice(&mut buf, src, old_settled, step.settled_cursor, new_edits);
                    let settled_len = buf.len();
                    self.out = OutBuf::Edited { buf, settled_len };
                }
                OutBuf::Edited { buf, settled_len } => {
                    buf.truncate(*settled_len);
                    append_edited_slice(buf, src, old_settled, step.settled_cursor, new_edits);
                    *settled_len = buf.len();
                }
            }
        }
        self.settled_edits_len = step.settled_edits_len;
    }

    fn render_with<R>(&mut self, src: &str, f: impl FnOnce(&EnhancedView<'_>) -> R) -> R {
        if self.edits.is_empty() {
            return f(&EnhancedView::borrowed(src));
        }
        let settled_src_len = self.settled_src.len();
        match &mut self.out {
            OutBuf::Edited { buf, settled_len } => {
                buf.truncate(*settled_len);
                append_edited_slice(buf, src, settled_src_len, src.len(), &self.edits[self.settled_edits_len..]);
                f(&EnhancedView::edited(buf.as_str(), &self.edits))
            }
            OutBuf::Unedited => {
                let mut tmp = String::with_capacity(src.len() + extra_bytes(&self.edits));
                tmp.push_str(&src[..settled_src_len]);
                append_edited_slice(&mut tmp, src, settled_src_len, src.len(), &self.edits);
                f(&EnhancedView::edited(tmp.as_str(), &self.edits))
            }
        }
    }
}

enum StreamCache {
    Empty,
    Active(Box<ActiveStream>),
}

thread_local! {
    static STREAM_CACHE: RefCell<StreamCache> = const { RefCell::new(StreamCache::Empty) };
}

pub(crate) fn cache_bytes() -> usize {
    STREAM_CACHE.with(|c| {
        c.try_borrow().map_or(0, |slot| match &*slot {
            StreamCache::Empty => 0,
            StreamCache::Active(st) => st.heap_bytes(),
        })
    })
}

pub(crate) fn rest_trim() {
    STREAM_CACHE.with(|c| {
        if let Ok(mut slot) = c.try_borrow_mut() {
            *slot = StreamCache::Empty;
        }
    });
}

fn ensure_rest_hook() {
    thread_local! {
        static REGISTERED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    REGISTERED.with(|done| {
        if !done.get() {
            done.set(true);
            rune::register_thread_rest_hook(rest_trim);
        }
    });
}

fn enhance_uncached<R>(src: &str, streaming: bool, f: impl FnOnce(&EnhancedView<'_>) -> R) -> R {
    if !src.contains('|') || !src.contains("--") {
        return f(&EnhancedView::borrowed(src));
    }
    let mut edits = Vec::new();
    scan_from(src, streaming, 0, FenceState::Open, &mut edits);
    if edits.is_empty() {
        return f(&EnhancedView::borrowed(src));
    }
    let mut out = String::with_capacity(src.len() + extra_bytes(&edits));
    append_edited_slice(&mut out, src, 0, src.len(), &edits);
    f(&EnhancedView::edited(out.as_str(), &edits))
}

/// Enhances GFM tables in `src` when [`TableLook::ConsoleV2`] is active, passing a borrowed
/// [`EnhancedView`] to `f`. While `streaming` is true, caches the settled prefix (up to the last
/// closed table or non-header newline) in TLS so subsequent tokens avoid re-parsing earlier tables
/// and reuse the enhanced output buffer in place.
pub(crate) fn with_enhanced_tables<R>(src: &str, streaming: bool, f: impl FnOnce(&EnhancedView<'_>) -> R) -> R {
    if !table_look().enhances_markdown() {
        return f(&EnhancedView::borrowed(src));
    }
    if !streaming {
        let taken = STREAM_CACHE.with(|c| {
            c.try_borrow_mut().ok().and_then(|mut slot| match &*slot {
                StreamCache::Active(st) if st.matches_prefix(src) => match std::mem::replace(&mut *slot, StreamCache::Empty) {
                    StreamCache::Active(st) => Some(st),
                    StreamCache::Empty => None,
                },
                _ => None,
            })
        });
        if let Some(mut st) = taken {
            st.edits.truncate(st.settled_edits_len);
            let old_settled = st.settled_src.len();
            scan_from(src, false, old_settled, st.settled_fence, &mut st.edits);
            return st.render_with(src, f);
        }
        return enhance_uncached(src, false, f);
    }
    if src.len() > MAX_STREAM_CACHE_BYTES {
        rest_trim();
        return enhance_uncached(src, true, f);
    }
    let prev = STREAM_CACHE.with(|c| {
        c.try_borrow_mut().ok().map(|mut slot| std::mem::replace(&mut *slot, StreamCache::Empty))
    });
    let Some(prev) = prev else {
        return enhance_uncached(src, true, f);
    };
    let mut st = match prev {
        StreamCache::Active(mut st) if st.matches_prefix(src) => {
            st.edits.truncate(st.settled_edits_len);
            let old_settled = st.settled_src.len();
            let step = scan_from(src, true, old_settled, st.settled_fence, &mut st.edits);
            st.advance_settled(src, step);
            st
        }
        other => {
            if !src.contains('|') || !src.contains("--") {
                STREAM_CACHE.with(|c| {
                    if let Ok(mut slot) = c.try_borrow_mut() { *slot = other; }
                });
                return f(&EnhancedView::borrowed(src));
            }
            ensure_rest_hook();
            let mut st = Box::new(ActiveStream {
                settled_src: String::new(),
                settled_fence: FenceState::Open,
                edits: Vec::new(),
                settled_edits_len: 0,
                out: OutBuf::Unedited,
            });
            let step = scan_from(src, true, 0, FenceState::Open, &mut st.edits);
            st.advance_settled(src, step);
            st
        }
    };
    let res = st.render_with(src, f);
    STREAM_CACHE.with(|c| {
        if let Ok(mut slot) = c.try_borrow_mut() {
            *slot = StreamCache::Active(st);
        }
    });
    res
}
