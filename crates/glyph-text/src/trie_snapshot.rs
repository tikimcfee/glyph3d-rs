//! Lock-free layout snapshot (`TrieSnapshot`) bridging runtime [`glyph_font::FontAtlas`]
//! + [`glyph_font::EmojiSheetIndex`] to Rayon-parallel `HyperLayout`.
//!
//! ## 2-Phase Rayon Protocol
//! 1. At construction ([`TrieSnapshot::new`]), `TrieSnapshot` captures the active family's
//!    live [`PrimaryMetrics`] (`upem`, `advance_fu`, `em_height_fu`), pre-warms ASCII
//!    `0x00..=0x7F` (including printable `0x20..=0x7E` in `fast_byte_table[256]`), copies
//!    the sorted multi-codepoint sequence table from `Option<&EmojiSheetIndex>` with slot
//!    entries marked unresolved, and initializes a compact UTrie2 whose unvisited 256-entry
//!    pages all share block `0` ([`FLAG_UNRESOLVED`]).
//! 2. Pass 1 runs lock-free on Rayon over `&TrieSnapshot`: pure-ASCII lines incur zero misses;
//!    any `FLAG_UNRESOLVED` scalar or unresolved emoji sequence is appended to a chunk-local
//!    miss list.
//! 3. A brief serial barrier resolves unique misses into `&mut FontAtlas` (encoding curves and
//!    lazily allocating `SparseEmojiSource` cells) and patches `TrieSnapshot` via
//!    [`TrieSnapshot::resolve_and_patch_scalar`] / [`TrieSnapshot::resolve_and_patch_sequence`]
//!    (or [`TrieSnapshot::patch_resolved`]). Only chunks whose resolved width, survivor status,
//!    or emoji flag differed from Pass 1's prediction re-run Pass 1.
//! 4. Pass 2 runs 100% lock-free on Rayon over the patched `&TrieSnapshot`.

use std::cmp::Ordering;
use std::collections::HashSet;

use glyph_font::{EmojiSheetIndex, Face, FamilyId, FontAtlas, Slot, BLANK_SLOT};

use crate::atlas::{
    AsciiFastEntry, PrimaryMetrics, TrieEntry, TrieTable, FLAG_MISSING, MAX_SEQ_KEY,
};
use crate::sparse_emoji::SparseEmojiSource;
use crate::text::{fu_to_world, ResolveGlyph, WorldEntry};

/// UTrie2 entry flag indicating a codepoint has not yet been queried against [`FontAtlas`].
/// Distinct from [`FLAG_MISSING`] (`1`), which means `FontAtlas` was queried and returned
/// [`BLANK_SLOT`].
pub const FLAG_UNRESOLVED: u32 = 2;

/// Sentinel slot value in [`TrieSnapshot`]'s sequence table indicating a known emoji sequence
/// from [`EmojiSheetIndex`] whose [`FontAtlas`] bitmap slot has not been allocated yet.
const SEQ_UNRESOLVED: u32 = u32::MAX;

const BLOCK_SHIFT: u32 = 8;
const BLOCK_LEN: usize = 1 << BLOCK_SHIFT;
const BLOCK_MASK: u32 = (BLOCK_LEN as u32) - 1;
const BLOCK_INDEX_LEN: usize = 0x11_0000 >> BLOCK_SHIFT;

/// Outcome of probing a multi-codepoint cluster sequence against a [`LayoutTrie`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeqLookup {
    /// Not a sequence in the table.
    None,
    /// Sequence matched and already resolves to atlas slot `slot`.
    Resolved(u32),
    /// Sequence exists in the `EmojiSheetIndex` table at `seq_idx` and must be resolved into
    /// `FontAtlas` during Pass 1's miss barrier.
    Unresolved(u32),
}

/// A miss recorded by Pass 1 for serial resolution into [`FontAtlas`] before Pass 2.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MissKey {
    /// Unresolved single Unicode scalar value (`0..=0x10FFFF`).
    Scalar(u32),
    /// Unresolved multi-codepoint emoji sequence index in [`TrieSnapshot`]'s sequence table.
    Sequence(u32),
}

/// Resolution result returned by [`TrieSnapshot::resolve_and_patch_scalar`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedScalar {
    pub glyph_id: u32,
    pub advance_fu: i32,
    pub is_emoji: bool,
    pub flags: u32,
}

/// Resolution result returned by [`TrieSnapshot::resolve_and_patch_sequence`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedSequence {
    pub glyph_id: u32,
    pub advance_fu: i32,
    pub is_emoji: bool,
}

/// Lock-free read-only trie surface consumed by `HyperLayout` Pass 1, Pass 2, and `rederive`.
///
/// Implemented by both the legacy baked [`TrieTable`] (used by `.pipe.bin` / `hyper_oracle`
/// conformance suites) and the live [`FontAtlas`]-backed [`TrieSnapshot`], monomorphized with
/// zero dynamic-dispatch overhead in hot layout loops.
pub trait LayoutTrie: Sync {
    /// Primary monospace font metrics (`upem`, `advance_fu`, `em_height_fu`).
    fn metrics(&self) -> PrimaryMetrics;

    /// Advance in primary font units for 2-column bitmap emoji / sequence heads.
    fn bitmap_advance_fu(&self) -> i32;

    /// Direct 256-entry L1-resident LUT for single-byte ASCII fast paths.
    fn fast_byte_table(&self) -> &[AsciiFastEntry; 256];

    /// Two-level UTrie2 lookup for any decoded codepoint (values `> 0x10FFFF` resolve safely
    /// as missing without panicking).
    fn lookup(&self, cp: u32) -> TrieEntry;

