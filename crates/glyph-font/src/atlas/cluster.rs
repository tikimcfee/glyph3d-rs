//! Grapheme-cluster routing, Unicode NFC/NFD normalization, and ink-relative combining-mark
//! composite glyph assembly for [`FontAtlas`].

use icu_normalizer::{ComposingNormalizer, DecomposingNormalizer};
use skrifa::instance::Size;
use skrifa::{GlyphId, MetadataProvider};

use crate::constants::{BLANK_SLOT, GLYPH_MODE_OUTLINE};
use crate::encode::{
    encode_composite_part_curves, extract_raw_curves, CompositePart, Curve, GlyphRect,
};
use crate::sprites::is_sprite_codepoint;
use crate::text_run::is_bmp_emoji_presentation;

use super::resolve::FontAtlas;
use super::types::{Face, FamilyId, Slot, MARK_GAP_EM};

/// Unplaced or progressively placed outline component of a composite cluster.
struct DraftPart {
    font_index: usize,
    glyph_id: u16,
    offset_x_fu: i32,
    offset_y_fu: i32,
    units_per_cell: i32,
    raw_curves: Vec<Curve>,
    ink_rect: Option<GlyphRect>,
}

/// Normalized cell-space ink bounds used to position combining marks relative to the base.
#[derive(Clone, Copy)]
struct CellInk {
    x0: f64,
    x1: f64,
    y0: f64,
    y1: f64,
    em: f64,
    baseline: f64,
    gap: f64,
}

impl DraftPart {
    fn cell_ink(&self, atlas: &FontAtlas) -> Option<CellInk> {
        let rect = self.ink_rect?;
        if rect.x_max <= rect.x_min || rect.y_max <= rect.y_min || self.units_per_cell <= 0 {
            return None;
        }
        let font = atlas.ensure_font(self.font_index)?;
        let ext = font.extents;
        let em = ext.em_height();
        if em <= 0.0 {
            return None;
        }
        let units = self.units_per_cell as f64;
        Some(CellInk {
            x0: (self.offset_x_fu as f64 + rect.x_min as f64) / units,
            x1: (self.offset_x_fu as f64 + rect.x_max as f64) / units,
            y0: (self.offset_y_fu as f64 + rect.y_min as f64 - ext.descender) / em,
            y1: (self.offset_y_fu as f64 + rect.y_max as f64 - ext.descender) / em,
            em,
            baseline: -ext.descender / em,
            gap: MARK_GAP_EM * (font.upem as f64) / em,
        })
    }

    fn to_composite_part(&self) -> CompositePart {
        CompositePart {
            font_index: self.font_index,
            glyph_id: self.glyph_id,
            offset_x_fu: self.offset_x_fu,
            offset_y_fu: self.offset_y_fu,
            units_per_cell: self.units_per_cell,
        }
    }
}

/// Place combining marks (`drafts[1..]`) relative to the base glyph's ink (`drafts[0]`),
/// matching `FontChain._placeMarks`.
fn place_marks(atlas: &FontAtlas, drafts: &mut [DraftPart]) {
    let mut acc_box = drafts[0].cell_ink(atlas);
    let mid = acc_box.map_or(0.0, |b| (b.y0 + b.y1) * 0.5);

    for d in drafts.iter_mut().skip(1) {
        let Some(mut m) = d.cell_ink(atlas) else {
            continue;
        };
        let base_center = acc_box.map_or(0.5, |b| (b.x0 + b.x1) * 0.5);
        let dx = base_center - (m.x0 + m.x1) * 0.5;
        let mut dy = 0.0_f64;
        if let Some(b) = acc_box {
            if m.y0 >= mid && m.y0 > m.baseline {
                // Mark above: foot sits `gap` clear of what's under it (lower halfway if floating higher).
                dy = b.y1 + m.gap - m.y0;
                if dy < 0.0 {
                    dy *= 0.5;
                }
            } else if m.y1 <= m.baseline + m.gap * 0.25 {
                // Mark below: cedilla/ogonek touches; detached mark hangs `gap` below. Never raised.
                let attached = m.y1 >= m.baseline - m.gap * 0.25;
                dy = (b.y0 - if attached { 0.0 } else { m.gap } - m.y1).min(0.0);
            }
        }
        d.offset_x_fu += (dx * d.units_per_cell as f64).round() as i32;
        d.offset_y_fu += (dy * m.em).round() as i32;
        m.y0 += dy;
        m.y1 += dy;
        if let Some(ref mut b) = acc_box {
            b.y0 = b.y0.min(m.y0);
            b.y1 = b.y1.max(m.y1);
        }
    }
}

