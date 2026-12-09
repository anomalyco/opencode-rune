//! Live look-and-feel sliders: ⌃⌥⌘K, pick a region, drag a knob, and Copy puts the values on the
//! clipboard to paste back to an agent.

use rune::{El, KeyEvent, Tx};
use rune_knobs::{Group, Knob};

use crate::App;
use crate::settings::{Choice as _, Organize, Settings};

#[allow(unused_imports)]
pub use session_view::dock::knobs::{ARRIVE, ARRIVE_SLIDE, FACE_IN, FACE_RISE, FADE_OUT, MORPH_BOUNCE, MORPH_CURVE, MORPH_DURATION, QUESTION_DOCK, QUESTION_MAX};
#[allow(unused_imports)]
pub use session_view::knobs::*;

#[allow(unused_imports)]
pub use opencode_feature_subagents::{CAPSULE_FILL, CAPSULE_RING};

/// The window's animation clock (Desktop's `motionGlobals.speed`): below 1 every animation runs
/// slower. The debug bar's SPEED cell steps it through 0.5x and 0.25x.
pub const SPEED: Knob = Knob::new("Speed", 0.25, 4.0, 1.0).step(0.05).about("Global animation speed");
/// Every animation at a quarter of its speed, on top of Speed (`motionGlobals.slow`).
pub const SLOW: Knob = Knob::choice("Slow motion (0.25x)", &["Off", "On"], 0).about("Run every animation at a quarter speed")
    .hints(&["Use the selected speed", "Slow the selected speed fourfold"]);

// ---- Settings › Experimental live mirrors -----------------------------------------------------
// Single source of truth stays in `Settings` (`settings.json`): these knobs are skipped by
// `persists_knob` and kept in two-way sync via `sync` when `Tracked::version` changes.

pub const EXP_NEW_NAVIGATION: Knob = Knob::choice("New navigation", &["Off", "On"], 0)
    .about("Tabs or one customizable sessions list")
    .hints(&["Off", "On"]);
pub const EXP_TAB_GROUPS: Knob = Knob::choice("Tab groups", &["Off", "On"], 0)
    .about("Group session tabs in vertical sidebar")
    .hints(&["Off", "On"]);
pub const EXP_SIDEBAR_SECTIONS: Knob = Knob::choice("Sidebar sections", &["Off", "On"], 0)
    .about("Multi-select side tabs into collapsible headers")
    .hints(&["Off", "On"]);
pub const EXP_SIDEBAR_ORGANIZE: Knob = Knob::choice(
    "Organize vertical sidebar",
    &["One list", "Customize", "Recent", "Consolidated"],
    0,
)
.label("Vertical sidebar")
.about("How side tabs organize sessions")
.hints(&["One list", "Customize", "Recent", "Consolidated"]);
const EXP_SIDEBAR_ORGANIZE_BASIC: Knob = Knob::choice(
    "Organize vertical sidebar",
    &["One list", "Customize"],
    0,
)
.label("Vertical sidebar")
.about("How side tabs organize sessions")
.hints(&["One list", "Customize"]);
pub const EXP_QUESTION_COMPOSER: Knob = Knob::choice("New question UI", &["Off", "On"], 1)
    .about("Answer questions inline inside the composer")
    .hints(&["Off", "On"]);
pub const EXP_NEW_CODE_MODE_TIMELINE: Knob = Knob::choice("New Code Mode timeline", &["Off", "On"], 0)
    .about("Flatten Code Mode scripts into timeline rows")
    .hints(&["Off", "On"]);
pub const EXP_TIMELINE_TILES: Knob = Knob::choice("Timeline icon tiles", &["Off", "On"], 0)
    .about("Show 22 pt outline timeline icon tiles")
    .hints(&["Off", "On"]);
pub const EXP_READABILITY: Knob = Knob::choice("High-readability timeline", &["Off", "On"], 0)
    .about("Narrower prose measure and tuned typography")
    .hints(&["Off", "On"]);
