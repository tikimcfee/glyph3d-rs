//! Window lifecycle, workspace migration, seat focus transitions, and fullscreen/maximize state
//! for [`WmState`].

use super::*;

impl WmState {
    // --- windows ---

    /// Register a new window bound to `spec.surface` on `spec.workspace` (or the active
    /// workspace). It takes the keyboard focus when it asks to and its workspace is active.
    pub fn open_window(&mut self, spec: WindowSpec) -> Option<WindowId> {
        self.open_window_split(spec, SplitPlacement::Default)
    }

    /// Register a new window using explicit [`SplitPlacement`] semantics (`Vertical` = side-by-side
    /// column fitted in view, `Horizontal` = stacked pane inside the focused column).
    pub fn open_window_split(
        &mut self,
        spec: WindowSpec,
        split: SplitPlacement,
    ) -> Option<WindowId> {
        let ws_id = spec.workspace.or_else(|| self.active_workspace())?;
        let output = self.workspaces.get(&ws_id)?.output;
        let focused_on_ws = self
            .seat
            .keyboard_focus
            .filter(|&w| self.workspace_of(w) == Some(ws_id));
        let effective_split = if split != SplitPlacement::Default {
            if self
                .workspaces
                .get(&ws_id)
                .is_some_and(|ws| ws.fullscreen_window.is_some())
            {
                self.exit_fullscreen(ws_id);
            }
            if focused_on_ws.is_some_and(|f| self.is_floating_window(f)) {
                SplitPlacement::Default
            } else {
                split
            }
        } else {
            SplitPlacement::Default
        };

        let input = self.layout_input(output);
        let win_id = WindowId(self.alloc_id());
        let win = Window::new(
            win_id,
            spec.surface,
            spec.title,
            spec.app_id,
            spec.constraints,
            spec.initial_depth,
            spec.takes_key_focus,
        );
        self.windows.insert(win_id, win);
        self.window_workspace.insert(win_id, ws_id);
        self.surface_window.insert(spec.surface, win_id);
        if let Some(ws) = self.workspaces.get_mut(&ws_id) {
            if effective_split != SplitPlacement::Horizontal {
                ws.full_width_restore = None;
            }
            let near = focused_on_ws
                .filter(|f| !ws.floating.contains(f))
                .or_else(|| ws.layout.active_window());
            let current_view_offset = ws.target_view_offset;
            ws.layout.insert_split_window(
                win_id,
                near,
                effective_split,
                input,
                current_view_offset,
                spec.takes_key_focus,
            );
        }
        let focus_fx = if spec.takes_key_focus && self.is_active_workspace(ws_id) {
            self.update_focus_state(Some(win_id))
        } else {
            None
        };
        self.after_change(ws_id, true);
        self.push_effect_opt(focus_fx);
        Some(win_id)
    }

    /// Open a new window directly inside `target`'s pane Z-stack (behind `target` when `!promote`,
    /// or promoted to front and focused when `promote`), setting `z_stack_home = Some(target)`.
    ///
    /// Requires `target` to be a live tiled window on a workspace; returns `None` if `target`
    /// does not exist or is floating.
    pub fn open_window_in_z_stack(
        &mut self,
        target: WindowId,
        spec: WindowSpec,
        promote: bool,
    ) -> Option<WindowId> {
        if !self.windows.contains_key(&target) || self.is_floating_window(target) {
            return None;
        }
        let ws_id = self.workspace_of(target)?;
        if !self
            .workspaces
            .get(&ws_id)
            .is_some_and(|ws| ws.layout.z_stack_front_of(target).is_some())
        {
            return None;
        }
        let win_id = WindowId(self.alloc_id());
        let inserted = self.workspaces.get_mut(&ws_id).is_some_and(|ws| {
            let ok = ws.layout.insert_z_stack_layer(target, win_id, promote);
            if ok && promote && ws.full_width_restore.is_some_and(|r| r.window != win_id) {
                if ws.layout.is_window_full_width(win_id) {
                    if let Some(r) = ws.full_width_restore.as_mut() {
                        r.window = win_id;
                    }
                } else {
                    ws.full_width_restore = None;
                }
            }
            ok
        });
        if !inserted {
            return None;
        }
        let mut win = Window::new(
            win_id,
            spec.surface,
            spec.title,
            spec.app_id,
            spec.constraints,
            spec.initial_depth,
            spec.takes_key_focus,
        );
        win.z_stack_home = Some(target);
        self.windows.insert(win_id, win);
        self.window_workspace.insert(win_id, ws_id);
        self.surface_window.insert(spec.surface, win_id);
        let focus_fx = if promote && spec.takes_key_focus && self.is_active_workspace(ws_id) {
            self.update_focus_state(Some(win_id))
        } else {
            None
        };
        self.after_change(ws_id, promote);
        self.push_effect_opt(focus_fx);
        Some(win_id)
    }

