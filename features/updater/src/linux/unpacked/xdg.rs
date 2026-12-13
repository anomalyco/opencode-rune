//! XDG desktop entry, hicolor icon registration, and atomic `~/.local/bin/<slug>` symlink
//! management for unpacked Linux user installs.

use std::fs::{self, Permissions};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;

use super::super::clone::LinuxCloner;
use super::super::detect::{PACKAGE, resolve_trusted_binary};
use super::super::dirfd::{self, VerifiedDir};
use super::{APP_NAME, ICON_SIZES, INSTALL_SEQ, WM_CLASS, read_install_receipt};

const MANAGED_MARKER: &str = "X-OpenCode-Managed=true";

/// Custom URL scheme for this build's `.desktop` `MimeType=x-scheme-handler/<scheme>;` entry
/// (matches `apps/desktop/scripts/package-linux.sh`).
pub fn url_scheme() -> String {
    if let Some(raw) = option_env!("OPENCODE_RUNE_URL_SCHEME")
        && !raw.is_empty()
    {
        return raw.to_ascii_lowercase();
    }
    match option_env!("OPENCODE_RUNE_BUILD_CHANNEL") {
        Some("stable") => "opencode".to_owned(),
        Some("beta") => "opencode-rune-beta".to_owned(),
        Some("local") => "opencode-rune-dev".to_owned(),
        _ => "opencode-rune".to_owned(),
    }
}

/// Resolves `<XDG_DATA_HOME>` (absolute env override, else `$HOME/.local/share`).
pub fn xdg_data_home() -> Option<PathBuf> {
    if let Some(raw) = std::env::var_os("XDG_DATA_HOME") {
        let p = PathBuf::from(raw);
        if p.is_absolute() {
            return Some(p);
        }
    }
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    home.is_absolute().then(|| home.join(".local/share"))
}

/// Default unpacked install prefix: `<XDG_DATA_HOME>/<slug>`.
pub fn default_prefix() -> Option<PathBuf> {
    xdg_data_home().map(|d| d.join(PACKAGE))
}

/// Default user CLI symlink directory: `$HOME/.local/bin`.
pub fn local_bin_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    home.is_absolute().then(|| home.join(".local/bin"))
}

pub(super) fn write_file_atomic(dir: &Path, name: &str, bytes: &[u8], mode: u32) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    let seq = INSTALL_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{name}.tmp-{}-{seq}", std::process::id()));
    if let Err(e) = fs::write(&tmp, bytes) {
        fs::remove_file(&tmp).ok();
        return Err(format!("could not write {}: {e}", tmp.display()));
    }
    if let Err(e) = fs::set_permissions(&tmp, Permissions::from_mode(mode)) {
        fs::remove_file(&tmp).ok();
        return Err(format!("could not chmod {}: {e}", tmp.display()));
    }
    if let Err(e) = fs::rename(&tmp, dir.join(name)) {
        fs::remove_file(&tmp).ok();
        return Err(format!("could not persist {name}: {e}"));
    }
    Ok(())
}

