//! Floating window placement/resizing and interactive live resize drag state for [`WmState`].

use super::*;

/// Tracks windows currently participating in an interactive live resize drag
/// (`WindowStateFlags::resizing = true`).
#[derive(Default)]
pub(super) struct ResizeDragState {
    windows: BTreeSet<WindowId>,
}

impl ResizeDragState {
    pub(super) fn new() -> Self {
        Self {
            windows: BTreeSet::new(),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.windows.is_empty()
    }

    pub(super) fn contains(&self, window: WindowId) -> bool {
        self.windows.contains(&window)
    }

    pub(super) fn clear(&mut self) {
        self.windows.clear();
    }

    pub(super) fn clear_if_contains(&mut self, window: WindowId) {
        if self.windows.contains(&window) {
            self.windows.clear();
        }
    }

    pub(super) fn clear_if_any(&mut self, pred: impl FnMut(&WindowId) -> bool) {
        if self.windows.iter().any(pred) {
            self.windows.clear();
        }
    }

    fn iter(&self) -> impl Iterator<Item = &WindowId> {
        self.windows.iter()
    }

    fn equals(&self, next: &BTreeSet<WindowId>) -> bool {
        self.windows == *next
    }

    fn replace(&mut self, next: BTreeSet<WindowId>) {
        self.windows = next;
    }
}

impl WmState {
    // --- floating ---

    /// Whether `id` currently sits in its workspace's floating layer.
    #[must_use]
    pub fn is_floating_window(&self, id: WindowId) -> bool {
        self.window_workspace
            .get(&id)
            .and_then(|ws| self.workspaces.get(ws))
            .is_some_and(|ws| ws.floating.contains(&id))
    }

    /// Output-local floating rectangle of `id` when it is currently floating.
    #[must_use]
    pub fn floating_rect(&self, id: WindowId) -> Option<Rect2D> {
        if !self.is_floating_window(id) {
            return None;
        }
        self.windows.get(&id).and_then(|w| w.floating_rect)
    }

    /// Move `id` between its workspace's strip and its floating layer.
    pub(super) fn set_floating(&mut self, id: WindowId, floating: bool) {
        let Some(ws_id) = self.workspace_of(id) else {
            return;
        };
        let Some(output) = self.output_of(ws_id) else {
            return;
        };
        let input = self.layout_input(output);
        let wa = self.working_area(output);
        self.resize_drag.clear_if_contains(id);
        if floating {
            if self
                .workspaces
                .get(&ws_id)
                .is_some_and(|w| w.fullscreen_window == Some(id))
            {
                self.exit_fullscreen(ws_id);
            }
            let Some(ws) = self.workspaces.get_mut(&ws_id) else {
                return;
            };
            if ws.floating.contains(&id) {
                return;
            }
            if ws.full_width_restore.is_some_and(|r| r.window == id) {
                ws.full_width_restore = None;
            }
            if ws.layout.remove_window(id) {
                ws.layout.reflow_to_fill(input);
            }
            ws.floating.push(id);
            let out_size = self
                .outputs
                .get(&output)
                .map_or((wa.width, wa.height), |o| o.logical_size);
            let titlebar_height = self.titlebar_height;
            if let Some(win) = self.windows.get_mut(&id) {
                win.flags.floating = true;
                win.z_stack_depth = 0;
                if win.floating_rect.is_none() {
                    let (w, h) = Self::fit_floating_size(
                        win.constraints,
                        wa.width * FLOAT_DEFAULT_WIDTH_SHARE,
                        wa.height * FLOAT_DEFAULT_HEIGHT_SHARE,
                        out_size,
                        titlebar_height,
                    );
                    let c = wa.center();
                    let (x, y) =
                        Self::clamp_floating_origin(c.x - w / 2.0, c.y - h / 2.0, w, h, wa);
                    win.floating_rect = Some(Rect2D::new(x, y, w, h));
                }
            }
        } else {
            let float_rect = self.windows.get(&id).and_then(|w| w.floating_rect);
            let Some(ws) = self.workspaces.get_mut(&ws_id) else {
                return;
            };
            if !ws.floating.contains(&id) {
                return;
            }
            ws.floating.retain(|&w| w != id);
            ws.full_width_restore = None;
            let vo = ws.view_offset;
            let strip_cx = float_rect.map_or(input.working_area.width * 0.5 + vo, |r| {
                r.x + r.width * 0.5 - input.working_area.x + vo
            });
            ws.layout.insert_column_at_x(id, strip_cx, input, vo, true);
            if let Some(win) = self.windows.get_mut(&id) {
                win.flags.floating = false;
                win.flags.float_pinned = false;
            }
        }
    }

