//! Compact 2D box/flex layout primitives for flat `glyph-ui` surfaces.

use serde::{Deserialize, Serialize};

/// Sizing constraint along one axis.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub enum Size {
    Fixed(f32),
    Fill {
        weight: f32,
    },
    #[default]
    Fit,
    Rel(f32),
}

/// Child layout direction inside a container.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Flow {
    #[default]
    Row,
    Column,
    Overlay,
}

/// Cross-axis alignment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Align {
    #[default]
    Start,
    Center,
    End,
    Stretch,
}

/// Four-sided padding or margin in logical pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Edges {
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    pub left: f32,
}

impl Edges {
    #[must_use]
    pub const fn all(v: f32) -> Self {
        Self {
            top: v,
            right: v,
            bottom: v,
            left: v,
        }
    }

    #[must_use]
    pub const fn xy(x: f32, y: f32) -> Self {
        Self {
            top: y,
            right: x,
            bottom: y,
            left: x,
        }
    }
}

/// Box walk constraints (size, min/max, margin).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Walk {
    pub width: Size,
    pub height: Size,
    pub min_width: f32,
    pub min_height: f32,
    pub max_width: Option<f32>,
    pub max_height: Option<f32>,
    pub margin: Edges,
}

/// Layout tree node consumed by [`solve_layout`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LayoutNode {
    pub id: String,
    pub walk: Walk,
    pub flow: Flow,
    pub align: Align,
    pub padding: Edges,
    pub gap: f32,
    pub intrinsic: (f32, f32),
    pub children: Vec<LayoutNode>,
}

/// Solved rectangle for a [`LayoutNode`] in surface-local logical px (`[x, y, w, h]`).
#[derive(Clone, Debug, PartialEq)]
pub struct SolvedRect {
    pub id: String,
    pub rect: [f32; 4],
}

/// Stage 0 stub solver; Lane B replaces with full recursive flex/fit/rel/min/max solver + tests.
#[must_use]
pub fn solve_layout(root: &LayoutNode, available: (f32, f32)) -> Vec<SolvedRect> {
    vec![SolvedRect {
        id: root.id.clone(),
        rect: [0.0, 0.0, available.0.max(0.0), available.1.max(0.0)],
    }]
}
