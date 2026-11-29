//! One dedicated worker thread per open Office document (8 MiB stack for Word's recursive
//! table parser and per-thread measurement font state). Keeps a small cache of translated Vello
//! scenes per page so zooming re-rasterizes immediately without re-translating display lists.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};

use office_preview::fonts::FontPacks;
use office_preview::xlsx::Xlsx;
use office_preview::{Document, Kind as PreviewKind};
use office_protocol::{CellText, GridMeta, HyperlinkRegion, Kind, Opened, PageInfo, Purpose, Range, Response, SheetLayout};
use vello::Scene;

use crate::raster::RasterJob;

/// Cached translated page scenes per document (instant re-rasterize on zoom).
const SCENE_CACHE_CAP: usize = 8;

/// Commands routed to one document's thread.
pub enum DocJob {
    Reopen { cjk_dir: Option<PathBuf>, now_serial: Option<f64> },
    RenderPage { page: usize, pixel_width: u32, pixel_height: u32, ticket: u64 },
    Layout { sheet: usize },
    RenderFrame { sheet: usize, viewport: [f64; 4], ratio: f64, pixel_width: u32, pixel_height: u32, ticket: u64 },
    Cells { sheet: usize, range: Range, ticket: u64, purpose: Purpose },
    Position { sheet: usize, cell: [u32; 2], ticket: u64 },
}

pub struct DocHandle {
    jobs: Sender<DocJob>,
}

impl DocHandle {
    pub fn send(&self, job: DocJob) -> bool {
        self.jobs.send(job).is_ok()
    }
}

pub fn spawn(
    doc_id: u64,
    kind: Kind,
    bytes: Vec<u8>,
    cjk_dir: Option<PathBuf>,
    now_serial: Option<f64>,
    raster: Sender<RasterJob>,
    out: Sender<(Response, Vec<u8>)>,
) -> Option<DocHandle> {
    let (tx, rx) = mpsc::channel();
    // 8 MiB stack: Word's parser recurses up to 64 levels (~40 KB per level).
    std::thread::Builder::new()
        .name(format!("office-doc-{doc_id}"))
        .stack_size(8 * 1024 * 1024)
        .spawn(move || run(doc_id, kind, bytes, cjk_dir, now_serial, &rx, &raster, &out))
        .ok()?;
    Some(DocHandle { jobs: tx })
}

struct CachedPage {
    page: usize,
    scene: Arc<Scene>,
    width: f64,
    height: f64,
}

#[allow(clippy::too_many_arguments)]
fn run(
    doc_id: u64,
    kind: Kind,
    bytes: Vec<u8>,
    cjk_dir: Option<PathBuf>,
    now_serial: Option<f64>,
    jobs: &Receiver<DocJob>,
    raster: &Sender<RasterJob>,
    out: &Sender<(Response, Vec<u8>)>,
) {
    let pkind = to_preview_kind(kind);
    let Some(mut document) = open_doc(doc_id, pkind, &bytes, cjk_dir, now_serial, out) else {
        return;
    };
    let mut cache: VecDeque<CachedPage> = VecDeque::new();

    while let Ok(first) = jobs.recv() {
        let mut batch = vec![first];
        batch.extend(jobs.try_iter());
        let newest_frame = batch.iter().rev().find_map(|j| if let DocJob::RenderFrame { ticket, .. } = j { Some(*ticket) } else { None });
        for job in batch {
            match job {
                DocJob::Reopen { cjk_dir, now_serial } => {
                    cache.clear();
                    match open_doc(doc_id, pkind, &bytes, cjk_dir, now_serial, out) {
                        Some(reopened) => document = reopened,
                        None => return,
                    }
                }
                DocJob::RenderPage { page, pixel_width, pixel_height, ticket } => {
                    let cached = cache.iter().position(|c| c.page == page).and_then(|idx| {
                        let entry = cache.remove(idx)?;
                        let tuple = (entry.scene.clone(), entry.width, entry.height);
                        cache.push_back(entry);
                        Some(tuple)
                    });
                    let resolved = match cached {
                        Some(hit) => Ok(hit),
                        None => document.scene(page).map(|p| {
                            let arc = Arc::new(p.scene);
                            if cache.len() >= SCENE_CACHE_CAP {
                                cache.pop_front();
                            }
                            cache.push_back(CachedPage { page, scene: arc.clone(), width: p.width, height: p.height });
                            (arc, p.width, p.height)
                        }),
                    };
                    match resolved {
                        Ok((scene, css_width, css_height)) => {
                            if raster
                                .send(RasterJob::Page { doc_id, page, ticket, scene, css_width, css_height, pixel_width, pixel_height })
                                .is_err()
                            {
                                return;
                            }
                        }
                        Err(e) => {
                            if out.send((Response::PageFailed { doc_id, page, ticket, error: e.to_string() }, Vec::new())).is_err() {
                                return;
                            }
                        }
                    }
                }
                DocJob::Layout { sheet } => {
                    let layout = excel(&mut document).and_then(|x| x.layout(sheet).map(convert_layout).map_err(|e| e.to_string()));
                    if out.send((Response::Layout { doc_id, sheet, layout }, Vec::new())).is_err() {
                        return;
                    }
                }
                DocJob::RenderFrame { ticket, .. } if Some(ticket) != newest_frame => {}
                DocJob::RenderFrame { sheet, viewport, ratio, pixel_width, pixel_height, ticket } => {
                    match excel(&mut document).and_then(|x| x.frame(sheet, viewport[0], viewport[1], viewport[2], viewport[3], ratio).map_err(|e| e.to_string())) {
                        Ok(frame) => {
                            let job = RasterJob::Frame {
                                doc_id,
                                sheet,
                                ticket,
                                scene: Arc::new(frame.page.scene),
                                css_width: frame.page.width,
                                css_height: frame.page.height,
                                pixel_width,
                                pixel_height,
                                grid: convert_grid(frame.grid),
                                links: frame.links.into_iter().map(convert_link).collect(),
                                viewport,
                            };
                            if raster.send(job).is_err() {
                                return;
                            }
                        }
                        Err(error) => {
                            if out.send((Response::FrameFailed { doc_id, sheet, ticket, error }, Vec::new())).is_err() {
                                return;
                            }
                        }
                    }
                }
                DocJob::Cells { sheet, range, ticket, purpose } => {
                    let cells = excel(&mut document).and_then(|x| x.cells(sheet, range).map_err(|e| e.to_string()));
                    let response = match purpose {
                        Purpose::Read => Response::Cells {
                            doc_id,
                            sheet,
                            range,
                            ticket,
                            cells: cells.map(|rows| rows.into_iter().map(|r| r.into_iter().map(|c| CellText { text: c.text, literal: c.literal }).collect()).collect()),
                        },
                        Purpose::Copy => Response::Copied {
                            doc_id,
                            sheet,
                            ticket,
                            copy: cells.map(|c| (office_preview::xlsx::copy::tsv(&c), office_preview::xlsx::copy::html(&c))),
                        },
                    };
                    if out.send((response, Vec::new())).is_err() {
                        return;
                    }
                }
                DocJob::Position { sheet, cell, ticket } => {
                    let rect = excel(&mut document).and_then(|x| x.position(sheet, cell[0], cell[1]).map_err(|e| e.to_string()));
                    if out.send((Response::Position { doc_id, sheet, ticket, rect }, Vec::new())).is_err() {
                        return;
                    }
                }
            }
        }
    }
}

