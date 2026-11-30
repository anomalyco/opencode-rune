//! Custom in-memory `DiffDocument`s created via `Diff:FromFiles` and `Diff:FromPatch`,
//! rendered natively inside `ui.diffView` using `opencode_code_view::DiffViewer` and reaped on
//! plugin reload or stop.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use mlua::{FromLua, Lua, Table, Value};
use opencode_kernel::Slot;
use opencode_plugin_spec as spec;
use rune::{El, Tx, col};
use rune_kit::diff::{DiffMode, FileDiff, FileStatus};
use rune_luau::{Data, NodeArgs};

use super::super::cx::{self, Dep, Request};
use super::super::services::{map, method, signal, with_app};
use super::super::vm::Vmx;
use super::{object, p};
use crate::App;
use crate::code_view::{DiffDocState, DiffViewer, ExpandMode};

#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct CustomDiffFile {
    path: String,
    before: Option<String>,
    after: Option<String>,
    status: Option<spec::CustomDiffFileStatus>,
}

static NEXT_CUSTOM_DIFF_ID: AtomicU64 = AtomicU64::new(1);
/// Cap active custom diff documents per plugin so a runaway script cannot leak unbounded memory.
const MAX_DOCS_PER_PLUGIN: usize = 64;

pub struct CustomDiffEntry {
    pub plugin: String,
    pub vm: u64,
    pub id: u64,
    pub diffs: DiffDocState,
    pub active_path: Option<String>,
    pub stamp: u64,
}

#[derive(Default)]
pub struct CustomDiffStore {
    pub entries: HashMap<u64, CustomDiffEntry>,
    /// Newly created entries waiting for `flush_pending` at the end of the VM turn.
    pub pending: RefCell<Vec<CustomDiffEntry>>,
    pub empty: DiffDocState,
}

/// Kernel-registered slot owning all plugin-created custom diff documents.
pub(crate) static CUSTOM_DIFFS: Slot<CustomDiffStore> = Slot::new();

/// Moves any custom diff documents created during a VM turn into `CUSTOM_DIFFS.entries`.
pub fn flush_pending(app: &mut App) {
    let drained = {
        let mut p = app.kernel.slots.untracked(&CUSTOM_DIFFS).pending.borrow_mut();
        if p.is_empty() {
            return;
        }
        std::mem::take(&mut *p)
    };
    let store = app.kernel.slots.get_mut(&CUSTOM_DIFFS);
    for entry in drained {
        let owned = store.entries.values().filter(|e| e.plugin == entry.plugin).count();
        if owned >= MAX_DOCS_PER_PLUGIN
            && let Some(oldest) = store
                .entries
                .values()
                .filter(|e| e.plugin == entry.plugin)
                .map(|e| e.id)
                .min()
        {
            store.entries.remove(&oldest);
        }
        store.entries.insert(entry.id, entry);
    }
}

/// Reaps custom diff documents owned by `plugin` whose VM id differs from `keep_vm`.
pub fn reap_plugin(app: &mut App, plugin: &str, keep_vm: Option<u64>) {
    app.kernel
        .slots
        .untracked(&CUSTOM_DIFFS)
        .pending
        .borrow_mut()
        .retain(|e| e.plugin != plugin || Some(e.vm) == keep_vm);
    let has_any = app
        .kernel
        .slots
        .untracked(&CUSTOM_DIFFS)
        .entries
        .values()
        .any(|e| e.plugin == plugin && Some(e.vm) != keep_vm);
    if has_any {
        app.kernel
            .slots
            .get_mut(&CUSTOM_DIFFS)
            .entries
            .retain(|_, e| e.plugin != plugin || Some(e.vm) == keep_vm);
    }
}

pub fn focus_path(app: &mut App, id: u64, path: &str) {
    flush_pending(app);
    if let Some(entry) = app.kernel.slots.get_mut(&CUSTOM_DIFFS).entries.get_mut(&id) {
        if let Some(idx) = entry.diffs.file_index(path) {
            entry.active_path = Some(path.to_owned());
            entry.diffs.show_only(Some(idx));
            entry.stamp += 1;
        }
    }
}

pub fn close_doc(app: &mut App, id: u64) {
    app.kernel
        .slots
        .untracked(&CUSTOM_DIFFS)
        .pending
        .borrow_mut()
        .retain(|e| e.id != id);
    if app.kernel.slots.untracked(&CUSTOM_DIFFS).entries.contains_key(&id) {
        app.kernel.slots.get_mut(&CUSTOM_DIFFS).entries.remove(&id);
    }
}

/// Dependency version for `Dep::CustomDiff(id)`.
pub fn version(app: &App, id: u64) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::hash::DefaultHasher::new();
    let store = app.kernel.slots.get(&CUSTOM_DIFFS);
    if let Some(e) = store.entries.get(&id) {
        (
            e.stamp,
            e.diffs.mode() == DiffMode::Split,
            e.diffs.expand_mode() == ExpandMode::Expand,
            e.diffs.only(),
            e.diffs.sticky(),
            e.active_path.as_deref(),
        )
            .hash(&mut h);
    } else if let Some(e) = store.pending.borrow().iter().find(|e| e.id == id) {
        (e.stamp, e.active_path.as_deref()).hash(&mut h);
    }
    h.finish()
}

