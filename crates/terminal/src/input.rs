//! Key, mouse, and paste encoding plus VT/plain-text serialization for [`VtCore`].

#![forbid(unsafe_code)]

use std::ffi::c_int;

use crate::core::VtCore;
use crate::ffi::{
    GHOSTTY_KEY_ACTION_PRESS, GHOSTTY_KEY_ACTION_RELEASE, GHOSTTY_KEY_ACTION_REPEAT,
    GHOSTTY_MODE_BRACKETED_PASTE, GHOSTTY_MODS_ALT, GHOSTTY_MODS_CTRL, GHOSTTY_MODS_SHIFT,
    GHOSTTY_MODS_SUPER, GHOSTTY_MOUSE_ACTION_MOTION, GHOSTTY_MOUSE_ACTION_PRESS,
    GHOSTTY_MOUSE_ACTION_RELEASE, GHOSTTY_MOUSE_BUTTON_FIVE, GHOSTTY_MOUSE_BUTTON_FOUR,
    GHOSTTY_MOUSE_BUTTON_LEFT, GHOSTTY_MOUSE_BUTTON_MIDDLE, GHOSTTY_MOUSE_BUTTON_RIGHT,
    GHOSTTY_MOUSE_BUTTON_SEVEN, GHOSTTY_MOUSE_BUTTON_SIX, GHOSTTY_POINT_TAG_SCREEN, GhosttyKey,
    GhosttyMods, GhosttyMouseEncoderSize, GhosttyMousePosition, GhosttyPoint,
};
use crate::ghostty::TerminalFormat;
use crate::ghostty::encode::{self, KeyEncodeParams, MouseEncodeParams};
use crate::types::{KeyAction, KeyInput, MouseBtn, MouseInput, MouseKind};

impl VtCore {
    pub fn encode_key(&mut self, input: &KeyInput) -> Vec<u8> {
        if input.cmd
            && !input.ctrl
            && !input.alt
            && !input.shift
            && input.key == GhosttyKey::Backspace
            && input.action != KeyAction::Release
        {
            return vec![0x15];
        }
        let mut mods: GhosttyMods = 0;
        if input.shift {
            mods |= GHOSTTY_MODS_SHIFT;
        }
        if input.ctrl {
            mods |= GHOSTTY_MODS_CTRL;
        }
        if input.alt {
            mods |= GHOSTTY_MODS_ALT;
        }
        if input.cmd {
            mods |= GHOSTTY_MODS_SUPER;
        }
        let action: c_int = match input.action {
            KeyAction::Release => GHOSTTY_KEY_ACTION_RELEASE,
            KeyAction::Press => GHOSTTY_KEY_ACTION_PRESS,
            KeyAction::Repeat => GHOSTTY_KEY_ACTION_REPEAT,
        };
        let text = input.text.as_deref().unwrap_or("");
        // Mark Shift as consumed when it produces printable UTF-8 text (e.g. Shift+P -> "P",
        // Shift+1 -> "!", Shift+Space -> " ") so Kitty `disambiguate` mode emits the text
        // instead of a CSI u sequence. Ctrl/Alt/Super chords still retain those modifiers in
        // `effective_mods`, non-printable keys pass empty/control text, and `report_all` mode
        // still encodes with `all_mods`.
        let consumed_mods: GhosttyMods =
            if input.shift && !text.is_empty() && !text.chars().any(char::is_control) {
                GHOSTTY_MODS_SHIFT
            } else {
                0
            };
        let unshifted = input.unshifted_codepoint.unwrap_or_else(|| {
            text.chars()
                .next()
                .map_or(0, |c| c.to_ascii_lowercase() as u32)
        });
        self.key.encode(
            &self.term,
            KeyEncodeParams {
                action,
                key: input.key,
                mods,
                consumed_mods,
                utf8: text.as_bytes(),
                unshifted_codepoint: unshifted,
            },
        )
    }

