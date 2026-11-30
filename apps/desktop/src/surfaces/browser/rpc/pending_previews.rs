//! Explicit state machine for non-HTML `browser.tabs.open({ path })` file previews.
//!
//! Matches official `packages/gui-plugins/src/browser/model.ts` (`entry.previews`, lines 40-41,
//! 307-310, 428-440), `packages/gui-plugins/src/file/renderer.tsx:666-672` (`files.sync(...,
//! { force: true })` + `layout.open(..., { background: true })`), and
//! `packages/app/src/runtime/plugin/host-apis.tsx:793-806`:
//! - When the target session is on screen with a known workspace directory, opens the file tab in
//!   the Files panel immediately without stealing keyboard focus or switching narrow-screen view.
//! - When another session is on screen (or the session directory is not yet populated), queues
//!   distinct workspace-relative paths on the session attachment and flushes them as soon as the
//!   user returns to that session.

use std::collections::VecDeque;

use browser_pane::policy::local_file_path;
use browser_pane::policy::preview::{preview_path_valid, relative_to_root, root_is_windows};
use opencode_kit::browser_rpc::{Outcome, failure_code};
use rune::Tx;
use serde_json::json;

use super::session::SessionAttachment;
use crate::{App, Route};

/// Upper bound on queued off-screen file previews per session attachment.
const MAX_PENDING_PREVIEWS: usize = 64;

const REFUSED_MSG: &str = "The workspace file is outside this session's workspace or cannot be read.";

/// Non-HTML agent previews waiting for their session to come on screen.
#[derive(Default)]
pub(super) enum PendingPreviews {
    #[default]
    Empty,
    /// Non-empty FIFO queue of distinct workspace-relative paths.
    Queued(VecDeque<String>),
}

/// Inputs driving [`PendingPreviews`].
pub(super) enum PreviewEvent {
    /// Agent called `browser.tabs.open({ path })` for a validated non-HTML workspace file.
    Requested { path: String, on_screen: bool },
    /// The attachment's session is on screen with a known workspace directory.
    SessionReady,
    /// The session moved to a new directory or its attachment was disposed.
    Reset,
}

/// Effects returned by [`PendingPreviews::step`] for the caller to run.
pub(super) enum PreviewEffect {
    None,
    Open(Vec<String>),
}

impl PendingPreviews {
    pub(super) fn has_queued(&self) -> bool {
        matches!(self, Self::Queued(_))
    }

    pub(super) fn step(&mut self, event: PreviewEvent) -> PreviewEffect {
        match event {
            PreviewEvent::Requested { path, on_screen: true } => {
                let mut paths = match std::mem::take(self) {
                    Self::Empty => Vec::with_capacity(1),
                    Self::Queued(q) => q.into_iter().filter(|p| p != &path).collect(),
                };
                paths.push(path);
                PreviewEffect::Open(paths)
            }
            PreviewEvent::Requested { path, on_screen: false } => {
                match self {
                    Self::Empty => {
                        let mut q = VecDeque::with_capacity(1);
                        q.push_back(path);
                        *self = Self::Queued(q);
                    }
                    Self::Queued(q) => {
                        if !q.iter().any(|p| p == &path) {
                            if q.len() >= MAX_PENDING_PREVIEWS {
                                q.pop_front();
                            }
                            q.push_back(path);
                        }
                    }
                }
                PreviewEffect::None
            }
            PreviewEvent::SessionReady => match std::mem::take(self) {
                Self::Empty => PreviewEffect::None,
                Self::Queued(q) => PreviewEffect::Open(q.into_iter().collect()),
            },
            PreviewEvent::Reset => {
                *self = Self::Empty;
                PreviewEffect::None
            }
        }
    }
}

/// Whether `att`'s session is currently routed on screen on its own server with its workspace
/// directory populated (official `packages/gui-plugins/src/browser/model.ts:308, 433`).
pub(super) fn is_on_screen_ready(app: &App, att: &SessionAttachment) -> bool {
    matches!(&*app.route, Route::Session { server, id } if *server == att.server_key && id == &att.session_id)
        && app
            .session(&att.session_id)
            .is_some_and(|info| !info.directory.is_empty())
}

