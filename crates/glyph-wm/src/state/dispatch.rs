//! Action dispatch and interactive command handlers for [`WmState`].

use super::*;

fn restore_full_width_for_dir(ws: &mut Workspace, id: WindowId, dir: Direction) {
    match dir {
        Direction::Left | Direction::Right => ws.full_width_restore = None,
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
}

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
            WmAction::CycleZStack { forward } => self.cycle_z_stack(forward),
            WmAction::PromoteZStackLayer(id) => self.promote_z_stack_layer(id),
            WmAction::SwapZStackLayer { forward } => self.swap_z_stack_layer(forward),
            WmAction::ToggleZStackPopOut => self.toggle_z_stack_pop_out(),
            WmAction::AttachToZStack { target, layer } => self.attach_to_z_stack(target, layer),
            WmAction::ToggleFullscreen => self.toggle_fullscreen(),
            WmAction::ToggleFloating => {
                let Some(id) = self.seat.keyboard_focus else {
                    return;
                };
                let floating = !self.is_floating_window(id);
                self.set_floating(id, floating);
                if let Some(ws) = self.workspace_of(id) {
                    let focus_fx = self.update_focus_state(Some(id));
                    self.after_change(ws, true);
                    self.push_effect_opt(focus_fx);
                }
            }
            WmAction::ToggleFloatPin(window) => self.toggle_float_pin(window),
            WmAction::MoveFloating { window, x, y } => self.move_floating(window, x, y),
            WmAction::MoveFloatingToWorkspace {
                window,
                workspace,
                x,
                y,
            } => self.move_floating_to_workspace(window, workspace, x, y),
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
        let changed = self.projection != p;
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
        }
        if !reconciled.is_empty() {
            for out_id in reconciled {
                self.after_output_change(out_id);
            }
        } else if changed {
            self.relayout_all();
        } else if let Some(output) = self.seat.active_output {
            self.effects.push(WmEffect::Damage { output });
        }
    }

    /// If `ws_id`'s fullscreen window is another layer in `new_front`'s Z-stack, transfer the
    /// fullscreen flag cleanly to `new_front` so cycling/promoting inside a fullscreen slot stays
    /// fullscreen on the newly active layer.
    fn transfer_fullscreen_in_z_stack(&mut self, ws_id: WorkspaceId, new_front: WindowId) {
        let old_fs = self
            .workspaces
            .get(&ws_id)
            .and_then(|ws| ws.fullscreen_window)
            .filter(|&fs| fs != new_front && self.z_stack_siblings(new_front).contains(&fs));
        let Some(old_fs) = old_fs else {
            return;
        };
        if let Some(w) = self.windows.get_mut(&old_fs) {
            w.flags.fullscreen = false;
        }
        if let Some(w) = self.windows.get_mut(&new_front) {
            w.flags.fullscreen = true;
        }
        if let Some(ws) = self.workspaces.get_mut(&ws_id) {
            ws.fullscreen_window = Some(new_front);
        }
    }

    fn cycle_z_stack(&mut self, forward: bool) {
        let Some(focused) = self
            .seat
            .keyboard_focus
            .filter(|&f| !self.is_floating_window(f))
        else {
            return;
        };
        let Some(ws_id) = self.workspace_of(focused) else {
            return;
        };
        let new_front = self.workspaces.get_mut(&ws_id).and_then(|ws| {
            ws.layout.focus_window(focused);
            let next = ws.layout.cycle_z_stack(forward)?;
            if let Some(restore) = ws.full_width_restore.as_mut() {
                if ws.layout.is_window_full_width(next) {
                    restore.window = next;
                } else {
                    ws.full_width_restore = None;
                }
            }
            Some(next)
        });
        let Some(new_front) = new_front else {
            return;
        };
        self.transfer_fullscreen_in_z_stack(ws_id, new_front);
        let focus_fx = self.update_focus_state(Some(new_front));
        self.after_change(ws_id, true);
        self.push_effect_opt(focus_fx);
    }

    fn promote_z_stack_layer(&mut self, id: WindowId) {
        if self.is_floating_window(id) {
            return;
        }
        let Some(ws_id) = self.workspace_of(id) else {
            return;
        };
        let promoted = self.workspaces.get_mut(&ws_id).is_some_and(|ws| {
            let ok = ws.layout.promote_z_stack_layer(id);
            if ok && ws.full_width_restore.is_some_and(|r| r.window != id) {
                if ws.layout.is_window_full_width(id) {
                    if let Some(r) = ws.full_width_restore.as_mut() {
                        r.window = id;
                    }
                } else {
                    ws.full_width_restore = None;
                }
            }
            ok
        });
        if !promoted {
            return;
        }
        self.transfer_fullscreen_in_z_stack(ws_id, id);
        let is_active = self.is_active_workspace(ws_id);
        if is_active {
            self.snapshot_outgoing_output_focus();
        }
        let focus_fx = if is_active {
            self.update_focus_state(Some(id))
        } else {
            None
        };
        self.after_change(ws_id, true);
        self.push_effect_opt(focus_fx);
        if is_active {
            self.snapshot_outgoing_output_focus();
        }
    }

    fn swap_z_stack_layer(&mut self, forward: bool) {
        let Some(focused) = self
            .seat
            .keyboard_focus
            .filter(|&f| !self.is_floating_window(f))
        else {
            return;
        };
        let Some(ws_id) = self.workspace_of(focused) else {
            return;
        };
        let new_front = self.workspaces.get_mut(&ws_id).and_then(|ws| {
            ws.layout.focus_window(focused);
            if !ws.layout.swap_z_stack_layer(forward) {
                return None;
            }
            let next = ws.layout.active_window()?;
            if let Some(restore) = ws.full_width_restore.as_mut() {
                if ws.layout.is_window_full_width(next) {
                    restore.window = next;
                } else {
                    ws.full_width_restore = None;
                }
            }
            Some(next)
        });
        let Some(new_front) = new_front else {
            return;
        };
        self.transfer_fullscreen_in_z_stack(ws_id, new_front);
        let focus_fx = self.update_focus_state(Some(new_front));
        self.after_change(ws_id, true);
        self.push_effect_opt(focus_fx);
    }

    fn toggle_z_stack_pop_out(&mut self) {
        let Some(focused) = self
            .seat
            .keyboard_focus
            .filter(|&f| !self.is_floating_window(f))
        else {
            return;
        };
        let Some(ws_id) = self.workspace_of(focused) else {
            return;
        };
        let Some(output) = self.output_of(ws_id) else {
            return;
        };
        let input = self.layout_input(output);
        let siblings = self.z_stack_siblings(focused);

        // Case 1: Re-stack a popped-out companion back into its home pane's Z-stack.
        let home_target = self
            .windows
            .get(&focused)
            .and_then(|w| w.z_stack_home)
            .filter(|&home| {
                home != focused
                    && siblings.len() == 1
                    && self.windows.contains_key(&home)
                    && !self.is_floating_window(home)
                    && self.workspace_of(home) == Some(ws_id)
                    && !self.z_stack_siblings(home).contains(&focused)
            });
        if let Some(home) = home_target {
            if self
                .workspaces
                .get(&ws_id)
                .is_some_and(|ws| ws.fullscreen_window == Some(focused))
            {
                self.exit_fullscreen(ws_id);
            }
            let attached = self.workspaces.get_mut(&ws_id).is_some_and(|ws| {
                // Attach with `promote = true` then promote `home` so `focused` lands at
                // `back[0]` right behind `home`, keeping `ToggleZStackPopOut` idempotent even
                // for 3+-layer stacks (`[a, c] | [b]` -> `[a, b, c]`).
                if !ws.layout.attach_to_z_stack(home, focused, true) {
                    return false;
                }
                let _ = ws.layout.promote_z_stack_layer(home);
                ws.layout.reflow_to_fill(input);
                ws.layout.focus_window(home);
                ws.full_width_restore = None;
                true
            });
            if attached {
                let focus_fx = self.update_focus_state(Some(home));
                self.after_change(ws_id, true);
                self.push_effect_opt(focus_fx);
            }
            return;
        }

        // Case 2: Pop a layer out of a multi-layer Z-stack into its own column on the right.
        if siblings.len() < 2 {
            return;
        }
        let front = siblings[0];
        let back = &siblings[1..];
        let front_home = self.windows.get(&front).and_then(|w| w.z_stack_home);
        let (pop_layer, anchor) = if let Some(home) = front_home.filter(|h| back.contains(h)) {
            (front, home)
        } else {
            (back[0], front)
        };
        if self
            .workspaces
            .get(&ws_id)
            .is_some_and(|ws| ws.fullscreen_window == Some(front))
        {
            self.exit_fullscreen(ws_id);
        }
        let popped = self.workspaces.get_mut(&ws_id).is_some_and(|ws| {
            let vo = ws.target_view_offset;
            if !ws.layout.pop_out_z_stack(pop_layer, input, vo) {
                return false;
            }
            // In a 3+-layer stack where the popped layer was in front (`[b, c, a]` with home `a`),
            // ensure `anchor` (`a`) is promoted to front of the remaining left slot while keeping
            // `pop_layer` active on the right.
            if ws.layout.z_stack_front_of(anchor) != Some(anchor) {
                let _ = ws.layout.promote_z_stack_layer(anchor);
                let _ = ws.layout.focus_window(pop_layer);
            }
            ws.full_width_restore = None;
            true
        });
        if !popped {
            return;
        }
        if let Some(win) = self.windows.get_mut(&pop_layer) {
            win.z_stack_home = Some(anchor);
        }
        let focus_fx = self.update_focus_state(Some(pop_layer));
        self.after_change(ws_id, true);
        self.push_effect_opt(focus_fx);
    }

    fn attach_to_z_stack(&mut self, target: WindowId, layer: WindowId) {
        if target == layer || self.is_floating_window(target) || self.is_floating_window(layer) {
            return;
        }
        let Some(ws_id) = self.workspace_of(target) else {
            return;
        };
        if self.workspace_of(layer) != Some(ws_id) {
            return;
        }
        let Some(output) = self.output_of(ws_id) else {
            return;
        };
        let input = self.layout_input(output);
        let attached = self.workspaces.get_mut(&ws_id).is_some_and(|ws| {
            if !ws.layout.attach_to_z_stack(target, layer, false) {
                return false;
            }
            ws.layout.reflow_to_fill(input);
            ws.full_width_restore = None;
            true
        });
        if !attached {
            return;
        }
        if self
            .workspaces
            .get(&ws_id)
            .is_some_and(|ws| ws.fullscreen_window == Some(layer))
        {
            self.exit_fullscreen_inner(ws_id, false);
        }
        if let Some(win) = self.windows.get_mut(&layer) {
            win.z_stack_home = Some(target);
        }
        let focus_fx = if self.seat.keyboard_focus == Some(layer) {
            let next = self
                .workspaces
                .get_mut(&ws_id)
                .and_then(|ws| {
                    let front = ws.layout.z_stack_front_of(target)?;
                    ws.layout.focus_window(front);
                    Some(front)
                })
                .or_else(|| {
                    self.workspaces
                        .get(&ws_id)
                        .and_then(Workspace::focus_target)
                });
            self.update_focus_state(next)
        } else {
            None
        };
        self.after_change(ws_id, true);
        self.push_effect_opt(focus_fx);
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
        let has_visible_floating = self.workspaces.get(&ws_id).is_some_and(|ws| {
            ws.floating
                .iter()
                .any(|id| self.windows.get(id).is_some_and(|w| w.visible))
        });
        if has_visible_floating {
            self.focus_dir_geometric(ws_id, dir);
            return;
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
                restore_full_width_for_dir(ws, id, dir);
                let focus_fx = self.update_focus_state(Some(id));
                self.after_change(ws_id, true);
                self.push_effect_opt(focus_fx);
            }
            FocusResult::AtEdge(_) | FocusResult::Empty => {
                self.cross_focus_to_neighbour_workspace(ws_id, dir);
            }
        }
    }

    fn cross_focus_to_neighbour_workspace(&mut self, ws_id: WorkspaceId, dir: Direction) {
        let Some(to) = self.neighbour_workspace_dir(ws_id, dir) else {
            return;
        };
        if self.is_visitor_only_step_to_trailing_empty(ws_id, to, dir) {
            return;
        }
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

    /// Dynamic geometric `FocusDir` used when `ws_id` hosts at least one visible floating window:
    /// considers all visible panes (tiled + floating) in viewport space, raises any newly focused
    /// floating window to the front of `ws.floating`, and falls through to cross-workspace grid
    /// navigation only when no geometric candidate exists in `dir`.
    fn focus_dir_geometric(&mut self, ws_id: WorkspaceId, dir: Direction) {
        let Some(cur_id) = self
            .seat
            .keyboard_focus
            .filter(|&f| self.workspace_of(f) == Some(ws_id))
            .or_else(|| {
                self.workspaces
                    .get(&ws_id)
                    .and_then(Workspace::focus_target)
            })
        else {
            self.cross_focus_to_neighbour_workspace(ws_id, dir);
            return;
        };

        // Preserve keyboard tab switching (`Up`/`Down`) inside a tabbed column even while a
        // floating window (e.g. a follow-me Visitor) is visible on this workspace. Only when
        // already at the top/bottom tab (or moving Left/Right, or focused on a floating pane)
        // does navigation proceed to geometric candidate selection.
        if !self.is_floating_window(cur_id) && matches!(dir, Direction::Up | Direction::Down) {
            let tabs = self
                .workspaces
                .get(&ws_id)
                .map(|ws| ws.layout.tab_siblings(cur_id))
                .unwrap_or_default();
            if let Some(pos) = tabs.iter().position(|&id| id == cur_id) {
                let next_tab = match dir {
                    Direction::Up if pos > 0 => Some(tabs[pos - 1]),
                    Direction::Down if pos + 1 < tabs.len() => Some(tabs[pos + 1]),
                    _ => None,
                };
                if let Some(next_tab) = next_tab {
                    if let Some(ws) = self.workspaces.get_mut(&ws_id) {
                        ws.layout.focus_window(next_tab);
                        restore_full_width_for_dir(ws, next_tab, dir);
                    }
                    let focus_fx = self.update_focus_state(Some(next_tab));
                    self.after_change(ws_id, true);
                    self.push_effect_opt(focus_fx);
                    return;
                }
            }
        }

        let Some(next_id) = self.pick_geometric_focus_candidate(ws_id, cur_id, dir) else {
            self.cross_focus_to_neighbour_workspace(ws_id, dir);
            return;
        };

        let next_is_floating = self
            .workspaces
            .get(&ws_id)
            .is_some_and(|ws| ws.floating.contains(&next_id));
        if next_is_floating {
            if let Some(ws) = self.workspaces.get_mut(&ws_id) {
                ws.floating.retain(|&w| w != next_id);
                ws.floating.push(next_id);
            }
            let focus_fx = self.update_focus_state(Some(next_id));
            self.after_change(ws_id, false);
            self.push_effect_opt(focus_fx);
        } else {
            if let Some(ws) = self.workspaces.get_mut(&ws_id) {
                ws.layout.focus_window(next_id);
                restore_full_width_for_dir(ws, next_id, dir);
            }
            let focus_fx = self.update_focus_state(Some(next_id));
            self.after_change(ws_id, true);
            self.push_effect_opt(focus_fx);
        }
    }

    fn pick_geometric_focus_candidate(
        &self,
        ws_id: WorkspaceId,
        cur_id: WindowId,
        dir: Direction,
    ) -> Option<WindowId> {
        const AXIS_EPS: f32 = 1.0;

        #[derive(Clone, Copy)]
        struct Candidate {
            id: WindowId,
            rect: Rect2D,
            floating_rank: Option<usize>,
        }

        let ws = self.workspaces.get(&ws_id)?;
        let la = self.layout_area(ws.output);
        let presented = ws.presented();
        let active_tiled = ws.layout.active_window();

        let mut panes: Vec<Candidate> = Vec::new();
        for wid in ws.layout.windows() {
            let Some(win) = self
                .windows
                .get(&wid)
                .filter(|w| w.visible && w.z_stack_depth == 0)
            else {
                continue;
            };
            let rect = if presented == Some(wid) {
                win.local_rect
            } else {
                Rect2D::new(
                    la.x + win.local_rect.x - ws.view_offset,
                    la.y + win.local_rect.y,
                    win.local_rect.width,
                    win.local_rect.height,
                )
            };
            panes.push(Candidate {
                id: wid,
                rect,
                floating_rank: None,
            });
        }
        for (z_idx, &wid) in ws.floating.iter().enumerate() {
            let Some(win) = self.windows.get(&wid).filter(|w| w.visible) else {
                continue;
            };
            let rect = win.floating_rect.unwrap_or(win.local_rect);
            panes.push(Candidate {
                id: wid,
                rect,
                floating_rank: Some(z_idx),
            });
        }

        let cur = panes.iter().copied().find(|p| p.id == cur_id)?;
        let cur_c = cur.rect.center();

        // Tier 1: strictly ahead along the primary axis of `dir`, weighted by orthogonal overlap
        // and center-to-center distance.
        let mut best_tier1: Option<(bool, f32, bool, usize, WindowId)> = None;
        for cand in &panes {
            if cand.id == cur.id {
                continue;
            }
            let cand_c = cand.rect.center();
            let (primary, center_ortho, overlap, gap, min_ext) = match dir {
                Direction::Right => {
                    let lo = cur.rect.y.max(cand.rect.y);
                    let hi = cur.rect.bottom().min(cand.rect.bottom());
                    (
                        cand_c.x - cur_c.x,
                        (cand_c.y - cur_c.y).abs(),
                        (hi - lo).max(0.0),
                        (lo - hi).max(0.0),
                        cur.rect.height.min(cand.rect.height).max(1.0),
                    )
                }
                Direction::Left => {
                    let lo = cur.rect.y.max(cand.rect.y);
                    let hi = cur.rect.bottom().min(cand.rect.bottom());
                    (
                        cur_c.x - cand_c.x,
                        (cand_c.y - cur_c.y).abs(),
                        (hi - lo).max(0.0),
                        (lo - hi).max(0.0),
                        cur.rect.height.min(cand.rect.height).max(1.0),
                    )
                }
                Direction::Down => {
                    let lo = cur.rect.x.max(cand.rect.x);
                    let hi = cur.rect.right().min(cand.rect.right());
                    (
                        cand_c.y - cur_c.y,
                        (cand_c.x - cur_c.x).abs(),
                        (hi - lo).max(0.0),
                        (lo - hi).max(0.0),
                        cur.rect.width.min(cand.rect.width).max(1.0),
                    )
                }
                Direction::Up => {
                    let lo = cur.rect.x.max(cand.rect.x);
                    let hi = cur.rect.right().min(cand.rect.right());
                    (
                        cur_c.y - cand_c.y,
                        (cand_c.x - cur_c.x).abs(),
                        (hi - lo).max(0.0),
                        (lo - hi).max(0.0),
                        cur.rect.width.min(cand.rect.width).max(1.0),
                    )
                }
            };
            if primary <= AXIS_EPS {
                continue;
            }
            let has_overlap = overlap > 0.0;
            if !has_overlap && center_ortho > primary * 1.5 {
                continue;
            }
            let overlap_frac = (overlap / min_ext).clamp(0.0, 1.0);
            let score = (primary + 0.5 * center_ortho + 2.0 * gap) * (1.0 - 0.20 * overlap_frac);
            let is_active_tiled = active_tiled == Some(cand.id);
            let float_z = cand.floating_rank.unwrap_or(0);
            let better = match best_tier1 {
                None => true,
                Some((b_ov, b_score, b_act, b_z, b_id)) => {
                    if has_overlap != b_ov {
                        has_overlap
                    } else if (score - b_score).abs() > 1e-3 {
                        score < b_score
                    } else if is_active_tiled != b_act {
                        is_active_tiled
                    } else if float_z != b_z {
                        float_z > b_z
                    } else {
                        cand.id.0 < b_id.0
                    }
                }
            };
            if better {
                best_tier1 = Some((has_overlap, score, is_active_tiled, float_z, cand.id));
            }
        }
        if let Some((_, _, _, _, id)) = best_tier1 {
            return Some(id);
        }

        // Tier 2: concentric 2D-overlapping panes whose centers align within `AXIS_EPS` along the
        // primary axis (e.g. a default centered float over a lone full-width tiled pane, or two
        // identically centered floats). Ordered strictly by `(is_floating, WindowId)` — forward
        // (`tiled -> float`) on `Right`/`Down` and backward (`float -> tiled`) on `Left`/`Up` — so
        // every centered float is reachable by keyboard, `Left`/`Right` and `Up`/`Down` are exact
        // inverses, and repeated presses never ping-pong or trap workspace crossing.
        let cur_key = (cur.floating_rank.is_some(), cur.id.0);
        let forward = matches!(dir, Direction::Right | Direction::Down);
        let mut best_concentric: Option<((bool, u64), WindowId)> = None;
        for cand in &panes {
            if cand.id == cur.id {
                continue;
            }
            let cand_c = cand.rect.center();
            let primary_delta = match dir {
                Direction::Right | Direction::Left => (cand_c.x - cur_c.x).abs(),
                Direction::Down | Direction::Up => (cand_c.y - cur_c.y).abs(),
            };
            if primary_delta > AXIS_EPS {
                continue;
            }
            let ox =
                (cur.rect.right().min(cand.rect.right()) - cur.rect.x.max(cand.rect.x)).max(0.0);
            let oy =
                (cur.rect.bottom().min(cand.rect.bottom()) - cur.rect.y.max(cand.rect.y)).max(0.0);
            if ox <= 0.0 || oy <= 0.0 {
                continue;
            }
            let cand_key = (cand.floating_rank.is_some(), cand.id.0);
            let ordered = if forward {
                cand_key > cur_key
            } else {
                cand_key < cur_key
            };
            if !ordered {
                continue;
            }
            let better = match best_concentric {
                None => true,
                Some((best_key, _)) => {
                    if forward {
                        cand_key < best_key
                    } else {
                        cand_key > best_key
                    }
                }
            };
            if better {
                best_concentric = Some((cand_key, cand.id));
            }
        }
        if let Some((_, id)) = best_concentric {
            return Some(id);
        }

        None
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
        let carried_backs: Vec<WindowId> = if !self.is_floating_window(id) {
            self.z_stack_siblings(id)
                .into_iter()
                .filter(|&w| w != id)
                .collect()
        } else {
            Vec::new()
        };
        if let Some(from) = from {
            for &b in &carried_backs {
                self.detach_from_workspace(b, from);
            }
            self.detach_from_workspace(id, from);
        }
        let input = self.layout_input(output);
        if let Some(ws) = self.workspaces.get_mut(&to) {
            ws.full_width_restore = None;
            ws.layout.drop_window(id, pt, input);
            for &b in &carried_backs {
                let _ = ws.layout.insert_z_stack_layer(id, b, false);
            }
        }
        self.window_workspace.insert(id, to);
        for &b in &carried_backs {
            self.window_workspace.insert(b, to);
        }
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
