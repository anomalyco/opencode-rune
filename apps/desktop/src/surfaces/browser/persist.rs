//! Native per-window browser tab persistence (`browser.tabs`, `browser.tabs.rest`, and lazy
//! `browser.tabs.icons`) and hibernated startup restoration reconciled against `SideState`.
//!
//! Only non-isolated HTTP(S) web tabs (`ContextKind::Default` or `ContextKind::RemoteServer`
//! without proxy credentials) whose `browser:<id>` key is live in `SideState` are persisted.
//! `oc-preview://`, `workspace://`, `artifact://`, `file://`, `about:blank`, and
//! `ContextKind::Private` tabs are never written to disk.

#[cfg(target_arch = "wasm32")]
mod web {
    use serde_json::Value;
    use crate::App;

    impl App {
        pub fn restore_browser_tabs(&mut self, _: &Value) -> bool { false }
        pub fn restore_browser_tabs_rest(&mut self, _: &Value, _: &Value) -> bool { false }
        pub fn browser_tabs_json_where(&self, _: &dyn Fn(&str) -> bool) -> Value { Value::Null }
        pub fn browser_tabs_stamp_where(&self, _: &dyn Fn(&str) -> bool) -> Option<u64> { Some(0) }
        pub fn browser_tabs_icons_json(&self) -> Value { Value::Null }
        pub fn browser_tabs_icons_stamp(&self) -> Option<u64> { Some(0) }
        pub fn browser_tabs_stamp(&self) -> u64 { 0 }
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use std::collections::{BTreeMap, HashSet};
    use std::hash::{DefaultHasher, Hash, Hasher};

    use browser_pane::{BrowserTab, ContextKind};
    use serde::{Deserialize, Serialize};
    use serde_json::Value;

    use super::super::PLUGIN;
    use crate::App;
    use crate::panels::tabs::SessionTabState;
    use crate::panels::{SIDE, SideState, panel_key};

    const SCHEMA_VERSION: u32 = 1;
    const MAX_PERSISTED_TABS: usize = 200;
    const MAX_PERSISTED_ICONS: usize = 64;
    const MAX_ICON_BYTES: usize = 8192;

    #[derive(Clone, Debug, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct PersistedBrowserTabs {
        #[serde(default)]
        v: u32,
        #[serde(default)]
        tabs: Vec<PersistedBrowserTab>,
    }

