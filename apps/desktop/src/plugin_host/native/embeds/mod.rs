//! `Embeds` service and `ui.embed` host node: isolated per-plugin live web surfaces
//! (parity with Desktop's `ctx.embeds.View`).
//!
//! Every embed runs in an ephemeral `ContextKind::Private` browser context scoped strictly to
//! its creating plugin (`plugin_id`), with zero access to user cookies, history, extensions, or
//! `file://` URLs. All embeds owned by a plugin are closed automatically on plugin dispose,
//! reload, or window close.

pub mod machine;
mod view;
pub use view::view;

use std::rc::Rc;
#[cfg(not(target_arch = "wasm32"))]
use std::time::Duration;

use mlua::{FromLua, Function, Lua, MultiValue, Table, Value};
#[cfg(not(target_arch = "wasm32"))]
use rune::time::Instant;
use rune::Tx;
use rune_luau::{Completer, Data, Host};

pub use machine::{EMBEDS, EmbedEffect, EmbedEntry, EmbedEvent, EmbedPhase, EmbedTarget};
#[cfg(not(target_arch = "wasm32"))]
use machine::{PendingEmbedCdp, PendingEmbedCdpKind};
use machine::{validate_embed_url, validate_inline_html};
use super::super::cx::{self, Dep, Request};
#[cfg(not(target_arch = "wasm32"))]
use super::super::services::json_to_data;
use super::super::services::{lazy_signals, map, method, with_app};
use super::super::vm::Vmx;
use crate::App;

#[cfg(not(target_arch = "wasm32"))]
const EVAL_TIMEOUT: Duration = Duration::from_secs(10);
const UNAVAILABLE_MSG: &str = "Embedded web surfaces are not available on this build.";

/// Mutation actions queued via `cx::Request::Embed` so handlers in both main and auxiliary
/// windows mutate the owning parent window's `PluginEmbeds` state safely.
pub enum EmbedAction {
    Navigate { id: String, url: String },
    Reload { id: String },
    Back { id: String },
    Forward { id: String },
    Close { id: String },
}

/// Builds the `Embeds` Luau service table for VM `vmx`.
pub fn build(lua: &Lua, vmx: &Rc<Vmx>, t: &Table) -> mlua::Result<()> {
    let plugin = vmx.half.id.clone();
    method(lua, t, "Available", |_, ()| {
        cx::read(Dep::Browser);
        #[cfg(not(target_arch = "wasm32"))]
        {
            with_app("Embeds:Available", |app| Ok(!app.browser_unsupported()))
        }
        #[cfg(target_arch = "wasm32")]
        {
            Ok(false)
        }
    })?;
    let p_nav = plugin.clone();
    method(lua, t, "Navigate", move |_, (id, url): (String, String)| {
        cx::ask(&p_nav, Request::Embed(EmbedAction::Navigate { id, url }));
        Ok(())
    })?;
    let p_reload = plugin.clone();
    method(lua, t, "Reload", move |_, id: String| {
        cx::ask(&p_reload, Request::Embed(EmbedAction::Reload { id }));
        Ok(())
    })?;
    let p_back = plugin.clone();
    method(lua, t, "Back", move |_, id: String| {
        cx::ask(&p_back, Request::Embed(EmbedAction::Back { id }));
        Ok(())
    })?;
    let p_fwd = plugin.clone();
    method(lua, t, "Forward", move |_, id: String| {
        cx::ask(&p_fwd, Request::Embed(EmbedAction::Forward { id }));
        Ok(())
    })?;
    let p_close = plugin.clone();
    method(lua, t, "Close", move |_, id: String| {
        cx::ask(&p_close, Request::Embed(EmbedAction::Close { id }));
        Ok(())
    })?;
    let p_state = plugin.clone();
    method(lua, t, "State", move |lua, id: String| {
        cx::read(Dep::Embed(p_state.clone(), id.clone()));
        let data = with_app("Embeds:State", |app| {
            let embeds = app.kernel.slots.get(&EMBEDS);
            Ok(embeds
                .get_owned(&p_state, &id)
                .map_or_else(|| EmbedPhase::Closed.to_data(), |e| e.phase.to_data()))
        })?;
        mlua::IntoLua::into_lua(data, lua)
    })?;
    let raw_create: Function = vmx.asyncs.raw_get("Embeds.CreateAsync")?;
    let create_fn: Function = opencode_plugin_runtime::chunk::load(
        lua,
        "local raw = ... return function(_self, opts) local r = raw(opts) if type(r) == 'table' and r.error then error(r.error, 0) end return r end",
    )
    .set_name("=Embeds:CreateAsync")
    .call(raw_create)?;
    t.raw_set("CreateAsync", create_fn)?;
    let raw_eval: Function = vmx.asyncs.raw_get("Embeds.EvalAsync")?;
    let eval_fn: Function = opencode_plugin_runtime::chunk::load(
        lua,
        "local raw = ... return function(_self, id, js) local r = raw(id, js) if type(r) == 'table' and r.error then error(r.error, 0) end return if type(r) == 'table' then r.result else nil end",
    )
    .set_name("=Embeds:EvalAsync")
    .call(raw_eval)?;
    t.raw_set("EvalAsync", eval_fn)?;
    lazy_signals(lua, vmx, t, "Embeds", &["Changed"])
}