    /// Maximum sequence length (`seq_max`) in the multi-codepoint sequence table (`0` if empty).
    fn seq_max(&self) -> u32;

    /// Cheap first-member rejection filter before building a sequence probe key.
    fn starts_a_sequence(&self, cp: u32) -> bool;

    /// Binary search the multi-codepoint sequence table for `cps` (`U+FE0F`-stripped).
    fn sequence_lookup_status(&self, cps: &[u32]) -> SeqLookup;

    /// Whether `glyph_id` is a colour-emoji bitmap slot (drives far-LOD backdrop tint pairs).
    fn is_emoji_glyph(&self, glyph_id: u32) -> bool;

    /// True if every printable ASCII byte (`0x20..=0x7E`) has a non-zero `glyph_id` and
    /// advance equal to `metrics().advance_fu`, authorizing the pure-ASCII line shortcuts.
    fn ascii_fast_path_valid(&self) -> bool {
        true
    }
}

impl<T: LayoutTrie + ?Sized> LayoutTrie for &T {
    #[inline(always)]
    fn metrics(&self) -> PrimaryMetrics {
        (**self).metrics()
    }
    #[inline(always)]
    fn bitmap_advance_fu(&self) -> i32 {
        (**self).bitmap_advance_fu()
    }
    #[inline(always)]
    fn fast_byte_table(&self) -> &[AsciiFastEntry; 256] {
        (**self).fast_byte_table()
    }
    #[inline(always)]
    fn lookup(&self, cp: u32) -> TrieEntry {
        (**self).lookup(cp)
    }
    #[inline(always)]
    fn seq_max(&self) -> u32 {
        (**self).seq_max()
    }
    #[inline(always)]
    fn starts_a_sequence(&self, cp: u32) -> bool {
        (**self).starts_a_sequence(cp)
    }
    #[inline(always)]
    fn sequence_lookup_status(&self, cps: &[u32]) -> SeqLookup {
        (**self).sequence_lookup_status(cps)
    }
    #[inline(always)]
    fn is_emoji_glyph(&self, glyph_id: u32) -> bool {
        (**self).is_emoji_glyph(glyph_id)
    }
    #[inline(always)]
    fn ascii_fast_path_valid(&self) -> bool {
        (**self).ascii_fast_path_valid()
    }
}

impl<T: LayoutTrie + Send + ?Sized> LayoutTrie for std::sync::Arc<T> {
    #[inline(always)]
    fn metrics(&self) -> PrimaryMetrics {
        (**self).metrics()
    }
    #[inline(always)]
    fn bitmap_advance_fu(&self) -> i32 {
        (**self).bitmap_advance_fu()
    }
    #[inline(always)]
    fn fast_byte_table(&self) -> &[AsciiFastEntry; 256] {
        (**self).fast_byte_table()
    }
    #[inline(always)]
    fn lookup(&self, cp: u32) -> TrieEntry {
        (**self).lookup(cp)
    }
    #[inline(always)]
    fn seq_max(&self) -> u32 {
        (**self).seq_max()
    }
    #[inline(always)]
    fn starts_a_sequence(&self, cp: u32) -> bool {
        (**self).starts_a_sequence(cp)
    }
    #[inline(always)]
    fn sequence_lookup_status(&self, cps: &[u32]) -> SeqLookup {
        (**self).sequence_lookup_status(cps)
    }
    #[inline(always)]
    fn is_emoji_glyph(&self, glyph_id: u32) -> bool {
        (**self).is_emoji_glyph(glyph_id)
    }
    #[inline(always)]
    fn ascii_fast_path_valid(&self) -> bool {
        (**self).ascii_fast_path_valid()
    }
}

impl LayoutTrie for TrieTable {
    #[inline(always)]
    fn metrics(&self) -> PrimaryMetrics {
        self.metrics
    }

    #[inline(always)]
    fn bitmap_advance_fu(&self) -> i32 {
        self.bitmap_advance_fu
    }

    #[inline(always)]
    fn fast_byte_table(&self) -> &[AsciiFastEntry; 256] {
        &self.fast_byte_table
    }

    #[inline(always)]
    fn lookup(&self, cp: u32) -> TrieEntry {
        TrieTable::lookup(self, cp)
    }

    #[inline(always)]
    fn seq_max(&self) -> u32 {
        self.seq_max
    }

    #[inline(always)]
    fn starts_a_sequence(&self, cp: u32) -> bool {
        TrieTable::starts_a_sequence(self, cp)
    }

    #[inline(always)]
    fn sequence_lookup_status(&self, cps: &[u32]) -> SeqLookup {
        match TrieTable::sequence_lookup(self, cps) {
            Some(slot) => SeqLookup::Resolved(slot),
            None => SeqLookup::None,
        }
    }

    #[inline(always)]
    fn is_emoji_glyph(&self, glyph_id: u32) -> bool {
        TrieTable::is_emoji_glyph(self, glyph_id)
    }
}

