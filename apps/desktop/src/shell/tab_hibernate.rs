//! Idle background tab and completed subagent hibernation.
//!
//! Evicts **only** reloadable heavy payloads (`pages`, `transcripts`, `context_windows`, stale
//! `review` diffs, `turn_diffs`) for completed non-visible subagents after [`SUBAGENT_IDLE_SECS`]
//! (60 s) and untouched background tabs outside the [`WARM_BACKGROUND_TABS`] (2) MRU buffer after
//! [`TAB_IDLE_SECS`] (180 s). Tabs, catalog metadata (titles/badges/unread dots), saved scroll
//! places (`restore::RESTORE` / `KEPT_PLACES`, `timeline_fx.ends`), and composer drafts remain
//! untouched. Re-selecting a hibernated tab reloads via `select_tab` -> `open` -> `begin_open` ->
//! `open_page` (or `read_shown_session` for direct route assignments).

#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};

use opencode_kit::servers::ServerKey;
use rune::Tracked;

use crate::{App, Route, Source, windows};

const SUBAGENT_IDLE_SECS: f64 = 60.0;
const TAB_IDLE_SECS: f64 = 180.0;
const BUSY_RECHECK_SECS: f64 = 60.0;
const WARM_BACKGROUND_TABS: usize = 2;
const CLOCK_EPS: f64 = 1e-6;

type SessionKey = (ServerKey, String);

/// Idle session category determining its hibernation grace window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CoolKind { Subagent, BackgroundTab }

impl CoolKind {
    fn grace_secs(self) -> f64 {
        match self { Self::Subagent => SUBAGENT_IDLE_SECS, Self::BackgroundTab => TAB_IDLE_SECS }
    }
}

/// Explicit warmth state machine for one resident session tracked by this window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum TabWarmth { Active, Busy, WarmMru { left_at: f64 }, Cooling { idle_since: f64, kind: CoolKind } }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WarmthInput { Active, Busy, WarmMru, Idle(CoolKind) }

#[derive(Clone, Copy, Debug, PartialEq)]
enum WarmthOutcome { Keep { state: TabWarmth, due: Option<f64> }, Evict }

fn step_warmth(prev: Option<TabWarmth>, input: WarmthInput, now: f64, recheck: bool) -> WarmthOutcome {
    let since = match prev {
        Some(TabWarmth::Cooling { idle_since, .. }) => idle_since,
        Some(TabWarmth::WarmMru { left_at }) => left_at,
        Some(TabWarmth::Active | TabWarmth::Busy) | None => now,
    };
    match input {
        WarmthInput::Active => WarmthOutcome::Keep { state: TabWarmth::Active, due: None },
        WarmthInput::Busy => WarmthOutcome::Keep { state: TabWarmth::Busy, due: recheck.then_some(now + BUSY_RECHECK_SECS) },
        WarmthInput::WarmMru => WarmthOutcome::Keep { state: TabWarmth::WarmMru { left_at: since }, due: None },
        WarmthInput::Idle(kind) => {
            let due = since + kind.grace_secs();
            if now + CLOCK_EPS >= due {
                WarmthOutcome::Evict
            } else {
                WarmthOutcome::Keep { state: TabWarmth::Cooling { idle_since: since, kind }, due: Some(due) }
            }
        }
    }
}

/// Explicit wake-timer state machine for tab and subagent hibernation sweeps.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum SweepPhase { #[default] Idle, Armed { due: f64 } }

enum PhaseEvent { Observed { now: f64, next_due: Option<f64> }, Tick { now: f64 }, Swept { next_due: Option<f64> } }

enum PhaseEffect { None, WakeAt(f64), RunSweep }

fn step_phase(phase: &mut SweepPhase, event: PhaseEvent) -> PhaseEffect {
    match (*phase, event) {
        (_, PhaseEvent::Observed { next_due: None, .. })
        | (_, PhaseEvent::Swept { next_due: None }) => {
            *phase = SweepPhase::Idle;
            PhaseEffect::None
        }
        (_, PhaseEvent::Observed { now, next_due: Some(d) }) if d <= now + CLOCK_EPS => PhaseEffect::RunSweep,
        (SweepPhase::Idle, PhaseEvent::Observed { next_due: Some(d), .. })
        | (_, PhaseEvent::Swept { next_due: Some(d) }) => {
            *phase = SweepPhase::Armed { due: d };
            PhaseEffect::WakeAt(d)
        }
        (SweepPhase::Armed { due }, PhaseEvent::Observed { next_due: Some(d), .. }) if d + CLOCK_EPS < due => {
            *phase = SweepPhase::Armed { due: d };
            PhaseEffect::WakeAt(d)
        }
        (SweepPhase::Armed { due }, PhaseEvent::Tick { now }) if now + CLOCK_EPS >= due => PhaseEffect::RunSweep,
        _ => PhaseEffect::None,
    }
}

