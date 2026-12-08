//! Incremental cooldown packing driver and transparent near-top unpack hooks for tiered cold
//! transcript chunks (`opencode_kit::model::cold_chunks`).
//!
//! **Instant tab switching invariant:** Every open tab keeps its hot window (`Transcript::messages`,
//! default `BG_KEEP_TAIL = 24` messages for background tabs and `ACTIVE_KEEP_TAIL = 48` for huge
//! active sessions scrolled at bottom) **uncompressed in RAM**, so switching between open tabs is
//! `0.00 ms` with zero decompression and zero HTTP requests.
//!
//! Disjoint from `shell/tab_hibernate.rs` (which evicts entire cold sessions after 90 s). Here we
//! only compress older off-viewport messages into `~64 KiB` `zstd -1` (native) / `flate2` (wasm32)
//! chunks, **at most one chunk per calm poll** (`~200 µs`), never stalling a 165 Hz frame.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::time::Duration;

use opencode_kit::model::{CompactionStatus, Message, Part, ToolStatus, Transcript};
use rune::Tracked;
use rune::time::Instant;

use super::machines::{History, HistoryEvent};
use crate::{App, Route};

/// Hot message window kept uncompressed on idle background tabs (`0.00 ms` instant tab switch).
pub(crate) const BG_KEEP_TAIL: usize = 24;
/// Hysteresis above `BG_KEEP_TAIL` so we do not pack tiny 1–8 message prefixes on short tabs.
const BG_MIN_PACK_EXTRA: usize = 8;
/// Minimum inactive duration before a background tab's older messages begin packing.
const BG_IDLE: Duration = Duration::from_secs(30);

/// Hot message window kept uncompressed on a huge active session scrolled to its bottom.
pub(crate) const ACTIVE_KEEP_TAIL: usize = 48;
/// Message count threshold above which a huge active session packs oldest-first down to
/// [`ACTIVE_KEEP_TAIL`].
const ACTIVE_TRIGGER_LEN: usize = 80;

/// Extra messages kept hot above a scrolled-up background tab's saved scroll anchor turn.
const ANCHOR_MARGIN: usize = 12;
/// Pacing between consecutive 1-chunk pack ticks when more chunks remain eligible.
const CHUNK_PACE: Duration = Duration::from_millis(250);
/// Recheck interval when a huge session is currently busy or scrolled up.
const RECHECK_PACE: Duration = Duration::from_secs(5);

/// Per-session idle state tracked by [`Driver`].
#[derive(Clone, Copy, Debug)]
enum TabIdle {
    Active,
    Cooling { since: Instant },
}

/// Explicit timer state machine for the cold-chunk packing driver.
#[derive(Clone, Copy, Debug, Default)]
enum DriverPhase {
    #[default]
    Idle,
    Armed { due: Instant },
}

enum PhaseEvent {
    RouteOrMapChanged,
    Tick { now: Instant },
    Completed { next_due: Option<Instant> },
}

enum PhaseEffect {
    None,
    Run,
    WakeAfter(Duration),
}

fn step_phase(phase: &mut DriverPhase, event: PhaseEvent) -> PhaseEffect {
    match (*phase, event) {
        (_, PhaseEvent::Completed { next_due: None }) => {
            *phase = DriverPhase::Idle;
            PhaseEffect::None
        }
        (_, PhaseEvent::Completed { next_due: Some(due) }) => {
            *phase = DriverPhase::Armed { due };
            PhaseEffect::WakeAfter(due.saturating_duration_since(Instant::now()))
        }
        (DriverPhase::Idle | DriverPhase::Armed { .. }, PhaseEvent::RouteOrMapChanged) => {
            PhaseEffect::Run
        }
        (DriverPhase::Armed { due }, PhaseEvent::Tick { now }) if now >= due => PhaseEffect::Run,
        _ => PhaseEffect::None,
    }
}

/// State hosted inside `session::pages::State` driving incremental 1-chunk-per-poll packing.
#[derive(Default)]
pub(super) struct Driver {
    phase: DriverPhase,
    idle: HashMap<String, TabIdle>,
    last_route_ver: u64,
    last_transcripts_len: usize,
    last_transcripts_ver: u64,
    last_scan: Option<Instant>,
}

impl Driver {
    pub(super) fn retain(&mut self, keep: &dyn Fn(&str) -> bool) {
        self.idle.retain(|id, _| keep(id));
    }

    pub(super) fn forget(&mut self, id: &str) {
        self.idle.remove(id);
    }

