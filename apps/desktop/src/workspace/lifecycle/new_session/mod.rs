//! Starting a session from the new-session page. Send shows the new session at once, its prompt
//! the first message with the start's status line under it, while the start runs its phases
//! (Desktop's `new-session/machine.ts`): a new worktree is made first, then the folder's MCP
//! toggles in flight settle, then the server creates the session and takes the prompt
//! (`Write::StartAs`, through the outbox). The id is chosen here, as Desktop does, so nothing
//! swaps when the server's copy lands. Any server proof that the session exists (create ack,
//! streamed event, session snapshot, or outbox admission) promotes the pending start immediately;
//! Stop/Escape cancels it back to the draft tab; a phase that fails or runs out of time rolls back
//! with the prompt restored in the composer.

mod machine;
mod stories;

pub use machine::{FAILED, Starts};
pub(crate) use machine::Place;
use machine::{Effect, Event, Held, Start, Why};

use crate::pickers::PickerHost as _;
use opencode_kit::client::{Incoming, Prompt, Request, Write};
use opencode_kit::model::{Message, SessionInfo};
use rune::Tx;
use rune::machine::Attempt;

use crate::send_failed::{Phase, Sent};
use crate::{App, Route, Source};

impl App {
    /// Prepares session `id`'s provisional metadata and promotes the open draft tab before
    /// registering the start in `queue.starts` and routing to it via `open_with(KeepMotion)`.
    /// Returns the draft's id, or None when no draft showed.
    fn prepare_start(&mut self, id: &str, directory: &str) -> Option<String> {
        let draft_route = match &*self.route {
            Route::Draft(d) => Some(d.clone()),
            _ => None,
        };
        let selection = self.selection();
        // The models the draft's agents were given go with the session
        // (`new-session/composer-adapter.ts` `choices: model.remembered()`).
        let from = self.picker_scope();
        self.composer_ext.pickers.promote_draft(&from, id);
        crate::pickers::saved::save(self, &from);
        crate::pickers::saved::save(self, id);
        let mut info = SessionInfo {
            // Provisional until `started` takes the server's create response.
            created: *self.now_ms,
            updated: *self.now_ms,
            id: id.into(),
            directory: opencode_kit::model::intern_directory(directory),
            agent: opencode_kit::model::intern_agent_opt(&selection.agent),
            model: opencode_kit::model::intern_model_opt(selection.model),
            ..Default::default()
        };
        info.project = self.project_for_session(&info).map(|p| opencode_kit::model::intern_project(&p.id)).unwrap_or_default();
        self.sessions.insert(0, info);
        // The draft's tab becomes the session's, where it stands.
        let draft = self.promote_draft(id, directory);
        if let Some(tok) = draft.as_deref().or(draft_route.as_deref()) {
            self.queue.starts.note_launch(id, tok);
        }
        draft
    }

    /// A start that can't journal (a fixture or a read-only window): the session shows, and a
    /// live one waits for the server's answer to the write already sent.
    pub(crate) fn start(&mut self, id: &str, tx: &mut Tx) {
        let directory = self.draft_dir().to_owned();
        let draft = self.prepare_start(id, &directory);
        if self.live() {
            let held = self.unsent.latest_for_session(id).map(|pid| Held { id: pid.to_owned() });
            let now = *self.clock;
            let _ = self.queue.starts.step(id, Event::BeginCreating { directory, draft, held, now });
        }
        self.open_with(id, crate::session::meta::open::OpenCommit::KeepMotion, tx);
    }

