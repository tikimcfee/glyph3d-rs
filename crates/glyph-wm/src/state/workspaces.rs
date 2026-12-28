//! Output lifecycle and 2D dynamic workspace grid management for [`WmState`].

use super::*;

impl WmState {
    /// Add a display output with one initial scrolling-strip workspace.
    pub fn add_output(
        &mut self,
        name: impl Into<String>,
        logical_size: (f32, f32),
        scale_factor: f32,
    ) -> (OutputId, WorkspaceId) {
        let out_id = OutputId(self.alloc_id());
        let ws_id = self.new_workspace(out_id, "1".to_owned(), false);
        let output = Output::new(out_id, name, logical_size, scale_factor, ws_id);
        self.outputs.insert(out_id, output);
        self.rebuild_layer_cache_for(out_id);
        if self.seat.active_output.is_none() {
            self.seat.active_output = Some(out_id);
        }
        self.sync_pinned_layout_insets(out_id);
        self.relayout_all();
        (out_id, ws_id)
    }

    /// Remove an output cleanly, migrating non-empty workspaces to a surviving output (or
    /// closing all of its windows when it was the last output) and dropping its layer surfaces.
    pub fn remove_output(&mut self, output: OutputId) -> bool {
        let Some(removed_out) = self.outputs.remove(&output) else {
            return false;
        };
        self.seat.output_focus.remove(&output);
        self.layer_cache.remove_output(output);

        // Drop all layer surfaces belonging to this output.
        let removed_layers: Vec<LayerSurfaceId> = self
            .layers
            .iter()
            .filter_map(|(&id, ls)| (ls.output == output).then_some(id))
            .collect();
        for lid in removed_layers {
            self.layers.remove(&lid);
        }

        // Clear any active resize drag that involved windows hosted on the removed output.
        self.resize_drag.clear_if_any(|w| {
            self.window_workspace
                .get(w)
                .is_some_and(|ws| removed_out.workspaces.contains(ws))
        });

        let mut focus_fx = None;
        let active_output_was_removed = self.seat.active_output == Some(output);
        let target_out = self.outputs.keys().next().copied();
        if let Some(target_id) = target_out {
            // Migrate non-empty rows before target_out's trailing empty row, preserving 2D grid rows.
            let removed_rows: Vec<Vec<WorkspaceId>> = if removed_out.workspace_grid.is_empty() {
                removed_out
                    .workspaces
                    .iter()
                    .copied()
                    .map(|id| vec![id])
                    .collect()
            } else {
                removed_out.workspace_grid
            };
            for row in removed_rows {
                let mut migrated_row = Vec::new();
                for ws_id in row {
                    let is_empty = self.workspaces.get(&ws_id).is_none_or(|ws| ws.is_empty());
                    if is_empty {
                        self.workspaces.remove(&ws_id);
                        continue;
                    }
                    if let Some(ws) = self.workspaces.get_mut(&ws_id) {
                        ws.output = target_id;
                    }
                    migrated_row.push(ws_id);
                }
                if !migrated_row.is_empty() {
                    if let Some(target) = self.outputs.get_mut(&target_id) {
                        let pos = target.workspace_grid.len().saturating_sub(1);
                        target.workspace_grid.insert(pos, migrated_row);
                    }
                }
            }
            if active_output_was_removed {
                self.seat.active_output = Some(target_id);
            }
            self.normalize_workspaces(target_id);
        } else {
            // Last output removed: close all windows and drop all workspaces cleanly.
            for ws_id in removed_out.workspaces {
                let win_ids: Vec<WindowId> = self
                    .workspaces
                    .get(&ws_id)
                    .map(|ws| {
                        let mut ids = ws.layout.windows();
                        ids.extend(ws.floating.iter().copied());
                        ids
                    })
                    .unwrap_or_default();
                for wid in win_ids {
                    self.window_workspace.remove(&wid);
                    if let Some(win) = self.windows.remove(&wid) {
                        self.surface_window.remove(&win.surface);
                        self.effects.push(WmEffect::CloseSurface {
                            window: wid,
                            surface: win.surface,
                        });
                    }
                    self.seat.focus_history.retain(|&w| w != wid);
                }
                self.workspaces.remove(&ws_id);
            }
            self.seat.active_output = None;
            self.seat.output_focus.clear();
            focus_fx = self.update_focus_state(None);
        }

        let needs_focus_refresh = match self.seat.keyboard_focus {
            Some(focused) => {
                !self.windows.contains_key(&focused)
                    || !self
                        .window_workspace
                        .get(&focused)
                        .is_some_and(|&ws| self.is_active_workspace(ws))
            }
            // If the unplugged output was active while empty (`keyboard_focus == None`), hand
            // keyboard focus back to the surviving output's active workspace instead of stranding
            // focus at `None` over live windows.
            None => active_output_was_removed && target_out.is_some(),
        };
        if needs_focus_refresh {
            let next_focus = target_out.and_then(|o| self.focused_window_for_output(o));
            if let (Some(out), Some(win)) = (target_out, next_focus) {
                self.seat.output_focus.insert(out, win);
            }
            focus_fx = self.update_focus_state(next_focus);
        }
        self.relayout_all();
        self.push_effect_opt(focus_fx);
        true
    }

