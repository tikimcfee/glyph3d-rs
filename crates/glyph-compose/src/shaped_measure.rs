//! [`glyph_ui::TextMeasure`] implementation backed by `glyph-shaper`'s shared em-space shaping
//! cache and `glyph-font`'s [`FontAtlas`].
//!
//! Keeps `glyph-ui` strictly free of font/shaping crate dependencies while guaranteeing 0.0 px
//! drift between UI layout measurement and GPU shaped-slot emission (both query the exact same
//! cached [`ShapedLine`] in em units).

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use glyph_font::{FamilyId, FontAtlas, NOTO_SANS_FAMILY};
use glyph_shaper::{ShapedLine, ShapingFamilyKey, ShapingOptions, TextShaper};
use glyph_ui::{FontRole, FontWeight, TextMeasure, TextStyle, WrappedTextLine};

/// Floating-point fit tolerance matching `glyph-ui::text_measure::FIT_SLACK_PX` so wrapping or
/// truncating a string to its own `measure_width` never trips on `px -> em` division rounding
/// (for example at non-power-of-two sizes like `11`, `12`, `13`, `14` px).
const FIT_SLACK_PX: f32 = 0.01;

/// Maps `glyph-ui` semantic typography styles ([`FontRole`], [`FontWeight`], `italic`) to
/// [`ShapingFamilyKey`] entries inside a [`FontAtlas`].
///
/// Supports optional per-`(FontRole, FontWeight)` [`FamilyId`] overrides so variable-font optical
/// weights (such as `wght = 300`, `500`, `600`, `700` registered as dedicated `FontAtlas`
/// families) route seamlessly through [`ShapedTextMeasure`].
#[derive(Clone, Debug)]
pub struct ShapedFamilyMap {
    monospace_family: FamilyId,
    proportional_sans_family: FamilyId,
    weight_family_overrides: HashMap<(FontRole, u16), FamilyId>,
}

impl ShapedFamilyMap {
    /// Construct a family map with explicit monospace and proportional sans families.
    pub fn new(monospace_family: FamilyId, proportional_sans_family: FamilyId) -> Self {
        Self {
            monospace_family,
            proportional_sans_family,
            weight_family_overrides: HashMap::new(),
        }
    }

    /// Build a family map from `atlas`, using `monospace_family` for [`FontRole::Monospace`] and
    /// `NOTO_SANS_FAMILY` (falling back to `monospace_family` if not registered) for
    /// [`FontRole::ProportionalSans`].
    pub fn from_atlas(atlas: &FontAtlas, monospace_family: FamilyId) -> Self {
        let proportional_sans_family = match atlas.family_id(NOTO_SANS_FAMILY) {
            Some(family_id) => family_id,
            None => {
                log::warn!(
                    "FontAtlas is missing proportional sans family '{NOTO_SANS_FAMILY}'; falling back to monospace family {monospace_family:?}"
                );
                monospace_family
            }
        };
        Self::new(monospace_family, proportional_sans_family)
    }

    /// Register a dedicated [`FamilyId`] for a specific `(role, weight)` optical variant (for
    /// example a `NotoSans-Variable` family instantiated at `wght = 500` or `wght = 300`).
    pub fn with_weight_override(
        mut self,
        role: FontRole,
        weight: FontWeight,
        family_id: FamilyId,
    ) -> Self {
        self.weight_family_overrides
            .insert((role, weight.as_u16()), family_id);
        self
    }

    /// Resolve a [`TextStyle`] into the cache-keyable [`ShapingFamilyKey`] queried on `FontAtlas`.
    pub fn resolve_family_key(&self, style: TextStyle) -> ShapingFamilyKey {
        let weight_value = style.weight.as_u16();
        if let Some(&override_family) = self
            .weight_family_overrides
            .get(&(style.role, weight_value))
        {
            // Dedicated weight-override families already bake their optical `wght` into their
            // upright/italic faces; pass weight 400 so `FontAtlas` picks `Regular` / `Italic`
            // directly instead of redirecting `>= 600` to a separate Bold face slot.
            return ShapingFamilyKey::new(override_family.0 as u32, 400, style.italic);
        }
        let family_id = match style.role {
            FontRole::Monospace => self.monospace_family,
            FontRole::ProportionalSans => self.proportional_sans_family,
        };
        ShapingFamilyKey::new(family_id.0 as u32, weight_value, style.italic)
    }
}

