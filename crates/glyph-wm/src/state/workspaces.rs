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
            let next_focus = target_out
                .and_then(|o| self.outputs.get(&o))
                .and_then(|o| self.workspaces.get(&o.active_workspace))
                .and_then(Workspace::focus_target);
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
    fn sync_output_grid_metadata(&mut self, output: OutputId) {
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

    /// Make `ws` its output's active workspace and the seat's output, focusing what it last
    /// focused.
    pub fn switch_workspace(&mut self, ws: WorkspaceId) -> bool {
        let Some(output) = self.output_of(ws) else {
            return false;
        };
        let Some(out) = self.outputs.get_mut(&output) else {
            return false;
        };
        let changed = out.active_workspace != ws;
        out.active_workspace = ws;
        self.seat.active_output = Some(output);
        let focus = self.workspaces.get(&ws).and_then(Workspace::focus_target);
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

    /// Make `ws` its output's active workspace, leaving the focus alone. Whether it was not.
    pub(super) fn show_workspace(&mut self, ws: WorkspaceId) -> bool {
        if self.is_active_workspace(ws) {
            return false;
        }
        let Some(output) = self.output_of(ws) else {
            return false;
        };
        if let Some(out) = self.outputs.get_mut(&output) {
            out.active_workspace = ws;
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
        let from_only_has_id =
            from_ws.floating.is_empty() && from_ws.layout.windows().as_slice() == [id];
        if !from_only_has_id {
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
}