    /// Record a surface's commit acknowledgement and actual committed size. Returns whether an
    /// output has to be drawn again for it, and pushes that output's [`WmEffect::Damage`].
    ///
    /// New contents of a window no output shows ([`Self::window_shown`]: another workspace, a
    /// tab behind another) damage nothing: a terminal printing there used to redraw the shown
    /// workspace at its own rate, each frame the same as the last. Its size or an acknowledged
    /// configure still counts, because layout reads those.
    pub fn commit_surface(
        &mut self,
        surface: SurfaceId,
        ack_configure: Option<ConfigureSerial>,
        committed_size: (f32, f32),
    ) -> bool {
        let Some(&win_id) = self.surface_window.get(&surface) else {
            return false;
        };
        let Some(win) = self.windows.get_mut(&win_id) else {
            return false;
        };
        let mut layout_input_changed = win.committed_size != committed_size;
        if let Some(serial) = ack_configure {
            let max_valid = win
                .configured
                .map(|c| c.serial)
                .unwrap_or(ConfigureSerial(0));
            if serial <= max_valid {
                if serial >= win.acked_serial {
                    layout_input_changed |= serial != win.acked_serial;
                    win.acked_serial = serial;
                }
                if win.pending_configure.is_some_and(|c| c.serial <= serial) {
                    win.pending_configure = None;
                    layout_input_changed = true;
                }
            }
        }
        win.committed_size = committed_size;
        if !layout_input_changed && !self.window_shown(win_id) {
            return false;
        }
        if let Some(ws_id) = self.workspace_of(win_id) {
            if let Some(ws) = self.workspaces.get(&ws_id) {
                self.effects.push(WmEffect::Damage { output: ws.output });
            }
        }
        true
    }

    /// Whether some output draws `win_id` now: it is not a tab behind another, and its workspace
    /// is one its output shows (the active one, or any in overview and perspective: the
    /// workspaces a pointer can reach there).
    pub fn window_shown(&self, win_id: WindowId) -> bool {
        let Some(win) = self.windows.get(&win_id) else {
            return false;
        };
        if !win.visible {
            return false;
        }
        let Some(ws_id) = self.workspace_of(win_id) else {
            return false;
        };
        self.workspaces
            .get(&ws_id)
            .and_then(|ws| self.outputs.get(&ws.output))
            .is_some_and(|out| self.reachable_workspaces(out).contains(&ws_id))
    }

    /// Update a window's title, app id or urgency (each `None` keeps it). Whether it exists.
    pub fn update_window_meta(
        &mut self,
        id: WindowId,
        title: Option<String>,
        app_id: Option<String>,
        urgent: Option<bool>,
    ) -> bool {
        let Some(win) = self.windows.get_mut(&id) else {
            return false;
        };
        if let Some(t) = title {
            win.title = t;
        }
        if let Some(a) = app_id {
            win.app_id = a;
        }
        let urgency_changed = urgent.is_some_and(|u| u != win.flags.urgent);
        if let Some(u) = urgent {
            win.flags.urgent = u;
        }
        if urgency_changed {
            self.relayout_all();
        } else if let Some(output) = self
            .window_workspace
            .get(&id)
            .and_then(|ws| self.workspaces.get(ws))
            .map(|ws| ws.output)
        {
            self.effects.push(WmEffect::Damage { output });
        }
        true
    }

