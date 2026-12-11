//! Layer-shell surfaces (HUD bars, docks, minimaps, overlays) and exclusive-zone working area.

use serde::{Deserialize, Serialize};

use crate::geom::Rect2D;
use crate::ids::{LayerSurfaceId, OutputId, SurfaceId};

/// Depth band for layer surfaces relative to normal workspace windows.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub enum LayerZ {
    Background,
    Bottom,
    #[default]
    Top,
    Overlay,
}

/// Which edges of an output a layer surface anchors to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerAnchor {
    pub top: bool,
    pub bottom: bool,
    pub left: bool,
    pub right: bool,
}

impl LayerAnchor {
    pub const TOP_BAR: Self = Self {
        top: true,
        bottom: false,
        left: true,
        right: true,
    };
    pub const BOTTOM_BAR: Self = Self {
        top: false,
        bottom: true,
        left: true,
        right: true,
    };
    pub const LEFT_RAIL: Self = Self {
        top: true,
        bottom: true,
        left: true,
        right: false,
    };
    pub const RIGHT_RAIL: Self = Self {
        top: true,
        bottom: true,
        left: false,
        right: true,
    };
    pub const CENTER: Self = Self {
        top: false,
        bottom: false,
        left: false,
        right: false,
    };
}

/// Keyboard focus policy for a layer surface.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyboardInteractivity {
    #[default]
    None,
    OnDemand,
    Exclusive,
}

/// Screen-space layer surface anchored to an output.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LayerSurface {
    pub id: LayerSurfaceId,
    pub surface: SurfaceId,
    pub output: OutputId,
    pub layer: LayerZ,
    pub anchor: LayerAnchor,
    /// Desired `(width, height)` in logical px (`0.0` along an axis anchored on both sides stretches).
    pub size: (f32, f32),
    /// Outer margins `[top, right, bottom, left]`.
    pub margin: [f32; 4],
    /// Exclusive zone reserved from the output's working area (`> 0.0` shrinks working area).
    pub exclusive_zone: f32,
    pub keyboard: KeyboardInteractivity,
    pub visible: bool,
}

/// Placed layer surface rectangle in output-local logical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlacedLayer {
    pub id: LayerSurfaceId,
    pub surface: SurfaceId,
    pub layer: LayerZ,
    pub rect: Rect2D,
}

/// Compute output working area and placed rects for all visible layer surfaces on one output.
#[must_use]
pub fn arrange_layers(
    output_size: (f32, f32),
    layers: &[&LayerSurface],
) -> (Rect2D, Vec<PlacedLayer>) {
    let mut left = 0.0_f32;
    let mut right = 0.0_f32;
    let mut top = 0.0_f32;
    let mut bottom = 0.0_f32;
    let mut placed = Vec::with_capacity(layers.len());

    for ls in layers {
        if !ls.visible {
            continue;
        }
        let [mt, mr, mb, ml] = ls.margin;
        let avail_x = left;
        let avail_y = top;
        let avail_w = (output_size.0 - left - right).max(0.0);
        let avail_h = (output_size.1 - top - bottom).max(0.0);

        let w = if ls.anchor.left && ls.anchor.right && ls.size.0 <= 0.0 {
            (avail_w - ml - mr).max(0.0)
        } else {
            ls.size.0.min(avail_w)
        };
        let h = if ls.anchor.top && ls.anchor.bottom && ls.size.1 <= 0.0 {
            (avail_h - mt - mb).max(0.0)
        } else {
            ls.size.1.min(avail_h)
        };

        let x = if ls.anchor.left && !ls.anchor.right {
            avail_x + ml
        } else if ls.anchor.right && !ls.anchor.left {
            output_size.0 - right - mr - w
        } else {
            avail_x + ml + ((avail_w - ml - mr - w) * 0.5).max(0.0)
        };
        let y = if ls.anchor.top && !ls.anchor.bottom {
            avail_y + mt
        } else if ls.anchor.bottom && !ls.anchor.top {
            output_size.1 - bottom - mb - h
        } else {
            avail_y + mt + ((avail_h - mt - mb - h) * 0.5).max(0.0)
        };

        placed.push(PlacedLayer {
            id: ls.id,
            surface: ls.surface,
            layer: ls.layer,
            rect: Rect2D::new(x, y, w, h),
        });

        if ls.exclusive_zone > 0.0 {
            if ls.anchor.top && !ls.anchor.bottom {
                top += ls.exclusive_zone + mt + mb;
            } else if ls.anchor.bottom && !ls.anchor.top {
                bottom += ls.exclusive_zone + mt + mb;
            } else if ls.anchor.left && !ls.anchor.right {
                left += ls.exclusive_zone + ml + mr;
            } else if ls.anchor.right && !ls.anchor.left {
                right += ls.exclusive_zone + ml + mr;
            }
        }
    }

    let working = Rect2D::new(
        left,
        top,
        (output_size.0 - left - right).max(0.0),
        (output_size.1 - top - bottom).max(0.0),
    );
    (working, placed)
}
