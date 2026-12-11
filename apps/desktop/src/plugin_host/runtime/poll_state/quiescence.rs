//! Check VM and host work before skipping a poll or settling back to sleep.

use std::cell::RefCell;
use std::sync::atomic::Ordering;

use rune::{Tracked, Tx};

use super::{
    DormantReadiness, PLUGIN_POLL_STATE, PluginPollSlot, PollEffect, PollEvent, PollSnap,
    QuiescentProbe, step, sync_timer_wake,
};
use crate::App;
use crate::plugin_host::runtime::{app_half, dormant, hot, lifecycle};
use crate::plugin_host::{Overlay, PluginHost, epoch, project_request, services};

/// O(1) quiescence stamp for windows with zero running window VMs and zero running app halves,
/// gating `servers::poll_actions`, `dormant::readiness`, `host_queues_clean`, `app_half::probe_idle`,
/// and `tooltip::poll` on a single integer comparison.
#[derive(Clone, Copy, PartialEq, Eq)]
struct ZeroVmStamp {
    plugins: (u64, u64),
    route: (u64, u64),
    tabs: (u64, u64),
    settings: (u64, u64),
    sessions: (u64, u64),
    default_dir: (u64, u64),
    source: (u64, u64),
    checkout: (u64, u64),
    side: (u64, u64),
    settings_screen: (u64, u64),
    settings_pages: (u64, u64),
    tooltip: (u64, u64),
    composer_ghost: (u64, u64),
    embeds: (u64, u64),
    timeline_nav: (u64, u64),
    epoch: u64,
    contrib_epoch: u64,
    store_gen: u64,
    wake_seq: u64,
    media_wake_seq: u64,
    goal_epoch: u64,
    server_sources_ver: u64,
    servers_ver: u64,
    servers_health_ver: u64,
    flags: u8,
}

#[derive(Clone, Copy)]
struct ZeroVmEntry {
    armed_at: f64,
    due: f64,
    stamp: ZeroVmStamp,
}

const ZERO_VM_CACHE_CAP: usize = 16;

thread_local! {
    /// Per-window (`Tracked::id(&app.plugins)`) zero-VM quiescence entries.
    static ZERO_VM_CACHE: RefCell<Vec<(u64, ZeroVmEntry)>> = const { RefCell::new(Vec::new()) };
}

#[inline]
fn cell_tv<T>(t: &Tracked<T>) -> (u64, u64) {
    (Tracked::id(t), Tracked::version(t))
}

#[inline]
fn slot_tv<T: 'static>(app: &App, slot: &'static opencode_kernel::Slot<T>) -> (u64, u64) {
    app.kernel.slots.try_tracked(slot).map_or((0, 0), cell_tv)
}

fn capture_zero_vm_stamp(app: &App, snap: PollSnap, tx: &Tx, has_dormant_due: bool) -> ZeroVmStamp {
    let plugins = Tracked::untracked(&app.plugins);
    #[cfg(not(target_arch = "wasm32"))]
    let embeds = slot_tv(app, &crate::plugin_host::native::embeds::machine::EMBEDS);
    #[cfg(target_arch = "wasm32")]
    let embeds = (0, 0);
    let flags = u8::from(app.settings_open())
        | (u8::from(app.narrow()) << 1)
        | (u8::from(crate::storage::is_ready()) << 2)
        | (u8::from(crate::menubar::is_active()) << 3)
        | (u8::from(crate::updater::shared_enabled()) << 4)
        | (u8::from(crate::launch::trace::held().is_some()) << 5)
        | (u8::from(has_dormant_due && tx.input_waiting()) << 6);
    ZeroVmStamp {
        plugins: cell_tv(&app.plugins),
        route: cell_tv(&app.route),
        tabs: cell_tv(&app.tabs),
        settings: cell_tv(&app.settings),
        sessions: cell_tv(&app.sessions),
        default_dir: cell_tv(&app.default_dir),
        source: cell_tv(&app.source),
        checkout: (Tracked::id(app.checkout.tracked()), app.checkout.version()),
        side: crate::panels::structural_version(app),
        settings_screen: slot_tv(app, &crate::settings::SETTINGS_SCREEN),
        settings_pages: slot_tv(app, &crate::settings::SETTINGS_PAGES),
        tooltip: slot_tv(app, &crate::plugin_host::ui::tooltip::TOOLTIP),
        composer_ghost: slot_tv(app, &services::composer_state::COMPOSER_GHOST),
        embeds,
        timeline_nav: slot_tv(app, &services::timeline::TIMELINE_NAV),
        epoch: snap.entry_epoch,
        contrib_epoch: crate::plugin_host::contrib::epoch(),
        store_gen: snap.entry_store_gen,
        wake_seq: snap.entry_wake_seq,
        media_wake_seq: plugins.media_wake_seq.load(Ordering::Acquire),
        goal_epoch: dormant::goal_epoch(),
        server_sources_ver: crate::plugin_host::server_sources::version(),
        servers_ver: crate::servers::version(),
        servers_health_ver: crate::servers::health::version(),
        flags,
    }
}

