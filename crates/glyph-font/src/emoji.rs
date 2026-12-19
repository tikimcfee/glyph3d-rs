//! Colour-emoji bitmap source trait and canonical zero-dependency `G3ES` (`emoji-sheet.bin`) parser.
//!
//! `glyph-font` stays independent of GPU/PNG decoding code: a host hands [`crate::FontAtlas`]
//! any [`EmojiSource`] (trait object or closure) answering which bitmap-sheet cell index draws a
//! codepoint or sequence, and [`crate::FontAtlas`] writes `[0, 0, GLYPH_MODE_BITMAP (1), cell]` into its
//! glyph-map texture — the exact layout `assets/atlas/glyphmap.bin`, `stage_cells.wgsl`, and
//! `glyph_field_derived.wgsl` expect.
//!
//! [`EmojiSheetIndex`] is the canonical parser for `G3ES` v1 files (`assets/atlas/FORMAT.md`):
//! it parses and validates the complete 160-byte header, per-cell table ([`G3esCellEntry`]),
//! codepoint table, and sequence table in zero-dependency Rust without decoding any PNGs, and
//! provides [`EmojiSheetIndex::cell_png_slice`] so downstream consumers (`glyph-text`) can
//! decode cells lazily on demand.

use std::cmp::Ordering;
use std::fmt;
use std::path::Path;

/// Source of colour-emoji bitmap sheet cell indices for [`crate::FontAtlas`].
///
/// Any closure `Fn(&str) -> Option<u32> + Send + Sync` implements this trait automatically.
pub trait EmojiSource: Send + Sync {
    /// Return the bitmap sheet cell index that draws `text` (a single emoji scalar or an emoji
    /// sequence such as a ZWJ family, flag, skin-tone modifier, keycap, or VS16 presentation),
    /// or `None` if the sheet has no bitmap cell for it.
    fn cell_for(&self, text: &str) -> Option<u32>;

    /// Optional batch hint to pre-decode unseen emoji cells for `keys` (for example in parallel
    /// across worker threads) before serial [`Self::cell_for`] resolution.
    ///
    /// Implementations that decode eagerly or perform no deferred work inherit this no-op.
    fn predecode_keys(&self, _keys: &[&str]) {}
}

impl<F> EmojiSource for F
where
    F: Fn(&str) -> Option<u32> + Send + Sync,
{
    fn cell_for(&self, text: &str) -> Option<u32> {
        (self)(text)
    }
}

/// Errors returned when parsing a `G3ES` (`emoji-sheet.bin`) index.
#[derive(Debug)]
pub enum EmojiSheetError {
    Io(std::io::Error),
    Invalid(&'static str),
}

impl fmt::Display for EmojiSheetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "failed to read emoji sheet: {e}"),
            Self::Invalid(msg) => write!(f, "invalid G3ES emoji sheet: {msg}"),
        }
    }
}

impl std::error::Error for EmojiSheetError {}

/// One record in a `G3ES` sheet's cell table (`[glyph_id, layer, x, y, png_offset, png_len]`).
///
/// `png_offset` is relative to the start of the file's PNG blob ([`EmojiSheetIndex::png_data_offset`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct G3esCellEntry {
    pub glyph_id: u32,
    pub layer: u32,
    pub x: u32,
    pub y: u32,
    pub png_offset: u32,
    pub png_len: u32,
}

const G3ES_HEADER_WORDS: usize = 40;
const G3ES_CELL_STRIDE: usize = 6;
const G3ES_MAGIC: &[u8; 4] = b"G3ES";

