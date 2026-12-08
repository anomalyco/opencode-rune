//! Compact per-`(ServerKey, child_id)` summaries extracted from completed child `Transcript`s
//! immediately before eviction so parent `agent_rows` cards stay instant and pixel-identical
//! without pinning multi-megabyte child message trees.

use std::cell::Cell;
use std::collections::HashMap;

use opencode_kit::model::{Assistant, Message, Part};
use opencode_kit::servers::ServerKey;

use super::{AgentRowsHost, calls, first_line, step_of_summary};

/// Maximum cached summaries across all servers (`512 * ~224 B ≈ 112 KiB` max).
pub const MAX_SUMMARIES: usize = 512;

/// One precomputed steered-call window for a child session named by multiple calls in its parent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowSummary {
    /// Inclusive lower bound (`Window::from`), or `None` when unknown.
    pub from: Option<i64>,
    /// Exclusive upper bound (`Window::next` flattened), or `None` for the newest call.
    pub to: Option<i64>,
    /// Upper bound used for `last_tool` (`end.or(to)` in `calls::earlier_run`).
    pub tool_to: Option<i64>,
    /// Last tool step inside `[from, tool_to)`.
    pub last_tool: Option<Box<str>>,
    /// First line of the last non-empty text answer inside `[from, to)`.
    pub answer: Option<Box<str>>,
    /// `(completed_ms, failed)` when the last assistant message in `[from, to)` answered in
    /// text with no tool calls (`calls::finished`); lookups enforce `(from | to).is_some()`.
    pub finished: Option<(i64, bool)>,
}

/// Compact summary extracted from a completed child `Transcript` right before eviction.
///
/// Captures every field read by `agent_rows::agent_run` and `calls::earlier_run`:
/// `last_tool`, `answer` (`first_line`), `finished` (`(completed, error.is_some())`),
/// and per-window entries for steered child calls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentRowSummary {
    /// Last tool step across the full transcript (`from = None, to = None`).
    pub last_tool: Option<Box<str>>,
    /// First line of the last non-empty text answer across the full transcript.
    pub answer: Option<Box<str>>,
    /// `(completed_ms, failed)` of the last assistant step with `created > 0` that answered
    /// in text without tool calls (used if a single-call child is steered while waking).
    pub finished: Option<(i64, bool)>,
    /// Minimum `created` across all assistant messages (`0` if empty or any step has `created <= 0`).
    pub min_created: i64,
    /// Maximum `created` across all assistant messages (`0` if none has `created > 0`).
    pub max_created: i64,
    /// Per-call summaries when the parent transcript held `>= 2` calls naming this child
    /// (empty zero-alloc slice for single-call subagents).
    pub windows: Box<[WindowSummary]>,
}

impl AgentRowSummary {
    /// Whether this summary holds no displayable data beyond an absent entry.
    pub fn is_empty(&self) -> bool {
        self.last_tool.is_none()
            && self.answer.is_none()
            && self.finished.is_none()
            && self.windows.is_empty()
    }

    /// True when every assistant step in the summarized transcript had `created > 0` and falls
    /// inside `[from, to)`, so open summary fields match the bounded query exactly.
    fn all_bounded(&self, from: Option<i64>, to: Option<i64>) -> bool {
        self.min_created > 0
            && self.max_created > 0
            && from.is_none_or(|f| self.min_created >= f)
            && to.is_none_or(|t| self.max_created < t)
    }

    fn covers_tail(&self, to: Option<i64>) -> bool {
        to.is_some_and(|t| self.max_created > 0 && t > self.max_created)
    }

    /// Last tool step matching `[from, to)`.
    pub fn last_tool(&self, from: Option<i64>, to: Option<i64>) -> Option<&str> {
        if from.is_none() && to.is_none() {
            return self.last_tool.as_deref();
        }
        if let Some(w) = self.windows.iter().find(|w| {
            w.from == from && (w.tool_to == to || (w.to.is_none() && self.covers_tail(to)))
        }) {
            return w.last_tool.as_deref();
        }
        (self.windows.is_empty() && self.all_bounded(from, to))
            .then_some(self.last_tool.as_deref())
            .flatten()
    }