/// Registers async functions for `Embeds` (`CreateAsync`, `EvalAsync`).
pub fn asyncs(host: &Host<'_>, t: &Table) -> mlua::Result<()> {
    t.raw_set("Embeds.CreateAsync", host.async_function("Embeds:CreateAsync", create_async)?)?;
    t.raw_set("Embeds.EvalAsync", host.async_function("Embeds:EvalAsync", eval_async)?)?;
    Ok(())
}

fn caller_identity(lua: &Lua) -> mlua::Result<(String, Option<u64>)> {
    let vmx = lua
        .app_data_ref::<Rc<Vmx>>()
        .ok_or_else(|| mlua::Error::runtime("the plugin host isn't set up"))?;
    let vm = vmx.vm.get();
    Ok((vmx.half.id.to_string(), (vm != 0).then_some(vm)))
}

fn create_async(lua: &Lua, a: MultiValue, done: Completer) -> mlua::Result<()> {
    let (raw_opts,): (Value,) = mlua::FromLuaMulti::from_lua_multi(a, lua)?;
    let opts: opencode_plugin_spec::EmbedCreateOptions = if raw_opts.is_nil() {
        Default::default()
    } else {
        Data::from_lua(raw_opts, lua)?
            .decode()
            .map_err(|e| mlua::Error::runtime(format!("Embeds:CreateAsync: {e}")))?
    };
    let (plugin_id, vm_id) = caller_identity(lua)?;
    let target = if let Some(html) = opts.html.as_deref() {
        validate_inline_html(html)
    } else if let Some(url) = opts.url.as_deref() {
        validate_embed_url(url)
    } else {
        Ok(EmbedTarget::Url("about:blank".to_owned()))
    };
    let target = match target {
        Ok(t) => t,
        Err(err) => {
            done.complete(map([("error", Data::String(err))]));
            return Ok(());
        }
    };
    let title = opts.title.unwrap_or_default();
    let width = opts.width.unwrap_or(640.0).clamp(1.0, 8192.0) as f32;
    let height = opts.height.unwrap_or(420.0).clamp(1.0, 8192.0) as f32;
    with_app("Embeds:CreateAsync", |app| {
        defer_to_owner(app, move |s: &mut App, tx: &mut Tx| {
            tx.instant();
            let embed_id = create_in_app(s, Rc::from(plugin_id), vm_id, target, title, width, height);
            crate::plugin_host::bump();
            done.complete(Data::String(embed_id));
        });
        Ok(())
    })
}

fn defer_to_owner(app: &App, f: impl FnOnce(&mut App, &mut Tx) + Send + 'static) {
    if let Some(parent) = crate::plugin_host::aux_windows::parent_app(app) {
        parent.update(move |s: &mut App, tx: &mut Tx| f(s, tx));
    } else {
        app.later(Box::new(f));
    }
}

