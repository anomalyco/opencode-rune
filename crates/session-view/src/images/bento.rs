//! Append-only bento gallery layout: one image in its own shape; several packed strictly in
//! 3-tile rows (`row = idx / 3`, `col = idx % 3`) inside a flex column of flex rows so tiles
//! NEVER jump rows or overlap neighbors during live `1 -> N` growth or `Loading -> Ready` aspect
//! updates. A bounded TLS `Live` cache glides row heights, tile widths, and decoded-pixel fades on
//! `SLIDE` while Taffy flex layout keeps exact `GAP` spacing on every frame.

use std::cell::RefCell;
use std::collections::HashMap;

use opencode_ui::roll::SLIDE;
use rune::{El, Image, Live, Spring, SpringPair, SurfaceFit, Transition, col, el, row};

/// The width the block's row heights are drawn for; a wider block scales them up to `MAX_ROW`.
pub const BASE: f32 = 360.0;
/// The tallest a row grows in a wide column, so a pair doesn't fill the window.
const MAX_ROW: f32 = 420.0;
pub const GAP: f32 = 4.0;
pub const RADIUS: f32 = 10.0;

const MAX_TILE_SLOTS: usize = 256;
const MAX_ROW_SLOTS: usize = 128;
const MAX_BLOCK_SLOTS: usize = 64;

/// A tile's `[x, y, w, h]` in the block.
pub type Tile = [f32; 4];

/// One horizontal row in a bento block: `start` index into the gallery's tiles, shared `height`,
/// and each tile's width (`widths.len()` is `1..=3`).
pub struct RowLayout {
    pub start: usize,
    pub height: f32,
    pub widths: Vec<f32>,
}

struct TileSlot {
    w: Live<f32>,
    pix_op: Live<f32>,
    was_ready: bool,
    used: u64,
}

struct RowSlot {
    h: Live<f32>,
    used: u64,
}

struct BlockSlot {
    w: Live<f32>,
    count: usize,
    prev_count: Option<usize>,
    col_w: f32,
    resized_only: bool,
    used: u64,
}

#[derive(Default)]
struct BentoCache {
    tiles: HashMap<String, TileSlot>,
    rows: HashMap<String, RowSlot>,
    blocks: HashMap<String, BlockSlot>,
    tick: u64,
}

fn evict_lru<V>(map: &mut HashMap<String, V>, max: usize, keep: &str, used: impl Fn(&V) -> u64) {
    if map.len() <= max {
        return;
    }
    let mut order: Vec<(u64, String)> = map
        .iter()
        .filter(|(k, _)| k.as_str() != keep)
        .map(|(k, v)| (used(v), k.clone()))
        .collect();
    order.sort_unstable();
    let target = max * 3 / 4;
    for (_, k) in order {
        if map.len() <= target {
            break;
        }
        map.remove(&k);
    }
}

impl BentoCache {
    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }
}

thread_local! {
    static CACHE: RefCell<BentoCache> = RefCell::new(BentoCache::default());
}

/// Owned UI-thread heap bytes retained in [`CACHE`], included in `timeline::tls_cache_bytes`.
pub(crate) fn cache_bytes() -> usize {
    CACHE.with_borrow(|c| {
        let tiles = c.tiles.capacity().saturating_mul(std::mem::size_of::<(String, TileSlot)>() + 8)
            + c.tiles.keys().fold(0usize, |a, k| a.saturating_add(k.capacity()));
        let rows = c.rows.capacity().saturating_mul(std::mem::size_of::<(String, RowSlot)>() + 8)
            + c.rows.keys().fold(0usize, |a, k| a.saturating_add(k.capacity()));
        let blocks = c.blocks.capacity().saturating_mul(std::mem::size_of::<(String, BlockSlot)>() + 8)
            + c.blocks.keys().fold(0usize, |a, k| a.saturating_add(k.capacity()));
        tiles.saturating_add(rows).saturating_add(blocks)
    })
}

