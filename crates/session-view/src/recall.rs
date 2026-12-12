//! Where each session's timeline was being read, so switching back lands on it again, as
//! Desktop keeps a session's detached timeline alive (`session/timeline/cache.ts`).
//!
//! The timeline writes where it last drew its viewport and each row, and which rows showed, at
//! no cost to a scroll (`El::drawn_rect_into`, `El::on_visible_rows`). The place is the first
//! row showing under the viewport's top and how far above that top it starts, so what lands
//! below it while you're away doesn't move what you were reading.
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use rustc_hash::FxHashMap;

static NEXT_MARK_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_MARKS_ID: AtomicU64 = AtomicU64::new(1);

use rune::{El, Live};

/// Each session's last drawn timeline.
#[derive(Default)]
pub struct Recall {
    marks: RefCell<FxHashMap<String, Rc<Marks>>>,
}

/// How many row handles a timeline keeps once it grows past [`ROWS_MAX`]: the newest it drew.
const ROWS_KEPT: usize = 256;
/// The row handles a timeline holds before it lets the oldest go.
const ROWS_MAX: usize = 2 * ROWS_KEPT;

/// Each row's drawn rect, and when it was last built or shown (`touched`).
type RowMarks = FxHashMap<String, RowMark>;

/// The step a staged tall-group rise last showed, and the rise it belongs to.
struct TailSight {
    session: String,
    group: String,
    skip: usize,
    generation: u64,
    /// The first overlapping step, then the first wholly visible below sticky chrome.
    pair: [Option<String>; 2],
}

/// How long a settle's no-growth prepend stays scoped to its group: long enough to cover the
/// commit that builds the full list, short enough never to snap a later change.
const TAIL_GROWTH_SECS: f64 = 0.10;

struct RowMark {
    id: u64,
    // Never replaced or zeroed: reading anchors always see the last presented rect.
    drawn: Live<[f32; 4]>,
    target: Live<[f32; 4]>,
    touched: u64,
    shape: Option<u64>,
}

/// One timeline's last drawn frame.
pub struct Marks {
    id: u64,
    view: Live<[f32; 4]>,
    stack: Live<[f32; 4]>,
    header_h: Cell<f32>,
    at_top: Cell<bool>,
    /// The step a staged `OpeningTail` group shows under the sticky chrome, recorded from the
    /// rows the frame actually draws, so settling holds a visible step (never the first planned
    /// key, which may sit above the header or be unmounted).
    tail_sight: RefCell<Option<TailSight>>,
    /// Bumped whenever a group's staged rise starts afresh (a new skip or session), so a sight
    /// from an earlier rise can never settle the current one.
    tail_generation: Cell<u64>,
    /// The group whose prepended prefix lands without height growth, and when that window ends:
    /// scoped to the group's own reconciliation instead of a transaction-wide `instant()`.
    tail_growth: RefCell<Option<(String, f64)>>,
    /// Each row's drawn rect, and when it was last built or shown (`touched`), so the rows a
    /// virtual list still mounts above and below the viewport keep theirs.
    rows: RefCell<RowMarks>,
    touched: Cell<u64>,
    /// Monotonic counter bumped whenever any shaped row mark is rotated/cleared, changes target
    /// width/height, or is evicted from the LRU. Paired with `id` so `forget`/`retain` followed
    /// by recreation produces a distinct stamp.
    resting_gen: Rc<Cell<u64>>,
    visible: RefCell<Vec<String>>,
    /// The scrollport's direct root facts from its last build ([`ScrollFacts`]).
    facts: Cell<ScrollFacts>,
    /// Opt-in perf probe baseline: `stack` top under `view` top on the last probed frame (`NaN`
    /// until probed), so the probe reads movement from rects the frame already wrote.
    probe_top: Cell<f32>,
}

/// Direct structural facts of a timeline scrollport, one bit each, written once per build
/// (`timeline::timeline`) and read only by the desktop's opt-in fast-scroll veto probe. They name
/// what the scrollport *has*, never whether a retained fast path would pass: capture-only
/// predicates (painted coverage, emitted instances, effects) are not observable here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScrollFacts(pub u16);

