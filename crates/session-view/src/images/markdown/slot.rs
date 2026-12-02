//! Explicit per-source lifecycle state machine for `MdStore`.
//!
//! Keeping the previous ready `Picture` inside `Stale`, `Reloading`, `ReloadingDirty`, and
//! `Promoting` (and keeping `HeldBytes` + `ETag` inside `Held`, `StaleHeld`, `ReloadingHeld`,
//! and `ReloadingHeldDirty`) lets inline markdown images revalidate via `If-None-Match` and
//! decode fresh bytes in the background without flashing blank or shifting row height.

use std::sync::Arc;

use rune::Image;

use super::super::cache::live_weight;

/// Encoded bytes and revalidation metadata retained when decoded CPU pixels are released.
pub(super) struct HeldBytes {
    pub(super) bytes: Arc<[u8]>,
    pub(super) size: Option<[u32; 2]>,
    pub(super) etag: Option<String>,
    pub(super) last_used: u64,
}

/// Decoded picture handle, its encoded bytes, header dimensions, optional server `ETag`, and
/// LRU/frame bookkeeping.
pub(super) struct Picture {
    pub(super) image: Image,
    pub(super) bytes: Arc<[u8]>,
    pub(super) size: Option<[u32; 2]>,
    pub(super) etag: Option<String>,
    pub(super) weight: usize,
    pub(super) last_used: u64,
    pub(super) last_frame: u64,
}

impl Picture {
    pub(super) fn from_landed(l: Landed, now: u64, cur_frame: u64) -> Self {
        Self {
            image: l.image,
            bytes: l.bytes,
            size: l.size,
            etag: l.etag,
            weight: l.weight,
            last_used: now,
            last_frame: cur_frame,
        }
    }

    pub(super) fn into_held(self) -> HeldBytes {
        let size = self.size.or_else(|| self.image.size());
        HeldBytes { bytes: self.bytes, size, etag: self.etag, last_used: self.last_used }
    }

    pub(super) fn pixel_weight(&self) -> usize {
        live_weight(&self.image, self.weight)
    }

    pub(super) fn is_ready_ok(&self) -> bool {
        self.image.is_ready() && self.image.error().is_none()
    }
}

pub(super) struct Landed {
    pub(super) image: Image,
    pub(super) bytes: Arc<[u8]>,
    pub(super) size: Option<[u32; 2]>,
    pub(super) etag: Option<String>,
    pub(super) weight: usize,
}

pub(super) enum FetchOutcome {
    NotModified { etag: Option<String> },
    Modified(Landed),
}

/// Target slot after re-decoding `HeldBytes` on `Access`.
pub(super) enum DecodeTarget {
    Decoding,
    Reloading(u64),
    ReloadingDirty(u64),
}

/// Explicit lifecycle state of one cached markdown picture.
pub(super) enum Slot {
    /// Initial fetch in flight; nothing decoded yet.
    Fetching { attempt: u64 },
    /// Initial fetch was invalidated while in flight; settles lazily to absent or `Stale` on land.
    FetchingDirty { attempt: u64 },
    /// Decoding or decoded picture in memory.
    Decoding(Picture),
    /// Encoded bytes kept without decoded CPU pixels (`rest` / LRU).
    Held(HeldBytes),
    /// Marked stale after a file change or reopen; keeps showing `previous` until visible `Access`.
    Stale(Picture),
    /// Stale entry whose decoded CPU pixels were released; keeps `bytes` and `ETag`.
    StaleHeld(HeldBytes),
    /// Background revalidation/reload in flight while keeping `previous` visible.
    Reloading { previous: Picture, attempt: u64 },
    /// Reload was invalidated again while in flight; settles lazily to `Stale` on land.
    ReloadingDirty { previous: Picture, attempt: u64 },
    /// Silent background revalidation of a `Held` entry (no `version` bump until ready new bytes
    /// land, so a memoized row on screen never flashes blank on `304` or `200`).
    ReloadingHeld { held: HeldBytes, attempt: u64 },
    /// `ReloadingHeld` was invalidated again while in flight; settles lazily to `StaleHeld` on land.
    ReloadingHeldDirty { held: HeldBytes, attempt: u64 },
    /// New bytes landed and are decoding; keeps `previous` visible until `next.image.is_ready()`.
    Promoting { previous: Picture, next: Picture },
    /// Last read or decode failed.
    Failed(String),
}

