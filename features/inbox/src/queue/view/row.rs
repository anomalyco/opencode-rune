//! Single queue row rendering, persistent complementary `Live<f32>` word/action reveal channels,
//! and drag handle (`queue-panel.tsx:194-300`).

use std::cell::RefCell;
use std::collections::HashMap;

use opencode_ui::keymap::Bind;
use opencode_ui::palette::Pal;
use opencode_ui::style::{UI, UI_MED};
use rune::{Anim, Curve, Easing, El, Icon, KeyEvent, Live, Tx, col, el, icon, row, text};
use rune_theme_opencode::icons as ic;

use super::super::QueueHost;
use super::super::machine::Queue;
use super::super::transfer::{CHROME_FADE_SECS, Descent};
use super::{Preview, QueueRow, format_counts, launch_row_steer, on_edit_press, on_handle_drag, on_handle_key, row_key};

const UNDO: Icon = Icon {
    name: "outline-undo",
    view: 16.0,
    body: r#"<path d="M2 10L4.25193 7.76999C7.29213 4.7594 12.4119 5.77372 14.0747 9.71606" stroke="currentColor"/><path d="M2 6V10H6" stroke="currentColor" stroke-linecap="square"/>"#,
};
const XMARK: Icon = Icon {
    name: "outline-xmark",
    view: 16.0,
    body: r#"<path fill-rule="evenodd" clip-rule="evenodd" d="M4.99487 5.70186L7.29297 7.99995L4.99487 10.2981L5.70198 11.0052L8.00008 8.70706L10.2982 11.0052L11.0053 10.2981L8.70718 7.99995L11.0053 5.70186L10.2982 4.99475L8.00008 7.29285L5.70198 4.99475L4.99487 5.70186Z" fill="currentColor"/>"#,
};
/// The handle's width: its padding either side of two dot columns 2 apart.
const HANDLE_W: f32 = 4.0 + 2.0 + 2.0 + 2.0 + 4.0;
const MAX_ROW_REVEALS: usize = 256;

/// When a row's actions show: always (parked, open in the composer, or a pointer that can't
/// hover), with the row hovered or focused, or never (lifted by a drag).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shown {
    Always,
    OnHover,
    Never,
}

/// Persistent `Live<f32>` channels for one row (`"{session}\0{row_key}"`), keeping `full-slot`
/// (`1 - w`), `left/words-slot` (`w`), and `actions` strictly complementary across editing,
/// parking, resuming, and unrelated `Commit::Unprompted` refreshes (`apply.rs:511`).
struct RowRevealEntry {
    hovered: bool,
    focused: bool,
    shown: Shown,
    pending: bool,
    transfer_flying: bool,
    reduced_motion: bool,
    seen_edit_gen: u64,
    words_target: f32,
    full_target: f32,
    actions_target: f32,
    words: Live<f32>,
    full: Live<f32>,
    actions: Live<f32>,
}

impl RowRevealEntry {
    fn targets(&self) -> (f32, f32, f32) {
        let show_words = match self.shown {
            Shown::Always => true,
            Shown::Never => false,
            Shown::OnHover => self.hovered || self.focused,
        };
        let want_words = if show_words { 1.0 } else { 0.0 };
        let want_full = 1.0 - want_words;
        let want_actions = if self.transfer_flying {
            0.0
        } else if self.pending {
            1.0
        } else {
            want_words
        };
        (want_words, want_full, want_actions)
    }

    fn apply_targets(&mut self, snap_words: bool) {
        let (want_words, want_full, want_actions) = self.targets();
        let snap_all = self.reduced_motion;
        if (want_words - self.words_target).abs() > 1e-4 || snap_words {
            self.words_target = want_words;
            if snap_all || snap_words {
                let _ = self.words.snap(want_words);
            } else {
                self.words.set(want_words);
            }
        }
        if (want_full - self.full_target).abs() > 1e-4 || snap_words {
            self.full_target = want_full;
            if snap_all || snap_words {
                let _ = self.full.snap(want_full);
            } else {
                self.full.set(want_full);
            }
        }
        if (want_actions - self.actions_target).abs() > 1e-4 {
            self.actions_target = want_actions;
            if snap_all {
                let _ = self.actions.snap(want_actions);
            } else {
                self.actions.set(want_actions);
            }
        }
    }
}

struct RowBindings {
    words: rune::live::Binding<f32>,
    full: rune::live::Binding<f32>,
    actions: rune::live::Binding<f32>,
}

thread_local! {
    static ROW_REVEALS: RefCell<HashMap<String, RowRevealEntry>> = RefCell::new(HashMap::new());
}

