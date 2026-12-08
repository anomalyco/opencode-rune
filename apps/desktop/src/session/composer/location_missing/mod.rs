//! "Session location unavailable": the card that stands in for the composer while the open
//! session's folder is gone, as a removed worktree leaves it
//! (`packages/app/src/session/composer/location-missing.tsx`, `region.tsx`). The person picks
//! where the session goes on: another worktree of its project (or a new one), or any directory.
//! Nothing is written into a folder they didn't choose.
//!
//! Three parts: whether the folder is gone ([`sync`], the server's answer, asked off this thread),
//! the card's own steps ([`card`]), and what it draws ([`view`]). A question or a permission
//! stands in front of it, as it does of the composer (`session-composer-region.tsx`).
//!
//! Beyond Desktop, where a subagent's page has no composer and so never shows the card: this
//! app's subagent pages take replies, so theirs gives way to the card too.

mod card;
pub(crate) mod faces;
mod sync;
mod view;

use std::time::Duration;

use opencode_i18n::t;
use opencode_kernel::{Feature, KernelBuilder, Slot};
use opencode_kit::wire_error::{WireError, WireKind};
use rune::machine::{Attempt, Effects};
use rune::Tx;
use serde_json::{Value, json};

use crate::jobs::Apply;
use crate::projects::ProjectsHost;
use crate::projects::remote_picker::{OnCancel, OnPick};
use crate::{App, Route};

pub(crate) use view::panel;

pub(crate) static LOCATION_MISSING: Slot<LocationMissing> = Slot::new();

/// Desktop's global storage name: every window's, all of it in the boot record, so a launch has
/// it before its first frame with no read of its own.
const GLOBAL: &str = "opencode.global.dat";
const KEY: &str = "rune.location.missing";
/// The folders kept; the oldest goes first.
const KNOWN_MAX: usize = 32;

/// The buttons' keys: Choose worktree, and Choose directory, which takes focus back; the compact
/// faces' Move to (the project's checkout) and Cancel.
const WORKTREE: &str = "session-location-worktree";
const CHOOSE: &str = "session-location-choose";
const ROOT: &str = "session-location-root";
const CANCEL: &str = "session-location-cancel";

/// What the card is for (`region.tsx`'s `missing`): a new one starts its steps over.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Subject {
    pub session: String,
    pub directory: String,
    /// The session's project, once this window knows it.
    pub project: Option<String>,
}

#[derive(Default)]
pub struct LocationMissing {
    /// Folders their servers last said don't exist, oldest first, kept for the next launch.
    known: Vec<sync::Location>,
    /// The open session's folder and where asking about it stands; none off a session's page.
    sync: Option<sync::Check>,
    /// Whether the server's stream was up when the folder was last looked at (`connected`).
    connected: bool,
    /// The card's steps while it shows, and what it shows for.
    card: Option<(Subject, card::Card)>,
}

/// The open session and its folder: its info's, or what its tab saved while its server hasn't
/// listed it (a launch). None for a session still starting: its worktree may not be made yet.
fn folder(s: &App) -> Option<(&str, &str, &str)> {
    let Route::Session { id, server } = &*s.route else { return None };
    if s.queue.starts.has(id) {
        return None;
    }
    let directory = match s.session(id) {
        Some(info) => info.directory.as_str(),
        None => s.tabs.iter().find(|t| t.id == *id && t.kind == crate::tabs::TabKind::Session).map(|t| t.directory.as_str())?,
    };
    (!directory.is_empty()).then_some((id.as_str(), server.as_str(), directory))
}

/// The session whose folder the server says is gone, with that folder: the open one, unless a
/// question or permission stands in the composer's place.
fn gone(s: &App) -> Option<(&str, &str)> {
    let (id, server, directory) = folder(s)?;
    let check = s.kernel.slots.get(&LOCATION_MISSING).sync.as_ref()?;
    let here = check.location.server == server && check.location.directory == directory;
    (here && check.missing(&check.location) && !s.dock_shown()).then_some((id, directory))
}

