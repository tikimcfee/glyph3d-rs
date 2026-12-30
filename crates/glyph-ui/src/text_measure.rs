//! Zero-font-dependency text style and layout measurement protocol for `glyph-ui`.
//!
//! Defines the crate boundary between `glyph-ui` (pure UI layout and draw IR, depending only on
//! `glyph-unicode` + `serde` + `serde_json`) and font shaping backends (`glyph-shaper`,
//! `glyph-compose`):
//!
//! - [`FontRole`], [`FontWeight`], and [`TextStyle`] describe typography intent cleanly without
//!   exposing any font-loading crate types.
//! - [`TextMeasure`] abstracts width measurement, caret positioning, click hit-testing, word and
//!   grapheme line wrapping, and ellipsis truncation so panels can measure either monospace cell
//!   advances ([`MonospaceMeasure`]) or shaped proportional runs through one cohesive interface.
//! - [`MonospaceMeasure`] implements [`TextMeasure`] using `glyph-unicode` display widths and a
//!   fixed `character_aspect`, matching existing `glyph-ui` measurement bit-for-bit.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::ops::Range;

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::display_width::{display_width, grapheme_clusters};
use crate::draw::{cols_width, fit_text, join_prefix_str, text_width};
use crate::layout::clean_non_neg;
use crate::theme::{ThemeTokens, DEFAULT_UI_CHAR_ASPECT};

/// Minimum OpenType `wght` coordinate supported by [`FontWeight`].
pub const MIN_FONT_WEIGHT: u16 = 100;

/// Maximum OpenType `wght` coordinate supported by [`FontWeight`].
pub const MAX_FONT_WEIGHT: u16 = 900;

/// Default logical pixel size used by [`TextStyle::default`].
pub const DEFAULT_TEXT_STYLE_FONT_SIZE_PX: f32 = 13.0;

/// Tolerance (in logical pixels) matching `glyph-ui::draw::fit_text` and `ThemeTokens::cols_in`
/// so a line whose measured width equals `max_width_px` fits without spurious wrapping or
/// truncation from floating-point rounding.
const FIT_SLACK_PX: f32 = 0.01;

/// Semantic font family role for a UI text run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FontRole {
    /// Fixed-advance monospace font (code, terminals, tabular numbers, identifiers).
    #[default]
    Monospace,
    /// Proportional UI sans-serif font (labels, headings, prose, controls).
    ProportionalSans,
}

impl FontRole {
    /// Returns `true` when this role is the default ([`FontRole::Monospace`]).
    #[inline]
    #[must_use]
    pub const fn is_default(&self) -> bool {
        matches!(self, Self::Monospace)
    }
}

/// OpenType optical weight (`wght` axis in `100..=900`), supporting canonical UI tiers as well
/// as arbitrary numeric optical weights for variable fonts.
///
/// Equality, ordering, and hashing operate on the clamped numeric weight returned by
/// [`Self::as_u16`], so `FontWeight::Regular == FontWeight::Numeric(400)`.
#[derive(Clone, Copy, Debug, Default)]
pub enum FontWeight {
    /// Standard body weight (`wght = 400`).
    #[default]
    Regular,
    /// Slightly emphasized weight (`wght = 500`).
    Medium,
    /// Subheading / strong label weight (`wght = 600`).
    SemiBold,
    /// Bold emphasis weight (`wght = 700`).
    Bold,
    /// Custom numeric OpenType `wght` coordinate (clamped to `100..=900` by [`Self::as_u16`]).
    Numeric(u16),
}

impl FontWeight {
    /// Construct a canonical [`FontWeight`] from an integer OpenType `wght` coordinate, clamping
    /// to [`MIN_FONT_WEIGHT`]..=[`MAX_FONT_WEIGHT`] (`100..=900`).
    #[inline]
    #[must_use]
    pub const fn from_u16(weight: u16) -> Self {
        let clamped = clamp_weight_u16(weight);
        match clamped {
            400 => Self::Regular,
            500 => Self::Medium,
            600 => Self::SemiBold,
            700 => Self::Bold,
            other => Self::Numeric(other),
        }
    }

    /// Construct a canonical [`FontWeight`] from a floating-point OpenType `wght` value.
    /// Non-finite values fall back to [`FontWeight::Regular`].
    #[inline]
    #[must_use]
    pub fn from_f32(weight: f32) -> Self {
        if !weight.is_finite() {
            return Self::Regular;
        }
        let rounded = weight
            .round()
            .clamp(f32::from(MIN_FONT_WEIGHT), f32::from(MAX_FONT_WEIGHT))
            as u16;
        Self::from_u16(rounded)
    }

    /// Numeric OpenType `wght` value in `100..=900`.
    #[inline]
    #[must_use]
    pub const fn as_u16(self) -> u16 {
        match self {
            Self::Regular => 400,
            Self::Medium => 500,
            Self::SemiBold => 600,
            Self::Bold => 700,
            Self::Numeric(weight) => clamp_weight_u16(weight),
        }
    }

    /// Numeric OpenType `wght` axis coordinate as `f32` (`100.0..=900.0`).
    #[inline]
    #[must_use]
    pub const fn as_f32(self) -> f32 {
        self.as_u16() as f32
    }

    /// Returns `true` when this weight is the default (`400`, [`FontWeight::Regular`]).
    #[inline]
    #[must_use]
    pub const fn is_default(&self) -> bool {
        self.as_u16() == 400
    }
}

#[inline]
const fn clamp_weight_u16(weight: u16) -> u16 {
    if weight < MIN_FONT_WEIGHT {
        MIN_FONT_WEIGHT
    } else if weight > MAX_FONT_WEIGHT {
        MAX_FONT_WEIGHT
    } else {
        weight
    }
}

impl PartialEq for FontWeight {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_u16() == other.as_u16()
    }
}

impl Eq for FontWeight {}

impl PartialOrd for FontWeight {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for FontWeight {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_u16().cmp(&other.as_u16())
    }
}

impl Hash for FontWeight {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_u16().hash(state);
    }
}

impl Serialize for FontWeight {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.as_u16() {
            400 => serializer.serialize_str("regular"),
            500 => serializer.serialize_str("medium"),
            600 => serializer.serialize_str("semi_bold"),
            700 => serializer.serialize_str("bold"),
            weight => serializer.serialize_u16(weight),
        }
    }
}

impl<'de> Deserialize<'de> for FontWeight {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FontWeightVisitor;

