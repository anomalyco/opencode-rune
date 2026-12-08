//! UI-thread cross-store media budget coordinator (`SharedMediaBudget`) and explicit
//! [`Residency`] state machine for [`MediaStore`](super::MediaStore).
//!
//! Multiple connected servers (and multiple desktop windows) each own a `MediaStore` on the UI
//! thread. Without coordination, `N` connected servers multiply the per-store active ceiling
//! (`88 MiB`) to `N × 88 MiB` (`352 MiB` on 4 servers) and mounted-rest ceiling (`64 MiB`) to
//! `N × 64 MiB` (`256 MiB` on 4 servers), while each parked server's frozen per-store `frame`
//! counter kept its last visible thumbnails permanently pinned.
//!
//! This module keeps `session-view` completely app-agnostic (standalone examples work with zero
//! registration boilerplate) by registering each `MediaStore`'s inner [`StoreSlot`] via a `Weak`
//! handle in a thread-local registry. When more than one live store exists, eviction runs:
//! 1. Local store to its own per-store cap (preserving warm parked servers when unnecessary).
//! 2. Peer `Parked` stores oldest-used first with `protect_frame = false` (can drain to `0`).
//! 3. Peer `Active` stores (e.g. another open window) oldest-used first with `protect_frame = true`
//!    so visible thumbnails in another window never flicker or refetch.
//! 4. Local residual excess if peers' remaining bytes are all pinned on a visible frame.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::{Arc, Mutex};

use super::cache::{self, RefSlot, shrink_store_tables};
use super::markdown::MdStore;
use super::{Fetched, InlineEntry};

/// Global decoded CPU pixel ceiling (inline + `media:` refs) across all live `MediaStore`s while
/// active. Keeps single-server `PIXEL_BUDGET` (`24 MiB`) unconstrained while bounding 4+ servers.
pub(super) const GLOBAL_PIXEL_BUDGET: usize = 32 << 20;
/// Global decoded CPU pixel ceiling across all live `MediaStore`s on idle mounted rest.
pub(super) const GLOBAL_REST_PIXEL_BUDGET: usize = 12 << 20;
/// Global encoded `media:` ref byte ceiling across all live `MediaStore`s.
pub(super) const GLOBAL_REF_BYTES_BUDGET: usize = 24 << 20;
/// Global decoded markdown CPU pixel ceiling across all live `MdStore`s while active.
pub(super) const GLOBAL_MD_PIXEL_BUDGET: usize = 16 << 20;
/// Global decoded markdown CPU pixel ceiling across all live `MdStore`s on idle mounted rest.
pub(super) const GLOBAL_MD_REST_PIXEL_BUDGET: usize = 8 << 20;
/// Global encoded markdown byte ceiling across all live `MdStore`s.
pub(super) const GLOBAL_MD_BYTES_BUDGET: usize = 24 << 20;

/// Warm decoded CPU pixel floor kept by a newly parked server store (`park()` / `trim_active()`).
pub(super) const PARKED_PIXEL_BUDGET: usize = 4 << 20;
/// Warm encoded `media:` ref byte floor kept by a parked server store for instant switch-back.
pub(super) const PARKED_REF_BYTES_BUDGET: usize = 8 << 20;
/// Warm decoded markdown pixel floor kept by a parked server store.
pub(super) const MD_PARKED_PIXEL_BUDGET: usize = 2 << 20;
/// Warm encoded markdown byte floor kept by a parked server store.
pub(super) const MD_PARKED_BYTES_BUDGET: usize = 8 << 20;

