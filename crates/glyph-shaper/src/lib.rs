//! Pure-Rust OpenType text shaping engine for `glyph3d-rs`.
//!
//! `glyph-shaper` sits cleanly between font storage (`glyph-font`) and UI/GPU consumers:
//! - Shapes complex scripts via `harfrust` (GSUB/GPOS kerning, ligatures, cursive joins,
//!   `mark`/`mkmk` positioning, OpenType feature tags, and variable-font coordinates).
//! - Accumulates glyph pen positions in integer font units before a single `f64 -> f32`
//!   conversion to size-independent em units (`font_units / units_per_em`, `+Y` up from baseline).
//! - Resolves full Unicode Bidirectional text (UAX #9 via `unicode-bidi`), advancing visual
//!   pen positions left-to-right across visual runs and emitting shaped glyphs in strictly
//!   monotonic logical cluster order so carets, selections, and color spans never backtrack.
//! - Handles recursive multi-font fallback, color emoji cluster routing, and cumulative UCD
//!   Canonical Combining Class stacking for towering Zalgo combining-mark sequences.
//! - Caches shaped output in em units keyed by `(routing_epoch, family_key, options, text)`,
//!   splitting long pure-LTR runs at spaces only when the font's space glyph has zero GSUB/GPOS
//!   interactions so cached output matches uncached shaping bit-for-bit.

mod bidi;
mod font_atlas_bridge;
mod font_source;
mod layout;
mod marks;
mod script_runs;
mod shaper;
mod space_safety;

use std::ops::Range;

pub use bidi::{compute_visual_runs, BidiLineAnalysis, VisualBidiRun};
pub use font_atlas_bridge::face_for_weight_and_italic;
pub use font_source::{
    DynamicFontSource, FontFaceExtents, FontFaceRecord, FontLoadError, FontVariationSetting,
    LoadedFontSet, ShaperFontSource, VariationCoordinates,
};
pub use layout::{CaretAffinity, CaretHit, ClusterSpan};
pub use shaper::{ShapingCacheStats, TextShaper};
pub use space_safety::font_space_is_shaping_neutral;

/// Paragraph base direction for UAX #9 Unicode Bidirectional resolution.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum BaseDirection {
    /// Detect paragraph direction from the first strong directional character (UAX #9 P2/P3),
    /// defaulting to left-to-right when no strong directional character is present.
    #[default]
    Auto,
    /// Force left-to-right paragraph embedding level (`0`).
    LeftToRight,
    /// Force right-to-left paragraph embedding level (`1`).
    RightToLeft,
}

/// One explicit OpenType feature toggle passed to HarfBuzz shaping.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct OpenTypeFeature {
    /// Four-byte OpenType feature tag (for example `*b"liga"`, `*b"kern"`, `*b"calt"`, `*b"ss01"`).
    pub tag: [u8; 4],
    /// Feature value (`0` disables the feature, `1` enables it, `>= 1` selects alternates).
    pub value: u32,
}

impl OpenTypeFeature {
    /// Construct an explicit feature toggle with a raw value.
    pub const fn new(tag: [u8; 4], value: u32) -> Self {
        Self { tag, value }
    }

    /// Enable an OpenType feature globally (`value = 1`).
    pub const fn enabled(tag: [u8; 4]) -> Self {
        Self { tag, value: 1 }
    }

    /// Disable an OpenType feature globally (`value = 0`).
    pub const fn disabled(tag: [u8; 4]) -> Self {
        Self { tag, value: 0 }
    }
}

/// Compact cache-keyable identifier selecting a font family, optical weight, and italic style
/// inside a [`ShaperFontSource`].
///
/// Matches `glyph-ui::FontWeight::as_u16()` (`100..=900`, `400` = Regular, `500` = Medium,
/// `600` = SemiBold, `700` = Bold) and `TextStyle::italic` without coupling `glyph-shaper` to
/// `glyph-ui` or `glyph-font`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ShapingFamilyKey {
    /// Family slot or index chosen by the [`ShaperFontSource`] (for example `FamilyId.0`).
    pub family_index: u32,
    /// OpenType/CSS weight in `100..=900` (`400` = Regular, `500` = Medium, `600` = SemiBold, `700` = Bold).
    pub font_weight: u16,
    /// Whether an italic or oblique face is requested.
    pub is_italic: bool,
}

