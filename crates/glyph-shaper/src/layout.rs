//! Em-space layout helpers over [`ShapedLine`]: caret positioning (with ligature subdivision,
//! RTL geometry, and [`CaretAffinity`] at BiDi boundaries), click-to-caret hit-testing,
//! linear-time word/grapheme line wrapping respecting `is_unsafe_to_break`, and exact em-width
//! ellipsis truncation.

use std::borrow::Cow;
use std::ops::Range;

use glyph_unicode::text_grapheme_clusters;

use crate::font_source::ShaperFontSource;
use crate::{ShapedLine, ShapingFamilyKey, ShapingOptions, TextShaper, WrappedTextLineEm};

/// Small em-space floating-point fit tolerance preventing spurious wrapping or ellipsis truncation
/// when a caller rounds a measured width through `px -> em` (`(advance_em * font_size) / font_size`).
const FIT_SLACK_EM: f32 = 1e-4;

/// Side of a logical byte boundary a visual caret attaches to, disambiguating BiDi run
/// boundaries where the trailing edge of the previous run and the leading edge of the next run
/// lie at different visual X positions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CaretAffinity {
    /// Attach to the leading (logical start) edge of the cluster starting at `byte_offset`
    /// (downstream affinity; default for [`ShapedLine::caret_x_em`]).
    #[default]
    Leading,
    /// Attach to the trailing (logical end) edge of the cluster ending at `byte_offset`
    /// (upstream affinity).
    Trailing,
}

/// Result of hit-testing a visual X coordinate inside a [`ShapedLine`], pairing the logical
/// grapheme-boundary byte offset with its [`CaretAffinity`] so round-tripping through
/// [`ShapedLine::caret_x_em_with_affinity`] lands on the exact clicked visual edge even at
/// LTR/RTL BiDi run boundaries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CaretHit {
    /// UTF-8 grapheme-boundary byte offset in `0..=text.len()`.
    pub byte_offset: usize,
    /// Caret affinity (`Leading` when the click landed in the leading half of a cluster,
    /// `Trailing` when it landed in the trailing half).
    pub affinity: CaretAffinity,
}

/// Visual advance span of one logical cluster inside a [`ShapedLine`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClusterSpan {
    /// Logical start byte offset (inclusive) in the input `&str`.
    pub byte_start: usize,
    /// Logical end byte offset (exclusive) in the input `&str`.
    pub byte_end: usize,
    /// Left visual edge in em units.
    pub visual_left_em: f32,
    /// Right visual edge in em units (`>= visual_left_em`).
    pub visual_right_em: f32,
    /// True when this cluster belongs to an RTL BiDi run.
    pub is_rtl: bool,
    /// True if any glyph in this cluster carries `is_unsafe_to_break`.
    pub is_unsafe_to_break: bool,
}

impl ClusterSpan {
    /// Leading logical edge in visual em coordinates (left for LTR, right for RTL).
    #[inline]
    pub fn logical_start_x_em(self) -> f32 {
        if self.is_rtl {
            self.visual_right_em
        } else {
            self.visual_left_em
        }
    }

    /// Trailing logical edge in visual em coordinates (right for LTR, left for RTL).
    #[inline]
    pub fn logical_end_x_em(self) -> f32 {
        if self.is_rtl {
            self.visual_left_em
        } else {
            self.visual_right_em
        }
    }

    /// Visual width of this cluster's advance span in em units.
    #[inline]
    pub fn width_em(self) -> f32 {
        (self.visual_right_em - self.visual_left_em).max(0.0)
    }
}

impl ShapedLine {
    /// Group glyphs into contiguous logical [`ClusterSpan`] records in non-decreasing logical
    /// `byte_start` order.
    pub fn cluster_spans(&self) -> Vec<ClusterSpan> {
        let mut spans: Vec<ClusterSpan> = Vec::new();
        let mut index = 0usize;
        while index < self.glyphs.len() {
            let first = &self.glyphs[index];
            let byte_start = first.cluster_byte_start;
            let mut byte_end = first.cluster_byte_end;
            let is_rtl = first.is_rtl;
            let mut is_unsafe_to_break = first.is_unsafe_to_break;

            let mut min_positive_left = f32::INFINITY;
            let mut max_positive_right = f32::NEG_INFINITY;
            let mut min_any_left = first.pen_x_em;
            let mut max_any_right = first.pen_x_em + first.advance_em.max(0.0);

            if first.advance_em > 0.0 {
                min_positive_left = first.pen_x_em;
                max_positive_right = first.pen_x_em + first.advance_em;
            }

            index += 1;
            while index < self.glyphs.len()
                && self.glyphs[index].cluster_byte_start == byte_start
                && self.glyphs[index].is_rtl == is_rtl
            {
                let glyph = &self.glyphs[index];
                byte_end = byte_end.max(glyph.cluster_byte_end);
                is_unsafe_to_break |= glyph.is_unsafe_to_break;
                let left = glyph.pen_x_em;
                let right = glyph.pen_x_em + glyph.advance_em.max(0.0);
                min_any_left = min_any_left.min(left);
                max_any_right = max_any_right.max(right);
                if glyph.advance_em > 0.0 {
                    min_positive_left = min_positive_left.min(left);
                    max_positive_right = max_positive_right.max(right);
                }
                index += 1;
            }

            let (visual_left_em, visual_right_em) = if min_positive_left.is_finite() {
                (min_positive_left, max_positive_right.max(min_positive_left))
            } else {
                (min_any_left, max_any_right.max(min_any_left))
            };

            spans.push(ClusterSpan {
                byte_start,
                byte_end,
                visual_left_em,
                visual_right_em,
                is_rtl,
                is_unsafe_to_break,
            });
        }
        spans
    }