impl ScrollFacts {
    /// `ScrollSpec { stick_bottom: true }` on the scrollport root.
    pub const STICK_BOTTOM: u16 = 1;
    /// A configured `ScrollFade` (the bottom fade, with or without a header).
    pub const FADE: u16 = 1 << 1;
    /// The identity header: a sticky child under the viewport, with a top fade below it.
    pub const STICKY_HEADER: u16 = 1 << 2;
    /// An `on_scroll_offset` observer on the scrollport root (paging and message nav).
    pub const ROOT_OBSERVER: u16 = 1 << 3;
    /// An `on_visible_rows` observer on the row stack.
    pub const ROWS_OBSERVER: u16 = 1 << 4;
    /// The row stack is built eagerly (`EAGER_ROWS`), not as a virtual list.
    pub const EAGER_LIST: u16 = 1 << 5;
    /// No row list at all (loading, or a partial output preview).
    pub const NO_LIST: u16 = 1 << 6;
    /// A nested scroller inside the scrollport (the partial output preview).
    pub const NESTED_SCROLLER: u16 = 1 << 7;
    /// Older messages still to land above (the `above` spacer is mounted).
    pub const MORE_ABOVE: u16 = 1 << 8;
    /// Set on every build, so an unbuilt scrollport is never read as "no blockers".
    pub const BUILT: u16 = 1 << 15;

    /// The facts of `timeline::timeline`'s scrollport: always `stick_bottom` with a fade.
    /// `list`: `None` without rows, `Some(eager)` with them (rows always get a visible-rows observer).
    pub fn timeline(
        header: bool,
        list: Option<bool>,
        nested: bool,
        more_above: bool,
        observer: bool,
    ) -> Self {
        let flag = |on: bool, bit: u16| if on { bit } else { 0 };
        Self(
            Self::BUILT
                | Self::STICK_BOTTOM
                | Self::FADE
                | flag(header, Self::STICKY_HEADER)
                | flag(observer, Self::ROOT_OBSERVER)
                | flag(list.is_some(), Self::ROWS_OBSERVER)
                | flag(list == Some(true), Self::EAGER_LIST)
                | flag(list.is_none(), Self::NO_LIST)
                | flag(nested, Self::NESTED_SCROLLER)
                | flag(more_above, Self::MORE_ABOVE),
        )
    }

    #[inline]
    pub const fn has(self, bit: u16) -> bool {
        self.0 & bit != 0
    }
}

/// One opt-in probe reading of a timeline that moved inside its viewport since the last probe.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollProbe {
    pub facts: ScrollFacts,
    /// Points the rows moved inside the viewport (positive: content moved down).
    pub moved: f32,
    /// The rows' bottom stands at the viewport's bottom (following the end).
    pub at_bottom: bool,
}

impl Recall {
    pub fn marks(&self, session: &str) -> Rc<Marks> {
        let mut marks = self.marks.borrow_mut();
        if let Some(existing) = marks.get(session) {
            return existing.clone();
        }
        let created = Rc::new(Marks {
            id: NEXT_MARKS_ID.fetch_add(1, Ordering::Relaxed),
            view: Live::new([0.0; 4]),
            stack: Live::new([0.0; 4]),
            header_h: Cell::new(0.0),
            at_top: Cell::new(false),
            tail_sight: RefCell::default(),
            tail_generation: Cell::new(0),
            tail_growth: RefCell::default(),
            rows: RefCell::default(),
            touched: Cell::new(0),
            resting_gen: Rc::new(Cell::new(0)),
            visible: RefCell::default(),
            facts: Cell::new(ScrollFacts::default()),
            probe_top: Cell::new(f32::NAN),
        });
        marks.insert(session.to_owned(), created.clone());
        created
    }

    /// Row `key` and where its top stood below the viewport's top (negative when above it):
    /// the first row showing on `session`'s last drawn frame.
    pub fn place(&self, session: &str) -> Option<(String, f32)> {
        self.drawn_place(session).map(|(key, row_y, view_y)| (key, row_y - view_y))
    }

    /// The same reading place in window coordinates. When the viewport itself moves, a new
    /// viewport can put the row back at that y, not merely the same distance below its new top.
    pub fn screen_place(&self, session: &str) -> Option<(String, f32)> {
        self.drawn_place(session).map(|(key, row_y, _)| (key, row_y))
    }

    fn drawn_place(&self, session: &str) -> Option<(String, f32, f32)> {
        let marks = self.marks.borrow().get(session)?.clone();
        let [_, top, _, h] = marks.view.get();
        if h <= 0.0 { return None; }
        let rows = marks.rows.borrow();
        marks.visible.borrow().iter().find_map(|key| {
            let [_, y, _, h] = rows.get(key)?.drawn.get();
            (h > 0.0 && y + h > top + 0.5).then(|| (key.clone(), y, top))
        })
    }

    pub fn forget(&self, session: &str) {
        self.marks.borrow_mut().remove(session);
    }

    /// The sessions with a drawn timeline.
    pub fn sessions(&self) -> Vec<String> {
        self.marks.borrow().keys().cloned().collect()
    }

