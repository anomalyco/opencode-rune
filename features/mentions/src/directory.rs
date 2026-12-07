//! The `/cd` directory list's search (`composer/directory-completion.ts`, Desktop's
//! `searchDirectories` in `composer/model.ts`). It is the mention file search over a literal
//! path: an empty query lists the session's folder, a space stays in the path, and each answer
//! is the row paths as typed (`~/code/`, `../`, `/usr/local/`).
//!
//! The paths come from the server's `/api/fs/list`, listed under the session's folder
//! (`listPickerDirectory`, `workspaces/selection/domain.ts:422-437`).

use opencode_kit::client::Server;
use opencode_kit::servers::fs::{Kind, completion_exact, completion_matches, completion_search};
use rune::machine::Effects;
use rune::Tx;

use crate::search;
use crate::MentionsHost;

/// The rows for `query`: the typed path itself when it names a directory with nothing left to
/// match, then the directories under its parent matched by prefix. `None` when the server
/// couldn't list the folder (the list keeps the last rows meanwhile).
pub fn rows(server: &Server, directory: &str, home: &str, query: &str) -> Option<Vec<String>> {
    let search = completion_search(query, directory, home);
    let listing = server.list_directory(directory, &search.directory)?;
    let mut rows = Vec::new();
    if let Some(exact) = completion_exact(query, &search) {
        rows.push(exact);
    }
    rows.extend(
        listing
            .entries
            .into_iter()
            .filter(|entry| entry.kind == Kind::Directory && completion_matches(&entry.name, &search.query))
            .map(|entry| format!("{}{}/", search.prefix, entry.name)),
    );
    Some(rows)
}

/// The open list's search follows its query (`context.changed`), or closes with it
/// (`context.closed`).
pub fn sync(host: &mut dyn MentionsHost, query: Option<&str>, tx: &mut Tx) {
    let now = tx.clock();
    let live = host.is_live();
    if query.is_none() && matches!(host.mentions().directories, search::Search::Closed) {
        return;
    }
    let effects = {
        let m = host.mentions_mut();
        match query {
            Some(query) => search::step(
                &mut m.directory_seq,
                &mut m.directories,
                search::Event::Changed { query, files: live, sessions: false, literal: true, now },
            ),
            None => search::step(&mut m.directory_seq, &mut m.directories, search::Event::Closed),
        }
    };
    run(host, effects, tx);
}

fn run(host: &mut dyn MentionsHost, effects: impl IntoIterator<Item = search::Effect>, tx: &mut Tx) {
    let Some(server) = host.live_server() else {
        for effect in effects {
            if let search::Effect::WakeAt(due) = effect {
                tx.wake_at(due);
            }
        }
        return;
    };
    let directory = host.active_directory();
    let home = host.directory_home(&directory);
    for effect in effects {
        match effect {
            search::Effect::WakeAt(due) => tx.wake_at(due),
            search::Effect::SearchFiles { attempt, query } => {
                let (server, directory, home) = (server.clone(), directory.clone(), home.clone());
                host.mentions_mut().directory_fetch.request(query, move |query| {
                    (attempt, rows(&server, &directory, &home, &query))
                });
            }
            // A directory list never searches sessions.
            search::Effect::SearchSessions { .. } => {}
        }
    }
}

/// Takes in what the directory search answered and the timers that came due; whether anything
/// changed. The open list's rows land with this frame, without fading in or sliding.
pub fn poll(host: &mut dyn MentionsHost, tx: &mut Tx) -> bool {
    let now = tx.clock();
    let (fetched, due) = {
        let m = host.mentions();
        (m.directory_fetch.take(), m.directories.next_due().is_some_and(|due| now + 1e-9 >= due))
    };
    if fetched.is_none() && !due {
        return false;
    }
    let (changed, effects) = {
        let m = host.mentions_mut();
        let mut changed = false;
        let mut effects = Effects::none();
        if let Some((attempt, paths)) = fetched {
            let before = m.directories.clone();
            effects.extend(search::step(&mut m.directory_seq, &mut m.directories, search::Event::Files { attempt, paths }));
            changed |= m.directories != before;
        }
        if m.directories.next_due().is_some_and(|due| now + 1e-9 >= due) {
            let before = m.directories.clone();
            effects.extend(search::step(&mut m.directory_seq, &mut m.directories, search::Event::Due { now }));
            changed |= m.directories != before;
        }
        (changed, effects)
    };
    run(host, effects, tx);
    if changed {
        tx.instant();
        host.refresh_suggestions(tx);
    }
    changed
}

/// The rows to list: this query's, or the last one's while the next search runs.
pub fn paths(host: &dyn MentionsHost) -> Vec<String> {
    host.mentions().directories.files().to_vec()
}

/// Whether the listed rows answer an earlier query, so the keys can't highlight or pick them.
pub fn stale(host: &dyn MentionsHost, query: &str) -> bool {
    host.mentions().directories.files_stale(query)
}

/// Closes the directory search and its timers.
pub fn close(host: &mut dyn MentionsHost) {
    if matches!(host.mentions().directories, search::Search::Closed) {
        return;
    }
    let m = host.mentions_mut();
    search::step(&mut m.directory_seq, &mut m.directories, search::Event::Closed);
}