    /// Compute the visual caret X coordinate (in em units) for logical `byte_offset` in `text`,
    /// using default [`CaretAffinity::Leading`] downstream affinity.
    ///
    /// - Offsets inside a UTF-8 codepoint or multi-scalar grapheme cluster snap backward safely
    ///   to that grapheme cluster's starting boundary.
    /// - Multi-grapheme ligatures (such as `"fi"`, `"ffi"`, `"==="`, `"لا"`) subdivide
    ///   proportionally across their logical grapheme clusters.
    /// - RTL runs place logical-start carets on the right edge and advance leftward.
    /// - Use [`Self::caret_x_em_with_affinity`] to reach both visual edges at a BiDi run boundary.
    pub fn caret_x_em(&self, text: &str, byte_offset: usize) -> f32 {
        self.caret_x_em_with_affinity(text, byte_offset, CaretAffinity::Leading)
    }

    /// Compute the visual caret X coordinate (in em units) for logical `byte_offset` in `text`
    /// with explicit [`CaretAffinity`] (`Leading` attaches to the cluster starting at
    /// `byte_offset`; `Trailing` attaches to the cluster ending at `byte_offset`).
    ///
    /// Offsets inside a UTF-8 codepoint or multi-scalar grapheme cluster snap backward safely to
    /// that grapheme cluster's starting boundary.
    pub fn caret_x_em_with_affinity(
        &self,
        text: &str,
        byte_offset: usize,
        affinity: CaretAffinity,
    ) -> f32 {
        if text.is_empty() || self.glyphs.is_empty() {
            return 0.0;
        }
        let clamped_offset = snap_to_char_boundary(text, byte_offset);
        let spans = self.cluster_spans();
        if spans.is_empty() {
            return 0.0;
        }

        if clamped_offset == 0 {
            return spans[0].logical_start_x_em();
        }
        if clamped_offset >= text.len() {
            return spans[spans.len() - 1].logical_end_x_em();
        }

        // Inside any multi-grapheme cluster (e.g. a ligature), both affinities refer to the same
        // interior subdivision point.
        for span in &spans {
            if clamped_offset > span.byte_start && clamped_offset < span.byte_end {
                return subdivide_cluster_caret_x_em(text, *span, clamped_offset);
            }
        }

        match affinity {
            CaretAffinity::Leading => {
                for span in &spans {
                    if clamped_offset <= span.byte_start {
                        return span.logical_start_x_em();
                    }
                }
                spans[spans.len() - 1].logical_end_x_em()
            }
            CaretAffinity::Trailing => {
                for span in spans.iter().rev() {
                    if span.byte_end <= clamped_offset {
                        return span.logical_end_x_em();
                    }
                }
                spans[0].logical_start_x_em()
            }
        }
    }

    /// Hit-test a visual X coordinate (in em units) back to a valid UTF-8 grapheme-cluster
    /// [`CaretHit`] (byte offset + [`CaretAffinity`]) in `0..=text.len()`.
    ///
    /// - `target_x_em.is_nan()` returns offset `0` with `CaretAffinity::Leading`.
    /// - `-inf` / coordinates left of the visual start clamp to the visual left edge (`0` on LTR,
    ///   `text.len()` on pure RTL).
    /// - `+inf` / coordinates right of the visual end clamp to the visual right edge (`text.len()`
    ///   on LTR, `0` on pure RTL).
    /// - Round-tripping `hit` into [`Self::caret_x_em_with_affinity`] lands at the exact clicked
    ///   visual edge even at LTR/RTL BiDi run boundaries.
    pub fn hit_caret_at_x_em(&self, text: &str, target_x_em: f32) -> CaretHit {
        if text.is_empty() || self.glyphs.is_empty() || target_x_em.is_nan() {
            return CaretHit {
                byte_offset: 0,
                affinity: CaretAffinity::Leading,
            };
        }
        let mut visual_spans = self.cluster_spans();
        if visual_spans.is_empty() {
            return CaretHit {
                byte_offset: 0,
                affinity: CaretAffinity::Leading,
            };
        }

        // Order spans visually left-to-right.
        visual_spans.sort_by(|left, right| {
            left.visual_left_em
                .total_cmp(&right.visual_left_em)
                .then_with(|| left.byte_start.cmp(&right.byte_start))
        });

        let leftmost = visual_spans[0];
        if target_x_em <= leftmost.visual_left_em {
            return if leftmost.is_rtl {
                CaretHit {
                    byte_offset: leftmost.byte_end.min(text.len()),
                    affinity: CaretAffinity::Trailing,
                }
            } else {
                CaretHit {
                    byte_offset: leftmost.byte_start.min(text.len()),
                    affinity: CaretAffinity::Leading,
                }
            };
        }

        let rightmost = visual_spans[visual_spans.len() - 1];
        if target_x_em >= rightmost.visual_right_em {
            return if rightmost.is_rtl {
                CaretHit {
                    byte_offset: rightmost.byte_start.min(text.len()),
                    affinity: CaretAffinity::Leading,
                }
            } else {
                CaretHit {
                    byte_offset: rightmost.byte_end.min(text.len()),
                    affinity: CaretAffinity::Trailing,
                }
            };
        }

        // Find the span containing `target_x_em`, or the nearest span if `target_x_em` lands
        // inside a tiny gap between runs.
        let chosen_span = visual_spans
            .iter()
            .copied()
            .find(|span| target_x_em >= span.visual_left_em && target_x_em <= span.visual_right_em)
            .unwrap_or_else(|| {
                visual_spans
                    .iter()
                    .copied()
                    .min_by(|left, right| {
                        let left_distance = distance_to_span(target_x_em, *left);
                        let right_distance = distance_to_span(target_x_em, *right);
                        left_distance.total_cmp(&right_distance)
                    })
                    .unwrap_or(leftmost)
            });

        hit_inside_cluster_span(text, chosen_span, target_x_em)
    }