/// Whether the card stands in the composer's place (`region.tsx`: `missing()`).
pub(crate) fn replaces_composer(s: &App) -> bool {
    gone(s).is_some()
}

fn subject(s: &App) -> Option<Subject> {
    let (id, directory) = gone(s)?;
    let project = s.session(id).map(|i| i.project.clone()).filter(|p| !p.is_empty()).or_else(|| s.project_at(directory).map(|p| p.id.clone()));
    Some(Subject { session: id.to_owned(), directory: directory.to_owned(), project })
}

/// Whether the server's event stream is up (`connection.status() === "connected"`).
fn connected(s: &App, server: &str) -> bool {
    use opencode_kit::servers::link::Link;
    s.live() && matches!(crate::reconnect::link_of(s, server), Link::Online | Link::Suspect { .. })
}

/// The page's folder or the stream changed (`location.tsx`'s effect on `ref()` and `connected()`).
fn retarget(s: &mut App, connected: Option<bool>) -> Effects<sync::Effect> {
    let now = *s.clock;
    let st = s.kernel.slots.get(&LOCATION_MISSING);
    let target = folder(s).map(|(_, server, directory)| (server, directory, connected.unwrap_or_else(|| self::connected(s, server))));
    let same = match (&st.sync, target) {
        (None, None) => true,
        (Some(y), Some((server, directory, up))) => y.location.server == server && y.location.directory == directory && st.connected == up,
        _ => false,
    };
    if same {
        return Effects::none();
    }
    let target = target.map(|(server, directory, up)| (sync::Location { server: server.to_owned(), directory: directory.to_owned() }, up));
    let st = s.kernel.slots.get_mut(&LOCATION_MISSING);
    let Some((location, up)) = target else {
        st.sync = None;
        return Effects::none();
    };
    let known_missing = st.known.contains(&location);
    st.connected = up;
    let check = st.sync.get_or_insert_with(|| sync::Check::new(location.clone(), known_missing));
    sync::step(check, sync::Event::Target { location, connected: up, known_missing, now })
}

/// Before a launch's first frame: the folders known gone, and the saved page's among them shows
/// its card at once. Its server is asked when its stream opens (`poll`).
pub(crate) fn restore(s: &mut App) {
    if !s.persists() {
        return;
    }
    let known: Vec<sync::Location> = crate::storage::json(GLOBAL, KEY)
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|v| Some(sync::Location { server: v["server"].as_str()?.to_owned(), directory: v["directory"].as_str()?.to_owned() }))
        .collect();
    if known.is_empty() {
        return;
    }
    s.kernel.slots.get_mut(&LOCATION_MISSING).known = known;
    // Not connected yet, so nothing is asked.
    let _ = retarget(s, Some(false));
    if mount(s) == Some(true) {
        s.composer.focused = false;
    }
}

/// Whether the window is checked out on the page's server, the only one that can say whether the
/// page's folder exists. A turn runs there except while another server's events and replies are
/// taken (`servers::runtime::with_server`), when `s.source` is that other server.
fn on_page_server(s: &App) -> bool {
    folder(s).is_some_and(|(_, server, _)| server == crate::servers::runtime::active(s).as_str())
}

/// The stream came back (`Incoming::Reconnected`): the folder is asked about again, the card
/// staying meanwhile. Told as the stream dropping and returning, which one poll may miss.
///
/// Every listed server's stream reports back here, each while the window is checked out on it.
/// Only the page's own server is asked: another one would answer about its own disk (a remote
/// server has no such folder of this computer), and its `LocationNotFoundError` would show the
/// card over a folder that is there and be kept for the next launch.
pub(crate) fn reconnected(s: &mut App, tx: &mut Tx) {
    if !on_page_server(s) {
        return;
    }
    let _ = retarget(s, Some(false));
    let effects = retarget(s, None);
    run_sync(s, effects, tx);
}

fn wake(s: &App, at: f64, tx: &mut Tx) {
    tx.wake_after(Duration::from_secs_f64((at - *s.clock).max(0.0)));
}