/// Untracked snapshot skipping steady-state frames without allocating or bumping `Tracked` cells.
/// Omits `transcripts` version so streaming token deltas never trigger scans (only map size does).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Fingerprint {
    route_ver: u64, tabs_ver: u64, running_ver: u64, pending_ver: u64,
    requests_ver: u64, inboxes_ver: u64, checkout_ver: u64,
    transcripts_len: usize, opening_present: bool, live: bool, online: bool,
}

impl Fingerprint {
    fn capture(s: &App) -> Self {
        let live = matches!(*Tracked::untracked(&s.source), Source::Live { .. });
        Self {
            route_ver: Tracked::version(&s.route),
            tabs_ver: Tracked::version(&s.tabs),
            running_ver: Tracked::version(&s.running),
            pending_ver: Tracked::version(&s.pending),
            requests_ver: Tracked::version(&s.requests),
            inboxes_ver: Tracked::version(&s.inboxes),
            checkout_ver: s.checkout.version(),
            transcripts_len: Tracked::untracked(&s.transcripts).len(),
            opening_present: Tracked::untracked(&s.opening).is_some(),
            live,
            online: live && !crate::reconnect::down(s),
        }
    }

    fn full_scan(prev: Option<Self>, next: Self) -> bool {
        prev.is_none_or(|p| p.route_ver != next.route_ver || p.tabs_ver != next.tabs_ver || p.checkout_ver != next.checkout_ver)
    }
}

/// Per-window hibernation state stored in [`HIBERNATE`].
#[derive(Default)]
pub(crate) struct TabHibernate {
    phase: SweepPhase,
    observed: Option<Fingerprint>,
    /// Root tab owning the active route so viewing a subagent never consumes an MRU slot.
    active_tab: Option<SessionKey>,
    /// Open non-draft session tabs in most-recently-visited order (index 0 = newest).
    recent_tabs: Vec<SessionKey>,
    /// Warmth strictly for currently resident tracked sessions.
    warmth: HashMap<SessionKey, TabWarmth>,
}

pub(crate) static HIBERNATE: opencode_kernel::Slot<TabHibernate> = opencode_kernel::Slot::new();

/// Scheduled hook (`stage::PERSIST_FLUSH`): zero allocations, zero `DerefMut` bumps, and zero
/// wakeups on steady-state frames. Always returns `false` (offscreen eviction alters no pixels).
pub(crate) fn poll(s: &mut App, now: f64, tx: &mut rune::Tx) -> bool {
    if !now.is_finite() || Tracked::untracked(&s.fixture_run.stage).is_some() {
        return false;
    }
    let fp = Fingerprint::capture(s);
    let (prev_fp, prev_phase) = s.kernel.slots.try_untracked(&HIBERNATE)
        .map_or((None, SweepPhase::Idle), |h| (h.observed, h.phase));
    let changed = prev_fp != Some(fp);
    if !changed {
        let mut probe = prev_phase;
        if matches!(step_phase(&mut probe, PhaseEvent::Tick { now }), PhaseEffect::None) {
            return false;
        }
    }

    let mut state = std::mem::take(s.kernel.slots.get_or_default(&HIBERNATE));
    if prev_fp.is_none_or(|p| p.route_ver != fp.route_ver || p.tabs_ver != fp.tabs_ver) || state.active_tab.is_none() {
        state.active_tab = update_recent_tabs(s, &mut state.recent_tabs);
    }
    let active_tab = state.active_tab.as_ref();
    let effect = if !changed {
        step_phase(&mut state.phase, PhaseEvent::Tick { now })
    } else {
        let next_due = if Fingerprint::full_scan(prev_fp, fp) {
            run_all_servers(s, active_tab, &state.recent_tabs, &mut state.warmth, now, false)
        } else {
            scan_active_only(s, active_tab, &state.recent_tabs, &mut state.warmth, now)
        };
        step_phase(&mut state.phase, PhaseEvent::Observed { now, next_due })
    };
    let final_effect = match effect {
        PhaseEffect::RunSweep => {
            let next_due = run_all_servers(s, active_tab, &state.recent_tabs, &mut state.warmth, now, true);
            step_phase(&mut state.phase, PhaseEvent::Swept { next_due })
        }
        other => other,
    };
    state.observed = Some(Fingerprint::capture(s));
    *s.kernel.slots.get_or_default(&HIBERNATE) = state;
    if let PhaseEffect::WakeAt(due) = final_effect {
        tx.wake_at(due);
    }
    false
}

