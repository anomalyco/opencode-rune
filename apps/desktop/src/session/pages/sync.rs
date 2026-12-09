//! Provenance of resident transcripts. A SQLite copy or speculative page is readable, but
//! cannot replace the first explicit server read (including its media capabilities).
use std::collections::{HashMap, HashSet, VecDeque};

const MAX_BORN_LIVE: usize = 512;

#[derive(Clone, Copy, Default)]
enum Origin { #[default] Preview, Server }
enum Event { Preview, ServerRead }

fn step(origin: &mut Origin, event: Event) {
    *origin = match event { Event::Preview => Origin::Preview, Event::ServerRead => Origin::Server };
}

#[derive(Default)]
pub(crate) struct Transcripts {
    origins: HashMap<String, Origin>,
    born_live: HashSet<String>,
    born_order: VecDeque<String>,
}

impl Transcripts {
    pub(crate) fn live(&self, id: &str) -> bool { matches!(self.origins.get(id), Some(Origin::Server)) }
    pub(crate) fn preview(&mut self, id: &str) { step(self.origins.entry(id.to_owned()).or_default(), Event::Preview); }
    pub(crate) fn server_read(&mut self, id: &str) { step(self.origins.entry(id.to_owned()).or_default(), Event::ServerRead); }
    pub(crate) fn note_born_live(&mut self, id: &str) {
        if id.is_empty() || !self.born_live.insert(id.to_owned()) { return; }
        self.born_order.push_back(id.to_owned());
        while self.born_live.len() > MAX_BORN_LIVE {
            let Some(old) = self.born_order.pop_front() else { break };
            self.born_live.remove(&old);
        }
    }
    pub(crate) fn is_born_live(&self, id: &str) -> bool { self.born_live.contains(id) }
    pub(crate) fn clear_born_live(&mut self) { self.born_live.clear(); self.born_order.clear(); }
    pub(crate) fn forget_born_live(&mut self, id: &str) {
        if self.born_live.remove(id) { self.born_order.retain(|k| k != id); }
    }
    pub(crate) fn estimated_bytes(&self) -> usize {
        let orig = self.origins.capacity().saturating_mul(size_of::<(String, Origin)>() + 1)
            .saturating_add(self.origins.keys().fold(0usize, |a, k| a.saturating_add(k.capacity())));
        let live = self.born_live.capacity().saturating_mul(size_of::<String>() + 1)
            .saturating_add(self.born_live.iter().fold(0usize, |a, k| a.saturating_add(k.capacity())))
            .saturating_add(self.born_order.capacity().saturating_mul(size_of::<String>()))
            .saturating_add(self.born_order.iter().fold(0usize, |a, k| a.saturating_add(k.capacity())));
        orig.saturating_add(live)
    }
    pub(super) fn clear(&mut self) {
        self.origins.clear();
        self.origins.shrink_to_fit();
        self.born_live.clear();
        self.born_live.shrink_to_fit();
        self.born_order.clear();
        self.born_order.shrink_to_fit();
    }
    pub(super) fn retain(&mut self, keep: &dyn Fn(&str) -> bool) {
        self.origins.retain(|id, _| keep(id));
        self.origins.shrink_to(self.origins.len().saturating_mul(2));
        self.born_live.retain(|id| keep(id));
        self.born_live.shrink_to(self.born_live.len().saturating_mul(2));
        self.born_order.retain(|id| self.born_live.contains(id));
        self.born_order.shrink_to(self.born_order.len().saturating_mul(2));
    }
    pub(super) fn forget(&mut self, id: &str) {
        self.origins.remove(id);
        self.forget_born_live(id);
    }
}