/// Lock-free UTrie2 + sequence-table snapshot over a live [`FontAtlas`] and optional
/// [`EmojiSheetIndex`].
///
/// Shares read-only across Rayon threads during Pass 1 and Pass 2 (`Send + Sync`); mutated
/// only serially during the Pass-1 miss barrier via [`Self::resolve_and_patch_scalar`],
/// [`Self::resolve_and_patch_sequence`], or [`Self::patch_resolved`].
#[derive(Clone)]
pub struct TrieSnapshot {
    /// Live primary font metrics captured from `FontAtlas::family_metrics(family)`.
    pub metrics: PrimaryMetrics,
    /// Two-column bitmap emoji / cluster head advance in primary font units (`2 * advance_fu`).
    pub bitmap_advance_fu: i32,
    family: FamilyId,
    face: Face,
    routing_epoch: u64,
    /// 4,352-entry UTrie2 page index covering `0x000000..=0x10FFFF` (`cp >> 8`).
    /// Block `0` is the shared [`FLAG_UNRESOLVED`] block.
    block_index: Vec<u32>,
    /// Flat UTrie2 storage blocks (`block_count * 256` entries).
    blocks: Vec<TrieEntry>,
    /// Prebuilt entry returned for out-of-range lenient-UTF-8 codepoints (`> 0x10FFFF`).
    missing_entry: TrieEntry,
    /// Prebuilt template for newly allocated unresolved UTrie2 blocks.
    unresolved_entry: TrieEntry,
    /// Flat sequence table copied from `EmojiSheetIndex`: stride `2 + seq_max`,
    /// `[slot_or_unresolved, len, cp_0..cp_{seq_max-1}]`, sorted lexicographically.
    sequences: Vec<u32>,
    /// Longest sequence length (`seq_max`, `<= MAX_SEQ_KEY`).
    pub seq_max: u32,
    /// First codepoints of every sequence in `sequences` (cheap probe rejection).
    seq_first: HashSet<u32>,
    /// Direct 256-entry fast-path LUT for single-byte ASCII (`0x00..=0x7F` pre-warmed).
    pub fast_byte_table: [AsciiFastEntry; 256],
    /// True iff every printable ASCII byte `0x20..=0x7E` resolved to a non-zero slot with
    /// single-cell advance `metrics.advance_fu`.
    all_printable_ascii_survive: bool,
    /// Per-slot bitmap emoji bitset (bit `slot` is set iff `slot` is `GLYPH_MODE_BITMAP`).
    emoji_slots: Vec<u64>,
}

