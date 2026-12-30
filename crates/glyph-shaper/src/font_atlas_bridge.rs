//! Zero-copy [`ShaperFontSource`] and [`DynamicFontSource`] implementations for
//! [`glyph_font::FontAtlas`].

use glyph_font::{Face, FamilyId, FontAtlas};

use crate::{
    DynamicFontSource, FontFaceExtents, FontFaceRecord, ShaperFontSource, ShapingFamilyKey,
    VariationCoordinates,
};

/// Default em-space horizontal advance assigned to routed color-emoji clusters when backed by
/// [`FontAtlas`]'s attached `EmojiSource` (leaves crisp sidebearing next to square/136×128
/// Noto Color Emoji quads without clipping adjacent glyphs).
const ATLAS_EMOJI_ADVANCE_EM: f32 = 1.1;

/// Map an OpenType/CSS weight (`100..=900`) and italic flag to the closest 4-way
/// [`glyph_font::Face`] slot (`Regular`, `Bold`, `Italic`, `BoldItalic`).
///
/// Weights `>= 600` (`SemiBold` / `Bold`) select the bold face slot; weights `< 600`
/// (`Regular` / `Medium` / lighter optical weights registered as dedicated families) select the
/// upright/italic primary slot so variable-font families registered with custom `wght` settings
/// preserve their exact optical weight.
#[inline]
pub const fn face_for_weight_and_italic(font_weight: u16, is_italic: bool) -> Face {
    let is_bold = font_weight >= 600;
    match (is_bold, is_italic) {
        (false, false) => Face::Regular,
        (true, false) => Face::Bold,
        (false, true) => Face::Italic,
        (true, true) => Face::BoldItalic,
    }
}

impl ShaperFontSource for FontAtlas {
    #[inline]
    fn routing_epoch(&self) -> u64 {
        FontAtlas::routing_epoch(self)
    }

    fn font_face(&self, font_index: usize) -> Option<FontFaceRecord<'_>> {
        let face_data = self.font_face_data(font_index)?;
        let variation_coordinates = if face_data.normalized_coords.is_empty() {
            VariationCoordinates::Default
        } else {
            VariationCoordinates::Normalized(face_data.normalized_coords)
        };
        Some(FontFaceRecord {
            font_bytes: face_data.font_bytes,
            face_index: face_data.face_index,
            variation_coordinates,
            units_per_em: face_data.units_per_em,
            extents: FontFaceExtents {
                ascender_font_units: face_data.extents.ascender as f32,
                descender_font_units: face_data.extents.descender as f32,
                line_gap_font_units: face_data.extents.line_gap as f32,
            },
        })
    }

    fn fallback_chain(&self, family_key: ShapingFamilyKey, out_font_indices: &mut Vec<usize>) {
        let family_id = FamilyId(family_key.family_index as usize);
        self.family_fallback_route_for_weight(
            family_id,
            family_key.font_weight,
            family_key.is_italic,
            out_font_indices,
        );
    }

    #[inline]
    fn has_emoji_cluster(&self, cluster_text: &str) -> bool {
        FontAtlas::has_emoji_cluster(self, cluster_text)
    }

    #[inline]
    fn emoji_advance_em(&self, _cluster_text: &str) -> Option<f32> {
        Some(ATLAS_EMOJI_ADVANCE_EM)
    }
}

impl DynamicFontSource for FontAtlas {
    #[inline]
    fn discover_fallback_for_codepoint(&mut self, codepoint: char) -> Option<usize> {
        self.discover_os_fallback_font(codepoint)
    }
}