/// Canonical zero-dependency CPU index parsed from a `G3ES` v1 (`assets/atlas/emoji-sheet.bin`) file.
///
/// Holds the validated 40-word header, cell table, full cmap table, bitmap-backed codepoint table,
/// and sequence table without decoding any PNGs. Maps single codepoints and multi-codepoint
/// sequences (with `U+FE0F` stripped) to their cell index (`0..cell_count`) in the cell table.
#[derive(Clone, Debug)]
pub struct EmojiSheetIndex {
    cell_w: u32,
    cell_h: u32,
    cols: u32,
    rows_per_layer: u32,
    layers: u32,
    layer_w: u32,
    layer_h: u32,
    ppem: u32,
    strike_ascender: i32,
    strike_descender: i32,
    bearing_x: i32,
    bearing_y: i32,
    advance_px: u32,
    font_upem: u32,
    hhea_ascender: i32,
    hhea_descender: i32,
    num_glyphs: u32,
    png_data_offset: usize,
    png_data_len: usize,
    font_sha256: [u32; 8],
    /// Cell table sorted strictly ascending by `glyph_id`; index `i` is the sheet cell index.
    cells: Vec<G3esCellEntry>,
    /// Verbatim G3ES codepoint table: every `(codepoint, glyph_id)` cmap entry, sorted ascending.
    cmap: Vec<(u32, u32)>,
    /// Sorted `(codepoint, cell_index)` pairs for every single-codepoint cmap entry with a cell.
    codepoints: Vec<(u32, u32)>,
    /// Sequence records packed as `[cell_index, len, cp_0..cp_{seq_max-1}]`, sorted by sequence.
    sequences: Vec<u32>,
    /// Sequence count recorded in header word 22.
    raw_sequence_count: u32,
    seq_max: usize,
}

impl EmojiSheetIndex {
    /// Load and parse the header and lookup tables of a `G3ES` file from disk.
    pub fn load(path: &Path) -> Result<Self, EmojiSheetError> {
        let bytes = std::fs::read(path).map_err(EmojiSheetError::Io)?;
        Self::parse(&bytes)
    }

