//! Clean-room niri scrolling-strip layout engine implementing [`crate::layout::LayoutEngine`].
//!
//! Stage 0 stub: Lane A lifts and generalizes the unit-tested pure niri strip logic from
//! `origin/wt/colm-d:crates/wall-core/src/desktop.rs` (built from `research/niri-layout-semantics-2026-12-11.md`).

use glam::{Vec2, Vec3};

use crate::geom::{Bounds3D, ClipBox, Rect2D, Transform3D};
use crate::ids::WindowId;
use crate::layout::{
    Direction, FocusResult, LayoutEngine, LayoutHint, LayoutInput, LayoutMode, PlacedWindow, Side,
};

/// Clean-room niri scrolling strip of stacked/tabbed columns.
#[derive(Clone, Debug, Default)]
pub struct StripLayout {
    /// Stage 0 placeholder list; Lane A replaces this with full columns/panes/presets/view rules.
    pub order: Vec<WindowId>,
    pub active: Option<WindowId>,
}

impl StripLayout {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl LayoutEngine for StripLayout {
    fn mode(&self) -> LayoutMode {
        LayoutMode::Strip
    }

    fn insert_window(&mut self, id: WindowId, near: Option<WindowId>, activate: bool) {
        if self.order.contains(&id) {
            if activate {
                self.active = Some(id);
            }
            return;
        }
        let pos = near
            .and_then(|n| self.order.iter().position(|&w| w == n).map(|i| i + 1))
            .unwrap_or(self.order.len());
        self.order.insert(pos, id);
        if activate || self.active.is_none() {
            self.active = Some(id);
        }
    }

    fn remove_window(&mut self, id: WindowId) -> bool {
        let Some(idx) = self.order.iter().position(|&w| w == id) else {
            return false;
        };
        self.order.remove(idx);
        if self.active == Some(id) {
            self.active = self
                .order
                .get(idx)
                .or_else(|| idx.checked_sub(1).and_then(|i| self.order.get(i)))
                .copied();
        }
        true
    }

    fn focus_window(&mut self, id: WindowId) -> bool {
        if self.order.contains(&id) {
            self.active = Some(id);
            true
        } else {
            false
        }
    }

    fn active_window(&self) -> Option<WindowId> {
        self.active
    }

    fn focus_dir(&mut self, dir: Direction) -> FocusResult {
        let Some(cur) = self.active else {
            return FocusResult::Empty;
        };
        let Some(idx) = self.order.iter().position(|&w| w == cur) else {
            return FocusResult::Empty;
        };
        match dir {
            Direction::Left => {
                if let Some(prev) = idx.checked_sub(1).and_then(|i| self.order.get(i)).copied() {
                    self.active = Some(prev);
                    FocusResult::Moved(prev)
                } else {
                    FocusResult::AtEdge(dir)
                }
            }
            Direction::Right => {
                if let Some(&next) = self.order.get(idx + 1) {
                    self.active = Some(next);
                    FocusResult::Moved(next)
                } else {
                    FocusResult::AtEdge(dir)
                }
            }
            Direction::Up | Direction::Down => FocusResult::AtEdge(dir),
        }
    }

    fn focus_first(&mut self) -> Option<WindowId> {
        self.active = self.order.first().copied();
        self.active
    }

    fn focus_last(&mut self) -> Option<WindowId> {
        self.active = self.order.last().copied();
        self.active
    }

    fn move_dir(&mut self, _dir: Direction) -> bool {
        false
    }

    fn consume_or_expel(&mut self, _side: Side) -> bool {
        false
    }

    fn cycle_width_preset(&mut self, _forward: bool, _input: LayoutInput) -> bool {
        false
    }

    fn cycle_height_preset(&mut self, _forward: bool, _input: LayoutInput) -> bool {
        false
    }

    fn toggle_full_width(&mut self) -> bool {
        false
    }

    fn toggle_tabbed(&mut self) -> bool {
        false
    }

    fn layout(
        &self,
        input: LayoutInput,
        workspace_origin: Vec3,
        depth_of: &dyn Fn(WindowId) -> f32,
    ) -> Vec<PlacedWindow> {
        let work_w = (input.working_area.width - 2.0 * input.pad).max(1.0);
        let work_h = (input.working_area.height - 2.0 * input.pad).max(1.0);
        let col_w = ((work_w + input.gap) * 0.5 - input.gap).max(120.0);
        let mut cursor_x = input.pad;
        let mut out = Vec::with_capacity(self.order.len());
        for &id in &self.order {
            let local_rect = Rect2D::new(cursor_x, input.pad, col_w, work_h);
            let pose = Transform3D::from_translation(Vec3::new(
                workspace_origin.x + local_rect.x,
                workspace_origin.y - local_rect.y,
                workspace_origin.z,
            ));
            let bounds =
                Bounds3D::volume(local_rect.width, local_rect.height, depth_of(id).max(0.0));
            let clip = ClipBox::from_slab(pose, bounds);
            out.push(PlacedWindow {
                id,
                local_rect,
                pose,
                bounds,
                clip,
                shown: true,
                tab_info: None,
            });
            cursor_x += col_w + input.gap;
        }
        out
    }

    fn view_target(&self, _input: LayoutInput, current_offset: f32) -> f32 {
        current_offset
    }

    fn drag_hint(&self, _local_pt: Vec2, _input: LayoutInput) -> Option<LayoutHint> {
        None
    }

    fn drop_window(&mut self, _id: WindowId, _local_pt: Vec2, _input: LayoutInput) -> bool {
        false
    }

    fn windows(&self) -> Vec<WindowId> {
        self.order.clone()
    }
}