        impl Visitor<'_> for FontWeightVisitor {
            type Value = FontWeight;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(
                    formatter,
                    "a font weight name (\"regular\", \"medium\", \"semi_bold\", \"bold\") or number in {MIN_FONT_WEIGHT}..={MAX_FONT_WEIGHT}"
                )
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                match value.trim().to_ascii_lowercase().as_str() {
                    "regular" => Ok(FontWeight::Regular),
                    "medium" => Ok(FontWeight::Medium),
                    "semi_bold" | "semibold" => Ok(FontWeight::SemiBold),
                    "bold" => Ok(FontWeight::Bold),
                    other => Err(E::custom(format!("unknown font weight {other:?}"))),
                }
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
                if (u64::from(MIN_FONT_WEIGHT)..=u64::from(MAX_FONT_WEIGHT)).contains(&value) {
                    Ok(FontWeight::from_u16(value as u16))
                } else {
                    Err(E::custom(format!(
                        "font weight {value} is outside {MIN_FONT_WEIGHT}..={MAX_FONT_WEIGHT}"
                    )))
                }
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
                if (i64::from(MIN_FONT_WEIGHT)..=i64::from(MAX_FONT_WEIGHT)).contains(&value) {
                    Ok(FontWeight::from_u16(value as u16))
                } else {
                    Err(E::custom(format!(
                        "font weight {value} is outside {MIN_FONT_WEIGHT}..={MAX_FONT_WEIGHT}"
                    )))
                }
            }

            fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
                if value.is_finite()
                    && (f64::from(MIN_FONT_WEIGHT)..=f64::from(MAX_FONT_WEIGHT)).contains(&value)
                {
                    Ok(FontWeight::from_u16(value.round() as u16))
                } else {
                    Err(E::custom(format!(
                        "font weight {value} is outside {MIN_FONT_WEIGHT}..={MAX_FONT_WEIGHT}"
                    )))
                }
            }
        }

        deserializer.deserialize_any(FontWeightVisitor)
    }
}

/// Complete typographic style passed to [`TextMeasure`] queries.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TextStyle {
    /// Semantic font family role (monospace vs. proportional sans-serif).
    pub role: FontRole,
    /// OpenType optical weight (`wght` axis).
    pub weight: FontWeight,
    /// Whether italic styling is requested.
    pub italic: bool,
    /// Requested text size in logical pixels.
    pub font_size_px: f32,
}

impl Default for TextStyle {
    #[inline]
    fn default() -> Self {
        Self {
            role: FontRole::Monospace,
            weight: FontWeight::Regular,
            italic: false,
            font_size_px: DEFAULT_TEXT_STYLE_FONT_SIZE_PX,
        }
    }
}

impl TextStyle {
    /// Construct a default upright regular monospace style at `font_size_px`.
    #[inline]
    #[must_use]
    pub const fn monospace(font_size_px: f32) -> Self {
        Self {
            role: FontRole::Monospace,
            weight: FontWeight::Regular,
            italic: false,
            font_size_px,
        }
    }

    /// Construct an upright regular proportional sans-serif style at `font_size_px`.
    #[inline]
    #[must_use]
    pub const fn proportional_sans(font_size_px: f32) -> Self {
        Self {
            role: FontRole::ProportionalSans,
            weight: FontWeight::Regular,
            italic: false,
            font_size_px,
        }
    }

    /// Override [`Self::role`].
    #[inline]
    #[must_use]
    pub const fn with_role(mut self, role: FontRole) -> Self {
        self.role = role;
        self
    }

    /// Override [`Self::weight`].
    #[inline]
    #[must_use]
    pub const fn with_weight(mut self, weight: FontWeight) -> Self {
        self.weight = weight;
        self
    }

    /// Override [`Self::italic`].
    #[inline]
    #[must_use]
    pub const fn with_italic(mut self, italic: bool) -> Self {
        self.italic = italic;
        self
    }

    /// Override [`Self::font_size_px`].
    #[inline]
    #[must_use]
    pub const fn with_font_size_px(mut self, font_size_px: f32) -> Self {
        self.font_size_px = font_size_px;
        self
    }

    /// Returns `true` when role, weight, and italic match the legacy upright regular monospace
    /// defaults (independent of `font_size_px`).
    #[inline]
    #[must_use]
    pub const fn is_default_monospace(&self) -> bool {
        self.role.is_default() && self.weight.is_default() && !self.italic
    }

    /// Non-negative finite font size in logical pixels (`0.0` for negative or non-finite values).
    #[inline]
    #[must_use]
    pub fn effective_font_size_px(&self) -> f32 {
        clean_non_neg(self.font_size_px)
    }
}

/// One visual line produced by [`TextMeasure::wrap_lines`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WrappedTextLine {
    /// UTF-8 byte range in the source text slice (always aligned to extended grapheme cluster
    /// boundaries, excluding any trailing hard newline `'\n'` or `"\r\n"`).
    pub byte_range: Range<usize>,
    /// Measured horizontal width of `&source[byte_range]` in logical pixels.
    pub width_px: f32,
}

impl WrappedTextLine {
    /// Borrow the UTF-8 slice covered by this wrapped line from `text`.
    #[inline]
    #[must_use]
    pub fn slice<'a>(&self, text: &'a str) -> &'a str {
        &text[self.byte_range.clone()]
    }

    /// Whether this wrapped line covers zero bytes.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.byte_range.is_empty()
    }
}

/// Font-agnostic text layout and measurement protocol shared by `glyph-ui` panels and
/// shaping/rendering backends.
///
/// Implementors must supply [`Self::measure_width`]. All remaining methods provide grapheme-safe,
/// proportional-ready default implementations that shaping backends (such as a future HarfBuzz
/// `ShapedTextMeasure`) or fast monospace backends ([`MonospaceMeasure`]) can override for
/// single-pass performance, ligature subdivision, or bidirectional text geometry.
pub trait TextMeasure {
    /// Measure the horizontal advance of `text` rendered in `style`, in logical pixels.
    fn measure_width(&self, text: &str, style: TextStyle) -> f32;

