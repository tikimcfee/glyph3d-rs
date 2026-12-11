//! Pure GPU-ready UI draw IR consumed by `glyph-compose`.

use serde::{Deserialize, Serialize};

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
