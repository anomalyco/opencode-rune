//! Review panel data model: server & fixture diff loading, off-main-thread patch parsing,
//! depth-first directory-first path sorting (`review/kinds.ts`), and file filtering.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use opencode_kit::client::Server;
use opencode_kit::wire_error::{WireError, WireKind};
use rune_kit::diff::{DiffMode, FileDiff, FileStatus, parse, parse_folded};
use rune_kit::{FileNode, FileTree, TreeModel};
use serde_json::Value;

/// Path normalization and review file filtering, owned by `opencode-search`.
pub use opencode_search::file_rank::{filter_review_files, normalize_path};
/// Percent-encoding helpers (`encode_uri_component` / `encode_fs_path`), owned by `opencode-search`.
pub use opencode_search::query::{encode_fs_path, percent_encode as encode_uri_component};

use crate::{DiffDocState, ExpandMode, PreparedDiffDoc};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ChangeMode {
    #[default]
    Git,
    Branch,
    Turn,
}

impl ChangeMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Git => opencode_i18n::t!("ui.sessionReview.title.git"),
            Self::Branch => opencode_i18n::t!("ui.sessionReview.title.branch"),
            Self::Turn => opencode_i18n::t!("ui.sessionReview.title.lastTurn"),
        }
    }

    pub fn empty_label(self) -> &'static str {
        match self {
            Self::Git => opencode_i18n::t!("plugin.review.empty.git"),
            Self::Branch => opencode_i18n::t!("plugin.review.empty.branch"),
            Self::Turn => opencode_i18n::t!("plugin.review.noChanges"),
        }
    }

    /// The contract's name for it (`DiffSource`).
    pub fn name(self) -> &'static str {
        match self {
            Self::Git => "git",
            Self::Branch => "branch",
            Self::Turn => "turn",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "git" => Some(Self::Git),
            "branch" => Some(Self::Branch),
            "turn" => Some(Self::Turn),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewFileMeta {
    pub path: String,
    pub status: FileStatus,
    pub additions: u32,
    pub deletions: u32,
    /// Its place in the server's list, the order the narrow Changes view keeps (`mobile.tsx`
    /// passes `review.diffs()` unsorted; only the wide tree sorts).
    pub listed: usize,
}

pub struct ReviewFetchSpec {
    pub session_id: String,
    pub directory: String,
    pub mode: ChangeMode,
    pub revision: u64,
    pub diff_mode: DiffMode,
    pub expand_mode: ExpandMode,
    pub collapsed: HashSet<String>,
    pub active_path: Option<String>,
    pub find_query: Option<String>,
    pub narrow_open: Vec<String>,
}

pub struct PreparedReview {
    pub diffs: PreparedDiffDoc,
    pub meta: Vec<ReviewFileMeta>,
    pub listed: Vec<String>,
    pub tree: TreeModel<FileNode<ReviewFileMeta>>,
    pub folders: Vec<String>,
    pub count: usize,
    pub active_path: Option<String>,
    pub narrow: Vec<(String, PreparedDiffDoc)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchedVcs {
    pub branch_current: Option<String>,
    pub branch_default: Option<String>,
    pub lacks_provider: bool,
}

pub struct FetchedDiffs {
    pub session_id: String,
    pub directory: String,
    pub server_base: String,
    pub mode: ChangeMode,
    pub revision: u64,
    /// The prepared diff state, or why it couldn't be read.
    pub changes: Result<PreparedReview, WireError>,
    pub branch_current: Option<String>,
    pub branch_default: Option<String>,
    pub no_git: bool,
}

/// The counted rows and the previewable files are different sets: Git returns one `dir/` row
/// for an untracked folder, not every file below it (`review/model.ts`, `untracked: "folders"`).
#[derive(Default)]
pub struct ChangeList {
    pub files: Vec<FileDiff>,
    pub meta: Vec<ReviewFileMeta>,
    pub folders: Vec<String>,
    pub count: usize,
    pub more: bool,
}

impl ChangeList {
    pub fn read(v: Value) -> Self {
        read_value_rows(&v)
    }

    /// Streams `/api/vcs/diff` or `/api/session/:id/diff` JSON bytes directly into a
    /// [`ChangeList`] without building an intermediate `serde_json::Value` DOM. Unused fields
    /// (such as raw `before`/`after` bodies) are skipped with zero heap allocations, and each
    /// row's decoded patch string is dropped as soon as its [`FileDiff`] is built.
    pub fn read_json_bytes(bytes: &[u8]) -> Result<Self, String> {
        let text = std::str::from_utf8(bytes).map_err(json_err)?;
        DiffJsonScanner::new(text).read_root()
    }
}

/// Depth-first file order with directories before sibling files (`review/kinds.ts::sortReviewPaths`).
pub fn sort_review_paths(paths: &[String]) -> Vec<String> {
    opencode_search::file_rank::sort_review_paths_with(paths, rune::text::compare_names)
}

fn parse_diff_fields(raw_file: &str, status_str: &str, patch: &str) -> Option<FileDiff> {
    let file = normalize_path(raw_file);
    if file.is_empty() {
        return None;
    }
    let trimmed = patch.trim_start();
    let fold_full = full_context_header(patch);
    let parse_one = |p: &str| {
        if fold_full {
            parse_folded(p, REVIEW_CONTEXT)
        } else {
            parse(p)
        }
        .into_iter()
        .next()
    };
    let parsed = if trimmed.starts_with("@@ ") {
        let old_hdr = if status_str == "added" { Cow::Borrowed("/dev/null") } else { Cow::Owned(format!("a/{file}")) };
        let new_hdr = if status_str == "deleted" { Cow::Borrowed("/dev/null") } else { Cow::Owned(format!("b/{file}")) };
        let full = format!("--- {old_hdr}\n+++ {new_hdr}\n{patch}");
        parse_one(&full)
    } else {
        // Any file header rune-kit reads: git's, or the `Index:` and `===` lines jsdiff writes
        // before its `---`/`+++` (the server's hg and capped patches, a tool's edit).
        parse_one(patch)
    };

    if let Some(mut fd) = parsed {
        match status_str {
            "added" => {
                fd.old_path = None;
                fd.new_path = Some(file);
                fd.status = FileStatus::Added;
            }
            "deleted" => {
                fd.old_path = Some(file);
                fd.new_path = None;
                fd.status = FileStatus::Deleted;
            }
            _ => {
                if fd.new_path.is_none() && fd.old_path.is_none() {
                    fd.old_path = Some(file.clone());
                    fd.new_path = Some(file);
                }
            }
        }
        return Some(fd);
    }

    let (old_p, new_p) = match status_str {
        "added" => (None, Some(file)),
        "deleted" => (Some(file), None),
        _ => (Some(file.clone()), Some(file)),
    };
    Some(FileDiff::between(old_p, new_p, "", ""))
}

/// Parses one `FileDiff.Info` JSON entry from `/api/vcs/diff` or `/api/session/:id/diff`.
pub fn parse_diff_entry(v: &Value) -> Option<FileDiff> {
    let raw_file = v["file"].as_str()?;
    let status_str = v["status"].as_str().unwrap_or("modified");
    let patch = v["patch"].as_str().unwrap_or("");
    parse_diff_fields(raw_file, status_str, patch)
}

/// Unchanged lines kept around each change when a whole-file patch folds, as Desktop's review
/// splits one (`hunkContext` in session-ui's `session-diff.ts`).
const REVIEW_CONTEXT: u32 = 4;

/// Whether the patch comes from a producer that writes full context (a git header, or jsdiff's
/// `---`/`+++` lines ending in a tab), so a single hunk from its first line is the whole file:
/// Desktop's `completePatch` test.
fn full_context_header(patch: &str) -> bool {
    let header = patch.find("\n@@ ").map_or(patch, |i| &patch[..i]);
    let tabbed = |l: &str, p: &str| l.starts_with(p) && l.trim_end_matches('\r').ends_with('\t');
    header.trim_start().starts_with("diff --git ")
        || header.lines().zip(header.lines().skip(1)).any(|(a, b)| tabbed(a, "--- ") && tabbed(b, "+++ "))
}

pub fn parse_diff_list(v: &Value) -> (Vec<FileDiff>, Vec<ReviewFileMeta>) {
    let list = read_value_rows(v);
    (list.files, list.meta)
}

fn read_value_rows(v: &Value) -> ChangeList {
    let rows = v["data"].as_array().or_else(|| v.as_array()).map_or(&[][..], Vec::as_slice);
    let mut builder = ChangeListBuilder::default();
    for item in rows {
        builder.push_row(RawDiffRow {
            file: item["file"].as_str().map(Cow::Borrowed),
            status: item["status"].as_str().map(Cow::Borrowed),
            patch: item["patch"].as_str().map(Cow::Borrowed),
            additions: item["additions"].as_u64(),
            deletions: item["deletions"].as_u64(),
            more: item["more"] == true,
        });
    }
    builder.finish()
}

/// The changed files' paths in the order the server listed them (newest change first).
pub fn listed_paths(v: &Value) -> Vec<String> {
    let items = v["data"].as_array().or_else(|| v.as_array()).map_or(&[][..], Vec::as_slice);
    items
        .iter()
        .filter_map(|i| i["file"].as_str())
        .map(normalize_path)
        .filter(|p| !p.is_empty())
        .collect()
}

/// Builds the change tree with every folder open except those in `collapsed`, so a refetch keeps
/// the folders the user closed (`collapsed_folders` of the old tree).
pub fn build_change_tree(
    metas: &[ReviewFileMeta],
    collapsed: &HashSet<String>,
) -> TreeModel<FileNode<ReviewFileMeta>> {
    let mut tree = FileTree::new()
        .compact_folders(false)
        .build(metas.iter().map(|m| (m.path.as_str(), m.clone())));
    tree.expand_all();
    for id in collapsed {
        tree.set_expanded(id, false);
    }
    if let Some(first) = metas.first() {
        tree.select(&first.path);
    }
    tree
}

/// Inserts untracked folder placeholders into `tree` and re-sorts folders before sibling files.
pub fn insert_folder_nodes<'a, T>(
    tree: &mut TreeModel<FileNode<T>>,
    folders: impl IntoIterator<Item = &'a str>,
) {
    let mut any = false;
    for path in folders {
        any = true;
        if tree.get(path).is_some() {
            continue;
        }
        let mut parent = None;
        for end in path.match_indices('/').map(|(i, _)| i).chain(std::iter::once(path.len())) {
            let id = &path[..end];
            let name = id.rsplit('/').next().unwrap_or(id);
            tree.insert(
                parent,
                id,
                FileNode { dir: true, path: id.to_owned(), name: name.to_owned(), data: None },
            );
            parent = Some(id);
        }
    }
    if any {
        tree.sort_by(|a, b| b.dir.cmp(&a.dir).then_with(|| rune::text::compare_names(&a.name, &b.name)));
    }
}

pub fn collapsed_folders<T>(tree: &TreeModel<T>) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut stack: Vec<String> = tree.children(None).map(str::to_owned).collect();
    while let Some(id) = stack.pop() {
        if tree.has_children(&id) {
            if !tree.is_expanded(&id) {
                out.insert(id.clone());
            }
            stack.extend(tree.children(Some(&id)).map(str::to_owned));
        }
    }
    out
}