/// Whether a store is currently checked out for a visible view (`Active`) or swapped behind
/// another server (`Parked`).
///
/// Separate windows own independent `MediaStore`s per server, so multi-window setups keep
/// `Active` residency (and `is_recent_frame` protection) per visible window while parked halves
/// release memory immediately.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Residency {
    #[default]
    Active,
    Parked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ResidencyEvent {
    BeginFrame,
    Park,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ResidencyEffect {
    None,
    /// Close any open lightbox, sync `MdStore`, and trim to the parked warm floor without frame pins.
    ParkTrim,
}

pub(super) fn step_residency(state: &mut Residency, event: ResidencyEvent) -> ResidencyEffect {
    match (*state, event) {
        (Residency::Parked, ResidencyEvent::BeginFrame) => {
            *state = Residency::Active;
            ResidencyEffect::None
        }
        (Residency::Active, ResidencyEvent::BeginFrame) => ResidencyEffect::None,
        (Residency::Active | Residency::Parked, ResidencyEvent::Park) => {
            *state = Residency::Parked;
            ResidencyEffect::ParkTrim
        }
    }
}

/// Shared UI-thread interior of a [`MediaStore`](super::MediaStore), held strongly by the owning
/// `MediaStore` and weakly by [`REGISTRY`] so moving or dropping a store needs zero `unsafe`.
pub(super) struct StoreSlot {
    pub(super) id: u64,
    pub(super) residency: Cell<Residency>,
    pub(super) last_active: Cell<u64>,
    pub(super) frame: Cell<u64>,
    pub(super) images: RefCell<HashMap<(usize, usize), InlineEntry>>,
    pub(super) refs: RefCell<HashMap<String, RefSlot>>,
    pub(super) ref_sizes: RefCell<HashMap<String, [u32; 2]>>,
    pub(super) shas: RefCell<HashMap<rune::ImageId, String>>,
    pub(super) media_state: Arc<Mutex<HashMap<String, Fetched>>>,
    pub(super) markdown: Rc<MdStore>,
}

impl StoreSlot {
    pub(super) fn new(media_state: Arc<Mutex<HashMap<String, Fetched>>>, markdown: Rc<MdStore>) -> Rc<Self> {
        let slot = Rc::new(Self {
            id: next_store_id(),
            residency: Cell::new(Residency::Active),
            last_active: Cell::new(0),
            frame: Cell::new(0),
            images: RefCell::new(HashMap::new()),
            refs: RefCell::new(HashMap::new()),
            ref_sizes: RefCell::new(HashMap::new()),
            shas: RefCell::new(HashMap::new()),
            media_state,
            markdown,
        });
        register(&slot);
        slot
    }

    /// Render-frame epoch to protect from eviction, or `None` while `Parked` or before frame 1.
    pub(super) fn protect_frame(&self) -> Option<u64> {
        (self.residency.get() == Residency::Active && self.frame.get() > 0).then(|| self.frame.get())
    }

    fn is_actively_rendered(&self) -> bool {
        self.residency.get() == Residency::Active && self.frame.get() > 0
    }

    fn sort_key(&self) -> (bool, u64) {
        (self.is_actively_rendered(), self.last_active.get().max(self.markdown.last_active()))
    }

    fn pixel_bytes(&self) -> usize {
        let (Ok(images), Ok(refs)) = (self.images.try_borrow(), self.refs.try_borrow()) else {
            return 0;
        };
        cache::pixel_bytes(&images, &refs)
    }

    fn ref_bytes(&self) -> usize {
        let Ok(refs) = self.refs.try_borrow() else {
            return 0;
        };
        cache::ref_bytes(&refs)
    }

    fn evict_peer_pixels(&self, target: usize) -> usize {
        let (Ok(mut images), Ok(mut refs)) = (self.images.try_borrow_mut(), self.refs.try_borrow_mut()) else {
            return 0;
        };
        let before = cache::pixel_bytes(&images, &refs);
        if before <= target {
            return 0;
        }
        let demoted = cache::evict_pixels(&mut images, &mut refs, target, cache::Pin::None, self.protect_frame());
        let after = cache::pixel_bytes(&images, &refs);
        if !demoted.is_empty() {
            let mut state = self.media_state.lock().unwrap_or_else(|e| e.into_inner());
            for (hash, bytes) in demoted {
                state.insert(hash, Fetched::Ready(bytes));
            }
        }
        if self.residency.get() == Residency::Parked
            && after < before
            && let (Ok(mut ref_sizes), Ok(mut shas)) = (self.ref_sizes.try_borrow_mut(), self.shas.try_borrow_mut())
        {
            shrink_store_tables(&mut images, &mut refs, &mut ref_sizes, &mut shas, 0);
        }
        before.saturating_sub(after)
    }

    pub(super) fn evict_local_and_global_pixels(&self, local_budget: usize, global_budget: usize, pin: cache::Pin<'_>) {
        let cur_frame = self.protect_frame();
        let run = |limit| {
            let (mut images, mut refs) = (self.images.borrow_mut(), self.refs.borrow_mut());
            let demoted = cache::evict_pixels(&mut images, &mut refs, limit, pin, cur_frame);
            let after = cache::pixel_bytes(&images, &refs);
            drop((images, refs));
            if !demoted.is_empty() {
                let mut state = self.media_state.lock().unwrap_or_else(|e| e.into_inner());
                for (hash, bytes) in demoted {
                    state.insert(hash, Fetched::Ready(bytes));
                }
            }
            after
        };
        let self_px = run(local_budget);
        let excess = enforce_pixels(self.id, self_px, global_budget);
        if excess > 0 {
            let _ = run(self_px.saturating_sub(excess));
        }
    }

    pub(super) fn evict_local_and_global_ref_bytes(&self, local_budget: usize, pin: Option<&str>, protect_frame: bool) {
        let cur_frame = protect_frame.then(|| self.protect_frame()).flatten();
        let run = |limit| {
            let mut refs = self.refs.borrow_mut();
            let dropped = cache::evict_ref_bytes(&mut refs, limit, pin, cur_frame);
            let after = cache::ref_bytes(&refs);
            drop(refs);
            if !dropped.is_empty() {
                let mut state = self.media_state.lock().unwrap_or_else(|e| e.into_inner());
                for hash in dropped {
                    state.remove(&hash);
                }
            }
            after
        };
        let self_bytes = run(local_budget);
        let excess = enforce_ref_bytes(self.id, self_bytes, GLOBAL_REF_BYTES_BUDGET);
        if excess > 0 {
            let _ = run(self_bytes.saturating_sub(excess));
        }
    }

    fn evict_peer_ref_bytes(&self, target: usize) -> usize {
        let Ok(mut refs) = self.refs.try_borrow_mut() else {
            return 0;
        };
        let before = cache::ref_bytes(&refs);
        if before <= target {
            return 0;
        }
        let dropped = cache::evict_ref_bytes(&mut refs, target, None, self.protect_frame());
        let after = cache::ref_bytes(&refs);
        if !dropped.is_empty() {
            let mut state = self.media_state.lock().unwrap_or_else(|e| e.into_inner());
            for hash in dropped {
                state.remove(&hash);
            }
            cache::shrink_map(&mut state, 16);
        }
        if self.residency.get() == Residency::Parked && after < before {
            cache::shrink_map(&mut refs, 0);
        }
        before.saturating_sub(after)
    }
}

thread_local! {
    static NEXT_ID: Cell<u64> = const { Cell::new(1) };
    static GLOBAL_TICK: Cell<u64> = const { Cell::new(0) };
    static REGISTRY: RefCell<Vec<Weak<StoreSlot>>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn next_store_id() -> u64 {
    NEXT_ID.with(|cell| {
        let id = cell.get();
        cell.set(id.wrapping_add(1).max(1));
        id
    })
}

/// Shared UI-thread monotonic LRU clock so cross-server comparisons use one timeline.
pub(super) fn next_tick() -> u64 {
    GLOBAL_TICK.with(|cell| {
        let t = cell.get().wrapping_add(1).max(1);
        cell.set(t);
        t
    })
}

fn register(slot: &Rc<StoreSlot>) {
    REGISTRY.with(|reg| {
        let mut list = reg.borrow_mut();
        list.retain(|w| w.strong_count() > 0);
        list.push(Rc::downgrade(slot));
    });
}

/// Snapshot of live registered stores, returning `None` when `<= 1` store is live (zero alloc fast path).
fn live_peers() -> Option<Vec<Rc<StoreSlot>>> {
    REGISTRY.with(|reg| {
        let Ok(mut list) = reg.try_borrow_mut() else {
            return None;
        };
        if list.len() <= 1 {
            return None;
        }
        let mut live = Vec::with_capacity(list.len());
        list.retain(|w| match w.upgrade() {
            Some(rc) => {
                live.push(rc);
                true
            }
            None => false,
        });
        (live.len() > 1).then_some(live)
    })
}

/// Trims peer stores' decoded inline+ref pixels so total across all live stores fits `global_budget`.
/// Returns any residual excess bytes that peers could not yield (e.g. visible in another window).
pub(super) fn enforce_pixels(caller_id: u64, caller_pixels: usize, global_budget: usize) -> usize {
    let Some(mut stores) = live_peers() else {
        return 0;
    };
    let mut total = caller_pixels;
    for s in &stores {
        if s.id != caller_id {
            total = total.saturating_add(s.pixel_bytes());
        }
    }
    if total <= global_budget {
        return 0;
    }
    let mut excess = total - global_budget;
    stores.retain(|s| s.id != caller_id);
    stores.sort_by_key(|s| s.sort_key());
    for peer in stores {
        if excess == 0 {
            break;
        }
        let cur = peer.pixel_bytes();
        if cur == 0 {
            continue;
        }
        let freed = peer.evict_peer_pixels(cur.saturating_sub(excess));
        excess = excess.saturating_sub(freed);
    }
    excess
}

/// Trims peer stores' encoded `media:` ref bytes so total across all live stores fits `global_budget`.
/// Returns any residual excess bytes that peers could not yield.
pub(super) fn enforce_ref_bytes(caller_id: u64, caller_bytes: usize, global_budget: usize) -> usize {
    let Some(mut stores) = live_peers() else {
        return 0;
    };
    let mut total = caller_bytes;
    for s in &stores {
        if s.id != caller_id {
            total = total.saturating_add(s.ref_bytes());
        }
    }
    if total <= global_budget {
        return 0;
    }
    let mut excess = total - global_budget;
    stores.retain(|s| s.id != caller_id);
    stores.sort_by_key(|s| s.sort_key());
    for peer in stores {
        if excess == 0 {
            break;
        }
        let cur = peer.ref_bytes();
        if cur == 0 {
            continue;
        }
        let freed = peer.evict_peer_ref_bytes(cur.saturating_sub(excess));
        excess = excess.saturating_sub(freed);
    }
    excess
}

/// Trims peer stores' markdown decoded pixels and encoded bytes so totals across all live stores
/// fit `global_pixel_budget` and `global_bytes_budget`. Returns `(pixel_excess, bytes_excess)` left
/// over when peers' remaining entries are pinned on an active window's recent frame.
pub(super) fn enforce_markdown(
    caller_md_id: u64,
    caller_pixels: usize,
    caller_bytes: usize,
    global_pixel_budget: usize,
    global_bytes_budget: usize,
) -> (usize, usize) {
    let Some(mut stores) = live_peers() else {
        return (0, 0);
    };
    let mut total_pixels = caller_pixels;
    let mut total_bytes = caller_bytes;
    for s in &stores {
        if s.markdown.id() != caller_md_id {
            let (p, b) = s.markdown.drain_and_measure();
            total_pixels = total_pixels.saturating_add(p);
            total_bytes = total_bytes.saturating_add(b);
        }
    }
    let mut px_excess = total_pixels.saturating_sub(global_pixel_budget);
    let mut byte_excess = total_bytes.saturating_sub(global_bytes_budget);
    if px_excess == 0 && byte_excess == 0 {
        return (0, 0);
    }
    stores.retain(|s| s.markdown.id() != caller_md_id);
    stores.sort_by_key(|s| s.sort_key());
    for peer in stores {
        if px_excess == 0 && byte_excess == 0 {
            break;
        }
        let (freed_px, freed_bytes) = peer.markdown.evict_as_peer(px_excess, byte_excess);
        px_excess = px_excess.saturating_sub(freed_px);
        byte_excess = byte_excess.saturating_sub(freed_bytes);
    }
    (px_excess, byte_excess)
}