enum Answer {
    Found,
    Missing,
    Failed,
}

fn run_sync(s: &mut App, effects: Effects<sync::Effect>, tx: &mut Tx) {
    for effect in effects {
        match effect {
            sync::Effect::WakeAt(at) => wake(s, at, tx),
            // Off this thread: the server looks at its disk, which a dead network drive can hold.
            sync::Effect::Ask { attempt, location } => s.job(move |srv| {
                // `LOCATION_SYNC_TIMEOUT = 30_000` (`packages/app/src/session/composer/location-missing-machine.ts`).
                let answer = match srv.get_within(
                    &format!("/api/location?location%5Bdirectory%5D={}", crate::switcher::encode(&location.directory)),
                    Duration::from_secs(30),
                ) {
                    Ok(_) => Answer::Found,
                    Err(WireError { kind: WireKind::Status { tag: Some(tag), .. }, .. }) if tag == "LocationNotFoundError" => Answer::Missing,
                    Err(_) => Answer::Failed,
                };
                Box::new(move |s: &mut App, tx: &mut Tx| answered(s, attempt, answer, tx)) as Apply
            }),
        }
    }
}

fn answered(s: &mut App, attempt: Attempt, answer: Answer, tx: &mut Tx) {
    let now = *s.clock;
    let event = match answer {
        Answer::Found => sync::Event::Found { attempt },
        Answer::Missing => sync::Event::Missing { attempt },
        Answer::Failed => sync::Event::Failed { attempt, now },
    };
    step_sync(s, event, tx);
}

/// Feeds the folder's check `event`, runs what it asks for, and keeps what it learned.
fn step_sync(s: &mut App, event: sync::Event, tx: &mut Tx) -> bool {
    let Some(before) = s.kernel.slots.get(&LOCATION_MISSING).sync.as_ref().map(|y| y.state) else { return false };
    let st = s.kernel.slots.get_mut(&LOCATION_MISSING);
    let Some(check) = st.sync.as_mut() else { return false };
    let effects = sync::step(check, event);
    let (state, location) = (check.state, check.location.clone());
    if state == before {
        return false;
    }
    let listed = st.known.iter().position(|l| *l == location);
    let changed = match (state, listed) {
        (sync::State::Missing, None) => {
            st.known.push(location);
            let over = st.known.len().saturating_sub(KNOWN_MAX);
            st.known.drain(..over);
            true
        }
        (sync::State::Synced, Some(at)) => {
            st.known.remove(at);
            true
        }
        _ => false,
    };
    if changed && s.persists() {
        let known: Vec<Value> = s.kernel.slots.get(&LOCATION_MISSING).known.iter().map(|l| json!({ "server": l.server, "directory": l.directory })).collect();
        crate::storage::set_json(GLOBAL, KEY, &Value::Array(known));
    }
    tx.instant();
    run_sync(s, effects, tx);
    true
}

/// The card's steps start when it takes the composer's place and end when it leaves (the
/// component mounting and unmounting). Whether it came (`true`) or went, when either.
fn mount(s: &mut App) -> Option<bool> {
    let subject = subject(s);
    let st = s.kernel.slots.get(&LOCATION_MISSING);
    if st.card.as_ref().map(|(k, _)| k) == subject.as_ref() {
        return None;
    }
    let st = s.kernel.slots.get_mut(&LOCATION_MISSING);
    st.card = subject.map(|subject| (subject, card::Card::default()));
    Some(st.card.is_some())
}

