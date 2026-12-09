//! Explicit per-source lifecycle state machine, source resolution, and LRU slot trimming for
//! Markdown images and link/site favicons (`packages/session-ui/src/components/markdown-image-machine.ts`).

use std::collections::HashMap;
use std::sync::Arc;

use rune::Image;

use crate::images::cache::{is_recent_frame, live_weight, shrink_map};

/// Automatic retry backoff schedule (seconds on Rune's monotonic `f64` clock) for failed
/// Markdown image fetches and decodes (`1 s`, `3 s`, `10 s`).
pub(super) const RETRY_DELAYS: [f64; 3] = [1.0, 3.0, 10.0];
/// Cap on cached terminal `Slot::Failed` records (e.g. dead favicons / permanently missing paths).
const MD_MAX_FAILED_ENTRIES: usize = 256;
/// Image extensions Desktop reads (`runtime/server/image.ts`).
const IMAGE_TYPES: [&str; 9] = ["png", "jpeg", "jpg", "gif", "webp", "svg", "avif", "bmp", "ico"];

/// What a source is fetched from.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum Source {
    File { directory: String, path: String },
    Web(String),
}

pub(super) fn source_mime(source: &Source) -> &'static str {
    let name = match source {
        Source::File { path, .. } => path.as_str(),
        Source::Web(url) => url.split(['?', '#']).next().unwrap_or(""),
    };
    match name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).as_deref() {
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("apng") => "image/apng",
        Some("svg") => "image/svg+xml",
        Some("jpg" | "jpeg") => "image/jpeg",
        _ => "image/png",
    }
}

/// Whether a slot serves a Markdown image (with retry backoff and click/lightbox recovery)
/// or a link/site favicon (`site-icon.tsx`, which stays failed until fetches change).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SlotKind {
    Image,
    Favicon,
}

/// Monotonic retry timer state while a failed Markdown image is backing off (`Slot::Waiting`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum RetryDeadline {
    /// Waiting to anchor against Rune's `f64` frame clock on the next `images::poll`.
    Unscheduled { delay: f64 },
    /// Armed at absolute deadline `due` seconds on Rune's `f64` frame clock.
    DueAt(f64),
}

pub(super) struct Landed {
    pub(super) image: Image,
    pub(super) bytes: Arc<[u8]>,
    pub(super) size: Option<[u32; 2]>,
    pub(super) weight: usize,
}

/// Explicit state of one source in `MdStore` (variants carry only data valid in that state).
pub(super) enum Slot {
    /// Initial or user-initiated worker fetch in flight; shows the loading stage.
    Loading { kind: SlotKind, attempt: u64 },
    /// Previous attempt failed; backing off before the next automatic retry while showing the
    /// quiet broken/click-to-retry state.
    Waiting { kind: SlotKind, failures: u8, wait: RetryDeadline },
    /// Unattended automatic backoff retry fetch in flight; keeps the broken state steady until
    /// bytes arrive so background retries never flash blank.
    Retrying { kind: SlotKind, attempt: u64, failures: u8 },
    /// Scaled image handle decoding/decoded in `ImageCache` alongside retained encoded bytes.
    Decoding {
        kind: SlotKind,
        failures: u8,
        image: Image,
        bytes: Arc<[u8]>,
        size: Option<[u32; 2]>,
        weight: usize,
        last_used: u64,
        last_frame: u64,
        live: Arc<()>,
    },
    /// Encoded bytes retained after decoded CPU pixels were dropped (`rest` / LRU).
    Held {
        kind: SlotKind,
        bytes: Arc<[u8]>,
        size: Option<[u32; 2]>,
        last_used: u64,
        live: Arc<()>,
    },
    /// All automatic backoff retries exhausted (or non-retried favicon failure).
    Failed { kind: SlotKind },
}

impl Slot {
    pub(super) fn kind(&self) -> SlotKind {
        match self {
            Self::Loading { kind, .. }
            | Self::Waiting { kind, .. }
            | Self::Retrying { kind, .. }
            | Self::Decoding { kind, .. }
            | Self::Held { kind, .. }
            | Self::Failed { kind } => *kind,
        }
    }

