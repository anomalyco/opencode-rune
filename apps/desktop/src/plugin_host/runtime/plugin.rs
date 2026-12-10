//! One plugin half's state shared with its bindings: what its setup contributed, the signals
//! the host fires into it, its editors, its cached server reads and what its surfaces read.
//! The bindings hold it as `Rc<Half>`; the host holds the same `Rc` beside the script.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use opencode_plugin_spec::Manifest;
use rune_psychoscript::{JsFn, JsVal, Script};

pub use opencode_plugin_runtime::contribs::{Contrib, Contribs, Kind};
pub use opencode_plugin_runtime::js::Resource;

use crate::plugin_host::cx::Dep;
use crate::plugin_host::{Hot, Life, Origin, Tier, Trust};

/// Lead window (seconds) before an estimated JS timer deadline at which quiescent polling wakes,
/// absorbing small `app.clock` vs `Sched::now()` jitter without delaying timer callbacks.
const TIMER_EARLY_SECS: f64 = 0.025;
/// Trailing grace window (seconds) past an estimated JS timer deadline before pruning it, so a
/// timer that fires slightly after `app.clock` stays awake while cancelled timers self-prune.
const TIMER_LATE_GRACE_SECS: f64 = 0.06;
/// Defensive cap on tracked per-VM deadlines.
const MAX_TRACKED_TIMERS: usize = 256;

/// Tracks armed JS timer deadlines (`setTimeout`, `setInterval`, `task.delay`, `task.wait`,
/// `task.defer`, `AbortSignal.timeout`) for one plugin half so `PluginPollState` wakes before
/// any timer comes due.
#[derive(Default)]
pub(crate) struct VmTimers {
    deadlines: Vec<(u64, f64)>,
}

impl VmTimers {
    pub(crate) fn note(&mut self, vm_id: u64, now: f64, delay_secs: f64) {
        if !now.is_finite() || !delay_secs.is_finite() {
            return;
        }
        let due = now + delay_secs.max(0.0);
        if self.deadlines.len() >= MAX_TRACKED_TIMERS {
            if let Some(min) = self.deadlines.iter_mut().min_by(|a, b| a.1.total_cmp(&b.1))
                && due < min.1
            {
                *min = (vm_id, due);
            }
            return;
        }
        self.deadlines.push((vm_id, due));
    }

    pub(crate) fn prune_for_vm(&mut self, active_vm: u64, now: f64) {
        self.deadlines.retain(|&(vm, due)| vm == active_vm && due + TIMER_LATE_GRACE_SECS > now);
        if self.deadlines.is_empty() && self.deadlines.capacity() > 8 {
            self.deadlines.shrink_to_fit();
        }
    }

    pub(crate) fn retain_vm(&mut self, active_vm: u64) {
        self.deadlines.retain(|&(vm, _)| vm == active_vm);
    }

    pub(crate) fn clear(&mut self) {
        self.deadlines.clear();
        if self.deadlines.capacity() > 8 {
            self.deadlines.shrink_to_fit();
        }
    }

    pub(crate) fn next_wake_at(&self, active_vm: u64) -> Option<f64> {
        self.deadlines
            .iter()
            .filter(|&&(vm, _)| vm == active_vm)
            .map(|&(_, due)| (due - TIMER_EARLY_SECS).max(0.0))
            .min_by(f64::total_cmp)
    }
}

