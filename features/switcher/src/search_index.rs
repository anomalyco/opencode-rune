//! One index of the root sessions' titles and projects, for the palette and Home's search,
//! kept with the server's shared data (`windows::peer`): every window of a server searches the
//! same one. A key only scans it. At 512 roots or more it is built on a worker while a surface
//! that searches is open (the palette, or Home's focused search) and the sessions changed since
//! (at most once a second while they keep changing), so opening a surface costs what it costs
//! at ten sessions; under 512 the first query builds it in place. A window at rest frees it
//! when nothing there searches and no window has asked it anything for `IDLE`.
//! Rows name their session by id, so an index a change behind still answers: a row whose
//! session has gone is skipped, and what a row shows is read from the session as it is now.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::time::Duration;

use opencode_kit::model::SessionInfo;
use opencode_search::SearchArena;
use rune::time::Instant;
use rune::{Latest, Tx, Waker};

use crate::{SwitcherHost, SwitcherMode};

/// Roots at which the index is kept up on a worker rather than built by the query that needs it.
const EAGER: usize = 512;
/// The newest rows each list keeps ready for an empty query.
const RECENT: usize = 64;
/// Rows kept per first letter.
const FIRST: usize = 64;
/// While the sessions keep changing, a new build at most this often (s).
const SETTLE: f64 = 1.0;
/// An index no window has asked anything for this long goes when a window rests (s): a
/// window's rest comes after 10 s with nothing to do.
const IDLE: Duration = Duration::from_secs(10);
/// Evict a closed switcher's index after this long without queries even while a window stays
/// active (for example during long streaming turns where `App::rest` does not fire).
const IDLE_POLL: Duration = Duration::from_secs(30);

/// The sessions' and projects' cells and versions, and SessionSearch::invalidate's count.
type Version = (u32, u64, u32, u64, u64);

/// Frees a large `x` off the UI thread on native builds via Rune's shared task pool so freeing
/// does not stall a key frame or spawn a dedicated OS thread for small/empty drops.
fn retire<T: Send + 'static>(x: T, off_thread: bool) {
    #[cfg(not(target_arch = "wasm32"))]
    if off_thread {
        drop(rune::task::spawn("search-free", move || drop(x)));
        return;
    }
    #[cfg(target_arch = "wasm32")]
    let _ = off_thread;
    drop(x);
}

/// What a surface searches in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    /// The ordinary command palette's title source (`palette.ts:localSessions`); unlike
    /// the dedicated fuzzy picker it offers only titles containing the search string.
    CommandTitles,
    /// The palette's sessions, or its archived ones.
    Palette { archived: bool },
    /// A typed session search: its sessions, the archived ones among them
    /// (`session-search.tsx:30` `includeArchived`).
    Sessions,
    /// Home: unarchived roots, in the project picked (none: all).
    Home { project: Option<String> },
}

#[derive(Clone, Copy)]
struct Row {
    active_ms: i64,
    archived: bool,
    automation: bool,
    /// Index into `Built::projects`; `u32::MAX` for none.
    project: u32,
}

/// The sessions as the UI thread copied them: each root's `title\0project` end to end, and its
/// id packed into one contiguous buffer (`id_data` + `id_ends`) to avoid per-session heap
/// allocations on the UI thread and inside `Built`.
/// An id is never matched: official matches a palette query against titles (`shell/commands/palette.ts:439-440`,
/// and the server's `title LIKE`, `core/src/session/store.ts:162`) and Home's against title and project
/// (`home/sessions/search.ts:80`); only Home looks a whole typed id up (`lookup`).
struct Snapshot {
    version: Version,
    text: String,
    id_data: String,
    id_ends: Vec<u32>,
    ends: Vec<u32>,
    rows: Vec<Row>,
    projects: Vec<Box<str>>,
}

type FirstLetterIndex = Box<[Box<[(i32, i64, u32)]>; 26]>;
type CachedAnswer = (Scope, String, Vec<(i32, i64, Box<str>)>);

pub(crate) struct Built {
    version: Version,
    id_data: Box<str>,
    id_ends: Box<[u32]>,
    rows: Box<[Row]>,
    projects: Box<[Box<str>]>,
    arena: SearchArena,
    /// Newest first, automations left out: `[unarchived, archived]`.
    recent: [Box<[u32]>; 2],
    /// The palette's best rows for each first letter typed (unarchived), made on the worker so a
    /// one-letter query doesn't rank every row on the key.
    first: Option<FirstLetterIndex>,
}

