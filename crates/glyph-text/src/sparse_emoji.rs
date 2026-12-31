//! Lazy, sparse colour-emoji decoding and growable `Rgba8UnormSrgb` `D2Array` upload.
//!
//! Replaces eager full-sheet decoding (3,985 cells / ~361 MiB mip cache) with on-demand
//! per-cell PNG decoding backed by `glyph_font::EmojiSheetIndex` (one canonical `G3ES` parser):
//!
//! - [`SparseEmojiSource`] (host-only, `Send + Sync`, implements [`glyph_font::EmojiSource`]):
//!   memory-maps `assets/atlas/emoji-sheet.bin` (0 PNGs decoded at startup), assigns dense
//!   sparse indices `0, 1, 2, ...` on first lookup, decodes ONLY that cell's PNG, generates
//!   premultiplied-space box-filtered mip levels via [`crate::atlas::box_down_straight`],
//!   computes far-LOD `cell_ink`, and queues a [`PendingEmojiCell`] for GPU upload.
//! - [`EmojiAtlasParams`]: 32-byte WGSL uniform struct shared by `stage_cells.wgsl` (Wave 1)
//!   and `glyph_field_derived.wgsl` (Wave 2).
//! - `glyph_gpu::SparseEmojiTexture`: starts as a `1×1×2` transparent placeholder
//!   (0 emoji VRAM at boot), grows `8×2 (1 layer) → 8×4 → 8×8 (1 layer) → 8×8 × N layers`
//!   via `copy_texture_to_texture` across all mip levels, and uploads only pending cells.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use glyph_font::{EmojiSheetError, EmojiSheetIndex, EmojiSource};

use crate::atlas::{box_down_straight, compute_cell_ink, mip_levels_for};

/// Number of emoji cell columns per layer in `glyph_gpu::SparseEmojiTexture`.
/// `8 * 136 = 1088` px preserves exact integer cell boundaries across all 4 mip levels.
pub const SPARSE_EMOJI_COLS: u32 = 8;

/// Initial row count on first emoji allocation (`8 × 2 = 16` cells, ~1.4 MiB across 4 mips).
pub const SPARSE_EMOJI_INIT_ROWS: u32 = 2;

/// Maximum rows per layer before adding texture array layers (`8 × 8 = 64` cells/layer,
/// ~5.6 MiB/layer; all 3,985 cells in Noto Color Emoji fit in 64 layers < 256 WebGPU limit).
pub const SPARSE_EMOJI_MAX_ROWS: u32 = 8;

pub use glyph_field::EmojiAtlasParams;

/// Pure geometry and growth schedule for `glyph_gpu::SparseEmojiTexture` (host-side, no `wgpu` needed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SparseEmojiGrid {
    pub cell_w: u32,
    pub cell_h: u32,
    pub cols: u32,
    pub rows: u32,
    pub layers: u32,
    pub mip_levels: u32,
}

impl SparseEmojiGrid {
    /// Placeholder state before any emoji cell is allocated (`1×1×1` transparent texture).
    pub const fn empty() -> Self {
        Self {
            cell_w: 0,
            cell_h: 0,
            cols: 0,
            rows: 0,
            layers: 0,
            mip_levels: 1,
        }
    }

    /// True while only the `1×1×1` placeholder texture is bound.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.cols == 0 || self.rows == 0 || self.layers == 0
    }

    /// Compute the grid dimensions required to hold `total_cells` sparse cells:
    /// - `0` → [`Self::empty`] (`1×1×1` placeholder)
    /// - `1..=16` → `8×2×1`
    /// - `17..=32` → `8×4×1`
    /// - `33..=64` → `8×8×1`
    /// - `>64` → `8×8 × L`, where `needed = ceil(total_cells / 64)` grows by powers of two
    ///   through `8` layers (`2, 4, 8`) and in steps of `4` layers above `8`, always routed
    ///   through `gles_safe_d2_array_layers` (`>= 2` and `% 6 != 0` for GLES `D2Array` safety).
    ///
    /// Every growth step preserves the exact `(layer, col, row)` coordinates of all previously
    /// allocated cells so `copy_texture_to_texture` transfers them verbatim without remapping.
    pub fn required(cell_w: u32, cell_h: u32, total_cells: u32) -> Self {
        if total_cells == 0 || cell_w == 0 || cell_h == 0 {
            return Self::empty();
        }
        let cols = SPARSE_EMOJI_COLS;
        let max_per_layer = cols * SPARSE_EMOJI_MAX_ROWS;
        let (rows, layers) = if total_cells <= max_per_layer {
            let mut rows = SPARSE_EMOJI_INIT_ROWS;
            while cols * rows < total_cells {
                rows = (rows * 2).min(SPARSE_EMOJI_MAX_ROWS);
            }
            (rows, 1)
        } else {
            let needed_layers = total_cells.div_ceil(max_per_layer);
            let stepped = if needed_layers <= 8 {
                needed_layers.next_power_of_two()
            } else {
                needed_layers.div_ceil(4) * 4
            };
            (SPARSE_EMOJI_MAX_ROWS, gles_safe_d2_array_layers(stepped))
        };
        Self {
            cell_w,
            cell_h,
            cols,
            rows,
            layers,
            mip_levels: mip_levels_for(cell_w, cell_h),
        }
    }

    /// Texture layer dimensions `(layer_w, layer_h)` in texels (`(1, 1)` for placeholder).
    #[inline]
    pub const fn layer_dims(&self) -> (u32, u32) {
        if self.is_empty() {
            (1, 1)
        } else {
            (self.cols * self.cell_w, self.rows * self.cell_h)
        }
    }

    /// Total number of sparse cells that fit in this grid.
    #[inline]
    pub const fn capacity(&self) -> u32 {
        self.cols * self.rows * self.layers
    }

    /// Coordinates `(layer, col, row)` of `sparse_idx` within this grid, or `None` if empty/OOB.
    #[inline]
    pub const fn cell_coords(&self, sparse_idx: u32) -> Option<(u32, u32, u32)> {
        if self.is_empty() {
            return None;
        }
        let per_layer = self.cols * self.rows;
        let layer = sparse_idx / per_layer;
        if layer >= self.layers {
            return None;
        }
        let rem = sparse_idx % per_layer;
        let col = rem % self.cols;
        let row = rem / self.cols;
        Some((layer, col, row))
    }

    /// Total GPU texture memory in bytes across all layers and mip levels (`4` B for placeholder).
    pub fn gpu_bytes(&self) -> u64 {
        if self.is_empty() {
            return 4;
        }
        let (mut w, mut h) = self.layer_dims();
        let mut per_layer = 0u64;
        for _ in 0..self.mip_levels {
            per_layer += u64::from(w) * u64::from(h) * 4;
            w = (w / 2).max(1);
            h = (h / 2).max(1);
        }
        per_layer * u64::from(self.layers)
    }

    /// Convert to the 32-byte uniform struct [`EmojiAtlasParams`].
    #[inline]
    pub const fn to_params(&self) -> EmojiAtlasParams {
        let (lw, lh) = self.layer_dims();
        EmojiAtlasParams {
            cell_size: [self.cell_w, self.cell_h],
            cols: self.cols,
            rows: self.rows,
            layer_size: [lw as f32, lh as f32],
            layers: self.layers,
            mip_levels: self.mip_levels,
        }
    }
}