    /// Compute the horizontal caret position (in logical pixels from the start of `text`) at
    /// UTF-8 `byte_offset`.
    ///
    /// Out-of-bounds offsets clamp to `text.len()`, and offsets landing inside a UTF-8 sequence or
    /// extended grapheme cluster snap down to the cluster's starting byte boundary.
    fn caret_x_px(&self, text: &str, byte_offset: usize, style: TextStyle) -> f32 {
        let snapped_offset = floor_grapheme_boundary(text, byte_offset);
        if snapped_offset == 0 {
            return 0.0;
        }
        self.measure_width(&text[..snapped_offset], style)
    }

    /// Map a horizontal logical-pixel coordinate `x_px` relative to the start of `text` to the
    /// nearest UTF-8 grapheme boundary byte offset in `0..=text.len()`.
    ///
    /// Coordinates in the left half of a grapheme cluster map to the cluster's start; coordinates
    /// at or past its midpoint map to the cluster's end.
    fn hit_byte_at_x(&self, text: &str, x_px: f32, style: TextStyle) -> usize {
        if text.is_empty() || !x_px.is_finite() || x_px <= 0.0 {
            return 0;
        }
        let mut cluster_start_byte = 0usize;
        let mut previous_x_px = 0.0f32;
        for (cluster, _) in grapheme_clusters(text) {
            let cluster_end_byte = cluster_start_byte + cluster.len();
            let next_x_px = self.measure_width(&text[..cluster_end_byte], style);
            if next_x_px > previous_x_px {
                let midpoint_x_px = previous_x_px + (next_x_px - previous_x_px) * 0.5;
                if x_px < midpoint_x_px {
                    return cluster_start_byte;
                }
                if x_px <= next_x_px {
                    return cluster_end_byte;
                }
            }
            previous_x_px = next_x_px;
            cluster_start_byte = cluster_end_byte;
        }
        text.len()
    }

    /// Split `text` on explicit `'\n'` breaks and soft word-wrap each paragraph to fit within
    /// `max_width_px` logical pixels.
    ///
    /// - Always returns at least one line (`""` produces one empty line `0..0` with `width_px = 0.0`).
    /// - Soft word-wraps prefer whitespace boundaries and consume inter-word whitespace at the break.
    /// - Words wider than `max_width_px` break on extended grapheme cluster boundaries with
    ///   guaranteed forward progress of at least one cluster per line.
    fn wrap_lines(&self, text: &str, max_width_px: f32, style: TextStyle) -> Vec<WrappedTextLine> {
        let mut lines = Vec::new();
        for (paragraph_start, paragraph_end) in split_paragraphs(text) {
            wrap_paragraph_generic(
                self,
                text,
                paragraph_start,
                paragraph_end,
                max_width_px,
                style,
                &mut lines,
            );
        }
        debug_assert!(!lines.is_empty());
        lines
    }

    /// Return `text` unchanged (`Cow::Borrowed`) when it fits within `max_width_px` logical
    /// pixels; otherwise truncate on an extended grapheme cluster boundary, trim trailing
    /// whitespace before the cut, and append `'…'` (`U+2026`).
    ///
    /// Returns `Cow::Borrowed("")` if even `'…'` cannot fit within `max_width_px`.
    fn truncate_with_ellipsis<'a>(
        &self,
        text: &'a str,
        max_width_px: f32,
        style: TextStyle,
    ) -> Cow<'a, str> {
        if style.effective_font_size_px() <= 0.0 || !max_width_px.is_finite() {
            return Cow::Borrowed(text);
        }
        if max_width_px <= 0.0 {
            return Cow::Borrowed("");
        }
        if self.measure_width(text, style) <= max_width_px + FIT_SLACK_PX {
            return Cow::Borrowed(text);
        }
        const ELLIPSIS: &str = "…";
        if self.measure_width(ELLIPSIS, style) > max_width_px + FIT_SLACK_PX {
            return Cow::Borrowed("");
        }

        let mut best_prefix_end_byte = 0usize;
        let mut cluster_start_byte = 0usize;
        let mut candidate = String::with_capacity(text.len().min(64) + ELLIPSIS.len());

        for (cluster, _) in grapheme_clusters(text) {
            let cluster_end_byte = cluster_start_byte + cluster.len();
            candidate.clear();
            candidate.push_str(&text[..cluster_end_byte]);
            candidate.push_str(ELLIPSIS);
            if self.measure_width(&candidate, style) <= max_width_px + FIT_SLACK_PX {
                best_prefix_end_byte = cluster_end_byte;
                cluster_start_byte = cluster_end_byte;
            } else {
                break;
            }
        }

        let prefix = &text[..best_prefix_end_byte];
        let trimmed = prefix.trim_end();
        let kept = if trimmed.is_empty() { prefix } else { trimmed };
        Cow::Owned(join_prefix_str(kept, ELLIPSIS))
    }
}

/// Fixed-column monospace [`TextMeasure`] implementation backed by `glyph-unicode` display widths
/// and a single `character_aspect` (`column_advance_px / font_size_px`).
///
/// Produces bit-for-bit identical widths and ellipsis truncation to [`ThemeTokens::text_width`]
/// and [`ThemeTokens::fit`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MonospaceMeasure {
    character_aspect: f32,
}

impl Default for MonospaceMeasure {
    #[inline]
    fn default() -> Self {
        Self {
            character_aspect: DEFAULT_UI_CHAR_ASPECT,
        }
    }
}

impl MonospaceMeasure {
    /// Construct a monospace measurer with `character_aspect` (`column_advance_px / font_size_px`),
    /// falling back to [`DEFAULT_UI_CHAR_ASPECT`] when `character_aspect` is non-finite or outside
    /// `(0.1, 2.0]`.
    #[inline]
    #[must_use]
    pub fn new(character_aspect: f32) -> Self {
        let sanitized =
            if character_aspect.is_finite() && character_aspect > 0.1 && character_aspect <= 2.0 {
                character_aspect
            } else {
                DEFAULT_UI_CHAR_ASPECT
            };
        Self {
            character_aspect: sanitized,
        }
    }

    /// Construct a monospace measurer matching `theme.effective_char_aspect()`.
    #[inline]
    #[must_use]
    pub fn from_theme(theme: &ThemeTokens) -> Self {
        Self::new(theme.effective_char_aspect())
    }

    /// Effective column advance ratio (`column_advance_px / font_size_px`).
    #[inline]
    #[must_use]
    pub const fn character_aspect(self) -> f32 {
        self.character_aspect
    }

    /// Logical pixel width of one display column at `style.font_size_px`.
    #[inline]
    #[must_use]
    pub fn column_advance_px(self, style: TextStyle) -> f32 {
        cols_width(1, style.font_size_px, self.character_aspect)
    }
}

