//! PowerPoint (`presentation.worker.ts`): the deck opens with no faces of its own, every family it
//! names is registered with the face PowerPoint would draw it with (`presentationFace`), and each
//! slide is laid out and becomes a scene on request. Embedded media stays compact in the opened
//! package and decodes lazily on slide render into a bounded `16 MiB` decoded-RGBA LRU. After
//! BetterOffice's native viewer (`pptx_editing.rs`, Apache-2.0).

mod paint;
mod scene;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use betteroffice_fonts::{FontSource, LastResortOffice};
use betteroffice_pptx::{GraphicFrameData, OpenOptions, PptxPackage, Presentation, ShapeNode, TextBody};
use serde_json::Value;
use vello::peniko::{Blob, FontData, ImageData};

use crate::PageInfo;
use crate::fonts::FontPacks;
use crate::media::{DECODED_IMAGE_CACHE_BYTES, DecodedImageCache, decode_image};
use crate::shared::PageScene;

/// Px per English Metric Unit: a slide's size from its EMU.
const EMU_PER_PX: f64 = 9525.0;

pub struct Pptx {
    deck: Presentation,
    fonts: HashMap<u32, FontData>,
    /// Index from asset `part_path` into `self.deck.package().media` (zero encoded-byte copy).
    media_index: HashMap<String, usize>,
    /// Bounded lazy decoded-RGBA8 LRU (`16 MiB`) populated only as slides render.
    decoded_images: RefCell<DecodedImageCache>,
    label: Option<FontData>,
    pages: Vec<PageInfo>,
    /// The deck holds Chinese, Japanese or Korean text.
    pub wants_cjk: bool,
}

impl Pptx {
    pub fn open(bytes: &[u8], packs: &FontPacks) -> Result<Pptx> {
        let mut deck = Presentation::open_with_options(bytes, &OpenOptions { font_source: FontSource::Backstop, ..OpenOptions::default() })?;
        let (families, cjk_scripts) = {
            let pkg = deck.package();
            let mut families = Vec::new();
            collect_package_families(pkg, &mut families);
            (families, package_cjk_scripts(pkg))
        };
        let mut fonts = HashMap::new();
        for family in families.iter().map(String::as_str).chain(["Calibri", "Arial"]) {
            for (bold, italic) in [(false, false), (true, false), (false, true), (true, true)] {
                if let Some((_, blob)) = packs.face_blob(family, bold, italic, LastResortOffice::PowerPoint)
                    && let Ok(id) = deck.register_font(family, bold, italic, blob.data())
                {
                    fonts.insert(id, FontData::new(blob, 0));
                }
            }
        }
        let wants_cjk = !cjk_scripts.is_empty();
        let mut scripts: Vec<&str> = vec!["arabic", "hebrew"];
        scripts.extend_from_slice(&cjk_scripts);
        if packs.has_cjk() {
            for script in ["cjk-sc", "cjk-tc", "cjk-jp", "cjk-kr"] {
                if !scripts.contains(&script) {
                    scripts.push(script);
                }
            }
        }
        let mut seen_fallbacks: HashSet<(String, bool, bool)> = HashSet::new();
        for handle in scripts.into_iter().flat_map(|s| [false, true].map(|bold| packs.script_face(s, bold))).flatten() {
            if !seen_fallbacks.insert((handle.family.clone(), handle.bold, handle.italic)) {
                continue;
            }
            if let Some(blob) = packs.load_blob(&handle)
                && let Ok(id) = deck.register_fallback_font(&handle.family, handle.bold, handle.italic, blob.data())
            {
                fonts.insert(id, FontData::new(blob, 0));
            }
        }
        let label = packs.face_blob("Arial", false, false, LastResortOffice::PowerPoint).map(|(_, blob)| FontData::new(blob, 0));
        let snapshot = deck.snapshot().context("snapshot opened PPTX")?;
        let (width, height) = (snapshot.width_emu as f64 / EMU_PER_PX, snapshot.height_emu as f64 / EMU_PER_PX);
        let pages = deck.slides().iter().map(|s| PageInfo { width, height, hidden: s.hidden == Some(true), notes: s.notes.trim().to_owned() }).collect();
        let media_index = deck.package().media.iter().enumerate().map(|(i, part)| (part.part_path.clone(), i)).collect();
        let decoded_images = RefCell::new(DecodedImageCache::new(DECODED_IMAGE_CACHE_BYTES));
        Ok(Pptx { deck, fonts, media_index, decoded_images, label, pages, wants_cjk })
    }

    pub fn pages(&self) -> Vec<PageInfo> {
        self.pages.clone()
    }

    pub fn scene(&self, slide: usize) -> Result<PageScene> {
        let rendered = self.deck.render_slide(slide).with_context(|| format!("layout slide {}", slide + 1))?;
        let media = &self.deck.package().media;
        let images = |asset: &str, effects: &[pptx_render::ImageEffect]| -> Result<ImageData, String> {
            let Some(&idx) = self.media_index.get(asset) else {
                return Err(format!("image asset {asset} is missing"));
            };
            let part = &media[idx];
            let mut image = self.decoded_images.borrow_mut().get_or_decode(asset, || decode_image(&part.bytes, &part.part_path))?;
            if !effects.is_empty() {
                let mut pixels = image.data.data().to_vec();
                pptx_render::apply_image_effects(&mut pixels, effects);
                image.data = Blob::from(pixels);
            }
            Ok(image)
        };
        let resources = scene::Resources { fonts: &self.fonts, images: &images, label: self.label.as_ref() };
        scene::translate_slide(&rendered.display_list, &resources).map_err(anyhow::Error::msg)
    }
}

const FONT_FAMILY_KEYS: &[&str] = &["typeface", "latin", "fontFamily", "family", "font", "ea", "cs"];