pub const EXP_SNOOZE_TABS: Knob = Knob::choice("Snooze tabs", &["Off", "On"], 0)
    .about("Temporarily hide tabs from their menu")
    .hints(&["Off", "On"]);
#[cfg(target_os = "macos")]
pub const EXP_STYLED_MENUS: Knob = Knob::choice("Styled menus", &["Off", "On"], 1)
    .about("Draw themed menus instead of native macOS")
    .hints(&["Off", "On"]);
pub const EXP_REWIND: Knob = Knob::choice("Rewind", &["Off", "On"], 1)
    .about("Record the last minute for glitch rewind")
    .hints(&["Off", "On"]);

const ORGANIZE_ALL: &[Organize] = &[Organize::List, Organize::Customize, Organize::Recent, Organize::Consolidated];

struct Mirror {
    knob: &'static Knob,
    enabled: fn(&Settings) -> bool,
    read: fn(&Settings) -> f32,
    write: fn(&mut App, f32, &mut Tx),
    write_cli: fn(&mut App, f32),
}

const fn bool_f32(on: bool) -> f32 {
    if on { 1.0 } else { 0.0 }
}

fn is_on(v: f32) -> bool {
    v > 0.5
}

fn always(_: &Settings) -> bool {
    true
}

fn legacy_sidebar(st: &Settings) -> bool {
    !st.new_navigation_enabled()
}

fn new_nav_available(_: &Settings) -> bool {
    crate::settings::new_navigation::available()
}

fn read_organize(st: &Settings) -> f32 {
    let cur = st.sidebar_organize.effective();
    ORGANIZE_ALL.iter().position(|o| *o == cur).unwrap_or(0) as f32
}

fn resolve_organize(v: f32) -> Option<Organize> {
    let opts = Organize::options();
    let idx = (v.round().max(0.0) as usize).min(opts.len().saturating_sub(1));
    opts.get(idx).copied()
}

fn write_organize(s: &mut App, v: f32, tx: &mut Tx) {
    if let Some(opt) = resolve_organize(v) {
        crate::settings::pages::experimental::pick_organize(s, opt.name(), tx);
    }
}

fn write_organize_cli(s: &mut App, v: f32) {
    if let Some(opt) = resolve_organize(v) {
        s.settings.sidebar_organize = opt;
        *s.layout = crate::layout_state::Shell::at_rest(s.settings.effective_tab_layout());
    }
}

fn write_new_nav_cli(s: &mut App, v: f32) {
    if !crate::settings::new_navigation::available() {
        return;
    }
    let enable = is_on(v);
    if enable && !s.settings.new_navigation.seeded {
        let seeded = crate::settings::new_navigation::seed(
            s.settings.tab_layout,
            s.settings.sidebar_organize,
            s.settings.navigation,
            s.settings.tab_grouping,
            &s.settings.new_navigation,
        );
        s.settings.new_navigation = seeded;
    } else {
        s.settings.new_navigation.enabled = enable;
    }
    *s.layout = crate::layout_state::Shell::at_rest(s.settings.effective_tab_layout());
}

#[cfg(target_os = "macos")]
const MIRRORED_LEN: usize = 11;
#[cfg(not(target_os = "macos"))]
const MIRRORED_LEN: usize = 10;

