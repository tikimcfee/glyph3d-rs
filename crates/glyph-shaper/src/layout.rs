//! Em-space layout helpers over [`ShapedLine`]: caret positioning (with ligature subdivision and
//! RTL geometry), click-to-caret hit-testing, word/grapheme line wrapping respecting
//! `is_unsafe_to_break`, and exact em-width ellipsis truncation.

use std::borrow::Cow;
use std::ops::Range;

use glyph_unicode::text_grapheme_clusters;

use crate::font_source::ShaperFontSource;
use crate::{ShapedLine, ShapingFamilyKey, ShapingOptions, TextShaper, WrappedTextLineEm};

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

    /// Compute the visual caret X coordinate (in em units) for logical `byte_offset` in `text`.
    ///
    /// - Non-char-boundary offsets snap backward safely to the nearest UTF-8 character boundary.
    /// - Multi-grapheme ligatures (such as `"fi"`, `"ffi"`, `"==="`, `"لا"`) subdivide
    ///   proportionally across their logical grapheme clusters.
    /// - RTL runs place logical-start carets on the right edge and advance leftward.
    pub fn caret_x_em(&self, text: &str, byte_offset: usize) -> f32 {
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

        for span in &spans {
            if clamped_offset == span.byte_start {
                return span.logical_start_x_em();
            }
            if clamped_offset > span.byte_start && clamped_offset < span.byte_end {
                return subdivide_cluster_caret_x_em(text, *span, clamped_offset);
            }
            if clamped_offset < span.byte_start {
                return span.logical_start_x_em();
            }
        }

        spans[spans.len() - 1].logical_end_x_em()
    }

    /// Hit-test a visual X coordinate (in em units) back to a valid UTF-8 grapheme-cluster byte
    /// offset in `0..=text.len()`.
    ///
    /// Handles proportional kerning, ligature subdivision, CJK, emoji clusters, Zalgo towers,
    /// and mixed LTR/RTL bidirectional lines.
    pub fn hit_byte_at_x_em(&self, text: &str, target_x_em: f32) -> usize {
        if text.is_empty() || self.glyphs.is_empty() || !target_x_em.is_finite() {
            return 0;
        }
        let mut visual_spans = self.cluster_spans();
        if visual_spans.is_empty() {
            return 0;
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
                leftmost.byte_end.min(text.len())
            } else {
                leftmost.byte_start.min(text.len())
            };
        }

        let rightmost = visual_spans[visual_spans.len() - 1];
        if target_x_em >= rightmost.visual_right_em {
            return if rightmost.is_rtl {
                rightmost.byte_start.min(text.len())
            } else {
                rightmost.byte_end.min(text.len())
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
                        let left_dist = distance_to_span(target_x_em, *left);
                        let right_dist = distance_to_span(target_x_em, *right);
                        left_dist.total_cmp(&right_dist)
                    })
                    .unwrap_or(leftmost)
            });

        hit_inside_cluster_span(text, chosen_span, target_x_em)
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
    let grapheme_index = boundaries
        .iter()
        .take(grapheme_count)
        .filter(|&&boundary| boundary < byte_offset)
        .count();
    let fraction = (grapheme_index as f32) / (grapheme_count as f32);
    if span.is_rtl {
        span.visual_right_em - span.width_em() * fraction
    } else {
        span.visual_left_em + span.width_em() * fraction
    }
}

fn hit_inside_cluster_span(text: &str, span: ClusterSpan, target_x_em: f32) -> usize {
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
    let slot_index =
        ((logical_fraction * grapheme_count as f32).round() as usize).min(boundaries.len() - 1);
    boundaries[slot_index]
}

