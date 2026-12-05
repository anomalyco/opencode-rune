//! Per-window live performance monitor glue over `rune-perf-monitor`.
//!
//! Zero duplicated histogram, stage-unwind, cache, or OS memory math: every statistic comes
//! directly from [`rune_perf_monitor::WindowMonitor`] and the shared [`process`] sampler.
//!
//! - Stored per-window in [`PERF`] (`opencode_kernel::StateSlots`), never in a thread-local
//!   singleton, so multi-window freeze/clear/input stay completely isolated.
//! - Collection gates strictly on whether `perf:main` is actually displayed in a visible,
//!   non-narrow session window (not `onFocus` or stored `tab_state == 3` alone).
//! - Publication is capped at `<= 4 Hz` (`250 ms`) piggybacked on already-running turns, with at
//!   most one non-rearming idle-settle wake so `App::on_rest` runs undisturbed at 10 s.

#![forbid(unsafe_code)]

pub mod process;
pub mod scenes;
pub mod snapshot;

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use opencode_kernel::Slot;
use rune::time::Instant;
use rune::{FrameGate, FrameObservation, Tx};
use rune_perf_monitor::{
    CacheCounts, Capture, Control, MonitorConfig, SamplingLease, WindowMonitor,
};

use crate::App;
use crate::panels::tabs::{session_pane_tab, session_tab_pane};
use crate::panels::{SessionPane, bottom_open, side_open};

use self::snapshot::{PerfActivity, PerfProcess, PerfSnapshot, project_window};

/// Maximum publication rate to JS (`4 Hz` ceiling, never a repeating clock).
const PUBLISH_INTERVAL: Duration = Duration::from_millis(250);

/// Single non-rearming settle delay so `Active` transitions to `Idle` once drawing stops.
const IDLE_SETTLE_SECS: f64 = 2.15;

/// Built-in performance panel key in `SessionTabs`.
pub const PANEL_KEY: &str = "perf:main";

/// Per-window slot holding this window's isolated performance monitor state.
pub static PERF: Slot<WindowPerf> = Slot::new();

/// Shared UI-thread handle connecting a window's `.on_frame_observation_when` closure directly
/// to that exact window's [`WindowPerf`] slot.
#[derive(Clone)]
pub struct WindowHandle {
    core: Rc<RefCell<MonitorCore>>,
}

struct MonitorCore {
    config: MonitorConfig,
    monitor: WindowMonitor,
    raw_gen: u64,
    was_armed: bool,
    trigger_fired: bool,
}

impl WindowHandle {
    pub fn new() -> Self {
        let config = MonitorConfig::default();
        let monitor = WindowMonitor::new(config).expect("default MonitorConfig is valid");
        Self {
            core: Rc::new(RefCell::new(MonitorCore {
                config,
                monitor,
                raw_gen: 0,
                was_armed: false,
                trigger_fired: false,
            })),
        }
    }

    pub fn gate(&self) -> FrameGate {
        self.core.borrow().monitor.gate()
    }

    /// Invoked from Rune's `.on_frame_observation_when` callback on the UI thread.
    /// Zero allocations, zero JS/JSON, zero redraw requests.
    pub fn observe(&self, event: FrameObservation<'_>) {
        let Ok(mut core) = self.core.try_borrow_mut() else {
            return;
        };
        let is_encoded = matches!(event, FrameObservation::Encoded(_));
        core.monitor.observe(event);
        if is_encoded {
            core.raw_gen = core.raw_gen.wrapping_add(1);
            if core.was_armed
                && core.monitor.snapshot(rune::time::now()).capture() == Capture::Frozen
            {
                core.was_armed = false;
                core.trigger_fired = true;
            }
        }
    }
}

impl Default for WindowHandle {
    fn default() -> Self {
        Self::new()
    }
}

