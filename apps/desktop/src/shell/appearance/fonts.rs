//! Bundled font registration and lazy native face loading (`packages/app/src/index.css`,
//! `opencode#64797`).
//!
//! Inter (variable) serves UI text, and OpenMono Regular (weights below 600), Bold (600 and up),
//! Italic, and Nerd Fonts icons serve code and the terminal, plus optional CommitMono cuts.
//! Packaged macOS builds map them from the bundle (`bundle_assets`); browsers embed only the
//! default faces and fetch `LATE_FONTS` / `TERMINAL_FONTS` on demand (`scripts/web.ps1`). Native
//! builds register only the core UI and OpenMono faces eagerly in `AppSpec::fonts` (plus
//! `CommitMono` when saved settings or CLI font flags already select it), deferring
//! `OpenMono-Icons` until a terminal mounts and `CommitMono` until selected so unused font
//! `.rdata` / bundle pages are never faulted or parsed before frame 1.

use super::{CODE_FONTS, UI_FONTS};

macro_rules! define_fonts {
    (
        eager: [$($ek:ident => $e:literal),+],
        italic: [$($ik:ident => $i:literal),+],
        terminal: [$($tk:ident => $t:literal),+],
        commit: [$($ck:ident => $c:literal),+]
    ) => {
        $(
            #[cfg(all(not(target_arch = "wasm32"), not(bundle_assets)))]
            const $ek: &[u8] = include_bytes!(concat!("../../../assets/fonts/", $e));
        )+
        $(
            #[cfg(all(not(target_arch = "wasm32"), not(bundle_assets)))]
            const $ik: &[u8] = include_bytes!(concat!("../../../assets/fonts/", $i));
        )+
        $(
            #[cfg(all(not(target_arch = "wasm32"), not(bundle_assets)))]
            const $tk: &[u8] = include_bytes!(concat!("../../../assets/fonts/", $t));
        )+
        $(
            #[cfg(all(not(target_arch = "wasm32"), not(bundle_assets)))]
            const $ck: &[u8] = include_bytes!(concat!("../../../assets/fonts/", $c));
        )+
        #[cfg(all(not(target_arch = "wasm32"), not(bundle_assets)))]
        static EAGER_FONTS: &[&[u8]] = &[$($ek,)+ $($ik,)+];
        #[cfg(all(not(target_arch = "wasm32"), not(bundle_assets)))]
        static EAGER_WITH_COMMIT_FONTS: &[&[u8]] = &[$($ek,)+ $($ik,)+ $($ck,)+];
        #[cfg(all(not(target_arch = "wasm32"), not(bundle_assets)))]
        static TERMINAL_FONT_BYTES: &[&[u8]] = &[$($tk,)+];
        #[cfg(all(not(target_arch = "wasm32"), not(bundle_assets)))]
        static COMMIT_FONT_BYTES: &[&[u8]] = &[$($ck,)+];
        #[cfg(bundle_assets)]
        const EAGER_FONT_FILES: &[&str] = &[$($e,)+ $($i,)+];
        #[cfg(bundle_assets)]
        const EAGER_WITH_COMMIT_FONT_FILES: &[&str] = &[$($e,)+ $($i,)+ $($c,)+];
        #[cfg(bundle_assets)]
        const TERMINAL_FONT_FILES: &[&str] = &[$($t,)+];
        #[cfg(bundle_assets)]
        const COMMIT_FONT_FILES: &[&str] = &[$($c,)+];
        #[cfg(target_arch = "wasm32")]
        const FONTS: &[&[u8]] = &[$(include_bytes!(concat!("../../../assets/fonts/", $e)),)+];
        #[cfg(target_arch = "wasm32")]
        pub(crate) const LATE_FONTS: &[&str] = &[$(concat!("fonts/", $i),)+ $(concat!("fonts/", $c),)+];
        #[cfg(target_arch = "wasm32")]
        const TERMINAL_FONTS: &[&str] = &[$(concat!("fonts/", $t),)+];
    };
}

define_fonts!(
    eager: [
        INTER_VARIABLE => "InterVariable.ttf",
        OPEN_MONO_REGULAR => "OpenMono-Regular.ttf",
        OPEN_MONO_BOLD => "OpenMono-Bold.ttf"
    ],
    italic: [
        OPEN_MONO_ITALIC => "OpenMono-Italic.ttf"
    ],
    terminal: [
        OPEN_MONO_ICONS => "OpenMono-Icons.ttf"
    ],
    commit: [
        COMMIT_MONO_400_REGULAR => "CommitMono-400-Regular.otf",
        COMMIT_MONO_700_REGULAR => "CommitMono-700-Regular.otf",
        COMMIT_MONO_400_ITALIC => "CommitMono-400-Italic.otf",
        COMMIT_MONO_700_ITALIC => "CommitMono-700-Italic.otf"
    ]
);

#[cfg(not(target_arch = "wasm32"))]
static TERMINAL_FONTS_ONCE: std::sync::Once = std::sync::Once::new();
#[cfg(not(target_arch = "wasm32"))]
static COMMIT_FONTS_ONCE: std::sync::Once = std::sync::Once::new();