    pub fn encode_mouse(&mut self, input: MouseInput) -> Vec<u8> {
        let mut mods: GhosttyMods = 0;
        if input.shift {
            mods |= GHOSTTY_MODS_SHIFT;
        }
        if input.ctrl {
            mods |= GHOSTTY_MODS_CTRL;
        }
        if input.alt {
            mods |= GHOSTTY_MODS_ALT;
        }
        if input.cmd {
            mods |= GHOSTTY_MODS_SUPER;
        }
        let action = match input.kind {
            MouseKind::Press => GHOSTTY_MOUSE_ACTION_PRESS,
            MouseKind::Release => GHOSTTY_MOUSE_ACTION_RELEASE,
            MouseKind::Move => GHOSTTY_MOUSE_ACTION_MOTION,
        };
        let button = match input.button {
            MouseBtn::None => None,
            MouseBtn::Left => Some(GHOSTTY_MOUSE_BUTTON_LEFT),
            MouseBtn::Right => Some(GHOSTTY_MOUSE_BUTTON_RIGHT),
            MouseBtn::Middle => Some(GHOSTTY_MOUSE_BUTTON_MIDDLE),
            MouseBtn::WheelUp => Some(GHOSTTY_MOUSE_BUTTON_FOUR),
            MouseBtn::WheelDown => Some(GHOSTTY_MOUSE_BUTTON_FIVE),
            MouseBtn::WheelLeft => Some(GHOSTTY_MOUSE_BUTTON_SIX),
            MouseBtn::WheelRight => Some(GHOSTTY_MOUSE_BUTTON_SEVEN),
        };
        let cb_size = self.cb().size;
        let size = GhosttyMouseEncoderSize {
            size: std::mem::size_of::<GhosttyMouseEncoderSize>(),
            screen_width: u32::from(cb_size.columns) * cb_size.cell_width.max(1),
            screen_height: u32::from(cb_size.rows) * cb_size.cell_height.max(1),
            cell_width: cb_size.cell_width.max(1),
            cell_height: cb_size.cell_height.max(1),
            padding_top: 0,
            padding_bottom: 0,
            padding_right: 0,
            padding_left: 0,
        };
        self.mouse.encode(
            &self.term,
            MouseEncodeParams {
                size,
                action,
                button,
                mods,
                position: GhosttyMousePosition {
                    x: input.x_px.max(0.0),
                    y: input.y_px.max(0.0),
                },
            },
        )
    }

    pub fn encode_paste(&self, text: &str) -> Vec<u8> {
        if text.is_empty() {
            return Vec::new();
        }
        let bracketed = self.mode_enabled(GHOSTTY_MODE_BRACKETED_PASTE);
        // Windows clipboard text uses CRLF for one break. Ghostty maps an unbracketed LF
        // to CR; passing it the pair would therefore send two Enters. Fold just pairs,
        // before framing (also for bracketed pastes), not consecutive independent breaks.
        let normalized;
        let text = if text.contains("\r\n") {
            normalized = text.replace("\r\n", "\r");
            normalized.as_str()
        } else {
            text
        };
        encode::encode_paste(text, bracketed)
    }

    pub fn is_paste_safe(text: &str) -> bool {
        encode::is_paste_safe(text)
    }

    pub fn serialize_vt(&self) -> Vec<u8> {
        self.term.format(TerminalFormat::VtFull)
    }

    /// Serializes terminal state to VT escape sequences, capping scrollback at `max_scrollback` rows
    /// (matching OpenCode Desktop's 2,000-line persistence cap) while keeping full viewport + styles.
    pub fn serialize_vt_capped(&self, max_scrollback: usize) -> Vec<u8> {
        let cols = self.cb().size.columns.max(1);
        if let Some(sb) = self.term.scrollbar() {
            let keep = (max_scrollback as u64).saturating_add(sb.len.max(1));
            if sb.total > keep {
                let start_row = sb.total.saturating_sub(keep) as u32;
                let end_row = sb.total.saturating_sub(1) as u32;
                let start = GhosttyPoint::new(GHOSTTY_POINT_TAG_SCREEN, 0, start_row);
                let end = GhosttyPoint::new(
                    GHOSTTY_POINT_TAG_SCREEN,
                    cols.saturating_sub(1),
                    end_row,
                );
                if let Some(sel) = self.term.selection_from_points(start, end, false) {
                    let capped = sel.format_terminal(TerminalFormat::VtFull);
                    if !capped.is_empty() {
                        return capped;
                    }
                }
            }
        }
        self.serialize_vt()
    }

    pub fn format_plain(&self) -> String {
        String::from_utf8_lossy(&self.term.format(TerminalFormat::PlainTrimmed)).into_owned()
    }
}