    fn sync_idle(&mut self, transcripts: &HashMap<String, Transcript>, active: Option<&str>, now: Instant) {
        self.idle.retain(|id, _| transcripts.contains_key(id));
        for id in transcripts.keys() {
            if active == Some(id.as_str()) {
                self.idle.insert(id.clone(), TabIdle::Active);
            } else {
                match self.idle.get(id) {
                    Some(TabIdle::Cooling { .. }) => {}
                    _ => {
                        self.idle.insert(id.clone(), TabIdle::Cooling { since: now });
                    }
                }
            }
        }
    }
}

struct Candidate {
    id: String,
    keep_tail: usize,
    excess: usize,
    is_active: bool,
}

impl App {
    /// Unpacks the newest cold chunk for `id` (`< 0.5 ms`), adjusting scroll anchoring identically
    /// to prepending an older HTTP history page (`VirtualList::anchor_delta`).
    pub(crate) fn unpack_one_cold(&mut self, id: &str, tx: &mut rune::Tx) -> bool {
        if !Tracked::untracked(&self.transcripts).get(id).is_some_and(Transcript::has_cold) {
            return false;
        }
        let added = self
            .transcript_edits
            .edit(&mut self.transcripts, id, |t| {
                let n = t.unpack_latest_cold();
                ((n > 0).then_some(0), n)
            })
            .unwrap_or(0);
        if added == 0 {
            return false;
        }
        // Clear `near_top` just like `merge_joined` on `page.history`: the virtual list reports
        // where anchoring left the reader on the next frame; only unpack further if still near top.
        let mut near = self.pages.near_top.borrow_mut();
        if *near == *id {
            near.clear();
        }
        drop(near);
        if !self.land_place(id, tx) {
            self.timeline_fx.ends.progress(id);
        }
        true
    }

    /// Unpacks every cold chunk for `id` (used for Ctrl+F, Jump to message, Fork, and Rewind).
    pub(crate) fn unpack_all_cold(&mut self, id: &str) -> bool {
        if !Tracked::untracked(&self.transcripts).get(id).is_some_and(Transcript::has_cold) {
            return false;
        }
        self.transcript_edits
            .edit(&mut self.transcripts, id, |t| {
                let n = t.unpack_all();
                ((n > 0).then_some(0), n)
            })
            .unwrap_or(0)
            > 0
    }

    /// Unpacks cold chunks for `id` if a staged/committed revert `boundary` falls at or before
    /// the oldest hot message in `Transcript::messages`.
    pub(crate) fn unpack_cold_for_revert(&mut self, id: &str, boundary: &str) -> bool {
        let needs = Tracked::untracked(&self.transcripts).get(id).is_some_and(|t| {
            t.has_cold() && t.messages.first().is_none_or(|f| boundary <= f.id())
        });
        needs && self.unpack_all_cold(id)
    }

    /// A place coming back whose row is older than what's loaded (`session_view::returning`)
    /// unpacks local cold chunks first, then reads HTTP history a page at a time.
    pub(crate) fn read_toward_place(&mut self, id: &str, tx: &mut rune::Tx) {
        if self.unpack_one_cold(id, tx) {
            return;
        }
        if self.pages.pool.is_some() {
            self.step_history(id, HistoryEvent::NearTop { now: Instant::now() }, tx);
        }
    }

    /// Unpacks one local cold chunk or reads the page before `id`'s oldest loaded message (Find
    /// opened on a message not loaded yet).
    pub(crate) fn read_older(&mut self, id: &str, tx: &mut rune::Tx) -> bool {
        if self.unpack_one_cold(id, tx) {
            return true;
        }
        if self.pages.pool.is_none() {
            return false;
        }
        self.step_history(id, HistoryEvent::NearTop { now: Instant::now() }, tx)
    }

    /// Unpacks one local cold chunk FIRST before sending an older HTTP history request when the
    /// open session's timeline nears the top (`watch_top`).
    pub(super) fn load_older(&mut self, tx: &mut rune::Tx) -> bool {
        let Route::Session { id, .. } = &*self.route else { return false };
        if *self.pages.near_top.borrow() != *id {
            return false;
        }
        let id = id.clone();
        if self.unpack_one_cold(&id, tx) {
            return true;
        }
        if self.pages.pool.is_none() {
            return false;
        }
        self.step_history(&id, HistoryEvent::NearTop { now: Instant::now() }, tx)
    }

