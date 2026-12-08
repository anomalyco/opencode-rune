//! ↑ and ↓ in the composer recall sent prompts (`p254`), matching OpenCode Desktop's
//! `composer/editor/interaction.ts` (`navigateHistory`).
//!
//! - Up to 200 prompts newest-first, kept apart for normal vs shell mode (`MAX`).
//! - Bounded by explicit byte budgets ([`MAX_NORMAL_BYTES`], [`MAX_SHELL_BYTES`], and
//!   [`MAX_ENTRY_BYTES`]) so 200 normal prompts stay untouched while heavy paste sessions cannot
//!   pin tens of megabytes in `PROMPTS` and `opencode-storage::Cache`. Official Desktop
//!   (`packages/app/src/composer/history/entry.ts`) caps only by count (`MAX_HISTORY = 100`) with
//!   no byte cap; Rune keeps the count cap at 200 and adds FIFO byte eviction to prevent unbounded
//!   RAM and cache growth.
//! - ↑ starts only on an empty composer with the caret at 0. Once a recalled prompt is showing,
//!   ↑ and ↓ step while the caret sits at 0 or at the end; anywhere else the arrow moves the caret.
//! - Both ↑ and ↓ place the caret at the end, and ↓ past the newest restores the earlier draft.
//! - Editing recalled text, switching scope/session, or toggling shell mode ends the walk.

use std::fmt;
use std::ops::Range;

use rune::{Key, KeyEvent, Mark, MarkRange, TextEdit};
use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Value, json};

/// Count cap per list (official `packages/app/src/composer/history/entry.ts` caps only by count).
const MAX: usize = 200;

/// Total byte budget for normal composer prompt history (`2 MiB`).
/// Combined with [`MAX_SHELL_BYTES`] (`3 MiB` total), stays under `opencode-storage`'s `4 MiB`
/// `MAX_SEED_DOC_BYTES` while keeping 200 typical prompts (~100 KB total) completely untouched.
pub const MAX_NORMAL_BYTES: usize = 2 * 1024 * 1024;

/// Total byte budget for shell composer prompt history (`1 MiB`).
pub const MAX_SHELL_BYTES: usize = 1024 * 1024;

/// Maximum byte size retained for any single history entry (`1 MiB`), so the newest prompt is
/// always preserved within both normal and shell list budgets.
pub const MAX_ENTRY_BYTES: usize = 1024 * 1024;

/// Fixed per-pill overhead counted in [`Entry::byte_len`] (covers `Range<usize>` / JSON tuple).
const PILL_OVERHEAD_BYTES: usize = 16;

fn max_bytes_for(shell: bool) -> usize {
    if shell { MAX_SHELL_BYTES } else { MAX_NORMAL_BYTES }
}

fn pill_bytes(id: &str) -> usize {
    id.len().saturating_add(PILL_OVERHEAD_BYTES)
}

fn floor_char_boundary(s: &str, max: usize) -> usize {
    if max >= s.len() {
        return s.len();
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}

fn cap_entry_tracked(mut entry: Entry) -> (Entry, bool) {
    if entry.byte_len() <= MAX_ENTRY_BYTES {
        return (entry, false);
    }
    let mut trimmed = false;
    if entry.text.len() > MAX_ENTRY_BYTES {
        let cut = floor_char_boundary(&entry.text, MAX_ENTRY_BYTES);
        entry.text.truncate(cut);
        entry.text.shrink_to_fit();
        trimmed = true;
    }
    let max_end = entry.text.len();
    let mut used = max_end;
    let before_pills = entry.pills.len();
    entry.pills.retain(|(r, id)| {
        if r.end > max_end {
            return false;
        }
        let cost = pill_bytes(id);
        if used.saturating_add(cost) > MAX_ENTRY_BYTES {
            return false;
        }
        used = used.saturating_add(cost);
        true
    });
    if entry.pills.len() != before_pills {
        entry.pills.shrink_to_fit();
        trimmed = true;
    }
    (entry, trimmed)
}

/// Compares a stored (already capped) history entry against a raw composer entry without cloning
/// oversized text when a failed send calls [`PromptHistory::remove`].
fn entry_matches(stored: &Entry, raw: &Entry) -> bool {
    if raw.byte_len() <= MAX_ENTRY_BYTES {
        return stored == raw;
    }
    let cut = floor_char_boundary(&raw.text, MAX_ENTRY_BYTES);
    if stored.text != raw.text[..cut] {
        return false;
    }
    let mut used = cut;
    let mut expected = raw.pills.iter().filter(|(r, id)| {
        if r.end > cut {
            return false;
        }
        let cost = pill_bytes(id);
        if used.saturating_add(cost) > MAX_ENTRY_BYTES {
            return false;
        }
        used = used.saturating_add(cost);
        true
    });
    stored.pills.iter().eq(&mut expected)
}

/// Evicts oldest entries FIFO until `list` fits both [`MAX`] and `max_bytes`, always retaining at
/// least the newest entry.
fn trim_list(list: &mut Vec<Entry>, max_bytes: usize) -> bool {
    let before = list.len();
    list.truncate(MAX);
    let mut used = 0usize;
    let mut keep = 0usize;
    for entry in list.iter() {
        let size = entry.byte_len();
        if keep > 0 && used.saturating_add(size) > max_bytes {
            break;
        }
        used = used.saturating_add(size);
        keep += 1;
    }
    list.truncate(keep);
    if list.capacity() > list.len().saturating_mul(2).max(16) {
        list.shrink_to_fit();
    }
    list.len() != before
}

/// A prompt as typed: its text and its `@` pills (byte range, id).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub text: String,
    pub pills: Vec<(Range<usize>, String)>,
}