    pub(super) fn new_workspace(
        &mut self,
        output: OutputId,
        name: String,
        named: bool,
    ) -> WorkspaceId {
        let id = WorkspaceId(self.alloc_id());
        let mut ws = Workspace::new(id, name, output, Vec3::ZERO, Box::new(StripLayout::new()));
        ws.named = named;
        self.workspaces.insert(id, ws);
        id
    }

    /// A new workspace row on `output`, named `name` (empty: unnamed), placed before the trailing
    /// empty row. It is not switched to.
    pub fn create_workspace(&mut self, output: OutputId, name: &str) -> Option<WorkspaceId> {
        let grid_len = self.outputs.get(&output)?.workspace_grid.len();
        let last_is_trailing_empty = self
            .outputs
            .get(&output)?
            .workspace_grid
            .last()
            .is_some_and(|row| {
                row.len() == 1
                    && self
                        .workspaces
                        .get(&row[0])
                        .is_some_and(|w| w.is_empty() && !w.named)
            });
        let id = self.new_workspace(output, name.to_owned(), !name.is_empty());
        let at = if last_is_trailing_empty {
            grid_len.saturating_sub(1)
        } else {
            grid_len
        };
        if let Some(out) = self.outputs.get_mut(&output) {
            out.workspace_grid.insert(at, vec![id]);
        }
        self.sync_output_grid_metadata(output);
        self.relayout_all();
        Some(id)
    }

    /// Stamp `(grid_row, grid_col)` on every workspace of `output`, rebuild its flattened
    /// row-major `workspaces` list, and label unnamed viewports (`"1"`, `"1.2"`, `"2"`, ...).
    pub(super) fn sync_output_grid_metadata(&mut self, output: OutputId) {
        let Some(grid) = self.outputs.get(&output).map(|o| o.workspace_grid.clone()) else {
            return;
        };
        let mut flat = Vec::new();
        for (r, row) in grid.iter().enumerate() {
            for (c, &id) in row.iter().enumerate() {
                if let Some(ws) = self.workspaces.get_mut(&id) {
                    ws.grid_row = r;
                    ws.grid_col = c;
                    if !ws.named {
                        ws.name = if c == 0 {
                            (r + 1).to_string()
                        } else {
                            format!("{}.{}", r + 1, c + 1)
                        };
                    }
                }
                flat.push(id);
            }
        }
        if let Some(out) = self.outputs.get_mut(&output) {
            out.workspaces = flat;
            if !out.workspaces.contains(&out.active_workspace) {
                if let Some(&first) = out.workspaces.first() {
                    out.active_workspace = first;
                }
            }
        }
    }

