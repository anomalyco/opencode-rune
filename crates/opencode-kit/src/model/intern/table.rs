//! O(1) hash-indexed weak-reference intern table.
//!
//! Retains every live (`strong_count() > 0`) interned value without fixed-slot round-robin
//! eviction thrash, automatically sweeping dead weak slots on table growth (`>= 25%` dead) and
//! on explicit [`WeakInterner::prune`] sweeps (called by memory reclaim).

use std::collections::HashMap;
use std::mem;
use std::sync::{Arc, Mutex, PoisonError, Weak};

enum Bucket<T> {
    One(Weak<T>),
    /// Rare 64-bit hash collision chain, boxed so the common single-entry bucket stays `16 B`.
    Many(Box<Vec<Weak<T>>>),
}

struct InternTable<T> {
    /// Lazily initialized so `WeakInterner::new()` is `const fn` and empty interners hold `0 B`.
    map: Option<HashMap<u64, Bucket<T>>>,
}

impl<T> InternTable<T> {
    const fn new() -> Self {
        Self { map: None }
    }
}

pub(super) struct WeakInterner<T> {
    table: Mutex<InternTable<T>>,
}

impl<T> WeakInterner<T> {
    pub(super) const fn new() -> Self {
        Self {
            table: Mutex::new(InternTable::new()),
        }
    }

    pub(super) fn get_or_insert<V>(
        &self,
        hash: u64,
        value: V,
        matches: impl Fn(&T, &V) -> bool,
        make: impl FnOnce(V) -> T,
    ) -> Arc<T> {
        let mut table = self.table.lock().unwrap_or_else(PoisonError::into_inner);
        let map = table.map.get_or_insert_default();
        if let Some(bucket) = map.get_mut(&hash) {
            let (prev, new_arc) = match bucket {
                Bucket::One(weak) => {
                    if let Some(arc) = weak.upgrade() {
                        if matches(&arc, &value) {
                            return arc;
                        }
                        let new_arc = Arc::new(make(value));
                        let prev = mem::replace(weak, Weak::new());
                        (prev, new_arc)
                    } else {
                        let new_arc = Arc::new(make(value));
                        *weak = Arc::downgrade(&new_arc);
                        return new_arc;
                    }
                }
                Bucket::Many(slots) => {
                    let mut first_dead: Option<usize> = None;
                    for (i, weak) in slots.iter().enumerate() {
                        if let Some(arc) = weak.upgrade() {
                            if matches(&arc, &value) {
                                return arc;
                            }
                        } else if first_dead.is_none() {
                            first_dead = Some(i);
                        }
                    }
                    let new_arc = Arc::new(make(value));
                    let downgraded = Arc::downgrade(&new_arc);
                    if let Some(i) = first_dead {
                        slots[i] = downgraded;
                    } else {
                        slots.push(downgraded);
                    }
                    return new_arc;
                }
            };
            *bucket = Bucket::Many(Box::new(vec![prev, Arc::downgrade(&new_arc)]));
            return new_arc;
        }
        Self::prune_before_grow(map);
        let new_arc = Arc::new(make(value));
        map.insert(hash, Bucket::One(Arc::downgrade(&new_arc)));
        new_arc
    }

    /// Collects live candidates sharing `hash` under the lock without running comparisons
    /// (zero heap allocation on the common 0- or 1-candidate case).
    pub(super) fn candidates(&self, hash: u64) -> (Option<Arc<T>>, Vec<Arc<T>>) {
        let table = self.table.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(bucket) = table.map.as_ref().and_then(|map| map.get(&hash)) else {
            return (None, Vec::new());
        };
        match bucket {
            Bucket::One(weak) => (weak.upgrade(), Vec::new()),
            Bucket::Many(slots) => {
                let mut first: Option<Arc<T>> = None;
                let mut extra: Vec<Arc<T>> = Vec::new();
                for weak in slots.iter() {
                    if let Some(arc) = weak.upgrade() {
                        if first.is_none() {
                            first = Some(arc);
                        } else {
                            extra.push(arc);
                        }
                    }
                }
                (first, extra)
            }
        }
    }

