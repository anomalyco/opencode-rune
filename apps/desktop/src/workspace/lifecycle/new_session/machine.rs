//! Explicit state machine for client-chosen new-session starts (`new-session/machine.ts`).
//!
//! Models both the pre-server pending phases (`Start::{Worktree, Mcp, Creating}`) and the
//! post-promotion / post-cancel awaiting-ack window (`AwaitingAck::{Promoted, Cancelled}`) so a
//! late `Incoming::Created` from `Write::StartAs` / `Write::StartInNewWorktree` after SSE
//! `session.created` already promoted the session updates metadata cleanly instead of falling
//! through to `App::open` (`tx.settle()`), and records the originating `Route::Draft` token for
//! shared-element composer launch motion.

use std::collections::{HashMap, VecDeque};

use rune::machine::{Attempt, Seq};

/// Outlasts the 10 minutes `POST /api/worktree` may take to run the project's setup script, so
/// the phase only ends a create whose answer stalled after that (`NEW_SESSION_WORKTREE_TIMEOUT_MS`).
const WORKTREE_SECS: f64 = 11.0 * 60.0;
/// Waiting for the folder's MCP toggles (60 s each) to settle (`NEW_SESSION_MCP_TIMEOUT_MS`).
const MCP_SECS: f64 = 2.0 * 60.0;
/// Upper bound for `Start::Creating` without any server confirmation: outlasts a slow 30 s create +
/// 30 s prompt exchange plus reconnect/receipt checks so a dropped reply channel or unreachable
/// service never strands `"Starting session"` forever.
pub(super) const SESSION_SECS: f64 = 2.0 * 60.0;
/// Cap on remembered awaiting-ack and launch-token entries so bounded rings never grow unboundedly.
const RING_CAP: usize = 64;

pub const FAILED: &str = "Couldn't start the session";

/// The prompt a start waits to send: its outbox row (Preparing from Enter, so a kill while the
/// worktree is made or the MCP servers settle loses nothing; Desktop holds it in memory).
#[derive(Clone)]
pub(super) struct Held {
    pub(super) id: String,
}

/// Whether a quiet `Request::Lookup` probe is already in flight to reconcile a `Start::Creating`
/// whose create ack may have been dropped (e.g. during a service restart or reconnect).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reconcile {
    Idle,
    Probing,
}

/// A session on screen that the server may not have yet (`NewSessionStartState`). It shows
/// while its worktree is made (`worktree`), while its folder's MCP toggles settle (`mcp`) and
/// while the server creates it (`session`), and either lands (`promote_start`: takes server proof
/// from the create ack, first streamed event, session snapshot, or outbox admission) or rolls back
/// (`tab.rollback`: the draft tab comes back with the words).
#[derive(Clone)]
pub(super) enum Start {
    /// Making a worktree of `project` from the checkout `project_directory`.
    Worktree { attempt: Attempt, draft: Option<String>, project_directory: String, held: Held, due: f64 },
    /// Waiting for the MCP toggles in flight in `directory` (`waiting`); `failed` once one of
    /// them failed. `created`: the worktree this start made.
    Mcp { attempt: Attempt, draft: Option<String>, held: Held, directory: String, created: bool, waiting: Vec<Attempt>, failed: bool, due: f64 },
    /// Being created in `directory`, in place of draft tab `draft`.
    Creating { directory: String, draft: Option<String>, created: bool, held: Option<Held>, reconcile: Reconcile, due: f64 },
}

/// Post-pending terminal wait for a start whose worker write (`Write::StartAs` /
/// `Write::StartInNewWorktree`) has not yet delivered its final `Incoming::Created` / `SendFailed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AwaitingAck {
    /// Server proof (SSE `session.created`, `PromptAccepted`, snapshot, or outbox) already
    /// promoted the start; absorb the trailing `Incoming::Created` metadata without settling.
    Promoted,
    /// The user cancelled (or a phase timed out / 404'd) while a create write may still have been
    /// in flight; interrupt any orphaned server run without hijacking the restored draft tab.
    Cancelled,
}

/// Where a start's session runs.
pub(crate) enum Place {
    Existing(String),
    New { project: String, from: String, branch: Option<String> },
}