/// Evicts and shrinks [`CACHE`] during timeline rest/maintenance sweeps.
pub(crate) fn rest_trim(full_rest: bool) {
    CACHE.with_borrow_mut(|c| {
        if full_rest {
            c.tiles.clear();
            c.tiles.shrink_to_fit();
            c.rows.clear();
            c.rows.shrink_to_fit();
            c.blocks.clear();
            c.blocks.shrink_to_fit();
        } else {
            c.tiles.shrink_to(MAX_TILE_SLOTS);
            c.rows.shrink_to(MAX_ROW_SLOTS);
            c.blocks.shrink_to(MAX_BLOCK_SLOTS);
        }
    });
}

fn prune_stale(c: &mut BentoCache, gallery_key: &str, count: usize, prev: usize) {
    for stale in count..prev {
        c.tiles.remove(&format!("{gallery_key}:{stale}"));
    }
    let keep_rows = count.div_ceil(3);
    let prev_rows = prev.div_ceil(3);
    for stale_row in keep_rows..prev_rows {
        c.rows.remove(&format!("{gallery_key}:r{stale_row}"));
    }
}

/// Builds the outer gallery column (`col().gap(GAP)`) and updates per-gallery `BlockSlot` state so
/// live growth and placeholder->decoded aspect changes glide smoothly on `SLIDE`, while pure
/// column-width resizes snap immediately.
pub(crate) fn bind_block(
    gallery_key: &str,
    ready: &[bool],
    col_w: f32,
    bw: f32,
    animate: bool,
) -> El {
    let count = ready.len();
    let col_w = col_w.max(BASE);
    let base = col().key(gallery_key.to_owned()).gap(GAP).w(bw).clip_soft(0.0);
    if !animate {
        CACHE.with_borrow_mut(|c| {
            let prev = if let Some(slot) = c.blocks.get_mut(gallery_key) {
                let prev = slot.count;
                slot.prev_count = Some(prev);
                slot.count = count;
                slot.col_w = col_w;
                slot.resized_only = false;
                slot.w.snap(bw);
                Some(prev)
            } else {
                None
            };
            if let Some(prev) = prev {
                prune_stale(c, gallery_key, count, prev);
            }
        });
        return base;
    }
    let w = CACHE.with_borrow_mut(|c| {
        let tick = c.next_tick();
        let ready_changed = ready.iter().enumerate().any(|(idx, &r)| {
            c.tiles.get(&format!("{gallery_key}:{idx}")).is_some_and(|t| t.was_ready != r)
        });
        if let Some(slot) = c.blocks.get_mut(gallery_key) {
            let prev = slot.count;
            let resized_only = (slot.col_w - col_w).abs() > 1e-3 && count == prev && !ready_changed;
            slot.used = tick;
            slot.prev_count = Some(prev);
            slot.count = count;
            slot.col_w = col_w;
            slot.resized_only = resized_only;
            if resized_only {
                slot.w.snap(bw);
            } else {
                slot.w.set(bw);
            }
            let w_live = slot.w.clone();
            prune_stale(c, gallery_key, count, prev);
            return w_live;
        }
        let slot = BlockSlot {
            w: Live::new(bw),
            count,
            prev_count: None,
            col_w,
            resized_only: false,
            used: tick,
        };
        let w_live = slot.w.clone();
        c.blocks.insert(gallery_key.to_owned(), slot);
        evict_lru(&mut c.blocks, MAX_BLOCK_SLOTS, gallery_key, |v| v.used);
        w_live
    });
    base.live_width(w.smooth_with(SLIDE))
}