    /// Calm-tick incremental driver: packs **at most ONE** `~64 KiB` chunk per poll when
    /// `!tx.input_waiting()`, keeping every open tab's hot window uncompressed in RAM for
    /// `0.00 ms` instant tab switching.
    pub(super) fn poll_cold_pack(&mut self, tx: &mut rune::Tx) -> bool {
        if tx.input_waiting()
            || Tracked::untracked(&self.opening).is_some()
            || crate::launch::trace::held().is_some()
        {
            return false;
        }
        let route_ver = Tracked::version(&self.route);
        let transcripts_len = Tracked::untracked(&self.transcripts).len();
        if transcripts_len == 0 {
            self.pages.cold_pack.idle.clear();
            self.pages.cold_pack.phase = DriverPhase::Idle;
            self.pages.cold_pack.last_route_ver = route_ver;
            self.pages.cold_pack.last_transcripts_len = 0;
            return false;
        }
        let transcripts_ver = Tracked::version(&self.transcripts);
        let now = Instant::now();
        let d = &mut self.pages.cold_pack;
        let struct_changed = route_ver != d.last_route_ver || transcripts_len != d.last_transcripts_len;
        let ver_due = transcripts_ver != d.last_transcripts_ver
            && d.last_scan.is_none_or(|t| now.saturating_duration_since(t) >= RECHECK_PACE);
        let event = if struct_changed || ver_due {
            PhaseEvent::RouteOrMapChanged
        } else {
            PhaseEvent::Tick { now }
        };
        if !matches!(step_phase(&mut d.phase, event), PhaseEffect::Run) {
            return false;
        }
        d.last_route_ver = route_ver;
        d.last_transcripts_len = transcripts_len;
        d.last_transcripts_ver = transcripts_ver;
        d.last_scan = Some(now);

        let active_id: Option<String> = match Tracked::untracked(&self.route) {
            Route::Session { id, .. } => Some(id.clone()),
            Route::Home | Route::Automations | Route::Draft(_) => None,
        };
        self.pages.cold_pack.sync_idle(
            Tracked::untracked(&self.transcripts),
            active_id.as_deref(),
            now,
        );

        let (chosen, mut next_due) = self.pick_cold_candidate(active_id.as_deref(), now);
        let mut active_changed = false;
        if let Some(cand) = chosen {
            let packed = self
                .transcript_edits
                .edit(&mut self.transcripts, &cand.id, |t| {
                    let ok = t.pack_older_one_chunk(cand.keep_tail);
                    (ok.then_some(0), ok)
                })
                .unwrap_or(false);
            if packed {
                self.pages.cold_pack.last_transcripts_ver = Tracked::version(&self.transcripts);
                active_changed = cand.is_active;
                // Check again calmly after `CHUNK_PACE` to pack any remaining eligible chunks.
                next_due = min_instant(next_due, Some(now + CHUNK_PACE));
            }
        }
        if let PhaseEffect::WakeAfter(wait) =
            step_phase(&mut self.pages.cold_pack.phase, PhaseEvent::Completed { next_due })
        {
            tx.wake_after(wait);
        }
        active_changed
    }

