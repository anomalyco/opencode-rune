//! Engine-owned private temp directory isolation (`TMPDIR` on Unix, `TMP`/`TEMP` on Windows).
//!
//! Chromium's `ProcessSingleton` creates a unique temp directory under `base::GetTempDir()`
//! (`TMPDIR` on Unix / `NSTemporaryDirectory()` on macOS) to bind `SingletonSocket`. Leaving
//! Unix `TMPDIR` at macOS's `/var/folders/.../T/` leaks a new singleton directory on every
//! crashed or killed engine; conversely, pointing Unix `TMPDIR` directly at `<profile>/Temp`
//! overflows `sockaddr_un.sun_path` (104 bytes on macOS, 108 bytes on Linux) for typical
//! profile paths under `~/Library/Application Support/...`.
//!
//! - Windows: keeps `<profile>/Temp` and sets `TMP`/`TEMP`.
//! - Unix: uses `<profile>/Temp` when short enough for `sun_path` and comma-free; otherwise
//!   uses a short, mode `0700`, owner-verified private directory under `/tmp` keyed by
//!   `(euid, profile)` (or `(euid, pid)` for throwaway profiles), sweeps stale children once
//!   this process holds `profile/engine.lock`, sweeps dead throwaway temp directories, and sets
//!   `TMPDIR`/`TMP`/`TEMP` strictly before spawning worker threads, `NSApplication`, or CEF.

use std::path::{Path, PathBuf};

/// Maximum Unix `TMPDIR` byte length that leaves safe headroom inside `sockaddr_un.sun_path`
/// (104 bytes on macOS including NUL and `/tmp` -> `/private/tmp` canonicalization; 108 bytes
/// on Linux) for Chromium's `ProcessSingleton` temp dir and `SingletonSocket`.
#[cfg(target_os = "macos")]
const MAX_UNIX_TMPDIR_BYTES: usize = 36;
#[cfg(all(unix, not(target_os = "macos")))]
const MAX_UNIX_TMPDIR_BYTES: usize = 48;

#[cfg(unix)]
const UNIX_TEMP_PREFIX: &str = "oc-be-";

/// Engine-owned temporary directory prepared before worker threads, `NSApplication`, or CEF start.
pub(crate) struct ProfileTemp {
    path: PathBuf,
    /// Remove the directory itself on clean shutdown (throwaway profiles and `mkdtemp` fallbacks);
    /// stable per-profile directories sweep only their children so the `0700` inode stays owned.
    remove_dir_on_drop: bool,
}

impl ProfileTemp {
    /// Cleans leftover temporary files and singleton directories strictly after `cef::shutdown()`
    /// while `Profile::_lock` is still held.
    pub(crate) fn cleanup(&self) {
        #[cfg(unix)]
        {
            if !ensure_private_unix_dir(&self.path) {
                return;
            }
            sweep_dir_children(&self.path);
            if self.remove_dir_on_drop {
                let _ = std::fs::remove_dir(&self.path);
            }
        }
        #[cfg(not(unix))]
        {
            if self.remove_dir_on_drop {
                let _ = std::fs::remove_dir_all(&self.path);
            } else {
                sweep_dir_children(&self.path);
            }
        }
    }
}

/// Prepares the engine's private temp directory and redirects `TMPDIR` (Unix) and `TMP`/`TEMP`
/// while still single-threaded, strictly before spawning worker threads, `NSApplication`, or CEF.
#[allow(unsafe_code)]
pub(crate) fn prepare_profile_temp(profile: &crate::profile::Profile) -> Option<ProfileTemp> {
    #[cfg(unix)]
    {
        // SAFETY: `geteuid` takes no pointers and returns this process's effective UID.
        let uid = unsafe { libc::geteuid() };
        sweep_dead_throwaway_temps(uid);
        let (path, remove_dir_on_drop) = resolve_unix_temp_dir(profile, uid)?;
        sweep_dir_children(&path);
        // SAFETY: called single-threaded before any worker thread, `NSApplication`, or CEF init.
        unsafe {
            set_env_if_diff("TMPDIR", &path);
            set_env_if_diff("TMP", &path);
            set_env_if_diff("TEMP", &path);
        }
        Some(ProfileTemp { path, remove_dir_on_drop })
    }
    #[cfg(not(unix))]
    {
        let path = profile.root.join("Temp");
        if std::fs::create_dir_all(&path).is_err() {
            return None;
        }
        sweep_dir_children(&path);
        // SAFETY: called single-threaded before any worker or CEF thread is spawned.
        unsafe {
            set_env_if_diff("TMP", &path);
            set_env_if_diff("TEMP", &path);
        }
        Some(ProfileTemp { path, remove_dir_on_drop: profile.temporary })
    }
}

/// Sets environment variable `key` to `value` only when it does not already equal `value`.
///
/// # Safety
/// Caller must invoke this strictly before spawning worker threads, `NSApplication`, or CEF.
#[allow(unsafe_code)]
unsafe fn set_env_if_diff(key: &str, value: &Path) {
    if std::env::var_os(key).as_deref() != Some(value.as_os_str()) {
        // SAFETY: upheld by caller during single-threaded startup.
        unsafe {
            std::env::set_var(key, value);
        }
    }
}