impl Entry {
    pub fn of(edit: &TextEdit) -> Entry {
        Entry {
            text: edit.text.clone(),
            pills: edit.pills().map(|(r, id)| (r, id.to_owned())).collect(),
        }
    }

    /// Accounted byte size used by the history byte budget (deterministic across 32/64-bit).
    pub fn byte_len(&self) -> usize {
        self.pills.iter().fold(self.text.len(), |acc, (_, id)| acc.saturating_add(pill_bytes(id)))
    }

    pub fn put(&self, edit: &mut TextEdit, caret: usize) {
        edit.replace_text(self.text.clone());
        edit.set_marks(
            self.pills
                .iter()
                .map(|(r, id)| MarkRange::new(r.clone(), Mark::Pill(id.clone())))
                .collect(),
        );
        edit.set_caret(caret);
    }

    pub fn json(&self) -> Value {
        json!({
            "text": self.text,
            "pills": self.pills.iter().map(|(r, id)| json!([r.start, r.end, id])).collect::<Vec<_>>(),
        })
    }

    pub fn from_json(v: &Value) -> Option<Entry> {
        let text = v["text"].as_str()?.to_owned();
        let pills = v["pills"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| {
                let (s, e) = (p[0].as_u64()? as usize, p[1].as_u64()? as usize);
                (s < e && e <= text.len() && text.is_char_boundary(s) && text.is_char_boundary(e))
                    .then(|| (s..e, p[2].as_str().unwrap_or_default().to_owned()))
            })
            .collect();
        Some(Entry { text, pills })
    }
}

/// Zero-DOM borrowed serializers matching [`Entry::json`] / [`PromptHistory::to_json`] wire format.
struct PillSliceWire<'a>(&'a [(Range<usize>, String)]);

impl Serialize for PillSliceWire<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for (range, id) in self.0 {
            seq.serialize_element(&(range.start, range.end, id.as_str()))?;
        }
        seq.end()
    }
}

struct EntryWire<'a>(&'a Entry);

impl Serialize for EntryWire<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(2))?;
        map.serialize_entry("text", self.0.text.as_str())?;
        map.serialize_entry("pills", &PillSliceWire(&self.0.pills))?;
        map.end()
    }
}

struct EntrySliceWire<'a>(&'a [Entry]);

impl Serialize for EntrySliceWire<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for entry in self.0 {
            seq.serialize_element(&EntryWire(entry))?;
        }
        seq.end()
    }
}

#[derive(Deserialize)]
struct WireEntry {
    text: String,
    #[serde(default)]
    pills: Vec<(u64, u64, Option<String>)>,
}

impl WireEntry {
    fn into_entry(self) -> Entry {
        let text = self.text;
        let pills = self
            .pills
            .into_iter()
            .filter_map(|(s, e, id)| {
                let (s, e) = (usize::try_from(s).ok()?, usize::try_from(e).ok()?);
                (s < e && e <= text.len() && text.is_char_boundary(s) && text.is_char_boundary(e))
                    .then(|| (s..e, id.unwrap_or_default()))
            })
            .collect();
        Entry { text, pills }
    }
}

struct CappedListSeed {
    max_bytes: usize,
}

impl<'de> DeserializeSeed<'de> for CappedListSeed {
    type Value = (Vec<Entry>, bool);

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct ListVisitor(usize);

