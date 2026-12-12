//! Mobile safe-area, keyboard-inset, and edge-to-edge panel bleed geometry for `super::shell`.
//!
//! Official references:
//! - `packages/app/src/runtime/platform/keyboard.ts:17-24` (drop bottom safe-area inset while the
//!   software keyboard resizes the layout viewport)
//! - `packages/app/src/shell/shell.tsx:309-311,389-401` (mobile shell bleed and panel margins)
//! - `packages/app/src/shell/titlebar/titlebar.tsx:208,220,795` (bottom mobile titlebar height
//!   `calc(28px + max(8px, safe_area_bottom))`)
//! - `packages/app/src/composer/editor/editor.tsx:158,1063-1069` (touch action bar clearance)
//!
//! Deliberate improvement over official: when `touch_bar` is hidden on a session conversation,
//! official stacks `34px` safe area + `12px` dock padding + `1px` `#root` padding (`47px` dead
//! space below the unfocused composer or `"Session location unavailable"` card). Because
//! `composer-dock` already adds `DOCK_SIDE` (`12 pt`) of bottom padding, we clamp the total
//! bottom clearance below the card to `HOME_INDICATOR_CLEAR` (`21 pt`: symmetric `8 pt` below /
//! `5 pt` home indicator pill / `8 pt` above pill — identical to Apple's `21 pt` landscape safe
//! area, clearing even iPhone 15/16 Pro's `R = 55 pt` display corner by `6.59 pt` for a
//! `12 pt`-inset card with `10 pt` bottom corners). Edge-to-edge routes without `composer-dock`
//! (`Home`, `Terminal`, `Files`, `Changes`, `Settings`, `Automations`, `Draft`, session error
//! panels, or the debug status bar) keep the full `bar_inset_b` (`34 pt`) protection.

use super::chrome::WindowChrome;
use crate::{App, Route};

/// Bottom clearance for a bottom-docked composer/card above the iOS home indicator (`y = 8..13 pt`).
const HOME_INDICATOR_CLEAR: f32 = 21.0;

/// Safe-area and keyboard insets resolved before `composer::touch::bar` is built.
#[derive(Clone, Copy)]
pub(super) struct Insets {
    pub inset_l: f32,
    pub inset_r: f32,
    pub inset_b: f32,
    pub bar_inset_b: f32,
    kb_clear: f32,
    phone_bleed: bool,
}

/// Panel margins, padding, footer clearance, and web root pad derived from `Insets` once
/// `touch_bar` presence is known.
#[derive(Clone, Copy)]
pub(super) struct ShellBleed {
    pub narrow_bleed_x: bool,
    pub panel_inset_x: f32,
    pub panel_mb: f32,
    pub panel_pb: f32,
    pub foot_clear: f32,
    pub web_pad: f32,
}

impl Insets {
    /// Resolves bleeding side/bottom insets and keyboard clearance for the current frame.
    pub(super) fn new(
        safe: [f32; 4],
        raw_safe_b: f32,
        bleed: bool,
        kb: f32,
        kb_resizes: bool,
    ) -> Self {
        let [_, inset_r, inset_b, inset_l] = if bleed { safe } else { [0.0; 4] };
        let bar_inset_b = (inset_b - kb).max(0.0);
        let kb_clear = (kb - (safe[2] - inset_b)).max(0.0);
        // Keep horizontal bleed active while a host-resized WKWebView / `resizes-content`
        // keyboard zeroes `safe[2]`, so tapping the composer never shifts timeline width by 4 pt
        // or remounts `panel-frame`. Note: `inset_b > 0.0` implies `bleed == true`.
        let phone_bleed = inset_b > 0.0
            || (bleed && kb_resizes && (raw_safe_b > 0.0 || safe[0] + inset_l + inset_r > 0.0));
        Self {
            inset_l,
            inset_r,
            inset_b,
            bar_inset_b,
            kb_clear,
            phone_bleed,
        }
    }

    /// Computes panel bleed, margins, composer-foot residual padding, and `foot_clear`.
    pub(super) fn layout(
        self,
        s: &App,
        inset: f32,
        touch_bar: bool,
        bottom_slot_visible: bool,
        chrome: WindowChrome,
    ) -> ShellBleed {
        let narrow_bleed_x =
            chrome.narrow && !bottom_slot_visible && !chrome.bottom && self.phone_bleed;
        let panel_bleed_bottom = narrow_bleed_x && !touch_bar;
        let session_composer_foot = panel_bleed_bottom
            && !s.settings_open()
            && !*s.diag.debug
            && matches!(
                &*s.route,
                Route::Session { id, .. }
                    if s.narrow_view() == crate::narrow::machine::CONVERSATION
                        && crate::session_state::view(s, id) == crate::session_state::View::Session
            );
        let panel_inset_x = if narrow_bleed_x { 0.0 } else { inset };
        let panel_mb = if narrow_bleed_x {
            0.0
        } else if chrome.bottom {
            8.0 + chrome.foot()
        } else {
            (8.0 - self.bar_inset_b).max(0.0)
        };
        let panel_pb = if !panel_bleed_bottom {
            0.0
        } else if session_composer_foot {
            (self.bar_inset_b.min(HOME_INDICATOR_CLEAR) - super::DOCK_SIDE).max(0.0)
        } else {
            self.bar_inset_b
        };
        let foot_clear = if touch_bar || panel_bleed_bottom {
            self.kb_clear
        } else if chrome.bottom {
            // `titlebar.rs` already keeps 8 pt below its 28 pt controls; add only the remainder so
            // total clearance matches `titlebar.tsx:208` (`calc(28px + max(8px, safe_area_bottom))`).
            (self.bar_inset_b - 8.0).max(0.0).max(self.kb_clear)
        } else {
            self.inset_b.max(self.kb_clear)
        };
        let web_pad = if narrow_bleed_x { 0.0 } else { 1.0 };
        ShellBleed {
            narrow_bleed_x,
            panel_inset_x,
            panel_mb,
            panel_pb,
            foot_clear,
            web_pad,
        }
    }
}
