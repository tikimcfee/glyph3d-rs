//! Stage C — glyph atlas loader.
//!
//! Parses the four Stage B export files in `assets/atlas/` per FORMAT.md:
//!   curves.bin     (G3CV) — Slug curve texture payload, 1024x161 RGBA32Uint
//!   glyphmap.bin   (G3GM) — glyph-map texture payload,   1024xN   RGBA32Uint (N from the header)
//!   glyphs.bin     (G3GL) — per-slot metrics (parsed for validation; not uploaded)
//!   codepoints.bin (G3CP) — codepoint → slot two-level trie (CPU side)
//!
//! curves/glyphmap are uploaded verbatim as `Rgba32Uint` textures and sampled
//! in WGSL with `textureLoad` (integer textures: no filtering, no sRGB).
//! [`SlugTexels`] reads them for both that upload and `float_tables`, the
//! same tables as exact-integer float texels for a float-texture host.
//! The trie stays on the CPU — text staging (text.rs) does byte→slot decode.
//!
//! Plus the colour-emoji sheet (2026-09-10, `out/EMOJI.md`):
//!   emoji-sheet.bin (G3ES) — the vendored font's PNG bytes verbatim, one cell
//!                            per bitmap glyph, keyed by the font's glyph id
//! [`EmojiSheet`] parses it on the CPU; GPU upload now goes lazily cell-by-cell
//! through [`crate::SparseEmojiSource`] + [`crate::SparseEmojiTexture`] +
//! [`crate::SharedGlyphAtlas`] (the eager 362 MiB full-sheet mip cache was
//! retired in Wave 2). [`box_down_straight`] and [`mip_levels_for`] are shared
//! with [`crate::sparse_emoji`], pinned by unit tests on a known 2×2 image.

use std::path::Path;
use std::sync::{Arc, OnceLock};

static DEFAULT_TRIE: OnceLock<Arc<TrieTable>> = OnceLock::new();

/// Process-wide global accessor for the immutable font `TrieTable` (including its 2 KB L1-resident ASCII table).
pub fn default_trie() -> Arc<TrieTable> {
    DEFAULT_TRIE
        .get_or_init(|| Arc::new(TrieTable::load(&crate::atlas_dir())))
        .clone()
}

/// Static reference to the process-wide immutable font `TrieTable`.
pub fn default_trie_ref() -> &'static TrieTable {
    DEFAULT_TRIE
        .get_or_init(|| Arc::new(TrieTable::load(&crate::atlas_dir())))
        .as_ref()
}

/// Both Slug textures are row-major, 1024 texels wide (slug-constants.js
/// TEXTURE_WIDTH). Texel `i` lives at `(i % 1024, i / 1024)`.
pub const ATLAS_TEX_WIDTH: u32 = 1024;

/// Trie entry flags (FORMAT.md, codepoints.bin). FLAG_BITMAP (2) and
/// FLAG_BLANK (4) exist in the format and are not read here: the renderer
/// learns "bitmap" from the glyph map's mode lane (the shader's branch), and
/// staging drops only MISSING — a bitmap slot is staged like any glyph since
/// 2026-09-10. Add a constant back when a reader lands.
pub const FLAG_MISSING: u32 = 1;

/// The probe key's capacity: the longest sequence (in FE0F-normalized
/// codepoints) HyperLayout can match. `TrieTable::load` refuses an atlas
/// whose `seq_max` exceeds it, so the probe never truncates a key the fold
/// would have built.
pub const MAX_SEQ_KEY: usize = 16;

/// Primary-font layout metrics (glyphs.bin header).
#[derive(Clone, Copy, Debug)]
pub struct PrimaryMetrics {
    pub upem: u32,
    pub advance_fu: u32,   // 1229 — monospace cell advance
    pub em_height_fu: u32, // 2320 — ascender - descender
}

/// One decoded trie entry.
#[derive(Clone, Copy, Debug)]
pub struct TrieEntry {
    pub glyph_id: u32,
    pub advance_fu: i32,
    /// Constant = primaryEmHeightFu for every entry today; kept for Stage E.
    pub height_fu: i32,
    pub flags: u32,
}

/// Stage E1 — the CPU-side codepoint→slot trie + primary metrics, loadable
/// WITHOUT a GPU context (the engine cross-check in main.rs has no device).
/// `Atlas` owns one of these for the renderer path; both parse the same files.
pub struct TrieTable {
    pub metrics: PrimaryMetrics,
    block_shift: u32,
    block_index: Vec<u32>,
    blocks: Vec<u32>,
    entry_stride: u32,
    /// Informational header fields (mapped codepoint count).
    pub mapped_count: u32,
    pub slot_count: u32,
    /// Per slot, the emoji sheet cell a bitmap slot draws from (glyphs.bin
    /// slot record word 3), or `None` for outline/blank slots and for the
    /// web-era bitmap slots the font has no cell for (NO_CELL).
    pub emoji_cell: Vec<Option<u32>>,
    /// v2: the cluster head's advance (the bitmap 2x cell), fu. On a v1 file
    /// this is 2 x the primary advance — the same value by the export rule.
    // Read by the sequence pass: ResolveGlyph::cluster_table hands it to the
    // fold (fold.rs's resolve_clusters) and text.rs reads it for the head cell.
    pub bitmap_advance_fu: i32,
    /// v2: the sequence section's raw words — sequenceCount x (2 + seq_max)
    /// of [slot, len, cps..], sorted by the codepoint sequence (prefix-
    /// lexicographic, length tiebreak). Empty on v1 ("no sequences" — the
    /// leader behavior).
    // Read by the sequence pass: sequence_lookup binary-searches it per probe.
    pub sequences: Vec<u32>,
    /// The probe window's length cap (the section stride is 2 + seq_max).
    pub seq_max: u32,
    /// v2: the G3CC class table verbatim (its own header included). Empty on v1.
    // Carried for the general UAX #29 phase: the landed sequence pass reads no
    // classes by design — it is a longest-prefix match against the font's own
    // sequence table, so the table, not a grapheme class, decides what joins —
    // and today only trie_v2_tests exercise it. class_of is its reader.
    pub classes: Vec<u32>,
    /// The table's first members as a set — the probe's cheap rejection. Built
    /// once at load from the sequence section itself.
    // starts_a_sequence reads it per probe.
    seq_first: std::collections::HashSet<u32>,
    /// Precomputed ASCII fast-path table for single-byte leaders (0..128).
    pub ascii_table: [Option<AsciiFastEntry>; 128],
    /// Direct 256-entry fast-path table for all single-byte characters.
    /// Unmapped bytes / multibyte UTF-8 lead/continuation bytes have `glyph_id == u32::MAX`.
    pub fast_byte_table: [AsciiFastEntry; 256],
}

