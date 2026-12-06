//! Windows: the exe's own pages, asked for before the launch faults on them one by one.
//!
//! A launch runs code and reads constants scattered over the exe's ~165 MB. When those pages are
//! in memory each costs a soft fault; when they aren't (the first start of a new build, or
//! memory pressure has pushed them out of the standby list) each is a fault that waits on the
//! disk, one small read at a time, and the first frame comes five times later
//! (`tools\launch-bench.ts --fresh-exe`, 23 Nov: 207,000 us against 37,000 us, 88,000 us of it
//! CPU). [`ask`], before the launch reads anything else, starts a thread that asks Windows for
//! them at once (`PrefetchVirtualMemory`: a few large reads into the standby list, nothing added
//! to the working set), while the launch goes on. Windows reads one call's runs one after the
//! other, so the runs are shared out over up to [`ASK_THREADS`] threads that ask at the same time:
//!
//! - the pages the prior launch of this very exe used up to its first frame, from
//!   `<cache>/launch-pages.bin` (capped at [`MAX_LIST_BYTES`]);
//! - with no list for this exe yet (its first start), the head of `.text` up to
//!   [`MAX_COLD_BYTES`] (skipping `.rdata` so cold non-English locales, syntax grammars, and
//!   embedded plugin bundles aren't blindly pulled from disk).
//!
//! It asks only when the pages are away: it reads one byte of [`SAMPLES`] of them first (of
//! [`SAMPLES_NO_LIST`] with no list yet), and a page in memory answers in a few microseconds
//! where one on the disk takes fifty or more. With the exe in memory (most launches) nothing is
//! asked for: the call would take the locks the launch's own page faults need.
//!
//! Then, with a list, the thread reads one byte of each listed page (exact contiguous runs only,
//! no unreferenced gap pages bridged into the stored list). A page in memory is still not in the
//! process: the first thread to touch it takes a soft fault that maps it in, and a warm launch's
//! main thread spent 8.2 of its 35.7 ms to the first frame inside those faults (strobe stacks of
//! six launches, `KiPageFault`; 3.5 ms of it image pages). Taken on this thread, the launch's own
//! threads find the page mapped (when the process may run on four processors or more: with fewer,
//! the reads would run in the launch's own time). `OPENCODE_RUNE_IMAGE_PAGES_TOUCH=off` leaves the
//! pages untouched, `=2` reads them on two threads (a bench's arms).
//!
//! As soon as the first frame is presented (`first_frame`, called from `launch::ready` before
//! `plugin_host::first_frame` boots deferred plugins via `start_one_later`), the same thread reads
//! which of the exe's pages the process holds (`QueryWorkingSetEx`) and writes a **fresh** bounded
//! snapshot (`<= MAX_LIST_BYTES`, prioritizing the longest contiguous runs so dense hot clusters
//! stay and isolated one-off hits drop first) when it differs from the stored list by at least
//! [`WORTH_WRITING`] pages. Unbounded monotonic union is intentionally avoided so warm RSS does
//! not ratchet upward across sessions. Note: when `touch()` ran on Windows, its pages are already
//! mapped in the working set; they are trimmed whenever the snapshot exceeds [`MAX_LIST_BYTES`]
//! (or on a run with `OPENCODE_RUNE_IMAGE_PAGES_TOUCH=off` / a new build). On a first launch with
//! no list, isolated single-page runs touched only by `away()`'s probe are stripped before saving.
//!
//! The list names the exe by its link time stamp and image size, so a new build never uses an
//! old one's.
//!
//! `OPENCODE_RUNE_IMAGE_PAGES=off` skips all of it; `=all` asks for the whole `.text` + `.rdata`
//! and `=listed` for a list's pages, both without looking first (a bench's arms).
//! `OPENCODE_RUNE_IMAGE_PAGES_ASK=1` asks from one thread (a bench's arm).
// Reading this process's own image headers and working set is Win32; each block says what it relies on.
#![allow(unsafe_code)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::System::Memory::{PrefetchVirtualMemory, WIN32_MEMORY_RANGE_ENTRY};
use windows_sys::Win32::System::ProcessStatus::{PSAPI_WORKING_SET_EX_INFORMATION, QueryWorkingSetEx};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentThread, GetProcessAffinityMask, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};

