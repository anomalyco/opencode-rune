//! Lazy, weak-cached OS system CJK font discovery and single-face SFNT extraction across Windows,
//! macOS, and Linux.
//!
//! Used as an immediate fallback by Word, PowerPoint, and Excel previews whenever BetterOffice's
//! optional 27 MiB Noto CJK font pack is not installed yet (first open, offline, or restricted
//! networks). Every `.ttc` font collection is unpacked to a single standalone SFNT face so
//! `skrifa::FontRef::new` (used by `ooxml_text::FontStore`, `docx_layout`, and `pptx_render`) and
//! `pptx_render`'s 32 MiB per-font ceiling accept it cleanly.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use betteroffice_fonts::{FontError, FontFaceHandle};
use rustybuzz::ttf_parser::{self, PlatformId, name_id};
use vello::peniko::{Blob, WeakBlob};

/// Prefix identifying handles created by this module so `FontPacks::load_blob` can share their
/// weak-cached `Blob<u8>` directly without copying bytes through `FontFaceHandle::load`.
const HANDLE_PREFIX: &str = "system-cjk:";

/// Maximum standalone SFNT size accepted by `pptx-render` (`MAX_FONT_BYTES = 32 MiB`).
const MAX_SFNT_BYTES: usize = 32 * 1024 * 1024;

/// Sweep dead weak entries from the process-wide system SFNT cache above this size.
const PRUNE_THRESHOLD: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum CjkScript {
    Sc,
    Tc,
    Jp,
    Kr,
}

impl CjkScript {
    fn from_tag(script: &str) -> Self {
        if script.eq_ignore_ascii_case("cjk-tc") {
            Self::Tc
        } else if script.eq_ignore_ascii_case("cjk-jp") {
            Self::Jp
        } else if script.eq_ignore_ascii_case("cjk-kr") {
            Self::Kr
        } else {
            Self::Sc
        }
    }

    fn probe_chars(self) -> &'static [char] {
        match self {
            Self::Sc => &['中', '国', '文'],
            Self::Tc => &['繁', '體', '中'],
            Self::Jp => &['あ', '漢', '中'],
            Self::Kr => &['한', '글', '中'],
        }
    }
}

/// A standalone SFNT OS CJK face ready for `docx_layout`, `ooxml_text`, `pptx_render`, and Vello.
pub struct LoadedSystemFace {
    pub blob: Blob<u8>,
    pub bold: bool,
    pub italic: bool,
}

#[derive(Clone)]
struct ResolvedFace {
    path: PathBuf,
    face_index: u32,
    bold: bool,
    italic: bool,
    handle_family: String,
}

enum CachedSfnt {
    Missing,
    Loaded { blob: WeakBlob<u8>, bold: bool, italic: bool },
}

fn sfnt_cache() -> &'static Mutex<HashMap<(PathBuf, u32), CachedSfnt>> {
    static CACHE: OnceLock<Mutex<HashMap<(PathBuf, u32), CachedSfnt>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn resolved_cache() -> &'static Mutex<HashMap<(CjkScript, bool, bool), Option<ResolvedFace>>> {
    static CACHE: OnceLock<Mutex<HashMap<(CjkScript, bool, bool), Option<ResolvedFace>>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn handle_specs() -> &'static Mutex<HashMap<String, (PathBuf, u32)>> {
    static SPECS: OnceLock<Mutex<HashMap<String, (PathBuf, u32)>>> = OnceLock::new();
    SPECS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Resolves an OS system CJK fallback `FontFaceHandle` for `(family, script, bold)`.