    /// The size a floating window gets on an output of `out_size` when it asks for
    /// `width` x `height`: what its constraints allow, between the floating minimum and the output,
    /// accounting for `chrome_height` (e.g. titlebar height) when snapping `step_y`.
    pub(super) fn fit_floating_size(
        constraints: SizeConstraints,
        width: f32,
        height: f32,
        out_size: (f32, f32),
        chrome_height: f32,
    ) -> (f32, f32) {
        let chrome = if chrome_height.is_finite() {
            chrome_height.max(0.0)
        } else {
            0.0
        };
        let max_w = out_size.0.max(FLOAT_MIN_WIDTH);
        let max_h = out_size.1.max(FLOAT_MIN_HEIGHT);
        let (w, mut h) = constraints.clamp_size_with_chrome_inset(
            width.clamp(FLOAT_MIN_WIDTH, max_w),
            height.clamp(FLOAT_MIN_HEIGHT, max_h),
            chrome,
        );
        if h < FLOAT_MIN_HEIGHT {
            if let Some(sy) = constraints.step_y.filter(|&s| s.is_finite() && s > 0.0) {
                let needed_content = (FLOAT_MIN_HEIGHT - chrome).max(constraints.min_height);
                let snapped_up = (needed_content / sy).ceil() * sy;
                let within_max = constraints
                    .max_height
                    .is_none_or(|mh| snapped_up <= mh.max(constraints.min_height));
                if within_max && snapped_up + chrome <= max_h {
                    h = snapped_up + chrome;
                }
            }
        }
        (
            w.clamp(FLOAT_MIN_WIDTH, max_w),
            h.clamp(FLOAT_MIN_HEIGHT, max_h),
        )
    }

    /// Clamp a floating window's origin so at least [`FLOAT_MIN_VISIBLE_PX`] (or the window/area
    /// extent when smaller) stays reachable inside `working_area`, and its top edge never hides
    /// behind a top exclusive-zone bar.
    pub(super) fn clamp_floating_origin(
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        working_area: Rect2D,
    ) -> (f32, f32) {
        let min_vis_x = FLOAT_MIN_VISIBLE_PX.min(width).min(working_area.width);
        let min_vis_y = FLOAT_MIN_VISIBLE_PX.min(height).min(working_area.height);
        let min_x = working_area.x + min_vis_x - width;
        let max_x = (working_area.right() - min_vis_x).max(min_x);
        let min_y = working_area.y;
        let max_y = (working_area.bottom() - min_vis_y).max(min_y);
        (x.clamp(min_x, max_x), y.clamp(min_y, max_y))
    }

    pub(super) fn move_floating(&mut self, id: WindowId, x: f32, y: f32) {
        if !x.is_finite() || !y.is_finite() || !self.is_floating_window(id) {
            return;
        }
        let Some(ws_id) = self.workspace_of(id) else {
            return;
        };
        let Some(output) = self.output_of(ws_id) else {
            return;
        };
        let wa = self.working_area(output);
        let Some(win) = self.windows.get_mut(&id) else {
            return;
        };
        let Some(mut rect) = win.floating_rect else {
            return;
        };
        let (cx, cy) = Self::clamp_floating_origin(x, y, rect.width, rect.height, wa);
        rect.x = cx;
        rect.y = cy;
        win.floating_rect = Some(rect);
        self.place_again(ws_id, output, false);
    }