/// Prepares inline single-file diffs off the UI thread for each open narrow-review path.
pub fn prepare_narrow_paths(paths: &[String], files: &[FileDiff]) -> Vec<(String, PreparedDiffDoc)> {
    paths
        .iter()
        .filter_map(|path| {
            files
                .iter()
                .find(|f| f.path() == path)
                .map(|f| (path.clone(), DiffDocState::inline_prepared(f.clone())))
        })
        .collect()
}

/// Reads branch metadata and provider presence for `directory` (`/api/vcs`), independent of
/// `/api/vcs/diff` so review diffs never wait on VCS metadata (`packages/client/src/solid/data.ts:1596`,
/// `packages/gui-plugins/src/review/model.ts:183, 241-253`).
pub fn fetch_live_vcs(server: &Server, directory: &str) -> Option<FetchedVcs> {
    if directory.is_empty() {
        return None;
    }
    let loc = format!("location%5Bdirectory%5D={}", encode_uri_component(directory));
    let vcs_val = server.get(&format!("/api/vcs?{loc}")).ok()?;
    let branch = |k: &str| {
        vcs_val["data"]["branch"][k]
            .as_str()
            .or_else(|| vcs_val["branch"][k].as_str())
            .map(str::to_owned)
    };
    let (branch_current, branch_default) = (branch("current"), branch("default"));
    let provider = vcs_val["data"]["provider"]
        .as_str()
        .or_else(|| vcs_val["provider"].as_str());
    // Before the server's first read of the repository `/api/vcs` has neither: the project list
    // or resolved `/api/location` `project.vcs` says whether the folder (including a cold Git
    // worktree outside `project.canonical`) has version control
    // (`packages/gui-plugins/src/review/model.ts:229-231`).
    let known_vcs = opencode_kit::project::directory_vcs(directory).or_else(|| {
        if provider.is_some() || branch_current.is_some() {
            return Some(true);
        }
        let loc_val = server.get(&format!("/api/location?{loc}")).ok()?;
        let data = loc_val.get("data").unwrap_or(&loc_val);
        let project = &data["project"];
        let has_vcs = project["vcs"].as_str().is_some_and(|v| !v.is_empty())
            || project["canonical"]
                .as_str()
                .and_then(opencode_kit::project::directory_vcs)
                .unwrap_or(false)
            || project["id"]
                .as_str()
                .is_some_and(opencode_kit::project::project_git);
        opencode_kit::project::record_directory_vcs(directory, has_vcs);
        Some(has_vcs)
    });
    let lacks_provider = provider.is_none()
        && branch_current.is_none()
        && known_vcs != Some(true);
    Some(FetchedVcs { branch_current, branch_default, lacks_provider })
}

