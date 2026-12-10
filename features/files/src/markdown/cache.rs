//! Bounded UI-thread block-index, measured-height, and scroll-recall cache for virtualized Files
//! Markdown (`C7-10` Phase 1), with active LRU byte/count budgets, `MdView` drop/reload eviction,
//! `App::on_rest` hook trimming, and export-time `memory.breakdown` byte accounting.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::mem::size_of;
use std::num::NonZeroU64;
use std::ops::Range;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU64, Ordering};

use rune::Live;

use super::index::{DocPlan, VirtualDoc, build_plan};

/// Maximum number of virtualized Markdown documents retained concurrently during active browsing.
const ACTIVE_MAX_DOCS: usize = 8;
/// Maximum total heap bytes retained across `MD_VIRTUAL_CACHE` during active browsing (`2 MiB`).
const ACTIVE_MAX_BYTES: usize = 2 * 1024 * 1024;
/// Maximum per-document `Live<[f32; 4]>` row-rect handles retained for first-visible anchor capture.
const MAX_ROW_MARKS: usize = 64;

static NEXT_SLOT_ID: AtomicU64 = AtomicU64::new(1);

/// Saved scroll reading place captured when a virtualized Markdown tab unmounts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum SavedScroll {
    /// Scrolled partway through leading padding or frontmatter above row `0`.
    OffsetY(f32),
    /// First visible virtual row and its drawn top relative to the viewport top (`row_y - view_y`).
    RowAnchor { row: u32, rel_top: f32 },
}

