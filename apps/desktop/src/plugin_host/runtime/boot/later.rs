//! On-demand adoption of deferred plugins still queued in `boot.later()` (commands, panel
//! shortcuts, host signals, visible session tabs/launchers, and view-requested `Wait::Next` wakes).

use crate::App;
use crate::plugin_host::{Life, Tier};

#[cfg(target_arch = "wasm32")]
use super::page_later;
use super::super::{dormant, event_wakes, first_screen, sources};
use super::{adopt, doze_owed, ensure_records_known};

/// Plugin ids owning tabs currently visible on `session` (the active narrow-view tab on narrow
/// windows, or visible side/split/bottom pane tabs on desktop) plus matching `FileViewer` plugins
/// for visible `file://` tabs.
pub(super) fn visible_session_tab_plugins(app: &App, session: &str) -> Vec<String> {
    let mut tab_plugins: Vec<String> = Vec::new();
    let mut file_instances: Vec<String> = Vec::new();
    let mut push_tab = |owner: &str, inst: &str| {
        if !tab_plugins.iter().any(|p| p == owner) {
            tab_plugins.push(owner.to_owned());
        }
        if owner == "file" {
            file_instances.push(inst.to_owned());
        }
    };
    if app.narrow() {
        if let Some((owner, inst)) = crate::panels::tabs::split_panel_key(app.narrow_view()) {
            push_tab(owner, inst);
        }
    } else {
        for (owner, inst) in first_screen::shown_panel_tabs(app, session) {
            push_tab(owner, inst);
        }
    }
    if !file_instances.is_empty() {
        let refs: Vec<&str> = file_instances.iter().map(String::as_str).collect();
        event_wakes::collect_file_viewers(app, &refs, &mut tab_plugins);
    }
    tab_plugins
}

fn adopt_later_where(app: &mut App, pred: impl Fn(&sources::Found) -> bool) -> bool {
    if !app.plugins.boot.later().iter().any(&pred) || !ensure_records_known(app) {
        return false;
    }
    let (now, keep): (Vec<_>, Vec<_>) = app.plugins.boot.take_later().into_iter().partition(pred);
    app.plugins.boot.set_later(keep);
    if now.is_empty() {
        return false;
    }
    #[cfg(target_arch = "wasm32")]
    let any_bundled = now.iter().any(|f| f.tier == Tier::Bundled);
    adopt(app, now);
    #[cfg(target_arch = "wasm32")]
    {
        if any_bundled {
            dormant::save(app);
        }
        if rune::Tracked::untracked(&app.plugins).boot.later().is_empty() {
            let _ = rune::Tracked::untracked(&app.plugins)
                .page_later
                .step(page_later::PageLaterEvent::Drained);
        }
    }
    true
}

/// Adopts, now, any queued plugins still in `later` whose static contribution kinds intersect
/// `kinds` (or non-bundled plugins, whose contributions aren't pre-scanned), so opening a surface
/// like the command palette, slash menu, Settings, or panel launchers on a first launch before
/// `start_one_later` reaches them lists their entries at once.
pub(in crate::plugin_host) fn adopt_later_kinds(app: &mut App, kinds: &[&str]) -> bool {
    adopt_later_where(app, |f| {
        let contrib_kinds = sources::contributions(&f.manifest.id);
        f.tier != Tier::Bundled || kinds.iter().any(|k| contrib_kinds.contains(k))
    })
}

/// Adopts, now, any queued plugins still in `later` that connect to watched host signal `signal`
/// (or non-bundled plugins, whose signals aren't pre-scanned), so opening a host surface before
/// `start_one_later` reaches them delivers the event in that same turn.
pub(in crate::plugin_host) fn adopt_later_signal(app: &mut App, signal: &str) -> bool {
    adopt_later_where(app, |f| {
        f.tier != Tier::Bundled || sources::signals(&f.manifest.id).contains(&signal)
    })
}

