//! Explicit per-window poll cadence state machines (`PollCadence`, `SettingsGate`,
//! `BgServerCadence`) and per-system deferral bitmasks for [`crate::tick`].

#![forbid(unsafe_code)]

use rune::{Tracked, Tx, WakeKey};

use crate::App;

/// Maximum interval (seconds) between full background polls during active resize drags.
pub(crate) const DRAG_BG_INTERVAL_SECS: f64 = 0.10;
/// Maximum interval (seconds) between full system polls on quiet animation frames.
pub(crate) const QUIET_FULL_INTERVAL_SECS: f64 = 0.08;
/// Maximum interval (seconds) between parked background server swaps on quiet animation frames.
pub(crate) const QUIET_BG_SRV_INTERVAL_SECS: f64 = 0.10;
/// Trailing single-shot flush delay (seconds) armed when a same-clock follow-up defers work.
pub(crate) const SAME_FRAME_FLUSH_DELAY_SECS: f64 = 0.016;

pub(crate) const CADENCE_WAKE_KEY: WakeKey = WakeKey::new(0x5449_434B_504F_4C4C);
pub(crate) const BG_SRV_WAKE_KEY: WakeKey = WakeKey::new(0x4247_5352_5650_4F4C);

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum PollMode {
    #[default]
    Full,
    Quiet,
    Drag,
    SameFrame,
}

/// Explicit gate tracking Settings open/close so `Open -> Closed` flushes one cleanup pass and
/// steady-state closed ticks skip all `settings.*` systems even in `PollMode::Full`.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum SettingsGate {
    #[default]
    Closed,
    Open,
}

#[inline]
const fn step_settings_gate(prev: SettingsGate, open: bool) -> (SettingsGate, bool) {
    match (prev, open) {
        (_, true) => (SettingsGate::Open, false),
        (SettingsGate::Open, false) => (SettingsGate::Closed, false),
        (SettingsGate::Closed, false) => (SettingsGate::Closed, true),
    }
}

/// O(1) untracked structural stamp that escalates `PollMode::Quiet` immediately to `Full` on any
/// navigation, input-mutated surface, popup, focus, or session lifecycle change (excluding pure
/// streaming text deltas and spinner/cursor frames).
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct QuietStamp {
    cells: [u64; 12],
    slots: [u64; 11],
    epochs: [u64; 5],
    flags: u8,
}

#[inline]
fn slot_ver<T: 'static>(
    slots: &opencode_kernel::StateSlots,
    slot: &'static opencode_kernel::Slot<T>,
) -> u64 {
    slots.try_tracked(slot).map_or(0, Tracked::version)
}

#[inline]
fn str_hash(s: Option<&str>) -> u64 {
    let Some(s) = s else { return 0 };
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes() {
        h = (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3);
    }
    h | 1
}

pub(crate) fn capture_quiet_stamp(s: &App, tx: &Tx) -> QuietStamp {
    let sl = &s.kernel.slots;
    let sess = crate::session_cost::sessions_structural_version(s);
    let side = crate::panels::structural_version(s);
    let flags = u8::from(s.settings_open()) | (u8::from(s.plugins.window_blurred.get()) << 1) | (u8::from(s.narrow()) << 2);
    QuietStamp {
        cells: [
            Tracked::version(&s.route),
            Tracked::version(&s.tabs),
            Tracked::version(&s.popup),
            Tracked::version(&s.composer),
            Tracked::version(&s.settings),
            Tracked::version(&s.layout) ^ str_hash(Some(s.narrow_view())).rotate_left(11),
            Tracked::version(&s.plugins),
            Tracked::version(&s.running),
            Tracked::version(&s.inboxes),
            Tracked::version(&s.pending),
            Tracked::version(&s.requests),
            Tracked::version(&s.gestures.tab_preview),
        ],
        slots: [
            slot_ver(sl, &crate::switcher::SWITCHER),
            slot_ver(sl, &crate::home_search::HOME_SEARCH),
            slot_ver(sl, &crate::new_worktree::NEW_WORKTREE),
            slot_ver(sl, &crate::find::FIND),
            slot_ver(sl, &crate::mentions::MENTIONS),
            slot_ver(sl, &crate::session_menu::MENUS),
            slot_ver(sl, &crate::tab_hints::TAB_HINTS),
            slot_ver(sl, &crate::tabs::sections::SECTIONS),
            slot_ver(sl, &crate::line_comments::LINE_COMMENTS),
            slot_ver(sl, &crate::quote::QUOTE),
            slot_ver(sl, &crate::project_switcher::PROJECT_SWITCHER),
        ],
        epochs: [
            s.checkout.version(),
            sess.0 ^ sess.1.rotate_left(17),
            side.0 ^ side.1.rotate_left(17),
            crate::plugin_host::epoch() ^ crate::plugin_host::contrib::epoch().rotate_left(23),
            str_hash(tx.focused()) ^ Tracked::version(&s.gestures.tab_drag).rotate_left(7),
        ],
        flags,
    }
}