/// Precomputed fast-path metadata for single-byte ASCII characters (0x00..=0x7F).
/// Fits in 16 bytes; the entire 256-entry table is 4 KB and stays L1-resident.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AsciiFastEntry {
    pub glyph_id: u32,
    pub advance: f32,
    pub height: f32,
    pub is_newline: bool,
    /// This byte is the FIRST member of some sequence in the v2 table (the
    /// keycap bases `#`, `*`, `0`-`9` in today's atlas — derived from the
    /// table at load, never listed by hand). Under cluster mode such a byte
    /// may be a sequence head, so HyperLayout's per-byte fast path must not
    /// answer from this entry when a non-ASCII byte follows it. An ASCII next
    /// byte rules the sequence out (`TrieTable::load` asserts that no
    /// sequence opens with two ASCII members). It rides in the entry's
    /// padding, so testing it costs no extra load.
    pub seq_lead: bool,
}

impl AsciiFastEntry {
    pub const SENTINEL: u32 = u32::MAX;
}

impl TrieTable {
    /// Whether `glyph_id` draws from the emoji sheet — the test both layout
    /// passes use for an item's `has_emoji` (Pass 1 to plan, Pass 2 to fold
    /// its tint), so the two cannot disagree about which files hold emoji.
    #[inline(always)]
    pub fn is_emoji_glyph(&self, glyph_id: u32) -> bool {
        self.emoji_cell
            .get(glyph_id as usize)
            .is_some_and(Option::is_some)
    }

    /// Parse glyphs.bin (primary metrics) + codepoints.bin (the trie) from an
    /// atlas directory. Pure CPU — no textures.
    pub fn load(dir: &Path) -> Self {
        let (gl, cp) = std::thread::scope(|s| {
            let h_cp = s.spawn(|| {
                let cp = read_words(&dir.join("codepoints.bin"));
                check_magic(&cp, "G3CP", &dir.join("codepoints.bin"));
                cp
            });
            let gl = read_words(&dir.join("glyphs.bin"));
            check_magic(&gl, "G3GL", &dir.join("glyphs.bin"));
            (gl, h_cp.join().expect("codepoints read"))
        });
        let metrics = PrimaryMetrics {
            upem: gl[5],
            advance_fu: gl[6],
            em_height_fu: gl[7],
        };
        let slot_count = gl[4];
        // Slot records follow the font records (FORMAT.md glyphs.bin): read
        // each one's emojiCell, which the backdrop tint needs to know what a
        // bitmap slot's pixels look like.
        let (font_count, font_rec_words, slot_rec_words) =
            (gl[3] as usize, gl[8] as usize / 4, gl[9] as usize / 4);
        let slots_at = 11 + font_count * font_rec_words;
        const SLOT_FLAG_BITMAP: u32 = 1;
        const NO_CELL: u32 = 0xFFFF_FFFF;
        let emoji_cell: Vec<Option<u32>> = (0..slot_count as usize)
            .map(|s| {
                let r = &gl[slots_at + s * slot_rec_words..][..slot_rec_words];
                (r[2] & SLOT_FLAG_BITMAP != 0 && r[3] != NO_CELL).then_some(r[3])
            })
            .collect();
        // v1: 44 B header, no sections. v2 (the sequence pass): 68 B header
        // with the section descriptors at words 11..16, and the sequence +
        // class sections appended after the blocks.
        let version = cp[1];
        assert!(
            version == 1 || version == 2,
            "codepoints.bin: version {version} (expected 1 or 2)"
        );
        let header_words = if version == 2 { 17 } else { 11 };
        let block_shift = cp[3];
        let block_index_len = cp[4] as usize;
        let block_count = cp[5] as usize;
        let entry_stride = cp[6];
        let mapped_count = cp[7];
        let (mut bitmap_advance_fu, mut seq_max, mut sequences, mut classes) =
            (2 * metrics.advance_fu as i32, 0, Vec::new(), Vec::new());
        if version == 2 {
            bitmap_advance_fu = cp[11] as i32;
            let seq_count = cp[12] as usize;
            seq_max = cp[13];
            let seq_off = cp[14] as usize;
            let class_off = cp[15] as usize;
            let class_words = cp[16] as usize;
            let seq_words = seq_count * (2 + seq_max as usize);
            assert_eq!(
                seq_off,
                header_words + block_index_len + block_count * 256 * entry_stride as usize,
                "codepoints.bin: sequence section is not appended after the blocks"
            );
            sequences = cp[seq_off..seq_off + seq_words].to_vec();
            classes = cp[class_off..class_off + class_words].to_vec();
            assert_eq!(
                classes[0],
                u32::from_le_bytes(*b"G3CC"),
                "codepoints.bin: class section is not a G3CC table"
            );
        }
        let block_index = cp[header_words..header_words + block_index_len].to_vec();
        let block_words = block_count * (1usize << block_shift) * entry_stride as usize;
        let blocks = cp
            [header_words + block_index_len..header_words + block_index_len + block_words]
            .to_vec();
        // The probe's rejection set: the sequence table's own first members.
        let seq_first = sequences
            .chunks_exact(2 + seq_max as usize)
            .map(|e| e[2])
            .collect();
        let mut ascii_table = [None; 128];
        let em = metrics.em_height_fu;

        let mut t = Self {
            metrics,
            block_shift,
            block_index,
            blocks,
            entry_stride,
            mapped_count,
            slot_count,
            emoji_cell,
            bitmap_advance_fu,
            sequences,
            seq_max,
            classes,
            seq_first,
            ascii_table,
            fast_byte_table: [AsciiFastEntry {
                glyph_id: AsciiFastEntry::SENTINEL,
                advance: 0.0,
                height: 0.0,
                is_newline: false,
                seq_lead: false,
            }; 256],
        };
        // THE INVARIANTS HyperLayout's ASCII fast paths rest on, checked
        // against the table itself (`layout_hyper/char_resolve.rs`):
        //  1. no sequence opens with two ASCII members. So an ASCII-led
        //     sequence (a keycap) needs a NON-ASCII byte right after its
        //     head: the per-byte path looks ahead only from a `seq_lead`
        //     byte, and a pure-ASCII line (every line-level and burst
        //     shortcut in Pass 1 and both Pass 2s) never holds a sequence;
        //  2. the probe key fits HyperLayout's fixed key buffer;
        //  3. no sequence has an ASCII member after its first (which implies
        //     1). So no sequence, and no trailer span, ever reaches across an
        //     ASCII byte, which is where HyperLayout cuts a long line into
        //     chunks (`layout_hyper/chunk.rs`): each chunk then resolves its
        //     bytes exactly as a walk of the whole item would.
        // An atlas that breaks any fails HERE, at load, instead of laying
        // such a sequence out as text on a fast path, or splitting it at a
        // chunk cut.
        for e in t.sequences.chunks_exact(2 + seq_max as usize) {
            let cps = &e[2..2 + e[1] as usize];
            assert!(
                !(cps.len() >= 2 && cps[0] < 0x80 && cps[1] < 0x80),
                "codepoints.bin: sequence {cps:X?} opens with two ASCII members; HyperLayout's ASCII fast paths assume none does"
            );
            assert!(
                cps.iter().skip(1).all(|&cp| cp >= 0x80),
                "codepoints.bin: sequence {cps:X?} has an ASCII member after its first; HyperLayout's chunk cuts assume none does"
            );
        }
        assert!(
            seq_max as usize <= MAX_SEQ_KEY,
            "codepoints.bin: seq_max {seq_max} exceeds HyperLayout's probe key buffer"
        );
        for b in 0..128u8 {
            let cp = b as u32;
            if cp == 0x0A {
                let entry = t.lookup(cp);
                ascii_table[b as usize] = Some(AsciiFastEntry {
                    glyph_id: 0,
                    advance: crate::text::fu_to_world(entry.advance_fu, em),
                    height: crate::text::fu_to_world(entry.height_fu, em),
                    is_newline: true,
                    seq_lead: false,
                });
            } else if !crate::fold::is_static_zero_cp(cp) {
                let entry = t.lookup(cp);
                ascii_table[b as usize] = Some(AsciiFastEntry {
                    glyph_id: entry.glyph_id,
                    advance: crate::text::fu_to_world(entry.advance_fu, em),
                    height: crate::text::fu_to_world(entry.height_fu, em),
                    is_newline: false,
                    seq_lead: t.starts_a_sequence(cp),
                });
            }
        }
        let mut fast_byte_table = [AsciiFastEntry {
            glyph_id: AsciiFastEntry::SENTINEL,
            advance: 0.0,
            height: 0.0,
            is_newline: false,
            seq_lead: false,
        }; 256];
        for b in 0..128u8 {
            if let Some(entry) = ascii_table[b as usize] {
                fast_byte_table[b as usize] = entry;
            }
        }
        t.ascii_table = ascii_table;
        t.fast_byte_table = fast_byte_table;
        // Sanity: 'A' must resolve to slot 34 / advance 1229 (FORMAT.md worked example).
        let a = t.lookup(0x41);
        assert_eq!(
            (a.glyph_id, a.advance_fu),
            (34, 1229),
            "trie sanity check failed for 'A'"
        );
        t
    }