fn create_in_app(
    s: &mut App,
    plugin_id: Rc<str>,
    vm_id: Option<u64>,
    target: EmbedTarget,
    title: String,
    width: f32,
    height: f32,
) -> String {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let embed_id = s.kernel.slots.get_mut(&EMBEDS).alloc_id();
        if s.browser_unsupported() {
            let phase = EmbedPhase::Unavailable {
                url: target.display_url().to_owned(),
                title,
                reason: UNAVAILABLE_MSG.to_owned(),
            };
            s.kernel.slots.get_mut(&EMBEDS).entries.insert(
                embed_id.clone(),
                EmbedEntry { plugin_id, vm_id, phase },
            );
            return embed_id;
        }
        let initial_url = match &target {
            EmbedTarget::Url(u) => u.as_str(),
            EmbedTarget::Html { .. } => "about:blank",
        };
        let plugin_name = s
            .plugins
            .list
            .iter()
            .find(|pl| pl.half.id == plugin_id)
            .map(|pl| pl.manifest.name.as_str())
            .filter(|n| !n.trim().is_empty())
            .unwrap_or(&plugin_id)
            .to_owned();
        let tab_id = if s.use_mock_browser() {
            let id = s.workspace_panes.browser.host.insert_mock_tab(
                initial_url,
                &title,
                browser_pane::EngineStatus::Ready,
            );
            s.workspace_panes.browser.host.set_mock_history(id, false, false);
            id
        } else {
            s.workspace_panes.browser.host.open_tab_with_context(
                initial_url,
                Vec::new(),
                browser_pane::ContextKind::Private,
                false,
                true,
            )
        };
        s.workspace_panes
            .browser
            .host
            .set_tab_driver(tab_id, browser_pane::TabDriver::plugin(&plugin_name));
        let scale = crate::windows::view_scale(s);
        s.workspace_panes.browser.host.embed_resize(tab_id, width, height, scale);
        let phase = if s.use_mock_browser() {
            EmbedPhase::Ready {
                tab_id,
                url: target.display_url().to_owned(),
                title,
                inline_html: target.inline_html().map(str::to_owned),
                can_go_back: false,
                can_go_forward: false,
            }
        } else {
            EmbedPhase::Loading {
                tab_id,
                url: target.display_url().to_owned(),
                title,
                pending_html: target.inline_html().map(str::to_owned),
                html_injected: false,
                can_go_back: false,
                can_go_forward: false,
            }
        };
        let embeds = s.kernel.slots.get_mut(&EMBEDS);
        embeds.tab_to_embed.insert(tab_id, embed_id.clone());
        embeds.entries.insert(embed_id.clone(), EmbedEntry { plugin_id, vm_id, phase });
        s.sync_visible_browser_tabs();
        embed_id
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (width, height);
        let embeds = s.kernel.slots.get_mut(&EMBEDS);
        let embed_id = embeds.alloc_id();
        let phase = EmbedPhase::Unavailable {
            url: target.display_url().to_owned(),
            title,
            reason: UNAVAILABLE_MSG.to_owned(),
        };
        embeds.entries.insert(embed_id.clone(), EmbedEntry { plugin_id, vm_id, phase });
        embed_id
    }
}