    /// Hit-test a visual X coordinate (in em units) back to a valid UTF-8 grapheme-cluster byte
    /// offset in `0..=text.len()`.
    ///
    /// Handles proportional kerning, ligature subdivision, CJK, emoji clusters, Zalgo towers,
    /// and mixed LTR/RTL bidirectional lines. Use [`Self::hit_caret_at_x_em`] when you also need
    /// [`CaretAffinity`] to disambiguate BiDi run boundaries.
    pub fn hit_byte_at_x_em(&self, text: &str, target_x_em: f32) -> usize {
        self.hit_caret_at_x_em(text, target_x_em).byte_offset
    }
}

fn distance_to_span(target_x_em: f32, span: ClusterSpan) -> f32 {
    if target_x_em < span.visual_left_em {
        span.visual_left_em - target_x_em
    } else if target_x_em > span.visual_right_em {
        target_x_em - span.visual_right_em
    } else {
        0.0
    }
}

fn snap_to_char_boundary(text: &str, byte_offset: usize) -> usize {
    let mut clamped = byte_offset.min(text.len());
    while clamped > 0 && !text.is_char_boundary(clamped) {
        clamped -= 1;
    }
    clamped
}

fn cluster_grapheme_boundaries(text: &str, span: ClusterSpan) -> Vec<usize> {
    let start = span.byte_start.min(text.len());
    let end = span.byte_end.min(text.len()).max(start);
    let mut boundaries = vec![start];
    if start < end && text.is_char_boundary(start) && text.is_char_boundary(end) {
        let cluster_slice = &text[start..end];
        let mut cursor = start;
        for grapheme in text_grapheme_clusters(cluster_slice) {
            cursor += grapheme.len();
            boundaries.push(cursor);
        }
    } else if end > start {
        boundaries.push(end);
    }
    boundaries
}

fn subdivide_cluster_caret_x_em(text: &str, span: ClusterSpan, byte_offset: usize) -> f32 {
    let boundaries = cluster_grapheme_boundaries(text, span);
    let grapheme_count = boundaries.len().saturating_sub(1);
    if grapheme_count <= 1 {
        return span.logical_start_x_em();
    }
    // Snap any mid-grapheme offset backward to its containing grapheme's start boundary.
    let grapheme_index = boundaries
        .iter()
        .take(grapheme_count)
        .rposition(|&boundary| boundary <= byte_offset)
        .unwrap_or(0);
    let fraction = (grapheme_index as f32) / (grapheme_count as f32);
    if span.is_rtl {
        span.visual_right_em - span.width_em() * fraction
    } else {
        span.visual_left_em + span.width_em() * fraction
    }
}