    /// Parse and validate the full header, cell table, codepoint table, and sequence table
    /// from raw `G3ES` v1 bytes.
    pub fn parse(bytes: &[u8]) -> Result<Self, EmojiSheetError> {
        if bytes.len() < G3ES_HEADER_WORDS * 4 {
            return Err(EmojiSheetError::Invalid(
                "shorter than 160-byte G3ES header",
            ));
        }
        if &bytes[0..4] != G3ES_MAGIC {
            return Err(EmojiSheetError::Invalid("bad magic (expected G3ES)"));
        }
        let word = |i: usize| -> u32 {
            u32::from_le_bytes(
                bytes[i * 4..i * 4 + 4]
                    .try_into()
                    .expect("4-byte aligned word"),
            )
        };
        if word(1) != 1 {
            return Err(EmojiSheetError::Invalid("unsupported G3ES version"));
        }
        if word(2) as usize != G3ES_HEADER_WORDS * 4 {
            return Err(EmojiSheetError::Invalid("unexpected G3ES header size"));
        }

        let cell_w = word(3);
        let cell_h = word(4);
        let cell_count = word(5) as usize;
        let cols = word(6);
        let rows_per_layer = word(7);
        let layers = word(8);
        let layer_w = word(9);
        let layer_h = word(10);
        let ppem = word(11);
        let strike_ascender = word(12) as i32;
        let strike_descender = word(13) as i32;
        let bearing_x = word(14) as i32;
        let bearing_y = word(15) as i32;
        let advance_px = word(16);
        let font_upem = word(17);
        let hhea_ascender = word(18) as i32;
        let hhea_descender = word(19) as i32;
        let num_glyphs = word(20);
        let cp_count = word(21) as usize;
        let raw_sequence_count = word(22);
        let seq_count = raw_sequence_count as usize;
        let seq_max = word(23) as usize;
        let png_data_offset = word(24) as usize;
        let png_data_len = word(25) as usize;

        if cell_w == 0 || cell_h == 0 || layers == 0 {
            return Err(EmojiSheetError::Invalid("degenerate geometry"));
        }
        let grid_w = u64::from(cols) * u64::from(cell_w);
        let grid_h = u64::from(rows_per_layer) * u64::from(cell_h);
        if grid_w > u64::from(layer_w) || grid_h != u64::from(layer_h) {
            return Err(EmojiSheetError::Invalid("layer geometry"));
        }
        let layer_cap = u64::from(cols) * u64::from(rows_per_layer) * u64::from(layers);
        if layer_cap < cell_count as u64 {
            return Err(EmojiSheetError::Invalid("layers cannot hold every cell"));
        }
        if png_data_offset.checked_add(png_data_len) != Some(bytes.len()) {
            return Err(EmojiSheetError::Invalid("PNG blob does not end the file"));
        }

        let seq_stride = 2usize
            .checked_add(seq_max)
            .ok_or(EmojiSheetError::Invalid("seq_max overflow"))?;
        let needed_words = G3ES_HEADER_WORDS
            .checked_add(
                cell_count
                    .checked_mul(G3ES_CELL_STRIDE)
                    .ok_or(EmojiSheetError::Invalid("cell table overflow"))?,
            )
            .and_then(|n| n.checked_add(cp_count.checked_mul(2)?))
            .and_then(|n| n.checked_add(seq_count.checked_mul(seq_stride)?))
            .and_then(|n| n.checked_add(cell_count.checked_add(1)?))
            .ok_or(EmojiSheetError::Invalid("tables size overflow"))?;
        if needed_words
            .checked_mul(4)
            .is_none_or(|b| b > png_data_offset)
        {
            return Err(EmojiSheetError::Invalid("tables overrun the PNG blob"));
        }

        let mut font_sha256 = [0u32; 8];
        for (i, slot) in font_sha256.iter_mut().enumerate() {
            *slot = word(32 + i);
        }

        // Cell table: strictly ascending by glyph_id; position `i` IS the cell index.
        let mut at = G3ES_HEADER_WORDS;
        let mut cells = Vec::with_capacity(cell_count);
        let mut last_gid: Option<u32> = None;
        for _ in 0..cell_count {
            let entry = G3esCellEntry {
                glyph_id: word(at),
                layer: word(at + 1),
                x: word(at + 2),
                y: word(at + 3),
                png_offset: word(at + 4),
                png_len: word(at + 5),
            };
            at += G3ES_CELL_STRIDE;

            if last_gid.is_some_and(|g| entry.glyph_id <= g) {
                return Err(EmojiSheetError::Invalid("cell glyph ids not ascending"));
            }
            last_gid = Some(entry.glyph_id);
            if entry.layer >= layers
                || entry.x.checked_add(cell_w).is_none_or(|x1| x1 > layer_w)
                || entry.y.checked_add(cell_h).is_none_or(|y1| y1 > layer_h)
            {
                return Err(EmojiSheetError::Invalid("cell outside its layer"));
            }
            if (entry.png_offset as usize)
                .checked_add(entry.png_len as usize)
                .is_none_or(|end| end > png_data_len)
            {
                return Err(EmojiSheetError::Invalid("cell PNG range outside the blob"));
            }
            cells.push(entry);
        }

        let cell_of_glyph = |gid: u32| -> Option<u32> {
            cells
                .binary_search_by_key(&gid, |c| c.glyph_id)
                .ok()
                .map(|i| i as u32)
        };

        // Codepoint table: `[cp, gid]` sorted strictly ascending by cp.
        let mut cmap = Vec::with_capacity(cp_count);
        let mut codepoints = Vec::with_capacity(cp_count);
        let mut last_cp: Option<u32> = None;
        for _ in 0..cp_count {
            let cp = word(at);
            let gid = word(at + 1);
            at += 2;
            if last_cp.is_some_and(|prev| cp <= prev) {
                return Err(EmojiSheetError::Invalid("codepoints not ascending"));
            }
            last_cp = Some(cp);
            cmap.push((cp, gid));
            if let Some(cell) = cell_of_glyph(gid) {
                codepoints.push((cp, cell));
            }
        }

        // Sequence table: `[len, gid, cp_0..cp_{seq_max-1}]`, sorted by codepoint sequence.
        let mut sequences = Vec::with_capacity(seq_count * seq_stride);
        for _ in 0..seq_count {
            let len = word(at);
            if len as usize > seq_max {
                return Err(EmojiSheetError::Invalid("sequence length exceeds seq_max"));
            }
            let gid = word(at + 1);
            let Some(cell) = cell_of_glyph(gid) else {
                at += seq_stride;
                continue;
            };
            sequences.push(cell);
            sequences.push(len);
            for k in 0..seq_max {
                sequences.push(word(at + 2 + k));
            }
            at += seq_stride;
        }

        Ok(Self {
            cell_w,
            cell_h,
            cols,
            rows_per_layer,
            layers,
            layer_w,
            layer_h,
            ppem,
            strike_ascender,
            strike_descender,
            bearing_x,
            bearing_y,
            advance_px,
            font_upem,
            hhea_ascender,
            hhea_descender,
            num_glyphs,
            png_data_offset,
            png_data_len,
            font_sha256,
            cells,
            cmap,
            codepoints,
            sequences,
            raw_sequence_count,
            seq_max,
        })
    }

