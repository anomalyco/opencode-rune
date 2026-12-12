//! Untracked O(1) idle gate predicate for `"browser.poll"` (`SKIP_BROWSER_IDLE`).
//!
//! Skips `"browser.poll"` when the embedded browser engine is disconnected, zero browser tabs,
//! plugin embeds, and inline PDF previews exist, and zero pending cookie jobs, extension syncs,
//! app-link reviews, prompts, permissions, or engine open requests are waiting — while waking
//! immediately (`0 ms`) the instant any browser tab, embed, PDF, or browser command arrives.

use crate::App;

/// True when `"browser.poll"` has active or pending work that must not be skipped.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn is_active(s: &App, now_clock: f64) -> bool {
    let b = rune::Tracked::untracked(&s.workspace_panes.browser);
    let host = &b.host;
    let (connected, _) = host.engine_state_flags();
    if connected || !host.tabs().is_empty() {
        return true;
    }
    let sl = &s.kernel.slots;
    if sl
        .try_untracked(&crate::plugin_host::native::embeds::EMBEDS)
        .is_some_and(|e| !e.entries.is_empty() || !e.pending_cdp.is_empty())
        || !crate::surfaces::files::pdf::is_empty(s)
    {
        return true;
    }
    // Verify required browser slots are registered before delegating to `is_browser_poll_quiet`
    // (which covers pending cookies, extension applies/notifications, app links, open requests,
    // overlays, prompts, site permissions, and `poll_wake` deadlines).
    if sl.try_untracked(&crate::surfaces::browser::extensions::BROWSER_EXTENSIONS).is_none()
        || sl.try_untracked(&crate::panels::SIDE).is_none()
        || sl.try_untracked(&crate::plugin_host::native::embeds::EMBEDS).is_none()
        || sl.try_untracked(&crate::surfaces::browser::prompts::BROWSER_PROMPTS).is_none()
    {
        return true;
    }
    !crate::surfaces::browser::poll_fast::is_browser_poll_quiet(
        s,
        rune::time::Instant::now(),
        now_clock,
    )
}

#[cfg(target_arch = "wasm32")]
pub(super) fn is_active(_: &App, _: f64) -> bool {
    false
}