/// Runs lazily on first CJK script request; never touches disk for ASCII-only documents.
pub fn resolve_handle(family: &str, script: &str, bold: bool) -> Option<FontFaceHandle> {
    let script = CjkScript::from_tag(script);
    let serif = is_serif_cjk_family(family);
    let key = (script, serif, bold);
    let cached = {
        let guard = resolved_cache().lock().unwrap_or_else(|e| e.into_inner());
        guard.get(&key).cloned()
    };
    let (spec, seed_blob) = match cached {
        Some(hit) => (hit?, None),
        None => {
            let found = discover_face(script, serif, bold);
            let mut guard = resolved_cache().lock().unwrap_or_else(|e| e.into_inner());
            guard.insert(key, found.as_ref().map(|(s, _)| s.clone()));
            let (spec, blob) = found?;
            (spec, Some(blob))
        }
    };
    {
        let mut specs = handle_specs().lock().unwrap_or_else(|e| e.into_inner());
        specs.insert(spec.handle_family.clone(), (spec.path.clone(), spec.face_index));
    }
    let path = spec.path.clone();
    let face_index = spec.face_index;
    // Holding `seed_blob` inside this short-lived handle keeps the weak cache entry live across
    // the immediate `FontPacks::load_blob` call without reading or unpacking the font file twice;
    // once the handle and all documents drop, the weak entry releases RAM automatically.
    Some(FontFaceHandle::new(spec.handle_family, spec.bold, spec.italic, move || {
        if let Some(blob) = &seed_blob {
            return Ok(blob.data().to_vec());
        }
        load_sfnt_face(&path, face_index).map(|face| face.blob.data().to_vec()).ok_or_else(|| {
            FontError::InvalidFontData(format!("system CJK face {}#{face_index} is unavailable", path.display()))
        })
    }))
}

/// Zero-copy shared `Blob<u8>` lookup for handles returned by [`resolve_handle`].
pub fn load_blob_for_handle(handle: &FontFaceHandle) -> Option<Blob<u8>> {
    if !handle.family.starts_with(HANDLE_PREFIX) {
        return None;
    }
    let (path, face_index) = {
        let specs = handle_specs().lock().unwrap_or_else(|e| e.into_inner());
        specs.get(&handle.family).cloned()?
    };
    load_sfnt_face(&path, face_index).map(|face| face.blob)
}

/// Loads the next readable OS CJK fallback face starting at `*cursor`, advancing `*cursor`.
/// Used by Excel's per-character fallback when a rare glyph is missing from the primary face.
pub fn load_fallback_at(cursor: &mut usize) -> Option<LoadedSystemFace> {
    let paths = all_fallback_paths();
    while *cursor < paths.len() {
        let path = &paths[*cursor];
        *cursor += 1;
        if !path.is_file() {
            continue;
        }
        let Ok(raw) = std::fs::read(path) else { continue };
        let Some(face_index) = pick_face_in_bytes(&raw, CjkScript::Sc, false) else {
            continue;
        };
        if let Some(loaded) = load_sfnt_from_bytes(path, face_index, &raw) {
            return Some(loaded);
        }
    }
    None
}

fn discover_face(script: CjkScript, serif: bool, bold: bool) -> Option<(ResolvedFace, Blob<u8>)> {
    for path in candidate_paths(script, serif, bold) {
        if !path.is_file() {
            continue;
        }
        let Ok(raw) = std::fs::read(&path) else { continue };
        let Some(face_index) = pick_face_in_bytes(&raw, script, bold) else {
            continue;
        };
        let Some(loaded) = load_sfnt_from_bytes(&path, face_index, &raw) else {
            continue;
        };
        let handle_family = format!("{HANDLE_PREFIX}{}#{face_index}", path.display());
        let spec = ResolvedFace { path, face_index, bold: loaded.bold, italic: loaded.italic, handle_family };
        return Some((spec, loaded.blob));
    }
    None
}