/// Explicit state machine governing cross-tab scroll anchor capture and remount restoration.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) enum AnchorState {
    /// Fresh document or standing at scroll top (`offset == 0`).
    #[default]
    Top,
    /// Currently mounted in the live tree (or an explicit heading/Find jump owns placement).
    Mounted,
    /// Unmounted while scrolled away from top; restore [`SavedScroll`] on next `El::on_mount`.
    Parked(SavedScroll),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum AnchorEvent {
    /// The scroll viewport mounted into the tree (`El::on_mount`).
    Mount,
    /// The virtual list unmounted (`MountGuard::drop`) with its last drawn reading place.
    Unmounted(Option<SavedScroll>),
    /// An explicit heading link or Find match seek took over scroll placement.
    ExplicitSeek,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum AnchorEffect {
    None,
    Restore(SavedScroll),
}

impl AnchorState {
    pub(super) fn step(&mut self, event: AnchorEvent) -> AnchorEffect {
        match (*self, event) {
            (Self::Parked(saved), AnchorEvent::Mount) => {
                *self = Self::Mounted;
                AnchorEffect::Restore(saved)
            }
            (_, AnchorEvent::Mount | AnchorEvent::ExplicitSeek) => {
                *self = Self::Mounted;
                AnchorEffect::None
            }
            (_, AnchorEvent::Unmounted(Some(saved))) => {
                *self = Self::Parked(saved);
                AnchorEffect::None
            }
            (_, AnchorEvent::Unmounted(None)) => {
                *self = Self::Top;
                AnchorEffect::None
            }
        }
    }
}

struct RowMark {
    drawn: Live<[f32; 4]>,
    touched: u64,
}

/// Live geometry handles and anchor state for one virtualized Markdown document.
pub(super) struct DocRecall {
    pub view_drawn: Live<[f32; 4]>,
    pub content_drawn: Live<[f32; 4]>,
    rows: RefCell<HashMap<u32, RowMark>>,
    visible: Cell<(u32, u32)>,
    tick: Cell<u64>,
    anchor: Cell<AnchorState>,
    mount: RefCell<Weak<MountGuard>>,
}

impl Default for DocRecall {
    fn default() -> Self {
        Self {
            view_drawn: Live::new([0.0; 4]),
            content_drawn: Live::new([0.0; 4]),
            rows: RefCell::default(),
            visible: Cell::new((0, 0)),
            tick: Cell::new(0),
            anchor: Cell::new(AnchorState::Top),
            mount: RefCell::new(Weak::new()),
        }
    }
}

impl DocRecall {
    pub(super) fn is_mounted(&self) -> bool {
        self.mount.borrow().strong_count() > 0
    }

    pub(super) fn acquire_mount(self: &Rc<Self>) -> Rc<MountGuard> {
        if let Some(existing) = self.mount.borrow().upgrade() {
            return existing;
        }
        let guard = Rc::new(MountGuard {
            recall: Rc::clone(self),
        });
        *self.mount.borrow_mut() = Rc::downgrade(&guard);
        guard
    }

    pub(super) fn on_mount(&self) -> AnchorEffect {
        let mut st = self.anchor.get();
        let eff = st.step(AnchorEvent::Mount);
        self.anchor.set(st);
        eff
    }

    pub(super) fn note_explicit_seek(&self) {
        let mut st = self.anchor.get();
        st.step(AnchorEvent::ExplicitSeek);
        self.anchor.set(st);
    }

    pub(super) fn row_live(&self, row_idx: u32) -> Live<[f32; 4]> {
        let next_tick = self.tick.get().wrapping_add(1);
        self.tick.set(next_tick);
        let mut rows = self.rows.borrow_mut();
        if let Some(m) = rows.get_mut(&row_idx) {
            m.touched = next_tick;
            return m.drawn.clone();
        }
        if rows.len() >= MAX_ROW_MARKS {
            let (vis_a, vis_b) = self.visible.get();
            if let Some(victim) = rows
                .iter()
                .filter(|&(&r, _)| r < vis_a || r >= vis_b)
                .min_by_key(|(_, m)| m.touched)
                .map(|(&r, _)| r)
            {
                rows.remove(&victim);
            }
        }
        let live = Live::new([0.0; 4]);
        rows.insert(
            row_idx,
            RowMark {
                drawn: live.clone(),
                touched: next_tick,
            },
        );
        live
    }

    pub(super) fn note_visible(&self, range: Range<usize>) {
        let start = u32::try_from(range.start).unwrap_or(u32::MAX);
        let end = u32::try_from(range.end).unwrap_or(u32::MAX);
        self.visible.set((start, end));
        let next_tick = self.tick.get().wrapping_add(1);
        self.tick.set(next_tick);
        let mut rows = self.rows.borrow_mut();
        for r in start..end {
            if let Some(m) = rows.get_mut(&r) {
                m.touched = next_tick;
            }
        }
        if rows.len() > MAX_ROW_MARKS {
            let mut ticks: Vec<u64> = rows.values().map(|m| m.touched).collect();
            let keep = MAX_ROW_MARKS / 2;
            let pivot = ticks.len().saturating_sub(keep);
            let (_, &cutoff, _) = ticks.select_nth_unstable(pivot);
            rows.retain(|&r, m| (r >= start && r < end) || m.touched >= cutoff);
        }
    }

    fn capture_saved_scroll(&self) -> Option<SavedScroll> {
        let [_, vy, _, vh] = self.view_drawn.get();
        let [_, cy, _, ch] = self.content_drawn.get();
        if vh <= 0.0 || ch <= 0.0 {
            return None;
        }
        let scrolled_y = vy - cy;
        if !scrolled_y.is_finite() || scrolled_y <= 0.5 {
            return None;
        }
        let rows = self.rows.borrow();
        if let Some(m0) = rows.get(&0) {
            let [_, y0, _, h0] = m0.drawn.get();
            if h0 > 0.0 && y0 >= vy {
                return Some(SavedScroll::OffsetY(scrolled_y));
            }
        }
        let (vis_a, vis_b) = self.visible.get();
        for r in vis_a..vis_b {
            if let Some(m) = rows.get(&r) {
                let [_, ry, _, rh] = m.drawn.get();
                if rh > 0.0 && ry + rh > vy + 0.5 {
                    return Some(SavedScroll::RowAnchor {
                        row: r,
                        rel_top: ry - vy,
                    });
                }
            }
        }
        Some(SavedScroll::OffsetY(scrolled_y))
    }

    fn trim_on_rest(&self) {
        let (vis_a, vis_b) = self.visible.get();
        let mut rows = self.rows.borrow_mut();
        rows.retain(|&r, _| r >= vis_a && r < vis_b);
        if rows.is_empty() {
            rows.shrink_to_fit();
        } else {
            let len = rows.len();
            rows.shrink_to(len);
        }
    }

    fn estimated_bytes(&self) -> usize {
        let cap = self.rows.try_borrow().map_or(0, |r| r.capacity());
        size_of::<Self>().saturating_add(cap.saturating_mul(size_of::<(u32, RowMark)>() + 1))
    }
}

/// Token held by the mounted `virtual_rows` closure; captures the last drawn reading anchor when
/// the virtual list genuinely unmounts from Rune's tree.
pub(super) struct MountGuard {
    recall: Rc<DocRecall>,
}

impl Drop for MountGuard {
    fn drop(&mut self) {
        let saved = self.recall.capture_saved_scroll();
        let mut st = self.recall.anchor.get();
        st.step(AnchorEvent::Unmounted(saved));
        self.recall.anchor.set(st);
    }
}

/// Dense `O(1)` per-row measured height table invalidated automatically on column width, DPI scale,
/// readability, or font-epoch change.
pub(super) struct HeightTable {
    env_stamp: u64,
    width_bits: u32,
    generation: u64,
    heights: Box<[f32]>,
}

impl HeightTable {
    fn new(row_count: usize) -> Self {
        Self {
            env_stamp: 0,
            width_bits: 0,
            generation: 1,
            heights: vec![0.0; row_count].into_boxed_slice(),
        }
    }

    pub(super) fn record(&mut self, env_stamp: u64, width: f32, row_idx: usize, height: f32) {
        if !(width > 0.0 && width.is_finite() && height > 0.0 && height.is_finite()) {
            return;
        }
        let w_bits = width.to_bits();
        if self.env_stamp != env_stamp || (self.width_bits != 0 && self.width_bits != w_bits) {
            self.heights.fill(0.0);
            self.env_stamp = env_stamp;
            self.width_bits = w_bits;
            self.generation = self.generation.wrapping_add(1);
        } else if self.width_bits == 0 {
            self.width_bits = w_bits;
        }
        if let Some(slot) = self.heights.get_mut(row_idx)
            && (*slot - height).abs() > 0.01
        {
            *slot = height;
        }
    }

    #[inline]
    pub(super) fn estimate(&self, env_stamp: u64, row_idx: usize, min_height: f32) -> f32 {
        if self.env_stamp == env_stamp
            && self.width_bits != 0
            && let Some(&h) = self.heights.get(row_idx)
            && h > 0.0
        {
            return h;
        }
        min_height
    }

    #[inline]
    pub(super) fn generation(&self) -> u64 {
        self.generation
    }

    #[inline]
    fn estimated_bytes(&self) -> usize {
        size_of::<Self>().saturating_add(self.heights.len().saturating_mul(size_of::<f32>()))
    }
}

pub(super) type FoundCache = RefCell<Option<(u64, Rc<HashSet<String>>)>>;

fn found_cache_bytes(cache: &FoundCache) -> usize {
    cache.try_borrow().map_or(0, |opt| {
        opt.as_ref().map_or(0, |(_, set)| {
            set.capacity()
                .saturating_mul(size_of::<String>() + 1)
                .saturating_add(
                    set.iter()
                        .fold(0usize, |a, s| a.saturating_add(s.capacity())),
                )
        })
    })
}

/// Handle returned to `rendered(...)` for an active virtualized Markdown document.
pub(super) struct VirtualSlot {
    pub slot_id: NonZeroU64,
    pub doc: Rc<VirtualDoc>,
    pub heights: Rc<RefCell<HeightTable>>,
    pub recall: Rc<DocRecall>,
    pub found: Rc<FoundCache>,
}

impl VirtualSlot {
    pub(super) fn resolve_found(
        &self,
        paths: Option<&crate::code_paths::CodePaths>,
    ) -> Rc<HashSet<String>> {
        let Some(cp) = paths else {
            return Rc::new(HashSet::new());
        };
        if let Some((rev, existing)) = self.found.borrow().as_ref()
            && *rev == cp.rev
        {
            return Rc::clone(existing);
        }
        let built: Rc<HashSet<String>> = Rc::new(cp.found().map(str::to_owned).collect());
        *self.found.borrow_mut() = Some((cp.rev, Rc::clone(&built)));
        built
    }
}

struct CachedDoc {
    slot_id: NonZeroU64,
    doc: Rc<VirtualDoc>,
    heights: Rc<RefCell<HeightTable>>,
    recall: Rc<DocRecall>,
    found: Rc<FoundCache>,
    last_used: u64,
    bytes: usize,
}

impl CachedDoc {
    fn new(doc: Rc<VirtualDoc>) -> Self {
        let raw_id = NEXT_SLOT_ID.fetch_add(1, Ordering::Relaxed);
        let slot_id = NonZeroU64::new(raw_id).unwrap_or(NonZeroU64::MIN);
        let heights = Rc::new(RefCell::new(HeightTable::new(doc.rows.len())));
        let recall = Rc::new(DocRecall::default());
        let found = Rc::new(RefCell::new(None));
        let bytes = doc
            .estimated_bytes()
            .saturating_add(heights.borrow().estimated_bytes())
            .saturating_add(recall.estimated_bytes());
        Self {
            slot_id,
            doc,
            heights,
            recall,
            found,
            last_used: 0,
            bytes,
        }
    }

    fn refresh_bytes(&mut self) -> usize {
        let h_bytes = self.heights.try_borrow().map_or(0, |h| h.estimated_bytes());
        self.bytes = self
            .doc
            .estimated_bytes()
            .saturating_add(h_bytes)
            .saturating_add(self.recall.estimated_bytes())
            .saturating_add(found_cache_bytes(&self.found));
        self.bytes
    }

    fn handle(&self) -> VirtualSlot {
        VirtualSlot {
            slot_id: self.slot_id,
            doc: Rc::clone(&self.doc),
            heights: Rc::clone(&self.heights),
            recall: Rc::clone(&self.recall),
            found: Rc::clone(&self.found),
        }
    }
}

#[derive(Default)]
struct MdVirtualCache {
    map: HashMap<(String, String), CachedDoc>,
    tick: u64,
    total_bytes: usize,
}

impl MdVirtualCache {
    fn touch_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn recompute_total(&mut self) {
        self.total_bytes = self
            .map
            .values_mut()
            .fold(0usize, |a, e| a.saturating_add(e.refresh_bytes()));
    }

    fn shrink_slack(&mut self) {
        if self.map.is_empty() {
            if self.map.capacity() > 0 {
                self.map.shrink_to_fit();
            }
        } else if self.map.capacity() > self.map.len().max(4).saturating_mul(2) {
            let target = self.map.len().max(4);
            self.map.shrink_to(target);
        }
    }

    fn enforce_active_budget(&mut self, pin: Option<(&str, &str)>) {
        self.recompute_total();
        while self.map.len() > ACTIVE_MAX_DOCS || self.total_bytes > ACTIVE_MAX_BYTES {
            let victim = self
                .map
                .iter()
                .filter(|((s, p), _)| Some((s.as_str(), p.as_str())) != pin)
                .min_by_key(|(_, entry)| (entry.recall.is_mounted(), entry.last_used))
                .map(|(k, _)| k.clone());
            let Some(key) = victim else {
                break;
            };
            if let Some(removed) = self.map.remove(&key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
            }
        }
        self.shrink_slack();
    }

    fn rest_trim(&mut self) {
        self.map.retain(|_, entry| {
            let mounted = entry.recall.is_mounted();
            if mounted {
                entry.recall.trim_on_rest();
            }
            mounted
        });
        self.recompute_total();
        if self.map.is_empty() {
            self.map.shrink_to_fit();
        } else {
            let len = self.map.len();
            self.map.shrink_to(len);
        }
    }

    fn estimated_bytes(&self) -> usize {
        if self.map.is_empty() && self.map.capacity() == 0 {
            return 0;
        }
        let table = self
            .map
            .capacity()
            .saturating_mul(size_of::<((String, String), CachedDoc)>() + 1);
        self.map.iter().fold(table, |acc, ((s, p), entry)| {
            let h_bytes = entry
                .heights
                .try_borrow()
                .map_or(0, |h| h.estimated_bytes());
            acc.saturating_add(s.capacity())
                .saturating_add(p.capacity())
                .saturating_add(entry.doc.estimated_bytes())
                .saturating_add(h_bytes)
                .saturating_add(entry.recall.estimated_bytes())
                .saturating_add(found_cache_bytes(&entry.found))
        })
    }
}

thread_local! {
    static MD_VIRTUAL_CACHE: RefCell<MdVirtualCache> = RefCell::new(MdVirtualCache::default());
    static REST_HOOK_REGISTERED: Cell<bool> = const { Cell::new(false) };
}

fn ensure_rest_hook() {
    REST_HOOK_REGISTERED.with(|done| {
        if !done.get() {
            done.set(true);
            rune::register_thread_rest_hook(rest_markdown_cache);
        }
    });
}

fn rest_markdown_cache() {
    MD_VIRTUAL_CACHE
        .try_with(|cell| {
            if let Ok(mut cache) = cell.try_borrow_mut() {
                cache.rest_trim();
            }
        })
        .ok();
}

pub(super) enum PreparedDoc {
    Eager(DocPlan),
    Virtual(VirtualSlot),
}

/// Resolves or builds the [`PreparedDoc`] for `(sid, path)` at `(keys_rev, doc_rev)`.
/// Small documents (`< MIN_VIRTUAL_BLOCKS`) never insert into `MD_VIRTUAL_CACHE` (`0` cache bytes).
pub(super) fn prepare_doc(
    sid: &str,
    path: &str,
    keys_rev: u64,
    doc_rev: u64,
    body_rest: usize,
    body: &Cow<'_, str>,
) -> PreparedDoc {
    let key = (sid.to_owned(), path.to_owned());
    let hit = MD_VIRTUAL_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        let tick = cache.touch_tick();
        if let Some(entry) = cache.map.get_mut(&key) {
            if entry.doc.keys_rev == keys_rev
                && entry.doc.doc_rev == doc_rev
                && entry.doc.body_len == body.len()
            {
                entry.last_used = tick;
                return Some(entry.handle());
            }
            cache.map.remove(&key);
            cache.recompute_total();
            cache.shrink_slack();
        }
        None
    });
    if let Some(slot) = hit {
        return PreparedDoc::Virtual(slot);
    }

    match build_plan(sid, path, keys_rev, doc_rev, body_rest, body) {
        plan @ DocPlan::Eager(_) => PreparedDoc::Eager(plan),
        DocPlan::Virtual(vdoc) => {
            ensure_rest_hook();
            MD_VIRTUAL_CACHE.with(|cell| {
                let mut cache = cell.borrow_mut();
                let tick = cache.touch_tick();
                let mut entry = CachedDoc::new(vdoc);
                entry.last_used = tick;
                let handle = entry.handle();
                cache.map.insert(key, entry);
                cache.enforce_active_budget(Some((sid, path)));
                PreparedDoc::Virtual(handle)
            })
        }
    }
}

