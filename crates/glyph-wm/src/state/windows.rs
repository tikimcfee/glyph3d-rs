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
            self.exit_fullscreen(ws_id);
        }
        let input = self.output_of(ws_id).map(|o| self.layout_input(o));
        if let Some(ws) = self.workspaces.get_mut(&ws_id) {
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
        }
        self.window_workspace.insert(id, to);
        self.update_view_target(from);
        self.update_view_target(to);
        true
    }

    /// Move `id` from `from` into the adjacent 2D grid viewport in `dir`, guarding against
    /// sole-window trailing-empty churn, switching focus/active viewport to the destination, and
    /// normalizing/relayouting cleanly in a single pass.
    pub(super) fn move_window_across_grid(
        &mut self,
        id: WindowId,
        from: WorkspaceId,
        dir: Direction,
    ) -> bool {
        let Some(to) = self.neighbour_workspace_dir(from, dir) else {
            return false;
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

    /// Focus window `id` wherever it is, switching to its workspace.
    pub(super) fn focus_window_anywhere(&mut self, id: WindowId) -> bool {
        let Some(ws_id) = self.workspace_of(id) else {
            return false;
        };
        if let Some(ws) = self.workspaces.get_mut(&ws_id) {
            if !ws.floating.contains(&id) {
                ws.layout.focus_window(id);
            }
        }
        self.show_workspace(ws_id);
        let focus_fx = self.update_focus_state(Some(id));
        self.after_change(ws_id, true);
        self.push_effect_opt(focus_fx);
        true
    }

    // --- fullscreen ---

    /// Leave fullscreen on `ws`, restoring the view offset saved on entering it.
    pub(super) fn exit_fullscreen(&mut self, ws_id: WorkspaceId) {
        let Some(ws) = self.workspaces.get_mut(&ws_id) else {
            return;
        };
        let Some(id) = ws.fullscreen_window.take() else {
            return;
        };
        if let Some(saved) = ws.saved_view_offset.take() {
            ws.target_view_offset = saved;
        }
        if let Some(win) = self.windows.get_mut(&id) {
            win.flags.fullscreen = false;
        }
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
            self.exit_fullscreen(ws_id);
            self.after_change(ws_id, false);
            return;
        }
        if ws.fullscreen_window.is_some() {
            self.exit_fullscreen(ws_id);
        }
        self.resize_drag
            .clear_if_any(|w| self.window_workspace.get(w).copied() == Some(ws_id));
        if self.is_floating_window(id) {
            self.set_floating(id, false);
        }
        let Some(ws) = self.workspaces.get_mut(&ws_id) else {
            return;
        };
        ws.layout.isolate_window(id);
        ws.layout.focus_window(id);
        ws.saved_view_offset = Some(ws.target_view_offset);
        ws.fullscreen_window = Some(id);
        let focus_fx = if self.is_active_workspace(ws_id) {
            self.update_focus_state(Some(id))
        } else {
            None
        };
        self.after_change(ws_id, true);
        self.push_effect_opt(focus_fx);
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
            self.exit_fullscreen(ws_id);
            true
        } else {
            false
        };
        if maximized && self.is_floating_window(id) {
            self.set_floating(id, false);
        }
        let changed = self
            .workspaces
            .get_mut(&ws_id)
            .is_some_and(|ws| ws.layout.set_window_full_width(id, maximized));
        if changed || exited_fs || maximized {
            self.after_change(ws_id, true);
        }
    }
}
