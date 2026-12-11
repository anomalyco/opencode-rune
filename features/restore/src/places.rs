//! Where each of the window's sessions was being read, and which rows its reader opened or shut,
//! kept in the window's own rows (`rune.timeline`) so a relaunch draws them there in the session's
//! first frame, never as a jump after it: the rows are in the boot record, read as the window is
//! built ([`crate::restore_ui`]), and the place is put back in the first commit whose transcript
//! has its row (`Ends::land`): the boot preview's, which starts at the place's turn when it fits
//! ([`crate::preview`]), or a page's, the timeline holding its loading look until then
//! (`session_view::returning`).
//!
//! Written once a change has held still for [`SETTLE`] (a scroll writes when it stops, not per
//! frame), through the kill-safe tier like every window row. A session read at its end keeps no
//! place. The disclosures keep the [`OPENED`] most recently toggled. Desktop keeps a detached
//! timeline only while the app runs (`session/timeline/cache.ts`).

use std::cell::{Cell, RefCell};

use opencode_ui::scroller::Place;
use rune::Tx;
use serde_json::{Value, json};

use crate::{RestoreHost, RestoreRoute};

mod due;
mod settle;
mod value;

use due::{poll_due, poll_preview_due};
pub(crate) use settle::{Settle, SettleEffect, SettleEvent};
use value::{
    StructStamp, arm_wake, build_places_value, collect_places, opened_rows, round_at, same_place,
    same_places,
};

const KEY: &str = "rune.timeline";
/// How long a scroll or disclosure change holds still before `rune.timeline` is written.
const SETTLE: f64 = 3.0;
/// Total dwell time on a scrolled turn before updating `session_preview` (`preview_place`),
/// preventing repeated 48 KiB preview rewrites while reading through history.
const PREVIEW_DWELL: f64 = 10.0;
/// Minimum interval between active-scroll `Recall` samples while the shown session is detached.
/// Well under `SETTLE` (3.0 s) so settle timing stays crisp without polling `Recall` at 165 Hz.
const SAMPLE_INTERVAL: f64 = 0.25;
/// How many opened or shut rows the window keeps.
const OPENED: usize = 200;

/// What the window last wrote, and the change waiting to hold still.
#[derive(Default)]
pub struct Kept {
    written: Option<Value>,
    candidate: Settle<()>,
    /// Oldest disclosure first. Update the order on disclosure changes, even before a write.
    order: Vec<String>,
    opened: Vec<(String, bool)>,
    observed: Option<Observation>,
    /// Last settle wake timestamp armed via `tx.wake_at`, avoiding duplicate wakes per poll.
    wake_armed: Cell<Option<f64>>,
    /// Deferred `preview_place` call `(session_id, due_at)` armed after `places` settles.
    preview_due: RefCell<Option<(String, f64)>>,
}

/// Versioned hosts only sample Recall for the shown detached session. Other hosts
/// supply raw places so unchanged polls can still avoid rebuilding the JSON row.
enum Observation {
    Stamped {
        versions: StructStamp,
        shown: Option<Place>,
        sampled_at: f64,
    },
    Raw(Vec<Place>),
}

impl Kept {
    fn arm_preview_due(&self, tx: &mut Tx, now: f64) {
        let due = self.preview_due.borrow().as_ref().map(|(_, d)| *d);
        if let Some(due) = due {
            arm_wake(&self.wake_armed, tx, now, due.max(now));
        }
    }
}

/// As the window is built: its sessions' places and opened rows from its rows, and the
/// shown session's place due in the first commit.
pub fn restore_places(host: &mut dyn RestoreHost) {
    let window_id = host.window_id().to_owned();
    if window_id.is_empty() {
        return;
    }
    let Some(v) = host
        .storage_window_rows(&window_id)
        .get(KEY)
        .and_then(|t| serde_json::from_str::<Value>(t).ok())
    else {
        return;
    };
    let places: Vec<Place> = v["places"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(session, p)| {
            Some(Place {
                session: session.clone(),
                row: p[0].as_str()?.to_owned(),
                at: p[1].as_f64()? as f32,
                far: p[2].as_bool().unwrap_or(false),
            })
        })
        .collect();
    let touched: Vec<(String, bool)> = v["opened"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| Some((d[0].as_str()?.to_owned(), d[1].as_bool()?)))
        .collect();
    host.kept_places_mut().order = touched.iter().map(|(k, _)| k.clone()).collect();
    host.restore_expanded(touched);
    host.restore_places(places);
    if let RestoreRoute::Session { id, .. } = host.route() {
        host.reopen_place(&id);
    }
    let mut canonical = v;
    if let Some(map) = canonical.get_mut("places").and_then(Value::as_object_mut) {
        for p in map.values_mut() {
            if let Some(arr) = p.as_array_mut()
                && let Some(at) = arr.get(1).and_then(Value::as_f64)
            {
                arr[1] = json!(round_at(at as f32));
            }
        }
    }
    let kept = host.kept_places_mut();
    kept.written = Some(canonical);
    kept.observed = None;
    kept.candidate.step(SettleEvent::Matched);
    kept.wake_armed.set(None);
    *kept.preview_due.borrow_mut() = None;
}

/// Puts session `id`'s place back in this commit if its transcript has the place's row
/// (`session_view::returning`); false while the row hasn't come.
pub fn land_place(host: &mut dyn RestoreHost, id: &str, tx: &mut Tx) -> bool {
    let Some(row) = host.place_due_row(id).map(str::to_owned) else {
        return false;
    };
    if !host.timeline_has_row(id, &row) {
        return false;
    }
    host.land_place(id, tx);
    true
}