const PAGE: usize = 4096;

unsafe extern "C" {
    /// The linker's name for the first byte of the image this code is linked into.
    static __ImageBase: u8;
}

/// Where the image that holds the app's code and constants is mapped: the exe, or in a packaged
/// build the app's library, which a thin exe loads (`apps/desktop-library`, `apps/desktop-thin`).
/// Everything here lists and asks for that image's pages.
pub(crate) fn base() -> usize {
    &raw const __ImageBase as usize
}

/// The list file's first four bytes (`RLP2`: exact contiguous runs, bounded first-frame snapshot;
/// replaces unbounded monotonic `RLP1` files).
const MAGIC: u32 = u32::from_le_bytes(*b"RLP2");
/// Hard cap on stored and `touch()`ed warm-launch pages (24 MiB = 6,144 pages).
/// Caps resident DLL working set (`opencode-desktop.dll` grew to ~48 MiB on release and ~75 MiB
/// on debug under the old unbounded union + `+750 ms` post-plugin snapshot + `JOIN = 2` gaps).
const MAX_LIST_BYTES: usize = 24 * 1024 * 1024;
const MAX_LIST_PAGES: u32 = (MAX_LIST_BYTES / PAGE) as u32;
/// Hard cap on unprofiled first-launch cold prefetch (32 MiB = 8,192 pages of `.text` head only,
/// skipping `.rdata`'s ~41 MiB of locales/grammars/plugin bundles; down from ~162 MiB total).
const MAX_COLD_BYTES: usize = 32 * 1024 * 1024;
const MAX_COLD_PAGES: u32 = (MAX_COLD_BYTES / PAGE) as u32;
/// Runs at most this far apart are asked for as one read in `PrefetchVirtualMemory` (standby list
/// only; does not add gap pages to the process working set). One call reads its runs one after the
/// other (`MiPrefetchVirtualMemory` takes a hard fault per run and waits for it), so several
/// threads read at the same time with a tighter gap (`ASK_JOIN_MANY`).
const ASK_JOIN_ONE: u32 = 16;
const ASK_JOIN_MANY: u32 = 6;
/// How many threads ask at most: half the processors the process may run on, so the launch's
/// own threads keep theirs. Eight asked in 7.3 ms where four took 7.8.
const ASK_THREADS: usize = 4;
/// How many of a list's pages are read to learn whether they are in memory, how long a read
/// of one that isn't takes at least, and how many such reads say the exe is away.
const SAMPLES: u32 = 16;
/// Probe sample count with NO list (new profile or first launch after update), retaining the
/// measured <1% miss rate at 2% evicted pages without false-positiving when the image is resident.
/// Isolated 1-page probe touches are stripped before writing `launch-pages.bin`.
const SAMPLES_NO_LIST: u32 = 512;
const AWAY: Duration = Duration::from_micros(25);
const AWAY_SAMPLES: u32 = 2;
/// How many slow reads of [`SAMPLES_NO_LIST`] say the exe is away (avoids false positives from
/// launch-time contention in 4 of 32 resident runs seen at 2 slow reads).
const AWAY_SAMPLES_NO_LIST: u32 = 4;
/// Longest the thread waits for [`first_frame`] before exiting without writing a snapshot.
const WAIT_MAX: Duration = Duration::from_secs(60);
/// The list is rewritten when the symmetric difference vs the stored list reaches this (1 MiB).
const WORTH_WRITING: u32 = 256;

/// Explicit state of the first-frame notification gate.
#[derive(Clone, Copy, PartialEq, Eq)]
enum GateState {
    Waiting,
    Presented,
}