impl ShapingFamilyKey {
    /// Regular upright weight (`400`) for `family_index`.
    pub const fn regular(family_index: u32) -> Self {
        Self {
            family_index,
            font_weight: 400,
            is_italic: false,
        }
    }

    /// Explicit family index, weight (`100..=900`), and italic flag.
    pub const fn new(family_index: u32, font_weight: u16, is_italic: bool) -> Self {
        Self {
            family_index,
            font_weight,
            is_italic,
        }
    }
}

impl Default for ShapingFamilyKey {
    fn default() -> Self {
        Self::regular(0)
    }
}

/// Per-call shaping options (paragraph direction and OpenType feature overrides).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct ShapingOptions {
    /// Base paragraph direction for UAX #9 BiDi analysis.
    pub base_direction: BaseDirection,
    /// Explicit OpenType feature overrides applied on top of HarfBuzz script defaults.
    pub open_type_features: Vec<OpenTypeFeature>,
}

impl ShapingOptions {
    /// Default options (`BaseDirection::Auto`, HarfBuzz default OpenType features).
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the paragraph base direction.
    pub fn with_base_direction(mut self, base_direction: BaseDirection) -> Self {
        self.base_direction = base_direction;
        self
    }

    /// Set explicit OpenType feature overrides.
    pub fn with_features(mut self, open_type_features: impl Into<Vec<OpenTypeFeature>>) -> Self {
        self.open_type_features = open_type_features.into();
        self
    }

    /// Enable common programming ligatures (`calt`, `liga`, `ss01`..`ss10`).
    pub fn with_programming_ligatures(mut self) -> Self {
        self.open_type_features
            .push(OpenTypeFeature::enabled(*b"calt"));
        self.open_type_features
            .push(OpenTypeFeature::enabled(*b"liga"));
        for stylistic_set in [
            *b"ss01", *b"ss02", *b"ss03", *b"ss04", *b"ss05", *b"ss06", *b"ss07", *b"ss08",
            *b"ss09", *b"ss10",
        ] {
            self.open_type_features
                .push(OpenTypeFeature::enabled(stylistic_set));
        }
        self
    }
}

/// Whether a [`ShapedGlyph`] resolves to a Slug outline glyph or a color emoji cluster.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ShapedGlyphKind {
    /// Vector outline glyph identified by `(font_index, glyph_id)` in the [`ShaperFontSource`].
    Outline {
        /// Index of the font face inside the [`ShaperFontSource`].
        font_index: usize,
        /// Per-font OpenType glyph index (`gid`).
        glyph_id: u16,
    },
    /// Color emoji grapheme cluster routed to an external bitmap/color emoji source
    /// (for example `SparseEmojiSource`).
    Emoji {
        /// Exact UTF-8 slice of the emoji grapheme cluster (including ZWJ, modifiers, VS16).
        cluster_text: String,
    },
}