fn reveal_id(session: &str, row_key: &str) -> String {
    let mut out = String::with_capacity(session.len() + 1 + row_key.len());
    out.push_str(session);
    out.push('\0');
    out.push_str(row_key);
    out
}

pub(super) fn prune_session_reveals(session: &str, rows: &[QueueRow], ops: Option<&Queue>) {
    ROW_REVEALS.with(|cell| {
        let mut map = cell.borrow_mut();
        if map.is_empty() {
            return;
        }
        let mut prefix = String::with_capacity(session.len() + 1);
        prefix.push_str(session);
        prefix.push('\0');
        if rows.is_empty() {
            map.retain(|k, _| !k.starts_with(&prefix));
        } else {
            let keep: Vec<String> = rows.iter().map(|r| row_key(ops, r)).collect();
            map.retain(|k, _| match k.strip_prefix(&prefix) {
                Some(rk) => keep.iter().any(|live| live == rk),
                None => true,
            });
        }
        if map.len() > MAX_ROW_REVEALS {
            map.clear();
        } else if map.capacity() > 64 && map.len() < 16 {
            map.shrink_to(16);
        }
    });
}

fn set_row_hovered(id: &str, hovered: bool) {
    ROW_REVEALS.with(|cell| {
        let mut map = cell.borrow_mut();
        if let Some(entry) = map.get_mut(id)
            && entry.hovered != hovered
        {
            entry.hovered = hovered;
            entry.apply_targets(false);
        }
    });
}

pub(in crate::queue) fn row_shows_words(session: &str, row_key: &str, parked: bool, lifted: bool) -> bool {
    if parked || opencode_ui::style::hover_none() {
        return true;
    }
    if lifted {
        return false;
    }
    let id = reveal_id(session, row_key);
    ROW_REVEALS.with(|cell| {
        cell.borrow().get(&id).is_some_and(|e| e.hovered || e.focused)
    })
}

fn set_row_focused(id: &str, focused: bool) {
    ROW_REVEALS.with(|cell| {
        let mut map = cell.borrow_mut();
        if let Some(entry) = map.get_mut(id)
            && entry.focused != focused
        {
            entry.focused = focused;
            entry.apply_targets(false);
        }
    });
}

fn resolve_row_reveal(
    id: &str,
    shown: Shown,
    pending: bool,
    transfer_flying: bool,
    reduced_motion: bool,
    edit_gen: u64,
) -> RowBindings {
    let curve = if reduced_motion {
        Anim::INSTANT
    } else {
        Anim::from(Curve::tween(CHROME_FADE_SECS, Easing::EASE_OUT))
    };
    let bind = |live: &Live<f32>| live.smooth_with(curve).rest_with(curve);
    ROW_REVEALS.with(|cell| {
        let mut map = cell.borrow_mut();
        if !map.contains_key(id) && map.len() >= MAX_ROW_REVEALS {
            map.clear();
        }
        let entry = map.entry(id.to_owned()).or_insert_with(|| {
            let mut init = RowRevealEntry {
                hovered: false,
                focused: false,
                shown,
                pending,
                transfer_flying,
                reduced_motion,
                seen_edit_gen: edit_gen,
                words_target: 0.0,
                full_target: 1.0,
                actions_target: 0.0,
                words: Live::new(0.0),
                full: Live::new(1.0),
                actions: Live::new(0.0),
            };
            let (w, f, a) = init.targets();
            init.words_target = w;
            init.full_target = f;
            init.actions_target = a;
            init.words = Live::new(w);
            init.full = Live::new(f);
            init.actions = Live::new(a);
            init
        });
        entry.shown = shown;
        entry.pending = pending;
        entry.transfer_flying = transfer_flying;
        entry.reduced_motion = reduced_motion;
        let edit_confirmed = entry.seen_edit_gen != edit_gen;
        entry.seen_edit_gen = edit_gen;
        entry.apply_targets(edit_confirmed);
        RowBindings {
            words: bind(&entry.words),
            full: bind(&entry.full),
            actions: bind(&entry.actions),
        }
    })
}

pub(super) struct RowState {
    busy: bool,
    parked: bool,
    editing: bool,
    changing: bool,
    lifted: bool,
    dragging: bool,
    offset: f32,
    key: String,
    transfer_flying: bool,
    edit_gen: u64,
    reduced_motion: bool,
    index: usize,
}

