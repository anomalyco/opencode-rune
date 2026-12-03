//! A recovered generation stays readable until the database acknowledges every recovered change.
//! The UI can append meanwhile, but cannot reuse either half to make room before that boundary.

use std::collections::HashMap;

pub(super) enum State {
    Recovering(HashMap<String, u64>),
    Ready,
}

pub(super) enum Event<'a> {
    Committed(&'a HashMap<String, u64>),
    ReuseRequested,
}

#[derive(PartialEq, Eq)]
pub(super) enum Effect {
    Preserve,
    AllowReuse,
}

impl State {
    pub(super) fn new(recovered: &[super::Recovered]) -> Self {
        if recovered.is_empty() {
            Self::Ready
        } else {
            Self::Recovering(recovered.iter().map(|r| (r.key.clone(), r.seq)).collect())
        }
    }
}

pub(super) fn step(state: &mut State, event: Event<'_>) -> Effect {
    if let (State::Recovering(pending), Event::Committed(done)) = (&mut *state, event) {
        pending.retain(|key, seq| done.get(key).is_none_or(|rev| *rev < *seq));
        if pending.is_empty() {
            *state = State::Ready;
        }
    }
    match state {
        State::Recovering(_) => Effect::Preserve,
        State::Ready => Effect::AllowReuse,
    }
}
