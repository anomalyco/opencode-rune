//! Pictures for markdown in replies, as Desktop reads them: an image's file through the server
//! (`readLocalImage`: a relative path in the session's directory, an absolute one in its own, a
//! machine's file, `lnx:/home/user/a.png`, by its machine path with no directory),
//! a web image and an external link's favicon (`markdown.tsx`'s `markExternalLinkFavicons`)
//! from the web. Each is fetched on a bounded worker pool, retried with backoff (`1 s`, `3 s`,
//! `10 s`) plus click-to-retry and lightbox-open retry, and decoded by Rune's image cache.

mod frame;
mod slot;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::OnceLock;

use rune::{Image, ImageCache, Pixels, Tx, WakeKey, Waker};

use super::FullLoad;
use super::budget::{
    self, GLOBAL_MD_BYTES_BUDGET, GLOBAL_MD_PIXEL_BUDGET, GLOBAL_MD_REST_BYTES_BUDGET,
    GLOBAL_MD_REST_PIXEL_BUDGET, PeerScope, Residency,
};
use super::cache::{
    FAVICON_MAX_PT, MAX_META_ENTRIES, MD_MAX_PT, dimensions, display_scale, load_thumb,
    md_effective_pt, scaled_weight, shrink_map,
};

pub use frame::{MD_STAGE_H, markdown_pictures};

use frame::MdInlineState;
use slot::{
    Landed, RetryDeadline, Slot, SlotEffects, SlotEvent, SlotKind, Source, encode, favicon_host,
    image_source, slot_totals, source_mime, step_slot, trim_slots,
};

/// Maximum decoded CPU pixel bytes kept in `MdStore` (recent-frame images are always pinned).
pub(super) const MD_PIXEL_BUDGET: usize = 16 << 20;
/// Tighter decoded pixel budget kept when resting (recent-frame images remain pinned).
const MD_REST_PIXEL_BUDGET: usize = 8 << 20;
/// Maximum encoded bytes kept in `MdStore` across `Decoding` and `Held` slots while active.
pub(super) const MD_BYTES_BUDGET: usize = 24 << 20;
/// Tighter encoded bytes kept in `MdStore` at idle rest and on 0-tab/parked servers.
const MD_REST_BYTES_BUDGET: usize = 6 << 20;
/// Maximum simultaneous markdown image fetch+decode worker tasks (bounds peak RAM).
const MAX_READERS: usize = 4;
const MD_RETRY_WAKE_BASE: u64 = 0x6d64_5f72_6574_7279;
const PENDING_FETCH: u8 = 1 << 0;
const PENDING_DECODE: u8 = 1 << 1;

/// Reads a file through the server: `(directory, path)` to its bytes.
pub type FileFetch = Arc<dyn Fn(&str, &str) -> Result<Vec<u8>, String> + Send + Sync>;
/// Fetches a URL from the web.
pub type WebFetch = Arc<dyn Fn(&str) -> Result<Vec<u8>, String> + Send + Sync>;

/// Where a site's favicon stands (`site-icon.tsx`'s `loading | loaded | failed`).
pub enum SiteIcon {
    Loading,
    Loaded(Pixels),
    Failed,
}

#[derive(Clone)]
struct Fetches {
    files: FileFetch,
    web: WebFetch,
}

type ReadWork = (Source, u64, f32, f32);
type ReadPool = Arc<Mutex<(VecDeque<ReadWork>, usize)>>;
type FetchedEntry = (Source, u64, Result<Landed, String>);

enum Enqueue {
    Unready,
    Queued,
    Failed,
}

enum Fetcher {
    Unset { waker: Option<Waker>, fetch: Option<Fetches> },
    Ready { waker: Waker, fetch: Fetches },
    Running { waker: Waker, fetch: Fetches, pool: ReadPool },
}

impl Default for Fetcher {
    fn default() -> Self { Self::Unset { waker: None, fetch: None } }
}

enum FetcherEvent {
    Waker(Waker),
    Fetch(Fetches),
    Start(ReadPool),
}