/// Proportional and complex-script [`TextMeasure`] implementation over `glyph-shaper` +
/// [`FontAtlas`].
///
/// Shares one em-space [`TextShaper`] cache (via interior mutability) across layout measurement
/// and GPU slot emission ([`Self::shape_line`]), guaranteeing bit-identical widths and zero
/// double-shaping.
pub struct ShapedTextMeasure<'atlas> {
    atlas: &'atlas FontAtlas,
    shaper: RefCell<TextShaper>,
    family_map: ShapedFamilyMap,
    shaping_options: ShapingOptions,
}

impl<'atlas> ShapedTextMeasure<'atlas> {
    /// Wrap a read-only [`FontAtlas`] borrow with a fresh em-space [`TextShaper`] cache.
    pub fn new(atlas: &'atlas FontAtlas, family_map: ShapedFamilyMap) -> Self {
        Self::with_shaper(atlas, TextShaper::new(), family_map, ShapingOptions::new())
    }

    /// Wrap a read-only [`FontAtlas`] borrow with an existing [`TextShaper`] cache and options.
    pub fn with_shaper(
        atlas: &'atlas FontAtlas,
        shaper: TextShaper,
        family_map: ShapedFamilyMap,
        shaping_options: ShapingOptions,
    ) -> Self {
        Self {
            atlas,
            shaper: RefCell::new(shaper),
            family_map,
            shaping_options,
        }
    }

    /// Shape `text` in `style` using the shared em-space shaping cache so callers can hand the
    /// exact same [`Arc<ShapedLine>`] to [`crate::emit_shaped_line_slots`].
    pub fn shape_line(&self, text: &str, style: TextStyle) -> Arc<ShapedLine> {
        let family_key = self.family_map.resolve_family_key(style);
        self.shaper
            .borrow_mut()
            .shape_line(self.atlas, family_key, text, &self.shaping_options)
    }

    /// Borrow the active [`ShapedFamilyMap`].
    #[inline]
    pub fn family_map(&self) -> &ShapedFamilyMap {
        &self.family_map
    }

    /// Consume this measurer and return its warmed [`TextShaper`] cache for reuse across frames.
    pub fn into_shaper(self) -> TextShaper {
        self.shaper.into_inner()
    }
}

fn px_budget_to_em(max_width_px: f32, font_size_px: f32) -> f32 {
    if max_width_px == f32::INFINITY {
        return f32::INFINITY;
    }
    if max_width_px.is_nan() || max_width_px <= 0.0 || font_size_px <= 0.0 {
        return 0.0;
    }
    (max_width_px + FIT_SLACK_PX) / font_size_px
}

fn split_paragraph_lines_zero_width(text: &str) -> Vec<WrappedTextLine> {
    let mut lines = Vec::new();
    let mut paragraph_start = 0usize;
    for (byte_index, scalar) in text.char_indices() {
        if scalar == '\n' {
            let paragraph_end =
                if byte_index > paragraph_start && text.as_bytes()[byte_index - 1] == b'\r' {
                    byte_index - 1
                } else {
                    byte_index
                };
            lines.push(WrappedTextLine {
                byte_range: paragraph_start..paragraph_end,
                width_px: 0.0,
            });
            paragraph_start = byte_index + 1;
        }
    }
    lines.push(WrappedTextLine {
        byte_range: paragraph_start..text.len(),
        width_px: 0.0,
    });
    lines
}

