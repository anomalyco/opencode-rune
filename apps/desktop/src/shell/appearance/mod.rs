//! Settings › Appearance, as Desktop has it (`settings/appearance/appearance.tsx`): colour
//! scheme, theme (`opencode_ui::themes`), the UI, code and terminal fonts, interface zoom and Reduce
//! motion (System / On / Off). The font rows take any family name, as Desktop's do: one of the
//! faces the app bundles picks it, and any other installed family stands before the default,
//! which Rune loads from the system by name.

pub mod background;
pub mod knobs;
pub mod language;
pub mod text_rendering;

use std::cell::Cell;

use rune::Tx;

use crate::App;
use crate::popup::{self, Menu};

pub use opencode_feature_settings::{CODE_FONTS, ReduceMotion, UI_FONTS, families};

static REDUCED_MOTION: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Process-wide mirror of the active window's effective reduced-motion preference,
/// used by plugin `app` halves where no `&App` is on the stack.
pub(crate) fn reduced_motion_global() -> bool {
    REDUCED_MOTION.load(std::sync::atomic::Ordering::Relaxed) || crate::flag("--reduced-motion")
}

/// Where `App::reduced_motion` comes from: `--reduced-motion`, the setting and macOS's
/// Reduce motion, which only the view can read (`note_system`).
#[derive(Debug, Default)]
pub struct Motion {
    flag: bool,
    system: Cell<bool>,
    applied: bool,
}

impl Motion {
    pub fn new(flag: bool) -> Motion {
        Motion { flag, ..Motion::default() }
    }

    /// The view's reading of the system preference, for the next poll.
    pub fn note_system(&self, on: bool) {
        self.system.set(on);
    }
}

/// The weights the bundled mono faces answer, as Desktop's `@font-face` rules declare them
/// (`packages/app/src/index.css`, `opencode#64797`): OpenMono Regular answers every weight below
/// 600 and OpenMono Bold answers 600 and up. Without them inline code, which Desktop sets at the
/// medium weight 530 (`session-ui/src/components/markdown.css:431-441`), matched the Bold cut.
/// Commit Mono, which Desktop doesn't bundle, splits its Regular and Bold cuts the same way.
pub const FACE_WEIGHTS: &[rune::text::FaceWeights] = &[
    rune::text::FaceWeights { family: "OpenMono", weight: 400.0, range: (100.0, 599.0) },
    rune::text::FaceWeights { family: "OpenMono", weight: 700.0, range: (600.0, 900.0) },
    rune::text::FaceWeights { family: "CommitMono", weight: 400.0, range: (100.0, 599.0) },
    rune::text::FaceWeights { family: "CommitMono", weight: 700.0, range: (600.0, 900.0) },
];

/// One-way launch cache for saved settings and the font families they pick:
/// `Cold -> Booting -> Presented`. While `Booting`, the initial windows' fonts, colour scheme,
/// saved titlebar, and `App::load` share one read of storage. Once the first frame is presented
/// ([`launch_presented`]) or any preference is saved or mutated, it transitions permanently to
/// `Presented` so later windows (including plugin auxiliary windows, which have no `on_ready`
/// hook) always read fresh settings without re-latching a stale copy.
#[derive(Default)]
enum Launch {
    #[default]
    Cold,
    Booting {
        settings: Box<crate::settings::Settings>,
        families: (&'static str, &'static str),
    },
    Presented,
}

static LAUNCH: std::sync::OnceLock<std::sync::Mutex<Launch>> = std::sync::OnceLock::new();

fn launch_cell() -> &'static std::sync::Mutex<Launch> {
    LAUNCH.get_or_init(|| std::sync::Mutex::new(Launch::Cold))
}