fn arm_zero_vm_quiescent(app: &App, snap: PollSnap, tx: &Tx, next_dormant_at: Option<f64>) {
    if !allow_quiesce()
        || !snap.now.is_finite()
        || lifecycle::metrics_flag_enabled()
        || crate::plugin_host::server_sources::version() != 0
    {
        lifecycle::clear_zero_vm_ready(app);
        return;
    }
    let due = next_dormant_at.unwrap_or(f64::INFINITY);
    if next_dormant_at.is_some_and(|d| snap.now + 1e-6 >= d) {
        lifecycle::clear_zero_vm_ready(app);
        return;
    }
    let stamp = capture_zero_vm_stamp(app, snap, tx, next_dormant_at.is_some());
    let key = Tracked::id(&app.plugins);
    let entry = ZeroVmEntry { armed_at: snap.now, due, stamp };
    ZERO_VM_CACHE.with_borrow_mut(|entries| {
        if let Some((_, slot)) = entries.iter_mut().find(|(k, _)| *k == key) {
            *slot = entry;
        } else {
            if entries.len() >= ZERO_VM_CACHE_CAP {
                entries.remove(0);
            }
            entries.push((key, entry));
        }
    });
    if let Some(slot) = app.kernel.slots.try_untracked(&lifecycle::BADGE_SCOPE_STAMP) {
        slot.zero_vm_ready.set(Some((snap.now, due)));
    }
}

fn try_zero_vm_fast_exit(app: &App, snap: PollSnap, tx: &Tx) -> bool {
    if !allow_quiesce() || !snap.now.is_finite() {
        return false;
    }
    let plugins = Tracked::untracked(&app.plugins);
    let focused_pill = tx.focused().and_then(|k| k.strip_prefix("plugin-titlebar-"));
    if plugins.asked.get()
        || plugins.titlebar_focus.as_deref() != focused_pill
        || !plugins.dormant.asked.borrow().is_empty()
        || !plugins.events.borrow().is_empty()
        || !plugins.pending_requests.borrow().is_empty()
        || plugins.watcher.as_ref().is_some_and(hot::Watcher::has_ready)
    {
        return false;
    }
    let key = Tracked::id(&app.plugins);
    let entry = ZERO_VM_CACHE.with_borrow(|entries| {
        entries.iter().find(|(k, _)| *k == key).map(|(_, e)| *e)
    });
    let Some(entry) = entry else {
        return false;
    };
    if snap.now < entry.armed_at || snap.now + 1e-6 >= entry.due {
        return false;
    }
    let cur = capture_zero_vm_stamp(app, snap, tx, entry.due.is_finite());
    cur == entry.stamp
}

/// Maximum tolerated per-frame sample jitter (seconds) before re-anchoring a window's cached
/// `window_now - app_now` clock offset.
const APP_CLOCK_OFFSET_DRIFT_SECS: f64 = 0.01;