fn eval_async(lua: &Lua, a: MultiValue, done: Completer) -> mlua::Result<()> {
    let (embed_id, js): (String, String) = mlua::FromLuaMulti::from_lua_multi(a, lua)?;
    let (plugin_id, _) = caller_identity(lua)?;
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (embed_id, js, plugin_id);
        done.complete(map([("error", Data::String(UNAVAILABLE_MSG.to_owned()))]));
        Ok(())
    }
    #[cfg(not(target_arch = "wasm32"))]
    with_app("Embeds:EvalAsync", |app| {
        defer_to_owner(app, move |s: &mut App, _: &mut Tx| {
            let fail = |msg: String| map([("error", Data::String(msg))]);
            let tab_id = {
                let embeds = s.kernel.slots.get(&EMBEDS);
                match embeds.get_owned(&plugin_id, &embed_id) {
                    Some(entry) => match entry.phase.tab_id() {
                        Some(tid) => tid,
                        None => {
                            return done.complete(fail(format!(
                                "Embed {embed_id} is not backed by an active web surface ({}).",
                                entry.phase.status()
                            )));
                        }
                    },
                    None => {
                        return done.complete(fail(format!(
                            "Embed {embed_id} was not found or belongs to another plugin."
                        )));
                    }
                }
            };
            if !s.workspace_panes.browser.host.has_live_sidecar() {
                return done.complete(fail("Embedded web engine is not running yet.".to_owned()));
            }
            s.workspace_panes.browser.host.freeze_tab(tab_id, false);
            let params = serde_json::json!({
                "expression": js,
                "returnByValue": true,
                "awaitPromise": true,
            });
            match s
                .workspace_panes
                .browser
                .host
                .send_cdp(tab_id, "Runtime.evaluate".to_owned(), params, None)
            {
                Ok(req_id) => {
                    s.kernel.slots.get_mut(&EMBEDS).pending_cdp.insert(
                        req_id,
                        PendingEmbedCdp {
                            embed_id,
                            tab_id,
                            deadline: Instant::now() + EVAL_TIMEOUT,
                            kind: PendingEmbedCdpKind::Eval(done),
                        },
                    );
                }
                Err(err) => done.complete(fail(err)),
            }
        });
        Ok(())
    })
}

/// Applies a queued `EmbedAction` from plugin `plugin` onto `app` (strictly plugin-scoped).
pub fn apply_action(app: &mut App, plugin: &Rc<str>, action: EmbedAction, tx: &mut Tx) {
    let (id, event) = match action {
        EmbedAction::Navigate { id, url } => match validate_embed_url(&url) {
            Ok(target) => (id, EmbedEvent::Navigate(target)),
            Err(error) => (id, EmbedEvent::NavigateRefused { url, error }),
        },
        EmbedAction::Reload { id } => (id, EmbedEvent::Reload),
        EmbedAction::Back { id } => (id, EmbedEvent::Back),
        EmbedAction::Forward { id } => (id, EmbedEvent::Forward),
        EmbedAction::Close { id } => (id, EmbedEvent::Close),
    };
    let effects = {
        let embeds = app.kernel.slots.get_mut(&EMBEDS);
        let Some(entry) = embeds.get_owned_mut(plugin, &id) else {
            return;
        };
        machine::step(&mut entry.phase, event)
    };
    run_effects(app, &id, effects, tx);
}