/// Removes all direct children of a verified engine-owned temp directory without deleting the
/// directory inode itself (avoiding `/tmp` TOCTOU races).
fn sweep_dir_children(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() && !ft.is_symlink() {
            let _ = std::fs::remove_dir_all(&path);
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
}

#[cfg(unix)]
fn resolve_unix_temp_dir(profile: &crate::profile::Profile, uid: u32) -> Option<(PathBuf, bool)> {
    let in_profile = profile.root.join("Temp");
    if in_profile.as_os_str().len() <= MAX_UNIX_TMPDIR_BYTES
        && !in_profile.to_string_lossy().contains(',')
        && ensure_private_unix_dir(&in_profile)
    {
        return Some((in_profile, profile.temporary));
    }
    let pid = std::process::id();
    let (candidate, remove_on_drop) = if profile.temporary {
        (PathBuf::from(format!("/tmp/{UNIX_TEMP_PREFIX}{uid}-p{pid}")), true)
    } else {
        (PathBuf::from(format!("/tmp/{UNIX_TEMP_PREFIX}{uid}-{}", profile_tag(&profile.root))), false)
    };
    if ensure_private_unix_dir(&candidate) {
        return Some((candidate, remove_on_drop));
    }
    if let Some(unique) = mkdtemp_private_dir(uid, pid) {
        return Some((unique, true));
    }
    ensure_private_unix_dir(&in_profile).then_some((in_profile, profile.temporary))
}

#[cfg(unix)]
fn profile_tag(profile_root: &Path) -> String {
    use sha2::{Digest as _, Sha256};
    use std::os::unix::ffi::OsStrExt as _;
    let digest = Sha256::digest(profile_root.as_os_str().as_bytes());
    format!("{:02x}{:02x}{:02x}{:02x}", digest[0], digest[1], digest[2], digest[3])
}

/// Creates `path` with mode `0700` if absent, then atomically opens it with
/// `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`, verifies ownership by `geteuid()`,
/// and tightens permissions to `0700` via `fchmod`.
#[cfg(unix)]
#[allow(unsafe_code)]
fn ensure_private_unix_dir(path: &Path) -> bool {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::DirBuilderExt as _;

    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return false,
    }
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `c_path` is a valid NUL-terminated path; `O_NOFOLLOW | O_DIRECTORY` refuses
    // symlinks and non-directories atomically in the kernel.
    let raw_fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw_fd < 0 {
        return false;
    }
    // SAFETY: `raw_fd` is a newly opened descriptor owned exclusively by this scope.
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `fd` is a valid open directory descriptor and `st` is writable memory for `fstat`.
    if unsafe { libc::fstat(fd.as_raw_fd(), st.as_mut_ptr()) } != 0 {
        return false;
    }
    // SAFETY: `fstat` succeeded and initialized `st`.
    let st = unsafe { st.assume_init() };
    // SAFETY: `geteuid` takes no pointers and returns this process's effective UID.
    let uid = unsafe { libc::geteuid() };
    if st.st_uid != uid || (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return false;
    }
    if (st.st_mode & 0o7777) != 0o700 {
        // SAFETY: `fd` is an open directory owned by `uid`; `fchmod` avoids path-based TOCTOU.
        let rc = unsafe { libc::fchmod(fd.as_raw_fd(), 0o700) };
        if rc != 0 {
            return false;
        }
    }
    true
}

/// Atomic fallback when the deterministic `/tmp/oc-be-<uid>-...` path cannot be adopted.
#[cfg(unix)]
#[allow(unsafe_code)]
fn mkdtemp_private_dir(uid: u32, pid: u32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt as _;

    let mut buf = format!("/tmp/{UNIX_TEMP_PREFIX}{uid}-p{pid}-XXXXXX\0").into_bytes();
    // SAFETY: `buf` is a mutable NUL-terminated template ending in `XXXXXX`; `mkdtemp` creates
    // a mode `0700` directory atomically and rewrites only those 6 trailing characters in place.
    let ptr = unsafe { libc::mkdtemp(buf.as_mut_ptr().cast::<libc::c_char>()) };
    if ptr.is_null() {
        return None;
    }
    buf.pop();
    Some(PathBuf::from(std::ffi::OsString::from_vec(buf)))
}

/// Sweeps leftover throwaway/fallback temp directories (`/tmp/oc-be-<uid>-p<pid>*`) owned by
/// `uid` whose owning engine process is no longer alive.
#[cfg(unix)]
fn sweep_dead_throwaway_temps(uid: u32) {
    use std::os::unix::fs::MetadataExt as _;

    let my_pid = i32::try_from(std::process::id()).unwrap_or(-1);
    let prefix = format!("{UNIX_TEMP_PREFIX}{uid}-p");
    let Ok(entries) = std::fs::read_dir("/tmp") else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(rest) = name.strip_prefix(&prefix) else { continue };
        let pid_str = rest.split('-').next().unwrap_or(rest);
        let Ok(pid) = pid_str.parse::<i32>() else { continue };
        if pid <= 0 || pid == my_pid {
            continue;
        }
        let path = entry.path();
        if !crate::profile::is_pid_dead(&path, pid) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
        if meta.is_dir() && !meta.file_type().is_symlink() && meta.uid() == uid {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}