pub struct Half {
    pub id: Rc<str>,
    pub kind: Kind,
    pub tier: crate::plugin_host::Tier,
    /// Ownership token tracked by process-wide services (`askpass`) to prune entries when dropped.
    pub token: Rc<()>,
    /// A migrated bundled half explicitly invalidates its surfaces; other 1.0 plugins keep the implicit redraw.
    pub owns_redraw: bool,
    /// The VM whose setup filled `made`, waiting for the host to adopt it.
    pub made: RefCell<Option<(u64, Contribs)>>,
    /// The VM id whose contributions currently live in `contribs`.
    pub adopted_vm: Cell<Option<u64>>,
    /// What the running VM contributed.
    pub contribs: RefCell<Contribs>,
    /// Host signals by VM and name (`Sessions.Changed`), made as a field is first read.
    pub signals: RefCell<BTreeMap<(u64, String), JsVal>>,
    /// Bitmask of hot watched signal categories present in `signals` (avoids per-frame lookups).
    pub signal_mask: Cell<u8>,
    /// `Server.OnEvent(prefix, options?)` signals, by VM: `(vm_id, prefix, server_filter, signal)`.
    pub events: RefCell<Vec<(u64, String, Option<String>, JsVal)>>,
    /// Fires a script signal, by VM: `(signal, ...args) => signal.Fire(...args)`.
    pub fire: RefCell<HashMap<u64, JsFn>>,
    /// Per-VM count of unsettled host async Promises (`async_method` / `tracked_async_fn`).
    pub in_flight_async: RefCell<HashMap<u64, Arc<AtomicU32>>>,
    /// Optional `ctx.BindHotState` save hook for the active VM.
    pub hot_save: RefCell<Option<JsFn>>,
    /// Optional `ctx.BindHotState` load hook for the active VM.
    pub hot_load: RefCell<Option<JsFn>>,
    /// The editors the running setup made, by creation order: the n-th is the window's n-th
    /// field of this plugin, kept across reloads.
    pub editors_made: Cell<usize>,
    pub resources: RefCell<HashMap<String, Resource>>,
    /// Monotonic fetch attempt counter for `Server.Resource` (never reused across invalidations).
    pub resource_attempt: Cell<u64>,
    /// Monotonic answer generation counter for `Server.Resource` (never resets across invalidations).
    pub resource_generation: Cell<i64>,
    /// What each surface read when it last ran, by surface id.
    pub reads: RefCell<HashMap<String, Vec<Dep>>>,
    pub catalogs: Rc<RefCell<crate::plugin_host::Catalogs>>,
    /// Supervised processes (`Process.Spawn` and `Process.RunAsync`) owned by this half.
    pub procs: Rc<opencode_plugin_runtime::process::service::Procs>,
    /// Live client WebSockets (`WebSocket.Connect`) owned by this half.
    pub sockets: Rc<opencode_plugin_runtime::websocket::WebSockets>,
    /// Workspace-confined filesystem watchers (`Workspace.WatchPath`) owned by this half.
    pub watchers: Rc<opencode_plugin_runtime::watcher::Watchers>,
    /// Last seen process-wide `App.HostWindowClosed` sequence watermark.
    pub host_window_closed_seq: Cell<u64>,
    /// Last seen process-wide `Workspace.Removed` sequence watermark.
    pub workspace_removed_seq: Cell<u64>,
    /// What the half holds of the host's process-wide services (display locks, prompt
    /// listeners), by VM, let go with the half.
    pub held: RefCell<Vec<(u64, crate::plugin_host::services::Held)>>,
    /// Bumped when anything a surface may read from this half changes outside a render.
    pub epoch: Cell<u64>,
    /// What each watched signal saw last (`services::watch`).
    pub seen: RefCell<HashMap<String, u64>>,
    /// What `Sessions.Changed` read when it last compared the sessions' versions.
    pub(crate) sessions_read: Cell<Option<crate::plugin_host::services::SessionInputs>>,
    /// Shell slots whose render failed in the running VM: they draw nothing until a reload.
    pub failed: RefCell<std::collections::HashSet<String>>,
    /// Slot surfaces whose latest render returned `null` / `undefined` (so memo hits skip host wrappers).
    pub empty: RefCell<std::collections::HashSet<String>>,
    /// Armed JS timer deadlines (`app.clock` seconds) for quiescent-poll wake scheduling.
    pub(crate) timers: RefCell<VmTimers>,
}

impl Half {
    pub const SIG_COMPOSER_TEXT: u8 = 1 << 0;
    pub const SIG_COMPOSER_FOCUS: u8 = 1 << 1;
    pub const SIG_TIMELINE_ACTIVE: u8 = 1 << 2;
    pub const SIG_COMMENTS: u8 = 1 << 3;
    pub const SIG_CUSTOM_DIFF: u8 = 1 << 4;
    pub const SIG_SESSIONS_CHANGED: u8 = 1 << 5;
    pub const SIG_TIMELINE_CHANGED: u8 = 1 << 6;

