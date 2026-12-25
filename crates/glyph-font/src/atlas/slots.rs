//! Slot allocation, Slug curve/bitmap/sprite materialization, GPU texture backing accessors,
//! freeze semantics, and provenance introspection for [`FontAtlas`].

use std::sync::Arc;

use skrifa::{FontRef, GlyphId, MetadataProvider};

use crate::buffer::{DirtyUpdate, TextureBacking};
use crate::constants::{BLANK_SLOT, GLYPH_MODE_BITMAP, GLYPH_MODE_OUTLINE, GLYPH_MODE_SPRITE};
use crate::encode::{encode_glyph, CompositePart, PackedCurve};
use crate::fast_hash::FxHashMap;
use crate::sprites::encode_sprite;

use super::resolve::FontAtlas;
use super::types::{
    Face, FamilyId, Slot, SlotInfo, SlotKind, SLOT_MODE_BITMAP, SLOT_MODE_OTHER, SLOT_MODE_SPRITE,
    SPRITE_LUT_BASE, SPRITE_LUT_LEN,
};

/// Dense slot numbering, advances, kind tags, deduplication maps, and provenance tables.
pub(super) struct SlotTable {
    pub(super) next_slot: Slot,
    /// `(font_index, gid) -> Slot` for font-backed outline slots.
    pub(super) slot_by_glyph: FxHashMap<(usize, u16), Slot>,
    /// `(family_idx, codepoint) -> Slot` for generated cell sprite slots (mode 3).
    pub(super) sprite_by_key: FxHashMap<(usize, u32), Slot>,
    /// `emoji_cell -> Slot` deduplication for colour-emoji bitmap slots (mode 1).
    pub(super) bitmap_by_cell: FxHashMap<u32, Slot>,
    /// `parts -> Slot` deduplication for composite clusters.
    pub(super) composite_by_parts: FxHashMap<Vec<CompositePart>, Slot>,
    /// Per-slot advance in em units (`advance_fu / em_height`), indexed by [`Slot`].
    /// Slot 0 (`BLANK_SLOT`) is `0.0`.
    pub(super) advances: Vec<f32>,
    /// Dense per-slot kind tag (`SLOT_MODE_OTHER / BITMAP / SPRITE`), indexed by [`Slot`].
    pub(super) modes: Vec<u8>,
    /// Per-slot provenance tables.
    pub(super) slot_sources: FxHashMap<Slot, (usize, u16)>,
    pub(super) sprite_sources: FxHashMap<Slot, (usize, u32)>,
    pub(super) bitmap_sources: FxHashMap<Slot, u32>,
    pub(super) composite_sources: FxHashMap<Slot, Vec<CompositePart>>,
}

impl SlotTable {
    pub(super) fn new() -> Self {
        Self {
            next_slot: 1,
            slot_by_glyph: FxHashMap::default(),
            sprite_by_key: FxHashMap::default(),
            bitmap_by_cell: FxHashMap::default(),
            composite_by_parts: FxHashMap::default(),
            advances: vec![0.0],
            modes: vec![SLOT_MODE_OTHER],
            slot_sources: FxHashMap::default(),
            sprite_sources: FxHashMap::default(),
            bitmap_sources: FxHashMap::default(),
            composite_sources: FxHashMap::default(),
        }
    }

    pub(super) fn allocate(&mut self) -> Slot {
        let slot = self.next_slot;
        self.next_slot += 1;
        if self.advances.len() <= slot as usize {
            self.advances.resize(slot as usize + 1, 0.0);
        }
        if self.modes.len() <= slot as usize {
            self.modes.resize(slot as usize + 1, SLOT_MODE_OTHER);
        }
        slot
    }

    pub(super) fn set_advance(&mut self, slot: Slot, advance_em: f32) {
        if slot == BLANK_SLOT {
            return;
        }
        if self.advances.len() <= slot as usize {
            self.advances.resize(slot as usize + 1, 0.0);
        }
        self.advances[slot as usize] = advance_em;
    }
}