/// One mip level of a decoded sparse emoji cell (`Rgba8UnormSrgb`, straight alpha,
/// downsampled in premultiplied space via [`crate::atlas::box_down_straight`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmojiMipLevel {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Newly decoded sparse emoji cell queued for upload into `glyph_gpu::SparseEmojiTexture`.
#[derive(Clone, Debug)]
pub struct PendingEmojiCell {
    /// Dense sparse slot index (`0, 1, 2, ...`) handed to `FontAtlas` glyph-map lane `w`.
    pub sparse_idx: u32,
    /// Original cell index in `emoji-sheet.bin`'s cell table.
    pub sheet_cell: u32,
    /// Full mip chain from level 0 (`cell_w × cell_h`) down to `mip_levels - 1`.
    pub mips: Vec<EmojiMipLevel>,
    /// Alpha-weighted mean linear RGB + mean alpha (`[r, g, b, a]`), matching `EmojiSheet::decode_layers`.
    pub cell_ink: [f32; 4],
}

enum SheetBytes {
    Mmap(memmap2::Mmap),
    Bytes(Arc<[u8]>),
}

impl SheetBytes {
    #[inline]
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Mmap(m) => m,
            Self::Bytes(b) => b,
        }
    }
}

type DecodedEmojiCell = (Vec<EmojiMipLevel>, [f32; 4]);

#[derive(Default)]
struct SparseState {
    sheet_to_sparse: HashMap<u32, u32>,
    /// Speculatively parallel-decoded `(mips, cell_ink)` keyed by `sheet_cell`, awaiting
    /// commit by [`SparseEmojiSource::allocate_sheet_cell`] so `sparse_idx` assignment order
    /// stays 100% bit-identical to serial lookup order and unused speculative entries never
    /// allocate GPU cells.
    predecoded: HashMap<u32, DecodedEmojiCell>,
    cell_inks: Vec<[f32; 4]>,
    pending: Vec<PendingEmojiCell>,
}

/// Lazy, thread-safe colour-emoji source backed by `emoji-sheet.bin` (`G3ES` v1).
///
/// Decodes zero PNGs at startup. On the first lookup of any emoji codepoint or sequence via
/// [`EmojiSource::cell_for`], assigns a dense `sparse_idx = 0, 1, 2, ...`, decodes ONLY that
/// cell's PNG, generates its premultiplied-space mip chain via [`box_down_straight`], computes
/// `cell_ink`, increments [`Self::revision`], and queues a [`PendingEmojiCell`] for GPU upload.
pub struct SparseEmojiSource {
    bytes: SheetBytes,
    index: EmojiSheetIndex,
    mip_levels: u32,
    revision: AtomicU64,
    allocated_count: AtomicU32,
    state: Mutex<SparseState>,
}

impl SparseEmojiSource {
    /// Open and index a `G3ES` (`emoji-sheet.bin`) file using `memmap2` (falling back to
    /// `std::fs::read` if the filesystem refuses `mmap`), decoding zero PNGs.
    pub fn load(path: &Path) -> Result<Self, EmojiSheetError> {
        let file = std::fs::File::open(path).map_err(EmojiSheetError::Io)?;
        // SAFETY: `emoji-sheet.bin` is a static read-only asset file generated offline (or replaced
        // atomically by install scripts, never mutated in place). If mapping fails on a special
        // filesystem, we fall back to reading the bytes into memory.
        let backing = match unsafe { memmap2::Mmap::map(&file) } {
            Ok(mmap) => SheetBytes::Mmap(mmap),
            Err(_) => {
                let raw = std::fs::read(path).map_err(EmojiSheetError::Io)?;
                SheetBytes::Bytes(Arc::from(raw))
            }
        };
        Self::from_backing(backing)
    }

    /// Construct a [`SparseEmojiSource`] from in-memory `G3ES` bytes (useful for tests or
    /// embedded assets).
    pub fn from_bytes(bytes: impl Into<Arc<[u8]>>) -> Result<Self, EmojiSheetError> {
        Self::from_backing(SheetBytes::Bytes(bytes.into()))
    }

