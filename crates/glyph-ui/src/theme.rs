//! Deep-merge theme tokens for native `glyph-ui` surfaces (zero `egui`).

use serde::{Deserialize, Deserializer, Serialize};

/// sRGB 0..1 RGBA color for GPU shaders.
///
/// Deserializes from either `[r, g, b, a]` floats or a `#rrggbb` / `#rrggbbaa` hex string.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Color(pub [f32; 4]);

impl<'de> Deserialize<'de> for Color {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum ColorRepr {
            Array([f32; 4]),
            Hex(String),
        }
        match ColorRepr::deserialize(deserializer)? {
            ColorRepr::Array(rgba) => Ok(Self(rgba)),
            ColorRepr::Hex(s) => Self::parse_hex(&s).map_err(serde::de::Error::custom),
        }
    }
}

impl Color {
    #[must_use]
    pub const fn rgba(r: f32, g: f32, b: f32, a: f32) -> Self {
        Self([r, g, b, a])
    }

    #[must_use]
    pub fn from_u8(rgba: [u8; 4]) -> Self {
        Self([
            f32::from(rgba[0]) / 255.0,
            f32::from(rgba[1]) / 255.0,
            f32::from(rgba[2]) / 255.0,
            f32::from(rgba[3]) / 255.0,
        ])
    }

    #[must_use]
    pub fn from_ui_kit(c: ui_kit::Rgba) -> Self {
        Self::from_u8(c.0)
    }

    pub fn parse_hex(s: &str) -> Result<Self, String> {
        ui_kit::Rgba::parse(s).map(Self::from_ui_kit)
    }

    #[must_use]
    pub fn to_hex(self) -> String {
        let to_u8 = |v: f32| -> u8 {
            if v.is_finite() {
                (v.clamp(0.0, 1.0) * 255.0).round() as u8
            } else {
                0
            }
        };
        let [r, g, b, a] = [
            to_u8(self.0[0]),
            to_u8(self.0[1]),
            to_u8(self.0[2]),
            to_u8(self.0[3]),
        ];
        if a == 0xff {
            format!("#{r:02x}{g:02x}{b:02x}")
        } else {
            format!("#{r:02x}{g:02x}{b:02x}{a:02x}")
        }
    }

    #[must_use]
    pub const fn with_alpha(self, a: f32) -> Self {
        Self([self.0[0], self.0[1], self.0[2], a])
    }
}

/// Complete theme token set used by all native `glyph-ui` surfaces.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ThemeTokens {
    pub bg_bar: Color,
    pub bg_panel: Color,
    pub bg_raised: Color,
    pub bg_selected: Color,
    pub bg_scrim: Color,
    pub border_subtle: Color,
    pub border_focused: Color,
    pub border_urgent: Color,
    pub text_primary: Color,
    pub text_muted: Color,
    pub accent: Color,
    pub radius_sm: f32,
    pub radius_md: f32,
    pub spacing: f32,
    pub bar_height: f32,
    pub titlebar_height: f32,
    pub border_width: f32,
    pub font_px: f32,
}

impl Default for ThemeTokens {
    fn default() -> Self {
        Self::dark()
    }
}

/// Partial deep-merge patch over [`ThemeTokens`] (inspired by declarative `+:` overrides).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ThemePatch {
    pub bg_bar: Option<Color>,
    pub bg_panel: Option<Color>,
    pub bg_raised: Option<Color>,
    pub bg_selected: Option<Color>,
    pub bg_scrim: Option<Color>,
    pub border_subtle: Option<Color>,
    pub border_focused: Option<Color>,
    pub border_urgent: Option<Color>,
    pub text_primary: Option<Color>,
    pub text_muted: Option<Color>,
    pub accent: Option<Color>,
    pub radius_sm: Option<f32>,
    pub radius_md: Option<f32>,
    pub spacing: Option<f32>,
    pub bar_height: Option<f32>,
    pub titlebar_height: Option<f32>,
    pub border_width: Option<f32>,
    pub font_px: Option<f32>,
}

impl ThemePatch {
    /// Parse a JSON theme patch (accepts `#rrggbb` / `#rrggbbaa` hex strings or `[r, g, b, a]` arrays).
    pub fn from_json(json: &str) -> Result<Self, String> {
        serde_json::from_str(json).map_err(|e| format!("invalid theme patch JSON: {e}"))
    }

