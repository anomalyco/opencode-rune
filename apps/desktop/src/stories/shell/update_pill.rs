//! Storybook stages for the Updater's pill. `Components/Update pill`: the titlebar's 20 pt pill
//! at the end of a titlebar strip and the sidebar footer's 28 pt one, the pointer's to hover. H
//! and T hover one, L leaves, C holds the hovered one down, B lets go and installs, A makes both
//! arrive again and X finishes installing. A press installs: the pill goes busy and its comet
//! loads.
//!
//! `--playground 'Components/Update pill' --script apps/desktop/scripts/update-pill.json` hovers,
//! holds and installs each in turn.

use rune::{El, Play, Tx, col, row};

use crate::App;
use crate::palette::Pal;
use crate::plugin_host::ui::titlebar_pill::{self, DOWNLOAD, Pill};
use crate::stories::{Story, Trigger, replay, stage};

const SIDE: &str = "story-update-side";
const TOP: &str = "story-update-top";

const KNOBS: &[rune_knobs::Group] = &[titlebar_pill::GROUP];

const VARIANTS: &[(&str, usize)] = &[("Ready", 0), ("Installing", 1)];

const KEYS: &[Trigger] = &[
    replay(|s, play| remount(s, play)),
    Trigger { key: 'h', label: "Hover the sidebar's", run: |s, play| enter(s, SIDE, play) },
    Trigger { key: 't', label: "Hover the titlebar's", run: |s, play| enter(s, TOP, play) },
    Trigger { key: 'l', label: "Leave", run: leave },
    Trigger { key: 'c', label: "Hold it down", run: charge },
    Trigger { key: 'b', label: "Let go: install", run: let_go },
    Trigger { key: 'a', label: "Arrive again", run: |s, play| { *s.fixture_run.variant = 0; remount(s, play); } },
    Trigger { key: 'x', label: "Finish installing", run: |s, _| *s.fixture_run.variant = 0 },
];

/// Both pills mount afresh, preserving the selected variant so Installing stays Installing.
fn remount(s: &mut App, tx: &mut Tx) {
    s.plugins.titlebar_hover = None;
    for key in [SIDE, TOP] {
        s.plugins.titlebar_ignition.entry(key).or_default().rearrive();
    }
    tx.instant();
}

fn enter(s: &mut App, key: &'static str, play: &mut Play<App>) {
    leave(s, play);
    titlebar_pill::hover(s, key, true, busy(s), play);
}

fn leave(s: &mut App, play: &mut Play<App>) {
    if let Some(key) = s.plugins.titlebar_hover {
        titlebar_pill::hover(s, key, false, busy(s), play);
    }
}

fn charge(s: &mut App, play: &mut Play<App>) {
    let key = s.plugins.titlebar_hover.unwrap_or(SIDE);
    titlebar_pill::press(s, key, play);
}

fn let_go(s: &mut App, play: &mut Play<App>) {
    let key = s.plugins.titlebar_hover.unwrap_or(SIDE);
    titlebar_pill::release(s, key, true, play);
    install(s, play);
}

fn install(s: &mut App, _: &mut Tx) {
    *s.fixture_run.variant = 1;
}

fn busy(s: &App) -> bool {
    *s.fixture_run.variant == 1
}

fn pill(s: &App, p: &Pal, key: &'static str, vertical: bool) -> El {
    let pill = Pill { key, label: "Update".into(), title: Some("Restart to update".into()), icon: &DOWNLOAD, busy: busy(s) };
    titlebar_pill::view(s, p, vertical, pill, Some(install)).enter_in_instant()
}

/// A titlebar strip with the pill 12 before its end, over a sidebar's foot with the pill 8 in.
fn view(s: &App, p: &Pal) -> El {
    let top = row().key("story-update-titlebar").w(420.0).h(40.0).justify_end().center_y().pr(12.0).fill(p.bg_deep).child(pill(s, p, TOP, false));
    let side = col().key("story-update-sidebar").w(240.0).h(96.0).justify_end().items_start().padding(8.0).fill(p.bg_deep).child(pill(s, p, SIDE, true));
    col().key("story-update-pill").gap(56.0).pt(64.0).pb(40.0).px(24.0).items_center().child(top).child(side)
}

rune_register::register!(crate::stories::STORY_LIST: Story = [
    Story { path: "Components/Update pill", scene: |s| stage(s, view), knobs: KNOBS, keys: KEYS, variants: VARIANTS },
]);