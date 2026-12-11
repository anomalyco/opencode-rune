//! One-shot, lazy, silent Electron -> Rune in-app browser cookie migration.
//!
//! Lifecycle invariants:
//! - Never runs on app launch and never spawns the CEF browser engine.
//! - Runs lazily once the CEF browser engine first reaches `Ready` with cookie support AND the
//!   persisted one-shot marker in `opencode.sqlite` (`plugin.browser/rune.electronCookiesMigrated`)
//!   is absent AND Rune's CEF profile currently holds `0` cookies (live `CefCookieManager` check).
//! - Reads & silently decrypts Electron's channel-matched `Partitions/opencode-browser` DB on a
//!   background worker thread (macOS Keychain strictly non-interactive via
//!   `kSecUseAuthenticationUI = kSecUseAuthenticationUIFail`), sanitizes with `prepare_for_import`,
//!   and streams batches (`1,000` cookies / `2 MiB`) through `BrowserHost::import_profile_cookies`.
//! - Never displays an error toast or dialog; settles the marker cleanly on completion, absence
//!   of an Electron cookie DB, non-empty Rune profile, denied/unavailable silent key, read failure,
//!   or user-initiated manual cookie import / clear.

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use browser_pane::cookies::ProfileEvent;
use browser_pane::cookies::database::SnapshotScratch;
use browser_pane::cookies::electron::{SilentElectronRead, read_electron_cookies_silent};
use browser_pane::cookies::format::prepare_for_import;
use browser_pane::protocol::WireCookie;
use rune::time::Instant;

use super::cookie_import::{ANSWER_TIMEOUT, batches, engine_up};
use crate::App;

const MARKER_NAMESPACE: &str = "plugin.browser";
const MARKER_KEY: &str = "rune.electronCookiesMigrated";

type ReadSlot = Arc<Mutex<Option<SilentElectronRead>>>;

pub(super) struct SendingState {
    source_dir: PathBuf,
    batches: Vec<Vec<WireCookie>>,
    waiting: HashSet<u64>,
    imported: u32,
    failed: u32,
    protected: u32,
    skipped: u32,
    deadline: Instant,
}

pub(super) struct DrainingState {
    source_dir: PathBuf,
    waiting: HashSet<u64>,
    imported: u32,
    failed: u32,
    protected: u32,
    skipped: u32,
    deadline: Instant,
}

/// Explicit state machine for lazy one-shot Electron -> Rune browser cookie migration.
#[derive(Default)]
pub(super) enum State {
    /// Waiting for storage readiness and first live CEF engine ready (never spawns the engine).
    #[default]
    Idle,
    /// About to request Rune's live CEF profile cookie listing.
    AwaitingProfileCheck {
        deadline: Instant,
    },
    /// Asked the live CEF engine to list Rune's existing profile cookies (`request_id`) to ensure
    /// the profile currently has `0` cookies before migrating.
    CheckingProfile {
        request_id: u64,
        deadline: Instant,
    },
    /// Profile confirmed empty; about to spawn the read-only Electron worker thread.
    SpawningWorker {
        deadline: Instant,
    },
    /// Background worker is reading and silently decrypting Electron's cookie DB.
    Reading {
        slot: ReadSlot,
        deadline: Instant,
    },
    /// Streaming sanitized cookie batches into Rune's CEF profile via `import_profile_cookies`.
    Sending(Box<SendingState>),
    /// All batches sent; waiting for remaining `ProfileEvent::CookiesImported` acknowledgements.
    Draining(Box<DrainingState>),
    /// Transiently deferred for this run (e.g. engine closed early) without persisting the marker.
    Deferred,
    /// Permanently settled (marker already existed or was persisted to `opencode.sqlite`).
    Settled,
}

impl State {
    #[inline]
    pub(super) fn is_idle(&self) -> bool {
        matches!(self, Self::Idle | Self::Deferred | Self::Settled)
    }