    /// Deep-merge `overlay` on top of `self` (non-`None` fields in `overlay` take precedence).
    #[must_use]
    pub fn merge(&self, overlay: &Self) -> Self {
        Self {
            bg_bar: overlay.bg_bar.or(self.bg_bar),
            bg_panel: overlay.bg_panel.or(self.bg_panel),
            bg_raised: overlay.bg_raised.or(self.bg_raised),
            bg_selected: overlay.bg_selected.or(self.bg_selected),
            bg_scrim: overlay.bg_scrim.or(self.bg_scrim),
            border_subtle: overlay.border_subtle.or(self.border_subtle),
            border_focused: overlay.border_focused.or(self.border_focused),
            border_urgent: overlay.border_urgent.or(self.border_urgent),
            text_primary: overlay.text_primary.or(self.text_primary),
            text_muted: overlay.text_muted.or(self.text_muted),
            accent: overlay.accent.or(self.accent),
            radius_sm: overlay.radius_sm.or(self.radius_sm),
            radius_md: overlay.radius_md.or(self.radius_md),
            spacing: overlay.spacing.or(self.spacing),
            bar_height: overlay.bar_height.or(self.bar_height),
            titlebar_height: overlay.titlebar_height.or(self.titlebar_height),
            border_width: overlay.border_width.or(self.border_width),
            font_px: overlay.font_px.or(self.font_px),
        }
    }
}

impl ThemeTokens {
    /// Curated dark slate default theme.
    #[must_use]
    pub fn dark() -> Self {
        Self {
            bg_bar: Color::rgba(0.08, 0.09, 0.12, 0.94),
            bg_panel: Color::rgba(0.11, 0.12, 0.16, 0.96),
            bg_raised: Color::rgba(0.16, 0.18, 0.24, 0.98),
            bg_selected: Color::rgba(0.22, 0.30, 0.45, 0.98),
            bg_scrim: Color::rgba(0.02, 0.03, 0.05, 0.62),
            border_subtle: Color::rgba(0.24, 0.27, 0.34, 0.85),
            border_focused: Color::rgba(0.38, 0.68, 1.0, 1.0),
            border_urgent: Color::rgba(1.0, 0.42, 0.28, 1.0),
            text_primary: Color::rgba(0.92, 0.94, 0.98, 1.0),
            text_muted: Color::rgba(0.60, 0.65, 0.74, 1.0),
            accent: Color::rgba(0.42, 0.74, 1.0, 1.0),
            radius_sm: 4.0,
            radius_md: 8.0,
            spacing: 8.0,
            bar_height: 28.0,
            titlebar_height: 24.0,
            border_width: 1.5,
            font_px: 13.0,
        }
    }

    /// High-contrast dark preset for sharp legibility and distinct focus/urgent outlines.
    #[must_use]
    pub fn high_contrast() -> Self {
        Self {
            bg_bar: Color::rgba(0.02, 0.02, 0.03, 0.98),
            bg_panel: Color::rgba(0.04, 0.04, 0.06, 0.98),
            bg_raised: Color::rgba(0.10, 0.11, 0.14, 1.0),
            bg_selected: Color::rgba(0.14, 0.30, 0.56, 1.0),
            bg_scrim: Color::rgba(0.0, 0.0, 0.0, 0.78),
            border_subtle: Color::rgba(0.48, 0.52, 0.62, 1.0),
            border_focused: Color::rgba(0.30, 0.85, 1.0, 1.0),
            border_urgent: Color::rgba(1.0, 0.32, 0.22, 1.0),
            text_primary: Color::rgba(1.0, 1.0, 1.0, 1.0),
            text_muted: Color::rgba(0.78, 0.82, 0.88, 1.0),
            accent: Color::rgba(0.35, 0.88, 1.0, 1.0),
            radius_sm: 3.0,
            radius_md: 6.0,
            spacing: 8.0,
            bar_height: 30.0,
            titlebar_height: 26.0,
            border_width: 2.0,
            font_px: 13.5,
        }
    }