/// Interns a CSS family list in a bounded map (`<= 32` custom entries, matching
/// `terminal_preview_family`), returning static slices directly for bundled choices.
fn intern_family(list: String, fallback: &'static str) -> &'static str {
    if let Some(f) = UI_FONTS.iter().chain(CODE_FONTS.iter()).find(|f| f.family == list) {
        return f.family;
    }
    type Map = std::collections::HashMap<String, &'static str>;
    static INTERNED: std::sync::OnceLock<std::sync::Mutex<Map>> = std::sync::OnceLock::new();
    let map = INTERNED.get_or_init(|| std::sync::Mutex::new(Map::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&cached) = guard.get(&list) {
        return cached;
    }
    if guard.len() < 32 {
        let leaked: &'static str = Box::leak(list.clone().into_boxed_str());
        guard.insert(list, leaked);
        return leaked;
    }
    fallback
}

fn families_for(mut settings: crate::settings::Settings) -> (&'static str, &'static str) {
    apply_font_args(&mut settings);
    let (sans, mono) = families(&settings);
    (intern_family(sans, UI_FONTS[0].family), intern_family(mono, CODE_FONTS[0].family))
}

fn with_launch<R>(
    on_booting: impl FnOnce(&crate::settings::Settings, (&'static str, &'static str)) -> R,
    on_presented: impl FnOnce(crate::settings::Settings) -> R,
) -> R {
    {
        let guard = launch_cell().lock().unwrap_or_else(|e| e.into_inner());
        match &*guard {
            Launch::Booting { settings, families } => return on_booting(settings, *families),
            Launch::Presented => {
                drop(guard);
                return on_presented(crate::settings::load());
            }
            Launch::Cold => {}
        }
    }
    let loaded = crate::settings::load();
    let computed = families_for(loaded.clone());
    let mut guard = launch_cell().lock().unwrap_or_else(|e| e.into_inner());
    if matches!(*guard, Launch::Cold) {
        *guard = Launch::Booting { settings: Box::new(loaded), families: computed };
    }
    match &*guard {
        Launch::Booting { settings, families } => on_booting(settings, *families),
        Launch::Presented => {
            drop(guard);
            on_presented(crate::settings::load())
        }
        Launch::Cold => unreachable!(),
    }
}

/// The saved settings for a window setup: cached during `Booting`, read fresh once `Presented`.
pub(crate) fn launch_settings() -> crate::settings::Settings {
    with_launch(|s, _| s.clone(), |s| s)
}

/// Permanently ends the `Booting` cache once the first frame is up or settings are mutated/saved.
pub(crate) fn launch_presented() {
    *launch_cell().lock().unwrap_or_else(|e| e.into_inner()) = Launch::Presented;
}

fn names_commit_mono(list: &str) -> bool {
    list.split(',').any(|family| {
        let family = family.trim().trim_matches(['"', '\'']).trim();
        family.eq_ignore_ascii_case("CommitMono") || family.eq_ignore_ascii_case("Commit Mono")
    })
}

/// Whether `settings` draws UI, code, or the terminal in the bundled Commit Mono cuts.
pub(crate) fn settings_select_commit_mono(settings: &crate::settings::Settings) -> bool {
    let (sans, mono) = families(settings);
    names_commit_mono(&sans)
        || names_commit_mono(&mono)
        || settings.terminal_font == 0
        || names_commit_mono(&settings.terminal_font_name)
}

/// Whether this launch's saved fonts draw in Commit Mono before its first frame: a UI, code, or
/// terminal font naming the bundled cuts (`--ui-font` and `--code-font` count, as they do for a
/// fixture run's defaults).
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn launch_selects_commit_mono() -> bool {
    crate::init_features();
    let mut settings = if crate::arg("--fixture").is_some() { Default::default() } else { launch_settings() };
    apply_font_args(&mut settings);
    settings_select_commit_mono(&settings)
}

/// The families a window opens with: the saved settings (a fixture run's are the defaults),
/// with `--ui-font` and `--code-font` applied as `apply_args` applies them.
pub fn launch_families() -> (&'static str, &'static str) {
    crate::init_features();
    if crate::arg("--fixture").is_some() {
        return families_for(Default::default());
    }
    with_launch(
        |_, families| families,
        |settings| {
            if settings_select_commit_mono(&settings) {
                crate::ensure_commit_mono(None);
            }
            families_for(settings)
        },
    )
}

/// The native window color scheme a window opens with: saved settings (or the default `System`
/// for fixture, demo, and non-live headless runs), with `--scheme` applied as [`apply_args`]
/// applies it.
pub fn launch_color_scheme() -> rune::ColorScheme {
    crate::init_features();
    let scheme = if let Some(name) = crate::arg("--scheme") {
        crate::settings::Scheme::parse(&name)
    } else if crate::arg("--fixture").is_some()
        || crate::demo::requested()
        || (crate::headless() && !crate::flag("--live") && !crate::launch::deferred())
    {
        crate::settings::Scheme::default()
    } else {
        with_launch(|s, _| s.scheme, |s| s.scheme)
    };
    scheme.color_scheme()
}

fn find_bundled_font(fonts: &[opencode_feature_settings::Font], typed: &str) -> Option<usize> {
    let squash = |s: &str| s.chars().filter(|c| !c.is_whitespace()).flat_map(char::to_lowercase).collect::<String>();
    let typed = squash(typed);
    fonts.iter().position(|f| squash(f.name) == typed)
}

/// `--ui-font <name>` and `--code-font <name>` pick a row's font by name ("SF Pro"), clearing any
/// saved custom family name when `name` matches a bundled choice (case- and space-insensitively).
fn apply_font_args(settings: &mut crate::settings::Settings) {
    if let Some(name) = crate::arg("--ui-font") {
        let trimmed = name.trim();
        match if trimmed.is_empty() { Some(0) } else { find_bundled_font(&UI_FONTS, trimmed) } {
            Some(i) => {
                settings.ui_font = i;
                settings.ui_font_name.clear();
            }
            None => {
                settings.ui_font = 0;
                settings.ui_font_name = trimmed.to_owned();
            }
        }
    }
    if let Some(name) = crate::arg("--code-font") {
        let trimmed = name.trim();
        match if trimmed.is_empty() { Some(0) } else { find_bundled_font(&CODE_FONTS, trimmed) } {
            Some(i) => {
                settings.code_font = i;
                settings.code_font_name.clear();
            }
            None => {
                settings.code_font = 0;
                settings.code_font_name = trimmed.to_owned();
            }
        }
    }
}

/// `--color-theme <id>` paints a run in one of Desktop's themes (`themes::all`), `--scheme
/// light|dark|system` in one of its modes; `--ui-font` and `--code-font` pick its fonts;
/// `--text-renderer <name>` sets Text rendering (`text_rendering::TextRenderer::name`).
pub fn apply_args(app: &mut App) {
    let args = rune::extra_args();
    let value = |flag: &str| args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1));
    if let Some(id) = value("--color-theme") {
        app.settings.theme = id.clone();
    }
    if let Some(name) = value("--scheme") {
        app.settings.scheme = crate::settings::Scheme::parse(name);
    }
    if let Some(name) = value("--text-renderer") {
        app.settings.text_renderer = crate::text_rendering::TextRenderer::parse(Some(name));
    }
    apply_font_args(&mut app.settings);
}