    #[inline]
    pub(super) fn is_unstarted(&self) -> bool {
        matches!(self, Self::Idle)
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        match self {
            Self::Idle | Self::Deferred | Self::Settled => None,
            Self::AwaitingProfileCheck { deadline }
            | Self::CheckingProfile { deadline, .. }
            | Self::SpawningWorker { deadline }
            | Self::Reading { deadline, .. } => Some(*deadline),
            Self::Sending(s) => Some(s.deadline),
            Self::Draining(d) => Some(d.deadline),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SettleReason {
    Imported,
    NoSource,
    EmptySource,
    ProfileNonEmpty,
    KeyUnavailable,
    ReadFailed,
    Preempted,
}

impl SettleReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::Imported => "imported",
            Self::NoSource => "no_source",
            Self::EmptySource => "empty_source",
            Self::ProfileNonEmpty => "profile_non_empty",
            Self::KeyUnavailable => "key_unavailable",
            Self::ReadFailed => "read_failed",
            Self::Preempted => "preempted",
        }
    }
}

pub(super) enum Event {
    MarkerPresent,
    EngineReady {
        now: Instant,
    },
    ProfileCheckSent {
        request_id: Option<u64>,
        now: Instant,
    },
    ProfileCounted {
        count: usize,
        now: Instant,
    },
    WorkerStarted {
        slot: Option<ReadSlot>,
        now: Instant,
    },
    ReadFinished {
        result: SilentElectronRead,
        now_secs: f64,
        now: Instant,
    },
    SendNextBatch,
    BatchSent {
        request_id: Option<u64>,
        now: Instant,
    },
    BatchAcked {
        request_id: u64,
        imported: u32,
        failed: u32,
        now: Instant,
    },
    PreemptedByUser {
        persist_marker: bool,
    },
    EngineLost,
    TimedOut,
}

