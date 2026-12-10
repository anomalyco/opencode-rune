//! Cached narrow `SessionInfo` stamp for full-list sidebar surfaces (`Inbox`, `Customize`,
//! `Recent`, `ConsolidatedList`, `NewNavSessions`).
//!
//! Replaces raw `sessions_structural_version(s)` in `sidebar_sessions_stamp` so steady streaming
//! `session.updated` bumps on an already-top working session within the same displayed relative-age
//! bucket do not bust `"sidebar-contents"` (`~1.64 MiB` / `3,500` allocs per rebuild), while any
//! reordering, title/badge/unread/archived/cutoff change, or relative-age boundary crossing
//! invalidates immediately.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::hash::{DefaultHasher, Hash, Hasher};

use opencode_kit::model::SessionInfo;
use rune::Tracked;

use super::recent_view::{self, GroupBy, RECENT_VIEW};
use crate::App;
use crate::tabs::actions::NavSurface;

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// Displayed relative-age bucket for `ts` relative to `now_min`, matching `inbox_model::age`,
/// `recent_view::meta_label`, and `switcher::relative_time` thresholds (`< 60 s` -> "now"/"Just now",
/// then minutes, hours, days, and minute-granular local date past 7 days).
#[inline]
fn age_bucket(now_min: i64, ts: i64) -> i64 {
    if ts <= 0 {
        return i64::MIN;
    }
    let secs = (now_min - ts).div_euclid(1000);
    if secs < 60 {
        0
    } else if secs < 3_600 {
        1 + secs / 60
    } else if secs < 86_400 {
        100 + secs / 3_600
    } else if secs < 7 * 86_400 {
        200 + secs / 86_400
    } else {
        // Past 7 days, preserve both integer-day and local calendar date/DST boundaries.
        1_000 + (now_min - ts).div_euclid(60_000)
    }
}