        impl<'de> Visitor<'de> for ListVisitor {
            type Value = (Vec<Entry>, bool);

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a prompt history array")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut list = Vec::new();
                let mut used = 0usize;
                let mut trimmed = false;
                let mut full = false;
                loop {
                    if full {
                        if seq.next_element::<IgnoredAny>()?.is_none() {
                            break;
                        }
                        trimmed = true;
                        continue;
                    }
                    let Some(raw) = seq.next_element::<WireEntry>()? else {
                        break;
                    };
                    if list.len() >= MAX {
                        full = true;
                        trimmed = true;
                        continue;
                    }
                    let (entry, entry_trimmed) = cap_entry_tracked(raw.into_entry());
                    trimmed |= entry_trimmed;
                    let size = entry.byte_len();
                    if !list.is_empty() && used.saturating_add(size) > self.0 {
                        full = true;
                        trimmed = true;
                        continue;
                    }
                    used = used.saturating_add(size);
                    list.push(entry);
                }
                Ok((list, trimmed))
            }
        }

        deserializer.deserialize_seq(ListVisitor(self.max_bytes))
    }
}

struct RawHistory {
    normal: Vec<Entry>,
    shell: Vec<Entry>,
    trimmed: bool,
}

impl<'de> Deserialize<'de> for RawHistory {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct HistoryVisitor;

        impl<'de> Visitor<'de> for HistoryVisitor {
            type Value = RawHistory;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a prompt history object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut normal = Vec::new();
                let mut shell = Vec::new();
                let mut trimmed = false;
                while let Some(key) = map.next_key::<&str>()? {
                    match key {
                        "normal" => {
                            let (list, was_trimmed) = map.next_value_seed(CappedListSeed { max_bytes: MAX_NORMAL_BYTES })?;
                            normal = list;
                            trimmed |= was_trimmed;
                        }
                        "shell" => {
                            let (list, was_trimmed) = map.next_value_seed(CappedListSeed { max_bytes: MAX_SHELL_BYTES })?;
                            shell = list;
                            trimmed |= was_trimmed;
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(RawHistory { normal, shell, trimmed })
            }
        }

        deserializer.deserialize_map(HistoryVisitor)
    }
}

/// Where ↑ and ↓ are in the sent prompts, as Desktop's composer machine keeps it
/// (`composer/suggestions/machine.ts`, its `browsing` popover). A host without events of its
/// own sees the walk end when the shown text, the scope or the mode changed under it.
#[derive(Clone, Debug)]
enum Recall<Scope> {
    Idle,
    Browsing {
        index: usize,
        draft: Entry,
        caret: usize,
        shown: String,
        scope: Scope,
        shell: bool,
    },
}

/// Whether ↑ (`up`) or ↓ steps through history with the caret at `caret` in `len` bytes
/// (`canNavigateHistory`): while browsing, at either end; otherwise ↑ only on an empty draft,
/// and ↓ at its end.
pub fn can_step(up: bool, len: usize, caret: usize, browsing: bool) -> bool {
    let at = caret.min(len);
    if browsing {
        return at == 0 || at == len;
    }
    if up { at == 0 && len == 0 } else { at == len }
}

/// Shared prompt-recall store parameterized by page/session scope (`String` by default).
#[derive(Clone, Debug)]
pub struct PromptHistory<Scope = String> {
    normal: Vec<Entry>,
    shell: Vec<Entry>,
    recall: Recall<Scope>,
}

impl<Scope> Default for PromptHistory<Scope> {
    fn default() -> Self {
        Self {
            normal: Vec::new(),
            shell: Vec::new(),
            recall: Recall::Idle,
        }
    }
}

impl<Scope: Clone + PartialEq> PromptHistory<Scope> {
    pub fn from_json(v: &Value) -> Self {
        Self::from_json_trimmed(v).0
    }

    fn from_json_trimmed(v: &Value) -> (Self, bool) {
        let mut trimmed = false;
        let mut parse_list = |k: &str, max_bytes: usize| -> Vec<Entry> {
            let mut list = Vec::new();
            let mut used = 0usize;
            for item in v[k].as_array().into_iter().flatten() {
                let Some(raw) = Entry::from_json(item) else { continue };
                if list.len() >= MAX {
                    trimmed = true;
                    break;
                }
                let (entry, entry_trimmed) = cap_entry_tracked(raw);
                trimmed |= entry_trimmed;
                let size = entry.byte_len();
                if !list.is_empty() && used.saturating_add(size) > max_bytes {
                    trimmed = true;
                    break;
                }
                used = used.saturating_add(size);
                list.push(entry);
            }
            list
        };
        let normal = parse_list("normal", MAX_NORMAL_BYTES);
        let shell = parse_list("shell", MAX_SHELL_BYTES);
        (Self { normal, shell, recall: Recall::Idle }, trimmed)
    }