fn hit_inside_cluster_span(text: &str, span: ClusterSpan, target_x_em: f32) -> CaretHit {
    let boundaries = cluster_grapheme_boundaries(text, span);
    let grapheme_count = boundaries.len().saturating_sub(1).max(1);
    let width_em = span.width_em();
    let visual_fraction = if width_em > 1e-6 {
        ((target_x_em - span.visual_left_em) / width_em).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let logical_fraction = if span.is_rtl {
        1.0 - visual_fraction
    } else {
        visual_fraction
    };
    let scaled_position = logical_fraction * grapheme_count as f32;
    let slot_index = (scaled_position.round() as usize).min(boundaries.len() - 1);
    let affinity = if slot_index == boundaries.len() - 1 {
        CaretAffinity::Trailing
    } else if slot_index == 0 || scaled_position >= slot_index as f32 {
        CaretAffinity::Leading
    } else {
        CaretAffinity::Trailing
    };
    CaretHit {
        byte_offset: boundaries[slot_index],
        affinity,
    }
}

/// Wrap `text` into visual lines fitting within `max_width_em` in linear O(N) time using the
/// paragraph's shaped advances, slicing safely across `!is_unsafe_to_break` boundaries and
/// locally re-shaping only emitted lines and unsafe-to-break transitions.
pub(crate) fn wrap_lines_em(
    shaper: &mut TextShaper,
    font_source: &impl ShaperFontSource,
    family_key: ShapingFamilyKey,
    text: &str,
    max_width_em: f32,
    options: &ShapingOptions,
) -> Vec<WrappedTextLineEm> {
    if text.is_empty() {
        return vec![WrappedTextLineEm {
            byte_range: 0..0,
            width_em: 0.0,
        }];
    }

    let mut wrapped_lines = Vec::new();
    let mut paragraph_start = 0usize;
    let bytes = text.as_bytes();

    while paragraph_start <= text.len() {
        let relative_newline = bytes[paragraph_start..]
            .iter()
            .position(|&byte| byte == b'\n');
        let (paragraph_end, next_paragraph_start) = match relative_newline {
            Some(offset) => {
                let raw_end = paragraph_start + offset;
                let trimmed_cr_end = if raw_end > paragraph_start && bytes[raw_end - 1] == b'\r' {
                    raw_end - 1
                } else {
                    raw_end
                };
                (trimmed_cr_end, raw_end + 1)
            }
            None => (text.len(), text.len() + 1),
        };

        wrap_single_paragraph_em(
            shaper,
            font_source,
            family_key,
            text,
            paragraph_start..paragraph_end,
            max_width_em,
            options,
            &mut wrapped_lines,
        );

        if next_paragraph_start > text.len() {
            break;
        }
        paragraph_start = next_paragraph_start;
    }

    wrapped_lines
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal paragraph-wrapping helper passing shaper context and output buffer cleanly"
)]
fn wrap_single_paragraph_em(
    shaper: &mut TextShaper,
    font_source: &impl ShaperFontSource,
    family_key: ShapingFamilyKey,
    full_text: &str,
    paragraph_range: Range<usize>,
    max_width_em: f32,
    options: &ShapingOptions,
    out_lines: &mut Vec<WrappedTextLineEm>,
) {
    let paragraph_text = &full_text[paragraph_range.clone()];
    if paragraph_text.is_empty() {
        out_lines.push(WrappedTextLineEm {
            byte_range: paragraph_range,
            width_em: 0.0,
        });
        return;
    }

    let full_shaped = shaper.shape_line(font_source, family_key, paragraph_text, options);
    if max_width_em == f32::INFINITY {
        out_lines.push(WrappedTextLineEm {
            byte_range: paragraph_range,
            width_em: full_shaped.total_advance_em,
        });
        return;
    }

    // Zero, negative, or NaN budgets emit one grapheme cluster per line with guaranteed forward
    // progress, matching `glyph-ui::TextMeasure::wrap_lines`.
    if max_width_em.is_nan() || max_width_em <= 0.0 {
        let mut cursor = 0usize;
        for grapheme in text_grapheme_clusters(paragraph_text) {
            let cluster_start = cursor;
            cursor += grapheme.len();
            let cluster_width_em = shaper
                .shape_line(
                    font_source,
                    family_key,
                    &paragraph_text[cluster_start..cursor],
                    options,
                )
                .total_advance_em;
            out_lines.push(WrappedTextLineEm {
                byte_range: (paragraph_range.start + cluster_start)
                    ..(paragraph_range.start + cursor),
                width_em: cluster_width_em,
            });
        }
        return;
    }

    let effective_budget_em = max_width_em + FIT_SLACK_EM;
    if full_shaped.total_advance_em <= effective_budget_em {
        out_lines.push(WrappedTextLineEm {
            byte_range: paragraph_range,
            width_em: full_shaped.total_advance_em,
        });
        return;
    }

    // Collect grapheme boundaries relative to `paragraph_text` (`0..=paragraph_text.len()`).
    let mut grapheme_boundaries: Vec<usize> = Vec::with_capacity(paragraph_text.len() + 1);
    grapheme_boundaries.push(0);
    let mut cursor = 0usize;
    for grapheme in text_grapheme_clusters(paragraph_text) {
        cursor += grapheme.len();
        grapheme_boundaries.push(cursor);
    }

    let paragraph_spans = full_shaped.cluster_spans();
    let paragraph_has_rtl = full_shaped.has_rtl;

    // Precompute O(N) cumulative logical span widths in `f64` (plus exact integer font-unit
    // prefixes when every glyph shares a uniform `units_per_em`) so remaining-suffix checks, BiDi
    // upper bounds, and O(1) safe-break line slicing avoid re-shaping — bit-for-bit exact with
    // `TextShaper::shape_line` on uniform-`units_per_em` paragraphs, and `f64`-accumulated
    // fallback across mixed-`units_per_em` or emoji paragraphs.
    let mut logical_prefix_width_em: Vec<f64> = Vec::with_capacity(paragraph_spans.len() + 1);
    logical_prefix_width_em.push(0.0_f64);
    let mut running_width_f64 = 0.0_f64;
    for span in &paragraph_spans {
        running_width_f64 += f64::from(span.width_em());
        logical_prefix_width_em.push(running_width_f64);
    }
    let total_logical_width_em = *logical_prefix_width_em.last().unwrap_or(&0.0);
    let exact_span_font_units =
        build_exact_span_font_unit_prefixes(&full_shaped, &paragraph_spans, font_source);

    let mut line_start_index = 0usize;
    let mut span_cursor = 0usize;
    let last_boundary_index = grapheme_boundaries.len() - 1;

    while line_start_index < last_boundary_index {
        let line_start_byte = grapheme_boundaries[line_start_index];

        // Advance `span_cursor` monotonically forward to the first span covering `line_start_byte`.
        while span_cursor < paragraph_spans.len()
            && paragraph_spans[span_cursor].byte_end <= line_start_byte
        {
            span_cursor += 1;
        }

        // O(1) remaining-suffix check: slice directly when the remaining suffix fits on a safe
        // LTR boundary, and only re-shape the remaining suffix when its precomputed width estimate
        // is close enough to `effective_budget_em` that its length is O(line_len).
        let estimated_remaining_em =
            (total_logical_width_em - logical_prefix_width_em[span_cursor]).max(0.0) as f32;
        if line_start_byte > 0 && estimated_remaining_em <= effective_budget_em * 1.25 + 1.0 {
            if let Some(exact_remaining_em) = slice_safe_ltr_width_em(
                &paragraph_spans,
                &logical_prefix_width_em,
                exact_span_font_units.as_ref(),
                paragraph_has_rtl,
                span_cursor,
                line_start_byte,
                paragraph_text.len(),
                paragraph_text.len(),
            ) {
                if exact_remaining_em <= effective_budget_em {
                    out_lines.push(WrappedTextLineEm {
                        byte_range: (paragraph_range.start + line_start_byte)..paragraph_range.end,
                        width_em: exact_remaining_em,
                    });
                    break;
                }
            } else {
                let remaining_slice = &paragraph_text[line_start_byte..];
                let remaining_shaped =
                    shaper.shape_line(font_source, family_key, remaining_slice, options);
                if remaining_shaped.total_advance_em <= effective_budget_em {
                    out_lines.push(WrappedTextLineEm {
                        byte_range: (paragraph_range.start + line_start_byte)..paragraph_range.end,
                        width_em: remaining_shaped.total_advance_em,
                    });
                    break;
                }
            }
        }

        let estimated_fit_index = estimate_fitting_grapheme_index(
            paragraph_text,
            &grapheme_boundaries,
            line_start_index,
            span_cursor,
            effective_budget_em,
            &paragraph_spans,
            &logical_prefix_width_em,
            paragraph_has_rtl,
            shaper,
            font_source,
            family_key,
            options,
        );

        // Prefer breaking at the rightmost word break opportunity `<= estimated_fit_index`.
        let word_break = find_last_word_break(
            paragraph_text,
            &grapheme_boundaries,
            line_start_index,
            estimated_fit_index,
        );

        let (mut chosen_end_index, mut next_start_index) = match word_break {
            Some((trimmed_end_index, resume_index)) => (trimmed_end_index, resume_index),
            None => {
                let fallback_end = estimated_fit_index.max(line_start_index + 1);
                (fallback_end, fallback_end)
            }
        };

        // O(1) slice fast path: in pure LTR, when BOTH `line_start_byte` and `chosen_end_byte`
        // sit on clean `!is_unsafe_to_break` cluster boundaries, read the exact line width
        // straight from the already-shaped paragraph without re-shaping! Only call HarfBuzz on
        // the short slice when a break crosses an `is_unsafe_to_break` cluster or BiDi run.
        let mut chosen_end_byte = grapheme_boundaries[chosen_end_index];
        let mut measured_width_em = slice_safe_ltr_width_em(
            &paragraph_spans,
            &logical_prefix_width_em,
            exact_span_font_units.as_ref(),
            paragraph_has_rtl,
            span_cursor,
            line_start_byte,
            chosen_end_byte,
            paragraph_text.len(),
        )
        .unwrap_or_else(|| {
            shaper
                .shape_line(
                    font_source,
                    family_key,
                    &paragraph_text[line_start_byte..chosen_end_byte],
                    options,
                )
                .total_advance_em
        });

        while measured_width_em > effective_budget_em && chosen_end_index > line_start_index + 1 {
            if let Some((earlier_end, earlier_resume)) = find_last_word_break(
                paragraph_text,
                &grapheme_boundaries,
                line_start_index,
                chosen_end_index - 1,
            ) {
                chosen_end_index = earlier_end;
                next_start_index = earlier_resume;
            } else {
                chosen_end_index -= 1;
                next_start_index = chosen_end_index;
            }
            chosen_end_byte = grapheme_boundaries[chosen_end_index];
            measured_width_em = slice_safe_ltr_width_em(
                &paragraph_spans,
                &logical_prefix_width_em,
                exact_span_font_units.as_ref(),
                paragraph_has_rtl,
                span_cursor,
                line_start_byte,
                chosen_end_byte,
                paragraph_text.len(),
            )
            .unwrap_or_else(|| {
                shaper
                    .shape_line(
                        font_source,
                        family_key,
                        &paragraph_text[line_start_byte..chosen_end_byte],
                        options,
                    )
                    .total_advance_em
            });
        }

        out_lines.push(WrappedTextLineEm {
            byte_range: (paragraph_range.start + line_start_byte)
                ..(paragraph_range.start + chosen_end_byte),
            width_em: measured_width_em,
        });

        line_start_index = next_start_index.max(line_start_index + 1);
    }
}

