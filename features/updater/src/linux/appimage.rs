//! Writable Linux AppImage verification helpers: writability probe, fast ELF64 + SquashFS `hsqs`
//! binary pre-validation, FUSE-first `--version` verification with `noexec`-safe private
//! `extract-tmp` fallback, `sync_file_range` streaming writeback, and mode sanitization.

#![allow(unsafe_code)]

use std::ffi::OsStr;
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{DirBuilderExt as _, FileTypeExt as _, MetadataExt as _, PermissionsExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use super::dirfd::{self, VerifiedDir};
use super::env;

static PROBE_SEQ: AtomicU64 = AtomicU64::new(1);

const FUSE_VERIFY_TIMEOUT: Duration = Duration::from_secs(10);
const EXTRACT_VERIFY_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_VERIFY_OUTPUT: u64 = 4096;

/// Strips setuid/setgid/sticky and group/world write bits, preserving safe read/exec bits with
/// owner `rwx` (`0700..=0755`).
pub fn sanitize_exec_mode(orig_mode: u32) -> u32 {
    (orig_mode & 0o755) | 0o700
}

/// Asynchronous writeback hint (`sync_file_range(SYNC_FILE_RANGE_WRITE)`) used every 4 MiB
/// during streaming downloads so dirty page cache stays bounded and final `fdatasync` is fast.
pub fn sync_file_range_write(file: &File, offset: u64, len: u64) {
    if len == 0 {
        return;
    }
    // SAFETY: `file.as_raw_fd()` is a valid open descriptor and `SYNC_FILE_RANGE_WRITE` is a
    // non-blocking kernel writeback hint that does not alter ownership or memory safety.
    unsafe {
        let _ = libc::sync_file_range(
            file.as_raw_fd(),
            offset as libc::off64_t,
            len as libc::off64_t,
            libc::SYNC_FILE_RANGE_WRITE,
        );
    }
}

/// Verifies that `path` is a regular (non-symlink) AppImage in a verified parent directory owned
/// by this process's effective user, probes writability through a pinned `dirfd`, and returns the
/// verified parent directory's `(dev, ino)`.
pub fn check_writable(path: &Path) -> Result<(u64, u64), String> {
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Err("AppImage has no parent directory".into());
    };
    let file_name = path
        .file_name()
        .ok_or_else(|| "AppImage has no file name".to_owned())?;
    let dest_name = dirfd::entry_name_cstring(file_name, "AppImage file name")?;
    let uid = dirfd::effective_uid();
    let parent_id = dirfd::check_parent_dir(parent, uid)?;
    let dir = VerifiedDir::open_pinned(parent, parent_id, uid)?;
    let meta = dir
        .stat_entry(&dest_name)
        .map_err(|e| format!("cannot inspect {}: {e}", path.display()))?;
    if !meta.is_regular {
        return Err("AppImage path is not a regular file".into());
    }
    if uid != 0 && meta.uid != uid {
        return Err(format!("{} is owned by another user", path.display()));
    }
    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe_str = format!(".opencode-rune-update-probe-{}-{seq}", std::process::id());
    let probe_name = dirfd::entry_name_cstring(OsStr::new(&probe_str), "probe file name")?;
    let probe_file = dir
        .create_new_file(&probe_name, 0o600)
        .map_err(|e| format!("{} is not writable ({e})", parent.display()))?;
    drop(probe_file);
    dir.unlink_entry(&probe_name).ok();
    dir.verify_pinned(parent, parent_id, uid)?;
    Ok(parent_id)
}