/// Wrap `text` into visual lines fitting within `max_width_em` using true shaped advances and
/// re-shaping across `is_unsafe_to_break` boundaries (and BiDi lines).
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
    if max_width_em == f32::INFINITY
        || (max_width_em > 0.0 && full_shaped.total_advance_em <= max_width_em)
    {
        out_lines.push(WrappedTextLineEm {
            byte_range: paragraph_range,
            width_em: full_shaped.total_advance_em,
        });
        return;
    }

    // Collect grapheme boundaries relative to `paragraph_text` (`0..=paragraph_text.len()`).
    let mut grapheme_boundaries: Vec<usize> = vec![0];
    let mut cursor = 0usize;
    for grapheme in text_grapheme_clusters(paragraph_text) {
        cursor += grapheme.len();
        grapheme_boundaries.push(cursor);
    }

    // Zero, negative, or NaN budgets emit one grapheme cluster per line with guaranteed forward
    // progress, matching `glyph-ui::TextMeasure::wrap_lines`.
    if max_width_em.is_nan() || max_width_em <= 0.0 {
        for pair in grapheme_boundaries.windows(2) {
            let cluster_start = pair[0];
            let cluster_end = pair[1];
            let cluster_width_em = shaper
                .shape_line(
                    font_source,
                    family_key,
                    &paragraph_text[cluster_start..cluster_end],
                    options,
                )
                .total_advance_em;
            out_lines.push(WrappedTextLineEm {
                byte_range: (paragraph_range.start + cluster_start)
                    ..(paragraph_range.start + cluster_end),
                width_em: cluster_width_em,
            });
        }
        return;
    }

    let paragraph_spans = full_shaped.cluster_spans();
    let paragraph_has_rtl = full_shaped.has_rtl;

    let mut line_start_index = 0usize; // index into `grapheme_boundaries`
    let last_boundary_index = grapheme_boundaries.len() - 1;

    while line_start_index < last_boundary_index {
        let line_start_byte = grapheme_boundaries[line_start_index];

        // If the entire remaining suffix fits within `max_width_em`, emit it directly.
        let remaining_slice = &paragraph_text[line_start_byte..];
        let remaining_shaped = if line_start_byte == 0 {
            full_shaped.clone()
        } else {
            shaper.shape_line(font_source, family_key, remaining_slice, options)
        };
        if remaining_shaped.total_advance_em <= max_width_em {
            out_lines.push(WrappedTextLineEm {
                byte_range: (paragraph_range.start + line_start_byte)..paragraph_range.end,
                width_em: remaining_shaped.total_advance_em,
            });
            break;
        }

        // Fast upper bound from cluster spans on LTR lines (verified by exact re-shaping whenever
        // `is_unsafe_to_break` or BiDi applies, and always verified for the final emitted line).
        let estimated_fit_index = estimate_fitting_grapheme_index(
            paragraph_text,
            &grapheme_boundaries,
            line_start_index,
            max_width_em,
            &paragraph_spans,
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
                // No word break fits: fall back to grapheme-cluster break (always >= 1 grapheme).
                let fallback_end = estimated_fit_index.max(line_start_index + 1);
                (fallback_end, fallback_end)
            }
        };

        // Measure the exact shaped width of the candidate slice — critical whenever the break
        // crosses an `is_unsafe_to_break` cluster (broken ligature/kerning/cursive join) or RTL.
        let mut chosen_end_byte = grapheme_boundaries[chosen_end_index];
        let mut measured_width_em = shaper
            .shape_line(
                font_source,
                family_key,
                &paragraph_text[line_start_byte..chosen_end_byte],
                options,
            )
            .total_advance_em;

        // If re-shaping across an unsafe-to-break boundary widened the line beyond `max_width_em`
        // (for example breaking a tight ligature or kerning pair), step back cleanly until it fits.
        while measured_width_em > max_width_em && chosen_end_index > line_start_index + 1 {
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
            measured_width_em = shaper
                .shape_line(
                    font_source,
                    family_key,
                    &paragraph_text[line_start_byte..chosen_end_byte],
                    options,
                )
                .total_advance_em;
        }

        out_lines.push(WrappedTextLineEm {
            byte_range: (paragraph_range.start + line_start_byte)
                ..(paragraph_range.start + chosen_end_byte),
            width_em: measured_width_em,
        });

        line_start_index = next_start_index.max(line_start_index + 1);
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal binary-search width estimator over shaped clusters and shaper context"
)]
fn estimate_fitting_grapheme_index(
    paragraph_text: &str,
    grapheme_boundaries: &[usize],
    line_start_index: usize,
    max_width_em: f32,
    paragraph_spans: &[ClusterSpan],
    paragraph_has_rtl: bool,
    shaper: &mut TextShaper,
    font_source: &impl ShaperFontSource,
    family_key: ShapingFamilyKey,
    options: &ShapingOptions,
) -> usize {
    let line_start_byte = grapheme_boundaries[line_start_index];
    let last_index = grapheme_boundaries.len() - 1;

    // Fast path for pure LTR when no `is_unsafe_to_break` affects the prefix boundary:
    // scan cluster advances directly without binary-searching via HarfBuzz.
    if !paragraph_has_rtl {
        let origin_x_em = paragraph_spans
            .iter()
            .find(|span| span.byte_start >= line_start_byte)
            .map(|span| span.visual_left_em)
            .unwrap_or(0.0);

        let mut best_fit_byte = line_start_byte;
        let mut saw_unsafe_near_boundary = false;
        for span in paragraph_spans {
            if span.byte_end <= line_start_byte {
                continue;
            }
            let prefix_width_em = (span.visual_right_em - origin_x_em).max(0.0);
            if prefix_width_em <= max_width_em {
                best_fit_byte = span.byte_end;
                saw_unsafe_near_boundary = span.is_unsafe_to_break;
            } else {
                saw_unsafe_near_boundary |= span.is_unsafe_to_break;
                break;
            }
        }

        if !saw_unsafe_near_boundary {
            let candidate_index = grapheme_boundaries
                .partition_point(|&boundary| boundary <= best_fit_byte)
                .saturating_sub(1);
            if candidate_index > line_start_index {
                return candidate_index.min(last_index);
            }
        }
    }

    // Exact binary search over grapheme boundaries using `TextShaper::shape_line`.
    let mut low = line_start_index + 1;
    let mut high = last_index;
    let mut best = line_start_index + 1;

    while low <= high {
        let mid = low + (high - low) / 2;
        let end_byte = grapheme_boundaries[mid];
        let width_em = shaper
            .shape_line(
                font_source,
                family_key,
                &paragraph_text[line_start_byte..end_byte],
                options,
            )
            .total_advance_em;
        if width_em <= max_width_em {
            best = mid;
            low = mid + 1;
        } else {
            if mid == line_start_index + 1 {
                break;
            }
            high = mid - 1;
        }
    }

    best
}