    /// Warm charcoal & amber preset.
    #[must_use]
    pub fn warm() -> Self {
        Self {
            bg_bar: Color::rgba(0.10, 0.09, 0.08, 0.95),
            bg_panel: Color::rgba(0.14, 0.12, 0.11, 0.96),
            bg_raised: Color::rgba(0.20, 0.17, 0.15, 0.98),
            bg_selected: Color::rgba(0.38, 0.27, 0.18, 0.98),
            bg_scrim: Color::rgba(0.04, 0.03, 0.02, 0.64),
            border_subtle: Color::rgba(0.33, 0.29, 0.25, 0.88),
            border_focused: Color::rgba(0.96, 0.68, 0.32, 1.0),
            border_urgent: Color::rgba(0.96, 0.36, 0.26, 1.0),
            text_primary: Color::rgba(0.96, 0.93, 0.88, 1.0),
            text_muted: Color::rgba(0.71, 0.66, 0.59, 1.0),
            accent: Color::rgba(0.98, 0.72, 0.36, 1.0),
            radius_sm: 4.0,
            radius_md: 8.0,
            spacing: 8.0,
            bar_height: 28.0,
            titlebar_height: 24.0,
            border_width: 1.5,
            font_px: 13.0,
        }
    }

    /// Convert from a shared `ui_kit::Theme` into `glyph-ui` shader tokens.
    #[must_use]
    pub fn from_ui_kit(theme: &ui_kit::Theme) -> Self {
        let base = Self::dark();
        Self {
            bg_bar: Color::from_ui_kit(theme.surface.bar),
            bg_panel: Color::from_ui_kit(theme.surface.panel),
            bg_raised: Color::from_ui_kit(theme.surface.raised),
            bg_selected: Color::from_ui_kit(theme.surface.selected),
            bg_scrim: Color::from_ui_kit(theme.surface.scrim),
            border_subtle: Color::from_ui_kit(theme.border.subtle),
            border_focused: Color::from_ui_kit(theme.border.focus),
            border_urgent: Color::from_ui_kit(theme.tone.error),
            text_primary: Color::from_ui_kit(theme.text.primary),
            text_muted: Color::from_ui_kit(theme.text.muted),
            accent: Color::from_ui_kit(theme.tone.info),
            radius_sm: theme.radius.sm,
            radius_md: theme.radius.md,
            spacing: theme.space.md,
            bar_height: theme.size.status_bar.max(base.bar_height),
            titlebar_height: base.titlebar_height,
            border_width: base.border_width,
            font_px: theme.font.body,
        }
    }

    /// Build a theme by layering a JSON [`ThemePatch`] onto [`ThemeTokens::default`].
    pub fn from_json_patch(json: &str) -> Result<Self, String> {
        Self::default().apply_json_patch(json)
    }

    /// Layer a JSON [`ThemePatch`] onto a copy of `self`.
    pub fn apply_json_patch(&self, json: &str) -> Result<Self, String> {
        let patch = ThemePatch::from_json(json)?;
        Ok(self.apply_patch(&patch))
    }

    /// Overlay non-`None` fields from `patch` onto a copy of `self`.
    #[must_use]
    pub fn apply_patch(&self, patch: &ThemePatch) -> Self {
        let mut out = self.clone();
        if let Some(v) = patch.bg_bar {
            out.bg_bar = v;
        }
        if let Some(v) = patch.bg_panel {
            out.bg_panel = v;
        }
        if let Some(v) = patch.bg_raised {
            out.bg_raised = v;
        }
        if let Some(v) = patch.bg_selected {
            out.bg_selected = v;
        }
        if let Some(v) = patch.bg_scrim {
            out.bg_scrim = v;
        }
        if let Some(v) = patch.border_subtle {
            out.border_subtle = v;
        }
        if let Some(v) = patch.border_focused {
            out.border_focused = v;
        }
        if let Some(v) = patch.border_urgent {
            out.border_urgent = v;
        }
        if let Some(v) = patch.text_primary {
            out.text_primary = v;
        }
        if let Some(v) = patch.text_muted {
            out.text_muted = v;
        }
        if let Some(v) = patch.accent {
            out.accent = v;
        }
        if let Some(v) = patch.radius_sm {
            out.radius_sm = v;
        }
        if let Some(v) = patch.radius_md {
            out.radius_md = v;
        }
        if let Some(v) = patch.spacing {
            out.spacing = v;
        }
        if let Some(v) = patch.bar_height {
            out.bar_height = v;
        }
        if let Some(v) = patch.titlebar_height {
            out.titlebar_height = v;
        }
        if let Some(v) = patch.border_width {
            out.border_width = v;
        }
        if let Some(v) = patch.font_px {
            out.font_px = v;
        }
        out
    }