fn load_sfnt_face(path: &Path, face_index: u32) -> Option<LoadedSystemFace> {
    let key = (path.to_path_buf(), face_index);
    {
        let cache = sfnt_cache().lock().unwrap_or_else(|e| e.into_inner());
        match cache.get(&key) {
            Some(CachedSfnt::Missing) => return None,
            Some(CachedSfnt::Loaded { blob, bold, italic }) => {
                if let Some(live) = blob.upgrade() {
                    return Some(LoadedSystemFace { blob: live, bold: *bold, italic: *italic });
                }
            }
            None => {}
        }
    }
    match std::fs::read(path) {
        Ok(bytes) => load_sfnt_from_bytes(path, face_index, &bytes),
        Err(_) => {
            sfnt_cache().lock().unwrap_or_else(|e| e.into_inner()).insert(key, CachedSfnt::Missing);
            None
        }
    }
}

fn load_sfnt_from_bytes(path: &Path, face_index: u32, raw: &[u8]) -> Option<LoadedSystemFace> {
    let key = (path.to_path_buf(), face_index);
    {
        let cache = sfnt_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(CachedSfnt::Loaded { blob, bold, italic }) = cache.get(&key)
            && let Some(live) = blob.upgrade()
        {
            return Some(LoadedSystemFace { blob: live, bold: *bold, italic: *italic });
        }
    }
    let sfnt = extract_standalone_sfnt(raw, face_index);
    let parsed_style = sfnt.as_ref().and_then(|bytes| {
        let face = ttf_parser::Face::parse(bytes, 0).ok()?;
        Some((face.is_bold() || face.weight().to_number() >= 600, face.is_italic()))
    });
    let mut cache = sfnt_cache().lock().unwrap_or_else(|e| e.into_inner());
    if cache.len() >= PRUNE_THRESHOLD {
        cache.retain(|_, entry| match entry {
            CachedSfnt::Missing => true,
            CachedSfnt::Loaded { blob, .. } => blob.upgrade().is_some(),
        });
    }
    match (sfnt, parsed_style) {
        (Some(bytes), Some((bold, italic))) => {
            if let Some(CachedSfnt::Loaded { blob, bold: b, italic: i }) = cache.get(&key)
                && let Some(live) = blob.upgrade()
            {
                return Some(LoadedSystemFace { blob: live, bold: *b, italic: *i });
            }
            let blob = Blob::from(bytes);
            cache.insert(key, CachedSfnt::Loaded { blob: blob.downgrade(), bold, italic });
            Some(LoadedSystemFace { blob, bold, italic })
        }
        _ => {
            cache.insert(key, CachedSfnt::Missing);
            None
        }
    }
}

fn pick_face_in_bytes(raw: &[u8], script: CjkScript, bold: bool) -> Option<u32> {
    if raw.len() < 12 {
        return None;
    }
    let count = if raw.starts_with(b"ttcf") { ttf_parser::fonts_in_collection(raw).unwrap_or(0) } else { 1 };
    if count == 0 {
        return None;
    }
    let target_weight = if bold { 700i32 } else { 400i32 };
    let probes = script.probe_chars();
    let mut best: Option<(i32, u32)> = None;
    for index in 0..count {
        let Ok(face) = ttf_parser::Face::parse(raw, index) else { continue };
        let covers_primary = probes.first().is_some_and(|&ch| face.glyph_index(ch).is_some_and(|g| g.0 != 0));
        let covers_any = covers_primary || probes.iter().skip(1).any(|&ch| face.glyph_index(ch).is_some_and(|g| g.0 != 0));
        if !covers_any {
            continue;
        }
        let mut score = if covers_primary { 40 } else { 0 } + score_face_names(&face, script);
        if face.is_italic() {
            score -= 60;
        }
        let weight = i32::from(face.weight().to_number());
        score += 30 - ((weight - target_weight).abs() / 25).min(30);
        if best.is_none_or(|(best_score, _)| score > best_score) {
            best = Some((score, index));
        }
    }
    best.map(|(_, index)| index)
}