    /// Open the default colour-emoji sheet resolved via [`crate::default_emoji_sheet`].
    pub fn open_default() -> Result<Self, EmojiSheetError> {
        Self::load(&crate::default_emoji_sheet())
    }

    fn from_backing(bytes: SheetBytes) -> Result<Self, EmojiSheetError> {
        let index = EmojiSheetIndex::parse(bytes.as_slice())?;
        let mip_levels = mip_levels_for(index.cell_w(), index.cell_h());
        Ok(Self {
            bytes,
            index,
            mip_levels,
            revision: AtomicU64::new(0),
            allocated_count: AtomicU32::new(0),
            state: Mutex::new(SparseState::default()),
        })
    }

    /// Underlying canonical `G3ES` sheet index.
    #[inline]
    pub fn index(&self) -> &EmojiSheetIndex {
        &self.index
    }

    /// Monotonic revision incremented every time a new sparse emoji cell is allocated.
    /// Lock-free (`AtomicU64`) so render loops skip mutex acquisition on steady-state frames.
    #[inline]
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    /// Number of unique sparse emoji cells allocated so far (`0..=index.cell_count()`).
    #[inline]
    pub fn allocated_count(&self) -> u32 {
        self.allocated_count.load(Ordering::Acquire)
    }

    /// Cell bitmap dimensions `(cell_w, cell_h)` in texels (e.g. `(136, 128)`).
    #[inline]
    pub fn cell_dims(&self) -> (u32, u32) {
        (self.index.cell_w(), self.index.cell_h())
    }

    /// Number of mip levels generated per decoded cell (`4` for `136×128`).
    #[inline]
    pub fn mip_levels(&self) -> u32 {
        self.mip_levels
    }

    /// Far-LOD alpha-weighted mean linear RGB + mean alpha for an already-allocated `sparse_idx`.
    pub fn cell_ink(&self, sparse_idx: u32) -> Option<[f32; 4]> {
        let state = self.state.lock().expect("sparse emoji mutex poisoned");
        state.cell_inks.get(sparse_idx as usize).copied()
    }

    /// Drain all newly decoded cells waiting for GPU upload.
    pub fn drain_pending(&self) -> Vec<PendingEmojiCell> {
        let mut state = self.state.lock().expect("sparse emoji mutex poisoned");
        state.predecoded.clear();
        state.predecoded.shrink_to_fit();
        std::mem::take(&mut state.pending)
    }

    /// Drain pending decoded cells alongside the total allocated cell count and current revision.
    pub fn drain_pending_with_meta(&self) -> (Vec<PendingEmojiCell>, u32, u64) {
        let mut state = self.state.lock().expect("sparse emoji mutex poisoned");
        state.predecoded.clear();
        state.predecoded.shrink_to_fit();
        let pending = std::mem::take(&mut state.pending);
        let total = state.cell_inks.len() as u32;
        let rev = self.revision.load(Ordering::Acquire);
        (pending, total, rev)
    }

    fn decode_sheet_cells_parallel(
        &self,
        to_decode: &[u32],
    ) -> Vec<(u32, Option<DecodedEmojiCell>)> {
        let cell_w = self.index.cell_w();
        let cell_h = self.index.cell_h();
        let mip_levels = self.mip_levels;
        let raw_bytes = self.bytes.as_slice();

        let decoded: Vec<(u32, Option<DecodedEmojiCell>)> = if to_decode.len() == 1 {
            let sc = to_decode[0];
            vec![(
                sc,
                self.index
                    .cell_png_slice(raw_bytes, sc)
                    .and_then(|png| decode_cell_mips_and_ink(png, cell_w, cell_h, mip_levels, sc)),
            )]
        } else {
            use rayon::prelude::*;
            to_decode
                .par_iter()
                .map(|&sc| {
                    let res = self.index.cell_png_slice(raw_bytes, sc).and_then(|png| {
                        decode_cell_mips_and_ink(png, cell_w, cell_h, mip_levels, sc)
                    });
                    (sc, res)
                })
                .collect()
        };
        decoded
    }

    /// Pre-decode all unseen colour-emoji cells matching `keys` in parallel using Rayon,
    /// assigning dense `sparse_idx` values in exact first-seen `keys` order and committing
    /// them in one batch under the mutex.
    ///
    /// Guarantees identical `sparse_idx` ordering, premul-space mip chains, and `cell_ink`
    /// values as sequential [`EmojiSource::cell_for`] calls while scaling PNG decoding and
    /// mip generation across all CPU cores.
    pub fn predecode_cells(&self, keys: &[&str]) {
        if keys.is_empty() {
            return;
        }
        let to_decode: Vec<u32> = {
            let state = self.state.lock().expect("sparse emoji mutex poisoned");
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for &key in keys {
                let Some(sheet_cell) = self.index.cell_for(key) else {
                    continue;
                };
                if !state.sheet_to_sparse.contains_key(&sheet_cell)
                    && !state.predecoded.contains_key(&sheet_cell)
                    && seen.insert(sheet_cell)
                {
                    out.push(sheet_cell);
                }
            }
            out
        };
        if !to_decode.is_empty() {
            let decoded = self.decode_sheet_cells_parallel(&to_decode);
            let mut state = self.state.lock().expect("sparse emoji mutex poisoned");
            for (sheet_cell, res) in decoded {
                if let Some(pair) = res {
                    if !state.sheet_to_sparse.contains_key(&sheet_cell) {
                        state.predecoded.entry(sheet_cell).or_insert(pair);
                    }
                }
            }
        }

        // Commit in exact caller `keys` order so dense `sparse_idx` values match serial calls.
        let mut state = self.state.lock().expect("sparse emoji mutex poisoned");
        let mut added = 0u64;
        for &key in keys {
            let Some(sheet_cell) = self.index.cell_for(key) else {
                continue;
            };
            if state.sheet_to_sparse.contains_key(&sheet_cell) {
                continue;
            }
            let Some((mips, cell_ink)) = state.predecoded.remove(&sheet_cell) else {
                continue;
            };
            let sparse_idx = state.cell_inks.len() as u32;
            state.sheet_to_sparse.insert(sheet_cell, sparse_idx);
            state.cell_inks.push(cell_ink);
            state.pending.push(PendingEmojiCell {
                sparse_idx,
                sheet_cell,
                mips,
                cell_ink,
            });
            added += 1;
        }
        if added > 0 {
            if state.predecoded.is_empty() {
                state.predecoded.shrink_to_fit();
            }
            self.allocated_count
                .store(state.cell_inks.len() as u32, Ordering::Release);
            self.revision.fetch_add(added, Ordering::AcqRel);
        }
    }

