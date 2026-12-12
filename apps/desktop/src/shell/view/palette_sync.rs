//! Per-window palette, contrast, readability, and `RenderTier` thread-local sync shared between
//! `view::app` and isolated `RetainedRegion` builders.

use rune::Cx;

use crate::App;
use crate::palette::{Pal, pal};

/// Active shared palette paired with an RAII guard restoring the thread-local `RenderTier`.
#[must_use]
pub(crate) struct WindowPalette {
    pal: std::sync::Arc<Pal>,
    _render_tier: opencode_ui::style::RenderTierGuard,
}

impl WindowPalette {
    /// Retained-safe counterpart to [`sync_window_palette`]: syncs per-window DPI, theme,
    /// contrast, readability, reduced motion, and `RenderTier` thread-locals while omitting
    /// `cx.a11y_active()` (reusing the window's latched `opencode_ui::style::a11y_active()`
    /// set in root `view::app()`) so isolated `RetainedRegion` splices never trip
    /// `RetainedFallbackReason::WindowSettingsChanged`.
    pub(crate) fn sync_retained(s: &App, cx: &Cx<App>) -> Self {
        sync_retained_window_palette(s, cx)
    }
}

impl std::ops::Deref for WindowPalette {
    type Target = Pal;
    #[inline]
    fn deref(&self) -> &Pal { &self.pal }
}

/// Syncs per-window DPI, active theme, system contrast, readability, and accessibility
/// thread-locals for `cx` in root `view::app()` and returns the active shared palette with a
/// scoped `RenderTierGuard`.
pub(crate) fn sync_window_palette(s: &App, cx: &Cx<App>) -> WindowPalette {
    opencode_ui::style::set_a11y_active(cx.a11y_active());
    sync_retained_window_palette(s, cx)
}

/// Syncs per-window DPI, active theme, system contrast, and readability thread-locals for `cx`
/// inside isolated `RetainedRegion` builders without reading `cx.a11y_active()` (which marks
/// `a11y_read` and forces `RetainedFallbackReason::WindowSettingsChanged`), reusing the latched
/// `opencode_ui::style::a11y_active()` written by root `view::app()`.
pub(crate) fn sync_retained_window_palette(s: &App, cx: &Cx<App>) -> WindowPalette {
    session_view::scroller::set_device_scale(cx.env().scale);
    opencode_ui::keycap::set_scale(cx.env().scale);
    // A system contrast theme paints the app in its colours alone, whatever theme is picked.
    match cx.system_contrast() {
        Some(c) => crate::themes::set_active(crate::themes::contrast(&c)),
        None => crate::themes::set_active(s.effective_theme_id()),
    }
    // macOS's Increase Contrast keeps the theme and draws its highlights as edges.
    crate::themes::set_raised_contrast(cx.system_increased_contrast());
    let dilated = matches!(s.settings.text_renderer.mode(), Some(rune::FontSmoothing::On | rune::FontSmoothing::Windfoil));
    opencode_ui::readability::set_frame(s.settings.readability(), dilated);
    opencode_ui::odometer::set_reduced_motion(s.effective_reduced_motion(cx.system_reduced_motion()));
    let _render_tier = opencode_ui::style::enter_render_tier(cx.render_tier());
    WindowPalette { pal: pal(s.dark(cx)), _render_tier }
}
