//! The reader of the recorded corpus, `engine/fixtures/*.pipe.bin`: the JS engine's answers for
//! 26 inputs, value for value. `parity` (tests) holds the trie, the fold and the reference
//! layout to them bit-exact, and `hyper_oracle` runs the production engine on the same inputs.
//!
//! THE FORMAT is the v5 `.pipe.bin`, as read below section for section. It
//! is frozen on disk and deliberately independent of any layer's container:
//! it carries the oracle's VALUES, and each loader realizes its own carriers.
//! This one performs the carrier split the layout itself uses — trie
//! measures narrowed f64 -> f32, identity and bitfield to native u32 —
//! because a checker that carries values differently from the thing it
//! checks is a second implementation with its own bugs.
//!
//! How the parse is checked: the reader consumes the whole file or refuses it, and every
//! comparison diffs lanes computed FROM the parsed values against the expected lanes in the
//! same file, so a wrong stride, field order or carrier split diverges there.

use std::path::Path;

use crate::fold::Item;
use crate::glyph_trie::BLOCK_SHIFT;
use crate::text::{ResolveGlyph, WorldEntry};

/// 'G3DF' — a pipeline fixture.
const PIPE_MAGIC: u32 = 0x4644_3347;
const PIPE_VERSION: u32 = 5;

/// Fixture lane strides. These are the ON-DISK strides from
/// `schema/glyph-identity.json` (FIXTURE_MEASURE_STRIDE / FIXTURE_COUNT_STRIDE),
/// NOT any engine buffer's stride. Do not "unify" them with the container
/// strides in glyph_schema — they are frozen for different reasons.
pub const FIXTURE_MEASURE_STRIDE: usize = 8;
pub const FIXTURE_COUNT_STRIDE: usize = 4;

// The lane sets below are COMPLETE on purpose, not as-needed: they are the
// on-disk schema, and a partial transcription is how a stride quietly means two
// things. LINE_ADV, ORD and F_MISSING have no non-test caller yet — stages 2-4
// bring them in — and dropping them now would only mean re-deriving them later
// from the same source.
pub const FIX_M_X: usize = 0;
pub const FIX_M_Y: usize = 1;
pub const FIX_M_Z: usize = 2;
pub const FIX_M_ADVANCE: usize = 3;
pub const FIX_M_HEIGHT: usize = 4;
pub const FIX_M_GLYPH_ID: usize = 5;
pub const FIX_M_BASE_X: usize = 6;
pub const FIX_M_LINE_ADV: usize = 7;

pub const FIX_C_ROW: usize = 0;
pub const FIX_C_COL: usize = 1;
pub const FIX_C_FLAGS: usize = 2;
pub const FIX_C_ORD: usize = 3;

/// Fold flags, as the fixture's FLAGS lane carries them.
pub const F_LEADER: u32 = 1;
pub const F_MISSING: u32 = 8;

/// FIXTURE lane name for diagnostics — fixture order, not container order.
pub fn measure_lane_name(lane: usize) -> &'static str {
    match lane {
        0 => "X",
        1 => "Y",
        2 => "Z",
        3 => "ADVANCE",
        4 => "HEIGHT",
        5 => "GLYPH_ID",
        6 => "BASE_X",
        7 => "LINE_ADV",
        _ => "M_?",
    }
}

pub fn count_lane_name(lane: usize) -> &'static str {
    match lane {
        0 => "ROW",
        1 => "COL",
        2 => "FLAGS",
        3 => "ORD",
        _ => "C_?",
    }
}

/// `trunc_nonneg`: `max(0, trunc(v || 0))`, the
/// oracle's boundary semantics. Applied ONCE here, where f64 VALUES enter,
/// rather than at every read site.
fn trunc_nonneg(v: f64) -> i64 {
    if v.is_nan() || v <= 0.0 {
        0
    } else {
        v.trunc() as i64
    }
}

/// Little-endian packed reader. Every read is bounds-checked and reports the
/// offset it wanted, so a truncated or misparsed file names its own failure
/// instead of panicking somewhere downstream.
pub(crate) struct Reader<'a> {
    data: &'a [u8],
    pub(crate) at: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, at: 0 }
    }

    fn need(&self, n: usize, what: &str) -> Result<(), String> {
        if self.at + n > self.data.len() {
            Err(format!(
                "truncated at offset {} reading {} ({} bytes needed, {} left)",
                self.at,
                what,
                n,
                self.data.len() - self.at
            ))
        } else {
            Ok(())
        }
    }

    pub(crate) fn u32(&mut self) -> Result<u32, String> {
        self.need(4, "u32")?;
        let v = u32::from_le_bytes(self.data[self.at..self.at + 4].try_into().unwrap());
        self.at += 4;
        Ok(v)
    }

    pub(crate) fn u64(&mut self) -> Result<u64, String> {
        let lo = self.u32()? as u64;
        let hi = self.u32()? as u64;
        Ok(lo | (hi << 32))
    }

    pub(crate) fn f64(&mut self) -> Result<f64, String> {
        Ok(f64::from_bits(self.u64()?))
    }

    pub(crate) fn take_bytes(&mut self, n: usize) -> Result<Vec<u8>, String> {
        self.need(n, "byte block")?;
        let v = self.data[self.at..self.at + n].to_vec();
        self.at += n;
        Ok(v)
    }
}