    /// Cell bitmap width in texels (e.g. `136`).
    #[inline]
    pub fn cell_w(&self) -> u32 {
        self.cell_w
    }

    /// Cell bitmap height in texels (e.g. `128`).
    #[inline]
    pub fn cell_h(&self) -> u32 {
        self.cell_h
    }

    /// Number of cell columns per sheet layer.
    #[inline]
    pub fn cols(&self) -> u32 {
        self.cols
    }

    /// Number of cell rows per sheet layer (`rowsPerLayer`).
    #[inline]
    pub fn rows(&self) -> u32 {
        self.rows_per_layer
    }

    /// Number of layers in the baked sheet geometry.
    #[inline]
    pub fn layers(&self) -> u32 {
        self.layers
    }

    /// Full layer texture width in texels (padded for upload alignment).
    #[inline]
    pub fn layer_w(&self) -> u32 {
        self.layer_w
    }

    /// Full layer texture height in texels (`rows * cell_h`).
    #[inline]
    pub fn layer_h(&self) -> u32 {
        self.layer_h
    }

    /// Strike PPEM recorded in the G3ES header.
    #[inline]
    pub fn ppem(&self) -> u32 {
        self.ppem
    }

    /// Strike ascender in pixels.
    #[inline]
    pub fn strike_ascender(&self) -> i32 {
        self.strike_ascender
    }

    /// Strike descender in pixels (negative).
    #[inline]
    pub fn strike_descender(&self) -> i32 {
        self.strike_descender
    }

    /// Horizontal bearing X in pixels.
    #[inline]
    pub fn bearing_x(&self) -> i32 {
        self.bearing_x
    }

    /// Vertical bearing Y in pixels.
    #[inline]
    pub fn bearing_y(&self) -> i32 {
        self.bearing_y
    }

    /// Bitmap advance width in pixels.
    #[inline]
    pub fn advance_px(&self) -> u32 {
        self.advance_px
    }

    /// Source font units-per-em.
    #[inline]
    pub fn font_upem(&self) -> u32 {
        self.font_upem
    }

    /// Source font `hhea` ascender.
    #[inline]
    pub fn hhea_ascender(&self) -> i32 {
        self.hhea_ascender
    }

    /// Source font `hhea` descender.
    #[inline]
    pub fn hhea_descender(&self) -> i32 {
        self.hhea_descender
    }

    /// Source font `maxp.numGlyphs`.
    #[inline]
    pub fn num_glyphs(&self) -> u32 {
        self.num_glyphs
    }

    /// Byte offset of the concatenated PNG blob within the `G3ES` file (`pngStart`).
    #[inline]
    pub fn png_data_offset(&self) -> usize {
        self.png_data_offset
    }

    /// Byte length of the concatenated PNG blob (`pngBytes`).
    #[inline]
    pub fn png_data_len(&self) -> usize {
        self.png_data_len
    }

    /// SHA-256 digest of the source emoji font (8 little-endian `u32` words).
    #[inline]
    pub fn font_sha256(&self) -> [u32; 8] {
        self.font_sha256
    }

    /// Total number of bitmap cells in the sheet.
    #[inline]
    pub fn cell_count(&self) -> u32 {
        self.cells.len() as u32
    }

    /// Full cell table (sorted strictly ascending by `glyph_id`).
    #[inline]
    pub fn cells(&self) -> &[G3esCellEntry] {
        &self.cells
    }

    /// Cell entry at index `idx` (`0..self.cell_count()`).
    #[inline]
    pub fn cell_entry(&self, idx: u32) -> Option<G3esCellEntry> {
        self.cells.get(idx as usize).copied()
    }