    /// Keep `output`'s 2D growing grid dynamic:
    /// - Within each row, inactive unnamed empty intermediate viewports collapse cleanly.
    /// - Every row containing at least one window keeps a trailing `+1` empty unnamed viewport
    ///   to its right (reusing an existing trailing empty ID to stay idempotent).
    /// - Vertically, inactive unnamed empty rows collapse unless they are the trailing row, and
    ///   the output always ends with a single-cell empty unnamed row below (`+1` below).
    pub(super) fn normalize_workspaces(&mut self, output: OutputId) {
        let Some(out) = self.outputs.get(&output) else {
            return;
        };
        let active = out.active_workspace;
        let grid: Vec<Vec<WorkspaceId>> =
            if out.workspace_grid.is_empty() && !out.workspaces.is_empty() {
                out.workspaces.iter().copied().map(|id| vec![id]).collect()
            } else {
                out.workspace_grid.clone()
            };

        let mut kept_grid: Vec<Vec<WorkspaceId>> = Vec::with_capacity(grid.len() + 1);
        for row in grid {
            let mut kept_row: Vec<WorkspaceId> = Vec::with_capacity(row.len() + 1);
            let mut reusable_trailing: Option<WorkspaceId> = None;
            let mut dropped: Vec<WorkspaceId> = Vec::new();
            for id in row {
                let Some(ws) = self.workspaces.get(&id) else {
                    continue;
                };
                if id == active || ws.named || !ws.is_empty() {
                    kept_row.push(id);
                } else if let Some(prev) = reusable_trailing.replace(id) {
                    dropped.push(prev);
                }
            }

            let row_has_windows = kept_row
                .iter()
                .any(|id| self.workspaces.get(id).is_some_and(|ws| !ws.is_empty()));
            let row_has_named = kept_row
                .iter()
                .any(|id| self.workspaces.get(id).is_some_and(|ws| ws.named));
            let row_has_active = kept_row.contains(&active);

            if row_has_windows {
                // Non-empty row: guarantee a trailing +1 empty unnamed viewport to the right
                // (unless the rightmost kept cell is already an empty unnamed viewport, e.g. the
                // active one after stepping onto or emptying the rightmost slot).
                let ends_with_empty_unnamed = kept_row
                    .last()
                    .and_then(|id| self.workspaces.get(id))
                    .is_some_and(|ws| ws.is_empty() && !ws.named);
                if !ends_with_empty_unnamed {
                    let trailing = reusable_trailing
                        .take()
                        .unwrap_or_else(|| self.new_workspace(output, String::new(), false));
                    kept_row.push(trailing);
                }
                if let Some(unused) = reusable_trailing.take() {
                    dropped.push(unused);
                }
                kept_grid.push(kept_row);
            } else if row_has_named || row_has_active {
                // Empty row that survives because it holds a named or active viewport: keep it
                // as a clean single-row entry without an adjacent duplicate empty viewport.
                if let Some(unused) = reusable_trailing.take() {
                    dropped.push(unused);
                }
                kept_grid.push(kept_row);
            } else if let Some(candidate) = reusable_trailing.take() {
                // Inactive unnamed empty row: pass one cell to the vertical pass so the bottom
                // trailing empty row keeps its WorkspaceId across relayouts.
                kept_grid.push(vec![candidate]);
            }

            for id in dropped {
                self.workspaces.remove(&id);
            }
        }

        // Vertical pass: drop inactive empty unnamed rows that are not needed as the bottom row,
        // and guarantee the output ends with a single-cell empty unnamed row.
        let mut final_grid: Vec<Vec<WorkspaceId>> = Vec::with_capacity(kept_grid.len() + 1);
        let mut reusable_bottom: Option<WorkspaceId> = None;
        for row in kept_grid {
            let is_empty_inactive_row = row.len() == 1
                && row[0] != active
                && self
                    .workspaces
                    .get(&row[0])
                    .is_some_and(|ws| ws.is_empty() && !ws.named);
            if is_empty_inactive_row {
                if let Some(prev) = reusable_bottom.replace(row[0]) {
                    self.workspaces.remove(&prev);
                }
            } else {
                final_grid.push(row);
            }
        }

        let ends_with_empty_unnamed_row = final_grid.last().is_some_and(|row| {
            row.len() == 1
                && self
                    .workspaces
                    .get(&row[0])
                    .is_some_and(|ws| ws.is_empty() && !ws.named)
        });
        if !ends_with_empty_unnamed_row {
            let bottom = reusable_bottom
                .take()
                .unwrap_or_else(|| self.new_workspace(output, String::new(), false));
            final_grid.push(vec![bottom]);
        } else if let Some(unused) = reusable_bottom.take() {
            self.workspaces.remove(&unused);
        }

        if let Some(out) = self.outputs.get_mut(&output) {
            out.workspace_grid = final_grid;
        }
        self.sync_output_grid_metadata(output);
    }