pub(super) enum SlotEvent {
    Invalidate { clear_etag: bool, next_attempt: u64 },
    Access { now: u64, cur_frame: u64, next_attempt: u64 },
    Landed { attempt: u64, result: Result<FetchOutcome, String>, now: u64, cur_frame: u64 },
    /// Promotes `Promoting` once `next.image.is_ready()`, even if the row scrolled off-screen.
    Settle,
    /// Releases all decoded CPU pixels while preserving encoded bytes and `ETag`s.
    Rest,
}

pub(super) enum SlotEffect {
    None,
    /// Visible state changed and rows should rebuild.
    Changed,
    /// Silently revalidate a `Held` entry in the background without bumping `version`.
    RevalidateHeld { attempt: u64, etag: Option<String> },
    Show(Image),
    ShowAndEnqueue { image: Image, attempt: u64, etag: Option<String> },
    DecodeHeld { held: HeldBytes, target: DecodeTarget },
    DecodeHeldAndEnqueue { held: HeldBytes, attempt: u64 },
}

/// Pure transition function for one `MdStore` slot.
pub(super) fn step_slot(slot: Slot, event: SlotEvent) -> (Option<Slot>, SlotEffect) {
    match event {
        SlotEvent::Invalidate { clear_etag, next_attempt } => match slot {
            Slot::Fetching { attempt } => (Some(Slot::FetchingDirty { attempt }), SlotEffect::Changed),
            Slot::FetchingDirty { attempt } => (Some(Slot::FetchingDirty { attempt }), SlotEffect::None),
            Slot::Decoding(mut pic) => {
                if pic.is_ready_ok() {
                    if clear_etag {
                        pic.etag = None;
                    }
                    (Some(Slot::Stale(pic)), SlotEffect::Changed)
                } else {
                    (None, SlotEffect::Changed)
                }
            }
            Slot::Held(mut held) => {
                if clear_etag {
                    held.etag = None;
                }
                let etag = held.etag.clone();
                (
                    Some(Slot::ReloadingHeld { held, attempt: next_attempt }),
                    SlotEffect::RevalidateHeld { attempt: next_attempt, etag },
                )
            }
            Slot::Stale(mut pic) => {
                let cleared = clear_etag && pic.etag.take().is_some();
                (Some(Slot::Stale(pic)), if cleared { SlotEffect::Changed } else { SlotEffect::None })
            }
            Slot::StaleHeld(mut held) => {
                let cleared = clear_etag && held.etag.take().is_some();
                (Some(Slot::StaleHeld(held)), if cleared { SlotEffect::Changed } else { SlotEffect::None })
            }
            Slot::Reloading { mut previous, attempt } => {
                if clear_etag {
                    previous.etag = None;
                }
                (Some(Slot::ReloadingDirty { previous, attempt }), SlotEffect::Changed)
            }
            Slot::ReloadingDirty { mut previous, attempt } => {
                let cleared = clear_etag && previous.etag.take().is_some();
                (Some(Slot::ReloadingDirty { previous, attempt }), if cleared { SlotEffect::Changed } else { SlotEffect::None })
            }
            Slot::ReloadingHeld { mut held, attempt } => {
                if clear_etag {
                    held.etag = None;
                }
                (Some(Slot::ReloadingHeldDirty { held, attempt }), SlotEffect::None)
            }
            Slot::ReloadingHeldDirty { mut held, attempt } => {
                if clear_etag {
                    held.etag = None;
                }
                (Some(Slot::ReloadingHeldDirty { held, attempt }), SlotEffect::None)
            }
            Slot::Promoting { previous, next } => {
                let mut keep = if next.is_ready_ok() { next } else { previous };
                if clear_etag {
                    keep.etag = None;
                }
                (Some(Slot::Stale(keep)), SlotEffect::Changed)
            }
            Slot::Failed(_) => (None, SlotEffect::Changed),
        },
        SlotEvent::Access { now, cur_frame, next_attempt } => match slot {
            Slot::Decoding(mut pic) => {
                pic.last_used = now;
                pic.last_frame = cur_frame;
                let image = pic.image.clone();
                (Some(Slot::Decoding(pic)), SlotEffect::Show(image))
            }
            Slot::Held(held) => (None, SlotEffect::DecodeHeld { held, target: DecodeTarget::Decoding }),
            Slot::Stale(mut pic) => {
                pic.last_used = now;
                pic.last_frame = cur_frame;
                let image = pic.image.clone();
                let etag = pic.etag.clone();
                (
                    Some(Slot::Reloading { previous: pic, attempt: next_attempt }),
                    SlotEffect::ShowAndEnqueue { image, attempt: next_attempt, etag },
                )
            }
            Slot::StaleHeld(held) => (None, SlotEffect::DecodeHeldAndEnqueue { held, attempt: next_attempt }),
            Slot::Reloading { mut previous, attempt } => {
                previous.last_used = now;
                previous.last_frame = cur_frame;
                let image = previous.image.clone();
                (Some(Slot::Reloading { previous, attempt }), SlotEffect::Show(image))
            }
            Slot::ReloadingDirty { mut previous, attempt } => {
                previous.last_used = now;
                previous.last_frame = cur_frame;
                let image = previous.image.clone();
                (Some(Slot::ReloadingDirty { previous, attempt }), SlotEffect::Show(image))
            }
            Slot::ReloadingHeld { held, attempt } => {
                (None, SlotEffect::DecodeHeld { held, target: DecodeTarget::Reloading(attempt) })
            }
            Slot::ReloadingHeldDirty { held, attempt } => {
                (None, SlotEffect::DecodeHeld { held, target: DecodeTarget::ReloadingDirty(attempt) })
            }
            Slot::Promoting { mut previous, mut next } => {
                if next.image.is_ready() {
                    if let Some(err) = next.image.error() {
                        (Some(Slot::Failed(err.to_string())), SlotEffect::None)
                    } else {
                        next.last_used = now;
                        next.last_frame = cur_frame;
                        let image = next.image.clone();
                        (Some(Slot::Decoding(next)), SlotEffect::Show(image))
                    }
                } else {
                    previous.last_used = now;
                    previous.last_frame = cur_frame;
                    let image = previous.image.clone();
                    (Some(Slot::Promoting { previous, next }), SlotEffect::Show(image))
                }
            }
            other @ (Slot::Fetching { .. } | Slot::FetchingDirty { .. } | Slot::Failed(_)) => (Some(other), SlotEffect::None),
        },
        SlotEvent::Landed { attempt, result, now, cur_frame } => match slot {
            Slot::Fetching { attempt: expected } if expected == attempt => match result {
                Ok(FetchOutcome::Modified(l)) => {
                    let ready = l.image.is_ready();
                    (
                        Some(Slot::Decoding(Picture::from_landed(l, now, cur_frame))),
                        if ready { SlotEffect::Changed } else { SlotEffect::None },
                    )
                }
                Ok(FetchOutcome::NotModified { .. }) => {
                    (Some(Slot::Failed("Unexpected 304 without cached image".into())), SlotEffect::Changed)
                }
                Err(reason) => (Some(Slot::Failed(reason)), SlotEffect::Changed),
            },
            // Dirty in-flight fetch: settle lazily so off-screen slots don't eagerly re-enqueue.
            Slot::FetchingDirty { attempt: expected } if expected == attempt => match result {
                Ok(FetchOutcome::Modified(mut l)) if l.image.is_ready() && l.image.error().is_none() => {
                    l.etag = None;
                    (Some(Slot::Stale(Picture::from_landed(l, now, cur_frame))), SlotEffect::Changed)
                }
                _ => (None, SlotEffect::Changed),
            },
            Slot::Reloading { mut previous, attempt: expected } if expected == attempt => match result {
                Ok(FetchOutcome::NotModified { etag }) => {
                    if etag.is_some() {
                        previous.etag = etag;
                    }
                    previous.last_used = now;
                    previous.last_frame = cur_frame;
                    (Some(Slot::Decoding(previous)), SlotEffect::None)
                }
                Ok(FetchOutcome::Modified(l)) => {
                    if l.bytes == previous.bytes {
                        if l.etag.is_some() {
                            previous.etag = l.etag;
                        }
                        previous.last_used = now;
                        previous.last_frame = cur_frame;
                        (Some(Slot::Decoding(previous)), SlotEffect::None)
                    } else if l.image.is_ready() {
                        if let Some(err) = l.image.error() {
                            (Some(Slot::Failed(err.to_string())), SlotEffect::Changed)
                        } else {
                            (Some(Slot::Decoding(Picture::from_landed(l, now, cur_frame))), SlotEffect::Changed)
                        }
                    } else {
                        let next = Picture::from_landed(l, now, cur_frame);
                        (Some(Slot::Promoting { previous, next }), SlotEffect::None)
                    }
                }
                Err(reason) => (Some(Slot::Failed(reason)), SlotEffect::Changed),
            },
            Slot::ReloadingDirty { mut previous, attempt: expected } if expected == attempt => {
                if let Ok(FetchOutcome::Modified(l)) = result
                    && l.image.is_ready()
                    && l.image.error().is_none()
                {
                    previous = Picture::from_landed(l, now, cur_frame);
                }
                previous.etag = None;
                (Some(Slot::Stale(previous)), SlotEffect::Changed)
            }
            Slot::ReloadingHeld { mut held, attempt: expected } if expected == attempt => match result {
                Ok(FetchOutcome::NotModified { etag }) => {
                    if etag.is_some() {
                        held.etag = etag;
                    }
                    held.last_used = now;
                    (Some(Slot::Held(held)), SlotEffect::None)
                }
                Ok(FetchOutcome::Modified(l)) => {
                    if l.bytes == held.bytes {
                        if l.etag.is_some() {
                            held.etag = l.etag;
                        }
                        held.last_used = now;
                        (Some(Slot::Held(held)), SlotEffect::None)
                    } else if l.image.is_ready() {
                        if let Some(err) = l.image.error() {
                            (Some(Slot::Failed(err.to_string())), SlotEffect::Changed)
                        } else {
                            (Some(Slot::Decoding(Picture::from_landed(l, now, cur_frame))), SlotEffect::Changed)
                        }
                    } else {
                        // ImageCache's waker bumps version once decode finishes so memoized rows
                        // keep their old GPU pixels until the new pixels are ready.
                        (Some(Slot::Decoding(Picture::from_landed(l, now, cur_frame))), SlotEffect::None)
                    }
                }
                Err(reason) => (Some(Slot::Failed(reason)), SlotEffect::Changed),
            },
            Slot::ReloadingHeldDirty { mut held, attempt: expected } if expected == attempt => {
                held.etag = None;
                (Some(Slot::StaleHeld(held)), SlotEffect::Changed)
            }
            other => (Some(other), SlotEffect::None),
        },
        SlotEvent::Settle => match slot {
            Slot::Promoting { next, .. } if next.image.is_ready() => match next.image.error() {
                Some(err) => (Some(Slot::Failed(err.to_string())), SlotEffect::Changed),
                None => (Some(Slot::Decoding(next)), SlotEffect::None),
            },
            other => (Some(other), SlotEffect::None),
        },
        SlotEvent::Rest => match slot {
            Slot::Decoding(p) => (Some(Slot::Held(p.into_held())), SlotEffect::None),
            Slot::Stale(p) => (Some(Slot::StaleHeld(p.into_held())), SlotEffect::None),
            Slot::Promoting { next, .. } => (Some(Slot::Held(next.into_held())), SlotEffect::None),
            Slot::Reloading { previous, attempt } => (Some(Slot::ReloadingHeld { held: previous.into_held(), attempt }), SlotEffect::None),
            Slot::ReloadingDirty { previous, attempt } => (Some(Slot::ReloadingHeldDirty { held: previous.into_held(), attempt }), SlotEffect::None),
            other => (Some(other), SlotEffect::None),
        },
    }
}

