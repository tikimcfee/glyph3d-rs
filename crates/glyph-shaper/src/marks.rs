//! Cross-font and unstacked Zalgo combining-mark vertical stacking using UCD Canonical Combining
//! Class (`ccc`) and `skrifa` glyph ink bounds.
//!
//! When a font has native OpenType GPOS `mark` + `mkmk` tables, HarfBuzz produces exact
//! cumulative offsets natively. When combining marks fall back to a different font than their base
//! (where HarfBuzz cannot run cross-font `mkmk`), or when a font lacks `mkmk` and leaves stacked
//! zero-advance combining marks overlapping at `y_offset == 0`, this module synthesizes
//! cumulative vertical stacking offsets (above `230` upward, below `220` downward, overlay `1`
//! centered) so towering Zalgo renders as separate shaped glyphs sharing O(1) cached outlines.

use icu_properties::props::{CanonicalCombiningClass, GeneralCategory};
use icu_properties::CodePointMapData;
use skrifa::instance::{LocationRef, Size};
use skrifa::{FontRef, GlyphId, MetadataProvider};

use crate::font_source::ShaperFontSource;
use crate::{ShapedGlyph, ShapedGlyphKind};

/// Vertical separation between adjacent stacked marks in em units (`1 / 16` em, matching
/// HarfBuzz fallback mark positioning and `glyph-font`'s `MARK_GAP_EM`).
const MARK_STACK_GAP_EM: f32 = 1.0 / 16.0;

/// Minimum vertical height step (in em units) guaranteed even for degenerate/empty mark bounds
/// so stacked Zalgo marks remain strictly monotonic.
const MINIMUM_MARK_STEP_EM: f32 = 0.125;

/// Vertical stacking direction derived from UCD `CanonicalCombiningClass`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MarkStackingClass {
    /// Stacks progressively upward above the base (`ccc` 230 Above, 228/232/234/214).
    Above,
    /// Stacks progressively downward below the base (`ccc` 220 Below, 218/222/233/200/202/240).
    Below,
    /// Centers vertically over the base ink (`ccc` 1 Overlay).
    Overlay,
}

/// Ink bounding box of one glyph in shared em units (`font_units / units_per_em`, `+Y` up).
#[derive(Clone, Copy, Debug)]
struct GlyphInkBoundsEm {
    min_x_em: f32,
    min_y_em: f32,
    max_x_em: f32,
    max_y_em: f32,
}

impl GlyphInkBoundsEm {
    #[inline]
    fn center_x_em(self) -> f32 {
        (self.min_x_em + self.max_x_em) * 0.5
    }

    #[inline]
    fn center_y_em(self) -> f32 {
        (self.min_y_em + self.max_y_em) * 0.5
    }

    #[inline]
    fn height_em(self) -> f32 {
        (self.max_y_em - self.min_y_em).max(0.0)
    }
}

/// Internal per-glyph metadata kept while running the cluster stacking pass.
#[derive(Clone, Debug)]
pub(crate) struct DraftClusterGlyph {
    pub(crate) glyph: ShapedGlyph,
    /// Exact Unicode scalar when known (always populated for cross-font fallback marks).
    pub(crate) source_scalar: Option<char>,
    /// True if HarfBuzz produced zero vertical and horizontal offsets (`x_offset == 0 && y_offset == 0`).
    pub(crate) had_zero_harfbuzz_offset: bool,
    /// True if the glyph's font has GPOS `mark` / `mkmk` tables.
    pub(crate) font_has_gpos_mark: bool,
    /// True if this glyph came from a cross-font combining-mark fallback path.
    pub(crate) is_cross_font_fallback_mark: bool,
}

/// Returns `true` if `scalar` is a Unicode combining mark (`Mn`, `Me`, or `ccc > 0`).
pub(crate) fn is_combining_mark_scalar(scalar: char) -> bool {
    let category = CodePointMapData::<GeneralCategory>::new().get(scalar);
    if matches!(
        category,
        GeneralCategory::NonspacingMark | GeneralCategory::EnclosingMark
    ) {
        return true;
    }
    canonical_combining_class_value(scalar) > 0
}

