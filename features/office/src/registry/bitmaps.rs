//! Host-RAM RGBA bitmap budget and idle off-page eviction for open Office documents.
//!
//! Keeps each document's active displayed page instant (even when a single zoomed 4K page exceeds
//! the budget on its own) while capping total resident page RGBA bytes per open document at
//! [`MAX_OPEN_BITMAP_BYTES`] and releasing off-page bitmaps once a document stops painting.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::time::Duration;

use office_protocol::Request;
use rune::time::Instant;

use super::{KEPT_AROUND, MAX_PAGE_DIM, MAX_PAGE_PIXELS, Open, PageSlot, REGISTRY, Registry, State, Target};
use crate::engine;

/// Maximum resident host-RAM RGBA8 bitmap bytes kept per open paginated Office document (`32 MiB`).
/// The active displayed page (and any page painted in the latest compositor frame) is always kept
/// even when a single zoomed page exceeds this ceiling.
pub const MAX_OPEN_BITMAP_BYTES: usize = 32 * 1024 * 1024;

/// Minimum interval between automatic idle sweeps inside [`super::poll`].
const IDLE_SWEEP_INTERVAL: Duration = Duration::from_secs(5);

/// Evict off-page RGBA bitmaps once an open document has not been painted for this long.
const IDLE_EVICT_AFTER: Duration = Duration::from_secs(30);

fn slot_bitmap_bytes(slot: &PageSlot) -> usize {
    slot.bitmap.as_ref().map_or(0, |bmp| bmp.rgba.len())
}

fn slot_estimated_bytes(slot: &PageSlot) -> usize {
    if let Some(bmp) = &slot.bitmap {
        return bmp.rgba.len();
    }
    slot.asked_size.map_or(0, |[w, h]| (w as usize).saturating_mul(h as usize).saturating_mul(4))
}

fn total_bitmap_bytes(open: &Open) -> usize {
    open.bitmaps.values().map(slot_bitmap_bytes).sum()
}

fn total_estimated_bytes(open: &Open) -> usize {
    open.bitmaps.values().map(slot_estimated_bytes).sum()
}

fn is_protected(open: &Open, page: usize, slot: &PageSlot, keep_all_painted: bool) -> bool {
    if open.anchor_page == Some(page) {
        return true;
    }
    keep_all_painted && open.paint_epoch > 0 && slot.paint_epoch == open.paint_epoch
}

fn evict_slot(bitmaps: &mut HashMap<usize, PageSlot>, page: usize) -> usize {
    let Some(slot) = bitmaps.get_mut(&page) else { return 0 };
    let freed = slot_bitmap_bytes(slot);
    if slot.failed {
        // Keep the failure badge flag visible while freeing any stale bitmap bytes.
        slot.bitmap = None;
        slot.asked_size = None;
    } else {
        bitmaps.remove(&page);
    }
    freed
}

/// Drops farthest off-screen RGBA bitmaps until `open` fits within [`MAX_OPEN_BITMAP_BYTES`].
/// Never evicts `open.anchor_page` or pages painted in the most recent compositor frame.
pub(super) fn enforce_budget(open: &mut Open) -> usize {
    let mut total = total_bitmap_bytes(open);
    if total <= MAX_OPEN_BITMAP_BYTES {
        return 0;
    }
    let anchor = open.anchor_page.unwrap_or(0);
    let mut candidates: Vec<(usize, usize, usize, u64)> = open
        .bitmaps
        .iter()
        .filter(|(page, slot)| slot.bitmap.is_some() && !is_protected(open, **page, slot, true))
        .map(|(&page, slot)| (page, slot_bitmap_bytes(slot), page.abs_diff(anchor), slot.paint_epoch))
        .collect();
    // Evict farthest from the active page first; prefer dropping speculative unpainted neighbors
    // before recently painted ones, then larger bitmaps.
    candidates.sort_unstable_by_key(|&(page, bytes, dist, epoch)| (Reverse(dist), epoch, Reverse(bytes), Reverse(page)));

    let mut freed = 0usize;
    for (page, _, _, _) in candidates {
        if total <= MAX_OPEN_BITMAP_BYTES {
            break;
        }
        let dropped = evict_slot(&mut open.bitmaps, page);
        total = total.saturating_sub(dropped);
        freed = freed.saturating_add(dropped);
    }
    freed
}

/// Evicts every off-page RGBA bitmap for `open`, leaving only the active `anchor_page` instant.
fn evict_off_page(open: &mut Open) -> usize {
    if open.bitmaps.len() <= 1 {
        return 0;
    }
    let evictable: Vec<usize> = open
        .bitmaps
        .iter()
        .filter(|(page, slot)| slot.bitmap.is_some() && !is_protected(open, **page, slot, false))
        .map(|(&page, _)| page)
        .collect();
    let mut freed = 0usize;
    for page in evictable {
        freed = freed.saturating_add(evict_slot(&mut open.bitmaps, page));
    }
    freed
}

