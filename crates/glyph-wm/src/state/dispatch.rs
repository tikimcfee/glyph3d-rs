//! Action dispatch and interactive command handlers for [`WmState`].

use super::*;

impl WmState {
    /// Execute a [`WmAction`] and emit resulting [`WmEffect`]s.
    pub fn dispatch(&mut self, action: WmAction) {
        match action {
            WmAction::FocusDir(dir) => self.focus_dir(dir),
            WmAction::FocusWindow(id) => {
                self.snapshot_outgoing_output_focus();
                self.focus_window_anywhere(id);
                self.snapshot_outgoing_output_focus();
            }
            WmAction::FocusOutput(output) => {
                self.focus_output(output);
            }
            WmAction::FocusNextOutput { forward } => {
                self.focus_next_output(forward);
            }
            WmAction::FocusFirst | WmAction::FocusLast => {
                let Some(ws_id) = self.active_workspace() else {
                    return;
                };
                if let Some(ws) = self.workspaces.get_mut(&ws_id) {
                    let prev = ws.layout.active_window();
                    let next = if action == WmAction::FocusFirst {
                        ws.layout.focus_first()
                    } else {
                        ws.layout.focus_last()
                    };
                    if next != prev {
                        ws.full_width_restore = None;
                    }
                }
                let focus_fx = self.focus_layout_active_deferred(ws_id);
                self.after_change(ws_id, true);
                self.push_effect_opt(focus_fx);
            }
            WmAction::MoveDir(dir) => self.move_dir(dir),
            WmAction::MoveWindowToOutput { window, output } => {
                self.move_window_to_output(window, output);
            }
            WmAction::MoveFocusedToOutput { forward } => {
                self.move_focused_to_output(forward);
            }
            WmAction::ConsumeOrExpel(side) => {
                self.with_focused_layout(|ws, _| {
                    let changed = ws.layout.consume_or_expel(side);
                    if changed {
                        ws.full_width_restore = None;
                    }
                    changed
                });
            }
            WmAction::PivotWindow { dir } => self.pivot_window(dir),
            WmAction::ResizeColumnSeam { left_col, delta_px } => {
                self.with_active_layout_unpresented(|ws, input| {
                    let changed = ws.layout.resize_column_seam(left_col, delta_px, input);
                    if changed {
                        ws.full_width_restore = None;
                    }
                    changed
                });
            }
            WmAction::ResizeStackSeam {
                col,
                top_idx,
                delta_px,
            } => {
                self.with_active_layout_unpresented(|ws, input| {
                    ws.layout.resize_stack_seam(col, top_idx, delta_px, input)
                });
            }
            WmAction::BeginResizeColumnSeam { left_col } => {
                self.begin_resize_column_seam(left_col);
            }
            WmAction::BeginResizeStackSeam { col, top_idx } => {
                self.begin_resize_stack_seam(col, top_idx);
            }
            WmAction::BeginResizeFloating(window) => {
                self.begin_resize_floating(window);
            }
            WmAction::EndResizeDrag => {
                self.finish_resize_drag();
            }
            WmAction::ResizeFocusedCoupled { dx_px, dy_px } => {
                self.resize_focused_coupled(dx_px, dy_px);
            }
            WmAction::EqualizeSplits => {
                self.with_active_layout_unpresented(|ws, input| {
                    let changed = ws.layout.equalize_splits(input);
                    if changed {
                        ws.full_width_restore = None;
                    }
                    changed
                });
            }
            WmAction::CycleWidthPreset { forward } => {
                self.with_focused_layout(|ws, input| {
                    let changed = ws.layout.cycle_width_preset(forward, input);
                    if changed {
                        ws.full_width_restore = None;
                    }
                    changed
                });
            }
            WmAction::CycleHeightPreset { forward } => {
                self.with_focused_layout(|ws, input| ws.layout.cycle_height_preset(forward, input));
            }
            WmAction::ToggleFullWidth => self.toggle_full_width(),
            WmAction::ToggleTabbed => {
                self.with_focused_layout(|ws, _| ws.layout.toggle_tabbed());
            }
            WmAction::ToggleFullscreen => self.toggle_fullscreen(),
            WmAction::ToggleFloating => {
                let Some(id) = self.seat.keyboard_focus else {
                    return;
                };
                let floating = !self.is_floating_window(id);
                self.set_floating(id, floating);
                if let Some(ws) = self.workspace_of(id) {
                    self.after_change(ws, true);
                }
            }
            WmAction::ToggleFloatPin(_) => {}
            WmAction::MoveFloating { window, x, y } => self.move_floating(window, x, y),
            WmAction::MoveFloatingToWorkspace {
                window,
                workspace: _,
                x,
                y,
            } => self.move_floating(window, x, y),
            WmAction::ResizeFloating {
                window,
                x,
                y,
                width,
                height,
            } => self.resize_floating(window, x, y, width, height),
            WmAction::RaiseFloating(window) => {
                self.snapshot_outgoing_output_focus();
                self.raise_floating(window);
                self.snapshot_outgoing_output_focus();
            }
            WmAction::ToggleOverview => self.toggle_overview(false),
            WmAction::ToggleFitAllOverview => self.toggle_overview(true),
            WmAction::ToggleProjection => {
                let next = match self.projection {
                    CameraProjection::Ortho => CameraProjection::Perspective,
                    CameraProjection::Perspective => CameraProjection::Ortho,
                };
                self.set_projection(next);
            }
            WmAction::SetProjection(p) => self.set_projection(p),
            WmAction::SwitchWorkspace(ws) => {
                self.switch_workspace(ws);
            }
            WmAction::SwitchWorkspaceIndex(i) => {
                let target = self
                    .seat
                    .active_output
                    .and_then(|o| self.outputs.get(&o))
                    .and_then(|o| o.workspace_grid.get(i).and_then(|row| row.first()))
                    .copied();
                if let Some(ws) = target {
                    self.switch_workspace(ws);
                }
            }
            WmAction::CreateWorkspace { output, name } => {
                if let Some(ws) = self.create_workspace(output, &name) {
                    self.switch_workspace(ws);
                }
            }
            WmAction::CloseFocused => {
                if let Some(id) = self.seat.keyboard_focus {
                    self.close_window(id);
                }
            }
            WmAction::CloseWindow(id) => {
                self.close_window(id);
            }
            WmAction::SetWorkspaceTag {
                workspace,
                key,
                value,
            } => {
                if let Some(ws) = self.workspaces.get_mut(&workspace) {
                    if value.is_empty() {
                        ws.tags.remove(&key);
                    } else {
                        ws.tags.insert(key, value);
                    }
                    let output = ws.output;
                    self.effects.push(WmEffect::Damage { output });
                }
            }
            WmAction::AddLayerSurface {
                output,
                surface,
                layer,
                anchor,
                size,
                margin,
                exclusive_zone,
                keyboard,
            } => {
                self.add_layer_surface(
                    output,
                    surface,
                    layer,
                    anchor,
                    size,
                    margin,
                    exclusive_zone,
                    keyboard,
                );
            }
            WmAction::RemoveLayerSurface(id) => {
                self.remove_layer_surface(id);
            }
            WmAction::SetLayerVisible { id, visible } => self.set_layer_visible(id, visible),
            WmAction::ResizeOutput {
                output,
                logical_size,
                scale_factor,
            } => {
                if let Some(out) = self.outputs.get_mut(&output) {
                    out.logical_size = logical_size;
                    out.scale_factor = scale_factor.max(0.25);
                    self.after_output_change(output);
                }
            }
            WmAction::RemoveOutput(output) => {
                self.remove_output(output);
            }
            WmAction::DropWindow {
                window,
                workspace,
                local_x,
                local_y,
            } => {
                self.snapshot_outgoing_output_focus();
                self.drop_window(window, workspace, Vec2::new(local_x, local_y));
                self.snapshot_outgoing_output_focus();
            }
        }
    }