impl Built {
    fn from(s: Snapshot, prepare: bool) -> Self {
        let mut arena = SearchArena::default();
        let mut start = 0;
        for &end in &s.ends {
            arena.push(&s.text[start..end as usize]);
            start = end as usize;
        }
        arena.compact();
        let mut order: Vec<u32> = (0..s.rows.len() as u32).filter(|&i| !s.rows[i as usize].automation).collect();
        order.sort_unstable_by_key(|&i| std::cmp::Reverse(s.rows[i as usize].active_ms));
        let recent = [false, true].map(|archived| {
            order
                .iter()
                .copied()
                .filter(|&i| s.rows[i as usize].archived == archived)
                .take(RECENT)
                .collect::<Vec<_>>()
                .into_boxed_slice()
        });
        let mut built = Built {
            version: s.version,
            id_data: s.id_data.into_boxed_str(),
            id_ends: s.id_ends.into_boxed_slice(),
            rows: s.rows.into_boxed_slice(),
            projects: s.projects.into_boxed_slice(),
            arena,
            recent,
            first: None,
        };
        if prepare {
            let scope = Scope::Palette { archived: false };
            built.first = Some(Box::new(std::array::from_fn(|i| {
                let letter = char::from(b'a' + i as u8).to_string();
                built
                    .rank(&scope, &letter, FIRST)
                    .into_iter()
                    .map(|(score, updated, row)| (score, updated, row as u32))
                    .collect::<Vec<_>>()
                    .into_boxed_slice()
            })));
        }
        built
    }

    fn id(&self, i: usize) -> &str {
        let start = i.checked_sub(1).map_or(0, |p| self.id_ends[p] as usize);
        &self.id_data[start..self.id_ends[i] as usize]
    }

    fn is_large(&self) -> bool {
        self.rows.len() >= EAGER
    }

    /// Up to `limit` session ids for `q` in `scope`, best first (newest first for an empty query).
    fn query(&self, scope: &Scope, q: &str, limit: usize) -> Vec<(i32, i64, Box<str>)> {
        if q.trim().is_empty() {
            // Recent rows never list an archived session (`palette.ts:435-441`).
            let archived = match scope {
                Scope::CommandTitles | Scope::Sessions => false,
                Scope::Palette { archived } => *archived,
                Scope::Home { .. } => return Vec::new(),
            };
            return self.recent[usize::from(archived)].iter().take(limit).map(|&i| (0, self.rows[i as usize].active_ms, self.id(i as usize).into())).collect();
        }
        // One letter of a session search: the prepared rows, and the archived ones ranked here
        // (a row that isn't archived is passed over before it is scored), best first.
        if let (Scope::Sessions, Some(_), [b]) = (scope, &self.first, q.trim().as_bytes())
            && b.is_ascii_alphabetic()
            && limit <= FIRST
        {
            let mut hits = self.query(&Scope::Palette { archived: false }, q, limit);
            hits.extend(self.query(&Scope::Palette { archived: true }, q, limit));
            hits.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
            return hits;
        }
        if let (Scope::Palette { archived: false } | Scope::CommandTitles, Some(first), [b]) = (scope, &self.first, q.trim().as_bytes())
            && b.is_ascii_alphabetic()
            && limit <= FIRST
        {
            return first[usize::from(b.to_ascii_lowercase() - b'a')]
                .iter()
                .take(limit)
                .map(|&(score, updated, row)| (score, updated, self.id(row as usize).into()))
                .collect();
        }
        self.rank(scope, q, limit).into_iter().map(|(score, updated, i)| (score, updated, self.id(i).into())).collect()
    }

    fn rank(&self, scope: &Scope, q: &str, limit: usize) -> Vec<(i32, i64, usize)> {
        let project = match scope {
            Scope::Home { project: Some(p) } => Some(self.projects.iter().position(|x| &**x == p).map_or(u32::MAX - 1, |i| i as u32)),
            _ => None,
        };
        let within = |r: &Row| match scope {
            Scope::CommandTitles => !r.archived,
            Scope::Palette { archived } => r.archived == *archived,
            Scope::Sessions => true,
            Scope::Home { .. } => !r.archived && project.is_none_or(|p| r.project == p),
        };
        // The palette matches titles; Home titles and projects.
        let context = |i: usize| within(&self.rows[i]).then(|| (0, self.rows[i].active_ms));
        match scope {
            Scope::CommandTitles => self.arena.ranked_titles(q, limit, context),
            Scope::Palette { .. } | Scope::Sessions => self.arena.ranked_scored_in(q, limit, 1, context),
            Scope::Home { .. } => self.arena.ranked_scored_in(q, limit, 2, context),
        }
    }
}

