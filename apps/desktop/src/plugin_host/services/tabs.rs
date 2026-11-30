//! The `Tabs` Luau service (contract 1.14): lists, opens, focuses, closes, and reorders window
//! tabs across all connected servers, matching official Desktop's `ctx.tabs`.

use std::hash::{Hash, Hasher};
use std::rc::Rc;

use mlua::{FromLua, Lua, Table, Value};
use opencode_kit::servers::ServerKey;
use opencode_plugin_spec as spec;
use rune::Tx;
use rune_luau::Data;

use super::session::{resolve_server_key, server_id};
use super::{lazy_signals, method, record, snapshot, with_app};
use crate::plugin_host::cx::{self, Dep, Request};
use crate::plugin_host::vm::Vmx;
use crate::tabs::{Tab, TabKind};
use crate::{App, Route};

pub fn build(lua: &Lua, vmx: &Rc<Vmx>, t: &Table) -> mlua::Result<()> {
    method(lua, t, "List", |lua, ()| {
        cx::read(Dep::Tabs);
        with_app("Tabs:List", |app| {
            let ver = tabs_version(app);
            snapshot(lua, "tabs", ver, || {
                let active_tab = app.current_tab();
                let active_server = crate::servers::runtime::active(app);
                let out = lua.create_table_with_capacity(app.tabs.len(), 0)?;
                for tab in app.tabs.iter() {
                    let uid = tab.uid();
                    let (title, directory) = tab_meta(app, active_server, tab);
                    let display_title = crate::tabs::tab_title(title);
                    let kind = match tab.kind {
                        TabKind::Session => "session",
                        TabKind::Draft => "draft",
                    };
                    let active = active_tab.as_deref() == Some(uid.as_str());
                    out.raw_push(record(lua, 7, |e| {
                        e.str(c"id", &uid);
                        e.str(c"kind", kind);
                        e.str(c"title", &display_title);
                        e.str(c"server", &server_id(&tab.server));
                        e.str(c"directory", directory);
                        e.opt_str(c"sessionId", (!tab.is_draft()).then_some(tab.id.as_str()));
                        e.bool(c"active", active);
                    })?)?;
                }
                Ok(Value::Table(out))
            })
        })
    })?;
    let p = vmx.half.id.clone();
    method(lua, t, "Open", move |lua, spec_val: Value| {
        let s: spec::TabOpenSpec = if spec_val.is_nil() {
            Default::default()
        } else {
            Data::from_lua(spec_val, lua)?
                .decode()
                .map_err(|e| mlua::Error::runtime(format!("TabOpenSpec: {e}")))?
        };
        let result = with_app("Tabs:Open", |app| {
            let active = crate::servers::runtime::active(app);
            let server_key = match s.server.as_deref() {
                Some(key) if !key.is_empty() => {
                    let resolved = resolve_server_key(key);
                    let known = resolved == *active
                        || crate::servers::runtime::listed().iter().any(|l| l.key == resolved);
                    if !known {
                        return Ok(None);
                    }
                    resolved
                }
                _ => active.clone(),
            };
            let focus = s.focus.unwrap_or(true);
            if let Some(sid) = s.session_id.filter(|id| !id.is_empty()) {
                let root = if server_key == *active {
                    app.root_of(&sid).to_owned()
                } else {
                    sid.clone()
                };
                let uid = crate::tabs::session_uid(&server_key, &root);
                Ok(Some((
                    uid,
                    Request::OpenTab {
                        server: server_key,
                        session_id: Some(sid),
                        draft_id: None,
                        directory: s.directory,
                        focus,
                    },
                )))
            } else {
                let draft_id = crate::tabs::draft_id();
                Ok(Some((
                    draft_id.clone(),
                    Request::OpenTab {
                        server: server_key,
                        session_id: None,
                        draft_id: Some(draft_id),
                        directory: s.directory,
                        focus,
                    },
                )))
            }
        })?;
        match result {
            Some((uid, req)) => {
                cx::ask(&p, req);
                Ok(Some(uid))
            }
            None => Ok(None),
        }
    })?;
    let p = vmx.half.id.clone();
    method(lua, t, "Focus", move |_, tab_id: String| {
        cx::ask(&p, Request::FocusTab(tab_id));
        Ok(())
    })?;
    let p = vmx.half.id.clone();
    method(lua, t, "Close", move |_, tab_id: String| {
        cx::ask(&p, Request::CloseTab(tab_id));
        Ok(())
    })?;
    let p = vmx.half.id.clone();
    method(lua, t, "Move", move |_, (tab_id, index): (String, i64)| {
        cx::ask(&p, Request::MoveTab { tab_id, index });
        Ok(())
    })?;
    lazy_signals(lua, vmx, t, "Tabs", &["Changed"])
}