fn update_recent_tabs(s: &mut App, recent: &mut Vec<SessionKey>) -> Option<SessionKey> {
    let open: HashSet<SessionKey> = Tracked::untracked(&s.tabs)
        .iter()
        .filter(|t| !t.is_draft())
        .map(|t| (t.server.clone(), t.id.clone()))
        .collect();
    recent.retain(|k| open.contains(k));
    let Route::Session { server, id } = Tracked::untracked(&s.route) else { return None };
    let (server, id) = (server.clone(), id.clone());
    let root = crate::servers::runtime::with_server(s, &server, |s| s.root_of(&id).to_owned()).unwrap_or(id);
    let key = (server, root);
    if !open.contains(&key) { return None; }
    if let Some(pos) = recent.iter().position(|k| *k == key) { recent.remove(pos); }
    recent.insert(0, key.clone());
    Some(key)
}

fn warm_mru_tabs(s: &App, active_tab: Option<&SessionKey>, recent: &[SessionKey]) -> HashSet<SessionKey> {
    let tabs = Tracked::untracked(&s.tabs);
    recent.iter()
        .filter(|k| active_tab != Some(*k) && tabs.iter().any(|t| !t.is_draft() && t.server == k.0 && t.id == k.1))
        .take(WARM_BACKGROUND_TABS)
        .cloned()
        .collect()
}

fn scan_active_only(s: &mut App, active_tab: Option<&SessionKey>, recent: &[SessionKey], warmth: &mut HashMap<SessionKey, TabWarmth>, now: f64) -> Option<f64> {
    let warm_mru = warm_mru_tabs(s, active_tab, recent);
    let active_key = crate::servers::runtime::active(s).clone();
    let other_unreported = windows::any_other_window_unreported(&Tracked::untracked(&s.window).id);
    let r = eval_current_server(s, &active_key, true, other_unreported, &warm_mru, warmth, now, false);
    let mut earliest = if r.evict.is_empty() { r.earliest_due } else { min_due(r.earliest_due, Some(now)) };
    for ((_, _), w) in warmth.iter().filter(|((srv, _), _)| *srv != active_key) {
        let d = match *w {
            TabWarmth::Cooling { idle_since, kind } => Some(idle_since + kind.grace_secs()),
            TabWarmth::Busy => Some(now + BUSY_RECHECK_SECS),
            TabWarmth::Active | TabWarmth::WarmMru { .. } => None,
        };
        earliest = min_due(earliest, d);
    }
    earliest
}

fn run_all_servers(s: &mut App, active_tab: Option<&SessionKey>, recent: &[SessionKey], warmth: &mut HashMap<SessionKey, TabWarmth>, now: f64, apply_evict: bool) -> Option<f64> {
    let initial = crate::servers::runtime::active(s).clone();
    let keys = s.checkout.keys();
    let key_set: HashSet<&ServerKey> = keys.iter().collect();
    warmth.retain(|(srv, _), _| key_set.contains(srv));
    let warm_mru = warm_mru_tabs(s, active_tab, recent);
    let other_unreported = windows::any_other_window_unreported(&Tracked::untracked(&s.window).id);
    let (mut earliest, mut evicted, mut warm, mut dirs, mut parked_inboxes) =
        (None, HashSet::new(), HashSet::new(), HashSet::new(), Vec::new());

    for key in &keys {
        let is_initial = *key == initial;
        let _ = crate::servers::runtime::with_server(s, key, |s| {
            let r = eval_current_server(s, key, is_initial, other_unreported, &warm_mru, warmth, now, apply_evict);
            earliest = min_due(earliest, if !apply_evict && !r.evict.is_empty() { Some(now) } else { r.earliest_due });
            if apply_evict {
                evicted.extend(r.evict);
                warm.extend(r.warm_ids);
                dirs.extend(r.warm_dirs);
                if !is_initial {
                    parked_inboxes.extend(Tracked::untracked(&s.inboxes).values().flat_map(|i| i.items.iter().map(|it| it.id.clone())));
                }
            }
        });
    }
    if !apply_evict || evicted.is_empty() { return earliest; }

    let drop_global: HashSet<String> = evicted.into_iter().filter(|id| !warm.contains(id)).collect();
    if !drop_global.is_empty() {
        if s.kernel.slots.try_untracked(&crate::review::REVIEW).is_some() {
            let review = s.kernel.slots.get_mut(&crate::review::REVIEW);
            for id in &drop_global { review.sessions.remove(id); }
            let keep_refs: HashSet<&str> = warm.iter().map(String::as_str).collect();
            review.prune_cache(&keep_refs, &dirs);
        }
        s.turn_diffs.retain(&|id| !drop_global.contains(id));
    }
    if !other_unreported { retain_global_user_messages(s, &parked_inboxes); }
    #[cfg(not(target_arch = "wasm32"))]
    crate::purge_free_pages_soft();
    earliest
}

