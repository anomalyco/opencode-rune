//! Native macOS `opencode-desktop --apply-update …` Mach-O handoff helper.
//!
//! Spawned detached from the staged `.app`'s own pre-warmed executable (`first_run` already
//! cleared AMFI/syspolicyd during staging) and intercepted at the top of `run_native()` before
//! `NSApplication` initializes (zero Dock icon):
//!
//! 1. Waits for the exiting PID with `kqueue(EVFILT_PROC, NOTE_EXIT)` (~50 µs wake, zero polling).
//! 2. Atomically swaps the staged `.app` into `dest` via `renamex_np(RENAME_SWAP)` (falling back
//!    to 3-step sibling rename only on `ENOTSUP`/`EINVAL`).
//! 3. Drains residual Launch Services ASNs in-process via `NSRunningApplication` / `NSWorkspace`
//!    (terminating any stale sibling at the same bundle path), registers the swapped bundle via
//!    in-process `LSRegisterURL`, and relaunches via `NSWorkspace`
//!    `openApplicationAtURL:configuration:completionHandler:` with
//!    `createsNewApplicationInstance = NO` so macOS reuses any pinned ("Keep in Dock") Dock tile
//!    (falling back to `YES` if another running copy at a different path intercepts launch).
//! 4. Rolls back with a second `RENAME_SWAP` if launch fails, logs microsecond milestones to
//!    `<updates>/apply-timing.json` and `<updates>/apply.log`, and removes the displaced old
//!    `.app` and `ready-*` directory after the new process has launched.

#![allow(unsafe_code)]

use std::ffi::{OsString, c_void};
use std::fs::OpenOptions;
use std::io::{self, Write as _};
use std::os::fd::AsRawFd as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::Bool;
use objc2::{class, msg_send};
use objc2_app_kit::{NSRunningApplication, NSWorkspace, NSWorkspaceOpenConfiguration};
use objc2_foundation::{NSArray, NSError, NSString, NSURL};

use super::{bundle, receipt};

const EXIT_WAIT_TIMEOUT: Duration = Duration::from_secs(30);
const ASN_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const ASN_DRAIN_POLL: Duration = Duration::from_millis(2);
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
const OPEN_RETRY_DELAYS_MS: [u64; 4] = [40, 80, 120, 150];
const MAX_PREFETCH_BYTES: usize = 64 * 1024 * 1024;
const MAIN_EXE_PREFETCH_BYTES: usize = 32 * 1024 * 1024;
const RDADVISE_CHUNK: usize = 2 * 1024 * 1024;

#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
    fn LSRegisterURL(in_url: *const c_void, in_update: u8) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFRunLoopDefaultMode: *const c_void;
    fn CFRunLoopGetCurrent() -> *mut c_void;
    fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, return_after_source_handled: u8) -> i32;
    fn CFRunLoopWakeUp(rl: *mut c_void);
    fn CFRetain(cf: *const c_void) -> *const c_void;
    fn CFRelease(cf: *const c_void);
}

/// Whether the running app currently holds OS focus (thread-safe via `NSRunningApplication`).
pub(super) fn current_app_is_active() -> bool {
    autoreleasepool(|_| NSRunningApplication::currentApplication().isActive())
}

/// Intercepts `opencode-desktop --apply-update …` before `NSApplication` initializes and exits
/// directly with the helper's status code. `data_dir` resolves the profile's data directory for
/// best-effort `F_RDADVISE` page-cache prefetching beside `wait_for_exit`.
pub fn run_if_asked(data_dir: impl FnOnce() -> Option<PathBuf>) {
    if std::env::args().nth(1).as_deref() == Some("--apply-update") {
        std::process::exit(run(data_dir()));
    }
}

#[derive(Default)]
struct Args {
    wait: u32,
    dest: PathBuf,
    staged: PathBuf,
    ready_dir: PathBuf,
    exe_rel: PathBuf,
    version: String,
    sha256: String,
    updates: PathBuf,
    relaunch: bool,
    no_activate: bool,
    rest: Vec<OsString>,
}