/// Registers `Diff:FromFiles` and `Diff:FromPatch` on the `Diff` service table.
pub fn register(lua: &Lua, vmx: &Rc<Vmx>, t: &Table) -> mlua::Result<()> {
    let v_files = vmx.clone();
    method(lua, t, "FromFiles", move |lua, files_val: Value| {
        let items: Vec<CustomDiffFile> = Data::from_lua(files_val, lua)?
            .decode()
            .map_err(|e| mlua::Error::runtime(format!("Diff:FromFiles: {e}")))?;
        let file_diffs: Vec<FileDiff> = items.into_iter().map(file_diff_from_spec).collect();
        let id = create_custom_diff(&v_files, file_diffs)?;
        document(lua, &v_files, id)
    })?;
    let v_patch = vmx.clone();
    method(lua, t, "FromPatch", move |lua, patch: String| {
        let file_diffs = rune_kit::diff::parse(&patch);
        let id = create_custom_diff(&v_patch, file_diffs)?;
        document(lua, &v_patch, id)
    })
}

fn file_diff_from_spec(item: CustomDiffFile) -> FileDiff {
    let before = item.before.as_deref().unwrap_or("");
    let after = item.after.as_deref().unwrap_or("");
    let status = item.status.unwrap_or_else(|| match (item.before.is_some(), item.after.is_some()) {
        (false, true) => spec::CustomDiffFileStatus::Added,
        (true, false) => spec::CustomDiffFileStatus::Deleted,
        _ => spec::CustomDiffFileStatus::Modified,
    });
    match status {
        spec::CustomDiffFileStatus::Added => FileDiff::between(None, Some(item.path), "", after),
        spec::CustomDiffFileStatus::Deleted => FileDiff::between(Some(item.path), None, before, ""),
        spec::CustomDiffFileStatus::Renamed => {
            let mut f = FileDiff::between(Some(item.path.clone()), Some(item.path), before, after);
            f.status = FileStatus::Renamed;
            f
        }
        spec::CustomDiffFileStatus::Modified => FileDiff::between(Some(item.path.clone()), Some(item.path), before, after),
    }
}

fn create_custom_diff(vmx: &Rc<Vmx>, file_diffs: Vec<FileDiff>) -> mlua::Result<u64> {
    let id = NEXT_CUSTOM_DIFF_ID.fetch_add(1, Ordering::Relaxed);
    let plugin = vmx.half.id.to_string();
    let vm = vmx.vm.get();
    with_app("Diff:FromFiles", |app| {
        let mode = app.kernel.slots.get(&crate::review::REVIEW).diff_mode;
        let active_path = file_diffs.first().map(|f| f.path().to_owned());
        let mut diffs = DiffDocState::new(file_diffs);
        diffs.set_mode(mode);
        let entry = CustomDiffEntry { plugin, vm, id, diffs, active_path, stamp: 1 };
        app.kernel.slots.untracked(&CUSTOM_DIFFS).pending.borrow_mut().push(entry);
        cx::ask(&vmx.half.id, Request::CustomDiffFlush);
        Ok(())
    })?;
    Ok(id)
}

fn with_entry<R>(app: &App, id: u64, f: impl FnOnce(&CustomDiffEntry) -> R) -> Option<R> {
    let store = app.kernel.slots.get(&CUSTOM_DIFFS);
    if let Some(e) = store.entries.get(&id) {
        return Some(f(e));
    }
    store.pending.borrow().iter().find(|e| e.id == id).map(f)
}

fn file_status_str(status: FileStatus) -> &'static str {
    match status {
        FileStatus::Added => "added",
        FileStatus::Deleted => "deleted",
        FileStatus::Renamed => "renamed",
        _ => "modified",
    }
}