/// The index's life: none yet (or freed); a build out on the worker (answering from the last one
/// meanwhile); built; or built and waiting out `SETTLE` before the next build. `used`: when a
/// surface last asked it something, by the wall clock (a window rests 10 s after its last frame,
/// while the app clock stands still).
#[derive(Default)]
enum State {
    #[default]
    Empty,
    Building { shown: Option<Built>, used: Instant },
    Ready { built: Built, at: f64, used: Instant },
    Settling { built: Built, due: f64, used: Instant },
}

enum Event {
    /// A poll: the sessions' version now, whether a large list should eagerly build
    /// (`wanted`), and whether any search surface is currently open (`open`).
    Poll { version: Version, now: f64, wall: Instant, wanted: bool, open: bool },
    Landed { built: Built, now: f64 },
    /// A small list's query built it in place.
    BuiltHere { built: Built, now: f64, wall: Instant },
    /// A surface asked it something.
    Asked { wall: Instant },
    /// The window rests; `wanted` as for [`Event::Poll`].
    Rest { wall: Instant, wanted: bool },
}

enum Effect {
    Build,
    WakeAt(f64),
    /// The index went: the build out, if any, isn't wanted.
    Cancel,
}

impl State {
    fn built(&self) -> Option<&Built> {
        match self {
            State::Empty => None,
            State::Building { shown, .. } => shown.as_ref(),
            State::Ready { built, .. } | State::Settling { built, .. } => Some(built),
        }
    }

    fn is_large(&self) -> bool {
        self.built().is_some_and(Built::is_large)
    }

    fn step(&mut self, event: Event) -> Option<Effect> {
        match (std::mem::take(self), event) {
            (State::Empty, Event::Poll { wanted: true, wall, .. }) => {
                *self = State::Building { shown: None, used: wall };
                Some(Effect::Build)
            }
            (State::Ready { built, at, .. }, Event::Poll { version, now, wall, wanted: true, .. }) if built.version != version => {
                if now >= at + SETTLE {
                    *self = State::Building { shown: Some(built), used: wall };
                    Some(Effect::Build)
                } else {
                    let due = at + SETTLE;
                    *self = State::Settling { built, due, used: wall };
                    Some(Effect::WakeAt(due))
                }
            }
            (State::Settling { built, due, .. }, Event::Poll { now, wall, wanted: true, .. }) if now >= due => {
                *self = State::Building { shown: Some(built), used: wall };
                Some(Effect::Build)
            }
            (mut state, Event::Poll { wall, open: true, .. }) => {
                if let State::Building { used, .. } | State::Ready { used, .. } | State::Settling { used, .. } = &mut state {
                    *used = wall;
                }
                *self = state;
                None
            }
            (old @ (State::Building { used, .. } | State::Ready { used, .. } | State::Settling { used, .. }), Event::Poll { wall, open: false, .. })
                if wall.duration_since(used) >= IDLE_POLL =>
            {
                let large = old.is_large();
                retire(old, large);
                Some(Effect::Cancel)
            }
            (State::Building { shown, used }, Event::Landed { built, now }) => {
                *self = State::Ready { built, at: now, used };
                // The index it replaces is freed off the UI thread when large.
                let large = shown.as_ref().is_some_and(Built::is_large);
                retire(shown, large);
                None
            }
            (old, Event::BuiltHere { built, now, wall }) => {
                let used = match &old {
                    State::Empty => wall,
                    State::Building { used, .. } | State::Ready { used, .. } | State::Settling { used, .. } => *used,
                };
                *self = State::Ready { built, at: now, used };
                let large = old.is_large();
                retire(old, large);
                None
            }
            (mut state, Event::Asked { wall }) => {
                if let State::Building { used, .. } | State::Ready { used, .. } | State::Settling { used, .. } = &mut state {
                    *used = wall;
                }
                *self = state;
                None
            }
            (old @ (State::Building { used, .. } | State::Ready { used, .. } | State::Settling { used, .. }), Event::Rest { wall, wanted: false })
                if wall.duration_since(used) >= IDLE =>
            {
                let large = old.is_large();
                retire(old, large);
                Some(Effect::Cancel)
            }
            (state, _) => {
                *self = state;
                None
            }
        }
    }
}