/// Picks up a change in macOS's Reduce motion and registers Commit Mono on demand if `TERM_FONT`
/// selects it via the tuning panel.
pub fn poll(s: &mut App, tx: &mut Tx) -> bool {
    if (s.diag.knobs.get(&crate::terminal::TERM_FONT).round() as usize) == 0 {
        crate::ensure_commit_mono(Some(tx));
    }
    let system = s.appearance_state.motion.system.get();
    if system == s.appearance_state.motion.applied {
        return false;
    }
    s.appearance_state.motion.applied = system;
    s.apply_reduce_motion()
}

impl App {
    /// Applies saved appearance settings that live outside `Settings`: the theme, the language,
    /// Reduce motion and the terminal font knob.
    pub fn apply_appearance(&mut self) {
        crate::language::apply(self);
        crate::themes::set_active(&self.settings.theme);
        crate::keymap::overrides::apply(&self.settings.keybinds);
        self.apply_reduce_motion();
        self.diag.knobs.set(&crate::terminal::TERM_FONT, self.settings.terminal_font as f32);
        crate::terminal::set_custom_font(&self.settings.terminal_font_name);
        rune::spell::set_languages(&self.settings.spellcheck_languages);
    }

    /// The terminal's font: choice `i`, or `name`, an installed family, before the default.
    pub fn set_terminal_font(&mut self, i: usize, name: &str, tx: &mut Tx) {
        tx.instant();
        let name = name.to_owned();
        crate::terminal::set_custom_font(&name);
        self.change_settings(|s| {
            s.terminal_font = i;
            s.terminal_font_name = name;
        });
        if settings_select_commit_mono(&self.settings) {
            crate::ensure_commit_mono(Some(tx));
        }
        self.diag.knobs.set(&crate::terminal::TERM_FONT, i as f32);
    }