/// Normalizes and validates a non-HTML `preview` path against `att`'s session directory.
fn resolve_file_preview_path(att: &SessionAttachment, app: &App, raw_path: &str) -> Result<String, &'static str> {
    let dir = app
        .session(&att.session_id)
        .map(|info| info.directory.as_str())
        .filter(|d| !d.is_empty())
        .unwrap_or(&att.location.directory);
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || browser_policy::is_raw_unc_href(trimmed) {
        return Err(REFUSED_MSG);
    }
    if trimmed.get(..5).is_some_and(|s| s.eq_ignore_ascii_case("file:")) {
        let local = local_file_path(trimmed).ok_or(REFUSED_MSG)?;
        return relative_to_root(&local, dir).ok_or(REFUSED_MSG);
    }
    if opencode_kit::path::is_absolute(trimmed) {
        let norm = trimmed.replace('\\', "/");
        return relative_to_root(&norm, dir).ok_or(REFUSED_MSG);
    }
    let fwd = raw_path.replace('\\', "/");
    let mut rel = fwd.as_str();
    while let Some(rest) = rel.strip_prefix("./") {
        rel = rest;
    }
    let win_rules = if dir.is_empty() { cfg!(windows) } else { root_is_windows(dir) };
    if rel.starts_with('/') || !preview_path_valid(rel, win_rules) {
        return Err(REFUSED_MSG);
    }
    Ok(rel.to_owned())
}

/// Handles a non-HTML `preview` RPC command: opens immediately when on screen, otherwise queues
/// until the user returns to `att`'s session.
pub(super) fn request(att: &mut SessionAttachment, app: &mut App, raw_path: &str, tx: &mut Tx) -> Outcome {
    let rel = match resolve_file_preview_path(att, app, raw_path) {
        Ok(rel) => rel,
        Err(msg) => return Outcome::fail(failure_code::PREVIEW_UNAVAILABLE, msg),
    };
    let on_screen = is_on_screen_ready(app, att);
    let effect = att
        .pending_previews
        .step(PreviewEvent::Requested { path: rel.clone(), on_screen });
    apply_effect(app, &att.session_id, effect, tx);
    Outcome::ok(json!({ "path": rel }), Vec::new())
}

/// Flushes any queued non-HTML previews once `att`'s session is routed on screen and ready.
pub(super) fn flush(att: &mut SessionAttachment, app: &mut App, tx: &mut Tx) -> bool {
    if !att.pending_previews.has_queued() || !is_on_screen_ready(app, att) {
        return false;
    }
    let effect = att.pending_previews.step(PreviewEvent::SessionReady);
    apply_effect(app, &att.session_id, effect, tx)
}

fn apply_effect(app: &mut App, sid: &str, effect: PreviewEffect, tx: &mut Tx) -> bool {
    match effect {
        PreviewEffect::None => false,
        PreviewEffect::Open(paths) => {
            for path in paths {
                open_preview_file(app, sid, &path, tx);
            }
            true
        }
    }
}

/// Opens `path` in the Files panel with `background: true` semantics (keeping keyboard focus and
/// narrow-screen view) and refreshes any already-loaded copy so agent edits are never stale.
fn open_preview_file(app: &mut App, sid: &str, path: &str, tx: &mut Tx) {
    let (force_refresh, has_video) = {
        let pane = app.kernel.slots.get_mut(&crate::files::FILES);
        if let Some(ws) = pane.sessions.get_mut(sid) {
            let has_video = ws.videos.contains_key(path);
            let refresh = ws.docs.get(path).is_some_and(|d| {
                d.content().has_content() || d.content().is_loading()
            });
            if ws.docs.get(path).is_some_and(|d| {
                matches!(
                    d.content(),
                    opencode_code_view::Content::Missing | opencode_code_view::Content::Failed { .. }
                )
            }) {
                ws.invalidate_document(path);
            }
            (refresh, has_video)
        } else {
            (false, false)
        }
    };
    app.keeping_keyboard(|s| {
        s.open_workspace_file_for_session(sid, path, false, None, false, tx);
    });
    if force_refresh && !has_video {
        crate::files::read_file(app, sid, path, true);
    }
}
