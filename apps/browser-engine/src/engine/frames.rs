//! Frame-pacing and Linux dmabuf recovery helpers for `EngineManager` (moved verbatim from
//! `engine.rs` to keep `engine.rs` below the 1,500-line guardrail).

#[cfg(target_os = "linux")]
use std::sync::atomic::Ordering;

use cef::ImplBrowserHost;
use cef::PaintElementType;

use super::EngineManager;

impl EngineManager {
    /// Updates the display-matched off-screen frame rate on all live non-boosted tabs.
    pub(super) fn set_frame_rate(&self, fps: u32) {
        let Some(clamped) = crate::input_fps::set_pane_fps(fps) else { return };
        for (&tab_id, t) in &self.tabs {
            if t.render_mode.is_awake() && !crate::input_fps::is_boosted(tab_id) {
                t.host.set_windowless_frame_rate(clamped);
            }
        }
    }

    /// Whether a tab waits for a free texture slot or a fallback resize repaint (`poll_frames`).
    pub fn waits_for_texture(&self) -> bool {
        #[cfg(windows)]
        return self
            .tabs
            .values()
            .any(|t| t.frames.as_ref().is_some_and(|ring| ring.lock().unwrap().waits_for_repaint()));
        #[cfg(target_os = "linux")]
        return self
            .tabs
            .values()
            .any(|t| t.frames.as_ref().is_some_and(|ring| ring.lock().unwrap().waits_for_repaint()));
        #[cfg(target_os = "macos")]
        return self
            .tabs
            .values()
            .any(|t| *t.frames.lock().unwrap() != crate::frame_crop::RepaintNeed::Idle);
    }

    /// Prunes retired shared textures and runs fallback repaints for tabs waiting on a free
    /// texture slot or an unscaled post-resize frame.
    pub fn poll_frames(&mut self) {
        let now = std::time::Instant::now();
        crate::input_fps::relax(now);
        #[cfg(windows)]
        for t in self.tabs.values() {
            let Some(ring) = &t.frames else { continue };
            if ring.lock().unwrap().poll_repaint(now) {
                t.host.invalidate(PaintElementType::default());
            }
        }
        #[cfg(target_os = "linux")]
        for t in self.tabs.values() {
            let Some(ring) = &t.frames else { continue };
            if ring.lock().unwrap().poll_repaint(now) {
                t.host.invalidate(PaintElementType::default());
            }
        }
        #[cfg(target_os = "macos")]
        for t in self.tabs.values() {
            if crate::frame_crop::step_repaint(
                &mut t.frames.lock().unwrap(),
                crate::frame_crop::RepaintEvent::Poll { now, has_free_slot: true },
            ) {
                t.host.invalidate(PaintElementType::default());
            }
        }
    }

    /// Linux: runs tab `tab_id`'s frame effects.
    #[cfg(target_os = "linux")]
    pub(super) fn run_frames(&self, tab_id: u64, effects: Vec<crate::dmabuf_frames::Effect>) {
        let host = self.tabs.get(&tab_id).map(|t| &t.host);
        let events = self.events.clone();
        crate::dmabuf_frames::run(effects, tab_id, &self.out_tx, host, &move |f| {
            let _ = events.send(crate::Event::FramesFailed(f));
        });
    }

    /// Linux: frames can't come the way they do; the engine's transport moves on.
    #[cfg(target_os = "linux")]
    pub fn frames_failed(&mut self, failure: crate::dmabuf_frames::Failure) {
        use crate::dmabuf_frames::{Event, TransportEffect};
        match self.transport.step(failure) {
            Some(TransportEffect::ReadBackTabs) => {
                for (&tab_id, t) in &self.tabs {
                    let Some(ring) = &t.frames else { continue };
                    self.run_frames(tab_id, ring.lock().unwrap().step(Event::ReadBack));
                }
            }
            Some(TransportEffect::ReopenTabs) => {
                let ids: Vec<u64> = self.tabs.keys().copied().collect();
                for tab_id in ids {
                    let Some(tab) = self.tabs.remove(&tab_id) else { continue };
                    // Gate the closing render handler before reopening the same `tab_id` so a late
                    // accelerated paint cannot race against the new BGRA browser.
                    tab.awake.store(false, Ordering::Release);
                    self.release_preview(tab_id, tab.preview.as_ref());
                    let was_agent = tab.prompts.agent_driven.load(Ordering::Acquire);
                    self.permissions.on_tab_closed(tab_id);
                    tab.menu.cancel_all();
                    tab.prompts.dismiss_all();
                    tab.download_alive.store(false, Ordering::Release);
                    tab.host.close_browser(1);
                    self.downloads.close_tab(tab_id, tab.download_gen);
                    for old_gen in tab.prior_download_gens {
                        self.downloads.close_tab(tab_id, old_gen);
                    }
                    if !tab.isolated && !tab.is_popup
                        && let Some(ext) = &mut self.extensions
                    {
                        ext.on_tab_closed(tab_id);
                    }
                    self.release_tab_context(tab_id);
                    let url = tab.snap.lock().unwrap().url.clone();
                    let v = tab.view_state.lock().unwrap().clone();
                    let roots = tab.file_roots.lock().unwrap().clone();
                    let allow_ext = tab.allow_extension_pages && !was_agent;
                    let ctx = tab.context.clone();
                    let focused = match self.lifecycle_mode {
                        super::lifecycle::LifecycleMode::Explicit => self.focused_tab == Some(tab_id),
                        super::lifecycle::LifecycleMode::Legacy => tab.shown,
                    };
                    self.open_tab(
                        tab_id,
                        &url,
                        v.width_pt,
                        v.height_pt,
                        v.scale,
                        focused,
                        roots,
                        ctx,
                        tab.preview_spec,
                        was_agent,
                        tab.isolated,
                        allow_ext,
                        tab.is_popup,
                        None,
                    );
                    if !self.tabs.contains_key(&tab_id) {
                        self.release_tab_context(tab_id);
                    }
                }
            }
            None => {}
        }
    }
}