    fn failures(&self) -> u8 {
        match self {
            Self::Loading { .. } | Self::Held { .. } => 0,
            Self::Waiting { failures, .. } | Self::Retrying { failures, .. } | Self::Decoding { failures, .. } => *failures,
            Self::Failed { .. } => RETRY_DELAYS.len() as u8,
        }
    }

    pub(super) fn promote_to_image(&mut self) {
        match self {
            Self::Loading { kind, .. }
            | Self::Waiting { kind, .. }
            | Self::Retrying { kind, .. }
            | Self::Decoding { kind, .. }
            | Self::Held { kind, .. }
            | Self::Failed { kind } => *kind = SlotKind::Image,
        }
    }
}

pub(super) enum SlotEvent {
    ReadLanded { attempt: u64, result: Result<Landed, String>, now_tick: u64, cur_frame: u64 },
    DecodeFailed,
    ClockTick { now: f64, next_attempt: Option<u64> },
    RetryTriggered { next_attempt: u64 },
}

#[derive(Default)]
pub(super) struct SlotEffects {
    pub(super) wake_at: Option<f64>,
    pub(super) enqueue: Option<u64>,
    pub(super) changed: bool,
}

fn transition_to_failure(slot: &mut Slot) -> SlotEffects {
    let kind = slot.kind();
    let failures = slot.failures().saturating_add(1);
    let next_delay = (kind == SlotKind::Image)
        .then(|| RETRY_DELAYS.get(usize::from(failures - 1)).copied())
        .flatten();
    match next_delay {
        Some(delay) => {
            *slot = Slot::Waiting { kind, failures, wait: RetryDeadline::Unscheduled { delay } };
            SlotEffects { wake_at: Some(0.0), enqueue: None, changed: true }
        }
        None => {
            *slot = Slot::Failed { kind };
            SlotEffects { wake_at: None, enqueue: None, changed: true }
        }
    }
}

/// Pure transition function for [`Slot`]; returns I/O and timer-wake effects for the caller.
pub(super) fn step_slot(slot: &mut Slot, event: SlotEvent) -> SlotEffects {
    match event {
        SlotEvent::ReadLanded { attempt, result, now_tick, cur_frame } => {
            let expected = match slot {
                Slot::Loading { attempt, .. } | Slot::Retrying { attempt, .. } => *attempt,
                _ => return SlotEffects::default(),
            };
            if expected != attempt {
                return SlotEffects::default();
            }
            match result {
                Ok(l) => {
                    if l.image.error().is_some() {
                        return transition_to_failure(slot);
                    }
                    let (kind, failures) = (slot.kind(), slot.failures());
                    *slot = Slot::Decoding {
                        kind,
                        failures,
                        image: l.image,
                        bytes: l.bytes,
                        size: l.size,
                        weight: l.weight,
                        last_used: now_tick,
                        last_frame: cur_frame,
                        live: Arc::new(()),
                    };
                    SlotEffects { changed: true, ..Default::default() }
                }
                Err(_) => transition_to_failure(slot),
            }
        }
        SlotEvent::DecodeFailed => {
            if !matches!(slot, Slot::Decoding { .. }) {
                return SlotEffects::default();
            }
            transition_to_failure(slot)
        }
        SlotEvent::ClockTick { now, next_attempt } => {
            let Slot::Waiting { kind, failures, wait } = slot else {
                return SlotEffects::default();
            };
            let base = if now.is_finite() { now.max(0.0) } else { 0.0 };
            match wait {
                RetryDeadline::Unscheduled { delay } => {
                    let due = base + *delay;
                    *wait = RetryDeadline::DueAt(due);
                    SlotEffects { wake_at: Some(due), ..Default::default() }
                }
                RetryDeadline::DueAt(due) => match next_attempt.filter(|_| base + 1e-6 >= *due) {
                    Some(attempt) => {
                        let (kind, failures) = (*kind, *failures);
                        *slot = Slot::Retrying { kind, attempt, failures };
                        SlotEffects { enqueue: Some(attempt), changed: true, ..Default::default() }
                    }
                    None => SlotEffects { wake_at: Some(*due), ..Default::default() },
                },
            }
        }
        SlotEvent::RetryTriggered { next_attempt } => match slot {
            Slot::Waiting { kind: SlotKind::Image, .. }
            | Slot::Retrying { kind: SlotKind::Image, .. }
            | Slot::Failed { kind: SlotKind::Image } => {
                *slot = Slot::Loading { kind: SlotKind::Image, attempt: next_attempt };
                SlotEffects { enqueue: Some(next_attempt), changed: true, ..Default::default() }
            }
            _ => SlotEffects::default(),
        },
    }
}