struct ServerReport { earliest_due: Option<f64>, evict: Vec<String>, warm_ids: HashSet<String>, warm_dirs: HashSet<String> }

#[allow(clippy::too_many_arguments)]
fn eval_current_server(
    s: &mut App,
    server: &ServerKey,
    is_initial: bool,
    other_unreported: bool,
    warm_mru: &HashSet<SessionKey>,
    warmth: &mut HashMap<SessionKey, TabWarmth>,
    now: f64,
    apply_evict: bool,
) -> ServerReport {
    let resident: Vec<String> = Tracked::untracked(&s.transcripts).keys().cloned().collect();
    let resident_set: HashSet<&str> = resident.iter().map(String::as_str).collect();
    warmth.retain(|(srv, sid), _| srv != server || resident_set.contains(sid.as_str()));

    let reloadable = !other_unreported
        && matches!(*Tracked::untracked(&s.source), Source::Live { .. })
        && Tracked::untracked(&s.pages).has_pool()
        && !crate::reconnect::down(s);
    let (active_ids, busy_ids, aux_busy) = collect_protected(s, server, is_initial, &resident);
    let open_tabs: HashSet<String> = Tracked::untracked(&s.tabs).iter()
        .filter(|t| !t.is_draft() && t.server == *server).map(|t| t.id.clone()).collect();

    let (mut earliest_due, mut evict, mut warm_ids) = (None, Vec::new(), HashSet::new());
    for sid in &resident {
        let key = (server.clone(), sid.clone());
        let is_tab = open_tabs.contains(sid);
        let is_subagent = !is_tab && s.session(sid).is_some_and(|info| info.parent.is_some());
        if !is_tab && !is_subagent { warmth.remove(&key); continue; }
        if !reloadable {
            warm_ids.insert(sid.clone());
            warmth.insert(key, TabWarmth::Active);
            continue;
        }
        let input = if active_ids.contains(sid) { WarmthInput::Active }
            else if busy_ids.contains(sid) { WarmthInput::Busy }
            else if is_tab && warm_mru.contains(&key) { WarmthInput::WarmMru }
            else if is_subagent { WarmthInput::Idle(CoolKind::Subagent) }
            else { WarmthInput::Idle(CoolKind::BackgroundTab) };
        match step_warmth(warmth.get(&key).copied(), input, now, !is_initial || aux_busy.contains(sid)) {
            WarmthOutcome::Keep { state, due } => {
                warmth.insert(key, state);
                warm_ids.insert(sid.clone());
                earliest_due = min_due(earliest_due, due);
            }
            WarmthOutcome::Evict => {
                evict.push(sid.clone());
                if apply_evict { warmth.remove(&key); }
            }
        }
    }
    if apply_evict {
        for sid in &evict {
            s.pages.forget(sid);
            s.transcript_edits.remove(&mut s.transcripts, sid);
            s.context_windows.forget(server.as_str(), sid);
            if s.kernel.slots.try_untracked(&crate::events::STREAM_GAPS).is_some_and(|g| g.0.contains_key(sid)) {
                s.kernel.slots.get_mut(&crate::events::STREAM_GAPS).0.remove(sid);
            }
        }
    }
    warm_ids.extend(active_ids);
    warm_ids.extend(busy_ids);
    warm_ids.extend(warm_mru.iter().filter(|(srv, _)| srv == server).map(|(_, id)| id.clone()));
    let warm_dirs = if apply_evict {
        Tracked::untracked(&s.sessions).iter()
            .filter(|sess| warm_ids.contains(&sess.id))
            .map(|sess| crate::review::dir_key(&sess.directory))
            .filter(|d| !d.is_empty()).collect()
    } else { HashSet::new() };
    ServerReport { earliest_due, evict, warm_ids, warm_dirs }
}