struct ExactSpanFontUnits {
    units_per_em: u16,
    prefix_font_units: Vec<i64>,
}

/// Recover exact cumulative integer font-unit advances per cluster span when every glyph in
/// `shaped_line` shares a single `units_per_em`, enabling bit-for-bit exact O(1) safe slicing.
fn build_exact_span_font_unit_prefixes(
    shaped_line: &ShapedLine,
    spans: &[ClusterSpan],
    font_source: &impl ShaperFontSource,
) -> Option<ExactSpanFontUnits> {
    if shaped_line.has_rtl || shaped_line.glyphs.is_empty() {
        return None;
    }
    let mut uniform_units_per_em: Option<u16> = None;
    let mut prefix_font_units = Vec::with_capacity(spans.len() + 1);
    prefix_font_units.push(0i64);

    let mut glyph_index = 0usize;
    let mut running_font_units = 0i64;
    for span in spans {
        while glyph_index < shaped_line.glyphs.len()
            && shaped_line.glyphs[glyph_index].cluster_byte_start == span.byte_start
            && shaped_line.glyphs[glyph_index].is_rtl == span.is_rtl
        {
            let glyph = &shaped_line.glyphs[glyph_index];
            let crate::ShapedGlyphKind::Outline { font_index, .. } = glyph.kind else {
                return None;
            };
            let record_units_per_em = font_source.font_face(font_index)?.units_per_em.max(1);
            match uniform_units_per_em {
                None => uniform_units_per_em = Some(record_units_per_em),
                Some(existing) if existing == record_units_per_em => {}
                Some(_) => return None,
            }
            let units_per_em_f64 = f64::from(record_units_per_em);
            let recovered_advance = (f64::from(glyph.advance_em) * units_per_em_f64).round() as i64;
            if ((recovered_advance as f64 / units_per_em_f64) as f32).to_bits()
                != glyph.advance_em.to_bits()
            {
                return None;
            }
            running_font_units += recovered_advance;
            glyph_index += 1;
        }
        prefix_font_units.push(running_font_units);
    }

    if glyph_index != shaped_line.glyphs.len() {
        return None;
    }
    Some(ExactSpanFontUnits {
        units_per_em: uniform_units_per_em?,
        prefix_font_units,
    })
}

