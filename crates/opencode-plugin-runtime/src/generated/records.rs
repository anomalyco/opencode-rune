//! Static property keys, field decoders, and encoders for bound contract records and enums.
//! Generated from crates/opencode-plugin-spec/contract.json by `cargo run -p opencode-plugin-spec -- --write`. Do not edit.

#![forbid(unsafe_code)]
#![allow(dead_code, unused_imports)]

use std::collections::BTreeMap;

use opencode_plugin_spec as spec;
use rune_psychoscript::bridge::{HostCtx, Key, Val};
use rune_psychoscript::{Data, JsError, JsResult};

use crate::bindings::{EncodeData, EncodeVal};
use crate::js::record;

impl EncodeVal for spec::CommentSide {
    #[inline]
    fn encode_val(self, ctx: &mut HostCtx<'_>) -> Val {
        ctx.new_str(self.as_str())
    }
}

impl EncodeData for spec::CommentSide {
    #[inline]
    fn encode_data(self) -> Data {
        Data::String(self.as_str().to_owned())
    }
}

impl EncodeVal for spec::PluralCategory {
    #[inline]
    fn encode_val(self, ctx: &mut HostCtx<'_>) -> Val {
        ctx.new_str(self.as_str())
    }
}

impl EncodeData for spec::PluralCategory {
    #[inline]
    fn encode_data(self) -> Data {
        Data::String(self.as_str().to_owned())
    }
}

impl EncodeVal for spec::TextDirection {
    #[inline]
    fn encode_val(self, ctx: &mut HostCtx<'_>) -> Val {
        ctx.new_str(self.as_str())
    }
}

impl EncodeData for spec::TextDirection {
    #[inline]
    fn encode_data(self) -> Data {
        Data::String(self.as_str().to_owned())
    }
}

impl EncodeVal for spec::TurnRole {
    #[inline]
    fn encode_val(self, ctx: &mut HostCtx<'_>) -> Val {
        ctx.new_str(self.as_str())
    }
}

impl EncodeData for spec::TurnRole {
    #[inline]
    fn encode_data(self) -> Data {
        Data::String(self.as_str().to_owned())
    }
}

impl EncodeVal for spec::UpdaterPhase {
    #[inline]
    fn encode_val(self, ctx: &mut HostCtx<'_>) -> Val {
        ctx.new_str(self.as_str())
    }
}

impl EncodeData for spec::UpdaterPhase {
    #[inline]
    fn encode_data(self) -> Data {
        Data::String(self.as_str().to_owned())
    }
}

/// Static property keys for `DraftComment` (zero dynamic key interning).
pub mod draft_comment {
    use rune_psychoscript::bridge::Key;
    pub const FIELD_ID: &str = "id";
    pub const KEY_ID: Key = Key::new("id");
    pub const FIELD_FILE: &str = "file";
    pub const KEY_FILE: Key = Key::new("file");
    pub const FIELD_START_LINE: &str = "startLine";
    pub const KEY_START_LINE: Key = Key::new("startLine");
    pub const FIELD_STOP_LINE: &str = "stopLine";
    pub const KEY_STOP_LINE: Key = Key::new("stopLine");
    pub const FIELD_COMMENT: &str = "comment";
    pub const KEY_COMMENT: Key = Key::new("comment");
    pub const FIELD_SIDE: &str = "side";
    pub const KEY_SIDE: Key = Key::new("side");
}

impl EncodeVal for spec::DraftComment {
    fn encode_val(self, ctx: &mut HostCtx<'_>) -> Val {
        let v_id = self.id.encode_val(ctx);
        let v_file = self.file.encode_val(ctx);
        let v_start_line = self.start_line.encode_val(ctx);
        let v_stop_line = self.stop_line.encode_val(ctx);
        let v_comment = self.comment.encode_val(ctx);
        let v_side = self.side.map(|v| v.encode_val(ctx));
        record(ctx, 6, |out| {
            out.key_val(draft_comment::KEY_ID, v_id);
            out.key_val(draft_comment::KEY_FILE, v_file);
            out.key_val(draft_comment::KEY_START_LINE, v_start_line);
            out.key_val(draft_comment::KEY_STOP_LINE, v_stop_line);
            out.key_val(draft_comment::KEY_COMMENT, v_comment);
            if let Some(v) = v_side { out.key_val(draft_comment::KEY_SIDE, v); }
        })
    }
}