static FIRST_FRAME_NOTIFIED: AtomicBool = AtomicBool::new(false);
static FIRST_FRAME: (Mutex<GateState>, Condvar) = (Mutex::new(GateState::Waiting), Condvar::new());

/// Signals that the first window's first frame has been presented (`launch::ready`), before
/// deferred plugins (`start_one_later`) and background post-launch tasks start. Idempotent.
pub(crate) fn first_frame() {
    if FIRST_FRAME_NOTIFIED.swap(true, Ordering::AcqRel) {
        return;
    }
    let mut state = FIRST_FRAME.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    *state = GateState::Presented;
    FIRST_FRAME.1.notify_all();
}

/// The exe as loaded: where, which build, its `.text` code sections, and all sections a launch
/// reads (`.text`, `.rdata`) as `(first page, pages)` from its base.
struct Image {
    base: usize,
    stamp: u32,
    size: u32,
    text: Runs,
    sections: Runs,
}

/// Runs of pages, as `(first page from the image's base, pages)`, in address order.
type Runs = Vec<(u32, u32)>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// A list's pages (<= `MAX_LIST_BYTES`), else `.text` head (<= `MAX_COLD_BYTES`), when away.
    Auto,
    /// Full `.text` + `.rdata` unconditionally (benchmark arm).
    All,
    /// Stored list unconditionally without probing (benchmark arm).
    Listed,
}

/// Explicit lifecycle state of the `image-pages` worker thread.
enum State {
    Init { mode: Mode, listed: Option<Runs> },
    Probing { mode: Mode, listed: Option<Runs>, wanted: Runs },
    Prefetching { mode: Mode, listed: Option<Runs>, sampled: Vec<u32> },
    Touching { listed: Option<Runs>, sampled: Vec<u32> },
    WaitingFirstFrame { listed: Option<Runs>, sampled: Vec<u32> },
    Capturing { listed: Option<Runs>, sampled: Vec<u32> },
    Done,
}

enum Event {
    Started,
    Probed { away: bool, sampled: Vec<u32> },
    Prefetched,
    Touched,
    FirstFrame { presented: bool },
    Captured { used: Runs },
}

