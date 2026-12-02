//! Pictures for markdown in replies, as Desktop reads them: an image's file through the server
//! (`readLocalImage`: a relative path in the session's directory, an absolute one in its own),
//! a web image and an external link's favicon (`markdown.tsx`'s `markExternalLinkFavicons`)
//! from the web. Each is fetched on a bounded worker pool and decoded by Rune's image cache, and
//! local files revalidate cleanly via `If-None-Match` / `304 Not Modified` (matching official
//! `packages/server/src/handlers/fs.ts:124-137`) when invalidated by file edits, mutating tools,
//! shell runs, reconnects, or session reopen.

mod slot;
mod source;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rune::{Image, ImageCache, Pixels, Waker};

use super::cache::{FAVICON_MAX_PT, MD_MAX_PT, dimensions, display_scale, load_thumb, md_effective_pt, scaled_weight};
use slot::{DecodeTarget, FetchOutcome, HeldBytes, Landed, Picture, Slot, SlotEffect, SlotEvent, step_slot};
use source::{Source, clean_path, encode, favicon_host, image_source, source_in_directory, source_matches_file, source_mime};

/// Maximum decoded CPU pixel bytes kept in `MdStore`.
pub(super) const MD_PIXEL_BUDGET: usize = 32 << 20;
/// Tighter decoded pixel budget kept when resting (leaves room for active viewport markdown images).
pub(super) const MD_REST_PIXEL_BUDGET: usize = 24 << 20;
/// Maximum encoded bytes kept in `MdStore` across active and `Held` slots.
pub(super) const MD_BYTES_BUDGET: usize = 24 << 20;
/// Maximum simultaneous markdown image fetch+decode worker tasks (bounds peak RAM).
const MAX_READERS: usize = 4;

/// Reads a file through the server: `(directory, path)` to its bytes.
pub type FileFetch = Arc<dyn Fn(&str, &str) -> Result<Vec<u8>, String> + Send + Sync>;

/// Outcome of a conditional file fetch (`If-None-Match`).
pub enum FileFetchResult {
    /// File has not changed (`304 Not Modified`); keep the cached bytes and decoded pixels.
    NotModified { etag: Option<String> },
    /// Fresh bytes from the server (with optional `ETag` for future conditional revalidation).
    Modified { bytes: Vec<u8>, etag: Option<String> },
}

/// Conditional file read: `(directory, path, if_none_match)` to `FileFetchResult`.
pub type ConditionalFileFetch = Arc<dyn Fn(&str, &str, Option<&str>) -> Result<FileFetchResult, String> + Send + Sync>;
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
    files: ConditionalFileFetch,
    web: WebFetch,
}

struct ReadWork {
    source: Source,
    attempt: u64,
    etag: Option<String>,
    max_pt: f32,
    scale: f32,
}

type ReadPool = Arc<Mutex<(VecDeque<ReadWork>, usize)>>;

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
    fn default() -> Self {
        Fetcher::Unset { waker: None, fetch: None }
    }
}

enum FetcherEvent {
    Waker(Waker),
    Fetch(Fetches),
    Start(ReadPool),
}