impl Slot {
    pub(super) fn shown_picture(&self) -> Option<&Picture> {
        match self {
            Slot::Decoding(pic)
            | Slot::Stale(pic)
            | Slot::Reloading { previous: pic, .. }
            | Slot::ReloadingDirty { previous: pic, .. } => Some(pic),
            Slot::Promoting { previous, next } => if next.is_ready_ok() { Some(next) } else { Some(previous) },
            Slot::Fetching { .. }
            | Slot::FetchingDirty { .. }
            | Slot::Held(_)
            | Slot::StaleHeld(_)
            | Slot::ReloadingHeld { .. }
            | Slot::ReloadingHeldDirty { .. }
            | Slot::Failed(_) => None,
        }
    }

    pub(super) fn natural_size(&self) -> Option<[u32; 2]> {
        match self {
            Slot::Held(h) | Slot::StaleHeld(h) | Slot::ReloadingHeld { held: h, .. } | Slot::ReloadingHeldDirty { held: h, .. } => h.size,
            _ => self.shown_picture().and_then(|p| p.size.or_else(|| p.image.size())),
        }
    }

    pub(super) fn bytes(&self) -> Option<Arc<[u8]>> {
        match self {
            Slot::Held(h) | Slot::StaleHeld(h) | Slot::ReloadingHeld { held: h, .. } | Slot::ReloadingHeldDirty { held: h, .. } => Some(h.bytes.clone()),
            _ => self.shown_picture().map(|p| p.bytes.clone()),
        }
    }

