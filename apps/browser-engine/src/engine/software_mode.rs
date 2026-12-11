//! Cross-platform software OSR mode and bounded first-displayable-frame watchdog for `EngineManager`.
//!
//! Tracks whether the engine renders tabs via accelerated shared textures or software BGRA
//! (`shared_texture_enabled = 0`) and enforces a bounded one-shot downgrade when a visible
//! accelerated tab expecting content fails to deliver an accepted/displayable frame within
//! `ACCEL_FAIL_DELAY` (3 s, nudging once with `invalidate` at 1.5 s). Resets cleanly on
//! visibility loss or host/generation reset, disarms permanently once any accepted frame arrives
//! (never reloading static pages), and never loops.

use std::sync::atomic::Ordering;
#[cfg(not(target_os = "linux"))]
use std::time::Duration;
use std::time::Instant;

use cef::{ImplBrowserHost, PaintElementType};

use super::EngineManager;
use super::lifecycle::{LifecycleMode, TabRenderMode};

#[cfg(not(target_os = "linux"))]
const ACCEL_NUDGE_DELAY: Duration = Duration::from_millis(1500);
#[cfg(not(target_os = "linux"))]
const ACCEL_FAIL_DELAY: Duration = Duration::from_millis(3000);

/// Engine-wide OSR presentation mode (one-way `Accelerated -> Software`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RenderTransportMode {
    Accelerated,
    Software,
}

#[cfg(not(target_os = "linux"))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum FirstFrameWatchdog {
    #[default]
    Idle,
    Waiting {
        generation: u64,
        nudge_at: Instant,
        fail_at: Instant,
        nudged: bool,
    },
    Delivered,
    Tripped,
}

#[cfg(not(target_os = "linux"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WatchdogEffect {
    None,
    NudgeInvalidate,
    DowngradeToSoftware,
}

#[cfg(not(target_os = "linux"))]
impl FirstFrameWatchdog {
    fn wake_at(self) -> Option<Instant> {
        match self {
            Self::Waiting { nudge_at, nudged: false, .. } => Some(nudge_at),
            Self::Waiting { fail_at, nudged: true, .. } => Some(fail_at),
            Self::Idle | Self::Delivered | Self::Tripped => None,
        }
    }

    fn poll(
        &mut self,
        now: Instant,
        has_visible_accel_tab: bool,
        generation: u64,
        accepted_frame_seen: bool,
    ) -> WatchdogEffect {
        if accepted_frame_seen {
            *self = Self::Delivered;
            return WatchdogEffect::None;
        }
        match *self {
            Self::Delivered | Self::Tripped => WatchdogEffect::None,
            Self::Idle if has_visible_accel_tab => {
                *self = Self::Waiting {
                    generation,
                    nudge_at: now + ACCEL_NUDGE_DELAY,
                    fail_at: now + ACCEL_FAIL_DELAY,
                    nudged: false,
                };
                WatchdogEffect::None
            }
            Self::Idle => WatchdogEffect::None,
            Self::Waiting { .. } if !has_visible_accel_tab => {
                *self = Self::Idle;
                WatchdogEffect::None
            }
            Self::Waiting { generation: prev, .. } if prev != generation => {
                *self = Self::Waiting {
                    generation,
                    nudge_at: now + ACCEL_NUDGE_DELAY,
                    fail_at: now + ACCEL_FAIL_DELAY,
                    nudged: false,
                };
                WatchdogEffect::None
            }
            Self::Waiting { fail_at, .. } if now >= fail_at => {
                *self = Self::Tripped;
                WatchdogEffect::DowngradeToSoftware
            }
            Self::Waiting { generation, nudge_at, fail_at, nudged: false } if now >= nudge_at => {
                *self = Self::Waiting { generation, nudge_at, fail_at, nudged: true };
                WatchdogEffect::NudgeInvalidate
            }
            Self::Waiting { .. } => WatchdogEffect::None,
        }
    }
}

/// Engine-wide software-mode state + bounded first-displayable-frame watchdog generation.
pub(crate) struct SoftwareModeState {
    mode: RenderTransportMode,
    generation: u64,
    #[cfg(not(target_os = "linux"))]
    watchdog: FirstFrameWatchdog,
}