/// If `line_start_byte..line_end_byte` sits on provably safe (`!is_unsafe_to_break`) cluster
/// boundaries in a pure-LTR shaped paragraph, return its exact em advance in O(log line_spans)
/// without re-invoking HarfBuzz.
#[expect(
    clippy::too_many_arguments,
    reason = "safe-break O(1) slicer reads spans, prefix arrays, and line boundary offsets"
)]
fn slice_safe_ltr_width_em(
    paragraph_spans: &[ClusterSpan],
    logical_prefix_width_em: &[f64],
    exact_font_units: Option<&ExactSpanFontUnits>,
    paragraph_has_rtl: bool,
    span_cursor: usize,
    line_start_byte: usize,
    line_end_byte: usize,
    paragraph_len: usize,
) -> Option<f32> {
    if paragraph_has_rtl || span_cursor >= paragraph_spans.len() {
        return None;
    }
    let first_span = paragraph_spans[span_cursor];
    if first_span.byte_start != line_start_byte {
        return None;
    }
    if line_start_byte > 0 && first_span.is_unsafe_to_break {
        return None;
    }

    let end_span_index = if line_end_byte == paragraph_len {
        paragraph_spans.len()
    } else {
        let relative =
            paragraph_spans[span_cursor..].partition_point(|span| span.byte_start < line_end_byte);
        let index = span_cursor + relative;
        let boundary_span = *paragraph_spans.get(index)?;
        if boundary_span.byte_start != line_end_byte || boundary_span.is_unsafe_to_break {
            return None;
        }
        index
    };

    if let Some(exact) = exact_font_units {
        let delta_font_units =
            exact.prefix_font_units[end_span_index] - exact.prefix_font_units[span_cursor];
        return Some((delta_font_units.max(0) as f64 / f64::from(exact.units_per_em)) as f32);
    }

    Some(
        (logical_prefix_width_em[end_span_index] - logical_prefix_width_em[span_cursor]).max(0.0)
            as f32,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal O(line_len) width estimator over monotonic span cursor and local bounded search"
)]
fn estimate_fitting_grapheme_index(
    paragraph_text: &str,
    grapheme_boundaries: &[usize],
    line_start_index: usize,
    span_cursor: usize,
    effective_budget_em: f32,
    paragraph_spans: &[ClusterSpan],
    logical_prefix_width_em: &[f64],
    paragraph_has_rtl: bool,
    shaper: &mut TextShaper,
    font_source: &impl ShaperFontSource,
    family_key: ShapingFamilyKey,
    options: &ShapingOptions,
) -> usize {
    let line_start_byte = grapheme_boundaries[line_start_index];
    let last_index = grapheme_boundaries.len() - 1;

    // Scan forward monotonically from `span_cursor` (O(line_spans)) to estimate the rightmost
    // cluster fitting within `effective_budget_em`.
    let mut best_fit_byte = line_start_byte;
    let mut saw_unsafe_near_boundary = false;

    if !paragraph_has_rtl && span_cursor < paragraph_spans.len() {
        let start_logical_width_em = logical_prefix_width_em[span_cursor];
        if paragraph_spans[span_cursor].byte_start < line_start_byte
            || (line_start_byte > 0 && paragraph_spans[span_cursor].is_unsafe_to_break)
        {
            saw_unsafe_near_boundary = true;
        }
        for (offset, span) in paragraph_spans[span_cursor..].iter().enumerate() {
            let prefix_width_em = (logical_prefix_width_em[span_cursor + offset + 1]
                - start_logical_width_em)
                .max(0.0) as f32;
            if prefix_width_em <= effective_budget_em {
                best_fit_byte = span.byte_end;
                saw_unsafe_near_boundary = span.is_unsafe_to_break;
            } else {
                saw_unsafe_near_boundary |= span.is_unsafe_to_break;
                break;
            }
        }
    } else if span_cursor < paragraph_spans.len() {
        let start_logical_width_em = logical_prefix_width_em[span_cursor];
        for (offset, span) in paragraph_spans[span_cursor..].iter().enumerate() {
            let prefix_width_em = (logical_prefix_width_em[span_cursor + offset + 1]
                - start_logical_width_em)
                .max(0.0) as f32;
            if prefix_width_em <= effective_budget_em {
                best_fit_byte = span.byte_end;
            } else {
                break;
            }
        }
    }

    let estimated_index = line_start_index
        + grapheme_boundaries[line_start_index..]
            .partition_point(|&boundary| boundary <= best_fit_byte)
            .saturating_sub(1);

    // Pure-LTR fast path when both endpoints sit on `!is_unsafe_to_break` boundaries: zero extra
    // HarfBuzz probes needed!
    if !paragraph_has_rtl && !saw_unsafe_near_boundary && estimated_index > line_start_index {
        return estimated_index.min(last_index);
    }

    // Bounded local search around `estimated_index`: NEVER probe all the way to `last_index`
    // (the end of a giant paragraph); use exponential stepping from the estimate so every probe
    // stays O(line_len)!
    let probe_index = estimated_index.clamp(line_start_index + 1, last_index);
    let probe_width_em = shaper
        .shape_line(
            font_source,
            family_key,
            &paragraph_text[line_start_byte..grapheme_boundaries[probe_index]],
            options,
        )
        .total_advance_em;

    let (mut low_index, mut high_index, mut best_index) = if probe_width_em <= effective_budget_em {
        if probe_index == last_index {
            return last_index;
        }
        let mut lower = probe_index;
        let mut upper = last_index;
        let mut step = 1usize;
        while lower + step <= last_index {
            let candidate = (lower + step).min(last_index);
            let candidate_width_em = shaper
                .shape_line(
                    font_source,
                    family_key,
                    &paragraph_text[line_start_byte..grapheme_boundaries[candidate]],
                    options,
                )
                .total_advance_em;
            if candidate_width_em <= effective_budget_em {
                lower = candidate;
                if lower == last_index {
                    return last_index;
                }
                step = step.saturating_mul(2);
            } else {
                upper = candidate.saturating_sub(1);
                break;
            }
        }
        (lower + 1, upper, lower)
    } else if probe_index == line_start_index + 1 {
        return line_start_index + 1;
    } else {
        (line_start_index + 1, probe_index - 1, line_start_index + 1)
    };

    while low_index <= high_index {
        let mid_index = low_index + (high_index - low_index) / 2;
        let end_byte = grapheme_boundaries[mid_index];
        let width_em = shaper
            .shape_line(
                font_source,
                family_key,
                &paragraph_text[line_start_byte..end_byte],
                options,
            )
            .total_advance_em;
        if width_em <= effective_budget_em {
            best_index = mid_index;
            low_index = mid_index + 1;
        } else {
            if mid_index == line_start_index + 1 {
                break;
            }
            high_index = mid_index - 1;
        }
    }

    best_index
}