    fn toggle_overview(&mut self, fit_all: bool) {
        let Some(output) = self.seat.active_output else {
            return;
        };
        let Some(out) = self.outputs.get_mut(&output) else {
            return;
        };
        if !out.overview || out.overview_fit_all != fit_all {
            out.overview = true;
            out.overview_fit_all = fit_all;
        } else {
            out.overview = false;
            out.overview_fit_all = false;
        }
        let overview = out.overview;
        self.effects
            .push(WmEffect::OverviewChanged { output, overview });
        if self.sync_pinned_layout_insets(output) {
            self.after_output_change(output);
        } else {
            self.effects.push(WmEffect::Damage { output });
        }
    }

    fn set_projection(&mut self, p: CameraProjection) {
        self.projection = p;
        let out_ids: Vec<OutputId> = self.outputs.keys().copied().collect();
        let mut reconciled = Vec::new();
        for out_id in out_ids {
            if self.sync_pinned_layout_insets(out_id) {
                reconciled.push(out_id);
            }
        }
        if let Some(output) = self.seat.active_output {
            self.effects.push(WmEffect::ProjectionChanged {
                output,
                projection: p,
            });
            if !reconciled.contains(&output) {
                self.effects.push(WmEffect::Damage { output });
            }
        }
        for out_id in reconciled {
            self.after_output_change(out_id);
        }
    }