/// Peeks a currently cached [`VirtualSlot`] for `(sid, path)` matching `(keys_rev, doc_rev)`, or
/// builds and caches one on demand if the document qualifies for virtualization.
pub(super) fn resolve_plan_for_nav(
    sid: &str,
    path: &str,
    keys_rev: u64,
    doc_rev: u64,
    body_rest: usize,
    body: &Cow<'_, str>,
) -> PreparedDoc {
    prepare_doc(sid, path, keys_rev, doc_rev, body_rest, body)
}

/// Evicts a specific cached virtual slot by `slot_id` (invoked on `MdView::clear_find` and `Drop`).
pub(super) fn evict_slot_id(slot_id: NonZeroU64) {
    MD_VIRTUAL_CACHE
        .try_with(|cell| {
            if let Ok(mut cache) = cell.try_borrow_mut() {
                let before = cache.map.len();
                cache.map.retain(|_, entry| entry.slot_id != slot_id);
                if cache.map.len() < before {
                    cache.recompute_total();
                    cache.shrink_slack();
                }
            }
        })
        .ok();
}

/// Evicts any cached virtual slot for `(sid, path)` (for example when toggling Preview -> Source).
pub(super) fn evict_doc(sid: &str, path: &str) {
    MD_VIRTUAL_CACHE
        .try_with(|cell| {
            if let Ok(mut cache) = cell.try_borrow_mut() {
                let key = (sid.to_owned(), path.to_owned());
                if cache.map.remove(&key).is_some() {
                    cache.recompute_total();
                    cache.shrink_slack();
                }
            }
        })
        .ok();
}

/// Approximate heap bytes currently held in `MD_VIRTUAL_CACHE` on this thread.
pub(super) fn tls_estimated_bytes() -> usize {
    MD_VIRTUAL_CACHE
        .try_with(|cell| cell.try_borrow().map_or(0, |c| c.estimated_bytes()))
        .unwrap_or(0)
}