    pub fn retain(&self, keep: &dyn Fn(&str) -> bool) {
        self.marks.borrow_mut().retain(|id, _| keep(id));
    }

    /// Opt-in perf probe over this window's drawn timelines: calls `moved` for each one whose
    /// rows moved inside its viewport since the last probe, and returns how many did. Reads only
    /// the rects the frame already wrote (no tree walk); skipped while the map is borrowed.
    pub fn probe_scroll(&self, moved: &mut dyn FnMut(ScrollProbe)) -> u32 {
        let Ok(marks) = self.marks.try_borrow() else {
            return 0;
        };
        let mut n = 0;
        for m in marks.values() {
            if let Some(p) = m.probe_scroll() {
                n += 1;
                moved(p);
            }
        }
        n
    }

    /// Forgets every probe baseline, so the next probe only sets them (a fresh capture interval).
    pub fn reset_scroll_probe(&self) {
        if let Ok(marks) = self.marks.try_borrow() {
            for m in marks.values() {
                m.probe_top.set(f32::NAN);
            }
        }
    }
}

impl Marks {
    pub fn view(&self, el: El) -> El {
        el.drawn_rect_into(&self.view)
    }

    /// Records the timeline growth stack's presented rect on each drawn frame.
    pub fn stack(&self, el: El) -> El {
        el.drawn_rect_into(&self.stack)
    }

    /// Records the scrollport's direct root facts from this build ([`ScrollFacts::timeline`]).
    #[inline]
    pub fn set_scroll_facts(&self, facts: ScrollFacts) {
        self.facts.set(facts);
    }

    /// How far the rows moved inside the viewport since the last probe (at least a quarter
    /// point), updating the baseline. `None` before both rects draw and on the first probe.
    fn probe_scroll(&self) -> Option<ScrollProbe> {
        let [_, vy, _, vh] = self.view.get();
        let [_, sy, _, sh] = self.stack.get();
        if vh <= 0.0 || sh <= 0.0 {
            self.probe_top.set(f32::NAN);
            return None;
        }
        let top = sy - vy;
        let prev = self.probe_top.replace(top);
        let moved = top - prev;
        if moved.is_nan() || moved.abs() < 0.25 {
            return None;
        }
        Some(ScrollProbe {
            facts: self.facts.get(),
            moved,
            at_bottom: sy + sh <= vy + vh + 0.5,
        })
    }

    /// Records the sticky session header height (`HEADER_H` or `0.0` in narrow mode) above `stack`.
    pub fn set_header(&self, h: f32) {
        self.header_h.set(h);
    }

    /// Records whether row 0 is in the visible range (guaranteeing virtualized `before == 0`).
    pub fn set_at_top(&self, at_top: bool) {
        self.at_top.set(at_top);
    }

    /// How far the timeline's first row is scrolled above the viewport's content top when row 0 is
    /// visible (so virtualized `before` is zero). Assumes no `"above"` spacer is mounted
    /// (`!more_above`); returns `None` once row 0 scrolls out of view or before the first draw.
    pub fn scrolled_above(&self) -> Option<f32> {
        if !self.at_top.get() {
            return None;
        }
        let [_, vy, _, vh] = self.view.get();
        let [_, sy, _, sh] = self.stack.get();
        if vh <= 0.0 || sh <= 0.0 {
            return None;
        }
        Some((vy + self.header_h.get() - sy).max(0.0))
    }

    /// The timeline viewport's drawn height from the last frame, once drawn.
    pub fn viewport_height(&self) -> Option<f32> {
        let [_, _, _, vh] = self.view.get();
        (vh > 0.0).then_some(vh)
    }

    /// Whether the drawn `stack` bottom (plus `reserve` points for extra rows added ahead of the
    /// destination bubble) sits within `overscan_vp` viewports below `view`'s bottom, so newly
    /// appended tail rows mount in `commit_for` without widening `virtual_overscan`.
    pub fn tail_in_overscan(&self, overscan_vp: f32, reserve: f32) -> bool {
        let [_, vy, _, vh] = self.view.get();
        let [_, sy, _, sh] = self.stack.get();
        vh > 0.0 && sh > 0.0 && (sy + sh) + reserve <= (vy + vh) + overscan_vp * vh
    }