/// Each poll: the shown session's place lands in the first commit its timeline shows in, and
/// a change to the window's places or opened rows is written once it has held still. True
/// when the timeline changes: its place landed or was given up, so its rows show.
pub fn poll_places(host: &mut dyn RestoreHost, now: f64, tx: &mut Tx) -> bool {
    let changed = poll_due(host, now, tx);
    write_places(host, now, tx);
    changed
}

/// Immediately writes any pending or live scroll/disclosure change to `rune.timeline` without
/// waiting for [`SETTLE`] (no-op when unchanged). Called before `preview::poll_preview(host, true)`
/// on window close and app quit so `rune.timeline` and `session_preview` match the same row.
pub fn flush_places(host: &mut dyn RestoreHost) {
    if !host.persists() || host.window_id().is_empty() {
        return;
    }
    refresh_opened(host);
    save_places(host);
    let kept = host.kept_places_mut();
    kept.observed = None;
    kept.candidate.step(SettleEvent::Matched);
    kept.wake_armed.set(None);
    *kept.preview_due.borrow_mut() = None;
}

fn refresh_opened(host: &mut dyn RestoreHost) -> bool {
    let touched = host.touched_expanded();
    let opened = opened_rows(&mut host.kept_places_mut().order, touched);
    if host.kept_places().opened == opened {
        return false;
    }
    host.kept_places_mut().opened = opened;
    true
}

/// Materialize the row only on settle or a synchronous flush barrier.
fn save_places(host: &mut dyn RestoreHost) -> bool {
    let places = collect_places(host);
    let kept = host.kept_places();
    let value = build_places_value(&places, &kept.opened);
    if kept.written.as_ref() == Some(&value) {
        return false;
    }
    let shown_changed = host.active_session_id().is_some_and(|id| {
        kept.written.as_ref().and_then(|v| v["places"].get(id)) != value["places"].get(id)
    });
    if kept.written.is_some() || !places.is_empty() || !kept.opened.is_empty() {
        crate::doc::save_window_key(host, KEY, &value);
    }
    host.kept_places_mut().written = Some(value);
    shown_changed
}

fn write_places(host: &mut dyn RestoreHost, now: f64, tx: &mut Tx) {
    if !host.persists() || host.window_id().is_empty() {
        return;
    }
    poll_preview_due(host, now, tx);
    let kept = host.kept_places();
    let (dirty, moved) = if let Some((route, tabs, ends, expanded, detached)) = host.places_stamp()
    {
        let versions = (route, tabs, ends, expanded, detached);
        let previous = match &kept.observed {
            Some(Observation::Stamped {
                versions,
                shown,
                sampled_at,
            }) => Some((*versions, shown, *sampled_at)),
            _ => None,
        };
        let structural = previous.is_none_or(|(prev, _, _)| prev != versions);
        let sampling = detached
            && (structural || previous.is_none_or(|(_, _, last)| now >= last + SAMPLE_INTERVAL));
        if !structural && !sampling {
            if detached && let Some((_, _, last)) = previous {
                arm_wake(&kept.wake_armed, tx, now, last + SAMPLE_INTERVAL);
            }
            (false, false)
        } else {
            let shown = host
                .active_session_id()
                .filter(|_| detached)
                .and_then(|id| host.timeline_places(&[id]).pop());
            let moved = match (previous.and_then(|(_, p, _)| p.as_ref()), shown.as_ref()) {
                (Some(a), Some(b)) => !same_place(a, b),
                (None, None) => false,
                _ => true,
            };
            let navigated = previous.is_none_or(|(prev, _, _)| (prev.0, prev.1) != (route, tabs));
            let expanded_changed = previous.is_none_or(|(prev, _, _)| prev.3 != expanded);
            let opened_changed = expanded_changed && refresh_opened(host);
            host.kept_places_mut().observed = Some(Observation::Stamped {
                versions,
                shown,
                sampled_at: now,
            });
            (structural, navigated || moved || opened_changed)
        }
    } else {
        let places = collect_places(host);
        let moved =
            !matches!(&kept.observed, Some(Observation::Raw(prev)) if same_places(prev, &places));
        if moved {
            host.kept_places_mut().observed = Some(Observation::Raw(places));
        }
        (false, refresh_opened(host) || moved)
    };
    let kept = host.kept_places();
    if !moved {
        if kept.candidate.is_idle() && !dirty {
            return;
        }
        if let Some(at) = kept.candidate.wake_if(|_| true, now, SETTLE) {
            arm_wake(&kept.wake_armed, tx, now, at);
            return;
        }
    }
    let candidate = &mut host.kept_places_mut().candidate;
    if moved {
        candidate.step(SettleEvent::Matched);
    }
    match candidate.step(SettleEvent::Changed {
        value: (),
        now,
        delay: SETTLE,
    }) {
        SettleEffect::WakeAt(at) => arm_wake(&host.kept_places().wake_armed, tx, now, at),
        SettleEffect::Ready(()) => {
            if save_places(host)
                && let Some(id) = host.active_session_id()
            {
                let due = now + (PREVIEW_DWELL - SETTLE);
                *host.kept_places().preview_due.borrow_mut() = Some((id.to_owned(), due));
            }
            let kept = host.kept_places();
            kept.wake_armed.set(None);
            kept.arm_preview_due(tx, now);
        }
        SettleEffect::None => {}
    }
}
