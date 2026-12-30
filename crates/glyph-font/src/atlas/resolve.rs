//! [`FontAtlas`] struct, configuration knobs, zero-alloc lookup caches, and scalar / text /
//! terminal-cell resolution paths.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

#[cfg(feature = "term-cells")]
use term_cells::{attrs, Cell, Screen, CLUSTER_BASE};

use crate::buffer::SlugBuffer;
use crate::constants::BLANK_SLOT;
use crate::emoji::EmojiSource;
use crate::fast_hash::{FxHashMap, FxHashSet};
use crate::sprites::is_sprite_codepoint;
use crate::text_run::{
    cluster_display_width, grapheme_clusters, is_blank_cluster, is_bmp_emoji_presentation,
    is_non_printing_or_zero_width,
};

use super::loader::{Family, FontEntry, VariableFacePool};
use super::slots::SlotTable;
#[cfg(feature = "term-cells")]
use super::types::ResolvedCell;
use super::types::{
    next_routing_epoch, Face, FamilyId, MissingGlyphPolicy, ResolvedTextGlyph, Slot,
    SLOT_MODE_BITMAP, SLOT_MODE_OTHER, SLOT_MODE_SPRITE, SPRITE_LUT_BASE, SPRITE_LUT_LEN,
};

/// Fast per-(family, face) scalar, ASCII, sprite, and cluster routing caches.
pub(super) struct LookupCaches {
    /// `(family_idx, face_bits, codepoint) -> Slot` fast cache (including `BLANK_SLOT` misses).
    pub(super) lookup_cache: FxHashMap<(usize, u8, u32), Slot>,
    /// Direct-indexed ASCII LUT per `(family_idx * 4 + face_idx)` (`u32::MAX` = uncached).
    pub(super) ascii_cache: Vec<[Slot; 128]>,
    /// Direct-indexed box-drawing & block-elements sprite LUT (`U+2500..=U+259F`) per `family_idx`
    /// (`u32::MAX` = uncached). Sprites ignore `Face`, so one 160-entry LUT serves all 4 faces.
    pub(super) sprite_lut: Vec<[Slot; SPRITE_LUT_LEN]>,
    /// Flat per-`(family_idx * 4 + face_idx)` cluster cache (`cluster_text -> Slot`); avoids an
    /// outer hash lookup and enables zero-allocation `&str` lookups on cache hits.
    pub(super) cluster_cache: Vec<FxHashMap<String, Slot>>,
}

impl LookupCaches {
    pub(super) fn new(family_count: usize) -> Self {
        let face_slots = family_count.saturating_mul(4);
        Self {
            lookup_cache: FxHashMap::default(),
            ascii_cache: vec![[u32::MAX; 128]; face_slots],
            sprite_lut: vec![[u32::MAX; SPRITE_LUT_LEN]; family_count],
            cluster_cache: (0..face_slots).map(|_| FxHashMap::default()).collect(),
        }
    }

    pub(super) fn push_family(&mut self) {
        for _ in 0..4 {
            self.ascii_cache.push([u32::MAX; 128]);
            self.cluster_cache.push(FxHashMap::default());
        }
        self.sprite_lut.push([u32::MAX; SPRITE_LUT_LEN]);
    }

    pub(super) fn invalidate(&mut self) {
        self.lookup_cache.clear();
        for table in &mut self.ascii_cache {
            table.fill(u32::MAX);
        }
        for table in &mut self.sprite_lut {
            table.fill(u32::MAX);
        }
        for map in &mut self.cluster_cache {
            map.clear();
        }
    }

    /// Evict only cached unresolved/blank entries whose codepoint is now covered by a newly
    /// appended fallback font, keeping every already-resolved glyph and still-uncovered miss
    /// intact (preserving warm `TrieSnapshot` scalar/cluster seeding).
    pub(super) fn invalidate_newly_covered_misses(
        &mut self,
        covers_codepoint: impl Fn(u32) -> bool,
        is_miss_slot: impl Fn(u32, Slot) -> bool,
    ) {
        self.lookup_cache
            .retain(|&(_, _, cp), &mut slot| !(is_miss_slot(cp, slot) && covers_codepoint(cp)));
        for table in &mut self.ascii_cache {
            for (cp, entry) in table.iter_mut().enumerate() {
                let codepoint = cp as u32;
                if *entry != u32::MAX
                    && is_miss_slot(codepoint, *entry)
                    && covers_codepoint(codepoint)
                {
                    *entry = u32::MAX;
                }
            }
        }
        for map in &mut self.cluster_cache {
            map.retain(|cluster, &mut slot| {
                let covers_any = cluster
                    .chars()
                    .any(|scalar| covers_codepoint(scalar as u32));
                let first_codepoint = cluster.chars().next().map_or(0, u32::from);
                !(is_miss_slot(first_codepoint, slot) && covers_any)
            });
        }
    }