    #[derive(Clone, Debug, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct PersistedBrowserTab {
        id: u64,
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        strip_session_id: Option<String>,
        url: String,
        #[serde(default)]
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        zoom: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remote_server_id: Option<String>,
    }

    #[derive(Clone, Debug, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct PersistedBrowserIcons {
        #[serde(default)]
        v: u32,
        #[serde(default)]
        icons: BTreeMap<String, PersistedBrowserIcon>,
    }

    #[derive(Clone, Debug, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct PersistedBrowserIcon {
        url: String,
        icon: String,
    }

    #[inline]
    fn is_browser_tab_key(key: &str, tab_id: u64) -> bool {
        key.strip_prefix(PLUGIN)
            .and_then(|rest| rest.strip_prefix(':'))
            .and_then(|raw| raw.parse::<u64>().ok())
            == Some(tab_id)
    }

    fn tab_state_has_browser_key(tab_state: &SessionTabState, tab_id: u64) -> bool {
        let t = &tab_state.tabs;
        t.all.iter().any(|k| is_browser_tab_key(k, tab_id))
            || t.active.as_deref().is_some_and(|k| is_browser_tab_key(k, tab_id))
            || t.selected.values().any(|k| is_browser_tab_key(k, tab_id))
            || t.panes.keys().any(|k| is_browser_tab_key(k, tab_id))
            || tab_state.preview.as_deref().is_some_and(|k| is_browser_tab_key(k, tab_id))
    }

    fn is_persistable_tab(tab: &BrowserTab) -> bool {
        tab.preview.is_none()
            && tab.preview_spec.is_none()
            && matches!(tab.context, ContextKind::Default | ContextKind::RemoteServer { .. })
            && browser_pane::destination_origin(&tab.url).is_some()
    }

    fn persistable_zoom(zoom: f64) -> Option<f64> {
        (zoom.is_finite() && (0.25..=5.0).contains(&zoom) && (zoom - 1.0).abs() > 0.001).then_some(zoom)
    }

    fn persistable_favicon(tab: &BrowserTab) -> Option<&str> {
        tab.favicon
            .as_deref()
            .filter(|fav| fav.starts_with("data:image/") && fav.len() <= MAX_ICON_BYTES)
    }

    fn remote_server_id(ctx: &ContextKind) -> Option<&str> {
        match ctx {
            ContextKind::RemoteServer { server_id, .. } if !server_id.trim().is_empty() => Some(server_id.trim()),
            _ => None,
        }
    }

    fn find_strip_session(
        app: &App,
        side: &SideState,
        owner_sid: &str,
        strip_hint: Option<&str>,
        tab_id: u64,
    ) -> Option<String> {
        if let Some(hint) = strip_hint
            && side.sessions.get(hint).is_some_and(|st| tab_state_has_browser_key(&st.tab_state, tab_id))
        {
            return Some(hint.to_owned());
        }
        let root = app.panel_root(owner_sid);
        if side.sessions.get(root).is_some_and(|st| tab_state_has_browser_key(&st.tab_state, tab_id)) {
            return Some(root.to_owned());
        }
        if owner_sid != root
            && side.sessions.get(owner_sid).is_some_and(|st| tab_state_has_browser_key(&st.tab_state, tab_id))
        {
            return Some(owner_sid.to_owned());
        }
        side.sessions
            .iter()
            .find(|(_, st)| tab_state_has_browser_key(&st.tab_state, tab_id))
            .map(|(sid, _)| sid.clone())
    }

    impl App {
        fn visit_persistable_browser_tabs<'a>(
            &'a self,
            pred: &dyn Fn(&str) -> bool,
            limit: usize,
            mut visit: impl FnMut(&'a str, &'a str, &'a BrowserTab),
        ) {
            let browser = rune::Tracked::untracked(&self.workspace_panes.browser);
            if browser.session_tabs.is_empty() || browser.host.tabs().is_empty() {
                return;
            }
            let side = self.kernel.slots.untracked(&SIDE);
            let mut owners: Vec<&str> = browser.session_tabs.keys().map(String::as_str).collect();
            owners.sort_unstable();
            let mut seen: HashSet<u64> = HashSet::new();
            let mut count = 0usize;
            for owner_sid in owners {
                let strip_sid = self.panel_root(owner_sid);
                if !pred(strip_sid) {
                    continue;
                }
                let Some(side_st) = side.sessions.get(strip_sid) else {
                    continue;
                };
                let Some(ids) = browser.session_tabs.get(owner_sid) else {
                    continue;
                };
                for &tab_id in ids {
                    if count >= limit {
                        return;
                    }
                    if browser.closing_tabs.contains(&tab_id) || !seen.insert(tab_id) {
                        continue;
                    }
                    let Some(tab) = browser.host.tab(tab_id) else {
                        continue;
                    };
                    if !is_persistable_tab(tab) || !tab_state_has_browser_key(&side_st.tab_state, tab_id) {
                        continue;
                    }
                    visit(owner_sid, strip_sid, tab);
                    count += 1;
                }
            }
        }

        fn restore_browser_tabs_from_value(&mut self, value: &Value) -> bool {
            if value.is_null() {
                return false;
            }
            let Ok(doc) = serde_json::from_value::<PersistedBrowserTabs>(value.clone()) else {
                return false;
            };
            if doc.v != SCHEMA_VERSION || doc.tabs.is_empty() {
                return false;
            }
            let mut rekeyed = false;
            for entry in doc.tabs.into_iter().take(MAX_PERSISTED_TABS) {
                if entry.id == 0
                    || entry.session_id.is_empty()
                    || browser_pane::destination_origin(&entry.url).is_none()
                {
                    continue;
                }
                let already_present = {
                    let b = rune::Tracked::untracked(&self.workspace_panes.browser);
                    b.restored_id_map.contains_key(&entry.id)
                        || (b.host.tab(entry.id).is_some()
                            && b.session_tabs.get(&entry.session_id).is_some_and(|ids| ids.contains(&entry.id)))
                };
                if already_present {
                    continue;
                }
                let strip_sid = {
                    let side = self.kernel.slots.untracked(&SIDE);
                    find_strip_session(self, side, &entry.session_id, entry.strip_session_id.as_deref(), entry.id)
                };
                let Some(strip_sid) = strip_sid else {
                    continue;
                };
                let context = match entry.remote_server_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(server_id) => ContextKind::RemoteServer {
                        server_id: server_id.to_owned(),
                        proxy: None,
                    },
                    None => ContextKind::Default,
                };
                let actual_id = self.workspace_panes.browser.host.restore_hibernated_tab(
                    entry.id,
                    entry.url,
                    entry.title,
                    None,
                    entry.zoom,
                    context,
                );
                let vec = self
                    .workspace_panes
                    .browser
                    .session_tabs
                    .entry(entry.session_id)
                    .or_default();
                if !vec.contains(&actual_id) {
                    vec.push(actual_id);
                }
                if actual_id != entry.id {
                    self.workspace_panes.browser.restored_id_map.insert(entry.id, actual_id);
                    let old_key = panel_key(PLUGIN, &entry.id.to_string());
                    let new_key = panel_key(PLUGIN, &actual_id.to_string());
                    if self.kernel.slots.get_mut(&SIDE).rekey_session_tab(&strip_sid, &old_key, &new_key) {
                        rekeyed = true;
                    }
                }
            }
            rekeyed
        }

        fn apply_browser_tab_icons(&mut self, icons: &Value) {
            if !icons.is_null()
                && let Ok(doc) = serde_json::from_value::<PersistedBrowserIcons>(icons.clone())
                && doc.v == SCHEMA_VERSION
            {
                let mut to_apply: Vec<(u64, String)> = Vec::new();
                {
                    let b = rune::Tracked::untracked(&self.workspace_panes.browser);
                    for (raw_id, item) in doc.icons.into_iter().take(MAX_PERSISTED_ICONS) {
                        let Ok(saved_id) = raw_id.parse::<u64>() else { continue };
                        if !item.icon.starts_with("data:image/") || item.icon.len() > MAX_ICON_BYTES {
                            continue;
                        }
                        let actual_id = b.restored_id_map.get(&saved_id).copied().unwrap_or(saved_id);
                        let Some(tab) = b.host.tab(actual_id) else { continue };
                        if tab.favicon.is_some() {
                            continue;
                        }
                        let same_origin = browser_pane::destination_origin(&tab.url)
                            .is_some_and(|o| browser_pane::destination_origin(&item.url).as_deref() == Some(o.as_str()));
                        if same_origin {
                            to_apply.push((actual_id, item.icon));
                        }
                    }
                }
                for (tab_id, icon) in to_apply {
                    self.workspace_panes.browser.host.set_hibernated_favicon(tab_id, icon);
                }
            }
            if !rune::Tracked::untracked(&self.workspace_panes.browser).restored_id_map.is_empty() {
                self.workspace_panes.browser.restored_id_map.clear();
            }
        }

        pub fn restore_browser_tabs(&mut self, value: &Value) -> bool {
            self.restore_browser_tabs_from_value(value)
        }

        pub fn restore_browser_tabs_rest(&mut self, tabs: &Value, icons: &Value) -> bool {
            let rekeyed = self.restore_browser_tabs_from_value(tabs);
            self.apply_browser_tab_icons(icons);
            rekeyed
        }

        pub fn browser_tabs_json_where(&self, pred: &dyn Fn(&str) -> bool) -> Value {
            let mut tabs = Vec::new();
            self.visit_persistable_browser_tabs(pred, MAX_PERSISTED_TABS, |owner_sid, strip_sid, tab| {
                tabs.push(PersistedBrowserTab {
                    id: tab.id,
                    session_id: owner_sid.to_owned(),
                    strip_session_id: (strip_sid != owner_sid).then(|| strip_sid.to_owned()),
                    url: tab.url.clone(),
                    title: tab.title.clone(),
                    zoom: persistable_zoom(tab.zoom),
                    remote_server_id: remote_server_id(&tab.context).map(str::to_owned),
                });
            });
            if tabs.is_empty() {
                return Value::Null;
            }
            serde_json::to_value(PersistedBrowserTabs { v: SCHEMA_VERSION, tabs }).unwrap_or(Value::Null)
        }

        pub fn browser_tabs_stamp_where(&self, pred: &dyn Fn(&str) -> bool) -> Option<u64> {
            let mut h = DefaultHasher::new();
            let mut count = 0usize;
            self.visit_persistable_browser_tabs(pred, MAX_PERSISTED_TABS, |owner_sid, strip_sid, tab| {
                count += 1;
                tab.id.hash(&mut h);
                owner_sid.hash(&mut h);
                (strip_sid != owner_sid).then_some(strip_sid).hash(&mut h);
                tab.url.hash(&mut h);
                tab.title.hash(&mut h);
                persistable_zoom(tab.zoom).map(f64::to_bits).hash(&mut h);
                remote_server_id(&tab.context).hash(&mut h);
            });
            count.hash(&mut h);
            Some(h.finish())
        }

        pub fn browser_tabs_icons_json(&self) -> Value {
            let mut icons = BTreeMap::new();
            self.visit_persistable_browser_tabs(&|_| true, MAX_PERSISTED_TABS, |_, _, tab| {
                if icons.len() >= MAX_PERSISTED_ICONS {
                    return;
                }
                if let Some(fav) = persistable_favicon(tab) {
                    icons.insert(
                        tab.id.to_string(),
                        PersistedBrowserIcon {
                            url: tab.url.clone(),
                            icon: fav.to_owned(),
                        },
                    );
                }
            });
            if icons.is_empty() {
                return Value::Null;
            }
            serde_json::to_value(PersistedBrowserIcons { v: SCHEMA_VERSION, icons }).unwrap_or(Value::Null)
        }

        pub fn browser_tabs_icons_stamp(&self) -> Option<u64> {
            let mut h = DefaultHasher::new();
            let mut count = 0usize;
            self.visit_persistable_browser_tabs(&|_| true, MAX_PERSISTED_TABS, |_, _, tab| {
                if count >= MAX_PERSISTED_ICONS {
                    return;
                }
                if let Some(fav) = persistable_favicon(tab) {
                    count += 1;
                    tab.id.hash(&mut h);
                    tab.url.hash(&mut h);
                    fav.hash(&mut h);
                }
            });
            count.hash(&mut h);
            Some(h.finish())
        }

        pub fn browser_tabs_stamp(&self) -> u64 {
            rune::Tracked::version(&self.workspace_panes.browser)
        }
    }
}