    /// First line of the last text answer matching `[from, to)`.
    pub fn answer(&self, from: Option<i64>, to: Option<i64>) -> Option<&str> {
        if from.is_none() && to.is_none() {
            return self.answer.as_deref();
        }
        if let Some(w) = self.windows.iter().find(|w| {
            w.from == from && (w.to == to || (w.to.is_none() && self.covers_tail(to)))
        }) {
            return w.answer.as_deref();
        }
        (self.windows.is_empty() && self.all_bounded(from, to))
            .then_some(self.answer.as_deref())
            .flatten()
    }

    /// `(completed_ms, failed)` matching `calls::finished(from, to)`.
    pub fn finished(&self, from: Option<i64>, to: Option<i64>) -> Option<(i64, bool)> {
        if from.is_none() && to.is_none() {
            return None;
        }
        if let Some(w) = self.windows.iter().find(|w| {
            w.from == from && (w.to == to || (w.to.is_none() && self.covers_tail(to)))
        }) {
            return w.finished;
        }
        (self.windows.is_empty() && self.all_bounded(from, to))
            .then_some(self.finished)
            .flatten()
    }
}

/// Explicit lifecycle state of one `(ServerKey, child_id)` summary slot.
///
/// Only [`ChildSummary::Summarized`] resides in [`SummaryCache`]; [`ChildSummary::Live`] and
/// [`ChildSummary::Cleared`] remove the entry so active, re-hydrated, and deleted children
/// occupy zero cache memory.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ChildSummary {
    /// Child is running or its full `Transcript` is resident.
    #[default]
    Live,
    /// Completed child whose full `Transcript` was evicted; holds its compact summary.
    Summarized(AgentRowSummary),
    /// Child session was closed, deleted, or pruned.
    Cleared,
}

/// Input event for [`step`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SummaryEvent {
    /// Completed child transcript is about to be evicted; store its extracted summary.
    Evict(AgentRowSummary),
    /// Child resumed running or received a live SSE event.
    Resumed,
    /// Full child transcript was re-hydrated into memory.
    Rehydrated,
    /// Child session was closed, deleted, or vanished from `sessions`.
    Deleted,
}

/// Effect returned by [`step`] for [`SummaryCache`] to execute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SummaryEffect {
    None,
    Store,
    Remove,
}

/// Pure transition function for [`ChildSummary`].
pub fn step(state: &mut ChildSummary, event: SummaryEvent) -> SummaryEffect {
    match (&*state, event) {
        (_, SummaryEvent::Evict(summary)) => {
            *state = ChildSummary::Summarized(summary);
            SummaryEffect::Store
        }
        (ChildSummary::Summarized(_), SummaryEvent::Resumed | SummaryEvent::Rehydrated) => {
            *state = ChildSummary::Live;
            SummaryEffect::Remove
        }
        (ChildSummary::Summarized(_), SummaryEvent::Deleted) => {
            *state = ChildSummary::Cleared;
            SummaryEffect::Remove
        }
        (_, SummaryEvent::Resumed | SummaryEvent::Rehydrated) => {
            *state = ChildSummary::Live;
            SummaryEffect::None
        }
        (_, SummaryEvent::Deleted) => {
            *state = ChildSummary::Cleared;
            SummaryEffect::None
        }
    }
}

struct Entry {
    state: ChildSummary,
    last_used: Cell<u64>,
}

/// Bounded LRU cache of [`AgentRowSummary`] keyed by `(ServerKey, child_id)`.
///
/// Nested by `ServerKey` so two servers can never collide on child session IDs, lookups and
/// removals never allocate, and removed servers drop in O(1).
#[derive(Default)]
pub struct SummaryCache {
    by_server: HashMap<ServerKey, HashMap<String, Entry>>,
    total: usize,
    tick: Cell<u64>,
}

impl SummaryCache {
    fn next_tick(&self) -> u64 {
        let next = self.tick.get().wrapping_add(1);
        self.tick.set(next);
        next
    }

    pub fn contains(&self, server: &ServerKey, child: &str) -> bool {
        self.by_server.get(server).is_some_and(|m| m.contains_key(child))
    }