impl TrieSnapshot {
    /// Build a fresh [`TrieSnapshot`] for `(family, face)` in `atlas`, pre-warming ASCII
    /// `0x00..=0x7F` (including printable `0x20..=0x7E`) and loading multi-codepoint emoji
    /// sequence keys from `emoji_index` without decoding any PNGs.
    pub fn new(
        atlas: &mut FontAtlas,
        family: FamilyId,
        face: Face,
        emoji_index: Option<&EmojiSheetIndex>,
    ) -> Self {
        let fm = atlas.family_metrics(family);
        let advance_fu = fm.advance_fu.max(1) as u32;
        let em_height_fu = fm.extents.em_height().round().max(1.0) as u32;
        let metrics = PrimaryMetrics {
            upem: u32::from(fm.upem),
            advance_fu,
            em_height_fu,
        };
        let bitmap_advance_fu = 2 * advance_fu as i32;

        let unresolved_entry = TrieEntry {
            glyph_id: BLANK_SLOT,
            advance_fu: advance_fu as i32,
            height_fu: em_height_fu as i32,
            flags: FLAG_UNRESOLVED,
        };
        let missing_entry = TrieEntry {
            glyph_id: BLANK_SLOT,
            advance_fu: advance_fu as i32,
            height_fu: em_height_fu as i32,
            flags: FLAG_MISSING,
        };

        let (sequences, seq_max, seq_first) = match emoji_index {
            Some(idx) if !idx.sequences().is_empty() && idx.seq_max() > 0 => {
                let seq_max = idx.seq_max() as u32;
                assert!(
                    seq_max as usize <= MAX_SEQ_KEY,
                    "emoji sheet seq_max {seq_max} exceeds HyperLayout's MAX_SEQ_KEY ({MAX_SEQ_KEY})"
                );
                let stride = 2 + seq_max as usize;
                let src = idx.sequences();
                let mut seqs = Vec::with_capacity(src.len());
                let mut firsts = HashSet::new();
                for entry in src.chunks_exact(stride) {
                    let len = entry[1] as usize;
                    let cps = &entry[2..2 + len];
                    // Enforce the exact HyperLayout chunk-cut and ASCII fast-path invariants.
                    assert!(
                        !(cps.len() >= 2 && cps[0] < 0x80 && cps[1] < 0x80),
                        "emoji sequence {cps:X?} opens with two ASCII members"
                    );
                    assert!(
                        cps.iter().skip(1).all(|&cp| cp >= 0x80),
                        "emoji sequence {cps:X?} has an ASCII member after its first"
                    );
                    if let Some(&first) = cps.first() {
                        firsts.insert(first);
                    }
                    seqs.push(SEQ_UNRESOLVED);
                    seqs.extend_from_slice(&entry[1..]);
                }
                (seqs, seq_max, firsts)
            }
            _ => (Vec::new(), 0, HashSet::new()),
        };

        // Block 0: shared UNRESOLVED block; Block 1: page 0 (0x00..=0xFF), with 0x00..=0x7F
        // pre-warmed below and 0x80..=0xFF initially UNRESOLVED.
        let mut block_index = vec![0u32; BLOCK_INDEX_LEN];
        block_index[0] = 1;
        let mut blocks = Vec::with_capacity(2 * BLOCK_LEN);
        blocks.resize(2 * BLOCK_LEN, unresolved_entry);

        let fast_byte_table = [AsciiFastEntry {
            glyph_id: AsciiFastEntry::SENTINEL,
            advance: 0.0,
            height: 0.0,
            is_newline: false,
            seq_lead: false,
        }; 256];

        let mut snap = Self {
            metrics,
            bitmap_advance_fu,
            family,
            face,
            routing_epoch: atlas.routing_epoch(),
            block_index,
            blocks,
            missing_entry,
            unresolved_entry,
            sequences,
            seq_max,
            seq_first,
            fast_byte_table,
            all_printable_ascii_survive: true,
            emoji_slots: Vec::new(),
        };

        // Record any already-allocated bitmap slots in `atlas`.
        for slot in 1..atlas.slot_count() {
            if atlas.is_bitmap_slot(slot) {
                snap.set_emoji_slot(slot, true);
            }
        }

        // Pre-warm ASCII 0x00..=0x7F (0x20..=0x7E resolved into FontAtlas, controls as missing,
        // LF marked newline).
        let cell_world = fu_to_world(advance_fu as i32, em_height_fu);
        let height_world = fu_to_world(em_height_fu as i32, em_height_fu);
        for b in 0u8..128 {
            let cp = u32::from(b);
            if cp == 0x0A {
                snap.blocks[BLOCK_LEN + b as usize] = missing_entry;
                snap.fast_byte_table[b as usize] = AsciiFastEntry {
                    glyph_id: BLANK_SLOT,
                    advance: cell_world,
                    height: height_world,
                    is_newline: true,
                    seq_lead: false,
                };
            } else if (0x20..=0x7E).contains(&b) {
                let slot = atlas.glyph_u32(family, face, cp);
                let is_emoji = slot != BLANK_SLOT && atlas.is_bitmap_slot(slot);
                let adv_fu = if is_emoji {
                    bitmap_advance_fu
                } else {
                    advance_fu as i32
                };
                let flags = if slot == BLANK_SLOT { FLAG_MISSING } else { 0 };
                if slot == BLANK_SLOT || adv_fu != advance_fu as i32 {
                    snap.all_printable_ascii_survive = false;
                }
                snap.set_emoji_slot(slot, is_emoji);
                snap.blocks[BLOCK_LEN + b as usize] = TrieEntry {
                    glyph_id: slot,
                    advance_fu: adv_fu,
                    height_fu: em_height_fu as i32,
                    flags,
                };
                snap.fast_byte_table[b as usize] = AsciiFastEntry {
                    glyph_id: slot,
                    advance: fu_to_world(adv_fu, em_height_fu),
                    height: height_world,
                    is_newline: false,
                    seq_lead: snap.seq_first.contains(&cp),
                };
            } else {
                snap.blocks[BLOCK_LEN + b as usize] = missing_entry;
                snap.fast_byte_table[b as usize] = AsciiFastEntry {
                    glyph_id: BLANK_SLOT,
                    advance: cell_world,
                    height: height_world,
                    is_newline: false,
                    seq_lead: false,
                };
            }
        }

        // Pre-seed any non-ASCII scalars and multi-scalar emoji sequences already cached in
        // `atlas` for `(family, face)` so warm reloads / second scenes incur zero Pass-1 reruns.
        // Uses the exact advance_fu / flags math of `resolve_and_patch_scalar`.
        for (cp, slot) in atlas.cached_scalars_for(family, face) {
            if cp > 0x10_FFFF {
                continue;
            }
            let is_emoji = slot != BLANK_SLOT && atlas.is_bitmap_slot(slot);
            let wide = is_emoji || glyph_font::char_display_width(cp) == 2;
            let adv_fu = if wide {
                bitmap_advance_fu
            } else {
                advance_fu as i32
            };
            let flags = if slot == BLANK_SLOT { FLAG_MISSING } else { 0 };
            snap.patch_scalar(cp, slot, adv_fu, is_emoji, flags);
        }

        if !snap.sequences.is_empty() {
            let max_seq_len = snap.seq_max as usize;
            let mut seq_buf = [0u32; 32];
            let mut overflow_buf: Vec<u32> = Vec::new();
            for (text, slot) in atlas.cached_clusters_for(family, face) {
                let slice: &[u32] = if max_seq_len <= seq_buf.len() {
                    let mut len = 0usize;
                    let mut too_long = false;
                    for ch in text.chars() {
                        if len >= max_seq_len {
                            too_long = true;
                            break;
                        }
                        seq_buf[len] = ch as u32;
                        len += 1;
                    }
                    if too_long || len < 2 {
                        continue;
                    }
                    &seq_buf[..len]
                } else {
                    overflow_buf.clear();
                    let mut too_long = false;
                    for ch in text.chars() {
                        if overflow_buf.len() >= max_seq_len {
                            too_long = true;
                            break;
                        }
                        overflow_buf.push(ch as u32);
                    }
                    if too_long || overflow_buf.len() < 2 {
                        continue;
                    }
                    &overflow_buf
                };
                if let SeqLookup::Unresolved(seq_idx) = snap.sequence_lookup_status(slice) {
                    let is_emoji = slot != BLANK_SLOT && atlas.is_bitmap_slot(slot);
                    snap.patch_sequence(seq_idx, slot, is_emoji);
                }
            }
        }

        snap
    }

    /// Convenience constructor targeting `atlas.default_family()` and `Face::Regular`.
    pub fn from_atlas(atlas: &mut FontAtlas, emoji_index: Option<&EmojiSheetIndex>) -> Self {
        let family = atlas.default_family();
        Self::new(atlas, family, Face::Regular, emoji_index)
    }

    /// Active font family handle this snapshot resolves against.
    #[inline]
    pub const fn family(&self) -> FamilyId {
        self.family
    }

    /// Active font face this snapshot resolves against.
    #[inline]
    pub const fn face(&self) -> Face {
        self.face
    }

    /// [`FontAtlas::routing_epoch`] captured when this snapshot was built.
    #[inline]
    pub const fn routing_epoch(&self) -> u64 {
        self.routing_epoch
    }

    /// Number of allocated 256-entry UTrie2 blocks (including block 0 = shared UNRESOLVED).
    #[inline]
    pub fn allocated_blocks(&self) -> usize {
        self.blocks.len() / BLOCK_LEN
    }