pub(super) enum Effect {
    RequestProfileCookies,
    SpawnReadWorker,
    SendBatch(Vec<WireCookie>),
    PersistSettled {
        reason: SettleReason,
        source_dir: Option<PathBuf>,
        imported: u32,
        failed: u32,
        protected: u32,
        skipped: u32,
    },
    InvalidateCookieCount,
    LogDeferred(&'static str),
}

fn settle_empty(reason: SettleReason) -> Effect {
    Effect::PersistSettled {
        reason,
        source_dir: None,
        imported: 0,
        failed: 0,
        protected: 0,
        skipped: 0,
    }
}

/// Pure transition function for the Electron -> Rune browser cookie migration state machine.
/// Performs zero I/O; returns effects for the caller to execute.
pub(super) fn step(state: &mut State, event: Event) -> Vec<Effect> {
    let current = std::mem::take(state);
    let (next, effects) = match (current, event) {
        (State::Settled, _) => (State::Settled, Vec::new()),
        (_, Event::MarkerPresent) => (State::Settled, Vec::new()),

        (prev, Event::PreemptedByUser { persist_marker }) => {
            let mut effects = Vec::new();
            let (source_dir, imported, failed, protected, skipped) = match prev {
                State::Sending(s) => (Some(s.source_dir), s.imported, s.failed, s.protected, s.skipped),
                State::Draining(d) => (Some(d.source_dir), d.imported, d.failed, d.protected, d.skipped),
                _ => (None, 0, 0, 0, 0),
            };
            if imported > 0 {
                effects.push(Effect::InvalidateCookieCount);
            }
            if persist_marker {
                effects.push(Effect::PersistSettled {
                    reason: if imported > 0 { SettleReason::Imported } else { SettleReason::Preempted },
                    source_dir,
                    imported,
                    failed,
                    protected,
                    skipped,
                });
            }
            (State::Settled, effects)
        }

        (State::Idle, Event::EngineReady { now }) => (
            State::AwaitingProfileCheck { deadline: now + ANSWER_TIMEOUT },
            vec![Effect::RequestProfileCookies],
        ),

        (State::AwaitingProfileCheck { .. }, Event::ProfileCheckSent { request_id: Some(request_id), now }) => (
            State::CheckingProfile { request_id, deadline: now + ANSWER_TIMEOUT },
            Vec::new(),
        ),
        (State::AwaitingProfileCheck { .. }, Event::ProfileCheckSent { request_id: None, .. }) => (
            State::Deferred,
            vec![Effect::LogDeferred("request_profile_cookies_failed")],
        ),

        (State::CheckingProfile { .. }, Event::ProfileCounted { count, .. }) if count > 0 => (
            State::Settled,
            vec![settle_empty(SettleReason::ProfileNonEmpty)],
        ),
        (State::CheckingProfile { .. }, Event::ProfileCounted { count: 0, now }) => (
            State::SpawningWorker { deadline: now + ANSWER_TIMEOUT },
            vec![Effect::SpawnReadWorker],
        ),
        (State::CheckingProfile { .. }, Event::EngineLost) => (
            State::Deferred,
            vec![Effect::LogDeferred("engine_lost_during_profile_check")],
        ),
        (State::CheckingProfile { .. }, Event::TimedOut) => (
            State::Deferred,
            vec![Effect::LogDeferred("timeout_during_profile_check")],
        ),

        (State::SpawningWorker { .. }, Event::WorkerStarted { slot: Some(slot), now }) => (
            State::Reading { slot, deadline: now + ANSWER_TIMEOUT },
            Vec::new(),
        ),
        (State::SpawningWorker { .. }, Event::WorkerStarted { slot: None, .. }) => (
            State::Deferred,
            vec![Effect::LogDeferred("worker_spawn_failed")],
        ),

        (State::Reading { .. }, Event::ReadFinished { result, now_secs, now }) => match result {
            SilentElectronRead::NoSource => (State::Settled, vec![settle_empty(SettleReason::NoSource)]),
            SilentElectronRead::KeyUnavailable => (State::Settled, vec![settle_empty(SettleReason::KeyUnavailable)]),
            SilentElectronRead::Failed(_) => (State::Settled, vec![settle_empty(SettleReason::ReadFailed)]),
            SilentElectronRead::Read { source_dir, read } => {
                let (valid, dropped) = prepare_for_import(&read.cookies, now_secs);
                let skipped = read.skipped.saturating_add(dropped);
                let mut pending = batches(valid);
                pending.reverse();
                if pending.is_empty() {
                    (
                        State::Settled,
                        vec![Effect::PersistSettled {
                            reason: SettleReason::EmptySource,
                            source_dir: Some(source_dir),
                            imported: 0,
                            failed: read.failed,
                            protected: read.protected,
                            skipped,
                        }],
                    )
                } else {
                    (
                        State::Sending(Box::new(SendingState {
                            source_dir,
                            batches: pending,
                            waiting: HashSet::new(),
                            imported: 0,
                            failed: read.failed,
                            protected: read.protected,
                            skipped,
                            deadline: now + ANSWER_TIMEOUT,
                        })),
                        Vec::new(),
                    )
                }
            }
        },
        (State::Reading { .. }, Event::TimedOut) => (
            State::Deferred,
            vec![Effect::LogDeferred("timeout_during_electron_read")],
        ),

        (State::Sending(mut s), Event::SendNextBatch) => match s.batches.pop() {
            Some(batch) => (State::Sending(s), vec![Effect::SendBatch(batch)]),
            None => {
                if s.waiting.is_empty() {
                    let mut effects = Vec::new();
                    if s.imported > 0 {
                        effects.push(Effect::InvalidateCookieCount);
                    }
                    effects.push(Effect::PersistSettled {
                        reason: if s.imported > 0 { SettleReason::Imported } else { SettleReason::EmptySource },
                        source_dir: Some(s.source_dir),
                        imported: s.imported,
                        failed: s.failed,
                        protected: s.protected,
                        skipped: s.skipped,
                    });
                    (State::Settled, effects)
                } else {
                    (
                        State::Draining(Box::new(DrainingState {
                            source_dir: s.source_dir,
                            waiting: s.waiting,
                            imported: s.imported,
                            failed: s.failed,
                            protected: s.protected,
                            skipped: s.skipped,
                            deadline: s.deadline,
                        })),
                        Vec::new(),
                    )
                }
            }
        },

        (State::Sending(mut s), Event::BatchSent { request_id: Some(id), now }) => {
            s.waiting.insert(id);
            s.deadline = now + ANSWER_TIMEOUT;
            if s.batches.is_empty() {
                (
                    State::Draining(Box::new(DrainingState {
                        source_dir: s.source_dir,
                        waiting: s.waiting,
                        imported: s.imported,
                        failed: s.failed,
                        protected: s.protected,
                        skipped: s.skipped,
                        deadline: s.deadline,
                    })),
                    Vec::new(),
                )
            } else {
                (State::Sending(s), Vec::new())
            }
        }
        (State::Sending(s), Event::BatchSent { request_id: None, .. } | Event::EngineLost | Event::TimedOut) => {
            finish_interrupted(s.source_dir, s.imported, s.failed, s.protected, s.skipped, "interrupted_during_send")
        }

        (State::Sending(mut s), Event::BatchAcked { request_id, imported, failed, now }) => {
            s.waiting.remove(&request_id);
            s.imported = s.imported.saturating_add(imported);
            s.failed = s.failed.saturating_add(failed);
            s.deadline = now + ANSWER_TIMEOUT;
            (State::Sending(s), Vec::new())
        }

        (State::Draining(mut d), Event::BatchAcked { request_id, imported, failed, now }) => {
            d.waiting.remove(&request_id);
            d.imported = d.imported.saturating_add(imported);
            d.failed = d.failed.saturating_add(failed);
            d.deadline = now + ANSWER_TIMEOUT;
            if d.waiting.is_empty() {
                let mut effects = Vec::new();
                if d.imported > 0 {
                    effects.push(Effect::InvalidateCookieCount);
                }
                effects.push(Effect::PersistSettled {
                    reason: SettleReason::Imported,
                    source_dir: Some(d.source_dir),
                    imported: d.imported,
                    failed: d.failed,
                    protected: d.protected,
                    skipped: d.skipped,
                });
                (State::Settled, effects)
            } else {
                (State::Draining(d), Vec::new())
            }
        }
        (State::Draining(d), Event::EngineLost | Event::TimedOut) => {
            finish_interrupted(d.source_dir, d.imported, d.failed, d.protected, d.skipped, "interrupted_during_drain")
        }

        (other, _) => (other, Vec::new()),
    };
    *state = next;
    effects
}

fn finish_interrupted(
    source_dir: PathBuf,
    imported: u32,
    failed: u32,
    protected: u32,
    skipped: u32,
    deferred_tag: &'static str,
) -> (State, Vec<Effect>) {
    if imported > 0 {
        (
            State::Settled,
            vec![
                Effect::InvalidateCookieCount,
                Effect::PersistSettled {
                    reason: SettleReason::Imported,
                    source_dir: Some(source_dir),
                    imported,
                    failed,
                    protected,
                    skipped,
                },
            ],
        )
    } else {
        (State::Deferred, vec![Effect::LogDeferred(deferred_tag)])
    }
}

impl App {
    /// Preempts silent Electron cookie migration when the user starts a manual import or clear.
    pub(super) fn preempt_electron_cookie_migration(&mut self) {
        if matches!(rune::Tracked::untracked(&self.workspace_panes.browser).cookies.migration, State::Settled) {
            return;
        }
        let persist_marker = self.persists()
            && crate::storage::on_disk()
            && crate::storage::is_ready()
            && crate::storage::text(MARKER_NAMESPACE, MARKER_KEY).is_none();
        let effects = step(
            &mut self.workspace_panes.browser.cookies.migration,
            Event::PreemptedByUser { persist_marker },
        );
        let _ = self.apply_migration_effects(effects, Instant::now());
    }