fn score_face_names(face: &ttf_parser::Face<'_>, script: CjkScript) -> i32 {
    let mut combined = String::new();
    for name in face.names() {
        if !matches!(name.name_id, name_id::FAMILY | name_id::TYPOGRAPHIC_FAMILY | name_id::FULL_NAME | name_id::POST_SCRIPT_NAME) {
            continue;
        }
        let text = if name.is_unicode() {
            name.to_string()
        } else if name.platform_id == PlatformId::Macintosh && name.encoding_id == 0 && name.name.is_ascii() {
            std::str::from_utf8(name.name).ok().map(str::to_owned)
        } else {
            None
        };
        if let Some(text) = text {
            combined.push(' ');
            combined.push_str(&text.to_ascii_lowercase());
        }
    }
    if combined.is_empty() {
        return 0;
    }
    let mut score = match script {
        CjkScript::Sc => {
            let pos = [" sc", "-sc", "sc-", "cjksc", "hans", "gb", "yahei", "simsun", "dengxian", "cn"].iter().any(|&n| combined.contains(n));
            let neg = [" tc", "-tc", " hk", "-hk", " jp", "-jp", " kr", "-kr"].iter().any(|&n| combined.contains(n));
            if pos { 100 } else { 0 } - if neg { 40 } else { 0 }
        }
        CjkScript::Tc => {
            let pos = [" tc", "-tc", "tc-", "cjktc", "hant", "jhenghei", "mingliu", " hk"].iter().any(|&n| combined.contains(n));
            let neg = [" jp", "-jp", " kr", "-kr"].iter().any(|&n| combined.contains(n));
            if pos { 100 } else { 0 } - if neg { 40 } else { 0 }
        }
        CjkScript::Jp => {
            let pos = [" jp", "-jp", "jp-", "cjkjp", "gothic", "mincho", "meiryo", "yu "].iter().any(|&n| combined.contains(n));
            let neg = [" kr", "-kr", " tc", "-tc", " hk"].iter().any(|&n| combined.contains(n));
            if pos { 100 } else { 0 } - if neg { 40 } else { 0 }
        }
        CjkScript::Kr => {
            let pos = [" kr", "-kr", "kr-", "cjkkr", "malgun", "gothicneo", "nanum", "gulim"].iter().any(|&n| combined.contains(n));
            let neg = [" jp", "-jp", " tc", "-tc", " sc"].iter().any(|&n| combined.contains(n));
            if pos { 100 } else { 0 } - if neg { 40 } else { 0 }
        }
    };
    if combined.contains(" ui") || combined.contains("mono") {
        score -= 20;
    }
    score
}

/// Extracts a standalone SFNT (`.ttf` / `.otf`) for `face_index` from raw font bytes (unpacking
/// `.ttc` TrueType Collections when needed) and validates required tables (`head`, `hhea`, `OS/2`)
/// and the 32 MiB per-font ceiling.
fn extract_standalone_sfnt(raw: &[u8], face_index: u32) -> Option<Vec<u8>> {
    if !raw.starts_with(b"ttcf") {
        if face_index != 0 || raw.len() > MAX_SFNT_BYTES || !has_required_sfnt_tables(raw, 0) {
            return None;
        }
        return Some(raw.to_vec());
    }
    let num_fonts = read_be_u32(raw, 8)?;
    if face_index >= num_fonts {
        return None;
    }
    let offset_pos = 12usize.checked_add(usize::try_from(face_index).ok()?.checked_mul(4)?)?;
    let dir_offset = read_be_u32(raw, offset_pos)? as usize;
    if !has_required_sfnt_tables(raw, dir_offset) {
        return None;
    }
    let num_tables = usize::from(read_be_u16(raw, dir_offset.checked_add(4)?)?);
    let records_start = dir_offset.checked_add(12)?;
    let records_len = num_tables.checked_mul(16)?;
    if records_start.checked_add(records_len)? > raw.len() {
        return None;
    }
    let mut total_len = 12usize.checked_add(records_len)?;
    let mut tables = Vec::with_capacity(num_tables);
    for i in 0..num_tables {
        let rec = records_start + i * 16;
        let offset = read_be_u32(raw, rec + 8)? as usize;
        let length = read_be_u32(raw, rec + 12)? as usize;
        if offset.checked_add(length)? > raw.len() {
            return None;
        }
        let padded = length.checked_add(3)? & !3;
        tables.push((rec, offset, length, total_len));
        total_len = total_len.checked_add(padded)?;
        if total_len > MAX_SFNT_BYTES {
            return None;
        }
    }
    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(&raw[dir_offset..dir_offset + 12]);
    for &(rec, _, length, new_offset) in &tables {
        out.extend_from_slice(&raw[rec..rec + 8]);
        out.extend_from_slice(&u32::try_from(new_offset).ok()?.to_be_bytes());
        out.extend_from_slice(&u32::try_from(length).ok()?.to_be_bytes());
    }
    for &(_, offset, length, _) in &tables {
        out.extend_from_slice(&raw[offset..offset + length]);
        let rem = length & 3;
        let pad = if rem == 0 { 0 } else { 4 - rem };
        out.extend_from_slice(&[0u8; 3][..pad]);
    }
    Some(out)
}

