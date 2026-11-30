//! Opens a verified local file or folder with the OS default application (`System:OpenPath`),
//! enforcing `browser_policy::verify_local_path`, CLSID blocking, headless no-op, and
//! `harness_log::record("openPath", ...)` so proof runs never launch desktop apps.

#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;

/// Opens `abs_path` (which must already be confined to an allowed root by the caller) with the
/// OS default application. Returns `false` on refusal, `wasm32`, or launch failure.
#[cfg(not(target_arch = "wasm32"))]
pub fn open_local_path(abs_path: &Path) -> bool {
    let Some(raw) = abs_path.to_str() else {
        return false;
    };
    let Ok(verified) = browser_policy::verify_local_path(raw) else {
        return false;
    };
    if browser_policy::is_clsid_folder_name(&verified.path) {
        return false;
    }
    if harness_log::record("openPath", &[("path", &verified.path)]) {
        return true;
    }
    if rune::is_headless() {
        return true;
    }
    launch(&verified.path)
}

#[cfg(target_arch = "wasm32")]
pub fn open_local_path(_abs_path: &std::path::Path) -> bool {
    false
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn launch(clean: &str) -> bool {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::{SEE_MASK_FLAG_NO_UI, SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let verb: Vec<u16> = OsStr::new("open").encode_wide().chain([0]).collect();
    let target: Vec<u16> = OsStr::new(clean).encode_wide().chain([0]).collect();
    // SAFETY: `SHELLEXECUTEINFOW` is a plain C struct safe to zero-initialize.
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_FLAG_NO_UI;
    info.lpVerb = verb.as_ptr();
    info.lpFile = target.as_ptr();
    info.nShow = SW_SHOWNORMAL;
    // SAFETY: `info` has exact `cbSize` and valid NUL-terminated UTF-16 `verb` and `target`
    // buffers alive across the synchronous `ShellExecuteExW` call.
    unsafe { ShellExecuteExW(&raw mut info) != 0 }
}

#[cfg(target_os = "macos")]
fn launch(clean: &str) -> bool {
    use std::process::{Command, Stdio};
    Command::new("/usr/bin/open")
        .arg("--")
        .arg(clean)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

#[cfg(target_os = "linux")]
fn launch(clean: &str) -> bool {
    use std::process::{Command, Stdio};
    Command::new("xdg-open")
        .arg(clean)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux", target_arch = "wasm32")))]
fn launch(_clean: &str) -> bool {
    false
}