    /// Migrate every unpinned floating visitor (`flags.floating && !flags.float_pinned`) from
    /// `from_ws` onto `to_ws` on the same output, preserving each window's output-local
    /// `floating_rect` and relative stacking order. Pinned floating windows stay parked on
    /// `from_ws`.
    pub(super) fn migrate_floating_visitors(&mut self, from_ws: WorkspaceId, to_ws: WorkspaceId) {
        if from_ws == to_ws {
            return;
        }
        let Some(from_out) = self.output_of(from_ws) else {
            return;
        };
        if self.output_of(to_ws) != Some(from_out) {
            return;
        }
        let visitors: Vec<WindowId> = self
            .workspaces
            .get(&from_ws)
            .map(|ws| {
                ws.floating
                    .iter()
                    .copied()
                    .filter(|id| {
                        self.windows
                            .get(id)
                            .is_some_and(|w| w.flags.floating && !w.flags.float_pinned)
                    })
                    .collect()
            })
            .unwrap_or_default();
        if visitors.is_empty() {
            return;
        }
        if let Some(ws) = self.workspaces.get_mut(&from_ws) {
            ws.floating.retain(|id| !visitors.contains(id));
        }
        if let Some(ws) = self.workspaces.get_mut(&to_ws) {
            for &id in &visitors {
                if !ws.floating.contains(&id) {
                    ws.floating.push(id);
                }
            }
        }
        for &id in &visitors {
            self.window_workspace.insert(id, to_ws);
        }
    }

    /// Make `ws` its output's active workspace and the seat's output, migrating any unpinned
    /// floating visitors from the outgoing workspace and focusing what `ws` last focused.
    pub fn switch_workspace(&mut self, ws: WorkspaceId) -> bool {
        let Some(output) = self.output_of(ws) else {
            return false;
        };
        if self.seat.active_output != Some(output) {
            self.snapshot_outgoing_output_focus();
        }
        let Some(out) = self.outputs.get_mut(&output) else {
            return false;
        };
        let prev_ws = out.active_workspace;
        let changed = prev_ws != ws;
        out.active_workspace = ws;
        self.seat.active_output = Some(output);
        if changed {
            self.migrate_floating_visitors(prev_ws, ws);
        }
        let focus = self.workspaces.get(&ws).and_then(Workspace::focus_target);
        match focus {
            Some(win) => {
                self.seat.output_focus.insert(output, win);
            }
            None => {
                self.seat.output_focus.remove(&output);
            }
        }
        let focus_fx = self.update_focus_state(focus);
        if changed {
            self.effects.push(WmEffect::WorkspaceChanged {
                output,
                workspace: ws,
            });
        }
        self.update_view_target(ws);
        self.normalize_workspaces(output);
        self.relayout_all();
        self.push_effect_opt(focus_fx);
        true
    }

    /// Resolve which window should receive keyboard focus when `output` is focused:
    /// 1. the current keyboard focus if it is live on `output`'s active workspace,
    /// 2. `seat.output_focus[output]` if it is live on `output`'s active workspace,
    /// 3. the newest live window in `seat.focus_history` on `output`'s active workspace,
    /// 4. `workspaces[active_workspace].focus_target()` (`None` when the workspace is empty).
    #[must_use]
    pub fn focused_window_for_output(&self, output: OutputId) -> Option<WindowId> {
        let active_ws = self.outputs.get(&output)?.active_workspace;
        if let Some(current) = self.seat.keyboard_focus {
            if self.windows.contains_key(&current)
                && self.window_workspace.get(&current) == Some(&active_ws)
            {
                return Some(current);
            }
        }
        if let Some(&remembered) = self.seat.output_focus.get(&output) {
            if self.windows.contains_key(&remembered)
                && self.window_workspace.get(&remembered) == Some(&active_ws)
            {
                return Some(remembered);
            }
        }
        if let Some(&hist) = self.seat.focus_history.iter().rev().find(|&&wid| {
            self.windows.contains_key(&wid) && self.window_workspace.get(&wid) == Some(&active_ws)
        }) {
            return Some(hist);
        }
        self.workspaces
            .get(&active_ws)
            .and_then(Workspace::focus_target)
    }

    /// Snapshot the currently keyboard-focused window into `seat.output_focus` for its hosting
    /// output whenever it lives on that output's active workspace.
    pub(super) fn snapshot_outgoing_output_focus(&mut self) {
        let Some(win) = self.seat.keyboard_focus else {
            return;
        };
        if !self.windows.contains_key(&win) {
            return;
        }
        let Some(ws_id) = self.workspace_of(win) else {
            return;
        };
        let Some(out_id) = self.output_of(ws_id) else {
            return;
        };
        if self
            .outputs
            .get(&out_id)
            .is_some_and(|out| out.active_workspace == ws_id)
        {
            self.seat.output_focus.insert(out_id, win);
        }
    }

