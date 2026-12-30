//! Converts [`glyph_shaper::ShapedLine`] output and a [`glyph_font::FontAtlas`] into 20 B
//! [`glyph_field_derived::DerivedSlot`] instances and [`glyph_field::ItemParamsGpu::shaped_text`]
//! rows for `glyph_field_derived.wgsl`.
//!
//! - `ShapedGlyphKind::Outline` glyphs encode lazily into additive `GLYPH_MODE_INK` (`mode = 4`)
//!   atlas slots via [`FontAtlas::resolve_shaped_glyph`].
//! - `ShapedGlyphKind::Emoji` clusters batch-predecode via [`FontAtlas::predecode_emoji_keys`]
//!   and emit inline `GLYPH_MODE_BITMAP` (`mode = 1`) slots via [`FontAtlas::resolve_emoji_cluster`].
//! - Per-glyph `vertical_offset_em` is carried in each slot's upper 14-bit `fp14` lane
//!   (`DerivedSlot::shaped`), supporting both 2048-upem Arabic joins and unclamped 30+ mark
//!   Zalgo towers.

use glyph_field::ItemParamsGpu;
use glyph_field_derived::DerivedSlot;
use glyph_font::{FontAtlas, BLANK_SLOT};
use glyph_shaper::{ShapedGlyph, ShapedGlyphKind, ShapedLine};

/// Geometric specification for one [`ItemParamsGpu::shaped_text`] row in item-local units
/// (`+Y` pointing up).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShapedLineItemSpec {
    /// Group table index (`GroupRow`) owning this shaped text block.
    pub group_index: u32,
    /// Horizontal origin added unconditionally to every emitted slot's `x` position.
    pub origin_x: f32,
    /// Top-edge Y of row `0` (`row_y = origin_y - row * line_height`).
    pub origin_y: f32,
    /// Constant depth Z of this shaped text block.
    pub origin_z: f32,
    /// Pixel/world size of `1.0` OpenType em (`units_per_em`).
    pub em_size: f32,
    /// Vertical distance between consecutive rows (`row 0`, `row 1`, ...).
    pub line_height: f32,
    /// Downward distance from `row_y` to the typographic baseline (`baseline_y = row_y - baseline_offset`).
    pub baseline_offset: f32,
}

impl ShapedLineItemSpec {
    /// Build the corresponding [`ItemParamsGpu::shaped_text`] row (`ITEM_FLAG_SHAPED`).
    #[inline]
    #[must_use]
    pub fn to_item_params_gpu(self) -> ItemParamsGpu {
        ItemParamsGpu::shaped_text(
            self.group_index,
            self.origin_x,
            self.origin_y,
            self.origin_z,
            self.em_size,
            self.line_height,
            self.baseline_offset,
        )
    }

    /// Compute a standard top-anchored baseline offset (`ascender_em * em_size`, plus half any
    /// extra vertical leading when `line_height > natural_height`) from a [`ShapedLine`]'s
    /// primary font metrics.
    #[inline]
    #[must_use]
    pub fn baseline_offset_for_line(
        shaped_line: &ShapedLine,
        em_size: f32,
        line_height: f32,
    ) -> f32 {
        let natural_height = (shaped_line.ascender_em - shaped_line.descender_em) * em_size;
        let extra_leading = (line_height - natural_height).max(0.0);
        shaped_line.ascender_em * em_size + extra_leading * 0.5
    }
}

/// Pack normalized sRGB `[r, g, b, a]` channels in `0.0..=1.0` into the `u32` RGBA8 format
/// expected by [`DerivedSlot::color`] (`R | (G << 8) | (B << 16) | (A << 24)`).
#[inline]
#[must_use]
pub fn pack_srgb_rgba8(color_srgb: [f32; 4]) -> u32 {
    let channel = |value: f32| -> u32 { (value.clamp(0.0, 1.0) * 255.0).round() as u32 };
    channel(color_srgb[0])
        | (channel(color_srgb[1]) << 8)
        | (channel(color_srgb[2]) << 16)
        | (channel(color_srgb[3]) << 24)
}

/// Emit 20 B [`DerivedSlot::shaped`] instances for every visible outline and color-emoji glyph
/// in `shaped_line`, using a uniform `color_rgba8`.
///
/// Returns the number of slots appended to `out_slots`.
#[expect(
    clippy::too_many_arguments,
    reason = "shaped GPU slot emission requires atlas, shaped line, geometry, color, item index, and output buffer"
)]
pub fn emit_shaped_line_slots(
    atlas: &mut FontAtlas,
    shaped_line: &ShapedLine,
    em_size: f32,
    row: u32,
    x_offset: f32,
    color_rgba8: u32,
    item_index: u32,
    out_slots: &mut Vec<DerivedSlot>,
) -> usize {
    emit_shaped_line_slots_colored(
        atlas,
        shaped_line,
        em_size,
        row,
        x_offset,
        item_index,
        out_slots,
        |_| color_rgba8,
    )
}