fn step_fetcher(state: Fetcher, event: FetcherEvent) -> Fetcher {
    use Fetcher::{Ready, Running, Unset};
    let ready = |waker: Option<Waker>, fetch: Option<Fetches>| match (waker, fetch) {
        (Some(waker), Some(fetch)) => Ready { waker, fetch },
        (waker, fetch) => Unset { waker, fetch },
    };
    match (state, event) {
        (Unset { fetch, .. }, FetcherEvent::Waker(waker)) => ready(Some(waker), fetch),
        (Ready { fetch, .. } | Running { fetch, .. }, FetcherEvent::Waker(waker)) => Ready { waker, fetch },
        (Unset { waker, .. }, FetcherEvent::Fetch(fetch)) => ready(waker, Some(fetch)),
        (Ready { waker, .. } | Running { waker, .. }, FetcherEvent::Fetch(fetch)) => Ready { waker, fetch },
        (Ready { waker, fetch }, FetcherEvent::Start(pool)) => Running { waker, fetch, pool },
        (state, FetcherEvent::Start(_)) => state,
    }
}

/// The pictures markdown in replies shows, shared by every reply's view (`Rc`, so a view's
/// closures can hold it).
pub struct MdStore {
    id: u64,
    residency: Cell<Residency>,
    last_active: Cell<u64>,
    next_attempt: Cell<u64>,
    waiting: Cell<usize>,
    wake_armed: Cell<bool>,
    fetcher: RefCell<Fetcher>,
    cache: RefCell<Option<Arc<ImageCache>>>,
    #[cfg(target_arch = "wasm32")]
    stand_in: RefCell<Option<Image>>,
    frame: Cell<u64>,
    slots: RefCell<HashMap<Source, Slot>>,
    sizes: RefCell<HashMap<Source, [u32; 2]>>,
    fetched: Arc<Mutex<Vec<FetchedEntry>>>,
    pending: Arc<AtomicU8>,
    landed: Arc<AtomicBool>,
    version: Arc<AtomicU64>,
}

impl Default for MdStore {
    fn default() -> Self {
        Self {
            id: budget::next_store_id(),
            residency: Cell::new(Residency::Active),
            last_active: Cell::new(0),
            next_attempt: Cell::new(0),
            waiting: Cell::new(0),
            wake_armed: Cell::new(false),
            fetcher: RefCell::default(),
            cache: RefCell::default(),
            #[cfg(target_arch = "wasm32")]
            stand_in: RefCell::default(),
            frame: Cell::new(0),
            slots: RefCell::default(),
            sizes: RefCell::default(),
            fetched: Arc::default(),
            pending: Arc::default(),
            landed: Arc::default(),
            version: Arc::default(),
        }
    }
}

impl MdStore {
    fn issue_attempt(&self) -> u64 {
        let next = self.next_attempt.get().wrapping_add(1).max(1);
        self.next_attempt.set(next);
        next
    }

    fn wake_key(&self) -> WakeKey { WakeKey::new(MD_RETRY_WAKE_BASE ^ self.id) }

    fn disarm_wake(&self, tx: &mut Tx) {
        if self.wake_armed.replace(false) {
            tx.wake_at_key(self.wake_key(), f64::INFINITY);
        }
    }

    pub fn set_waker(&self, waker: Waker) {
        self.send(FetcherEvent::Waker(waker));
        self.changed();
    }

    pub fn set_fetch(&self, files: FileFetch, web: WebFetch) {
        self.send(FetcherEvent::Fetch(Fetches { files, web }));
        let mut slots = self.slots.borrow_mut();
        // Drop failed, waiting, and in-flight slots from retired workers so the next render
        // issues a fresh `attempt` against the new fetches (`Media::set_fetch`, `cache.rs`).
        slots.retain(|_, slot| matches!(slot, Slot::Decoding { .. } | Slot::Held { .. }));
        shrink_map(&mut slots, 0);
        drop(slots);
        self.waiting.set(0);
        self.changed();
    }

    fn changed(&self) {
        self.version.fetch_add(1, Ordering::AcqRel);
        self.landed.store(true, Ordering::Release);
    }

    fn send(&self, event: FetcherEvent) {
        let mut fetcher = self.fetcher.borrow_mut();
        *fetcher = step_fetcher(std::mem::take(&mut *fetcher), event);
    }

    pub fn version(&self) -> u64 { self.version.load(Ordering::Acquire) }
    pub fn poll(&self) -> bool { self.landed.swap(false, Ordering::AcqRel) }