    /// Run `edit` on the focused workspace's layout; when it changed anything, focus follows the
    /// layout's active window and the view refits.
    fn with_focused_layout(&mut self, edit: impl FnOnce(&mut Workspace, LayoutInput) -> bool) {
        let Some(ws_id) = self.focus_workspace() else {
            return;
        };
        let Some(output) = self.output_of(ws_id) else {
            return;
        };
        let focused = self
            .seat
            .keyboard_focus
            .filter(|&f| !self.is_floating_window(f));
        let input = self.layout_input(output);
        let Some(ws) = self.workspaces.get_mut(&ws_id) else {
            return;
        };
        if let Some(id) = focused {
            ws.layout.focus_window(id);
        }
        if edit(ws, input) {
            let focus_fx = if !self
                .seat
                .keyboard_focus
                .is_some_and(|f| self.is_floating_window(f))
            {
                self.focus_layout_active_deferred(ws_id)
            } else {
                None
            };
            self.after_change(ws_id, true);
            self.push_effect_opt(focus_fx);
        }
    }

    /// Run `edit` on the active workspace's layout when no fullscreen window covers it
    /// (preserving current keyboard focus).
    fn with_active_layout_unpresented(
        &mut self,
        edit: impl FnOnce(&mut Workspace, LayoutInput) -> bool,
    ) {
        let Some(ws_id) = self.active_workspace() else {
            return;
        };
        let Some(output) = self.output_of(ws_id) else {
            return;
        };
        let input = self.layout_input(output);
        let Some(ws) = self.workspaces.get_mut(&ws_id) else {
            return;
        };
        if ws.presented().is_some() {
            return;
        }
        if edit(ws, input) {
            self.after_change(ws_id, true);
        }
    }

    fn resize_focused_coupled(&mut self, dx_px: f32, dy_px: f32) {
        let Some(id) = self.seat.keyboard_focus else {
            return;
        };
        if self.is_floating_window(id) {
            return;
        }
        let Some(ws_id) = self.workspace_of(id) else {
            return;
        };
        let Some(output) = self.output_of(ws_id) else {
            return;
        };
        let input = self.layout_input(output);
        let Some(ws) = self.workspaces.get_mut(&ws_id) else {
            return;
        };
        if ws.presented().is_some() {
            return;
        }
        ws.layout.focus_window(id);
        if ws.layout.resize_focused_coupled(dx_px, dy_px, input) {
            if dx_px.abs() > 0.0 {
                ws.full_width_restore = None;
            }
            self.after_change(ws_id, true);
        }
    }

    fn pivot_window(&mut self, dir: Side) {
        let Some(id) = self.seat.keyboard_focus else {
            return;
        };
        if self.is_floating_window(id) {
            return;
        }
        let Some(ws_id) = self.workspace_of(id) else {
            return;
        };
        let Some(output) = self.output_of(ws_id) else {
            return;
        };
        if self
            .workspaces
            .get(&ws_id)
            .is_some_and(|ws| ws.fullscreen_window == Some(id))
        {
            self.exit_fullscreen(ws_id);
        }
        let input = self.layout_input(output);
        let outcome = {
            let Some(ws) = self.workspaces.get_mut(&ws_id) else {
                return;
            };
            ws.layout.focus_window(id);
            let outcome = ws.layout.pivot_window(dir, input);
            if outcome == PivotOutcome::Pivoted {
                ws.full_width_restore = None;
            }
            outcome
        };
        match outcome {
            PivotOutcome::Pivoted => {
                let focus_fx = self.update_focus_state(Some(id));
                self.after_change(ws_id, true);
                self.push_effect_opt(focus_fx);
            }
            PivotOutcome::AtEdge(side) => {
                let grid_dir = match side {
                    Side::Left => Direction::Left,
                    Side::Right => Direction::Right,
                };
                self.move_window_across_grid(id, ws_id, grid_dir);
            }
            PivotOutcome::NoOp => {}
        }
    }