impl TextMeasure for MonospaceMeasure {
    #[inline]
    fn measure_width(&self, text: &str, style: TextStyle) -> f32 {
        text_width(text, style.font_size_px, self.character_aspect)
    }

    fn caret_x_px(&self, text: &str, byte_offset: usize, style: TextStyle) -> f32 {
        let snapped_offset = floor_grapheme_boundary(text, byte_offset);
        if snapped_offset == 0 {
            return 0.0;
        }
        text_width(
            &text[..snapped_offset],
            style.font_size_px,
            self.character_aspect,
        )
    }

    fn hit_byte_at_x(&self, text: &str, x_px: f32, style: TextStyle) -> usize {
        if text.is_empty() || !x_px.is_finite() || x_px <= 0.0 {
            return 0;
        }
        let font_size_px = style.effective_font_size_px();
        if font_size_px <= 0.0 {
            return 0;
        }
        let mut cluster_start_byte = 0usize;
        let mut cumulative_columns = 0usize;
        for (cluster, cluster_columns) in grapheme_clusters(text) {
            let cluster_end_byte = cluster_start_byte + cluster.len();
            if cluster_columns > 0 {
                let start_x_px =
                    cols_width(cumulative_columns, font_size_px, self.character_aspect);
                let end_x_px = cols_width(
                    cumulative_columns + cluster_columns,
                    font_size_px,
                    self.character_aspect,
                );
                let midpoint_x_px = start_x_px + (end_x_px - start_x_px) * 0.5;
                if x_px < midpoint_x_px {
                    return cluster_start_byte;
                }
                if x_px <= end_x_px {
                    return cluster_end_byte;
                }
            }
            cumulative_columns += cluster_columns;
            cluster_start_byte = cluster_end_byte;
        }
        text.len()
    }

    fn wrap_lines(&self, text: &str, max_width_px: f32, style: TextStyle) -> Vec<WrappedTextLine> {
        let mut lines = Vec::new();
        for (paragraph_start, paragraph_end) in split_paragraphs(text) {
            wrap_paragraph_monospace(
                text,
                paragraph_start,
                paragraph_end,
                max_width_px,
                style.font_size_px,
                self.character_aspect,
                &mut lines,
            );
        }
        debug_assert!(!lines.is_empty());
        lines
    }

    #[inline]
    fn truncate_with_ellipsis<'a>(
        &self,
        text: &'a str,
        max_width_px: f32,
        style: TextStyle,
    ) -> Cow<'a, str> {
        fit_text(
            text,
            max_width_px,
            style.font_size_px,
            self.character_aspect,
        )
    }
}

/// Snap `byte_offset` down to the greatest extended grapheme cluster boundary `<= byte_offset`
/// inside `text`. Never panics even if `byte_offset` falls inside a multi-byte UTF-8 sequence or
/// beyond `text.len()`.
fn floor_grapheme_boundary(text: &str, byte_offset: usize) -> usize {
    if byte_offset >= text.len() {
        return text.len();
    }
    let mut cluster_start_byte = 0usize;
    for (cluster, _) in grapheme_clusters(text) {
        let cluster_end_byte = cluster_start_byte + cluster.len();
        if byte_offset < cluster_end_byte {
            return cluster_start_byte;
        }
        cluster_start_byte = cluster_end_byte;
    }
    text.len()
}

/// Yield `(start_byte, end_byte)` for each `'\n'`-delimited paragraph in `text`, stripping a single
/// trailing `'\r'` from CRLF line endings. Always yields at least one paragraph.
fn split_paragraphs(text: &str) -> Vec<(usize, usize)> {
    let mut paragraphs = Vec::new();
    let mut paragraph_start = 0usize;
    for (byte_index, scalar) in text.char_indices() {
        if scalar == '\n' {
            let paragraph_end =
                if byte_index > paragraph_start && text.as_bytes()[byte_index - 1] == b'\r' {
                    byte_index - 1
                } else {
                    byte_index
                };
            paragraphs.push((paragraph_start, paragraph_end));
            paragraph_start = byte_index + 1;
        }
    }
    paragraphs.push((paragraph_start, text.len()));
    paragraphs
}

#[inline]
fn is_whitespace_cluster(cluster: &str) -> bool {
    !cluster.is_empty() && cluster.chars().all(char::is_whitespace)
}

/// Advance `start_offset` past all consecutive whitespace grapheme clusters in `paragraph`.
fn skip_leading_whitespace_clusters(paragraph: &str, mut start_offset: usize) -> usize {
    for (cluster, _) in grapheme_clusters(&paragraph[start_offset..]) {
        if is_whitespace_cluster(cluster) {
            start_offset += cluster.len();
        } else {
            break;
        }
    }
    start_offset
}