/// Order matters: `New navigation` runs before the legacy sidebar controls so turning it off in
/// the same tick (e.g. Undo) unlocks them before their values are reconciled.
const MIRRORED: [Mirror; MIRRORED_LEN] = [
    Mirror {
        knob: &EXP_NEW_NAVIGATION,
        enabled: new_nav_available,
        read: |st| bool_f32(st.new_navigation.enabled),
        write: |s, v, tx| crate::settings::pages::experimental::set_new_navigation(s, is_on(v), tx),
        write_cli: write_new_nav_cli,
    },
    Mirror {
        knob: &EXP_TAB_GROUPS,
        enabled: legacy_sidebar,
        read: |st| bool_f32(st.tab_groups()),
        write: |s, v, _| s.change_settings(|x| x.tab_groups = Some(is_on(v))),
        write_cli: |s, v| s.settings.tab_groups = Some(is_on(v)),
    },
    Mirror {
        knob: &EXP_SIDEBAR_SECTIONS,
        enabled: legacy_sidebar,
        read: |st| bool_f32(st.sidebar_sections()),
        write: |s, v, _| s.change_settings(|x| x.sidebar_sections = Some(is_on(v))),
        write_cli: |s, v| s.settings.sidebar_sections = Some(is_on(v)),
    },
    Mirror {
        knob: &EXP_SIDEBAR_ORGANIZE,
        enabled: legacy_sidebar,
        read: read_organize,
        write: write_organize,
        write_cli: write_organize_cli,
    },
    Mirror {
        knob: &EXP_QUESTION_COMPOSER,
        enabled: |_| crate::settings::question_composer_available(),
        read: |st| bool_f32(st.question_composer()),
        write: |s, v, _| s.change_settings(|x| x.question_composer = Some(is_on(v))),
        write_cli: |s, v| s.settings.question_composer = Some(is_on(v)),
    },
    Mirror {
        knob: &EXP_NEW_CODE_MODE_TIMELINE,
        enabled: always,
        read: |st| bool_f32(st.new_code_mode_timeline()),
        write: |s, v, _| s.change_settings(|x| x.new_code_mode_timeline = Some(is_on(v))),
        write_cli: |s, v| s.settings.new_code_mode_timeline = Some(is_on(v)),
    },
    Mirror {
        knob: &EXP_TIMELINE_TILES,
        enabled: always,
        read: |st| bool_f32(st.timeline_tiles()),
        write: |s, v, _| s.change_settings(|x| x.timeline_tiles = Some(is_on(v))),
        write_cli: |s, v| s.settings.timeline_tiles = Some(is_on(v)),
    },
    Mirror {
        knob: &EXP_READABILITY,
        enabled: always,
        read: |st| bool_f32(st.readability()),
        write: |s, v, _| s.change_settings(|x| x.readability = Some(is_on(v))),
        write_cli: |s, v| s.settings.readability = Some(is_on(v)),
    },
    Mirror {
        knob: &EXP_SNOOZE_TABS,
        enabled: always,
        read: |st| bool_f32(st.snooze_tabs()),
        write: |s, v, _| s.change_settings(|x| x.snooze_tabs = Some(is_on(v))),
        write_cli: |s, v| s.settings.snooze_tabs = Some(is_on(v)),
    },
    #[cfg(target_os = "macos")]
    Mirror {
        knob: &EXP_STYLED_MENUS,
        enabled: always,
        read: |st| bool_f32(st.styled_menus()),
        write: |s, v, _| s.change_settings(|x| x.styled_menus = Some(is_on(v))),
        write_cli: |s, v| s.settings.styled_menus = Some(is_on(v)),
    },
    Mirror {
        knob: &EXP_REWIND,
        enabled: always,
        read: |st| bool_f32(st.record_glitches),
        write: |s, v, _| s.change_settings(|x| x.record_glitches = is_on(v)),
        write_cli: |s, v| s.settings.record_glitches = is_on(v),
    },
];

fn find_mirror(knob: &Knob) -> Option<&'static Mirror> {
    MIRRORED.iter().find(|m| m.knob.name == knob.name)
}

fn experimental_group(legacy: bool) -> Group {
    let mut list = Vec::with_capacity(MIRRORED_LEN + 2);
    if crate::settings::new_navigation::available() {
        list.push(EXP_NEW_NAVIGATION);
    }
    if legacy {
        list.push(EXP_TAB_GROUPS);
        list.push(EXP_SIDEBAR_SECTIONS);
        list.push(if Organize::options().len() > 2 {
            EXP_SIDEBAR_ORGANIZE
        } else {
            EXP_SIDEBAR_ORGANIZE_BASIC
        });
    }
    if crate::settings::question_composer_available() {
        list.push(EXP_QUESTION_COMPOSER);
    }
    list.push(EXP_NEW_CODE_MODE_TIMELINE);
    list.push(EXP_TIMELINE_TILES);
    list.push(EXP_READABILITY);
    list.push(EXP_SNOOZE_TABS);
    #[cfg(target_os = "macos")]
    list.push(EXP_STYLED_MENUS);
    list.push(EXP_REWIND);
    // Merge `session_view::knobs::EXPERIMENTS` so the panel has one Experimental group.
    list.push(SOURCES_ENABLED);
    list.push(SOURCES_ICONS);
    Group::new("Experimental", "window", Box::leak(list.into_boxed_slice()))
}