/// Translates an `AppHalf` deadline (`app_due` on `app_half::clock_now`) into this window's
/// clock domain (`window_now`) using a cached per-window offset so identical `app_due` values
/// map to bit-identical window deadlines across frames without `TxCold` wake churn.
fn translate_app_deadline(
    slot: &PluginPollSlot,
    window_now: f64,
    app_now: f64,
    app_due: f64,
) -> f64 {
    if !window_now.is_finite() || !app_now.is_finite() {
        return app_due;
    }
    if app_due <= app_now {
        return window_now;
    }
    let sample = window_now - app_now;
    let offset = match slot.app_clock_offset.get() {
        Some(cached) if (sample - cached).abs() <= APP_CLOCK_OFFSET_DRIFT_SECS => cached,
        _ => {
            slot.app_clock_offset.set(Some(sample));
            sample
        }
    };
    let due = app_due + offset;
    // If a slow-frame cached offset makes a still-future app deadline appear already due,
    // re-anchor once to the tighter current offset so the window sleeps until the true deadline.
    if due <= window_now + 1e-6 {
        slot.app_clock_offset.set(Some(sample));
        app_due + sample
    } else {
        due
    }
}

#[inline]
fn merge_deadline(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

#[cfg(feature = "alloc-sites")]
#[inline]
fn allow_quiesce() -> bool {
    false
}

#[cfg(not(feature = "alloc-sites"))]
#[inline]
fn allow_quiesce() -> bool {
    // Keep non-realtime virtual-clock headless scripts running every poll pass unconditionally.
    !crate::headless() || crate::realtime()
}

/// Single-pass, zero-borrow summary of all window-half VMs in `plugins.list`.
struct VmScan {
    has_running_vm: bool,
    any_watches_raw_transcript: bool,
    any_watches_session_transcript: bool,
    queues_clean: bool,
    earliest_deadline: Option<f64>,
    fingerprint: u64,
}

#[inline]
fn mix(acc: u64, v: u64) -> u64 {
    acc.rotate_left(13) ^ v.wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

fn scan_vms(plugins: &PluginHost, cur_closed_seq: u64, cur_removed_seq: u64) -> VmScan {
    let mut has_running_vm = false;
    let mut any_watches_raw_transcript = false;
    let mut any_watches_session_transcript = false;
    let mut queues_clean = true;
    let mut earliest_deadline = None;
    let mut fingerprint = plugins.list.len() as u64;
    for p in &plugins.list {
        let half = &p.half;
        if let Some(script) = p.script()
            && (half.adopted_vm.get().is_some() || script.vm_id().is_some())
        {
            has_running_vm = true;
            any_watches_raw_transcript |= half.watches_raw_transcript();
            any_watches_session_transcript |= half.watches_session_transcript();
            #[cfg(not(target_arch = "wasm32"))]
            let procs_clean = !half.procs.has_pending();
            #[cfg(target_arch = "wasm32")]
            let procs_clean = true;
            queues_clean &= procs_clean
                && !half.watchers.has_pending()
                && !half.sockets.has_pending()
                && half.host_window_closed_seq.get() == cur_closed_seq
                && half.workspace_removed_seq.get() == cur_removed_seq;
            earliest_deadline = merge_deadline(earliest_deadline, script.next_deadline());
            fingerprint = mix(fingerprint, half.adopted_vm.get().unwrap_or(0));
            fingerprint = mix(fingerprint, script.version());
            fingerprint = mix(fingerprint, half.epoch.get());
            fingerprint = mix(fingerprint, u64::from(half.signal_mask.get()));
        } else {
            fingerprint = mix(fingerprint, u64::from(p.life.listed()));
        }
    }
    VmScan {
        has_running_vm,
        any_watches_raw_transcript,
        any_watches_session_transcript,
        queues_clean,
        earliest_deadline,
        fingerprint,
    }
}

/// True when every non-VM host queue/subsystem polled by `lifecycle::poll` is completely idle.
fn host_queues_clean(
    app: &App,
    plugins: &PluginHost,
    entry_epoch: u64,
    entry_store_gen: u64,
    dormant_ready: bool,
    timeline_anchor_synced: bool,
) -> bool {
    if entry_epoch != epoch()
        || plugins.last_store_gen.get() != entry_store_gen
        || dormant_ready
        || !timeline_anchor_synced
        || !plugins.restarts.due.is_empty()
        || plugins.dormant.records.is_dirty()
        || !plugins.dormant.catch_up.is_empty()
        || matches!(plugins.project, project_request::State::Waiting { .. })
        || matches!(&plugins.overlay, Overlay::Popover { flyout, .. } if flyout.due().is_some())
        || plugins.watcher.as_ref().is_some_and(hot::Watcher::has_ready)
        || !plugins.events.borrow().is_empty()
        || !plugins.pending_requests.borrow().is_empty()
        || plugins.shared.images.borrow().has_pending()
        || plugins.shared.videos.borrow().has_pending()
        || plugins.shared.audio.borrow().has_pending()
        || crate::plugin_host::aux_windows::has_open(app)
        || (plugins.boot.is_started() && plugins.synced.get() != crate::plugin_host::contrib::epoch())
    {
        return false;
    }
    let slots = &app.kernel.slots;
    #[cfg(not(target_arch = "wasm32"))]
    let embeds_clean = slots
        .try_untracked(&crate::plugin_host::native::embeds::machine::EMBEDS)
        .is_none_or(|e| e.entries.is_empty() && e.pending_cdp.is_empty() && e.inbound_messages.is_empty());
    #[cfg(target_arch = "wasm32")]
    let embeds_clean = true;
    embeds_clean
        && slots
            .try_untracked(&services::timeline::TIMELINE_NAV)
            .is_none_or(|t| matches!(t.state, services::timeline::TimelineNavState::Idle))
}

/// Earliest armed JS timer or live deferred-task deadline across all running window halves.
fn earliest_window_timer_at(plugins: &PluginHost) -> Option<f64> {
    let mut earliest = None;
    for p in &plugins.list {
        if let Some(script) = p.script()
            && (p.half.adopted_vm.get().is_some() || script.vm_id().is_some())
        {
            earliest = merge_deadline(earliest, script.next_deadline());
        }
    }
    earliest
}

/// Checks whether `lifecycle::poll` can take the quiescent fast exit on this tick.
///
/// Handles both zero-VM windows (immediate skip only when neither window VMs nor app halves are
/// running) and awake-VM / awake-app-half windows governed by [`PluginPollState`](super::PluginPollState).
pub(crate) fn check_quiescent(app: &App, snap: PollSnap, tx: &mut Tx) -> bool {
    if !allow_quiesce() {
        return false;
    }
    let running_vms = lifecycle::running_vm_count(app);
    let has_app_half = app_half::has_running();
    // Pre-`servers::poll_actions` O(1) fast path when zero-VM quiescence is already armed.
    if running_vms == 0
        && !has_app_half
        && app
            .kernel
            .slots
            .try_untracked(&lifecycle::BADGE_SCOPE_STAMP)
            .is_some_and(|s| s.zero_vm_ready.get().is_some())
    {
        if try_zero_vm_fast_exit(app, snap, tx) {
            return true;
        }
        lifecycle::clear_zero_vm_ready(app);
        return false;
    }
    let plugins = rune::Tracked::untracked(&app.plugins);
    let scan = if running_vms == 0 {
        VmScan {
            has_running_vm: false,
            any_watches_raw_transcript: false,
            any_watches_session_transcript: false,
            queues_clean: true,
            earliest_deadline: None,
            fingerprint: 0,
        }
    } else {
        let cur_closed_seq = services::app_meta::host_window_closed_seq();
        let cur_removed_seq = services::app_meta::workspace_removed_seq();
        scan_vms(plugins, cur_closed_seq, cur_removed_seq)
    };
    let dormant_state = dormant::readiness(app, tx.input_waiting());
    let dormant_ready = matches!(dormant_state, dormant::DormantReadiness::ReadyNow);
    let (active_render_anchor, timeline_anchor_synced) = services::timeline::render_anchor_state(app);
    let host_idle_clean = scan.queues_clean
        && host_queues_clean(
            app,
            plugins,
            snap.entry_epoch,
            snap.entry_store_gen,
            dormant_ready,
            timeline_anchor_synced,
        );
    let (app_half_clean, app_now, app_next_timer) = if host_idle_clean {
        let app_now = app_half::clock_now(snap.now);
        let (clean, next) = app_half::probe_idle(app, app_now, snap.entry_epoch, snap.entry_store_gen);
        (clean, app_now, next)
    } else {
        (false, snap.now, None)
    };

    // Truly zero VMs (neither window halves nor process-wide app halves): skip immediately and
    // arm O(1) zero-VM quiescence with the synced dormant wake deadline.
    // When any app half is running, keep the 1 s `PluginPollState` cadence for periodic sweeps.
    if !scan.has_running_vm && !has_app_half {
        if let Some(slot) = app.kernel.slots.try_untracked(&PLUGIN_POLL_STATE) {
            sync_timer_wake(slot, snap.now, None, tx);
        }
        if host_idle_clean && app_half_clean {
            let next_dormant_at = dormant::sync_idle_wake(app, dormant_state, tx);
            arm_zero_vm_quiescent(app, snap, tx, next_dormant_at);
            return true;
        }
        return false;
    }

    let Some(slot) = app.kernel.slots.try_untracked(&PLUGIN_POLL_STATE) else {
        return false;
    };
    let live_dormant_at = if host_idle_clean {
        dormant::sync_idle_wake(app, dormant_state, tx)
    } else {
        None
    };
    let translated_app_timer = app_next_timer
        .map(|due| translate_app_deadline(slot, snap.now, app_now, due));
    let live_next_timer_at = merge_deadline(scan.earliest_deadline, translated_app_timer);
    let session_signal_seq =
        app.transcript_edits.session_signal_version(snap.transcript_stamp.0, snap.transcript_stamp.1);
    let mut state = slot.state.get();
    let effect = step(
        &mut state,
        PollEvent::Check(QuiescentProbe {
            now: snap.now,
            live_next_timer_at,
            live_dormant_at,
            watched_stamp: snap.watched_stamp,
            transcript_stamp: snap.transcript_stamp,
            session_signal_seq,
            active_render_anchor,
            any_running_watches_raw_transcript: scan.any_watches_raw_transcript,
            any_running_watches_session_transcript: scan.any_watches_session_transcript,
            epoch: snap.entry_epoch,
            store_gen: snap.entry_store_gen,
            wake_seq: snap.entry_wake_seq,
            vm_fingerprint: scan.fingerprint,
            host_idle_clean,
            app_half_clean,
        }),
    );
    slot.state.set(state);
    if effect == PollEffect::SkipQuiescent {
        sync_timer_wake(slot, snap.now, live_next_timer_at, tx);
        true
    } else {
        false
    }
}

/// Records the post-poll state into [`PLUGIN_POLL_STATE`], transitioning to
/// [`PluginPollState::Quiescent`](super::PluginPollState::Quiescent) only when the full poll settled cleanly with zero concurrent
/// waker, epoch, or store races, and syncs [`PLUGIN_TIMER_WAKE_KEY`](super::PLUGIN_TIMER_WAKE_KEY) to the exact earliest
/// `Script::next_deadline()` (with process-wide `AppHalf` deadlines translated onto this window's
/// clock domain).
pub(crate) fn settle(app: &App, snap: PollSnap, changed: bool, asked: bool, dormant_serviced: bool, tx: &mut Tx) {
    let Some(slot) = app.kernel.slots.try_untracked(&PLUGIN_POLL_STATE) else { return; };
    let plugins = rune::Tracked::untracked(&app.plugins);
    let dormant_state = dormant::readiness(app, tx.input_waiting());
    // If `dormant::poll` was skipped this turn and work became ready mid-poll, arm an immediate
    // next-frame wake instead of cancelling the key so the ready dormant plugin wakes next tick.
    let wake_readiness = match dormant_state {
        DormantReadiness::ReadyNow if !dormant_serviced => DormantReadiness::DueAfter(0.0),
        other => other,
    };
    let next_dormant_at = dormant::sync_idle_wake(app, wake_readiness, tx);
    if !allow_quiesce() || changed || asked {
        lifecycle::clear_zero_vm_ready(app);
        let window_timer = earliest_window_timer_at(plugins);
        let app_timer = app_half::next_timer_at().map(|due| {
            translate_app_deadline(slot, snap.now, app_half::clock_now(snap.now), due)
        });
        sync_timer_wake(slot, snap.now, merge_deadline(window_timer, app_timer), tx);
        let mut st = slot.state.get();
        let _ = step(&mut st, PollEvent::MarkDirty);
        slot.state.set(st);
        return;
    }
    let exit_epoch = epoch();
    let exit_store_gen = services::store::generation();
    let exit_wake_seq = plugins.wake_seq.load(Ordering::Acquire);
    let exit_transcript = (rune::Tracked::id(&app.transcripts), rune::Tracked::version(&app.transcripts));
    let session_signal_seq =
        app.transcript_edits.session_signal_version(exit_transcript.0, exit_transcript.1);
    let no_concurrent_wake = exit_epoch == snap.entry_epoch
        && exit_store_gen == snap.entry_store_gen
        && exit_wake_seq == snap.entry_wake_seq
        && exit_transcript == snap.transcript_stamp;
    let running_vms = lifecycle::running_vm_count(app);
    let has_app_half = app_half::has_running();
    let scan = if running_vms == 0 {
        VmScan {
            has_running_vm: false,
            any_watches_raw_transcript: false,
            any_watches_session_transcript: false,
            queues_clean: true,
            earliest_deadline: None,
            fingerprint: 0,
        }
    } else {
        let cur_closed_seq = services::app_meta::host_window_closed_seq();
        let cur_removed_seq = services::app_meta::workspace_removed_seq();
        scan_vms(plugins, cur_closed_seq, cur_removed_seq)
    };
    let any_live_vm = scan.has_running_vm || has_app_half;
    let dormant_ready = matches!(dormant_state, dormant::DormantReadiness::ReadyNow);
    let (active_render_anchor, timeline_anchor_synced) = services::timeline::render_anchor_state(app);
    let queues_ok = no_concurrent_wake
        && scan.queues_clean
        && host_queues_clean(
            app,
            plugins,
            exit_epoch,
            exit_store_gen,
            dormant_ready,
            timeline_anchor_synced,
        );
    let host_idle_clean = queues_ok && any_live_vm;
    let app_now = app_half::clock_now(snap.now);
    let (app_half_clean, app_next_timer) = if queues_ok {
        app_half::probe_idle(app, app_now, exit_epoch, exit_store_gen)
    } else {
        (false, app_half::next_timer_at())
    };
    if !any_live_vm && queues_ok && app_half_clean {
        arm_zero_vm_quiescent(app, snap, tx, next_dormant_at);
    }
    let translated_app_timer = app_next_timer
        .map(|due| translate_app_deadline(slot, snap.now, app_now, due));
    let next_vm_timer_at = merge_deadline(scan.earliest_deadline, translated_app_timer);
    sync_timer_wake(slot, snap.now, next_vm_timer_at, tx);
    let mut state = slot.state.get();
    let _ = step(
        &mut state,
        PollEvent::Settled {
            now: snap.now,
            next_vm_timer_at,
            next_dormant_at,
            watched_stamp: snap.watched_stamp,
            transcript_stamp: snap.transcript_stamp,
            session_signal_seq,
            active_render_anchor,
            epoch: exit_epoch,
            store_gen: exit_store_gen,
            wake_seq: exit_wake_seq,
            vm_fingerprint: scan.fingerprint,
            host_idle_clean,
            app_half_clean,
        },
    );
    slot.state.set(state);
}