fn tab_meta<'a>(app: &'a App, active_server: &ServerKey, tab: &'a Tab) -> (&'a str, &'a str) {
    if !tab.is_draft()
        && tab.server == *active_server
        && let Some(info) = app.session(&tab.id)
    {
        return (&info.title, &info.directory);
    }
    (&tab.title, &tab.directory)
}

/// Version hash of this window's tabs list, order, metadata, and active tab (`Dep::Tabs`, `Tabs.Changed`).
pub fn tabs_version(app: &App) -> u64 {
    let mut h = std::hash::DefaultHasher::new();
    let active_server = crate::servers::runtime::active(app);
    app.current_tab().hash(&mut h);
    app.tabs.len().hash(&mut h);
    for tab in app.tabs.iter() {
        let (title, dir) = tab_meta(app, active_server, tab);
        (tab.uid(), tab.kind, title, &tab.server, dir).hash(&mut h);
    }
    h.finish()
}

pub(crate) fn apply_open(
    app: &mut App,
    server: ServerKey,
    session_id: Option<String>,
    draft_id: Option<String>,
    directory: Option<String>,
    focus: bool,
    tx: &mut Tx,
) {
    tx.instant();
    if let Some(sid) = session_id {
        if focus {
            app.close_settings();
            crate::servers::runtime::switch(app, &server);
            let root = app.root_of(&sid).to_owned();
            let uid = crate::tabs::session_uid(&server, &root);
            if app.tab(&uid).is_some() && root == sid {
                app.select_tab(&uid, tx);
            } else {
                app.open(&sid, tx);
            }
        } else {
            let active = crate::servers::runtime::active(app).clone();
            if server == active {
                app.open_in_background(&sid);
            } else if app.tab_layout() != crate::layout_state::TabLayout::Inbox
                && !app.tabs.iter().any(|t| t.is(&server, &sid) && !t.is_draft())
            {
                let (title, dir) = crate::servers::runtime::peer(&server)
                    .and_then(|peer| {
                        peer.with_data(|sessions, _, _| {
                            sessions
                                .iter()
                                .find(|s| s.id == sid)
                                .map(|s| (s.title.clone(), s.directory.clone()))
                        })
                    })
                    .flatten()
                    .unwrap_or_else(|| (String::new(), directory.unwrap_or_default()));
                app.tabs.push(Tab::session(sid, title, dir).on(server));
                app.save_tabs();
            }
        }
        return;
    }

    let id = draft_id.unwrap_or_else(crate::tabs::draft_id);
    let dir = directory
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| (*app.default_dir).clone());
    if focus {
        app.close_settings();
        crate::servers::runtime::switch(app, &server);
        if !dir.is_empty() {
            *app.default_dir = dir.clone();
        }
        app.tabs.push(Tab::draft(id.clone(), dir.clone()).on(server));
        *app.route = Route::Draft(id);
        let _ = app.show_draft();
        app.apply_default_destination();
        if let Some(pid) = app.project_at(&dir).map(|p| p.id.clone()) {
            app.touch_project(&pid);
        }
        app.composer.focused = app.fixture_run.stage.is_none() && !session_view::style::touch_controls();
        app.save_tabs();
        tx.settle();
    } else {
        app.tabs.push(Tab::draft(id, dir).on(server));
        app.save_tabs();
    }
}

pub(crate) fn apply_focus(app: &mut App, tab_id: &str, tx: &mut Tx) {
    if app.tab_at(tab_id).is_some() {
        app.select_tab(tab_id, tx);
    }
}

pub(crate) fn apply_close(app: &mut App, tab_id: &str, tx: &mut Tx) {
    app.close_tab(tab_id, tx);
}

pub(crate) fn apply_move(app: &mut App, tab_id: &str, index: i64, tx: &mut Tx) {
    let Some(from) = app.tab_at(tab_id) else {
        return;
    };
    if app.tabs.is_empty() {
        return;
    }
    let to = (index.max(1) as usize - 1).min(app.tabs.len() - 1);
    if from != to {
        tx.instant();
        app.move_tab(from, to);
    }
}