    /// Look up an already-cached scalar slot without encoding or mutating.
    #[inline]
    pub(super) fn get_scalar(&self, fam_idx: usize, face_bits: u8, codepoint: u32) -> Option<Slot> {
        if codepoint < 128 {
            let table_idx = fam_idx
                .saturating_mul(4)
                .saturating_add(usize::from(face_bits));
            let cached = self.ascii_cache.get(table_idx)?[codepoint as usize];
            return (cached != u32::MAX).then_some(cached);
        }
        if (SPRITE_LUT_BASE..SPRITE_LUT_BASE + SPRITE_LUT_LEN as u32).contains(&codepoint) {
            if let Some(table) = self.sprite_lut.get(fam_idx) {
                let cached = table[(codepoint - SPRITE_LUT_BASE) as usize];
                if cached != u32::MAX {
                    return Some(cached);
                }
            }
        }
        self.lookup_cache
            .get(&(fam_idx, face_bits, codepoint))
            .copied()
    }

    /// Look up a cached scalar slot on the non-frozen path, falling through to `lookup_cache`
    /// even when `fam_idx` has no `ascii_cache` table or its ASCII entry is unset.
    #[inline]
    pub(super) fn get_scalar_or_map(
        &self,
        fam_idx: usize,
        face_bits: u8,
        codepoint: u32,
    ) -> Option<Slot> {
        if codepoint < 128 {
            let table_idx = fam_idx
                .saturating_mul(4)
                .saturating_add(usize::from(face_bits));
            if let Some(table) = self.ascii_cache.get(table_idx) {
                let cached = table[codepoint as usize];
                if cached != u32::MAX {
                    return Some(cached);
                }
            }
        } else if (SPRITE_LUT_BASE..SPRITE_LUT_BASE + SPRITE_LUT_LEN as u32).contains(&codepoint) {
            if let Some(table) = self.sprite_lut.get(fam_idx) {
                let cached = table[(codepoint - SPRITE_LUT_BASE) as usize];
                if cached != u32::MAX {
                    return Some(cached);
                }
            }
        }
        self.lookup_cache
            .get(&(fam_idx, face_bits, codepoint))
            .copied()
    }

    #[inline]
    pub(super) fn insert_scalar(
        &mut self,
        fam_idx: usize,
        face_bits: u8,
        codepoint: u32,
        slot: Slot,
    ) {
        self.lookup_cache
            .insert((fam_idx, face_bits, codepoint), slot);
        if codepoint < 128 {
            let table_idx = fam_idx
                .saturating_mul(4)
                .saturating_add(usize::from(face_bits));
            if let Some(table) = self.ascii_cache.get_mut(table_idx) {
                table[codepoint as usize] = slot;
            }
        } else if (SPRITE_LUT_BASE..SPRITE_LUT_BASE + SPRITE_LUT_LEN as u32).contains(&codepoint) {
            if let Some(table) = self.sprite_lut.get_mut(fam_idx) {
                table[(codepoint - SPRITE_LUT_BASE) as usize] = slot;
            }
        }
    }
}