    pub fn signal_bit(name: &str) -> u8 {
        match name {
            "Composer.TextChanged" => Self::SIG_COMPOSER_TEXT,
            "Composer.FocusChanged" => Self::SIG_COMPOSER_FOCUS,
            "Timeline.ActiveMessageChanged" => Self::SIG_TIMELINE_ACTIVE,
            "Comments.Changed" => Self::SIG_COMMENTS,
            "Sessions.Changed" => Self::SIG_SESSIONS_CHANGED,
            "Timeline.Changed" => Self::SIG_TIMELINE_CHANGED,
            n if n.starts_with("Diff.custom.") => Self::SIG_CUSTOM_DIFF,
            _ => 0,
        }
    }

    pub fn note_signal(&self, name: &str) {
        let bit = Self::signal_bit(name);
        if bit != 0 {
            self.signal_mask.set(self.signal_mask.get() | bit);
        }
    }

    pub fn recompute_signal_mask(&self, vm: Option<u64>) {
        let mut mask = 0u8;
        for (v, n) in self.signals.borrow().keys() {
            if vm.is_none_or(|want| *v == want) {
                mask |= Self::signal_bit(n);
            }
        }
        self.signal_mask.set(mask);
    }

    pub fn watches_transcript(&self) -> bool {
        (self.signal_mask.get()
            & (Self::SIG_SESSIONS_CHANGED | Self::SIG_TIMELINE_CHANGED | Self::SIG_TIMELINE_ACTIVE))
            != 0
    }

    pub fn new(id: &str, kind: Kind, tier: crate::plugin_host::Tier) -> Rc<Half> {
        Rc::new(Half {
            id: id.into(),
            kind,
            tier,
            token: Rc::new(()),
            owns_redraw: super::redraw::explicit(tier, id),
            made: RefCell::default(),
            adopted_vm: Cell::new(None),
            contribs: RefCell::default(),
            signals: RefCell::default(),
            signal_mask: Cell::new(0),
            events: RefCell::default(),
            fire: RefCell::default(),
            in_flight_async: RefCell::default(),
            hot_save: RefCell::default(),
            hot_load: RefCell::default(),
            editors_made: Cell::new(0),
            resources: RefCell::default(),
            resource_attempt: Cell::new(0),
            resource_generation: Cell::new(0),
            reads: RefCell::default(),
            catalogs: Rc::default(),
            procs: Rc::default(),
            sockets: Rc::default(),
            watchers: Rc::default(),
            host_window_closed_seq: Cell::new(crate::plugin_host::services::app_meta::host_window_closed_seq()),
            workspace_removed_seq: Cell::new(crate::plugin_host::services::app_meta::workspace_removed_seq()),
            held: RefCell::default(),
            epoch: Cell::new(0),
            seen: RefCell::default(),
            sessions_read: Cell::default(),
            failed: RefCell::default(),
            empty: RefCell::default(),
            timers: RefCell::default(),
        })
    }

    /// Whether the currently adopted VM has any unsettled host async Promises in flight.
    pub fn has_in_flight_async(&self) -> bool {
        let Some(vm) = self.adopted_vm.get() else { return false };
        self.in_flight_async.borrow().get(&vm).is_some_and(|c| c.load(Ordering::Relaxed) > 0)
    }

    /// Whether this half belongs to the genuinely bundled built-in plugin `id` (`Tier::Bundled`,
    /// never a user, override, or dev plugin replacing that id).
    pub fn is_builtin(&self, id: &str) -> bool {
        self.tier == crate::plugin_host::Tier::Bundled && &*self.id == id
    }