    /// Records that staged tall-group `group` is rising over `keys`, keeping an existing
    /// selection for the same rise. The first two keys are a fallback until the frame reports
    /// what it actually shows.
    pub fn set_tail_group(&self, session: &str, group: &str, skip: usize, keys: &[String]) {
        if session.is_empty() || group.is_empty() || keys.is_empty() {
            return;
        }
        let mut sight = self.tail_sight.borrow_mut();
        let same = sight.as_ref().is_some_and(|s| s.session == session && s.group == group && s.skip == skip);
        if same {
            return;
        }
        let generation = self.tail_generation.get().wrapping_add(1);
        self.tail_generation.set(generation);
        *sight = Some(TailSight {
            session: session.to_owned(),
            group: group.to_owned(),
            skip,
            generation,
            pair: [keys.first().cloned(), keys.get(1).cloned()],
        });
    }

    /// Records the steps the last frame actually showed inside the sticky viewport: the first
    /// wholly visible row below the header is preferred, then the first overlapping row.
    pub fn set_tail_visible(&self, session: &str, group: &str, keys: &[String], visible: &rune::VisibleRows) {
        if keys.is_empty() {
            return;
        }
        let mut sight = self.tail_sight.borrow_mut();
        let Some(sight) = sight.as_mut().filter(|s| s.session == session && s.group == group) else {
            return;
        };
        let last = keys.len() - 1;
        let overlap = visible.overlapping.start.min(last);
        let full = visible.fully_visible.start.min(last);
        let first = if !visible.fully_visible.is_empty() {
            Some(keys[full].clone())
        } else if !visible.overlapping.is_empty() {
            Some(keys[overlap].clone())
        } else {
            None
        };
        let second = if last > 0 {
            let next = if !visible.overlapping.is_empty() { (overlap + 1).min(last) } else { full };
            Some(keys[next].clone())
        } else {
            None
        };
        if let Some(first) = first {
            sight.pair = [Some(first.clone()), second.filter(|k| k != &first)];
        }
    }

    /// Takes the visible step pair recorded for `group` on `session`, or a surviving second
    /// key, so `SettleTail` holds a step the reader can still see.
    pub fn take_tail_anchor(&self, session: &str, group: &str) -> Option<String> {
        let current = self.tail_generation.get();
        let sight = self.tail_sight.borrow_mut().take();
        let sight = sight.filter(|s| s.session == session && s.group == group && s.generation == current)?;
        sight.pair.into_iter().flatten().next()
    }

    /// Drops a staged rise's saved sight (a reversal, refold or switch), so it can never hold a
    /// row for a later settle.
    pub fn clear_tail_anchor(&self, group: &str) {
        let mut sight = self.tail_sight.borrow_mut();
        if sight.as_ref().is_some_and(|s| s.group == group) {
            *sight = None;
        }
    }

    /// Marks `group` as settling `now`: its prepended prefix lands without height growth until
    /// the window closes, scoped to the group's own list and row.
    pub fn arm_tail_growth(&self, group: &str, now: f64) {
        *self.tail_growth.borrow_mut() = Some((group.to_owned(), now + TAIL_GROWTH_SECS));
    }

    /// Whether `group`'s prepended prefix is landing right now and must take no height spring.
    pub fn tail_growth_instant(&self, group: &str, now: f64) -> bool {
        self.tail_growth.borrow().as_ref().is_some_and(|(g, until)| g == group && now < *until)
    }

    /// The settled target rect of row `key`, for a settling row to write from its own layout
    /// watch even while it is unshaped.
    pub fn target(&self, key: &str) -> Option<Live<[f32; 4]>> {
        self.rows.borrow().get(key).map(|mark| mark.target.clone())
    }

    /// Whether `key`'s drawn rect has reached its laid-out target: a growth track still in flight
    /// has not, so a settling handoff can acknowledge an already-resting row at once.
    pub fn at_rest(&self, key: &str) -> bool {
        let rows = self.rows.borrow();
        rows.get(key).is_some_and(|mark| {
            let [_, _, w, h] = mark.drawn.get();
            let [_, _, tw, th] = mark.target.get();
            h > 0.0 && w > 0.0 && (h - th).abs() < 0.001 && (w - tw).abs() < 0.001
        })
    }

    /// The height row `key` drew last frame, once it has drawn: live in an event handler,
    /// where a build's layout is out of reach.
    pub fn height(&self, key: &str) -> Option<f32> {
        let rows = self.rows.borrow();
        let [_, _, _, h] = rows.get(key)?.drawn.get();
        (h > 0.0).then_some(h)
    }

    pub fn row(&self, key: &str, el: El) -> El {
        self.row_shaped(key, el, None)
    }

