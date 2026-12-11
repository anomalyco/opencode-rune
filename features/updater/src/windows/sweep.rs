//! Windows updater sibling cleanup and interrupted-swap recovery: sweeps superseded `.ready-*`
//! bundles, dead `.staging-*` / `.old-*` folders, legacy `.staged`, and exited helper/download
//! leftovers beside the install root.

use std::path::{Path, PathBuf};

use super::{EXE, bundle, dir_name, log, parse_pid_prefix, receipt};

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let len = prefix.len();
    s.is_char_boundary(len)
        .then(|| s[..len].eq_ignore_ascii_case(prefix).then_some(&s[len..]))
        .flatten()
}

fn parse_comparable_version(v: &str) -> Option<([u32; 3], Option<(&str, u64)>)> {
    let v = v.trim().strip_prefix('v').unwrap_or(v.trim());
    let (core, pre) = match v.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (v, None),
    };
    let mut parts = core.split('.').map(|p| p.parse::<u32>().ok());
    let nums = [parts.next()??, parts.next()??, parts.next()??];
    if parts.next().is_some() {
        return None;
    }
    let pre = match pre {
        None => None,
        Some(rest) => {
            let (tag, num) = rest.rsplit_once(['-', '.'])?;
            if tag.is_empty() { return None; }
            Some((tag, num.parse::<u64>().ok()?))
        }
    };
    Some((nums, pre))
}

/// True when a previously staged receipt's version is already matched or superseded by `current`.
fn is_superseded_version(staged: &str, current: &str) -> bool {
    if staged == current {
        return true;
    }
    let (Some((s_core, s_pre)), Some((c_core, c_pre))) = (parse_comparable_version(staged), parse_comparable_version(current)) else {
        return false;
    };
    match (s_pre, c_pre) {
        (None, None) => s_core <= c_core,
        (Some((st, sn)), Some((ct, cn))) if st.eq_ignore_ascii_case(ct) => (s_core, sn) <= (c_core, cn),
        _ => false,
    }
}

/// Clears what an earlier update or superseded stage left: previous version folders, unfinished
/// unpacks and downloads, helper links/copies, legacy `.staged`, and superseded `.ready-*` bundles.
pub(super) fn sweep(root: &Path, updates: &Path, running_version: &str, active_staged: Option<&Path>) {
    let mut root_intact = root.join(EXE).is_file();
    if !root_intact && repair_interrupted(root) {
        root_intact = root.join(EXE).is_file();
    }
    let self_pid = std::process::id();
    let mut helper_running = false;
    if let Ok(entries) = std::fs::read_dir(updates) {
        for e in entries.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.strip_prefix("download-").and_then(parse_pid_prefix).is_some_and(|pid| pid != self_pid && bundle::process_gone(pid)) {
                net_trust::sidecar::remove_dir_tree(&e.path());
            } else if let Some(rest) = n.strip_prefix("opencode-update-helper-") {
                let waiting = rest.strip_suffix(".exe").and_then(|pid| pid.parse::<u32>().ok()).is_some_and(|pid| pid != self_pid && !bundle::process_gone(pid));
                if waiting || std::fs::remove_file(e.path()).is_err() {
                    helper_running = true;
                }
            }
        }
    }
    let name = dir_name(root);
    let keep_ready = active_staged
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .or_else(|| {
            let st = receipt::staged()?;
            let path = st.staged_path(root);
            if !bundle::matches_id(&path, &st.bundle) || is_superseded_version(&st.version, running_version) {
                receipt::clear_stage();
                return None;
            }
            path.file_name().map(|n| n.to_string_lossy().into_owned())
        });
    if let Some(parent) = root.parent()
        && let Ok(entries) = std::fs::read_dir(parent)
    {
        let (old_prefix, staging_prefix, ready_prefix, legacy_staged) = (
            format!(".{name}.old-"),
            format!(".{name}.staging-"),
            format!(".{name}.ready-"),
            format!(".{name}.staged"),
        );
        let entries: Vec<(String, PathBuf)> = entries.flatten().map(|e| (e.file_name().to_string_lossy().into_owned(), e.path())).collect();
        let swap_in_progress = entries
            .iter()
            .any(|(n, _)| strip_prefix_ci(n, &old_prefix).and_then(|pid| pid.parse::<u32>().ok()).is_some_and(|pid| !bundle::process_gone(pid)));
        for (n, path) in &entries {
            if root_intact && strip_prefix_ci(n, &old_prefix).and_then(|p| p.parse::<u32>().ok()).is_some_and(bundle::process_gone)
                || strip_prefix_ci(n, &staging_prefix).and_then(parse_pid_prefix).is_some_and(|pid| pid != self_pid && bundle::process_gone(pid))
            {
                bundle::retire_retrying(path).ok();
            } else if root_intact && !swap_in_progress && !helper_running && n.eq_ignore_ascii_case(&legacy_staged) {
                bundle::retire_retrying(path).ok();
            } else if root_intact
                && !swap_in_progress
                && !helper_running
                && let Some(rest) = strip_prefix_ci(n, &ready_prefix)
                && keep_ready.as_deref().is_none_or(|k| !k.eq_ignore_ascii_case(n))
            {
                // Keep only stages owned by another still-living process; any earlier stage from
                // this process or an exited process is superseded once a newer target is active.
                let other_live_owner = rest.split_once('-').and_then(|(_, tail)| parse_pid_prefix(tail))
                    .is_some_and(|pid| pid != self_pid && !bundle::process_gone(pid));
                if !other_live_owner {
                    bundle::retire_retrying(path).ok();
                }
            }
        }
    }
}