/// Runtime font chain and growable Slug atlas.
pub struct FontAtlas {
    pub(super) fonts: Vec<FontEntry>,
    /// Append-only pool of lazily instantiated variable-axis font faces sharing `Arc<[u8]>` and
    /// `Arc<CmapCache>` with their base font (indexed from `VARIABLE_FACE_INDEX_BASE`).
    pub(super) variable_faces: VariableFacePool,
    pub(super) families: Vec<Family>,
    /// Ordered shared fallback font indices (bundled fallbacks + dynamically discovered OS
    /// script fallbacks), inherited automatically by every family including those added via
    /// [`Self::register_family`].
    pub(super) shared_fallbacks: Vec<usize>,
    pub(super) buffer: SlugBuffer,
    /// Optional colour-emoji bitmap sheet index / callback.
    pub(super) emoji_source: Option<Arc<dyn EmojiSource>>,
    /// When `true`, probe the host OS once on miss for an outline font covering a printable
    /// codepoint and append any found font to every family's fallback route.
    pub(super) os_script_fallback: bool,
    /// Codepoints already probed via OS script fallback (including misses so uncovered chars
    /// never re-spawn a subprocess).
    pub(super) os_fallback_probed: FxHashSet<u32>,
    /// `(path, face_index)` keys of fonts already loaded into `self.fonts` to avoid duplicate loads.
    pub(super) os_fallback_loaded_keys: HashSet<(PathBuf, u32)>,
    /// Policy for genuinely uncovered printable codepoints.
    pub(super) missing_glyph_policy: MissingGlyphPolicy,
    pub(super) caches: LookupCaches,
    pub(super) slots: SlotTable,
    /// No slot at or above this is handed out any more ([`Self::freeze`]).
    pub(super) frozen_from: Option<Slot>,
    /// Monotonic token incremented on every atlas construction and routing configuration change.
    pub(super) routing_epoch: u64,
}

impl FontAtlas {
    /// Attach a colour-emoji bitmap source (builder style).
    pub fn with_emoji_source(mut self, source: impl EmojiSource + 'static) -> Self {
        self.set_emoji_source(Some(Arc::new(source)));
        self
    }

    /// Attach a shared colour-emoji bitmap source (builder style; accepts `Arc<T>` via coercion).
    pub fn with_shared_emoji_source(mut self, source: Arc<dyn EmojiSource>) -> Self {
        self.set_emoji_source(Some(source));
        self
    }

    /// Enable or disable zero-boot on-miss OS script fallback discovery (builder style).
    pub fn with_os_script_fallback(mut self, enabled: bool) -> Self {
        self.set_os_script_fallback(enabled);
        self
    }

    /// Enable or disable zero-boot on-miss OS script fallback discovery.
    ///
    /// Invalidates lookup caches and advances [`Self::routing_epoch`] when the flag changes.
    pub fn set_os_script_fallback(&mut self, enabled: bool) {
        if self.os_script_fallback != enabled {
            self.os_script_fallback = enabled;
            self.invalidate_routing_caches();
        }
    }

    /// Whether on-miss OS script fallback discovery is enabled.
    #[inline]
    pub const fn os_script_fallback(&self) -> bool {
        self.os_script_fallback
    }

    /// Number of unique codepoints probed through the OS script fallback so far.
    #[inline]
    pub fn os_fallback_probe_count(&self) -> usize {
        self.os_fallback_probed.len()
    }

    /// Set the missing-glyph policy for genuinely uncovered printable codepoints (builder style).
    pub fn with_missing_glyph_policy(mut self, policy: MissingGlyphPolicy) -> Self {
        self.set_missing_glyph_policy(policy);
        self
    }

    /// Set the missing-glyph policy for genuinely uncovered printable codepoints.
    ///
    /// Invalidates lookup caches and advances [`Self::routing_epoch`] when the policy changes.
    pub fn set_missing_glyph_policy(&mut self, policy: MissingGlyphPolicy) {
        if self.missing_glyph_policy != policy {
            self.missing_glyph_policy = policy;
            self.invalidate_routing_caches();
        }
    }

    /// Active missing-glyph policy.
    #[inline]
    pub const fn missing_glyph_policy(&self) -> MissingGlyphPolicy {
        self.missing_glyph_policy
    }

    /// Whether a colour-emoji source is currently attached.
    #[inline]
    pub fn has_emoji_source(&self) -> bool {
        self.emoji_source.is_some()
    }

    /// Hint the attached [`EmojiSource`] to pre-decode unseen emoji cells for `keys` (for
    /// example in parallel via Rayon in `SparseEmojiSource`) before serial layout miss patching.
    pub fn predecode_emoji_keys(&self, keys: &[&str]) {
        if !keys.is_empty() {
            if let Some(ref source) = self.emoji_source {
                source.predecode_keys(keys);
            }
        }
    }

    /// Return `true` iff [`Self::glyph_u32`] for `codepoint` unconditionally prefers the attached
    /// [`EmojiSource`] ahead of outline fonts (matching the exact sprite and
    /// `cp >= 0x1F000 || is_bmp_emoji_presentation(cp)` precedence without allocating slots or
    /// speculating across lazy OS fallback discovery).
    pub fn would_route_scalar_to_emoji(&self, _family: FamilyId, codepoint: u32) -> bool {
        self.emoji_source.is_some()
            && !is_sprite_codepoint(codepoint)
            && (codepoint >= 0x1F000 || is_bmp_emoji_presentation(codepoint))
    }