/// Explicit per-window visibility & process-sampling demand state machine.
enum DemandState {
    Hidden,
    Visible {
        lease: Option<SamplingLease>,
        /// Retained process view captured at the moment this window froze.
        frozen_process: Option<PerfProcess>,
    },
}

impl Default for DemandState {
    fn default() -> Self {
        Self::Hidden
    }
}

/// Explicit non-rearming publication & idle-settle state machine.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum PublishState {
    #[default]
    Quiet,
    /// Scheduled exactly once after publishing a non-idle live activity so idle transitions land
    /// cleanly without a repeating timer blocking `App::on_rest`.
    ArmedSettle { due_clock: f64, scheduled: bool },
}

/// Per-window performance monitor state kept inside [`PERF`] (`opencode_kernel::StateSlots`).
pub struct WindowPerf {
    handle: WindowHandle,
    demand: DemandState,
    publish: PublishState,
    published: Option<Rc<PerfSnapshot>>,
    seeded: Option<Rc<PerfSnapshot>>,
    win_rev: u64,
    pub_rev: u64,
    last_raw_gen: u64,
    last_proc_rev: u64,
    last_published_at: Option<Instant>,
    dirty_control: bool,
    last_plugin_hits: u64,
    last_plugin_renders: u64,
}

impl Default for WindowPerf {
    fn default() -> Self {
        Self {
            handle: WindowHandle::new(),
            demand: DemandState::Hidden,
            publish: PublishState::Quiet,
            published: None,
            seeded: None,
            win_rev: 0,
            pub_rev: 0,
            last_raw_gen: 0,
            last_proc_rev: u64::MAX,
            last_published_at: None,
            dirty_control: false,
            last_plugin_hits: 0,
            last_plugin_renders: 0,
        }
    }
}

/// Installs `handle` into `app`'s [`PERF`] slot during window initialization so the window's
/// `on_frame_observation_when` closure and `Diagnostics.Perf*` services share one `WindowMonitor`.
pub fn install(app: &mut App, handle: WindowHandle) {
    let slot = app.kernel.slots.get_or_default(&PERF);
    slot.handle = handle;
}

/// Returns whether `perf:main` is **actually displayed** in `app`'s window right now.
///
/// False on Home, Automations, Draft, Settings, narrow breakpoint, minimized/hidden window,
/// New Tab cover, inactive sibling tab, collapsed Bottom dock, shut Side region, or unloaded
/// plugin. Remains true across focus loss so a visible second window keeps updating.
pub fn is_panel_displayed(app: &App) -> bool {
    if !crate::plugin_host::services::app_meta::window_visible(app) {
        return false;
    }
    if app.narrow() || app.settings_open() || app.active_session_id().is_none() {
        return false;
    }
    if !app.plugins.is_builtin_plugin("perf") {
        return false;
    }
    let Some(sid) = app.panel_session_id() else {
        return false;
    };
    let side = app.kernel.slots.get(&crate::panels::SIDE);
    let Some(st) = side.sessions.get(sid) else {
        return false;
    };
    let tabs = &st.tab_state.tabs;
    if !tabs.all.iter().any(|k| k == PANEL_KEY) {
        return false;
    }
    let pane = session_tab_pane(tabs, PANEL_KEY);
    let pane_visible = match pane {
        SessionPane::Bottom => bottom_open(app),
        SessionPane::Side | SessionPane::Split => side_open(app),
    };
    if !pane_visible {
        return false;
    }
    if side.adding.iter().any(|n| n.session_id == sid && n.pane == pane) {
        return false;
    }
    session_pane_tab(tabs, pane) == Some(PANEL_KEY)
}

