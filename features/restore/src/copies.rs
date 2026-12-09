//! Each session's transcript as it last settled on screen, kept in the app's database: a
//! discardable cache row per session (`rune.copy`), the [`KEEP`] most recently shown. A tab opened
//! without its transcript in memory asks for its copy; it arrives from the storage thread, decoded
//! there, a millisecond or two later, so a session read before stays readable while its server
//! can't be reached (a restart offline included), and one opened online paints before its page.
//! The server's page then merges into it as it would into a preview (`restore::preview`).
//!
//! Desktop keeps no copy: a tab whose session its server can't give shows the unavailable panel.
//! Written when the shown session settles (its stamp changed, nothing streaming), never per token;
//! only its last [`MESSAGES`] messages, at most [`BYTES`] uncompressed (`zstd -1` packed by
//! `opencode_kit::model::preview`). Background rewrites for the same session are gated by a
//! [`COPY_COOLDOWN_SECS`] cooldown; switching away from a tab, closing a tab, window hide/close,
//! and app quit flush deferred copies immediately.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use opencode_kit::model::{Message, Transcript, preview};
use opencode_kit::servers::ServerKey;
use rune::Tx;

use crate::{RestoreHost, RestoreRoute};

/// How many sessions keep a copy (open tabs and the recently shown).
const KEEP: usize = 30;
/// How much of a session a copy keeps: what a reader scrolls back through offline.
pub(crate) const MESSAGES: usize = 200;
const BYTES: usize = 2 << 20;
/// Minimum interval between background `rune.copy` writes for the same session.
/// Urgent flushes (tab switch away, tab close, window hide/close, app quit) bypass this cooldown.
const COPY_COOLDOWN_SECS: f64 = 120.0;
/// Sub-millisecond tolerance so early timer wakeups flush immediately instead of re-arming.
const COOLDOWN_EPS: f64 = 1e-3;
/// The copies, most recently written first (`[server, session]` pairs).
const INDEX: (&str, &str) = ("rune.copies", "index");

type PayloadSig = (usize, u64);
type ArrivedCopy = (String, String, Vec<Message>, Option<PayloadSig>);
type EncodedCopy = (ServerKey, String, u64, Vec<u8>);

/// Scheduling decision for writing a session's offline `rune.copy` row.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum CopyDue {
    /// Already written (or queued for background encode) at this stamp.
    Current,
    /// Eligible to encode and write now.
    Now,
    /// Changed since last write, held back until monotonic `clock >= until`.
    Cooldown { until: f64 },
}

#[derive(Default)]
pub struct Copies {
    /// What each session's copy was last written (or read) from.
    written: HashMap<String, u64>,
    /// `(len, hash)` of the last v7 payload read from or written to storage per session (scoped by
    /// `server`), used to skip rewriting byte-identical copies and index rows.
    written_sig: HashMap<String, PayloadSig>,
    /// Monotonic `host.clock()` timestamp when each session's copy was last written to storage.
    last_write: HashMap<String, f64>,
    /// Sessions whose settled copy rewrite was held back by [`COPY_COOLDOWN_SECS`], mapping
    /// `session_id -> (server, wake_at)`.
    deferred: HashMap<String, (ServerKey, f64)>,
    /// Previously shown `(server, session_id)` route, used to flush a session's copy immediately
    /// on tab switch away, tab close, or navigation to Home/Draft.
    last_shown: Option<(ServerKey, String)>,
    /// Last cooldown wake timestamp armed via `tx.wake_at`, avoiding duplicate wakes per poll.
    armed_wake: Cell<Option<f64>>,
    /// Newest `(server, stamp)` queued for background encoding per session (prevents duplicate
    /// spawns, drops stale worker output superseded by a newer stamp or sync write, and lets
    /// synchronous close/quit flush unlanded non-active workers).
    pending: HashMap<String, (ServerKey, u64)>,
    /// Reads the storage thread answered: the server, the session, its decoded messages (none
    /// when it had no copy), and the raw v7 payload signature, for the window's next poll.
    arrived: Arc<Mutex<Vec<ArrivedCopy>>>,
    /// Lock-free flag set after pushing into `arrived`.
    has_arrived: Arc<AtomicBool>,
    /// Copies finished encoding on a background worker, waiting to be handed to storage.
    encoded: Arc<Mutex<Vec<EncodedCopy>>>,
    /// Lock-free flag set after pushing into `encoded`.
    has_encoded: Arc<AtomicBool>,
    /// Sessions asked for: answered or not, each is asked once a run (one with no copy gets one
    /// only by being shown, which fills its transcript anyway).
    asked: HashSet<String>,
}

