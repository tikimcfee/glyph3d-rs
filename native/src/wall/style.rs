//! The wall's visual style knobs (`WallStyle`), seeded from `[wall]` and `[lod]` in
//! `config/defaults.toml`: plain data the renderer and the glyph source both read.

use crate::config::WallSettings;

/// Visual style knobs for the wall canvas and terminals (seeded from `[wall]` in `config/defaults.toml`).
#[derive(Clone, Debug, PartialEq)]
pub struct WallStyle {
    pub clear_color: [f32; 4],
    pub panel_opacity: f32,
    pub panel_padding: f32,
    pub border_width_px: f32,
    pub border_focused_scale: f32,
    pub border_focused_color: [f32; 4],
    pub border_unfocused_color: [f32; 4],
    pub cursor_color: [f32; 4],
    pub cursor_fill_opacity: f32,
    pub cursor_border_px: f32,
    pub cursor_blink_ms: u32,
    pub greek_px: f32,
    pub underline_y: f32,
    pub strike_y: f32,
    pub line_thickness: f32,
    pub line_thickness_scale: f32,
    pub underline_raise: f32,
    pub curly_amplitude: f32,
    pub dim_alpha: f32,
    /// Physical pixels per cell row below which terminals skip cell fill/ink/cursor
    /// passes and draw their mean-ink-tinted panel only (`0.0` = always draw cells).
    pub show_glyphs_px: f32,
    /// Multiplier on mean ink coverage for far-zoom panel tint (`[lod] backdrop_gain`).
    pub far_backdrop_gain: f32,
    /// Corner radius of a terminal's panel in physical px (`0.0` = square; the
    /// wall's `cornerRadius`). The shader rounds less on a panel too small for it.
    pub panel_corner_radius_px: f32,
}

impl From<&WallSettings> for WallStyle {
    fn from(s: &WallSettings) -> Self {
        let lod = &crate::config::settings().lod;
        Self {
            clear_color: s.clear_color,
            panel_opacity: s.panel_opacity,
            panel_padding: s.panel_padding,
            border_width_px: s.border_width_px,
            border_focused_scale: s.border_focused_scale,
            border_focused_color: s.border_focused_color,
            border_unfocused_color: s.border_unfocused_color,
            cursor_color: s.cursor_color,
            cursor_fill_opacity: s.cursor_fill_opacity,
            cursor_border_px: s.cursor_border_px,
            cursor_blink_ms: s.cursor_blink_ms,
            greek_px: s.greek_px,
            underline_y: s.underline_y,
            strike_y: s.strike_y,
            line_thickness: s.line_thickness,
            line_thickness_scale: s.line_thickness_scale,
            underline_raise: s.underline_raise,
            curly_amplitude: s.curly_amplitude,
            dim_alpha: s.dim_alpha,
            show_glyphs_px: lod.show_glyphs_px,
            far_backdrop_gain: lod.backdrop_gain,
            panel_corner_radius_px: 0.0,
        }
    }
}

impl Default for WallStyle {
    fn default() -> Self {
        Self::from(&crate::config::settings().wall)
    }
}