/// Applies a validated `Diagnostics.PerfControl` command to `app`'s window monitor only.
/// Never starts a hidden sampler, resets process history, or touches another window.
pub fn apply_control(app: &mut App, control: Control) {
    let now = rune::time::now();
    let hits = app.plugins.hits.get();
    let renders = app.plugins.renders.get();
    let slot = app.kernel.slots.get_or_default(&PERF);
    if slot.seeded.is_some() {
        return;
    }
    let capture_after = {
        let mut core = slot.handle.core.borrow_mut();
        core.monitor.control(control, now);
        let cap = core.monitor.snapshot(now).capture();
        core.was_armed = cap == Capture::ArmedTrigger;
        core.trigger_fired = false;
        cap
    };
    if matches!(control, Control::Clear | Control::Resume | Control::Arm) {
        slot.last_plugin_hits = hits;
        slot.last_plugin_renders = renders;
    }
    if let DemandState::Visible { lease, frozen_process } = &mut slot.demand {
        if capture_after == Capture::Frozen {
            if frozen_process.is_none() {
                *frozen_process = Some(
                    slot.published
                        .as_ref()
                        .map(|p| p.process.clone())
                        .unwrap_or_else(process::snapshot),
                );
            }
            *lease = None;
        } else {
            *frozen_process = None;
            if lease.is_none() {
                *lease = Some(process::subscribe());
            }
        }
    }
    slot.dirty_control = true;
}

/// Called from `shell/memory_reclaim::rest_all` (`App::on_rest`).
/// Marks lifecycle rest on this window's monitor and brackets an async post-rest OS memory read
/// only if this window currently holds a [`SamplingLease`]. Never calls `procwatch::usage()` on
/// the UI thread and never requests a frame.
pub fn on_rest(app: &mut App) {
    let now = rune::time::now();
    let Some(slot) = app.kernel.slots.try_get_mut(&PERF) else {
        return;
    };
    if slot.seeded.is_some() {
        return;
    }
    let is_visible = matches!(slot.demand, DemandState::Visible { .. });
    {
        let mut core = slot.handle.core.borrow_mut();
        core.monitor.rest(now);
    }
    if let DemandState::Visible { lease, .. } = &slot.demand {
        process::note_rest(lease.as_ref(), now);
    }
    if is_visible {
        slot.dirty_control = true;
        slot.publish = PublishState::Quiet;
    }
}

