//! Mutex-guarded reader queue paired with lock-free atomic mirrors refreshed inside the critical
//! section on every mutating lock drop so quiet 165 Hz frames read `epoch`, `in_flight`, and
//! `stalled` with zero `Mutex::lock` overhead.

#![forbid(unsafe_code)]

use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::{LaneHealth, QueueState};

pub(super) struct SharedQueue {
    state: Mutex<QueueState>,
    epoch: AtomicU64,
    in_flight: AtomicUsize,
    stalled: AtomicBool,
}

pub(super) struct QueueWriteGuard<'a> {
    shared: &'a SharedQueue,
    guard: MutexGuard<'a, QueueState>,
}

impl Deref for QueueWriteGuard<'_> {
    type Target = QueueState;
    #[inline]
    fn deref(&self) -> &QueueState { &self.guard }
}

impl DerefMut for QueueWriteGuard<'_> {
    #[inline]
    fn deref_mut(&mut self) -> &mut QueueState { &mut self.guard }
}

impl Drop for QueueWriteGuard<'_> {
    #[inline]
    fn drop(&mut self) { self.shared.sync_mirrors(&self.guard); }
}

impl SharedQueue {
    pub(super) fn new(state: QueueState) -> Arc<Self> {
        let (epoch, in_flight, stalled) = match &state {
            QueueState::Running(q) => (
                q.epoch,
                q.active.len().saturating_add(q.jobs.len()),
                matches!(q.health, LaneHealth::Stalled { .. }),
            ),
            QueueState::Stopped => (0, 0, false),
        };
        Arc::new(Self {
            state: Mutex::new(state),
            epoch: AtomicU64::new(epoch),
            in_flight: AtomicUsize::new(in_flight),
            stalled: AtomicBool::new(stalled),
        })
    }

    #[inline]
    pub(super) fn lock(&self) -> MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[inline]
    pub(super) fn lock_mut(&self) -> QueueWriteGuard<'_> {
        QueueWriteGuard { shared: self, guard: self.lock() }
    }

    #[inline]
    pub(super) fn try_lock(&self) -> Option<MutexGuard<'_, QueueState>> {
        self.state.try_lock().ok()
    }

    fn sync_mirrors(&self, state: &QueueState) {
        match state {
            QueueState::Running(q) => {
                self.epoch.store(q.epoch, Ordering::Release);
                self.in_flight.store(q.active.len().saturating_add(q.jobs.len()), Ordering::Release);
                self.stalled.store(matches!(q.health, LaneHealth::Stalled { .. }), Ordering::Release);
            }
            QueueState::Stopped => {
                self.epoch.store(0, Ordering::Release);
                self.in_flight.store(0, Ordering::Release);
                self.stalled.store(false, Ordering::Release);
            }
        }
    }

    #[inline] pub(super) fn epoch(&self) -> u64 { self.epoch.load(Ordering::Acquire) }
    #[inline] pub(super) fn in_flight(&self) -> usize { self.in_flight.load(Ordering::Acquire) }
    #[inline] pub(super) fn is_stalled(&self) -> bool { self.stalled.load(Ordering::Acquire) }
}