    /// Stage parallel PNG + mip decoding for unseen cells matching `keys` without assigning
    /// `sparse_idx` values yet. Subsequent [`EmojiSource::cell_for`] calls consume the
    /// predecoded results in O(1), preserving bit-exact `sparse_idx` ordering even when
    /// interleaved with outline/OS-fallback routing decisions.
    fn stage_predecoded_cells(&self, keys: &[&str]) {
        if keys.is_empty() {
            return;
        }
        let to_decode: Vec<u32> = {
            let state = self.state.lock().expect("sparse emoji mutex poisoned");
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for &key in keys {
                let Some(sheet_cell) = self.index.cell_for(key) else {
                    continue;
                };
                if !state.sheet_to_sparse.contains_key(&sheet_cell)
                    && !state.predecoded.contains_key(&sheet_cell)
                    && seen.insert(sheet_cell)
                {
                    out.push(sheet_cell);
                }
            }
            out
        };
        if to_decode.is_empty() {
            return;
        }
        let decoded = self.decode_sheet_cells_parallel(&to_decode);
        let mut state = self.state.lock().expect("sparse emoji mutex poisoned");
        for (sheet_cell, res) in decoded {
            if let Some(pair) = res {
                if !state.sheet_to_sparse.contains_key(&sheet_cell) {
                    state.predecoded.entry(sheet_cell).or_insert(pair);
                }
            }
        }
    }

    fn allocate_sheet_cell(&self, sheet_cell: u32) -> Option<u32> {
        {
            let mut state = self.state.lock().expect("sparse emoji mutex poisoned");
            if let Some(&sparse_idx) = state.sheet_to_sparse.get(&sheet_cell) {
                return Some(sparse_idx);
            }
            if let Some((mips, cell_ink)) = state.predecoded.remove(&sheet_cell) {
                let sparse_idx = state.cell_inks.len() as u32;
                state.sheet_to_sparse.insert(sheet_cell, sparse_idx);
                state.cell_inks.push(cell_ink);
                state.pending.push(PendingEmojiCell {
                    sparse_idx,
                    sheet_cell,
                    mips,
                    cell_ink,
                });
                self.allocated_count
                    .store(sparse_idx + 1, Ordering::Release);
                self.revision.fetch_add(1, Ordering::AcqRel);
                return Some(sparse_idx);
            }
        }

        // Decode PNG, build premul-filtered mips, and compute cell_ink outside the lock.
        let png = self
            .index
            .cell_png_slice(self.bytes.as_slice(), sheet_cell)?;
        let (mips, cell_ink) = decode_cell_mips_and_ink(
            png,
            self.index.cell_w(),
            self.index.cell_h(),
            self.mip_levels,
            sheet_cell,
        )?;

        let mut state = self.state.lock().expect("sparse emoji mutex poisoned");
        if let Some(&sparse_idx) = state.sheet_to_sparse.get(&sheet_cell) {
            return Some(sparse_idx);
        }
        let sparse_idx = state.cell_inks.len() as u32;
        state.sheet_to_sparse.insert(sheet_cell, sparse_idx);
        state.cell_inks.push(cell_ink);
        state.pending.push(PendingEmojiCell {
            sparse_idx,
            sheet_cell,
            mips,
            cell_ink,
        });
        self.allocated_count
            .store(sparse_idx + 1, Ordering::Release);
        self.revision.fetch_add(1, Ordering::AcqRel);
        Some(sparse_idx)
    }
}

impl EmojiSource for SparseEmojiSource {
    fn cell_for(&self, text: &str) -> Option<u32> {
        let sheet_cell = self.index.cell_for(text)?;
        self.allocate_sheet_cell(sheet_cell)
    }

    fn predecode_keys(&self, keys: &[&str]) {
        self.stage_predecoded_cells(keys);
    }
}

/// A contiguous 2D rectangle of pending cells within one layer of a [`SparseEmojiGrid`]
/// (every cell in `[row_start..row_end) × [col_start..col_end)` is present, with zero gaps
/// so neighboring already-uploaded cells are never overwritten).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CellUploadRect {
    pub layer: u32,
    pub col_start: u32,
    pub col_end: u32,
    pub row_start: u32,
    pub row_end: u32,
    /// `(col, row, pending_idx)` for every cell covered by this rectangle.
    pub cells: Vec<(u32, u32, usize)>,
}