/// Validates outer ELF64 magic, little-endian host `e_machine`, and SquashFS `hsqs` magic at the
/// end of the Type-2 AppImage ELF runtime before executing anything.
pub fn validate_appimage_header(path: &Path) -> Result<(), String> {
    let mut f = File::open(path)
        .map_err(|e| format!("could not open staged AppImage for header check: {e}"))?;
    let file_len = f
        .metadata()
        .map_err(|e| format!("could not stat staged AppImage: {e}"))?
        .len();
    if file_len < 68 {
        return Err("staged AppImage is too small to be an ELF64 Type-2 AppImage".into());
    }
    let mut ehdr = [0u8; 64];
    f.read_exact(&mut ehdr)
        .map_err(|e| format!("could not read ELF64 header: {e}"))?;
    if &ehdr[0..4] != b"\x7fELF" {
        return Err("staged AppImage is missing ELF magic".into());
    }
    if ehdr[4] != 2 || ehdr[5] != 1 {
        return Err("staged AppImage is not a 64-bit little-endian ELF".into());
    }
    let e_machine = u16::from_le_bytes([ehdr[18], ehdr[19]]);
    let expected_machine: u16 = if cfg!(target_arch = "x86_64") {
        62 // EM_X86_64
    } else if cfg!(target_arch = "aarch64") {
        183 // EM_AARCH64
    } else {
        e_machine
    };
    if e_machine != expected_machine {
        return Err(format!(
            "staged AppImage ELF machine {e_machine} does not match host {expected_machine}"
        ));
    }
    let read_u64 = |b: &[u8]| u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
    let e_phoff = read_u64(&ehdr[32..40]);
    let e_shoff = read_u64(&ehdr[40..48]);
    let e_phentsize = u64::from(u16::from_le_bytes([ehdr[54], ehdr[55]]));
    let e_phnum = u64::from(u16::from_le_bytes([ehdr[56], ehdr[57]]));
    let e_shentsize = u64::from(u16::from_le_bytes([ehdr[58], ehdr[59]]));
    let e_shnum = u64::from(u16::from_le_bytes([ehdr[60], ehdr[61]]));

    let sh_end = if e_shoff > 0 && e_shnum > 0 {
        e_shoff.saturating_add(e_shnum.saturating_mul(e_shentsize))
    } else {
        0
    };
    let ph_end = if e_phoff > 0 && e_phnum > 0 {
        e_phoff.saturating_add(e_phnum.saturating_mul(e_phentsize))
    } else {
        0
    };
    let mut max_end = sh_end.max(ph_end).max(64);
    if e_shoff > 0 && e_shnum > 0 && e_shentsize >= 64 && e_shnum <= 512 && sh_end <= file_len {
        let mut sh = [0u8; 64];
        for i in 0..e_shnum {
            let off = e_shoff + i * e_shentsize;
            if f.seek(SeekFrom::Start(off)).is_ok() && f.read_exact(&mut sh).is_ok() {
                let sh_type = u32::from_le_bytes([sh[4], sh[5], sh[6], sh[7]]);
                if sh_type != 8 {
                    // Skip SHT_NOBITS
                    let sh_offset = read_u64(&sh[24..32]);
                    let sh_size = read_u64(&sh[32..40]);
                    max_end = max_end.max(sh_offset.saturating_add(sh_size));
                }
            }
        }
    }

    let check_hsqs = |f: &mut File, off: u64| -> bool {
        if off < 64 || off.saturating_add(4) > file_len {
            return false;
        }
        let mut magic = [0u8; 4];
        f.seek(SeekFrom::Start(off)).is_ok() && f.read_exact(&mut magic).is_ok() && &magic == b"hsqs"
    };
    if check_hsqs(&mut f, sh_end) || check_hsqs(&mut f, max_end) {
        return Ok(());
    }
    Err("staged AppImage is missing SquashFS (hsqs) payload after ELF runtime".into())
}

/// Returns `true` when `/dev/fuse` is a real FUSE character device (`major 10, minor 229`)
/// accessible for read/write (returns `false` when masked with `/dev/null`, `chmod 000`, or absent).
pub fn has_usable_fuse() -> bool {
    let Ok(f) = OpenOptions::new().read(true).write(true).open("/dev/fuse") else {
        return false;
    };
    let Ok(meta) = f.metadata() else { return false };
    if !meta.file_type().is_char_device() {
        return false;
    }
    let rdev = meta.rdev();
    let major = libc::major(rdev);
    let minor = libc::minor(rdev);
    major == 10 && minor == 229
}

struct RemoveDirGuard(PathBuf);

impl Drop for RemoveDirGuard {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).ok();
    }
}

enum VerifyOutcome {
    Matched,
    VersionMismatch(String),
    ExecFailed(String),
}