pub(super) fn row_state(host: &dyn QueueHost, session: &str, r: &QueueRow, k: usize, busy: bool) -> RowState {
    let ops = host.queue_ops().get(session);
    RowState {
        busy,
        parked: !busy && k == 0,
        editing: ops.and_then(|q| q.editing()) == Some(r.id.as_str()),
        changing: ops.is_some_and(Queue::busy),
        lifted: host.queue_drag().lifted(session, &r.id),
        dragging: host.queue_drag().active(session),
        offset: host.queue_drag().offset(session, k),
        key: row_key(ops, r),
        transfer_flying: ops.and_then(|q| q.descent_for(&r.id)).is_some_and(Descent::is_flying),
        edit_gen: ops.map_or(0, |q| q.edit_gen(&r.id)),
        reduced_motion: host.reduced_motion(),
        index: k,
    }
}

fn counts_label(r: &QueueRow) -> String {
    format_counts(r.preview.is_some(), r.quotes, r.files)
}

fn row_a11y_label(r: &QueueRow, counts: &str) -> String {
    if !r.text.is_empty() {
        return r.text.clone();
    }
    match &r.preview {
        Some(Preview::Quote { text, comment: Some(c) }) => format!("{text} {c}"),
        Some(Preview::Quote { text, comment: None }) => text.clone(),
        Some(Preview::Note { label, comment: Some(c), .. }) => format!("{label} {c}"),
        Some(Preview::Note { label, comment: None, .. }) => label.clone(),
        None => counts.to_owned(),
    }
}

fn words_body(p: &Pal, r: &QueueRow, dim: bool, counts: &str, mut container: El) -> El {
    let color = if dim { p.faint } else { p.text };
    container = container.gap(8.0).center_y();
    if !r.text.is_empty() {
        return container.child(text(r.text.clone()).key("label").font(UI).color(color).truncate_fade());
    }
    match &r.preview {
        Some(Preview::Quote { text: quoted, comment }) => {
            let bar = el().w(2.0).self_stretch().fill(if dim { p.border } else { p.q.border_strong });
            let q = row()
                .key("quote-preview")
                .min_w(48.0)
                .shrink()
                .gap(8.0)
                .center_y()
                .child(bar)
                .child(text(quoted.clone()).font(UI).color(if dim { p.faint } else { p.muted }).truncate().shrink().min_w(0.0));
            container = container.child(q);
            if let Some(c) = comment {
                container = container.child(text(c.clone()).key("comment").font(UI).color(color).truncate().shrink().min_w(0.0));
            }
            container
        }
        Some(Preview::Note { label, icon: icon_name, comment }) => {
            let glyph = match icon_name.as_deref() {
                Some("select-element") => &ic::SELECT_ELEMENT,
                _ => &ic::GLOBE,
            };
            let n = row()
                .key("note-preview")
                .min_w(0.0)
                .shrink()
                .gap(6.0)
                .center_y()
                .child(icon(glyph, 16.0).color(p.icon_muted))
                .child(text(label.clone()).font(UI).color(color).truncate().shrink().min_w(0.0));
            container = container.child(n);
            if let Some(c) = comment {
                container = container.child(text(c.clone()).key("comment").font(UI).color(color).truncate().shrink().min_w(0.0));
            }
            container
        }
        None => container.child(text(counts.to_owned()).key("label").font(UI).color(color).truncate_fade()),
    }
}

fn sort_motion() -> rune::Anim {
    rune::Anim::new(rune::Curve::tween(0.25, rune::Easing::cubic(0.25, 1.0, 0.5, 1.0)))
}

fn icon_button<H: QueueHost + 'static>(
    p: &Pal,
    key: &str,
    label: &str,
    glyph: &'static Icon,
    side: f32,
    size: f32,
    f: impl Fn(&mut H, &mut Tx) + 'static,
) -> El {
    row()
        .key(key.to_owned())
        .role("button")
        .label(label.to_owned())
        .size(side, side)
        .center()
        .radius(4.0)
        .hover(p.hover)
        .press(p.pressed)
        .on_press(move |s: &mut H, tx: &mut Tx| f(s, tx))
        .child(icon(glyph, size).color(p.icon_muted))
}

