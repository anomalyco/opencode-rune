//! A few recently opened groups per group-hash session. The parent owns transcript
//! revision, source, Code Mode flags and dirty-boundary invalidation. A fold changes
//! the visible slice, never the plan. No transcript references survive the build.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::num::NonZeroU64;
use std::rc::Rc;

use opencode_kit::model::{Message, Transcript};

use super::{CACHE, SessionLru, extra_after_for, ids_disclosure_stamp, steps_from_locs, with_entry};
use crate::TimelineHost;
use crate::timeline::{GroupLocs, stamp_cache};
use crate::turns::{Loc, Step, plan::GroupPlan};

/// Shared between the settled stamp and its plan. Only these host reads can
/// invalidate a mounted body; a closed header has no body dependencies.
#[derive(Default)]
pub(crate) struct Dependencies {
    ids: Box<[Box<str>]>,
    exact: Box<[Box<str>]>,
    shells: Box<[Box<str>]>,
    pub(crate) math: bool,
    pub(crate) diagram: bool,
    pub(crate) markdown: bool,
    pub(crate) fallback: bool,
    links: bool,
    images: bool,
    width_sensitive: bool,
}

impl Dependencies {
    pub(crate) fn new<S: TimelineHost>(s: &S, session: &str, steps: &[Step]) -> Self {
        let mut deps = Self {
            ids: stamp_cache::collect_action_ids(steps),
            fallback: crate::tools::script::has_open_fallback(s, session, steps),
            ..Self::default()
        };
        let mut exact = Vec::new();
        let mut shells = Vec::new();
        for st in steps {
            match st {
                Step::Thought { msg, index, body, .. } => {
                    exact.push(format!("r-{msg}-{index}").into_boxed_str());
                    deps.math |= body.may_have_math();
                    deps.diagram |= body.may_have_mermaid();
                }
                Step::Notice(n) => exact.push(format!("ev-{}", n.id).into_boxed_str()),
                Step::Text { body } => {
                    deps.math |= body.may_have_math();
                    deps.diagram |= body.may_have_mermaid();
                    deps.links |= body.may_have_tick();
                    deps.markdown |= body.may_have_image();
                }
                _ => {
                    let Some(t) = st.tool_ref() else { continue };
                    deps.images |= !t.files.is_empty();
                    deps.width_sensitive |= crate::turns::codemode::split_tool_namespace(t.name).is_some();
                    if matches!(t.name, "shell" | "bash") {
                        let call = crate::tools::Call::from_payload(t.id, t.name, t.status, t.payload);
                        if let Some((id, _)) = crate::tools::shell_follow(&call, |_| false) {
                            shells.push(Box::from(id));
                        }
                    }
                }
            }
        }
        deps.exact = exact.into_boxed_slice();
        deps.shells = shells.into_boxed_slice();
        deps
    }

    pub(crate) fn bytes(&self) -> usize {
        size_of::<Self>() + [&self.ids, &self.exact, &self.shells].iter()
            .map(|ids| size_of_val(ids.as_ref()) + ids.iter().map(|id| id.len()).sum::<usize>()).sum::<usize>()
    }

    fn geometry<S: TimelineHost>(&self, s: &S, session: &str, key: &str) -> u64 {
        let mut h = DefaultHasher::new();
        ids_disclosure_stamp(s.expanded(), session, Some(key), &self.ids, &self.exact).hash(&mut h);
        self.fallback.then(|| s.script_file_version(session)).hash(&mut h);
        self.width_sensitive.then(|| crate::tools::column_min(s, session, crate::style::content_w()).to_bits()).hash(&mut h);
        if !self.shells.is_empty() {
            s.shell_output_version().hash(&mut h);
            for id in &self.shells {
                s.shell_output(id).map(str::len).hash(&mut h);
            }
        }
        h.finish()
    }

    pub(crate) fn stamp<S: TimelineHost>(&self, s: &S, session: &str, key: &str) -> u64 {
        let mut h = DefaultHasher::new();
        (self.geometry(s, session, key), rune::text::font_epoch(), stamp_cache::action_stamp(s, &self.ids),
            s.copied_state().session_stamp(session), s.session_directory(session),
            self.links.then(|| s.code_links_version(session)),
            self.math.then(crate::timeline::math_version_tracked),
            self.diagram.then(|| (s.diagrams().open_id(), crate::diagram::shown_id(), rune_kit::mermaid::web_ready_generation())),
        ).hash(&mut h);
        if self.images || self.markdown {
            let m = s.media_store();
            (m.markdown.version(), m.media.version(), m.viewing.as_ref().map(|v| v.id.as_str())).hash(&mut h);
        }
        let overrides = s.code_wrap_overrides();
        super::code_wrap_stamp(overrides, key).hash(&mut h);
        for id in &self.exact {
            super::code_wrap_stamp(overrides, id).hash(&mut h);
        }
        h.finish()
    }
}

