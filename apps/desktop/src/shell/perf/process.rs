//! Shared process-wide memory sampler and history built directly on `rune_perf_monitor`.
//!
//! One [`ProcessSampler`] + [`ProcessHistory`] serves every window in the process:
//! - Staggered windows share a single 1 Hz request cadence (no double OS polling).
//! - Each completed [`MemorySample`] acquisition timestamp is ingested exactly once.
//! - Rest reclaim is bracketed asynchronously through an explicit [`RestReclaimState`] machine;
//!   `procwatch::usage()` is never called synchronously on the UI thread inside `rest_all`.
//! - On `wasm32`, no OS worker is started and snapshots report `status = "unsupported"`.

use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use rune::time::Instant;
use rune_perf_monitor::{MemorySample, ProcessHistory, ProcessSampler, SamplingLease};

use super::snapshot::{PerfMemoryPoint, PerfProcess, ProcessStatus};

/// Minimum interval between process-wide OS memory read requests across all open windows.
const REQUEST_CADENCE: Duration = Duration::from_secs(1);

/// Maximum age of a pre-rest sample still eligible to pair with a post-rest reading.
#[cfg(not(target_arch = "wasm32"))]
const MAX_REST_BEFORE_AGE: Duration = Duration::from_secs(10);

/// Common monotonic launch origin shared across frame `atMs` and memory `atMs`.
pub fn launch_origin() -> Instant {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    *ORIGIN.get_or_init(rune::time::now)
}

/// Converts a monotonic instant to milliseconds since [`launch_origin`].
pub fn at_ms(at: Instant) -> f64 {
    at.saturating_duration_since(launch_origin()).as_secs_f64() * 1000.0
}

/// Explicit state machine for pairing a pre-rest resident reading with an asynchronous post-rest
/// reading from the `rune-perf-memory` worker thread.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum RestReclaimState {
    #[default]
    Idle,
    AwaitingAfter {
        before_rss: u64,
        rest_at: Instant,
    },
}

#[derive(Default)]
struct SharedInner {
    history: ProcessHistory,
    revision: u64,
    last_requested_at: Option<Instant>,
    last_ingested_at: Option<Instant>,
    rest_reclaim: RestReclaimState,
}

struct SharedProcess {
    sampler: ProcessSampler,
    inner: Mutex<SharedInner>,
}

fn shared() -> &'static SharedProcess {
    static INSTANCE: OnceLock<SharedProcess> = OnceLock::new();
    INSTANCE.get_or_init(|| SharedProcess {
        sampler: ProcessSampler::default(),
        inner: Mutex::new(SharedInner::default()),
    })
}

/// Acquires a process memory [`SamplingLease`] for one visible, non-frozen window.
pub fn subscribe() -> SamplingLease {
    shared().sampler.subscribe()
}

/// Requests an off-thread sample if the process-wide 1 Hz cadence allows it, and ingests any newly
/// completed sample exactly once. Never blocks on OS I/O.
pub fn poll_sample(lease: &SamplingLease, now: Instant) -> u64 {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (lease, now);
        return 0;
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let sp = shared();
        let latest = sp.sampler.latest();
        let (should_request, rev) = {
            let mut st = sp.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(sample) = latest {
                ingest_locked(&mut st, sample);
            }
            let due = st
                .last_requested_at
                .is_none_or(|prev| now.saturating_duration_since(prev) >= REQUEST_CADENCE);
            if due {
                st.last_requested_at = Some(now);
            }
            (due, st.revision)
        };
        if should_request {
            lease.request();
        }
        rev
    }
}