/// Piggybacked per-window poll (`tick::poll`): reconciles true displayed visibility, feeds plugin
/// surface cache hit/miss deltas into slot 0, polls shared process memory at `<= 1 Hz`, and
/// publishes immutable snapshots at `<= 4 Hz` with at most one non-rearming idle settle wake.
pub fn poll(app: &mut App, tx: &mut Tx) -> bool {
    let clock = *app.clock;
    let hits = app.plugins.hits.get();
    let renders = app.plugins.renders.get();
    let displayed = is_panel_displayed(app);

    // Fast zero-touch exit when never initialized and panel is not shown.
    if !displayed {
        let Some(slot) = app.kernel.slots.try_untracked(&PERF) else {
            return false;
        };
        if matches!(slot.demand, DemandState::Hidden) && slot.seeded.is_none() {
            return false;
        }
    }

    let slot = app.kernel.slots.get_or_default(&PERF);
    if slot.seeded.is_some() {
        return false;
    }

    let now = rune::time::now();
    let capture = {
        let core = slot.handle.core.borrow();
        core.monitor.snapshot(now).capture()
    };

    // 1. Reconcile DemandState (explicit Hidden <-> Visible transition).
    let mut visibility_just_opened = false;
    match (&mut slot.demand, displayed) {
        (DemandState::Hidden, true) => {
            slot.handle.core.borrow_mut().monitor.set_visible(true);
            slot.last_plugin_hits = hits;
            slot.last_plugin_renders = renders;
            let (lease, frozen_process) = if capture == Capture::Frozen {
                let retained = slot
                    .published
                    .as_ref()
                    .map(|p| p.process.clone())
                    .unwrap_or_else(process::snapshot);
                (None, Some(retained))
            } else {
                (Some(process::subscribe()), None)
            };
            slot.demand = DemandState::Visible { lease, frozen_process };
            visibility_just_opened = true;
        }
        (DemandState::Visible { .. }, false) => {
            slot.handle.core.borrow_mut().monitor.set_visible(false);
            slot.demand = DemandState::Hidden;
            slot.publish = PublishState::Quiet;
            return false;
        }
        (DemandState::Hidden, false) => {
            return false;
        }
        (DemandState::Visible { lease, frozen_process }, true) => {
            if capture == Capture::Frozen {
                if frozen_process.is_none() {
                    *frozen_process = Some(
                        slot.published
                            .as_ref()
                            .map(|p| p.process.clone())
                            .unwrap_or_else(process::snapshot),
                    );
                }
                *lease = None;
            } else {
                *frozen_process = None;
                if lease.is_none() {
                    *lease = Some(process::subscribe());
                }
            }
        }
    }

    // 2. Feed real host plugin-surface memo cache delta into app cache slot 0 while live/armed.
    if capture != Capture::Frozen {
        let dh = hits.saturating_sub(slot.last_plugin_hits);
        let dr = renders.saturating_sub(slot.last_plugin_renders);
        slot.last_plugin_hits = hits;
        slot.last_plugin_renders = renders;
        if dh > 0 || dr > 0 {
            slot.handle.core.borrow_mut().monitor.record_cache(0, CacheCounts::new(dh, dr));
        }
    }

    // 3. Demand-driven shared process memory poll (<= 1 Hz across all windows).
    let proc_rev = match &slot.demand {
        DemandState::Visible { lease: Some(lease), .. } => process::poll_sample(lease, now),
        DemandState::Visible { frozen_process: Some(fp), .. } => fp.revision,
        _ => slot.last_proc_rev,
    };

    // 4. Decide whether to publish under the <= 4 Hz ceiling.
    let (raw_gen, trigger_fired) = {
        let mut core = slot.handle.core.borrow_mut();
        let tf = std::mem::take(&mut core.trigger_fired);
        (core.raw_gen, tf)
    };
    let has_new_win = raw_gen != slot.last_raw_gen;
    let has_new_proc = proc_rev != slot.last_proc_rev;
    let interval_ok = slot
        .last_published_at
        .is_none_or(|prev| now.saturating_duration_since(prev) >= PUBLISH_INTERVAL);
    let settle_due = matches!(slot.publish, PublishState::ArmedSettle { due_clock, .. } if clock + 1e-6 >= due_clock);
    let immediate = slot.published.is_none() || visibility_just_opened || slot.dirty_control || trigger_fired;

    let should_publish = immediate
        || ((has_new_win || has_new_proc) && interval_ok)
        || settle_due;

    if !should_publish {
        // Schedule the single non-rearming settle wake once if armed and not yet queued.
        if let PublishState::ArmedSettle { due_clock, scheduled } = &mut slot.publish
            && !*scheduled
        {
            *scheduled = true;
            tx.wake_at(*due_clock);
        }
        return false;
    }

    // If only triggered by settle_due, suppress a redundant bump if Activity did not change.
    let window_changed = immediate || has_new_win || settle_due;
    let process_view = match &slot.demand {
        DemandState::Visible { frozen_process: Some(fp), .. } => fp.clone(),
        _ => process::snapshot(),
    };
    let origin = process::launch_origin();
    let next_win_rev = if window_changed { slot.win_rev.wrapping_add(1) } else { slot.win_rev };
    let win_view = {
        let core = slot.handle.core.borrow();
        let snap = core.monitor.snapshot(now);
        let observed = capture != Capture::Frozen;
        project_window(&snap, next_win_rev, observed, core.config.minimum_samples, origin)
    };

    if settle_due
        && !immediate
        && !has_new_win
        && !has_new_proc
        && slot.published.as_ref().is_some_and(|prev| prev.window.activity == win_view.activity)
    {
        slot.publish = PublishState::Quiet;
        return false;
    }

    let next_activity = win_view.activity;
    let next_capture = win_view.capture;
    slot.win_rev = next_win_rev;
    slot.last_raw_gen = raw_gen;
    slot.last_proc_rev = process_view.revision;
    slot.last_published_at = Some(now);
    slot.dirty_control = false;
    slot.published = Some(Rc::new(PerfSnapshot { window: win_view, process: process_view }));
    slot.pub_rev = slot.pub_rev.wrapping_add(1);

    // Non-rearming settle wake: ONLY when live/armed and classified as moving (`Active`,
    // `PhantomWake`, or `Unknown` with frames), so idle displays settle cleanly to `Idle` once
    // drawing stops and then go completely `Quiet` for `App::on_rest`.
    let needs_settle = next_capture != Capture::Frozen
        && matches!(
            next_activity,
            PerfActivity::Active { .. } | PerfActivity::PhantomWake { .. }
        );
    if needs_settle {
        let due_clock = clock + IDLE_SETTLE_SECS;
        slot.publish = PublishState::ArmedSettle { due_clock, scheduled: true };
        tx.wake_at(due_clock);
    } else {
        slot.publish = PublishState::Quiet;
    }
    true
}