fn run_effects(app: &mut App, embed_id: &str, effects: Vec<EmbedEffect>, tx: &mut Tx) {
    let mut changed = false;
    for effect in effects {
        match effect {
            EmbedEffect::NavigateTab { tab_id, url } => {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    if app.use_mock_browser() {
                        app.workspace_panes.browser.host.set_mock_page(tab_id, &url, "");
                    } else {
                        app.workspace_panes.browser.host.navigate_with_policy(tab_id, &url, false);
                    }
                }
                #[cfg(target_arch = "wasm32")]
                let _ = (tab_id, url);
            }
            EmbedEffect::InjectHtml { tab_id, html } => {
                #[cfg(not(target_arch = "wasm32"))]
                dispatch_html_injection(app, embed_id, tab_id, &html);
                #[cfg(target_arch = "wasm32")]
                let _ = (embed_id, tab_id, html);
            }
            EmbedEffect::ReloadTab(tab_id) => {
                #[cfg(not(target_arch = "wasm32"))]
                app.workspace_panes.browser.host.reload(tab_id);
                #[cfg(target_arch = "wasm32")]
                let _ = tab_id;
            }
            EmbedEffect::BackTab(tab_id) => {
                #[cfg(not(target_arch = "wasm32"))]
                app.workspace_panes.browser.host.back(tab_id);
                #[cfg(target_arch = "wasm32")]
                let _ = tab_id;
            }
            EmbedEffect::ForwardTab(tab_id) => {
                #[cfg(not(target_arch = "wasm32"))]
                app.workspace_panes.browser.host.forward(tab_id);
                #[cfg(target_arch = "wasm32")]
                let _ = tab_id;
            }
            EmbedEffect::CloseTab(tab_id) => {
                cancel_pending_for_tab(app, tab_id, "Embed closed");
                app.kernel.slots.get_mut(&EMBEDS).tab_to_embed.remove(&tab_id);
                #[cfg(not(target_arch = "wasm32"))]
                {
                    if app.workspace_panes.browser.host.tab(tab_id).is_some() {
                        app.workspace_panes.browser.host.close_tab(tab_id);
                    }
                    app.sync_visible_browser_tabs();
                }
            }
            EmbedEffect::EmitChanged => {
                changed = true;
            }
        }
    }
    if changed {
        tx.instant();
        crate::plugin_host::bump();
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn dispatch_html_injection(app: &mut App, embed_id: &str, tab_id: u64, html: &str) {
    if !app.workspace_panes.browser.host.has_live_sidecar() {
        return;
    }
    let Ok(encoded) = serde_json::to_string(html) else {
        return;
    };
    let expr = format!("document.open();document.write({encoded});document.close();true");
    let params = serde_json::json!({ "expression": expr, "returnByValue": true });
    match app
        .workspace_panes
        .browser
        .host
        .send_cdp(tab_id, "Runtime.evaluate".to_owned(), params, None)
    {
        Ok(req_id) => {
            let embeds = app.kernel.slots.get_mut(&EMBEDS);
            if let Some(entry) = embeds.entries.get_mut(embed_id) {
                let _ = machine::step(&mut entry.phase, EmbedEvent::HtmlInjectionDispatched);
            }
            embeds.pending_cdp.insert(
                req_id,
                PendingEmbedCdp {
                    embed_id: embed_id.to_owned(),
                    tab_id,
                    deadline: Instant::now() + EVAL_TIMEOUT,
                    kind: PendingEmbedCdpKind::HtmlInject,
                },
            );
        }
        Err(err) => {
            let embeds = app.kernel.slots.get_mut(&EMBEDS);
            if let Some(entry) = embeds.entries.get_mut(embed_id) {
                let _ = machine::step(&mut entry.phase, EmbedEvent::HtmlInjectFailed(err));
            }
        }
    }
}

fn cancel_pending_for_tab(app: &mut App, tab_id: u64, reason: &str) {
    let embeds = app.kernel.slots.get_mut(&EMBEDS);
    let ids: Vec<u64> = embeds
        .pending_cdp
        .iter()
        .filter(|(_, p)| p.tab_id == tab_id)
        .map(|(k, _)| *k)
        .collect();
    for req_id in ids {
        if let Some(pending) = embeds.pending_cdp.remove(&req_id)
            && let PendingEmbedCdpKind::Eval(done) = pending.kind
        {
            done.complete(map([("error", Data::String(reason.to_owned()))]));
        }
    }
}

/// Whether `tab_id` is a plugin-owned embed tab (strictly hidden from the `Browser` service).
pub fn is_embed_tab(app: &App, tab_id: u64) -> bool {
    app.kernel.slots.get(&EMBEDS).is_embed_tab(tab_id)
}

/// Live backing tab IDs for open plugin embeds, keeping CEF surfaces visible and unthrottled.
pub fn active_tab_ids(app: &App) -> Vec<u64> {
    app.kernel
        .slots
        .get(&EMBEDS)
        .entries
        .values()
        .filter_map(|e| e.phase.tab_id())
        .collect()
}

/// Handles an engine-initiated tab close for a plugin embed tab. Returns true if `tab_id` was an
/// embed tab so `poll_browser` skips session-tab cleanup.
pub fn on_engine_tab_closed(app: &mut App, tab_id: u64) -> bool {
    let Some(embed_id) = app.kernel.slots.get_mut(&EMBEDS).tab_to_embed.remove(&tab_id) else {
        return false;
    };
    cancel_pending_for_tab(app, tab_id, "Embedded web surface closed");
    if let Some(entry) = app.kernel.slots.get_mut(&EMBEDS).entries.get_mut(&embed_id) {
        let _ = machine::step(&mut entry.phase, EmbedEvent::EngineClosed);
    }
    crate::plugin_host::bump();
    true
}

/// Closes every embed owned by `plugin_id` whose VM differs from `keep_vm` (plugin dispose / reload).
pub fn reap_plugin(app: &mut App, plugin_id: &str, keep_vm: Option<u64>) {
    let to_close: Vec<(String, Option<u64>)> = app
        .kernel
        .slots
        .get(&EMBEDS)
        .entries
        .iter()
        .filter(|(_, e)| &*e.plugin_id == plugin_id && e.vm_id != keep_vm)
        .map(|(id, e)| (id.clone(), e.phase.tab_id()))
        .collect();
    if to_close.is_empty() {
        return;
    }
    for (embed_id, tab_id) in to_close {
        if let Some(tid) = tab_id {
            cancel_pending_for_tab(app, tid, "Plugin unloaded");
            app.kernel.slots.get_mut(&EMBEDS).tab_to_embed.remove(&tid);
            #[cfg(not(target_arch = "wasm32"))]
            if app.workspace_panes.browser.host.tab(tid).is_some() {
                app.workspace_panes.browser.host.close_tab(tid);
            }
        }
        app.kernel.slots.get_mut(&EMBEDS).entries.remove(&embed_id);
    }
    #[cfg(not(target_arch = "wasm32"))]
    app.sync_visible_browser_tabs();
    crate::plugin_host::bump();
}

/// Closes every embed owned by this window (called on window close/quit).
pub fn close_all(app: &mut App) {
    let tabs: Vec<u64> = app.kernel.slots.get(&EMBEDS).tab_to_embed.keys().copied().collect();
    for tid in tabs {
        cancel_pending_for_tab(app, tid, "Window closed");
        #[cfg(not(target_arch = "wasm32"))]
        if app.workspace_panes.browser.host.tab(tid).is_some() {
            app.workspace_panes.browser.host.close_tab(tid);
        }
    }
    let embeds = app.kernel.slots.get_mut(&EMBEDS);
    embeds.entries.clear();
    embeds.tab_to_embed.clear();
    embeds.pending_cdp.clear();
}

/// Polls live embed tab state, inline HTML injection, and pending `EvalAsync` CDP replies.
pub fn poll(app: &mut App, tx: &mut Tx) -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (app, tx);
        false
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        if app.kernel.slots.get(&EMBEDS).entries.is_empty()
            && app.kernel.slots.get(&EMBEDS).pending_cdp.is_empty()
        {
            return false;
        }
        let mut changed = false;
        let now = Instant::now();
        // 1. Sync engine tab snapshots into each embed state machine & detect pending HTML injections.
        let mut to_inject: Vec<(String, u64, String)> = Vec::new();
        let snapshots: Vec<(String, EmbedEvent, Option<(u64, String)>)> = {
            let embeds = app.kernel.slots.get(&EMBEDS);
            let host = &app.workspace_panes.browser.host;
            let sidecar_live = host.has_live_sidecar();
            embeds
                .entries
                .iter()
                .filter_map(|(id, entry)| {
                    let tid = entry.phase.tab_id()?;
                    let tab = host.tab(tid)?;
                    let err = tab.refusal.clone().or_else(|| tab.load_error.clone());
                    let inject = if sidecar_live && tab.engine_confirmed() && !tab.loading {
                        entry.phase.pending_html().map(|(t, html)| (t, html.to_owned()))
                    } else {
                        None
                    };
                    Some((
                        id.clone(),
                        EmbedEvent::EngineSync {
                            url: tab.url.clone(),
                            title: tab.title.clone(),
                            loading: tab.loading,
                            can_go_back: tab.can_go_back,
                            can_go_forward: tab.can_go_forward,
                            error: err,
                        },
                        inject,
                    ))
                })
                .collect()
        };
        for (id, ev, inject) in snapshots {
            if let Some(entry) = app.kernel.slots.get_mut(&EMBEDS).entries.get_mut(&id) {
                let effects = machine::step(&mut entry.phase, ev);
                if effects.iter().any(|e| matches!(e, EmbedEffect::EmitChanged)) {
                    changed = true;
                }
            }
            if let Some((tid, html)) = inject {
                to_inject.push((id, tid, html));
            }
        }
        for (id, tid, html) in to_inject {
            dispatch_html_injection(app, &id, tid, &html);
            changed = true;
        }
        // 2. Drain pending EvalAsync / HtmlInject CDP responses.
        let req_ids: Vec<u64> = app.kernel.slots.get(&EMBEDS).pending_cdp.keys().copied().collect();
        for req_id in req_ids {
            let sidecar_live = app.workspace_panes.browser.host.has_live_sidecar();
            let expired = app
                .kernel
                .slots
                .get(&EMBEDS)
                .pending_cdp
                .get(&req_id)
                .is_some_and(|p| p.deadline <= now);
            let reply = match app.workspace_panes.browser.host.take_cdp_response(req_id) {
                Some(r) => Some(r),
                None if !sidecar_live => Some(Err(serde_json::json!({ "message": "Embedded web engine disconnected." }))),
                None if expired => Some(Err(serde_json::json!({ "message": "Embed script evaluation timed out." }))),
                None => None,
            };
            let Some(reply) = reply else { continue };
            let Some(pending) = app.kernel.slots.get_mut(&EMBEDS).pending_cdp.remove(&req_id) else {
                continue;
            };
            match pending.kind {
                PendingEmbedCdpKind::Eval(done) => {
                    done.complete(decode_eval_reply(reply));
                }
                PendingEmbedCdpKind::HtmlInject => {
                    let ev = match extract_eval_error(&reply) {
                        Some(err) => EmbedEvent::HtmlInjectFailed(err),
                        None => EmbedEvent::HtmlInjected,
                    };
                    if let Some(entry) = app.kernel.slots.get_mut(&EMBEDS).entries.get_mut(&pending.embed_id) {
                        let _ = machine::step(&mut entry.phase, ev);
                    }
                }
            }
            changed = true;
        }
        if let Some(next) = app.kernel.slots.get(&EMBEDS).pending_cdp.values().map(|p| p.deadline).min() {
            tx.wake_after(next.saturating_duration_since(now).max(Duration::from_millis(25)));
        }
        if changed {
            crate::plugin_host::bump();
        }
        changed
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn extract_eval_error(reply: &Result<serde_json::Value, serde_json::Value>) -> Option<String> {
    match reply {
        Err(e) => Some(e["message"].as_str().map(str::to_owned).unwrap_or_else(|| e.to_string())),
        Ok(v) => v.get("exceptionDetails").map(|ex| {
            ex.get("exception")
                .and_then(|o| o.get("description"))
                .and_then(serde_json::Value::as_str)
                .or_else(|| ex.get("text").and_then(serde_json::Value::as_str))
                .unwrap_or("Uncaught JavaScript exception")
                .to_owned()
        }),
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn decode_eval_reply(reply: Result<serde_json::Value, serde_json::Value>) -> Data {
    if let Some(err) = extract_eval_error(&reply) {
        return map([("error", Data::String(err))]);
    }
    let value = reply
        .ok()
        .and_then(|v| v.get("result").and_then(|r| r.get("value")).cloned())
        .map_or(Data::Nil, |v| json_to_data(&v));
    map([("result", value)])
}

/// Version hash for `Dep::Embed(plugin, id)`.
pub fn version(app: &App, plugin: &str, id: &str) -> u64 {
    app.kernel
        .slots
        .get(&EMBEDS)
        .get_owned(plugin, id)
        .map_or(0, |e| e.phase.version_hash())
}

/// Per-plugin embed state hashes for `Embeds.Changed`.
pub fn changes(app: &App, plugin: &str) -> Vec<(String, u64)> {
    app.kernel
        .slots
        .get(&EMBEDS)
        .entries
        .iter()
        .filter(|(_, e)| &*e.plugin_id == plugin)
        .map(|(id, e)| (id.clone(), e.phase.version_hash()))
        .collect()
}

