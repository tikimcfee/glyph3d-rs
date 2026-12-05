//! The wall's runtime glyph assets on the CPU: the font directory and the colour-emoji sheet.
//!
//! - [`EmojiSheetArchive`] parses only the `G3ES` v1 header, cell table, codepoint table,
//!   sequence table, and raw PNG blob from `emoji-sheet.bin` (~4 ms, zero PNG decoding).
//! - [`SparseEmojiSource`] implements [`glyph_font::EmojiSource`] by allocating dense
//!   on-demand indices (`0, 1, 2, ...`) only for emoji cells actually requested, so
//!   `FontAtlas` glyph-map entries `[0, 0, 1, sparse_idx]` point directly into the wall's
//!   sparse GPU emoji texture.
//!
//! Under the `wgpu` feature, `GlyphSource` (the `glyphs` module) uploads what these hold.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use glyph_font::EmojiSource;

/// `emoji-sheet.bin` (`G3ES` v1) binary constants (`assets/atlas/FORMAT.md`).
const SHEET_MAGIC: &[u8; 4] = b"G3ES";
const SHEET_VERSION: u32 = 1;
const SHEET_HEADER_WORDS: usize = 40;
const SHEET_CELL_STRIDE: usize = 6;

/// Default directory holding the wall's runtime font files: bundle `Contents/Resources/fonts`
/// (or `<prefix>/share/glyph3d-wall/fonts`) when installed, else `<repo>/assets/fonts`.
pub fn default_fonts_dir() -> PathBuf {
    glyph_text::resolve_runtime_asset(None, "fonts/Cousine-Regular.ttf")
        .parent()
        .expect("fonts/Cousine-Regular.ttf has a parent directory")
        .to_path_buf()
}

/// One cell record in [`EmojiSheetArchive`] (`[glyph_id, png_offset, png_len]`).
#[derive(Clone, Copy, Debug)]
struct ArchiveCell {
    glyph_id: u32,
    png_offset: u32,
    png_len: u32,
}

/// Lightweight, lazy reader for `assets/atlas/emoji-sheet.bin` (`G3ES` v1).
///
/// Parses the codepoint table, sequence table, and per-cell PNG offsets in a few
/// milliseconds without decoding any PNG or loading the engine's baked `Atlas`.
/// Individual cells are decoded on first use via [`Self::decode_cell_mips`].
pub struct EmojiSheetArchive {
    cell_w: u32,
    cell_h: u32,
    mip_levels: u32,
    cells: Vec<ArchiveCell>,
    codepoints: Vec<(u32, u32)>,
    seq_max: u32,
    sequences: Vec<u32>,
    seq_leads: HashSet<u32>,
    png: Vec<u8>,
}

impl EmojiSheetArchive {
    /// Load and validate `G3ES` v1 tables + compressed PNG blob from `path`.
    pub fn load(path: &Path) -> Self {
        let t0 = std::time::Instant::now();
        let bytes = std::fs::read(path)
            .unwrap_or_else(|e| panic!("failed to read emoji sheet {}: {e}", path.display()));
        let archive = Self::from_bytes(&bytes, &path.display().to_string());
        let seq_count = archive.sequences.len() / (2 + archive.seq_max as usize);
        log::info!(
            "wall sparse emoji archive ({}): {} cells ({}x{}, {} mips), {} codepoints, {} sequences; parse {:.1} ms (0 decoded)",
            path.display(),
            archive.cells.len(),
            archive.cell_w,
            archive.cell_h,
            archive.mip_levels,
            archive.codepoints.len(),
            seq_count,
            t0.elapsed().as_secs_f64() * 1e3,
        );
        archive
    }