fn wrap_paragraph_generic<M: TextMeasure + ?Sized>(
    measure: &M,
    full_text: &str,
    paragraph_start: usize,
    paragraph_end: usize,
    max_width_px: f32,
    style: TextStyle,
    out_lines: &mut Vec<WrappedTextLine>,
) {
    let paragraph = &full_text[paragraph_start..paragraph_end];
    if paragraph.is_empty() {
        out_lines.push(WrappedTextLine {
            byte_range: paragraph_start..paragraph_start,
            width_px: 0.0,
        });
        return;
    }
    if max_width_px == f32::INFINITY || style.effective_font_size_px() <= 0.0 {
        out_lines.push(WrappedTextLine {
            byte_range: paragraph_start..paragraph_end,
            width_px: measure.measure_width(paragraph, style),
        });
        return;
    }

    let width_limit_px = if max_width_px.is_finite() {
        max_width_px.max(0.0)
    } else {
        0.0
    };

    let mut line_start_offset = 0usize;
    while line_start_offset < paragraph.len() {
        let remaining = &paragraph[line_start_offset..];
        let remaining_width_px = measure.measure_width(remaining, style);
        if remaining_width_px <= width_limit_px + FIT_SLACK_PX {
            out_lines.push(WrappedTextLine {
                byte_range: (paragraph_start + line_start_offset)..paragraph_end,
                width_px: remaining_width_px,
            });
            break;
        }

        let mut cursor_offset = line_start_offset;
        let mut best_fit_end_offset = line_start_offset;
        let mut best_fit_width_px = 0.0f32;
        let mut seen_non_whitespace = false;
        let mut in_break_whitespace = false;
        let mut pending_word_end_offset = line_start_offset;
        let mut pending_word_width_px = 0.0f32;
        let mut last_word_break: Option<(usize, f32, usize)> = None;

        for (cluster, _) in grapheme_clusters(remaining) {
            let cluster_end_offset = cursor_offset + cluster.len();
            let cluster_is_whitespace = is_whitespace_cluster(cluster);

            if cluster_is_whitespace {
                if seen_non_whitespace && !in_break_whitespace {
                    in_break_whitespace = true;
                    pending_word_end_offset = cursor_offset;
                    pending_word_width_px =
                        measure.measure_width(&paragraph[line_start_offset..cursor_offset], style);
                }
                if in_break_whitespace && pending_word_width_px <= width_limit_px + FIT_SLACK_PX {
                    last_word_break = Some((
                        pending_word_end_offset,
                        pending_word_width_px,
                        cluster_end_offset,
                    ));
                }
            } else {
                seen_non_whitespace = true;
                in_break_whitespace = false;
            }

            let candidate_width_px =
                measure.measure_width(&paragraph[line_start_offset..cluster_end_offset], style);
            if candidate_width_px <= width_limit_px + FIT_SLACK_PX {
                best_fit_end_offset = cluster_end_offset;
                best_fit_width_px = candidate_width_px;
                cursor_offset = cluster_end_offset;
            } else {
                if best_fit_end_offset == line_start_offset {
                    best_fit_end_offset = cluster_end_offset;
                    best_fit_width_px = candidate_width_px;
                }
                break;
            }
        }

        if let Some((line_end_offset, line_width_px, next_line_start_offset)) = last_word_break {
            out_lines.push(WrappedTextLine {
                byte_range: (paragraph_start + line_start_offset)
                    ..(paragraph_start + line_end_offset),
                width_px: line_width_px,
            });
            line_start_offset = skip_leading_whitespace_clusters(paragraph, next_line_start_offset);
        } else {
            debug_assert!(best_fit_end_offset > line_start_offset);
            out_lines.push(WrappedTextLine {
                byte_range: (paragraph_start + line_start_offset)
                    ..(paragraph_start + best_fit_end_offset),
                width_px: best_fit_width_px,
            });
            line_start_offset = best_fit_end_offset;
        }
    }
}