/// Fetches and prepares only the diff list (`/api/vcs/diff` or `/api/session/:id/diff`),
/// without blocking on `/api/vcs` or materializing an intermediate `serde_json::Value` DOM.
pub fn fetch_live_diff_only(server: &Server, spec: ReviewFetchSpec) -> FetchedDiffs {
    let loc = format!("location%5Bdirectory%5D={}", encode_uri_component(&spec.directory));
    let url = match spec.mode {
        ChangeMode::Turn => format!("/api/session/{}/diff", encode_uri_component(&spec.session_id)),
        ChangeMode::Branch => format!("/api/vcs/diff?{loc}&mode=branch&untracked=folders"),
        ChangeMode::Git => format!("/api/vcs/diff?{loc}&mode=working&untracked=folders"),
    };
    let raw_diff = server.get_bytes(&url).and_then(|bytes| {
        ChangeList::read_json_bytes(&bytes)
            .map_err(|what| WireError::new("GET", &url, WireKind::NotOpenCode { status: 200, what }))
    });

    let changes = raw_diff.map(|parsed| {
        let mut by_server: Vec<_> = parsed.meta.iter().collect();
        by_server.sort_unstable_by_key(|m| m.listed);
        let listed: Vec<String> = by_server.into_iter().map(|m| m.path.clone()).collect();
        let mut tree = build_change_tree(&parsed.meta, &spec.collapsed);
        insert_folder_nodes(&mut tree, parsed.folders.iter().map(String::as_str));
        let active_path = spec
            .active_path
            .filter(|p| tree.get(p).is_some_and(|n| !n.dir))
            .or_else(|| listed.first().cloned());
        if let Some(p) = &active_path {
            tree.select(p);
        }
        let narrow = prepare_narrow_paths(&spec.narrow_open, &parsed.files);
        let diffs = DiffDocState::prepared(
            parsed.files,
            spec.diff_mode,
            spec.expand_mode,
            active_path.as_deref(),
            spec.find_query,
        );
        PreparedReview {
            diffs,
            meta: parsed.meta,
            listed,
            tree,
            folders: parsed.folders,
            count: parsed.count,
            active_path,
            narrow,
        }
    });

    FetchedDiffs {
        session_id: spec.session_id,
        directory: spec.directory,
        server_base: server.base.clone(),
        mode: spec.mode,
        revision: spec.revision,
        changes,
        branch_current: None,
        branch_default: None,
        no_git: false,
    }
}