    /// Parse a `G3ES` v1 file from raw bytes.
    pub fn from_bytes(bytes: &[u8], what: &str) -> Self {
        assert!(
            bytes.len() >= SHEET_HEADER_WORDS * 4,
            "{what}: truncated emoji-sheet header ({} bytes)",
            bytes.len()
        );
        assert_eq!(&bytes[0..4], SHEET_MAGIC, "{what}: bad G3ES magic");
        let word = |i: usize| -> u32 {
            u32::from_le_bytes(
                bytes[i * 4..i * 4 + 4]
                    .try_into()
                    .expect("4-byte u32 slice"),
            )
        };
        let version = word(1);
        let header_bytes = word(2);
        assert_eq!(
            version, SHEET_VERSION,
            "{what}: unsupported G3ES version {version}"
        );
        assert_eq!(
            header_bytes as usize,
            SHEET_HEADER_WORDS * 4,
            "{what}: unexpected G3ES headerBytes {header_bytes}"
        );

        let cell_w = word(3);
        let cell_h = word(4);
        let cell_count = word(5) as usize;
        let cp_count = word(21) as usize;
        let seq_count = word(22) as usize;
        let seq_max = word(23);
        let png_start = word(24) as usize;
        let png_len = word(25) as usize;
        assert!(cell_w > 0 && cell_h > 0, "{what}: zero cell dimensions");
        assert_eq!(
            png_start + png_len,
            bytes.len(),
            "{what}: PNG blob does not end file"
        );

        let mut at = SHEET_HEADER_WORDS;
        let mut cells = Vec::with_capacity(cell_count);
        let mut last_gid = None;
        for i in 0..cell_count {
            let glyph_id = word(at);
            let png_offset = word(at + 4);
            let cell_png_len = word(at + 5);
            at += SHEET_CELL_STRIDE;
            assert!(
                last_gid.is_none_or(|prev| glyph_id > prev),
                "{what}: cell {i} glyph ids not strictly ascending"
            );
            last_gid = Some(glyph_id);
            assert!(
                (png_offset as usize) + (cell_png_len as usize) <= png_len,
                "{what}: cell {i} PNG range outside blob"
            );
            cells.push(ArchiveCell {
                glyph_id,
                png_offset,
                png_len: cell_png_len,
            });
        }

        let mut codepoints = Vec::with_capacity(cp_count);
        for _ in 0..cp_count {
            codepoints.push((word(at), word(at + 1)));
            at += 2;
        }
        assert!(
            codepoints.windows(2).all(|w| w[0].0 < w[1].0),
            "{what}: codepoint table not ascending"
        );

        let seq_stride = 2 + seq_max as usize;
        let seq_words = seq_count * seq_stride;
        assert!(
            (at + seq_words) * 4 <= png_start,
            "{what}: sequence table overruns PNG blob"
        );
        let mut sequences = Vec::with_capacity(seq_words);
        let mut seq_leads = HashSet::new();
        for s in 0..seq_count {
            let base = at + s * seq_stride;
            let len = word(base);
            assert!(
                len >= 2 && len <= seq_max,
                "{what}: invalid sequence length {len}"
            );
            seq_leads.insert(word(base + 2));
            for k in 0..seq_stride {
                sequences.push(word(base + k));
            }
        }

        let mip_levels = mip_levels_for_cell(cell_w, cell_h);
        Self {
            cell_w,
            cell_h,
            mip_levels,
            cells,
            codepoints,
            seq_max,
            sequences,
            seq_leads,
            png: bytes[png_start..].to_vec(),
        }
    }

    /// Cell pixel dimensions (`136, 128` for the vendored Noto sheet).
    #[inline]
    pub fn cell_size(&self) -> (u32, u32) {
        (self.cell_w, self.cell_h)
    }

    /// Number of exact box-filter mip levels supported by each cell (`4` for `136×128`).
    #[inline]
    pub fn mip_levels(&self) -> u32 {
        self.mip_levels
    }

    /// Total number of bitmap cells stored in the archive.
    #[inline]
    pub fn cell_count(&self) -> usize {
        self.cells.len()
    }

    /// Compressed PNG bytes for archive cell index `sheet_cell`.
    pub fn png_of(&self, sheet_cell: u32) -> &[u8] {
        let c = &self.cells[sheet_cell as usize];
        &self.png[c.png_offset as usize..][..c.png_len as usize]
    }

    fn cell_index_for_glyph(&self, glyph_id: u32) -> Option<u32> {
        self.cells
            .binary_search_by_key(&glyph_id, |c| c.glyph_id)
            .ok()
            .map(|idx| idx as u32)
    }

    /// Look up the archive cell index for a single Unicode scalar.
    pub fn sheet_cell_for_single(&self, cp: u32) -> Option<u32> {
        let idx = self
            .codepoints
            .binary_search_by_key(&cp, |&(k, _)| k)
            .ok()?;
        let glyph_id = self.codepoints[idx].1;
        self.cell_index_for_glyph(glyph_id)
    }