fn step(state: Fetcher, event: FetcherEvent) -> Fetcher {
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

type FetchedEntry = (Source, u64, Result<FetchOutcome, String>);

/// The pictures markdown in replies shows, shared by every reply's view (`Rc`, so a view's
/// closures can hold it).
#[derive(Default)]
pub struct MdStore {
    fetcher: RefCell<Fetcher>,
    cache: RefCell<Option<Arc<ImageCache>>>,
    tick: Cell<u64>,
    frame: Cell<u64>,
    attempts: Cell<u64>,
    polled_version: Cell<u64>,
    slots: RefCell<HashMap<Source, Slot>>,
    fetched: Arc<Mutex<Vec<FetchedEntry>>>,
    landed: Arc<AtomicBool>,
    version: Arc<AtomicU64>,
}

impl MdStore {
    pub fn set_waker(&self, waker: Waker) {
        self.send(FetcherEvent::Waker(waker));
        self.changed();
    }

    pub fn set_fetch(&self, files: FileFetch, web: WebFetch) {
        let conditional: ConditionalFileFetch =
            Arc::new(move |dir, path, _etag| files(dir, path).map(|bytes| FileFetchResult::Modified { bytes, etag: None }));
        self.set_conditional_fetch(conditional, web);
    }

    /// Like [`Self::set_fetch`], but passes the cached `ETag` (`If-None-Match`) on revalidation
    /// so unchanged files return `304 Not Modified` without re-downloading bytes.
    pub fn set_conditional_fetch(&self, files: ConditionalFileFetch, web: WebFetch) {
        self.send(FetcherEvent::Fetch(Fetches { files, web }));
        self.slots.borrow_mut().retain(|_, slot| !matches!(slot, Slot::Failed(_)));
        if !self.invalidate_matching(|s| matches!(s, Source::File { .. }), true) {
            self.changed();
        }
    }

    /// Marks cached local markdown image(s) matching `path` stale and clears their `ETag` so a
    /// known write always fetches fresh bytes. Returns `true` when a visible rebuild is needed.
    pub fn invalidate_file(&self, directory: Option<&str>, path: &str) -> bool {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return false;
        }
        let target = clean_path(directory.unwrap_or(""), trimmed);
        self.invalidate_matching(|s| source_matches_file(s, &target), true)
    }

    /// Marks cached local markdown image(s) matching `path` stale while keeping their `ETag` so
    /// an unchanged image revalidates with `304 Not Modified` (used for read-only hints).
    pub fn revalidate_file(&self, directory: Option<&str>, path: &str) -> bool {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return false;
        }
        let target = clean_path(directory.unwrap_or(""), trimmed);
        self.invalidate_matching(|s| source_matches_file(s, &target), false)
    }

    /// Marks every cached local markdown image inside `directory` stale, preserving `ETag`s so
    /// unchanged files revalidate with `304 Not Modified`.
    pub fn invalidate_directory(&self, directory: &str) -> bool {
        let trimmed = directory.trim();
        if trimmed.is_empty() {
            return false;
        }
        let dir = clean_path(trimmed, "");
        self.invalidate_matching(|s| source_in_directory(s, &dir), false)
    }

    /// Marks every cached local markdown image stale (never web images or favicons), preserving
    /// `ETag`s so unchanged files revalidate with `304 Not Modified`.
    pub fn invalidate_all_files(&self) -> bool {
        self.invalidate_matching(|s| matches!(s, Source::File { .. }), false)
    }

    /// Total decoded `Image` handles currently retained across all slots (0 for `Held`, 1 for
    /// `Decoding`/`Stale`/`Reloading`, 2 for `Promoting`).
    pub fn decoded_pictures(&self) -> usize {
        self.slots.borrow().values().map(Slot::decoded_count).sum()
    }

    fn invalidate_matching(&self, predicate: impl Fn(&Source) -> bool, clear_etag: bool) -> bool {
        self.land();
        self.settle_ready();
        let keys: Vec<Source> = self.slots.borrow().keys().filter(|k| predicate(k)).cloned().collect();
        if keys.is_empty() {
            return false;
        }
        let scale = display_scale();
        let mut needs_redraw = false;
        let mut to_enqueue = Vec::new();
        {
            let mut slots = self.slots.borrow_mut();
            for key in keys {
                let Some(slot) = slots.remove(&key) else { continue };
                let next_attempt = self.next_attempt();
                let (next, effect) = step_slot(slot, SlotEvent::Invalidate { clear_etag, next_attempt });
                match effect {
                    SlotEffect::Changed => needs_redraw = true,
                    SlotEffect::RevalidateHeld { attempt, etag } => to_enqueue.push((key.clone(), attempt, etag)),
                    _ => {}
                }
                if let Some(next) = next {
                    slots.insert(key, next);
                }
            }
        }
        for (source, attempt, etag) in to_enqueue {
            if !matches!(self.enqueue(source.clone(), attempt, etag, MD_MAX_PT, scale), Enqueue::Queued) {
                let mut slots = self.slots.borrow_mut();
                if let Some(Slot::ReloadingHeld { held, .. }) = slots.remove(&source) {
                    slots.insert(source, Slot::StaleHeld(held));
                }
            }
        }
        if needs_redraw {
            self.changed();
            self.wake();
        }
        needs_redraw
    }

    fn wake(&self) {
        let waker = match &*self.fetcher.borrow() {
            Fetcher::Unset { waker, .. } => waker.clone(),
            Fetcher::Ready { waker, .. } | Fetcher::Running { waker, .. } => Some(waker.clone()),
        };
        if let Some(w) = waker {
            w();
        }
    }

    fn changed(&self) {
        self.version.fetch_add(1, Ordering::AcqRel);
        self.landed.store(true, Ordering::Release);
    }

    fn send(&self, event: FetcherEvent) {
        let mut fetcher = self.fetcher.borrow_mut();
        *fetcher = step(std::mem::take(&mut *fetcher), event);
    }

    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    /// Drains landed worker results, settles any ready `Promoting` slots (even off-screen), and
    /// returns `true` when a visible change occurred since the last poll.
    pub fn poll(&self) -> bool {
        let _ = self.landed.swap(false, Ordering::AcqRel);
        self.land();
        self.settle_ready();
        let v = self.version();
        let prev = self.polled_version.get();
        if v != prev {
            self.polled_version.set(v);
            true
        } else {
            false
        }
    }

    fn next_tick(&self) -> u64 {
        let t = self.tick.get().wrapping_add(1);
        self.tick.set(t);
        t
    }

    fn next_attempt(&self) -> u64 {
        let a = self.attempts.get().wrapping_add(1).max(1);
        self.attempts.set(a);
        a
    }

    pub(super) fn begin_frame(&self) {
        let next = self.frame.get().wrapping_add(1).max(1);
        self.frame.set(next);
    }

    pub fn image(&self, directory: Option<&str>, src: &str) -> Option<Image> {
        self.get(image_source(directory, src)?, MD_MAX_PT)
    }

    pub(super) fn image_full(&self, directory: Option<&str>, src: &str) -> Option<Image> {
        let bytes = self.bytes(directory, src)?;
        Some(self.cache()?.load(bytes))
    }

    pub(super) fn natural_size(&self, directory: Option<&str>, src: &str) -> Option<[u32; 2]> {
        self.land();
        self.slots.borrow().get(&image_source(directory, src)?)?.natural_size()
    }

    fn failure(&self, source: &Source) -> Option<String> {
        self.slots.borrow().get(source)?.failure()
    }

    pub(super) fn read_image(&self, directory: Option<&str>, src: &str) -> Result<Option<Image>, String> {
        let Some(source) = image_source(directory, src) else { return Ok(None) };
        let image = self.get(source.clone(), MD_MAX_PT);
        match self.failure(&source) {
            Some(reason) => Err(reason),
            None => Ok(image),
        }
    }

    pub fn bytes(&self, directory: Option<&str>, src: &str) -> Option<Arc<[u8]>> {
        self.land();
        self.slots.borrow().get(&image_source(directory, src)?)?.bytes()
    }

    pub fn favicon(&self, url: &str) -> Option<Pixels> {
        let host = favicon_host(url)?;
        let image = self.get(Source::Web(format!("https://www.google.com/s2/favicons?domain={}&sz=32", encode(&host))), FAVICON_MAX_PT)?;
        (image.is_ready() && image.error().is_none() && image.size().is_some_and(|[w, _]| w > 0)).then(|| image.pixels().clone())
    }

    pub fn site_icon(&self, host: &str) -> SiteIcon {
        let source = Source::Web(format!("https://{host}/favicon.ico"));
        let image = self.get(source.clone(), FAVICON_MAX_PT);
        if matches!(self.slots.borrow().get(&source), Some(Slot::Failed(_))) {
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

    fn decode_held(&self, source: &Source, held: HeldBytes, max_pt: f32, now: u64, cur_frame: u64) -> Option<Picture> {
        let cache = self.cache()?;
        let scale = display_scale();
        let eff_pt = md_effective_pt(held.size, max_pt);
        let (image, max_px) = load_thumb(&cache, held.bytes.clone(), source_mime(source), held.size, eff_pt, scale);
        let weight = scaled_weight(held.size, max_px);
        Some(Picture {
            image,
            bytes: held.bytes,
            size: held.size,
            etag: held.etag,
            weight,
            last_used: now,
            last_frame: cur_frame,
        })
    }

    fn get(&self, source: Source, max_pt: f32) -> Option<Image> {
        self.land();
        let now = self.next_tick();
        let cur_frame = self.frame.get();
        let existing = self.slots.borrow_mut().remove(&source);
        if let Some(slot) = existing {
            let attempt = self.next_attempt();
            let (next, effect) = step_slot(slot, SlotEvent::Access { now, cur_frame, next_attempt: attempt });
            match effect {
                SlotEffect::Show(image) => {
                    if let Some(next) = next {
                        self.slots.borrow_mut().insert(source, next);
                    }
                    return Some(image);
                }
                SlotEffect::ShowAndEnqueue { image, attempt, etag } => {
                    let next = match self.enqueue(source.clone(), attempt, etag, max_pt, display_scale()) {
                        Enqueue::Queued => next,
                        Enqueue::Unready | Enqueue::Failed => next.map(|s| match s {
                            Slot::Reloading { previous, .. } => Slot::Stale(previous),
                            other => other,
                        }),
                    };
                    if let Some(next) = next {
                        self.slots.borrow_mut().insert(source, next);
                    }
                    return Some(image);
                }
                SlotEffect::DecodeHeld { held, target } => {
                    let pic = self.decode_held(&source, held, max_pt, now, cur_frame)?;
                    let img = pic.image.clone();
                    let next_slot = match target {
                        DecodeTarget::Decoding => Slot::Decoding(pic),
                        DecodeTarget::Reloading(att) => Slot::Reloading { previous: pic, attempt: att },
                        DecodeTarget::ReloadingDirty(att) => Slot::ReloadingDirty { previous: pic, attempt: att },
                    };
                    self.slots.borrow_mut().insert(source.clone(), next_slot);
                    self.trim_pinned(MD_PIXEL_BUDGET, MD_BYTES_BUDGET, Some(&source));
                    return Some(img);
                }
                SlotEffect::DecodeHeldAndEnqueue { held, attempt } => {
                    let etag = held.etag.clone();
                    let pic = self.decode_held(&source, held, max_pt, now, cur_frame)?;
                    let img = pic.image.clone();
                    let next_slot = match self.enqueue(source.clone(), attempt, etag, max_pt, display_scale()) {
                        Enqueue::Queued => Slot::Reloading { previous: pic, attempt },
                        Enqueue::Unready | Enqueue::Failed => Slot::Stale(pic),
                    };
                    self.slots.borrow_mut().insert(source.clone(), next_slot);
                    self.trim_pinned(MD_PIXEL_BUDGET, MD_BYTES_BUDGET, Some(&source));
                    return Some(img);
                }
                SlotEffect::None | SlotEffect::Changed | SlotEffect::RevalidateHeld { .. } => {
                    if let Some(next) = next {
                        self.slots.borrow_mut().insert(source, next);
                    }
                    return None;
                }
            }
        }
        let attempt = self.next_attempt();
        match self.enqueue(source.clone(), attempt, None, max_pt, display_scale()) {
            Enqueue::Unready => {}
            Enqueue::Queued => {
                self.slots.borrow_mut().insert(source, Slot::Fetching { attempt });
            }
            Enqueue::Failed => {
                self.slots.borrow_mut().insert(source, Slot::Failed("Image reader stopped".into()));
            }
        }
        None
    }

    /// Promotes any `Promoting` slots whose new decode finished, freeing `previous` even when off-screen.
    fn settle_ready(&self) {
        let keys: Vec<Source> = self
            .slots
            .borrow()
            .iter()
            .filter(|(_, s)| matches!(s, Slot::Promoting { next, .. } if next.image.is_ready()))
            .map(|(k, _)| k.clone())
            .collect();
        if keys.is_empty() {
            return;
        }
        let mut changed = false;
        let mut slots = self.slots.borrow_mut();
        for key in keys {
            let Some(slot) = slots.remove(&key) else { continue };
            let (next, effect) = step_slot(slot, SlotEvent::Settle);
            if matches!(effect, SlotEffect::Changed) {
                changed = true;
            }
            if let Some(next) = next {
                slots.insert(key, next);
            }
        }
        drop(slots);
        if changed {
            self.changed();
        }
    }

    /// Drops all decoded CPU pixels, keeping encoded bytes and `ETag`s within `MD_BYTES_BUDGET`.
    pub fn rest(&self) {
        self.land();
        self.settle_ready();
        let keys: Vec<Source> = self.slots.borrow().keys().cloned().collect();
        {
            let mut slots = self.slots.borrow_mut();
            for key in keys {
                let Some(slot) = slots.remove(&key) else { continue };
                let (next, _) = step_slot(slot, SlotEvent::Rest);
                if let Some(next) = next {
                    slots.insert(key, next);
                }
            }
        }
        self.trim_pinned(0, MD_BYTES_BUDGET, None);
    }

    pub(super) fn trim(&self, pixel_budget: usize, bytes_budget: usize) {
        self.trim_pinned(pixel_budget, bytes_budget, None);
    }

    /// Enforces LRU budgets on decoded CPU pixels and retained encoded bytes, never evicting
    /// `pin` or entries touched in the current render frame.
    fn trim_pinned(&self, pixel_budget: usize, bytes_budget: usize, pin: Option<&Source>) {
        self.settle_ready();
        let mut slots = self.slots.borrow_mut();
        let mut pixels: usize = slots.values().map(Slot::pixel_weight).sum();
        let cur_frame = (self.frame.get() > 0).then(|| self.frame.get());
        while pixels > pixel_budget {
            let oldest = slots
                .iter()
                .filter(|(k, _)| pin != Some(*k))
                .filter_map(|(k, s)| s.evictable_pixels(cur_frame).map(|t| (k.clone(), t)))
                .min_by_key(|(_, t)| *t)
                .map(|(k, _)| k);
            let Some(k) = oldest else { break };
            match slots.remove(&k) {
                Some(Slot::Decoding(p)) => {
                    pixels = pixels.saturating_sub(p.pixel_weight());
                    slots.insert(k, Slot::Held(p.into_held()));
                }
                Some(Slot::Stale(p)) => {
                    pixels = pixels.saturating_sub(p.pixel_weight());
                    slots.insert(k, Slot::StaleHeld(p.into_held()));
                }
                Some(Slot::Promoting { previous, next }) => {
                    pixels = pixels.saturating_sub(previous.pixel_weight().saturating_add(next.pixel_weight()));
                    slots.insert(k, Slot::Held(next.into_held()));
                }
                Some(other) => {
                    slots.insert(k, other);
                    break;
                }
                None => break,
            }
        }
        let mut bytes_total: usize = slots.values().map(Slot::encoded_bytes).sum();
        while bytes_total > bytes_budget {
            let oldest = slots
                .iter()
                .filter(|(k, _)| pin != Some(*k))
                .filter_map(|(k, s)| s.evictable_bytes(cur_frame).map(|(active, t)| (k.clone(), active, t)))
                .min_by_key(|(_, active, t)| (*active, *t))
                .map(|(k, _, _)| k);
            let Some(k) = oldest else { break };
            if let Some(removed) = slots.remove(&k) {
                bytes_total = bytes_total.saturating_sub(removed.encoded_bytes());
            }
        }
    }

    /// Takes what the readers fetched: each picture already decoding, or `304 Not Modified`.
    fn land(&self) {
        let fetched = std::mem::take(&mut *self.fetched.lock().unwrap_or_else(|e| e.into_inner()));
        if fetched.is_empty() {
            return;
        }
        let now = self.next_tick();
        let cur_frame = self.frame.get();
        let mut last = None;
        let mut any_visible = false;
        for (source, attempt, read) in fetched {
            let Some(existing) = self.slots.borrow_mut().remove(&source) else { continue };
            let (next, effect) = step_slot(existing, SlotEvent::Landed { attempt, result: read, now, cur_frame });
            if matches!(effect, SlotEffect::Changed) {
                any_visible = true;
            }
            last = Some(source.clone());
            if let Some(next) = next {
                self.slots.borrow_mut().insert(source, next);
            }
        }
        if any_visible {
            self.changed();
        }
        self.trim_pinned(MD_PIXEL_BUDGET, MD_BYTES_BUDGET, last.as_ref());
    }

    fn cache(&self) -> Option<Arc<ImageCache>> {
        if self.cache.borrow().is_none() {
            let waker = match &*self.fetcher.borrow() {
                Fetcher::Unset { waker, .. } => waker.clone()?,
                Fetcher::Ready { waker, .. } | Fetcher::Running { waker, .. } => waker.clone(),
            };
            let (landed, version) = (self.landed.clone(), self.version.clone());
            *self.cache.borrow_mut() = Some(Arc::new(ImageCache::new(Arc::new(move || {
                version.fetch_add(1, Ordering::AcqRel);
                landed.store(true, Ordering::Release);
                waker();
            }))));
        }
        self.cache.borrow().clone()
    }

    /// Queues `source` into a bounded worker pool (`MAX_READERS` concurrent fetches/decodes).
    fn enqueue(&self, source: Source, attempt: u64, etag: Option<String>, max_pt: f32, scale: f32) -> Enqueue {
        let state = match &*self.fetcher.borrow() {
            Fetcher::Running { fetch, waker, pool } => Some((fetch.clone(), waker.clone(), Some(pool.clone()))),
            Fetcher::Ready { fetch, waker } => Some((fetch.clone(), waker.clone(), None)),
            Fetcher::Unset { .. } => None,
        };
        let Some((fetch, waker, existing)) = state else { return Enqueue::Unready };
        let pool = match existing {
            Some(pool) => pool,
            None => {
                let pool = Arc::new(Mutex::new((VecDeque::new(), 0usize)));
                self.send(FetcherEvent::Start(pool.clone()));
                pool
            }
        };
        struct ActiveGuard {
            pool: ReadPool,
            armed: bool,
        }
        impl Drop for ActiveGuard {
            fn drop(&mut self) {
                if self.armed {
                    let mut g = self.pool.lock().unwrap_or_else(|e| e.into_inner());
                    g.1 = g.1.saturating_sub(1);
                }
            }
        }
        let Some(cache) = self.cache() else { return Enqueue::Unready };
        let key_for_rollback = (source.clone(), attempt);
        let mut p = pool.lock().unwrap_or_else(|e| e.into_inner());
        p.0.push_back(ReadWork { source, attempt, etag, max_pt, scale });
        if p.1 >= MAX_READERS {
            return Enqueue::Queued;
        }
        p.1 += 1;
        drop(p);
        let (fetched, landed) = (self.fetched.clone(), self.landed.clone());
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
                let ReadWork { source, attempt, etag, max_pt, scale } = next;
                let read = match &source {
                    Source::File { directory, path } => (fetch.files)(directory, path, etag.as_deref()).map(|res| match res {
                        FileFetchResult::NotModified { etag } => FetchOutcome::NotModified { etag },
                        FileFetchResult::Modified { bytes, etag } => {
                            let bytes: Arc<[u8]> = bytes.into();
                            let size = dimensions(&bytes);
                            let eff_pt = md_effective_pt(size, max_pt);
                            let (image, max_px) = load_thumb(&cache, bytes.clone(), source_mime(&source), size, eff_pt, scale);
                            let weight = scaled_weight(size, max_px);
                            FetchOutcome::Modified(Landed { image, bytes, size, etag, weight })
                        }
                    }),
                    Source::Web(url) => (fetch.web)(url).map(|bytes| {
                        let bytes: Arc<[u8]> = bytes.into();
                        let size = dimensions(&bytes);
                        let eff_pt = md_effective_pt(size, max_pt);
                        let (image, max_px) = load_thumb(&cache, bytes.clone(), source_mime(&source), size, eff_pt, scale);
                        let weight = scaled_weight(size, max_px);
                        FetchOutcome::Modified(Landed { image, bytes, size, etag: None, weight })
                    }),
                };
                fetched.lock().unwrap_or_else(|e| e.into_inner()).push((source, attempt, read));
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
            if let Some(pos) = p.0.iter().rposition(|w| w.source == key_for_rollback.0 && w.attempt == key_for_rollback.1) {
                p.0.remove(pos);
            }
            Enqueue::Failed
        } else {
            Enqueue::Queued
        }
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
