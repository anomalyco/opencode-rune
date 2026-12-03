//! Classification of CEF `OnAcceleratedPaint` textures (`content_rect` vs `coded_size` and
//! `source_size`) plus the explicit per-tab repaint recovery state machine.
//!
//! Chromium's `viz::FrameSinkVideoCapturerImpl` captures compositor frames into a pooled texture
//! (`coded_size`) that can temporarily lag behind a viewport resize:
//! - Shrinking the viewport places the new unscaled frame centered inside the older larger
//!   texture (`content_rect.size == source_size`, `content_rect.origin != (0, 0)`) with opaque
//!   `#000000` pillarbox/letterbox margins. Extracting `content_rect` yields crisp 1:1 pixels
//!   immediately with zero black borders.
//! - Expanding the viewport causes the capturer to downscale the larger compositor frame into
//!   the older smaller texture (`content_rect.size != source_size`) with `#000000` letterbox
//!   bars. Skipping that transient frame keeps the host's previous unscaled frame pinned until
//!   the reallocated texture lands, preventing rubber-banding and black bars.

use std::time::{Duration, Instant};

use cef::AcceleratedPaintInfo;

/// Pixel rectangle inside a CEF accelerated paint texture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FrameRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Classification of a CEF `OnAcceleratedPaint` texture relative to Chromium's
/// `FrameSinkVideoCapturer` `content_rect` and `source_size`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PaintFrame {
    /// The entire texture contains 1:1 unscaled page content (`CopyResource` fast path).
    Full,
    /// Unscaled 1:1 page content occupies a strict sub-rectangle inside a larger pooled
    /// texture (shrink pillarbox/letterbox with `#000000` margins outside `content_rect`).
    Cropped(FrameRect),
    /// The capturer scaled the source compositor frame into a mismatched capture texture
    /// (e.g. downscaled an expanded viewport with `#000000` letterbox bars). Skip presenting
    /// this transient frame so the host keeps the last 1:1 frame until the reallocated buffer
    /// arrives.
    ScaledDrop,
}

/// Delay before requesting a fallback repaint after skipping a transient scaled/padded
/// resize frame, in case Chromium does not deliver a follow-up frame on its own.
const SCALED_REPAINT_DELAY: Duration = Duration::from_millis(16);

/// Explicit per-tab repaint recovery state machine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum RepaintNeed {
    #[default]
    Idle,
    /// Every texture slot in the ring was unread; repaint once the host frees one.
    #[cfg_attr(not(windows), allow(dead_code))]
    WaitingForSlot,
    /// A transient scaled/padded resize frame was skipped; repaint after `after` if no
    /// crisp 1:1 frame lands first.
    WaitingForUnscaled { after: Instant },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RepaintEvent {
    /// A crisp 1:1 frame was copied/delivered.
    Delivered,
    /// Every slot in the ring was unread.
    #[cfg_attr(not(windows), allow(dead_code))]
    RingFull,
    /// A transient scaled or uncroppable padded resize frame was skipped.
    SkippedTransient { now: Instant },
    /// Poll tick checking whether a fallback `invalidate()` should fire now.
    Poll { now: Instant, has_free_slot: bool },
    /// Tab went to sleep or released its GPU ring.
    Cleared,
}

/// Pure transition function for [`RepaintNeed`]; returns `true` when the caller should call
/// `host.invalidate(PaintElementType::default())`.
pub(crate) fn step_repaint(state: &mut RepaintNeed, event: RepaintEvent) -> bool {
    match (*state, event) {
        (_, RepaintEvent::Delivered | RepaintEvent::Cleared) => {
            *state = RepaintNeed::Idle;
            false
        }
        (_, RepaintEvent::RingFull) => {
            *state = RepaintNeed::WaitingForSlot;
            false
        }
        (RepaintNeed::WaitingForUnscaled { .. }, RepaintEvent::SkippedTransient { .. }) => {
            // Preserve the earliest deadline so consecutive transient frames during a drag
            // cannot starve fallback recovery.
            false
        }
        (_, RepaintEvent::SkippedTransient { now }) => {
            *state = RepaintNeed::WaitingForUnscaled { after: now + SCALED_REPAINT_DELAY };
            false
        }
        (RepaintNeed::WaitingForSlot, RepaintEvent::Poll { has_free_slot: true, .. }) => {
            *state = RepaintNeed::Idle;
            true
        }
        (RepaintNeed::WaitingForUnscaled { after }, RepaintEvent::Poll { now, has_free_slot: true })
            if now >= after =>
        {
            *state = RepaintNeed::Idle;
            true
        }
        _ => false,
    }
}

/// Classifies `info`'s `content_rect` against `tex_w x tex_h` and `source_size` so resize-time
/// pillarboxes are cropped to 1:1 pixels and downscaled letterboxed frames are skipped.
pub(crate) fn classify(info: &AcceleratedPaintInfo, tex_w: u32, tex_h: u32) -> PaintFrame {
    let cr = &info.extra.content_rect;
    if cr.width <= 0 || cr.height <= 0 {
        return PaintFrame::Full;
    }
    if info.extra.has_source_size != 0 {
        let src = &info.extra.source_size;
        if src.width > 0
            && src.height > 0
            && ((cr.width - src.width).abs() > 1 || (cr.height - src.height).abs() > 1)
        {
            return PaintFrame::ScaledDrop;
        }
    }
    if cr.x < 0 || cr.y < 0 {
        return PaintFrame::ScaledDrop;
    }
    let (x, y, w, h) = (cr.x as u32, cr.y as u32, cr.width as u32, cr.height as u32);
    if x.saturating_add(w) > tex_w || y.saturating_add(h) > tex_h {
        return PaintFrame::ScaledDrop;
    }
    if x == 0 && y == 0 && w == tex_w && h == tex_h {
        PaintFrame::Full
    } else {
        PaintFrame::Cropped(FrameRect { x, y, width: w, height: h })
    }
}

#[cfg_attr(target_os = "linux", allow(dead_code))]
pub(crate) fn trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("OPENCODE_BROWSER_FRAME_TRACE").is_ok_and(|v| !v.is_empty() && v != "0")
    })
}