/// One positioned glyph inside a [`ShapedLine`], in size-independent em units
/// (`font_units / units_per_em`, `+Y` up from the baseline).
///
/// Glyphs are always emitted in **logical cluster order** (non-decreasing `cluster_byte_start`)
/// even for RTL and bidirectional lines, while `pen_x_em` and `x_position_em` preserve true
/// visual left-to-right coordinates.
#[derive(Clone, Debug, PartialEq)]
pub struct ShapedGlyph {
    /// Outline font glyph or color emoji cluster payload.
    pub kind: ShapedGlyphKind,
    /// Start byte offset (inclusive) of this glyph's logical cluster in the shaped `&str`.
    pub cluster_byte_start: usize,
    /// End byte offset (exclusive) of this glyph's logical cluster in the shaped `&str`.
    pub cluster_byte_end: usize,
    /// Visual left-edge pen X of this glyph's advance slot in em units (before `x_offset_em`).
    pub pen_x_em: f32,
    /// Final visual X origin in em units (computed in integer font units as
    /// `(pen_x_font_units + x_offset_font_units) / units_per_em`, plus any cross-font mark offset).
    pub x_position_em: f32,
    /// Horizontal offset from `pen_x_em` in em units.
    pub x_offset_em: f32,
    /// Vertical offset from the baseline in em units (`+Y` up; accumulates across stacked Zalgo marks).
    pub vertical_offset_em: f32,
    /// Horizontal advance of this glyph in em units.
    pub advance_em: f32,
    /// True when breaking the line at the start of this cluster requires re-shaping
    /// (`HB_GLYPH_FLAG_UNSAFE_TO_BREAK`).
    pub is_unsafe_to_break: bool,
    /// True when this glyph belongs to a right-to-left (odd BiDi embedding level) run.
    pub is_rtl: bool,
}

/// Complete shaped representation of one single-line string in size-independent em units.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ShapedLine {
    /// Positioned glyphs in monotonic logical `cluster_byte_start` order.
    pub glyphs: Vec<ShapedGlyph>,
    /// Total horizontal visual advance of the line in em units.
    pub total_advance_em: f32,
    /// Primary font ascender above the baseline in em units (`+Y` up).
    pub ascender_em: f32,
    /// Primary font descender relative to the baseline in em units (typically negative).
    pub descender_em: f32,
    /// Recommended line height in em units (`ascender_em - descender_em + line_gap_em`).
    pub line_height_em: f32,
    /// True if any BiDi run in this line (or its paragraph embedding level) is right-to-left.
    pub has_rtl: bool,
}

impl ShapedLine {
    /// Returns true if two [`ShapedLine`] instances are bit-for-bit identical across every field
    /// and every IEEE-754 `f32` bit pattern (including `-0.0` vs `+0.0`).
    pub fn bit_equals(&self, other: &Self) -> bool {
        self.total_advance_em.to_bits() == other.total_advance_em.to_bits()
            && self.ascender_em.to_bits() == other.ascender_em.to_bits()
            && self.descender_em.to_bits() == other.descender_em.to_bits()
            && self.line_height_em.to_bits() == other.line_height_em.to_bits()
            && self.has_rtl == other.has_rtl
            && self.glyphs.len() == other.glyphs.len()
            && self
                .glyphs
                .iter()
                .zip(other.glyphs.iter())
                .all(|(left, right)| {
                    left.kind == right.kind
                        && left.cluster_byte_start == right.cluster_byte_start
                        && left.cluster_byte_end == right.cluster_byte_end
                        && left.pen_x_em.to_bits() == right.pen_x_em.to_bits()
                        && left.x_position_em.to_bits() == right.x_position_em.to_bits()
                        && left.x_offset_em.to_bits() == right.x_offset_em.to_bits()
                        && left.vertical_offset_em.to_bits() == right.vertical_offset_em.to_bits()
                        && left.advance_em.to_bits() == right.advance_em.to_bits()
                        && left.is_unsafe_to_break == right.is_unsafe_to_break
                        && left.is_rtl == right.is_rtl
                })
    }
}

/// One wrapped visual line returned by [`TextShaper::wrap_lines_em`].
#[derive(Clone, Debug, PartialEq)]
pub struct WrappedTextLineEm {
    /// Byte range within the input `&str` covered by this line (excluding explicit `\n`).
    pub byte_range: Range<usize>,
    /// Exact shaped advance width of this line in em units.
    pub width_em: f32,
}

impl WrappedTextLineEm {
    /// Borrow the slice of `text` covered by this wrapped line.
    #[inline]
    pub fn slice<'a>(&self, text: &'a str) -> &'a str {
        &text[self.byte_range.clone()]
    }

    /// Returns `true` when this wrapped line covers zero bytes.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.byte_range.is_empty()
    }
}