/// Per-window persistence and settings-mirror state for `s.diag.knobs`: last synced
/// `(cell_id, version)` stamps so idle frames do zero work, plus launch CLI overrides (`--knob`,
/// `--preset`, `--table-look`) so one-shot launch flags never leak to disk unless the user moves
/// a knob off its CLI value.
#[derive(Default)]
pub(crate) struct SavedKnobs {
    synced: std::cell::Cell<(u32, u64)>,
    mirror_knobs: std::cell::Cell<(u32, u64)>,
    mirror_settings: std::cell::Cell<(u32, u64)>,
    mirrored: std::cell::Cell<Option<[f32; MIRRORED_LEN]>>,
    cli: Vec<(&'static str, &'static str, f32)>,
}

pub(crate) static SAVED_KNOBS: opencode_kernel::Slot<SavedKnobs> = opencode_kernel::Slot::new();

const STORAGE_KEY: &str = "knobs";

/// What the window's animation clock runs at, from Speed and Slow motion.
pub fn time_scale(s: &App) -> f32 {
    s.diag.knobs.get(&SPEED) * if s.diag.knobs.get(&SLOW) > 0.5 { 0.25 } else { 1.0 }
}

/// Every knob group in canonical panel order. Each group stays defined in the module it tunes;
/// listing them explicitly instead of using `rune_register` keeps the registry populated on
/// `wasm32` too, where `linkme` falls back to an empty slice.
const GROUPS: &[Group] = &[
    Group::new("Global", "window", &[SPEED, SLOW]),
    Group::new("Composer", "composer", &[CAPSULE_FILL, CAPSULE_RADIUS, CAPSULE_RING, JUMP_PLACE, COMPOSER_FADE]),
    session_view::knobs::CHROME,
    QUESTION_DOCK,
    TIMELINE_GROUP,
    TILES,
    TABLES,
    crate::disclosure::GROUP,
    WORKING,
    crate::terminal::TERMINAL_GROUP,
    crate::title_change::TITLE,
    crate::compaction::GROUP,
    crate::copied::GROUP,
    crate::popover::motion::GROUP,
    crate::stream_pace::GROUP,
    crate::todos::GROUP,
    crate::plugin_host::ui::titlebar_pill::GROUP,
    crate::location_missing::faces::GROUP,
    crate::quote::place::GROUP,
    session_view::experiments::GROUP,
    crate::icons::GROUP,
    crate::view::sidebar::PEEK_KNOBS,
    crate::view::sidebar::tab_groups::look::SIDE_TABS,
];

fn build_groups(legacy_sidebar: bool) -> Vec<Group> {
    let mut all = Vec::with_capacity(GROUPS.len() + 1);
    all.push(GROUPS[0]);
    all.push(experimental_group(legacy_sidebar));
    all.extend_from_slice(&GROUPS[1..]);
    all
}

/// The knob groups the panel shows, in order. Each is defined in the module it tunes.
pub fn groups() -> &'static [Group] {
    static ALL: std::sync::OnceLock<Vec<Group>> = std::sync::OnceLock::new();
    ALL.get_or_init(|| build_groups(true))
}

/// Active knob groups for `s`: hides legacy sidebar experiments while `New navigation` is on,
/// matching `Settings › Experimental`.
fn visible_groups(s: &App) -> &'static [Group] {
    if !s.settings.new_navigation_enabled() {
        return groups();
    }
    static NEW_NAV: std::sync::OnceLock<Vec<Group>> = std::sync::OnceLock::new();
    NEW_NAV.get_or_init(|| build_groups(false))
}