    /// Send on the new-session page, live: the session shows and its start runs its phases,
    /// holding `sent` and `prompt` until the server is asked to create it. False (the draft
    /// stays) when the outbox couldn't take a start that needed no phase.
    pub(crate) fn begin_start(&mut self, id: &str, sent: Sent, prompt: Prompt, tx: &mut Tx) -> bool {
        let place = self.start_place();
        let directory = match &place {
            Place::Existing(d) => d.clone(),
            Place::New { from, .. } => from.clone(),
        };
        let toggling = match &place {
            Place::Existing(d) => self.mcp_toggling_in(d),
            Place::New { .. } => Vec::new(),
        };
        let held = Held { id: sent.id.clone() };
        // A start with nothing to wait for journals at once, as before, so a write the outbox
        // refuses leaves the draft where it is.
        if !matches!(place, Place::New { .. }) && toggling.is_empty() {
            if !self.enqueue_prompt(sent, Write::StartAs { session: id.to_owned(), directory: directory.clone(), prompt }) {
                return false;
            }
            let draft = self.prepare_start(id, &directory);
            let now = *self.clock;
            let _ = self.queue.starts.step(id, Event::BeginCreating { directory, draft, held: Some(held), now });
            self.open_with(id, crate::session::meta::open::OpenCommit::KeepMotion, tx);
            return true;
        }
        // Its row first: a start that has to wait keeps its words in the outbox from now on.
        let write = match &place {
            Place::New { project, from, branch } => Write::StartInNewWorktree { session: id.to_owned(), project: project.clone(), from: from.clone(), branch: branch.clone(), prompt },
            Place::Existing(d) => Write::StartAs { session: id.to_owned(), directory: d.clone(), prompt },
        };
        if !self.enqueue_prepared(sent, write) {
            return false;
        }
        let draft = self.prepare_start(id, &directory);
        let now = *self.clock;
        // Register in `queue.starts` before `open_with` so its pending-start guard skips
        // server reads while the worktree or MCP setup is still running.
        let effects = self.queue.starts.step(id, Event::Begin { place, draft, held, toggling, now });
        self.open_with(id, crate::session::meta::open::OpenCommit::KeepMotion, tx);
        self.start_effects(id, effects, tx);
        true
    }

    /// One of the folder `directory`'s MCP toggles ended (`mcp::mcp_settled`).
    pub(crate) fn start_mcp_settled(&mut self, directory: &str, toggle: Attempt, ok: bool, tx: &mut Tx) {
        let waiting: Vec<String> = self.queue.starts.starts.iter().filter(|(_, s)| matches!(s, Start::Mcp { directory: d, .. } if d == directory)).map(|(id, _)| id.clone()).collect();
        let now = *self.clock;
        for id in waiting {
            let effects = self.queue.starts.step(&id, Event::McpSettled { directory: directory.to_owned(), toggle, ok, now });
            self.start_effects(&id, effects, tx);
        }
    }

    /// Each frame: reconciles pending starts against outbox/transcript state and rolls back any
    /// phase whose timer ran out.
    pub(crate) fn start_timers(&mut self, tx: &mut Tx) {
        if self.queue.starts.is_empty() {
            return;
        }
        self.reconcile_starts(tx);
        let now = *self.clock;
        if self.queue.starts.due().is_some_and(|d| now + 1e-9 >= d) {
            let ids: Vec<String> = self.queue.starts.starts.keys().cloned().collect();
            for id in ids {
                let effects = self.queue.starts.step(&id, Event::Tick { now });
                self.start_effects(&id, effects, tx);
            }
        }
        if let Some(due) = self.queue.starts.due().filter(|d| d.is_finite()) {
            tx.wake_after(std::time::Duration::from_secs_f64((due - now).max(0.0)));
        }
    }