    /// Drives the one-shot lazy Electron cookie migration state machine. Returns true when state
    /// changed in a way that updates cookie count or browser UI.
    pub(super) fn pump_electron_cookie_migration(&mut self, connected: bool, ready: bool) -> bool {
        let now = Instant::now();
        let is_settled = matches!(
            rune::Tracked::untracked(&self.workspace_panes.browser).cookies.migration,
            State::Settled | State::Deferred
        );
        if is_settled {
            return false;
        }
        if !self.persists() || !crate::storage::on_disk() || self.use_mock_browser() || self.browser_unsupported() {
            return false;
        }

        let mut changed = false;

        // 1. Trigger once lazily when the engine is already live & ready and storage is hydrated.
        if matches!(rune::Tracked::untracked(&self.workspace_panes.browser).cookies.migration, State::Idle) {
            if !connected || !ready || !crate::storage::is_ready() {
                return false;
            }
            let pane = rune::Tracked::untracked(&self.workspace_panes.browser);
            if !engine_up(&pane.host) || pane.cookies.import.is_some() || pane.cookies.clear.is_some() {
                return false;
            }
            let event = if crate::storage::text(MARKER_NAMESPACE, MARKER_KEY).is_some() {
                Event::MarkerPresent
            } else {
                Event::EngineReady { now }
            };
            let effects = step(&mut self.workspace_panes.browser.cookies.migration, event);
            changed |= self.apply_migration_effects(effects, now);
            return changed;
        }

        // 2. Advance active phases (`CheckingProfile`, `Reading`, `Sending`, `Draining`).
        let checking_req = match &rune::Tracked::untracked(&self.workspace_panes.browser).cookies.migration {
            State::CheckingProfile { request_id, deadline } => Some((*request_id, *deadline)),
            _ => None,
        };
        if let Some((req_id, deadline)) = checking_req {
            let pane = &mut self.workspace_panes.browser;
            let listed = pane.host.take_profile_events_matching(|ev| {
                matches!(ev, ProfileEvent::CookiesListed { request_id, .. } if *request_id == req_id)
            });
            let event = if let Some(ProfileEvent::CookiesListed { cookies, .. }) = listed.into_iter().next() {
                Some(Event::ProfileCounted { count: cookies.len(), now })
            } else if !pane.host.has_live_sidecar() {
                Some(Event::EngineLost)
            } else if now >= deadline {
                Some(Event::TimedOut)
            } else {
                None
            };
            if let Some(ev) = event {
                let effects = step(&mut self.workspace_panes.browser.cookies.migration, ev);
                changed |= self.apply_migration_effects(effects, now);
            }
            return changed;
        }

        let reading_state = match &rune::Tracked::untracked(&self.workspace_panes.browser).cookies.migration {
            State::Reading { slot, deadline } => Some((slot.clone(), *deadline)),
            _ => None,
        };
        if let Some((slot, deadline)) = reading_state {
            let guard = slot.lock();
            let taken = guard.ok().and_then(|mut s| s.take());
            let event = match taken {
                Some(result) => Some(Event::ReadFinished {
                    result,
                    now_secs: (crate::wall_ms() as f64) / 1000.0,
                    now,
                }),
                None if now >= deadline => Some(Event::TimedOut),
                None => None,
            };
            if let Some(ev) = event {
                let effects = step(&mut self.workspace_panes.browser.cookies.migration, ev);
                changed |= self.apply_migration_effects(effects, now);
            }
        }

        // Dispatch pending batches while in `Sending` and engine is up.
        while matches!(rune::Tracked::untracked(&self.workspace_panes.browser).cookies.migration, State::Sending(_)) {
            let up = engine_up(&rune::Tracked::untracked(&self.workspace_panes.browser).host);
            if !up {
                let live = rune::Tracked::untracked(&self.workspace_panes.browser).host.has_live_sidecar();
                let deadline = rune::Tracked::untracked(&self.workspace_panes.browser).cookies.migration.deadline();
                let ev = if !live {
                    Some(Event::EngineLost)
                } else if deadline.is_some_and(|d| now >= d) {
                    Some(Event::TimedOut)
                } else {
                    None
                };
                if let Some(ev) = ev {
                    let effects = step(&mut self.workspace_panes.browser.cookies.migration, ev);
                    changed |= self.apply_migration_effects(effects, now);
                }
                break;
            }
            let effects = step(&mut self.workspace_panes.browser.cookies.migration, Event::SendNextBatch);
            if effects.is_empty() {
                break;
            }
            changed |= self.apply_migration_effects(effects, now);
        }

        // Drain matching `CookiesImported` acknowledgements while in `Sending` or `Draining`.
        let drain_info = match &rune::Tracked::untracked(&self.workspace_panes.browser).cookies.migration {
            State::Sending(s) => Some((s.waiting.clone(), s.deadline)),
            State::Draining(d) => Some((d.waiting.clone(), d.deadline)),
            _ => None,
        };
        if let Some((waiting, deadline)) = drain_info {
            let events = if waiting.is_empty() {
                Vec::new()
            } else {
                self.workspace_panes.browser.host.take_profile_events_matching(|ev| {
                    matches!(ev, ProfileEvent::CookiesImported { request_id, .. } if waiting.contains(request_id))
                })
            };
            for ev in events {
                if let ProfileEvent::CookiesImported { request_id, imported, failed } = ev {
                    let effects = step(
                        &mut self.workspace_panes.browser.cookies.migration,
                        Event::BatchAcked { request_id, imported, failed, now },
                    );
                    changed |= self.apply_migration_effects(effects, now);
                }
            }
            if matches!(
                rune::Tracked::untracked(&self.workspace_panes.browser).cookies.migration,
                State::Sending(_) | State::Draining(_)
            ) {
                let live = rune::Tracked::untracked(&self.workspace_panes.browser).host.has_live_sidecar();
                let ev = if !live {
                    Some(Event::EngineLost)
                } else if now >= deadline {
                    Some(Event::TimedOut)
                } else {
                    None
                };
                if let Some(ev) = ev {
                    let effects = step(&mut self.workspace_panes.browser.cookies.migration, ev);
                    changed |= self.apply_migration_effects(effects, now);
                }
            }
        }

        changed
    }