    /// Update a window's [`SizeConstraints`]. When the window is currently floating and the
    /// constraints changed, re-clamps its floating rectangle and emits any resulting configure.
    /// Returns `true` if the window exists.
    pub fn set_window_constraints(&mut self, id: WindowId, constraints: SizeConstraints) -> bool {
        let Some(win) = self.windows.get_mut(&id) else {
            return false;
        };
        if win.constraints == constraints {
            return true;
        }
        win.constraints = constraints;
        if self.is_floating_window(id) {
            if let Some(ws_id) = self.workspace_of(id) {
                if let Some(output) = self.output_of(ws_id) {
                    self.place_again(ws_id, output, true);
                }
            }
        }
        true
    }

    /// Close window `id`: emit `CloseSurface`, take it out of its layout, floating layer and
    /// fullscreen slot, and, when it had the keyboard focus, give the focus to what its layout
    /// activates next. Whether it existed.
    pub fn close_window(&mut self, id: WindowId) -> bool {
        let Some(win) = self.windows.remove(&id) else {
            return false;
        };
        for other in self.windows.values_mut() {
            if other.z_stack_home == Some(id) {
                other.z_stack_home = None;
            }
        }
        self.surface_window.remove(&win.surface);
        self.effects.push(WmEffect::CloseSurface {
            window: id,
            surface: win.surface,
        });
        self.resize_drag.clear_if_contains(id);
        let ws_id = self.window_workspace.remove(&id);
        if let Some(ws_id) = ws_id {
            self.detach_from_workspace(id, ws_id);
        }
        self.seat.focus_history.retain(|&w| w != id);
        let focus_fx = if self.seat.keyboard_focus == Some(id) {
            let next = ws_id
                .filter(|ws| self.is_active_workspace(*ws))
                .and_then(|ws| self.workspaces.get(&ws))
                .and_then(Workspace::focus_target);
            self.update_focus_state(next)
        } else {
            None
        };
        match ws_id {
            Some(ws) => self.after_change(ws, true),
            None => self.relayout_all(),
        }
        self.push_effect_opt(focus_fx);
        true
    }

    /// Take `id` out of workspace `ws_id`'s layout, floating layer and fullscreen slot.
    pub(super) fn detach_from_workspace(&mut self, id: WindowId, ws_id: WorkspaceId) {
        if self
            .workspaces
            .get(&ws_id)
            .is_some_and(|ws| ws.fullscreen_window == Some(id))
        {
            self.exit_fullscreen_inner(ws_id, false);
        }
        let input = self.output_of(ws_id).map(|o| self.layout_input(o));
        if let Some(ws) = self.workspaces.get_mut(&ws_id) {
            if ws.full_width_restore.is_some_and(|r| r.window == id) {
                ws.full_width_restore = None;
            }
            let removed = ws.layout.remove_window(id);
            if removed {
                if let Some(inp) = input {
                    ws.layout.reflow_to_fill(inp);
                }
            }
            ws.floating.retain(|&w| w != id);
        }
        if let Some(win) = self.windows.get_mut(&id) {
            win.flags.floating = false;
            win.flags.float_pinned = false;
        }
    }