struct Entry {
    clean_end: usize,
    generations: Box<[Option<NonZeroU64>]>,
    geometry: u64,
    bytes: usize,
    plan: Rc<GroupPlan>,
}

// Part generations prove the prefix within a single edited assistant message.
// For notices and unversioned parts, stop at the message boundary.
fn generation(t: &Transcript, start: usize, loc: &Loc) -> Option<NonZeroU64> {
    match t.messages.get(start + loc.entry as usize)? {
        Message::Assistant(a) => a.part_gen(loc.part as usize),
        Message::Note { step, .. } => step.part_gen(loc.part as usize),
        _ => None,
    }
}

impl Entry {
    fn prefix(&self, t: &Transcript, start: usize, group: &GroupLocs) -> usize {
        let same = self.plan.at.iter().zip(group.iter()).enumerate().take_while(|&(i, (prev, loc))| {
            prev == loc && (start + (loc.entry as usize) < self.clean_end
                || self.generations.get(i).copied().flatten().is_some_and(|g| Some(g) == generation(t, start, loc)))
        }).count();
        // The last intact run may absorb the first new step. Revisit that seam.
        self.plan.runs.partition_point(|&(i, n)| i + n < same)
    }
}

// Four 128 KiB plans per hot session at most, one at rest. Oversized plans
// still serve the current frame without pinning large script output in the LRU.
#[derive(Default)]
pub(in crate::timeline) struct Plans(SessionLru<u64, Entry, 4>);

impl Plans {
    pub(in crate::timeline) fn bytes(&self) -> usize {
        self.0.table_bytes() + self.0.iter().map(|(_, e)| e.bytes).sum::<usize>()
    }

    pub(super) fn trim(&mut self) { self.0.trim_to(1); }
    pub(super) fn invalidate_from(&mut self, at: usize) {
        for entry in self.0.values_mut() { entry.clean_end = entry.clean_end.min(at); }
    }
}

/// On a cold press the height walk can borrow the steps we just resolved. Only
/// the owned plan goes into the cache; a warm press resolves the measured tail.
pub(crate) struct Prepared<'a> {
    pub(crate) plan: Rc<GroupPlan>,
    pub(crate) fresh: Option<Vec<Step<'a>>>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve<'a, S: TimelineHost>(
    s: &S, t: &'a Transcript, key: &str, start: usize, group: &Rc<GroupLocs>, live: bool, after: bool, build: bool,
) -> Option<Prepared<'a>> {
    let session = &t.session;
    let end = start + group.last()?.entry as usize + 1;
    let scripts = s.full_codemode(session);
    let flatten = s.flatten_code_mode();
    let detail = s.timeline_detail();
    let edits = scripts && detail.placement(crate::detail::Category::Edit) != crate::detail::Placement::Hidden;
    let version = s.transcript_version(session);
    let mut h = DefaultHasher::new();
    (key, start, live, after, detail, opencode_i18n::locale().id(),
        opencode_ui::readability::stamp(), rune::text::font_epoch(), s.wrap_code_blocks(), s.session_directory(session)).hash(&mut h);
    let id = h.finish();
    let mut prefix = None;
    if let Some(version) = version {
        let cached = CACHE.with_borrow_mut(|cache| {
            with_entry(cache, s, t, version, edits, scripts, flatten, |entry| {
                let e = entry.plans.0.get_mut(&id)?;
                if end <= e.clean_end && group.digest == e.plan.at.digest {
                    return Some((e.geometry, e.plan.clone()));
                }
                if build {
                    let n = e.prefix(t, start, group);
                    prefix = Some((e.plan.clone(), n));
                }
                None
            })
        });
        if let Some((geometry, plan)) = cached {
            if !build || geometry == plan.deps.geometry(s, session, key) {
                return Some(Prepared { plan, fresh: None });
            }
            prefix = Some((plan.clone(), plan.runs.len()));
        }
    }
    if !build { return None; }
    let steps = steps_from_locs(group, t.messages.get(start..end)?, scripts)?;
    let extra = extra_after_for(&steps, after);
    let runs = prefix.as_ref().map_or(&[][..], |(plan, n)| &plan.runs[..*n]);
    let plan = Rc::new(GroupPlan::new(s, session, &steps, group.clone(), live, &extra, runs));
    let bytes = plan.bytes() + if live { group.len() * size_of::<NonZeroU64>() } else { 0 };
    if let Some(version) = version && bytes <= 128 * 1024 {
        let generations = if live { group.iter().map(|loc| generation(t, start, loc)).collect() } else { Box::default() };
        let geometry = plan.deps.geometry(s, session, key);
        CACHE.with_borrow_mut(|cache| {
            with_entry(cache, s, t, version, edits, scripts, flatten, |entry| {
                entry.plans.0.insert_or_evict(id, Entry { clean_end: end, generations, bytes, geometry, plan: plan.clone() });
            })
        });
    }
    Some(Prepared { plan, fresh: Some(steps) })
}