/// Return the raw UCD `CanonicalCombiningClass` integer (`0..=254`) for `scalar`.
#[inline]
pub(crate) fn canonical_combining_class_value(scalar: char) -> u8 {
    CodePointMapData::<CanonicalCombiningClass>::new()
        .get(scalar)
        .0
}

/// Map a UCD `CanonicalCombiningClass` integer to an above/below/overlay stacking direction.
fn classify_combining_class(
    combining_class: u8,
    mark_bounds_em: Option<GlyphInkBoundsEm>,
    base_midpoint_y_em: f32,
) -> MarkStackingClass {
    match combining_class {
        1 => MarkStackingClass::Overlay,
        214 | 228 | 230 | 232 | 234 => MarkStackingClass::Above,
        200 | 202 | 218 | 220 | 222 | 233 | 240 => MarkStackingClass::Below,
        _ => {
            if let Some(bounds) = mark_bounds_em {
                if bounds.min_y_em >= base_midpoint_y_em {
                    MarkStackingClass::Above
                } else if bounds.max_y_em <= 0.05 {
                    MarkStackingClass::Below
                } else {
                    MarkStackingClass::Overlay
                }
            } else {
                MarkStackingClass::Above
            }
        }
    }
}

/// Compute glyph ink bounds in em units via `skrifa::metrics::GlyphMetrics::bounds`.
fn query_glyph_ink_bounds_em(
    font_source: &impl ShaperFontSource,
    font_index: usize,
    glyph_id: u16,
    skrifa_location: LocationRef<'_>,
) -> Option<GlyphInkBoundsEm> {
    let record = font_source.font_face(font_index)?;
    let parsed = FontRef::from_index(record.font_bytes, record.face_index).ok()?;
    let units_per_em = f32::from(record.units_per_em.max(1));
    let bounds = parsed
        .glyph_metrics(Size::unscaled(), skrifa_location)
        .bounds(GlyphId::new(u32::from(glyph_id)))?;
    Some(GlyphInkBoundsEm {
        min_x_em: bounds.x_min / units_per_em,
        min_y_em: bounds.y_min / units_per_em,
        max_x_em: bounds.x_max / units_per_em,
        max_y_em: bounds.y_max / units_per_em,
    })
}