/// Post-swap helper cleanup: retires superseded `.ready-*`, dead `.staging-*`/`.old-*`, and
/// legacy `.staged` siblings once the new version is live at `root`, preserving any stage owned
/// by another live process.
pub(crate) fn sweep_post_apply(root: &Path) -> usize {
    if !root.join(EXE).is_file() {
        return 0;
    }
    let Some(parent) = root.parent() else { return 0 };
    let Ok(entries) = std::fs::read_dir(parent) else { return 0 };
    let name = dir_name(root);
    let self_pid = std::process::id();
    let (old_prefix, staging_prefix, ready_prefix, legacy_staged) = (
        format!(".{name}.old-"),
        format!(".{name}.staging-"),
        format!(".{name}.ready-"),
        format!(".{name}.staged"),
    );
    let mut swept = 0usize;
    for e in entries.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        let path = e.path();
        let retire_it = if let Some(rest) = strip_prefix_ci(&n, &ready_prefix) {
            rest.split_once('-').and_then(|(_, tail)| parse_pid_prefix(tail)).is_none_or(bundle::process_gone)
        } else if let Some(pid) = strip_prefix_ci(&n, &staging_prefix).and_then(parse_pid_prefix) {
            bundle::process_gone(pid)
        } else if let Some(pid) = strip_prefix_ci(&n, &old_prefix).and_then(|p| p.parse::<u32>().ok()) {
            pid != self_pid && bundle::process_gone(pid)
        } else {
            n.eq_ignore_ascii_case(&legacy_staged)
        };
        if retire_it && bundle::retire_retrying(&path).is_ok() {
            swept += 1;
        }
    }
    swept
}

/// If a non-transacted helper was killed in the window after moving `root` to `.old-<pid>` and
/// before placing the verified stage, restore `root` from the verified stage (or `.old-<pid>`)
/// once that helper PID is gone, before any `.old-*` retirement can run.
pub(super) fn repair_interrupted(root: &Path) -> bool {
    if root.exists() {
        return false;
    }
    let Some(parent) = root.parent() else { return false };
    let name = dir_name(root);
    let Ok(entries) = std::fs::read_dir(parent) else { return false };
    let old_prefix = format!(".{name}.old-");
    let mut dead_old: Option<PathBuf> = None;
    for e in entries.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        if let Some(pid) = strip_prefix_ci(&n, &old_prefix).and_then(|p| p.parse::<u32>().ok())
            && bundle::process_gone(pid)
        {
            let path = e.path();
            if path.join(EXE).is_file() {
                dead_old = Some(path);
                break;
            }
        }
    }
    let Some(old) = dead_old else { return false };
    if let Some(st) = receipt::staged() {
        let staged_dir = st.staged_path(root);
        if bundle::matches_id(&staged_dir, &st.bundle) && std::fs::rename(&staged_dir, root).is_ok() {
            log(&format!("updater: completed interrupted swap of {} into {}", st.version, root.display()));
            return true;
        }
    }
    if std::fs::rename(&old, root).is_ok() {
        log(&format!("updater: restored {} from {}", root.display(), old.display()));
        return true;
    }
    false
}