/// Each tick: the page's folder (asked about when it changes or its server's stream comes up),
/// the timers, and the card coming and going.
fn poll(s: &mut App, _now: f64, tx: &mut Tx) -> bool {
    let effects = retarget(s, None);
    let mut changed = !effects.is_empty();
    run_sync(s, effects, tx);
    let now = *s.clock;
    if s.kernel.slots.get(&LOCATION_MISSING).sync.as_ref().is_some_and(|y| y.due(now)) {
        changed |= step_sync(s, sync::Event::Tick { now }, tx);
    }
    let shown = s.kernel.slots.get(&LOCATION_MISSING).card.as_ref().map(|(subject, _)| subject.session.clone());
    if let Some(came) = mount(s) {
        tx.instant();
        if came {
            // No composer under the card takes keys: the focus it had goes with it, to nothing
            // (Desktop unmounts the composer), not to the control before it.
            if s.composer.focused || tx.focused() == Some("prompt") {
                tx.blur();
            }
            s.composer.focused = false;
        } else if shown.as_deref() == s.active_session_id() && s.has_composer() && !dialog_open(s) && crate::auto_focus_composer(tx) {
            // The session moved, or its folder is back: its composer takes the keys, as a page
            // that opens does. Another page opened instead keeps its own focus.
            s.composer.focused = true;
        }
        changed = true;
    }
    let Some(card) = s.kernel.slots.get(&LOCATION_MISSING).card.as_ref().map(|(_, c)| c.clone()) else { return changed };
    if card.due(now) {
        changed |= dispatch(s, card::Event::Tick { now }, tx);
    }
    let restores = matches!(card.state, card::State::Idle { restore_focus: true } | card::State::Failed { restore_focus: true, .. });
    if restores && !dialog_open(s) {
        changed |= dispatch(s, card::Event::DialogChanged { open: false }, tx);
    }
    changed
}

/// Whether a dialog is open over the card (`dialog.active`).
fn dialog_open(s: &App) -> bool {
    s.settings_open() || !s.kernel.overlays.is_empty()
}

/// Feeds the card `event` and runs what it asks for. True when it changed.
fn dispatch(s: &mut App, event: card::Event, tx: &mut Tx) -> bool {
    let Some((subject, before)) = s.kernel.slots.get(&LOCATION_MISSING).card.clone() else { return false };
    let mut next = before.clone();
    let effects = card::step(&mut next, event);
    if next == before && effects.is_empty() {
        return false;
    }
    if let Some((_, card)) = s.kernel.slots.get_mut(&LOCATION_MISSING).card.as_mut() {
        *card = next;
    }
    tx.instant();
    for effect in effects {
        match effect {
            card::Effect::WakeAt(at) => wake(s, at, tx),
            card::Effect::FocusChoose => tx.focus(CHOOSE, tx.focus_visible()),
            // Today's card toasts a failure as Desktop does; the compact faces say it on the card.
            card::Effect::ToastMoveFailed { failure } if faces::style(s) == faces::Style::Today => {
                let error = match failure {
                    card::Failure::Said(m) => m,
                    card::Failure::NoReply => t!("rune.location.noReply").to_owned(),
                };
                crate::status_toast::fail(s, t!("session.location.moveFailed"), error);
            }
            card::Effect::ToastMoveFailed { .. } => {}
            card::Effect::CreateWorktree { attempt } => run_create(s, &subject, attempt),
            card::Effect::PickerOpen { attempt } => {
                let server = crate::servers::runtime::active(s).clone();
                let picked: OnPick = std::rc::Rc::new(move |h: &mut dyn ProjectsHost, directory: String, tx: &mut Tx| h.session_location_picked(attempt, Some(directory), tx));
                let cancelled: OnCancel = std::rc::Rc::new(move |h: &mut dyn ProjectsHost, tx: &mut Tx| h.session_location_picked(attempt, None, tx));
                // The server's own folders for a server that isn't this computer's (`useDirectoryPicker`).
                crate::projects::remote_picker::pick_settling(s, &server, t!("session.location.choose").to_owned(), tx, picked, Some(cancelled));
            }
            card::Effect::MoveRun { attempt, directory } => run_move(s, &subject, attempt, directory),
        }
    }
    true
}