    /// Looks up a cached summary for `(server, child)` and updates its LRU tick without mutating
    /// tracked outer state.
    pub fn get(&self, server: &ServerKey, child: &str) -> Option<&AgentRowSummary> {
        let entry = self.by_server.get(server)?.get(child)?;
        let ChildSummary::Summarized(summary) = &entry.state else { return None };
        entry.last_used.set(self.next_tick());
        Some(summary)
    }

    /// Runs [`step`] for `(server, child)` and applies the resulting [`SummaryEffect`].
    /// Returns `true` when the cache contents changed.
    pub fn apply(&mut self, server: &ServerKey, child: &str, event: SummaryEvent) -> bool {
        let mut cur = self
            .by_server
            .get_mut(server)
            .and_then(|m| m.remove(child))
            .map(|e| {
                self.total = self.total.saturating_sub(1);
                e.state
            })
            .unwrap_or(ChildSummary::Live);
        let effect = step(&mut cur, event);
        match effect {
            SummaryEffect::Store => {
                if self.total >= MAX_SUMMARIES {
                    self.evict_lru();
                }
                let used = Cell::new(self.next_tick());
                self.by_server
                    .entry(server.clone())
                    .or_default()
                    .insert(child.to_owned(), Entry { state: cur, last_used: used });
                self.total += 1;
                true
            }
            SummaryEffect::Remove => {
                if self.by_server.get(server).is_some_and(HashMap::is_empty) {
                    self.by_server.remove(server);
                }
                true
            }
            SummaryEffect::None => false,
        }
    }

    pub fn has_stale_servers(&self, keep: impl Fn(&ServerKey) -> bool) -> bool {
        self.by_server.keys().any(|srv| !keep(srv))
    }

    pub fn retain_servers(&mut self, keep: impl Fn(&ServerKey) -> bool) {
        self.by_server.retain(|srv, kids| {
            let kept = keep(srv);
            if !kept {
                self.total = self.total.saturating_sub(kids.len());
            }
            kept
        });
    }

    pub fn has_stale_in(&self, server: &ServerKey, is_stale: impl Fn(&str) -> bool) -> bool {
        self.by_server
            .get(server)
            .is_some_and(|kids| kids.keys().any(|id| is_stale(id)))
    }

    pub fn stale_events_in(
        &self,
        server: &ServerKey,
        classify: impl Fn(&str) -> Option<SummaryEvent>,
    ) -> Vec<(String, SummaryEvent)> {
        let Some(kids) = self.by_server.get(server) else { return Vec::new() };
        kids.keys()
            .filter_map(|id| classify(id).map(|ev| (id.clone(), ev)))
            .collect()
    }

    fn evict_lru(&mut self) {
        let victim = self
            .by_server
            .iter()
            .flat_map(|(srv, kids)| kids.iter().map(move |(id, e)| (e.last_used.get(), srv, id)))
            .min_by_key(|(used, _, _)| *used)
            .map(|(_, srv, id)| (srv.clone(), id.clone()));
        if let Some((srv, id)) = victim
            && let Some(kids) = self.by_server.get_mut(&srv)
            && kids.remove(&id).is_some()
        {
            self.total = self.total.saturating_sub(1);
            if kids.is_empty() {
                self.by_server.remove(&srv);
            }
        }
    }
}

/// Assistant steps in `messages` matching `[from, to)` (both `None` matches all steps),
/// yielded newest first.
pub(crate) fn matching_steps(
    messages: &[Message],
    from: Option<i64>,
    to: Option<i64>,
) -> impl Iterator<Item = &Assistant> {
    let open = from.is_none() && to.is_none();
    messages.iter().rev().filter_map(move |m| match m {
        Message::Assistant(a)
            if open
                || (a.created > 0
                    && from.is_none_or(|f| a.created >= f)
                    && to.is_none_or(|t| a.created < t)) =>
        {
            Some(a)
        }
        _ => None,
    })
}

/// Last formatted tool step inside `[from, to)`.
pub(crate) fn extract_last_tool(
    messages: &[Message],
    from: Option<i64>,
    to: Option<i64>,
) -> Option<String> {
    matching_steps(messages, from, to).find_map(|a| {
        a.parts.iter().rev().find_map(|p| match p {
            Part::Tool { name, payload, .. } => Some(step_of_summary(name, payload.summary())),
            _ => None,
        })
    })
}

