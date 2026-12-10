//! On-demand zero-copy registration of optional bundled fonts (`CommitMono`).
//!
//! Default UI (`Inter`) and code/terminal (`OpenMono`) faces load at launch, while Nerd Fonts
//! icons (`OpenMono-Icons.ttf`) defer via `App::lazy_pua_fonts`. `CommitMono` (~1.05 MiB across
//! four static OTF cuts) stays completely unloaded until saved settings, CLI flags, Settings ›
//! Appearance, or the Terminal font knob actually selects it, at which point it registers once
//! via zero-copy `Tx::add_static_font` / `rune::text::add_static_font` (preserving `FACE_WEIGHTS`
//! overrides and `own_families` across every window).

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, PoisonError};

    use rune::Tx;

    use crate::settings::Settings;

    use super::super::{CODE_FONTS, FACE_WEIGHTS, UI_FONTS};

    /// Explicit lifecycle state for on-demand registration of bundled `CommitMono` faces.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    enum CommitMonoState {
        #[default]
        Unloaded,
        Loaded,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum CommitMonoEvent {
        Request,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum CommitMonoEffect {
        None,
        Register,
    }

    fn step(state: &mut CommitMonoState, event: CommitMonoEvent) -> CommitMonoEffect {
        match (*state, event) {
            (CommitMonoState::Unloaded, CommitMonoEvent::Request) => {
                *state = CommitMonoState::Loaded;
                CommitMonoEffect::Register
            }
            (CommitMonoState::Loaded, CommitMonoEvent::Request) => CommitMonoEffect::None,
        }
    }

    static STATE: Mutex<CommitMonoState> = Mutex::new(CommitMonoState::Unloaded);
    /// Lock-free mirror of `STATE == CommitMonoState::Loaded`, published with `Release` after all
    /// static slices are registered in Rune's process-wide font registry.
    static LOADED: AtomicBool = AtomicBool::new(false);

    /// Returns `true` when `token` names Commit Mono (`"CommitMono"` or `"Commit Mono"`,
    /// ASCII case-insensitive, ignoring surrounding whitespace and CSS quotes).
    fn is_commit_mono_token(token: &str) -> bool {
        let token = token.trim().trim_matches(['"', '\'']).trim();
        token.eq_ignore_ascii_case("commitmono") || token.eq_ignore_ascii_case("commit mono")
    }

    /// Returns `true` when a family name or comma-separated CSS family list references Commit Mono.
    fn list_uses_commit_mono(list: &str) -> bool {
        !list.is_empty() && list.split(',').any(is_commit_mono_token)
    }

    /// Returns `true` when `settings` selects Commit Mono for UI, code, or terminal text (either
    /// via a built-in preset index or a custom font name).
    fn uses_commit_mono(settings: &Settings) -> bool {
        let ui_uses = if settings.ui_font_name.trim().is_empty() {
            list_uses_commit_mono(UI_FONTS[settings.ui_font.min(UI_FONTS.len() - 1)].family)
        } else {
            list_uses_commit_mono(&settings.ui_font_name)
        };
        let code_uses = if settings.code_font_name.trim().is_empty() {
            list_uses_commit_mono(CODE_FONTS[settings.code_font.min(CODE_FONTS.len() - 1)].family)
        } else {
            list_uses_commit_mono(&settings.code_font_name)
        };
        let term_uses = if settings.terminal_font_name.trim().is_empty() {
            settings.terminal_font == 0
        } else {
            list_uses_commit_mono(&settings.terminal_font_name)
        };
        ui_uses || code_uses || term_uses
    }

    /// Returns `true` when the `Terminal font` knob explicitly selects Commit Mono (`0`).
    fn knobs_use_commit_mono(knobs: &rune_knobs::Knobs) -> bool {
        if knobs.values.is_empty() {
            return false;
        }
        knobs
            .values
            .get(crate::terminal::TERM_FONT.name)
            .is_some_and(|v| v.round() as i32 == 0)
    }

    /// Registers all bundled `CommitMono` cuts once via zero-copy static font registration.
    ///
    /// Returns `true` when at least one face was newly registered in this call.
    fn register_commit_mono(mut tx: Option<&mut Tx>) -> bool {
        if LOADED.load(Ordering::Acquire) {
            return false;
        }
        let mut state = STATE.lock().unwrap_or_else(PoisonError::into_inner);
        if step(&mut state, CommitMonoEvent::Request) != CommitMonoEffect::Register {
            return false;
        }
        rune::text::set_face_weights(FACE_WEIGHTS);
        let mut registered = false;
        for &bytes in crate::commit_mono_fonts() {
            let families = if let Some(tx) = tx.as_deref_mut() {
                tx.add_static_font(bytes)
            } else {
                rune::text::add_static_font(bytes)
            };
            registered |= !families.is_empty();
        }
        LOADED.store(true, Ordering::Release);
        registered
    }

    /// Ensures `CommitMono` is registered if `settings` selects it for UI, code, or terminal text.
    pub(crate) fn ensure_for_settings(settings: &Settings, tx: Option<&mut Tx>) -> bool {
        if LOADED.load(Ordering::Acquire) || !uses_commit_mono(settings) {
            return false;
        }
        register_commit_mono(tx)
    }

    /// Ensures `CommitMono` is registered if the `Terminal font` knob overrides the terminal font
    /// to Commit Mono (`0`).
    pub(crate) fn ensure_for_knobs(knobs: &rune_knobs::Knobs, tx: Option<&mut Tx>) -> bool {
        if LOADED.load(Ordering::Acquire) || !knobs_use_commit_mono(knobs) {
            return false;
        }
        register_commit_mono(tx)
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use native::{ensure_for_knobs, ensure_for_settings};

/// On `wasm32`, `CommitMono` is fetched asynchronously via `LATE_FONTS` (`App::font_url_later`).
#[cfg(target_arch = "wasm32")]
pub(crate) fn ensure_for_settings(_: &crate::settings::Settings, _: Option<&mut rune::Tx>) -> bool {
    false
}

/// On `wasm32`, `CommitMono` is fetched asynchronously via `LATE_FONTS` (`App::font_url_later`).
#[cfg(target_arch = "wasm32")]
pub(crate) fn ensure_for_knobs(_: &rune_knobs::Knobs, _: Option<&mut rune::Tx>) -> bool {
    false
}