fn persists_knob(group: &Group, knob: &Knob) -> bool {
    group.name != "Global" && knob.name != crate::terminal::TERM_FONT.name && find_mirror(knob).is_none()
}

fn synced_mark(s: &App) -> (u32, u64) {
    (rune::Tracked::id(&s.diag.knobs), rune::Tracked::version(&s.diag.knobs))
}

fn settings_mark(s: &App) -> (u32, u64) {
    (rune::Tracked::id(&s.settings), rune::Tracked::version(&s.settings))
}

fn read_mirrored(st: &Settings) -> [f32; MIRRORED_LEN] {
    std::array::from_fn(|i| (MIRRORED[i].read)(st))
}

fn mirror_set(s: &mut App, knob: &Knob, want: f32) -> bool {
    let want = want.clamp(knob.min, knob.max);
    if (rune::Tracked::untracked(&s.diag.knobs).get(knob) - want).abs() <= 1e-4 {
        return false;
    }
    if (want - knob.default).abs() <= 1e-4 {
        s.diag.knobs.values.remove(knob.name);
    } else {
        s.diag.knobs.set(knob, want);
    }
    true
}

/// Copies `Settings › Experimental` values into `s.diag.knobs` without touching disk.
pub fn pull_settings(s: &mut App) -> bool {
    if !cfg!(feature = "knobs") {
        return false;
    }
    let vals = read_mirrored(rune::Tracked::untracked(&s.settings));
    let mut changed = false;
    for (entry, val) in MIRRORED.iter().zip(vals) {
        if mirror_set(s, entry.knob, val) {
            changed = true;
        }
    }
    changed
}

fn mark_mirror_synced(s: &App) {
    let saved = s.kernel.slots.untracked(&SAVED_KNOBS);
    saved.mirror_knobs.set(synced_mark(s));
    saved.mirror_settings.set(settings_mark(s));
    saved.mirrored.set(Some(read_mirrored(rune::Tracked::untracked(&s.settings))));
}

/// Two-way sync between the `Experimental` knob group and `s.settings`. Zero idle-frame cost:
/// returns immediately when neither `s.diag.knobs` nor `s.settings` changed version.
pub fn sync(s: &mut App, tx: &mut Tx) -> bool {
    if !cfg!(feature = "knobs") {
        return false;
    }
    let km = synced_mark(s);
    let sm = settings_mark(s);
    let saved = s.kernel.slots.untracked(&SAVED_KNOBS);
    let Some(mut prev) = saved.mirrored.get() else {
        let changed = pull_settings(s);
        mark_mirror_synced(s);
        if changed {
            tx.instant();
        }
        return changed;
    };
    let knobs_dirty = saved.mirror_knobs.get() != km;
    let settings_dirty = saved.mirror_settings.get() != sm;
    if !knobs_dirty && !settings_dirty {
        return false;
    }

    let mut changed = false;
    let persist_was_clean = saved.synced.get() == km;
    let mut only_pulled = true;

    for (i, entry) in MIRRORED.iter().enumerate() {
        let st_val = (entry.read)(rune::Tracked::untracked(&s.settings));
        let k_val = rune::Tracked::untracked(&s.diag.knobs).get(entry.knob);
        let st_moved = settings_dirty && (st_val - prev[i]).abs() > 1e-4;
        let k_moved = knobs_dirty && (k_val - prev[i]).abs() > 1e-4;

        if st_moved {
            if mirror_set(s, entry.knob, st_val) {
                changed = true;
            }
            prev[i] = st_val;
        } else if k_moved {
            only_pulled = false;
            if (entry.enabled)(rune::Tracked::untracked(&s.settings)) {
                (entry.write)(s, k_val, tx);
                let after = (entry.read)(rune::Tracked::untracked(&s.settings));
                if (after - k_val).abs() > 1e-4 {
                    mirror_set(s, entry.knob, after);
                }
                prev[i] = after;
                changed = true;
            } else {
                if mirror_set(s, entry.knob, st_val) {
                    changed = true;
                }
                prev[i] = st_val;
            }
        }
    }

    let final_km = synced_mark(s);
    let final_sm = settings_mark(s);
    let saved = s.kernel.slots.untracked(&SAVED_KNOBS);
    saved.mirror_knobs.set(final_km);
    saved.mirror_settings.set(final_sm);
    saved.mirrored.set(Some(prev));
    if persist_was_clean && only_pulled {
        saved.synced.set(final_km);
    }
    if changed {
        tx.instant();
    }
    changed
}