/// The fixture's own trie, in the carriers this layer realizes.
///
/// On disk a v3 fixture stores blocks as f64 VALUES in entry-major lane order
/// [GLYPH_ID, ADVANCE, HEIGHT, FLAGS] — which is exactly why the corpus
/// survived the trie's container moving on BOTH sides of the oracle. The split
/// below is this loader's realization.
pub struct FixtureTrie {
    pub block_index: Vec<u32>,
    /// measures, 2 per entry: [ADVANCE, HEIGHT]
    pub blocks_m: Vec<f32>,
    /// identity + bitfield, 2 per entry: [GLYPH_ID, FLAGS]
    pub blocks_c: Vec<u32>,
    /// v5: the sequence payload — the flat [slot, len, cps..] x seq_count table
    /// a cluster-mode item resolves against. Empty = "no sequences". Rides the
    /// trie exactly like the v2 blob's sections ride the engine's Trie.
    pub seq: Vec<u32>,
    pub seq_max: u32,
    /// The head advance a resolved sequence carries (NaN when seq is empty —
    /// the generator's "poison the value that must be absent" rule).
    pub bitmap_advance: f32,
}

impl ResolveGlyph for FixtureTrie {
    /// The same two dependent loads as `TrieTable::lookup`, including the
    /// out-of-range contract settled in 0ae7010: a codepoint past the last
    /// Unicode scalar resolves through storage block 0, the shared missing
    /// block, rather than reading off the end of the block index.
    fn resolve(&self, cp: u32) -> WorldEntry {
        let block = if cp <= 0x10FFFF {
            self.block_index[(cp >> BLOCK_SHIFT) as usize]
        } else {
            0
        };
        let e = ((block << BLOCK_SHIFT) | (cp & 0xFF)) as usize;
        WorldEntry {
            glyph_id: self.blocks_c[e * 2],
            advance: self.blocks_m[e * 2],
            height: self.blocks_m[e * 2 + 1],
            flags: self.blocks_c[e * 2 + 1],
        }
    }

    /// The v5 payload (the cluster sequence table), carried on the trie.
    fn cluster_table(&self) -> Option<(&[u32], u32, f32)> {
        if self.seq.is_empty() {
            None
        } else {
            Some((&self.seq, self.seq_max, self.bitmap_advance))
        }
    }
}

/// One 'G3DF' case: inputs (bytes, trie, items) + the oracle's expected outputs.
pub struct PipeFixture {
    pub name: String,
    pub byte_len: usize,
    pub item_count: usize,
    pub bytes: Vec<u8>,
    pub trie: FixtureTrie,
    pub items: Vec<Item>,
    pub exp_leaders: u32,
    pub exp_misses: Vec<u32>,
    pub exp_ord_to_byte: Vec<u32>,
    /// VALUES (f64 carrier) — narrowed to f32 at COMPARISON, once.
    pub exp_measures: Vec<f64>,
    /// EXACT — counts have no carrier question.
    pub exp_counts: Vec<u32>,
    pub exp_item_bounds: Vec<u64>,
    pub exp_batch: Vec<u64>,
}

pub fn load_pipe_fixture(path: &Path) -> Result<PipeFixture, String> {
    let raw = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    load_pipe_bytes(&raw, name).map_err(|e| format!("{}: {e}", path.display()))
}