    fn sync_waiting_count(&self) {
        if let Ok(slots) = self.slots.try_borrow() {
            self.waiting.set(slots.values().filter(|s| matches!(s, Slot::Waiting { .. })).count());
        }
    }

    fn record_size(&self, source: &Source, size: Option<[u32; 2]>) {
        let Some([nw, nh]) = size.filter(|&[w, h]| w > 0 && h > 0) else { return };
        if self.sizes.try_borrow().is_ok_and(|s| s.get(source) == Some(&[nw, nh])) {
            return;
        }
        let Ok(mut sizes) = self.sizes.try_borrow_mut() else { return };
        if let Some(cur) = sizes.get_mut(source) {
            *cur = [nw, nh];
            return;
        }
        if sizes.len() >= MAX_META_ENTRIES {
            sizes.clear();
            sizes.shrink_to_fit();
        }
        sizes.insert(source.clone(), [nw, nh]);
    }

    fn known_size(&self, source: &Source) -> Option<[u32; 2]> {
        let from_slot = match self.slots.borrow().get(source) {
            Some(Slot::Decoding { size, image, .. }) => (*size).or_else(|| image.size()),
            Some(Slot::Held { size, .. }) => *size,
            _ => None,
        }
        .filter(|&[w, h]| w > 0 && h > 0);
        if let Some(sz) = from_slot {
            self.record_size(source, Some(sz));
            return Some(sz);
        }
        self.sizes.borrow().get(source).copied()
    }

    /// Advances automatic `1 s` / `3 s` / `10 s` retry deadlines on Rune's monotonic `f64` clock.
    pub(super) fn poll_retries(&self, now: f64, tx: &mut Tx) -> bool {
        if self.pending.load(Ordering::Acquire) == 0 && self.waiting.get() == 0 {
            self.disarm_wake(tx);
            return false;
        }
        let mut any_changed = self.land_and_check_decodes();
        if self.waiting.get() == 0 {
            self.disarm_wake(tx);
            if any_changed { self.changed(); }
            return any_changed;
        }
        let base = if now.is_finite() { now.max(0.0) } else { 0.0 };
        let mut earliest_due = f64::INFINITY;
        let mut to_enqueue: Vec<(Source, u64)> = Vec::new();
        if let Ok(mut slots) = self.slots.try_borrow_mut() {
            for (source, slot) in slots.iter_mut() {
                let next_attempt = match slot {
                    Slot::Waiting { wait: RetryDeadline::DueAt(due), .. } if base + 1e-6 >= *due => {
                        Some(self.issue_attempt())
                    }
                    Slot::Waiting { .. } => None,
                    _ => continue,
                };
                let fx = step_slot(slot, SlotEvent::ClockTick { now: base, next_attempt });
                if let Some(due) = fx.wake_at { earliest_due = earliest_due.min(due); }
                if let Some(attempt) = fx.enqueue { to_enqueue.push((source.clone(), attempt)); }
                any_changed |= fx.changed;
            }
        }
        for (source, attempt) in to_enqueue {
            self.dispatch_inline_enqueue(source, attempt, MD_MAX_PT);
        }
        if earliest_due.is_finite() {
            tx.wake_at_key(self.wake_key(), earliest_due);
            self.wake_armed.set(true);
        } else {
            self.disarm_wake(tx);
        }
        self.sync_waiting_count();
        if any_changed { self.changed(); }
        any_changed
    }

    pub fn retry_image(&self, directory: Option<&str>, src: &str) -> bool {
        image_source(directory, src).is_some_and(|source| self.retry_source(source))
    }

    fn retry_source(&self, source: Source) -> bool {
        let (to_enqueue, changed) = {
            let Ok(mut slots) = self.slots.try_borrow_mut() else { return false };
            let Some(slot) = slots.get_mut(&source) else { return false };
            slot.promote_to_image();
            let fx = step_slot(slot, SlotEvent::RetryTriggered { next_attempt: self.issue_attempt() });
            (fx.enqueue, fx.changed)
        };
        if let Some(attempt) = to_enqueue {
            self.dispatch_inline_enqueue(source, attempt, MD_MAX_PT);
        }
        self.sync_waiting_count();
        if changed { self.changed(); }
        changed
    }