impl Copies {
    pub(crate) fn is_deferred(&self, id: &str) -> bool {
        self.deferred.contains_key(id)
    }

    pub(crate) fn has_deferred(&self) -> bool {
        !self.deferred.is_empty()
    }

    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub(crate) fn deferred_iter(&self) -> impl Iterator<Item = (&str, &ServerKey)> {
        self.deferred.iter().map(|(id, (srv, _))| (id.as_str(), srv))
    }

    pub(crate) fn pending_iter(&self) -> impl Iterator<Item = (&str, &ServerKey)> {
        self.pending.iter().map(|(id, (srv, _))| (id.as_str(), srv))
    }
}

fn key(server: &str, session: &str) -> String {
    format!("rune.copy\n{server}\n{session}")
}

/// A copy's bytes: the last [`MESSAGES`] messages, fewer while they're over [`BYTES`].
pub fn encode(messages: &[Message]) -> Vec<u8> {
    // Keep the byte budget while encoding, as the boot preview does. Serializing all 200
    // messages and retrying progressively shorter suffixes made the first visit to each
    // heavy tab do several full copies on the UI thread.
    preview::encode_suffix_within(&messages[messages.len().saturating_sub(MESSAGES)..], BYTES)
}

/// The tab of `id` on `server` opens without its transcript in memory: its copy is asked for.
pub fn ask_copy(host: &mut dyn RestoreHost, server: &ServerKey, id: &str) {
    if !host.persists() || host.has_transcript(id) || host.restore().copies.asked.contains(id) {
        return;
    }
    let (arrived, has_arrived) = {
        let copies = &mut host.restore_mut().copies;
        if !copies.asked.insert(id.to_owned()) {
            return;
        }
        (copies.arrived.clone(), copies.has_arrived.clone())
    };
    let wake = host.waker();
    let (server, id) = (server.as_str().to_owned(), id.to_owned());
    host.with_storage(Box::new(move |s| {
        s.caches().get_range(
            &key(&server, &id),
            i64::from(preview::MIN_VERSION)..=i64::from(preview::VERSION),
            Box::new(move |bytes| {
                let (messages, sig) = match bytes {
                    Some(b) => {
                        // Only seed `written_sig` for current-version rows so legacy v2..=v6
                        // copies upgrade to compressed v7 on their first settled rewrite.
                        let sig = (b.first() == Some(&preview::VERSION))
                            .then(|| crate::preview::payload_sig(&server, &b));
                        let msgs = preview::decode(&b).unwrap_or_default();
                        (msgs, sig)
                    }
                    None => (Vec::new(), None),
                };
                arrived
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push((server, id, messages, sig));
                has_arrived.store(true, Ordering::Release);
                if let Some(w) = wake {
                    w();
                }
            }),
        );
    }));
}

/// Arms at most one future wake for the earliest deferred copy cooldown deadline (`until > now`).
/// Keeps idle wakeup count at zero once all deferred copies have flushed or while busy past due.
fn arm_cooldown_wake(host: &dyn RestoreHost, tx: &mut Tx) {
    let copies = &host.restore().copies;
    if copies.deferred.is_empty() {
        copies.armed_wake.set(None);
        return;
    }
    let now = host.clock();
    let next = copies
        .deferred
        .values()
        .map(|(_, until)| *until)
        .filter(|&until| until.is_finite() && until > now + 1e-9)
        .reduce(f64::min);
    let Some(at) = next else {
        copies.armed_wake.set(None);
        return;
    };
    if let Some(prev) = copies.armed_wake.get()
        && prev > now + 1e-9
        && prev <= at + 1e-9
    {
        return;
    }
    copies.armed_wake.set(Some(at));
    tx.wake_at(at);
}

