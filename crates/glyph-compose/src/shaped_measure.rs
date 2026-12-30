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
        let proportional_sans_family = atlas
            .family_id(NOTO_SANS_FAMILY)
            .unwrap_or(monospace_family);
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
    max_width_px / font_size_px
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
        if max_width_px.is_nan() || max_width_px <= 0.0 {
            return Cow::Borrowed("");
        }
        if font_size_px <= 0.0 {
            return Cow::Borrowed(text);
        }
        let family_key = self.family_map.resolve_family_key(style);
        let max_width_em = max_width_px / font_size_px;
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
}
