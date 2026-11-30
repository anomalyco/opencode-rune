//! Plugin shell slots rendered into Desktop chrome: `window.bottom`, `window.overlay`,
//! `session.header`, `session.location.menu`, `session.panel.*`, `home.main`,
//! `new-session.composer.after`, `session.message.footer`, `session.message.menu`, and
//! `sidebar.section`. Every slot goes through [`surfaces::render`](super::surfaces::render), so
//! idle frames enter zero Luau VMs.

use mlua::Function;
use opencode_plugin_spec::{SlotName, SlotSpec};
use rune::{El, el};
use rune_luau::Data;

use super::surfaces::{each, render, want_asleep};
use crate::App;
use crate::palette::Pal;
use crate::plugin_host::services::map;
use crate::route::Route;

/// True when any listed plugin contributes a slot at `at`.
pub fn has_slot(app: &App, at: SlotName) -> bool {
    app.plugins
        .listed()
        .any(|(_, p)| p.half.contribs.borrow().slots.iter().any(|s| s.spec.at == at))
}

/// Memo version for `session.message.footer` rows: `0` when no plugin registers that slot (so
/// finished timeline footers stay cached), otherwise [`crate::plugin_host::surfaces_version`].
pub fn message_footer_version(app: &App) -> u64 {
    if has_slot(app, SlotName::SessionMessageFooter) {
        crate::plugin_host::surfaces_version(app)
    } else {
        0
    }
}

fn find_slots(app: &App, name: &str) -> Vec<(usize, (SlotSpec, Option<Function>))> {
    let found = each::<(), _>(app, |c| {
        c.slots
            .iter()
            .filter(|s| s.spec.at.as_str() == name)
            .map(|s| (s.spec.clone(), s.f("render").cloned()))
            .collect()
    });
    want_asleep(app, &found, true);
    found
}

fn render_ordered(
    app: &App,
    p: &Pal,
    found: Vec<(usize, (SlotSpec, Option<Function>))>,
    surface_key: impl Fn(&SlotSpec) -> String,
    props: Data,
) -> Vec<El> {
    let mut all = found
        .into_iter()
        .filter_map(|(i, (spec, f))| {
            let key = surface_key(&spec);
            Some((spec.order.unwrap_or(0), render(app, p, i, &key, &f?, props.clone())))
        })
        .collect::<Vec<_>>();
    all.sort_by_key(|(order, _)| *order);
    all.into_iter().map(|(_, built)| built).collect()
}

fn opt_str(v: Option<&str>) -> Data {
    v.filter(|s| !s.is_empty()).map_or(Data::Nil, |s| Data::String(s.to_owned()))
}

fn active_server(app: &App) -> &str {
    crate::servers::runtime::active(app).as_str()
}

fn active_directory(app: &App) -> Option<String> {
    app.active_session_id()
        .and_then(|id| app.session(id))
        .map(|s| s.directory.clone())
        .or_else(|| app.home_selected().map(|p| p.directory.clone()))
        .or_else(|| {
            let dir = app.composer_directory();
            (!dir.is_empty()).then_some(dir)
        })
}

/// What plugins put in shell slot `name` (`window.bottom`, `session.header`) for session
/// `session`.
pub fn slot(app: &App, p: &Pal, name: &str, session: &str) -> Vec<El> {
    slot_with(app, p, name, session, true, false)
}

/// [`slot`] as the session header draws it: `active` for the routed session, `compact` in a
/// narrow header. In `order`.
pub fn slot_with(app: &App, p: &Pal, name: &str, session: &str, active: bool, compact: bool) -> Vec<El> {
    let directory = app.session(session).map_or("", |s| s.directory.as_str()).to_owned();
    let found = find_slots(app, name);
    let props = map([
        ("sessionId", Data::String(session.to_owned())),
        ("directory", Data::String(directory)),
        ("active", Data::Bool(active)),
        ("compact", Data::Bool(compact)),
        ("shown", Data::Bool(true)),
    ]);
    render_ordered(app, p, found, |spec| format!("slot:{name}:{}:{session}", spec.id), props)
}

/// What plugins put in a side-panel New tab slot (`session.panel.new`, `session.panel.new.list`).
pub fn new_tab_slot(
    app: &App,
    p: &Pal,
    name: &str,
    session: &str,
    pane: &str,
    width: f32,
    focus_token: Option<u64>,
) -> Vec<El> {
    let directory = app.session(session).map_or("", |s| s.directory.as_str()).to_owned();
    let found = find_slots(app, name);
    let mut props = map([
        ("sessionId", Data::String(session.to_owned())),
        ("directory", Data::String(directory)),
        ("pane", Data::String(pane.to_owned())),
        ("width", Data::Number(f64::from(width))),
    ]);
    if let (Some(tok), Data::Map(m)) = (focus_token, &mut props) {
        m.insert("focusToken".into(), Data::Integer(tok as i64));
    }
    render_ordered(app, p, found, |spec| format!("slot:{name}:{}:{session}:{pane}", spec.id), props)
}