impl EncodeData for spec::DraftComment {
    fn encode_data(self) -> Data {
        let mut out = BTreeMap::new();
        out.insert(draft_comment::FIELD_ID.to_owned(), self.id.encode_data());
        out.insert(draft_comment::FIELD_FILE.to_owned(), self.file.encode_data());
        out.insert(draft_comment::FIELD_START_LINE.to_owned(), self.start_line.encode_data());
        out.insert(draft_comment::FIELD_STOP_LINE.to_owned(), self.stop_line.encode_data());
        out.insert(draft_comment::FIELD_COMMENT.to_owned(), self.comment.encode_data());
        if let Some(v) = self.side { out.insert(draft_comment::FIELD_SIDE.to_owned(), v.encode_data()); }
        Data::Map(out)
    }
}

/// Static property keys for `DraftCommentSpec` (zero dynamic key interning).
pub mod draft_comment_spec {
    use rune_psychoscript::bridge::Key;
    pub const FIELD_FILE: &str = "file";
    pub const KEY_FILE: Key = Key::new("file");
    pub const FIELD_START_LINE: &str = "startLine";
    pub const KEY_START_LINE: Key = Key::new("startLine");
    pub const FIELD_STOP_LINE: &str = "stopLine";
    pub const KEY_STOP_LINE: Key = Key::new("stopLine");
    pub const FIELD_COMMENT: &str = "comment";
    pub const KEY_COMMENT: Key = Key::new("comment");
    pub const FIELD_SIDE: &str = "side";
    pub const KEY_SIDE: Key = Key::new("side");
}

/// Static property keys for `Link` (zero dynamic key interning).
pub mod link {
    use rune_psychoscript::bridge::Key;
    pub const FIELD_HREF: &str = "href";
    pub const KEY_HREF: Key = Key::new("href");
    pub const FIELD_ORIGIN: &str = "origin";
    pub const KEY_ORIGIN: Key = Key::new("origin");
    pub const FIELD_EXACT: &str = "exact";
    pub const KEY_EXACT: Key = Key::new("exact");
    pub const FIELD_BACKGROUND: &str = "background";
    pub const KEY_BACKGROUND: Key = Key::new("background");
    pub const FIELD_BASE: &str = "base";
    pub const KEY_BASE: Key = Key::new("base");
    pub const FIELD_SESSION_ID: &str = "sessionId";
    pub const KEY_SESSION_ID: Key = Key::new("sessionId");
}

/// Static property keys for `LocaleInfo` (zero dynamic key interning).
pub mod locale_info {
    use rune_psychoscript::bridge::Key;
    pub const FIELD_ID: &str = "id";
    pub const KEY_ID: Key = Key::new("id");
    pub const FIELD_TAG: &str = "tag";
    pub const KEY_TAG: Key = Key::new("tag");
    pub const FIELD_NAME: &str = "name";
    pub const KEY_NAME: Key = Key::new("name");
    pub const FIELD_DIRECTION: &str = "direction";
    pub const KEY_DIRECTION: Key = Key::new("direction");
}

impl EncodeVal for spec::LocaleInfo {
    fn encode_val(self, ctx: &mut HostCtx<'_>) -> Val {
        let v_id = self.id.encode_val(ctx);
        let v_tag = self.tag.encode_val(ctx);
        let v_name = self.name.encode_val(ctx);
        let v_direction = self.direction.encode_val(ctx);
        record(ctx, 4, |out| {
            out.key_val(locale_info::KEY_ID, v_id);
            out.key_val(locale_info::KEY_TAG, v_tag);
            out.key_val(locale_info::KEY_NAME, v_name);
            out.key_val(locale_info::KEY_DIRECTION, v_direction);
        })
    }
}

impl EncodeData for spec::LocaleInfo {
    fn encode_data(self) -> Data {
        let mut out = BTreeMap::new();
        out.insert(locale_info::FIELD_ID.to_owned(), self.id.encode_data());
        out.insert(locale_info::FIELD_TAG.to_owned(), self.tag.encode_data());
        out.insert(locale_info::FIELD_NAME.to_owned(), self.name.encode_data());
        out.insert(locale_info::FIELD_DIRECTION.to_owned(), self.direction.encode_data());
        Data::Map(out)
    }
}