impl TextMeasure for ShapedTextMeasure<'_> {
    fn measure_width(&self, text: &str, style: TextStyle) -> f32 {
        let font_size_px = style.effective_font_size_px();
        if text.is_empty() || font_size_px <= 0.0 {
            return 0.0;
        }
        let shaped = self.shape_line(text, style);
        shaped.total_advance_em * font_size_px
    }

    fn caret_x_px(&self, text: &str, byte_offset: usize, style: TextStyle) -> f32 {
        let font_size_px = style.effective_font_size_px();
        if text.is_empty() || font_size_px <= 0.0 {
            return 0.0;
        }
        let shaped = self.shape_line(text, style);
        shaped.caret_x_em(text, byte_offset) * font_size_px
    }

    fn hit_byte_at_x(&self, text: &str, x_px: f32, style: TextStyle) -> usize {
        let font_size_px = style.effective_font_size_px();
        if text.is_empty() || font_size_px <= 0.0 || !x_px.is_finite() {
            return 0;
        }
        let shaped = self.shape_line(text, style);
        shaped.hit_byte_at_x_em(text, x_px / font_size_px)
    }

    fn wrap_lines(&self, text: &str, max_width_px: f32, style: TextStyle) -> Vec<WrappedTextLine> {
        let font_size_px = style.effective_font_size_px();
        if text.is_empty() {
            return vec![WrappedTextLine {
                byte_range: 0..0,
                width_px: 0.0,
            }];
        }
        if font_size_px <= 0.0 {
            return split_paragraph_lines_zero_width(text);
        }
        let family_key = self.family_map.resolve_family_key(style);
        let max_width_em = px_budget_to_em(max_width_px, font_size_px);
        let wrapped_em = self.shaper.borrow_mut().wrap_lines_em(
            self.atlas,
            family_key,
            text,
            max_width_em,
            &self.shaping_options,
        );
        wrapped_em
            .into_iter()
            .map(|line| WrappedTextLine {
                byte_range: line.byte_range,
                width_px: line.width_em * font_size_px,
            })
            .collect()
    }

    fn truncate_with_ellipsis<'a>(
        &self,
        text: &'a str,
        max_width_px: f32,
        style: TextStyle,
    ) -> Cow<'a, str> {
        if text.is_empty() || max_width_px == f32::INFINITY {
            return Cow::Borrowed(text);
        }
        let font_size_px = style.effective_font_size_px();
        if font_size_px <= 0.0 {
            return Cow::Borrowed(text);
        }
        if max_width_px.is_nan() || max_width_px <= 0.0 {
            return Cow::Borrowed("");
        }
        let family_key = self.family_map.resolve_family_key(style);
        let max_width_em = px_budget_to_em(max_width_px, font_size_px);
        self.shaper.borrow_mut().truncate_with_ellipsis_em(
            self.atlas,
            family_key,
            text,
            max_width_em,
            &self.shaping_options,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use glyph_font::{FontChainBuilder, MONASPACE_NEON_FAMILY, NOTO_SANS_FAMILY};
    use glyph_ui::{FontRole, FontWeight, TextMeasure, TextStyle};

    use super::*;

    fn test_atlas() -> FontAtlas {
        let fonts_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/fonts");
        let (atlas, _primary_family) = FontChainBuilder::new()
            .fonts_dir(&fonts_dir)
            .include_ui_sans(true)
            .build()
            .expect("load bundled font atlas with Noto Sans Variable");
        atlas
    }

    #[test]
    fn shaped_text_measure_implements_text_measure_with_zero_drift() {
        let atlas = test_atlas();
        let mono_family = atlas
            .family_id(MONASPACE_NEON_FAMILY)
            .expect("monaspace-neon");
        let sans_family = atlas.family_id(NOTO_SANS_FAMILY).expect("noto-sans");
        let measure =
            ShapedTextMeasure::new(&atlas, ShapedFamilyMap::new(mono_family, sans_family));

        let sans_16 = TextStyle::proportional_sans(16.0);
        let sans_bold_16 = sans_16.with_weight(FontWeight::Bold);

        // Zero-drift parity between `TextMeasure::measure_width` and `ShapedLine::total_advance_em`.
        let sample = "AVATAR office waffle To Wa T.";
        let measured_px = measure.measure_width(sample, sans_16);
        let shaped = measure.shape_line(sample, sans_16);
        assert_eq!(
            measured_px.to_bits(),
            (shaped.total_advance_em * 16.0).to_bits()
        );

        // Proportional Sans 'W' vs 'i' and Bold vs Regular width distinction.
        assert!(measure.measure_width("W", sans_16) > measure.measure_width("i", sans_16) * 2.0);
        assert!(measure.measure_width(sample, sans_bold_16) > measured_px);

        // Ligature caret subdivision + click hit-testing through `TextMeasure`.
        let office = "office";
        let caret_1 = measure.caret_x_px(office, 1, sans_16);
        let caret_2 = measure.caret_x_px(office, 2, sans_16);
        let caret_3 = measure.caret_x_px(office, 3, sans_16);
        let caret_4 = measure.caret_x_px(office, 4, sans_16);
        assert!(caret_1 < caret_2 && caret_2 < caret_3 && caret_3 < caret_4);
        assert_eq!(measure.hit_byte_at_x(office, caret_2, sans_16), 2);
        assert_eq!(measure.hit_byte_at_x(office, caret_3, sans_16), 3);

        // Word wrap & ellipsis truncation through `TextMeasure`.
        let wrapped = measure.wrap_lines(
            "The quick brown fox jumps over the lazy dog",
            120.0,
            sans_16,
        );
        assert!(wrapped.len() >= 3);
        for line in &wrapped {
            assert!(line.width_px <= 120.0 + 1e-3);
            assert_eq!(
                line.width_px.to_bits(),
                measure
                    .measure_width(
                        line.slice("The quick brown fox jumps over the lazy dog"),
                        sans_16
                    )
                    .to_bits()
            );
        }

        let truncated = measure.truncate_with_ellipsis("AVATAR official waffle", 90.0, sans_16);
        assert!(truncated.ends_with('\u{2026}'));
        assert!(measure.measure_width(&truncated, sans_16) <= 90.0 + 1e-3);
        assert!(matches!(
            measure.truncate_with_ellipsis(sample, f32::INFINITY, sans_16),
            Cow::Borrowed(slice) if slice == sample
        ));

        // Monospace role stays distinct from ProportionalSans.
        let mono_16 = TextStyle::monospace(16.0);
        let mono_w = measure.measure_width("W", mono_16);
        let mono_i = measure.measure_width("i", mono_16);
        assert!(
            (mono_w - mono_i).abs() < 1e-3,
            "Monospace role should have equal advance for 'W' ({mono_w}) and 'i' ({mono_i})"
        );
        assert_eq!(
            measure
                .family_map()
                .resolve_family_key(mono_16)
                .family_index,
            mono_family.0 as u32
        );
        assert_eq!(
            measure
                .family_map()
                .resolve_family_key(sans_16)
                .family_index,
            sans_family.0 as u32
        );
        assert_eq!(FontRole::ProportionalSans, sans_16.role);
    }

    #[test]
    fn variable_weights_produce_distinct_advances_and_outlines_without_override_families() {
        let mut atlas = test_atlas();
        let mono_family = atlas
            .family_id(MONASPACE_NEON_FAMILY)
            .expect("monaspace-neon");
        let sans_family = atlas.family_id(NOTO_SANS_FAMILY).expect("noto-sans");
        let family_map = ShapedFamilyMap::new(mono_family, sans_family);

        let sample = "AVATAR Typography Shaping 0123456789";
        let weights = [
            FontWeight::Numeric(300),
            FontWeight::Regular,
            FontWeight::Medium,
            FontWeight::SemiBold,
            FontWeight::Bold,
        ];

        let mut measured_widths = Vec::new();
        let mut shaped_lines = Vec::new();
        {
            let measure = ShapedTextMeasure::new(&atlas, family_map.clone());
            for weight in weights {
                let style = TextStyle::proportional_sans(14.0).with_weight(weight);
                measured_widths.push(measure.measure_width(sample, style));
                shaped_lines.push(measure.shape_line(sample, style));
            }
            // Italic Medium must also remain distinct from upright Medium and italic Regular.
            let italic_regular = TextStyle::proportional_sans(14.0).with_italic(true);
            let italic_medium = italic_regular.with_weight(FontWeight::Medium);
            assert!(
                measure.measure_width(sample, italic_medium)
                    > measure.measure_width(sample, italic_regular),
                "italic Medium (500) must widen advances beyond italic Regular (400)"
            );
        }

        // Strict monotonic progression across all 5 weights on the single bundled NOTO_SANS_FAMILY!
        for pair in measured_widths.windows(2) {
            assert!(
                pair[1] > pair[0],
                "expected strictly increasing weight widths Light < Regular < Medium < SemiBold < Bold, got {measured_widths:?}"
            );
        }

        // Emitting each weight produces genuinely distinct MODE_INK atlas slots for 'A'.
        let mut emitted_first_slots = Vec::new();
        for shaped in &shaped_lines {
            let mut slots = Vec::new();
            crate::emit_shaped_line_slots(
                &mut atlas,
                shaped,
                14.0,
                0,
                0.0,
                crate::pack_srgb_rgba8([1.0, 1.0, 1.0, 1.0]),
                0,
                &mut slots,
            );
            emitted_first_slots.push(slots[0].glyph_id());
        }
        let unique_slots: std::collections::HashSet<u32> =
            emitted_first_slots.iter().copied().collect();
        assert_eq!(
            unique_slots.len(),
            weights.len(),
            "all 5 optical weights must encode distinct MODE_INK slots, got {emitted_first_slots:?}"
        );
    }

    #[test]
    fn fit_slack_prevents_spurious_wrap_or_truncation_at_non_power_of_two_sizes() {
        let atlas = test_atlas();
        let mono_family = atlas
            .family_id(MONASPACE_NEON_FAMILY)
            .expect("monaspace-neon");
        let sans_family = atlas.family_id(NOTO_SANS_FAMILY).expect("noto-sans");
        let measure =
            ShapedTextMeasure::new(&atlas, ShapedFamilyMap::new(mono_family, sans_family));

        let samples = [
            "Hello world",
            "AVATAR Typography office waffle To Wa T.",
            "The quick brown fox jumps over the lazy dog",
            "11px 12px 13px 14px exact fit budget check!",
            "status: running (42 items, 98.7%)",
            "a b c d e f g h i j k l m n o p q r s t u v w x y z",
            "W.i.M.W.i.M ... iii III MMM WWW",
            "Short",
            "fi fl ffi official waffle",
        ];

        for font_size_px in [11.0_f32, 12.0, 13.0, 14.0, 16.0] {
            for weight in [
                FontWeight::Numeric(300),
                FontWeight::Regular,
                FontWeight::Medium,
                FontWeight::SemiBold,
                FontWeight::Bold,
            ] {
                let style = TextStyle::proportional_sans(font_size_px).with_weight(weight);
                for sample in samples {
                    let measured_px = measure.measure_width(sample, style);
                    let wrapped = measure.wrap_lines(sample, measured_px, style);
                    assert_eq!(
                        wrapped.len(),
                        1,
                        "spurious wrap at {font_size_px}px {weight:?} for {sample:?} (measured={measured_px})"
                    );
                    assert_eq!(wrapped[0].slice(sample), sample);

                    let truncated = measure.truncate_with_ellipsis(sample, measured_px, style);
                    assert!(
                        matches!(truncated, Cow::Borrowed(slice) if slice == sample),
                        "spurious truncation at {font_size_px}px {weight:?} for {sample:?} -> {truncated:?}"
                    );
                }
            }
        }

        // Zero font size matches default `TextMeasure::wrap_lines` (one line per paragraph).
        let zero_style = TextStyle::proportional_sans(0.0);
        let zero_wrapped = measure.wrap_lines("alpha beta\ngamma", 50.0, zero_style);
        assert_eq!(zero_wrapped.len(), 2);
        assert_eq!(zero_wrapped[0].slice("alpha beta\ngamma"), "alpha beta");
        assert_eq!(zero_wrapped[1].slice("alpha beta\ngamma"), "gamma");
    }

    #[test]
    fn measured_width_matches_emitted_gpu_slot_extent_non_circularly() {
        let mut atlas = test_atlas();
        let mono_family = atlas
            .family_id(MONASPACE_NEON_FAMILY)
            .expect("monaspace-neon");
        let sans_family = atlas.family_id(NOTO_SANS_FAMILY).expect("noto-sans");
        let family_map = ShapedFamilyMap::new(mono_family, sans_family);
        let style = TextStyle::proportional_sans(13.0).with_weight(FontWeight::Medium);

        let prefix = "AVATAR office waffle To Wa ";
        let full = "AVATAR office waffle To Wa X";
        let (prefix_width_px, full_width_px, shaped_full) = {
            let measure = ShapedTextMeasure::new(&atlas, family_map);
            (
                measure.measure_width(prefix, style),
                measure.measure_width(full, style),
                measure.shape_line(full, style),
            )
        };

        let mut slots = Vec::new();
        let origin_x_offset = 24.0_f32;
        let emitted = crate::emit_shaped_line_slots(
            &mut atlas,
            &shaped_full,
            13.0,
            0,
            origin_x_offset,
            crate::pack_srgb_rgba8([1.0, 1.0, 1.0, 1.0]),
            0,
            &mut slots,
        );
        // `"AVATAR office waffle To Wa X"` has 23 non-space chars, ligated by `ffi` (-2) and
        // `ffl` (-2) into 19 visible MODE_INK glyphs.
        assert!(
            emitted >= 18,
            "expected >= 18 visible glyphs, got {emitted}"
        );

        // The trailing 'X' slot's emitted GPU `x()` coordinate (minus `origin_x_offset`) must
        // match `measure_width(prefix, style)` to sub-millipixel precision (non-circular check:
        // compares CPU `measure_width` against the actual `DerivedSlot` written to GPU memory!).
        let trailing_slot = slots.last().expect("trailing 'X' slot");
        let trailing_pen_x_px = trailing_slot.x - origin_x_offset;
        assert!(
            (trailing_pen_x_px - prefix_width_px).abs() < 1e-4,
            "trailing slot pen_x ({trailing_pen_x_px}) drifted from measured prefix width ({prefix_width_px})"
        );

        // And adding the encoded GPU slot's own `slot_advance_em` reaches `measure_width(full)`!
        let trailing_advance_px = atlas.slot_advance_em(trailing_slot.glyph_id()) * 13.0;
        let emitted_total_px = trailing_pen_x_px + trailing_advance_px;
        assert!(
            (emitted_total_px - full_width_px).abs() < 1e-3,
            "emitted GPU slot total extent ({emitted_total_px}) drifted from measure_width(full) ({full_width_px})"
        );
    }
}
