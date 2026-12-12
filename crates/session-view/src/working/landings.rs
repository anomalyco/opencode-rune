//! A new turn can seal a footer before its reply has landed. The footer
//! takes its own live binding with it. The next turn gets fresh ink.
use super::{Fade, Handoff, LandingOwner, Working, fade, handoff::STALL};
use crate::TimelineHost;

#[derive(Default)]
pub(super) struct Landings {
    current: Option<(Box<str>, LandingOwner)>,
    sealed: Vec<Sealed>,
}

struct Sealed {
    owner: LandingOwner,
    key: String,
    footer: Fade,
    phase: Phase,
}

enum Phase {
    Waiting { height: Option<f32>, deadline: f64 },
    Showing { until: f64 },
}

impl Sealed {
    fn landed(&mut self, now: f64) {
        self.footer.show(&self.key, true, now, false);
        self.phase = Phase::Showing { until: now + f64::from(fade::HANDOFF_DELAY + fade::FADE_IN) };
    }

    fn deadline(&self) -> f64 {
        match self.phase {
            Phase::Waiting { deadline, .. } => deadline,
            Phase::Showing { until } => until,
        }
    }
}

pub(super) enum Change {
    Same,
    Replace { current: Option<(Box<str>, LandingOwner)>, seal: bool },
}

impl Landings {
    pub(super) fn change(&self, turn: Option<(&str, Option<&LandingOwner>, &str)>) -> Change {
        let next = turn.and_then(|(_, owner, key)| owner.map(|o| (key, o)));
        if self.current.as_ref().map(|(k, o)| (&**k, o)) == next { return Change::Same; }
        let seal = self.current.as_ref().is_some_and(|(old, _)| turn.is_some_and(|(_, _, key)| key != &**old));
        Change::Replace { current: next.map(|(k, o)| (k.into(), o.clone())), seal }
    }

    pub(super) fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        if self.current.as_ref().is_some_and(|(_, owner)| !keep(&owner.session)) {
            self.current = None;
        }
        self.sealed.retain(|s| keep(&s.owner.session));
    }

    pub(super) fn bytes(&self) -> usize {
        let bytes = |o: &LandingOwner| o.session.capacity() + o.run_key.capacity() + o.reply_id.capacity() + o.row_key.capacity();
        self.current.as_ref().map_or(0, |(k, o)| k.len() + bytes(o))
            + self.sealed.capacity() * size_of::<Sealed>()
            + self.sealed.iter().map(|s| bytes(&s.owner) + s.key.capacity() * 2).sum::<usize>()
    }
}

impl Working {
    pub(super) fn advance_landings<S: TimelineHost>(&mut self, s: &S, now: f64, change: Change) -> bool {
        let quiet = s.reduced_motion() || s.software_decorative_reduced();
        let follows = |id: &str| !quiet && s.active_session_id() == Some(id) && s.ends().at_end(id) && !s.is_session_stopped(id);
        let pending = &mut self.landings;
        let before = pending.sealed.len();
        pending.sealed.retain_mut(|item| {
            let owner = &item.owner;
            if !follows(&owner.session) { return false; }
            match &mut item.phase {
                Phase::Showing { until } => return now < *until,
                Phase::Waiting { deadline, height } => {
                    let marks = s.ends().recall.marks(&owner.session);
                    let drawn = marks.height(&owner.row_key);
                    if *height != drawn {
                        *height = drawn;
                        *deadline = now + STALL;
                    }
                    if marks.at_rest(&owner.row_key) || now >= *deadline { item.landed(now); }
                }
            }
            true
        });
        if let Change::Replace { current, seal } = change
            && let Some((_, owner)) = std::mem::replace(&mut pending.current, current)
            && seal && follows(&owner.session)
        {
            let key = format!("{}\0{}", owner.session, owner.run_key);
            if self.fades.working.is_visible_for(&key) {
                let working = std::mem::take(&mut self.fades.working);
                working.show(&key, false, now, false);
                let footer = std::mem::take(&mut self.fades.footer);
                let marks = s.ends().recall.marks(&owner.session);
                let phase = Phase::Waiting { height: marks.height(&owner.row_key), deadline: now + STALL };
                let mut item = Sealed { owner, key, footer, phase };
                if marks.at_rest(&item.owner.row_key) { item.landed(now); }
                // Only the recent tail can still be visible. Bound pending
                // effects even when replaying a burst of queued prompts.
                if pending.sealed.len() == 16 { pending.sealed.remove(0); }
                pending.sealed.push(item);
                return true;
            }
        }
        pending.sealed.len() != before
    }

    pub(crate) fn sealed_footer(&self, session: &str, reply: &str) -> Option<&Fade> {
        self.landings.sealed.iter().find(|s| s.owner.session == session && s.owner.reply_id == reply).map(|s| &s.footer)
    }

    pub(super) fn release_sealed(&mut self, owner: &LandingOwner, now: f64) -> bool {
        let Some(item) = self.landings.sealed.iter_mut().find(|s| s.owner == *owner && matches!(s.phase, Phase::Waiting { .. })) else { return false };
        item.landed(now);
        self.bump_session(&owner.session);
        true
    }

    fn waiting(&self) -> impl Iterator<Item = &LandingOwner> {
        let active = match &self.handoff {
            Handoff::Settling { owner, .. } => Some(owner),
            _ => None,
        };
        active.into_iter().chain(self.landings.sealed.iter().filter_map(|s| matches!(s.phase, Phase::Waiting { .. }).then_some(&s.owner)))
    }

    pub fn settling_owner(&self, owner: &LandingOwner) -> bool {
        self.waiting().any(|o| o == owner)
    }

    pub fn is_settling_row_key(&self, session: &str, row_key: &str) -> bool {
        self.waiting().any(|o| o.session == session && o.row_key == row_key)
    }

    pub fn settling_row_key(&self, session: &str) -> Option<&str> {
        self.waiting().find(|o| o.session == session).map(|o| o.row_key.as_str())
    }

    fn landing(&self, session: &str, row_key: &str, reply_id: &str, part: usize) -> Option<&LandingOwner> {
        self.waiting().find(|o| o.session == session && o.row_key == row_key && o.reply_id == reply_id && o.part == part)
    }

    pub fn settling_row(&self, session: &str, row_key: &str, reply_id: &str, part: usize) -> bool {
        self.landing(session, row_key, reply_id, part).is_some()
    }

    pub fn settling_owner_for(&self, session: &str, row_key: &str, reply_id: &str, part: usize) -> Option<LandingOwner> {
        self.landing(session, row_key, reply_id, part).cloned()
    }

    pub(super) fn settle_deadline(&self) -> Option<f64> {
        let active = match self.handoff {
            Handoff::Settling { deadline, .. } => Some(deadline),
            _ => None,
        };
        active.into_iter().chain(self.landings.sealed.iter().map(Sealed::deadline)).reduce(f64::min)
    }
}