    /// Codepoint → trie entry (the two dependent loads of FORMAT.md).
    /// Resolve a codepoint. OUT-OF-RANGE values resolve through the shared
    /// missing block (storage block 0), exactly as the fixture trie's
    /// `resolve` does under `fold::decode_and_resolve` — including which entry
    /// of that block is read (`cp & 0xFF`), which does not change the VALUE
    /// since every entry in the missing block is identical, but does keep the
    /// two implementations literally the same computation.
    ///
    /// The engine's decode is a LENIENT classifier that never validates
    /// continuation bytes, so lead bytes 0xF5-0xF7 (and 0xF4 with a continuation
    /// above 0x8F) produce codepoints past the last Unicode scalar. Guarding
    /// here rather than at one call site means every caller gets the contract.
    pub fn lookup(&self, cp: u32) -> TrieEntry {
        let block = if cp <= 0x10FFFF {
            self.block_index[(cp >> self.block_shift) as usize]
        } else {
            0
        };
        let e = ((block << self.block_shift) | (cp & 0xFF)) as usize * self.entry_stride as usize;
        TrieEntry {
            glyph_id: self.blocks[e],
            advance_fu: self.blocks[e + 1] as i32,
            height_fu: self.blocks[e + 2] as i32,
            flags: self.blocks[e + 3],
        }
    }