    pub(super) fn resize_floating(
        &mut self,
        id: WindowId,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
    ) {
        if !x.is_finite()
            || !y.is_finite()
            || !width.is_finite()
            || !height.is_finite()
            || !self.is_floating_window(id)
        {
            return;
        }
        let Some(ws_id) = self.workspace_of(id) else {
            return;
        };
        let Some(output) = self.output_of(ws_id) else {
            return;
        };
        let Some(out_size) = self.outputs.get(&output).map(|o| o.logical_size) else {
            return;
        };
        let wa = self.working_area(output);
        let titlebar_height = self.titlebar_height;
        let Some(win) = self.windows.get_mut(&id) else {
            return;
        };
        let (final_w, final_h) =
            Self::fit_floating_size(win.constraints, width, height, out_size, titlebar_height);
        let (cx, cy) = Self::clamp_floating_origin(x, y, final_w, final_h, wa);
        win.floating_rect = Some(Rect2D::new(cx, cy, final_w, final_h));
        self.place_again(ws_id, output, true);
    }

    /// Flip `flags.float_pinned` on floating window `id` (parked vs visitor), emitting
    /// `ConfigureWindow` and `Damage`. No-op on non-floating or unknown windows.
    pub(super) fn toggle_float_pin(&mut self, id: WindowId) {
        if !self.is_floating_window(id) {
            return;
        }
        let Some(ws_id) = self.workspace_of(id) else {
            return;
        };
        let Some(output) = self.output_of(ws_id) else {
            return;
        };
        if let Some(win) = self.windows.get_mut(&id) {
            if !win.flags.floating {
                return;
            }
            win.flags.float_pinned = !win.flags.float_pinned;
        } else {
            return;
        }
        self.place_again(ws_id, output, true);
    }

    /// Migrate floating window `id` to `to_ws` (raising it to the front of `to_ws.floating`),
    /// clamping/setting its output-local `floating_rect` at `(x, y)` inside `to_ws`'s output
    /// working area, and relayouting cleanly.
    pub(super) fn move_floating_to_workspace(
        &mut self,
        id: WindowId,
        to_ws: WorkspaceId,
        x: f32,
        y: f32,
    ) {
        if !x.is_finite() || !y.is_finite() || !self.is_floating_window(id) {
            return;
        }
        let Some(from_ws) = self.workspace_of(id) else {
            return;
        };
        let Some(from_out) = self.output_of(from_ws) else {
            return;
        };
        let Some(to_out) = self.output_of(to_ws) else {
            return;
        };
        let to_wa = self.working_area(to_out);
        let to_out_size = self
            .outputs
            .get(&to_out)
            .map_or((to_wa.width, to_wa.height), |o| o.logical_size);
        let titlebar_height = self.titlebar_height;

        if from_ws != to_ws {
            if let Some(ws) = self.workspaces.get_mut(&from_ws) {
                ws.floating.retain(|&w| w != id);
            }
            self.window_workspace.insert(id, to_ws);
        }
        if let Some(ws) = self.workspaces.get_mut(&to_ws) {
            ws.floating.retain(|&w| w != id);
            ws.floating.push(id);
        }
        let Some(win) = self.windows.get_mut(&id) else {
            return;
        };
        let Some(mut rect) = win.floating_rect else {
            return;
        };
        if from_out != to_out {
            let (w, h) = Self::fit_floating_size(
                win.constraints,
                rect.width,
                rect.height,
                to_out_size,
                titlebar_height,
            );
            rect.width = w;
            rect.height = h;
        }
        let (cx, cy) = Self::clamp_floating_origin(x, y, rect.width, rect.height, to_wa);
        rect.x = cx;
        rect.y = cy;
        win.floating_rect = Some(rect);

        if from_ws == to_ws {
            self.place_again(to_ws, to_out, false);
        } else {
            self.normalize_workspaces(to_out);
            if from_out != to_out {
                self.normalize_workspaces(from_out);
            }
            self.relayout_all();
        }
    }

    pub(super) fn raise_floating(&mut self, id: WindowId) {
        if !self.is_floating_window(id) {
            return;
        }
        let Some(ws_id) = self.workspace_of(id) else {
            return;
        };
        let Some(output) = self.output_of(ws_id) else {
            return;
        };
        let switched = self.show_workspace(ws_id);
        if let Some(ws) = self.workspaces.get_mut(&ws_id) {
            ws.floating.retain(|&w| w != id);
            ws.floating.push(id);
        }
        let focus_fx = self.update_focus_state(Some(id));
        if switched {
            self.normalize_workspaces(output);
        }
        self.place_again(ws_id, output, true);
        self.push_effect_opt(focus_fx);
    }