/// Emit 20 B [`DerivedSlot::shaped`] instances for every visible outline and color-emoji glyph
/// in `shaped_line`, allowing per-glyph syntax/span coloring via `color_for_glyph`.
///
/// Because `shaped_line.glyphs` is emitted in strictly monotonic logical `cluster_byte_start`
/// order even for RTL and bidirectional text, `color_for_glyph` can walk logical byte-range
/// color spans in linear time without backtracking.
///
/// Returns the number of slots appended to `out_slots`.
#[expect(
    clippy::too_many_arguments,
    reason = "shaped GPU slot emission with per-glyph coloring requires atlas, shaped line, geometry, item index, output buffer, and color callback"
)]
pub fn emit_shaped_line_slots_colored(
    atlas: &mut FontAtlas,
    shaped_line: &ShapedLine,
    em_size: f32,
    row: u32,
    x_offset: f32,
    item_index: u32,
    out_slots: &mut Vec<DerivedSlot>,
    mut color_for_glyph: impl FnMut(&ShapedGlyph) -> u32,
) -> usize {
    if shaped_line.glyphs.is_empty() || !em_size.is_finite() || em_size <= 0.0 {
        return 0;
    }

    // Batch-hint unseen color-emoji keys before serial slot resolution so `SparseEmojiSource`
    // can decode PNGs in parallel.
    let emoji_keys: Vec<&str> = shaped_line
        .glyphs
        .iter()
        .filter_map(|glyph| match &glyph.kind {
            ShapedGlyphKind::Emoji { cluster_text } => Some(cluster_text.as_str()),
            ShapedGlyphKind::Outline { .. } => None,
        })
        .collect();
    if !emoji_keys.is_empty() {
        atlas.predecode_emoji_keys(&emoji_keys);
    }

    let initial_len = out_slots.len();
    out_slots.reserve(shaped_line.glyphs.len());

    for glyph in &shaped_line.glyphs {
        let slot_id = match &glyph.kind {
            ShapedGlyphKind::Outline {
                font_index,
                glyph_id,
            } => atlas.resolve_shaped_glyph(*font_index, *glyph_id),
            ShapedGlyphKind::Emoji { cluster_text } => atlas
                .resolve_emoji_cluster(cluster_text)
                .unwrap_or(BLANK_SLOT),
        };
        if slot_id == BLANK_SLOT {
            continue;
        }
        let color_rgba8 = color_for_glyph(glyph);
        let pen_x = x_offset + glyph.x_position_em * em_size;
        out_slots.push(DerivedSlot::shaped(
            pen_x,
            row,
            slot_id,
            glyph.vertical_offset_em,
            color_rgba8,
            item_index,
        ));
    }

    out_slots.len() - initial_len
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use glyph_field::ItemLayout;
    use glyph_field_derived::SlotPayload;
    use glyph_font::{FontChainBuilder, GLYPH_MODE_BITMAP, GLYPH_MODE_INK, NOTO_SANS_FAMILY};
    use glyph_shaper::{ShapingFamilyKey, ShapingOptions, TextShaper};

    use super::*;

    #[test]
    fn emit_shaped_line_slots_emits_mode_ink_outlines_bitmap_emoji_and_zalgo_fp14() {
        let fonts_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/fonts");
        let (atlas, _primary_family) = FontChainBuilder::new()
            .fonts_dir(&fonts_dir)
            .include_ui_sans(true)
            .build()
            .expect("build atlas");
        let mut atlas = atlas.with_emoji_source(|cluster: &str| (cluster == "🔥").then_some(7u32));

        let noto_family = atlas.family_id(NOTO_SANS_FAMILY).expect("noto-sans");
        let mut shaper = TextShaper::new();
        let family_key = ShapingFamilyKey::regular(noto_family.0 as u32);

        let line_text = format!("Hi 🔥 q{}", "\u{0301}".repeat(25));
        let shaped = shaper.shape_line(&atlas, family_key, &line_text, &ShapingOptions::new());

        let em_size = 20.0;
        let line_height = 28.0;
        let baseline_offset =
            ShapedLineItemSpec::baseline_offset_for_line(&shaped, em_size, line_height);
        let item = ShapedLineItemSpec {
            group_index: 0,
            origin_x: 16.0,
            origin_y: -24.0,
            origin_z: 0.0,
            em_size,
            line_height,
            baseline_offset,
        }
        .to_item_params_gpu();
        assert_eq!(item.layout(), ItemLayout::Shaped);

        let white = pack_srgb_rgba8([1.0, 1.0, 1.0, 1.0]);
        let mut slots = Vec::new();
        let emitted =
            emit_shaped_line_slots(&mut atlas, &shaped, em_size, 0, 0.0, white, 0, &mut slots);
        assert!(
            emitted >= 29,
            "expected outline + emoji + 25 Zalgo marks, got {emitted}"
        );

        let mut saw_ink = false;
        let mut saw_bitmap = false;
        let mut max_vertical_offset_em = 0.0_f32;
        for slot in &slots {
            let map_entry = atlas.map_entry(slot.glyph_id());
            if map_entry[2] == GLYPH_MODE_INK {
                saw_ink = true;
            } else if map_entry[2] == GLYPH_MODE_BITMAP {
                saw_bitmap = true;
            }
            match slot.unpack_payload(&item) {
                SlotPayload::Shaped { vertical_offset_em } => {
                    max_vertical_offset_em = max_vertical_offset_em.max(vertical_offset_em);
                }
                SlotPayload::Grid { .. } => panic!("shaped item must unpack SlotPayload::Shaped"),
            }
        }
        assert!(saw_ink, "expected GLYPH_MODE_INK slots for shaped outlines");
        assert!(
            saw_bitmap,
            "expected GLYPH_MODE_BITMAP slot for inline emoji"
        );
        assert!(
            max_vertical_offset_em > 2.5,
            "expected towering unclamped fp14 vertical_offset_em (> 2.5 em), got {max_vertical_offset_em}"
        );
    }
}