fn load_pipe_bytes(raw: &[u8], name: String) -> Result<PipeFixture, String> {
    let mut r = Reader::new(raw);

    if r.u32()? != PIPE_MAGIC {
        return Err("bad magic (not a .pipe.bin fixture)".into());
    }
    let version = r.u32()?;
    if version != PIPE_VERSION {
        return Err(format!(
            "unknown fixture version {version} (expected v{PIPE_VERSION} — regenerate)"
        ));
    }

    let byte_len = r.u32()? as usize;
    let item_count = r.u32()? as usize;
    let block_index_len = r.u32()? as usize;
    let blocks_len = r.u32()? as usize;

    let bytes = r.take_bytes(byte_len)?;

    let mut block_index = Vec::with_capacity(block_index_len);
    for _ in 0..block_index_len {
        block_index.push(r.u32()?);
    }

    let entries = blocks_len / 4;
    let mut blocks_m = Vec::with_capacity(entries * 2);
    let mut blocks_c = Vec::with_capacity(entries * 2);
    for _ in 0..entries {
        let gid = r.f64()?;
        let adv = r.f64()?;
        let h = r.f64()?;
        let fl = r.f64()?;
        // THE CARRIER SPLIT: measures narrow to f32
        // (exact for anything that was f32 to begin with), identity and
        // bitfield become native u32.
        blocks_m.push(adv as f32);
        blocks_m.push(h as f32);
        blocks_c.push(gid as u32);
        blocks_c.push(fl as u32);
    }

    let mut items = Vec::with_capacity(item_count);
    // v5: the sequence payload sits between the blocks and the item records.
    let seq_count = r.u32()? as usize;
    let seq_max = r.u32()?;
    let bitmap_advance = r.f64()?;
    if seq_count == 0 && !bitmap_advance.is_nan() {
        return Err("seq payload with 0 entries must carry a NaN advance".into());
    }
    if seq_count > 0 && bitmap_advance.is_nan() {
        return Err("seq payload with entries must carry a finite advance".into());
    }
    let mut seq = Vec::with_capacity(seq_count * (2 + seq_max as usize));
    for _ in 0..seq_count {
        seq.push(r.u32()?); // slot
        seq.push(r.u32()?); // len
        for _ in 0..seq_max {
            seq.push(r.u32()?); // cps (0-padded)
        }
    }
    for _ in 0..item_count {
        items.push(Item {
            byte_start: r.u32()? as i64,
            byte_count: r.u32()? as i64,
            origin_x: r.f64()?,
            origin_y: r.f64()?,
            origin_z: r.f64()?,
            // THE BOUNDARY: v3+ carries item params as f64 VALUES; the five
            // integer page-geometry params truncate HERE, once.
            wrap_width: trunc_nonneg(r.f64()?),
            // v4: the wrap MODE, beside the wrap because it is the same kind of
            // parameter — item-level, never per line. An out-of-range code is
            // refused rather than defaulted (`WrapMode::from_code`).
            wrap_mode: crate::fold::WrapMode::from_code(r.f64()? as i64),
            // v5: the cluster MODE, beside the wrap mode — same kind, same rule.
            cluster_mode: crate::fold::ClusterMode::from_code(r.f64()? as i64),
            // No wire lane: the oracle has no tab stops, so every fixture item
            // lays a tab out as one cell (2026-10-11).
            tab_width: crate::fold::TabWidth::ONE_CELL,
            z_step: r.f64()?,
            line_height: r.f64()?,
            has_page: r.f64()? > 0.5,
            page_rows: trunc_nonneg(r.f64()?),
            page_cols: trunc_nonneg(r.f64()?),
            scroll_rows: trunc_nonneg(r.f64()?),
            pages_wide: trunc_nonneg(r.f64()?),
            page_gap_x: r.f64()?,
            band_stride_y: r.f64()?,
            depth_per_band: r.f64()?,
            depth_per_col: r.f64()?,
            page_line_height: r.f64()?,
        });
    }

    let exp_leaders = r.u32()?;
    let miss_count = r.u32()? as usize;
    let mut exp_misses = Vec::with_capacity(miss_count);
    for _ in 0..miss_count {
        exp_misses.push(r.u32()?);
    }
    let mut exp_ord_to_byte = Vec::with_capacity(byte_len);
    for _ in 0..byte_len {
        exp_ord_to_byte.push(r.u32()?);
    }
    let mut exp_measures = Vec::with_capacity(byte_len * FIXTURE_MEASURE_STRIDE);
    for _ in 0..byte_len * FIXTURE_MEASURE_STRIDE {
        exp_measures.push(r.f64()?);
    }
    let mut exp_counts = Vec::with_capacity(byte_len * FIXTURE_COUNT_STRIDE);
    for _ in 0..byte_len * FIXTURE_COUNT_STRIDE {
        exp_counts.push(r.u32()?);
    }
    let mut exp_item_bounds = Vec::with_capacity(item_count * 8);
    for _ in 0..item_count * 8 {
        exp_item_bounds.push(r.u64()?);
    }
    let mut exp_batch = Vec::with_capacity(8);
    for _ in 0..8 {
        exp_batch.push(r.u64()?);
    }

    // THE STRUCTURAL CHECK the checksums cannot make. Every section length is
    // derived from a header field, so a wrong stride or a swapped section reads
    // plausible values and stops in the wrong place. Full consumption is the
    // one statement that catches it without a second opinion.
    if r.at != raw.len() {
        return Err(format!(
            "parse consumed {} of {} bytes — {} left over (stride or section order wrong)",
            r.at,
            raw.len(),
            raw.len() - r.at
        ));
    }

    Ok(PipeFixture {
        name,
        byte_len,
        item_count,
        bytes,
        trie: FixtureTrie {
            block_index,
            blocks_m,
            blocks_c,
            seq,
            seq_max,
            bitmap_advance: bitmap_advance as f32,
        },
        items,
        exp_leaders,
        exp_misses,
        exp_ord_to_byte,
        exp_measures,
        exp_counts,
        exp_item_bounds,
        exp_batch,
    })
}

impl PipeFixture {
    /// Byte offsets the oracle marked as leaders, in order. Taken from the
    /// fixture's own FLAGS lane rather than re-deriving them with a second copy
    /// of the decode — a differ that recomputes its own reference points can
    /// agree with a port that shares the mistake.
    pub fn leader_bytes(&self) -> Vec<usize> {
        (0..self.byte_len)
            .filter(|&i| self.exp_counts[i * FIXTURE_COUNT_STRIDE + FIX_C_FLAGS] & F_LEADER != 0)
            .collect()
    }
}

#[cfg(test)]
mod parity;