    fn apply_migration_effects(&mut self, effects: Vec<Effect>, now: Instant) -> bool {
        let mut changed = false;
        let mut queue = VecDeque::from(effects);
        while let Some(effect) = queue.pop_front() {
            match effect {
                Effect::RequestProfileCookies => {
                    let request_id = self.workspace_panes.browser.host.request_profile_cookies(None);
                    let next = step(
                        &mut self.workspace_panes.browser.cookies.migration,
                        Event::ProfileCheckSent { request_id, now },
                    );
                    queue.extend(next);
                }
                Effect::SpawnReadWorker => {
                    let slot: ReadSlot = Arc::new(Mutex::new(None));
                    let filled = slot.clone();
                    let waker = (*self.waker).clone();
                    let official_dirs = crate::dirs::official();
                    let spawned = std::thread::Builder::new()
                        .name("browser-electron-cookie-migrate".into())
                        .spawn(move || {
                            let scratch = SnapshotScratch::new(SnapshotScratch::default_dir());
                            let result = read_electron_cookies_silent(&official_dirs, &scratch);
                            let guard = filled.lock();
                            if let Ok(mut s) = guard {
                                *s = Some(result);
                            }
                            if let Some(w) = &waker {
                                w();
                            }
                        });
                    let next = step(
                        &mut self.workspace_panes.browser.cookies.migration,
                        Event::WorkerStarted { slot: spawned.ok().map(|_| slot), now },
                    );
                    queue.extend(next);
                }
                Effect::SendBatch(batch) => {
                    let request_id = self.workspace_panes.browser.host.import_profile_cookies(None, batch);
                    let next = step(
                        &mut self.workspace_panes.browser.cookies.migration,
                        Event::BatchSent { request_id, now },
                    );
                    queue.extend(next);
                }
                Effect::InvalidateCookieCount => {
                    self.workspace_panes.browser.cookies.mark_count_stale();
                    changed = true;
                }
                Effect::PersistSettled { reason, source_dir, imported, failed, protected, skipped } => {
                    let source = source_dir
                        .as_deref()
                        .and_then(|p| p.file_name())
                        .and_then(|n| n.to_str())
                        .unwrap_or("");
                    let payload = serde_json::json!({
                        "status": reason.as_str(),
                        "source": source,
                        "imported": imported,
                        "failed": failed,
                        "protected": protected,
                        "skipped": skipped,
                        "at": crate::wall_ms(),
                    });
                    crate::storage::set(MARKER_NAMESPACE, MARKER_KEY, payload.to_string());
                    super::rpc::diag_log::log_page_event(
                        self.persists(),
                        "info",
                        "electron browser cookie migration settled",
                        None,
                        payload,
                    );
                }
                Effect::LogDeferred(reason) => {
                    super::rpc::diag_log::log_page_event(
                        self.persists(),
                        "info",
                        "electron browser cookie migration deferred",
                        None,
                        serde_json::json!({ "reason": reason }),
                    );
                }
            }
        }
        changed
    }
}