    /// Replace or clear the attached colour-emoji bitmap source.
    ///
    /// Clears the per-codepoint/cluster routing caches so subsequent lookups reflect the new
    /// source; already-allocated slots stay valid.
    pub fn set_emoji_source(&mut self, source: Option<Arc<dyn EmojiSource>>) {
        self.emoji_source = source;
        self.invalidate_routing_caches();
    }

    pub(super) fn invalidate_routing_caches(&mut self) {
        self.caches.invalidate();
        self.routing_epoch = next_routing_epoch();
    }

    /// Registered family string identifiers in `FamilyId` order.
    pub fn family_ids(&self) -> Vec<&str> {
        self.families
            .iter()
            .filter_map(|f| f.id.as_deref())
            .collect()
    }

    /// Monotonic routing token unique to this atlas instance and its current emoji source.
    ///
    /// Already-allocated glyph slots are append-only and stable for a given `(FamilyId, Face)`
    /// while `routing_epoch` is unchanged; external text-shaping caches validate against this
    /// token to invalidate automatically across font reloads and emoji-source swaps.
    #[inline]
    pub const fn routing_epoch(&self) -> u64 {
        self.routing_epoch
    }

    /// Look up a family handle by its string id (e.g. `"cousine"`, `"monaspace-neon"`, `"monaspace-argon"`).
    pub fn family_id(&self, id: &str) -> Option<FamilyId> {
        self.families
            .iter()
            .position(|f| f.id.as_deref() == Some(id))
            .map(FamilyId)
    }

    /// Number of registered font families.
    #[inline]
    pub fn family_count(&self) -> usize {
        self.families.len()
    }

    /// The default family handle (`FamilyId(0)`).
    #[inline]
    pub const fn default_family(&self) -> FamilyId {
        FamilyId(0)
    }

    /// Number of registered fonts (listed fonts plus their faces, loaded or deferred).
    #[inline]
    pub fn font_count(&self) -> usize {
        self.fonts.len()
    }

    /// Number of font entries whose bytes have actually been read and parsed so far.
    pub fn loaded_font_count(&self) -> usize {
        self.fonts
            .iter()
            .filter(|f| f.loaded.get().is_some_and(Option::is_some))
            .count()
    }

    /// Single entry point for a terminal cell renderer (replaces `native/src/wall/cell.rs::resolve_cell_glyph`).
    ///
    /// Given `family`, `screen`, and `cell`:
    /// - Trailing halves of wide characters (`cell.width == 0`) return `(BLANK_SLOT, 0)`.
    /// - Empty cells (`content == 0`) and ASCII spaces (`0x20`) return `(BLANK_SLOT, span_cols)`
    ///   so the shader skips the glyph-map texture load while still drawing style lines.
    /// - Extracts bold/italic [`Face`] from `screen.cell_style(cell).attrs` (`term_cells::attrs::face`).
    /// - Resolves scalars through [`Self::glyph_u32`] and clusters (`>= CLUSTER_BASE`) through
    ///   [`Self::cluster`], covering sprites, outline glyphs, composites, and colour emoji.
    #[cfg(feature = "term-cells")]
    pub fn resolve_cell(&mut self, family: FamilyId, screen: &Screen, cell: &Cell) -> ResolvedCell {
        let span_cols = cell.width.min(2);
        if span_cols == 0 || cell.content == 0 || cell.content == 0x20 {
            return ResolvedCell {
                slot: BLANK_SLOT,
                span_cols,
            };
        }

        let face = Face::from_bits(attrs::face(screen.cell_style(cell).attrs));
        let slot = if cell.content < CLUSTER_BASE {
            self.glyph_u32(family, face, cell.content)
        } else {
            let idx = (cell.content - CLUSTER_BASE) as usize;
            let text = screen.clusters.get(idx).map(String::as_str).unwrap_or("");
            if text.is_empty() || text == " " {
                BLANK_SLOT
            } else {
                // Fast-path cache probe without allocating a String on hit.
                let fam_idx = family.0;
                if fam_idx < self.families.len() {
                    self.cluster(family, face, text)
                } else {
                    BLANK_SLOT
                }
            }
        };

        ResolvedCell { slot, span_cols }
    }