fn has_required_sfnt_tables(raw: &[u8], dir_offset: usize) -> bool {
    let Some(magic_end) = dir_offset.checked_add(4) else { return false };
    let Some(magic) = raw.get(dir_offset..magic_end) else { return false };
    if magic != [0, 1, 0, 0] && magic != b"OTTO" && magic != b"true" {
        return false;
    }
    let Some(num_tables) = read_be_u16(raw, magic_end).map(usize::from) else { return false };
    let Some(records_start) = dir_offset.checked_add(12) else { return false };
    let Some(records_end) = num_tables.checked_mul(16).and_then(|n| records_start.checked_add(n)) else {
        return false;
    };
    if records_end > raw.len() {
        return false;
    }
    let (mut head, mut hhea, mut os2) = (false, false, false);
    for i in 0..num_tables {
        let rec = records_start + i * 16;
        match &raw[rec..rec + 4] {
            b"head" => head = true,
            b"hhea" => hhea = true,
            b"OS/2" => os2 = true,
            _ => {}
        }
    }
    head && hhea && os2
}

fn read_be_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    let slice = bytes.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_be_bytes([slice[0], slice[1]]))
}

fn read_be_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn is_serif_cjk_family(family: &str) -> bool {
    let lower = family.trim().to_lowercase();
    [
        "simsun", "nsimsun", "fangsong", "kaiti", "songti", "stsong", "stfangsong", "stkaiti",
        "mingliu", "pmingliu", "dfkai-sb", "mincho", "batang", "noto serif cjk", "noto serif sc",
        "noto serif tc", "source han serif", "宋体", "新宋体", "仿宋", "楷体", "新細明體",
        "細明體", "標楷體", "明朝", "바탕",
    ]
    .iter()
    .any(|&needle| lower.contains(needle))
}

fn all_fallback_paths() -> &'static [PathBuf] {
    static PATHS: OnceLock<Vec<PathBuf>> = OnceLock::new();
    PATHS.get_or_init(|| {
        let mut out = Vec::new();
        for script in [CjkScript::Sc, CjkScript::Tc, CjkScript::Jp, CjkScript::Kr] {
            for path in candidate_paths(script, false, false) {
                if !out.contains(&path) {
                    out.push(path);
                }
            }
        }
        out
    })
}

