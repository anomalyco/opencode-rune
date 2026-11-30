//! OpenCode Drive's frontend (`OPENCODE_DRIVE`): the app runs headless, without a window, and
//! serves the simulation protocol's UI endpoint (`rune-drive`) so a Drive script can type, click,
//! read the element tree and capture the app's pixels, as it drives OpenCode's TUI.
//!
//! Drive passes `--server` (its isolated OpenCode) with `OPENCODE_SERVER_PASSWORD`,
//! `--directory` (its project) and `RUNE_DIRS_ROOT` (folders of the run's own). The window is an
//! unsaved one, so nothing of a person's profile is read or written, and no onboarding runs.

use std::sync::atomic::{AtomicBool, Ordering};

use rune::{AppSpec, Tx};

use crate::App;

static ACTIVE: AtomicBool = AtomicBool::new(false);
static OPENED: AtomicBool = AtomicBool::new(false);

/// Whether this launch is Drive's: `OPENCODE_DRIVE` names a drive manifest.
pub fn requested() -> bool {
    std::env::var_os("OPENCODE_DRIVE").is_some_and(|name| !name.is_empty())
}

/// Runs the app under Drive until Drive ends the process.
pub fn run() {
    let manifest = match rune_drive::Manifest::from_env() {
        Some(Ok(manifest)) => manifest,
        Some(Err(error)) => fail(&error),
        None => fail("OPENCODE_DRIVE is not set"),
    };
    let drive = rune_drive::Drive::start(manifest, env!("CARGO_PKG_VERSION").to_owned())
        .unwrap_or_else(|error| fail(&format!("the drive endpoint: {error}")));
    ACTIVE.store(true, Ordering::Relaxed);
    // The server's first reads wait for `ready`, after the first frame, as a window's do.
    super::defer();
    let spec = AppSpec { families: crate::appearance::launch_families(), ..crate::spec(App::new) };
    let m = drive.manifest().clone();
    let text = rune::text::TextSystem::for_window(spec.fonts, spec.families);
    let mut rt = rune::Runtime::with_text((spec.init)(), spec.view, m.size, rune::Env::new(m.dark, m.scale), text);
    rt.poll = spec.poll;
    rt.on_key = spec.on_key;
    let waker = drive.waker();
    rt.set_live_waker(waker.clone());
    rt.use_clipboard(&rune::clipboard::memory());
    if let Some(setup) = spec.setup {
        let state = &mut rt.state;
        rune::text::lend(&mut rt.text, || setup(state, waker));
    }
    eprintln!("rune-drive: serving {}", drive.url());
    drive.run(rt, |rt| {
        rt.update_if(|s, tx| {
            crate::storage::presented();
            super::ready(s, tx)
        });
    });
}

/// Connected to Drive's server: a new session in Drive's project (`--directory`), its composer
/// focused, as Desktop's first launch opens its default project (`onboarding`).
pub(super) fn connected(s: &mut App, tx: &mut Tx) {
    if !ACTIVE.load(Ordering::Relaxed) || OPENED.swap(true, Ordering::Relaxed) {
        return;
    }
    let Some(dir) = crate::arg("--directory") else { return };
    let server = crate::servers::runtime::active(s).clone();
    crate::projects::home::add(s, &server, vec![dir.clone()], tx);
    s.new_session_in(&dir, tx);
    s.composer.focused = true;
}

fn fail(message: &str) -> ! {
    eprintln!("rune-drive: {message}");
    std::process::exit(1)
}