impl FontAtlas {
    pub(super) fn ensure_bitmap_slot(&mut self, cell: u32) -> Slot {
        if let Some(&slot) = self.slots.bitmap_by_cell.get(&cell) {
            return slot;
        }
        let slot = self.allocate_slot();
        // Bitmap emoji advance is 2× the primary monospace cell advance in em units,
        // matching `slot_advances` and `TrieSnapshot::bitmap_advance_fu`.
        let fm = self.family_metrics(self.default_family());
        let em = fm.extents.em_height();
        let bitmap_adv = if em > 0.0 {
            ((2 * fm.advance_fu) as f64 / em) as f32
        } else {
            2.0 * fm.aspect
        };
        self.set_slot_advance(slot, bitmap_adv);
        // Exact layout of assets/atlas/glyphmap.bin: [curveStart=0, curveCount=0, mode=1, emojiCell].
        self.buffer
            .write_map_entry(slot, [0, 0, GLYPH_MODE_BITMAP, cell]);
        self.slots.bitmap_by_cell.insert(cell, slot);
        self.slots.bitmap_sources.insert(slot, cell);
        self.slots.modes[slot as usize] = SLOT_MODE_BITMAP;
        slot
    }

    pub(super) fn ensure_sprite(&mut self, fam_idx: usize, codepoint: u32) -> Slot {
        if let Some(&slot) = self.slots.sprite_by_key.get(&(fam_idx, codepoint)) {
            return slot;
        }
        let metrics = self.sprite_metrics(FamilyId(fam_idx));
        let Some((curves, alpha)) = encode_sprite(codepoint, metrics) else {
            return BLANK_SLOT;
        };
        let slot = self.allocate_slot();
        // Sprites are generated in their family's unit cell normalized by `metrics.aspect`,
        // so `advance_em = metrics.aspect` makes `quad_w = advance * glyph_h` match one cell
        // in both repos and UiText (terminals snap to `span_cols * cell_w`).
        self.set_slot_advance(slot, metrics.aspect as f32);
        self.buffer
            .write_outline_slot(slot, &curves, GLYPH_MODE_SPRITE, alpha as u32);
        self.slots.sprite_by_key.insert((fam_idx, codepoint), slot);
        self.slots.sprite_sources.insert(slot, (fam_idx, codepoint));
        self.slots.modes[slot as usize] = SLOT_MODE_SPRITE;
        slot
    }

    pub(super) fn ensure_font_glyph(&mut self, font_idx: usize, gid: u16) -> Slot {
        if let Some(&slot) = self.slots.slot_by_glyph.get(&(font_idx, gid)) {
            return slot;
        }
        let slot = self.allocate_slot();
        let font = self
            .ensure_font(font_idx)
            .expect("resolved font index must be loaded");
        let face = font
            .parse_face()
            .expect("already-validated font bytes must re-parse");
        let encoded = encode_glyph(
            &face,
            font.location(),
            GlyphId::new(u32::from(gid)),
            font.extents,
        );
        let em = font.extents.em_height();
        let adv = if encoded.advance_fu > 0 && em > 0.0 {
            (encoded.advance_fu as f64 / em) as f32
        } else {
            0.0
        };
        self.set_slot_advance(slot, adv);
        self.buffer
            .write_outline_slot(slot, &encoded.curves, GLYPH_MODE_OUTLINE, 0);
        self.slots.slot_by_glyph.insert((font_idx, gid), slot);
        self.slots.slot_sources.insert(slot, (font_idx, gid));
        slot
    }

    // ── Extensibility for external glyph sources ────────────────────────────

    /// Allocate the next unused [`Slot`] id (`>= 1`).
    pub fn allocate_slot(&mut self) -> Slot {
        self.slots.allocate()
    }

    /// Record the em-space advance (`advance_fu / em_height`) for `slot`.
    pub fn set_slot_advance(&mut self, slot: Slot, advance_em: f32) {
        self.slots.set_advance(slot, advance_em);
    }

    /// Em-space horizontal advance (`advance_fu / em_height`) recorded for `slot` (`0.0` for
    /// [`BLANK_SLOT`] or out-of-range slots).
    #[inline]
    pub fn slot_advance_em(&self, slot: Slot) -> f32 {
        self.slots
            .advances
            .get(slot as usize)
            .copied()
            .unwrap_or(0.0)
    }

    /// Slice of all per-slot em-space advances indexed by [`Slot`].
    #[inline]
    pub fn slot_advances(&self) -> &[f32] {
        &self.slots.advances
    }

    /// Write packed curves and a glyph-map entry `[curve_start, curves.len(), mode, arg]` for a
    /// slot previously obtained from [`Self::allocate_slot`].
    pub fn insert_outline_slot(&mut self, slot: Slot, curves: &[PackedCurve], mode: u32, arg: u32) {
        self.buffer.write_outline_slot(slot, curves, mode, arg);
    }

