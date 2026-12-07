//! A language's messages loaded on demand from external files beside the packaged app
//! (`Contents/Resources/i18n/<id>.{txt,spans}` on macOS; `i18n/<id>.{txt,spans}` beside
//! `opencode-desktop.exe` on Windows), whose binary embeds English only (`build.rs`).
//!
//! Files are the build's own blobs, so nothing is parsed. Each chosen locale is read once with
//! `std::fs::read_to_string` / `std::fs::read` and its OS handle closes immediately (no
//! persistent Windows file locks during updates or delta patching, and no `unsafe` memory map).

use std::path::PathBuf;
use std::sync::OnceLock;

/// Result of attempting to load one non-English locale from disk.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LoadState {
    Loaded,
    Unavailable,
}

/// Directory containing `<id>.txt` and `<id>.spans` for this packaged build, resolved once.
fn i18n_dir() -> Option<&'static PathBuf> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        let exe = std::env::current_exe().ok()?;
        let dir = {
            #[cfg(target_os = "macos")]
            {
                exe.parent()?.parent()?.join("Resources").join("i18n")
            }
            #[cfg(target_os = "windows")]
            {
                // Holds for thin exe + `opencode-desktop.dll`, one-file exe, and portable zips:
                // `current_exe()` returns the host executable's path beside `i18n/`.
                exe.parent()?.join("i18n")
            }
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            {
                let _ = exe;
                return None;
            }
        };
        dir.is_dir().then_some(dir)
    })
    .as_ref()
}

fn load_once(index: usize, id: &str) -> LoadState {
    let Some(dir) = i18n_dir() else {
        eprintln!("i18n: locale directory missing beside executable; falling back for {id}");
        return LoadState::Unavailable;
    };
    let (text, spans) = match (
        std::fs::read_to_string(dir.join(format!("{id}.txt"))),
        std::fs::read(dir.join(format!("{id}.spans"))),
    ) {
        (Ok(text), Ok(spans)) => (text, spans),
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("i18n: no messages for {id} in {}: {e}", dir.display());
            return LoadState::Unavailable;
        }
    };
    // Validate span-table size before leaking so a corrupt or mismatched blob leaks nothing.
    let expected = crate::CATALOG.keys().len().saturating_mul(8);
    if spans.len() != expected {
        eprintln!(
            "i18n: {id}: the span table has {} bytes, the catalog has {} keys",
            spans.len(),
            crate::CATALOG.keys().len()
        );
        return LoadState::Unavailable;
    }
    // The catalog hands out `&'static str`s into the text.
    match crate::CATALOG.load_blob(index, Box::leak(text.into_boxed_str()), Box::leak(spans.into_boxed_slice())) {
        Ok(()) => LoadState::Loaded,
        Err(e) => {
            eprintln!("i18n: {id}: {e}");
            LoadState::Unavailable
        }
    }
}

/// Whether locale `index` (`id`) has its messages: here already, or read from disk now.
/// Missing or mismatched files leave the locale unloaded (so lookups fall back cleanly to
/// embedded English and `set_locale` keeps the active language) without retrying on every call.
pub fn load(index: usize, id: &str) -> bool {
    if crate::CATALOG.present(index) {
        return true;
    }
    static STATES: OnceLock<Box<[OnceLock<LoadState>]>> = OnceLock::new();
    let slots = STATES.get_or_init(|| (0..crate::CATALOG.locales().len()).map(|_| OnceLock::new()).collect());
    let Some(slot) = slots.get(index) else { return false };
    *slot.get_or_init(|| load_once(index, id)) == LoadState::Loaded
}
