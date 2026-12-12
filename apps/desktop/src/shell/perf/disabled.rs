//! Zero-cost no-op stubs for `crate::shell::perf` when the `perf-monitor` feature is disabled
//! (production `opencode-web` builds without `rune-perf-monitor`).
//!
//! Preserves every public signature used across `apps/desktop`, including `WindowPerf::a11y_active`
//! for `palette_sync`'s per-window accessibility latch, while compiling out `rune-perf-monitor`.

use std::cell::Cell;
use std::rc::Rc;

use opencode_kernel::Slot;
use opencode_plugin_runtime::js::{Completer, Data, map};
use rune::{Cx, El, FrameGate, FrameObservation, RetainedRegion, Tx};

use super::SlotEdge;
use crate::App;

/// Control actions accepted by `Diagnostics.PerfControl` (no-op when `perf-monitor` is disabled).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    Resume,
    Arm,
    Freeze,
    Clear,
}

/// Per-window slot holding the lightweight per-window accessibility latch when `perf-monitor` is
/// disabled.
pub static PERF: Slot<WindowPerf> = Slot::new_untracked_mut();

/// Minimal per-window state kept in [`PERF`] when `perf-monitor` is disabled.
#[derive(Default)]
pub struct WindowPerf {
    pub(crate) a11y_active: Cell<bool>,
}

/// Zero-sized no-op window handle matching the enabled `WindowHandle` API.
#[derive(Clone, Default)]
pub struct WindowHandle;

impl WindowHandle {
    pub fn new() -> Self {
        Self
    }

    pub fn gate(&self) -> FrameGate {
        FrameGate::new(false)
    }

    pub fn observe(&self, _event: FrameObservation<'_>) {}
}

pub fn install(_app: &mut App, _handle: WindowHandle) {}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn on_frame_drawn(_rt: &rune::Runtime<App>) {}

pub fn toggle(_app: &mut App, _tx: &mut Tx) {}

pub fn on_visibility(_app: &mut App, _shown: bool, _tx: &mut Tx) {}

pub fn on_close(_app: &mut App) {}

pub fn on_rest(_app: &mut App, _tx: &mut Tx) {}

pub fn apply_control(_app: &mut App, _control: Control, _tx: &mut Tx) {}

pub fn poll(_app: &mut App, _app_changed: bool, _tx: &mut Tx) -> bool {
    false
}

#[inline]
pub fn active_span_handle(_app: &App) -> Option<spans::HostSpanHandle> {
    None
}

#[inline]
pub fn active_edge(_app: &App) -> Option<SlotEdge> {
    None
}

pub(crate) fn try_mounted_region(_app: &App, _edge: SlotEdge) -> Option<&RetainedRegion> {
    None
}

pub(crate) fn take_needs_root_rebuild(_app: &App) -> bool {
    false
}

pub fn outer_extent(
    _app: &App,
    _edge: SlotEdge,
    _dims: Option<[f32; 2]>,
    _zoom_sz: Option<[f32; 2]>,
    _cx: &Cx<App>,
) -> Option<f32> {
    None
}

pub fn render_edge(
    _app: &App,
    _edge: SlotEdge,
    _dims: Option<[f32; 2]>,
    _zoom_sz: Option<[f32; 2]>,
    _host: El,
) -> Option<El> {
    None
}

#[inline]
pub(crate) fn record_timeline_cache(_app: &App, _hit: bool) {}

pub fn start_export(_app: &App, done: Completer) {
    done.complete(map([(
        "error",
        Data::String("Performance monitor is disabled in this build".to_owned()),
    )]));
}

pub fn pub_version(_app: &App) -> u64 {
    0
}

pub fn dep_version(_app: &App) -> u64 {
    0
}

pub fn snapshot_for_window(_app: &App) -> Rc<snapshot::PerfSnapshot> {
    Rc::new(snapshot::PerfSnapshot::default())
}

pub fn seed_view_data(_app: &App) -> crate::plugin_host::services::Data {
    crate::plugin_host::services::Data::Nil
}

pub mod spans {
    use std::time::Duration;

    use rune::time::Instant;

    use crate::plugin_host::Tier;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct HostSpanId(pub u8);

    #[derive(Clone, Copy, Debug)]
    pub struct HostSpanToken;

    #[derive(Clone, Debug)]
    pub struct HostSpanHandle;

    impl HostSpanHandle {
        #[inline]
        pub fn is_enabled(&self) -> bool {
            false
        }

        #[inline]
        pub fn enter_span_at(&self, _id: HostSpanId, _at: Instant) -> Option<HostSpanToken> {
            None
        }

        #[inline]
        pub fn exit_span_at(&self, _token: HostSpanToken, _at: Instant) {}

        #[inline]
        pub fn note_poll_pass(&self) {}