fn wrap_paragraph_monospace(
    full_text: &str,
    paragraph_start: usize,
    paragraph_end: usize,
    max_width_px: f32,
    font_size_px: f32,
    character_aspect: f32,
    out_lines: &mut Vec<WrappedTextLine>,
) {
    let paragraph = &full_text[paragraph_start..paragraph_end];
    if paragraph.is_empty() {
        out_lines.push(WrappedTextLine {
            byte_range: paragraph_start..paragraph_start,
            width_px: 0.0,
        });
        return;
    }
    let effective_font_size_px = if font_size_px.is_finite() && font_size_px > 0.0 {
        font_size_px
    } else {
        0.0
    };
    if max_width_px == f32::INFINITY || effective_font_size_px <= 0.0 {
        let total_columns = display_width(paragraph);
        out_lines.push(WrappedTextLine {
            byte_range: paragraph_start..paragraph_end,
            width_px: cols_width(total_columns, effective_font_size_px, character_aspect),
        });
        return;
    }

    let width_limit_px = if max_width_px.is_finite() {
        max_width_px.max(0.0)
    } else {
        0.0
    };

    let mut line_start_offset = 0usize;
    while line_start_offset < paragraph.len() {
        let remaining = &paragraph[line_start_offset..];
        let mut cursor_offset = line_start_offset;
        let mut cumulative_columns = 0usize;
        let mut best_fit_end_offset = line_start_offset;
        let mut best_fit_columns = 0usize;
        let mut seen_non_whitespace = false;
        let mut in_break_whitespace = false;
        let mut pending_word_end_offset = line_start_offset;
        let mut pending_word_columns = 0usize;
        let mut last_word_break: Option<(usize, usize, usize)> = None;
        let mut overflowed = false;

        for (cluster, cluster_columns) in grapheme_clusters(remaining) {
            let cluster_end_offset = cursor_offset + cluster.len();
            let cluster_is_whitespace = is_whitespace_cluster(cluster);

            if cluster_is_whitespace {
                if seen_non_whitespace && !in_break_whitespace {
                    in_break_whitespace = true;
                    pending_word_end_offset = cursor_offset;
                    pending_word_columns = cumulative_columns;
                }
                if in_break_whitespace
                    && cols_width(
                        pending_word_columns,
                        effective_font_size_px,
                        character_aspect,
                    ) <= width_limit_px + FIT_SLACK_PX
                {
                    last_word_break = Some((
                        pending_word_end_offset,
                        pending_word_columns,
                        cluster_end_offset,
                    ));
                }
            } else {
                seen_non_whitespace = true;
                in_break_whitespace = false;
            }

            let next_columns = cumulative_columns + cluster_columns;
            let next_width_px = cols_width(next_columns, effective_font_size_px, character_aspect);
            if next_width_px <= width_limit_px + FIT_SLACK_PX {
                cumulative_columns = next_columns;
                best_fit_end_offset = cluster_end_offset;
                best_fit_columns = next_columns;
                cursor_offset = cluster_end_offset;
            } else {
                overflowed = true;
                if best_fit_end_offset == line_start_offset {
                    best_fit_end_offset = cluster_end_offset;
                    best_fit_columns = next_columns;
                }
                break;
            }
        }

        if !overflowed {
            out_lines.push(WrappedTextLine {
                byte_range: (paragraph_start + line_start_offset)..paragraph_end,
                width_px: cols_width(cumulative_columns, effective_font_size_px, character_aspect),
            });
            break;
        }

        if let Some((line_end_offset, line_columns, next_line_start_offset)) = last_word_break {
            out_lines.push(WrappedTextLine {
                byte_range: (paragraph_start + line_start_offset)
                    ..(paragraph_start + line_end_offset),
                width_px: cols_width(line_columns, effective_font_size_px, character_aspect),
            });
            line_start_offset = skip_leading_whitespace_clusters(paragraph, next_line_start_offset);
        } else {
            debug_assert!(best_fit_end_offset > line_start_offset);
            out_lines.push(WrappedTextLine {
                byte_range: (paragraph_start + line_start_offset)
                    ..(paragraph_start + best_fit_end_offset),
                width_px: cols_width(best_fit_columns, effective_font_size_px, character_aspect),
            });
            line_start_offset = best_fit_end_offset;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::draw::{UiDrawList, UiText};

    /// Mock proportional sans-serif measurer with realistic narrow (`i`, `l`, `.`), medium, and
    /// wide (`W`, `M`) advances plus a kerning adjustment for `"AV"` and weight scaling.
    struct MockProportionalMeasure;

    impl TextMeasure for MockProportionalMeasure {
        fn measure_width(&self, text: &str, style: TextStyle) -> f32 {
            let font_size_px = style.effective_font_size_px();
            if font_size_px <= 0.0 || text.is_empty() {
                return 0.0;
            }
            let weight_scale = match style.weight.as_u16() {
                w if w >= 700 => 1.08,
                w if w >= 600 => 1.04,
                w if w >= 500 => 1.02,
                _ => 1.0,
            };
            let mut total_em = 0.0f32;
            let mut previous_char: Option<char> = None;
            for (cluster, display_columns) in grapheme_clusters(text) {
                let first = cluster.chars().next();
                let advance_em = if display_columns == 0 {
                    0.0
                } else if display_columns >= 2 {
                    1.0
                } else {
                    match first {
                        Some('i' | 'l' | '!' | '.' | ',' | ':') => 0.28,
                        Some(' ') => 0.30,
                        Some('W' | 'M' | '…') => 0.90,
                        _ => 0.56,
                    }
                };
                if previous_char == Some('A') && first == Some('V') {
                    total_em -= 0.08;
                }
                total_em += advance_em;
                previous_char = first;
            }
            total_em * font_size_px * weight_scale
        }
    }

    #[test]
    fn font_weight_semantics_ordering_hashing_and_serde() {
        assert_eq!(FontWeight::default(), FontWeight::Regular);
        assert!(FontWeight::Regular.is_default());
        assert!(FontWeight::Numeric(400).is_default());
        assert!(!FontWeight::Medium.is_default());

        assert_eq!(FontWeight::Regular, FontWeight::Numeric(400));
        assert_eq!(FontWeight::Medium, FontWeight::from_u16(500));
        assert_eq!(FontWeight::SemiBold, FontWeight::from_u16(600));
        assert_eq!(FontWeight::Bold, FontWeight::from_u16(700));
        assert_eq!(FontWeight::from_u16(50).as_u16(), MIN_FONT_WEIGHT);
        assert_eq!(FontWeight::from_u16(1200).as_u16(), MAX_FONT_WEIGHT);
        assert_eq!(FontWeight::from_f32(f32::NAN), FontWeight::Regular);
        assert_eq!(FontWeight::from_f32(549.6).as_u16(), 550);

        assert!(FontWeight::Regular < FontWeight::Medium);
        assert!(FontWeight::Medium < FontWeight::SemiBold);
        assert!(FontWeight::SemiBold < FontWeight::Bold);

        let mut set = HashSet::new();
        set.insert(FontWeight::Regular);
        assert!(set.contains(&FontWeight::Numeric(400)));

        // Serde round-trip for named and numeric weights.
        for (weight, expected_json) in [
            (FontWeight::Regular, "\"regular\""),
            (FontWeight::Medium, "\"medium\""),
            (FontWeight::SemiBold, "\"semi_bold\""),
            (FontWeight::Bold, "\"bold\""),
            (FontWeight::Numeric(400), "\"regular\""),
            (FontWeight::Numeric(520), "520"),
        ] {
            let json = serde_json::to_string(&weight).expect("serialize FontWeight");
            assert_eq!(json, expected_json);
            let parsed: FontWeight = serde_json::from_str(&json).expect("deserialize FontWeight");
            assert_eq!(parsed, weight);
        }

        // Case-insensitive and alias deserialization.
        assert_eq!(
            serde_json::from_str::<FontWeight>("\"semibold\"").unwrap(),
            FontWeight::SemiBold
        );
        assert_eq!(
            serde_json::from_str::<FontWeight>("\"BOLD\"").unwrap(),
            FontWeight::Bold
        );
        assert_eq!(
            serde_json::from_str::<FontWeight>("450.0").unwrap(),
            FontWeight::Numeric(450)
        );

        // Out-of-range and invalid weights are rejected.
        for bad in ["0", "99", "901", "-400", "\"heavy\""] {
            assert!(
                serde_json::from_str::<FontWeight>(bad).is_err(),
                "expected error for {bad}"
            );
        }
    }

    #[test]
    fn text_style_serde_defaults_and_legacy_ui_text_backward_compatibility() {
        // Missing fields fill in clean monospace defaults.
        let empty_style: TextStyle = serde_json::from_str("{}").expect("empty object");
        assert_eq!(empty_style, TextStyle::default());
        assert!(empty_style.is_default_monospace());

        let sans_bold = TextStyle::proportional_sans(15.0)
            .with_weight(FontWeight::SemiBold)
            .with_italic(true);
        assert!(!sans_bold.is_default_monospace());
        let json = serde_json::to_string(&sans_bold).expect("serialize TextStyle");
        assert!(json.contains("\"proportional_sans\""));
        assert!(json.contains("\"semi_bold\""));
        let round_trip: TextStyle = serde_json::from_str(&json).expect("deserialize TextStyle");
        assert_eq!(round_trip, sans_bold);

        // Legacy UiText JSON without any style fields deserializes cleanly and maps to default
        // monospace TextStyle at its font_px.
        let legacy_json = r#"{
            "pos": [12.0, 24.0],
            "text": "hello world",
            "color": [1.0, 1.0, 1.0, 1.0],
            "font_px": 14.0,
            "max_width": 160.0,
            "z": 0.5
        }"#;
        let legacy_text: UiText = serde_json::from_str(legacy_json).expect("legacy UiText JSON");
        assert_eq!(legacy_text.text_style(), TextStyle::monospace(14.0));

        // Legacy UiDrawList round-trip remains byte-compatible with zero added wire keys.
        let mut draw_list = UiDrawList::new(320.0, 180.0);
        draw_list.texts.push(legacy_text);
        let serialized_draw_list = serde_json::to_string(&draw_list).expect("serialize UiDrawList");
        let parsed_draw_list: UiDrawList =
            serde_json::from_str(&serialized_draw_list).expect("deserialize UiDrawList");
        assert_eq!(parsed_draw_list, draw_list);
    }

    #[test]
    fn monospace_measure_matches_theme_tokens_bit_for_bit() {
        let themes = [
            ThemeTokens::dark(),
            ThemeTokens::dark().with_char_aspect(0.5),
            ThemeTokens::dark().with_char_aspect(0.6),
        ];
        let samples = [
            "",
            "hello world",
            "ab cdef",
            "ab  cdef",
            "漢字漢字",
            "a👨‍👩‍👧b👨‍👩‍👧",
            "e\u{0301}e\u{0301}e\u{0301}",
            "👍🏽 ❤️ ❤︎ 🇺🇸",
        ];

        for theme in &themes {
            let measure = MonospaceMeasure::from_theme(theme);
            for font_size_px in [10.0f32, 13.0, 14.0, 20.0] {
                let style = TextStyle::monospace(font_size_px);
                for text in &samples {
                    assert_eq!(
                        measure.measure_width(text, style).to_bits(),
                        theme.text_width(text, font_size_px).to_bits(),
                        "measure_width drift for {text:?} at {font_size_px}px"
                    );
                    for max_width_px in [0.0f32, 4.0, 10.0, 20.0, 35.0, 60.0, 200.0, f32::INFINITY]
                    {
                        assert_eq!(
                            measure.truncate_with_ellipsis(text, max_width_px, style),
                            theme.fit(text, max_width_px, font_size_px),
                            "truncate_with_ellipsis drift for {text:?} max={max_width_px}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn monospace_caret_and_hit_test_are_grapheme_safe_and_consistent() {
        let measure = MonospaceMeasure::new(0.5);
        let style = TextStyle::monospace(20.0); // 1 column = 10.0 px
        let text = "a漢e\u{0301}👨‍👩‍👧z";

        // Cluster byte boundaries:
        // 'a' = 0..1 (1 col = 10 px)
        // '漢' = 1..4 (2 cols = 20 px -> end at 30 px)
        // "e\u{0301}" = 4..7 (1 col = 10 px -> end at 40 px)
        // "👨‍👩‍👧" = 7..25 (2 cols = 20 px -> end at 60 px)
        // 'z' = 25..26 (1 col = 10 px -> end at 70 px)
        assert_eq!(measure.caret_x_px(text, 0, style), 0.0);
        assert_eq!(measure.caret_x_px(text, 1, style), 10.0);
        // Mid-UTF-8 byte inside '漢' snaps safely down to byte 1.
        assert_eq!(measure.caret_x_px(text, 2, style), 10.0);
        assert_eq!(measure.caret_x_px(text, 3, style), 10.0);
        assert_eq!(measure.caret_x_px(text, 4, style), 30.0);
        // Mid-grapheme byte inside "e\u{0301}" snaps safely down to byte 4.
        assert_eq!(measure.caret_x_px(text, 5, style), 30.0);
        assert_eq!(measure.caret_x_px(text, 7, style), 40.0);
        // Mid-ZWJ emoji snaps safely down to byte 7.
        assert_eq!(measure.caret_x_px(text, 12, style), 40.0);
        assert_eq!(measure.caret_x_px(text, 25, style), 60.0);
        assert_eq!(measure.caret_x_px(text, 26, style), 70.0);
        assert_eq!(measure.caret_x_px(text, usize::MAX, style), 70.0);

        // Hit-testing respects cluster midpoints and never splits clusters.
        assert_eq!(measure.hit_byte_at_x(text, -5.0, style), 0);
        assert_eq!(measure.hit_byte_at_x(text, f32::NAN, style), 0);
        assert_eq!(measure.hit_byte_at_x(text, 4.9, style), 0);
        assert_eq!(measure.hit_byte_at_x(text, 5.1, style), 1);
        assert_eq!(measure.hit_byte_at_x(text, 19.9, style), 1); // left half of '漢'
        assert_eq!(measure.hit_byte_at_x(text, 20.1, style), 4); // right half of '漢'
        assert_eq!(measure.hit_byte_at_x(text, 34.9, style), 4); // left half of "e\u{0301}"
        assert_eq!(measure.hit_byte_at_x(text, 35.1, style), 7); // right half of "e\u{0301}"
        assert_eq!(measure.hit_byte_at_x(text, 49.9, style), 7); // left half of "👨‍👩‍👧"
        assert_eq!(measure.hit_byte_at_x(text, 50.1, style), 25); // right half of "👨‍👩‍👧"
        assert_eq!(measure.hit_byte_at_x(text, 200.0, style), text.len());
    }

    #[test]
    fn proportional_measure_distinguishes_narrow_wide_kerning_and_weights() {
        let measure = MockProportionalMeasure;
        let regular = TextStyle::proportional_sans(20.0);
        let bold = regular.with_weight(FontWeight::Bold);

        let narrow_width = measure.measure_width("iiii", regular);
        let wide_width = measure.measure_width("WWWW", regular);
        assert!(
            wide_width > narrow_width * 2.5,
            "proportional sans must measure 'WWWW' ({wide_width}) much wider than 'iiii' ({narrow_width})"
        );
        assert!(
            measure.measure_width("Hello", bold) > measure.measure_width("Hello", regular),
            "bold optical weight should widen advances"
        );
        // Kerning pair "AV" is tighter than separate 'A' + 'V'.
        let unkerned = measure.measure_width("A", regular) + measure.measure_width("V", regular);
        let kerned = measure.measure_width("AV", regular);
        assert!(kerned < unkerned);

        // Variable-width caret and hit-testing on "iWi" (widths: 5.6, 18.0, 5.6).
        let text = "iWi";
        assert!((measure.caret_x_px(text, 1, regular) - 5.6).abs() < 1e-4);
        assert!((measure.caret_x_px(text, 2, regular) - 23.6).abs() < 1e-4);
        assert_eq!(measure.hit_byte_at_x(text, 2.0, regular), 0); // left half of 'i'
        assert_eq!(measure.hit_byte_at_x(text, 4.0, regular), 1); // right half of 'i'
        assert_eq!(measure.hit_byte_at_x(text, 14.0, regular), 1); // left half of 'W' (mid=14.6)
        assert_eq!(measure.hit_byte_at_x(text, 15.0, regular), 2); // right half of 'W'
        assert_eq!(measure.hit_byte_at_x(text, 27.0, regular), 3); // right half of final 'i'

        // Variable-width wrapping fits far more narrow characters per line than wide characters.
        let narrow_lines = measure.wrap_lines("iiiiii iiiiii", 40.0, regular);
        let wide_lines = measure.wrap_lines("WWWWWW WWWWWW", 40.0, regular);
        assert_eq!(narrow_lines.len(), 2);
        assert_eq!(narrow_lines[0].slice("iiiiii iiiiii"), "iiiiii");
        assert_eq!(narrow_lines[1].slice("iiiiii iiiiii"), "iiiiii");
        assert!(
            wide_lines.len() >= 6,
            "wide characters must wrap into more lines than narrow ones: {wide_lines:?}"
        );
        for line in &wide_lines {
            assert!(!line.is_empty());
            assert!(line.width_px <= 40.01);
        }

        // Variable-width ellipsis truncation fits more narrow letters than wide letters in 60 px.
        let truncated_narrow = measure.truncate_with_ellipsis("iiiiiiiiiiiiii", 60.0, regular);
        let truncated_wide = measure.truncate_with_ellipsis("WWWWWWWWWWWWWW", 60.0, regular);
        assert!(truncated_narrow.ends_with('…'));
        assert!(truncated_wide.ends_with('…'));
        assert!(truncated_narrow.chars().count() > truncated_wide.chars().count());
        assert!(measure.measure_width(&truncated_narrow, regular) <= 60.01);
        assert!(measure.measure_width(&truncated_wide, regular) <= 60.01);

        // No trailing whitespace left before ellipsis.
        assert_eq!(
            measure.truncate_with_ellipsis("ii WWWWWW", 35.0, regular),
            "ii…"
        );
        // Too narrow for ellipsis alone returns empty borrowed slice.
        assert_eq!(measure.truncate_with_ellipsis("hello", 5.0, regular), "");
    }

    #[test]
    fn wrap_lines_handles_empty_newlines_crlf_and_narrow_widths_without_looping() {
        let monospace_measure = MonospaceMeasure::new(0.5);
        let style = TextStyle::monospace(20.0); // 10 px per column

        // Empty string -> 1 empty line 0..0.
        let empty = monospace_measure.wrap_lines("", 100.0, style);
        assert_eq!(
            empty,
            vec![WrappedTextLine {
                byte_range: 0..0,
                width_px: 0.0
            }]
        );

        // Explicit newlines and CRLF.
        let multi = "ab\r\ncd\n";
        let lines = monospace_measure.wrap_lines(multi, 100.0, style);
        let slices: Vec<&str> = lines.iter().map(|line| line.slice(multi)).collect();
        assert_eq!(slices, vec!["ab", "cd", ""]);

        // Word-wrap consumes break whitespace and keeps oversized words grapheme-intact.
        let prose = "hello world 漢字漢字";
        let wrapped = monospace_measure.wrap_lines(prose, 50.0, style); // 5 columns per line
        let wrapped_slices: Vec<&str> = wrapped.iter().map(|line| line.slice(prose)).collect();
        assert_eq!(wrapped_slices, vec!["hello", "world", "漢字", "漢字"]);

        // Zero / negative / NaN width still terminates cleanly with 1 grapheme per line.
        let clusters = "a漢e\u{0301}👨‍👩‍👧";
        for bad_width in [0.0f32, -10.0, f32::NAN] {
            let forced = monospace_measure.wrap_lines(clusters, bad_width, style);
            let forced_slices: Vec<&str> = forced.iter().map(|line| line.slice(clusters)).collect();
            assert_eq!(forced_slices, vec!["a", "漢", "e\u{0301}", "👨‍👩‍👧"]);
        }

        // MonospaceMeasure::wrap_lines matches generic default wrap_lines on the exact same inputs.
        struct GenericMonospaceWrapper(MonospaceMeasure);
        impl TextMeasure for GenericMonospaceWrapper {
            fn measure_width(&self, text: &str, style: TextStyle) -> f32 {
                self.0.measure_width(text, style)
            }
        }
        let generic = GenericMonospaceWrapper(monospace_measure);
        for sample in [
            "",
            "hello world",
            "ab  cd",
            "ab   cd",
            "  indent  here\nnext line",
            "漢字漢字a",
        ] {
            for width in [0.0f32, 20.0, 25.0, 50.0, 120.0, f32::INFINITY] {
                assert_eq!(
                    monospace_measure.wrap_lines(sample, width, style),
                    generic.wrap_lines(sample, width, style),
                    "monospace vs generic wrap_lines mismatch on {sample:?} width={width}"
                );
            }
        }

        // Regression D11: doubled inter-word whitespace at a soft break is fully consumed (no
        // stray whitespace-only line between wrapped words) in both monospace and generic wrap.
        let doubled_mono = monospace_measure.wrap_lines("ab  cd", 20.0, style);
        let doubled_mono_slices: Vec<&str> = doubled_mono
            .iter()
            .map(|line| line.slice("ab  cd"))
            .collect();
        assert_eq!(doubled_mono_slices, vec!["ab", "cd"]);
        let doubled_generic = generic.wrap_lines("ab  cd", 20.0, style);
        assert_eq!(doubled_generic, doubled_mono);

        // Regression D12: MonospaceMeasure::wrap_lines widths are bit-identical to measure_width
        // at non-power-of-two sizes and aspects (`11`, `13`, `14` px × `0.6`).
        let aspect_measure = MonospaceMeasure::new(0.6);
        let aspect_generic = GenericMonospaceWrapper(aspect_measure);
        let sample = "abcdefg hijklmn opqrstu vwxyz 1234567";
        for font_size_px in [11.0f32, 13.0, 14.0] {
            let sized_style = TextStyle::monospace(font_size_px);
            for cols_budget in [7usize, 10, 15, 40] {
                let budget_px = cols_width(cols_budget, font_size_px, 0.6);
                let wrapped_mono = aspect_measure.wrap_lines(sample, budget_px, sized_style);
                let wrapped_generic = aspect_generic.wrap_lines(sample, budget_px, sized_style);
                assert_eq!(wrapped_mono, wrapped_generic);
                for line in &wrapped_mono {
                    let exact_width = aspect_measure.measure_width(line.slice(sample), sized_style);
                    assert_eq!(
                        line.width_px.to_bits(),
                        exact_width.to_bits(),
                        "width mismatch at {font_size_px}px budget={cols_budget} for {:?}",
                        line.slice(sample)
                    );
                }
            }
        }
    }
}