/// Plugins' `home.main` slot content on the Home view.
pub fn home_main_slots(app: &App, p: &Pal) -> Vec<El> {
    let found = find_slots(app, SlotName::HomeMain.as_str());
    if found.is_empty() {
        return Vec::new();
    }
    let props = map([
        ("server", opt_str(Some(active_server(app)))),
        ("directory", opt_str(app.home_selected().map(|proj| proj.directory.as_str()))),
    ]);
    render_ordered(app, p, found, |spec| format!("slot:home.main:{}", spec.id), props)
}

/// Plugins' `new-session.composer.after` slot content directly below the draft composer.
pub fn draft_composer_after_slots(app: &App, p: &Pal) -> Vec<El> {
    let found = find_slots(app, SlotName::NewSessionComposerAfter.as_str());
    if found.is_empty() {
        return Vec::new();
    }
    let server = match &*app.route {
        Route::Draft(id) => app.tab(id).map(|t| t.server.as_str()).unwrap_or_else(|| active_server(app)),
        _ => active_server(app),
    };
    let dir = app.composer_directory();
    let props = map([
        ("server", opt_str(Some(server))),
        ("directory", opt_str(Some(dir.as_str()))),
    ]);
    render_ordered(app, p, found, |spec| format!("slot:new-session.composer.after:{}", spec.id), props)
}

/// Plugins' `session.message.footer` slot content beneath an assistant turn in the timeline.
pub fn message_footer_slots(app: &App, p: &Pal, info: &session_view::timeline::MessageFooterInfo<'_>) -> Vec<El> {
    let found = find_slots(app, SlotName::SessionMessageFooter.as_str());
    if found.is_empty() {
        return Vec::new();
    }
    let props = map([
        ("sessionId", Data::String(info.session_id.to_owned())),
        ("messageId", Data::String(info.message_id.to_owned())),
        ("model", opt_str(info.model)),
        ("provider", opt_str(info.provider)),
        ("inputTokens", Data::Number(info.input_tokens as f64)),
        ("outputTokens", Data::Number(info.output_tokens as f64)),
        ("reasoningTokens", Data::Number(info.reasoning_tokens as f64)),
        ("cacheReadTokens", Data::Number(info.cache_read_tokens as f64)),
        ("cacheWriteTokens", Data::Number(info.cache_write_tokens as f64)),
        ("cost", Data::Number(info.cost)),
        ("steps", Data::Integer(i64::from(info.steps))),
        ("completed", Data::Bool(info.completed)),
    ]);
    let sid = info.session_id;
    let mid = info.message_id;
    render_ordered(app, p, found, |spec| format!("slot:session.message.footer:{}:{sid}:{mid}", spec.id), props)
}

/// Plugins' `session.message.menu` slot rows appended to a timeline message's menu.
pub fn message_menu_slots(app: &App, p: &Pal, info: &session_view::timeline::MessageMenuInfo<'_>) -> Vec<El> {
    let found = find_slots(app, SlotName::SessionMessageMenu.as_str());
    if found.is_empty() {
        return Vec::new();
    }
    let props = map([
        ("sessionId", Data::String(info.session_id.to_owned())),
        ("messageId", Data::String(info.message_id.to_owned())),
        ("role", Data::String(info.role.to_owned())),
        ("text", Data::String(info.text.to_owned())),
    ]);
    let sid = info.session_id;
    let mid = info.message_id;
    render_ordered(app, p, found, |spec| format!("slot:session.message.menu:{}:{sid}:{mid}", spec.id), props)
}

/// Plugins' `sidebar.section` slot content in the left navigation sidebar.
pub fn sidebar_section_slots(app: &App, p: &Pal) -> Vec<El> {
    let found = find_slots(app, SlotName::SidebarSection.as_str());
    if found.is_empty() {
        return Vec::new();
    }
    let props = map([
        ("server", opt_str(Some(active_server(app)))),
        ("directory", opt_str(active_directory(app).as_deref())),
    ]);
    render_ordered(app, p, found, |spec| format!("slot:sidebar.section:{}", spec.id), props)
}

/// Plugins' `window.overlay` full-window overlays drawn in `overlays::layer::PLUGIN_TOP`.
pub fn window_overlay_slots(app: &App, p: &Pal) -> Vec<El> {
    let found = find_slots(app, SlotName::WindowOverlay.as_str());
    if found.is_empty() {
        return Vec::new();
    }
    let props = map([
        ("server", opt_str(Some(active_server(app)))),
        ("directory", opt_str(active_directory(app).as_deref())),
        ("sessionId", opt_str(app.active_session_id())),
    ]);
    let mut all = found
        .into_iter()
        .filter_map(|(i, (spec, f))| {
            let built = render(app, p, i, &format!("slot:window.overlay:{}", spec.id), &f?, props.clone());
            // Positioned full-window without `.hit()`, so pointer events pass through empty areas
            // to window chrome underneath unless the plugin's own child takes input.
            let layer = el()
                .key(format!("plugin-window-overlay-{}", spec.id))
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .child(built);
            Some((spec.order.unwrap_or(0), layer))
        })
        .collect::<Vec<_>>();
    all.sort_by_key(|(order, _)| *order);
    all.into_iter().map(|(_, built)| built).collect()
}