    pub(super) fn failure(&self) -> Option<String> {
        match self {
            Slot::Failed(reason) => Some(reason.clone()),
            Slot::Decoding(pic) => pic.image.error().map(|e| e.to_string()),
            Slot::Promoting { next, .. } if next.image.is_ready() => next.image.error().map(|e| e.to_string()),
            _ => None,
        }
    }

    pub(super) fn decoded_count(&self) -> usize {
        match self {
            Slot::Decoding(_) | Slot::Stale(_) | Slot::Reloading { .. } | Slot::ReloadingDirty { .. } => 1,
            Slot::Promoting { .. } => 2,
            Slot::Fetching { .. }
            | Slot::FetchingDirty { .. }
            | Slot::Held(_)
            | Slot::StaleHeld(_)
            | Slot::ReloadingHeld { .. }
            | Slot::ReloadingHeldDirty { .. }
            | Slot::Failed(_) => 0,
        }
    }

    pub(super) fn pixel_weight(&self) -> usize {
        match self {
            Slot::Decoding(p)
            | Slot::Stale(p)
            | Slot::Reloading { previous: p, .. }
            | Slot::ReloadingDirty { previous: p, .. } => p.pixel_weight(),
            Slot::Promoting { previous, next } => previous.pixel_weight().saturating_add(next.pixel_weight()),
            Slot::Fetching { .. }
            | Slot::FetchingDirty { .. }
            | Slot::Held(_)
            | Slot::StaleHeld(_)
            | Slot::ReloadingHeld { .. }
            | Slot::ReloadingHeldDirty { .. }
            | Slot::Failed(_) => 0,
        }
    }