fn quote_desktop_exec(path: &Path) -> String {
    let s = path.to_string_lossy();
    let needs_quote = s.bytes().any(|b| {
        matches!(
            b,
            b' ' | b'\t' | b'\n' | b'"' | b'\'' | b'\\' | b'>' | b'<' | b'~' | b'|' | b'&'
                | b';' | b'$' | b'*' | b'?' | b'#' | b'(' | b')' | b'`'
        )
    });
    if !needs_quote {
        return s.into_owned();
    }
    let mut out = String::with_capacity(s.len() + 4);
    out.push('"');
    for ch in s.chars() {
        if matches!(ch, '"' | '`' | '$' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

pub(super) fn desktop_entry_content(prefix: &Path) -> String {
    let exe = prefix.join("bin").join(PACKAGE);
    let exec_quoted = quote_desktop_exec(&exe);
    let scheme = url_scheme();
    let prefix_str = prefix.to_string_lossy();
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name={APP_NAME}\n\
         Exec={exec_quoted} %U\n\
         Icon={PACKAGE}\n\
         StartupWMClass={WM_CLASS}\n\
         Categories=Development;\n\
         Terminal=false\n\
         MimeType=x-scheme-handler/{scheme};\n\
         {MANAGED_MARKER}\n\
         X-OpenCode-Prefix={prefix_str}\n"
    )
}

/// Installs/updates the user XDG `<wm_class>.desktop` entry and hicolor icons from `<prefix>`
/// into `<XDG_DATA_HOME>/applications/` and `<XDG_DATA_HOME>/icons/hicolor/`, then runs
/// `update-desktop-database` and `gtk-update-icon-cache` best-effort if present.
pub fn refresh_xdg_registration(prefix: &Path) -> Result<(), String> {
    let Some(data_home) = xdg_data_home() else {
        return Err("could not resolve XDG_DATA_HOME or HOME".into());
    };
    let apps_dir = data_home.join("applications");
    let desktop_name = format!("{WM_CLASS}.desktop");
    let content = desktop_entry_content(prefix);
    write_file_atomic(&apps_dir, &desktop_name, content.as_bytes(), 0o644)?;

    let cloner = LinuxCloner::new();
    let src_icons = prefix.join("share/icons/hicolor");
    let dst_icons = data_home.join("icons/hicolor");
    for &size in ICON_SIZES {
        let rel = format!("{size}x{size}/apps/{PACKAGE}.png");
        let src = src_icons.join(&rel);
        if !fs::symlink_metadata(&src).is_ok_and(|m| !m.file_type().is_symlink() && m.is_file()) {
            continue;
        }
        let dst = dst_icons.join(&rel);
        let Some(dst_parent) = dst.parent() else { continue };
        fs::create_dir_all(dst_parent).ok();
        let seq = INSTALL_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = dst_parent.join(format!(".{PACKAGE}.png.tmp-{}-{seq}", std::process::id()));
        if cloner.copy_path_or_reflink(&src, &tmp, Some(0o644)).is_ok()
            && fs::rename(&tmp, &dst).is_err()
        {
            fs::remove_file(&tmp).ok();
        }
    }

    update_desktop_caches(&data_home);
    Ok(())
}

/// Best-effort off-critical-path XDG refresh run by `--apply-update` strictly after `'R'` arrives
/// (or after install-on-quit swap) when `<prefix>/install.json` has `xdg_registered: true`.
pub fn refresh_xdg_if_registered(prefix: &Path) {
    if let Some(receipt) = read_install_receipt(prefix)
        && receipt.xdg_registered
        && let Err(e) = refresh_xdg_registration(prefix)
    {
        eprintln!("updater: best-effort XDG refresh failed: {e}");
    }
}

pub(super) fn remove_xdg_registration(prefix: &Path) {
    let Some(data_home) = xdg_data_home() else { return };
    let uid = dirfd::effective_uid();
    let desktop_path = data_home.join("applications").join(format!("{WM_CLASS}.desktop"));
    let Ok(meta) = fs::symlink_metadata(&desktop_path) else { return };
    if meta.file_type().is_symlink() || !meta.is_file() || (uid != 0 && meta.uid() != uid) {
        return;
    }
    let Ok(text) = fs::read_to_string(&desktop_path) else { return };
    if !text.lines().any(|l| l.trim() == MANAGED_MARKER) {
        return;
    }
    let expected_prefix = format!("X-OpenCode-Prefix={}", prefix.to_string_lossy());
    let has_prefix_key = text.lines().any(|l| l.trim().starts_with("X-OpenCode-Prefix="));
    if has_prefix_key && !text.lines().any(|l| l.trim() == expected_prefix) {
        return;
    }

    fs::remove_file(&desktop_path).ok();
    let dst_icons = data_home.join("icons/hicolor");
    for &size in ICON_SIZES {
        let icon = dst_icons.join(format!("{size}x{size}/apps/{PACKAGE}.png"));
        if fs::symlink_metadata(&icon)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file() && (uid == 0 || m.uid() == uid))
        {
            fs::remove_file(&icon).ok();
        }
    }
    update_desktop_caches(&data_home);
}

fn update_desktop_caches(data_home: &Path) {
    let apps = data_home.join("applications");
    if apps.is_dir()
        && let Some(bin) = resolve_trusted_binary("update-desktop-database")
    {
        Command::new(bin)
            .args(["-q"])
            .arg(&apps)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok();
    }
    let icons = data_home.join("icons/hicolor");
    if icons.is_dir()
        && let Some(bin) = resolve_trusted_binary("gtk-update-icon-cache")
            .or_else(|| resolve_trusted_binary("gtk4-update-icon-cache"))
    {
        Command::new(bin)
            .args(["-q", "-t", "-f"])
            .arg(&icons)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok();
    }
}

pub(super) fn install_local_bin_symlink(prefix: &Path) -> Result<(), String> {
    let Some(bin_dir) = local_bin_dir() else {
        return Ok(());
    };
    let uid = dirfd::effective_uid();
    fs::create_dir_all(&bin_dir)
        .map_err(|e| format!("could not create {}: {e}", bin_dir.display()))?;
    let bin_parent_id = dirfd::check_parent_dir(&bin_dir, uid)?;
    let _bin_vdir = VerifiedDir::open_pinned(&bin_dir, bin_parent_id, uid)?;

    let link_path = bin_dir.join(PACKAGE);
    if let Ok(meta) = fs::symlink_metadata(&link_path)
        && !meta.file_type().is_symlink()
    {
        return Err(format!(
            "refusing to overwrite non-symlink file at {}",
            link_path.display()
        ));
    }
    let target = prefix.join("bin").join(PACKAGE);
    let seq = INSTALL_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_link = bin_dir.join(format!(".{PACKAGE}.link-{}-{seq}", std::process::id()));
    fs::remove_file(&tmp_link).ok();
    symlink(&target, &tmp_link)
        .map_err(|e| format!("could not create symlink {}: {e}", tmp_link.display()))?;
    if let Err(e) = fs::rename(&tmp_link, &link_path) {
        fs::remove_file(&tmp_link).ok();
        return Err(format!("could not install symlink {}: {e}", link_path.display()));
    }
    Ok(())
}

pub(super) fn remove_local_bin_symlink(prefix: &Path) {
    let Some(bin_dir) = local_bin_dir() else { return };
    let link_path = bin_dir.join(PACKAGE);
    let Ok(meta) = fs::symlink_metadata(&link_path) else { return };
    if !meta.file_type().is_symlink() {
        return;
    }
    let expected = prefix.join("bin").join(PACKAGE);
    if fs::read_link(&link_path).ok().as_deref() == Some(expected.as_path()) {
        fs::remove_file(&link_path).ok();
    }
}