    /// Switches the UI font in this frame: every window lays its text out again in it.
    pub fn set_ui_font(&mut self, i: usize, tx: &mut Tx) {
        self.set_ui_font_named(i, "", tx);
    }

    /// The UI font: choice `i`, or `name`, an installed family, before the default.
    pub fn set_ui_font_named(&mut self, i: usize, name: &str, tx: &mut Tx) {
        tx.instant();
        let name = name.to_owned();
        self.change_settings(|s| {
            s.ui_font = i.min(UI_FONTS.len() - 1);
            s.ui_font_name = name;
        });
        if settings_select_commit_mono(&self.settings) {
            crate::ensure_commit_mono(Some(tx));
        }
        let (sans, mono) = families(&self.settings);
        tx.set_font_families(sans, mono);
    }

    /// Switches the code font in this frame.
    pub fn set_code_font(&mut self, i: usize, tx: &mut Tx) {
        self.set_code_font_named(i, "", tx);
    }

    /// The code font: choice `i`, or `name`, an installed family, before the default.
    pub fn set_code_font_named(&mut self, i: usize, name: &str, tx: &mut Tx) {
        tx.instant();
        let name = name.to_owned();
        self.change_settings(|s| {
            s.code_font = i.min(CODE_FONTS.len() - 1);
            s.code_font_name = name;
        });
        if settings_select_commit_mono(&self.settings) {
            crate::ensure_commit_mono(Some(tx));
        }
        let (sans, mono) = families(&self.settings);
        tx.set_font_families(sans, mono);
    }

    /// Sets `reduced_motion` from the flag, the setting and the system; true when it changed.
    pub fn apply_reduce_motion(&mut self) -> bool {
        let on = self.appearance_state.motion.flag
            || match self.settings.reduce_motion {
                ReduceMotion::System => self.appearance_state.motion.applied,
                ReduceMotion::On => true,
                ReduceMotion::Off => false,
            };
        REDUCED_MOTION.store(on, std::sync::atomic::Ordering::Relaxed);
        let changed = on != *self.appearance_state.reduced_motion;
        *self.appearance_state.reduced_motion = on;
        changed
    }

    pub fn set_reduce_motion(&mut self, m: ReduceMotion) {
        self.change_settings(|s| s.reduce_motion = m);
        self.apply_reduce_motion();
    }

    /// Every theme in a menu from the Theme row's button, the current one checked.
    pub fn open_theme_menu(&mut self, tx: &mut Tx) {
        let themes = crate::themes::all();
        let menu = Menu::picker(opencode_i18n::t!("settings.general.row.theme.title"), themes.iter().map(|t| (t.id.clone(), t.name.clone())), &themes[crate::themes::index(&self.settings.theme)].id);
        popup::open(self, menu, "theme-select", tx, |s: &mut App, picked, tx| {
            if let Some(id) = picked {
                s.set_theme(id, tx);
            }
        });
    }

    /// Swaps the theme in this frame, as Desktop does: no crossfade.
    pub fn set_theme(&mut self, id: &str, tx: &mut Tx) {
        tx.instant();
        let id = crate::themes::all()[crate::themes::index(id)].id.clone();
        crate::themes::set_active(&id);
        self.change_settings(|s| s.theme = id);
    }
}