    /// Focus `output`, preserving the outgoing output's remembered focus and restoring `output`'s
    /// remembered window (or `None` if `output`'s active workspace is empty).
    pub fn focus_output(&mut self, output: OutputId) -> bool {
        let Some(active_ws) = self.outputs.get(&output).map(|o| o.active_workspace) else {
            return false;
        };
        self.snapshot_outgoing_output_focus();
        let target_focus = self.focused_window_for_output(output);
        let prev_output = self.seat.active_output;
        self.seat.active_output = Some(output);
        match target_focus {
            Some(win) => {
                self.seat.output_focus.insert(output, win);
                if let Some(ws) = self.workspaces.get_mut(&active_ws) {
                    if !ws.floating.contains(&win) {
                        ws.layout.focus_window(win);
                    }
                }
            }
            None => {
                self.seat.output_focus.remove(&output);
            }
        }
        let focus_fx = self.update_focus_state(target_focus);
        if focus_fx.is_some() {
            self.relayout_all();
            self.push_effect_opt(focus_fx);
        } else if prev_output != Some(output) {
            self.effects.push(WmEffect::Damage { output });
        }
        true
    }

    /// Cycle keyboard focus to the next (or previous) live output in deterministic `OutputId`
    /// order.
    pub fn focus_next_output(&mut self, forward: bool) -> bool {
        let ids: Vec<OutputId> = self.outputs.keys().copied().collect();
        if ids.is_empty() {
            return false;
        }
        if ids.len() == 1 {
            return if self.seat.active_output != Some(ids[0]) {
                self.focus_output(ids[0])
            } else {
                false
            };
        }
        let next = match self
            .seat
            .active_output
            .and_then(|cur| ids.iter().position(|&id| id == cur))
        {
            Some(idx) if forward => ids[(idx + 1) % ids.len()],
            Some(idx) => ids[(idx + ids.len() - 1) % ids.len()],
            None => ids[0],
        };
        self.focus_output(next)
    }

    /// Move `id` onto `target_output`'s active workspace, preserving tiled vs floating (clamping
    /// floating rects to `target_output`), updating both outputs' `output_focus` and view targets,
    /// normalizing both workspaces, and focusing the moved window on `target_output`.
    pub fn move_window_to_output(&mut self, id: WindowId, target_output: OutputId) -> bool {
        self.move_window_to_output_with_follow(id, target_output, true)
    }