        #[inline]
        pub fn record_system_sample(&self, _name: &'static str, _dur: Duration) {}
    }

    pub const POLL_SERVERS_RUNTIME: HostSpanId = HostSpanId(0);
    pub const POLL_BG_SERVERS: HostSpanId = HostSpanId(1);
    pub const POLL_STREAM: HostSpanId = HostSpanId(2);
    pub const POLL_PAGES_JOBS: HostSpanId = HostSpanId(3);
    pub const POLL_INGEST_OTHER: HostSpanId = HostSpanId(4);
    pub const POLL_DERIVE_TIMELINE: HostSpanId = HostSpanId(5);
    pub const POLL_DERIVE_SEARCH: HostSpanId = HostSpanId(6);
    pub const POLL_PLUGINS_EVENTS: HostSpanId = HostSpanId(7);
    pub const POLL_PLUGINS_VM: HostSpanId = HostSpanId(8);
    pub const POLL_PLUGINS_MEDIA_REQ: HostSpanId = HostSpanId(9);
    pub const POLL_PANELS_NATIVE: HostSpanId = HostSpanId(10);
    pub const POLL_REACT_SHELL: HostSpanId = HostSpanId(11);
    pub const POLL_PERSIST_TAIL: HostSpanId = HostSpanId(12);
    pub const VIEW_PLUGIN_SURFACE: HostSpanId = HostSpanId(13);
    pub const INPUT_ON_KEY: HostSpanId = HostSpanId(14);
    pub const INPUT_ACTION: HostSpanId = HostSpanId(15);

    #[inline]
    pub fn span_for_system(_stage: &'static str, _name: &'static str) -> HostSpanId {
        POLL_INGEST_OTHER
    }

    #[inline]
    pub fn bundled_plugin_label(_tier: Tier, _id: &str) -> &'static str {
        "plugin:external"
    }

    #[inline]
    pub fn record_with_sample<R>(
        _handle: &HostSpanHandle,
        _id: HostSpanId,
        _sample_name: Option<&'static str>,
        f: impl FnOnce() -> R,
    ) -> R {
        f()
    }

    #[inline]
    pub fn record_opt<R>(
        _handle: Option<&HostSpanHandle>,
        _id: HostSpanId,
        _sample_name: Option<&'static str>,
        f: impl FnOnce() -> R,
    ) -> R {
        f()
    }

    #[inline]
    pub fn run_scheduled<R>(
        _handle: &HostSpanHandle,
        _stage: &'static str,
        _name: &'static str,
        f: impl FnOnce() -> R,
    ) -> R {
        f()
    }
}

pub mod snapshot {
    use rune_psychoscript::bridge::{HostCtx, Val};

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum Capture {
        #[default]
        Live,
    }

    #[derive(Clone, Copy, Debug, Default)]
    pub enum PerfActivity {
        #[default]
        Unknown,
        Rest,
        Idle,
        Active {
            drawn_hz: f32,
        },
        PhantomWake {
            unchanged_hz: f32,
        },
    }

    #[derive(Clone, Copy, Debug, Default)]
    pub struct LatencySummary {
        pub count: u32,
    }

    #[derive(Clone, Copy, Debug, Default)]
    pub struct WindowSnap {
        pub revision: u64,
        pub observed: u64,
        pub capture: Capture,
        pub activity: PerfActivity,
        pub latency: LatencySummary,
    }

    #[derive(Clone, Copy, Debug, Default)]
    pub struct ProcessStatus;

    impl ProcessStatus {
        pub const fn as_str(self) -> &'static str {
            "unavailable"
        }
    }

    #[derive(Clone, Copy, Debug, Default)]
    pub struct ProcessSnap {
        pub revision: u64,
        pub status: ProcessStatus,
    }

    #[derive(Clone, Copy, Debug, Default)]
    pub struct PerfSnapshot {
        pub window: WindowSnap,
        pub process: ProcessSnap,
    }

    pub const fn capture_str(_capture: Capture) -> &'static str {
        "live"
    }

    pub fn to_js_val(_ctx: &mut HostCtx<'_>, _snap: &PerfSnapshot) -> Val {
        Val::NULL
    }

    pub fn to_summary_js_val(_ctx: &mut HostCtx<'_>, _snap: &PerfSnapshot) -> Val {
        Val::NULL
    }
}

pub mod process {
    use rune::time::Instant;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum MaintenanceReclaimKind {
        MaintenanceSweep,
        WinHeapCompact,
        WinPostBootCompact,
    }

    pub fn note_maintenance_begin(_now: Instant, _kind: MaintenanceReclaimKind) {}

    pub fn note_maintenance_end(_finished_at: Instant) {}

    pub fn note_compact_started(_now: Instant, _kind: MaintenanceReclaimKind) {}

    pub fn note_compact_cancelled() {}

    pub fn note_compact_finished(_finished_at: Instant) {}
}