/// Records which Office effect marks the compositor is painting this frame, advancing each visible
/// document's paint epoch and immediately trimming any scrolled-off bitmaps past the budget.
pub fn note_painted(marks: &[u32]) {
    if marks.is_empty() {
        return;
    }
    let now = Instant::now();
    REGISTRY.with_borrow_mut(|r| {
        let mut pages_by_doc: Vec<(u64, usize)> = Vec::new();
        let mut sheet_docs: Vec<u64> = Vec::new();
        for mark in marks {
            let Some(&(id, target)) = r.marks.get(mark) else { continue };
            match target {
                Target::Page(page) => pages_by_doc.push((id, page)),
                Target::Sheet => sheet_docs.push(id),
            }
        }
        for id in sheet_docs {
            if let Some(doc) = r.docs.get_mut(&id)
                && let State::Open(open) = &mut doc.state
            {
                open.last_painted = now;
            }
        }
        if pages_by_doc.is_empty() {
            return;
        }
        pages_by_doc.sort_unstable();
        pages_by_doc.dedup();
        let mut i = 0;
        while i < pages_by_doc.len() {
            let id = pages_by_doc[i].0;
            let start = i;
            while i < pages_by_doc.len() && pages_by_doc[i].0 == id {
                i += 1;
            }
            let slice = &pages_by_doc[start..i];
            if let Some(doc) = r.docs.get_mut(&id)
                && let State::Open(open) = &mut doc.state
            {
                let next_epoch = open.paint_epoch.wrapping_add(1).max(1);
                open.paint_epoch = next_epoch;
                open.last_painted = now;
                // Anchor on the top/middle visible page so single-page and seam views stay stable.
                open.anchor_page = Some(slice[(slice.len() - 1) / 2].1);
                for &(_, page) in slice {
                    if let Some(slot) = open.bitmaps.get_mut(&page) {
                        slot.paint_epoch = next_epoch;
                    }
                }
                enforce_budget(open);
            }
        }
    });
}

/// Time-gated background sweep called from [`super::poll`]. Returns total RGBA bytes freed without
/// triggering redraws.
pub(super) fn evict_idle_if_due(r: &mut Registry) -> usize {
    if r.docs.is_empty() {
        r.last_idle_sweep = None;
        return 0;
    }
    let now = Instant::now();
    if r.last_idle_sweep.is_some_and(|last| now.saturating_duration_since(last) < IDLE_SWEEP_INTERVAL) {
        return 0;
    }
    r.last_idle_sweep = Some(now);
    evict_idle_at(r, now)
}

fn evict_idle_at(r: &mut Registry, now: Instant) -> usize {
    let mut freed = 0usize;
    for doc in r.docs.values_mut() {
        if let State::Open(open) = &mut doc.state
            && now.saturating_duration_since(open.last_painted) >= IDLE_EVICT_AFTER
        {
            freed = freed.saturating_add(evict_off_page(open));
        }
    }
    freed
}

/// Evicts off-page RGBA bitmaps for any open Office document that has not been painted recently,
/// keeping each document's active page instant. Returns the total RGBA bytes released.
pub fn evict_idle() -> usize {
    let now = Instant::now();
    REGISTRY.with_borrow_mut(|r| evict_idle_at(r, now))
}

/// Immediately evicts off-page RGBA bitmaps across every open Office document (for idle / rest
/// reclaim), keeping each document's active page instant. Returns the total RGBA bytes released.
pub fn on_rest() -> usize {
    REGISTRY.with_borrow_mut(|r| {
        let mut freed = 0usize;
        for doc in r.docs.values_mut() {
            if let State::Open(open) = &mut doc.state {
                freed = freed.saturating_add(evict_off_page(open));
            }
        }
        freed
    })
}

/// Pages `from..to` are on screen or near it: pre-requests missing pages nearest the active page
/// within [`MAX_OPEN_BITMAP_BYTES`] at their device-pixel size (learned from the compositor) so
/// HiDPI screens avoid double-rasterizing every page, and evicts far-away page bitmaps.
pub fn show_pages(id: u64, from: usize, to: usize) {
    REGISTRY.with_borrow_mut(|r| {
        let Some(doc) = r.docs.get_mut(&id) else { return };
        let State::Open(open) = &mut doc.state else { return };
        let to = to.min(open.pages.len());
        if from >= to {
            return;
        }
        let mid = from + (to - from) / 2;
        if open.anchor_page.is_none_or(|a| !(from..to).contains(&a)) {
            open.anchor_page = Some(mid);
        }
        let anchor = open.anchor_page.unwrap_or(mid);

        let (keep_from, keep_to) = (from.saturating_sub(KEPT_AROUND), to + KEPT_AROUND);
        open.bitmaps.retain(|page, slot| (keep_from..keep_to).contains(page) || slot.failed);
        enforce_budget(open);

        let ratio = if open.page_ratio > 0.0 { open.page_ratio } else { 1.0 };
        let mut missing: Vec<usize> = (from..to).filter(|page| !open.bitmaps.contains_key(page)).collect();
        missing.sort_unstable_by_key(|&page| (page.abs_diff(anchor), page));

        let mut estimated = total_estimated_bytes(open);
        for page in missing {
            let info = &open.pages[page];
            let scale = f64::from(super::super::pages::fit(doc.width, doc.zoom, info.width).max(0.1));
            let w = (info.width * scale * ratio).max(1.0);
            let h = (info.height * scale * ratio).max(1.0);
            let fit = (MAX_PAGE_PIXELS / (w * h)).sqrt().min(MAX_PAGE_DIM / w.max(h)).min(1.0);
            let pw = (w * fit).round().max(1.0) as u32;
            let ph = (h * fit).round().max(1.0) as u32;
            let need = (pw as usize).saturating_mul(ph as usize).saturating_mul(4);
            // Always allow pre-requesting the active page; skip speculative neighbors that would
            // overflow the host-RAM cap and cause an immediate evict/re-request loop.
            if page != anchor && estimated.saturating_add(need) > MAX_OPEN_BITMAP_BYTES {
                continue;
            }
            estimated = estimated.saturating_add(need);
            open.page_ticket += 1;
            let ticket = open.page_ticket;
            open.bitmaps.insert(
                page,
                PageSlot { bitmap: None, asked_size: Some([pw, ph]), ticket, paint_epoch: 0, failed: false },
            );
            engine::send(
                Request::RenderPage { doc_id: id, page, pixel_width: pw, pixel_height: ph, ticket },
                None,
            );
        }
    });
}