#[derive(Default)]
pub struct SessionSearch {
    state: RefCell<State>,
    worker: Latest<Built>,
    /// The last answer per surface, for the frames that ask again with the same query.
    last: RefCell<Vec<CachedAnswer>>,
    /// Bumped by what changes a label without writing the sessions or projects (a worktree).
    generation: Cell<u64>,
    /// Bumped each time a background index build lands, so cached regions invalidate cleanly.
    landed: Cell<u64>,
}

impl SessionSearch {
    pub fn set_waker(&mut self, waker: Waker) {
        self.worker.set_waker(waker);
    }

    /// What the rows show changed: the next poll (or a small list's next query) builds again.
    pub fn invalidate(&self) {
        self.generation.set(self.generation.get() + 1);
    }

    /// Monotonic stamp of landed background index builds and label invalidations.
    pub fn version(&self) -> (u64, u64) {
        (self.generation.get(), self.landed.get())
    }
}

fn session_version(host: &dyn SwitcherHost) -> Version {
    let (s_id, s_ver) = host.sessions_version();
    let (p_id, p_ver) = host.projects_version();
    (s_id, s_ver, p_id, p_ver, host.session_search().generation.get())
}

/// A surface of this window searches the sessions: the palette (but for commands alone), or
/// Home's search while it has focus or text.
fn is_wanted(host: &dyn SwitcherHost) -> bool {
    let sw = host.switcher();
    let palette = sw.is_open() && sw.mode != SwitcherMode::Commands;
    palette || host.home_search_active()
}

/// A large list's index isn't built yet: a query waits for it (and the surface says so).
pub fn is_building(host: &dyn SwitcherHost) -> bool {
    host.sessions().len() >= EAGER && host.session_search().state.borrow().built().is_none()
}

fn clear_cached_answers(last: &mut Vec<CachedAnswer>) {
    last.clear();
    last.shrink_to_fit();
}

/// Keeps at most one cached answer per surface so switching `Scope::Home { project }` filters
/// does not accumulate stale entries across every project clicked.
fn same_surface(a: &Scope, b: &Scope) -> bool {
    match (a, b) {
        (Scope::Home { .. }, Scope::Home { .. }) => true,
        _ => a == b,
    }
}

/// `App::rest`: the index goes when nothing here searches and no window asked it anything
/// for `IDLE`; the next surface that searches builds it again.
pub fn rest(host: &mut dyn SwitcherHost) {
    let event = Event::Rest { wall: Instant::now(), wanted: is_wanted(host) };
    let ss = host.session_search_mut();
    if let Some(Effect::Cancel) = ss.state.get_mut().step(event) {
        ss.worker.cancel();
        clear_cached_answers(ss.last.get_mut());
    }
}

/// The newest `limit` roots, for an empty query while a large list's index builds: one pass
/// over the sessions (about 1 ms at 100,000), kept for the frames after it.
fn recent_sessions(host: &dyn SwitcherHost, archived: bool, limit: usize) -> Vec<(i32, i64, Box<str>)> {
    let mut rows: Vec<(i64, &str)> = host
        .sessions()
        .iter()
        .filter(|s| s.parent.is_none() && s.archived.is_some() == archived && !crate::is_automation(&s.title))
        .map(|s| (host.session_active_ms(s), s.id.as_str()))
        .collect();
    if limit < rows.len() {
        rows.select_nth_unstable_by_key(limit, |r| std::cmp::Reverse(r.0));
        rows.truncate(limit);
    }
    rows.sort_by_key(|r| std::cmp::Reverse(r.0));
    rows.into_iter().map(|(active, id)| (0, active, id.into())).collect()
}