/// Static property keys for `NumberFormat` (zero dynamic key interning).
pub mod number_format {
    use opencode_plugin_spec as spec;
    use rune_psychoscript::bridge::{HostCtx, Key, Val};
    use rune_psychoscript::{JsError, JsResult};
    pub const FIELD_STYLE: &str = "style";
    pub const KEY_STYLE: Key = Key::new("style");
    pub const FIELD_NOTATION: &str = "notation";
    pub const KEY_NOTATION: Key = Key::new("notation");
    pub const FIELD_CURRENCY: &str = "currency";
    pub const KEY_CURRENCY: Key = Key::new("currency");
    pub const FIELD_MAX_FRACTION: &str = "maxFraction";
    pub const KEY_MAX_FRACTION: Key = Key::new("maxFraction");
    pub const FIELD_LOCALE_PATTERN: &str = "localePattern";
    pub const KEY_LOCALE_PATTERN: Key = Key::new("localePattern");

    /// Reads `NumberFormat` directly from a JS object using static keys.
    pub fn decode_fields(ctx: &HostCtx<'_>, obj: Val) -> JsResult<spec::NumberFormat> {
        let mut out = spec::NumberFormat::default();
        if let Some(raw) = ctx.obj_get(obj, KEY_STYLE).and_then(|v| ctx.as_str(v)) {
            out.style = Some(spec::NumberStyle::parse(&raw).ok_or_else(|| JsError::runtime(format!("NumberFormat: unknown style {raw:?}")))?);
        }
        if let Some(raw) = ctx.obj_get(obj, KEY_NOTATION).and_then(|v| ctx.as_str(v)) {
            out.notation = Some(spec::NumberNotation::parse(&raw).ok_or_else(|| JsError::runtime(format!("NumberFormat: unknown notation {raw:?}")))?);
        }
        out.currency = ctx.obj_get(obj, KEY_CURRENCY).and_then(|v| ctx.as_str(v));
        out.max_fraction = ctx.obj_get_f64(obj, KEY_MAX_FRACTION).map(|n| n as i64);
        out.locale_pattern = ctx.obj_get(obj, KEY_LOCALE_PATTERN).and_then(Val::as_bool);
        Ok(out)
    }
}

/// Static property keys for `PopoverOpenSpec` (zero dynamic key interning).
pub mod popover_open_spec {
    use rune_psychoscript::bridge::Key;
    pub const FIELD_ID: &str = "id";
    pub const KEY_ID: Key = Key::new("id");
    pub const FIELD_ANCHOR_KEY: &str = "anchorKey";
    pub const KEY_ANCHOR_KEY: Key = Key::new("anchorKey");
    pub const FIELD_TRIGGER_KEY: &str = "triggerKey";
    pub const KEY_TRIGGER_KEY: Key = Key::new("triggerKey");
    pub const FIELD_SIDE: &str = "side";
    pub const KEY_SIDE: Key = Key::new("side");
    pub const FIELD_ALIGN: &str = "align";
    pub const KEY_ALIGN: Key = Key::new("align");
    pub const FIELD_GAP: &str = "gap";
    pub const KEY_GAP: Key = Key::new("gap");
    pub const FIELD_DATA: &str = "data";
    pub const KEY_DATA: Key = Key::new("data");
    pub const FIELD_TRANSITION: &str = "transition";
    pub const KEY_TRANSITION: Key = Key::new("transition");
}

/// Static property keys for `QrCode` (zero dynamic key interning).
pub mod qr_code {
    use rune_psychoscript::bridge::Key;
    pub const FIELD_SIZE: &str = "size";
    pub const KEY_SIZE: Key = Key::new("size");
    pub const FIELD_MODULES: &str = "modules";
    pub const KEY_MODULES: Key = Key::new("modules");
    pub const FIELD_ICON: &str = "icon";
    pub const KEY_ICON: Key = Key::new("icon");
}