    /// Look up the archive cell index for a sequence of codepoints (with `U+FE0F` stripped).
    pub fn sheet_cell_for_sequence(&self, cps: &[u32]) -> Option<u32> {
        if cps.len() < 2 || self.sequences.is_empty() || !self.seq_leads.contains(&cps[0]) {
            return None;
        }
        let max_len = cps.len().min(self.seq_max as usize);
        for probe_len in (2..=max_len).rev() {
            if let Some(glyph_id) = self.sequence_glyph_lookup(&cps[..probe_len]) {
                if let Some(cell) = self.cell_index_for_glyph(glyph_id) {
                    return Some(cell);
                }
            }
        }
        None
    }

    fn sequence_glyph_lookup(&self, probe: &[u32]) -> Option<u32> {
        let stride = 2 + self.seq_max as usize;
        let n = self.sequences.len() / stride;
        let mut lo = 0usize;
        let mut hi = n;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let o = mid * stride;
            let len = self.sequences[o] as usize;
            let entry_cps = &self.sequences[o + 2..o + 2 + len];
            match probe.cmp(entry_cps) {
                std::cmp::Ordering::Equal => return Some(self.sequences[o + 1]),
                std::cmp::Ordering::Less => hi = mid,
                std::cmp::Ordering::Greater => lo = mid + 1,
            }
        }
        None
    }

    /// Resolve a UTF-8 cluster/emoji string (stripping `U+FE0F`) to its archive cell index.
    pub fn sheet_cell_for_text(&self, text: &str) -> Option<u32> {
        let mut key = [0u32; 16];
        let mut len = 0usize;
        for ch in text.chars() {
            let cp = ch as u32;
            if cp == 0xFE0F {
                continue;
            }
            if len == key.len() {
                return None;
            }
            key[len] = cp;
            len += 1;
        }
        if len == 0 {
            return None;
        }
        if len == 1 {
            return self.sheet_cell_for_single(key[0]);
        }
        self.sheet_cell_for_sequence(&key[..len])
    }

    /// Decode ONLY `sheet_cell`'s PNG into straight-alpha sRGB RGBA8 and generate its
    /// `mip_levels` linear-light premultiplied 2×2 box-filter mip chain.
    pub fn decode_cell_mips(&self, sheet_cell: u32) -> Vec<(u32, u32, Vec<u8>)> {
        let png = self.png_of(sheet_cell);
        let img = image::load_from_memory(png)
            .unwrap_or_else(|e| panic!("failed to decode emoji cell {sheet_cell}: {e}"))
            .into_rgba8();
        assert_eq!(
            img.dimensions(),
            (self.cell_w, self.cell_h),
            "emoji cell {sheet_cell} dimensions mismatch"
        );
        let mut chain = Vec::with_capacity(self.mip_levels as usize);
        let mut w = self.cell_w;
        let mut h = self.cell_h;
        chain.push((w, h, img.into_raw()));
        for _ in 1..self.mip_levels {
            let prev = &chain.last().expect("mip 0 exists").2;
            let next = box_down_linear_premul(prev, w, h);
            w /= 2;
            h /= 2;
            chain.push((w, h, next));
        }
        chain
    }
}

/// Maximum number of 2×2 mip levels whose footprint still tiles `(cell_w, cell_h)` with
/// integer cell boundaries (`4` for `136×128`: `136×128 -> 68×64 -> 34×32 -> 17×16`).
fn mip_levels_for_cell(mut w: u32, mut h: u32) -> u32 {
    let mut levels = 1u32;
    while w >= 2 && h >= 2 && w.is_multiple_of(2) && h.is_multiple_of(2) {
        w /= 2;
        h /= 2;
        levels += 1;
    }
    levels
}

fn srgb_to_linear_lut() -> &'static [f32; 256] {
    static LUT: OnceLock<[f32; 256]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut lut = [0.0f32; 256];
        for (i, slot) in lut.iter_mut().enumerate() {
            let c = i as f32 / 255.0;
            *slot = if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            };
        }
        lut
    })
}

#[inline]
fn linear_to_srgb_u8(l: f32) -> u8 {
    let clamped = l.clamp(0.0, 1.0);
    let s = if clamped <= 0.0031308 {
        clamped * 12.92
    } else {
        1.055 * clamped.powf(1.0 / 2.4) - 0.055
    };
    (s * 255.0 + 0.5).clamp(0.0, 255.0) as u8
}