    /// Inserts a pre-built `Arc<T>`, returning an already-interned match when `matches` succeeds
    /// under the lock (caller guarantees `matches` never compresses or decompresses).
    pub(super) fn insert_premade(
        &self,
        hash: u64,
        arc: Arc<T>,
        matches: impl Fn(&T, &T) -> bool,
    ) -> Arc<T> {
        let existing = {
            let mut table = self.table.lock().unwrap_or_else(PoisonError::into_inner);
            let map = table.map.get_or_insert_default();
            if let Some(bucket) = map.get_mut(&hash) {
                let mut found: Option<Arc<T>> = None;
                let promote = match bucket {
                    Bucket::One(weak) => {
                        if let Some(existing) = weak.upgrade() {
                            if matches(&existing, &arc) {
                                found = Some(existing);
                                None
                            } else {
                                Some(mem::replace(weak, Weak::new()))
                            }
                        } else {
                            *weak = Arc::downgrade(&arc);
                            None
                        }
                    }
                    Bucket::Many(slots) => {
                        let mut first_dead: Option<usize> = None;
                        for (i, weak) in slots.iter().enumerate() {
                            if let Some(existing) = weak.upgrade() {
                                if matches(&existing, &arc) {
                                    found = Some(existing);
                                    break;
                                }
                            } else if first_dead.is_none() {
                                first_dead = Some(i);
                            }
                        }
                        if found.is_none() {
                            let downgraded = Arc::downgrade(&arc);
                            if let Some(i) = first_dead {
                                slots[i] = downgraded;
                            } else {
                                slots.push(downgraded);
                            }
                        }
                        None
                    }
                };
                if let Some(prev) = promote {
                    *bucket = Bucket::Many(Box::new(vec![prev, Arc::downgrade(&arc)]));
                }
                found
            } else {
                Self::prune_before_grow(map);
                map.insert(hash, Bucket::One(Arc::downgrade(&arc)));
                None
            }
        };
        existing.unwrap_or(arc)
    }

    fn prune_dead(map: &mut HashMap<u64, Bucket<T>>) {
        map.retain(|_, bucket| {
            let demote = match bucket {
                Bucket::One(weak) => return weak.strong_count() > 0,
                Bucket::Many(slots) => {
                    slots.retain(|w| w.strong_count() > 0);
                    match slots.len() {
                        0 => return false,
                        1 => slots.pop(),
                        _ => {
                            if slots.capacity() > slots.len().saturating_mul(2) {
                                slots.shrink_to_fit();
                            }
                            return true;
                        }
                    }
                }
            };
            if let Some(only) = demote {
                *bucket = Bucket::One(only);
                true
            } else {
                false
            }
        });
    }

    fn prune_before_grow(map: &mut HashMap<u64, Bucket<T>>) {
        let before = map.len();
        if before == 0 || before < map.capacity() {
            return;
        }
        Self::prune_dead(map);
        let dead = before.saturating_sub(map.len());
        if dead.saturating_mul(4) >= before
            && map.capacity() > map.len().saturating_mul(2).saturating_add(32)
        {
            map.shrink_to(map.len().saturating_add(16));
        }
    }

    pub(super) fn prune(&self) {
        let dropped_empty = {
            let mut table = self.table.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(map) = table.map.as_mut() else {
                return;
            };
            Self::prune_dead(map);
            if map.is_empty() {
                table.map.take()
            } else {
                if map.capacity() > map.len().saturating_mul(2).saturating_add(16) {
                    map.shrink_to(map.len().saturating_add(16));
                }
                None
            }
        };
        drop(dropped_empty);
    }

    pub(super) fn table_bytes(&self) -> usize {
        let table = self.table.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(map) = table.map.as_ref() else {
            return 0;
        };
        let base = map
            .capacity()
            .saturating_mul(size_of::<u64>() + size_of::<Bucket<T>>() + 1);
        map.values().fold(base, |acc, bucket| match bucket {
            Bucket::One(_) => acc,
            Bucket::Many(slots) => acc
                .saturating_add(size_of::<Vec<Weak<T>>>())
                .saturating_add(slots.capacity().saturating_mul(size_of::<Weak<T>>())),
        })
    }
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<Bucket<Box<str>>>() == 16);
