//! App-independent workspace-confined filesystem watcher (`Workspace:WatchPath`) with an
//! explicit lifecycle state machine, bounded change queue, and automatic teardown on reload/stop.

#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use mlua::{Function, Lua, Table, Value};
use rune_luau::Data;

use crate::luau::method;

/// Bounded queued path notifications per plugin half.
#[cfg(not(target_arch = "wasm32"))]
const MAX_PENDING: usize = 512;

/// Explicit lifecycle phase of a plugin filesystem watch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchPhase {
    Watching,
    Closed,
}

/// Inputs driving [`step`].
#[derive(Debug)]
pub enum WatchEvent {
    FsChanged(String),
    CloseRequested,
}

/// Effects emitted by [`step`].
#[derive(Debug, PartialEq, Eq)]
pub enum WatchEffect {
    EmitChanged(String),
    StopWatcher,
}

/// Pure transition function for a filesystem watch handle.
pub fn step(phase: &mut WatchPhase, event: WatchEvent) -> Option<WatchEffect> {
    match (*phase, event) {
        (WatchPhase::Watching, WatchEvent::FsChanged(rel)) => Some(WatchEffect::EmitChanged(rel)),
        (WatchPhase::Watching, WatchEvent::CloseRequested) => {
            *phase = WatchPhase::Closed;
            Some(WatchEffect::StopWatcher)
        }
        (WatchPhase::Closed, _) => None,
    }
}

/// Resolves `raw` inside `root` strictly, rejecting empty roots, NUL bytes, traversal outside
/// `root`, and symlink escapes. Returns `(canonical_root, confined_target)`.
///
/// Works both for existing paths (files, directories, symlinks) and not-yet-existing paths whose
/// deepest existing ancestor lies inside `canonical_root`.
#[cfg(not(target_arch = "wasm32"))]
pub fn confine_path(root: &str, raw: &str) -> Result<(PathBuf, PathBuf), String> {
    if root.trim().is_empty() {
        return Err("no active workspace directory".into());
    }
    if raw.contains('\0') {
        return Err("path contains a NUL byte".into());
    }
    let canon_root = std::fs::canonicalize(root).map_err(|e| format!("workspace root unavailable: {e}"))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." {
        return Ok((canon_root.clone(), canon_root));
    }
    let input = Path::new(trimmed);
    let candidate = if input.is_absolute() {
        input.to_path_buf()
    } else {
        canon_root.join(input)
    };
    let normalized = normalize_lexical(&candidate)?;
    if let Ok(canon_target) = std::fs::canonicalize(&normalized) {
        if !canon_target.starts_with(&canon_root) {
            return Err("path escapes the active workspace".into());
        }
        return Ok((canon_root, canon_target));
    }
    // Walk up to the deepest existing entry (stopping at dangling symlinks too via
    // `symlink_metadata`) so neither not-yet-created paths nor dangling symlinks can escape.
    let mut existing = normalized.as_path();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while std::fs::symlink_metadata(existing).is_err() {
        let Some(name) = existing.file_name() else {
            return Err("path escapes the active workspace".into());
        };
        tail.push(name.to_os_string());
        let Some(parent) = existing.parent() else {
            return Err("path escapes the active workspace".into());
        };
        existing = parent;
    }
    let canon_anc = std::fs::canonicalize(existing).map_err(|e| format!("cannot resolve path ancestor: {e}"))?;
    if !canon_anc.starts_with(&canon_root) {
        return Err("path escapes the active workspace".into());
    }
    let mut confined = canon_anc;
    for part in tail.into_iter().rev() {
        confined.push(part);
    }
    if !confined.starts_with(&canon_root) {
        return Err("path escapes the active workspace".into());
    }
    Ok((canon_root, confined))
}

/// Converts a canonical path inside `canon_root` to a workspace-relative `/`-separated string.
pub fn relative_slash(canon_root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(canon_root).ok()?;
    let parts: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    Some(parts.join("/"))
}

#[cfg(not(target_arch = "wasm32"))]
fn normalize_lexical(path: &Path) -> Result<PathBuf, String> {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return Err("path escapes the active workspace".into());
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    Ok(out)
}

struct WatchEntry {
    vm: u64,
    phase: Arc<Mutex<WatchPhase>>,
    changed: Value,
    #[cfg(not(target_arch = "wasm32"))]
    watcher: Arc<Mutex<Option<notify::RecommendedWatcher>>>,
}

impl WatchEntry {
    fn close(&self) {
        let effect = match self.phase.lock() {
            Ok(mut p) => step(&mut p, WatchEvent::CloseRequested),
            Err(_) => None,
        };
        if effect == Some(WatchEffect::StopWatcher) {
            #[cfg(not(target_arch = "wasm32"))]
            if let Ok(mut w) = self.watcher.lock() {
                w.take();
            }
        }
    }
}

/// All active `Workspace:WatchPath` handles owned by one plugin half.
#[derive(Default)]
pub struct Watchers {
    entries: RefCell<HashMap<u64, WatchEntry>>,
    inbox: Arc<Mutex<VecDeque<(u64, String)>>>,
}

impl Drop for Watchers {
    fn drop(&mut self) {
        self.reap(None);
    }
}