    fn pick_cold_candidate(
        &self,
        active_id: Option<&str>,
        now: Instant,
    ) -> (Option<Candidate>, Option<Instant>) {
        let transcripts = Tracked::untracked(&self.transcripts);
        let ends = Tracked::untracked(&self.timeline_fx.ends);
        let running = Tracked::untracked(&self.running);
        let starts = Tracked::untracked(&self.queue.starts);
        let sessions = Tracked::untracked(&self.sessions);
        let near_top = self.pages.near_top.borrow();
        let server = self.pages.server();
        let active_overlays_block = self.active_session_overlay_blocks_pack();
        let other_shown = crate::windows::other_windows_shown(
            &Tracked::untracked(&self.window).id,
            crate::servers::runtime::active(self),
        );
        let rewind = self.kernel.slots.try_untracked(&crate::rewind::REWIND);
        let forking = self
            .kernel
            .slots
            .try_untracked(&crate::fork::FORK)
            .and_then(|f| f.forking_session());
        let shells = self.kernel.slots.try_untracked(&crate::subagents::SHELLS);

        let mut best_bg: Option<Candidate> = None;
        let mut active_cand: Option<Candidate> = None;
        let mut next_due: Option<Instant> = None;

        for (sid, t) in transcripts {
            let is_active = active_id == Some(sid.as_str());
            let min_len = if is_active { ACTIVE_TRIGGER_LEN } else { BG_KEEP_TAIL + BG_MIN_PACK_EXTRA };
            if t.messages.len() <= min_len {
                continue;
            }
            // Never pack a transcript displayed in another window (it may be scrolled up there).
            if other_shown.iter().any(|o| o == sid) {
                next_due = min_instant(next_due, Some(now + RECHECK_PACE));
                continue;
            }
            let blocked = *near_top == *sid
                || running.contains(sid)
                || starts.has(sid)
                || t.busy()
                || has_unsettled_work(&t.messages)
                || self.pages.gap(sid)
                || self.pages.bridges.contains_key(sid)
                || matches!(
                    self.pages.histories.get(server, sid),
                    Some(History::Expanding { .. } | History::Filling { .. } | History::Loading { .. })
                )
                || sessions.iter().any(|s| s.id == *sid && s.revert.is_some())
                || self.composer_ext.attach.echoes.iter().any(|(s, _, _)| s == sid)
                || rewind.is_some_and(|r| r.busy(sid) || r.taking_back(sid))
                || forking == Some(sid.as_str())
                || shells.is_some_and(|sh| sh.running().iter().any(|r| r.session == *sid));
            if blocked {
                next_due = min_instant(next_due, Some(now + RECHECK_PACE));
                continue;
            }
            if is_active {
                if active_overlays_block || !ends.at_end(sid) || ends.place(sid).is_some() {
                    next_due = min_instant(next_due, Some(now + RECHECK_PACE));
                    continue;
                }
                let excess = t.messages.len().saturating_sub(ACTIVE_KEEP_TAIL);
                if excess > 0 {
                    active_cand = Some(Candidate {
                        id: sid.clone(),
                        keep_tail: ACTIVE_KEEP_TAIL,
                        excess,
                        is_active: true,
                    });
                }
                continue;
            }
            // Inactive background tab: keep saved scroll anchor's turn hot when scrolled up.
            let Some(keep_tail) = background_keep_tail(ends, sid, &t.messages) else {
                continue;
            };
            if t.messages.len() <= keep_tail.saturating_add(BG_MIN_PACK_EXTRA) {
                continue;
            }
            if let Some(TabIdle::Cooling { since }) = self.pages.cold_pack.idle.get(sid) {
                let due = *since + BG_IDLE;
                if now < due {
                    next_due = min_instant(next_due, Some(due));
                    continue;
                }
            } else {
                next_due = min_instant(next_due, Some(now + BG_IDLE));
                continue;
            }
            let excess = t.messages.len().saturating_sub(keep_tail);
            let take = match &best_bg {
                None => true,
                Some(prev) => excess > prev.excess || (excess == prev.excess && sid < &prev.id),
            };
            if take {
                best_bg = Some(Candidate { id: sid.clone(), keep_tail, excess, is_active: false });
            }
        }
        (best_bg.or(active_cand), next_due)
    }

    fn active_session_overlay_blocks_pack(&self) -> bool {
        self.kernel.slots.try_untracked(&crate::find::FIND).is_some_and(|f| f.is_open())
            || self.kernel.slots.try_untracked(&crate::message_nav::JUMP).is_some_and(|j| j.open())
            || self.kernel.slots.try_untracked(&crate::fork::FORK).is_some_and(|f| f.is_open())
    }
}

fn background_keep_tail(
    ends: &session_view::jump::Ends,
    sid: &str,
    messages: &[Message],
) -> Option<usize> {
    if ends.at_end(sid) {
        return Some(BG_KEEP_TAIL);
    }
    let (row_key, _) = ends.place(sid)?;
    let anchor = messages.iter().position(|m| {
        let id = m.id();
        !id.is_empty() && row_key.contains(id)
    })?;
    let turn_start = messages[..=anchor]
        .iter()
        .rposition(|m| matches!(m, Message::User { .. }))
        .unwrap_or(anchor);
    let hot_from = turn_start.saturating_sub(ANCHOR_MARGIN);
    Some(messages.len().saturating_sub(hot_from).max(BG_KEEP_TAIL))
}

fn has_unsettled_work(messages: &[Message]) -> bool {
    messages.iter().rev().take(8).any(|m| match m {
        Message::Compaction(c) => c.status == CompactionStatus::Running,
        Message::Note { step, .. } => {
            step.parts.iter().any(|p| matches!(p, Part::Tool { status: ToolStatus::Running, .. }))
        }
        Message::Assistant(a) => {
            (a.completed.is_none() && a.error.is_none())
                || a.parts.iter().any(|p| {
                    matches!(p, Part::Tool { status: ToolStatus::Pending | ToolStatus::Running, .. })
                })
        }
        Message::User { .. } | Message::Notice(_) => false,
    })
}

fn min_instant(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    match (a, b) {
        (Some(x), Some(y)) => Some(if x <= y { x } else { y }),
        (x, None) => x,
        (None, y) => y,
    }
}