    /// Shape a UTF-8 string into grapheme-cluster-aware [`ResolvedTextGlyph`] runs.
    ///
    /// Uses the same grapheme segmentation, ZWJ / VS16 / VS15 / skin-tone / flag / keycap /
    /// combining-mark / East Asian Wide width rules as terminals (and [`crate::text_display_cols`])
    /// so UI labels, titles, and docks render emoji, CJK, and clusters identically to terminals.
    pub fn resolve_text(
        &mut self,
        family: FamilyId,
        face: Face,
        text: &str,
    ) -> Vec<ResolvedTextGlyph> {
        let mut out = Vec::with_capacity(text.len().min(64));
        let _ = self.resolve_text_into(family, face, text, &mut out);
        out
    }

    /// Like [`Self::resolve_text`], appending into `out` and returning the total display columns
    /// consumed by `text`.
    pub fn resolve_text_into(
        &mut self,
        family: FamilyId,
        face: Face,
        text: &str,
        out: &mut Vec<ResolvedTextGlyph>,
    ) -> u32 {
        let mut col_offset = 0u32;
        if family.0 >= self.families.len() || text.is_empty() {
            return 0;
        }
        if text.is_ascii() {
            let table_idx = family.0 * 4 + (face as usize);
            let bytes = text.as_bytes();
            out.reserve(bytes.len());
            // A slot at or above this is not taken from the table: `u32::MAX` there means
            // never asked for, and a freeze withdraws the slots from its mark up. Both go the
            // long way round, through `glyph_u32`.
            let first_withheld = self.frozen_from.unwrap_or(u32::MAX);
            let mut i = 0usize;
            while i < bytes.len() {
                let table = &self.caches.ascii_cache[table_idx];
                let modes = &self.slots.modes;
                let mut miss_byte = None;
                while i < bytes.len() {
                    let b = bytes[i];
                    i += 1;
                    if b > 0x20 && b < 0x7F {
                        let slot = table[usize::from(b)];
                        if slot >= first_withheld {
                            miss_byte = Some(b);
                            break;
                        }
                        if slot != BLANK_SLOT {
                            let mode = modes.get(slot as usize).copied().unwrap_or(SLOT_MODE_OTHER);
                            out.push(ResolvedTextGlyph {
                                slot,
                                col_offset,
                                span_cols: 1,
                                is_bitmap: mode == SLOT_MODE_BITMAP,
                                is_sprite: mode == SLOT_MODE_SPRITE,
                            });
                        }
                        col_offset = col_offset.saturating_add(1);
                    } else if b == 0x20 {
                        col_offset = col_offset.saturating_add(1);
                    }
                }
                if let Some(b) = miss_byte {
                    let slot = self.glyph_u32(family, face, u32::from(b));
                    if slot != BLANK_SLOT {
                        let mode = self
                            .slots
                            .modes
                            .get(slot as usize)
                            .copied()
                            .unwrap_or(SLOT_MODE_OTHER);
                        out.push(ResolvedTextGlyph {
                            slot,
                            col_offset,
                            span_cols: 1,
                            is_bitmap: mode == SLOT_MODE_BITMAP,
                            is_sprite: mode == SLOT_MODE_SPRITE,
                        });
                    }
                    col_offset = col_offset.saturating_add(1);
                }
            }
            return col_offset;
        }
        for cluster in grapheme_clusters(text) {
            let span_cols = cluster_display_width(cluster);
            if span_cols > 0 && !is_blank_cluster(cluster) {
                let slot = self.cluster(family, face, cluster);
                if slot != BLANK_SLOT {
                    out.push(ResolvedTextGlyph {
                        slot,
                        col_offset,
                        span_cols,
                        is_bitmap: self.is_bitmap_slot(slot),
                        is_sprite: self.is_sprite_slot(slot),
                    });
                }
            }
            col_offset = col_offset.saturating_add(u32::from(span_cols));
        }
        col_offset
    }