fn parse() -> Option<Args> {
    let mut a = Args::default();
    let mut it = std::env::args_os().skip(2);
    while let Some(flag_os) = it.next() {
        let Some(flag) = flag_os.to_str() else { return None };
        match flag {
            "--wait" => a.wait = it.next()?.to_str()?.parse().ok()?,
            "--dest" => a.dest = it.next()?.into(),
            "--staged" => a.staged = it.next()?.into(),
            "--ready-dir" => a.ready_dir = it.next()?.into(),
            "--exe-rel" => a.exe_rel = it.next()?.into(),
            "--version" => a.version = it.next()?.to_str()?.to_owned(),
            "--sha256" => a.sha256 = it.next()?.to_str()?.to_owned(),
            "--updates" => a.updates = it.next()?.into(),
            "--relaunch" => a.relaunch = true,
            "--no-activate" => a.no_activate = true,
            "--" => {
                a.rest = it.collect();
                break;
            }
            _ => return None,
        }
    }
    let valid = !a.dest.as_os_str().is_empty()
        && !a.staged.as_os_str().is_empty()
        && !a.exe_rel.as_os_str().is_empty()
        && !a.updates.as_os_str().is_empty();
    valid.then_some(a)
}

fn now_realtime_us() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `ts` is a valid writable `libc::timespec`.
    if unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut ts) } == 0 && ts.tv_sec >= 0 {
        (ts.tv_sec as u64)
            .saturating_mul(1_000_000)
            .saturating_add((ts.tv_nsec.max(0) as u64) / 1_000)
    } else {
        0
    }
}

struct Timing {
    updates: PathBuf,
    pid: u32,
    wait_pid: u32,
    version: String,
    relaunch: bool,
    started_mono: Instant,
    entered_us: u64,
    swapped_via: Option<&'static str>,
    marks: Vec<(&'static str, u64, u64)>,
}

impl Timing {
    fn new(a: &Args) -> Self {
        let mut t = Self {
            updates: a.updates.clone(),
            pid: std::process::id(),
            wait_pid: a.wait,
            version: a.version.clone(),
            relaunch: a.relaunch,
            started_mono: Instant::now(),
            entered_us: now_realtime_us(),
            swapped_via: None,
            marks: Vec::with_capacity(8),
        };
        t.marks.push(("helper.entered", t.entered_us, 0));
        t
    }

    fn mark(&mut self, name: &'static str) {
        let wall_us = now_realtime_us();
        let delta_us = self.started_mono.elapsed().as_micros() as u64;
        self.marks.push((name, wall_us, delta_us));
    }

    fn log(&self, line: &str) {
        std::fs::create_dir_all(&self.updates).ok();
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(self.updates.join("apply.log")) {
            writeln!(f, "[pid {}] {line} [+{} us]", self.pid, self.started_mono.elapsed().as_micros()).ok();
        }
    }