impl EncodeVal for spec::QrCode {
    fn encode_val(self, ctx: &mut HostCtx<'_>) -> Val {
        let v_size = self.size.encode_val(ctx);
        let v_modules = self.modules.encode_val(ctx);
        let v_icon = self.icon.encode_val(ctx);
        record(ctx, 3, |out| {
            out.key_val(qr_code::KEY_SIZE, v_size);
            out.key_val(qr_code::KEY_MODULES, v_modules);
            out.key_val(qr_code::KEY_ICON, v_icon);
        })
    }
}

impl EncodeData for spec::QrCode {
    fn encode_data(self) -> Data {
        let mut out = BTreeMap::new();
        out.insert(qr_code::FIELD_SIZE.to_owned(), self.size.encode_data());
        out.insert(qr_code::FIELD_MODULES.to_owned(), self.modules.encode_data());
        out.insert(qr_code::FIELD_ICON.to_owned(), self.icon.encode_data());
        Data::Map(out)
    }
}

/// Static property keys for `ServerPluginFeatures` (zero dynamic key interning).
pub mod server_plugin_features {
    use rune_psychoscript::bridge::Key;
    pub const FIELD_SERVER: &str = "server";
    pub const KEY_SERVER: Key = Key::new("server");
    pub const FIELD_TUI: &str = "tui";
    pub const KEY_TUI: Key = Key::new("tui");
    pub const FIELD_RPC: &str = "rpc";
    pub const KEY_RPC: Key = Key::new("rpc");
    pub const FIELD_GUI: &str = "gui";
    pub const KEY_GUI: Key = Key::new("gui");
}

impl EncodeVal for spec::ServerPluginFeatures {
    fn encode_val(self, ctx: &mut HostCtx<'_>) -> Val {
        let v_server = self.server.encode_val(ctx);
        let v_tui = self.tui.encode_val(ctx);
        let v_rpc = self.rpc.encode_val(ctx);
        let v_gui = self.gui.encode_val(ctx);
        record(ctx, 4, |out| {
            out.key_val(server_plugin_features::KEY_SERVER, v_server);
            out.key_val(server_plugin_features::KEY_TUI, v_tui);
            out.key_val(server_plugin_features::KEY_RPC, v_rpc);
            out.key_val(server_plugin_features::KEY_GUI, v_gui);
        })
    }
}

impl EncodeData for spec::ServerPluginFeatures {
    fn encode_data(self) -> Data {
        let mut out = BTreeMap::new();
        out.insert(server_plugin_features::FIELD_SERVER.to_owned(), self.server.encode_data());
        out.insert(server_plugin_features::FIELD_TUI.to_owned(), self.tui.encode_data());
        out.insert(server_plugin_features::FIELD_RPC.to_owned(), self.rpc.encode_data());
        out.insert(server_plugin_features::FIELD_GUI.to_owned(), self.gui.encode_data());
        Data::Map(out)
    }
}

/// Static property keys for `ServerPluginInfo` (zero dynamic key interning).
pub mod server_plugin_info {
    use rune_psychoscript::bridge::Key;
    pub const FIELD_ID: &str = "id";
    pub const KEY_ID: Key = Key::new("id");
    pub const FIELD_LABEL: &str = "label";
    pub const KEY_LABEL: Key = Key::new("label");
    pub const FIELD_SOURCE: &str = "source";
    pub const KEY_SOURCE: Key = Key::new("source");
    pub const FIELD_TARGET: &str = "target";
    pub const KEY_TARGET: Key = Key::new("target");
    pub const FIELD_VERSION: &str = "version";
    pub const KEY_VERSION: Key = Key::new("version");
    pub const FIELD_OUTDATED: &str = "outdated";
    pub const KEY_OUTDATED: Key = Key::new("outdated");
    pub const FIELD_UPDATING: &str = "updating";
    pub const KEY_UPDATING: Key = Key::new("updating");
    pub const FIELD_STATE: &str = "state";
    pub const KEY_STATE: Key = Key::new("state");
    pub const FIELD_ERROR: &str = "error";
    pub const KEY_ERROR: Key = Key::new("error");
    pub const FIELD_FEATURES: &str = "features";
    pub const KEY_FEATURES: Key = Key::new("features");
}