    /// Lock-free UTrie2 lookup for `cp`. Out-of-range values (`> 0x10FFFF`) return a
    /// [`FLAG_MISSING`] entry matching `TrieTable::lookup`.
    #[inline(always)]
    pub fn lookup(&self, cp: u32) -> TrieEntry {
        if cp > 0x10_FFFF {
            return self.missing_entry;
        }
        let block = self.block_index[(cp >> BLOCK_SHIFT) as usize] as usize;
        self.blocks[(block << BLOCK_SHIFT) | (cp & BLOCK_MASK) as usize]
    }

    /// Whether `cp` is the first codepoint of any multi-codepoint emoji sequence.
    #[inline(always)]
    pub fn starts_a_sequence(&self, cp: u32) -> bool {
        self.seq_first.contains(&cp)
    }

    /// Probe `cps` (`U+FE0F`-stripped) against the sorted sequence table, distinguishing
    /// resolved slots from known-but-unresolved [`EmojiSheetIndex`] entries.
    pub fn sequence_lookup_status(&self, cps: &[u32]) -> SeqLookup {
        if self.sequences.is_empty() || cps.len() < 2 || cps.len() > self.seq_max as usize {
            return SeqLookup::None;
        }
        let stride = 2 + self.seq_max as usize;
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
                let slot = self.sequences[o];
                return if slot == SEQ_UNRESOLVED {
                    SeqLookup::Unresolved(lo as u32)
                } else if slot == BLANK_SLOT {
                    SeqLookup::None
                } else {
                    SeqLookup::Resolved(slot)
                };
            }
        }
        SeqLookup::None
    }

    /// Resolved slot for `cps`, or `None` if absent or not yet resolved.
    #[inline]
    pub fn sequence_lookup(&self, cps: &[u32]) -> Option<u32> {
        match self.sequence_lookup_status(cps) {
            SeqLookup::Resolved(slot) => Some(slot),
            SeqLookup::Unresolved(_) | SeqLookup::None => None,
        }
    }

    /// Borrow the codepoint slice of sequence entry `seq_idx`.
    #[inline]
    pub fn sequence_cps(&self, seq_idx: u32) -> &[u32] {
        let stride = 2 + self.seq_max as usize;
        let o = seq_idx as usize * stride;
        let len = self.sequences[o + 1] as usize;
        &self.sequences[o + 2..o + 2 + len]
    }

    /// Lock-free per-slot colour-emoji bitmap test (O(1) bitset read; zero hardcoded slot IDs).
    #[inline(always)]
    pub fn is_emoji_glyph(&self, slot: u32) -> bool {
        let word = (slot / 64) as usize;
        self.emoji_slots
            .get(word)
            .is_some_and(|&bits| (bits & (1u64 << (slot & 63))) != 0)
    }

    /// Mark or leave `slot` in the per-slot bitmap emoji bitset.
    #[inline]
    pub fn set_emoji_slot(&mut self, slot: Slot, is_emoji: bool) {
        if !is_emoji || slot == BLANK_SLOT {
            return;
        }
        let word = (slot / 64) as usize;
        if word >= self.emoji_slots.len() {
            self.emoji_slots.resize(word + 1, 0);
        }
        self.emoji_slots[word] |= 1u64 << (slot & 63);
    }

    /// Patch a resolved single codepoint into the UTrie2 (allocating its 256-entry block lazily
    /// on first write into that page).
    pub fn patch_scalar(
        &mut self,
        cp: u32,
        slot: u32,
        advance_fu: i32,
        is_emoji: bool,
        flags: u32,
    ) {
        if cp > 0x10_FFFF {
            return;
        }
        let page = (cp >> BLOCK_SHIFT) as usize;
        let mut block = self.block_index[page] as usize;
        if block == 0 {
            block = self.blocks.len() / BLOCK_LEN;
            self.blocks
                .resize(self.blocks.len() + BLOCK_LEN, self.unresolved_entry);
            self.block_index[page] = block as u32;
        }
        let entry = TrieEntry {
            glyph_id: slot,
            advance_fu,
            height_fu: self.metrics.em_height_fu as i32,
            flags,
        };
        self.blocks[(block << BLOCK_SHIFT) | (cp & BLOCK_MASK) as usize] = entry;
        self.set_emoji_slot(slot, is_emoji);

        if cp < 128 && cp != 0x0A && !crate::fold::is_static_zero_cp(cp) {
            self.fast_byte_table[cp as usize] = AsciiFastEntry {
                glyph_id: slot,
                advance: fu_to_world(advance_fu, self.metrics.em_height_fu),
                height: fu_to_world(self.metrics.em_height_fu as i32, self.metrics.em_height_fu),
                is_newline: false,
                seq_lead: self.seq_first.contains(&cp),
            };
            if (0x20..=0x7E).contains(&cp)
                && (slot == BLANK_SLOT || advance_fu != self.metrics.advance_fu as i32)
            {
                self.all_printable_ascii_survive = false;
            }
        }
    }

    /// Patch a resolved sequence entry `seq_idx` with its allocated `FontAtlas` slot.
    pub fn patch_sequence(&mut self, seq_idx: u32, slot: u32, is_emoji: bool) {
        let stride = 2 + self.seq_max as usize;
        let o = seq_idx as usize * stride;
        if o < self.sequences.len() {
            self.sequences[o] = slot;
            self.set_emoji_slot(slot, is_emoji);
        }
    }

    /// Resolve a single scalar `cp` into `atlas` (if still [`FLAG_UNRESOLVED`]) and patch it
    /// into this snapshot.
    pub fn resolve_and_patch_scalar(&mut self, atlas: &mut FontAtlas, cp: u32) -> ResolvedScalar {
        if cp > 0x10_FFFF {
            return ResolvedScalar {
                glyph_id: BLANK_SLOT,
                advance_fu: self.metrics.advance_fu as i32,
                is_emoji: false,
                flags: FLAG_MISSING,
            };
        }
        let existing = self.lookup(cp);
        if (existing.flags & FLAG_UNRESOLVED) == 0 {
            return ResolvedScalar {
                glyph_id: existing.glyph_id,
                advance_fu: existing.advance_fu,
                is_emoji: self.is_emoji_glyph(existing.glyph_id),
                flags: existing.flags,
            };
        }

        let slot = atlas.glyph_u32(self.family, self.face, cp);
        let is_emoji = slot != BLANK_SLOT && atlas.is_bitmap_slot(slot);
        let wide = is_emoji || glyph_font::char_display_width(cp) == 2;
        let advance_fu = if wide {
            self.bitmap_advance_fu
        } else {
            self.metrics.advance_fu as i32
        };
        let flags = if slot == BLANK_SLOT { FLAG_MISSING } else { 0 };
        self.patch_scalar(cp, slot, advance_fu, is_emoji, flags);
        ResolvedScalar {
            glyph_id: slot,
            advance_fu,
            is_emoji,
            flags,
        }
    }

    /// Resolve sequence entry `seq_idx` into `atlas` (if still unresolved) and patch its slot
    /// into this snapshot.
    pub fn resolve_and_patch_sequence(
        &mut self,
        atlas: &mut FontAtlas,
        seq_idx: u32,
    ) -> ResolvedSequence {
        let stride = 2 + self.seq_max as usize;
        let o = seq_idx as usize * stride;
        if o >= self.sequences.len() {
            return ResolvedSequence {
                glyph_id: BLANK_SLOT,
                advance_fu: self.bitmap_advance_fu,
                is_emoji: false,
            };
        }
        let existing = self.sequences[o];
        if existing != SEQ_UNRESOLVED {
            return ResolvedSequence {
                glyph_id: existing,
                advance_fu: self.bitmap_advance_fu,
                is_emoji: self.is_emoji_glyph(existing),
            };
        }

        let mut seq_str = String::with_capacity(self.seq_max as usize * 4);
        for &cp in self.sequence_cps(seq_idx) {
            if let Some(ch) = char::from_u32(cp) {
                seq_str.push(ch);
            }
        }
        let slot = atlas.cluster(self.family, self.face, &seq_str);
        let is_emoji = slot != BLANK_SLOT && atlas.is_bitmap_slot(slot);
        self.patch_sequence(seq_idx, slot, is_emoji);
        ResolvedSequence {
            glyph_id: slot,
            advance_fu: self.bitmap_advance_fu,
            is_emoji,
        }
    }

    /// Resolve a batch of collected [`MissKey`]s into `atlas` and patch them into this snapshot.
    pub fn patch_resolved(&mut self, atlas: &mut FontAtlas, misses: &[MissKey]) {
        for &miss in misses {
            match miss {
                MissKey::Scalar(cp) => {
                    let _ = self.resolve_and_patch_scalar(atlas, cp);
                }
                MissKey::Sequence(seq_idx) => {
                    let _ = self.resolve_and_patch_sequence(atlas, seq_idx);
                }
            }
        }
    }
}