enum Effect {
    Probe { runs: Runs, samples: u32, slow: u32 },
    Prefetch { runs: Runs },
    Touch { runs: Runs },
    LowerPriority,
    WaitFirstFrame,
    Capture,
    Write { runs: Runs },
    Mark(&'static str),
}

fn finish_prefetch(mode: Mode, listed: Option<Runs>, sampled: Vec<u32>, can_touch: bool, can_save: bool) -> (State, Vec<Effect>) {
    if can_touch && mode != Mode::All && let Some(runs) = listed.as_ref().filter(|r| !r.is_empty()) {
        let touch_runs = runs.clone();
        return (State::Touching { listed, sampled }, vec![Effect::Touch { runs: touch_runs }, Effect::Mark("image.pages.touched")]);
    }
    wait_or_done(listed, sampled, can_save)
}

fn wait_or_done(listed: Option<Runs>, sampled: Vec<u32>, can_save: bool) -> (State, Vec<Effect>) {
    if !can_save {
        return (State::Done, Vec::new());
    }
    (State::WaitingFirstFrame { listed, sampled }, vec![Effect::LowerPriority, Effect::WaitFirstFrame])
}

/// Pure transition function for the `image-pages` worker thread.
fn step(state: &mut State, event: Event, image: &Image, can_touch: bool, can_save: bool) -> Vec<Effect> {
    match (std::mem::replace(state, State::Done), event) {
        (State::Init { mode, listed }, Event::Started) => {
            let wanted = match (&listed, mode) {
                (Some(runs), Mode::Auto | Mode::Listed) => Some(runs.clone()),
                (None, Mode::Listed) => None,
                (_, Mode::All) => Some(image.sections.clone()),
                (None, Mode::Auto) => Some(cold_runs(image)),
            };
            match wanted.filter(|r| !r.is_empty()) {
                Some(runs) if mode == Mode::Auto => {
                    let (samples, slow) = if listed.is_some() { (SAMPLES, AWAY_SAMPLES) } else { (SAMPLES_NO_LIST, AWAY_SAMPLES_NO_LIST) };
                    *state = State::Probing { mode, listed, wanted: runs.clone() };
                    vec![Effect::Probe { runs, samples, slow }]
                }
                Some(runs) => {
                    *state = State::Prefetching { mode, listed, sampled: Vec::new() };
                    vec![Effect::Prefetch { runs }, Effect::Mark("image.pages.asked")]
                }
                None => {
                    let (next, effects) = wait_or_done(listed, Vec::new(), can_save);
                    *state = next;
                    effects
                }
            }
        }
        (State::Probing { mode, listed, wanted }, Event::Probed { away, sampled }) => {
            if away {
                *state = State::Prefetching { mode, listed, sampled };
                vec![Effect::Prefetch { runs: wanted }, Effect::Mark("image.pages.asked")]
            } else {
                let (next, mut effects) = finish_prefetch(mode, listed, sampled, can_touch, can_save);
                *state = next;
                effects.insert(0, Effect::Mark("image.pages.present"));
                effects
            }
        }
        (State::Prefetching { mode, listed, sampled }, Event::Prefetched) => {
            let (next, effects) = finish_prefetch(mode, listed, sampled, can_touch, can_save);
            *state = next;
            effects
        }
        (State::Touching { listed, sampled }, Event::Touched) => {
            let (next, effects) = wait_or_done(listed, sampled, can_save);
            *state = next;
            effects
        }
        (State::WaitingFirstFrame { listed, sampled }, Event::FirstFrame { presented: true }) => {
            *state = State::Capturing { listed, sampled };
            vec![Effect::Capture]
        }
        (State::WaitingFirstFrame { .. }, Event::FirstFrame { presented: false }) => Vec::new(),
        (State::Capturing { listed, mut sampled }, Event::Captured { mut used }) => {
            if listed.is_none() && !sampled.is_empty() {
                strip_isolated_samples(&mut used, &mut sampled);
            }
            let fresh = cap_runs(join(used, 0), MAX_LIST_PAGES);
            let write = match &listed {
                None => !fresh.is_empty(),
                Some(known) => diff_pages(known, &fresh) >= WORTH_WRITING,
            };
            if write {
                vec![Effect::Write { runs: fresh }, Effect::Mark("image.pages.listed")]
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    }
}

/// First thing in `main`: starts the thread that asks for the launch's pages.
pub fn ask() {
    let mode = match std::env::var_os("OPENCODE_RUNE_IMAGE_PAGES").as_deref().and_then(|v| v.to_str()) {
        Some("off") => return,
        Some("all") => Mode::All,
        Some("listed") => Mode::Listed,
        _ => Mode::Auto,
    };
    let threads = match std::env::var_os("OPENCODE_RUNE_IMAGE_PAGES_TOUCH").as_deref().and_then(|v| v.to_str()) {
        Some("off") => 0,
        Some("2") => 2,
        _ => 1,
    };
    let ask = match std::env::var_os("OPENCODE_RUNE_IMAGE_PAGES_ASK").as_deref().and_then(|v| v.to_str()) {
        Some("1") => 1,
        _ => (processors() / 2).clamp(1, ASK_THREADS),
    };
    std::thread::Builder::new().name("image-pages".into()).spawn(move || run(mode, threads, ask)).ok();
}

/// The update helper: asks for the new version's `.text` head (capped at [`MAX_COLD_BYTES`], or
/// full `.text` + `.rdata` when `OPENCODE_RUNE_IMAGE_PAGES=all`) while waiting for the old version.
pub fn warm() {
    let env = std::env::var_os("OPENCODE_RUNE_IMAGE_PAGES");
    // `helper-off`: only this is off (the launch's own asking stays), for timing one against the other.
    if env.as_deref().is_some_and(|v| v == "off" || v == "helper-off") {
        return;
    }
    let all = env.as_deref().is_some_and(|v| v == "all");
    std::thread::Builder::new()
        .name("image-pages".into())
        .spawn(move || {
            if let Some(image) = image() {
                let runs = if all { image.sections.clone() } else { cold_runs(&image) };
                prefetch(&image, &runs, 1);
            }
            crate::collect_thread_heap();
        })
        .ok();
}

/// The processors this process may run on: its affinity mask's, which a launcher or a job can
/// narrow below the machine's count (all `std::thread::available_parallelism` reads on Windows).
fn processors() -> usize {
    let (mut process, mut system) = (0usize, 0usize);
    // SAFETY: the pseudo-handle of this process and two out pointers that outlive the call.
    let known = unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut process, &mut system) } != 0;
    // Zero: the process's threads are in several processor groups (over 64 processors).
    if known && process != 0 {
        return process.count_ones() as usize;
    }
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

fn run(mode: Mode, threads: usize, ask: usize) {
    let Some(image) = image() else { return };
    let path = crate::dirs::cache().map(|dir| dir.join("launch-pages.bin"));
    let listed = path.as_deref().and_then(|p| std::fs::read(p).ok()).and_then(|bytes| decode(&bytes, &image));
    // With fewer than four processors the reads would take the launch's own time.
    let can_touch = threads > 0 && processors() >= 4;
    let can_save = path.is_some();
    let mut state = State::Init { mode, listed };
    let mut pending = Some(Event::Started);
    while let Some(event) = pending.take() {
        for effect in step(&mut state, event, &image, can_touch, can_save) {
            match effect {
                Effect::Probe { runs, samples, slow } => {
                    let (is_away, sampled) = away(&image, &runs, samples, slow);
                    pending = Some(Event::Probed { away: is_away, sampled });
                }
                Effect::Prefetch { runs } => {
                    prefetch(&image, &runs, ask);
                    pending = Some(Event::Prefetched);
                }
                Effect::Touch { runs } => {
                    touch(&image, &runs, threads);
                    pending = Some(Event::Touched);
                }
                Effect::LowerPriority => {
                    // The rest waits for the first frame and must not compete with the launch.
                    // SAFETY: the pseudo-handle of this thread.
                    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
                }
                Effect::WaitFirstFrame => {
                    pending = Some(Event::FirstFrame { presented: wait_first_frame() });
                }
                Effect::Capture => {
                    pending = Some(Event::Captured { used: held(&image) });
                }
                Effect::Write { runs } => {
                    if let Some(p) = &path {
                        write_list(p, &runs, &image);
                    }
                }
                Effect::Mark(name) => rune::marks::mark(name),
            }
        }
    }
    // Reclaim the working-set query buffer (~660 KiB) from this thread's mimalloc heap before exit.
    crate::collect_thread_heap();
}

fn wait_first_frame() -> bool {
    if FIRST_FRAME_NOTIFIED.load(Ordering::Acquire) {
        return true;
    }
    let deadline = Instant::now() + WAIT_MAX;
    let mut state = FIRST_FRAME.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    while *state == GateState::Waiting {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            return false;
        };
        let (next, res) = FIRST_FRAME.1.wait_timeout(state, left).unwrap_or_else(std::sync::PoisonError::into_inner);
        state = next;
        if res.timed_out() {
            return *state == GateState::Presented;
        }
    }
    true
}

fn write_list(path: &std::path::Path, runs: &[(u32, u32)], image: &Image) {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).ok();
    }
    // Written beside and renamed: a launch that reads it meanwhile gets the old list or the new.
    let partial = path.with_extension("bin.new");
    if std::fs::write(&partial, encode(runs, image)).is_ok() {
        std::fs::rename(&partial, path).ok();
    }
}