impl EncodeVal for spec::ServerPluginInfo {
    fn encode_val(self, ctx: &mut HostCtx<'_>) -> Val {
        let v_id = self.id.encode_val(ctx);
        let v_label = self.label.encode_val(ctx);
        let v_source = self.source.encode_val(ctx);
        let v_target = self.target.map(|v| v.encode_val(ctx));
        let v_version = self.version.map(|v| v.encode_val(ctx));
        let v_outdated = self.outdated.encode_val(ctx);
        let v_updating = self.updating.map(|v| v.encode_val(ctx));
        let v_state = self.state.encode_val(ctx);
        let v_error = self.error.map(|v| v.encode_val(ctx));
        let v_features = self.features.encode_val(ctx);
        record(ctx, 10, |out| {
            out.key_val(server_plugin_info::KEY_ID, v_id);
            out.key_val(server_plugin_info::KEY_LABEL, v_label);
            out.key_val(server_plugin_info::KEY_SOURCE, v_source);
            if let Some(v) = v_target { out.key_val(server_plugin_info::KEY_TARGET, v); }
            if let Some(v) = v_version { out.key_val(server_plugin_info::KEY_VERSION, v); }
            out.key_val(server_plugin_info::KEY_OUTDATED, v_outdated);
            if let Some(v) = v_updating { out.key_val(server_plugin_info::KEY_UPDATING, v); }
            out.key_val(server_plugin_info::KEY_STATE, v_state);
            if let Some(v) = v_error { out.key_val(server_plugin_info::KEY_ERROR, v); }
            out.key_val(server_plugin_info::KEY_FEATURES, v_features);
        })
    }
}

impl EncodeData for spec::ServerPluginInfo {
    fn encode_data(self) -> Data {
        let mut out = BTreeMap::new();
        out.insert(server_plugin_info::FIELD_ID.to_owned(), self.id.encode_data());
        out.insert(server_plugin_info::FIELD_LABEL.to_owned(), self.label.encode_data());
        out.insert(server_plugin_info::FIELD_SOURCE.to_owned(), self.source.encode_data());
        if let Some(v) = self.target { out.insert(server_plugin_info::FIELD_TARGET.to_owned(), v.encode_data()); }
        if let Some(v) = self.version { out.insert(server_plugin_info::FIELD_VERSION.to_owned(), v.encode_data()); }
        out.insert(server_plugin_info::FIELD_OUTDATED.to_owned(), self.outdated.encode_data());
        if let Some(v) = self.updating { out.insert(server_plugin_info::FIELD_UPDATING.to_owned(), v.encode_data()); }
        out.insert(server_plugin_info::FIELD_STATE.to_owned(), self.state.encode_data());
        if let Some(v) = self.error { out.insert(server_plugin_info::FIELD_ERROR.to_owned(), v.encode_data()); }
        out.insert(server_plugin_info::FIELD_FEATURES.to_owned(), self.features.encode_data());
        Data::Map(out)
    }
}

/// Static property keys for `TimelineScrollOptions` (zero dynamic key interning).
pub mod timeline_scroll_options {
    use rune_psychoscript::bridge::Key;
    pub const FIELD_HIGHLIGHT: &str = "highlight";
    pub const KEY_HIGHLIGHT: Key = Key::new("highlight");
}

/// Static property keys for `TurnSummary` (zero dynamic key interning).
pub mod turn_summary {
    use rune_psychoscript::bridge::Key;
    pub const FIELD_ID: &str = "id";
    pub const KEY_ID: Key = Key::new("id");
    pub const FIELD_MESSAGE_ID: &str = "messageId";
    pub const KEY_MESSAGE_ID: Key = Key::new("messageId");
    pub const FIELD_ROLE: &str = "role";
    pub const KEY_ROLE: Key = Key::new("role");
    pub const FIELD_TEXT: &str = "text";
    pub const KEY_TEXT: Key = Key::new("text");
    pub const FIELD_TIMESTAMP: &str = "timestamp";
    pub const KEY_TIMESTAMP: Key = Key::new("timestamp");
    pub const FIELD_STEPS: &str = "steps";
    pub const KEY_STEPS: Key = Key::new("steps");
    pub const FIELD_COMPLETED: &str = "completed";
    pub const KEY_COMPLETED: Key = Key::new("completed");
}