    /// Look up (and encode on first use) the atlas [`Slot`] for `(family, face, codepoint)`.
    ///
    /// Precedence (matching `FontChain.js` and the baked atlas's BMP text-vs-emoji split):
    /// 1. **Cell sprites** (`is_sprite_codepoint`) route to a per-family mode-3 sprite slot
    ///    BEFORE any font or emoji source (ignoring `face`).
    /// 2. **Astral emoji planes (`cp >= 0x1F000`)** prefer colour emoji when an [`EmojiSource`]
    ///    is attached and has a cell (mode-1 bitmap slot `[0, 0, 1, cell]`), falling back to
    ///    outline fonts if the sheet has no cell.
    /// 3. **BMP codepoints (`cp < 0x1F000`)** prefer outline fonts first (so digits, `#`, `*`,
    ///    `©`, `®`, `❤`, `✓`, `★`, `☃` draw as crisp monochrome outlines in the terminal's fg
    ///    colour), routing to a mode-1 colour-emoji bitmap slot only when no outline font in
    ///    `family`'s route covers `cp`.
    /// 4. Returns [`BLANK_SLOT`] (`0`) when nothing covers `cp`.
    pub fn glyph(&mut self, family: FamilyId, face: Face, codepoint: char) -> Slot {
        self.glyph_u32(family, face, codepoint as u32)
    }

    /// Whether `slot` may still be handed out: no freeze has withdrawn it ([`Self::freeze`]).
    #[inline]
    pub(super) fn handed_out(&self, slot: Slot) -> bool {
        self.frozen_from.is_none_or(|from| slot < from)
    }

    /// Same as [`Self::glyph`], taking a Unicode scalar value as `u32`.
    pub fn glyph_u32(&mut self, family: FamilyId, face: Face, codepoint: u32) -> Slot {
        let fam_idx = family.0;
        let face_bits = face as u8;
        if self.frozen_from.is_some() {
            // Frozen: what was asked for before, or nothing.
            return self
                .caches
                .get_scalar(fam_idx, face_bits, codepoint)
                .filter(|&slot| self.handed_out(slot))
                .unwrap_or(BLANK_SLOT);
        }
        if let Some(slot) = self.caches.get_scalar_or_map(fam_idx, face_bits, codepoint) {
            return slot;
        }

        let slot = if is_sprite_codepoint(codepoint) {
            self.ensure_sprite(fam_idx, codepoint)
        } else {
            let prefer_color = self.emoji_source.is_some()
                && (codepoint >= 0x1F000 || is_bmp_emoji_presentation(codepoint));
            let mut resolved = BLANK_SLOT;
            if prefer_color {
                if let Some(cell) = self.emoji_cell_for_cp(codepoint) {
                    resolved = self.ensure_bitmap_slot(cell);
                }
            }
            if resolved == BLANK_SLOT {
                if let Some((font_idx, gid)) = self.resolve_font_glyph(fam_idx, face, codepoint) {
                    resolved = self.ensure_font_glyph(font_idx, gid);
                }
            }
            if resolved == BLANK_SLOT && !prefer_color {
                if let Some(cell) = self.emoji_cell_for_cp(codepoint) {
                    resolved = self.ensure_bitmap_slot(cell);
                }
            }
            if resolved == BLANK_SLOT {
                if let Some(new_font_idx) = self.try_discover_os_fallback(codepoint) {
                    if let Some(gid) = self
                        .ensure_font(new_font_idx)
                        .and_then(|f| f.glyph_id(codepoint))
                    {
                        resolved = self.ensure_font_glyph(new_font_idx, gid);
                    }
                }
            }
            if resolved == BLANK_SLOT
                && self.missing_glyph_policy == MissingGlyphPolicy::ReplacementChar
                && codepoint != 0xFFFD
                && !is_non_printing_or_zero_width(codepoint)
            {
                resolved = self.ensure_replacement_slot(fam_idx, face);
            }
            resolved
        };
        self.caches
            .insert_scalar(fam_idx, face_bits, codepoint, slot);
        slot
    }

    pub(super) fn glyph_outline_or_sprite(
        &mut self,
        fam_idx: usize,
        face: Face,
        codepoint: u32,
    ) -> Slot {
        if is_sprite_codepoint(codepoint) {
            return self.ensure_sprite(fam_idx, codepoint);
        }
        if let Some((font_idx, gid)) = self.resolve_font_glyph(fam_idx, face, codepoint) {
            return self.ensure_font_glyph(font_idx, gid);
        }
        if let Some(new_font_idx) = self.try_discover_os_fallback(codepoint) {
            if let Some(gid) = self
                .ensure_font(new_font_idx)
                .and_then(|f| f.glyph_id(codepoint))
            {
                return self.ensure_font_glyph(new_font_idx, gid);
            }
        }
        if self.missing_glyph_policy == MissingGlyphPolicy::ReplacementChar
            && codepoint != 0xFFFD
            && !is_non_printing_or_zero_width(codepoint)
        {
            return self.ensure_replacement_slot(fam_idx, face);
        }
        BLANK_SLOT
    }