    /// Reconciles `Start::Creating` entries against already-arrived server truth and outbox state
    /// so a lost create ack (service restart, dropped HTTP response, receipt check acceptance, or
    /// `Operation::Start` downgraded to `Operation::Send`) can never strand `"Starting session"`.
    fn reconcile_starts(&mut self, tx: &mut Tx) {
        let creating: Vec<(String, Option<String>)> = self
            .queue
            .starts
            .starts
            .iter()
            .filter_map(|(id, s)| match s {
                Start::Creating { held, .. } => Some((id.clone(), held.as_ref().map(|h| h.id.clone()))),
                _ => None,
            })
            .collect();
        for (id, held_id) in creating {
            let has_server_turn = self.running.contains(&id)
                || self.transcripts.get(&id).is_some_and(|t| t.messages.iter().any(|m| !matches!(m, Message::User { .. })));
            if has_server_turn {
                self.promote_start(&id, None, tx);
                continue;
            }
            let Some(prompt_id) = held_id else { continue };
            enum Action {
                None,
                Promote,
                Failed(String),
                Probe,
            }
            let action = match self.unsent.get(&prompt_id) {
                Some(sent) if sent.phase == Phase::Accepted || !sent.creates() => Action::Promote,
                Some(sent) if matches!(sent.phase, Phase::Failed { .. }) => Action::Failed(sent.why().to_owned()),
                Some(_) => Action::None,
                None if !self.unsent.is_reading() => Action::Probe,
                None => Action::None,
            };
            match action {
                Action::None => {}
                Action::Promote => {
                    self.promote_start(&id, None, tx);
                }
                Action::Failed(message) => {
                    let effects = self.queue.starts.step(&id, Event::Failed);
                    if let Some(Effect::Rollback { directory, draft, held, worktree, .. }) = effects.into_iter().next() {
                        let why = Why::Failed { title: FAILED, message };
                        self.roll_back_start(&id, directory, draft, held, worktree, why, tx);
                    }
                }
                Action::Probe => {
                    let effects = self.queue.starts.step(&id, Event::Probe { force: false });
                    self.start_effects(&id, effects, tx);
                }
            }
        }
    }

    /// Reconnect / stream open: quietly probes the server (`Request::Lookup`) for every pending
    /// `Start::Creating` so a session created before the drop promotes even if the create ack was
    /// lost and the session falls outside `Request::Sessions`.
    pub(crate) fn reconnected_starts(&mut self, tx: &mut Tx) {
        let ids: Vec<String> = self
            .queue
            .starts
            .starts
            .iter()
            .filter_map(|(id, s)| matches!(s, Start::Creating { .. }).then(|| id.clone()))
            .collect();
        for id in ids {
            let effects = self.queue.starts.step(&id, Event::Probe { force: true });
            self.start_effects(&id, effects, tx);
        }
    }

    /// `Incoming::LookupMissing` for a pending `Start::Creating`: if the durable outbox still has
    /// a live create write waiting to run, keep waiting; otherwise roll back cleanly.
    pub(crate) fn start_lookup_missing(&mut self, id: &str, tx: &mut Tx) -> bool {
        if !self.queue.starts.has(id) {
            return false;
        }
        let has_pending_write = self.unsent.is_reading() || self.unsent.has_pending_start(id);
        let effects = self.queue.starts.step(id, Event::Missing { has_pending_write });
        let acted = !effects.is_empty();
        self.start_effects(id, effects, tx);
        acted
    }

    /// Cancels a pending start on Stop / Escape: rolls back to the draft tab with the prompt
    /// restored. If server-side activity is already present, promotes the start instead of
    /// discarding the session (returning `false` when the session is actively running so `App::stop`
    /// proceeds immediately to interrupt it).
    pub(crate) fn cancel_start(&mut self, sid: &str, tx: &mut Tx) -> bool {
        if !self.queue.starts.has(sid) {
            return false;
        }
        let running = self.running.contains(sid);
        let has_reply = self.transcripts.get(sid).is_some_and(|t| t.messages.iter().any(|m| !matches!(m, Message::User { .. })));
        if running || has_reply {
            self.promote_start(sid, None, tx);
            return !running;
        }
        let effects = self.queue.starts.step(sid, Event::Cancel);
        self.start_effects(sid, effects, tx);
        true
    }

    /// Server emitted `session.deleted` for a session still in `queue.starts`: roll back quietly.
    pub(crate) fn start_deleted(&mut self, sid: &str, tx: &mut Tx) -> bool {
        if !self.queue.starts.has(sid) {
            return false;
        }
        let effects = self.queue.starts.step(sid, Event::Failed);
        self.start_effects(sid, effects, tx);
        true
    }