/// Collects `(active, busy, aux_busy)` with full ancestor chains so viewing or running a subagent
/// keeps its parent chain warm while completed sibling subagents stay eligible for eviction.
fn collect_protected(s: &App, server: &ServerKey, is_initial: bool, resident: &[String]) -> (HashSet<String>, HashSet<String>, HashSet<String>) {
    let (mut active, mut busy, mut aux) = (HashSet::new(), HashSet::new(), HashSet::new());
    let chain = |set: &mut HashSet<String>, id: &str| set.extend(s.ancestors(id).map(str::to_owned));

    if let Route::Session { server: srv, id } = Tracked::untracked(&s.route) && srv == server { chain(&mut active, id); }
    if let Some(o) = Tracked::untracked(&s.opening) {
        if is_initial { chain(&mut active, &o.id); }
        if let Route::Session { server: srv, id } = &o.from && srv == server { chain(&mut active, id); }
    }
    for id in windows::other_windows_shown(&Tracked::untracked(&s.window).id, server) { chain(&mut active, &id); }
    for id in Tracked::untracked(&s.running) { chain(&mut busy, id); }
    for (id, inbox) in Tracked::untracked(&s.inboxes) { if !inbox.items.is_empty() { chain(&mut busy, id); } }
    for p in Tracked::untracked(&s.pending) { if !p.session().is_empty() && p.session() != "global" { chain(&mut busy, p.session()); } }
    for (sid, _) in Tracked::untracked(&s.requests) { if !sid.is_empty() && sid != "global" { chain(&mut busy, sid); } }

    let mut mark_aux = |id: &str| { chain(&mut busy, id); chain(&mut aux, id); };
    if let crate::submit::State::Held { route: Route::Session { server: srv, id }, .. } = &Tracked::untracked(&s.queue.submit).state
        && srv == server { mark_aux(id); }

    let (starts, stops, unsent) = (Tracked::untracked(&s.queue.starts), Tracked::untracked(&s.stops), Tracked::untracked(&s.unsent));
    let rewind = s.kernel.slots.try_untracked(&crate::rewind::REWIND);
    for sid in resident {
        if starts.has(sid) || stops.has(sid) || unsent.latest_for_session(sid).is_some()
            || unsent.has_pending_start(sid) || rewind.is_some_and(|r| r.busy(sid)) { mark_aux(sid); }
    }
    for (sid, _, _) in &s.composer_ext.attach.echoes { mark_aux(sid); }
    if let Some(ops) = s.kernel.slots.try_untracked(&crate::queue::QUEUE_OPS) {
        for (sid, q) in ops { if q.busy() || q.editing().is_some() || q.undoing() || q.doubted().is_some() { mark_aux(sid); } }
    }
    if let Some(sid) = s.kernel.slots.try_untracked(&crate::fork::FORK).and_then(|f| f.active()) { mark_aux(sid); }
    if let Some(shells) = s.kernel.slots.try_untracked(&crate::subagents::SHELLS) {
        for sh in shells.running() { mark_aux(&sh.session); }
        if let crate::subagents::activity::Panel::Shell { shell, .. } = &shells.activity.panel { chain(&mut active, &shell.session); }
        for key in shells.activity.stopping.keys() { mark_aux(key); }
        if let Some(tracker) = shells.jobs.get(server.as_str()) {
            for job in tracker.running() { mark_aux(job.owner()); }
        }
    }
    (active, busy, aux)
}

fn retain_global_user_messages(s: &App, parked_inbox_ids: &[String]) {
    let active_server = crate::servers::runtime::active(s).clone();
    let cached = Tracked::untracked(&s.pages).user_message_ids();
    let parked = crate::servers::runtime::parked_user_message_ids(s);
    let other_cached = windows::other_windows_cached_user_messages(&Tracked::untracked(&s.window).id);
    let other_peer = crate::servers::runtime::other_peer_user_message_ids(&active_server);
    let inbox_ids: Vec<&str> = Tracked::untracked(&s.inboxes).values()
        .flat_map(|i| i.items.iter().map(|it| it.id.as_str()))
        .chain(parked_inbox_ids.iter().map(String::as_str)).collect();
    let keep: HashSet<&str> = Tracked::untracked(&s.transcripts).values()
        .flat_map(|t| t.messages.iter())
        .filter_map(|m| match m { opencode_kit::model::Message::User { id, .. } => Some(id.as_str()), _ => None })
        .chain(cached.iter().map(String::as_str))
        .chain(parked.iter().map(String::as_str))
        .chain(other_cached.iter().map(String::as_str))
        .chain(other_peer.iter().map(String::as_str))
        .chain(inbox_ids).collect();
    opencode_kit::model::retain_user_messages(&|id| keep.contains(id));
}

fn min_due(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) { (Some(x), Some(y)) => Some(x.min(y)), (x, None) => x, (None, y) => y }
}