    fn focus_dir(&mut self, dir: Direction) {
        let Some(ws_id) = self.focus_workspace() else {
            return;
        };
        // From a floating window, any direction returns to the strip's active window when one
        // exists on this workspace; otherwise fall through to 2D grid navigation.
        if let Some(f) = self
            .seat
            .keyboard_focus
            .filter(|&f| self.is_floating_window(f))
        {
            let active = self
                .workspaces
                .get(&ws_id)
                .and_then(|w| w.layout.active_window());
            if let Some(active) = active.filter(|&a| a != f) {
                let focus_fx = self.update_focus_state(Some(active));
                self.after_change(ws_id, false);
                self.push_effect_opt(focus_fx);
                return;
            }
        }
        let focused_tiled = self
            .seat
            .keyboard_focus
            .filter(|&f| !self.is_floating_window(f));
        let Some(ws) = self.workspaces.get_mut(&ws_id) else {
            return;
        };
        if let Some(id) = focused_tiled {
            ws.layout.focus_window(id);
        }
        match ws.layout.focus_dir(dir) {
            FocusResult::Moved(id) => {
                match dir {
                    Direction::Left | Direction::Right => {
                        ws.full_width_restore = None;
                    }
                    Direction::Up | Direction::Down => {
                        if let Some(restore) = ws.full_width_restore.as_mut() {
                            if ws.layout.is_window_full_width(id) {
                                restore.window = id;
                            } else {
                                ws.full_width_restore = None;
                            }
                        }
                    }
                }
                let focus_fx = self.update_focus_state(Some(id));
                self.after_change(ws_id, true);
                self.push_effect_opt(focus_fx);
            }
            FocusResult::AtEdge(_) | FocusResult::Empty => {
                if let Some(to) = self.neighbour_workspace_dir(ws_id, dir) {
                    if let Some(to_ws) = self.workspaces.get_mut(&to) {
                        match dir {
                            Direction::Right => {
                                to_ws.layout.focus_first();
                            }
                            Direction::Left => {
                                to_ws.layout.focus_last();
                            }
                            Direction::Up | Direction::Down => {}
                        }
                    }
                    self.switch_workspace(to);
                }
            }
        }
    }

    fn move_dir(&mut self, dir: Direction) {
        let Some(id) = self.seat.keyboard_focus else {
            return;
        };
        let Some(ws_id) = self.workspace_of(id) else {
            return;
        };
        if self.is_floating_window(id) {
            if let Some(rect) = self
                .windows
                .get_mut(&id)
                .and_then(|w| w.floating_rect.as_mut())
            {
                match dir {
                    Direction::Left => rect.x -= FLOAT_NUDGE,
                    Direction::Right => rect.x += FLOAT_NUDGE,
                    Direction::Up => rect.y -= FLOAT_NUDGE,
                    Direction::Down => rect.y += FLOAT_NUDGE,
                }
            }
            self.after_change(ws_id, false);
            return;
        }
        let Some(ws) = self.workspaces.get_mut(&ws_id) else {
            return;
        };
        ws.layout.focus_window(id);
        if ws.layout.move_dir(dir) {
            if matches!(dir, Direction::Left | Direction::Right) {
                ws.full_width_restore = None;
            }
            self.after_change(ws_id, true);
            return;
        }
        self.move_window_across_grid(id, ws_id, dir);
    }

    fn drop_window(&mut self, id: WindowId, to: WorkspaceId, pt: Vec2) {
        if !self.windows.contains_key(&id) {
            return;
        }
        let Some(output) = self.output_of(to) else {
            return;
        };
        self.resize_drag.clear();
        let from = self.workspace_of(id);
        if let Some(from) = from {
            self.detach_from_workspace(id, from);
        }
        let input = self.layout_input(output);
        if let Some(ws) = self.workspaces.get_mut(&to) {
            ws.full_width_restore = None;
            ws.layout.drop_window(id, pt, input);
        }
        self.window_workspace.insert(id, to);
        if let Some(from) = from.filter(|&f| f != to) {
            self.update_view_target(from);
            if let Some(from_out) = self.output_of(from) {
                if from_out != output {
                    self.normalize_workspaces(from_out);
                }
            }
        }
        if !self.is_active_workspace(to) {
            self.show_workspace(to);
            self.seat.active_output = Some(output);
        }
        let focus_fx = self.update_focus_state(Some(id));
        self.after_change(to, true);
        self.push_effect_opt(focus_fx);
    }
}