    pub(super) fn encoded_bytes(&self) -> usize {
        match self {
            Slot::Decoding(p)
            | Slot::Stale(p)
            | Slot::Reloading { previous: p, .. }
            | Slot::ReloadingDirty { previous: p, .. } => p.bytes.len(),
            Slot::Promoting { previous, next } => previous.bytes.len().saturating_add(next.bytes.len()),
            Slot::Held(h)
            | Slot::StaleHeld(h)
            | Slot::ReloadingHeld { held: h, .. }
            | Slot::ReloadingHeldDirty { held: h, .. } => h.bytes.len(),
            Slot::Fetching { .. } | Slot::FetchingDirty { .. } | Slot::Failed(_) => 0,
        }
    }

    pub(super) fn evictable_pixels(&self, cur_frame: Option<u64>) -> Option<u64> {
        match self {
            Slot::Decoding(p) | Slot::Stale(p) if cur_frame != Some(p.last_frame) => Some(p.last_used),
            Slot::Promoting { previous, .. } if cur_frame != Some(previous.last_frame) => Some(previous.last_used),
            _ => None,
        }
    }

    pub(super) fn evictable_bytes(&self, cur_frame: Option<u64>) -> Option<(bool, u64)> {
        match self {
            Slot::Held(h) | Slot::StaleHeld(h) => Some((false, h.last_used)),
            Slot::Decoding(p) | Slot::Stale(p) if cur_frame != Some(p.last_frame) => Some((true, p.last_used)),
            Slot::Promoting { previous, .. } if cur_frame != Some(previous.last_frame) => Some((true, previous.last_used)),
            _ => None,
        }
    }
}