fn stored_value(knobs: &rune_knobs::Knobs, knob: &Knob) -> f32 {
    if cfg!(feature = "knobs") {
        knobs.get(knob)
    } else {
        knobs.values.get(knob.name).copied().unwrap_or(knob.default)
    }
}

fn note_cli_override(s: &mut App, group: &Group, knob: &Knob) {
    if !persists_knob(group, knob) {
        return;
    }
    let knobs = rune::Tracked::untracked(&s.diag.knobs);
    let val = stored_value(knobs, knob);
    let cli = &mut s.kernel.slots.get_mut(&SAVED_KNOBS).cli;
    if let Some(entry) = cli.iter_mut().find(|(g, k, _)| *g == group.name && *k == knob.name) {
        entry.2 = val;
    } else {
        cli.push((group.name, knob.name, val));
    }
}

fn set_cli_knob(s: &mut App, group: &Group, knob: &Knob, value: f32) {
    if let Some(entry) = find_mirror(knob) {
        if (entry.enabled)(rune::Tracked::untracked(&s.settings)) {
            (entry.write_cli)(s, value);
            let after = (entry.read)(rune::Tracked::untracked(&s.settings));
            mirror_set(s, entry.knob, after);
        }
        return;
    }
    s.diag.knobs.set(knob, value);
    note_cli_override(s, group, knob);
}

/// Restores saved non-default ⌃⌥⌘K knob overrides from `rune.dev` (`knobs`) on live launches.
pub fn restore(s: &mut App) {
    if let Some(serde_json::Value::Object(map)) = crate::storage::json(crate::storage::DEV, STORAGE_KEY) {
        for g in groups() {
            for knob in g.knobs {
                if persists_knob(g, knob)
                    && let Some(v) = map.get(knob.name).and_then(serde_json::Value::as_f64)
                {
                    s.diag.knobs.set(knob, v as f32);
                }
            }
        }
    }
    mark_synced(s);
}

/// Marks the current `s.diag.knobs` and `s.settings` versions as synced so startup CLI overrides
/// apply only to this run without overwriting saved overrides on disk.
pub fn mark_synced(s: &App) {
    s.kernel.slots.untracked(&SAVED_KNOBS).synced.set(synced_mark(s));
    mark_mirror_synced(s);
}

/// Saves non-default ⌃⌥⌘K knob overrides to `rune.dev` (`knobs`) when `s.diag.knobs` changes,
/// skipping Settings-mirrored experimental knobs and any knob still at its launch CLI override
/// (`--knob`, `--preset`, `--table-look`). `Reset` (returning knobs to defaults) deletes the
/// stored entry cleanly.
pub fn persist(s: &App) {
    let mark = synced_mark(s);
    let saved = s.kernel.slots.untracked(&SAVED_KNOBS);
    if saved.synced.get() == mark {
        return;
    }
    saved.synced.set(mark);
    let knobs = rune::Tracked::untracked(&s.diag.knobs);
    let mut out = serde_json::Map::new();
    for g in groups() {
        for knob in g.knobs {
            if !persists_knob(g, knob) {
                continue;
            }
            let v = stored_value(knobs, knob);
            if !v.is_finite()
                || (v - knob.default).abs() <= 1e-4
                || saved
                    .cli
                    .iter()
                    .any(|(cg, ck, cv)| *cg == g.name && *ck == knob.name && (v - *cv).abs() <= 1e-4)
            {
                continue;
            }
            if let Some(num) = serde_json::Number::from_f64(f64::from(v)) {
                out.insert(knob.name.to_owned(), serde_json::Value::Number(num));
            }
        }
    }
    if out.is_empty() {
        crate::storage::delete(crate::storage::DEV, STORAGE_KEY);
    } else {
        crate::storage::set_json(crate::storage::DEV, STORAGE_KEY, &serde_json::Value::Object(out));
    }
}