pub fn fetch_live_file_text(server: &Server, directory: &str, path: &str) -> Option<String> {
    let encoded = encode_fs_path(path);
    let url = format!(
        "/api/fs/read/{encoded}?location%5Bdirectory%5D={}",
        encode_uri_component(directory)
    );
    let bytes = server.get_bytes(&url).ok()?;
    if bytes.contains(&0) {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// A fixture's changes for mode: the parsed files, their facts, the paths as listed, the
/// branches, and the fixture's file texts.
#[allow(clippy::type_complexity)]
pub fn load_fixture_diffs(
    fixture: &Value,
    session_id: &str,
    mode: ChangeMode,
) -> (Vec<FileDiff>, Vec<ReviewFileMeta>, Vec<String>, Option<String>, Option<String>, HashMap<String, String>) {
    let branch_cur = fixture["vcs"]["branch"]["current"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| Some("fix/reconnect-watchdog".to_owned()));
    let branch_def = fixture["vcs"]["branch"]["default"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| Some("main".to_owned()));

    let key = mode.name();
    let diff_val = fixture["diffs"]
        .get(session_id)
        .and_then(|s| s.get(key).or_else(|| s.get("git")))
        .or_else(|| fixture["diffs"].get(key))
        .or_else(|| fixture["diffs"].get("default"));

    let (files, meta) = match diff_val {
        Some(v) => parse_diff_list(v),
        None => (Vec::new(), Vec::new()),
    };
    let listed = diff_val.map(listed_paths).unwrap_or_default();

    let mut texts = HashMap::new();
    if let Some(obj) = fixture["file_contents"].as_object() {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                texts.insert(normalize_path(k), s.to_owned());
            }
        }
    }
    (files, meta, listed, branch_cur, branch_def, texts)
}