pub(super) fn slot_totals(slots: &HashMap<Source, Slot>) -> (usize, usize) {
    let (mut pixels, mut bytes_total) = (0usize, 0usize);
    for s in slots.values() {
        match s {
            Slot::Decoding { image, bytes, weight, .. } => {
                pixels = pixels.saturating_add(live_weight(image, *weight));
                bytes_total = bytes_total.saturating_add(bytes.len());
            }
            Slot::Held { bytes, .. } => bytes_total = bytes_total.saturating_add(bytes.len()),
            Slot::Loading { .. } | Slot::Waiting { .. } | Slot::Retrying { .. } | Slot::Failed { .. } => {}
        }
    }
    (pixels, bytes_total)
}

pub(super) fn trim_slots(
    slots: &mut HashMap<Source, Slot>,
    pixel_budget: usize,
    bytes_budget: usize,
    pin: Option<&Source>,
    cur_frame: Option<u64>,
    shrink_floor: usize,
) -> (usize, usize, bool) {
    let (mut pixels, mut bytes_total) = slot_totals(slots);
    let mut dropped_bytes = false;
    while pixels > pixel_budget {
        let oldest = slots
            .iter()
            .filter(|(k, _)| pin != Some(*k))
            .filter_map(|(k, s)| match s {
                Slot::Decoding { image, last_used, last_frame, .. }
                    if image.error().is_none() && !is_recent_frame(*last_frame, cur_frame) =>
                {
                    Some((k.clone(), *last_used))
                }
                _ => None,
            })
            .min_by_key(|(_, t)| *t)
            .map(|(k, _)| k);
        let Some(k) = oldest else { break };
        if let Some(slot) = slots.get_mut(&k)
            && let Slot::Decoding { kind, image, bytes, size, weight, last_used, live, .. } = slot
        {
            pixels = pixels.saturating_sub(live_weight(image, *weight));
            let sz = (*size).or_else(|| image.size());
            *slot = Slot::Held { kind: *kind, bytes: bytes.clone(), size: sz, last_used: *last_used, live: live.clone() };
        }
    }
    let protect_live = cur_frame.is_some();
    while bytes_total > bytes_budget {
        let oldest = slots
            .iter()
            .filter(|(k, _)| pin != Some(*k))
            .filter_map(|(k, s)| match s {
                Slot::Held { last_used, live, .. } if !(protect_live && Arc::strong_count(live) > 1) => {
                    Some((k.clone(), false, *last_used))
                }
                Slot::Decoding { last_used, last_frame, live, .. }
                    if !is_recent_frame(*last_frame, cur_frame) && !(protect_live && Arc::strong_count(live) > 1) =>
                {
                    Some((k.clone(), true, *last_used))
                }
                _ => None,
            })
            .min_by_key(|(_, active, t)| (*active, *t))
            .map(|(k, _, _)| k);
        let Some(k) = oldest else { break };
        if let Some(removed) = slots.remove(&k) {
            match removed {
                Slot::Decoding { image, bytes, weight, .. } => {
                    pixels = pixels.saturating_sub(live_weight(&image, weight));
                    bytes_total = bytes_total.saturating_sub(bytes.len());
                    dropped_bytes = true;
                }
                Slot::Held { bytes, .. } => {
                    bytes_total = bytes_total.saturating_sub(bytes.len());
                    dropped_bytes = true;
                }
                Slot::Loading { .. } | Slot::Waiting { .. } | Slot::Retrying { .. } | Slot::Failed { .. } => {}
            }
        }
    }
    if slots.values().filter(|s| matches!(s, Slot::Failed { .. })).count() > MD_MAX_FAILED_ENTRIES {
        slots.retain(|_, s| !matches!(s, Slot::Failed { .. }));
    }
    shrink_map(slots, shrink_floor);
    (pixels, bytes_total, dropped_bytes)
}