    /// Apply a sequence of [`ThemePatch`] layers in order onto a copy of `self`.
    #[must_use]
    pub fn apply_patches(&self, patches: &[ThemePatch]) -> Self {
        patches
            .iter()
            .fold(self.clone(), |acc, patch| acc.apply_patch(patch))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_color_parsing_and_roundtrip() {
        let rgb = Color::parse_hex("#38bdf8").expect("parse 6-digit hex");
        assert!((rgb.0[0] - 0x38 as f32 / 255.0).abs() < 1e-5);
        assert!((rgb.0[1] - 0xbd as f32 / 255.0).abs() < 1e-5);
        assert!((rgb.0[2] - 0xf8 as f32 / 255.0).abs() < 1e-5);
        assert!((rgb.0[3] - 1.0).abs() < 1e-5);
        assert_eq!(rgb.to_hex(), "#38bdf8");

        let rgba = Color::parse_hex("#11223380").expect("parse 8-digit hex");
        assert!((rgba.0[3] - 0x80 as f32 / 255.0).abs() < 1e-5);
        assert_eq!(rgba.to_hex(), "#11223380");

        assert!(Color::parse_hex("38bdf8").is_err());
        assert!(Color::parse_hex("#fff").is_err());
        assert!(Color::parse_hex("#zzzzzz").is_err());
    }

    #[test]
    fn theme_patch_merge_and_apply_preserves_untouched_tokens() {
        let base = ThemeTokens::dark();
        let p1 = ThemePatch {
            accent: Some(Color::parse_hex("#ff8800").unwrap()),
            bar_height: Some(34.0),
            ..ThemePatch::default()
        };
        let p2 = ThemePatch {
            bar_height: Some(36.0),
            font_px: Some(15.0),
            ..ThemePatch::default()
        };

        let merged = p1.merge(&p2);
        let themed = base.apply_patch(&merged);
        assert_eq!(themed.accent, Color::parse_hex("#ff8800").unwrap());
        assert_eq!(themed.bar_height, 36.0);
        assert_eq!(themed.font_px, 15.0);
        assert_eq!(themed.bg_panel, base.bg_panel);
        assert_eq!(themed.titlebar_height, base.titlebar_height);

        // Applying patches sequentially matches merging then applying.
        assert_eq!(base.apply_patches(&[p1, p2]), themed);
    }

    #[test]
    fn from_json_patch_accepts_hex_and_float_arrays_and_rejects_bad_input() {
        let json = r##"{
            "accent": "#ff6600",
            "bg_bar": [0.05, 0.06, 0.08, 0.95],
            "font_px": 14.5,
            "radius_md": 10.0
        }"##;
        let themed = ThemeTokens::from_json_patch(json).expect("valid JSON patch");
        assert_eq!(themed.accent, Color::parse_hex("#ff6600").unwrap());
        assert_eq!(themed.bg_bar, Color::rgba(0.05, 0.06, 0.08, 0.95));
        assert_eq!(themed.font_px, 14.5);
        assert_eq!(themed.radius_md, 10.0);
        assert_eq!(themed.bg_panel, ThemeTokens::dark().bg_panel);

        // Chained JSON layering on warm preset.
        let warm_layered = ThemeTokens::warm()
            .apply_json_patch(r##"{"border_focused": "#f59e0b"}"##)
            .expect("warm layer");
        assert_eq!(
            warm_layered.border_focused,
            Color::parse_hex("#f59e0b").unwrap()
        );
        assert_eq!(warm_layered.bg_bar, ThemeTokens::warm().bg_bar);

        // Unknown fields and malformed hex strings fail loudly.
        assert!(ThemeTokens::from_json_patch(r#"{"unknown_key": 1}"#).is_err());
        assert!(ThemeTokens::from_json_patch(r##"{"accent": "#12345"}"##).is_err());
    }

    #[test]
    fn presets_are_distinct_and_well_formed() {
        let dark = ThemeTokens::dark();
        let hc = ThemeTokens::high_contrast();
        let warm = ThemeTokens::warm();
        assert_eq!(ThemeTokens::default(), dark);
        assert_ne!(dark, hc);
        assert_ne!(dark, warm);
        assert_ne!(hc, warm);

        for theme in [&dark, &hc, &warm] {
            assert!(theme.bar_height > 0.0);
            assert!(theme.titlebar_height > 0.0);
            assert!(theme.font_px > 0.0);
            for c in [
                theme.bg_bar,
                theme.bg_panel,
                theme.bg_raised,
                theme.bg_selected,
                theme.bg_scrim,
                theme.border_subtle,
                theme.border_focused,
                theme.border_urgent,
                theme.text_primary,
                theme.text_muted,
                theme.accent,
            ] {
                for ch in c.0 {
                    assert!(ch.is_finite() && (0.0..=1.0).contains(&ch));
                }
            }
        }
    }
}