    /// Parses serialized history JSON directly without allocating an intermediate `Value` DOM tree,
    /// enforcing count and byte budgets and skipping overflow entries with zero heap allocation.
    /// Returns `(history, trimmed)` where `trimmed` is `true` when any entry was capped or dropped.
    pub fn from_json_str(raw: &str) -> (Self, bool) {
        if let Ok(parsed) = serde_json::from_str::<RawHistory>(raw) {
            return (
                Self { normal: parsed.normal, shell: parsed.shell, recall: Recall::Idle },
                parsed.trimmed,
            );
        }
        match serde_json::from_str::<Value>(raw) {
            Ok(v) => Self::from_json_trimmed(&v),
            Err(_) => (Self::default(), false),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "normal": self.normal.iter().map(Entry::json).collect::<Vec<_>>(),
            "shell": self.shell.iter().map(Entry::json).collect::<Vec<_>>(),
        })
    }

    /// Serializes directly to a JSON string matching [`Self::to_json`] without allocating an
    /// intermediate `serde_json::Value` DOM copy of every stored prompt.
    pub fn to_json_string(&self) -> String {
        #[derive(Serialize)]
        struct Wire<'a> {
            normal: EntrySliceWire<'a>,
            shell: EntrySliceWire<'a>,
        }
        serde_json::to_string(&Wire {
            normal: EntrySliceWire(&self.normal),
            shell: EntrySliceWire(&self.shell),
        })
        .unwrap_or_else(|_| r#"{"normal":[],"shell":[]}"#.to_owned())
    }

    pub fn entries(&self, shell: bool) -> &[Entry] {
        if shell { &self.shell } else { &self.normal }
    }

    /// Records a sent prompt and ends any active walk. Returns `true` when the stored list changed.
    pub fn add(&mut self, entry: Entry, shell: bool) -> bool {
        self.recall = Recall::Idle;
        if entry.text.trim().is_empty() {
            return false;
        }
        let (entry, _) = cap_entry_tracked(entry);
        if entry.text.trim().is_empty() {
            return false;
        }
        let max_bytes = max_bytes_for(shell);
        let list = if shell { &mut self.shell } else { &mut self.normal };
        if list.first() == Some(&entry) {
            return false;
        }
        list.insert(0, entry);
        trim_list(list, max_bytes);
        true
    }

    /// Removes entries matching `entry` (`removeHistoryEntry`, `entry.ts:53-62`), used when a
    /// failed send restores its draft back into the composer. Returns `true` if the list changed.
    pub fn remove(&mut self, entry: &Entry, shell: bool) -> bool {
        let list = if shell { &mut self.shell } else { &mut self.normal };
        let before = list.len();
        list.retain(|item| !entry_matches(item, entry));
        let changed = list.len() != before;
        if changed {
            self.recall = Recall::Idle;
        }
        changed
    }

    /// ↑ or ↓ on the composer: `true` when it recalled or restored a prompt. OpenCode (Rune)
    /// runs this walk in its composer machine; this is for hosts with no machine of their own.
    pub fn step(&mut self, composer: &mut TextEdit, scope: &Scope, shell: bool, up: bool) -> bool {
        if composer.anchor != composer.focus || composer.is_composing() {
            return false;
        }
        if let Recall::Browsing { shown, scope: s, shell: sh, .. } = &self.recall
            && (*shown != composer.text || *sh != shell || s != scope)
        {
            self.recall = Recall::Idle;
        }
        let at = composer.focus.min(composer.text.len());
        let browsing = match &self.recall {
            Recall::Browsing { index, .. } => Some(*index),
            Recall::Idle => None,
        };
        if !can_step(up, composer.text.len(), at, browsing.is_some()) {
            return false;
        }
        let list = if shell { &self.shell } else { &self.normal };
        if up {
            let index = browsing.map_or(0, |i| i + 1);
            let Some(entry) = list.get(index) else { return false };
            let (draft, caret) = match std::mem::replace(&mut self.recall, Recall::Idle) {
                Recall::Browsing { draft, caret, .. } => (draft, caret),
                Recall::Idle => (Entry::of(composer), at),
            };
            entry.put(composer, entry.text.len());
            self.recall = Recall::Browsing { index, draft, caret, shown: composer.text.clone(), scope: scope.clone(), shell };
            return true;
        }
        let Recall::Browsing { index, draft, caret, .. } = std::mem::replace(&mut self.recall, Recall::Idle) else { return false };
        match index.checked_sub(1) {
            Some(newer) => {
                let entry = &list[newer];
                entry.put(composer, entry.text.len());
                self.recall = Recall::Browsing { index: newer, draft, caret, shown: composer.text.clone(), scope: scope.clone(), shell };
            }
            None => draft.put(composer, caret),
        }
        true
    }
}

/// Unmodified ↑ (`Some(true)`) or ↓ (`Some(false)`).
pub fn arrow_up(ev: &KeyEvent) -> Option<bool> {
    if ev.mods.alt || ev.mods.ctrl || ev.mods.cmd || ev.mods.shift {
        return None;
    }
    match ev.key {
        Key::Up => Some(true),
        Key::Down => Some(false),
        _ => None,
    }
}