#[cfg(target_os = "windows")]
fn candidate_paths(script: CjkScript, serif: bool, bold: bool) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(root) = std::env::var_os("SystemRoot").or_else(|| std::env::var_os("WINDIR")) {
        dirs.push(PathBuf::from(root).join("Fonts"));
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        dirs.push(PathBuf::from(local).join("Microsoft").join("Windows").join("Fonts"));
    }
    let names: &[&str] = match (script, serif, bold) {
        (CjkScript::Sc, true, _) => &[
            "simsun.ttc", "simfang.ttf", "simkai.ttf", "msyh.ttc", "Deng.ttf", "simhei.ttf",
            "msjh.ttc", "NotoSerifCJK-Regular.ttc", "NotoSansCJK-Regular.ttc", "YuGothR.ttc",
        ],
        (CjkScript::Sc, false, true) => &[
            "msyhbd.ttc", "Dengb.ttf", "msyh.ttc", "Deng.ttf", "simhei.ttf", "simsun.ttc",
            "msjh.ttc", "NotoSansCJK-Bold.ttc", "NotoSansCJK-Regular.ttc", "YuGothR.ttc",
        ],
        (CjkScript::Sc, false, false) => &[
            "msyh.ttc", "Deng.ttf", "simhei.ttf", "simsun.ttc", "msjh.ttc",
            "NotoSansCJK-Regular.ttc", "NotoSansSC-Regular.otf", "NotoSansSC-Regular.ttf",
            "YuGothR.ttc", "malgun.ttf",
        ],
        (CjkScript::Tc, _, true) => &["msjhbd.ttc", "msjh.ttc", "mingliub.ttc", "msyhbd.ttc", "msyh.ttc", "simsun.ttc"],
        (CjkScript::Tc, _, false) => &["msjh.ttc", "mingliub.ttc", "msyh.ttc", "simsun.ttc", "Deng.ttf", "simhei.ttf"],
        (CjkScript::Jp, _, true) => &["YuGothB.ttc", "meiryob.ttc", "YuGothR.ttc", "meiryo.ttc", "msgothic.ttc", "msyh.ttc"],
        (CjkScript::Jp, _, false) => &["YuGothR.ttc", "meiryo.ttc", "msgothic.ttc", "msyh.ttc", "simsun.ttc"],
        (CjkScript::Kr, _, true) => &["malgunbd.ttf", "malgun.ttf", "gulim.ttc", "batang.ttc", "msyh.ttc"],
        (CjkScript::Kr, _, false) => &["malgun.ttf", "gulim.ttc", "batang.ttc", "msyh.ttc"],
    };
    let mut out = Vec::with_capacity(dirs.len() * names.len());
    for name in names {
        for dir in &dirs {
            out.push(dir.join(name));
        }
    }
    out
}

#[cfg(target_os = "macos")]
fn macos_assets_pingfang() -> Option<&'static PathBuf> {
    static FOUND: OnceLock<Option<PathBuf>> = OnceLock::new();
    FOUND
        .get_or_init(|| {
            for asset_dir in [
                "/System/Library/AssetsV2/com_apple_MobileAsset_Font8",
                "/System/Library/AssetsV2/com_apple_MobileAsset_Font7",
            ] {
                let Ok(entries) = std::fs::read_dir(asset_dir) else { continue };
                for entry in entries.flatten().take(64) {
                    let candidate = entry.path().join("AssetData").join("PingFang.ttc");
                    if candidate.is_file() {
                        return Some(candidate);
                    }
                }
            }
            None
        })
        .as_ref()
}