impl Watchers {
    /// Whether this half has any active file watchers.
    pub fn is_busy(&self) -> bool {
        !self.entries.borrow().is_empty()
    }

    /// Drains queued path change notifications for `vm` as `(signal, args)` pairs, coalescing
    /// duplicate paths per watcher.
    pub fn drain(&self, vm: u64) -> Vec<(Value, Data)> {
        let events: Vec<(u64, String)> = match self.inbox.lock() {
            Ok(mut q) if !q.is_empty() => q.drain(..).collect(),
            _ => return Vec::new(),
        };
        let entries = self.entries.borrow();
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for (id, rel) in events {
            if !seen.insert((id, rel.clone())) {
                continue;
            }
            let Some(entry) = entries.get(&id).filter(|e| e.vm == vm) else { continue };
            let open = entry.phase.lock().is_ok_and(|p| *p == WatchPhase::Watching);
            if open {
                out.push((entry.changed.clone(), Data::List(vec![Data::String(rel)])));
            }
        }
        out
    }

    /// Closes and drops every watcher whose VM is not `keep_vm`.
    pub fn reap(&self, keep_vm: Option<u64>) {
        self.entries.borrow_mut().retain(|_, entry| {
            let keep = Some(entry.vm) == keep_vm;
            if !keep {
                entry.close();
            }
            keep
        });
    }

    /// Opens a confined watcher on `raw_path` inside `workspace_root` and returns a Luau `WatchHandle`.
    pub fn watch(
        self: &Rc<Self>,
        lua: &Lua,
        vm: u64,
        script_signal: &Function,
        waker: Option<rune::Waker>,
        workspace_root: &str,
        raw_path: &str,
    ) -> mlua::Result<Table> {
        let id = NEXT_WATCH.fetch_add(1, Ordering::Relaxed);
        let phase = Arc::new(Mutex::new(WatchPhase::Watching));
        let changed: Value = script_signal.call(())?;

        #[cfg(not(target_arch = "wasm32"))]
        let watcher_slot = {
            let (canon_root, target) = confine_path(workspace_root, raw_path)
                .map_err(|e| mlua::Error::runtime(format!("Workspace:WatchPath: {e}")))?;
            let is_dir = target.is_dir();
            // Watching a file's parent directory catches atomic temp+rename writes (e.g. `.git/HEAD`).
            let (watch_dir, mode, target_file) = if is_dir {
                (target.clone(), notify::RecursiveMode::Recursive, None)
            } else {
                let parent = target
                    .parent()
                    .filter(|p| p.starts_with(&canon_root))
                    .ok_or_else(|| mlua::Error::runtime("Workspace:WatchPath: parent escapes workspace"))?
                    .to_path_buf();
                (parent, notify::RecursiveMode::NonRecursive, Some(target))
            };
            let phase_cb = phase.clone();
            let inbox = self.inbox.clone();
            let root_cb = canon_root.clone();
            let mut rec = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                let Ok(ev) = res else { return };
                if matches!(ev.kind, notify::EventKind::Access(_)) {
                    return;
                }
                let mut pushed = false;
                for p in ev.paths {
                    let resolved = std::fs::canonicalize(&p).unwrap_or(p);
                    if !resolved.starts_with(&root_cb) {
                        continue;
                    }
                    if let Some(ref only_file) = target_file
                        && &resolved != only_file
                    {
                        continue;
                    }
                    let Some(rel) = relative_slash(&root_cb, &resolved) else { continue };
                    let effect = match phase_cb.lock() {
                        Ok(mut ph) => step(&mut ph, WatchEvent::FsChanged(rel)),
                        Err(_) => None,
                    };
                    if let Some(WatchEffect::EmitChanged(rel)) = effect
                        && let Ok(mut q) = inbox.lock()
                        && q.len() < MAX_PENDING
                    {
                        q.push_back((id, rel));
                        pushed = true;
                    }
                }
                if pushed && let Some(w) = &waker {
                    w();
                }
            })
            .map_err(|e| mlua::Error::runtime(format!("Workspace:WatchPath: {e}")))?;
            use notify::Watcher as _;
            rec.watch(&watch_dir, mode)
                .map_err(|e| mlua::Error::runtime(format!("Workspace:WatchPath: {e}")))?;
            Arc::new(Mutex::new(Some(rec)))
        };

        #[cfg(target_arch = "wasm32")]
        let _ = (workspace_root, raw_path, waker);

        self.entries.borrow_mut().insert(
            id,
            WatchEntry {
                vm,
                phase,
                changed: changed.clone(),
                #[cfg(not(target_arch = "wasm32"))]
                watcher: watcher_slot,
            },
        );

        let h = lua.create_table()?;
        h.raw_set("Changed", changed)?;
        let owner = Rc::downgrade(self);
        method(lua, &h, "Close", move |_, ()| {
            if let Some(w) = owner.upgrade()
                && let Some(entry) = w.entries.borrow_mut().remove(&id)
            {
                entry.close();
            }
            Ok(())
        })?;
        Ok(h)
    }
}

static NEXT_WATCH: AtomicU64 = AtomicU64::new(1);