/// The roots as the worker needs them. About 2-3 ms at 100,000 roots, once per build.
fn session_snapshot(host: &dyn SwitcherHost) -> Snapshot {
    let mut labels: HashMap<(&str, &str), (String, u32)> = HashMap::new();
    let mut projects: Vec<Box<str>> = Vec::new();
    let root_count = host.sessions().iter().filter(|s| s.parent.is_none()).count();
    let mut text = String::with_capacity(root_count.saturating_mul(64));
    let mut id_data = String::with_capacity(root_count.saturating_mul(32));
    let mut id_ends = Vec::with_capacity(root_count);
    let mut ends = Vec::with_capacity(root_count);
    let mut rows = Vec::with_capacity(root_count);
    for s in host.sessions().iter().filter(|s| s.parent.is_none()) {
        let (label, project) = labels.entry((&s.project, &s.directory)).or_insert_with(|| {
            let project = host.project_for_session(s).map_or(u32::MAX, |p| match projects.iter().position(|x| x.as_ref() == p.id) {
                Some(i) => i as u32,
                None => {
                    projects.push(p.id.as_str().into());
                    projects.len() as u32 - 1
                }
            });
            (crate::project_label(host, s), project)
        });
        let title = opencode_ui::style::single_line_title(&s.title, opencode_i18n::t!("rune.session.untitled"));
        text.push_str(&title);
        text.push('\0');
        text.push_str(label);
        id_data.push_str(&s.id);
        id_ends.push(id_data.len() as u32);
        ends.push(text.len() as u32);
        rows.push(Row { active_ms: host.session_active_ms(s), archived: s.archived.is_some(), automation: crate::is_automation(&s.title), project: *project });
    }
    Snapshot { version: session_version(host), text, id_data, id_ends, ends, rows, projects }
}

/// Keeps a large list's index up: lands a build, and starts the next when the sessions changed.
pub fn poll(host: &mut dyn SwitcherHost, now: f64, tx: &mut Tx) -> bool {
    let landed = host.session_search_mut().worker.take();
    let changed = landed.is_some();
    if let Some(built) = landed {
        let ss = host.session_search_mut();
        ss.state.get_mut().step(Event::Landed { built, now });
        ss.last.get_mut().clear();
        ss.landed.set(ss.landed.get().wrapping_add(1));
    }
    // After the first frame, only for lists large enough to need it, while a surface searches.
    let open = is_wanted(host);
    let wanted = host.view_runs() > 1 && host.sessions().len() >= EAGER && open;
    let version = session_version(host);
    let effect = host.session_search_mut().state.get_mut().step(Event::Poll { version, now, wall: Instant::now(), wanted, open });
    match effect {
        Some(Effect::Build) => {
            let snapshot = session_snapshot(host);
            // The index is the server's: whichever of its windows turns next lands it.
            let waker = host.peer_waker();
            let ss = host.session_search_mut();
            if let Some(w) = waker {
                ss.worker.set_waker(w);
            }
            ss.worker.request(snapshot, |s| Built::from(s, true));
        }
        Some(Effect::WakeAt(due)) => tx.wake_at(due),
        Some(Effect::Cancel) => {
            let ss = host.session_search_mut();
            ss.worker.cancel();
            clear_cached_answers(ss.last.get_mut());
        }
        None => {}
    }
    changed
}

/// Session ids for `q` in `scope`, with each one's score and recency: from the index as last
/// built (a small list builds it here first).
pub fn find_sessions(host: &dyn SwitcherHost, scope: Scope, q: &str, limit: usize) -> Vec<(i32, i64, Box<str>)> {
    let ss = host.session_search();
    let version = session_version(host);
    let stale = ss.state.borrow().built().is_none_or(|b| b.version != version);
    if stale && host.sessions().len() < EAGER {
        let built = Built::from(session_snapshot(host), false);
        ss.state.borrow_mut().step(Event::BuiltHere { built, now: host.clock(), wall: Instant::now() });
        ss.last.borrow_mut().clear();
    }
    ss.state.borrow_mut().step(Event::Asked { wall: Instant::now() });
    if let Some((_, _, hits)) = ss.last.borrow().iter().find(|(s, query, _)| *s == scope && query == q) {
        return hits.clone();
    }
    let hits = match (ss.state.borrow().built(), &scope) {
        (Some(b), _) => b.query(&scope, q, limit),
        (None, Scope::Palette { archived }) if q.trim().is_empty() => recent_sessions(host, *archived, limit),
        (None, Scope::CommandTitles | Scope::Sessions) if q.trim().is_empty() => recent_sessions(host, false, limit),
        (None, _) => Vec::new(),
    };
    let mut last = ss.last.borrow_mut();
    last.retain(|(s, _, _)| !same_surface(s, &scope));
    last.push((scope, q.to_owned(), hits.clone()));
    hits
}

/// `id`'s session as it is now, if it is still a root.
pub fn search_session<'a>(host: &'a dyn SwitcherHost, id: &str) -> Option<&'a SessionInfo> {
    host.session(id).filter(|s| s.parent.is_none())
}