/// What image `src` reads: a public web URL as is; a verified local path (or `file:` URL)
/// through the server, in its own directory when absolute, else in the session's. Refuses raw
/// UNC/device paths and non-public web URLs before enqueuing any zero-click fetch.
pub(super) fn image_source(directory: Option<&str>, src: &str) -> Option<Source> {
    let raw = src.trim();
    if raw.is_empty() || browser_policy::is_raw_unc_href(raw) {
        return None;
    }
    if let Some(path) = decode(raw).and_then(|p| opencode_kit::machine_path::canonical(&p)) {
        let ext = path.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase())?;
        return IMAGE_TYPES.contains(&ext.as_str()).then(|| Source::File { directory: String::new(), path });
    }
    let value = raw.replace(['\\'], "/").replace("%5C", "/").replace("%5c", "/");
    let lower = value.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return browser_policy::is_public_http_url(raw).then(|| Source::Web(raw.to_owned()));
    }
    if value.is_empty() || value.starts_with("//") || value.chars().any(char::is_control) {
        return None;
    }
    let path = match lower.strip_prefix("file://") {
        Some(_) => {
            let rest = &value[7..];
            let (host, path) = rest.split_once('/').map_or((rest, ""), |(h, p)| (h, p));
            if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
                return None;
            }
            let path = format!("/{path}");
            if path.len() > 3 && path.as_bytes()[2] == b':' { path[1..].to_owned() } else { path }
        }
        None => value,
    };
    let path = decode(&path)?;
    if browser_policy::is_raw_unc_href(&path) || browser_policy::is_unc_or_device_path(&path) {
        return None;
    }
    let drive = path.len() > 2 && path.as_bytes()[1] == b':' && path.as_bytes()[0].is_ascii_alphabetic() && matches!(path.as_bytes()[2], b'/' | b'\\');
    if !drive && path.split_once(':').is_some_and(|(scheme, _)| !scheme.is_empty() && scheme.chars().all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))) {
        return None;
    }
    let ext = path.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase())?;
    if !IMAGE_TYPES.contains(&ext.as_str()) {
        return None;
    }
    if drive || path.starts_with('/') {
        let (dir, name) = path.rsplit_once('/')?;
        let dir = if dir.is_empty() || dir.ends_with(':') { format!("{dir}/") } else { dir.to_owned() };
        return Some(Source::File { directory: dir, path: name.to_owned() });
    }
    Some(Source::File { directory: directory?.to_owned(), path })
}

/// The host to ask a favicon for: a public name, not GitHub's (it keeps its mark), nor a
/// reserved, local, credentialed, or private one (`publicFaviconHost`, `privateFaviconSuffix`).
pub(super) fn favicon_host(url: &str) -> Option<String> {
    if !browser_policy::is_public_http_url(url) {
        return None;
    }
    let rest = url.split_once("://").filter(|(s, _)| s.eq_ignore_ascii_case("http") || s.eq_ignore_ascii_case("https"))?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.split(':').next()?.to_ascii_lowercase();
    if host == "github.com" || host == "home.arpa" || host.ends_with(".home.arpa") {
        return None;
    }
    const PRIVATE: [&str; 9] = [".alt", ".example", ".internal", ".invalid", ".local", ".localhost", ".onion", ".test", ".ts.net"];
    if PRIVATE.iter().any(|s| host.ends_with(s)) {
        return None;
    }
    let labels: Vec<&str> = host.split('.').collect();
    let tld = labels.last()?;
    let public = labels.len() >= 2
        && (2..=63).contains(&tld.len())
        && tld.chars().all(|c| c.is_ascii_lowercase())
        && labels.iter().all(|l| !l.is_empty() && l.len() <= 63 && !l.starts_with('-') && !l.ends_with('-') && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
    public.then(|| authority.to_ascii_lowercase())
}

pub(super) fn encode(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let (mut out, mut i) = (Vec::with_capacity(bytes.len()), 0);
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            out.push(u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok().filter(|p| !p.chars().any(char::is_control) && !p.starts_with("//"))
}