/// Apply cross-font and unstacked Zalgo combining-mark vertical stacking across one logical
/// cluster's glyphs (ordered base-first, marks-following).
pub(crate) fn apply_cluster_mark_stacking<'loc, F>(
    cluster_text: &str,
    cluster_glyphs: &mut [DraftClusterGlyph],
    font_source: &impl ShaperFontSource,
    mut location_for_font: F,
) where
    F: FnMut(usize) -> LocationRef<'loc>,
{
    if cluster_glyphs.len() < 2 {
        return;
    }

    // Collect combining-mark scalars from the logical cluster text and apply Unicode UAX #15
    // Canonical Ordering (stable sort by `CanonicalCombiningClass` ascending ONLY within
    // contiguous runs of `ccc > 0`, never reordering across `ccc == 0` starters) so same-font
    // marks align 1-to-1 with HarfBuzz's emitted mark order.
    let mut text_combining_scalars: Vec<char> = cluster_text
        .chars()
        .skip(1)
        .filter(|&scalar| is_combining_mark_scalar(scalar))
        .collect();
    let mut run_start = 0usize;
    while run_start < text_combining_scalars.len() {
        if canonical_combining_class_value(text_combining_scalars[run_start]) == 0 {
            run_start += 1;
            continue;
        }
        let mut run_end = run_start + 1;
        while run_end < text_combining_scalars.len()
            && canonical_combining_class_value(text_combining_scalars[run_end]) > 0
        {
            run_end += 1;
        }
        text_combining_scalars[run_start..run_end]
            .sort_by_key(|&scalar| canonical_combining_class_value(scalar));
        run_start = run_end;
    }
    if text_combining_scalars.is_empty()
        && !cluster_glyphs
            .iter()
            .any(|draft| draft.is_cross_font_fallback_mark)
    {
        return;
    }

    // Identify the base glyph (first outline glyph that is not a cross-font mark).
    let Some((base_slot_index, base_font_index, base_glyph_id)) = cluster_glyphs
        .iter()
        .enumerate()
        .find_map(|(index, draft)| {
            if draft.is_cross_font_fallback_mark {
                return None;
            }
            match draft.glyph.kind {
                ShapedGlyphKind::Outline {
                    font_index,
                    glyph_id,
                } => Some((index, font_index, glyph_id)),
                ShapedGlyphKind::Emoji { .. } => None,
            }
        })
    else {
        return;
    };

    let base_glyph_snapshot = cluster_glyphs[base_slot_index].glyph.clone();
    let base_bounds_em = query_glyph_ink_bounds_em(
        font_source,
        base_font_index,
        base_glyph_id,
        location_for_font(base_font_index),
    )
    .unwrap_or_else(|| {
        let ascender_fallback = font_source
            .font_face(base_font_index)
            .map(|record| {
                (record.extents.ascender_font_units / f32::from(record.units_per_em.max(1))) * 0.72
            })
            .unwrap_or(0.65);
        GlyphInkBoundsEm {
            min_x_em: 0.0,
            min_y_em: 0.0,
            max_x_em: base_glyph_snapshot.advance_em.max(0.5),
            max_y_em: ascender_fallback,
        }
    });

    let base_drawn_center_x_em = base_glyph_snapshot.x_position_em + base_bounds_em.center_x_em();
    let base_drawn_midpoint_y_em =
        base_glyph_snapshot.vertical_offset_em + base_bounds_em.center_y_em();
    let mut above_envelope_top_em =
        base_glyph_snapshot.vertical_offset_em + base_bounds_em.max_y_em;
    let mut below_envelope_bottom_em =
        base_glyph_snapshot.vertical_offset_em + base_bounds_em.min_y_em;

    let mut above_mark_count = 0usize;
    let mut below_mark_count = 0usize;

    // Count same-font zero-advance mark slots so if HarfBuzz NFC-composed the base with the
    // leading combining mark(s) (for example `'A' + '\u{0301}' -> 'Á'`), we align remaining
    // zero-advance mark glyphs with the trailing uncomposed combining scalars in `cluster_text`.
    let same_font_zero_advance_count = cluster_glyphs
        .iter()
        .enumerate()
        .filter(|&(slot_index, draft)| {
            slot_index != base_slot_index
                && draft.source_scalar.is_none()
                && draft.glyph.advance_em.abs() <= 1e-6
                && matches!(draft.glyph.kind, ShapedGlyphKind::Outline { .. })
        })
        .count();
    let mut text_mark_cursor = text_combining_scalars
        .len()
        .saturating_sub(same_font_zero_advance_count);

    for (slot_index, draft) in cluster_glyphs.iter_mut().enumerate() {
        if slot_index == base_slot_index {
            continue;
        }
        let ShapedGlyphKind::Outline {
            font_index: mark_font_index,
            glyph_id: mark_glyph_id,
        } = draft.glyph.kind
        else {
            continue;
        };

        // Determine the combining scalar associated with this mark glyph.
        let is_zero_advance = draft.glyph.advance_em.abs() <= 1e-6;
        let mark_scalar = if let Some(explicit_scalar) = draft.source_scalar {
            if is_combining_mark_scalar(explicit_scalar) {
                Some(explicit_scalar)
            } else {
                None
            }
        } else if is_zero_advance {
            let candidate = text_combining_scalars.get(text_mark_cursor).copied();
            if candidate.is_some() {
                text_mark_cursor += 1;
            }
            candidate
        } else {
            None
        };

        let Some(mark_scalar) = mark_scalar else {
            continue;
        };

        let combining_class = canonical_combining_class_value(mark_scalar);
        let mark_bounds_em = query_glyph_ink_bounds_em(
            font_source,
            mark_font_index,
            mark_glyph_id,
            location_for_font(mark_font_index),
        );
        let placement_class =
            classify_combining_class(combining_class, mark_bounds_em, base_drawn_midpoint_y_em);

        let fallback_bounds = mark_bounds_em.unwrap_or(match placement_class {
            MarkStackingClass::Above => GlyphInkBoundsEm {
                min_x_em: -0.15,
                min_y_em: 0.55,
                max_x_em: 0.15,
                max_y_em: 0.72,
            },
            MarkStackingClass::Below => GlyphInkBoundsEm {
                min_x_em: -0.15,
                min_y_em: -0.22,
                max_x_em: 0.15,
                max_y_em: -0.05,
            },
            MarkStackingClass::Overlay => GlyphInkBoundsEm {
                min_x_em: -0.2,
                min_y_em: 0.2,
                max_x_em: 0.2,
                max_y_em: 0.35,
            },
        });

        let is_cross_font = draft.is_cross_font_fallback_mark || mark_font_index != base_font_index;
        let current_placed_min_y = draft.glyph.vertical_offset_em + fallback_bounds.min_y_em;
        let current_placed_max_y = draft.glyph.vertical_offset_em + fallback_bounds.max_y_em;

        // Decide whether we must synthesize stacking or preserve HarfBuzz's native GPOS offsets.
        let needs_synthetic_stacking = if is_cross_font {
            true
        } else if draft.had_zero_harfbuzz_offset {
            match placement_class {
                MarkStackingClass::Above => {
                    (above_mark_count >= 1
                        && current_placed_min_y < above_envelope_top_em + MARK_STACK_GAP_EM * 0.5)
                        || (!draft.font_has_gpos_mark
                            && current_placed_min_y < above_envelope_top_em)
                }
                MarkStackingClass::Below => {
                    (below_mark_count >= 1
                        && current_placed_max_y
                            > below_envelope_bottom_em - MARK_STACK_GAP_EM * 0.5)
                        || (!draft.font_has_gpos_mark
                            && current_placed_max_y > below_envelope_bottom_em)
                }
                MarkStackingClass::Overlay => !draft.font_has_gpos_mark,
            }
        } else {
            false
        };

        if needs_synthetic_stacking {
            // Ensure zero-advance mark does not push subsequent clusters.
            if is_cross_font {
                draft.glyph.advance_em = 0.0;
                draft.glyph.pen_x_em = base_glyph_snapshot.pen_x_em;
                let centered_x_position_em = base_drawn_center_x_em - fallback_bounds.center_x_em();
                draft.glyph.x_position_em = centered_x_position_em;
                draft.glyph.x_offset_em = centered_x_position_em - draft.glyph.pen_x_em;
            }

            let effective_height_em = fallback_bounds.height_em().max(MINIMUM_MARK_STEP_EM);
            match placement_class {
                MarkStackingClass::Above => {
                    let desired_bottom_em = above_envelope_top_em + MARK_STACK_GAP_EM;
                    let synthesized_vertical_offset_em =
                        desired_bottom_em - fallback_bounds.min_y_em;
                    draft.glyph.vertical_offset_em = synthesized_vertical_offset_em;
                    above_envelope_top_em = (synthesized_vertical_offset_em
                        + fallback_bounds.max_y_em)
                        .max(desired_bottom_em + effective_height_em);
                    above_mark_count += 1;
                }
                MarkStackingClass::Below => {
                    let desired_top_em = below_envelope_bottom_em - MARK_STACK_GAP_EM;
                    let synthesized_vertical_offset_em = desired_top_em - fallback_bounds.max_y_em;
                    draft.glyph.vertical_offset_em = synthesized_vertical_offset_em;
                    below_envelope_bottom_em = (synthesized_vertical_offset_em
                        + fallback_bounds.min_y_em)
                        .min(desired_top_em - effective_height_em);
                    below_mark_count += 1;
                }
                MarkStackingClass::Overlay => {
                    draft.glyph.vertical_offset_em =
                        base_drawn_midpoint_y_em - fallback_bounds.center_y_em();
                }
            }
        } else {
            // Native HarfBuzz GPOS positioning succeeded — update our running envelopes so any
            // subsequent cross-font or unstacked marks stack cleanly above/below it.
            match placement_class {
                MarkStackingClass::Above => {
                    above_envelope_top_em = above_envelope_top_em.max(current_placed_max_y);
                    above_mark_count += 1;
                }
                MarkStackingClass::Below => {
                    below_envelope_bottom_em = below_envelope_bottom_em.min(current_placed_min_y);
                    below_mark_count += 1;
                }
                MarkStackingClass::Overlay => {}
            }
        }
    }
}