    /// Sequence → slot, binary search over the v2 sequence section. Entries
    /// are [slot, len, cps..] sorted by the codepoint sequence (elementwise,
    /// shorter-prefix-first) — the sheet's own table order, asserted at bake.
    /// The caller probes with the FE0F-normalized codepoints of a candidate
    /// cluster; None means no such sequence (the fallback is per-codepoint).
    pub fn sequence_lookup(&self, cps: &[u32]) -> Option<u32> {
        if self.sequences.is_empty() {
            return None;
        }
        let stride = 2 + self.seq_max as usize;
        let n = self.sequences.len() / stride;
        let entry = |i: usize| -> (u32, &[u32]) {
            let o = i * stride;
            let len = self.sequences[o + 1] as usize;
            (self.sequences[o], &self.sequences[o + 2..o + 2 + len])
        };
        // Ordering: compare the live cps elementwise; a strict prefix sorts
        // first (matches the sheet's table order — the writer asserts it).
        let cmp = |probe: &[u32], entry_cps: &[u32]| {
            for k in 0..probe.len().min(entry_cps.len()) {
                match probe[k].cmp(&entry_cps[k]) {
                    std::cmp::Ordering::Equal => {}
                    ord => return ord,
                }
            }
            probe.len().cmp(&entry_cps.len())
        };
        let mut lo = 0;
        let mut hi = n;
        while lo < hi {
            let mid = (lo + hi) / 2;
            if cmp(cps, entry(mid).1) == std::cmp::Ordering::Greater {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo < n && cmp(cps, entry(lo).1) == std::cmp::Ordering::Equal {
            Some(entry(lo).0)
        } else {
            None
        }
    }

    /// Whether this codepoint starts any sequence in the v2 table — the head
    /// candidacy test the probe runs before paying for a lookup. The set is
    /// derived from the table's own first members at load, so it can never
    /// drift from it.
    pub fn starts_a_sequence(&self, cp: u32) -> bool {
        self.seq_first.contains(&cp)
    }

    /// Codepoint → class bits (the G3CC table embedded in the v2 class
    /// section; range-compressed, binary search by range start). 0 = Other.
    // The general UAX #29 phase's reader, carried with the table — the landed
    // sequence pass reads no classes by design, so tests exercise this today.
    pub fn class_of(&self, cp: u32) -> u32 {
        if self.classes.is_empty() {
            return 0;
        }
        let w = &self.classes;
        let header_bytes = w[2] as usize / 4;
        let n = w[3] as usize;
        let mut lo = 0;
        let mut hi = n;
        while lo < hi {
            let mid = (lo + hi) / 2;
            let s = w[header_bytes + mid * 3];
            if s <= cp {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo == 0 {
            return 0;
        }
        let (s, e, b) = (
            w[header_bytes + (lo - 1) * 3],
            w[header_bytes + (lo - 1) * 3 + 1],
            w[header_bytes + (lo - 1) * 3 + 2],
        );
        if cp >= s && cp <= e {
            b
        } else {
            0
        }
    }
}

/// Legacy host-side baked atlas container (kept lean without eager emoji PNG
/// decoding or the retired 362 MiB mip cache; GPU rendering uses
/// [`crate::SharedGlyphAtlas`] + [`crate::SparseEmojiTexture`]).
pub struct Atlas {
    /// The Slug curve and glyph-map texel payloads, as read.
    pub curves: SlugTexels,
    pub glyphmap: SlugTexels,
    pub metrics: PrimaryMetrics,
    /// The CPU-side codepoint→slot trie (shared via `Arc`).
    pub trie: Arc<TrieTable>,
    /// Lazy sparse emoji source backed by `emoji-sheet.bin` (0 PNGs decoded on load).
    pub emoji_source: Arc<crate::SparseEmojiSource>,
    /// Per-slot advance in world units ([`slot_advances`]).
    pub glyph_advances: Vec<f32>,
}

// ── the colour-emoji sheet (G3ES) ─────────────────────────────────────────

/// Row pitch alignment wgpu requires of `write_texture`, in BYTES; the sheet
/// generator pads `layer_w` so every mip level's pitch is a multiple of it.
const UPLOAD_PITCH_ALIGN: u32 = 256;
/// The most mip levels the sheet gets. Level `k` averages 2^k × 2^k texels;
/// [`mip_levels_for`] caps `k` so no filter footprint crosses a cell edge —
/// a bled mip would paint a neighbour's colour into a cell's border. For the
/// baked 136×128 cell that is 4 levels (a 17×16-px cell at level 3); below
/// that size the LOD backdrop replaces the segment anyway (`[lod] show_glyphs_px`).
pub const EMOJI_MAX_MIP_LEVELS: u32 = 4;

/// Mip levels such that every level's 2^k footprint tiles the cell exactly:
/// the largest `k ≤ EMOJI_MAX_MIP_LEVELS` with `2^(k-1)` dividing both cell
/// dimensions. Pure, so the choice is unit-tested rather than trusted.
pub fn mip_levels_for(cell_w: u32, cell_h: u32) -> u32 {
    let mut k = 1;
    while k < EMOJI_MAX_MIP_LEVELS && cell_w.is_multiple_of(1 << k) && cell_h.is_multiple_of(1 << k)
    {
        k += 1;
    }
    k
}

/// Tabulated `pow(2.2)` sRGB-byte → linear LUT matching `glyph_field_derived.wgsl`.
fn cell_ink_srgb_lut() -> &'static [f32; 256] {
    static LUT: std::sync::OnceLock<[f32; 256]> = std::sync::OnceLock::new();
    LUT.get_or_init(|| std::array::from_fn(|b| (b as f32 / 255.0).powf(2.2)))
}

/// Compute a decoded cell's alpha-weighted mean linear RGB and mean alpha (`[r, g, b, a]`)
/// for far-LOD backdrop tinting — shared between [`EmojiSheet::decode_layers`] and
/// [`crate::sparse_emoji::SparseEmojiSource`].
pub(crate) fn compute_cell_ink(rgba: &[u8], w: u32, h: u32) -> [f32; 4] {
    let lut = cell_ink_srgb_lut();
    let mut acc = [0.0f64; 4];
    for px in rgba.as_chunks::<4>().0 {
        let a = px[3] as f64 / 255.0;
        acc[0] += lut[px[0] as usize] as f64 * a;
        acc[1] += lut[px[1] as usize] as f64 * a;
        acc[2] += lut[px[2] as usize] as f64 * a;
        acc[3] += a;
    }
    let n = (w as usize * h as usize) as f64;
    if acc[3] > 0.0 && n > 0.0 {
        [
            (acc[0] / acc[3]) as f32,
            (acc[1] / acc[3]) as f32,
            (acc[2] / acc[3]) as f32,
            (acc[3] / n) as f32,
        ]
    } else {
        [0.0; 4]
    }
}

/// One cell of the sheet: where it sits and where its PNG is.
#[derive(Clone, Copy, Debug)]
pub struct EmojiCell {
    pub glyph_id: u32,
    pub layer: u32,
    pub x: u32,
    pub y: u32,
    png_offset: u32,
    png_len: u32,
}

/// The parsed sheet: geometry, the cell and codepoint tables, and the PNG
/// blob the cells point into. Delegates binary `G3ES` parsing to
/// [`glyph_font::EmojiSheetIndex`] so there is only one canonical parser.
pub struct EmojiSheet {
    pub cell_w: u32,
    pub cell_h: u32,
    pub cols: u32,
    pub rows_per_layer: u32,
    pub layers: u32,
    pub layer_w: u32,
    pub layer_h: u32,
    pub ppem: u32,
    pub bearing_y: i32,
    pub advance_px: u32,
    pub cells: Vec<EmojiCell>,
    /// Every cmap entry of the font, `(codepoint, glyph id)`, sorted. A glyph
    /// id with no cell means "known to the font, no bitmap" (ZWJ, tags).
    pub codepoints: Vec<(u32, u32)>,
    pub sequence_count: u32,
    pub font_sha256: [u32; 8],
    png: Vec<u8>,
}

impl EmojiSheet {
    pub fn load(path: &Path) -> Self {
        let bytes = std::fs::read(path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
        Self::parse(&bytes, &path.display().to_string())
    }

    /// Parse and assert the invariants the eager full-sheet upload relies on. Fail-loud: a
    /// sheet that does not hold them is the wrong file, not a degraded one.
    pub fn parse(bytes: &[u8], what: &str) -> Self {
        let index =
            glyph_font::EmojiSheetIndex::parse(bytes).unwrap_or_else(|e| panic!("{what}: {e}"));
        let layer_w = index.layer_w();
        assert!(
            (layer_w * 4).is_multiple_of(UPLOAD_PITCH_ALIGN),
            "{what}: layer width {layer_w} px gives a row pitch that is not {UPLOAD_PITCH_ALIGN}-byte aligned; \
             the generator pads it — this sheet was not made by gen_emoji_sheet.py"
        );
        let mut cells = Vec::with_capacity(index.cells().len());
        for (i, entry) in index.cells().iter().enumerate() {
            let png = index
                .cell_png_slice(bytes, i as u32)
                .unwrap_or_else(|| panic!("{what}: cell {i} PNG range outside the blob"));
            let magic = &png[..8.min(png.len())];
            assert_eq!(magic, b"\x89PNG\r\n\x1a\n", "{what}: cell {i} is not a PNG");
            cells.push(EmojiCell {
                glyph_id: entry.glyph_id,
                layer: entry.layer,
                x: entry.x,
                y: entry.y,
                png_offset: entry.png_offset,
                png_len: entry.png_len,
            });
        }

        Self {
            cell_w: index.cell_w(),
            cell_h: index.cell_h(),
            cols: index.cols(),
            rows_per_layer: index.rows(),
            layers: index.layers(),
            layer_w,
            layer_h: index.layer_h(),
            ppem: index.ppem(),
            bearing_y: index.bearing_y(),
            advance_px: index.advance_px(),
            cells,
            codepoints: index.cmap_entries().to_vec(),
            sequence_count: index.raw_sequence_count(),
            font_sha256: index.font_sha256(),
            png: bytes[index.png_data_offset()..].to_vec(),
        }
    }

    pub fn png_of(&self, cell: &EmojiCell) -> &[u8] {
        &self.png[cell.png_offset as usize..][..cell.png_len as usize]
    }

    /// Decode every cell into per-layer RGBA8 (straight alpha, sRGB-encoded
    /// as the PNGs are). Cells are laid in rows of `cols`; each row of cells
    /// is one contiguous band of the layer buffer, so the bands are handed
    /// out to threads with no shared writes. Also returns, per cell, the
    /// alpha-weighted mean of its pixels in LINEAR rgb and its mean alpha —
    /// what the cell looks like from far away, for the backdrop tint.
    pub fn decode_layers(&self) -> (Vec<Vec<u8>>, Vec<[f32; 4]>) {
        let (lw, lh, cw, ch) = (
            self.layer_w as usize,
            self.layer_h as usize,
            self.cell_w as usize,
            self.cell_h as usize,
        );
        let per_layer = (self.cols * self.rows_per_layer) as usize;
        let mut layers: Vec<Vec<u8>> = (0..self.layers).map(|_| vec![0u8; lw * lh * 4]).collect();
        let band_bytes = ch * lw * 4;
        let mut bands: Vec<(usize, &mut [u8])> = Vec::new();
        for (li, layer) in layers.iter_mut().enumerate() {
            for (ri, band) in layer.chunks_mut(band_bytes).enumerate() {
                bands.push((li * per_layer + ri * self.cols as usize, band));
            }
        }
        let next = std::sync::atomic::AtomicUsize::new(0);
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(bands.len().max(1));
        let bands_ref = std::sync::Mutex::new(bands);
        let ink: Vec<std::sync::Mutex<[f32; 4]>> = (0..self.cells.len())
            .map(|_| std::sync::Mutex::new([0.0; 4]))
            .collect();
        std::thread::scope(|s| {
            for _ in 0..workers {
                s.spawn(|| loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let band = {
                        let mut b = bands_ref.lock().expect("band list mutex");
                        if i >= b.len() {
                            return;
                        }
                        // Take the band out so the lock is not held across decodes.
                        std::mem::take(&mut b[i])
                    };
                    let (first_cell, band) = band;
                    for col in 0..self.cols as usize {
                        let ci = first_cell + col;
                        let Some(cell) = self.cells.get(ci) else {
                            break;
                        };
                        let img = image::load_from_memory(self.png_of(cell))
                            .unwrap_or_else(|e| {
                                panic!("emoji cell {ci} (glyph {}): {e}", cell.glyph_id)
                            })
                            .into_rgba8();
                        assert_eq!(
                            img.dimensions(),
                            (self.cell_w, self.cell_h),
                            "emoji cell {ci}: size"
                        );
                        let x0 = cell.x as usize * 4;
                        let raw = img.as_raw();
                        for (r, row) in raw.chunks_exact(cw * 4).enumerate() {
                            band[r * lw * 4 + x0..r * lw * 4 + x0 + cw * 4].copy_from_slice(row);
                        }
                        *ink[ci].lock().expect("ink mutex") =
                            compute_cell_ink(raw, self.cell_w, self.cell_h);
                    }
                });
            }
        });
        (
            layers,
            ink.into_iter()
                .map(|m| m.into_inner().expect("ink mutex"))
                .collect(),
        )
    }
}

/// Downsample one row pair of straight-alpha RGBA8 pixels in premultiplied space.
#[inline]
fn box_down_straight_row(row0: &[u8], row1: &[u8], out_row: &mut [u8], ow: usize) {
    for x in 0..ow {
        let x8 = x * 8;
        let a00 = row0[x8 + 3] as u32;
        let a01 = row0[x8 + 7] as u32;
        let a10 = row1[x8 + 3] as u32;
        let a11 = row1[x8 + 7] as u32;

        let pm0 = row0[x8] as u32 * a00
            + row0[x8 + 4] as u32 * a01
            + row1[x8] as u32 * a10
            + row1[x8 + 4] as u32 * a11;

        let pm1 = row0[x8 + 1] as u32 * a00
            + row0[x8 + 5] as u32 * a01
            + row1[x8 + 1] as u32 * a10
            + row1[x8 + 5] as u32 * a11;

        let pm2 = row0[x8 + 2] as u32 * a00
            + row0[x8 + 6] as u32 * a01
            + row1[x8 + 2] as u32 * a10
            + row1[x8 + 6] as u32 * a11;

        let pm3 = a00 + a01 + a10 + a11;

        let a = (pm3 + 2) / 4;
        let o = x * 4;
        out_row[o + 3] = a as u8;
        if a > 0 {
            let half = pm3 / 2;
            out_row[o] = ((pm0 + half) / pm3).min(255) as u8;
            out_row[o + 1] = ((pm1 + half) / pm3).min(255) as u8;
            out_row[o + 2] = ((pm2 + half) / pm3).min(255) as u8;
        }
    }
}

/// One 2×2 box-filter level of a straight-alpha RGBA8 image, computed in
/// PREMULTIPLIED space and returned straight. Averaging straight alpha lets a
/// fully transparent texel's colour (arbitrary in a palette PNG) bleed into
/// its opaque neighbours' average; weighting by alpha first is the fix, and
/// un-premultiplying after keeps the storage format one thing. Integer
/// arithmetic with round-half-up, so the result is the same on every host.
pub fn box_down_straight(src: &[u8], w: u32, h: u32) -> Vec<u8> {
    use rayon::prelude::*;

    assert!(
        w.is_multiple_of(2) && h.is_multiple_of(2),
        "box filter needs even dimensions, got {w}x{h}"
    );
    let (w, h) = (w as usize, h as usize);
    let (ow, oh) = (w / 2, h / 2);
    let mut out = vec![0u8; ow * oh * 4];
    let row_bytes = ow * 4;
    let src_stride = w * 4;
    if w * h >= 65_536 {
        out.par_chunks_exact_mut(row_bytes)
            .enumerate()
            .for_each(|(y, out_row)| {
                let y0 = (2 * y) * src_stride;
                let y1 = y0 + src_stride;
                box_down_straight_row(
                    &src[y0..y0 + src_stride],
                    &src[y1..y1 + src_stride],
                    out_row,
                    ow,
                );
            });
    } else {
        for (y, out_row) in out.chunks_exact_mut(row_bytes).enumerate() {
            let y0 = (2 * y) * src_stride;
            let y1 = y0 + src_stride;
            box_down_straight_row(
                &src[y0..y0 + src_stride],
                &src[y1..y1 + src_stride],
                out_row,
                ow,
            );
        }
    }
    out
}

/// Per-slot advance in world units for the baked `TrieTable`.
/// A bitmap slot with a cell (`TrieTable::is_emoji_glyph`) takes the trie's
/// bitmap advance; every other slot takes the primary font's cell advance.
pub fn slot_advances(trie: &TrieTable) -> Vec<f32> {
    let em = trie.metrics.em_height_fu;
    let primary_adv = crate::text::fu_to_world(trie.metrics.advance_fu as i32, em);
    let bitmap_adv = crate::text::fu_to_world(trie.bitmap_advance_fu, em);
    (0..trie.slot_count)
        .map(|s| {
            if trie.is_emoji_glyph(s) {
                bitmap_adv
            } else {
                primary_adv
            }
        })
        .collect()
}

/// One Slug texture file as read (FORMAT.md `curves.bin`, `glyphmap.bin`):
/// the whole word array, header included, so the payload is a borrow of it
/// rather than a copy. The wgpu atlas uploads [`Self::payload`] verbatim;
/// `float_tables` converts it for hosts with float textures only.
pub struct SlugTexels {
    words: Vec<u32>,
}

impl SlugTexels {
    /// Read and check one file: its magic, the 1024-texel width both
    /// textures share, and a payload of exactly `width x height` texels.
    pub fn read(path: &Path, magic: &str) -> Self {
        let words = read_words(path);
        check_magic(&words, magic, path);
        assert!(
            words.len() >= 8,
            "{}: shorter than its 8-word header",
            path.display()
        );
        let texels = Self { words };
        assert_eq!(
            texels.width(),
            ATLAS_TEX_WIDTH,
            "{}: texture width",
            path.display()
        );
        assert_eq!(
            texels.payload().len(),
            (texels.width() * texels.height() * 4) as usize,
            "{}: payload is not width x height RGBA texels",
            path.display()
        );
        texels
    }

    pub fn width(&self) -> u32 {
        self.words[3]
    }

    pub fn height(&self) -> u32 {
        self.words[4]
    }

    /// Header word 5: the curve count (curves.bin) or the slot count
    /// (glyphmap.bin). Texels past what it covers are zero padding.
    pub fn count(&self) -> u32 {
        self.words[5]
    }

    /// The texels, row-major, four u32 lanes each.
    pub fn payload(&self) -> &[u32] {
        &self.words[8..]
    }
}

fn read_words(path: &Path) -> Vec<u32> {
    let bytes =
        std::fs::read(path).unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    assert!(
        bytes.len().is_multiple_of(4),
        "{}: not a u32 array",
        path.display()
    );
    #[cfg(target_endian = "little")]
    {
        match bytemuck::try_cast_vec(bytes) {
            Ok(words) => words,
            Err((_, fallback_bytes)) => fallback_bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| u32::from_le_bytes(*c))
                .collect(),
        }
    }
    #[cfg(not(target_endian = "little"))]
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect()
}

fn check_magic(words: &[u32], expected: &str, path: &Path) {
    let magic = words.first().copied().unwrap_or(0);
    let exp = u32::from_le_bytes(
        expected
            .as_bytes()
            .try_into()
            .expect("magic constants are exactly 4 ASCII bytes"),
    );
    assert_eq!(
        magic,
        exp,
        "{}: bad magic 0x{magic:08x}, expected {expected}",
        path.display()
    );
}

impl Atlas {
    /// Load from the workspace atlas directory (`<crate>/../assets/atlas`),
    /// with the emoji sheet at `emoji_sheet` (indexed lazily via
    /// [`crate::SparseEmojiSource`]; zero PNGs decoded at load).
    pub fn load(emoji_sheet: &Path) -> Self {
        Self::load_from(&crate::atlas_dir(), emoji_sheet)
    }

    pub fn load_from(dir: &Path, emoji_sheet: &Path) -> Self {
        let use_default_trie = dir == crate::atlas_dir();
        let ((curves, glyphmap), trie, emoji_source) = std::thread::scope(|s| {
            let h_bins = s.spawn(|| {
                std::thread::scope(|s2| {
                    let h_cv = s2.spawn(|| SlugTexels::read(&dir.join("curves.bin"), "G3CV"));
                    let gm = SlugTexels::read(&dir.join("glyphmap.bin"), "G3GM");
                    (h_cv.join().expect("curves read"), gm)
                })
            });
            let h_emoji = s.spawn(|| {
                Arc::new(
                    crate::SparseEmojiSource::load(emoji_sheet).unwrap_or_else(|e| {
                        panic!("failed to open {}: {e}", emoji_sheet.display())
                    }),
                )
            });
            let trie = if use_default_trie {
                default_trie()
            } else {
                Arc::new(TrieTable::load(dir))
            };
            (
                h_bins.join().expect("bins read"),
                trie,
                h_emoji.join().expect("emoji sheet open"),
            )
        });

        let metrics = trie.metrics;

        // --- glyphmap/glyphs slot-count agreement --------------------------
        let slot_count = trie.slot_count;
        assert_eq!(
            slot_count,
            glyphmap.count(),
            "glyphmap/glyphs slot count mismatch"
        );

        log::info!(
            "atlas: {} slots, {} curves ({}x{}), {} mapped codepoints, fonts upem={} cell={}fu em={}fu",
            slot_count,
            curves.count(),
            curves.width(),
            curves.height(),
            trie.mapped_count,
            metrics.upem,
            metrics.advance_fu,
            metrics.em_height_fu,
        );

        let glyph_advances = slot_advances(&trie);

        Self {
            curves,
            glyphmap,
            metrics,
            trie,
            emoji_source,
            glyph_advances,
        }
    }

    /// Codepoint → trie entry (the two dependent loads of FORMAT.md).
    pub fn lookup(&self, cp: u32) -> TrieEntry {
        self.trie.lookup(cp)
    }
}

#[cfg(test)]
mod emoji_sheet_tests {
    use super::*;

    /// A 2×2 RGBA PNG: (255,0,0,255) (0,255,0,128) / (0,0,255,0) (255,255,255,255).
    /// The third texel is fully transparent BLUE — the case a straight-alpha
    /// box filter gets wrong.
    const PNG_2X2: [u8; 78] = [
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x02, 0x08, 0x06, 0x00, 0x00, 0x00, 0x72,
        0xb6, 0x0d, 0x24, 0x00, 0x00, 0x00, 0x15, 0x49, 0x44, 0x41, 0x54, 0x78, 0xda, 0x63, 0xf8,
        0xcf, 0xc0, 0xf0, 0x1f, 0x08, 0x1b, 0x18, 0xc0, 0xf4, 0xff, 0xff, 0xff, 0x01, 0x3f, 0xd7,
        0x08, 0x79, 0x6e, 0x0c, 0xe2, 0x91, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae,
        0x42, 0x60, 0x82,
    ];
    const TEXELS: [[u8; 4]; 4] = [
        [255, 0, 0, 255],
        [0, 255, 0, 128],
        [0, 0, 255, 0],
        [255, 255, 255, 255],
    ];

    const SHEET_HEADER_WORDS: usize = 40;

    /// A G3ES blob with `n` copies of the 2×2 PNG as cells, laid 32 per row
    /// (32 × 2 px = 64 px, the pitch alignment), one layer.
    fn synthetic(n: u32, magic: &[u8; 4]) -> Vec<u8> {
        let cols = 32u32;
        let rows = n.div_ceil(cols).max(1);
        let mut hdr = [0u32; SHEET_HEADER_WORDS];
        hdr[0] = u32::from_le_bytes(*magic);
        hdr[1] = 1;
        hdr[2] = (SHEET_HEADER_WORDS * 4) as u32;
        hdr[3] = 2;
        hdr[4] = 2;
        hdr[5] = n;
        hdr[6] = cols;
        hdr[7] = rows;
        hdr[8] = 1;
        hdr[9] = 64;
        hdr[10] = rows * 2;
        hdr[11] = 109;
        hdr[15] = 101;
        hdr[16] = 136;
        hdr[21] = 2; // two codepoints
        hdr[22] = 0;
        hdr[23] = 9;
        let cells: Vec<u32> = (0..n)
            .flat_map(|i| [i + 10, 0, (i % cols) * 2, (i / cols) * 2, i * 78, 78])
            .collect();
        let cps = [0x41u32, 10, 0x1F600, 11];
        let names: Vec<u32> = (0..=n).collect(); // offsets + blob len 0
        let tables =
            SHEET_HEADER_WORDS as u32 + cells.len() as u32 + cps.len() as u32 + names.len() as u32;
        hdr[24] = tables * 4;
        hdr[25] = 78 * n;
        for (i, w) in hdr.iter_mut().skip(32).enumerate() {
            *w = 0xA0 + i as u32;
        }
        let mut out: Vec<u8> = Vec::new();
        for w in hdr.iter().chain(&cells).chain(&cps).chain(&names) {
            out.extend_from_slice(&w.to_le_bytes());
        }
        for _ in 0..n {
            out.extend_from_slice(&PNG_2X2);
        }
        out
    }

    #[test]
    fn parses_a_synthetic_sheet_and_hands_back_the_png() {
        let sheet = EmojiSheet::parse(&synthetic(3, b"G3ES"), "synthetic");
        assert_eq!(
            (
                sheet.cell_w,
                sheet.cell_h,
                sheet.layers,
                sheet.layer_w,
                sheet.layer_h
            ),
            (2, 2, 1, 64, 2)
        );
        assert_eq!(sheet.cells.len(), 3);
        assert_eq!(sheet.cells[2].glyph_id, 12);
        assert_eq!((sheet.cells[2].x, sheet.cells[2].y), (4, 0));
        assert_eq!(sheet.codepoints, vec![(0x41, 10), (0x1F600, 11)]);
        assert_eq!(sheet.font_sha256[0], 0xA0);
        assert_eq!(sheet.png_of(&sheet.cells[1]), &PNG_2X2[..]);
    }

    #[test]
    #[should_panic(expected = "bad magic")]
    fn refuses_a_wrong_magic() {
        EmojiSheet::parse(&synthetic(1, b"G3CV"), "synthetic");
    }

    /// The decoder pins the `image` crate's PNG path on known bytes; a
    /// palette or bit-depth expansion that changed a texel would show here.
    #[test]
    fn decodes_cells_into_their_layer_positions() {
        let sheet = EmojiSheet::parse(&synthetic(3, b"G3ES"), "synthetic");
        let (layers, ink) = sheet.decode_layers();
        assert_eq!(layers.len(), 1);
        // Mean over the 2×2: alpha-weighted linear rgb of (red@1, green@.5,
        // blue@0, white@1) and mean alpha (255+128+0+255)/4/255.
        let a = [1.0f64, 128.0 / 255.0, 0.0, 1.0];
        let lin = |b: u8| (b as f64 / 255.0).powf(2.2);
        let want_r = (lin(255) * a[0] + lin(255) * a[3]) / a.iter().sum::<f64>();
        assert!(
            (ink[0][0] as f64 - want_r).abs() < 1e-5,
            "mean r {} vs {want_r}",
            ink[0][0]
        );
        assert!(
            (ink[0][2] as f64 - lin(255) * a[3] / a.iter().sum::<f64>()).abs() < 1e-5,
            "transparent blue must not count"
        );
        assert!((ink[0][3] as f64 - a.iter().sum::<f64>() / 4.0).abs() < 1e-6);
        assert_eq!(ink.len(), 3);
        let l = &layers[0];
        assert_eq!(l.len(), 64 * 2 * 4);
        let texel = |x: usize, y: usize| <[u8; 4]>::try_from(&l[(y * 64 + x) * 4..][..4]).unwrap();
        // cell 0 at (0,0), cell 2 at (4,0); row-major inside a cell
        assert_eq!(texel(0, 0), TEXELS[0]);
        assert_eq!(texel(1, 0), TEXELS[1]);
        assert_eq!(texel(0, 1), TEXELS[2]);
        assert_eq!(texel(1, 1), TEXELS[3]);
        assert_eq!(texel(4, 1), TEXELS[2]);
        assert_eq!(texel(5, 1), TEXELS[3]);
        assert_eq!(
            texel(6, 0),
            [0, 0, 0, 0],
            "padding past the last cell stays clear"
        );
    }

    /// The transparent blue texel must contribute nothing to the average's
    /// colour: a straight-alpha average would put blue at (0+0+255+255)/4.
    #[test]
    fn box_filter_weights_by_alpha() {
        let src: Vec<u8> = TEXELS.concat();
        let out = box_down_straight(&src, 2, 2);
        // premultiplied sums: r 510, g 383, b 255, a 638 → a=160, straight r=510*255/638...
        assert_eq!(out, vec![204, 153, 102, 160]);
    }

    #[test]
    fn mip_levels_never_cross_a_cell_edge() {
        assert_eq!(mip_levels_for(136, 128), 4);
        assert_eq!(mip_levels_for(2, 2), 2);
        assert_eq!(mip_levels_for(7, 7), 1);
        assert_eq!(mip_levels_for(1024, 1024), EMOJI_MAX_MIP_LEVELS);
    }
}

/// The v2 sequence/class sections in the committed codepoints.bin — the real
/// artifact, not a synthetic one, because the thing being pinned is exactly
/// that the artifact carries what the generator promised.
#[cfg(test)]
mod trie_v2_tests {
    use super::*;

    fn load() -> Arc<TrieTable> {
        default_trie()
    }

    #[test]
    fn ascii_table_matches_trie_lookup() {
        let t = default_trie();
        let a_fast = t.ascii_table[b'A' as usize].expect("ASCII 'A' fast entry exists");
        let a_slow = t.lookup(0x41);
        let em = t.metrics.em_height_fu;
        assert_eq!(a_fast.glyph_id, a_slow.glyph_id);
        assert_eq!(
            a_fast.advance,
            crate::text::fu_to_world(a_slow.advance_fu, em)
        );
        assert!(!a_fast.is_newline);

        let nl_fast = t.ascii_table[b'\n' as usize].expect("Newline fast entry exists");
        assert_eq!(nl_fast.glyph_id, 0);
        assert!(nl_fast.is_newline);
    }

    /// `seq_lead` is the table's own first members restricted to ASCII:
    /// every flagged byte starts a sequence and every ASCII first member is
    /// flagged. Today that is exactly the keycap bases.
    #[test]
    fn seq_lead_is_the_ascii_first_members_of_the_table() {
        let t = default_trie();
        let mut firsts: Vec<u8> = t
            .sequences
            .chunks_exact(2 + t.seq_max as usize)
            .map(|e| e[2])
            .filter(|&cp| cp < 0x80)
            .map(|cp| cp as u8)
            .collect();
        firsts.sort_unstable();
        firsts.dedup();
        let flagged: Vec<u8> = (0..=255u8)
            .filter(|&b| t.fast_byte_table[b as usize].seq_lead)
            .collect();
        assert_eq!(flagged, firsts);
        assert_eq!(
            flagged,
            b"#*0123456789".to_vec(),
            "today's atlas: the keycap bases"
        );
    }

    #[test]
    fn family_sequence_resolves_to_its_slot() {
        let t = load();
        assert!(
            !t.sequences.is_empty(),
            "the v2 sequence section is present"
        );
        // The check_atlas.py pin, checked on this side too: the family's
        // slot moves only if the sheet's sequence table does.
        let fam = [0x1F468, 0x200D, 0x1F469, 0x200D, 0x1F467];
        assert_eq!(t.sequence_lookup(&fam), Some(6819));
        // A partial prefix is NOT a table entry (longest-match is the rule).
        assert_eq!(t.sequence_lookup(&fam[..3]), None);
        // The singleton-codepoint case is not a sequence either.
        assert_eq!(t.sequence_lookup(&[0x1F600]), None);
        // A flag pair resolves; an unpaired triple does not.
        assert!(t.sequence_lookup(&[0x1F1E6, 0x1F1E8]).is_some());
        assert_eq!(t.sequence_lookup(&[0x1F1E6, 0x1F1E8, 0x1F1E9]), None);
    }

    #[test]
    fn class_table_answers_the_named_pins() {
        let t = load();
        assert!(!t.classes.is_empty(), "the v2 class section is present");
        let bit = |b: u32| 1 << b;
        assert_eq!(t.class_of(0x200D) & bit(1), bit(1), "ZWJ");
        assert_eq!(t.class_of(0x1F1E6) & bit(2), bit(2), "regional indicator");
        assert_eq!(
            t.class_of(0x1F600) & bit(11),
            bit(11),
            "extended pictographic"
        );
        assert_eq!(t.class_of(0xFE0F) & bit(0), bit(0), "VS16 is Extend");
        assert_eq!(
            t.class_of(0x1F3FB) & (bit(0) | bit(12)),
            bit(0) | bit(12),
            "skin tone is Extend+Modifier"
        );
        assert_eq!(t.class_of(0x0A) & bit(3), bit(3), "LF is Control");
        assert_eq!(t.class_of(0x41), 0, "'A' is Other");
        assert_eq!(t.class_of(0x110000), 0, "past the last scalar is Other");
    }
}