#[cfg(target_os = "macos")]
fn candidate_paths(script: CjkScript, serif: bool, bold: bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let push_pingfang = |list: &mut Vec<PathBuf>| {
        list.push(PathBuf::from("/System/Library/Fonts/PingFang.ttc"));
        list.push(PathBuf::from("/System/Library/Fonts/Supplemental/PingFang.ttc"));
        if let Some(asset) = macos_assets_pingfang() {
            list.push(asset.clone());
        }
    };
    match script {
        CjkScript::Sc | CjkScript::Tc => {
            if serif {
                out.push(PathBuf::from("/System/Library/Fonts/Supplemental/Songti.ttc"));
            }
            push_pingfang(&mut out);
            out.push(PathBuf::from("/System/Library/Fonts/Hiragino Sans GB.ttc"));
            out.push(PathBuf::from("/System/Library/Fonts/STHeiti Medium.ttc"));
            out.push(PathBuf::from("/System/Library/Fonts/STHeiti Light.ttc"));
            if !serif {
                out.push(PathBuf::from("/System/Library/Fonts/Supplemental/Songti.ttc"));
            }
            out.push(PathBuf::from("/System/Library/Fonts/Supplemental/Arial Unicode.ttf"));
            out.push(PathBuf::from("/System/Library/Fonts/AppleSDGothicNeo.ttc"));
        }
        CjkScript::Jp => {
            if bold {
                out.push(PathBuf::from("/System/Library/Fonts/ヒラギノ角ゴシック W6.ttc"));
                out.push(PathBuf::from("/System/Library/Fonts/ヒラギノ角ゴシック W3.ttc"));
            } else {
                out.push(PathBuf::from("/System/Library/Fonts/ヒラギノ角ゴシック W3.ttc"));
                out.push(PathBuf::from("/System/Library/Fonts/ヒラギノ角ゴシック W6.ttc"));
            }
            out.push(PathBuf::from("/System/Library/Fonts/Hiragino Sans GB.ttc"));
            push_pingfang(&mut out);
            out.push(PathBuf::from("/System/Library/Fonts/Supplemental/Arial Unicode.ttf"));
        }
        CjkScript::Kr => {
            out.push(PathBuf::from("/System/Library/Fonts/AppleSDGothicNeo.ttc"));
            push_pingfang(&mut out);
            out.push(PathBuf::from("/System/Library/Fonts/Hiragino Sans GB.ttc"));
            out.push(PathBuf::from("/System/Library/Fonts/Supplemental/Arial Unicode.ttf"));
        }
    }
    out
}

#[cfg(target_os = "linux")]
fn linux_scanned_cjk_paths() -> &'static [PathBuf] {
    static SCANNED: OnceLock<Vec<PathBuf>> = OnceLock::new();
    SCANNED.get_or_init(|| {
        let mut roots = Vec::new();
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
            roots.push(PathBuf::from(xdg).join("fonts"));
        } else if let Some(home) = std::env::var_os("HOME") {
            roots.push(PathBuf::from(home).join(".local").join("share").join("fonts"));
        }
        roots.push(PathBuf::from("/usr/local/share/fonts"));
        roots.push(PathBuf::from("/usr/share/fonts"));
        let mut found = Vec::new();
        let mut visited = 0usize;
        for root in roots {
            scan_cjk_dir(&root, 0, &mut visited, &mut found);
            if visited >= 2048 || found.len() >= 16 {
                break;
            }
        }
        found
    })
}

#[cfg(target_os = "linux")]
fn scan_cjk_dir(dir: &Path, depth: usize, visited: &mut usize, out: &mut Vec<PathBuf>) {
    if depth > 4 || *visited >= 2048 || out.len() >= 16 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        *visited += 1;
        if *visited >= 2048 || out.len() >= 16 {
            return;
        }
        let path = entry.path();
        if path.is_dir() {
            scan_cjk_dir(&path, depth + 1, visited, out);
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
        let lower = name.to_ascii_lowercase();
        let is_font = lower.ends_with(".ttc") || lower.ends_with(".otf") || lower.ends_with(".ttf");
        if !is_font {
            continue;
        }
        let looks_cjk = [
            "cjk", "notosanssc", "notoserifsc", "notosanstc", "notosansjp", "notosanskr",
            "sourcehan", "wqy", "wenquanyi", "uming", "ukai", "droidsansfallback",
            "sarasa", "pingfang", "yahei", "simsun", "simhei", "nanum", "ipag", "ipam",
        ]
        .iter()
        .any(|&needle| lower.contains(needle));
        if looks_cjk && !out.contains(&path) {
            out.push(path);
        }
    }
}

