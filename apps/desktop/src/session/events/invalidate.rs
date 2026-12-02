//! SSE catalog and resource invalidations (`packages/client/src/solid/data.ts:346-356,1460-1588`).

use serde_json::Value;

use crate::{App, Route, Source};

impl App {
    /// Invalidates and schedules refreshes for server-scoped catalogs, slash commands, mentions,
    /// extensions, and terminal shell detection on `*.updated` / `credential.*` SSE events.
    pub(super) fn invalidate_catalogs_on_event(&mut self, ty: &str, data: &Value) -> bool {
        if !matches!(
            ty,
            "provider.updated"
                | "model.updated"
                | "config.updated"
                | "credential.updated"
                | "credential.switched"
                | "integration.updated"
                | "command.updated"
                | "skill.updated"
                | "reference.updated"
                | "agent.updated"
                | "shell-select.updated"
        ) {
            return false;
        }
        let mut changed = false;
        let loc = data["eventLocation"]["directory"].as_str();
        let server = crate::servers::runtime::active(self).clone();
        let server_dir = crate::start_location::server_directory(self).map(str::to_owned);
        let active_dir = match &*self.route {
            Route::Session { id, .. } => self.session(id).map(|i| i.directory.clone()),
            Route::Draft(_) => Some(self.draft_dir().to_owned()),
            Route::Home | Route::Automations => None,
        };
        let now = *self.clock;

        if let Some(list) = match ty {
            "provider.updated" => Some(crate::connect::PickerList::Providers),
            "model.updated" => Some(crate::connect::PickerList::Models),
            "config.updated" => Some(crate::connect::PickerList::Config),
            _ => None,
        } {
            // Only react to global updates or updates for the active/default location, and
            // coalesce bursts per single resource (`packages/app/src/runtime/server/sync.tsx:163`,
            // `packages/client/src/solid/data.ts:346-356,1460-1528`).
            if loc.is_none() || loc == server_dir.as_deref() || loc == active_dir.as_deref() {
                crate::connect::picker_reads::schedule(self, list, now);
            }
        }
        if matches!(ty, "credential.updated" | "credential.switched" | "integration.updated") {
            // `packages/client/src/solid/data.ts:1489-1520, 1572-1588`
            crate::connect::on_credential_or_integration_updated(
                self,
                loc,
                server_dir.as_deref(),
                active_dir.as_deref(),
                now,
            );
            changed = true;
        }
        if ty == "command.updated" {
            // Refresh composer slash commands on both location-scoped and locationless deferred
            // plugin registrations (`packages/client/src/solid/data.ts:1522-1540`, `opencode#66813`).
            self.kernel.slots.get_mut(&crate::add_menu::ADD_MENU).slash.invalidate(&server, loc);
            changed = true;
        }
        if ty == "skill.updated" {
            self.kernel.slots.get_mut(&crate::mentions::MENTIONS).invalidate_catalog(&server, loc);
            crate::settings::pages::extensions::on_skill_updated(self);
            crate::settings::pages::project_extensions::on_updated(self, loc);
            changed = true;
        }
        if ty == "reference.updated" {
            // `packages/client/src/solid/data.ts:1569-1571`
            self.kernel.slots.get_mut(&crate::mentions::MENTIONS).invalidate_catalog(&server, loc);
            changed = true;
        }
        if ty == "agent.updated" {
            if crate::connect::picker_reads::on_agent_updated(self, loc, server_dir.as_deref(), now) {
                changed = true;
            }
            self.kernel.slots.get_mut(&crate::mentions::MENTIONS).invalidate_catalog(&server, loc);
        }
        if ty == "config.updated" {
            crate::settings::pages::extensions::on_config_updated(self);
            crate::settings::pages::project_extensions::on_updated(self, loc);
        }
        if matches!(ty, "config.updated" | "shell-select.updated") {
            // Re-read `GET /api/config` + `GET /api/config/shell` on next terminal launch
            // (`packages/core/src/shell/select.ts:190-200`).
            let base = match &*self.source {
                Source::Live { server, .. } => Some(server.base.as_str()),
                Source::Fixture => None,
            };
            crate::terminal::invalidate_terminal_shell(self, base);
        }
        changed
    }
}
