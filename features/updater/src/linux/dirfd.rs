//! Pinned Linux directory-descriptor helpers for TOCTOU-safe AppImage verification, staging,
//! atomic replacement, and cleanup.
//!
//! Every filesystem operation inside the AppImage's parent directory runs relative to a held
//! `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` file descriptor verified by `fstat(2)` against the
//! launch-time `(st_dev, st_ino)` inode, effective UID, and non-group/world-writable mode.
// Low-level `*at(2)` syscalls require `libc` FFI; every `unsafe` block documents its invariants.
#![allow(unsafe_code)]

use std::ffi::{CStr, CString, OsStr};
use std::fs::File;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::FromRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

/// Returns this process's effective user ID (`geteuid(2)`).
pub(super) fn effective_uid() -> u32 {
    // SAFETY: `geteuid` takes no pointers, has no preconditions, and never fails.
    unsafe { libc::geteuid() }
}

/// Converts an `OsStr` path into a NUL-terminated `CString`.
fn path_cstring(s: &OsStr, label: &str) -> Result<CString, String> {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return Err(format!("{label} is empty"));
    }
    CString::new(bytes).map_err(|_| format!("{label} contains an interior NUL byte"))
}

/// Converts a single directory entry name (no `/`, `.`, `..`, or interior NUL) into a `CString`.
pub(super) fn entry_name_cstring(name: &OsStr, label: &str) -> Result<CString, String> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes == b"." || bytes == b".." || bytes.contains(&b'/') {
        return Err(format!("{label} is not a single directory entry name"));
    }
    CString::new(bytes).map_err(|_| format!("{label} contains an interior NUL byte"))
}

/// Selected `fstatat(2)` metadata for an entry directly inside a [`VerifiedDir`].
#[derive(Clone, Copy, Debug)]
pub(super) struct EntryStat {
    pub(super) mode: u32,
    pub(super) uid: u32,
    pub(super) is_regular: bool,
}

fn fstat_fd(fd: libc::c_int) -> io::Result<libc::stat> {
    let mut st = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `fd` is a valid open file descriptor and `st` points to writable `libc::stat` memory.
    let rc = unsafe { libc::fstat(fd, st.as_mut_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `libc::fstat` succeeded and initialized `st`.
    Ok(unsafe { st.assume_init() })
}

fn verify_dir_stat(
    st: &libc::stat,
    path: &Path,
    expected_parent_id: (u64, u64),
    expected_uid: u32,
) -> Result<(), String> {
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(format!("{} is not a real directory", path.display()));
    }
    if (st.st_dev, st.st_ino) != expected_parent_id {
        return Err(format!("{} changed during AppImage verification", path.display()));
    }
    if st.st_uid != expected_uid {
        return Err(format!("{} is owned by another user", path.display()));
    }
    if st.st_mode & 0o022 != 0 {
        return Err(format!("{} is writable by group or others", path.display()));
    }
    Ok(())
}

/// An open directory descriptor pinned to a verified `(st_dev, st_ino)` directory inode.
pub(super) struct VerifiedDir {
    fd: libc::c_int,
}

impl Drop for VerifiedDir {
    fn drop(&mut self) {
        if self.fd >= 0 {
            // SAFETY: `self.fd` is a valid open file descriptor uniquely owned by `self`.
            unsafe {
                libc::close(self.fd);
            }
        }
    }
}

impl VerifiedDir {
    /// Walks and verifies every ancestor up to `/`, opens `path` with
    /// `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`, and verifies via `fstat(2)` that the
    /// open descriptor matches `expected_parent_id`, is owned by `expected_uid`, and has no group
    /// or world write bits (`mode & 0o022 == 0`).
    pub(super) fn open_pinned(
        path: &Path,
        expected_parent_id: (u64, u64),
        expected_uid: u32,
    ) -> Result<Self, String> {
        let pre_id = super::appimage::check_parent_dir(path, expected_uid)?;
        if pre_id != expected_parent_id {
            return Err(format!("{} changed before opening directory handle", path.display()));
        }
        let c_path = path_cstring(path.as_os_str(), "AppImage parent directory")?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `c_path` is a valid NUL-terminated path and `O_CREAT` is not set, so `open`
        // takes no variadic mode argument.
        let fd = unsafe { libc::open(c_path.as_ptr(), flags) };
        if fd < 0 {
            let err = io::Error::last_os_error();
            return Err(format!("cannot open {}: {err}", path.display()));
        }
        let dir = Self { fd };
        dir.verify_pinned(path, expected_parent_id, expected_uid)?;
        Ok(dir)
    }

    /// Re-verifies via `fstat(2)` that the held directory descriptor still matches
    /// `expected_parent_id`, `expected_uid`, and `mode & 0o022 == 0`.
    pub(super) fn verify_pinned(
        &self,
        path: &Path,
        expected_parent_id: (u64, u64),
        expected_uid: u32,
    ) -> Result<(), String> {
        let st = fstat_fd(self.fd)
            .map_err(|e| format!("cannot inspect open {}: {e}", path.display()))?;
        verify_dir_stat(&st, path, expected_parent_id, expected_uid)
    }

    /// Atomically creates a brand-new non-symlink file inside this directory via
    /// `openat(self.fd, name, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, mode)`.
    pub(super) fn create_new_file(&self, name: &CStr, mode: u32) -> io::Result<File> {
        let flags =
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let mode: libc::c_uint = mode;
        // SAFETY: `self.fd` is a valid open directory descriptor, `name` is a NUL-terminated
        // entry name, and `mode` is `libc::c_uint` as required by variadic `openat(2)`.
        let fd = unsafe { libc::openat(self.fd, name.as_ptr(), flags, mode) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `openat` returned a newly opened, uniquely owned file descriptor.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    /// Inspects a direct child entry via `fstatat(self.fd, name, AT_SYMLINK_NOFOLLOW)`.
    pub(super) fn stat_entry(&self, name: &CStr) -> io::Result<EntryStat> {
        let mut st = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `self.fd` is a valid open directory descriptor, `name` is a NUL-terminated
        // entry name, and `st` points to writable `libc::stat` memory.
        let rc = unsafe {
            libc::fstatat(self.fd, name.as_ptr(), st.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW)
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `libc::fstatat` succeeded and initialized `st`.
        let st = unsafe { st.assume_init() };
        Ok(EntryStat {
            mode: st.st_mode,
            uid: st.st_uid,
            is_regular: (st.st_mode & libc::S_IFMT) == libc::S_IFREG,
        })
    }

    /// Atomically renames `from` to `to` strictly within this held directory via `renameat(2)`.
    pub(super) fn rename_entry(&self, from: &CStr, to: &CStr) -> io::Result<()> {
        // SAFETY: `self.fd` is a valid open directory descriptor and `from`/`to` are valid
        // NUL-terminated entry names.
        let rc = unsafe { libc::renameat(self.fd, from.as_ptr(), self.fd, to.as_ptr()) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Removes `name` strictly within this held directory via `unlinkat(self.fd, name, 0)`.
    pub(super) fn unlink_entry(&self, name: &CStr) -> io::Result<()> {
        // SAFETY: `self.fd` is a valid open directory descriptor and `name` is a valid
        // NUL-terminated entry name.
        let rc = unsafe { libc::unlinkat(self.fd, name.as_ptr(), 0) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Flushes directory metadata to disk via `fsync(self.fd)`.
    pub(super) fn sync(&self) -> io::Result<()> {
        // SAFETY: `self.fd` is a valid open directory descriptor.
        let rc = unsafe { libc::fsync(self.fd) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}
