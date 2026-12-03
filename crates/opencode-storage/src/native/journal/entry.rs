//! A draft's newest revision and its last recorded change are separate: a failed append must
//! not make a still-recoverable record disappear from the next half's copy set.

use super::layout::Pos;

#[derive(Clone, Copy)]
pub(super) struct Record {
    pub seq: u64,
    pub half: usize,
    pub at: Pos,
    pub len: usize,
}

pub(super) enum State {
    Recorded(Record),
    Behind { latest: u64, recorded: Record },
    Unrecorded { latest: u64 },
}

pub(super) enum Event {
    AppendFinished {
        seq: u64,
        at: Option<(usize, Pos, usize)>,
    },
    Copied {
        half: usize,
        at: Pos,
    },
    ReuseRequested {
        half: usize,
        settled: Option<u64>,
    },
}

#[derive(PartialEq, Eq)]
pub(super) enum Effect {
    None,
    Preserve,
    AllowReuse,
}

impl State {
    pub(super) fn new(seq: u64, at: Option<(usize, Pos, usize)>) -> Self {
        let mut state = Self::Unrecorded { latest: seq };
        step(&mut state, Event::AppendFinished { seq, at });
        state
    }

    pub(super) fn latest(&self) -> u64 {
        match self {
            Self::Recorded(record) => record.seq,
            Self::Behind { latest, .. } | Self::Unrecorded { latest } => *latest,
        }
    }

    fn recorded(&self) -> Option<Record> {
        match self {
            Self::Recorded(record)
            | Self::Behind {
                recorded: record, ..
            } => Some(*record),
            Self::Unrecorded { .. } => None,
        }
    }

    pub(super) fn unsettled(&self, settled: Option<u64>) -> Option<Record> {
        self.recorded()
            .filter(|record| settled.is_none_or(|seq| seq < record.seq))
    }
}

pub(super) fn step(state: &mut State, event: Event) -> Effect {
    match event {
        Event::AppendFinished { seq, at } => {
            *state = match at {
                Some((half, at, len)) => State::Recorded(Record { seq, half, at, len }),
                None => match state.recorded() {
                    Some(recorded) => State::Behind {
                        latest: seq,
                        recorded,
                    },
                    None => State::Unrecorded { latest: seq },
                },
            };
        }
        Event::Copied { half, at } => {
            if let State::Recorded(record)
            | State::Behind {
                recorded: record, ..
            } = state
            {
                (record.half, record.at) = (half, at);
            }
        }
        Event::ReuseRequested { half, settled } => {
            if state.recorded().is_some_and(|record| record.half == half) {
                if state.unsettled(settled).is_some() {
                    return Effect::Preserve;
                }
                // Only a database-acknowledged location can be retired before its generation changes.
                *state = State::Unrecorded {
                    latest: state.latest(),
                };
            }
            return Effect::AllowReuse;
        }
    }
    Effect::None
}