pub(super) fn queue_row<H: QueueHost + 'static>(p: &Pal, session: &str, r: &QueueRow, ids: &[String], st: RowState) -> El {
    let busy = st.busy;
    let counts = counts_label(r);
    let label = row_a11y_label(r, &counts);
    let (ss, is, from, target) = (session.to_owned(), r.id.clone(), st.key.clone(), r.steer_target_key());
    let (su, iu) = (session.to_owned(), r.id.clone());
    let (sr, ir) = (session.to_owned(), r.id.clone());
    let (se, ie) = (session.to_owned(), r.id.clone());
    let shown = match (st.parked || st.editing || opencode_ui::style::hover_none(), st.lifted) {
        (true, _) => Shown::Always,
        (false, true) => Shown::Never,
        (false, false) => Shown::OnHover,
    };
    let rev_id = reveal_id(session, &st.key);
    let reveal = resolve_row_reveal(&rev_id, shown, r.pending, st.transfer_flying, st.reduced_motion, st.edit_gen);
    let (hover_id, focus_id) = (rev_id.clone(), rev_id);
    let dim = st.editing || r.pending;
    let rtl = r.text.lines().next().and_then(rune::Direction::of) == Some(rune::Direction::Rtl);
    let match_key = (st.transfer_flying && !session.is_empty() && !rtl)
        .then(|| format!("pending-words-{session}-{}", r.id));
    let match_full = match_key.as_deref().filter(|_| shown != Shown::Always);
    let match_words = match_key.as_deref().filter(|_| shown == Shown::Always);

    let steer_label = if busy { opencode_i18n::t!("session.queue.steer") } else { opencode_i18n::t!("session.queue.send") };
    let steer = row()
        .key("steer")
        .role("button")
        .label(steer_label)
        .h(24.0)
        .pl(4.0)
        .pr(9.0)
        .gap(2.0)
        .center_y()
        .radius(4.0)
        .hover(p.hover)
        .press(p.pressed)
        .on_press(move |s: &mut H, tx: &mut Tx| {
            launch_row_steer(s, &ss, &from, &is, &target, tx);
            super::super::steer_queued(s, &ss, &is);
        })
        .child(icon(&ic::ARROW_UP, 16.0).color(p.icon_muted))
        .child(text(steer_label).font(UI_MED).color(p.faint));
    let steer = if busy {
        let s = steer.help(opencode_i18n::t!("session.queue.steerTooltip")).help_above();
        if st.index == 0 { s.help_keys(Bind::SubmitAlternate.keycaps()) } else { s }
    } else {
        steer
    };

    let edit_btn = words_body(
        p,
        r,
        dim,
        &counts,
        row()
            .key("edit")
            .transition(rune::Transition::none())
            .role("button")
            .label(label)
            .shrink()
            .min_w(0.0)
            .radius(4.0)
            .on_press(move |s: &mut H, tx: &mut Tx| on_edit_press(s, &se, &ie, tx)),
    )
    .child(marker(format!("edit-{}", st.index)));
    // `queue-panel.tsx:228-230`: `cursor-progress` while the message is being sent, `cursor-text`
    // at rest, neither (the arrow) while it is open in the composer.
    let edit_btn = if r.pending {
        edit_btn.cursor(rune::Cursor::Progress)
    } else if st.editing {
        edit_btn
    } else {
        edit_btn.hover(p.hover).cursor(rune::Cursor::Text)
    };

    let full_backing = if st.lifted { p.bg_base.alpha(0.0) } else { p.bg_base };
    let full_inner = words_body(
        p,
        r,
        dim,
        &counts,
        row().key("words").transition(rune::Transition::none()).shrink().min_w(0.0),
    );
    let mut full_line = line(p, r, &counts, full_inner, full_backing);
    if let Some(mk) = match_full {
        full_line = full_line.matched(mk).matched_crop().matched_motion(opencode_ui::roll::SLIDE);
    }
    let full_launch = row()
        .key(format!("full-words-{}", st.edit_gen))
        .transition(rune::Transition::none())
        .shrink()
        .min_w(0.0)
        .child(full_line);
    let full = row()
        .key(format!("full-{}", st.edit_gen))
        .transition(rune::Transition::none())
        .w_full()
        .h_full()
        .pl(2.0)
        .pr(if r.pending { 22.0 } else { 4.0 })
        .gap(8.0)
        .center_y()
        .child(el().w(HANDLE_W))
        .child(full_launch);
    let full_slot = row()
        .key("full-slot")
        .transition(rune::Transition::none())
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .inert()
        .a11y_hidden()
        .live_opacity(reveal.full)
        .child(full);

    let words_backing = if st.editing || st.lifted { p.bg_base.alpha(0.0) } else { p.bg_base };
    let mut words_line = line(p, r, &counts, edit_btn, words_backing);
    if let Some(mk) = match_words {
        words_line = words_line.matched(mk).matched_crop().matched_motion(opencode_ui::roll::SLIDE);
    }
    let words_launch = row()
        .key(format!("words-{}", st.edit_gen))
        .transition(rune::Transition::none())
        .shrink()
        .min_w(0.0)
        .child(words_line);
    let mut words_slot = row()
        .key("words-slot")
        .transition(rune::Transition::none())
        .h_full()
        .shrink()
        .min_w(0.0)
        .center_y()
        .live_opacity(reveal.words)
        .child(words_launch);
    if st.transfer_flying {
        words_slot = words_slot.inert();
    }
    let left = row()
        .key("left")
        .transition(rune::Transition::none())
        .h_full()
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .gap(8.0)
        .center_y()
        .child(handle::<H>(p, session, &r.id, ids, st.index, st.changing || r.pending || st.transfer_flying))
        .child(words_slot);

    let actions = if r.pending {
        row()
            .key("actions")
            .gap(4.0)
            .center_y()
            .live_opacity(reveal.actions)
            .child(rune_kit::Loader::new().size(14.0).color(p.faint).build(&opencode_ui::palette::kit(p)))
    } else {
        let mut actions = row().key("actions").gap(4.0).center_y().live_opacity(reveal.actions);
        if !st.editing {
            actions = actions
                .child(steer.child(marker(format!("steer-{}", st.index))))
                .child(icon_button::<H>(p, "undo", opencode_i18n::t!("session.queue.undo"), &UNDO, 24.0, 16.0, move |s, _| super::super::undo_queued(s, &su, &iu)).child(marker(format!("undo-{}", st.index))));
        }
        let actions = actions.child(icon_button::<H>(p, "remove", opencode_i18n::t!("session.queue.remove"), &XMARK, 24.0, 16.0, move |s, tx| super::super::withdraw(s, &sr, &ir, tx)).child(marker(format!("remove-{}", st.index))));
        if st.changing || st.dragging || st.transfer_flying { actions.inert() } else { actions }
    };

    let row_el = row()
        .key(st.key)
        .role("listitem")
        .w_full()
        .h(32.0)
        .mb(1.0)
        .pl(2.0)
        .pr(4.0)
        .gap(8.0)
        .center_y()
        .radius(6.0)
        .clip_soft(0.0)
        .motion_intent(rune::MotionIntent::COMPOSITE | rune::MotionIntent::CUT)
        .fill(if st.editing { p.hover } else { p.bg_base.alpha(0.0) })
        .transition(rune::Transition::none())
        .on_hover_change_any(move |inside, tx| {
            set_row_hovered(&hover_id, inside);
            tx.live_only();
        })
        .chain_on_focus_within_change(move |_: &mut H, inside, tx: &mut Tx| {
            set_row_focused(&focus_id, inside);
            tx.live_only();
        })
        .child(full_slot)
        .child(left)
        .child(actions);
    if st.lifted {
        row_el.opacity(0.6).raise().offset(0.0, st.offset).offset_motion(rune::Anim::INSTANT)
    } else {
        row_el.offset(0.0, st.offset).offset_motion(sort_motion())
    }
}