    /// Handles `Incoming::Created` against [`Starts`]:
    /// - Promotes a still-pending `Start::Creating`.
    /// - Absorbs a trailing create ack for a start already promoted earlier by SSE/snapshot/outbox
    ///   without calling `App::open` (`tx.settle()`), preserving in-flight launch motion and active
    ///   tab focus.
    /// - Interrupts an orphaned server run for a cancelled/timed-out start.
    /// Returns `Err(info)` only for non-`Starts` server-chosen creates (`Write::Start` / `Create`).
    pub(crate) fn created_ack(&mut self, mut info: SessionInfo, tx: &mut Tx) -> Result<bool, SessionInfo> {
        let id = info.id.to_string();
        match self.queue.starts.step(&id, Event::CreateAck).into_iter().next() {
            Some(Effect::Promote) => {
                self.finish_promote_start(&id, Some(info), tx);
                Ok(true)
            }
            Some(Effect::AbsorbCreated) => {
                if let Some(old) = self.session_untracked(&id) {
                    info.updated = info.updated.max(old.updated);
                    info.viewed = info.viewed.max(old.viewed);
                    if info.busy.is_none() {
                        info.busy = old.busy;
                    }
                    if info.idle.is_none() {
                        info.idle = old.idle;
                    }
                    if info.title.is_empty() && !old.title.is_empty() {
                        info.title = old.title.clone();
                    }
                    if info.project.is_empty() && !old.project.is_empty() {
                        info.project = old.project.clone();
                    }
                    if info.agent.is_empty() && !old.agent.is_empty() {
                        info.agent = old.agent.clone();
                    }
                    if info.model.is_none() && old.model.is_some() {
                        info.model = old.model.clone();
                    }
                }
                Ok(crate::incoming::message(self, Incoming::Info(info), tx))
            }
            Some(Effect::CancelCreated) => {
                if self.session(&id).is_none() {
                    self.sessions.insert(0, info);
                }
                let _ = self.write_quiet(Write::Interrupt(id));
                Ok(true)
            }
            _ => Err(info),
        }
    }

    /// A late `Incoming::SendFailed` for a start the user already cancelled (or that timed out):
    /// the create request may have reached the server before failing, leaving an empty session
    /// behind; removing one the server never made is harmless
    /// (`packages/app/src/new-session/composer-adapter.ts:198-226`, `opencode#68093`).
    pub(crate) fn handle_cancelled_failed(&mut self, session: &str) -> bool {
        if !self.queue.starts.take_cancelled(session) {
            return false;
        }
        if self.session(session).is_none() {
            let id = session.to_owned();
            self.job(move |srv| {
                let _ = srv.delete_session(&id);
                Box::new(|_, _| {})
            });
        }
        true
    }

    fn start_effects(&mut self, id: &str, effects: Vec<Effect>, tx: &mut Tx) {
        for effect in effects {
            match effect {
                // The request isn't cut off when the phase ends: that could stop the project's
                // setup script midway. A worktree it makes after that stays, and lists.
                Effect::CreateWorktree { attempt, project, from, branch } => {
                    let (session, key) = (id.to_owned(), crate::servers::runtime::active(self).clone());
                    self.job(move |srv| {
                        let result = srv.create_worktree(&project, &from, branch.as_deref()).map_err(|e| e.to_string());
                        Box::new(move |s: &mut App, tx: &mut Tx| {
                            crate::servers::runtime::with_server(s, &key, |s| {
                                if let Ok(dir) = &result {
                                    opencode_kit::model::add_project_sandbox(&project, dir.clone());
                                    s.worktree_updated(&project);
                                }
                                let now = *s.clock;
                                let effects = s.queue.starts.step(&session, Event::WorktreeMade { attempt, result, now });
                                if let Some(dir) = s.queue.starts.directory(&session).map(str::to_owned) {
                                    s.set_start_directory(&session, &dir);
                                }
                                s.start_effects(&session, effects, tx);
                            });
                        })
                    });
                }
                Effect::Create { directory, held } => {
                    self.set_start_directory(id, &directory);
                    // Its row goes from Preparing to Waiting, on to the folder the session runs in.
                    self.release_prepared(&held.id, Some(directory));
                }
                Effect::Lookup => {
                    if let Source::Live { requests: Some(r), .. } = &*self.source {
                        r.send(Request::Lookup(id.to_owned())).ok();
                    }
                }
                Effect::Promote | Effect::AbsorbCreated | Effect::CancelCreated | Effect::CancelFailed => {}
                Effect::Rollback { directory, draft, held, worktree, why } => self.roll_back_start(id, directory, draft, held, worktree, why, tx),
            }
        }
    }