const MAX_JSON_DEPTH: usize = 128;

fn json_err(msg: impl std::fmt::Display) -> String {
    format!("JSON that doesn't parse ({msg})")
}

#[derive(Default)]
struct RawDiffRow<'a> {
    file: Option<Cow<'a, str>>,
    status: Option<Cow<'a, str>>,
    patch: Option<Cow<'a, str>>,
    additions: Option<u64>,
    deletions: Option<u64>,
    more: bool,
}

#[derive(Default)]
struct ChangeListBuilder {
    by_path: HashMap<String, (FileDiff, ReviewFileMeta)>,
    raw_paths: Vec<String>,
    folders: Vec<String>,
    rows: usize,
    more: bool,
}

impl ChangeListBuilder {
    fn push_row(&mut self, row: RawDiffRow<'_>) {
        self.rows += 1;
        if row.more { self.more = true; return; }
        let Some(raw_file) = row.file.as_deref() else { return };
        if raw_file.ends_with('/') {
            let folder = normalize_path(raw_file);
            if !folder.is_empty() { self.folders.push(folder); }
            return;
        }
        let Some(fd) = parse_diff_fields(raw_file, row.status.as_deref().unwrap_or("modified"), row.patch.as_deref().unwrap_or("")) else { return };
        let path = fd.path().to_owned();
        if path.is_empty() || self.by_path.contains_key(&path) { return; }
        let meta = ReviewFileMeta {
            path: path.clone(),
            status: fd.status,
            additions: row.additions.map_or_else(|| fd.additions() as u32, |n| n as u32),
            deletions: row.deletions.map_or_else(|| fd.deletions() as u32, |n| n as u32),
            listed: self.raw_paths.len(),
        };
        self.raw_paths.push(path.clone());
        self.by_path.insert(path, (fd, meta));
    }

    fn finish(mut self) -> ChangeList {
        let sorted = sort_review_paths(&self.raw_paths);
        let (mut files, mut meta) = (Vec::with_capacity(sorted.len()), Vec::with_capacity(sorted.len()));
        for p in sorted {
            if let Some((fd, m)) = self.by_path.remove(&p) { files.push(fd); meta.push(m); }
        }
        ChangeList { files, meta, folders: self.folders, count: self.rows.saturating_sub(usize::from(self.more)), more: self.more }
    }
}