/// Returns this window's immutable published snapshot without starting collection or sampling OS.
/// A valid window with no samples returns an empty snapshot (never `None`).
pub fn snapshot_for_window(app: &App) -> Rc<PerfSnapshot> {
    if let Some(slot) = app.kernel.slots.try_untracked(&PERF) {
        if let Some(seeded) = &slot.seeded {
            return Rc::clone(seeded);
        }
        if let Some(pub_snap) = &slot.published {
            return Rc::clone(pub_snap);
        }
        let now = rune::time::now();
        let origin = process::launch_origin();
        let core = slot.handle.core.borrow();
        let snap = core.monitor.snapshot(now);
        let observed = matches!(slot.demand, DemandState::Visible { .. })
            && snap.capture() != Capture::Frozen;
        let win = project_window(&snap, slot.win_rev, observed, core.config.minimum_samples, origin);
        let proc_view = match &slot.demand {
            DemandState::Visible { frozen_process: Some(fp), .. } => fp.clone(),
            _ => empty_process_view(),
        };
        return Rc::new(PerfSnapshot { window: win, process: proc_view });
    }
    // Fresh window whose PERF slot was never initialized yet: honest empty history.
    let cfg = MonitorConfig::default();
    let monitor = WindowMonitor::new(cfg).expect("default MonitorConfig is valid");
    let now = rune::time::now();
    let snap = monitor.snapshot(now);
    let win = project_window(&snap, 0, false, cfg.minimum_samples, process::launch_origin());
    Rc::new(PerfSnapshot { window: win, process: empty_process_view() })
}

fn empty_process_view() -> PerfProcess {
    #[cfg(target_arch = "wasm32")]
    {
        PerfProcess::unsupported()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        PerfProcess {
            revision: 0,
            status: snapshot::ProcessStatus::Waiting,
            samples: Vec::new(),
            rss_bytes_per_second: None,
            last_rest_rss_drop_bytes: None,
        }
    }
}

/// Per-window dependency revision read by `Dep::Perf`. Returns `0` when hidden and unseeded so
/// hidden windows never churn region hashes.
pub fn dep_version(app: &App) -> u64 {
    let Some(slot) = app.kernel.slots.try_untracked(&PERF) else {
        return 0;
    };
    if slot.seeded.is_some() {
        return slot.pub_rev.max(1);
    }
    slot.pub_rev
}

/// Installs a deterministic frozen snapshot (used strictly by `--snap` scenes).
pub(crate) fn install_seeded(app: &mut App, snap: PerfSnapshot) {
    let slot = app.kernel.slots.get_or_default(&PERF);
    slot.seeded = Some(Rc::new(snap));
    slot.pub_rev = slot.pub_rev.wrapping_add(1).max(1);
}