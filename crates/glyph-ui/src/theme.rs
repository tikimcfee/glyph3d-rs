//! Deep-merge theme tokens for native `glyph-ui` surfaces (zero `egui`).

use serde::{Deserialize, Serialize};

/// sRGB 0..1 RGBA color for GPU shaders.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Color(pub [f32; 4]);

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
}

/// Partial deep-merge patch over [`ThemeTokens`] (inspired by declarative `+:` overrides).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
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

impl ThemeTokens {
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
}