/// Zero-DOM streaming RFC 8259 JSON scanner for `ChangeList` diff arrays (`[...]` or
/// `{"data": [...]}`). Borrows unescaped strings directly from `src`, decodes escaped strings
/// through `opencode_kit::json::from_str` (preserving lone-surrogate tolerance), and skips unused
/// fields (such as `before`/`after` file bodies) with zero heap allocations.
struct DiffJsonScanner<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> DiffJsonScanner<'a> {
    fn new(src: &'a str) -> Self { Self { src, pos: 0 } }
    #[inline] fn bytes(&self) -> &'a [u8] { self.src.as_bytes() }
    #[inline] fn peek(&self) -> Option<u8> { self.bytes().get(self.pos).copied() }

    fn skip_ws(&mut self) {
        while self.bytes().get(self.pos).is_some_and(|c| matches!(c, b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn expect(&mut self, byte: u8) -> Result<(), String> {
        self.skip_ws();
        if self.peek() == Some(byte) { self.pos += 1; Ok(()) }
        else { Err(json_err(format!("expected `{}` at byte {}", byte as char, self.pos))) }
    }

    /// Enters `open`..`close`; returns `Ok(false)` if the container is immediately empty.
    fn enter_container(&mut self, open: u8, close: u8) -> Result<bool, String> {
        self.expect(open)?;
        self.skip_ws();
        if self.peek() == Some(close) { self.pos += 1; Ok(false) } else { Ok(true) }
    }

    fn next_delim(&mut self, close: u8) -> Result<bool, String> {
        self.skip_ws();
        match self.peek() {
            Some(b',') => { self.pos += 1; Ok(true) }
            Some(c) if c == close => { self.pos += 1; Ok(false) }
            _ => Err(json_err(format!("expected `,` or `{}` at byte {}", close as char, self.pos))),
        }
    }

    fn scan_string_end(&mut self) -> Result<(usize, usize, bool), String> {
        self.expect(b'"')?;
        let (start, bytes, mut escaped) = (self.pos, self.bytes(), false);
        while self.pos < bytes.len() {
            match bytes[self.pos] {
                b'"' => { let end = self.pos; self.pos += 1; return Ok((start, end, escaped)); }
                b'\\' => {
                    escaped = true;
                    let Some(&esc) = bytes.get(self.pos + 1) else { return Err(json_err("unterminated escape")); };
                    self.pos += 2;
                    match esc {
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {}
                        b'u' => {
                            let Some(hex) = self.pos.checked_add(4).and_then(|e| bytes.get(self.pos..e)) else {
                                return Err(json_err("truncated \\u escape"));
                            };
                            if !hex.iter().all(u8::is_ascii_hexdigit) { return Err(json_err("invalid \\u escape")); }
                            self.pos += 4;
                        }
                        _ => return Err(json_err("invalid string escape")),
                    }
                }
                0x00..=0x1f => return Err(json_err(format!("control character at byte {}", self.pos))),
                _ => self.pos += 1,
            }
        }
        Err(json_err("unterminated string"))
    }

    fn read_string(&mut self) -> Result<Cow<'a, str>, String> {
        let (start, end, escaped) = self.scan_string_end()?;
        if !escaped { return Ok(Cow::Borrowed(&self.src[start..end])); }
        opencode_kit::json::from_str::<String>(&self.src[start - 1..self.pos]).map(Cow::Owned).map_err(json_err)
    }

    fn consume_digits(&mut self) -> bool {
        let start = self.pos;
        while self.bytes().get(self.pos).is_some_and(u8::is_ascii_digit) { self.pos += 1; }
        self.pos > start
    }

    fn scan_number(&mut self) -> Result<&'a str, String> {
        self.skip_ws();
        let start = self.pos;
        if self.peek() == Some(b'-') { self.pos += 1; }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => { self.consume_digits(); }
            _ => return Err(json_err(format!("invalid number at byte {start}"))),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !self.consume_digits() { return Err(json_err("invalid fraction")); }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) { self.pos += 1; }
            if !self.consume_digits() { return Err(json_err("invalid exponent")); }
        }
        Ok(&self.src[start..self.pos])
    }

    fn match_literal(&mut self, lit: &[u8]) -> Result<(), String> {
        if self.pos.checked_add(lit.len()).and_then(|e| self.bytes().get(self.pos..e)) == Some(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(json_err(format!("unexpected token at byte {}", self.pos)))
        }
    }

    fn skip_value(&mut self, depth: usize) -> Result<(), String> {
        if depth >= MAX_JSON_DEPTH { return Err(json_err("nesting limit exceeded")); }
        self.skip_ws();
        match self.peek() {
            Some(b'"') => self.scan_string_end().map(|_| ()),
            Some(b'-' | b'0'..=b'9') => self.scan_number().map(|_| ()),
            Some(b't') => self.match_literal(b"true"),
            Some(b'f') => self.match_literal(b"false"),
            Some(b'n') => self.match_literal(b"null"),
            Some(b'[') => {
                if self.enter_container(b'[', b']')? {
                    loop { self.skip_value(depth + 1)?; if !self.next_delim(b']')? { break; } }
                }
                Ok(())
            }
            Some(b'{') => {
                if self.enter_container(b'{', b'}')? {
                    loop {
                        self.scan_string_end()?;
                        self.expect(b':')?;
                        self.skip_value(depth + 1)?;
                        if !self.next_delim(b'}')? { break; }
                    }
                }
                Ok(())
            }
            _ => Err(json_err(format!("unexpected byte at {}", self.pos))),
        }
    }

    fn read_opt_string(&mut self) -> Result<Option<Cow<'a, str>>, String> {
        self.skip_ws();
        if self.peek() == Some(b'"') { self.read_string().map(Some) } else { self.skip_value(1)?; Ok(None) }
    }

    fn read_opt_u64(&mut self) -> Result<Option<u64>, String> {
        self.skip_ws();
        if self.peek().is_some_and(|b| b.is_ascii_digit()) { Ok(self.scan_number()?.parse::<u64>().ok()) }
        else { self.skip_value(1)?; Ok(None) }
    }

    fn read_row_object(&mut self) -> Result<RawDiffRow<'a>, String> {
        let mut row = RawDiffRow::default();
        if !self.enter_container(b'{', b'}')? { return Ok(row); }
        loop {
            let key = self.read_string()?;
            self.expect(b':')?;
            match key.as_ref() {
                "file" => row.file = self.read_opt_string()?,
                "status" => row.status = self.read_opt_string()?,
                "patch" => row.patch = self.read_opt_string()?,
                "additions" => row.additions = self.read_opt_u64()?,
                "deletions" => row.deletions = self.read_opt_u64()?,
                "more" => {
                    self.skip_ws();
                    if self.peek() == Some(b't') { self.match_literal(b"true")?; row.more = true; }
                    else { self.skip_value(1)?; row.more = false; }
                }
                _ => self.skip_value(1)?,
            }
            if !self.next_delim(b'}')? { return Ok(row); }
        }
    }

    fn read_rows_array(&mut self) -> Result<ChangeList, String> {
        let mut builder = ChangeListBuilder::default();
        if !self.enter_container(b'[', b']')? { return Ok(builder.finish()); }
        loop {
            self.skip_ws();
            if self.peek() == Some(b'{') {
                let row = self.read_row_object()?;
                builder.push_row(row);
            } else {
                self.skip_value(1)?;
                builder.rows += 1;
            }
            if !self.next_delim(b']')? { return Ok(builder.finish()); }
        }
    }

    fn read_root(&mut self) -> Result<ChangeList, String> {
        self.skip_ws();
        let out = match self.peek() {
            None => return Ok(ChangeList::default()),
            Some(b'[') => self.read_rows_array()?,
            Some(b'{') => {
                let mut found = None;
                if self.enter_container(b'{', b'}')? {
                    loop {
                        let key = self.read_string()?;
                        self.expect(b':')?;
                        if key.as_ref() == "data" {
                            self.skip_ws();
                            if self.peek() == Some(b'[') { found = Some(self.read_rows_array()?); }
                            else { self.skip_value(1)?; found = None; }
                        } else {
                            self.skip_value(1)?;
                        }
                        if !self.next_delim(b'}')? { break; }
                    }
                }
                found.unwrap_or_default()
            }
            _ => { self.skip_value(0)?; ChangeList::default() }
        };
        self.skip_ws();
        if self.pos != self.bytes().len() { return Err(json_err(format!("trailing data at byte {}", self.pos))); }
        Ok(out)
    }
}