/// First-launch cold prefetch range: the head of `.text` capped at [`MAX_COLD_PAGES`], skipping
/// `.rdata` (cold non-English locales, grammars, bundled plugin assets).
fn cold_runs(image: &Image) -> Runs {
    let source = if image.text.is_empty() { &image.sections } else { &image.text };
    let mut out = Runs::new();
    let mut rem = MAX_COLD_PAGES;
    for &(first, len) in source {
        if rem == 0 {
            break;
        }
        let take = len.min(rem);
        if take > 0 {
            out.push((first, take));
            rem -= take;
        }
    }
    out
}

/// The app's image ([`base`]), from its headers in memory.
fn image() -> Option<Image> {
    let base = base();
    // SAFETY: the image this code runs from is mapped for the life of the process; its first
    // page holds the DOS and PE headers and the section table (the loader read them from
    // there), read unaligned and inside that page.
    unsafe {
        let u16_at = |at: usize| std::ptr::read_unaligned((base + at) as *const u16);
        let u32_at = |at: usize| std::ptr::read_unaligned((base + at) as *const u32);
        let pe = u32_at(0x3c) as usize;
        if pe + 24 + 60 > PAGE || u32_at(pe) != u32::from_le_bytes(*b"PE\0\0") {
            return None;
        }
        let (count, optional) = (u16_at(pe + 6) as usize, u16_at(pe + 20) as usize);
        let table = pe + 24 + optional;
        if table + count * 40 > PAGE {
            return None;
        }
        let mut text = Runs::new();
        let mut sections = Runs::new();
        for i in 0..count {
            let at = table + i * 40;
            let name = std::slice::from_raw_parts((base + at) as *const u8, 8);
            let is_text = name.starts_with(b".text\0");
            if is_text || name.starts_with(b".rdata\0") {
                let run = (u32_at(at + 12) / PAGE as u32, u32_at(at + 8).div_ceil(PAGE as u32));
                if is_text {
                    text.push(run);
                }
                sections.push(run);
            }
        }
        Some(Image { base, stamp: u32_at(pe + 8), size: u32_at(pe + 24 + 56), text, sections })
    }
}