/// `move.run`, a new worktree's half: made from the project's saved checkout, since the missing
/// worktree can't resolve its own project. The move into it follows (`WorktreeMade`).
fn run_create(s: &mut App, subject: &Subject, attempt: Attempt) {
    let checkout = subject.project.as_ref().and_then(|id| s.project(id)).map(|p| (p.id.clone(), p.directory.clone()));
    if !s.live() {
        return fail_later(s, attempt);
    }
    s.job(move |srv| {
        let made = match checkout.as_ref() {
            Some((project, from)) => srv.create_worktree(project, from, None),
            // The project hasn't loaded yet, so there is no checkout to make the worktree from.
            None => Err(WireError::new("POST", "/api/worktree", WireKind::Other(t!("common.requestFailed").to_owned()))),
        };
        Box::new(move |s: &mut App, tx: &mut Tx| {
            let event = match made {
                Ok(directory) => {
                    if let Some((project, _)) = &checkout {
                        s.worktree_updated(project);
                    }
                    card::Event::WorktreeMade { attempt, directory, now: *s.clock }
                }
                Err(e) => card::Event::MoveFailed { attempt, failure: failure(e), dialog_open: dialog_open(s) },
            };
            dispatch(s, event, tx);
        }) as Apply
    });
}

/// `move.run`: the session moves (`POST /api/session/:id/move`), and its info is read again so
/// the card gives way even when the server's event lags. The card goes as soon as the session's
/// folder changes here (that event or this read), not when the new folder has been checked.
fn run_move(s: &mut App, subject: &Subject, attempt: Attempt, directory: String) {
    let session = subject.session.clone();
    if !s.live() {
        return fail_later(s, attempt);
    }
    s.job(move |srv| {
        let moved = srv.move_session_within(&session, &directory, Duration::from_secs_f64(card::MOVE_TIMEOUT));
        Box::new(move |s: &mut App, tx: &mut Tx| {
            let event = match moved {
                Ok(()) => {
                    s.fetch_info(&session);
                    card::Event::MoveSucceeded { attempt, now: *s.clock }
                }
                Err(e) => card::Event::MoveFailed { attempt, failure: failure(e), dialog_open: dialog_open(s) },
            };
            dispatch(s, event, tx);
        }) as Apply
    });
}

/// Nothing to ask (a fixture): the move fails as a request would.
fn fail_later(s: &App, attempt: Attempt) {
    let dialog_open = dialog_open(s);
    s.later(Box::new(move |s: &mut App, tx: &mut Tx| {
        let failure = card::Failure::Said(t!("common.requestFailed").to_owned());
        dispatch(s, card::Event::MoveFailed { attempt, failure, dialog_open }, tx);
    }));
}

/// The server's own words when it gave them, else what the client knows. A request that ran out
/// of time may still finish on the server.
fn failure(e: WireError) -> card::Failure {
    match e.kind {
        WireKind::TimedOut => card::Failure::NoReply,
        WireKind::Status { message: Some(m), .. } | WireKind::Other(m) => card::Failure::Said(m),
        _ => card::Failure::Said(e.to_string()),
    }
}

/// Choose directory: the folder picker opens (`choose.requested`).
pub(super) fn choose_directory(s: &mut App, tx: &mut Tx) {
    dispatch(s, card::Event::ChooseRequested, tx);
}

/// `picker.settled`: the folder picked, or none.
pub(crate) fn picker_settled(s: &mut App, attempt: Attempt, directory: Option<String>, tx: &mut Tx) {
    let (dialog_open, now) = (dialog_open(s), *s.clock);
    dispatch(s, card::Event::PickerSettled { attempt, directory, dialog_open, now }, tx);
}

/// The compact faces' Cancel: stop waiting on the running step.
pub(super) fn cancel(s: &mut App, tx: &mut Tx) {
    dispatch(s, card::Event::Cancel, tx);
}

/// The compact faces' Move to: back to the project's own checkout, as the worktree dialog's row
/// for it does.
pub(super) fn move_to(s: &mut App, directory: String, tx: &mut Tx) {
    let now = *s.clock;
    dispatch(s, card::Event::MoveWorktree { directory: Some(directory), now }, tx);
}

