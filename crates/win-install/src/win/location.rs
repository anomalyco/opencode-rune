//! Select and validate the directories a per-user setup may replace.

use std::io;
use std::os::windows::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf, Prefix};
use std::time::Duration;

use super::{default_root, electron, folders, installed_root, process, scheme::same_path};
use crate::{EXE, Product, STABLE_ID};

/// The destination plus the old stable executable, captured before the swap removes it.
#[derive(Clone)]
pub struct InstallLocation {
    root: PathBuf,
    electron: Option<PathBuf>,
}

impl InstallLocation {
    /// `None` means Electron launched a queued update after the user uninstalled the app.
    pub fn resolve(p: &Product, dir: Option<&Path>, updated: bool) -> Result<Option<Self>, String> {
        let stable = p.id() == STABLE_ID;
        let default = default_root(p);
        let registered = (stable || updated)
            .then(|| installed_root(p))
            .flatten()
            .filter(|root| root.is_absolute() && root.join(EXE).is_file());
        let electron = if stable {
            electron::find_electron_root(default.as_deref(), dir)
        } else {
            None
        };
        let existing = registered.as_deref().or(electron.as_deref());
        let target = if updated {
            dir.or(existing)
                .or_else(|| default.as_deref().filter(|root| root.join(EXE).is_file()))
        } else {
            dir.or(existing).or(default.as_deref())
        };
        let Some(target) = target else {
            return if updated { Ok(None) } else { Err("no folder to install in".into()) };
        };
        let mut root = checked_path(target)?;
        if !stable {
            if root.ancestors().any(electron::is_shared) {
                return Err("Cannot install into the shared Electron directory.".into());
            }
            return Ok(Some(Self {
                root: target.to_owned(),
                electron: None,
            }));
        }
        if electron::is_shared(&root) {
            root = checked_path(default.as_deref().ok_or("no per-user programs folder")?)?;
        }
        let electron = electron.as_deref().map(checked_path).transpose()?;
        if root.ancestors().any(electron::is_shared)
            || electron
                .as_deref()
                .is_some_and(|old| !same_path(old, &root) && (inside(old, &root) || inside(&root, old)))
        {
            return Err("The destination overlaps another OpenCode install.".into());
        }
        // The swap retires the whole old directory. An explicit /D= must not retire an
        // unrelated application's files (including a directory containing multiple channels).
        if root.try_exists().map_err(|e| format!("{}: {e}", root.display()))?
            && !root.join(EXE).is_file()
            && !root.join(electron::EXE).is_file()
            && std::fs::read_dir(&root)
                .map_err(|e| format!("{}: {e}", root.display()))?
                .next()
                .is_some()
        {
            return Err(format!("{} is not an empty folder or an OpenCode install.", root.display()));
        }
        Ok(Some(Self { root, electron }))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn old_exe(&self) -> Option<PathBuf> {
        self.electron
            .as_ref()
            .filter(|old| !same_path(old, &self.root))
            .map(|old| old.join(electron::EXE))
    }

    pub fn running(&self) -> bool {
        !process::running_for_install(&self.root, self.old_exe().as_deref()).is_empty()
    }

    pub fn close_running(&self, grace: Duration, send_wm_close: bool) -> bool {
        process::close_for_install(&self.root, self.old_exe().as_deref(), grace, send_wm_close)
    }

    /// Called only after the setup wrote the receipt and Windows registration.
    pub fn finish(&self, p: &Product, desktop_written: bool, log: &dyn Fn(&str)) -> Result<(), String> {
        if p.id() == STABLE_ID {
            electron::finish(p, &self.root, self.electron.as_deref(), desktop_written, log)?;
        }
        Ok(())
    }
}

fn inside(path: &Path, base: &Path) -> bool {
    path.ancestors().any(|parent| same_path(parent, base))
}

/// Expand existing junctions and short names, including when setup must create the last few
/// directories. Keep ordinary DOS/UNC paths for process image matching, shortcuts and registry.
fn physical(path: &Path) -> io::Result<PathBuf> {
    for base in path.ancestors() {
        match std::fs::symlink_metadata(base) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
            Ok(_) => {}
        }
        let full = base.canonicalize()?;
        let text = full.to_str().ok_or_else(|| io::Error::other("invalid Unicode in install path"))?;
        let mut plain = match text.strip_prefix(r"\\?\UNC\") {
            Some(unc) => PathBuf::from(format!(r"\\{unc}")),
            None => PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(text)),
        };
        if path != base {
            plain.push(path.strip_prefix(base).map_err(io::Error::other)?);
        }
        return Ok(plain);
    }
    Err(io::Error::other("no existing volume for install folder"))
}

/// Never swap, stage into or remove a folder that contains, or is within, Electron's profile.
/// Compare both the selected spelling and its physical location (a junction or 8.3 alias).
pub(super) fn checked_path(path: &Path) -> Result<PathBuf, String> {
    let bad = || format!("Unsafe install folder: {}", path.display());
    if path.as_os_str().is_empty() {
        return Err(bad());
    }
    let path = std::path::absolute(path).map_err(|_| bad())?;
    if path.file_name().is_none()
        || path.components().any(|c| match c {
            Component::Normal(name) => {
                let name = name.to_string_lossy();
                name.ends_with(['.', ' ']) || name.contains(':')
            }
            Component::Prefix(prefix) => !matches!(
                prefix.kind(),
                Prefix::Disk(_) | Prefix::UNC(_, _) | Prefix::VerbatimDisk(_) | Prefix::VerbatimUNC(_, _)
            ),
            Component::ParentDir => true,
            _ => false,
        })
    {
        return Err(bad());
    }
    if std::fs::symlink_metadata(&path)
        .is_ok_and(|m| m.file_attributes() & windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT.0 != 0)
    {
        return Err(bad());
    }
    let resolved = physical(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !resolved.is_absolute() || resolved.file_name().is_none() {
        return Err(bad());
    }
    // Known folders also cover redirected profiles. Check the environment spelling when it
    // differs; neither source may override the protection provided by the other.
    for (known, var) in [
        (folders::profile(), "USERPROFILE"),
        (folders::local_app_data(), "LOCALAPPDATA"),
        (folders::roaming_app_data(), "APPDATA"),
    ] {
        let env = std::env::var_os(var).map(PathBuf::from).filter(|p| p.is_absolute());
        if known.is_none() && env.is_none() {
            return Err(format!("cannot locate {var} to validate the install folder"));
        }
        for base in known.iter().chain(env.iter().filter(|base| known.as_ref() != Some(*base))) {
            let protected = if var == "APPDATA" { base.join(STABLE_ID) } else { base.clone() };
            let actual = physical(&protected).map_err(|e| format!("cannot verify {}: {e}", protected.display()))?;
            if inside(&protected, &path)
                || inside(&actual, &resolved)
                || (var == "APPDATA" && (inside(&path, &protected) || inside(&resolved, &actual)))
            {
                return Err(bad());
            }
        }
    }
    if folders::protected_folders()
        .iter()
        .any(|p| inside(p, &path) || inside(p, &resolved))
    {
        return Err(bad());
    }
    Ok(resolved)
}