    fn set_start_directory(&mut self, id: &str, directory: &str) {
        if let Some(info) = self.sessions.iter_mut().find(|s| s.id == id) {
            info.directory = opencode_kit::model::intern_directory(directory);
        }
        let server = crate::servers::runtime::active(self).clone();
        let mut updated = false;
        if let Some(tab) = self.tabs.iter_mut().find(|t| !t.is_draft() && t.server == server && t.id == id)
            && tab.directory != directory
        {
            tab.directory.clear();
            tab.directory.push_str(directory);
            updated = true;
        }
        if updated {
            self.save_tabs();
        }
    }

    /// Where the open draft's session runs: a new worktree of its project, or its folder.
    fn start_place(&self) -> Place {
        match self.draft_project().filter(|_| self.draft_creates()) {
            Some(project) => Place::New { project: project.id.clone(), from: project.directory.clone(), branch: self.draft_base().map(str::to_owned) },
            None => Place::Existing(self.draft_dir().to_owned()),
        }
    }

    /// `Incoming::Info` / `Incoming::Sessions` for a pending start: the server has the session.
    /// Takes the server's details and reads what opening it would have.
    pub(crate) fn started(&mut self, info: SessionInfo, tx: &mut Tx) {
        let id = info.id.to_string();
        self.promote_start(&id, Some(info), tx);
    }

    /// Promotes a `Start::Creating` entry once non-ack server proof shows session `id` exists
    /// (from a streamed event, a session/page/inbox/active snapshot, or outbox admission).
    pub(crate) fn promote_start(&mut self, id: &str, info: Option<SessionInfo>, tx: &mut Tx) -> bool {
        if !matches!(self.queue.starts.step(id, Event::Created).first(), Some(Effect::Promote)) {
            return false;
        }
        self.finish_promote_start(id, info, tx);
        true
    }

    fn finish_promote_start(&mut self, id: &str, info: Option<SessionInfo>, tx: &mut Tx) {
        let had_info = info.is_some();
        if let Some(mut info) = info {
            if let Some(old) = self.sessions.iter_mut().find(|s| s.id == id) {
                info.viewed = info.viewed.max(old.viewed);
                *old = info;
            } else {
                self.sessions.insert(0, info);
            }
            self.note_tab_titles();
        }
        crate::session_state::known(self, id, tx);
        if let Source::Live { requests: Some(r), .. } = &*self.source {
            if !had_info {
                r.send(Request::Info(id.to_owned())).ok();
            }
            if !self.pages.has_pool() {
                r.send(Request::Session(id.to_owned())).ok();
            }
            r.send(Request::Inbox(id.to_owned())).ok();
            self.list_children(id);
            self.window_opened(id);
            if let Some(dir) = self.session(id).map(|i| i.directory.clone()) {
                crate::subagents::shells::list(self, &dir);
                self.prefetch_review_vcs(&dir);
            }
            self.ensure_session_worktrees(id, false);
            crate::subagents::jobs::list(self, id);
        }
        self.read_requests(id);
        self.open_page(id, tx);
        self.tail_moves(id);
    }