impl LayoutTrie for TrieSnapshot {
    #[inline(always)]
    fn metrics(&self) -> PrimaryMetrics {
        self.metrics
    }

    #[inline(always)]
    fn bitmap_advance_fu(&self) -> i32 {
        self.bitmap_advance_fu
    }

    #[inline(always)]
    fn fast_byte_table(&self) -> &[AsciiFastEntry; 256] {
        &self.fast_byte_table
    }

    #[inline(always)]
    fn lookup(&self, cp: u32) -> TrieEntry {
        TrieSnapshot::lookup(self, cp)
    }

    #[inline(always)]
    fn seq_max(&self) -> u32 {
        self.seq_max
    }

    #[inline(always)]
    fn starts_a_sequence(&self, cp: u32) -> bool {
        TrieSnapshot::starts_a_sequence(self, cp)
    }

    #[inline(always)]
    fn sequence_lookup_status(&self, cps: &[u32]) -> SeqLookup {
        TrieSnapshot::sequence_lookup_status(self, cps)
    }

    #[inline(always)]
    fn is_emoji_glyph(&self, glyph_id: u32) -> bool {
        TrieSnapshot::is_emoji_glyph(self, glyph_id)
    }

    #[inline(always)]
    fn ascii_fast_path_valid(&self) -> bool {
        self.all_printable_ascii_survive
    }
}

/// Implements [`ResolveGlyph`] so `fold::run_pipeline` and `text::reference_layout` can cross-check
/// against a warm [`TrieSnapshot`] (every codepoint/sequence in the input must be patched first).
impl ResolveGlyph for TrieSnapshot {
    fn resolve(&self, cp: u32) -> WorldEntry {
        let e = self.lookup(cp);
        let em = self.metrics.em_height_fu;
        WorldEntry {
            glyph_id: e.glyph_id,
            advance: fu_to_world(e.advance_fu, em),
            height: fu_to_world(e.height_fu, em),
            flags: e.flags,
        }
    }

    fn cluster_table(&self) -> Option<(&[u32], u32, f32)> {
        if self.sequences.is_empty() {
            None
        } else {
            Some((
                &self.sequences,
                self.seq_max,
                fu_to_world(self.bitmap_advance_fu, self.metrics.em_height_fu),
            ))
        }
    }
}