fn collect_package_families(pkg: &PptxPackage, out: &mut Vec<String>) {
    for value in [
        serde_json::to_value(&pkg.presentation),
        serde_json::to_value(&pkg.slides),
        serde_json::to_value(&pkg.layouts),
        serde_json::to_value(&pkg.masters),
        serde_json::to_value(&pkg.themes),
        serde_json::to_value(&pkg.charts),
        serde_json::to_value(&pkg.diagram_drawings),
    ]
    .into_iter()
    .flatten()
    {
        collect_families(&value, out);
        if out.len() >= 64 {
            break;
        }
    }
}

/// Every family a deck names (`typeface`, `latin`, `fontFamily`...), theme references left out,
/// in the order met.
fn collect_families(root: &Value, out: &mut Vec<String>) {
    let mut stack = vec![(None, root)];
    while let Some((key, v)) = stack.pop() {
        if let (Some(k), Some(name)) = (key, v.as_str())
            && FONT_FAMILY_KEYS.contains(&k)
        {
            let name = name.trim();
            if !name.is_empty() && !name.starts_with('+') && !out.iter().any(|f| f.eq_ignore_ascii_case(name)) && out.len() < 64 {
                out.push(name.to_owned());
            }
        }
        match v {
            Value::Object(map) => stack.extend(map.iter().rev().map(|(k, v)| (Some(k.as_str()), v))),
            Value::Array(items) => stack.extend(items.iter().rev().map(|v| (None, v))),
            _ => {}
        }
    }
}

#[derive(Default)]
struct CjkHits {
    sc: bool,
    tc: bool,
    jp: bool,
    kr: bool,
}

/// Detects which CJK scripts (`cjk-sc`, `cjk-tc`, `cjk-jp`, `cjk-kr`) appear in actual deck text
/// across slides, notes, tables, layouts, masters, SmartArt drawings, and charts without matching
/// East Asian font family names in theme metadata.
fn package_cjk_scripts(pkg: &PptxPackage) -> Vec<&'static str> {
    let mut hits = CjkHits::default();
    for slide in &pkg.slides {
        scan_shapes(&slide.shapes, &mut hits);
        scan_text(&slide.notes, None, &mut hits);
    }
    for layout in &pkg.layouts {
        scan_shapes(&layout.shapes, &mut hits);
    }
    for master in &pkg.masters {
        scan_shapes(&master.shapes, &mut hits);
    }
    for diagram in &pkg.diagram_drawings {
        scan_shapes(&diagram.shapes, &mut hits);
    }
    if !pkg.charts.is_empty()
        && let Ok(charts) = serde_json::to_value(&pkg.charts)
    {
        scan_json_text(&charts, &mut hits);
    }
    let mut scripts = Vec::new();
    if hits.sc {
        scripts.push("cjk-sc");
    }
    if hits.tc {
        scripts.push("cjk-tc");
    }
    if hits.jp {
        scripts.push("cjk-jp");
    }
    if hits.kr {
        scripts.push("cjk-kr");
    }
    scripts
}

fn scan_shapes(shapes: &[ShapeNode], hits: &mut CjkHits) {
    for node in shapes {
        match node {
            ShapeNode::Shape(shape) => {
                if let Some(body) = &shape.text {
                    scan_text_body(body, hits);
                }
            }
            ShapeNode::GraphicFrame(frame) => {
                if let GraphicFrameData::Table(table) = &frame.data {
                    for row in &table.rows {
                        for cell in &row.cells {
                            scan_text_body(&cell.text, hits);
                        }
                    }
                }
            }
            ShapeNode::Group(group) => scan_shapes(&group.children, hits),
            ShapeNode::Picture(_) => {}
        }
    }
}

fn scan_text_body(body: &TextBody, hits: &mut CjkHits) {
    for paragraph in &body.paragraphs {
        for run in &paragraph.runs {
            scan_text(&run.text, run.properties.language.as_deref(), hits);
        }
    }
}

fn scan_json_text(root: &Value, hits: &mut CjkHits) {
    let mut stack = vec![(None, root)];
    while let Some((key, value)) = stack.pop() {
        match value {
            Value::String(s) => {
                if key.is_none_or(|k| !FONT_FAMILY_KEYS.contains(&k)) {
                    scan_text(s, None, hits);
                }
            }
            Value::Object(map) => stack.extend(map.iter().rev().map(|(k, v)| (Some(k.as_str()), v))),
            Value::Array(items) => stack.extend(items.iter().rev().map(|v| (None, v))),
            _ => {}
        }
    }
}

fn scan_text(text: &str, lang: Option<&str>, hits: &mut CjkHits) {
    if text.is_ascii() {
        return;
    }
    let mut han = false;
    for ch in text.chars() {
        match ch as u32 {
            0x3040..=0x30FF | 0x31F0..=0x31FF | 0xFF66..=0xFF9F => hits.jp = true,
            0x1100..=0x11FF | 0x3130..=0x318F | 0xA960..=0xA97F | 0xAC00..=0xD7FF | 0xFFA0..=0xFFDC => {
                hits.kr = true;
            }
            0x2E80..=0x303F
            | 0x3100..=0x312F
            | 0x31A0..=0x31BF
            | 0x3200..=0x9FFF
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE6F
            | 0xFF00..=0xFFEF
            | 0x20000..=0x3FFFF => han = true,
            _ => {}
        }
    }
    if han {
        match lang.and_then(ooxml_text::han_script_for_language) {
            Some("cjk-tc") => hits.tc = true,
            Some("cjk-jp") => hits.jp = true,
            Some("cjk-kr") => hits.kr = true,
            _ => hits.sc = true,
        }
    }
}