/// Group `pending` cells by `(layer, row, col)` into maximal gap-free 2D rectangles per layer.
pub fn plan_cell_upload_rects(
    grid: SparseEmojiGrid,
    pending: &[PendingEmojiCell],
) -> Vec<CellUploadRect> {
    let mut located: Vec<(u32, u32, u32, usize)> = Vec::with_capacity(pending.len());
    for (idx, cell) in pending.iter().enumerate() {
        if let Some((layer, col, row)) = grid.cell_coords(cell.sparse_idx) {
            located.push((layer, row, col, idx));
        } else {
            log::warn!(
                "sparse emoji: cell {} out of bounds for grid {}x{}x{}",
                cell.sparse_idx,
                grid.cols,
                grid.rows,
                grid.layers,
            );
        }
    }
    located.sort_unstable_by_key(|&(layer, row, col, idx)| (layer, row, col, idx));

    // Collapse any duplicate coordinates (keeping the last pending entry for that slot).
    let mut deduped: Vec<(u32, u32, u32, usize)> = Vec::with_capacity(located.len());
    for item in located {
        if let Some(last) = deduped.last_mut() {
            if last.0 == item.0 && last.1 == item.1 && last.2 == item.2 {
                *last = item;
                continue;
            }
        }
        deduped.push(item);
    }

    let mut rects: Vec<CellUploadRect> = Vec::new();
    let mut i = 0usize;
    while i < deduped.len() {
        let layer = deduped[i].0;
        let mut layer_rects: Vec<CellUploadRect> = Vec::new();

        while i < deduped.len() && deduped[i].0 == layer {
            let row = deduped[i].1;
            while i < deduped.len() && deduped[i].0 == layer && deduped[i].1 == row {
                let col_start = deduped[i].2;
                let mut col_end = col_start + 1;
                let mut run_cells = vec![(col_start, row, deduped[i].3)];
                i += 1;
                while i < deduped.len()
                    && deduped[i].0 == layer
                    && deduped[i].1 == row
                    && deduped[i].2 == col_end
                {
                    run_cells.push((col_end, row, deduped[i].3));
                    col_end += 1;
                    i += 1;
                }

                if let Some(prev) = layer_rects
                    .iter_mut()
                    .rev()
                    .find(|r| r.row_end == row && r.col_start == col_start && r.col_end == col_end)
                {
                    prev.row_end = row + 1;
                    prev.cells.extend(run_cells);
                } else {
                    layer_rects.push(CellUploadRect {
                        layer,
                        col_start,
                        col_end,
                        row_start: row,
                        row_end: row + 1,
                        cells: run_cells,
                    });
                }
            }
        }

        rects.extend(layer_rects);
    }

    rects
}

fn decode_cell_mips_and_ink(
    png: &[u8],
    cell_w: u32,
    cell_h: u32,
    mip_levels: u32,
    sheet_cell: u32,
) -> Option<(Vec<EmojiMipLevel>, [f32; 4])> {
    let img = match crate::png_io::decode_png_rgba8(png) {
        Ok(i) => i,
        Err(e) => {
            log::warn!("sparse emoji: failed to decode PNG for sheet cell {sheet_cell}: {e}");
            return None;
        }
    };
    if img.dimensions() != (cell_w, cell_h) {
        log::warn!(
            "sparse emoji: cell {sheet_cell} decoded {:?}, expected ({cell_w}, {cell_h})",
            img.dimensions()
        );
        return None;
    }
    let level0 = img.into_raw();
    let cell_ink = compute_cell_ink(&level0, cell_w, cell_h);

    let mut mips = Vec::with_capacity(mip_levels as usize);
    let mut w = cell_w;
    let mut h = cell_h;
    mips.push(EmojiMipLevel {
        width: w,
        height: h,
        rgba: level0,
    });
    for _ in 1..mip_levels {
        let prev = &mips.last().expect("mip 0 exists").rgba;
        let next = box_down_straight(prev, w, h);
        w /= 2;
        h /= 2;
        mips.push(EmojiMipLevel {
            width: w,
            height: h,
            rgba: next,
        });
    }
    Some((mips, cell_ink))
}