fn open_doc(
    doc_id: u64,
    kind: PreviewKind,
    bytes: &[u8],
    cjk_dir: Option<PathBuf>,
    now_serial: Option<f64>,
    out: &Sender<(Response, Vec<u8>)>,
) -> Option<Document> {
    match Document::open(kind, bytes, &FontPacks::new(cjk_dir.as_deref()), now_serial) {
        Ok(document) => {
            let sheets = match &document {
                Document::Excel(x) => x.sheets.clone(),
                _ => Vec::new(),
            };
            let pages = document
                .pages()
                .into_iter()
                .map(|p| PageInfo { width: p.width, height: p.height, hidden: p.hidden, notes: p.notes })
                .collect();
            let opened = Opened { pages, sheets, wants_cjk: document.wants_cjk() };
            out.send((Response::Opened { doc_id, opened }, Vec::new())).ok()?;
            Some(document)
        }
        Err(e) => {
            out.send((Response::Failed { doc_id, error: format!("{e:#}") }, Vec::new())).ok();
            None
        }
    }
}

fn excel(document: &mut Document) -> Result<&mut Xlsx, String> {
    match document {
        Document::Excel(x) => Ok(x.as_mut()),
        _ => Err("not a workbook".into()),
    }
}

fn to_preview_kind(kind: Kind) -> PreviewKind {
    match kind {
        Kind::Document => PreviewKind::Document,
        Kind::Spreadsheet => PreviewKind::Spreadsheet,
        Kind::Presentation => PreviewKind::Presentation,
    }
}

fn convert_layout(l: office_preview::xlsx::SheetLayout) -> SheetLayout {
    SheetLayout {
        width: l.width,
        height: l.height,
        frozen_rows: l.frozen_rows,
        frozen_cols: l.frozen_cols,
        scroll_x: l.scroll_x,
        scroll_y: l.scroll_y,
        used: l.used,
        merges: l.merges,
        hidden_rows: l.hidden_rows,
        hidden_cols: l.hidden_cols,
    }
}

fn convert_grid(g: office_preview::xlsx::GridMeta) -> GridMeta {
    GridMeta {
        start_row: g.start_row,
        start_col: g.start_col,
        row_offsets: g.row_offsets,
        col_offsets: g.col_offsets,
        row_indices: g.row_indices,
        col_indices: g.col_indices,
    }
}

fn convert_link(l: office_preview::xlsx::HyperlinkRegion) -> HyperlinkRegion {
    HyperlinkRegion {
        top: l.top,
        left: l.left,
        bottom: l.bottom,
        right: l.right,
        external_target: l.external_target,
        location: l.location,
        tooltip: l.tooltip,
    }
}