    fn ensure_replacement_slot(&mut self, fam_idx: usize, face: Face) -> Slot {
        if let Some((font_idx, gid)) = self
            .resolve_font_glyph(fam_idx, face, 0xFFFD)
            .or_else(|| self.resolve_font_glyph(fam_idx, Face::Regular, 0xFFFD))
        {
            self.ensure_font_glyph(font_idx, gid)
        } else {
            BLANK_SLOT
        }
    }

    fn emoji_cell_for_cp(&self, codepoint: u32) -> Option<u32> {
        let source = self.emoji_source.as_ref()?;
        let ch = char::from_u32(codepoint)?;
        let mut buf = [0u8; 4];
        source.cell_for(ch.encode_utf8(&mut buf))
    }

    /// Whether the attached colour-emoji source has a cell for `cluster_text`.
    #[inline]
    pub fn has_emoji_cluster(&self, cluster_text: &str) -> bool {
        self.emoji_cell_for_str(cluster_text).is_some()
    }

    /// Look up the emoji-sheet cell index for `cluster_text` without allocating an atlas slot.
    #[inline]
    pub fn emoji_cell_for_cluster(&self, cluster_text: &str) -> Option<u32> {
        self.emoji_cell_for_str(cluster_text)
    }

    /// Resolve `cluster_text` to a `GLYPH_MODE_BITMAP` colour-emoji [`Slot`], respecting
    /// [`Self::freeze`] semantics. Returns `None` if no emoji source covers `cluster_text` or
    /// the atlas is frozen and the cell was not already allocated.
    pub fn resolve_emoji_cluster(&mut self, cluster_text: &str) -> Option<Slot> {
        let cell = self.emoji_cell_for_str(cluster_text)?;
        if self.frozen_from.is_some() {
            return self
                .slots
                .bitmap_by_cell
                .get(&cell)
                .copied()
                .filter(|&slot| self.handed_out(slot));
        }
        Some(self.ensure_bitmap_slot(cell))
    }

    /// Resolve the styled face font index (`Bold`, `Italic`, `BoldItalic`) for `upright_font_index`,
    /// or `None` if out of range or no face font is registered for `face`.
    #[inline]
    pub fn face_font_index(&self, upright_font_index: usize, face: Face) -> Option<usize> {
        if upright_font_index >= self.fonts.len() {
            return None;
        }
        self.face_font(upright_font_index, face)
    }

    pub(super) fn emoji_cell_for_str(&self, text: &str) -> Option<u32> {
        self.emoji_source.as_ref()?.cell_for(text)
    }

    pub(super) fn route_upright(&self, fam_idx: usize, codepoint: u32) -> Option<usize> {
        let family = self.families.get(fam_idx)?;
        family.route.iter().copied().find(|&fi| {
            self.ensure_font(fi)
                .and_then(|f| f.glyph_id(codepoint))
                .is_some()
        })
    }

    /// Resolve `(family, face, codepoint)` to `(font_index, gid)` without encoding or allocating.
    fn resolve_font_glyph(
        &self,
        fam_idx: usize,
        face: Face,
        codepoint: u32,
    ) -> Option<(usize, u16)> {
        let upright_idx = self.route_upright(fam_idx, codepoint)?;
        let upright_gid = self.ensure_font(upright_idx)?.glyph_id(codepoint)?;

        if face != Face::Regular {
            if let Some(face_idx) = self.face_font(upright_idx, face) {
                if let Some(face_gid) = self
                    .ensure_font(face_idx)
                    .and_then(|f| f.glyph_id(codepoint))
                {
                    return Some((face_idx, face_gid));
                }
            }
        }
        Some((upright_idx, upright_gid))
    }

    pub(super) fn face_font(&self, upright_idx: usize, face: Face) -> Option<usize> {
        let faces = self.fonts[upright_idx].faces;
        if let Some(idx) = faces[face.as_index()] {
            return Some(idx);
        }
        if face == Face::BoldItalic {
            return faces[Face::Italic.as_index()].or(faces[Face::Bold.as_index()]);
        }
        None
    }
}