/// Whether `runs`' pages wait on the disk: up to `samples` of them, evenly spread, read one byte
/// each, until `enough` of them were slow. Also returns the pages read so isolated single-page
/// probe hits on a first launch are not baked into `launch-pages.bin`.
fn away(image: &Image, runs: &[(u32, u32)], samples: u32, enough: u32) -> (bool, Vec<u32>) {
    let total: u64 = runs.iter().map(|&(_, pages)| u64::from(pages)).sum();
    let count = u64::from(samples).min(total);
    if count == 0 {
        return (false, Vec::new());
    }
    let mut sampled = Vec::with_capacity(count as usize);
    let mut slow = 0;
    for i in 0..count {
        let mut nth = total * (2 * i + 1) / (2 * count);
        let Some(page) = runs.iter().find_map(|&(first, pages)| {
            if nth < u64::from(pages) {
                return Some(u64::from(first) + nth);
            }
            nth -= u64::from(pages);
            None
        }) else {
            continue;
        };
        if (page + 1) * PAGE as u64 > u64::from(image.size) {
            continue;
        }
        sampled.push(page as u32);
        let started = Instant::now();
        // SAFETY: a page inside this process's own image (checked against its size above), in
        // its code or constants, which stay mapped and readable for the life of the process.
        std::hint::black_box(unsafe { std::ptr::read_volatile((image.base + page as usize * PAGE) as *const u8) });
        if started.elapsed() >= AWAY {
            slow += 1;
            // Enough to say so: each further sample of an exe that is away waits on the disk
            // (a read of its own, 200-400 us), before the ask that would bring it in.
            if slow >= enough {
                return (true, sampled);
            }
        }
    }
    (false, sampled)
}

/// Drops isolated 1-page runs that match a page probed by [`away`], keeping any sampled page whose
/// immediate neighbor was also faulted by real launch activity.
fn strip_isolated_samples(runs: &mut Runs, sampled: &mut Vec<u32>) {
    sampled.sort_unstable();
    sampled.dedup();
    runs.retain(|&(first, len)| len > 1 || sampled.binary_search(&first).is_err());
}