pub(super) enum Event {
    /// `toggling`: the MCP toggles in flight in an existing folder.
    Begin { place: Place, draft: Option<String>, held: Held, toggling: Vec<Attempt>, now: f64 },
    /// Direct `Creating` registration (unjournaled live start or story fixture).
    BeginCreating { directory: String, draft: Option<String>, held: Option<Held>, now: f64 },
    WorktreeMade { attempt: Attempt, result: Result<String, String>, now: f64 },
    /// One of the folder's MCP toggles ended.
    McpSettled { directory: String, toggle: Attempt, ok: bool, now: f64 },
    /// Non-ack server proof that the session exists (SSE event, snapshot, or outbox receipt).
    Created,
    /// Worker delivered `Incoming::Created` for a create write.
    CreateAck,
    /// The start failed permanently (server rejection, outbox failure, or `session.deleted`).
    Failed,
    /// The user cancelled the pending start (Stop or Escape).
    Cancel,
    /// Reconcile a `Creating` start against the server via `Request::Lookup`.
    Probe { force: bool },
    /// `Request::Lookup` answered 404 (`Incoming::LookupMissing`).
    Missing { has_pending_write: bool },
    Tick { now: f64 },
}

/// Why a start rolled back, as its toast says (`TITLES`, `toast`, `toast.timed-out`).
#[derive(Debug, PartialEq)]
pub(super) enum Why {
    /// User cancelled, `session.deleted`, or another controller already reported the failure.
    Quiet,
    Failed { title: &'static str, message: String },
    TimedOut { title: &'static str },
}

pub(super) enum Effect {
    /// `worktree.create`.
    CreateWorktree { attempt: Attempt, project: String, from: String, branch: Option<String> },
    /// `session.create`: the outbox takes the prompt for `directory`.
    Create { directory: String, held: Held },
    /// Ask the server quietly whether `session` exists (`Request::Lookup`).
    Lookup,
    /// The server has it: read what opening it would.
    Promote,
    /// Trailing `Incoming::Created` for an already-promoted start: merge `SessionInfo` quietly.
    AbsorbCreated,
    /// Trailing `Incoming::Created` for a cancelled/timed-out start: interrupt orphaned server run.
    CancelCreated,
    /// Trailing `Incoming::SendFailed` for a cancelled/timed-out start: delete orphaned session.
    CancelFailed,
    /// Back to the draft tab it replaced, in `directory`, with the words (`held`, when the
    /// outbox still holds them). A worktree this start made becomes the draft's folder.
    Rollback { directory: String, draft: Option<String>, held: Option<Held>, worktree: bool, why: Why },
}

#[derive(Default)]
pub struct Starts {
    pub(super) starts: HashMap<String, Start>,
    awaiting_ack: VecDeque<(String, AwaitingAck)>,
    launches: VecDeque<(String, Box<str>)>,
    seq: Seq,
}

impl Starts {
    pub fn has(&self, session: &str) -> bool {
        self.starts.contains_key(session)
    }

    pub fn is_empty(&self) -> bool {
        self.starts.is_empty()
    }

    pub fn is_cancelled(&self, session: &str) -> bool {
        self.awaiting_ack.iter().any(|(id, state)| id == session && *state == AwaitingAck::Cancelled)
    }

    /// Records that `session` launched directly from `Route::Draft(draft)`, scoping shared-element
    /// composer motion strictly to this draft-to-session transition.
    pub(super) fn note_launch(&mut self, session: &str, draft: &str) {
        self.launches.retain(|(id, _)| id != session);
        while self.launches.len() >= RING_CAP {
            self.launches.pop_front();
        }
        self.launches.push_back((session.to_owned(), Box::from(draft)));
        if self.launches.capacity() > RING_CAP * 2 {
            self.launches.shrink_to(RING_CAP);
        }
    }

    pub(super) fn forget_launch(&mut self, session: &str) {
        self.launches.retain(|(id, _)| id != session);
        if self.launches.is_empty() && self.launches.capacity() > RING_CAP {
            self.launches.shrink_to(RING_CAP);
        }
    }

    /// Originating `Route::Draft` token for `session`, if `session` was launched from a draft on
    /// this window and has not rolled back.
    pub(crate) fn launch_token(&self, session: &str) -> Option<&str> {
        self.launches.iter().rev().find_map(|(id, tok)| (id == session).then_some(tok.as_ref()))
    }

    fn note_awaiting_ack(&mut self, session: &str, kind: AwaitingAck) {
        self.awaiting_ack.retain(|(id, _)| id != session);
        while self.awaiting_ack.len() >= RING_CAP {
            self.awaiting_ack.pop_front();
        }
        self.awaiting_ack.push_back((session.to_owned(), kind));
        if self.awaiting_ack.capacity() > RING_CAP * 2 {
            self.awaiting_ack.shrink_to(RING_CAP);
        }
    }

    fn take_awaiting_ack(&mut self, session: &str) -> Option<AwaitingAck> {
        let idx = self.awaiting_ack.iter().position(|(id, _)| id == session)?;
        let (_, kind) = self.awaiting_ack.remove(idx)?;
        if self.awaiting_ack.is_empty() && self.awaiting_ack.capacity() > RING_CAP {
            self.awaiting_ack.shrink_to(RING_CAP);
        }
        Some(kind)
    }

    /// Consumes a remembered `AwaitingAck::Cancelled` entry if present (leaving `Promoted` intact
    /// unless `take_awaiting_ack` consumes it).
    pub(super) fn take_cancelled(&mut self, session: &str) -> bool {
        let Some(idx) = self.awaiting_ack.iter().position(|(id, k)| id == session && *k == AwaitingAck::Cancelled) else {
            return false;
        };
        self.awaiting_ack.remove(idx);
        if self.awaiting_ack.is_empty() && self.awaiting_ack.capacity() > RING_CAP {
            self.awaiting_ack.shrink_to(RING_CAP);
        }
        true
    }

    /// The pending session's status line (`viewNewSessionStart`).
    pub fn status(&self, session: &str) -> Option<&'static str> {
        match self.starts.get(session)? {
            Start::Worktree { .. } => Some(opencode_i18n::t!("session.new.worktree.creating")),
            Start::Mcp { .. } | Start::Creating { .. } => Some(opencode_i18n::t!("session.new.starting")),
        }
    }

    /// Where the pending session will run (`viewNewSessionStart(state).directory`, #65190):
    /// the project root stands in while a new worktree is created, then the target worktree.
    pub fn directory(&self, session: &str) -> Option<&str> {
        match self.starts.get(session)? {
            Start::Worktree { project_directory, .. } => Some(project_directory.as_str()),
            Start::Mcp { directory, .. } | Start::Creating { directory, .. } => Some(directory.as_str()),
        }
    }

    /// When the next phase's time runs out.
    pub(super) fn due(&self) -> Option<f64> {
        self.starts
            .values()
            .map(|s| match s {
                Start::Worktree { due, .. } | Start::Mcp { due, .. } | Start::Creating { due, .. } => *due,
            })
            .reduce(f64::min)
    }

    pub(super) fn step(&mut self, session: &str, event: Event) -> Vec<Effect> {
        match (self.starts.remove(session), event) {
            (None, Event::Begin { place: Place::New { project, from, branch }, draft, held, now, .. }) => {
                self.awaiting_ack.retain(|(id, _)| id != session);
                let attempt = self.seq.next();
                self.starts.insert(session.to_owned(), Start::Worktree { attempt, draft, project_directory: from.clone(), held, due: now + WORKTREE_SECS });
                vec![Effect::CreateWorktree { attempt, project, from, branch }]
            }
            (None, Event::Begin { place: Place::Existing(directory), draft, held, toggling, now }) => {
                self.awaiting_ack.retain(|(id, _)| id != session);
                let attempt = self.seq.next();
                self.prepare(session, attempt, draft, held, directory, false, toggling, now)
            }
            (None, Event::BeginCreating { directory, draft, held, now }) => {
                self.awaiting_ack.retain(|(id, _)| id != session);
                self.starts.insert(
                    session.to_owned(),
                    Start::Creating { directory, draft, created: false, held, reconcile: Reconcile::Idle, due: now + SESSION_SECS },
                );
                Vec::new()
            }
            (Some(Start::Worktree { attempt, draft, held, .. }), Event::WorktreeMade { attempt: a, result, now }) if a == attempt => match result {
                // A new worktree has no MCP toggles in flight.
                Ok(directory) => self.prepare(session, attempt, draft, held, directory, true, Vec::new(), now),
                // No worktree: the draft comes back in the folder its session showed in.
                Err(message) => {
                    let why = Why::Failed { title: opencode_i18n::t!("prompt.toast.worktreeCreateFailed.title"), message };
                    vec![Effect::Rollback { directory: String::new(), draft, held: Some(held), worktree: false, why }]
                }
            },
            (Some(Start::Mcp { attempt, draft, held, directory, created, mut waiting, failed, due }), Event::McpSettled { directory: d, toggle, ok, now }) if d == directory => {
                let ours = waiting.contains(&toggle);
                waiting.retain(|t| *t != toggle);
                let failed = failed || (ours && !ok);
                if !waiting.is_empty() {
                    self.starts.insert(session.to_owned(), Start::Mcp { attempt, draft, held, directory, created, waiting, failed, due });
                    return Vec::new();
                }
                if failed {
                    return vec![Effect::Rollback { directory, draft, held: Some(held), worktree: created, why: Why::Quiet }];
                }
                self.create(session, draft, held, directory, created, now)
            }
            (Some(Start::Creating { .. }), Event::Created) => {
                self.note_awaiting_ack(session, AwaitingAck::Promoted);
                vec![Effect::Promote]
            }
            (Some(Start::Creating { .. }), Event::CreateAck) => {
                self.awaiting_ack.retain(|(id, _)| id != session);
                vec![Effect::Promote]
            }
            (None, Event::CreateAck) => match self.take_awaiting_ack(session) {
                Some(AwaitingAck::Promoted) => vec![Effect::AbsorbCreated],
                Some(AwaitingAck::Cancelled) => vec![Effect::CancelCreated],
                None => Vec::new(),
            },
            (Some(Start::Creating { directory, draft, created, held, .. }), Event::Failed) => {
                vec![Effect::Rollback { directory, draft, held, worktree: created, why: Why::Quiet }]
            }
            (None, Event::Failed) => match self.take_awaiting_ack(session) {
                Some(AwaitingAck::Cancelled) => vec![Effect::CancelFailed],
                Some(AwaitingAck::Promoted) | None => Vec::new(),
            },
            (Some(start), Event::Cancel) => {
                self.note_awaiting_ack(session, AwaitingAck::Cancelled);
                match start {
                    Start::Worktree { draft, held, .. } => {
                        vec![Effect::Rollback { directory: String::new(), draft, held: Some(held), worktree: false, why: Why::Quiet }]
                    }
                    Start::Mcp { draft, held, directory, created, .. } => {
                        vec![Effect::Rollback { directory, draft, held: Some(held), worktree: created, why: Why::Quiet }]
                    }
                    Start::Creating { directory, draft, created, held, .. } => {
                        vec![Effect::Rollback { directory, draft, held, worktree: created, why: Why::Quiet }]
                    }
                }
            }
            (Some(Start::Creating { directory, draft, created, held, reconcile, due }), Event::Probe { force }) => {
                let should = force || reconcile == Reconcile::Idle;
                let next = if should { Reconcile::Probing } else { reconcile };
                self.starts.insert(session.to_owned(), Start::Creating { directory, draft, created, held, reconcile: next, due });
                if should { vec![Effect::Lookup] } else { Vec::new() }
            }
            (Some(Start::Creating { directory, draft, created, held, reconcile: _, due }), Event::Missing { has_pending_write }) => {
                if has_pending_write {
                    self.starts.insert(session.to_owned(), Start::Creating { directory, draft, created, held, reconcile: Reconcile::Idle, due });
                    Vec::new()
                } else {
                    self.note_awaiting_ack(session, AwaitingAck::Cancelled);
                    let why = Why::Failed { title: FAILED, message: String::new() };
                    vec![Effect::Rollback { directory, draft, held, worktree: created, why }]
                }
            }
            // A phase's time only ends that phase; a later phase has its own.
            (Some(Start::Worktree { draft, held, due, .. }), Event::Tick { now }) if now + 1e-9 >= due => {
                let why = Why::TimedOut { title: opencode_i18n::t!("prompt.toast.worktreeCreateFailed.title") };
                vec![Effect::Rollback { directory: String::new(), draft, held: Some(held), worktree: false, why }]
            }
            (Some(Start::Mcp { draft, held, directory, created, due, .. }), Event::Tick { now }) if now + 1e-9 >= due => {
                let why = Why::TimedOut { title: opencode_i18n::t!("session.summary.mcp.prepareFailed") };
                vec![Effect::Rollback { directory, draft, held: Some(held), worktree: created, why }]
            }
            (Some(Start::Creating { directory, draft, created, held, due, .. }), Event::Tick { now }) if now + 1e-9 >= due => {
                self.note_awaiting_ack(session, AwaitingAck::Cancelled);
                let why = Why::TimedOut { title: FAILED };
                vec![Effect::Rollback { directory, draft, held, worktree: created, why }]
            }
            (Some(start), _) => {
                self.starts.insert(session.to_owned(), start);
                Vec::new()
            }
            (None, _) => Vec::new(),
        }
    }

    /// Skips the MCP phase when no toggle in the folder is in flight (`prepare`).
    #[allow(clippy::too_many_arguments)]
    fn prepare(&mut self, session: &str, attempt: Attempt, draft: Option<String>, held: Held, directory: String, created: bool, toggling: Vec<Attempt>, now: f64) -> Vec<Effect> {
        if toggling.is_empty() {
            return self.create(session, draft, held, directory, created, now);
        }
        self.starts.insert(session.to_owned(), Start::Mcp { attempt, draft, held, directory, created, waiting: toggling, failed: false, due: now + MCP_SECS });
        Vec::new()
    }

    fn create(&mut self, session: &str, draft: Option<String>, held: Held, directory: String, created: bool, now: f64) -> Vec<Effect> {
        self.starts.insert(
            session.to_owned(),
            Start::Creating { directory: directory.clone(), draft, created, held: Some(held.clone()), reconcile: Reconcile::Idle, due: now + SESSION_SECS },
        );
        vec![Effect::Create { directory, held }]
    }
}