    fn flush_json(&self, ok: bool, error: Option<&str>) {
        std::fs::create_dir_all(&self.updates).ok();
        let mut marks_wall = serde_json::Map::new();
        let mut marks_delta = serde_json::Map::new();
        for &(name, wall, delta) in &self.marks {
            marks_wall.insert(name.to_owned(), serde_json::Value::from(wall));
            marks_delta.insert(name.to_owned(), serde_json::Value::from(delta));
        }
        let payload = serde_json::json!({
            "pid": self.pid,
            "wait_pid": self.wait_pid,
            "version": self.version,
            "relaunch": self.relaunch,
            "ok": ok,
            "error": error,
            "swapped_via": self.swapped_via,
            "entered_realtime_us": self.entered_us,
            "marks_realtime_us": marks_wall,
            "marks_delta_us": marks_delta,
        });
        let Ok(bytes) = serde_json::to_vec_pretty(&payload) else { return };
        let tmp = self.updates.join(format!("apply-timing.tmp-{}", self.pid));
        if std::fs::write(&tmp, &bytes).is_ok()
            && std::fs::rename(&tmp, self.updates.join("apply-timing.json")).is_err()
        {
            std::fs::remove_file(&tmp).ok();
        }
    }
}

type WarmDone = Arc<Mutex<Option<(u64, u64, usize, usize)>>>;

/// Issues best-effort `F_RDADVISE` page-cache hints across the staged binary's `__TEXT` head
/// (32 MiB, packed by `startup-order.txt`), any `libopencode_layer_*.dylib`, eager bundle fonts,
/// and the profile's SQLite/journal files, capped at 64 MiB total. Runs on a detached thread
/// started before `kqueue` waits on the exiting PID so reads overlap 100% with `on_quit` and
/// `storage::close()`; swap and relaunch never block on it.
fn spawn_page_cache_warm(
    staged: PathBuf,
    exe_rel: PathBuf,
    data_dir: Option<PathBuf>,
    started_mono: Instant,
) -> WarmDone {
    let slot: WarmDone = Arc::new(Mutex::new(None));
    if std::env::var_os("OPENCODE_RUNE_IMAGE_PAGES").is_some_and(|v| v == "off" || v == "helper-off") {
        return slot;
    }
    let done = slot.clone();
    std::thread::Builder::new()
        .name("update-warm".into())
        .spawn(move || {
            let mut remaining = MAX_PREFETCH_BYTES;
            let mut files = 0usize;

            rdadvise_file(&staged.join(&exe_rel), MAIN_EXE_PREFETCH_BYTES, &mut remaining, &mut files);

            let frameworks = staged.join("Contents/Frameworks");
            for path in sorted_matching_files(&frameworks, "libopencode_layer_", ".dylib") {
                rdadvise_file(&path, remaining, &mut remaining, &mut files);
            }

            let fonts = staged.join("Contents/Resources/fonts");
            rdadvise_file(&fonts.join("InterVariable.ttf"), remaining, &mut remaining, &mut files);
            for path in sorted_matching_files(&fonts, "OpenMono-", ".ttf") {
                rdadvise_file(&path, remaining, &mut remaining, &mut files);
            }

            if let Some(dir) = data_dir {
                for name in ["opencode.sqlite", "opencode.sqlite-wal", "opencode.sqlite-shm", "opencode.sqlite-boot"] {
                    rdadvise_file(&dir.join(name), remaining, &mut remaining, &mut files);
                }
            }

            let wall_us = now_realtime_us();
            let delta_us = started_mono.elapsed().as_micros() as u64;
            let warmed_bytes = MAX_PREFETCH_BYTES.saturating_sub(remaining);
            if let Ok(mut guard) = done.lock() {
                *guard = Some((wall_us, delta_us, warmed_bytes, files));
            }
        })
        .ok();
    slot
}

fn sorted_matching_files(dir: &Path, prefix: &str, suffix: &str) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| {
            e.file_type().is_ok_and(|t| t.is_file())
                && e.file_name().to_str().is_some_and(|n| n.starts_with(prefix) && n.ends_with(suffix))
        })
        .map(|e| e.path())
        .collect();
    paths.sort();
    paths
}