/// Find the rightmost word break opportunity in `(line_start_index..=max_end_index]`.
///
/// Returns `Some((trimmed_line_end_index, next_line_start_index))` where trailing ASCII/Unicode
/// whitespace that caused the wrap is trimmed from the ended line and skipped on the next line.
/// Runs strictly in O(`max_end_index - line_start_index` + consumed whitespace run) even on
/// all-whitespace paragraphs (never re-scanning a whitespace prefix backwards).
fn find_last_word_break(
    paragraph_text: &str,
    grapheme_boundaries: &[usize],
    line_start_index: usize,
    max_end_index: usize,
) -> Option<(usize, usize)> {
    let last_index = grapheme_boundaries.len() - 1;
    // Check if the grapheme immediately AFTER `max_end_index` is whitespace — if so, the word
    // ending at `max_end_index` fits cleanly and the whitespace run is the break point!
    if max_end_index < last_index {
        let next_grapheme = &paragraph_text
            [grapheme_boundaries[max_end_index]..grapheme_boundaries[max_end_index + 1]];
        if is_wrap_whitespace(next_grapheme) {
            let trimmed_end = trim_trailing_whitespace_index(
                paragraph_text,
                grapheme_boundaries,
                line_start_index,
                max_end_index,
            );
            if trimmed_end == line_start_index {
                // Entire `[line_start_index..max_end_index]` is whitespace: no word break exists.
                return None;
            }
            let resume_index = skip_forward_whitespace_index(
                paragraph_text,
                grapheme_boundaries,
                max_end_index + 1,
                last_index,
            );
            return Some((trimmed_end, resume_index));
        }
    }

    // Scan backward within `(line_start_index..max_end_index]` for the rightmost whitespace run.
    let mut index = max_end_index;
    while index > line_start_index {
        let grapheme = &paragraph_text[grapheme_boundaries[index - 1]..grapheme_boundaries[index]];
        if is_wrap_whitespace(grapheme) {
            let trimmed_end = trim_trailing_whitespace_index(
                paragraph_text,
                grapheme_boundaries,
                line_start_index,
                index - 1,
            );
            if trimmed_end == line_start_index {
                // Every remaining grapheme down to `line_start_index` is whitespace: stop immediately
                // instead of re-scanning the same whitespace prefix O(N^2) times.
                return None;
            }
            let resume_index = skip_forward_whitespace_index(
                paragraph_text,
                grapheme_boundaries,
                index,
                last_index,
            );
            return Some((trimmed_end, resume_index));
        }
        index -= 1;
    }

    None
}