    /// Move `id` onto `target_output`'s active workspace, preserving tiled vs floating (including
    /// floating windows currently presented fullscreen), clearing stale target resize drags and
    /// `full_width_restore`, updating both outputs' `output_focus` and view targets, and
    /// normalizing both outputs.
    ///
    /// When `follow_focus` is `true` (or `target_output` is already `seat.active_output`), seat
    /// focus follows `id` onto `target_output`. When `follow_focus` is `false` (e.g. Wayland
    /// hosts where programmatic OS window raising is a no-op), `seat.output_focus[target_output]`
    /// records `id` while `seat.active_output` stays on the OS-focused window and keyboard focus
    /// falls back to the remaining window on the active output so typing never splits across OS
    /// windows.
    pub fn move_window_to_output_with_follow(
        &mut self,
        id: WindowId,
        target_output: OutputId,
        follow_focus: bool,
    ) -> bool {
        if !self.windows.contains_key(&id) {
            return false;
        }
        let Some(from_ws) = self.workspace_of(id) else {
            return false;
        };
        let Some(from_out) = self.output_of(from_ws) else {
            return false;
        };
        let Some(target_ws) = self.outputs.get(&target_output).map(|o| o.active_workspace) else {
            return false;
        };
        if from_out == target_output {
            return false;
        }
        self.snapshot_outgoing_output_focus();
        let fullscreen_restore = self.workspaces.get(&from_ws).and_then(|ws| {
            if ws.fullscreen_window == Some(id) {
                ws.fullscreen_restore.as_ref()
            } else {
                None
            }
        });
        let was_fullscreen_floating = fullscreen_restore.is_some_and(|r| r.was_floating);
        let was_float_pinned = self.windows.get(&id).is_some_and(|w| w.flags.float_pinned)
            || fullscreen_restore.is_some_and(|r| r.was_float_pinned);
        let was_floating = self.is_floating_window(id) || was_fullscreen_floating;
        let saved_float_rect = if was_floating {
            self.windows.get(&id).and_then(|w| w.floating_rect)
        } else {
            None
        };
        self.resize_drag.clear_if_any(|w| {
            matches!(
                self.window_workspace.get(w),
                Some(ws) if *ws == from_ws || *ws == target_ws
            )
        });

        let carried_backs: Vec<WindowId> = if !was_floating {
            self.z_stack_siblings(id)
                .into_iter()
                .filter(|&w| w != id)
                .collect()
        } else {
            Vec::new()
        };
        for &b in &carried_backs {
            self.detach_from_workspace(b, from_ws);
        }
        self.detach_from_workspace(id, from_ws);

        if let Some(ws) = self.workspaces.get_mut(&target_ws) {
            ws.full_width_restore = None;
        }

        if was_floating {
            let target_wa = self.working_area(target_output);
            let target_out_size = self
                .outputs
                .get(&target_output)
                .map_or((target_wa.width, target_wa.height), |o| o.logical_size);
            let titlebar_height = self.titlebar_height;
            if let Some(ws) = self.workspaces.get_mut(&target_ws) {
                ws.floating.push(id);
            }
            if let Some(win) = self.windows.get_mut(&id) {
                win.flags.floating = true;
                win.flags.float_pinned = was_float_pinned;
                let wanted = saved_float_rect.or(win.floating_rect);
                let (raw_w, raw_h) = wanted.map_or_else(
                    || {
                        (
                            target_wa.width * FLOAT_DEFAULT_WIDTH_SHARE,
                            target_wa.height * FLOAT_DEFAULT_HEIGHT_SHARE,
                        )
                    },
                    |r| (r.width, r.height),
                );
                let (w, h) = Self::fit_floating_size(
                    win.constraints,
                    raw_w,
                    raw_h,
                    target_out_size,
                    titlebar_height,
                );
                let (raw_x, raw_y) = wanted.map_or_else(
                    || {
                        let c = target_wa.center();
                        (c.x - w / 2.0, c.y - h / 2.0)
                    },
                    |r| (r.x, r.y),
                );
                let (x, y) = Self::clamp_floating_origin(raw_x, raw_y, w, h, target_wa);
                win.floating_rect = Some(Rect2D::new(x, y, w, h));
            }
        } else {
            let to_input = self.layout_input(target_output);
            if let Some(ws) = self.workspaces.get_mut(&target_ws) {
                let near = ws.layout.active_window();
                let vo = ws.target_view_offset;
                ws.layout.insert_split_window(
                    id,
                    near,
                    SplitPlacement::Default,
                    to_input,
                    vo,
                    true,
                );
                for &b in &carried_backs {
                    let _ = ws.layout.insert_z_stack_layer(id, b, false);
                }
            }
        }

        self.window_workspace.insert(id, target_ws);
        for &b in &carried_backs {
            self.window_workspace.insert(b, target_ws);
        }
        self.update_view_target(from_ws);
        self.update_view_target(target_ws);

        // Update both outputs' remembered focus now that `id` (and any carried Z-stack backs)
        // belong to `target_ws`.
        if self
            .seat
            .output_focus
            .get(&from_out)
            .is_some_and(|w| *w == id || carried_backs.contains(w))
        {
            self.seat.output_focus.remove(&from_out);
        }
        let next_from = self.focused_window_for_output(from_out);
        if let Some(next_win) = next_from {
            self.seat.output_focus.insert(from_out, next_win);
        } else {
            self.seat.output_focus.remove(&from_out);
        }
        self.seat.output_focus.insert(target_output, id);

        self.normalize_workspaces(from_out);
        self.normalize_workspaces(target_output);

        let effective_follow = follow_focus || self.seat.active_output == Some(target_output);
        let focus_fx = if effective_follow {
            self.seat.active_output = Some(target_output);
            self.update_focus_state(Some(id))
        } else if self.seat.keyboard_focus == Some(id) {
            let active_out = self.seat.active_output.unwrap_or(from_out);
            let stay_focus = if active_out == from_out {
                next_from
            } else {
                self.focused_window_for_output(active_out)
            };
            if let Some(stay_win) = stay_focus {
                if let Some(ws_id) = self.workspace_of(stay_win) {
                    if let Some(ws) = self.workspaces.get_mut(&ws_id) {
                        if !ws.floating.contains(&stay_win) {
                            let _ = ws.layout.focus_window(stay_win);
                        }
                    }
                    self.update_view_target(ws_id);
                }
            }
            self.update_focus_state(stay_focus)
        } else {
            None
        };
        self.relayout_all();
        self.effects.push(WmEffect::Damage { output: from_out });
        self.effects.push(WmEffect::Damage {
            output: target_output,
        });
        self.push_effect_opt(focus_fx);
        true
    }