/// Asks Windows to bring `runs` into memory, from this thread and `threads - 1` more, each with
/// a share of the runs that lie next to each other in the file.
fn prefetch(image: &Image, runs: &[(u32, u32)], threads: usize) {
    let gap = if threads > 1 { ASK_JOIN_MANY } else { ASK_JOIN_ONE };
    // As (address, bytes): a range entry holds a pointer, which no thread may be handed.
    let ranges: Vec<(usize, usize)> = join(runs.to_vec(), gap)
        .into_iter()
        .filter(|&(first, pages)| {
            u64::from(first).checked_add(u64::from(pages)).and_then(|end| end.checked_mul(PAGE as u64)).is_some_and(|bytes| bytes <= u64::from(image.size))
        })
        .map(|(first, pages)| (image.base + first as usize * PAGE, pages as usize * PAGE))
        .collect();
    if ranges.is_empty() {
        return;
    }
    let ask_for = |part: &[(usize, usize)]| {
        let mut entries: Vec<WIN32_MEMORY_RANGE_ENTRY> = part.iter().map(|&(at, bytes)| WIN32_MEMORY_RANGE_ENTRY { VirtualAddress: at as *mut _, NumberOfBytes: bytes }).collect();
        // SAFETY: every range lies inside this process's own image (checked against its size above),
        // and the array outlives the call. A failure (an OS without the call's support for images)
        // leaves the launch as it was.
        unsafe { PrefetchVirtualMemory(GetCurrentProcess(), entries.len(), entries.as_mut_ptr(), 0) };
    };
    std::thread::scope(|scope| {
        let mut parts = ranges.chunks(ranges.len().div_ceil(threads.max(1)));
        let first = parts.next();
        for part in parts {
            scope.spawn(move || ask_for(part));
        }
        if let Some(part) = first {
            ask_for(part);
        }
    });
}

/// Reads one byte of each of `runs`' pages that lies in the code or constants, on this thread and
/// `threads - 1` more. A page in memory still costs the thread that first touches it a soft
/// fault, which maps it into the process for every thread: taken here, the launch's own threads
/// find the page mapped.
fn touch(image: &Image, runs: &[(u32, u32)], threads: usize) {
    let pages: Vec<u32> = runs
        .iter()
        .flat_map(|&(first, pages)| first..first + pages)
        .filter(|&page| image.sections.iter().any(|&(first, pages)| page >= first && page - first < pages))
        .collect();
    let base = image.base;
    let read = move |pages: &[u32]| {
        for &page in pages {
            // SAFETY: a page of this process's own code or constants (inside one of the image's
            // `.text` / `.rdata` sections, checked above), which stay mapped and readable for
            // the life of the process.
            std::hint::black_box(unsafe { std::ptr::read_volatile((base + page as usize * PAGE) as *const u8) });
        }
    };
    std::thread::scope(|scope| {
        let mut parts = pages.chunks(pages.len().div_ceil(threads).max(1));
        let first = parts.next();
        for part in parts {
            scope.spawn(move || read(part));
        }
        if let Some(part) = first {
            read(part);
        }
    });
}

/// The pages of the image's code and constants this process holds now (exact contiguous runs).
fn held(image: &Image) -> Runs {
    let mut runs = Runs::new();
    for &(first, pages) in &image.sections {
        let mut info: Vec<PSAPI_WORKING_SET_EX_INFORMATION> = (0..pages as usize)
            .map(|i| PSAPI_WORKING_SET_EX_INFORMATION {
                VirtualAddress: (image.base + (first as usize + i) * PAGE) as *mut _,
                // SAFETY: a plain-data union of integers, for which zero is a value.
                VirtualAttributes: unsafe { std::mem::zeroed() },
            })
            .collect();
        // SAFETY: an array this frame owns, with its size in bytes; the call fills each entry's attributes.
        let ok = unsafe { QueryWorkingSetEx(GetCurrentProcess(), info.as_mut_ptr().cast(), (info.len() * std::mem::size_of::<PSAPI_WORKING_SET_EX_INFORMATION>()) as u32) };
        if ok == 0 {
            continue;
        }
        for (i, entry) in info.iter().enumerate() {
            // SAFETY: the union's integer view; bit 0 says the page is in the working set.
            if unsafe { entry.VirtualAttributes.Flags } & 1 == 0 {
                continue;
            }
            let page = first + i as u32;
            match runs.last_mut() {
                Some((start, len)) if *start + *len == page => *len += 1,
                _ => runs.push((page, 1)),
            }
        }
    }
    runs
}