/// Round an array layer count so `wgpu_hal::gles` always allocates a `GL_TEXTURE_2D_ARRAY`:
/// - `1` is assumed by `wgpu_hal::gles` to have view dimension `D2` (`GL_TEXTURE_2D`), so clamp
///   to `>= 2`.
/// - Multiples of `6` are assumed by `wgpu_hal::gles` to be `Cube` (`6`) or `CubeArray`
///   (`> 6 && % 6 == 0`), so bump any multiple of `6` by `+1` (`6 -> 7`, `12 -> 13`, ...).
pub const fn gles_safe_d2_array_layers(layers: u32) -> u32 {
    let clamped = if layers < 2 { 2 } else { layers };
    if clamped.is_multiple_of(6) {
        clamped + 1
    } else {
        clamped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_grid_growth_schedule_and_coordinate_invariance() {
        let empty = SparseEmojiGrid::required(136, 128, 0);
        assert!(empty.is_empty());
        assert_eq!(empty.layer_dims(), (1, 1));
        assert_eq!(empty.gpu_bytes(), 4);
        assert_eq!(empty.cell_coords(0), None);
        assert_eq!(
            empty.to_params(),
            EmojiAtlasParams {
                cell_size: [0, 0],
                cols: 0,
                rows: 0,
                layer_size: [1.0, 1.0],
                layers: 0,
                mip_levels: 1,
            }
        );

        // 1..=16 -> 8x2x1
        let g1 = SparseEmojiGrid::required(136, 128, 1);
        assert_eq!((g1.cols, g1.rows, g1.layers, g1.mip_levels), (8, 2, 1, 4));
        assert_eq!(g1.layer_dims(), (1088, 256));
        assert_eq!(SparseEmojiGrid::required(136, 128, 16), g1);

        // 17..=32 -> 8x4x1
        let g2 = SparseEmojiGrid::required(136, 128, 17);
        assert_eq!((g2.cols, g2.rows, g2.layers, g2.mip_levels), (8, 4, 1, 4));
        assert_eq!(g2.layer_dims(), (1088, 512));
        assert_eq!(SparseEmojiGrid::required(136, 128, 32), g2);

        // 33..=64 -> 8x8x1
        let g3 = SparseEmojiGrid::required(136, 128, 33);
        assert_eq!((g3.cols, g3.rows, g3.layers, g3.mip_levels), (8, 8, 1, 4));
        assert_eq!(g3.layer_dims(), (1088, 1024));
        assert_eq!(SparseEmojiGrid::required(136, 128, 64), g3);

        // 65..=128 -> 8x8x2; 129..=256 -> 8x8x4; full sheet 3985 -> 8x8x64 (< 256 WebGPU max)
        let g4 = SparseEmojiGrid::required(136, 128, 65);
        assert_eq!((g4.cols, g4.rows, g4.layers), (8, 8, 2));
        let g5 = SparseEmojiGrid::required(136, 128, 129);
        assert_eq!((g5.cols, g5.rows, g5.layers), (8, 8, 4));
        let g6 = SparseEmojiGrid::required(136, 128, 257);
        assert_eq!((g6.cols, g6.rows, g6.layers), (8, 8, 8));
        // Above 8 layers, grow in +4 steps routed through gles_safe_d2_array_layers (% 6 != 0):
        // 513..=768 cells (9..=12 layers) -> 12 bumped to 13 (not a cube-array multiple of 6).
        let g7 = SparseEmojiGrid::required(136, 128, 513);
        assert_eq!((g7.cols, g7.rows, g7.layers), (8, 8, 13));
        // 3,189 cells (50 layers) -> 52 layers (saves 12 layers / 67.7 MiB vs 64-layer Po2 jump).
        let g_repo = SparseEmojiGrid::required(136, 128, 3189);
        assert_eq!((g_repo.cols, g_repo.rows, g_repo.layers), (8, 8, 52));
        assert!(g_repo.capacity() >= 3189);
        let g_full = SparseEmojiGrid::required(136, 128, 3985);
        assert_eq!((g_full.cols, g_full.rows, g_full.layers), (8, 8, 64));
        assert!(g_full.capacity() >= 3985);
        assert!(g_full.layers <= 256);

        // Monotonicity + Adreno/GLES D2Array invariant across every cell count 1..=4096.
        let mut prev_layers = 0u32;
        for cells in 1..=4096u32 {
            let g = SparseEmojiGrid::required(136, 128, cells);
            assert!(g.capacity() >= cells, "insufficient capacity for {cells}");
            assert!(
                g.layers >= prev_layers,
                "layer count decreased at {cells}: {prev_layers} -> {}",
                g.layers
            );
            if g.layers > 1 {
                assert!(
                    !g.layers.is_multiple_of(6),
                    "multi-layer grid for {cells} hit GLES cube-array multiple of 6: {}",
                    g.layers
                );
            }
            let alloc = gles_safe_d2_array_layers(g.layers);
            assert!(alloc >= 2 && !alloc.is_multiple_of(6));
            prev_layers = g.layers;
        }

        // Every cell's (layer, col, row) coordinate must be 100% invariant across EVERY growth step
        // (including multi-step jumps such as 8x2x1 -> 8x8x52) so GPU copy_texture_to_texture works.
        let steps = [g1, g2, g3, g4, g5, g6, g7, g_repo, g_full];
        for (a_idx, &smaller) in steps.iter().enumerate() {
            for &larger in &steps[a_idx + 1..] {
                for cell in 0..smaller.capacity() {
                    assert_eq!(
                        smaller.cell_coords(cell),
                        larger.cell_coords(cell),
                        "cell {cell} moved across growth {smaller:?} -> {larger:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn sparse_emoji_source_lazy_decode_premul_mips_ink_and_sequences() {
        let source = SparseEmojiSource::open_default().expect("open default emoji-sheet.bin");
        assert_eq!(source.cell_dims(), (136, 128));
        assert_eq!(source.mip_levels(), 4);
        assert_eq!(source.revision(), 0);
        assert_eq!(source.allocated_count(), 0);
        assert!(source.drain_pending().is_empty());

        // Non-emoji lookups decode nothing and never bump revision.
        assert_eq!(source.cell_for(" "), None);
        assert_eq!(source.cell_for("e\u{0301}"), None);
        assert_eq!(source.cell_for("\u{200D}"), None);
        assert_eq!(source.revision(), 0);
        assert_eq!(source.allocated_count(), 0);

        // First emoji allocates sparse_idx = 0 and decodes ONLY that cell.
        let fire = source.cell_for("🔥").expect("fire emoji");
        assert_eq!(fire, 0);
        assert_eq!(source.allocated_count(), 1);
        assert_eq!(source.revision(), 1);

        // Repeated lookup of the same emoji is cached (no new cell, no revision bump).
        assert_eq!(source.cell_for("🔥"), Some(0));
        assert_eq!(source.allocated_count(), 1);
        assert_eq!(source.revision(), 1);

        // Sequences: VS16 heart, ZWJ family, skin tone, keycap, flag.
        let heart = source.cell_for("\u{2764}\u{FE0F}").expect("VS16 heart");
        let family = source
            .cell_for("\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}")
            .expect("ZWJ family");
        let thumbs = source.cell_for("\u{1F44D}\u{1F3FD}").expect("skin tone");
        let keycap = source.cell_for("1\u{FE0F}\u{20E3}").expect("keycap");
        let keycap_plain = source.cell_for("1\u{20E3}").expect("keycap plain");
        let flag = source.cell_for("\u{1F1FA}\u{1F1F8}").expect("US flag");
        assert_eq!(keycap, keycap_plain, "VS16-stripped keycap shares one cell");
        assert_eq!(
            [fire, heart, family, thumbs, keycap, flag],
            [0, 1, 2, 3, 4, 5]
        );
        assert_eq!(source.allocated_count(), 6);
        assert_eq!(source.revision(), 6);

        // Drain pending: exactly 6 decoded cells, each with 4 premul-space mips and non-zero ink.
        let pending = source.drain_pending();
        assert_eq!(pending.len(), 6);
        assert!(source.drain_pending().is_empty());

        for (i, cell) in pending.iter().enumerate() {
            assert_eq!(cell.sparse_idx, i as u32);
            assert_eq!(cell.mips.len(), 4);
            let dims: Vec<(u32, u32)> = cell.mips.iter().map(|m| (m.width, m.height)).collect();
            assert_eq!(dims, vec![(136, 128), (68, 64), (34, 32), (17, 16)]);
            for m in &cell.mips {
                assert_eq!(m.rgba.len(), (m.width * m.height * 4) as usize);
            }
            // Verify mip 1 matches box_down_straight(mip 0) byte-for-byte.
            assert_eq!(
                cell.mips[1].rgba,
                box_down_straight(&cell.mips[0].rgba, 136, 128)
            );
            // Verify cell_ink is positive alpha and matches source.cell_ink(sparse_idx).
            assert!(cell.cell_ink[3] > 0.05 && cell.cell_ink[3] <= 1.0);
            assert_eq!(source.cell_ink(cell.sparse_idx), Some(cell.cell_ink));
        }

        // Verify cell_ink matches EmojiSheet's eager calculation on the same cell.
        let fire_sheet_cell = source.index().cell_for("🔥").unwrap();
        let sheet_bytes = std::fs::read(crate::default_emoji_sheet()).expect("read sheet");
        let png = source
            .index()
            .cell_png_slice(&sheet_bytes, fire_sheet_cell)
            .expect("fire PNG slice");
        let decoded = crate::png_io::decode_png_rgba8(png).unwrap();
        assert_eq!(
            source.cell_ink(fire),
            Some(compute_cell_ink(decoded.as_raw(), 136, 128))
        );
    }

    #[test]
    fn sparse_emoji_source_from_bytes_works_with_font_atlas() {
        let bytes = std::fs::read(crate::default_emoji_sheet()).expect("read emoji-sheet.bin");
        let source = Arc::new(SparseEmojiSource::from_bytes(bytes).expect("parse bytes"));
        let fonts_dir = crate::repo_assets_dir().join("fonts");
        let (mut atlas, family) = glyph_font::FontChainBuilder::new()
            .fonts_dir(&fonts_dir)
            .emoji_source(Arc::clone(&source) as Arc<dyn EmojiSource>)
            .build()
            .expect("build canonical atlas");

        // Zero emoji decoded at startup.
        assert_eq!(source.allocated_count(), 0);
        let glyphs = atlas.resolve_text(
            family,
            glyph_font::Face::Regular,
            "🔥 ❤️ ❤︎ 👨‍👩‍👧 👍🏽 1️⃣ 🇺🇸 e\u{0301}",
        );
        // 8 visible clusters (spaces skipped):
        // 🔥 (bmp), ❤️ (bmp), ❤︎ (outline), 👨‍👩‍👧 (bmp), 👍🏽 (bmp), 1️⃣ (bmp), 🇺🇸 (bmp), é (outline).
        assert_eq!(glyphs.len(), 8);
        assert!(glyphs[0].is_bitmap && glyphs[0].span_cols == 2); // 🔥
        assert!(glyphs[1].is_bitmap && glyphs[1].span_cols == 2); // ❤️
        assert!(!glyphs[2].is_bitmap && glyphs[2].span_cols == 1); // ❤︎
        assert!(glyphs[3].is_bitmap && glyphs[3].span_cols == 2); // 👨‍👩‍👧
        assert!(glyphs[4].is_bitmap && glyphs[4].span_cols == 2); // 👍🏽
        assert!(glyphs[5].is_bitmap && glyphs[5].span_cols == 2); // 1️⃣
        assert!(glyphs[6].is_bitmap && glyphs[6].span_cols == 2); // 🇺🇸
        assert!(!glyphs[7].is_bitmap && glyphs[7].span_cols == 1); // e\u{0301}
        assert_eq!(source.allocated_count(), 6);
        assert_eq!(source.drain_pending().len(), 6);
    }

    #[test]
    fn emoji_atlas_params_matches_wgsl_layout() {
        assert_eq!(std::mem::size_of::<EmojiAtlasParams>(), 32);
        assert_eq!(std::mem::align_of::<EmojiAtlasParams>(), 4);
        let g = SparseEmojiGrid::required(136, 128, 20);
        let p = g.to_params();
        assert_eq!(p.cell_size, [136, 128]);
        assert_eq!(p.cols, 8);
        assert_eq!(p.rows, 4);
        assert_eq!(p.layer_size, [1088.0, 512.0]);
        assert_eq!(p.layers, 1);
        assert_eq!(p.mip_levels, 4);
    }

    #[test]
    fn gles_safe_d2_array_layers_avoids_d2_and_cube_heuristics() {
        assert_eq!(gles_safe_d2_array_layers(0), 2);
        assert_eq!(gles_safe_d2_array_layers(1), 2);
        assert_eq!(gles_safe_d2_array_layers(2), 2);
        assert_eq!(gles_safe_d2_array_layers(3), 3);
        assert_eq!(gles_safe_d2_array_layers(5), 5);
        assert_eq!(gles_safe_d2_array_layers(6), 7);
        assert_eq!(gles_safe_d2_array_layers(7), 7);
        assert_eq!(gles_safe_d2_array_layers(12), 13);
        assert_eq!(gles_safe_d2_array_layers(64), 64);
        for n in 0..=256 {
            let safe = gles_safe_d2_array_layers(n);
            assert!(safe >= n.max(2), "n={n} -> {safe}");
            assert!(!safe.is_multiple_of(6), "n={n} -> {safe}");
        }
    }

    #[test]
    fn parallel_predecode_cells_matches_serial_indices_mips_and_ink_bit_for_bit() {
        let keys: Vec<&str> = vec![
            "🔥",
            "🚀",
            "😀",
            "\u{2764}\u{FE0F}",
            "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}",
            "\u{1F44D}\u{1F3FD}",
            "1\u{FE0F}\u{20E3}",
            "1\u{20E3}", // duplicate sheet cell of keycap above
            "\u{1F1FA}\u{1F1F8}",
            "not-an-emoji",
            "🔥", // repeated key
            "🦀",
            "🎉",
            "⚡",
            "✅",
            "🌟",
            "🎯",
            "🧩",
        ];

        let serial = SparseEmojiSource::open_default().expect("open serial emoji sheet");
        let serial_indices: Vec<Option<u32>> = keys.iter().map(|k| serial.cell_for(k)).collect();
        let serial_pending = serial.drain_pending();

        let parallel = SparseEmojiSource::open_default().expect("open parallel emoji sheet");
        parallel.predecode_cells(&keys);
        assert_eq!(parallel.allocated_count(), serial.allocated_count());
        assert_eq!(parallel.revision(), serial.revision());
        let parallel_indices: Vec<Option<u32>> =
            keys.iter().map(|k| parallel.cell_for(k)).collect();
        assert_eq!(
            parallel_indices, serial_indices,
            "parallel predecode must assign identical dense sparse_idx values"
        );
        // Calling predecode_cells again with already-decoded keys is a no-op.
        let rev_before = parallel.revision();
        parallel.predecode_cells(&keys);
        assert_eq!(parallel.revision(), rev_before);

        let parallel_pending = parallel.drain_pending();
        assert_eq!(parallel_pending.len(), serial_pending.len());
        for (a, b) in parallel_pending.iter().zip(&serial_pending) {
            assert_eq!(a.sparse_idx, b.sparse_idx);
            assert_eq!(a.sheet_cell, b.sheet_cell);
            assert_eq!(a.cell_ink, b.cell_ink);
            assert_eq!(a.mips, b.mips);
        }
    }

    #[test]
    fn staged_predecode_keys_preserves_cell_for_order_and_skips_unused() {
        let src = SparseEmojiSource::open_default().expect("open emoji sheet");
        // Stage 4 keys in one order, then resolve only 2 of them in reversed order.
        src.predecode_keys(&["🚀", "🔥", "🎉", "🦀"]);
        assert_eq!(
            src.allocated_count(),
            0,
            "staging must not allocate sparse_idx before cell_for"
        );
        assert_eq!(src.revision(), 0);

        let idx_crab = src.cell_for("🦀").expect("crab emoji");
        let idx_fire = src.cell_for("🔥").expect("fire emoji");
        assert_eq!(idx_crab, 0, "first cell_for must get sparse_idx 0");
        assert_eq!(idx_fire, 1, "second cell_for must get sparse_idx 1");
        assert_eq!(
            src.allocated_count(),
            2,
            "unconsumed staged keys must never allocate GPU cells"
        );
        let pending = src.drain_pending();
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].sparse_idx, 0);
        assert_eq!(pending[1].sparse_idx, 1);
    }

    #[test]
    fn plan_cell_upload_rects_merges_full_layers_and_preserves_gaps() {
        let grid = SparseEmojiGrid::required(136, 128, 70); // 8x8x2
        let make_dummy = |sparse_idx: u32| PendingEmojiCell {
            sparse_idx,
            sheet_cell: sparse_idx,
            mips: Vec::new(),
            cell_ink: [0.0; 4],
        };

        // 70 dense cells -> layer 0 full 8x8 rect (64 cells) + layer 1 partial row 0..6 (6 cells).
        let dense: Vec<PendingEmojiCell> = (0..70).map(make_dummy).collect();
        let rects = plan_cell_upload_rects(grid, &dense);
        assert_eq!(rects.len(), 2);
        assert_eq!(
            (
                rects[0].layer,
                rects[0].col_start,
                rects[0].col_end,
                rects[0].row_start,
                rects[0].row_end,
                rects[0].cells.len()
            ),
            (0, 0, 8, 0, 8, 64)
        );
        assert_eq!(
            (
                rects[1].layer,
                rects[1].col_start,
                rects[1].col_end,
                rects[1].row_start,
                rects[1].row_end,
                rects[1].cells.len()
            ),
            (1, 0, 6, 0, 1, 6)
        );

        // Scattered cells with a gap at col 2 on row 0 and row 1:
        // (0,0),(1,0),(0,1),(1,1) -> 2x2 rect; (4,0),(5,0),(4,1),(5,1) -> 2x2 rect; gap untouched!
        let scattered: Vec<PendingEmojiCell> = [0, 1, 4, 5, 8, 9, 12, 13]
            .into_iter()
            .map(make_dummy)
            .collect();
        let srects = plan_cell_upload_rects(grid, &scattered);
        assert_eq!(srects.len(), 2);
        assert_eq!(
            (
                srects[0].col_start,
                srects[0].col_end,
                srects[0].row_start,
                srects[0].row_end
            ),
            (0, 2, 0, 2)
        );
        assert_eq!(
            (
                srects[1].col_start,
                srects[1].col_end,
                srects[1].row_start,
                srects[1].row_end
            ),
            (4, 6, 0, 2)
        );
    }
}