fn rdadvise_file(path: &Path, cap: usize, remaining: &mut usize, files: &mut usize) {
    if *remaining == 0 || cap == 0 {
        return;
    }
    let Ok(file) = std::fs::File::open(path) else { return };
    let Ok(meta) = file.metadata() else { return };
    if !meta.is_file() {
        return;
    }
    let limit = usize::try_from(meta.len()).unwrap_or(usize::MAX).min(cap).min(*remaining);
    if limit == 0 {
        return;
    }
    let fd = file.as_raw_fd();
    let mut offset = 0usize;
    while offset < limit {
        let count = RDADVISE_CHUNK.min(limit - offset);
        let radv = libc::radvisory {
            ra_offset: offset as libc::off_t,
            ra_count: count as libc::c_int,
        };
        // SAFETY: `fd` is an open read-only file descriptor for the duration of this loop and
        // `&radv` points to an initialized `libc::radvisory` passed as a raw pointer for `F_RDADVISE`.
        if unsafe { libc::fcntl(fd, libc::F_RDADVISE, std::ptr::from_ref(&radv)) } < 0 {
            break;
        }
        offset += count;
        *remaining = remaining.saturating_sub(count);
    }
    if offset > 0 {
        *files += 1;
    }
}

fn collect_warm_mark(timing: &mut Timing, warm_done: Option<&WarmDone>) {
    let Some(slot) = warm_done else { return };
    let Ok(mut guard) = slot.try_lock() else { return };
    if let Some((wall_us, delta_us, bytes, files)) = guard.take() {
        timing.marks.push(("helper.warm_done", wall_us, delta_us));
        timing.log(&format!("prefetched {bytes} bytes across {files} files (done at +{delta_us} us)"));
    }
}

fn run(data_dir: Option<PathBuf>) -> i32 {
    let Some(a) = parse() else { return 2 };
    let mut timing = Timing::new(&a);
    timing.log(&format!(
        "installing {} from {} into {} (wait pid {}, relaunch={})",
        a.version,
        a.staged.display(),
        a.dest.display(),
        a.wait,
        a.relaunch
    ));

    let warm_done = a.relaunch.then(|| {
        spawn_page_cache_warm(a.staged.clone(), a.exe_rel.clone(), data_dir, timing.started_mono)
    });

    if a.wait != 0 && !wait_for_exit(a.wait, EXIT_WAIT_TIMEOUT) {
        let msg = format!("previous process {} did not exit within {}s", a.wait, EXIT_WAIT_TIMEOUT.as_secs());
        timing.log(&msg);
        receipt::record_apply_failure(&a.updates, &a.version, &msg);
        collect_warm_mark(&mut timing, warm_done.as_ref());
        timing.flush_json(false, Some(&msg));
        return 1;
    }
    timing.mark("helper.old_exited");
    timing.log(&format!("process {} exited", a.wait));

    let swapped = match bundle::swap_atomic(&a.staged, &a.dest) {
        Ok(swapped) => swapped,
        Err(e) => {
            timing.log(&format!("swap failed: {e}"));
            receipt::record_apply_failure(&a.updates, &a.version, &e);
            if a.relaunch {
                drain_launch_services(a.wait, &a.dest);
                open_bundle_retrying(&a.dest, &a.rest, !a.no_activate, a.wait, &timing).ok();
            }
            collect_warm_mark(&mut timing, warm_done.as_ref());
            timing.flush_json(false, Some(&e));
            return 1;
        }
    };
    timing.swapped_via = Some(swapped.method);
    timing.mark("helper.swapped");
    timing.log(&format!("swapped {} into place via {}", a.version, swapped.method));

    receipt::clear_staged_receipt(&a.updates);
    receipt::clear_apply_failure(&a.updates);
    receipt::write_installed_receipt(&a.updates, &a.dest.join(&a.exe_rel), &a.version, &a.sha256);

    if a.relaunch {
        drain_launch_services(a.wait, &a.dest);
        timing.mark("helper.asn_cleared");

        let ls_status = ls_register_bundle(&a.dest);
        timing.mark("helper.ls_registered");
        if ls_status != 0 {
            timing.log(&format!("LSRegisterURL returned OSStatus {ls_status}"));
        }

        let clean_args = rune::tooling::without_relaunch_drops(a.rest.clone());
        match open_bundle_retrying(&a.dest, &clean_args, !a.no_activate, a.wait, &timing) {
            Ok(new_pid) => {
                timing.mark("helper.open_returned");
                timing.log(&format!("NSWorkspace launched {} (pid {new_pid})", a.dest.display()));
                collect_warm_mark(&mut timing, warm_done.as_ref());
                timing.flush_json(true, None);
            }
            Err(e) => {
                timing.log(&format!("launch failed ({e}); rolling back to previous bundle"));
                if let Err(rb_err) = bundle::rollback_swap(&swapped, &a.dest) {
                    timing.log(&format!("rollback also failed: {rb_err}"));
                } else {
                    ls_register_bundle(&a.dest);
                    open_bundle_retrying(&a.dest, &clean_args, !a.no_activate, a.wait, &timing).ok();
                }
                receipt::record_apply_failure(&a.updates, &a.version, &e);
                collect_warm_mark(&mut timing, warm_done.as_ref());
                timing.flush_json(false, Some(&e));
                return 1;
            }
        }
    } else {
        ls_register_bundle(&a.dest);
        timing.mark("helper.ls_registered");
        timing.flush_json(true, None);
    }

    // Post-launch cleanup runs strictly after `openApplicationAtURL` has started the new process.
    std::fs::remove_dir_all(&swapped.old_bundle).ok();
    if !a.ready_dir.as_os_str().is_empty() {
        std::fs::remove_dir_all(&a.ready_dir).ok();
    }
    0
}

