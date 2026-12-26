//! Seat focus and ray-hit target types.

use std::collections::BTreeMap;

use glam::Vec2;
use serde::{Deserialize, Serialize};

use crate::ids::{LayerSurfaceId, OutputId, WindowId};

/// Interactive chrome region hit on a window frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ChromePart {
    TitleBar,
    CloseButton,
    ResizeEdge(u8),
}

/// Logical target resolved from a screen-space or 3D ray pointer hit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HitTarget {
    Window(WindowId),
    Layer(LayerSurfaceId),
    Chrome(WindowId, ChromePart),
    Empty,
}

/// Detailed ray/screen hit result for pointer routing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PointerHit {
    pub target: HitTarget,
    /// Target-local coordinates (`+X` right, `+Y` down).
    pub local_pos: Vec2,
    /// Ray distance from camera origin (`0.0` for screen-space layers).
    pub distance: f32,
}

impl PointerHit {
    /// A miss.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            target: HitTarget::Empty,
            local_pos: Vec2::ZERO,
            distance: f32::INFINITY,
        }
    }
}

/// Active input seat tracking active output, keyboard focus, bounded focus history, and
/// per-output remembered focus.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Seat {
    pub active_output: Option<OutputId>,
    pub keyboard_focus: Option<WindowId>,
    pub focus_history: Vec<WindowId>,
    pub output_focus: BTreeMap<OutputId, WindowId>,
}

impl Seat {
    pub const HISTORY_CAP: usize = 64;

    /// Record a window as focused and push it onto the bounded focus history stack.
    pub fn set_keyboard_focus(&mut self, window: Option<WindowId>) {
        self.keyboard_focus = window;
        if let Some(id) = window {
            self.focus_history.retain(|&w| w != id);
            self.focus_history.push(id);
            if self.focus_history.len() > Self::HISTORY_CAP {
                let excess = self.focus_history.len() - Self::HISTORY_CAP;
                self.focus_history.drain(0..excess);
            }
        }
    }
}