impl FontAtlas {
    /// Look up (and encode on first use) a grapheme cluster — a base and its combining marks
    /// (e.g. `"e\u{0301}"`, `"x\u{0301}"`, `"q\u{0308}\u{0304}"`) or an emoji / variation sequence
    /// (e.g. `"👨‍👩‍👧"`, `"🇺🇸"`, `"👍🏽"`, `"1️⃣"`, `"❤️"`, `"❤\u{FE0E}"`).
    ///
    /// Precedence:
    /// 1. If `text` has a single scalar (no selectors/marks), delegates directly to [`Self::glyph`].
    /// 2. If `text` does NOT request explicit text presentation (`U+FE0E`) and an
    ///    [`crate::emoji::EmojiSource`] is attached, queries the emoji source first — so emoji
    ///    presentation sequences (`U+FE0F`, ZWJ families, flags, skin-tone modifiers, keycaps)
    ///    route to a mode-1 bitmap slot `[0, 0, 1, cell]`.
    /// 3. Otherwise strips variation selectors (`U+FE00..=FE0F`, `U+E0100..=E01EF`) and joiners
    ///    (`U+200C`, `U+200D`), NFC-normalises via `icu_normalizer`, and returns the precomposed
    ///    glyph in `face` when covered (or decomposes via NFD and builds an ink-placed composite
    ///    slot matching `FontChain.lookupCluster` and `slugData.encodeComposite`).
    pub fn cluster(&mut self, family: FamilyId, face: Face, text: &str) -> Slot {
        let fam_idx = family.0;
        if fam_idx >= self.families.len() || text.is_empty() {
            return BLANK_SLOT;
        }
        // Single-scalar fast path without allocating a String key for cluster_cache.
        let bytes = text.as_bytes();
        if bytes.len() == 1 {
            return self.glyph_u32(family, face, u32::from(bytes[0]));
        }
        let mut iter = text.chars();
        if let Some(first) = iter.next() {
            if iter.next().is_none() {
                return self.glyph(family, face, first);
            }
        }

        let table_idx = fam_idx * 4 + (face as usize);
        if let Some(&slot) = self.caches.cluster_cache[table_idx].get(text) {
            if self.handed_out(slot) {
                return slot;
            }
        }
        if self.frozen_from.is_some() {
            // Frozen: nothing is composed, cached or made. The cluster's first letter as
            // written stands for it, if that was asked for before (`glyph` sees to that).
            return match text.chars().find(|&ch| !is_ignorable_cluster_char(ch)) {
                Some(first) => self.glyph(family, face, first),
                None => BLANK_SLOT,
            };
        }

        let slot = self.resolve_cluster_uncached(family, face, text);
        self.caches.cluster_cache[table_idx].insert(text.to_owned(), slot);
        slot
    }