fn document(lua: &Lua, vmx: &Rc<Vmx>, id: u64) -> mlua::Result<Table> {
    let m = lua.create_table()?;
    let plugin = vmx.half.id.clone();
    method(lua, &m, "Totals", move |lua, ()| {
        cx::read(Dep::CustomDiff(id));
        let (files, added, removed) = with_app("DiffDocument:Totals", |app| {
            Ok(with_entry(app, id, |e| {
                let mut a = 0usize;
                let mut d = 0usize;
                for f in e.diffs.files() {
                    a = a.saturating_add(f.additions());
                    d = d.saturating_add(f.deletions());
                }
                (e.diffs.files().len(), a, d)
            })
            .unwrap_or((0, 0, 0)))
        })?;
        super::diff::lua_data(
            lua,
            map([
                ("files", Data::Integer(files as i64)),
                ("added", Data::Integer(added as i64)),
                ("removed", Data::Integer(removed as i64)),
            ]),
        )
    })?;
    method(lua, &m, "Files", move |lua, ()| {
        cx::read(Dep::CustomDiff(id));
        let list = with_app("DiffDocument:Files", |app| {
            Ok(with_entry(app, id, |e| {
                e.diffs
                    .files()
                    .iter()
                    .map(|f| {
                        map([
                            ("path", Data::String(f.path().to_owned())),
                            ("status", Data::String(file_status_str(f.status).into())),
                            ("added", Data::Integer(f.additions() as i64)),
                            ("removed", Data::Integer(f.deletions() as i64)),
                        ])
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default())
        })?;
        super::diff::lua_data(lua, Data::List(list))
    })?;
    method(lua, &m, "Source", |_, ()| Ok("git"))?;
    method(lua, &m, "Sources", |lua, ()| lua.create_table())?;
    method(lua, &m, "Status", |_, ()| Ok("ready"))?;
    method(lua, &m, "Error", |_, ()| Ok(Value::Nil))?;
    method(lua, &m, "Loading", |_, ()| Ok(false))?;
    method(lua, &m, "Version", move |_, ()| {
        cx::read(Dep::CustomDiff(id));
        with_app("DiffDocument:Version", |app| Ok(with_entry(app, id, |e| e.stamp).unwrap_or(0) as f64))
    })?;
    method(lua, &m, "Active", move |_, ()| {
        cx::read(Dep::CustomDiff(id));
        with_app("DiffDocument:Active", |app| Ok(with_entry(app, id, |e| e.active_path.clone()).flatten()))
    })?;
    let p_foc = plugin.clone();
    method(lua, &m, "Focus", move |_, path: String| {
        cx::ask(&p_foc, Request::CustomDiffFocus { id, path });
        Ok(())
    })?;
    method(lua, &m, "SetSource", |_, (_source, _message): (String, Option<String>)| Ok(()))?;
    method(lua, &m, "Retry", |_, ()| Ok(()))?;
    method(lua, &m, "Tree", move |lua, ()| {
        object(
            lua,
            "FileTreeModel",
            &[
                ("kind", Value::String(lua.create_string("diff")?)),
                ("sessionId", Value::String(lua.create_string("")?)),
            ],
            super::tree::methods(lua)?,
        )
    })?;
    let p_close = plugin;
    method(lua, &m, "Close", move |_, ()| {
        cx::ask(&p_close, Request::CustomDiffClose(id));
        Ok(())
    })?;
    m.raw_set("Changed", signal(lua, vmx, &format!("Diff.custom.{id}.Changed"))?)?;
    object(lua, "DiffDocument", &[("customDiffId", Value::Integer(id as i64))], m)
}

/// Renders a custom in-memory `DiffDocument` inside `ui.diffView`.
pub fn view(app: &App, a: &mut NodeArgs, id: u64) -> Result<El, String> {
    cx::read(Dep::CustomDiff(id));
    let pal = p(a);
    let mode = if a.string("mode") == Some("unified") { DiffMode::Unified } else { DiffMode::Split };
    let expand = if a.flag("expand") { ExpandMode::Expand } else { ExpandMode::Collapse };
    let file = a.string("file").map(str::to_owned);
    let store = app.kernel.slots.get(&CUSTOM_DIFFS);
    let in_pending = !store.entries.contains_key(&id) && store.pending.borrow().iter().any(|e| e.id == id);
    let needs_sync = in_pending
        || store.entries.get(&id).is_some_and(|e| {
            let shown = e.diffs.only().and_then(|f| e.diffs.files().get(f)).map(|f| f.path().to_owned());
            let want_file = file.as_ref().filter(|f| e.diffs.file_index(f).is_some());
            e.diffs.mode() != mode
                || e.diffs.expand_mode() != expand
                || (want_file.is_some() && want_file.cloned() != shown)
                || (file.is_none() && e.diffs.only().is_some())
        });
    if needs_sync {
        app.later(Box::new(move |s: &mut App, tx: &mut Tx| {
            tx.instant();
            flush_pending(s);
            if let Some(e) = s.kernel.slots.get_mut(&CUSTOM_DIFFS).entries.get_mut(&id) {
                e.diffs.set_mode(mode);
                e.diffs.set_expand_mode(expand);
                match file.as_deref() {
                    Some(path) => {
                        if let Some(idx) = e.diffs.file_index(path) {
                            e.diffs.show_only(Some(idx));
                            e.active_path = Some(path.to_owned());
                        }
                    }
                    None => {
                        e.diffs.show_only(None);
                    }
                }
                e.stamp += 1;
            }
        }));
    }
    let viewer = DiffViewer::new(
        format!("custom-diff-{id}"),
        move |s: &App| {
            let st = s.kernel.slots.get(&CUSTOM_DIFFS);
            st.entries.get(&id).map_or(&st.empty, |e| &e.diffs)
        },
        move |s: &mut App| {
            let st = s.kernel.slots.get_mut(&CUSTOM_DIFFS);
            match st.entries.get_mut(&id) {
                Some(e) => &mut e.diffs,
                None => &mut st.empty,
            }
        },
    )
    .build(app, &pal);
    Ok(col().w_full().grow(1.0).min_h(0.0).child(viewer))
}