    /// Move the currently keyboard-focused window to the next (or previous) live output,
    /// following focus onto the destination output.
    pub fn move_focused_to_output(&mut self, forward: bool) -> bool {
        self.move_focused_to_output_with_follow(forward, true)
    }

    /// Move the currently keyboard-focused window to the next (or previous) live output,
    /// optionally keeping seat focus on the source output (`follow_focus = false`).
    pub fn move_focused_to_output_with_follow(
        &mut self,
        forward: bool,
        follow_focus: bool,
    ) -> bool {
        let Some(win_id) = self.seat.keyboard_focus else {
            return false;
        };
        let Some(from_ws) = self.workspace_of(win_id) else {
            return false;
        };
        let Some(from_out) = self.output_of(from_ws) else {
            return false;
        };
        let ids: Vec<OutputId> = self.outputs.keys().copied().collect();
        if ids.len() <= 1 {
            return false;
        }
        let Some(idx) = ids.iter().position(|&id| id == from_out) else {
            return false;
        };
        let next = if forward {
            ids[(idx + 1) % ids.len()]
        } else {
            ids[(idx + ids.len() - 1) % ids.len()]
        };
        self.move_window_to_output_with_follow(win_id, next, follow_focus)
    }

    /// Make `ws` its output's active workspace, migrating any unpinned floating visitors from the
    /// outgoing workspace while leaving keyboard focus alone. Returns whether it changed.
    pub(super) fn show_workspace(&mut self, ws: WorkspaceId) -> bool {
        if self.is_active_workspace(ws) {
            return false;
        }
        let Some(output) = self.output_of(ws) else {
            return false;
        };
        let prev_ws = self.outputs.get(&output).map(|o| o.active_workspace);
        if let Some(out) = self.outputs.get_mut(&output) {
            out.active_workspace = ws;
        }
        if let Some(prev) = prev_ws.filter(|&p| p != ws) {
            self.migrate_floating_visitors(prev, ws);
        }
        self.effects.push(WmEffect::WorkspaceChanged {
            output,
            workspace: ws,
        });
        true
    }

    /// The neighbouring viewport of `ws` in `dir` on its output's 2D growing grid.
    pub(super) fn neighbour_workspace_dir(
        &self,
        ws: WorkspaceId,
        dir: Direction,
    ) -> Option<WorkspaceId> {
        let w = self.workspaces.get(&ws)?;
        let out = self.outputs.get(&w.output)?;
        let (r, c) = out
            .workspace_grid
            .iter()
            .enumerate()
            .find_map(|(ri, row)| row.iter().position(|&id| id == ws).map(|ci| (ri, ci)))?;
        match dir {
            Direction::Left => c
                .checked_sub(1)
                .and_then(|nc| out.workspace_grid[r].get(nc))
                .copied(),
            Direction::Right => out.workspace_grid[r].get(c + 1).copied(),
            Direction::Up => r.checked_sub(1).and_then(|nr| {
                let row = &out.workspace_grid[nr];
                row.get(c.min(row.len().saturating_sub(1))).copied()
            }),
            Direction::Down => out
                .workspace_grid
                .get(r + 1)
                .and_then(|row| row.get(c.min(row.len().saturating_sub(1))).copied()),
        }
    }