    /// Only resting geometry seeds a remounted list. Layout is the target; paint can
    /// still be halfway through a growth/fold spring even after streaming ends.
    pub fn height_for(&self, key: &str, shape: impl FnOnce() -> Option<u64>) -> Option<f32> {
        let rows = self.rows.borrow();
        let mark = rows.get(key)?;
        let stamp = mark.shape?;
        let [_, _, w, h] = mark.drawn.get();
        let [_, _, tw, th] = mark.target.get();
        if h <= 0.0 || (h - th).abs() >= 0.001 || (w - tw).abs() >= 0.001 { return None; }
        // A long transcript asks about every row. Fingerprint only the bounded set
        // that actually has a resting measurement, never all its unseen prose.
        (stamp == shape()?).then_some(h)
    }

    /// Ensures a `RowMark` exists for `key`, bumps its LRU touch, rotates `shape` (clearing
    /// `target` when changed), and returns the mark's unique identity so memoized rows rebind if
    /// evicted and recreated.
    pub fn prepare_row(&self, key: &str, shape: Option<u64>) -> u64 {
        let at = self.touch();
        let mut rows = self.rows.borrow_mut();
        if let Some(mark) = rows.get_mut(key) {
            mark.touched = at;
            if mark.shape != shape {
                mark.target.set([0.0; 4]);
                mark.shape = shape;
                self.bump_resting();
            }
            return mark.id;
        }
        let id = NEXT_MARK_ID.fetch_add(1, Ordering::Relaxed);
        if shape.is_some() {
            self.bump_resting();
        }
        rows.insert(key.to_owned(), RowMark {
            id,
            drawn: Live::new([0.0; 4]),
            target: Live::new([0.0; 4]),
            touched: at,
            shape,
        });
        id
    }

    /// Unique identity and monotonic resting-height mark generation for this session's `Marks`.
    #[inline]
    pub fn resting_stamp(&self) -> (u64, u64) {
        (self.id, self.resting_gen.get())
    }

    #[inline]
    fn bump_resting(&self) {
        self.resting_gen.set(self.resting_gen.get().wrapping_add(1));
    }

    /// Attaches `drawn_rect_into` (and `on_layout_any` when `shaped`) for a mark prepared via
    /// [`Self::prepare_row`], allowing callers to run this inside a `rune::memo` closure.
    pub fn attach_row(&self, key: &str, el: El, shaped: bool) -> El {
        let rows = self.rows.borrow();
        let Some(mark) = rows.get(key) else { return el };
        let el = el.drawn_rect_into(&mark.drawn);
        if !shaped { return el; }
        let target = mark.target.clone();
        let resting = self.resting_gen.clone();
        el.on_layout_any(move |rect, tx| {
            let prev = target.get();
            if target.set(rect)
                && (prev[2].to_bits() != rect[2].to_bits() || prev[3].to_bits() != rect[3].to_bits())
            {
                resting.set(resting.get().wrapping_add(1));
            }
            tx.live_only();
        })
    }

    /// Last-drawn geometry and reusable layout measurements have different lifetimes.
    /// Rotating a shape invalidates only the seed, never the reading anchor.
    pub fn row_shaped(&self, key: &str, el: El, shape: Option<u64>) -> El {
        let _ = self.prepare_row(key, shape);
        self.attach_row(key, el, shape.is_some())
    }

    fn touch(&self) -> u64 {
        let at = self.touched.get() + 1;
        self.touched.set(at);
        at
    }

    /// The keys of the rows the last drawn frame showed.
    pub fn visible(&self) -> Vec<String> {
        self.visible.borrow().clone()
    }

    /// The rows the frame shows, `keys`, in order. The same rows as last time copy nothing.
    pub fn shown<'a>(&self, keys: impl Iterator<Item = &'a str> + Clone) {
        let mut visible = self.visible.borrow_mut();
        if visible.iter().map(String::as_str).eq(keys.clone()) {
            return;
        }
        visible.clear();
        visible.extend(keys.map(str::to_owned));
        let at = self.touch();
        let mut rows = self.rows.borrow_mut();
        for key in visible.iter() {
            if let Some(mark) = rows.get_mut(key) { mark.touched = at; }
        }
        // A long session lets go of the rows it drew longest ago, never one showing or one
        // mounted since: the newest `ROWS_KEPT` stay, so scrolling into overscan still reads them.
        if rows.len() > ROWS_MAX {
            let mut whens: Vec<u64> = rows.values().map(|mark| mark.touched).collect();
            let cut = whens.len() - ROWS_KEPT;
            let (_, oldest_kept, _) = whens.select_nth_unstable(cut);
            let oldest_kept = *oldest_kept;
            let mut dropped_shaped = false;
            rows.retain(|_, mark| {
                let keep = mark.touched >= oldest_kept;
                if !keep && mark.shape.is_some() {
                    dropped_shaped = true;
                }
                keep
            });
            if dropped_shaped {
                self.bump_resting();
            }
        }
    }
}