    fn resolve_cluster_uncached(&mut self, family: FamilyId, face: Face, text: &str) -> Slot {
        let fam_idx = family.0;

        // Explicit text presentation selector (VS15 U+FE0E) forces monochrome outline rendering.
        let force_text = text.contains('\u{FE0E}');
        if !force_text {
            if let Some(cell) = self.emoji_cell_for_str(text) {
                return self.ensure_bitmap_slot(cell);
            }
        }

        let stripped: String = text
            .chars()
            .filter(|&ch| !is_ignorable_cluster_char(ch))
            .collect();
        if stripped.is_empty() {
            return BLANK_SLOT;
        }

        let nfc = ComposingNormalizer::new_nfc().normalize(&stripped);
        let mut working = nfc.into_owned();
        let mut chars = working.chars();
        let Some(mut base) = chars.next() else {
            return BLANK_SLOT;
        };

        if chars.next().is_none() {
            let cp = base as u32;
            if force_text {
                return self.glyph_outline_or_sprite(fam_idx, face, cp);
            }
            if is_sprite_codepoint(cp) || self.route_upright(fam_idx, cp).is_some() {
                return self.glyph(family, face, base);
            }
            // No font has the precomposed scalar; try NFD so it can still compose from parts.
            let nfd = DecomposingNormalizer::new_nfd().normalize(&working);
            if nfd.as_ref() == working.as_str() {
                return self.glyph(family, face, base);
            }
            working = nfd.into_owned();
            let Some(new_base) = working.chars().next() else {
                return BLANK_SLOT;
            };
            base = new_base;
        }

        let base_cp = base as u32;
        if is_sprite_codepoint(base_cp)
            || (!force_text && (base_cp >= 0x1F000 || is_bmp_emoji_presentation(base_cp)))
        {
            return self.glyph(family, face, base);
        }
        let upright_idx = match self.route_upright(fam_idx, base_cp) {
            Some(idx) => idx,
            None => match self.try_discover_os_fallback(base_cp) {
                Some(idx) => idx,
                None => {
                    return if force_text {
                        self.glyph_outline_or_sprite(fam_idx, face, base_cp)
                    } else {
                        self.glyph(family, face, base)
                    };
                }
            },
        };

        // Choose the face font for the base if available and covering `base`.
        let base_font_idx = if face != Face::Regular {
            self.face_font(upright_idx, face)
                .filter(|&fi| {
                    self.ensure_font(fi)
                        .and_then(|f| f.glyph_id(base_cp))
                        .is_some()
                })
                .unwrap_or(upright_idx)
        } else {
            upright_idx
        };
        let Some(base_font) = self.ensure_font(base_font_idx) else {
            return self.glyph(family, face, base);
        };
        let Some(base_gid) = base_font.glyph_id(base_cp) else {
            return self.glyph(family, face, base);
        };

        let base_face_parsed = base_font
            .parse_face()
            .expect("already-validated font bytes must re-parse");
        let base_adv = base_face_parsed
            .glyph_metrics(Size::unscaled(), base_font.location())
            .advance_width(GlyphId::new(u32::from(base_gid)))
            .map(|a| a.round() as i32)
            .filter(|&a| a > 0)
            .unwrap_or_else(|| self.family_metrics(family).advance_fu);
        let base_upem = base_font.upem as f64;
        let base_extents = base_font.extents;

        let (base_curves, base_rect, _) = extract_raw_curves(
            &base_face_parsed,
            base_font.location(),
            GlyphId::new(u32::from(base_gid)),
            base_extents,
        );
        let mut drafts = vec![DraftPart {
            font_index: base_font_idx,
            glyph_id: base_gid,
            offset_x_fu: 0,
            offset_y_fu: 0,
            units_per_cell: base_adv,
            raw_curves: base_curves,
            ink_rect: base_rect,
        }];

        for mark_ch in working.chars().skip(1) {
            let mark_cp = mark_ch as u32;
            let resolved_mark = if let Some(gid) = base_font.glyph_id(mark_cp) {
                Some((base_font_idx, gid, base_adv))
            } else if let Some(other_idx) = self.route_upright(fam_idx, mark_cp) {
                if other_idx != upright_idx {
                    self.ensure_font(other_idx).and_then(|other| {
                        other.glyph_id(mark_cp).map(|gid| {
                            let other_upem = other.upem as f64;
                            let units = ((base_adv as f64) * other_upem / base_upem).round() as i32;
                            (other_idx, gid, units.max(1))
                        })
                    })
                } else {
                    None
                }
            } else {
                None
            };

            let Some((m_font_idx, m_gid, m_units)) = resolved_mark else {
                continue; // uncovered mark is dropped; base still draws
            };

            let (m_curves, m_rect, _) = if m_font_idx == base_font_idx {
                extract_raw_curves(
                    &base_face_parsed,
                    base_font.location(),
                    GlyphId::new(u32::from(m_gid)),
                    base_extents,
                )
            } else {
                let m_font = self
                    .ensure_font(m_font_idx)
                    .expect("mark font must be loaded");
                let mf = m_font
                    .parse_face()
                    .expect("already-validated font bytes must re-parse");
                extract_raw_curves(
                    &mf,
                    m_font.location(),
                    GlyphId::new(u32::from(m_gid)),
                    m_font.extents,
                )
            };

            drafts.push(DraftPart {
                font_index: m_font_idx,
                glyph_id: m_gid,
                offset_x_fu: 0,
                offset_y_fu: 0,
                units_per_cell: m_units,
                raw_curves: m_curves,
                ink_rect: m_rect,
            });
        }

        // Only the base survived: share the lone base glyph's slot.
        if drafts.len() == 1 {
            return self.ensure_font_glyph(base_font_idx, base_gid);
        }

        place_marks(self, &mut drafts);

        let parts: Vec<CompositePart> = drafts.iter().map(DraftPart::to_composite_part).collect();

        if let Some(&existing) = self.slots.composite_by_parts.get(&parts) {
            return existing;
        }
        let mut packed = Vec::new();
        for d in &drafts {
            let ext = self
                .ensure_font(d.font_index)
                .expect("composite part font must be loaded")
                .extents;
            encode_composite_part_curves(
                &d.raw_curves,
                d.offset_x_fu,
                d.offset_y_fu,
                d.units_per_cell,
                ext,
                &mut packed,
            );
        }

        let slot = self.allocate_slot();
        let base_em = base_extents.em_height();
        let composite_adv = if base_adv > 0 && base_em > 0.0 {
            (base_adv as f64 / base_em) as f32
        } else {
            0.0
        };
        self.set_slot_advance(slot, composite_adv);
        self.buffer
            .write_outline_slot(slot, &packed, GLYPH_MODE_OUTLINE, 0);
        self.slots.composite_by_parts.insert(parts.clone(), slot);
        self.slots.composite_sources.insert(slot, parts);
        slot
    }
}

/// Variation selectors and joiners ignored when normalizing a cluster (matches `IGNORABLE` in
/// `FontChain.js`).
#[inline]
fn is_ignorable_cluster_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x200C | 0x200D | 0xFE00..=0xFE0F | 0xE0100..=0xE01EF
    )
}