/// Applies `--table-look <name>` at launch without persisting the one-shot CLI choice.
pub fn apply_table_look(s: &mut App, name: &str) {
    use opencode_ui::readability::TableLook;
    let idx = match TableLook::parse(name) {
        TableLook::Flat => 0.0,
        TableLook::ConsoleV2 => 1.0,
        TableLook::TonalTray => 2.0,
        TableLook::Hairline => 3.0,
        TableLook::LegacyTray => {
            opencode_ui::readability::set_default_table_look(TableLook::LegacyTray);
            return;
        }
    };
    set_cli_knob(s, &TABLES, &TABLE_SURFACE, idx);
}

/// Applies a Question dock preset by name (`--preset` on the command line); "Desktop" is
/// the defaults.
pub fn apply_preset(s: &mut App, name: &str) {
    let Some(g) = groups().iter().find(|g| g.name == "Question dock") else { return };
    let name = if name.eq_ignore_ascii_case("desktop") { "Default" } else { name };
    if s.diag.knobs.preset(g, name).is_none() {
        return;
    }
    s.diag.knobs.apply(g, name);
    for knob in g.knobs {
        note_cli_override(s, g, knob);
    }
}

/// Sets one knob from `--knob <name>=<value>`: `name` is its key (`Sources`) or its panel label,
/// `value` a choice's label (`On`) or a number. An unknown knob or value changes nothing.
pub fn apply_arg(s: &mut App, pair: &str) {
    let Some((name, value)) = pair.split_once('=') else { return };
    let found = groups()
        .iter()
        .flat_map(|g| g.knobs.iter().map(move |k| (g, k)))
        .find(|(_, k)| k.name.eq_ignore_ascii_case(name) || k.label.eq_ignore_ascii_case(name));
    let Some((group, knob)) = found else { return };
    let v = knob
        .labels
        .iter()
        .position(|l| l.eq_ignore_ascii_case(value))
        .map(|i| i as f32)
        .or_else(|| value.parse::<f32>().ok().filter(|x| x.is_finite()));
    if let Some(v) = v {
        set_cli_knob(s, group, knob, v);
    }
}

/// Toggles the ⌃⌥⌘K tuning layer when built with the `knobs` feature.
pub fn toggle(s: &mut App, tx: &mut Tx) -> bool {
    if !cfg!(feature = "knobs") {
        return false;
    }
    sync(s, tx);
    s.diag.knobs.toggle();
    tx.instant();
    true
}

/// Closes an open knobs dropdown/picker menu first, then the tuning layer itself, on unmodified
/// `Escape`.
pub fn escape(s: &mut App, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if !cfg!(feature = "knobs")
        || ev.key != rune::Key::Escape
        || !s.diag.knobs.open
        || ev.mods.cmd
        || ev.mods.alt
        || ev.mods.ctrl
        || ev.mods.shift
    {
        return false;
    }
    if !rune_knobs::key(&mut s.diag.knobs, ev) {
        return false;
    }
    tx.instant();
    true
}

/// ⌃⌥⌘K (`Ctrl+Alt+Shift+K` on Windows and Linux) toggles the layer; Esc closes an open knobs
/// menu first, then the layer.
pub fn key(s: &mut App, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if !cfg!(feature = "knobs") {
        return false;
    }
    if crate::keymap::Bind::Knobs.matches_tx(ev, tx) {
        return toggle(s, tx);
    }
    escape(s, ev, tx)
}

pub fn layer(s: &App, dark: bool) -> El {
    let style = if dark { rune_knobs::Style::dark() } else { rune_knobs::Style::light() };
    rune_knobs::layer(&s.diag.knobs, visible_groups(s), style, |s: &mut App| &mut s.diag.knobs)
}