/// Whether a font setting or CSS family list names the bundled `CommitMono` face
/// (matching `"CommitMono"` or `"Commit Mono"` ASCII case- and whitespace-insensitively).
fn names_commit_mono(s: &str) -> bool {
    const TARGET: &[u8] = b"commitmono";
    let mut matched = 0usize;
    for b in s.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        let lo = b.to_ascii_lowercase();
        if lo == TARGET[matched] {
            matched += 1;
            if matched == TARGET.len() {
                return true;
            }
        } else {
            matched = usize::from(lo == TARGET[0]);
        }
    }
    false
}

/// Whether terminal font choice `(index, custom_name)` resolves to the bundled `CommitMono` face.
pub(crate) fn terminal_font_uses_commit_mono(index: usize, custom_name: &str) -> bool {
    let custom = custom_name.trim();
    if custom.is_empty() {
        index == 0
    } else {
        names_commit_mono(custom)
    }
}

/// Whether any saved font preference (UI, code, or terminal) selects the bundled `CommitMono` face.
pub(crate) fn settings_uses_commit_mono(s: &crate::settings::Settings) -> bool {
    let ui = if s.ui_font_name.is_empty() {
        UI_FONTS[s.ui_font.min(UI_FONTS.len() - 1)].family
    } else {
        s.ui_font_name.as_str()
    };
    let code = if s.code_font_name.is_empty() {
        CODE_FONTS[s.code_font.min(CODE_FONTS.len() - 1)].family
    } else {
        s.code_font_name.as_str()
    };
    names_commit_mono(ui)
        || names_commit_mono(code)
        || terminal_font_uses_commit_mono(s.terminal_font, &s.terminal_font_name)
}

#[cfg(not(target_arch = "wasm32"))]
fn launch_needs_commit_fonts() -> bool {
    settings_uses_commit_mono(&super::launch_settings())
}

#[cfg(bundle_assets)]
pub(crate) fn fonts() -> &'static [&'static [u8]] {
    static MAPPED: std::sync::OnceLock<Vec<&'static [u8]>> = std::sync::OnceLock::new();
    MAPPED.get_or_init(|| {
        let files = if launch_needs_commit_fonts() {
            COMMIT_FONTS_ONCE.call_once(|| {});
            EAGER_WITH_COMMIT_FONT_FILES
        } else {
            EAGER_FONT_FILES
        };
        files
            .iter()
            .filter_map(|file| crate::bundle::map(&format!("fonts/{file}")))
            .collect()
    })
}

#[cfg(all(not(target_arch = "wasm32"), not(bundle_assets)))]
pub(crate) fn fonts() -> &'static [&'static [u8]] {
    static CHOSEN: std::sync::OnceLock<&'static [&'static [u8]]> = std::sync::OnceLock::new();
    *CHOSEN.get_or_init(|| {
        if launch_needs_commit_fonts() {
            COMMIT_FONTS_ONCE.call_once(|| {});
            EAGER_WITH_COMMIT_FONTS
        } else {
            EAGER_FONTS
        }
    })
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn fonts() -> &'static [&'static [u8]] { FONTS }

#[cfg(not(target_arch = "wasm32"))]
fn register_native_fonts(faces: &[&[u8]], tx: Option<&mut rune::Tx>) {
    match tx {
        Some(tx) => {
            for &bytes in faces {
                tx.add_font(bytes);
            }
        }
        None => {
            for &bytes in faces {
                rune::text::add_font(bytes);
            }
        }
    }
}

/// Ensures `OpenMono-Icons` (Nerd Fonts glyphs) is registered: starts the browser fetch on
/// `wasm32`, or synchronously registers the embedded/bundle-mapped face once on native.
pub(crate) fn ensure_terminal_fonts(tx: Option<&mut rune::Tx>) {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = tx;
        for url in TERMINAL_FONTS {
            rune::web::font_url_now(url);
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        if TERMINAL_FONTS_ONCE.is_completed() {
            return;
        }
        TERMINAL_FONTS_ONCE.call_once(|| {
            #[cfg(bundle_assets)]
            {
                let mapped: Vec<&'static [u8]> = TERMINAL_FONT_FILES
                    .iter()
                    .filter_map(|file| crate::bundle::map(&format!("fonts/{file}")))
                    .collect();
                register_native_fonts(&mapped, tx);
            }
            #[cfg(not(bundle_assets))]
            register_native_fonts(TERMINAL_FONT_BYTES, tx);
        });
    }
}

/// Ensures the four `CommitMono` faces are registered on native when selected at runtime
/// (no-op on `wasm32`, which fetches `LATE_FONTS` after frame 1, and a single atomic check
/// once registered or already included eagerly at launch).
pub(crate) fn ensure_commit_fonts(tx: Option<&mut rune::Tx>) {
    #[cfg(target_arch = "wasm32")]
    let _ = tx;
    #[cfg(not(target_arch = "wasm32"))]
    {
        if COMMIT_FONTS_ONCE.is_completed() {
            return;
        }
        COMMIT_FONTS_ONCE.call_once(|| {
            #[cfg(bundle_assets)]
            {
                let mapped: Vec<&'static [u8]> = COMMIT_FONT_FILES
                    .iter()
                    .filter_map(|file| crate::bundle::map(&format!("fonts/{file}")))
                    .collect();
                register_native_fonts(&mapped, tx);
            }
            #[cfg(not(bundle_assets))]
            register_native_fonts(COMMIT_FONT_BYTES, tx);
        });
    }
}