    /// Move window `id` into workspace `to`'s viewport (at `edge` when moving horizontally
    /// across viewports, or beside its active window for vertical moves), subdividing cleanly to
    /// fill 100% of usable width.
    fn move_window_to_workspace_edge(
        &mut self,
        id: WindowId,
        to: WorkspaceId,
        edge: Option<Side>,
    ) -> bool {
        let Some(from) = self.workspace_of(id) else {
            return false;
        };
        if from == to || !self.workspaces.contains_key(&to) {
            return false;
        }
        let Some(to_out) = self.output_of(to) else {
            return false;
        };
        let to_input = self.layout_input(to_out);
        let back_layers: Vec<WindowId> = if !self.is_floating_window(id) {
            self.workspaces
                .get(&from)
                .map(|ws| ws.layout.z_stack_siblings(id))
                .filter(|sibs| sibs.first() == Some(&id))
                .map(|sibs| sibs.into_iter().skip(1).collect())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        for &b in back_layers.iter().rev() {
            self.detach_from_workspace(b, from);
        }
        self.detach_from_workspace(id, from);
        if let Some(ws) = self.workspaces.get_mut(&to) {
            let view_offset = ws.target_view_offset;
            match edge {
                Some(side) => ws
                    .layout
                    .insert_at_edge(id, side, to_input, view_offset, true),
                None => {
                    let near = ws.layout.active_window();
                    ws.layout.insert_split_window(
                        id,
                        near,
                        SplitPlacement::Default,
                        to_input,
                        view_offset,
                        true,
                    );
                }
            }
            for &b in &back_layers {
                let _ = ws.layout.insert_z_stack_layer(id, b, false);
            }
        }
        self.window_workspace.insert(id, to);
        for &b in &back_layers {
            self.window_workspace.insert(b, to);
        }
        self.update_view_target(from);
        self.update_view_target(to);
        true
    }

    /// Move `id` from `from` into the adjacent 2D grid viewport in `dir`, prepending a new column
    /// at index 0 (`Left` at `grid_col == 0`) or a new row at index 0 (`Up` at `grid_row == 0`)
    /// with a matching [`WmEffect::WorldOriginShift`] when at an outer edge, guarding against
    /// sole-window churn, switching focus/active viewport to the destination, and
    /// normalizing/relayouting cleanly in a single pass.
    pub(super) fn move_window_across_grid(
        &mut self,
        id: WindowId,
        from: WorkspaceId,
        dir: Direction,
    ) -> bool {
        let Some(to) = self.neighbour_workspace_dir(from, dir) else {
            return self.prepend_workspace_and_move(id, from, dir);
        };
        if self.is_sole_window_move_to_trailing_empty(id, from, to, dir) {
            return false;
        }
        let entry_edge = match dir {
            Direction::Left => Some(Side::Right),
            Direction::Right => Some(Side::Left),
            Direction::Up | Direction::Down => None,
        };
        if !self.move_window_to_workspace_edge(id, to, entry_edge) {
            return false;
        }
        self.show_workspace(to);
        if let Some(to_out) = self.output_of(to) {
            self.seat.active_output = Some(to_out);
        }
        let focus_fx = self.update_focus_state(Some(id));
        self.after_change(to, true);
        self.push_effect_opt(focus_fx);
        true
    }

    /// Prepend a new column at `workspace_grid[r][0]` (`Direction::Left` at `grid_col == 0`) or a
    /// new top row at `workspace_grid[0]` (`Direction::Up` at `grid_row == 0`), move `id` into it,
    /// switch the active workspace to it, and emit [`WmEffect::WorldOriginShift`] matching the
    /// exact world-origin shift of the existing workspace(s) so stationary panes never teleport.
    fn prepend_workspace_and_move(
        &mut self,
        id: WindowId,
        from: WorkspaceId,
        dir: Direction,
    ) -> bool {
        if !matches!(dir, Direction::Left | Direction::Up) {
            return false;
        }
        let Some(from_ws) = self.workspaces.get(&from) else {
            return false;
        };
        let output = from_ws.output;
        let (grid_row, grid_col) = (from_ws.grid_row, from_ws.grid_col);
        let at_outer_edge = match dir {
            Direction::Left => grid_col == 0,
            Direction::Up => grid_row == 0,
            _ => false,
        };
        if !at_outer_edge || self.is_sole_window_prepend_churn(id, from, dir) {
            return false;
        }
        let from_survives = from_ws.named || !self.workspace_would_be_empty_after_moving(id, from);
        let anchor_ws = if from_survives {
            from
        } else {
            let Some(other) = self
                .outputs
                .get(&output)
                .and_then(|o| o.workspace_grid.get(grid_row))
                .and_then(|row| {
                    row.iter().copied().find(|&cell| {
                        cell != from
                            && self
                                .workspaces
                                .get(&cell)
                                .is_some_and(|w| !w.is_empty() || w.named)
                    })
                })
            else {
                return false;
            };
            other
        };
        let Some(anchor_before) = self.workspaces.get(&anchor_ws).map(|w| w.world_origin) else {
            return false;
        };

        let new_ws = self.new_workspace(output, String::new(), false);
        if let Some(out) = self.outputs.get_mut(&output) {
            match dir {
                Direction::Left => {
                    if let Some(row) = out.workspace_grid.get_mut(grid_row) {
                        row.insert(0, new_ws);
                    } else {
                        self.workspaces.remove(&new_ws);
                        return false;
                    }
                }
                Direction::Up => {
                    out.workspace_grid.insert(0, vec![new_ws]);
                }
                _ => unreachable!(),
            }
        } else {
            self.workspaces.remove(&new_ws);
            return false;
        }
        self.sync_output_grid_metadata(output);

        let entry_edge = match dir {
            Direction::Left => Some(Side::Right),
            Direction::Up => None,
            _ => None,
        };
        if !self.move_window_to_workspace_edge(id, new_ws, entry_edge) {
            self.normalize_workspaces(output);
            return false;
        }
        self.show_workspace(new_ws);
        self.seat.active_output = Some(output);
        let focus_fx = self.update_focus_state(Some(id));
        self.after_change(new_ws, true);
        if let Some(anchor_after) = self.workspaces.get(&anchor_ws).map(|w| w.world_origin) {
            let delta = match dir {
                Direction::Left => [anchor_after.x - anchor_before.x, 0.0, 0.0],
                Direction::Up => [
                    0.0,
                    anchor_after.y - anchor_before.y,
                    anchor_after.z - anchor_before.z,
                ],
                _ => [0.0; 3],
            };
            if delta.iter().any(|v| v.abs() > 1e-4) {
                self.effects
                    .push(WmEffect::WorldOriginShift { output, delta });
            }
        }
        self.push_effect_opt(focus_fx);
        true
    }

    // --- focus ---

    /// Point the seat's keyboard focus at `focus` and return the pending [`WmEffect::FocusChanged`]
    /// without pushing it yet, so callers can run layout (`ConfigureWindow` with updated
    /// `flags.focused` and geometry) strictly before announcing `FocusChanged`.
    #[must_use]
    pub(super) fn update_focus_state(&mut self, focus: Option<WindowId>) -> Option<WmEffect> {
        let previous = self.seat.keyboard_focus;
        if previous == focus {
            return None;
        }
        if focus.is_some() {
            self.seat.set_keyboard_focus(focus);
        } else {
            self.seat.keyboard_focus = None;
        }
        if let Some(output) = focus
            .and_then(|w| self.window_workspace.get(&w))
            .and_then(|ws| self.workspaces.get(ws))
            .map(|ws| ws.output)
        {
            self.seat.active_output = Some(output);
        }
        Some(WmEffect::FocusChanged {
            previous,
            current: focus,
        })
    }

    pub(super) fn push_effect_opt(&mut self, effect: Option<WmEffect>) {
        if let Some(fx) = effect {
            self.effects.push(fx);
        }
    }

    /// Update the seat's focus to `ws`'s layout's active window and return any deferred
    /// `FocusChanged` effect to emit after relayout.
    #[must_use]
    pub(super) fn focus_layout_active_deferred(&mut self, ws: WorkspaceId) -> Option<WmEffect> {
        self.workspaces
            .get(&ws)
            .and_then(|w| w.layout.active_window())
            .and_then(|active| self.update_focus_state(Some(active)))
    }

    /// Focus window `id` wherever it is, switching to its workspace and raising floating windows
    /// to the front of their workspace's floating stack.
    pub(super) fn focus_window_anywhere(&mut self, id: WindowId) -> bool {
        let Some(ws_id) = self.workspace_of(id) else {
            return false;
        };
        self.show_workspace(ws_id);
        if let Some(ws) = self.workspaces.get_mut(&ws_id) {
            if ws.full_width_restore.is_some_and(|r| r.window != id) {
                ws.full_width_restore = None;
            }
            if ws.floating.contains(&id) {
                ws.floating.retain(|&w| w != id);
                ws.floating.push(id);
            } else {
                ws.layout.focus_window(id);
            }
        }
        let focus_fx = self.update_focus_state(Some(id));
        self.after_change(ws_id, true);
        self.push_effect_opt(focus_fx);
        true
    }

    // --- fullscreen ---

    /// Restore `saved_view_offset` on `ws_id`, clamping to `[0.0, max_view_offset]` (or zeroing on
    /// an empty strip). When `require_active_visible` is `true`, returns `true` if the active
    /// column no longer fits at the clamped offset (so the caller refits it via `after_change`);
    /// otherwise returns `false`.
    fn restore_saved_view_offset(
        &mut self,
        ws_id: WorkspaceId,
        saved_view_offset: f32,
        require_active_visible: bool,
    ) -> bool {
        let Some(output) = self.output_of(ws_id) else {
            return require_active_visible;
        };
        let input = self.layout_input(output);
        let Some(ws) = self.workspaces.get_mut(&ws_id) else {
            return require_active_visible;
        };
        if ws.layout.is_empty() {
            ws.target_view_offset = 0.0;
            ws.view_offset = 0.0;
            return false;
        }
        let max_offset = ws.layout.max_view_offset(input);
        let clamped = if saved_view_offset.is_finite() {
            saved_view_offset.clamp(0.0, max_offset)
        } else {
            0.0
        };
        if !require_active_visible {
            ws.target_view_offset = clamped;
            if self.centering != Centering::Always {
                ws.view_offset = ws.view_offset.clamp(0.0, max_offset);
            }
            return false;
        }
        let fit_input = LayoutInput {
            centering: Centering::Never,
            ..input
        };
        let fitted = ws.layout.view_target(fit_input, clamped);
        if (fitted - clamped).abs() <= 1e-2 {
            ws.target_view_offset = clamped;
            if self.centering != Centering::Always {
                ws.view_offset = ws.view_offset.clamp(0.0, max_offset);
            }
            false
        } else {
            ws.target_view_offset = clamped;
            true
        }
    }

    /// Leave fullscreen on `ws_id`, restoring the pre-fullscreen view offset (clamped to the
    /// current strip bounds) and restoring floating state if the window floated before entering
    /// fullscreen. Returns `true` when the caller should refit the active column into view
    /// because the presented window no longer fits at the restored offset (e.g. after reordering,
    /// closing/opening peers, or switching fullscreen targets).
    pub(super) fn exit_fullscreen(&mut self, ws_id: WorkspaceId) -> bool {
        self.exit_fullscreen_inner(ws_id, true)
    }

    pub(super) fn exit_fullscreen_inner(
        &mut self,
        ws_id: WorkspaceId,
        restore_floating: bool,
    ) -> bool {
        let (id, was_presented, restore) = {
            let Some(ws) = self.workspaces.get_mut(&ws_id) else {
                return false;
            };
            let presented = ws.presented();
            let Some(id) = ws.fullscreen_window.take() else {
                ws.fullscreen_restore = None;
                return false;
            };
            (id, presented == Some(id), ws.fullscreen_restore.take())
        };
        if let Some(win) = self.windows.get_mut(&id) {
            win.flags.fullscreen = false;
        }
        if restore_floating
            && restore.is_some_and(|r| r.was_floating)
            && self.windows.contains_key(&id)
        {
            self.set_floating(id, true);
            if let Some(win) = self.windows.get_mut(&id) {
                win.flags.float_pinned = restore.is_some_and(|r| r.was_float_pinned);
            }
        }
        let Some(restore) = restore else {
            return false;
        };
        let require_active_visible =
            was_presented && restore.keep_active_visible && !restore.was_floating;
        self.restore_saved_view_offset(ws_id, restore.saved_view_offset, require_active_visible)
    }

    /// Clear an existing fullscreen slot on `ws_id` right before transferring fullscreen to
    /// another window on the same workspace, without clobbering `ws.target_view_offset` with the
    /// outgoing window's stale saved offset. Returns `(prev_was_presented, prev_saved_offset)`.
    fn clear_fullscreen_for_switch(&mut self, ws_id: WorkspaceId) -> (bool, Option<f32>) {
        let (prev_id, prev_was_presented, prev_restore) = {
            let Some(ws) = self.workspaces.get_mut(&ws_id) else {
                return (false, None);
            };
            let was_presented = ws.presented().is_some();
            let Some(prev_id) = ws.fullscreen_window.take() else {
                ws.fullscreen_restore = None;
                return (false, None);
            };
            (prev_id, was_presented, ws.fullscreen_restore.take())
        };
        if let Some(win) = self.windows.get_mut(&prev_id) {
            win.flags.fullscreen = false;
        }
        if prev_restore.is_some_and(|r| r.was_floating) && self.windows.contains_key(&prev_id) {
            self.set_floating(prev_id, true);
            if let Some(win) = self.windows.get_mut(&prev_id) {
                win.flags.float_pinned = prev_restore.is_some_and(|r| r.was_float_pinned);
            }
        }
        (
            prev_was_presented,
            prev_restore.map(|r| r.saved_view_offset),
        )
    }

    pub(super) fn toggle_fullscreen(&mut self) {
        let Some(id) = self.seat.keyboard_focus else {
            return;
        };
        let is_fs = self
            .window_workspace
            .get(&id)
            .and_then(|ws_id| self.workspaces.get(ws_id))
            .is_some_and(|ws| ws.fullscreen_window == Some(id));
        self.set_window_fullscreen(id, !is_fs);
    }

    /// Enter or exit fullscreen for `id` idempotently (e.g. from Wayland `xdg_toplevel` requests).
    pub fn set_window_fullscreen(&mut self, id: WindowId, fullscreen: bool) {
        let Some(ws_id) = self.workspace_of(id) else {
            return;
        };
        let Some(ws) = self.workspaces.get(&ws_id) else {
            return;
        };
        let already = ws.fullscreen_window == Some(id);
        if already == fullscreen {
            return;
        }
        if !fullscreen {
            let need_follow = self.exit_fullscreen(ws_id);
            self.after_change(ws_id, need_follow);
            return;
        }
        let current_offset = ws.target_view_offset;
        let had_other_fs = ws.fullscreen_window.is_some();
        let (saved_view_offset, switched_from_presented) = if had_other_fs {
            let (prev_was_presented, prev_saved) = self.clear_fullscreen_for_switch(ws_id);
            if prev_was_presented {
                (prev_saved.unwrap_or(current_offset), true)
            } else {
                (current_offset, false)
            }
        } else {
            (current_offset, false)
        };
        self.resize_drag
            .clear_if_any(|w| self.window_workspace.get(w).copied() == Some(ws_id));
        let was_floating = self.is_floating_window(id);
        let was_float_pinned =
            was_floating && self.windows.get(&id).is_some_and(|w| w.flags.float_pinned);
        if was_floating {
            self.set_floating(id, false);
        }
        let input = self.output_of(ws_id).map(|o| self.layout_input(o));
        let Some(ws) = self.workspaces.get_mut(&ws_id) else {
            return;
        };
        ws.layout.focus_window(id);
        let id_fits_at_saved = input.is_some_and(|inp| {
            let max_off = ws.layout.max_view_offset(inp);
            let clamped = if saved_view_offset.is_finite() {
                saved_view_offset.clamp(0.0, max_off)
            } else {
                0.0
            };
            let fit_inp = LayoutInput {
                centering: Centering::Never,
                ..inp
            };
            (ws.layout.view_target(fit_inp, clamped) - clamped).abs() <= 1e-2
        });
        let keep_active_visible = switched_from_presented || was_floating || id_fits_at_saved;
        ws.fullscreen_restore = Some(FullscreenRestore {
            saved_view_offset,
            was_floating,
            was_float_pinned,
            keep_active_visible,
        });
        ws.fullscreen_window = Some(id);
        let focus_fx = if self.is_active_workspace(ws_id) {
            self.update_focus_state(Some(id))
        } else {
            None
        };
        self.after_change(ws_id, true);
        self.push_effect_opt(focus_fx);
    }

    /// Apply a saved pre-full-width view offset after collapsing a full-width column. Returns
    /// `true` when the caller should still run `update_view_target` (because no saved offset
    /// existed or the strip layout changed so the active column no longer fits at the saved
    /// offset).
    fn apply_full_width_collapse_offset(
        &mut self,
        ws_id: WorkspaceId,
        restore: Option<FullWidthRestore>,
    ) -> bool {
        let Some(restore) = restore else {
            return true;
        };
        self.restore_saved_view_offset(ws_id, restore.saved_view_offset, true)
    }

    /// Toggle full-width (`Cmd+F`) on the focused column while saving/restoring the pre-zoom strip
    /// view offset and exiting fullscreen first if invoked while a window is fullscreen.
    pub(super) fn toggle_full_width(&mut self) {
        let Some(ws_id) = self.focus_workspace() else {
            return;
        };
        let focused = self.seat.keyboard_focus;
        let exited_fs = if let Some(id) = focused {
            if self
                .workspaces
                .get(&ws_id)
                .is_some_and(|ws| ws.fullscreen_window == Some(id))
            {
                let need_follow = self.exit_fullscreen(ws_id);
                if need_follow {
                    self.update_view_target(ws_id);
                }
                true
            } else {
                false
            }
        } else {
            false
        };
        if focused.is_some_and(|f| self.is_floating_window(f)) {
            if exited_fs {
                self.after_change(ws_id, false);
            }
            return;
        }
        let target_win = {
            let Some(ws) = self.workspaces.get_mut(&ws_id) else {
                return;
            };
            if let Some(id) = focused {
                ws.layout.focus_window(id);
            }
            ws.layout.active_window()
        };
        let Some(win_id) = target_win else {
            if exited_fs {
                self.after_change(ws_id, false);
            }
            return;
        };
        let (changed, now_full, saved_restore) = {
            let Some(ws) = self.workspaces.get_mut(&ws_id) else {
                return;
            };
            let was_full = ws.layout.is_window_full_width(win_id);
            let prev_offset = ws.target_view_offset;
            let changed = ws.layout.toggle_full_width();
            if !changed {
                (false, was_full, None)
            } else {
                let now_full = ws.layout.is_window_full_width(win_id);
                let restore = if now_full {
                    ws.full_width_restore = Some(FullWidthRestore {
                        window: win_id,
                        saved_view_offset: prev_offset,
                    });
                    None
                } else {
                    ws.full_width_restore.take().filter(|r| r.window == win_id)
                };
                (true, now_full, restore)
            }
        };
        if changed {
            let focus_fx = self.focus_layout_active_deferred(ws_id);
            let follow_view = if now_full {
                true
            } else {
                self.apply_full_width_collapse_offset(ws_id, saved_restore)
            };
            self.after_change(ws_id, follow_view);
            self.push_effect_opt(focus_fx);
        } else if exited_fs {
            self.after_change(ws_id, false);
        }
    }

    /// Maximize (full column width) or un-maximize `id` idempotently.
    pub fn set_window_maximized(&mut self, id: WindowId, maximized: bool) {
        let Some(ws_id) = self.workspace_of(id) else {
            return;
        };
        let exited_fs = if maximized
            && self
                .workspaces
                .get(&ws_id)
                .is_some_and(|ws| ws.fullscreen_window == Some(id))
        {
            let need_follow = self.exit_fullscreen(ws_id);
            if need_follow {
                self.update_view_target(ws_id);
            }
            true
        } else {
            false
        };
        if maximized && self.is_floating_window(id) {
            self.set_floating(id, false);
        }
        let (changed, saved_restore) = {
            let Some(ws) = self.workspaces.get_mut(&ws_id) else {
                return;
            };
            let prev_offset = ws.target_view_offset;
            let changed = ws.layout.set_window_full_width(id, maximized);
            if !changed {
                (false, None)
            } else if maximized {
                ws.full_width_restore = Some(FullWidthRestore {
                    window: id,
                    saved_view_offset: prev_offset,
                });
                (true, None)
            } else {
                (
                    true,
                    ws.full_width_restore.take().filter(|r| r.window == id),
                )
            }
        };
        if changed || exited_fs || maximized {
            let follow_view = if changed && !maximized {
                self.apply_full_width_collapse_offset(ws_id, saved_restore)
            } else {
                true
            };
            self.after_change(ws_id, follow_view);
        }
    }
}