/// Caps `runs` (sorted, disjoint) to at most `max_pages`, keeping the longest contiguous runs
/// first (tie-breaking by lower address) so dense hot `.text` + `.rdata` clusters win over
/// isolated cold hits, then re-sorting in address order.
fn cap_runs(mut runs: Runs, max_pages: u32) -> Runs {
    let total: u64 = runs.iter().map(|&(_, len)| u64::from(len)).sum();
    if total <= u64::from(max_pages) {
        return runs;
    }
    runs.sort_unstable_by_key(|&(first, len)| (std::cmp::Reverse(len), first));
    let mut kept = Runs::new();
    let mut rem = max_pages;
    for (first, len) in runs {
        if rem == 0 {
            break;
        }
        let take = len.min(rem);
        kept.push((first, take));
        rem -= take;
    }
    kept.sort_unstable();
    kept
}

/// Symmetric difference in pages between two sorted, disjoint run lists.
fn diff_pages(a: &[(u32, u32)], b: &[(u32, u32)]) -> u32 {
    let only_in = |left: &[(u32, u32)], right: &[(u32, u32)]| -> u32 {
        left.iter().map(|&(first, pages)| (first..first + pages).filter(|&p| !covers(right, p)).count() as u32).sum()
    };
    only_in(a, b).saturating_add(only_in(b, a))
}

fn covers(runs: &[(u32, u32)], page: u32) -> bool {
    let i = runs.partition_point(|&(first, _)| first <= page);
    i > 0 && page < runs[i - 1].0 + runs[i - 1].1
}

/// `runs` sorted, with neighbours and near neighbours (at most `gap` pages apart) made one.
fn join(mut runs: Runs, gap: u32) -> Runs {
    runs.sort_unstable();
    let mut out = Runs::with_capacity(runs.len());
    for (first, pages) in runs {
        match out.last_mut() {
            Some((start, len)) if first <= start.saturating_add(*len).saturating_add(gap) => *len = (*len).max(first.saturating_add(pages) - *start),
            _ => out.push((first, pages)),
        }
    }
    out
}

fn encode(runs: &[(u32, u32)], image: &Image) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + runs.len() * 8);
    for word in [MAGIC, image.stamp, image.size, runs.len() as u32] {
        out.extend_from_slice(&word.to_le_bytes());
    }
    for &(first, pages) in runs {
        out.extend_from_slice(&first.to_le_bytes());
        out.extend_from_slice(&pages.to_le_bytes());
    }
    out
}

/// The list in `bytes`, when it is this exe's and whole, normalized and capped to [`MAX_LIST_PAGES`].
fn decode(bytes: &[u8], image: &Image) -> Option<Runs> {
    let word = |i: usize| bytes.get(i * 4..i * 4 + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    if word(0)? != MAGIC || word(1)? != image.stamp || word(2)? != image.size {
        return None;
    }
    let count = word(3)? as usize;
    let expected = count.checked_mul(8)?.checked_add(16)?;
    if bytes.len() != expected {
        return None;
    }
    let pages = image.size / PAGE as u32;
    let runs: Runs = (0..count)
        .map(|i| Some((word(4 + i * 2)?, word(5 + i * 2)?)))
        .map(|run| run.filter(|&(first, len)| len > 0 && first.checked_add(len).is_some_and(|end| end <= pages)))
        .collect::<Option<_>>()?;
    Some(cap_runs(join(runs, 0), MAX_LIST_PAGES))
}