/// Choose worktree: the new-session location dialog's worktree step on its own, the session's
/// missing folder left out (`useWorktreeDialog`). Nothing while the project hasn't loaded.
pub(super) fn choose_worktree(s: &mut App, tx: &mut Tx) {
    let Some((subject, card)) = s.kernel.slots.get(&LOCATION_MISSING).card.clone() else { return };
    let Some(project) = subject.project.filter(|id| !card.disabled() && s.project(id).is_some()) else { return };
    crate::project_switcher::open_worktree_dialog(s, &project, subject.directory, tx);
}

/// The dialog's row: New worktree moves the session into a new one; the project's own checkout
/// and a worktree are their folders (`chooseWorktree`'s `onSelect`).
pub(crate) fn worktree_picked(s: &mut App, pick: crate::project_switcher::WorktreePick, tx: &mut Tx) {
    use crate::project_switcher::WorktreePick;
    let directory = match pick {
        WorktreePick::Create => None,
        WorktreePick::Directory(directory) => Some(directory),
    };
    let now = *s.clock;
    dispatch(s, card::Event::MoveWorktree { directory, now }, tx);
}

/// Kernel feature registration for the card.
pub struct LocationMissingFeature;

impl Feature<App> for LocationMissingFeature {
    fn id(&self) -> &'static str {
        "feature.location_missing"
    }

    fn register(&self, builder: &mut KernelBuilder<App>) {
        builder.register_slot(&LOCATION_MISSING);
        builder.schedule(crate::tick::stage::DERIVE_COMPOSER, "location_missing.poll", poll);
    }
}

/// What a scene shows the card doing.
#[derive(Clone, Copy)]
pub(crate) enum Shown {
    Idle,
    /// Moving back to the project's checkout.
    Moving,
    /// The last move got no reply.
    Failed,
}

/// A scene's session with its folder gone, in a Git project with three other worktrees.
pub(crate) fn scene(s: &mut App, shown: Shown) {
    crate::scenes::open_scene(s);
    let Route::Session { id, server } = (*s.route).clone() else { return };
    let Some(info) = s.session(&id).cloned() else { return };
    let (root, name) = s.project_for_session(&info).map(|p| (p.directory.clone(), p.name.clone())).unwrap_or_default();
    let directory = format!("{}/.worktrees/removed-worktree", root.trim_end_matches('/'));
    if let Some(x) = s.sessions.iter_mut().find(|x| x.id == id) {
        x.directory = directory.clone();
    }
    // The project is a Git checkout, so Choose worktree shows.
    let _ = opencode_kit::model::parse_project(&json!({ "id": info.project, "canonical": root, "name": name, "vcs": "git" }));
    let made: Vec<String> = (1..=3).map(|n| format!("{}/.worktrees/feature-{n:02}", root.trim_end_matches('/'))).collect();
    s.worktrees_listed(info.project.clone(), made.clone(), made);
    let st = s.kernel.slots.get_mut(&LOCATION_MISSING);
    st.connected = false;
    st.sync = Some(sync::Check::new(sync::Location { server: server.as_str().to_owned(), directory }, true));
    let _ = mount(s);
    s.composer.focused = false;
    let state = match shown {
        Shown::Idle => card::State::Idle { restore_focus: false },
        Shown::Moving => card::State::Moving { attempt: Attempt(1), source: card::Source::Worktree, target: root, due: f64::MAX },
        Shown::Failed => card::State::Failed { failure: card::Failure::NoReply, restore_focus: false },
    };
    if let Some((_, card)) = s.kernel.slots.get_mut(&LOCATION_MISSING).card.as_mut() {
        card.state = state;
    }
}

rune_register::register!(crate::scenes::SCENE_LIST: crate::scenes::Scene = [
    ("location-missing", |s| scene(s, Shown::Idle)),
    ("location-missing-moving", |s| scene(s, Shown::Moving)),
    ("location-missing-failed", |s| scene(s, Shown::Failed)),
]);