/// First line of the last non-empty text answer inside `[from, to)`.
pub(crate) fn extract_answer(
    messages: &[Message],
    from: Option<i64>,
    to: Option<i64>,
) -> Option<String> {
    matching_steps(messages, from, to).find_map(|a| {
        a.parts.iter().rev().find_map(|p| match p {
            Part::Text { text } => first_line(text),
            _ => None,
        })
    })
}

/// `(completed_ms, failed)` of the last assistant step with `created > 0` inside `[from, to)`
/// that answered in text and called no tools (`calls::finished` core).
pub(crate) fn extract_finished_bounded(
    messages: &[Message],
    from: Option<i64>,
    to: Option<i64>,
) -> Option<(i64, bool)> {
    let last = messages.iter().rev().find_map(|m| match m {
        Message::Assistant(a)
            if a.created > 0
                && from.is_none_or(|f| a.created >= f)
                && to.is_none_or(|t| a.created < t) =>
        {
            Some(a)
        }
        _ => None,
    })?;
    let answered = last
        .parts
        .iter()
        .any(|p| matches!(p, Part::Text { text } if !text.trim().is_empty()));
    let called = last.parts.iter().any(|p| matches!(p, Part::Tool { .. }));
    let at = last.completed.filter(|_| answered && !called)?;
    Some((at, last.error.is_some()))
}

/// Extracts an [`AgentRowSummary`] from `child`'s currently loaded `Transcript`, including
/// per-window entries when `child`'s resident parent transcript names it in `>= 2` calls.
pub fn extract(host: &dyn AgentRowsHost, child: &str) -> Option<AgentRowSummary> {
    let messages = &host.transcript(child)?.messages[..];
    let mut min_created = i64::MAX;
    let mut max_created = 0i64;
    let mut saw_assistant = false;
    for m in messages {
        if let Message::Assistant(a) = m {
            saw_assistant = true;
            if a.created <= 0 {
                min_created = 0;
            } else {
                min_created = min_created.min(a.created);
                max_created = max_created.max(a.created);
            }
        }
    }
    if !saw_assistant {
        min_created = 0;
    }

    let last_tool = extract_last_tool(messages, None, None).map(String::into_boxed_str);
    let answer = extract_answer(messages, None, None).map(String::into_boxed_str);
    let finished = extract_finished_bounded(messages, None, None);

    let mut windows = Vec::new();
    let info = host.session_info(child);
    if let Some(parent) = info.and_then(|i| i.parent.as_deref()) {
        let calls = calls::calls_to(host, parent, child);
        if calls.len() >= 2 {
            let created = info.map(|i| i.created).filter(|c| *c > 0);
            let ends = host.agent_rows().ends.get(child);
            windows.reserve(calls.len());
            for k in 0..calls.len() {
                let from = if k == 0 { calls[0].1.or(created) } else { calls[k].1 };
                let to = calls.get(k + 1).and_then(|c| c.1);
                let fin = extract_finished_bounded(messages, from, to);
                let tool_to = if k + 1 < calls.len() {
                    let inside = |ts: i64| from.is_none_or(|f| ts >= f) && to.is_none_or(|n| ts < n);
                    let ended = ends
                        .and_then(|e| e.iter().find(|e| inside(e.0)).copied())
                        .or_else(|| (from.is_some() || to.is_some()).then_some(fin).flatten());
                    ended.map(|(at, _)| at).or(to)
                } else {
                    None
                };
                if windows.iter().any(|w: &WindowSummary| w.from == from && w.to == to && w.tool_to == tool_to) {
                    continue;
                }
                windows.push(WindowSummary {
                    from,
                    to,
                    tool_to,
                    last_tool: extract_last_tool(messages, from, tool_to).map(String::into_boxed_str),
                    answer: extract_answer(messages, from, to).map(String::into_boxed_str),
                    finished: fin,
                });
            }
        }
    }

    Some(AgentRowSummary {
        last_tool,
        answer,
        finished,
        min_created,
        max_created,
        windows: windows.into_boxed_slice(),
    })
}