/// Schedules an asynchronous post-rest memory read if `lease` is active and a recent pre-rest
/// resident byte count is already cached. Never calls `procwatch::usage()` on the UI thread.
pub fn note_rest(lease: Option<&SamplingLease>, now: Instant) {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (lease, now);
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let Some(lease) = lease else { return };
        let sp = shared();
        let latest = sp.sampler.latest();
        let armed = {
            let mut st = sp.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(sample) = latest {
                ingest_locked(&mut st, sample);
            }
            let before = st.history.samples().last().copied().and_then(|s| {
                let fresh = now.saturating_duration_since(s.at) <= MAX_REST_BEFORE_AGE;
                fresh.then_some(s.usage.resident).flatten()
            });
            if let Some(before_rss) = before {
                st.rest_reclaim = RestReclaimState::AwaitingAfter { before_rss, rest_at: now };
                st.last_requested_at = Some(now);
                true
            } else {
                false
            }
        };
        if armed {
            lease.request();
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn ingest_locked(st: &mut SharedInner, sample: MemorySample) {
    if st.last_ingested_at.is_some_and(|prev| sample.at <= prev) {
        return;
    }
    st.last_ingested_at = Some(sample.at);
    st.history.push(sample);
    if let RestReclaimState::AwaitingAfter { before_rss, rest_at } = st.rest_reclaim
        && sample.at > rest_at
    {
        if let Some(after_rss) = sample.usage.resident {
            st.history.record_rest_reclaim(rest_at, before_rss, after_rss);
        }
        st.rest_reclaim = RestReclaimState::Idle;
    }
    st.revision = st.revision.wrapping_add(1);
}

/// Returns the current process memory snapshot view (cheap copy of `<= 24` points).
pub fn snapshot() -> PerfProcess {
    #[cfg(target_arch = "wasm32")]
    {
        PerfProcess::unsupported()
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let sp = shared();
        let latest = sp.sampler.latest();
        let mut st = sp.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sample) = latest {
            ingest_locked(&mut st, sample);
        }
        let samples: Vec<PerfMemoryPoint> = st.history.samples().map(project_sample).collect();
        let status = if samples.is_empty() { ProcessStatus::Waiting } else { ProcessStatus::Available };
        let last_rest_rss_drop_bytes = st
            .history
            .last_rest_rss_drop_bytes()
            .and_then(|d| i64::try_from(d).ok());
        PerfProcess {
            revision: st.revision,
            status,
            samples,
            rss_bytes_per_second: st.history.rss_bytes_per_second(),
            last_rest_rss_drop_bytes,
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn project_sample(s: &MemorySample) -> PerfMemoryPoint {
    PerfMemoryPoint {
        at_ms: at_ms(s.at),
        resident_bytes: s.usage.resident,
        resident_peak_bytes: s.usage.resident_peak,
        private_commit_bytes: s.usage.private_commit,
        anonymous_resident_bytes: s.usage.anonymous_resident,
        footprint_bytes: s.usage.footprint,
        footprint_peak_bytes: s.usage.footprint_peak,
        heap_live_bytes: s.heap_live_bytes,
    }
}

/// Projects an arbitrary `ProcessHistory` with an explicit origin (used by headless scenes).
pub fn project_history(history: &ProcessHistory, origin: Instant, revision: u64) -> PerfProcess {
    let samples: Vec<PerfMemoryPoint> = history
        .samples()
        .map(|s| PerfMemoryPoint {
            at_ms: s.at.saturating_duration_since(origin).as_secs_f64() * 1000.0,
            resident_bytes: s.usage.resident,
            resident_peak_bytes: s.usage.resident_peak,
            private_commit_bytes: s.usage.private_commit,
            anonymous_resident_bytes: s.usage.anonymous_resident,
            footprint_bytes: s.usage.footprint,
            footprint_peak_bytes: s.usage.footprint_peak,
            heap_live_bytes: s.heap_live_bytes,
        })
        .collect();
    let status = if samples.is_empty() { ProcessStatus::Waiting } else { ProcessStatus::Available };
    PerfProcess {
        revision,
        status,
        samples,
        rss_bytes_per_second: history.rss_bytes_per_second(),
        last_rest_rss_drop_bytes: history
            .last_rest_rss_drop_bytes()
            .and_then(|d| i64::try_from(d).ok()),
    }
}