#[cfg(target_os = "linux")]
fn candidate_paths(script: CjkScript, serif: bool, bold: bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut push_all = |paths: &[&str]| out.extend(paths.iter().map(PathBuf::from));
    if serif {
        if bold {
            push_all(&[
                "/usr/share/fonts/opentype/noto/NotoSerifCJK-Bold.ttc",
                "/usr/share/fonts/noto-cjk/NotoSerifCJK-Bold.ttc",
                "/usr/share/fonts/google-noto-cjk/NotoSerifCJK-Bold.ttc",
                "/usr/share/fonts/google-noto-serif-cjk-fonts/NotoSerifCJK-Bold.ttc",
            ]);
        }
        push_all(&[
            "/usr/share/fonts/opentype/noto/NotoSerifCJK-Regular.ttc",
            "/usr/share/fonts/noto-cjk/NotoSerifCJK-Regular.ttc",
            "/usr/share/fonts/google-noto-cjk/NotoSerifCJK-Regular.ttc",
            "/usr/share/fonts/google-noto-serif-cjk-fonts/NotoSerifCJK-Regular.ttc",
            "/usr/share/fonts/truetype/arphic/uming.ttc",
            "/usr/share/fonts/opentype/arphic/uming.ttc",
            "/usr/share/fonts/cjkuni-uming/uming.ttc",
        ]);
    }
    if bold {
        push_all(&[
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Bold.ttc",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Bold.ttc",
            "/usr/share/fonts/google-noto-cjk/NotoSansCJK-Bold.ttc",
            "/usr/share/fonts/google-noto-sans-cjk-fonts/NotoSansCJK-Bold.ttc",
        ]);
    }
    push_all(&[
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/google-noto-sans-cjk-fonts/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
    ]);
    let script_specific: &[&str] = match script {
        CjkScript::Sc => &[
            "/usr/share/fonts/opentype/noto/NotoSansCJKsc-Regular.otf",
            "/usr/share/fonts/noto-cjk/NotoSansCJKsc-Regular.otf",
            "/usr/share/fonts/google-noto-cjk/NotoSansCJKsc-Regular.otf",
            "/usr/share/fonts/adobe-source-han-sans/SourceHanSansCN-Regular.otf",
            "/usr/share/fonts/opentype/source-han-sans/SourceHanSansCN-Regular.otf",
        ],
        CjkScript::Tc => &[
            "/usr/share/fonts/opentype/noto/NotoSansCJKtc-Regular.otf",
            "/usr/share/fonts/noto-cjk/NotoSansCJKtc-Regular.otf",
            "/usr/share/fonts/google-noto-cjk/NotoSansCJKtc-Regular.otf",
        ],
        CjkScript::Jp => &[
            "/usr/share/fonts/opentype/noto/NotoSansCJKjp-Regular.otf",
            "/usr/share/fonts/noto-cjk/NotoSansCJKjp-Regular.otf",
            "/usr/share/fonts/google-noto-cjk/NotoSansCJKjp-Regular.otf",
        ],
        CjkScript::Kr => &[
            "/usr/share/fonts/opentype/noto/NotoSansCJKkr-Regular.otf",
            "/usr/share/fonts/noto-cjk/NotoSansCJKkr-Regular.otf",
            "/usr/share/fonts/google-noto-cjk/NotoSansCJKkr-Regular.otf",
        ],
    };
    push_all(script_specific);
    push_all(&[
        "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
        "/usr/share/fonts/wenquanyi/wqy-zenhei/wqy-zenhei.ttc",
        "/usr/share/fonts/wqy-zenhei/wqy-zenhei.ttc",
        "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
        "/usr/share/fonts/wenquanyi/wqy-microhei/wqy-microhei.ttc",
        "/usr/share/fonts/truetype/arphic/uming.ttc",
        "/usr/share/fonts/opentype/arphic/uming.ttc",
        "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf",
    ]);
    if !out.iter().any(|p| p.is_file()) {
        out.extend(linux_scanned_cjk_paths().iter().cloned());
    }
    out
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn candidate_paths(_script: CjkScript, _serif: bool, _bold: bool) -> Vec<PathBuf> {
    Vec::new()
}