/// The shown session without its transcript asks for its copy; copies that arrived go into
/// transcripts nothing filled meanwhile, and an opening tab waiting on its page lands on its
/// copy. True when the screen changed.
pub fn poll_copies(host: &mut dyn RestoreHost, tx: &mut Tx) -> bool {
    flush_encoded(host);
    arm_cooldown_wake(host, tx);
    if let Some(id) = host.active_session_id()
        && !host.has_transcript(id)
        && let RestoreRoute::Session { server, id } = host.route()
        && server == host.active_server()
    {
        ask_copy(host, &server, &id);
    }
    let has_arrived = &host.restore().copies.has_arrived;
    if !has_arrived.load(Ordering::Acquire) || !has_arrived.swap(false, Ordering::AcqRel) {
        return false;
    }
    let arrived = std::mem::take(
        &mut *host.restore().copies.arrived.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    let mut changed = false;
    for (server, id, messages, sig) in arrived {
        if messages.is_empty() || host.active_server().as_str() != server || host.has_transcript(&id) {
            continue;
        }
        rune::marks::mark("state.copy");
        host.insert_transcript(id.clone(), Transcript::new(id.clone(), messages));
        let stamp = host
            .transcript(&id)
            .map(|t| crate::preview::stamp(&t.messages, host.transcript_version(&id)))
            .unwrap_or_default();
        let copies = &mut host.restore_mut().copies;
        copies.written.insert(id.clone(), stamp);
        if let Some(sig) = sig {
            copies.written_sig.insert(id.clone(), sig);
        }
        host.on_copy_received(&id);
        host.settle_timeline_jump(tx);
        changed = true;
    }
    changed
}

/// Updates the last-shown `(server, session)` route and returns the previous one when the window
/// just switched away from a session (tab switch, tab close, or route to Home/Draft).
/// Avoids touching `restore_mut` when the route has not changed.
pub(crate) fn track_shown(
    host: &mut dyn RestoreHost,
    current: Option<&(ServerKey, String)>,
) -> Option<(ServerKey, String)> {
    if host.restore().copies.last_shown.as_ref() == current {
        return None;
    }
    std::mem::replace(&mut host.restore_mut().copies.last_shown, current.cloned())
}

/// Records that `id` on `server` has a settled copy waiting on cooldown until `until`.
/// Avoids touching `restore_mut` when already recorded with the same values.
pub(crate) fn note_deferred(host: &mut dyn RestoreHost, server: &ServerKey, id: &str, until: f64) {
    if let Some((prev_srv, prev_until)) = host.restore().copies.deferred.get(id)
        && prev_srv == server
        && prev_until.to_bits() == until.to_bits()
    {
        return;
    }
    host.restore_mut().copies.deferred.insert(id.to_owned(), (server.clone(), until));
}

/// Removes `id` from the deferred cooldown map without touching `restore_mut` if absent.
pub(crate) fn clear_deferred(host: &mut dyn RestoreHost, id: &str) {
    if host.restore().copies.deferred.contains_key(id) {
        host.restore_mut().copies.deferred.remove(id);
    }
}

/// Whether session `id`'s copy needs writing for `stamp`.
///
/// - When `sync` is false, an in-flight background encode of the same `stamp` suppresses duplicate
///   spawns; when `sync` is true (window hide/close/quit), unlanded background encodes still flush
///   synchronously.
/// - When `bypass_cooldown` is false, background rewrites for a session wait at least
///   [`COPY_COOLDOWN_SECS`] after that session's last storage write.
pub(crate) fn copy_due(
    host: &dyn RestoreHost,
    id: &str,
    stamp: u64,
    sync: bool,
    bypass_cooldown: bool,
    now: f64,
) -> CopyDue {
    let copies = &host.restore().copies;
    if copies.written.get(id) == Some(&stamp) {
        return CopyDue::Current;
    }
    if !sync && copies.pending.get(id).is_some_and(|(_, s)| *s == stamp) {
        return CopyDue::Current;
    }
    if !sync
        && !bypass_cooldown
        && let Some(&last) = copies.last_write.get(id)
    {
        let elapsed = now - last;
        if elapsed.is_finite() && elapsed >= 0.0 && elapsed + COOLDOWN_EPS < COPY_COOLDOWN_SECS {
            return CopyDue::Cooldown { until: last + COPY_COOLDOWN_SECS };
        }
    }
    CopyDue::Now
}

/// Returns the suffix slice of `messages` that [`encode`] serializes.
pub(crate) fn encode_slice(messages: &[Message]) -> &[Message] {
    &messages[messages.len().saturating_sub(MESSAGES)..]
}

/// Encodes `messages` on a background worker thread and queues the bytes for [`flush_encoded`].
pub(crate) fn queue_encode(
    host: &mut dyn RestoreHost,
    server: ServerKey,
    id: String,
    stamp: u64,
    messages: Vec<Message>,
) {
    let wake = host.waker();
    let (encoded, has_encoded) = {
        let copies = &mut host.restore_mut().copies;
        copies.deferred.remove(&id);
        copies.pending.insert(id.clone(), (server.clone(), stamp));
        (copies.encoded.clone(), copies.has_encoded.clone())
    };
    host.run_background(Box::new(move || {
        rune::marks::mark("state.copy.encode");
        let bytes = encode(&messages);
        rune::marks::mark("state.copy.encoded");
        encoded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((server, id, stamp, bytes));
        has_encoded.store(true, Ordering::Release);
        if let Some(w) = wake {
            w();
        }
    }));
}

/// Hands any background-encoded copies that are still current to storage.
pub(crate) fn flush_encoded(host: &mut dyn RestoreHost) {
    let has_encoded = &host.restore().copies.has_encoded;
    if !has_encoded.load(Ordering::Acquire) || !has_encoded.swap(false, Ordering::AcqRel) {
        return;
    }
    let ready = std::mem::take(
        &mut *host.restore().copies.encoded.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    for (server, id, stamp, bytes) in ready {
        if host.restore().copies.pending.get(&id).is_some_and(|(s, st)| *s == server && *st == stamp) {
            store_copy(host, &server, &id, stamp, bytes);
        }
    }
}

/// Writes session `id`'s copy on `server` (`bytes`, from [`encode`]) as of `stamp`, skipping the
/// storage write and index update when the serialized payload is byte-identical to what was last
/// read or written for `(server, id)`.
pub(crate) fn store_copy(host: &mut dyn RestoreHost, server: &ServerKey, id: &str, stamp: u64, bytes: Vec<u8>) {
    let sig = crate::preview::payload_sig(server.as_str(), &bytes);
    let clock = host.clock();
    let unchanged = {
        let copies = &mut host.restore_mut().copies;
        copies.pending.remove(id);
        copies.deferred.remove(id);
        copies.written.insert(id.to_owned(), stamp);
        let same = copies.written_sig.get(id) == Some(&sig);
        if !same {
            copies.written_sig.insert(id.to_owned(), sig);
            if clock.is_finite() {
                copies.last_write.insert(id.to_owned(), clock);
            }
        }
        same
    };
    if host.restore().copies.written.len() > 64 {
        let tabs = host.session_tab_ids();
        let Copies { written, written_sig, last_write, pending, deferred, .. } = &mut host.restore_mut().copies;
        let keep = |s: &String| s == id || tabs.contains(s) || pending.contains_key(s) || deferred.contains_key(s);
        written.retain(|s, _| keep(s));
        written_sig.retain(|s, _| keep(s));
        last_write.retain(|s, _| keep(s));
    }
    if unchanged {
        return;
    }
    let (server, id) = (server.as_str().to_owned(), id.to_owned());
    let data: Arc<[u8]> = bytes.into();
    // The index's namespace is read lazily: it's updated on the storage thread once it's in.
    host.with_storage(Box::new(move |s| {
        s.caches().put(&key(&server, &id), i64::from(preview::VERSION), data);
        let store = s.clone();
        s.state().load(
            &[INDEX.0],
            Some(Box::new(move || {
                let mut index: Vec<(String, String)> = store.state().json(INDEX.0, INDEX.1).unwrap_or_default();
                if index.first().is_some_and(|(s, i)| *s == server && *i == id)
                    && index.len() <= KEEP
                    && !index[1..].iter().any(|(s, i)| *s == server && *i == id)
                {
                    return;
                }
                index.retain(|(s, i)| !(*s == server && *i == id));
                index.insert(0, (server, id));
                let evicted = index.split_off(index.len().min(KEEP));
                store.state().set_json(INDEX.0, INDEX.1, &index);
                for (s, i) in evicted {
                    store.caches().discard(&key(&s, &i));
                }
            })),
        );
    }));
}