/// Find the rightmost word break opportunity in `(line_start_index..=max_end_index]`.
///
/// Returns `Some((trimmed_line_end_index, next_line_start_index))` where trailing ASCII/Unicode
/// whitespace that caused the wrap is trimmed from the ended line and skipped on the next line.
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
            let mut resume_index = max_end_index + 1;
            while resume_index < last_index {
                let candidate = &paragraph_text
                    [grapheme_boundaries[resume_index]..grapheme_boundaries[resume_index + 1]];
                if is_wrap_whitespace(candidate) {
                    resume_index += 1;
                } else {
                    break;
                }
            }
            if trimmed_end > line_start_index {
                return Some((trimmed_end, resume_index));
            }
        }
    }

    // Scan backward within `(line_start_index..max_end_index]` for a whitespace break.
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
            if trimmed_end > line_start_index {
                return Some((trimmed_end, index));
            }
        }
        index -= 1;
    }

    None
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
/// shaped advance width is `<= max_width_em`.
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

    let full_width_em = shaper
        .shape_line(font_source, family_key, text, options)
        .total_advance_em;
    if full_width_em <= max_width_em {
        return Cow::Borrowed(text);
    }

    let ellipsis = "\u{2026}";
    let ellipsis_width_em = shaper
        .shape_line(font_source, family_key, ellipsis, options)
        .total_advance_em;
    if ellipsis_width_em > max_width_em {
        return Cow::Borrowed("");
    }

    let mut boundaries: Vec<usize> = vec![0];
    let mut cursor = 0usize;
    for grapheme in text_grapheme_clusters(text) {
        cursor += grapheme.len();
        boundaries.push(cursor);
    }

    // Binary search over grapheme prefixes `0..boundaries.len() - 1` so `prefix + "…"` fits
    // strictly within `max_width_em` (accounting for kerning and broken ligatures at the cut).
    let mut low = 0usize;
    let mut high = boundaries.len().saturating_sub(2);
    let mut best_prefix_bytes = 0usize;
    let mut scratch = String::with_capacity(text.len() + ellipsis.len());

    while low <= high {
        let mid = low + (high - low) / 2;
        let prefix_bytes = boundaries[mid];
        scratch.clear();
        scratch.push_str(&text[..prefix_bytes]);
        scratch.push_str(ellipsis);
        let candidate_width_em = shaper
            .shape_line(font_source, family_key, &scratch, options)
            .total_advance_em;
        if candidate_width_em <= max_width_em {
            best_prefix_bytes = prefix_bytes;
            low = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            high = mid - 1;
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
        if trimmed_width_em <= max_width_em {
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