fn pid_gone(pid: u32) -> bool {
    // SAFETY: `kill(pid, 0)` only checks process existence without delivering a signal.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    rc != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// Waits for `pid` to exit using macOS `kqueue` (`EVFILT_PROC` / `NOTE_EXIT`), waking within
/// microseconds of `_exit(0)` with a post-register `kill(pid, 0)` race check and bounded fallback.
fn wait_for_exit(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    // SAFETY: `kqueue(2)` takes no arguments and returns a new file descriptor or -1.
    let kq = unsafe { libc::kqueue() };
    if kq < 0 {
        return wait_for_exit_poll(pid, deadline);
    }

    let change = libc::kevent {
        ident: pid as libc::uintptr_t,
        filter: libc::EVFILT_PROC,
        flags: libc::EV_ADD | libc::EV_ONESHOT,
        fflags: libc::NOTE_EXIT,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    // SAFETY: `kq` is an open kqueue fd and `&change` points to one initialized `kevent`.
    let reg = unsafe { libc::kevent(kq, &change, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
    if reg < 0 {
        let err = io::Error::last_os_error().raw_os_error();
        // SAFETY: `kq` is an open file descriptor owned by this function.
        unsafe { libc::close(kq) };
        if err == Some(libc::ESRCH) {
            return true;
        }
        return wait_for_exit_poll(pid, deadline);
    }

    // Race check: if `pid` exited before registration settled, `kill(pid, 0)` reports `ESRCH`.
    if pid_gone(pid) {
        // SAFETY: `kq` is an open file descriptor owned by this function.
        unsafe { libc::close(kq) };
        return true;
    }

    let exited = loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break pid_gone(pid);
        }
        let ts = libc::timespec {
            tv_sec: rem.as_secs() as libc::time_t,
            tv_nsec: rem.subsec_nanos() as libc::c_long,
        };
        // SAFETY: zeroed `libc::kevent` is valid as an out-parameter for `kevent(2)`.
        let mut out: libc::kevent = unsafe { std::mem::zeroed() };
        // SAFETY: `kq` is valid; `out` and `ts` are valid pointers for one event with timeout.
        let n = unsafe { libc::kevent(kq, std::ptr::null(), 0, &mut out, 1, &ts) };
        if n > 0 {
            break true;
        }
        if n == 0 {
            continue;
        }
        if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        break wait_for_exit_poll(pid, deadline);
    };

    // SAFETY: `kq` is an open file descriptor closed once here.
    unsafe { libc::close(kq) };
    exited
}

fn wait_for_exit_poll(pid: u32, deadline: Instant) -> bool {
    while Instant::now() < deadline {
        if pid_gone(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    pid_gone(pid)
}

fn normalize_bundle_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Drains residual Launch Services ASN entries for `wait_pid` and any stale sibling registered at
/// the same bundle URL (`Hold::Memory`), using `NSRunningApplication` / `NSWorkspace` in-process
/// with 2 ms polling bounded to 500 ms (zero `lsappinfo` subprocesses, zero fixed sleeps).
fn drain_launch_services(wait_pid: u32, dest: &Path) {
    let target = normalize_bundle_path(dest);
    let self_pid = std::process::id() as i32;
    let deadline = Instant::now() + ASN_DRAIN_TIMEOUT;
    let mut signalled = false;

    loop {
        let (wait_still_registered, siblings) = autoreleasepool(|_| {
            // SAFETY: `runningApplicationWithProcessIdentifier:` returns nil or a live
            // `NSRunningApplication` for `wait_pid`.
            let wait_app: Option<Retained<NSRunningApplication>> = if wait_pid != 0 {
                unsafe {
                    msg_send![
                        class!(NSRunningApplication),
                        runningApplicationWithProcessIdentifier: wait_pid as i32
                    ]
                }
            } else {
                None
            };
            let workspace = NSWorkspace::sharedWorkspace();
            // SAFETY: `runningApplications` returns a live `NSArray<NSRunningApplication>`.
            let apps: Retained<NSArray<NSRunningApplication>> =
                unsafe { msg_send![&*workspace, runningApplications] };
            let mut matching_pids = Vec::new();
            for app in apps.iter() {
                // SAFETY: standard `NSRunningApplication` accessors.
                let spid: i32 = unsafe { msg_send![&*app, processIdentifier] };
                if spid <= 0 || spid == self_pid || spid == wait_pid as i32 {
                    continue;
                }
                // SAFETY: `bundleURL` returns nil or a live `NSURL`.
                let url: Option<Retained<NSURL>> = unsafe { msg_send![&*app, bundleURL] };
                let Some(url) = url else { continue };
                // SAFETY: `path` returns nil or a live `NSString`.
                let path: Option<Retained<NSString>> = unsafe { msg_send![&*url, path] };
                let Some(path) = path else { continue };
                if normalize_bundle_path(Path::new(&path.to_string())) == target {
                    matching_pids.push(spid);
                }
            }
            (wait_app.is_some(), matching_pids)
        });

        if !wait_still_registered && siblings.is_empty() {
            return;
        }
        if !signalled && !siblings.is_empty() {
            for spid in siblings {
                // SAFETY: terminating a stale sibling process owned by this user at the swapped bundle path.
                unsafe { libc::kill(spid, libc::SIGTERM) };
            }
            signalled = true;
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return;
        }
        let step = rem.as_secs_f64().min(ASN_DRAIN_POLL.as_secs_f64());
        // SAFETY: advances the main run loop in default mode for up to 2 ms so `NSWorkspace`
        // refreshes its `runningApplications` snapshot as Launch Services notifications arrive.
        unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, step, 1) };
    }
}

fn ls_register_bundle(dest: &Path) -> i32 {
    let Some(path_str) = dest.to_str() else { return -50 };
    autoreleasepool(|_| {
        let url = NSURL::fileURLWithPath_isDirectory(&NSString::from_str(path_str), true);
        // SAFETY: `NSURL` is toll-free bridged to `CFURLRef` (`in_update = 1` forces Launch
        // Services to re-index the swapped bundle immediately).
        unsafe { LSRegisterURL(std::ptr::from_ref(&*url).cast::<c_void>(), 1) }
    })
}

struct WakeRunLoop(*mut c_void);
// SAFETY: `CFRunLoopRef` is reference-counted and `CFRunLoopWakeUp`/`CFRelease` are thread-safe.
unsafe impl Send for WakeRunLoop {}
// SAFETY: `CFRunLoopWakeUp` is documented thread-safe by Apple.
unsafe impl Sync for WakeRunLoop {}

impl WakeRunLoop {
    fn current() -> Self {
        // SAFETY: `CFRunLoopGetCurrent` returns the thread's non-null run loop; `CFRetain`
        // balances `CFRelease` in `Drop`.
        let rl = unsafe {
            let cur = CFRunLoopGetCurrent();
            CFRetain(cur.cast_const());
            cur
        };
        Self(rl)
    }

    fn wake(&self) {
        // SAFETY: `self.0` is a retained live `CFRunLoopRef`.
        unsafe { CFRunLoopWakeUp(self.0) };
    }
}

impl Drop for WakeRunLoop {
    fn drop(&mut self) {
        // SAFETY: balances the `CFRetain` in `WakeRunLoop::current`.
        unsafe { CFRelease(self.0.cast_const()) };
    }
}

enum OpenError {
    WrongBundle { pid: i32, actual_path: PathBuf },
    Failed(String),
}

impl OpenError {
    fn into_message(self) -> String {
        match self {
            Self::WrongBundle { pid, actual_path } => format!(
                "Launch Services activated wrong bundle at {} (pid {pid})",
                actual_path.display()
            ),
            Self::Failed(msg) => msg,
        }
    }
}

fn open_bundle_retrying(
    dest: &Path,
    args: &[OsString],
    activate: bool,
    wait_pid: u32,
    timing: &Timing,
) -> Result<i32, String> {
    let mut create_new = false;
    let attempt = |create_new: &mut bool| -> Result<i32, OpenError> {
        match open_bundle_once(dest, args, activate, *create_new, wait_pid) {
            Ok(pid) => Ok(pid),
            Err(OpenError::WrongBundle { pid, actual_path }) if !*create_new => {
                timing.log(&format!(
                    "NSWorkspace activated wrong bundle {} (pid {pid}) instead of {}; retrying with createsNewApplicationInstance=YES",
                    actual_path.display(),
                    dest.display(),
                ));
                *create_new = true;
                open_bundle_once(dest, args, activate, true, wait_pid)
            }
            Err(e) => Err(e),
        }
    };

    let mut last_err = match attempt(&mut create_new) {
        Ok(pid) => return Ok(pid),
        Err(e) => e,
    };
    for delay_ms in OPEN_RETRY_DELAYS_MS {
        std::thread::sleep(Duration::from_millis(delay_ms));
        ls_register_bundle(dest);
        match attempt(&mut create_new) {
            Ok(pid) => return Ok(pid),
            Err(e) => last_err = e,
        }
    }
    Err(last_err.into_message())
}

fn open_bundle_once(
    dest: &Path,
    args: &[OsString],
    activate: bool,
    create_new: bool,
    wait_pid: u32,
) -> Result<i32, OpenError> {
    let path_str = dest
        .to_str()
        .ok_or_else(|| OpenError::Failed("bundle path is not valid UTF-8".to_owned()))?;
    let expected_target = normalize_bundle_path(dest);
    let self_pid = std::process::id() as i32;
    let (tx, rx) = mpsc::sync_channel::<Result<i32, OpenError>>(1);
    let reply = Arc::new(Mutex::new(Some(tx)));
    let wake_rl = Arc::new(WakeRunLoop::current());

    autoreleasepool(|_| {
        let url = NSURL::fileURLWithPath_isDirectory(&NSString::from_str(path_str), true);
        let workspace = NSWorkspace::sharedWorkspace();
        let config = NSWorkspaceOpenConfiguration::configuration();
        // SAFETY: standard macOS 10.15+ `NSWorkspaceOpenConfiguration` property setters.
        unsafe {
            let _: () = msg_send![&*config, setCreatesNewApplicationInstance: Bool::new(create_new)];
            let _: () = msg_send![&*config, setActivates: Bool::new(activate)];
        }
        if !args.is_empty() {
            let ns_args: Vec<Retained<NSString>> = args
                .iter()
                .map(|a| NSString::from_str(&a.to_string_lossy()))
                .collect();
            let array = NSArray::from_retained_slice(&ns_args);
            // SAFETY: `setArguments:` copies the `NSArray<NSString *>`.
            unsafe {
                let _: () = msg_send![&*config, setArguments: &*array];
            }
        }
        let done_reply = reply.clone();
        let done_rl = wake_rl.clone();
        let done = block2::RcBlock::new(move |app: *mut NSRunningApplication, error: *mut NSError| {
            let outcome = autoreleasepool(|_| {
                // SAFETY: AppKit passes null or live `NSRunningApplication`/`NSError` pointers
                // for the duration of this completion callback.
                if let Some(err) = unsafe { error.as_ref() } {
                    Err(OpenError::Failed(err.localizedDescription().to_string()))
                } else if let Some(running) = unsafe { app.as_ref() } {
                    // SAFETY: `processIdentifier` is a plain `pid_t` getter on a live object.
                    let pid: i32 = unsafe { msg_send![running, processIdentifier] };
                    if pid <= 0 {
                        Err(OpenError::Failed(
                            "Launch Services returned an application with no valid PID".to_owned(),
                        ))
                    } else if pid == self_pid || (wait_pid != 0 && pid == wait_pid as i32) {
                        Err(OpenError::Failed(format!(
                            "Launch Services returned stale/self PID {pid}"
                        )))
                    } else {
                        // SAFETY: `bundleURL` returns nil or a live `NSURL`.
                        let url: Option<Retained<NSURL>> = unsafe { msg_send![running, bundleURL] };
                        let actual_path = url.and_then(|u| {
                            // SAFETY: `path` returns nil or a live `NSString`.
                            let path: Option<Retained<NSString>> = unsafe { msg_send![&*u, path] };
                            path.map(|p| normalize_bundle_path(Path::new(&p.to_string())))
                        });
                        match actual_path {
                            Some(actual_path) if actual_path == expected_target => Ok(pid),
                            Some(actual_path) => Err(OpenError::WrongBundle { pid, actual_path }),
                            None => Err(OpenError::Failed(format!(
                                "Launch Services returned pid {pid} with no bundle URL"
                            ))),
                        }
                    }
                } else {
                    Err(OpenError::Failed(
                        "Launch Services returned neither an application nor an error".to_owned(),
                    ))
                }
            });
            if let Ok(mut slot) = done_reply.lock()
                && let Some(sender) = slot.take()
            {
                sender.send(outcome).ok();
            }
            done_rl.wake();
        });
        // SAFETY: `openApplicationAtURL:configuration:completionHandler:` copies `done` and invokes
        // it once Launch Services completes or fails the launch.
        unsafe {
            let _: () = msg_send![
                &*workspace,
                openApplicationAtURL: &*url,
                configuration: &*config,
                completionHandler: &*done
            ];
        }
    });

    let deadline = Instant::now() + OPEN_TIMEOUT;
    loop {
        match rx.try_recv() {
            Ok(outcome) => return outcome,
            Err(mpsc::TryRecvError::Disconnected) => {
                return Err(OpenError::Failed(
                    "Launch Services callback dropped without result".to_owned(),
                ));
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(OpenError::Failed(
                "timed out waiting for NSWorkspace openApplicationAtURL".to_owned(),
            ));
        }
        let step = rem.as_secs_f64().min(0.05);
        // SAFETY: runs the current thread's run loop in default mode for up to 50 ms so callbacks
        // dispatched to either XPC background queues (via `CFRunLoopWakeUp`) or the main run loop
        // complete promptly without spinning.
        unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, step, 1) };
    }
}