#[derive(Clone, Copy)]
pub(crate) enum WakeEffect {
    None,
    At(f64),
    Cancel,
}

#[derive(Clone, Copy, Default)]
pub(crate) enum PollCadence {
    #[default]
    Initial,
    Active {
        last_full_at: f64,
        last_poll_at: f64,
        last_full_stamp: QuietStamp,
        settings: SettingsGate,
    },
    Dragging {
        last_full_at: f64,
        settings: SettingsGate,
    },
}

#[derive(Clone, Copy)]
pub(crate) struct PollCadenceInput {
    pub(crate) now: f64,
    pub(crate) throttle: bool,
    pub(crate) dragging: bool,
    pub(crate) input_active: bool,
    pub(crate) settings_open: bool,
    pub(crate) stamp: QuietStamp,
}

#[derive(Clone, Copy)]
pub(crate) struct PollCadenceDecision {
    pub(crate) mode: PollMode,
    pub(crate) skip_settings: bool,
    pub(crate) wake: WakeEffect,
}

pub(crate) fn step_poll_cadence(
    state: &mut PollCadence,
    i: PollCadenceInput,
) -> PollCadenceDecision {
    let prev_settings = match *state {
        PollCadence::Initial => SettingsGate::Closed,
        PollCadence::Active { settings, .. } | PollCadence::Dragging { settings, .. } => settings,
    };
    let (settings, skip_settings) = step_settings_gate(prev_settings, i.settings_open);
    if !i.throttle {
        *state = if i.dragging {
            PollCadence::Dragging { last_full_at: i.now, settings }
        } else {
            PollCadence::Active {
                last_full_at: i.now,
                last_poll_at: i.now,
                last_full_stamp: i.stamp,
                settings,
            }
        };
        return PollCadenceDecision {
            mode: PollMode::Full,
            skip_settings,
            wake: WakeEffect::Cancel,
        };
    }
    match (*state, i.dragging) {
        (PollCadence::Dragging { .. }, false) => {
            *state = PollCadence::Active {
                last_full_at: i.now,
                last_poll_at: i.now,
                last_full_stamp: i.stamp,
                settings,
            };
            PollCadenceDecision { mode: PollMode::Full, skip_settings, wake: WakeEffect::Cancel }
        }
        (
            PollCadence::Dragging { last_full_at, .. } | PollCadence::Active { last_full_at, .. },
            true,
        ) if i.now >= last_full_at && (i.now - last_full_at) + 1e-4 < DRAG_BG_INTERVAL_SECS => {
            *state = PollCadence::Dragging { last_full_at, settings };
            PollCadenceDecision {
                mode: PollMode::Drag,
                skip_settings,
                wake: WakeEffect::At(last_full_at + DRAG_BG_INTERVAL_SECS),
            }
        }
        (_, true) => {
            *state = PollCadence::Dragging { last_full_at: i.now, settings };
            PollCadenceDecision { mode: PollMode::Full, skip_settings, wake: WakeEffect::Cancel }
        }
        (PollCadence::Initial, false) => {
            *state = PollCadence::Active {
                last_full_at: i.now,
                last_poll_at: i.now,
                last_full_stamp: i.stamp,
                settings,
            };
            PollCadenceDecision { mode: PollMode::Full, skip_settings, wake: WakeEffect::None }
        }
        (PollCadence::Active { last_full_at, last_poll_at, last_full_stamp, .. }, false) => {
            let quiet_state = !i.input_active && i.stamp == last_full_stamp;
            if quiet_state && i.now.to_bits() == last_poll_at.to_bits() {
                *state =
                    PollCadence::Active { last_full_at, last_poll_at, last_full_stamp, settings };
                PollCadenceDecision {
                    mode: PollMode::SameFrame,
                    skip_settings,
                    wake: WakeEffect::At(i.now + SAME_FRAME_FLUSH_DELAY_SECS),
                }
            } else if quiet_state
                && i.now >= last_full_at
                && (i.now - last_full_at) + 1e-4 < QUIET_FULL_INTERVAL_SECS
            {
                *state = PollCadence::Active {
                    last_full_at,
                    last_poll_at: i.now,
                    last_full_stamp,
                    settings,
                };
                PollCadenceDecision {
                    mode: PollMode::Quiet,
                    skip_settings,
                    wake: WakeEffect::At(last_full_at + QUIET_FULL_INTERVAL_SECS),
                }
            } else {
                *state = PollCadence::Active {
                    last_full_at: i.now,
                    last_poll_at: i.now,
                    last_full_stamp: i.stamp,
                    settings,
                };
                PollCadenceDecision {
                    mode: PollMode::Full,
                    skip_settings,
                    wake: WakeEffect::Cancel,
                }
            }
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) enum BgServerCadence {
    #[default]
    Initial,
    Active { last_polled_at: f64 },
    Dragging { last_polled_at: f64 },
}

pub(crate) fn step_bg_server_cadence(
    state: &mut BgServerCadence,
    now: f64,
    throttle: bool,
    dragging: bool,
    mode: PollMode,
) -> (bool, WakeEffect) {
    if !throttle {
        *state = if dragging {
            BgServerCadence::Dragging { last_polled_at: now }
        } else {
            BgServerCadence::Active { last_polled_at: now }
        };
        return (true, WakeEffect::Cancel);
    }
    match (*state, dragging) {
        (BgServerCadence::Dragging { .. }, false) => {
            *state = BgServerCadence::Active { last_polled_at: now };
            (true, WakeEffect::Cancel)
        }
        (BgServerCadence::Dragging { last_polled_at } | BgServerCadence::Active { last_polled_at }, true)
            if now >= last_polled_at && (now - last_polled_at) + 1e-4 < DRAG_BG_INTERVAL_SECS =>
        {
            *state = BgServerCadence::Dragging { last_polled_at };
            (false, WakeEffect::At(last_polled_at + DRAG_BG_INTERVAL_SECS))
        }
        (_, true) => {
            *state = BgServerCadence::Dragging { last_polled_at: now };
            (true, WakeEffect::Cancel)
        }
        (BgServerCadence::Initial, false) => {
            *state = BgServerCadence::Active { last_polled_at: now };
            (true, WakeEffect::None)
        }
        (BgServerCadence::Active { last_polled_at }, false) => {
            if now.to_bits() == last_polled_at.to_bits() && mode != PollMode::Full {
                (false, WakeEffect::At(now + SAME_FRAME_FLUSH_DELAY_SECS))
            } else if mode == PollMode::Quiet
                && now >= last_polled_at
                && (now - last_polled_at) + 1e-4 < QUIET_BG_SRV_INTERVAL_SECS
            {
                (false, WakeEffect::At(last_polled_at + QUIET_BG_SRV_INTERVAL_SECS))
            } else {
                *state = BgServerCadence::Active { last_polled_at: now };
                (true, WakeEffect::Cancel)
            }
        }
    }
}

#[inline]
pub(crate) fn apply_wake(tx: &mut Tx, key: WakeKey, wake: WakeEffect) {
    match wake {
        WakeEffect::None => {}
        WakeEffect::At(due) => tx.wake_at_key(key, due),
        WakeEffect::Cancel => tx.cancel_wake(key),
    }
}

const SKIP_SAME_FRAME: u8 = 1 << 0;
const SKIP_SETTINGS_CLOSED: u8 = 1 << 1;
const SKIP_QUIET: u8 = 1 << 2;
const SKIP_DRAG: u8 = 1 << 3;

#[inline]
pub(crate) const fn skip_mask_for(mode: PollMode, skip_settings: bool) -> u8 {
    let settings = if skip_settings { SKIP_SETTINGS_CLOSED } else { 0 };
    match mode {
        PollMode::Full => settings,
        PollMode::SameFrame => SKIP_SAME_FRAME | settings,
        PollMode::Quiet => SKIP_SAME_FRAME | SKIP_QUIET | settings,
        PollMode::Drag => SKIP_SAME_FRAME | SKIP_QUIET | SKIP_DRAG | settings,
    }
}

/// Per-system deferral bitmasks evaluated once per resolved schedule into `SkipPlan`.
/// `tab-groups.poll` stays always-live (O(1) via `AutoGroupStamp`); `files.poll` and
/// `dictation.poll` stay live during `Quiet` (deferred only in `Drag`) so active video playback
/// and live dictation meters run at full frame rate.
pub(crate) fn system_skip_flags(name: &'static str) -> u8 {
    match name {
        "windows.persist" | "tab_hibernate.poll" | "annotations.poll_saved"
        | "updater.poll_owed" | "windows.peer.behind" | "reconnect.audit"
        | "free_limit.poll" | "servers.health" | "projects.home" | "project_switcher.poll"
        | "launch.trace" | "appearance.poll" | "text_rendering.poll" | "language.poll"
        | "export_logs.poll" | "updater.poll" | "egg.poll" | "office.poll" | "glitch.poll"
        | "open_in.poll" | "tips.poll" | "automations.poll" | "auto_tab_groups.poll"
        | "snooze-tabs.poll" | "workspace_tools.rune_mcp" => SKIP_SAME_FRAME,
        "settings.search" | "settings.servers_unavailable" | "settings.worktrees"
        | "settings.project" | "settings.about" | "settings.theme_picker"
        | "settings.projects" => SKIP_SETTINGS_CLOSED,
        "restore.persist" | "session_menu.unread" | "session_menu.preferences"
        | "restore.places" | "restore.undo" | "appearance.icons" | "speech.poll"
        | "notifications.poll" | "deep_links.drain" | "flags.poll" | "quote.poll"
        | "line_comments.poll" | "history.message_nav" | "files.reply_links"
        | "turn_errors.poll" | "copied.poll" | "diagram.poll" | "model_picker.hover"
        | "background.poll" | "find.poll" | "workspace_tools.home_search" | "switcher.poll"
        | "location_missing.poll" | "mentions.poll" | "session_menu.poll_rename"
        | "session_menu.poll_delete" | "workspace_tools.branch_picker" | "browser_rpc.poll"
        | "turn_diffs.poll" | "review.poll" | "plugin_host.inspector.poll"
        | "tab_hints.poll" | "tab_preview.poll" | "sidebar-sections.poll"
        | "new_navigation.poll" | "inbox_model.poll" | "session_status.poll" => SKIP_QUIET,
        "dictation.poll" | "files.poll" => SKIP_DRAG,
        _ => 0,
    }
}
/// Idle window (seconds) after the last plugin VM activity before quiet animation ticks defer
/// `script.poll` to the next full poll pass (`QUIET_FULL_INTERVAL_SECS`).
const VM_IDLE_SETTLE_SECS: f64 = 0.25;

#[derive(Clone, Copy)]
pub(crate) enum VmPollState {
    Active { until: f64, vm_calls: u64, renders: u64, version: u64 },
    Idle { vm_calls: u64, renders: u64, version: u64 },
}

#[derive(Default)]
pub(crate) struct VmPollTable(pub(crate) std::cell::RefCell<std::collections::HashMap<u64, VmPollState>>);

pub(crate) static VM_POLL_TABLE: opencode_kernel::Slot<VmPollTable> = opencode_kernel::Slot::new();

#[inline]
pub(crate) fn step_vm_should_poll(
    state: Option<VmPollState>,
    quiet_tick: bool,
    busy: bool,
    sig: (u64, u64, u64),
) -> bool {
    if !quiet_tick || busy {
        return true;
    }
    !matches!(
        state,
        Some(VmPollState::Idle { vm_calls, renders, version }) if (vm_calls, renders, version) == sig
    )
}

#[inline]
pub(crate) fn next_vm_poll_state(
    prev: Option<VmPollState>,
    now: f64,
    active: bool,
    sig: (u64, u64, u64),
) -> VmPollState {
    let (vm_calls, renders, version) = sig;
    let sig_changed = match prev {
        Some(VmPollState::Active { vm_calls: c, renders: r, version: v, .. })
        | Some(VmPollState::Idle { vm_calls: c, renders: r, version: v }) => (c, r, v) != sig,
        None => true,
    };
    if active || sig_changed {
        return VmPollState::Active { until: now + VM_IDLE_SETTLE_SECS, vm_calls, renders, version };
    }
    match prev {
        Some(VmPollState::Active { until, .. }) if now < until => {
            VmPollState::Active { until, vm_calls, renders, version }
        }
        _ => VmPollState::Idle { vm_calls, renders, version },
    }
}

/// Cooldown between 1 Hz OS sampler mutex probes in `perf::poll`.
pub(crate) const PERF_INGEST_COOLDOWN: std::time::Duration = std::time::Duration::from_millis(50);

/// Explicit gate throttling 1 Hz OS sample ingest locks and skipping same-clock quiet re-polls.
#[derive(Clone, Copy, Default)]
pub(crate) enum PerfIngestGate {
    #[default]
    Due,
    Settled { last_clock_bits: u64, last_drawn_seq: u64, next_ingest_at: rune::time::Instant },
}