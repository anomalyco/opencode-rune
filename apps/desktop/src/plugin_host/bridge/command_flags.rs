//! Native Rust evaluation of `enabled` and `hidden` command predicates for dormant bundled
//! plugins, avoiding Command Palette and `/` suggestion wake storms while keeping every
//! third-party, dev/override, and unknown future command on the live JS path.

use crate::App;

/// Whether dormant plugin `id`'s recorded `kind` entries still need a live VM to evaluate `fns`.
pub(crate) fn record_needs_wake(
    id: &str,
    bundled: bool,
    kind: &str,
    record: &opencode_plugin_runtime::dormant::Record,
    fns: &[&str],
) -> bool {
    record.window.get(kind).is_some_and(|es| {
        es.iter().any(|e| {
            e.fns.iter().any(|f| {
                fns.contains(&f.as_str()) && !(kind == "commands" && bundled && handles_flag(id, &e.key, f))
            })
        })
    })
}

/// Whether bundled dormant plugin `plugin_id`'s recorded command `key` has flag `flag`
/// (`"enabled"` or `"hidden"`) evaluated natively in Rust.
pub(crate) fn handles_flag(plugin_id: &str, key: &str, flag: &str) -> bool {
    matches!(
        (plugin_id, key, flag),
        (
            "browser",
            "browser.reloadPage"
                | "browser.hardReload"
                | "browser.find"
                | "browser.find.next"
                | "browser.find.previous"
                | "browser.toggleToolbar"
                | "browser.address"
                | "browser.close"
                | "browser.newTab"
                | "browser.inspect",
            "enabled",
        ) | ("btw", "btw.ask", "enabled")
            | ("debug", "debug.toggle" | "debug.heap", "enabled")
            | ("details", "details.toggle", "enabled")
            | ("usage", "usage.view", "enabled")
            | ("goal", "goal.clear", "hidden" | "enabled")
    )
}

/// Evaluates a recorded `enabled` or `hidden` callback for dormant bundled plugin `plugin_id`'s
/// command `key`, matching its JS predicate 1:1. Returns `None` for any unhandled command/flag.
pub(crate) fn evaluate(app: &App, plugin_id: &str, key: &str, flag: &str) -> Option<bool> {
    match (plugin_id, key, flag) {
        // `plugins/browser/init.js` `scoped(...)`: `enabled: () => Browser.Focused() != null`.
        // While `browser` is dormant, `has_native_browser_tabs` guarantees no browser tab exists.
        (
            "browser",
            "browser.reloadPage"
                | "browser.hardReload"
                | "browser.find"
                | "browser.find.next"
                | "browser.find.previous"
                | "browser.toggleToolbar"
                | "browser.address"
                | "browser.close"
                | "browser.newTab"
                | "browser.inspect",
            "enabled",
        ) => Some(false),
        // `plugins/btw/init.js`: `enabled: () => !Layout.Narrow()`.
        ("btw", "btw.ask", "enabled") => Some(!app.narrow()),
        // `plugins/debug/init.js`: `const [visible, closable] = barView(); return closable || !visible;`
        // simplifies to `!pinned` (`!memory_log_active()`).
        ("debug", "debug.toggle", "enabled") => Some(!crate::plugin_host::services::diag::memory_log_active()),
        // `plugins/debug/init.js`: `enabled: () => heap.status === "idle"`. No capture runs while dormant.
        ("debug", "debug.heap", "enabled") => Some(true),
        // `plugins/details/init.js`: `enabled: () => ofProject(Sessions.Routed())`.
        ("details", "details.toggle", "enabled") => Some(
            app.active_session_id()
                .and_then(|sid| app.session(sid))
                .and_then(|info| crate::plugin_host::services::session::session_project_id(app, info))
                .is_some(),
        ),
        // `plugins/usage/init.js`: `enabled: () => Composer.Active() || Server.IsLive()`.
        ("usage", "usage.view", "enabled") => Some(app.has_composer() || app.live()),
        // `plugins/goal/init.js`: `goal` stays awake whenever the routed session has a goal;
        // while dormant, the routed session has no goal so `goal.clear` is hidden and disabled.
        ("goal", "goal.clear", "hidden") => Some(true),
        ("goal", "goal.clear", "enabled") => Some(false),
        _ => None,
    }
}