    fn dispatch_inline_enqueue(&self, source: Source, attempt: u64, max_pt: f32) {
        match self.enqueue(source.clone(), attempt, max_pt, display_scale()) {
            Enqueue::Queued => {}
            Enqueue::Unready => {
                if let Ok(mut slots) = self.slots.try_borrow_mut() { slots.remove(&source); }
            }
            Enqueue::Failed => {
                let (now, cur_frame) = (self.next_tick(), self.protect_frame().unwrap_or(0));
                let mut needs_wake = false;
                if let Ok(mut slots) = self.slots.try_borrow_mut() {
                    let slot = slots.entry(source).or_insert(Slot::Loading { kind: SlotKind::Image, attempt });
                    let err = Err("Image reader stopped".into());
                    needs_wake = step_slot(slot, SlotEvent::ReadLanded { attempt, result: err, now_tick: now, cur_frame }).wake_at.is_some();
                }
                self.sync_waiting_count();
                if needs_wake { self.landed.store(true, Ordering::Release); }
            }
        }
    }

    pub(super) fn id(&self) -> u64 { self.id }
    pub(super) fn last_active(&self) -> u64 { self.last_active.get() }
    pub(super) fn set_residency(&self, residency: Residency) { self.residency.set(residency); }

    fn protect_frame(&self) -> Option<u64> {
        (self.residency.get() == Residency::Active && self.frame.get() > 0).then(|| self.frame.get())
    }

    fn next_tick(&self) -> u64 {
        let t = budget::next_tick();
        if self.residency.get() == Residency::Active { self.last_active.set(t); }
        t
    }

    pub(super) fn begin_frame(&self) {
        self.residency.set(Residency::Active);
        self.frame.set(self.frame.get().wrapping_add(1).max(1));
        self.last_active.set(budget::next_tick());
    }