    /// `Incoming::SendFailed` for a start: the session goes (the server has deleted whatever it
    /// made), and the new-session page comes back with the prompt in its composer. False when
    /// `session` isn't starting.
    pub(crate) fn start_failed(&mut self, session: &str, prompt: &str, error: &opencode_kit::wire_error::WireError, tx: &mut Tx) -> bool {
        let effects = self.queue.starts.step(session, Event::Failed);
        match effects.into_iter().next() {
            Some(Effect::Rollback { directory, draft, worktree, .. }) => {
                let held = Some(Held { id: prompt.to_owned() });
                let why = Why::Failed { title: FAILED, message: crate::errors::said(self, "", error) };
                self.roll_back_start(session, directory, draft, held, worktree, why, tx);
                true
            }
            Some(Effect::CancelFailed) => {
                if self.session(session).is_none() {
                    let id = session.to_owned();
                    self.job(move |srv| {
                        let _ = srv.delete_session(&id);
                        Box::new(|_, _| {})
                    });
                }
                true
            }
            _ => false,
        }
    }

    /// `tab.rollback`: the session goes and the draft tab comes back, with its words in the
    /// composer. A worktree this start made becomes the draft's folder.
    #[allow(clippy::too_many_arguments)]
    fn roll_back_start(&mut self, session: &str, directory: String, draft: Option<String>, held: Option<Held>, worktree: bool, why: Why, tx: &mut Tx) {
        self.queue.starts.forget_launch(session);
        let directory = if worktree { directory } else { self.session(session).map(|i| i.directory.clone()).unwrap_or(directory) };
        let fallback_text = self.transcripts.get(session).and_then(|t| {
            t.messages.iter().find_map(|m| match m {
                Message::User { text, .. } if !text.is_empty() => Some(text.clone()),
                _ => None,
            })
        });
        let on_session = self.route == Route::here(session.into());
        self.sessions.retain(|s| s.id != session);
        self.transcript_edits.remove(&mut self.transcripts, session);
        self.inboxes.remove(session);
        self.running.remove(session);
        let draft = draft.unwrap_or_else(crate::tabs::draft_id);
        // The draft's agents get their models back.
        self.composer_ext.pickers.demote_session(session, &draft);
        crate::pickers::saved::save(self, session);
        crate::pickers::saved::save(self, &draft);
        self.demote_session(session, &draft, &directory);
        self.forget_history(|_, id| id == session);
        if let Some(key) = crate::restore::draft_key(&Route::here(session.to_owned())) {
            self.kernel.slots.get_mut(&crate::restore::RESTORE).drafts.remove(&key);
        }
        if on_session {
            self.composer.clear();
            *self.route = Route::Draft(draft.clone());
            // The composer swaps to the draft's words now, so the prompt below lands in them.
            self.show_draft();
            if worktree {
                self.set_draft_dir(directory);
            }
            if crate::auto_focus_composer(tx) {
                self.composer.focused = true;
            }
            tx.settle();
        }
        if let Some(sent) = held.and_then(|h| self.unsent.take(&h.id)) {
            if on_session {
                self.restore_draft(sent);
            } else {
                let quotes = sent.prompt.map(|p| p.comments).unwrap_or_default();
                if self.capture_draft(&draft).is_empty() {
                    let caret = sent.draft.text.len();
                    self.apply_draft(&draft, crate::rewind::SavedDraft { entry: sent.draft, caret, files: sent.files, paths: sent.paths, context: Vec::new(), quotes });
                }
            }
        } else if on_session
            && let Some(text) = fallback_text
            && self.composer.text.is_empty()
            && !self.composer_ext.attach.any()
            && !self.kernel.slots.get(&crate::quote::QUOTE).any()
        {
            let caret = text.len();
            opencode_ui::prompt_history::Entry { text, pills: Vec::new() }.put(&mut self.composer, caret);
        }
        match why {
            Why::Quiet => {}
            Why::Failed { title, message } => crate::status_toast::fail(self, title, crate::status_toast::plain(&message)),
            Why::TimedOut { title } => crate::status_toast::fail(self, title, opencode_i18n::t!("session.new.timedOut")),
        }
    }
}
