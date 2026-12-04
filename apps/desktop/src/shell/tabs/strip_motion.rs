//! A tab that leaves or comes back with its page moves after the page does. Opening a page
//! lands at once (`jump::settle` keeps the reader's place) and lands every motion running in
//! that frame, the strip's too, so a tab would be gone or back in one frame. So the page changes
//! first and the strip a moment later, on its own springs. Archive: the page moves off the tab,
//! then the tab fades and its slot closes, the tabs below gliding up (Rune's strip gives every
//! tab `Transition::hold_layout`). Undo: the tab's page opens with the tab held out of the
//! strip, then its slot opens and it fades in. Under Reduce Motion the tab only fades.

use opencode_kernel::{Feature, KernelBuilder, Slot};
use rune::{AnimExt as _, Tx};

use crate::App;
use crate::pickers::PickerHost as _;
use crate::tabs::Tab;

/// The strip's half of a change whose page went first.
#[derive(Default)]
pub struct Pending {
    /// Tabs to close, their pages already left.
    close: Vec<String>,
    /// Tabs back in the list whose pages opened, kept out of the strip until they move in.
    coming: Vec<String>,
    /// When the page changed.
    at: f64,
}

pub static STRIP_MOTION: Slot<Pending> = Slot::new();

/// How long the strip waits on the page: past the frames its opening settles in.
const AFTER_PAGE: f64 = 0.05;
/// The tab's slot closes once its fade is under way.
const FADE_FIRST: f32 = 0.08;

pub struct StripMotionFeature;

impl Feature<App> for StripMotionFeature {
    fn id(&self) -> &'static str {
        "feature.strip-motion"
    }

    fn register(&self, builder: &mut KernelBuilder<App>) {
        builder.register_slot(&STRIP_MOTION);
        builder.schedule(crate::tick::stage::REACT_SHELL, "strip-motion.poll", |s, _, tx| poll(s, tx));
    }
}

/// Closes archived session's tab `uid`: its page goes now, the tab a moment later.
pub(crate) fn close(s: &mut App, uid: &str, tx: &mut Tx) {
    if s.current_tab().as_deref() == Some(uid) {
        match s.next_tab_after_closing(uid) {
            Some(next) => s.select_tab(&next, tx),
            None => {
                s.close_picker(false);
                s.go_home(tx);
                tx.blur();
            }
        }
    }
    later(s, tx).close.push(uid.to_owned());
}

/// Puts session `id`'s closed tab back and opens it, as Undo does: the page now, the tab a
/// moment later.
pub(crate) fn reopen(s: &mut App, id: &str, tx: &mut Tx) {
    let Some(uid) = s.put_back_closed(id) else { return };
    later(s, tx).coming.push(uid.clone());
    s.select_tab(&uid, tx);
}

/// Puts session `id`'s closed tab back behind the page, as Undo does for a tab that wasn't
/// shown: the page stays, and the tab moves in a moment later.
pub(crate) fn put_back(s: &mut App, id: &str, tx: &mut Tx) {
    let Some(uid) = s.put_back_closed(id) else { return };
    later(s, tx).coming.push(uid);
}

/// Whether `tab` is back in the list but not yet in the strip.
pub(crate) fn coming(s: &App, tab: &Tab) -> bool {
    let pending = s.kernel.slots.get(&STRIP_MOTION);
    !pending.coming.is_empty() && pending.coming.contains(&tab.uid())
}

fn later<'a>(s: &'a mut App, tx: &mut Tx) -> &'a mut Pending {
    let now = *s.clock;
    tx.wake_after(std::time::Duration::from_secs_f64(AFTER_PAGE));
    let pending = s.kernel.slots.get_mut(&STRIP_MOTION);
    pending.at = now;
    pending
}

fn poll(s: &mut App, tx: &mut Tx) -> bool {
    let pending = s.kernel.slots.untracked(&STRIP_MOTION);
    if pending.close.is_empty() && pending.coming.is_empty() {
        return false;
    }
    let wait = pending.at + AFTER_PAGE - *s.clock;
    if wait > 0.0 {
        tx.wake_after(std::time::Duration::from_secs_f64(wait));
        return false;
    }
    let Pending { close, coming, .. } = std::mem::take(s.kernel.slots.get_mut(&STRIP_MOTION));
    let mut moved = !coming.is_empty();
    for uid in close {
        // Its archive refused and put back meanwhile (`archive_moves`): the tab stays.
        let kept = s.tabs.iter().find(|t| t.uid() == uid).is_some_and(|t| s.session(&t.id).is_some_and(|i| i.archived.is_none()));
        if kept {
            continue;
        }
        // Shown again meanwhile, it closes as a tab does.
        moved |= s.current_tab().as_deref() != Some(uid.as_str());
        s.close_tab(&uid, tx);
    }
    // `close_tab` lands at once, as a tab closed with its ✕ goes; these move. A tab coming in
    // has its slot open at once, under its fade.
    if moved {
        tx.animated();
        let delay = if coming.is_empty() { FADE_FIRST } else { 0.0 };
        tx.motion_curve(rune::tok::motion::GLIDE.delay(delay));
    }
    true
}

impl App {
    /// The tab to show when `uid` closes: the next in its group or section, else the next
    /// shown one after it, else before it.
    pub(crate) fn next_tab_after_closing(&self, uid: &str) -> Option<String> {
        let i = self.tab_at(uid)?;
        crate::tabs::groups::next_visible_after_closing(self, uid)
            .or_else(|| crate::tabs::sections::next_visible_after_closing(self, uid))
            .or_else(|| {
                let shown = |t: &&Tab| self.tab_visible(t);
                self.tabs[i + 1..].iter().find(shown).or_else(|| self.tabs[..i].iter().rev().find(shown)).map(Tab::uid)
            })
    }
}