/// Builds one flex row (`row().gap(GAP)`) whose Taffy height glides via `live_height` on `SLIDE`,
/// keeping every row below it strictly `GAP` away with zero vertical overlap on every frame.
pub(crate) fn bind_row(
    gallery_key: &str,
    row_idx: usize,
    start: usize,
    target_h: f32,
    animate: bool,
) -> El {
    let row_key = format!("{gallery_key}:r{row_idx}");
    let base = row().key(format!("row-{row_idx}")).w_full().gap(GAP).h(target_h).clip_soft(0.0).transition(Transition::none());
    if !animate {
        CACHE.with_borrow_mut(|c| {
            if let Some(s) = c.rows.get_mut(&row_key) {
                s.h.snap(target_h);
            }
        });
        return base;
    }
    let h_live = CACHE.with_borrow_mut(|c| {
        let tick = c.next_tick();
        let (prev_count, resized_only) = c
            .blocks
            .get(gallery_key)
            .map_or((None, false), |b| (b.prev_count, b.resized_only));
        if let Some(s) = c.rows.get_mut(&row_key) {
            s.used = tick;
            if resized_only {
                s.h.snap(target_h);
            } else {
                s.h.set(target_h);
            }
            return s.h.clone();
        }
        let appended = prev_count.is_some_and(|prev| start >= prev);
        let h = if appended {
            let live = Live::new(0.0);
            live.set(target_h);
            live
        } else {
            Live::new(target_h)
        };
        let out = h.clone();
        c.rows.insert(row_key.clone(), RowSlot { h, used: tick });
        evict_lru(&mut c.rows, MAX_ROW_SLOTS, &row_key, |v| v.used);
        out
    });
    base.live_height(h_live.smooth_with(SLIDE))
}

/// Binds tile `idx` (`col` in its row) to persistent `Live` width and decoded-pixel opacity tracks
/// inside its flex row. Taffy flex layout lays out sibling widths in lockstep so two tiles in the
/// same row never overlap by even 0.1 pt.
#[allow(clippy::too_many_arguments)]
pub(crate) fn bind_tile(
    gallery_key: &str,
    idx: usize,
    col_in_row: usize,
    target_w: f32,
    img: Option<&Image>,
    borders: (rune::Color, Option<rune::Color>),
    animate: bool,
    mut tile: El,
) -> El {
    let (border_c, hover_c) = borders;
    let slot_key = format!("{gallery_key}:{idx}");
    let ready = img.is_some();
    let ring = |name: &'static str, c: rune::Color| {
        el()
            .key(name)
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .radius(RADIUS)
            .box_shadow(crate::palette::Pal::ring_in(c))
            .inert()
            .a11y_hidden()
    };
    let decorate = |e: El| match hover_c {
        Some(hc) => e
            .hover_group()
            .hover_motion(crate::style::HOVER_FADE, crate::style::HOVER_FADE)
            .child(ring("border", border_c).group_opacity(1.0, 0.0))
            .child(ring("hover-border", hc).group_opacity(0.0, 1.0)),
        None => e.child(ring("border", border_c)),
    };
    if !animate {
        CACHE.with_borrow_mut(|c| {
            if let Some(s) = c.tiles.get_mut(&slot_key) {
                s.w.snap(target_w);
                s.pix_op.snap(if ready { 1.0 } else { 0.0 });
                s.was_ready = ready;
            }
        });
        if let Some(img) = img {
            tile = tile.pixels_fit(img.pixels(), SurfaceFit::Fill);
        }
        return decorate(tile).w(target_w).h_full();
    }
    let (w_live, pix_live, appended) = CACHE.with_borrow_mut(|c| {
        let tick = c.next_tick();
        let (prev_count, resized_only) = c
            .blocks
            .get(gallery_key)
            .map_or((None, false), |b| (b.prev_count, b.resized_only));
        if let Some(s) = c.tiles.get_mut(&slot_key) {
            s.used = tick;
            if resized_only {
                s.w.snap(target_w);
            } else {
                s.w.set(target_w);
            }
            if ready && !s.was_ready {
                s.pix_op.set(1.0);
                s.was_ready = true;
            } else if !ready && s.was_ready {
                s.pix_op.snap(0.0);
                s.was_ready = false;
            }
            return (s.w.clone(), s.pix_op.clone(), false);
        }
        let appended = prev_count.is_some_and(|prev| idx >= prev);
        let w = if appended && col_in_row > 0 {
            let live = Live::new(0.0);
            live.set(target_w);
            live
        } else {
            Live::new(target_w)
        };
        let s = TileSlot {
            w,
            pix_op: Live::new(if ready { 1.0 } else { 0.0 }),
            was_ready: ready,
            used: tick,
        };
        let out = (s.w.clone(), s.pix_op.clone(), appended);
        c.tiles.insert(slot_key.clone(), s);
        evict_lru(&mut c.tiles, MAX_TILE_SLOTS, &slot_key, |v| v.used);
        out
    });
    if let Some(img) = img {
        let pix = el()
            .key("pixels")
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .radius(RADIUS)
            .pixels_fit(img.pixels(), SurfaceFit::Fill)
            .live_opacity(pix_live.smooth_with(Spring::new(0.18, 0.0)))
            .inert()
            .a11y_hidden();
        tile = tile.child(pix);
    }
    tile = decorate(tile);
    let tr = if appended {
        Transition::asymmetric(Transition::opacity(), Transition::none())
            .springs(SpringPair::new(SLIDE, Spring::NONE))
    } else {
        Transition::none()
    };
    tile.transition(tr).clip_soft(0.0).w(target_w).h_full().live_width(w_live.smooth_with(SLIDE))
}

