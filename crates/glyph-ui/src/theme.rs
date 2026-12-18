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

    /// Parse `#rrggbb` or `#rrggbbaa` into sRGB `0..=1` RGBA floats.
    pub fn parse_hex(text: &str) -> Result<Self, String> {
        let hex = text
            .strip_prefix('#')
            .ok_or_else(|| format!("colour '{text}' must start with #"))?;
        if !(hex.len() == 6 || hex.len() == 8) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("colour '{text}' must be #rrggbb or #rrggbbaa"));
        }
        let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).unwrap_or(0);
        let a = if hex.len() == 8 { byte(6) } else { 0xff };
        Ok(Self::from_u8([byte(0), byte(2), byte(4), a]))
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
    pub titlebar_height: f32,
    pub border_width: f32,
    pub font_px: f32,
}

impl Default for ThemeTokens {
    fn default() -> Self {
        Self::dark()
    }
}

impl ThemeTokens {
    /// Curated dark slate default theme.
    #[must_use]
    pub fn dark() -> Self {
        Self {
            bg_bar: Color::rgba(0.075, 0.085, 0.115, 0.95),
            bg_panel: Color::rgba(0.105, 0.118, 0.155, 0.96),
            bg_raised: Color::rgba(0.145, 0.165, 0.215, 0.96),
            bg_selected: Color::rgba(0.18, 0.25, 0.37, 0.92),
            bg_scrim: Color::rgba(0.02, 0.03, 0.05, 0.62),
            border_subtle: Color::rgba(0.28, 0.32, 0.40, 0.36),
            border_focused: Color::rgba(0.42, 0.65, 0.92, 0.88),
            border_urgent: Color::rgba(0.96, 0.44, 0.34, 0.95),
            text_primary: Color::rgba(0.91, 0.93, 0.97, 1.0),
            text_muted: Color::rgba(0.58, 0.63, 0.72, 1.0),
            accent: Color::rgba(0.46, 0.70, 0.95, 1.0),
            radius_sm: 5.0,
            radius_md: 8.0,
            spacing: 8.0,
            titlebar_height: 24.0,
            border_width: 1.0,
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
            border_subtle: Color::rgba(0.35, 0.31, 0.27, 0.42),
            border_focused: Color::rgba(0.92, 0.66, 0.34, 0.90),
            border_urgent: Color::rgba(0.96, 0.38, 0.28, 0.95),
            text_primary: Color::rgba(0.96, 0.93, 0.88, 1.0),
            text_muted: Color::rgba(0.71, 0.66, 0.59, 1.0),
            accent: Color::rgba(0.95, 0.70, 0.38, 1.0),
            radius_sm: 5.0,
            radius_md: 8.0,
            spacing: 8.0,
            titlebar_height: 24.0,
            border_width: 1.0,
            font_px: 13.0,
        }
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
    fn presets_are_distinct_and_well_formed() {
        let dark = ThemeTokens::dark();
        let hc = ThemeTokens::high_contrast();
        let warm = ThemeTokens::warm();
        assert_eq!(ThemeTokens::default(), dark);
        assert_ne!(dark, hc);
        assert_ne!(dark, warm);
        assert_ne!(hc, warm);

        for theme in [&dark, &hc, &warm] {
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