    /// True when removing tiled window `id` (and migrating any unpinned floating visitors along
    /// with the active workspace switch) would leave `ws_id` completely empty.
    pub(super) fn workspace_would_be_empty_after_moving(
        &self,
        id: WindowId,
        ws_id: WorkspaceId,
    ) -> bool {
        let Some(ws) = self.workspaces.get(&ws_id) else {
            return false;
        };
        let no_pinned_floats = ws
            .floating
            .iter()
            .all(|fid| self.windows.get(fid).is_some_and(|w| !w.flags.float_pinned));
        no_pinned_floats && ws.layout.windows() == ws.layout.z_stack_siblings(id)
    }

    /// True when moving `id` from `from` into `to` along `dir` would merely vacate the sole
    /// window of an unnamed viewport into the trailing unnamed empty viewport, causing `from` to
    /// collapse right back into the same position (preventing no-op workspace ID churn).
    pub(super) fn is_sole_window_move_to_trailing_empty(
        &self,
        id: WindowId,
        from: WorkspaceId,
        to: WorkspaceId,
        dir: Direction,
    ) -> bool {
        let Some(from_ws) = self.workspaces.get(&from) else {
            return false;
        };
        let Some(to_ws) = self.workspaces.get(&to) else {
            return false;
        };
        if !to_ws.is_empty() || to_ws.named || from_ws.named {
            return false;
        }
        if !self.workspace_would_be_empty_after_moving(id, from) {
            return false;
        }
        match dir {
            Direction::Right => true,
            Direction::Down => {
                // Only a churn no-op if `from` is the sole populated/named cell in its entire row.
                let Some(out) = self.outputs.get(&from_ws.output) else {
                    return false;
                };
                out.workspace_grid.get(from_ws.grid_row).is_some_and(|row| {
                    row.iter().all(|&cell| {
                        cell == from
                            || self
                                .workspaces
                                .get(&cell)
                                .is_some_and(|w| w.is_empty() && !w.named)
                    })
                })
            }
            Direction::Left | Direction::Up => false,
        }
    }

    /// True when prepending a new cell at col 0 (`Left`) or a new row at row 0 (`Up`) and moving
    /// `id` into it would vacate `from` so `normalize_workspaces` collapses it right back into the
    /// same slot (preventing infinite empty prepends).
    pub(super) fn is_sole_window_prepend_churn(
        &self,
        id: WindowId,
        from: WorkspaceId,
        dir: Direction,
    ) -> bool {
        let Some(from_ws) = self.workspaces.get(&from) else {
            return false;
        };
        if from_ws.named || !self.workspace_would_be_empty_after_moving(id, from) {
            return false;
        }
        match dir {
            Direction::Left => true,
            Direction::Up => {
                let Some(out) = self.outputs.get(&from_ws.output) else {
                    return false;
                };
                out.workspace_grid.get(from_ws.grid_row).is_some_and(|row| {
                    row.iter().all(|&cell| {
                        cell == from
                            || self
                                .workspaces
                                .get(&cell)
                                .is_some_and(|w| w.is_empty() && !w.named)
                    })
                })
            }
            Direction::Right | Direction::Down => false,
        }
    }

    /// True when stepping focus from an unnamed viewport that holds ONLY unpinned floating
    /// visitors onto a trailing unnamed empty viewport would merely carry those visitors forward
    /// while collapsing `from` right back into the same slot.
    pub(super) fn is_visitor_only_step_to_trailing_empty(
        &self,
        from: WorkspaceId,
        to: WorkspaceId,
        dir: Direction,
    ) -> bool {
        let Some(from_ws) = self.workspaces.get(&from) else {
            return false;
        };
        let Some(to_ws) = self.workspaces.get(&to) else {
            return false;
        };
        if from_ws.named || to_ws.named || !to_ws.is_empty() || !from_ws.layout.is_empty() {
            return false;
        }
        let only_unpinned_visitors = !from_ws.floating.is_empty()
            && from_ws
                .floating
                .iter()
                .all(|fid| self.windows.get(fid).is_some_and(|w| !w.flags.float_pinned));
        if !only_unpinned_visitors {
            return false;
        }
        match dir {
            Direction::Right => true,
            Direction::Down => {
                let Some(out) = self.outputs.get(&from_ws.output) else {
                    return false;
                };
                out.workspace_grid.get(from_ws.grid_row).is_some_and(|row| {
                    row.iter().all(|&cell| {
                        cell == from
                            || self
                                .workspaces
                                .get(&cell)
                                .is_some_and(|w| w.is_empty() && !w.named)
                    })
                })
            }
            Direction::Left | Direction::Up => false,
        }
    }
}