    /// Write a map-only entry `[curve_start, curve_count, mode, arg]` for a slot previously
    /// obtained from [`Self::allocate_slot`].
    pub fn insert_map_entry(&mut self, slot: Slot, entry: [u32; 4]) {
        self.buffer.write_map_entry(slot, entry);
    }

    // ── GPU texture backing & dirty ranges ──────────────────────────────────

    /// Backing RGBA32Uint array and dimensions for the Slug `curves` texture.
    pub fn curve_texture(&self) -> TextureBacking<'_> {
        self.buffer.curve_texture()
    }

    /// Backing RGBA32Uint array and dimensions for the Slug `glyphmap` texture.
    pub fn glyphmap_texture(&self) -> TextureBacking<'_> {
        self.buffer.glyphmap_texture()
    }

    /// Take the texel spans written since the last call (and whether either texture grew),
    /// resetting the dirty markers.
    pub fn take_dirty(&mut self) -> DirtyUpdate {
        self.buffer.take_dirty()
    }

    /// Stops this atlas handing out any slot at or above `from`. Its holder calls this when
    /// there is no room left for more where the glyphs are drawn from, with the first slot that
    /// never got there (slots are numbered in the order they are made).
    ///
    /// From then on a glyph or cluster answered below `from` before is answered as ever. A
    /// glyph that was not is answered with the blank slot, and a cluster that was not with its
    /// first letter's slot, if that letter was. Nothing is composed, cached or made, so a
    /// frozen atlas does not grow whatever it is asked for. It stays frozen: its holder gets
    /// room back by replacing it with a new one.
    pub fn freeze(&mut self, from: Slot) {
        self.frozen_from = Some(self.frozen_from.map_or(from, |earlier| earlier.min(from)));
    }

    /// The slot [`Self::freeze`] was called with, if it was.
    #[inline]
    pub fn frozen_from(&self) -> Option<Slot> {
        self.frozen_from
    }

    /// Total number of slots allocated so far (including slot 0, the blank slot).
    #[inline]
    pub fn slot_count(&self) -> u32 {
        self.slots.next_slot
    }

    /// Total number of quadratic curves currently stored in the curve texture.
    #[inline]
    pub fn curve_count(&self) -> u32 {
        self.buffer.curve_count()
    }

    /// Read back a slot's glyph-map texel `[curve_start, curve_count, mode, arg]`.
    pub fn map_entry(&self, slot: Slot) -> [u32; 4] {
        self.buffer.map_entry(slot)
    }

    /// Read back a slot's packed curves from the curve texture.
    pub fn slot_curves(&self, slot: Slot) -> Vec<PackedCurve> {
        self.buffer.slot_curves(slot)
    }

    /// Returns true if `slot` is a generated cell sprite (mode 3).
    #[inline]
    pub fn is_sprite_slot(&self, slot: Slot) -> bool {
        self.slots.modes.get(slot as usize).copied() == Some(SLOT_MODE_SPRITE)
    }

    /// Returns `(family, codepoint)` if `slot` is a generated cell sprite.
    pub fn sprite_info(&self, slot: Slot) -> Option<(FamilyId, u32)> {
        self.slots
            .sprite_sources
            .get(&slot)
            .map(|&(fam, cp)| (FamilyId(fam), cp))
    }

    /// Returns true if `slot` is a colour-emoji bitmap slot (mode 1).
    #[inline]
    pub fn is_bitmap_slot(&self, slot: Slot) -> bool {
        self.slots.modes.get(slot as usize).copied() == Some(SLOT_MODE_BITMAP)
    }

    /// Iterate already-cached non-ASCII scalar resolutions `(codepoint, slot)` for `(family, face)`,
    /// including direct-indexed box-drawing and block-element sprites (`U+2500..=U+259F`).
    /// Without the slots a freeze has withdrawn.
    pub fn cached_scalars_for(
        &self,
        family: FamilyId,
        face: Face,
    ) -> impl Iterator<Item = (u32, Slot)> + '_ {
        let fam_idx = family.0;
        let face_bits = face as u8;
        let map_iter = self
            .caches
            .lookup_cache
            .iter()
            .filter_map(move |(&(f, fb, cp), &slot)| {
                (f == fam_idx
                    && fb == face_bits
                    && cp >= 128
                    && !(SPRITE_LUT_BASE..SPRITE_LUT_BASE + SPRITE_LUT_LEN as u32).contains(&cp))
                .then_some((cp, slot))
            });
        let sprite_iter = self
            .caches
            .sprite_lut
            .get(fam_idx)
            .into_iter()
            .flat_map(|table| {
                table.iter().enumerate().filter_map(|(offset, &slot)| {
                    (slot != u32::MAX).then_some((SPRITE_LUT_BASE + offset as u32, slot))
                })
            });
        map_iter
            .chain(sprite_iter)
            .filter(|&(_, slot)| self.handed_out(slot))
    }

    /// Iterate already-cached multi-scalar cluster resolutions `(text, slot)` for `(family, face)`.
    /// Without the slots a freeze has withdrawn.
    pub fn cached_clusters_for(
        &self,
        family: FamilyId,
        face: Face,
    ) -> impl Iterator<Item = (&str, Slot)> + '_ {
        let table_idx = family.0.saturating_mul(4).saturating_add(face as usize);
        self.caches
            .cluster_cache
            .get(table_idx)
            .into_iter()
            .flat_map(|map| map.iter().map(|(k, &v)| (k.as_str(), v)))
            .filter(|&(_, slot)| self.handed_out(slot))
    }

    /// Returns the emoji-sheet cell index if `slot` is a colour-emoji bitmap slot.
    pub fn bitmap_cell(&self, slot: Slot) -> Option<u32> {
        self.slots.bitmap_sources.get(&slot).copied()
    }

    /// Returns true if `slot` is a composite cluster slot (base + combining marks).
    pub fn is_composite_slot(&self, slot: Slot) -> bool {
        self.slots.composite_sources.contains_key(&slot)
    }

    /// Returns the placed parts of a composite cluster slot, or `None` for other slots.
    pub fn composite_parts(&self, slot: Slot) -> Option<&[CompositePart]> {
        self.slots.composite_sources.get(&slot).map(Vec::as_slice)
    }

    /// Classify any allocated slot (blank, font glyph, colour emoji bitmap, cell sprite,
    /// composite cluster, or external).
    pub fn slot_kind(&self, slot: Slot) -> SlotKind<'_> {
        if slot == BLANK_SLOT {
            return SlotKind::Blank;
        }
        if let Some(info) = self.describe_slot(slot) {
            return SlotKind::Font(info);
        }
        if let Some(&cell) = self.slots.bitmap_sources.get(&slot) {
            return SlotKind::Bitmap { cell };
        }
        if let Some(&(fam, cp)) = self.slots.sprite_sources.get(&slot) {
            return SlotKind::Sprite {
                family: FamilyId(fam),
                codepoint: cp,
            };
        }
        if let Some(parts) = self.slots.composite_sources.get(&slot) {
            return SlotKind::Composite { parts };
        }
        SlotKind::External
    }

    /// Inspect which font and per-font glyph id produced `slot` (`None` for blank, bitmap,
    /// sprite, composite, or external slots).
    pub fn describe_slot(&self, slot: Slot) -> Option<SlotInfo> {
        let &(font_idx, gid) = self.slots.slot_sources.get(&slot)?;
        let font = self.ensure_font(font_idx)?;
        let glyph_name = FontRef::from_index(&font.bytes, font.face_index)
            .ok()
            .and_then(|f| {
                f.glyph_names()
                    .get(GlyphId::new(u32::from(gid)))
                    .map(|n| n.as_str().to_owned())
            });
        Some(SlotInfo {
            font_index: font_idx,
            font_name: font.name.clone(),
            glyph_id: gid,
            glyph_name,
        })
    }

    /// Human-readable name of a registered font index (e.g. for describing composite parts).
    pub fn font_name(&self, font_index: usize) -> Option<&str> {
        self.fonts.get(font_index).map(|f| f.name.as_str())
    }

    /// Check whether two font indices share the same underlying font byte buffer
    /// (true for variable-font instances of one file).
    pub fn shares_font_bytes(&self, a: usize, b: usize) -> bool {
        match (self.ensure_font(a), self.ensure_font(b)) {
            (Some(fa), Some(fb)) => Arc::ptr_eq(&fa.bytes, &fb.bytes),
            _ => false,
        }
    }

    /// For a font index, return the font index whose file it is a variable instance of,
    /// or `None` if it owns its own file.
    pub fn instance_of(&self, font_index: usize) -> Option<usize> {
        self.ensure_font(font_index).and_then(|f| f.instance_of)
    }
}