/// Ensures plugin `id` is running now when it is an eligible dormant or deferred plugin (never
/// overriding user disable, trust refusal, or `--no-plugins`). Returns `true` if `id` is running.
pub fn ensure_plugin_running(app: &mut App, id: &str) -> bool {
    if app.plugins.find(id).is_some_and(|i| app.plugins.list[i].running()) {
        return true;
    }
    if !app.plugins.boot.is_started() {
        return false;
    }
    doze_owed(app);
    if let Some(i) = app.plugins.find(id) {
        if app.plugins.list[i].running() {
            return true;
        }
        return matches!(app.plugins.list[i].life, Life::Dormant)
            && dormant::wake(app, id, dormant::Why::Use);
    }
    adopt_later_id(app, id)
        && app.plugins.find(id).is_some_and(|i| app.plugins.list[i].running())
}

/// Adopts queued plugin `id` from `later` immediately when its enabled/trust records are known.
pub(in crate::plugin_host) fn adopt_later_id(app: &mut App, id: &str) -> bool {
    adopt_later_where(app, |f| f.manifest.id == id)
}

/// Adopts queued plugins still in `later` that contribute both `Panel` and `Command` (or
/// non-bundled plugins), so panel shortcuts run ahead of focused panels during deferred boot.
pub(in crate::plugin_host) fn adopt_later_panel_commands(app: &mut App) -> bool {
    adopt_later_where(app, |f| {
        let kinds = sources::contributions(&f.manifest.id);
        f.tier != Tier::Bundled || (kinds.contains(&"Panel") && kinds.contains(&"Command"))
    })
}

/// Adopts queued plugins still in `later` that the routed `session`'s currently visible panes,
/// launchers, or narrow view draw right now.
pub(in crate::plugin_host::runtime) fn adopt_later_for_session(app: &mut App, session: &str) {
    doze_owed(app);
    if rune::Tracked::untracked(&app.plugins).boot.later().is_empty() {
        return;
    }
    if dormant::shows_launchers(app, session) {
        adopt_later_kinds(app, &["Panel", "MenuItem", "Slot"]);
    }
    if rune::Tracked::untracked(&app.plugins).boot.later().is_empty() {
        return;
    }
    for id in visible_session_tab_plugins(app, session) {
        adopt_later_id(app, &id);
    }
}

/// Adopts at most one `Wait::Next` view request in `asked` whose plugin is still queued in
/// `boot.later()` (e.g. a streaming `ui` code block, file viewer, or live non-null `/goal` event).
pub(in crate::plugin_host::runtime) fn adopt_asked_later(
    app: &mut App,
    asked: &mut Vec<(String, dormant::Wait)>,
) -> bool {
    let has_later = {
        let plugins = rune::Tracked::untracked(&app.plugins);
        !plugins.boot.later().is_empty()
            && asked.iter().any(|(id, to)| *to >= dormant::Wait::Next && plugins.is_deferred(id))
    };
    if !has_later {
        return false;
    }
    doze_owed(app);
    let pos = {
        let plugins = rune::Tracked::untracked(&app.plugins);
        asked.iter().position(|(id, to)| *to >= dormant::Wait::Next && plugins.is_deferred(id))
    };
    let Some(pos) = pos else { return false };
    let (id, _) = asked.swap_remove(pos);
    let adopted = adopt_later_id(app, &id);
    if adopted {
        let mut rest_later = Vec::new();
        let mut i = 0;
        while i < asked.len() {
            let is_later = asked[i].1 >= dormant::Wait::Next
                && rune::Tracked::untracked(&app.plugins).is_deferred(&asked[i].0);
            if is_later {
                rest_later.push(asked.swap_remove(i));
            } else {
                i += 1;
            }
        }
        if !rest_later.is_empty() {
            let mut q = rune::Tracked::untracked(&app.plugins).dormant.asked.borrow_mut();
            for (rid, to) in rest_later {
                match q.iter_mut().find(|(x, _)| *x == rid) {
                    Some((_, w)) => *w = (*w).max(to),
                    None => q.push((rid, to)),
                }
            }
            drop(q);
            if let Some(wake) = &*app.waker {
                wake();
            }
        }
    }
    adopted
}