    /// Slice the verbatim PNG payload for `cell` out of the original `G3ES` file bytes.
    ///
    /// Returns `None` if `cell >= cell_count()` or if `bytes` is shorter than the cell's range.
    #[inline]
    pub fn cell_png_slice<'a>(&self, bytes: &'a [u8], cell: u32) -> Option<&'a [u8]> {
        let entry = self.cell_entry(cell)?;
        let start = self
            .png_data_offset
            .checked_add(entry.png_offset as usize)?;
        let end = start.checked_add(entry.png_len as usize)?;
        bytes.get(start..end)
    }

    /// Sorted `(codepoint, cell_index)` pairs for every single-codepoint cmap entry with a cell.
    #[inline]
    pub fn codepoints(&self) -> &[(u32, u32)] {
        &self.codepoints
    }

    /// Verbatim sorted `(codepoint, glyph_id)` cmap entries from the G3ES codepoint table
    /// (including entries whose glyph has no bitmap cell, such as space, ZWJ, and tags).
    #[inline]
    pub fn cmap_entries(&self) -> &[(u32, u32)] {
        &self.cmap
    }

    /// Longest sequence length (`seqMax`) in the sequence table.
    #[inline]
    pub fn seq_max(&self) -> usize {
        self.seq_max
    }

    /// Packed sequence table: records of stride `2 + self.seq_max()`, each formatted as
    /// `[cell_index, len, cp_0, ..., cp_{seq_max-1}]`, sorted lexicographically by sequence.
    #[inline]
    pub fn sequences(&self) -> &[u32] {
        &self.sequences
    }

    /// Number of multi-codepoint sequence bitmap mappings that resolve to a cell.
    #[inline]
    pub fn sequence_count(&self) -> usize {
        if self.seq_max == 0 {
            0
        } else {
            self.sequences.len() / (2 + self.seq_max)
        }
    }

    /// Raw sequence count recorded in header word 22.
    #[inline]
    pub fn raw_sequence_count(&self) -> u32 {
        self.raw_sequence_count
    }

    /// Look up a single codepoint's bitmap cell index.
    pub fn cell_for_codepoint(&self, cp: u32) -> Option<u32> {
        self.codepoints
            .binary_search_by_key(&cp, |&(k, _)| k)
            .ok()
            .map(|i| self.codepoints[i].1)
    }

    /// Look up an exact `U+FE0F`-stripped codepoint sequence in the sequence table.
    pub fn cell_for_sequence(&self, cps: &[u32]) -> Option<u32> {
        if self.sequences.is_empty() || cps.len() < 2 || cps.len() > self.seq_max {
            return None;
        }
        let stride = 2 + self.seq_max;
        let n = self.sequences.len() / stride;
        let mut lo = 0usize;
        let mut hi = n;
        while lo < hi {
            let mid = (lo + hi) / 2;
            let o = mid * stride;
            let len = self.sequences[o + 1] as usize;
            let entry_cps = &self.sequences[o + 2..o + 2 + len];
            if cmp_seq(cps, entry_cps) == Ordering::Greater {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo < n {
            let o = lo * stride;
            let len = self.sequences[o + 1] as usize;
            let entry_cps = &self.sequences[o + 2..o + 2 + len];
            if cmp_seq(cps, entry_cps) == Ordering::Equal {
                return Some(self.sequences[o]);
            }
        }
        None
    }
}

impl EmojiSource for EmojiSheetIndex {
    fn cell_for(&self, text: &str) -> Option<u32> {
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
            return self.cell_for_codepoint(key[0]);
        }
        // Probe longest matching prefix >= 2.
        let max_probe = len.min(self.seq_max);
        for probe_len in (2..=max_probe).rev() {
            if let Some(cell) = self.cell_for_sequence(&key[..probe_len]) {
                return Some(cell);
            }
        }
        None
    }
}

#[inline]
fn cmp_seq(a: &[u32], b: &[u32]) -> Ordering {
    for (&x, &y) in a.iter().zip(b.iter()) {
        match x.cmp(&y) {
            Ordering::Equal => {}
            ord => return ord,
        }
    }
    a.len().cmp(&b.len())
}