impl EncodeVal for spec::TurnSummary {
    fn encode_val(self, ctx: &mut HostCtx<'_>) -> Val {
        let v_id = self.id.encode_val(ctx);
        let v_message_id = self.message_id.encode_val(ctx);
        let v_role = self.role.encode_val(ctx);
        let v_text = self.text.encode_val(ctx);
        let v_timestamp = self.timestamp.encode_val(ctx);
        let v_steps = self.steps.encode_val(ctx);
        let v_completed = self.completed.encode_val(ctx);
        record(ctx, 7, |out| {
            out.key_val(turn_summary::KEY_ID, v_id);
            out.key_val(turn_summary::KEY_MESSAGE_ID, v_message_id);
            out.key_val(turn_summary::KEY_ROLE, v_role);
            out.key_val(turn_summary::KEY_TEXT, v_text);
            out.key_val(turn_summary::KEY_TIMESTAMP, v_timestamp);
            out.key_val(turn_summary::KEY_STEPS, v_steps);
            out.key_val(turn_summary::KEY_COMPLETED, v_completed);
        })
    }
}

impl EncodeData for spec::TurnSummary {
    fn encode_data(self) -> Data {
        let mut out = BTreeMap::new();
        out.insert(turn_summary::FIELD_ID.to_owned(), self.id.encode_data());
        out.insert(turn_summary::FIELD_MESSAGE_ID.to_owned(), self.message_id.encode_data());
        out.insert(turn_summary::FIELD_ROLE.to_owned(), self.role.encode_data());
        out.insert(turn_summary::FIELD_TEXT.to_owned(), self.text.encode_data());
        out.insert(turn_summary::FIELD_TIMESTAMP.to_owned(), self.timestamp.encode_data());
        out.insert(turn_summary::FIELD_STEPS.to_owned(), self.steps.encode_data());
        out.insert(turn_summary::FIELD_COMPLETED.to_owned(), self.completed.encode_data());
        Data::Map(out)
    }
}

/// Static property keys for `UpdaterState` (zero dynamic key interning).
pub mod updater_state {
    use rune_psychoscript::bridge::Key;
    pub const FIELD_PHASE: &str = "phase";
    pub const KEY_PHASE: Key = Key::new("phase");
    pub const FIELD_VERSION: &str = "version";
    pub const KEY_VERSION: Key = Key::new("version");
    pub const FIELD_PROGRESS: &str = "progress";
    pub const KEY_PROGRESS: Key = Key::new("progress");
    pub const FIELD_NOTES: &str = "notes";
    pub const KEY_NOTES: Key = Key::new("notes");
    pub const FIELD_ERROR: &str = "error";
    pub const KEY_ERROR: Key = Key::new("error");
}

impl EncodeVal for spec::UpdaterState {
    fn encode_val(self, ctx: &mut HostCtx<'_>) -> Val {
        let v_phase = self.phase.encode_val(ctx);
        let v_version = self.version.map(|v| v.encode_val(ctx));
        let v_progress = self.progress.map(|v| v.encode_val(ctx));
        let v_notes = self.notes.map(|v| v.encode_val(ctx));
        let v_error = self.error.map(|v| v.encode_val(ctx));
        record(ctx, 5, |out| {
            out.key_val(updater_state::KEY_PHASE, v_phase);
            if let Some(v) = v_version { out.key_val(updater_state::KEY_VERSION, v); }
            if let Some(v) = v_progress { out.key_val(updater_state::KEY_PROGRESS, v); }
            if let Some(v) = v_notes { out.key_val(updater_state::KEY_NOTES, v); }
            if let Some(v) = v_error { out.key_val(updater_state::KEY_ERROR, v); }
        })
    }
}

impl EncodeData for spec::UpdaterState {
    fn encode_data(self) -> Data {
        let mut out = BTreeMap::new();
        out.insert(updater_state::FIELD_PHASE.to_owned(), self.phase.encode_data());
        if let Some(v) = self.version { out.insert(updater_state::FIELD_VERSION.to_owned(), v.encode_data()); }
        if let Some(v) = self.progress { out.insert(updater_state::FIELD_PROGRESS.to_owned(), v.encode_data()); }
        if let Some(v) = self.notes { out.insert(updater_state::FIELD_NOTES.to_owned(), v.encode_data()); }
        if let Some(v) = self.error { out.insert(updater_state::FIELD_ERROR.to_owned(), v.encode_data()); }
        Data::Map(out)
    }
}