fn line(p: &Pal, r: &QueueRow, counts: &str, words: El, backing: rune::Color) -> El {
    let line = row()
        .key("line")
        .transition(rune::Transition::none())
        .shrink()
        .min_w(0.0)
        .gap(8.0)
        .center_y()
        .radius(4.0)
        .fill(backing)
        .child(words);
    if (!r.text.is_empty() || r.preview.is_some()) && !counts.is_empty() {
        line.child(text(counts.to_owned()).font(UI).color(p.muted))
    } else {
        line
    }
}

fn marker(key: String) -> El {
    el().key(key).pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
}

fn handle<H: QueueHost + 'static>(p: &Pal, session: &str, id: &str, ids: &[String], index: usize, disabled: bool) -> El {
    let dot = || el().size(2.0, 2.0).fill(p.q.layer4);
    let column = || col().gap(2.25).child(dot()).child(dot()).child(dot());
    let h = row()
        .key("reorder")
        .role("button")
        .label_static(opencode_i18n::t!("session.queue.reorder"))
        .padding(4.0)
        .gap(2.0)
        .child(column())
        .child(column())
        .child(marker(format!("reorder-{index}")));
    if disabled {
        return h;
    }
    let (sd, idd, idsd) = (session.to_owned(), id.to_owned(), ids.to_vec());
    let (sk, idk, idsk) = (session.to_owned(), id.to_owned(), ids.to_vec());
    // No grab cursor: Desktop forces `.cursor-grab` back to the arrow (`packages/desktop/src/renderer/styles.css:4`).
    h.focusable(true)
        .on_drag(move |s: &mut H, d: &mut rune::Drag, tx: &mut Tx| on_handle_drag(s, &sd, &idd, &idsd, d, tx))
        .on_key(move |s: &mut H, ev: &KeyEvent, tx: &mut Tx| on_handle_key(s, &sk, &idk, &idsk, ev, tx))
}