    fn stand_in(&self) -> Option<Image> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            static STAND_IN: OnceLock<Image> = OnceLock::new();
            Some(STAND_IN.get_or_init(|| ImageCache::new(Arc::new(|| {})).rgba(1, 1, vec![0u8; 4])).clone())
        }
        #[cfg(target_arch = "wasm32")]
        {
            if self.stand_in.borrow().is_none() {
                let img = self.cache()?.rgba(1, 1, vec![0u8; 4]);
                *self.stand_in.borrow_mut() = Some(img);
            }
            self.stand_in.borrow().clone()
        }
    }

    pub(super) fn is_loadable(&self, directory: Option<&str>, src: &str) -> bool {
        image_source(directory, src).is_some()
    }

    pub fn image(&self, directory: Option<&str>, src: &str) -> Option<Image> {
        self.get(image_source(directory, src)?, SlotKind::Image, MD_MAX_PT)
            .filter(|img| img.is_ready() && img.error().is_none())
    }

    pub(super) fn inline_picture(&self, directory: Option<&str>, src: &str) -> Option<Image> {
        match self.get(image_source(directory, src)?, SlotKind::Image, MD_MAX_PT) {
            Some(img) if img.is_ready() && img.error().is_none() => Some(img),
            _ => self.stand_in(),
        }
    }

    fn inline_state(&self, directory: Option<&str>, src: &str) -> MdInlineState {
        let Some(source) = image_source(directory, src) else { return MdInlineState::Loading { size: None } };
        let _ = self.land_and_check_decodes();
        let size = self.known_size(&source);
        match self.slots.borrow().get(&source) {
            Some(Slot::Decoding { image, .. }) if image.error().is_some() => MdInlineState::Broken { size },
            Some(Slot::Decoding { image, live, .. }) if image.is_ready() => {
                MdInlineState::Ready { image: image.clone(), size, live: Some(live.clone()) }
            }
            Some(Slot::Decoding { .. } | Slot::Loading { .. } | Slot::Held { .. }) | None => MdInlineState::Loading { size },
            Some(_) => MdInlineState::Broken { size },
        }
    }

    pub(super) fn open_full_load(&self, directory: Option<&str>, src: &str) -> FullLoad {
        let _ = self.land_and_check_decodes();
        if let Some(bytes) = self.bytes(directory, src) {
            return self.cache().map_or(FullLoad::Unavailable, |c| FullLoad::Image(c.load(bytes)));
        }
        let Some(source) = image_source(directory, src) else { return FullLoad::Unavailable };
        let retry = match self.slots.borrow().get(&source) {
            Some(Slot::Loading { .. } | Slot::Retrying { .. }) => return FullLoad::Fetching,
            Some(Slot::Waiting { .. } | Slot::Failed { .. }) => true,
            _ => false,
        };
        if retry { let _ = self.retry_source(source); } else { let _ = self.get(source, SlotKind::Image, MD_MAX_PT); }
        self.poll_full_load(directory, src)
    }

    pub(super) fn poll_full_load(&self, directory: Option<&str>, src: &str) -> FullLoad {
        let _ = self.land_and_check_decodes();
        if let Some(bytes) = self.bytes(directory, src) {
            return self.cache().map_or(FullLoad::Unavailable, |c| FullLoad::Image(c.load(bytes)));
        }
        let Some(source) = image_source(directory, src) else { return FullLoad::Unavailable };
        match self.slots.borrow().get(&source) {
            Some(Slot::Loading { .. } | Slot::Retrying { .. }) => FullLoad::Fetching,
            _ => FullLoad::Unavailable,
        }
    }

    pub(super) fn natural_size(&self, directory: Option<&str>, src: &str) -> Option<[u32; 2]> {
        self.known_size(&image_source(directory, src)?)
    }

    pub fn bytes(&self, directory: Option<&str>, src: &str) -> Option<Arc<[u8]>> {
        match self.slots.borrow().get(&image_source(directory, src)?)? {
            Slot::Decoding { image, bytes, .. } if image.error().is_none() => Some(bytes.clone()),
            Slot::Held { bytes, .. } => Some(bytes.clone()),
            _ => None,
        }
    }

    pub fn favicon(&self, url: &str) -> Option<Pixels> {
        let host = favicon_host(url)?;
        let url = format!("https://www.google.com/s2/favicons?domain={}&sz=32", encode(&host));
        let image = self.get(Source::Web(url), SlotKind::Favicon, FAVICON_MAX_PT)?;
        (image.is_ready() && image.error().is_none() && image.size().is_some_and(|[w, _]| w > 0)).then(|| image.pixels().clone())
    }

    pub fn site_icon(&self, host: &str) -> SiteIcon {
        let source = Source::Web(format!("https://{host}/favicon.ico"));
        let image = self.get(source.clone(), SlotKind::Favicon, FAVICON_MAX_PT);
        if matches!(self.slots.borrow().get(&source), Some(Slot::Failed { .. })) {
            return SiteIcon::Failed;
        }
        match image {
            Some(image) if image.is_ready() => match (image.error(), image.size()) {
                (None, Some([w, h])) if w > 0 && h > 0 => SiteIcon::Loaded(image.pixels().clone()),
                _ => SiteIcon::Failed,
            },
            _ => SiteIcon::Loading,
        }
    }

    fn get(&self, source: Source, kind: SlotKind, max_pt: f32) -> Option<Image> {
        let _ = self.land_and_check_decodes();
        let (now, cur_frame) = (self.next_tick(), self.protect_frame().unwrap_or(0));
        let held = match self.slots.borrow_mut().get_mut(&source) {
            Some(slot) => {
                if kind == SlotKind::Image { slot.promote_to_image(); }
                match slot {
                    Slot::Decoding { image, size, last_used, last_frame, .. } if image.error().is_none() => {
                        *last_used = now;
                        *last_frame = cur_frame;
                        let sz = (*size).or_else(|| image.size());
                        if size.is_none() && sz.is_some() { *size = sz; }
                        let (cloned, known) = (image.clone(), *size);
                        self.record_size(&source, known);
                        return Some(cloned);
                    }
                    Slot::Held { bytes, size, live, .. } => Some((bytes.clone(), *size, live.clone())),
                    _ => return None,
                }
            }
            None => None,
        };
        if let Some((bytes, size, live)) = held {
            let size = size.or_else(|| self.sizes.borrow().get(&source).copied());
            let (scale, eff_pt) = (display_scale(), md_effective_pt(size, max_pt));
            let cache = self.cache()?;
            let (image, max_px) = load_thumb(&cache, bytes.clone(), source_mime(&source), size, eff_pt, scale);
            let weight = scaled_weight(size, max_px);
            if image.error().is_some() { self.pending.fetch_or(PENDING_DECODE, Ordering::Release); }
            self.slots.borrow_mut().insert(
                source.clone(),
                Slot::Decoding { kind, failures: 0, image: image.clone(), bytes, size, weight, last_used: now, last_frame: cur_frame, live },
            );
            self.trim_with_global(MD_PIXEL_BUDGET, MD_BYTES_BUDGET, Some(&source), GLOBAL_MD_PIXEL_BUDGET, GLOBAL_MD_BYTES_BUDGET, true, PeerScope::ParkedThenActive);
            return Some(image);
        }
        let attempt = self.issue_attempt();
        self.slots.borrow_mut().insert(source.clone(), Slot::Loading { kind, attempt });
        self.dispatch_inline_enqueue(source, attempt, max_pt);
        None
    }

    fn land_and_check_decodes(&self) -> bool {
        let landed = self.land_no_trim();
        if let Some(last) = &landed {
            self.trim_with_global(MD_PIXEL_BUDGET, MD_BYTES_BUDGET, Some(last), GLOBAL_MD_PIXEL_BUDGET, GLOBAL_MD_BYTES_BUDGET, true, PeerScope::ParkedThenActive);
        }
        let mut changed = landed.is_some();
        if self.pending.load(Ordering::Acquire) & PENDING_DECODE != 0
            && let Ok(mut slots) = self.slots.try_borrow_mut()
        {
            self.pending.fetch_and(!PENDING_DECODE, Ordering::AcqRel);
            let mut broken: Vec<Source> = Vec::new();
            for (src, slot) in slots.iter_mut() {
                if let Slot::Decoding { image, size, .. } = slot {
                    if image.error().is_some() {
                        broken.push(src.clone());
                    } else if size.is_none()
                        && let Some(sz) = image.size().filter(|&[w, h]| w > 0 && h > 0)
                    {
                        *size = Some(sz);
                        self.record_size(src, Some(sz));
                    }
                }
            }
            for source in broken {
                if let Some(slot) = slots.get_mut(&source) {
                    changed |= step_slot(slot, SlotEvent::DecodeFailed).changed;
                }
            }
        }
        if changed { self.sync_waiting_count(); }
        changed
    }

    fn land_no_trim(&self) -> Option<Source> {
        if self.pending.load(Ordering::Acquire) & PENDING_FETCH == 0 { return None; }
        let Ok(mut slots) = self.slots.try_borrow_mut() else { return None };
        self.pending.fetch_and(!PENDING_FETCH, Ordering::AcqRel);
        let completed = std::mem::take(&mut *self.fetched.lock().unwrap_or_else(|e| e.into_inner()));
        if completed.is_empty() { return None; }
        let (now, cur_frame) = (self.next_tick(), self.protect_frame().unwrap_or(0));
        let mut last = None;
        for (source, attempt, result) in completed {
            let discovered = result.as_ref().ok().and_then(|l| l.size.or_else(|| l.image.size()));
            if let Some(slot) = slots.get_mut(&source) {
                let fx: SlotEffects = step_slot(slot, SlotEvent::ReadLanded { attempt, result, now_tick: now, cur_frame });
                if fx.changed {
                    self.record_size(&source, discovered);
                    last = Some(source);
                }
            }
        }
        drop(slots);
        self.sync_waiting_count();
        last
    }

    fn cache(&self) -> Option<Arc<ImageCache>> {
        if self.cache.borrow().is_none() {
            let waker = match &*self.fetcher.borrow() {
                Fetcher::Unset { waker, .. } => waker.clone()?,
                Fetcher::Ready { waker, .. } | Fetcher::Running { waker, .. } => waker.clone(),
            };
            let (pending, landed, version) = (self.pending.clone(), self.landed.clone(), self.version.clone());
            *self.cache.borrow_mut() = Some(Arc::new(ImageCache::new(Arc::new(move || {
                pending.fetch_or(PENDING_DECODE, Ordering::Release);
                version.fetch_add(1, Ordering::AcqRel);
                landed.store(true, Ordering::Release);
                waker();
            }))));
        }
        self.cache.borrow().clone()
    }

    fn enqueue(&self, source: Source, attempt: u64, max_pt: f32, scale: f32) -> Enqueue {
        let state = match &*self.fetcher.borrow() {
            Fetcher::Running { fetch, waker, pool } => Some((fetch.clone(), waker.clone(), Some(pool.clone()))),
            Fetcher::Ready { fetch, waker } => Some((fetch.clone(), waker.clone(), None)),
            Fetcher::Unset { .. } => None,
        };
        let Some((fetch, waker, existing)) = state else { return Enqueue::Unready };
        let pool = existing.unwrap_or_else(|| {
            let pool = Arc::new(Mutex::new((VecDeque::new(), 0usize)));
            self.send(FetcherEvent::Start(pool.clone()));
            pool
        });
        struct ActiveGuard { pool: ReadPool, armed: bool }
        impl Drop for ActiveGuard {
            fn drop(&mut self) {
                if self.armed {
                    let mut g = self.pool.lock().unwrap_or_else(|e| e.into_inner());
                    g.1 = g.1.saturating_sub(1);
                }
            }
        }
        let Some(cache) = self.cache() else { return Enqueue::Unready };
        let mut p = pool.lock().unwrap_or_else(|e| e.into_inner());
        p.0.push_back((source, attempt, max_pt, scale));
        if p.1 >= MAX_READERS { return Enqueue::Queued; }
        p.1 += 1;
        drop(p);
        let (fetched, pending, landed, version) = (self.fetched.clone(), self.pending.clone(), self.landed.clone(), self.version.clone());
        let pool_w = pool.clone();
        if rune::task::spawn("markdown-media-read", move || {
            let mut active = ActiveGuard { pool: pool_w.clone(), armed: true };
            loop {
                let next = {
                    let mut guard = pool_w.lock().unwrap_or_else(|e| e.into_inner());
                    match guard.0.pop_front() {
                        Some(item) => item,
                        None => {
                            guard.1 = guard.1.saturating_sub(1);
                            active.armed = false;
                            return;
                        }
                    }
                };
                let (source, attempt, max_pt, scale) = next;
                let raw = match &source {
                    Source::File { directory, path } => (fetch.files)(directory, path),
                    Source::Web(url) => (fetch.web)(url),
                };
                let result = raw.map(|bytes| {
                    let bytes: Arc<[u8]> = bytes.into();
                    let size = dimensions(&bytes);
                    let (image, max_px) = load_thumb(&cache, bytes.clone(), source_mime(&source), size, md_effective_pt(size, max_pt), scale);
                    Landed { image, bytes, size, weight: scaled_weight(size, max_px) }
                });
                fetched.lock().unwrap_or_else(|e| e.into_inner()).push((source, attempt, result));
                pending.fetch_or(PENDING_FETCH, Ordering::Release);
                version.fetch_add(1, Ordering::AcqRel);
                landed.store(true, Ordering::Release);
                waker();
            }
        })
        .is_ok()
        {
            return Enqueue::Queued;
        }
        let mut p = pool.lock().unwrap_or_else(|e| e.into_inner());
        p.1 = p.1.saturating_sub(1);
        if p.1 == 0 {
            if let Some(pos) = p.0.iter().rposition(|(_, a, _, _)| *a == attempt) {
                p.0.remove(pos);
            }
            Enqueue::Failed
        } else {
            Enqueue::Queued
        }
    }

    /// Drops all decoded CPU pixels, keeping encoded bytes within `MD_REST_BYTES_BUDGET`.
    pub fn rest(&self) {
        let _ = self.land_no_trim();
        for (source, slot) in self.slots.borrow_mut().iter_mut() {
            if let Slot::Decoding { kind, image, bytes, size, last_used, live, .. } = slot
                && image.error().is_none()
            {
                let sz = (*size).or_else(|| image.size());
                self.record_size(source, sz);
                *slot = Slot::Held { kind: *kind, bytes: bytes.clone(), size: sz, last_used: *last_used, live: live.clone() };
            }
        }
        self.trim_with_global(0, MD_REST_BYTES_BUDGET, None, GLOBAL_MD_REST_PIXEL_BUDGET, GLOBAL_MD_REST_BYTES_BUDGET, false, PeerScope::ParkedOnly);
        shrink_map(&mut self.slots.borrow_mut(), 0);
        shrink_map(&mut self.sizes.borrow_mut(), 0);
    }

    pub(super) fn trim_rest(&self, pin: Option<(Option<&str>, &str)>) {
        let pin_src = pin.and_then(|(dir, src)| image_source(dir, src));
        self.trim_with_global(MD_REST_PIXEL_BUDGET, MD_REST_BYTES_BUDGET, pin_src.as_ref(), GLOBAL_MD_REST_PIXEL_BUDGET, GLOBAL_MD_REST_BYTES_BUDGET, true, PeerScope::ParkedOnly);
    }

    pub(super) fn trim(&self, pixel_budget: usize, bytes_budget: usize, global_pixel_budget: usize, pin: Option<(Option<&str>, &str)>, pixel_scope: PeerScope) {
        let pin_src = pin.and_then(|(dir, src)| image_source(dir, src));
        self.trim_with_global(pixel_budget, bytes_budget, pin_src.as_ref(), global_pixel_budget, GLOBAL_MD_BYTES_BUDGET, true, pixel_scope);
    }

    pub(super) fn measure_bytes(&self) -> (usize, usize) {
        self.slots.try_borrow().map_or((0, 0), |slots| slot_totals(&slots))
    }

    pub(super) fn drain_and_measure(&self) -> (usize, usize) {
        let _ = self.land_no_trim();
        self.measure_bytes()
    }

    pub(super) fn evict_as_peer(&self, px_excess: usize, byte_excess: usize) -> (usize, usize) {
        let Ok(mut slots) = self.slots.try_borrow_mut() else { return (0, 0) };
        let parked = self.residency.get() == Residency::Parked;
        let (before_px, before_bytes) = slot_totals(&slots);
        let bytes_target = if parked { before_bytes.saturating_sub(byte_excess) } else { usize::MAX };
        let (after_px, after_bytes, dropped) = trim_slots(&mut slots, before_px.saturating_sub(px_excess), bytes_target, None, self.protect_frame(), if parked { 0 } else { 16 });
        if dropped && parked { self.version.fetch_add(1, Ordering::AcqRel); }
        (before_px.saturating_sub(after_px), before_bytes.saturating_sub(after_bytes))
    }

    #[allow(clippy::too_many_arguments)]
    fn trim_with_global(&self, pixel_budget: usize, bytes_budget: usize, pin: Option<&Source>, global_px: usize, global_bytes: usize, protect_frame: bool, pixel_scope: PeerScope) {
        let _ = self.land_no_trim();
        let parked = self.residency.get() == Residency::Parked;
        let cur_frame = protect_frame.then(|| self.protect_frame()).flatten();
        let floor = if parked { 0 } else { 16 };
        let (self_px, self_bytes, mut dropped) = trim_slots(&mut self.slots.borrow_mut(), pixel_budget, bytes_budget, pin, cur_frame, floor);
        let (px_ex, byte_ex) = budget::markdown_excess(self.id, self_px, self_bytes, global_px, global_bytes, pixel_scope);
        if px_ex > 0 || byte_ex > 0 {
            if parked {
                let (ap, ab, d2) = trim_slots(&mut self.slots.borrow_mut(), self_px.saturating_sub(px_ex), self_bytes.saturating_sub(byte_ex), pin, cur_frame, 0);
                dropped |= d2;
                let (rp, rb) = (px_ex.saturating_sub(self_px.saturating_sub(ap)), byte_ex.saturating_sub(self_bytes.saturating_sub(ab)));
                if rp > 0 || rb > 0 { let _ = budget::trim_peer_markdown(self.id, rp, rb, PeerScope::ParkedOnly); }
            } else {
                let (rp, rb) = budget::trim_peer_markdown(self.id, px_ex, byte_ex, pixel_scope);
                if rp > 0 || rb > 0 {
                    let (_, _, d2) = trim_slots(&mut self.slots.borrow_mut(), self_px.saturating_sub(rp), self_bytes.saturating_sub(rb), pin, cur_frame, floor);
                    dropped |= d2;
                }
            }
        }
        if dropped && parked { self.version.fetch_add(1, Ordering::AcqRel); }
    }
}

/// What a reply's markdown needs to show pictures: the store and the session's directory.
#[derive(Clone)]
pub struct MdMedia {
    pub store: Rc<MdStore>,
    pub directory: Option<Rc<str>>,
    pub viewing: Option<String>,
    pub flight: rune::Spring,
    pub message: Option<Rc<str>>,
    pub scope: Option<Rc<str>>,
}