#[inline]
fn surface_tag(surface: NavSurface) -> u8 {
    match surface {
        NavSurface::Inbox => 1,
        NavSurface::Customize => 2,
        NavSurface::Recent => 3,
        NavSurface::ConsolidatedList => 4,
        NavSurface::NewNavSessions => 5,
        _ => 0,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct CacheKey {
    structural: (u64, u64),
    recent_page: (u64, u64),
    now_min: i64,
    surface: u8,
    include_subagents: bool,
    cutoff_days: Option<i64>,
    inbox_cutoff: Option<i64>,
    running_ver: (u64, u64),
    requests_ver: (u64, u64),
    pending_ver: (u64, u64),
    recent_date_group: bool,
}

struct StampCache {
    key: CacheKey,
    lineage: (u64, u64),
    order: Vec<usize>,
    settled_order: Vec<usize>,
    digest: u64,
}

thread_local! {
    static CACHE: RefCell<Option<StampCache>> = const { RefCell::new(None) };
}

#[inline]
fn rank_ts(surface: NavSurface, recent_page: &crate::recent_page::Page, info: &SessionInfo) -> i64 {
    match surface {
        NavSurface::Inbox | NavSurface::Customize => recent_page.active_ms(info),
        NavSurface::Recent | NavSurface::ConsolidatedList | NavSurface::NewNavSessions => recent_page.time(info),
        _ => info.updated,
    }
}

fn ensure_sorted(order: &mut [usize], cmp: impl Fn(usize, usize) -> Ordering) {
    if !order.windows(2).all(|w| cmp(w[0], w[1]) != Ordering::Greater) {
        order.sort_unstable_by(|&a, &b| cmp(a, b));
    }
}

fn hash_updated_order(s: &App, ids: impl Iterator<Item = impl AsRef<str>>, h: &mut DefaultHasher) {
    let mut rows: Vec<(i64, &str)> = Vec::new();
    for raw in ids {
        let sid = raw.as_ref();
        for target in [sid, s.root_of(sid)] {
            if let Some(info) = s.session_untracked(target) {
                let id = info.id.as_str();
                if !rows.iter().any(|(_, existing)| *existing == id) {
                    rows.push((info.updated, id));
                }
            }
        }
    }
    rows.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    rows.len().hash(h);
    for (_, id) in rows {
        id.hash(h);
    }
}

/// Computes `(lineage_cell_id, digest)` for list-based sidebar surfaces without touching any
/// `Tracked` cells outside `sidebar-contents`'s own subscriptions.
pub(super) fn stamp(s: &App, surface: NavSurface) -> (u8, u64, u64) {
    let lineage = crate::session_cost::sessions_lineage_version(s);
    let structural = crate::session_cost::sessions_structural_version(s);
    let recent_page_ver = (Tracked::id(&s.recent_page), Tracked::version(&s.recent_page));
    let now_min = match *s.kernel.slots.untracked(&crate::tick::NOW_MINUTE) {
        Some(min) => min * 60_000,
        None => Tracked::untracked(&s.now_ms).div_euclid(60_000) * 60_000,
    };
    let settings = Tracked::untracked(&s.settings);
    let include_subagents = match surface {
        NavSurface::Customize => true,
        NavSurface::NewNavSessions => settings.new_navigation.subagents,
        _ => false,
    };
    let cutoff_days = if surface == NavSurface::NewNavSessions {
        crate::shell::navigation::view_model::show_window_days(&settings.new_navigation)
    } else {
        None
    };
    let inbox_cutoff = if surface == NavSurface::Inbox {
        let here = crate::servers::runtime::active(s);
        s.kernel
            .slots
            .untracked(&crate::restore::RESTORE)
            .inbox_server_cutoffs
            .as_ref()
            .and_then(|m| m.get(here.scope().as_str()).copied())
    } else {
        None
    };
    let recent_date_group = surface == NavSurface::ConsolidatedList
        && s.kernel.slots.untracked(&RECENT_VIEW).view.group_by == GroupBy::Date;
    let key = CacheKey {
        structural,
        recent_page: recent_page_ver,
        now_min,
        surface: surface_tag(surface),
        include_subagents,
        cutoff_days,
        inbox_cutoff,
        running_ver: (Tracked::id(&s.running), Tracked::version(&s.running)),
        requests_ver: (Tracked::id(&s.requests), Tracked::version(&s.requests)),
        pending_ver: (Tracked::id(&s.pending), Tracked::version(&s.pending)),
        recent_date_group,
    };

    let digest = CACHE.with_borrow_mut(|slot| {
        if let Some(c) = slot.as_ref()
            && c.key == key
        {
            return c.digest;
        }
        let sessions = Tracked::untracked(&s.sessions);
        let recent_page = Tracked::untracked(&s.recent_page);
        let mut cache = slot.take().unwrap_or_else(|| StampCache {
            key,
            lineage: (0, 0),
            order: Vec::new(),
            settled_order: Vec::new(),
            digest: 0,
        });
        let same_shape = cache.lineage == lineage
            && cache.key.surface == key.surface
            && cache.key.include_subagents == key.include_subagents;
        if !same_shape {
            cache.order.clear();
            cache.order.extend(
                sessions
                    .iter()
                    .enumerate()
                    .filter(|(_, i)| include_subagents || i.parent.is_none())
                    .map(|(idx, _)| idx),
            );
            if cache.order.capacity() > cache.order.len().saturating_mul(2).saturating_add(64) {
                cache.order.shrink_to(cache.order.len());
            }
            if surface == NavSurface::Inbox {
                cache.settled_order.clear();
                cache.settled_order.extend_from_slice(&cache.order);
                if cache.settled_order.capacity() > cache.settled_order.len().saturating_mul(2).saturating_add(64) {
                    cache.settled_order.shrink_to(cache.settled_order.len());
                }
            } else {
                cache.settled_order.clear();
                cache.settled_order.shrink_to_fit();
            }
        }
        ensure_sorted(&mut cache.order, |a, b| {
            let (sa, sb) = (&sessions[a], &sessions[b]);
            rank_ts(surface, recent_page, sb)
                .cmp(&rank_ts(surface, recent_page, sa))
                .then_with(|| sa.id.as_str().cmp(sb.id.as_str()))
        });
        if surface == NavSurface::Inbox {
            ensure_sorted(&mut cache.settled_order, |a, b| {
                let (sa, sb) = (&sessions[a], &sessions[b]);
                sb.idle
                    .unwrap_or(sb.updated)
                    .cmp(&sa.idle.unwrap_or(sa.updated))
                    .then_with(|| sa.id.as_str().cmp(sb.id.as_str()))
            });
        }

        let mut h = DefaultHasher::new();
        (lineage, key.surface, include_subagents, cache.order.len()).hash(&mut h);
        let cutoff_1d = now_min.saturating_sub(DAY_MS);
        let cutoff_7d = now_min.saturating_sub(7 * DAY_MS);
        let cutoff_30d = now_min.saturating_sub(30 * DAY_MS);
        let cutoff_custom = cutoff_days.map(|d| now_min.saturating_sub(d.saturating_mul(DAY_MS)));

        for &idx in &cache.order {
            let i = &sessions[idx];
            let ts = rank_ts(surface, recent_page, i);
            let age = age_bucket(now_min, ts);
            (
                idx,
                i.project.as_str(),
                &*i.title,
                i.archived,
                i.created,
                i.busy,
                i.idle,
                i.unread(),
                i.outcome_str(),
                age,
            )
                .hash(&mut h);
            match surface {
                NavSurface::Inbox => {
                    let settled_ts = i.idle.unwrap_or(i.updated);
                    let passes = inbox_cutoff.is_none_or(|c| {
                        c <= 0 || settled_ts.max(i.updated).max(i.created) >= c
                    });
                    (age_bucket(now_min, settled_ts), age_bucket(now_min, i.updated), passes).hash(&mut h);
                }
                NavSurface::Recent => {
                    (ts >= cutoff_7d).hash(&mut h);
                }
                NavSurface::ConsolidatedList => {
                    let day = recent_date_group.then(|| recent_view::local_day_cached(ts, now_min));
                    (ts >= cutoff_7d, day).hash(&mut h);
                }
                NavSurface::NewNavSessions => {
                    let win_bits = u8::from(ts >= cutoff_1d)
                        | (u8::from(ts >= cutoff_7d) << 1)
                        | (u8::from(ts >= cutoff_30d) << 2)
                        | (u8::from(cutoff_custom.is_none_or(|c| ts >= c)) << 3);
                    (win_bits, age_bucket(now_min, i.updated)).hash(&mut h);
                }
                _ => {}
            }
        }
        if surface == NavSurface::Inbox {
            cache.settled_order.hash(&mut h);
        }
        if surface == NavSurface::NewNavSessions {
            let running = Tracked::untracked(&s.running);
            if running.len() > 1 {
                hash_updated_order(s, running.iter(), &mut h);
            }
            let requests = Tracked::untracked(&s.requests);
            if requests.len() > 1 {
                hash_updated_order(s, requests.iter().map(|(sid, _)| sid), &mut h);
            }
        }
        let requests = Tracked::untracked(&s.requests);
        if !requests.is_empty() {
            let mut req_sum = 0u64;
            for (sid, _) in requests {
                let mut rh = DefaultHasher::new();
                let proj = s.session_untracked(sid).map(|i| i.project.as_str());
                (sid.as_str(), proj).hash(&mut rh);
                req_sum = req_sum.wrapping_add(rh.finish());
            }
            req_sum.hash(&mut h);
        }
        let pending = Tracked::untracked(&s.pending);
        if !pending.is_empty() {
            for p in pending {
                let sid = p.session();
                let proj = s.session_untracked(sid).map(|i| i.project.as_str());
                (sid, proj).hash(&mut h);
            }
        }
        let digest = h.finish();
        cache.key = key;
        cache.lineage = lineage;
        cache.digest = digest;
        *slot = Some(cache);
        digest
    });
    (3, lineage.0, digest)
}