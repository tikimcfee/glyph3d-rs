//! Pure GPU-ready UI draw IR consumed by `glyph-compose`.

use serde::{Deserialize, Serialize};

use crate::display_width::display_width;
use crate::layout::clean_non_neg;

/// Instanced rounded/bordered rectangle emitted by `glyph-ui`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct UiRect {
    /// `[x, y, width, height]` in surface-local logical pixels (top-left origin, +Y down).
    pub rect: [f32; 4],
    /// sRGB RGBA fill color (`0..1`).
    pub fill: [f32; 4],
    /// sRGB RGBA border color (`0..1`).
    pub border: [f32; 4],
    pub border_width: f32,
    pub radius: f32,
    /// Corner mask: `0` = all four; bits `1=BL, 2=BR, 4=TR, 8=TL`.
    pub corners: u32,
    /// Local sub-layer depth bias (`larger = nearer`).
    pub z: f32,
}

/// Text run emitted by `glyph-ui` (rendered via `glyph-compose`'s Slug font pipeline).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UiText {
    /// Top-left anchor `[x, y]` in surface-local logical pixels.
    pub pos: [f32; 2],
    pub text: String,
    pub color: [f32; 4],
    pub font_px: f32,
    pub max_width: Option<f32>,
    pub z: f32,
}

/// Named hit region inside a UI surface (buttons, tabs, minimap workspaces, palette items).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UiHitBox {
    pub id: String,
    pub rect: [f32; 4],
}

/// Complete retained/emitted draw list for one `glyph-ui` surface.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UiDrawList {
    pub size: (f32, f32),
    pub rects: Vec<UiRect>,
    pub texts: Vec<UiText>,
    pub hit_boxes: Vec<UiHitBox>,
}

impl UiDrawList {
    #[must_use]
    pub fn new(width: f32, height: f32) -> Self {
        Self {
            size: (width, height),
            rects: Vec::new(),
            texts: Vec::new(),
            hit_boxes: Vec::new(),
        }
    }

    /// Return the topmost hit box id containing surface-local `(x, y)`.
    #[must_use]
    pub fn hit_test(&self, x: f32, y: f32) -> Option<&str> {
        self.hit_boxes.iter().rev().find_map(|hb| {
            let [rx, ry, rw, rh] = hb.rect;
            (x >= rx && x <= rx + rw && y >= ry && y <= ry + rh).then_some(hb.id.as_str())
        })
    }
}

// Geometry helpers shared by the builders (chrome, dock, settings, templates).

/// Average glyph advance as a fraction of the font size, for text width estimates.
const TEXT_ADVANCE: f32 = 0.6;

/// Estimated width of `text` at `font_px`, measured in Unicode display columns.
#[inline]
pub(crate) fn approx_text_width(text: &str, font_px: f32) -> f32 {
    display_width(text) as f32 * clean_non_neg(font_px) * TEXT_ADVANCE
}

/// `v`, or `0.0` when it is not finite.
#[inline]
pub(crate) fn clean_finite(v: f32) -> f32 {
    if v.is_finite() {
        v
    } else {
        0.0
    }
}

/// `c` with every channel clamped to `0..=1` (non-finite channels become `0`).
#[inline]
pub(crate) fn clean_color(c: [f32; 4]) -> [f32; 4] {
    c.map(|v| {
        if v.is_finite() {
            v.clamp(0.0, 1.0)
        } else {
            0.0
        }
    })
}

/// Clip `rect` to `[0..bounds.0, 0..bounds.1]`; `None` when empty or non-finite.
pub(crate) fn clip_to_bounds(rect: [f32; 4], bounds: (f32, f32)) -> Option<[f32; 4]> {
    let bw = clean_non_neg(bounds.0);
    let bh = clean_non_neg(bounds.1);
    if bw <= 0.0 || bh <= 0.0 {
        return None;
    }
    let x0 = clean_finite(rect[0]).clamp(0.0, bw);
    let y0 = clean_finite(rect[1]).clamp(0.0, bh);
    let x1 = (clean_finite(rect[0]) + clean_non_neg(rect[2])).clamp(0.0, bw);
    let y1 = (clean_finite(rect[1]) + clean_non_neg(rect[3])).clamp(0.0, bh);
    let w = x1 - x0;
    let h = y1 - y0;
    if w > 0.0 && h > 0.0 && w.is_finite() && h.is_finite() {
        Some([x0, y0, w, h])
    } else {
        None
    }
}

/// Top of a `font_px` line centered vertically in `rect`.
#[inline]
pub(crate) fn text_y_centered(rect: [f32; 4], font_px: f32) -> f32 {
    rect[1] + ((rect[3] - clean_non_neg(font_px)).max(0.0) * 0.5)
}

/// `radius`, at most half of `rect`'s smaller side.
#[inline]
pub(crate) fn safe_radius(radius: f32, rect: [f32; 4]) -> f32 {
    clean_non_neg(radius).min(rect[2] * 0.5).min(rect[3] * 0.5)
}

/// `border_width`, at most half of `rect`'s smaller side.
#[inline]
pub(crate) fn safe_border(border_width: f32, rect: [f32; 4]) -> f32 {
    clean_non_neg(border_width)
        .min(rect[2] * 0.5)
        .min(rect[3] * 0.5)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approx_text_width_uses_display_columns() {
        let px = 14.0;
        let col = approx_text_width("a", px);
        assert!((approx_text_width("漢", px) - 2.0 * col).abs() < 1e-5);
        assert!((approx_text_width("🔥", px) - 2.0 * col).abs() < 1e-5);
        assert!((approx_text_width("👨‍👩‍👧", px) - 2.0 * col).abs() < 1e-5);
        assert!((approx_text_width("👍🏽", px) - 2.0 * col).abs() < 1e-5);
        assert!((approx_text_width("❤️", px) - 2.0 * col).abs() < 1e-5);
        assert!((approx_text_width("❤︎", px) - col).abs() < 1e-5);
        assert!((approx_text_width("🇺🇸", px) - 2.0 * col).abs() < 1e-5);
        assert!((approx_text_width("e\u{0301}", px) - col).abs() < 1e-5);
    }
}