/// Strictly append-only 3-tile row layout for `sizes` in a block `width` wide, plus the block's
/// `(width, height)`. Tile `i` always belongs to row `i / 3` so settled rows never resize or hop.
pub fn layout_rows(sizes: &[(f32, f32)], width: f32) -> ((f32, f32), Vec<RowLayout>) {
    let aspect = |&(w, h): &(f32, f32)| (w / h.max(1.0)).clamp(0.4, 2.5);
    let aspects: Vec<f32> = sizes.iter().map(aspect).collect();
    let b = Block { width: width.max(BASE) };
    match sizes {
        [] => ((0.0, 0.0), Vec::new()),
        [(w, h)] => ((*w, *h), vec![RowLayout { start: 0, height: *h, widths: vec![*w] }]),
        _ => {
            let mut rows_out = Vec::with_capacity(aspects.len().div_ceil(3));
            let mut y = 0.0;
            let mut start = 0;
            while start < aspects.len() {
                let take = (aspects.len() - start).min(3);
                let (h, widths) = b.row_widths(&aspects[start..start + take]);
                rows_out.push(RowLayout { start, height: h, widths });
                y += h + GAP;
                start += take;
            }
            ((b.width, (y - GAP).max(0.0)), rows_out)
        }
    }
}

/// Flat `[x, y, w, h]` tile rects matching [`layout_rows`], plus the block's `(width, height)`.
pub fn tiles(sizes: &[(f32, f32)], width: f32) -> ((f32, f32), Vec<Tile>) {
    let (size, rows_out) = layout_rows(sizes, width);
    let mut out = Vec::with_capacity(sizes.len());
    let mut y = 0.0;
    for r in rows_out {
        let mut x = 0.0;
        for w in r.widths {
            out.push([x, y, w, r.height]);
            x += w + GAP;
        }
        y += r.height + GAP;
    }
    (size, out)
}

/// The block, never narrower than `BASE`.
struct Block {
    width: f32,
}

impl Block {
    /// A height drawn for `BASE`, at this width.
    fn h(&self, at_base: f32) -> f32 {
        (at_base * self.width / BASE).min(MAX_ROW)
    }

    /// One append-only row of `1..=3` tiles: a lone trailing tile keeps its natural aspect inside
    /// a balanced slot so it neither stretches across the full column nor jumps height when a
    /// second and third tile join its row; 2- and 3-tile rows justify cleanly across `self.width`.
    fn row_widths(&self, aspects: &[f32]) -> (f32, Vec<f32>) {
        if let [a] = *aspects {
            let h = self.h(170.0).round();
            let min_w = ((self.width - 2.0 * GAP) / 3.0).max(96.0);
            let max_w = (self.width * 0.60).max(min_w);
            let w = (h * a).clamp(min_w, max_w).round();
            return (h, vec![w]);
        }
        let room = self.width - GAP * (aspects.len() - 1) as f32;
        let sum: f32 = aspects.iter().sum();
        let ceiling = self.h(if aspects.len() == 2 { 200.0 } else { 170.0 });
        let h = (room / sum).clamp(self.h(96.0), ceiling).round();
        let mut widths = Vec::with_capacity(aspects.len());
        let mut x = 0.0;
        for (i, a) in aspects.iter().enumerate() {
            let w = if i + 1 == aspects.len() { self.width - x } else { (room * a / sum).round() };
            widths.push(w);
            x += w + GAP;
        }
        (h, widths)
    }
}