    // --- interactive resize drag state ---

    /// Replace the set of actively resizing windows and re-configure all affected workspaces so
    /// newly resizing windows receive `flags.resizing = true` and ended ones receive
    /// `flags.resizing = false` (even when bounds are unchanged).
    fn set_resizing_windows(&mut self, next: BTreeSet<WindowId>) -> bool {
        if self.resize_drag.equals(&next) {
            return !next.is_empty();
        }
        let mut affected: BTreeSet<(WorkspaceId, OutputId)> = BTreeSet::new();
        for &id in self.resize_drag.iter().chain(next.iter()) {
            if let Some(ws_id) = self.workspace_of(id) {
                if let Some(output) = self.output_of(ws_id) {
                    affected.insert((ws_id, output));
                }
            }
        }
        self.resize_drag.replace(next);
        for (ws_id, output) in affected {
            self.place_again(ws_id, output, true);
        }
        true
    }

    /// Begin an interactive live column-seam resize drag between `left_col` and `left_col + 1` on
    /// the active workspace, marking every coupled window with `WindowStateFlags::resizing = true`.
    pub fn begin_resize_column_seam(&mut self, left_col: usize) -> bool {
        let Some(ws_id) = self.active_workspace() else {
            return false;
        };
        let Some(ws) = self.workspaces.get(&ws_id) else {
            return false;
        };
        if ws.presented().is_some() {
            return false;
        }
        let ids: BTreeSet<WindowId> = ws
            .layout
            .column_seam_windows(left_col)
            .into_iter()
            .collect();
        if ids.is_empty() {
            return false;
        }
        self.set_resizing_windows(ids)
    }

    /// Begin an interactive live stack-seam resize drag between stacked panes `top_idx` and
    /// `top_idx + 1` in column `col` on the active workspace, marking both panes with
    /// `WindowStateFlags::resizing = true`.
    pub fn begin_resize_stack_seam(&mut self, col: usize, top_idx: usize) -> bool {
        let Some(ws_id) = self.active_workspace() else {
            return false;
        };
        let Some(ws) = self.workspaces.get(&ws_id) else {
            return false;
        };
        if ws.presented().is_some() {
            return false;
        }
        let ids: BTreeSet<WindowId> = ws
            .layout
            .stack_seam_windows(col, top_idx)
            .into_iter()
            .collect();
        if ids.is_empty() {
            return false;
        }
        self.set_resizing_windows(ids)
    }

    /// Begin an interactive live edge/corner resize drag on floating `window`, marking it with
    /// `WindowStateFlags::resizing = true`.
    pub fn begin_resize_floating(&mut self, window: WindowId) -> bool {
        if !self.is_floating_window(window) || !self.windows.contains_key(&window) {
            return false;
        }
        let mut ids = BTreeSet::new();
        ids.insert(window);
        self.set_resizing_windows(ids)
    }

    /// Finish an active interactive resize drag, clearing `WindowStateFlags::resizing` and
    /// emitting a final `ConfigureWindow { resizing: false, ... }` for every resized window even
    /// if its bounds did not change on release. Returns `true` if a drag was active.
    pub fn finish_resize_drag(&mut self) -> bool {
        if self.resize_drag.is_empty() {
            return false;
        }
        self.set_resizing_windows(BTreeSet::new())
    }

    /// Cancel an active interactive resize drag (e.g. on Escape, blur, or output close),
    /// clearing `WindowStateFlags::resizing` and emitting a final `ConfigureWindow { resizing: false, ... }`
    /// for every resized window. Returns `true` if a drag was active.
    pub fn cancel_resize_drag(&mut self) -> bool {
        self.finish_resize_drag()
    }

    /// Whether `window` is currently participating in an active live resize drag.
    #[must_use]
    pub fn is_window_resizing(&self, window: WindowId) -> bool {
        self.resize_drag.contains(window)
    }

    /// Whether any interactive resize drag is currently active.
    #[must_use]
    pub fn has_active_resize_drag(&self) -> bool {
        !self.resize_drag.is_empty()
    }
}