impl SoftwareModeState {
    pub(crate) fn new(initial_software: bool) -> Self {
        crate::input_fps::set_software_mode(initial_software);
        let mode = if initial_software {
            RenderTransportMode::Software
        } else {
            RenderTransportMode::Accelerated
        };
        #[cfg(not(target_os = "linux"))]
        let watchdog = if initial_software {
            FirstFrameWatchdog::Tripped
        } else {
            FirstFrameWatchdog::Idle
        };
        Self {
            mode,
            generation: 1,
            #[cfg(not(target_os = "linux"))]
            watchdog,
        }
    }

    pub(crate) fn is_software(&self) -> bool {
        self.mode == RenderTransportMode::Software
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// Resets the bounded deadline cleanly on host reconnect while still awaiting first frame.
    pub(crate) fn note_host_reset(&mut self) {
        self.generation = self.generation.wrapping_add(1).max(1);
    }

    /// One-way transition to software OSR mode; returns `true` only on the first transition.
    pub(crate) fn mark_software(&mut self) -> bool {
        if self.mode == RenderTransportMode::Software {
            return false;
        }
        self.mode = RenderTransportMode::Software;
        #[cfg(not(target_os = "linux"))]
        {
            self.watchdog = FirstFrameWatchdog::Tripped;
        }
        crate::input_fps::set_software_mode(true);
        true
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn wake_at(&self) -> Option<Instant> {
        self.watchdog.wake_at()
    }
}

impl EngineManager {
    /// Clamps every awake tab's windowless frame rate after entering software OSR mode so
    /// software visual production stays bounded to `input_fps::SOFTWARE_MAX_FPS`.
    pub(super) fn clamp_awake_tabs_fps(&self) {
        for (&tab_id, t) in &self.tabs {
            if t.render_mode.is_awake() {
                t.host.set_windowless_frame_rate(crate::input_fps::pane_fps(tab_id));
            }
        }
    }

    fn invalidate_visible_accel_tabs(&self) {
        for t in self.tabs.values() {
            let has_accel = {
                #[cfg(any(windows, target_os = "linux"))]
                { t.frames.is_some() }
                #[cfg(target_os = "macos")]
                { !self.software_mode.is_software() }
            };
            if has_accel
                && !t.is_popup
                && t.awake.load(Ordering::Acquire)
                && t.render_mode == TabRenderMode::Visible
            {
                t.host.invalidate(PaintElementType::default());
            }
        }
    }

    /// Steps the bounded first-displayable-frame watchdog on all platforms.
    pub(super) fn poll_software_watchdog(&mut self, now: Instant) {
        #[cfg(target_os = "linux")]
        {
            let has_visible_accel_tab = self.transport.uses_shared_texture()
                && self.tabs.values().any(|t| {
                    t.frames.is_some()
                        && !t.is_popup
                        && t.awake.load(Ordering::Acquire)
                        && t.render_mode == TabRenderMode::Visible
                });
            match self.accel_watchdog.poll(
                now,
                has_visible_accel_tab,
                self.software_mode.generation(),
                self.transport.seen_accelerated_paint(),
            ) {
                crate::dmabuf_frames::WatchdogEffect::None => {}
                crate::dmabuf_frames::WatchdogEffect::NudgeInvalidate => {
                    self.invalidate_visible_accel_tabs();
                }
                crate::dmabuf_frames::WatchdogEffect::FailToBgra => {
                    self.frames_failed(crate::dmabuf_frames::Failure::Read(
                        "Chromium delivered no accepted accelerated frame within 3s".into(),
                    ));
                }
            }
        }
        #[cfg(windows)]
        {
            let Some(gpu) = self.gpu.as_ref() else {
                return;
            };
            let has_visible_accel_tab = !self.software_mode.is_software()
                && self.tabs.values().any(|t| {
                    t.frames.is_some()
                        && !t.is_popup
                        && t.awake.load(Ordering::Acquire)
                        && t.render_mode == TabRenderMode::Visible
                });
            let accepted = gpu.seen_accepted_frame();
            let generation = self.software_mode.generation;
            match self.software_mode.watchdog.poll(now, has_visible_accel_tab, generation, accepted) {
                WatchdogEffect::None => {}
                WatchdogEffect::NudgeInvalidate => self.invalidate_visible_accel_tabs(),
                WatchdogEffect::DowngradeToSoftware => {
                    self.downgrade_to_software_mode(
                        "Windows D3D11 delivered no accepted accelerated frame within 3s",
                    );
                }
            }
        }
        #[cfg(target_os = "macos")]
        {
            if self.software_mode.is_software() {
                return;
            }
            let has_visible_accel_tab = self.tabs.values().any(|t| {
                !t.is_popup
                    && t.awake.load(Ordering::Acquire)
                    && t.render_mode == TabRenderMode::Visible
            });
            let accepted = crate::handlers::seen_macos_accepted_frame();
            let generation = self.software_mode.generation;
            match self.software_mode.watchdog.poll(now, has_visible_accel_tab, generation, accepted) {
                WatchdogEffect::None => {}
                WatchdogEffect::NudgeInvalidate => self.invalidate_visible_accel_tabs(),
                WatchdogEffect::DowngradeToSoftware => {
                    self.downgrade_to_software_mode(
                        "macOS IOSurface delivered no accepted accelerated frame within 3s",
                    );
                }
            }
        }
    }

    /// One-shot downgrade from accelerated shared textures to software BGRA OSR (`shared_texture_enabled = 0`)
    /// on Windows and macOS, preserving every open tab's URL, viewport, isolation context, preview grant,
    /// zoom, and completed downloads. Never loops.
    #[cfg(not(target_os = "linux"))]
    pub(super) fn downgrade_to_software_mode(&mut self, reason: &str) {
        if !self.software_mode.mark_software() {
            return;
        }
        eprintln!("browser engine: switching to software OSR ({reason})");
        #[cfg(windows)]
        {
            self.gpu = None;
        }
        self.reopen_tabs_for_transport_change();
        self.clamp_awake_tabs_fps();
    }

    /// Reopens all live tabs cleanly under the engine's current transport (used once on Linux
    /// `TransportEffect::ReopenTabs` and on Windows/macOS one-shot software downgrade), preserving
    /// URL, viewport, isolation context, preview spec, zoom, and completed downloads.
    pub(super) fn reopen_tabs_for_transport_change(&mut self) {
        let ids: Vec<u64> = self.tabs.keys().copied().collect();
        for tab_id in ids {
            let Some(tab) = self.tabs.remove(&tab_id) else {
                continue;
            };
            // Gate the closing render handler before reopening the same `tab_id` so a late
            // accelerated paint cannot race against the new software BGRA browser.
            tab.awake.store(false, Ordering::Release);
            self.release_preview(tab_id, tab.preview.as_ref());
            let was_agent = tab.prompts.agent_driven.load(Ordering::Acquire);
            self.permissions.on_tab_closed(tab_id);
            tab.menu.cancel_all();
            tab.prompts.dismiss_all();
            tab.download_alive.store(false, Ordering::Release);
            tab.host.close_browser(1);
            if self.downloads.has_tab_files(tab_id) {
                let gens = self.hibernated_downloads.entry(tab_id).or_default();
                gens.extend(tab.prior_download_gens);
                gens.push(tab.download_gen);
            } else {
                self.downloads.close_tab(tab_id, tab.download_gen);
                for old_gen in tab.prior_download_gens {
                    self.downloads.close_tab(tab_id, old_gen);
                }
            }
            if !tab.isolated
                && !tab.is_popup
                && let Some(ext) = &mut self.extensions
            {
                ext.on_tab_closed(tab_id);
            }
            self.release_tab_context(tab_id);
            let (url, prev_zoom) = {
                let snap = tab.snap.lock().unwrap();
                (snap.url.clone(), snap.zoom)
            };
            let v = tab.view_state.lock().unwrap().clone();
            let roots = tab.file_roots.lock().unwrap().clone();
            let allow_ext = tab.allow_extension_pages && !was_agent;
            let ctx = tab.context.clone();
            let focused = match self.lifecycle_mode {
                LifecycleMode::Explicit => self.focused_tab == Some(tab_id),
                LifecycleMode::Legacy => tab.shown,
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
            if let Some(reopened) = self.tabs.get(&tab_id) {
                if (prev_zoom - 1.0).abs() > 0.001 {
                    let level = prev_zoom.max(0.25).ln() / 1.2f64.ln();
                    reopened.host.set_zoom_level(level);
                    reopened.snap.lock().unwrap().zoom = prev_zoom;
                }
            } else {
                self.release_tab_context(tab_id);
            }
        }
    }
}