fn skip_forward_whitespace_index(
    paragraph_text: &str,
    grapheme_boundaries: &[usize],
    mut resume_index: usize,
    last_index: usize,
) -> usize {
    while resume_index < last_index {
        let candidate = &paragraph_text
            [grapheme_boundaries[resume_index]..grapheme_boundaries[resume_index + 1]];
        if is_wrap_whitespace(candidate) {
            resume_index += 1;
        } else {
            break;
        }
    }
    resume_index
}

fn trim_trailing_whitespace_index(
    paragraph_text: &str,
    grapheme_boundaries: &[usize],
    line_start_index: usize,
    mut end_index: usize,
) -> usize {
    while end_index > line_start_index {
        let grapheme =
            &paragraph_text[grapheme_boundaries[end_index - 1]..grapheme_boundaries[end_index]];
        if is_wrap_whitespace(grapheme) {
            end_index -= 1;
        } else {
            break;
        }
    }
    end_index
}

#[inline]
fn is_wrap_whitespace(grapheme: &str) -> bool {
    let mut chars = grapheme.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    chars.next().is_none() && (first == ' ' || first == '\t')
}

/// Truncate `text` to the longest grapheme-aligned prefix plus `"…"` (`U+2026`) whose exact
/// shaped advance width fits within `max_width_em` (with `FIT_SLACK_EM` rounding tolerance).
pub(crate) fn truncate_with_ellipsis_em<'a>(
    shaper: &mut TextShaper,
    font_source: &impl ShaperFontSource,
    family_key: ShapingFamilyKey,
    text: &'a str,
    max_width_em: f32,
    options: &ShapingOptions,
) -> Cow<'a, str> {
    if text.is_empty() || max_width_em == f32::INFINITY {
        return Cow::Borrowed(text);
    }
    if max_width_em.is_nan() || max_width_em <= 0.0 {
        return Cow::Borrowed("");
    }

    let effective_budget_em = max_width_em + FIT_SLACK_EM;
    let full_width_em = shaper
        .shape_line(font_source, family_key, text, options)
        .total_advance_em;
    if full_width_em <= effective_budget_em {
        return Cow::Borrowed(text);
    }

    let ellipsis = "\u{2026}";
    let ellipsis_width_em = shaper
        .shape_line(font_source, family_key, ellipsis, options)
        .total_advance_em;
    if ellipsis_width_em > effective_budget_em {
        return Cow::Borrowed("");
    }

    let mut boundaries: Vec<usize> = vec![0];
    let mut cursor = 0usize;
    for grapheme in text_grapheme_clusters(text) {
        cursor += grapheme.len();
        boundaries.push(cursor);
    }

    // Binary search over grapheme prefixes `0..boundaries.len() - 1` so `prefix + "…"` fits
    // within `effective_budget_em` (accounting for kerning and broken ligatures at the cut).
    let mut low_index = 0usize;
    let mut high_index = boundaries.len().saturating_sub(2);
    let mut best_prefix_bytes = 0usize;
    let mut scratch = String::with_capacity(text.len() + ellipsis.len());

    while low_index <= high_index {
        let mid_index = low_index + (high_index - low_index) / 2;
        let prefix_bytes = boundaries[mid_index];
        scratch.clear();
        scratch.push_str(&text[..prefix_bytes]);
        scratch.push_str(ellipsis);
        let candidate_width_em = shaper
            .shape_line(font_source, family_key, &scratch, options)
            .total_advance_em;
        if candidate_width_em <= effective_budget_em {
            best_prefix_bytes = prefix_bytes;
            low_index = mid_index + 1;
        } else if mid_index == 0 {
            break;
        } else {
            high_index = mid_index - 1;
        }
    }

    if best_prefix_bytes == 0 {
        return Cow::Borrowed(ellipsis);
    }

    let raw_prefix = &text[..best_prefix_bytes];
    let trimmed_prefix = raw_prefix.trim_end();
    let final_prefix = if !trimmed_prefix.is_empty() && trimmed_prefix.len() < raw_prefix.len() {
        scratch.clear();
        scratch.push_str(trimmed_prefix);
        scratch.push_str(ellipsis);
        let trimmed_width_em = shaper
            .shape_line(font_source, family_key, &scratch, options)
            .total_advance_em;
        if trimmed_width_em <= effective_budget_em {
            trimmed_prefix
        } else {
            raw_prefix
        }
    } else {
        raw_prefix
    };

    let mut truncated = String::with_capacity(final_prefix.len() + ellipsis.len());
    truncated.push_str(final_prefix);
    truncated.push_str(ellipsis);
    Cow::Owned(truncated)
}