fn run_version_probe(
    staged: &Path,
    stage_dir: &Path,
    expected_version: &str,
    expected_channel: &str,
    allow_any_channel: bool,
    extract_tmp: Option<&Path>,
    timeout: Duration,
) -> VerifyOutcome {
    let old_appdir = std::env::var_os("APPDIR").map(PathBuf::from);
    let mut cmd = Command::new(staged);
    cmd.arg("--version")
        .current_dir(stage_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    env::apply_scrubbed_env(&mut cmd, old_appdir.as_deref());
    if let Some(tmp) = extract_tmp {
        cmd.env("APPIMAGE_EXTRACT_AND_RUN", "1");
        cmd.env("TMPDIR", tmp);
    } else {
        cmd.env_remove("APPIMAGE_EXTRACT_AND_RUN");
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return VerifyOutcome::ExecFailed(format!("could not run staged AppImage --version: {e}")),
    };
    let pid = child.id() as libc::pid_t;
    let deadline = rune::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut raw = String::new();
                if let Some(stdout) = child.stdout.take() {
                    stdout.take(MAX_VERIFY_OUTPUT).read_to_string(&mut raw).ok();
                }
                if !status.success() {
                    let mut err_out = String::new();
                    if let Some(stderr) = child.stderr.take() {
                        stderr.take(MAX_VERIFY_OUTPUT).read_to_string(&mut err_out).ok();
                    }
                    let detail = err_out.trim();
                    let msg = if detail.is_empty() {
                        format!("staged AppImage --version exited with {status}")
                    } else {
                        format!("staged AppImage --version exited with {status}: {detail}")
                    };
                    return VerifyOutcome::ExecFailed(msg);
                }
                let reported = raw.trim();
                let expected = format!("opencode-rune {expected_version} ({expected_channel})");
                let matches = if allow_any_channel {
                    reported == expected
                        || reported.starts_with(&format!("opencode-rune {expected_version} ("))
                } else {
                    reported == expected
                };
                if !matches {
                    return VerifyOutcome::VersionMismatch(format!(
                        "staged AppImage reported '{reported}', expected '{expected}'"
                    ));
                }
                return VerifyOutcome::Matched;
            }
            Ok(None) if rune::time::Instant::now() >= deadline => {
                kill_process_group(pid);
                child.wait().ok();
                return VerifyOutcome::ExecFailed("staged AppImage --version timed out".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => {
                kill_process_group(pid);
                child.wait().ok();
                return VerifyOutcome::ExecFailed(format!(
                    "failed waiting on staged AppImage --version: {e}"
                ));
            }
        }
    }
}

fn kill_process_group(pgid: libc::pid_t) {
    if pgid <= 0 {
        return;
    }
    // SAFETY: terminating the process group of the child we spawned with `.process_group(0)`.
    unsafe {
        libc::kill(-pgid, libc::SIGKILL);
    }
}

/// Validates the staged AppImage binary header (`ELF64` + host arch + SquashFS `hsqs`), then
/// verifies `--version` via FUSE natively (~35 ms, `0 B` extracted) when `/dev/fuse` is usable.
/// Falls back to `APPIMAGE_EXTRACT_AND_RUN=1` inside a private `0700` `stage_dir/extract-tmp`
/// (cleaned up unconditionally via RAII drop guard, even on timeout/error) only when FUSE is
/// unavailable or fails, returning `Ok(needs_extract_and_run)`.
pub fn verify_version(
    staged: &Path,
    stage_dir: &Path,
    expected_version: &str,
    expected_channel: &str,
    allow_any_channel: bool,
) -> Result<bool, String> {
    validate_appimage_header(staged)?;

    if has_usable_fuse() && !env::launched_extracted() {
        match run_version_probe(
            staged,
            stage_dir,
            expected_version,
            expected_channel,
            allow_any_channel,
            None,
            FUSE_VERIFY_TIMEOUT,
        ) {
            VerifyOutcome::Matched => return Ok(false),
            VerifyOutcome::VersionMismatch(err) => return Err(err),
            VerifyOutcome::ExecFailed(why) => {
                eprintln!("updater: FUSE --version check failed ({why}); retrying with extract-and-run");
            }
        }
    }

    let extract_tmp = stage_dir.join("extract-tmp");
    let mut b = DirBuilder::new();
    b.mode(0o700);
    if fs::symlink_metadata(&extract_tmp).is_err() {
        b.create(&extract_tmp)
            .map_err(|e| format!("could not create private extract-tmp: {e}"))?;
    }
    fs::set_permissions(&extract_tmp, Permissions::from_mode(0o700))
        .map_err(|e| format!("could not secure extract-tmp: {e}"))?;
    let _cleanup = RemoveDirGuard(extract_tmp.clone());

    match run_version_probe(
        staged,
        stage_dir,
        expected_version,
        expected_channel,
        allow_any_channel,
        Some(&extract_tmp),
        EXTRACT_VERIFY_TIMEOUT,
    ) {
        VerifyOutcome::Matched => Ok(true),
        VerifyOutcome::VersionMismatch(err) | VerifyOutcome::ExecFailed(err) => Err(err),
    }
}