/// 2×2 box downsample of a straight-alpha sRGB RGBA8 cell in **premultiplied linear-light**
/// space, returned as straight-alpha sRGB RGBA8.
///
/// Premultiplied weighting keeps transparent texels' arbitrary palette RGB from bleeding dark
/// fringes into opaque edges, and linear-light averaging matches `Rgba8UnormSrgb` hardware
/// sampling so bright saturated emoji don't darken when minified.
fn box_down_linear_premul(src: &[u8], w: u32, h: u32) -> Vec<u8> {
    assert!(w.is_multiple_of(2) && h.is_multiple_of(2));
    let lut = srgb_to_linear_lut();
    let (w, h) = (w as usize, h as usize);
    let (ow, oh) = (w / 2, h / 2);
    let mut out = vec![0u8; ow * oh * 4];
    let src_stride = w * 4;
    for y in 0..oh {
        let row0 = &src[(2 * y) * src_stride..(2 * y + 1) * src_stride];
        let row1 = &src[(2 * y + 1) * src_stride..(2 * y + 2) * src_stride];
        let dst_row = &mut out[y * ow * 4..(y + 1) * ow * 4];
        for x in 0..ow {
            let x8 = x * 8;
            let p = [
                &row0[x8..x8 + 4],
                &row0[x8 + 4..x8 + 8],
                &row1[x8..x8 + 4],
                &row1[x8 + 4..x8 + 8],
            ];
            let mut sum_r = 0.0f32;
            let mut sum_g = 0.0f32;
            let mut sum_b = 0.0f32;
            let mut sum_a = 0.0f32;
            for px in p {
                let a = px[3] as f32 / 255.0;
                sum_r += lut[px[0] as usize] * a;
                sum_g += lut[px[1] as usize] * a;
                sum_b += lut[px[2] as usize] * a;
                sum_a += a;
            }
            let o = x * 4;
            let avg_a = sum_a * 0.25;
            let a_u8 = (avg_a * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            dst_row[o + 3] = a_u8;
            if sum_a > 1e-6 {
                let inv = 1.0 / sum_a;
                dst_row[o] = linear_to_srgb_u8(sum_r * inv);
                dst_row[o + 1] = linear_to_srgb_u8(sum_g * inv);
                dst_row[o + 2] = linear_to_srgb_u8(sum_b * inv);
            }
        }
    }
    out
}

#[derive(Default)]
struct SparseEmojiState {
    sheet_to_sparse: HashMap<u32, u32>,
    sparse_to_sheet: Vec<u32>,
    pending: Vec<u32>,
}

enum ArchiveBacking {
    Loaded(Arc<EmojiSheetArchive>),
    Lazy {
        path: PathBuf,
        loaded: OnceLock<Arc<EmojiSheetArchive>>,
    },
}

/// On-demand [`glyph_font::EmojiSource`] backed by [`EmojiSheetArchive`].
///
/// Assigns dense sparse cell indices (`0, 1, 2, ...`) only to emoji cells actually queried,
/// queuing newly allocated cells for [`GlyphSource::sync`](super::glyphs::GlyphSource::sync) to decode and upload into the
/// wall's sparse GPU emoji texture. When constructed with [`Self::from_path`], the 10 MiB
/// `emoji-sheet.bin` archive is not even read or parsed until the first emoji lookup.
pub struct SparseEmojiSource {
    archive: ArchiveBacking,
    state: Mutex<SparseEmojiState>,
}

impl SparseEmojiSource {
    pub fn new(archive: Arc<EmojiSheetArchive>) -> Self {
        Self {
            archive: ArchiveBacking::Loaded(archive),
            state: Mutex::new(SparseEmojiState::default()),
        }
    }

    /// Defer reading and parsing `emoji-sheet.bin` at `path` until the first emoji lookup.
    pub fn from_path(path: PathBuf) -> Self {
        Self {
            archive: ArchiveBacking::Lazy {
                path,
                loaded: OnceLock::new(),
            },
            state: Mutex::new(SparseEmojiState::default()),
        }
    }

    /// Whether the backing [`EmojiSheetArchive`] has been read and parsed from disk.
    pub fn is_archive_loaded(&self) -> bool {
        match &self.archive {
            ArchiveBacking::Loaded(_) => true,
            ArchiveBacking::Lazy { loaded, .. } => loaded.get().is_some(),
        }
    }

    #[cfg(feature = "wgpu")]
    pub(super) fn archive_if_loaded(&self) -> Option<&EmojiSheetArchive> {
        match &self.archive {
            ArchiveBacking::Loaded(a) => Some(a.as_ref()),
            ArchiveBacking::Lazy { loaded, .. } => loaded.get().map(Arc::as_ref),
        }
    }

    pub fn archive(&self) -> &EmojiSheetArchive {
        match &self.archive {
            ArchiveBacking::Loaded(a) => a.as_ref(),
            ArchiveBacking::Lazy { path, loaded } => loaded
                .get_or_init(|| {
                    let _s = super::startup::span("emoji_archive_parse");
                    Arc::new(EmojiSheetArchive::load(path))
                })
                .as_ref(),
        }
    }

    /// Number of unique emoji cells allocated so far.
    pub fn allocated_count(&self) -> u32 {
        self.state
            .lock()
            .expect("sparse emoji state lock")
            .sparse_to_sheet
            .len() as u32
    }

    /// Archive cell index backing a previously allocated `sparse_idx`.
    pub fn sheet_cell_of(&self, sparse_idx: u32) -> Option<u32> {
        self.state
            .lock()
            .expect("sparse emoji state lock")
            .sparse_to_sheet
            .get(sparse_idx as usize)
            .copied()
    }

    /// Drain newly allocated `(sparse_idx, sheet_cell)` pairs and return `(pending, total_allocated)`.
    #[cfg(feature = "wgpu")]
    pub(super) fn take_pending(&self) -> (Vec<(u32, u32)>, u32) {
        let mut guard = self.state.lock().expect("sparse emoji state lock");
        let st = &mut *guard;
        let total = st.sparse_to_sheet.len() as u32;
        if st.pending.is_empty() {
            return (Vec::new(), total);
        }
        let sparse_to_sheet = &st.sparse_to_sheet;
        let pending = st
            .pending
            .drain(..)
            .map(|sparse_idx| (sparse_idx, sparse_to_sheet[sparse_idx as usize]))
            .collect();
        (pending, total)
    }
}

impl EmojiSource for SparseEmojiSource {
    fn cell_for(&self, text: &str) -> Option<u32> {
        if text.is_ascii() {
            return None;
        }
        let sheet_cell = self.archive().sheet_cell_for_text(text)?;
        let mut st = self.state.lock().expect("sparse emoji state lock");
        if let Some(&sparse_idx) = st.sheet_to_sparse.get(&sheet_cell) {
            return Some(sparse_idx);
        }
        let sparse_idx = st.sparse_to_sheet.len() as u32;
        st.sheet_to_sparse.insert(sheet_cell, sparse_idx);
        st.sparse_to_sheet.push(sheet_cell);
        st.pending.push(sparse_idx);
        Some(sparse_idx)
    }
}

#[cfg(test)]
mod archive_tests {
    use super::*;

    /// Verifies `EmojiSheetArchive` agrees with the baked `Atlas` on every single
    /// codepoint and every single multi-codepoint sequence in `emoji-sheet.bin`.
    #[test]
    fn archive_matches_baked_atlas_codepoints_and_sequences() {
        let sheet_path = glyph_text::default_emoji_sheet();
        let archive = EmojiSheetArchive::load(&sheet_path);
        let baked = glyph_text::atlas::Atlas::load(&sheet_path);

        assert_eq!(
            archive.cell_size(),
            (baked.emoji.sheet.cell_w, baked.emoji.sheet.cell_h)
        );
        assert_eq!(archive.cell_count(), baked.emoji.sheet.cells.len());
        assert_eq!(archive.mip_levels(), baked.emoji.mip_levels);

        // Every codepoint in EmojiSheet matches.
        for &(cp, gid) in &baked.emoji.sheet.codepoints {
            let expected = baked
                .emoji
                .sheet
                .cells
                .binary_search_by_key(&gid, |c| c.glyph_id)
                .ok()
                .map(|i| i as u32);
            assert_eq!(
                archive.sheet_cell_for_single(cp),
                expected,
                "single-codepoint mismatch for U+{cp:04X}"
            );
        }

        // Every sequence in the baked trie matches.
        let stride = 2 + baked.trie.seq_max as usize;
        let seq_count = baked.trie.sequences.len() / stride;
        assert_eq!(seq_count, baked.emoji.sheet.sequence_count as usize);
        for i in 0..seq_count {
            let o = i * stride;
            let slot = baked.trie.sequences[o];
            let len = baked.trie.sequences[o + 1] as usize;
            let cps = &baked.trie.sequences[o + 2..o + 2 + len];
            let expected = baked.trie.emoji_cell[slot as usize];
            assert_eq!(
                archive.sheet_cell_for_sequence(cps),
                expected,
                "sequence mismatch at index {i} ({cps:X?})"
            );
        }
    }
}