/// Build the per-slot far-LOD backdrop ink table (`Vec<Option<[f32; 4]>>`) for `atlas` and its
/// optional [`SparseEmojiSource`] (host-only, no `wgpu` needed).
///
/// Bitmap emoji slots carry their alpha-weighted mean linear RGB + mean alpha (`cell_ink`);
/// outline, sprite, and blank slots are `None`.
pub fn slot_ink_table(
    atlas: &FontAtlas,
    emoji: Option<&SparseEmojiSource>,
) -> Vec<Option<[f32; 4]>> {
    let n = atlas.slot_count() as usize;
    let mut table = vec![None; n];
    let Some(src) = emoji else {
        return table;
    };
    for (slot, dst) in table.iter_mut().enumerate().skip(1) {
        if let Some(sparse_idx) = atlas.bitmap_cell(slot as Slot) {
            *dst = src.cell_ink(sparse_idx);
        }
    }
    table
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use glyph_font::{EmojiSource, FontChainBuilder};

    use super::*;

    fn test_atlas_and_emoji() -> (FontAtlas, FamilyId, Arc<SparseEmojiSource>) {
        let fonts_dir = crate::repo_assets_dir().join("fonts");
        let emoji = Arc::new(SparseEmojiSource::open_default().expect("open emoji-sheet.bin"));
        let (atlas, fam) = FontChainBuilder::new()
            .fonts_dir(&fonts_dir)
            .primary_family("cousine")
            .os_script_fallback(false)
            .missing_glyph_policy(glyph_font::MissingGlyphPolicy::Blank)
            .emoji_source(Arc::clone(&emoji) as Arc<dyn EmojiSource>)
            .build()
            .expect("build cousine chain");
        (atlas, fam, emoji)
    }

    #[test]
    fn trie_snapshot_prewarms_ascii_distinguishes_unresolved_vs_missing_and_patches_emoji() {
        let (mut atlas, fam, emoji) = test_atlas_and_emoji();
        let mut snap = TrieSnapshot::new(&mut atlas, fam, Face::Regular, Some(emoji.index()));

        // Zero emoji decoded at snapshot creation.
        assert_eq!(emoji.allocated_count(), 0);
        // Live metrics read from Cousine (no hardcoded 1229).
        assert_eq!(snap.metrics.upem, 2048);
        assert_eq!(snap.metrics.advance_fu, 1229);
        assert_eq!(snap.metrics.em_height_fu, 2320);
        assert_eq!(snap.bitmap_advance_fu, 2458);
        assert!(snap.ascii_fast_path_valid());
        // Only 2 UTrie2 blocks allocated initially (block 0 unresolved + block 1 ASCII page).
        assert_eq!(snap.allocated_blocks(), 2);

        // Printable ASCII is pre-warmed and resolved (neither UNRESOLVED nor MISSING).
        for b in 0x20u8..=0x7Eu8 {
            let fast = snap.fast_byte_table[b as usize];
            assert_ne!(fast.glyph_id, AsciiFastEntry::SENTINEL);
            assert_ne!(fast.glyph_id, BLANK_SLOT);
            let slow = snap.lookup(u32::from(b));
            assert_eq!(slow.glyph_id, fast.glyph_id);
            assert_eq!(slow.flags & (FLAG_UNRESOLVED | FLAG_MISSING), 0);
        }
        // Keycap ASCII heads carry seq_lead = true.
        for &b in b"#*0123456789" {
            assert!(snap.fast_byte_table[b as usize].seq_lead);
        }
        assert!(!snap.fast_byte_table[b'A' as usize].seq_lead);

        // Unvisited non-ASCII codepoints return FLAG_UNRESOLVED (distinct from FLAG_MISSING).
        let unvisited = snap.lookup('😀' as u32);
        assert_eq!(unvisited.flags, FLAG_UNRESOLVED);
        let unvisited_missing = snap.lookup(0x10_FF00);
        assert_eq!(unvisited_missing.flags, FLAG_UNRESOLVED);

        // Out-of-range (> 0x10FFFF) returns FLAG_MISSING directly without panicking.
        assert_eq!(snap.lookup(0x11_0000).flags, FLAG_MISSING);

        // Resolving an uncovered codepoint patches FLAG_MISSING (NOT FLAG_UNRESOLVED).
        let miss_res = snap.resolve_and_patch_scalar(&mut atlas, 0x10_FF00);
        assert_eq!(miss_res.glyph_id, BLANK_SLOT);
        assert_eq!(miss_res.flags, FLAG_MISSING);
        assert_eq!(snap.lookup(0x10_FF00).flags, FLAG_MISSING);

        // Resolving single emoji '😀' allocates 1 sparse cell, patches 2-cell advance & bitset.
        let smile_res = snap.resolve_and_patch_scalar(&mut atlas, '😀' as u32);
        assert_ne!(smile_res.glyph_id, BLANK_SLOT);
        assert!(smile_res.is_emoji);
        assert_eq!(smile_res.advance_fu, snap.bitmap_advance_fu);
        assert!(snap.is_emoji_glyph(smile_res.glyph_id));
        assert!(!snap.is_emoji_glyph(snap.lookup('A' as u32).glyph_id));
        assert_eq!(emoji.allocated_count(), 1);

        // Sequence probe for ZWJ family starts Unresolved, then resolves cleanly into FontAtlas.
        let fam_cps = [0x1F468, 0x200D, 0x1F469, 0x200D, 0x1F467];
        assert!(snap.starts_a_sequence(0x1F468));
        let seq_idx = match snap.sequence_lookup_status(&fam_cps) {
            SeqLookup::Unresolved(idx) => idx,
            other => panic!("expected SeqLookup::Unresolved, got {other:?}"),
        };
        assert_eq!(snap.sequence_lookup(&fam_cps), None);

        let seq_res = snap.resolve_and_patch_sequence(&mut atlas, seq_idx);
        assert_ne!(seq_res.glyph_id, BLANK_SLOT);
        assert!(seq_res.is_emoji);
        assert!(snap.is_emoji_glyph(seq_res.glyph_id));
        assert_eq!(snap.sequence_lookup(&fam_cps), Some(seq_res.glyph_id));
        assert_eq!(
            snap.sequence_lookup_status(&fam_cps),
            SeqLookup::Resolved(seq_res.glyph_id)
        );
        assert_eq!(emoji.allocated_count(), 2);

        // slot_ink_table populates mean linear colour for bitmap slots and None for outlines.
        let inks = slot_ink_table(&atlas, Some(&emoji));
        assert!(inks[smile_res.glyph_id as usize].is_some());
        assert!(inks[seq_res.glyph_id as usize].is_some());
        assert!(inks[snap.lookup('A' as u32).glyph_id as usize].is_none());
    }

    #[test]
    fn trie_table_slot_advances_has_no_hardcoded_4431_drift() {
        let trie = crate::default_trie();
        let advs = crate::atlas::slot_advances(&trie);
        let em = trie.metrics.em_height_fu;
        let primary = fu_to_world(trie.metrics.advance_fu as i32, em);
        let bitmap = fu_to_world(trie.bitmap_advance_fu, em);
        assert_eq!(advs.len(), trie.slot_count as usize);
        let mut bitmap_count = 0usize;
        for (s, &adv) in advs.iter().enumerate() {
            if trie.is_emoji_glyph(s as u32) {
                assert_eq!(adv.to_bits(), bitmap.to_bits(), "slot {s}");
                bitmap_count += 1;
            } else {
                assert_eq!(adv.to_bits(), primary.to_bits(), "slot {s}");
            }
        }
        // Every appended slot >= 4431 in assets/atlas/glyphs.bin has an emoji cell (FORMAT.md).
        for s in 4431..trie.slot_count {
            assert!(
                trie.is_emoji_glyph(s),
                "appended emoji slot {s} missing cell"
            );
        }
        assert!(
            bitmap_count > 5000,
            "expected >5000 bitmap slots, got {bitmap_count}"
        );
    }

    #[test]
    fn warm_trie_snapshot_seeds_non_ascii_and_sequences_with_zero_misses() {
        let emoji = Arc::new(SparseEmojiSource::open_default().expect("open emoji-sheet.bin"));
        let fonts_dir = crate::repo_assets_dir().join("fonts");
        let (mut atlas, family) = glyph_font::FontChainBuilder::new()
            .fonts_dir(&fonts_dir)
            .emoji_source(Arc::clone(&emoji) as Arc<dyn glyph_font::EmojiSource>)
            .build()
            .expect("build FontAtlas");

        // First (cold) snapshot resolves a mix of non-ASCII outlines, sprites, CJK wide chars,
        // uncovered codepoints, single emoji, and multi-scalar ZWJ/flag/keycap emoji sequences.
        let mut cold = TrieSnapshot::new(&mut atlas, family, Face::Regular, Some(emoji.index()));
        let scalars: [u32; 7] = [
            'λ' as u32,
            '─' as u32,
            '╭' as u32,
            '漢' as u32,
            '😀' as u32,
            '🚀' as u32,
            0x10_FF00, // uncovered -> FLAG_MISSING
        ];
        for cp in scalars {
            let _ = cold.resolve_and_patch_scalar(&mut atlas, cp);
        }
        let seqs: [&[u32]; 3] = [
            &[0x1F468, 0x200D, 0x1F469, 0x200D, 0x1F467], // 👨‍👩‍👧
            &[0x1F1FA, 0x1F1F8],                          // 🇺🇸
            &[0x31, 0x20E3],                              // 1️⃣ (FE0F-stripped)
        ];
        for seq in seqs {
            let SeqLookup::Unresolved(idx) = cold.sequence_lookup_status(seq) else {
                panic!("expected cold sequence {seq:X?} to start unresolved");
            };
            let _ = cold.resolve_and_patch_sequence(&mut atlas, idx);
        }

        // Second (warm) snapshot built from the same FontAtlas must already contain every
        // resolved scalar and sequence with ZERO unresolved misses and bit-exact entries.
        let warm = TrieSnapshot::new(&mut atlas, family, Face::Regular, Some(emoji.index()));
        for cp in scalars {
            let c_entry = cold.lookup(cp);
            let w_entry = warm.lookup(cp);
            assert_eq!(
                w_entry.flags & FLAG_UNRESOLVED,
                0,
                "warm snapshot left U+{cp:04X} unresolved"
            );
            assert_eq!(
                (
                    w_entry.glyph_id,
                    w_entry.advance_fu,
                    w_entry.height_fu,
                    w_entry.flags,
                ),
                (
                    c_entry.glyph_id,
                    c_entry.advance_fu,
                    c_entry.height_fu,
                    c_entry.flags,
                ),
                "warm vs cold TrieEntry mismatch at U+{cp:04X}"
            );
            assert_eq!(
                warm.is_emoji_glyph(w_entry.glyph_id),
                cold.is_emoji_glyph(c_entry.glyph_id)
            );
        }
        for seq in seqs {
            assert_eq!(
                warm.sequence_lookup_status(seq),
                cold.sequence_lookup_status(seq),
                "warm vs cold sequence mismatch for {seq:X?}"
            );
            assert!(
                matches!(warm.sequence_lookup_status(seq), SeqLookup::Resolved(_)),
                "warm snapshot left sequence {seq:X?} unresolved"
            );
        }
    }
}