    /// Takes what VM `vm` contributed, if its setup is the one that ran last. Forgets the
    /// signals, events and cached values of the VM it replaces.
    pub fn adopt(&self, vm: Option<u64>) -> bool {
        let made = self.made.borrow_mut().take();
        match (made, vm) {
            (Some((made_by, contribs)), Some(vm)) if made_by == vm => {
                self.adopted_vm.set(Some(vm));
                *self.contribs.borrow_mut() = contribs;
                self.signals.borrow_mut().retain(|(v, _), _| *v == vm);
                self.recompute_signal_mask(Some(vm));
                self.events.borrow_mut().retain(|(v, _, _, _)| *v == vm);
                self.fire.borrow_mut().retain(|v, _| *v == vm);
                self.in_flight_async.borrow_mut().retain(|v, _| *v == vm);
                self.hot_save.borrow_mut().take_if(|f| f.vm_id() != vm);
                self.hot_load.borrow_mut().take_if(|f| f.vm_id() != vm);
                self.resources.borrow_mut().retain(|_, r| r.reset_for_adopt());
                self.reads.borrow_mut().clear();
                crate::plugin_host::services::timeline::invalidate_reader_cache();
                self.failed.borrow_mut().clear();
                self.empty.borrow_mut().clear();
                self.timers.borrow_mut().retain_vm(vm);
                self.epoch.set(self.epoch.get() + 1);
                crate::plugin_host::bump_signal_epoch();
                crate::plugin_host::contrib::bump();
                true
            }
            _ => false,
        }
    }
}

/// One plugin in this window.
pub struct Plugin {
    pub manifest: Manifest,
    pub origin: Origin,
    pub tier: Tier,
    pub life: Life,
    pub trust: Trust,
    pub hot: Hot,
    pub half: Rc<Half>,
    /// Optional precompiled module bundle prepared by batch cold boot (`boot::adopt`), consumed
    /// once on start and cleared on reload so disk reloads always recompile fresh.
    pub precompiled: Option<rune_psychoscript::Compiled>,
    /// Cached per-VM owned allocated bytes (excluding shared `BootImage`/`Arc<ProtoMeta>`),
    /// refreshed lazily outside VM borrows so export-time accounting can still attribute a
    /// currently entered calling VM (such as `perf` inside `Diagnostics.PerfExportAsync`).
    pub(crate) last_allocated_bytes: Cell<usize>,
}

impl Plugin {
    pub fn running(&self) -> bool {
        self.life.running()
    }

    /// The window half's script, while it has one.
    pub fn script(&self) -> Option<&Script> {
        self.life.script()
    }

    /// Live VM heap usage in bytes split as `(window_half, app_half)`.
    pub fn memory_bytes_split(&self) -> (usize, usize) {
        let window = self.script().map_or(0, Script::memory);
        let app: usize = super::app_half::each(|a| {
            (&*a.half.id == self.manifest.id.as_str()).then(|| a.script.memory())
        })
        .into_iter()
        .sum();
        (window, app)
    }

    /// Live VM heap usage in bytes across this plugin's window half and app half (`0` when neither
    /// half has a running script).
    pub fn memory_bytes(&self) -> usize {
        let (window, app) = self.memory_bytes_split();
        window + app
    }

    /// Refreshes [`Self::last_allocated_bytes`] when this window-half VM is currently unborrowed,
    /// excluding `protos_shared` so export-time fallback never double-counts the shared `BootImage`.
    pub(crate) fn refresh_allocated_bytes(&self) {
        if let Some(script) = self.script() {
            let ab = script.allocated_bytes();
            let owned = ab.total().saturating_sub(ab.protos_shared);
            if owned > 0 {
                self.last_allocated_bytes.set(owned);
            }
        } else {
            self.last_allocated_bytes.set(0);
        }
    }

    /// Cached fallback owned VM bytes for export-time memory accounting when this plugin's VM is
    /// currently mutably entered (e.g. `perf` invoking `Diagnostics.PerfExportAsync`).
    pub fn fallback_allocated_bytes(&self) -> usize {
        if self.script().is_some() {
            self.last_allocated_bytes.get()
        } else {
            0
        }
    }

    /// The window half's script when `half.contribs` belongs to its current VM, preventing
    /// cross-VM `JsFn` calls if a VM swap has not been adopted yet.
    pub fn adopted_script(&self) -> Option<&Script> {
        let script = self.script()?;
        (self.half.adopted_vm.get() == script.vm_id()).then_some(script)
    }
}
