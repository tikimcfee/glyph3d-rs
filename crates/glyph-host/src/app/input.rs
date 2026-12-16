//! Keyboard, pointer, wheel and focus: `window_event`, host key commands, and routing
//! input to surfaces.

use super::*;

pub(super) fn is_modifier_key_code(code: Option<KeyCode>) -> bool {
    matches!(
        code,
        Some(
            KeyCode::ShiftLeft
                | KeyCode::ShiftRight
                | KeyCode::ControlLeft
                | KeyCode::ControlRight
                | KeyCode::AltLeft
                | KeyCode::AltRight
                | KeyCode::SuperLeft
                | KeyCode::SuperRight
        )
    )
}

impl StageApp {
    pub(super) fn set_output_cursor(&mut self, output_id: OutputId, icon: CursorIcon) {
        if self.last_cursor.get(&output_id).copied() == Some(icon) {
            return;
        }
        if let Some(screen) = self.screens.get(output_id) {
            screen.window.set_cursor(icon);
            self.last_cursor.insert(output_id, icon);
        }
    }

    /// Dispatch a `WmAction`, intercepting user close requests on live Wayland windows so
    /// clients that refuse close (e.g. a "Save changes?" prompt) remain visible and interactive
    /// until the client actually closes its toplevel.
    pub(super) fn dispatch_wm_action(&mut self, action: WmAction) {
        let close_target = match action {
            WmAction::CloseFocused => self.wm.seat.keyboard_focus,
            WmAction::CloseWindow(w) => Some(w),
            _ => None,
        };
        if let Some(win_id) = close_target {
            if let Some(sid) = self.wm.windows.get(&win_id).map(|w| w.surface) {
                if let Some(HostProvider::Wayland(w)) = self.providers.get_mut(&sid) {
                    if !w.is_closed() {
                        w.request_graceful_close();
                        self.flush_provider_outboxes();
                        return;
                    }
                }
            }
        }
        self.wm.dispatch(action);
        self.mark_state_dirty();
    }

    pub(super) fn dispatch_host_key_command(
        &mut self,
        event_loop: &ActiveEventLoop,
        output_id: OutputId,
        cmd: HostKeyCommand,
    ) {
        tracing::info!(
            target: "glyph_host::action",
            output_id = output_id.0,
            command = ?cmd,
            "dispatch host command"
        );
        match cmd {
            HostKeyCommand::Wm(action) => {
                self.dispatch_wm_action(action);
            }
            HostKeyCommand::KillFocused => {
                self.trigger_kill_focused_window();
            }
            HostKeyCommand::SpawnTerminal => {
                let _ = self.spawn_terminal(None, None);
            }
            HostKeyCommand::SplitTerminalVertical => {
                let cwd = self.focused_terminal_cwd();
                let _ =
                    self.spawn_terminal_with_placement(None, None, cwd, SplitPlacement::Vertical);
            }
            HostKeyCommand::SplitTerminalHorizontal => {
                let cwd = self.focused_terminal_cwd();
                let _ =
                    self.spawn_terminal_with_placement(None, None, cwd, SplitPlacement::Horizontal);
            }
            HostKeyCommand::SpawnRepoScene => {
                let cwd = std::env::current_dir().ok();
                let home = std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from);
                if let Some(dir) = resolve_default_repo_dir(
                    self.opts.repo_dir.as_deref(),
                    cwd.as_deref(),
                    home.as_deref(),
                ) {
                    let _ = self.spawn_repo_scene(dir, None);
                } else {
                    tracing::info!(
                        target: "glyph_host::repo",
                        cwd = ?cwd,
                        "no git repo root found below $HOME; opening palette with 'repo '"
                    );
                    self.record_diagnostic_notice(
                        "info",
                        "repo",
                        "NO REPO: type path",
                        "No git repository found from current directory — type a path after 'repo '",
                        NOTICE_ACTION_WARN_COLOR,
                    );
                    self.open_palette_with_prefix(output_id, Some("repo "));
                }
            }
            HostKeyCommand::SpawnRepoAt(dir) => {
                let _ = self.spawn_repo_scene(dir, None);
            }
            HostKeyCommand::AddOutputWindow => {
                let size = self.opts.window_size;
                if let Err(err) = self.add_output_window(event_loop, size) {
                    tracing::warn!(
                        target: "glyph_host::output",
                        error = %err,
                        "AddOutputWindow failed"
                    );
                    self.record_diagnostic_error(
                        "output",
                        "OUT ERR",
                        format!("AddOutputWindow failed: {err}"),
                    );
                }
            }
            HostKeyCommand::ResetCamera => {
                self.user_orbited_3d.remove(&output_id);
                if let Some(screen) = self.screens.get_mut(output_id) {
                    screen.reset_camera();
                }
                self.sync_output_camera_target(output_id);
                self.screens.mark_redraw(output_id);
            }
            HostKeyCommand::TogglePalette => {
                if self.palette.is_open() {
                    self.palette.close();
                } else {
                    self.open_palette_with_prefix(output_id, None);
                }
            }
            HostKeyCommand::SaveState => {
                self.save_state_explicit();
            }
            HostKeyCommand::LaunchApp(argv) => match self.launch_wayland_app(&argv) {
                Ok(info) => {
                    let msg = match &info.log_path {
                        Some(path) => format!(
                            "launched {} (pid {}, log={})",
                            info.name,
                            info.pid,
                            path.display()
                        ),
                        None => format!("launched {} (pid {})", info.name, info.pid),
                    };
                    self.diagnostics.record("info", "app", msg);
                    self.dismiss_transient_notice_on_user_action();
                }
                Err(err) => {
                    tracing::warn!(
                        target: "glyph_host::app",
                        ?argv,
                        error = %err,
                        "launching app failed"
                    );
                    self.record_diagnostic_error(
                        "app",
                        "APP ERR",
                        format!("launch {argv:?}: {err}"),
                    );
                }
            },
            HostKeyCommand::LaunchTerminalApp { title, argv } => {
                let _ = self.spawn_terminal(Some(title), Some(argv));
            }
            HostKeyCommand::RefreshAppCache => {
                let apps = self.launcher.refresh(true).to_vec();
                self.palette.set_launcher_apps(&apps);
                tracing::info!(
                    target: "glyph_host::launcher",
                    count = apps.len(),
                    "refreshed launcher cache"
                );
            }
            HostKeyCommand::KillApp(pid) => {
                if let Err(err) = self.launcher.kill_pid(pid) {
                    tracing::warn!(
                        target: "glyph_host::app",
                        pid,
                        error = %err,
                        "KillApp failed"
                    );
                    self.record_diagnostic_error(
                        "app",
                        "KILL ERR",
                        format!("KillApp({pid}): {err}"),
                    );
                }
            }
            HostKeyCommand::TogglePerfHud => {
                let mut next = self.debug_overlay;
                next.toggle_perf_hud();
                self.set_debug_overlay(next);
            }
            HostKeyCommand::ToggleDock => {
                self.dock.toggle_collapsed();
                self.sync_dock_layers_all();
                self.mark_state_dirty();
            }
            HostKeyCommand::ToggleMinimap => {
                self.dock.toggle_minimap();
                self.sync_dock_layers_all();
                self.mark_state_dirty();
            }
            HostKeyCommand::ToggleNavigationMode => {
                let mut next = self.live_config.clone();
                next.wm.navigation_mode = match next.wm.navigation_mode {
                    NavigationMode::CameraPan => NavigationMode::RowSlide,
                    NavigationMode::RowSlide => NavigationMode::CameraPan,
                };
                let label = match next.wm.navigation_mode {
                    NavigationMode::CameraPan => "Camera Pan",
                    NavigationMode::RowSlide => "Row Slide",
                };
                if let Err(err) = self.apply_live_config_inner(next, false, false) {
                    tracing::warn!(
                        target: "glyph_host::config",
                        error = %err,
                        "ToggleNavigationMode failed"
                    );
                } else {
                    self.diagnostics
                        .record("info", "wm", format!("navigation mode -> {label}"));
                }
            }
            HostKeyCommand::ToggleSettings => {
                if !self.settings.is_open() {
                    let _ = self.kill_arm.cancel();
                    if self.drag.is_active() {
                        self.drag.cancel();
                        self.set_output_cursor(output_id, CursorIcon::Default);
                    }
                    if self.dock.is_dragging() {
                        self.dock.clear_interaction();
                        self.set_output_cursor(output_id, CursorIcon::Default);
                    }
                    if self.palette.is_open() {
                        self.palette.close();
                    }
                }
                self.settings.toggle();
            }
        }
        self.drain_wm_effects();
        self.screens.mark_redraw_all();
    }

    pub(super) fn route_surface_events(&mut self, events: Vec<(SurfaceId, SurfaceInput)>) {
        for (surface, event) in events {
            if let Some(provider) = self.providers.get_mut(&surface) {
                provider
                    .as_provider_mut()
                    .handle_message(CompositorMessage::Input { surface, event });
            }
        }
    }

    pub(super) fn handle_window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WinitWindowId,
        event: WindowEvent,
    ) {
        let Some(output_id) = self.screens.output_for_window(window_id) else {
            return;
        };
        self.had_window_event = true;

        match event {
            WindowEvent::CloseRequested => {
                let closing_last = self.screens.len() <= 1;
                if closing_last && self.booted {
                    // Save full layout BEFORE `RemoveOutput` tears down all windows, then latch
                    // `shutting_down` so teardown `CloseSurface` effects and `Drop` never overwrite
                    // the saved state with an empty snapshot.
                    self.save_state_now();
                    self.shutting_down = true;
                }
                if let Some(closed_out) = self.screens.close_window(window_id) {
                    self.hud_hit_regions.remove(&closed_out);
                    self.perf_hud_draws.remove(&closed_out);
                    self.template_draws.remove(&closed_out);
                    self.last_scene_dumps.remove(&closed_out);
                    self.last_output_frame_at.remove(&closed_out);
                    self.output_continuous_frame.remove(&closed_out);
                    self.probe_redraw_pending.remove(&closed_out);
                    self.output_huds.remove(&closed_out);
                    self.dock_surface_bounds.remove(&closed_out);
                    self.dock_hidden_bounds.remove(&closed_out);
                    self.last_cursor.remove(&closed_out);
                    self.metrics.remove_output(closed_out);
                    if self.pointer_output == Some(closed_out) {
                        self.pointer_output = None;
                    }
                    self.drag.cancel();
                    self.dock.clear_output(closed_out);
                    self.settings.on_blur();
                    if self.alt_orbit_drag.is_some_and(|(o, _)| o == closed_out) {
                        self.alt_orbit_drag = None;
                    }
                    self.user_orbited_3d.remove(&closed_out);
                    self.wm.dispatch(WmAction::RemoveOutput(closed_out));
                    if !closing_last {
                        self.mark_state_dirty();
                    }
                    self.drain_wm_effects();
                }
                self.cursor_pos.remove(&window_id);
                if self.screens.is_empty() {
                    event_loop.exit();
                }
            }
            WindowEvent::Focused(true) => {
                self.wm.seat.active_output = Some(output_id);
                if self.booted && self.refresh_hidden_terminals() {
                    self.screens.mark_redraw_all();
                }
                if let Some(cb) = self.clipboard.as_ref() {
                    cb.request_host_sync();
                }
                if let Some(win_id) = self.wm.seat.keyboard_focus {
                    if let Some(surface) = self.wm.windows.get(&win_id).map(|w| w.surface) {
                        if let Some(provider) = self.providers.get_mut(&surface) {
                            provider
                                .as_provider_mut()
                                .handle_message(CompositorMessage::Focus {
                                    surface,
                                    focused: true,
                                });
                        }
                    }
                }
            }
            WindowEvent::Focused(false) => {
                self.modifiers.clear();
                self.swallowed_keys.clear();
                self.left_mouse_down = false;
                self.perf_hud_pointer_captured = false;
                self.template_pointer_captured = false;
                if self.pointer_output == Some(output_id) {
                    self.pointer_output = None;
                }
                self.alt_orbit_drag = None;
                self.drag.cancel();
                self.dock.clear_interaction();
                if self.kill_arm.cancel() {
                    self.screens.mark_redraw_all();
                }
                if self.settings.on_blur() {
                    self.screens.mark_redraw_all();
                }
                self.set_output_cursor(output_id, CursorIcon::Default);
                self.wayland.release_all_keys();
                if let Some(leave) = self.pointer_router.clear_hover() {
                    self.route_surface_events(vec![leave]);
                }
                if let Some(win_id) = self.wm.seat.keyboard_focus {
                    if let Some(surface) = self.wm.windows.get(&win_id).map(|w| w.surface) {
                        if let Some(provider) = self.providers.get_mut(&surface) {
                            provider
                                .as_provider_mut()
                                .handle_message(CompositorMessage::Focus {
                                    surface,
                                    focused: false,
                                });
                        }
                    }
                }
            }
            WindowEvent::Ime(Ime::Commit(text)) => {
                if !text.is_empty() {
                    if self.palette.is_open() {
                        let outcome = self.palette.handle_text(&text);
                        self.apply_palette_outcome(event_loop, output_id, outcome);
                        return;
                    }
                    if self.settings.is_recording() {
                        return;
                    }
                    if self.settings.is_open() {
                        let outcome = self.settings.handle_text(&text);
                        self.apply_settings_outcome(outcome);
                        return;
                    }
                    if let Some(win_id) = self.wm.seat.keyboard_focus {
                        if let Some(surface) = self.wm.windows.get(&win_id).map(|w| w.surface) {
                            self.route_surface_events(vec![(surface, SurfaceInput::Paste(text))]);
                            self.screens.mark_redraw(output_id);
                        }
                    }
                }
            }
            WindowEvent::Resized(new_size) => {
                if let Some(gpu) = self.gpu.as_ref() {
                    if let Some((out_id, logical_size, scale)) =
                        self.screens.resize(gpu, window_id, new_size)
                    {
                        self.wayland
                            .send(glyph_wayland::WaylandCommand::SetOutputSize {
                                width: logical_size.0.round().max(1.0) as u32,
                                height: logical_size.1.round().max(1.0) as u32,
                                // `scale: 0` leaves scale untouched here so `set_output_scale`
                                // below does not flip scale `1 -> s` on every resize.
                                scale: 0,
                            });
                        self.wm.dispatch(WmAction::ResizeOutput {
                            output: out_id,
                            logical_size,
                            scale_factor: scale,
                        });
                        self.sync_dock_layers_all();
                        for provider in self.providers.values_mut() {
                            provider.set_scale_factor(scale);
                        }
                        self.wayland.set_output_scale(f64::from(scale));
                        self.drain_wm_effects();
                    }
                }
            }
            WindowEvent::ScaleFactorChanged {
                scale_factor,
                mut inner_size_writer,
            } => {
                if let (Some(gpu), Some(screen)) =
                    (self.gpu.as_ref(), self.screens.get_by_window(window_id))
                {
                    let cur = screen.window.inner_size();
                    let _ = inner_size_writer.request_inner_size(cur);
                    if let Some((out_id, logical_size, scale)) =
                        self.screens
                            .update_scale_factor(gpu, window_id, scale_factor, cur)
                    {
                        self.wm.dispatch(WmAction::ResizeOutput {
                            output: out_id,
                            logical_size,
                            scale_factor: scale,
                        });
                        self.sync_dock_layers_all();
                        for provider in self.providers.values_mut() {
                            provider.set_scale_factor(scale);
                        }
                        self.wayland.set_output_scale(f64::from(scale));
                        self.drain_wm_effects();
                    }
                }
            }
            WindowEvent::ModifiersChanged(new_mods) => {
                self.modifiers.on_modifiers_changed(new_mods.state());
                if self.settings.handle_modifiers(self.modifiers.modifiers()) {
                    self.screens.mark_redraw_all();
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let pressed = event.state == ElementState::Pressed;
                self.modifiers
                    .on_key_event(event.physical_key, &event.logical_key, pressed);
                let mods = self.modifiers.modifiers();
                let code = match event.physical_key {
                    PhysicalKey::Code(c) => Some(c),
                    PhysicalKey::Unidentified(_) => None,
                };
                // Active Settings keybind recording intercepts both press and release BEFORE
                // `swallowed_keys` and BEFORE WM keybinds so any modifier/key combo can be read live.
                if self.settings.is_recording() && !self.palette.is_open() {
                    if let Some(c) = code {
                        if pressed {
                            self.swallowed_keys.insert(c);
                            self.wayland.release_all_keys();
                        } else {
                            self.swallowed_keys.remove(&c);
                        }
                    }
                    let outcome = self.settings.handle_key_event(
                        code,
                        &event.logical_key,
                        event.text.as_deref(),
                        pressed,
                        mods,
                        &self.live_config,
                        &self.keybinds,
                    );
                    self.apply_settings_outcome(outcome);
                    return;
                }
                if !pressed && code.is_some_and(|c| self.swallowed_keys.remove(&c)) {
                    return;
                }
                // Active Settings inline property editor captures typing/Enter/Backspace/Esc before WM binds.
                if self.settings.is_editing_text() && !self.palette.is_open() {
                    if pressed {
                        if let Some(c) = code {
                            self.swallowed_keys.insert(c);
                        }
                        let outcome = self.settings.handle_key_event(
                            code,
                            &event.logical_key,
                            event.text.as_deref(),
                            true,
                            mods,
                            &self.live_config,
                            &self.keybinds,
                        );
                        self.apply_settings_outcome(outcome);
                    }
                    return;
                }
                if pressed && !self.palette.is_open() && !is_modifier_key_code(code) {
                    self.dismiss_transient_notice_on_user_action();
                }
                if pressed {
                    if code == Some(KeyCode::Escape) && self.kill_arm.is_active(Instant::now()) {
                        let _ = self.kill_arm.cancel();
                        self.swallowed_keys.insert(KeyCode::Escape);
                        self.screens.mark_redraw_all();
                        return;
                    }
                    if code == Some(KeyCode::Escape) && self.dock.is_dragging() {
                        self.swallowed_keys.insert(KeyCode::Escape);
                        if self.dock.cancel_drag_revert() {
                            self.sync_dock_layers_all();
                        }
                        self.set_output_cursor(output_id, CursorIcon::Default);
                        self.screens.mark_redraw_all();
                        return;
                    }
                    if code == Some(KeyCode::Escape) && self.drag.is_active() {
                        self.swallowed_keys.insert(KeyCode::Escape);
                        self.drag.cancel();
                        self.set_output_cursor(output_id, CursorIcon::Default);
                        self.screens.mark_redraw_all();
                        return;
                    }
                    if code == Some(KeyCode::Escape)
                        && !self.palette.is_open()
                        && self.settings.is_open()
                        && !mods.ctrl
                        && !mods.alt
                        && !mods.shift
                        && !mods.super_key
                    {
                        self.swallowed_keys.insert(KeyCode::Escape);
                        let outcome = self.settings.handle_key_event(
                            code,
                            &event.logical_key,
                            event.text.as_deref(),
                            true,
                            mods,
                            &self.live_config,
                            &self.keybinds,
                        );
                        self.apply_settings_outcome(outcome);
                        return;
                    }
                    if let Some(c) = code {
                        if let Some(cmd) = self.keybinds.lookup_command(c, mods) {
                            if event.repeat && matches!(cmd, HostKeyCommand::KillFocused) {
                                return;
                            }
                            self.swallowed_keys.insert(c);
                            // Release any modifiers/keys held in the Wayland seat before a WM chord
                            // runs so switching focus or opening the palette never latches Ctrl/Alt.
                            self.wayland.release_all_keys();
                            self.dispatch_host_key_command(event_loop, output_id, cmd);
                            return;
                        }
                    }
                    // Route typing, Backspace, Ctrl+F, Ctrl+U into Settings fuzzy search when
                    // Settings is open (after WM keybinds, before leaking to the focused terminal).
                    if !self.palette.is_open()
                        && self.settings.handles_search_key(
                            code,
                            &event.logical_key,
                            event.text.as_deref(),
                            mods,
                        )
                    {
                        if let Some(c) = code {
                            self.swallowed_keys.insert(c);
                        }
                        let outcome = self.settings.handle_key_event(
                            code,
                            &event.logical_key,
                            event.text.as_deref(),
                            true,
                            mods,
                            &self.live_config,
                            &self.keybinds,
                        );
                        self.apply_settings_outcome(outcome);
                        return;
                    }
                }

                let input = key_event_to_surface_input(&event, mods);
                if self.palette.is_open() {
                    if pressed {
                        if let Some(c) = code {
                            self.swallowed_keys.insert(c);
                        }
                        let outcome = self.palette.handle_key(&input);
                        self.apply_palette_outcome(event_loop, output_id, outcome);
                    }
                    return;
                }

                // Suppress OS key auto-repeats for keys whose initial press was swallowed by the
                // host (e.g. holding a trigger key past a modifier-release commit while recording)
                // so stray repeats never leak into the focused terminal or Wayland surface.
                if pressed && event.repeat && code.is_some_and(|c| self.swallowed_keys.contains(&c))
                {
                    return;
                }

                // Forward to focused surface provider.
                if let Some(win_id) = self.wm.seat.keyboard_focus {
                    if let Some(surface) = self.wm.windows.get(&win_id).map(|w| w.surface) {
                        self.route_surface_events(vec![(surface, input)]);
                        self.screens.mark_redraw(output_id);
                    }
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                let Some(screen) = self.screens.get(output_id) else {
                    return;
                };
                let logical_pt = Vec2::new(
                    position.x as f32 / screen.scale_factor,
                    position.y as f32 / screen.scale_factor,
                );
                let viewport = screen.logical_size;
                let camera = screen.camera;
                self.cursor_pos.insert(window_id, logical_pt);
                self.pointer_output = Some(output_id);

                if self.palette.is_open() {
                    return;
                }

                let settings_on_output = self.active_overlay_output() == Some(output_id);
                // Active Settings header drag or pointer capture runs before other drags.
                if settings_on_output && self.settings.has_pointer_capture() {
                    let (consumed, cursor, redraw) =
                        self.settings.handle_mouse_move(logical_pt, viewport);
                    if consumed {
                        if let Some(leave) = self.pointer_router.clear_hover() {
                            self.route_surface_events(vec![leave]);
                        }
                        self.set_output_cursor(output_id, cursor);
                        if redraw {
                            self.screens.mark_redraw_all();
                        }
                        return;
                    }
                }

                if let Some((drag_out, prev_pt)) = self.alt_orbit_drag {
                    if drag_out == output_id {
                        let delta = logical_pt - prev_pt;
                        self.alt_orbit_drag = Some((output_id, logical_pt));
                        let entering_perspective =
                            self.wm.projection != CameraProjection::Perspective;
                        self.user_orbited_3d.insert(output_id);
                        if let Some(scr) = self.screens.get_mut(output_id) {
                            if entering_perspective
                                && scr.camera.projection == CameraProjection::Ortho
                            {
                                let vis_h = scr.logical_size.1 / scr.camera.zoom.max(0.08);
                                let d = perspective_ortho_equivalent_distance(
                                    vis_h,
                                    scr.target_camera.fov_y,
                                );
                                scr.camera.projection = CameraProjection::Perspective;
                                scr.camera.yaw = 0.0;
                                scr.camera.pitch = 0.0;
                                scr.camera.zoom = 1.0;
                                scr.camera.distance = d;
                                scr.target_camera.yaw = 0.0;
                                scr.target_camera.pitch = 0.0;
                                scr.target_camera.zoom = 1.0;
                                scr.target_camera.distance = d;
                            }
                            apply_alt_orbit_drag(&mut scr.target_camera, delta);
                            scr.needs_redraw = true;
                            scr.window.request_redraw();
                        }
                        if entering_perspective {
                            self.wm
                                .dispatch(WmAction::SetProjection(CameraProjection::Perspective));
                            self.drain_wm_effects();
                        }
                        return;
                    }
                }

                if self.dock.is_pointer_active() {
                    let ev = self.dock.on_mouse_move(output_id, logical_pt, viewport);
                    if ev.config_mutated {
                        self.sync_dock_layers_all();
                        self.mark_state_dirty();
                    }
                    if let Some(icon) = ev.cursor {
                        self.set_output_cursor(output_id, icon);
                    }
                    if ev.redraw || ev.config_mutated {
                        self.drain_wm_effects();
                        self.screens.mark_redraw_all();
                    }
                    return;
                }

                if self.drag.is_active() {
                    let ev = self
                        .drag
                        .on_mouse_move(output_id, logical_pt, viewport, &camera, &self.wm);
                    for action in ev.actions {
                        self.dispatch_wm_action(action);
                    }
                    self.drain_wm_effects();
                    self.set_output_cursor(output_id, ev.cursor.to_winit_cursor());
                    self.screens.mark_redraw_all();
                    return;
                }

                // Passive Settings hover runs after active drags so crossing the Settings window
                // during an active dock resize/move or window drag never stalls the drag.
                if settings_on_output && self.settings.is_open() {
                    let (consumed, cursor, redraw) =
                        self.settings.handle_mouse_move(logical_pt, viewport);
                    if consumed {
                        if let Some(leave) = self.pointer_router.clear_hover() {
                            self.route_surface_events(vec![leave]);
                        }
                        self.set_output_cursor(output_id, cursor);
                        if redraw {
                            self.screens.mark_redraw_all();
                        }
                        return;
                    }
                }

                let hud = self
                    .hud_hit_regions
                    .get(&output_id)
                    .cloned()
                    .unwrap_or_default();
                let popups = self.active_popup_hit_regions(output_id);
                let over_popup = hit_popup_region(
                    logical_pt,
                    viewport,
                    &camera,
                    &self.wm,
                    &popups,
                    self.theme.titlebar_height,
                )
                .is_some();
                let drag_cursor = if over_popup {
                    DragCursorHint::Default
                } else {
                    self.drag.hover_cursor(
                        output_id,
                        logical_pt,
                        viewport,
                        &camera,
                        &self.wm,
                        &hud,
                        &self.window_titlebars,
                        self.theme.titlebar_height,
                    )
                };
                let res = self.pointer_router.route_motion_with_popups(
                    output_id,
                    logical_pt,
                    viewport,
                    &camera,
                    &self.wm,
                    &hud,
                    &popups,
                    self.theme.titlebar_height,
                );
                let over_dock_hud = !over_popup
                    && self
                        .output_huds
                        .get(&output_id)
                        .is_some_and(|ids| res.owner == Some(HoverOwner::HudLayer(ids.dock)));
                let dock_cursor = if over_dock_hud {
                    self.dock_hit_region_for(output_id).and_then(|(rect, dl)| {
                        self.dock.hover_cursor(Some(rect), Some(&dl), logical_pt)
                    })
                } else {
                    None
                };
                if let Some(icon) = dock_cursor {
                    self.set_output_cursor(output_id, icon);
                } else if drag_cursor != DragCursorHint::Default {
                    self.set_output_cursor(output_id, drag_cursor.to_winit_cursor());
                } else if let Some(HoverOwner::WindowSurface(_, sid)) = res.owner {
                    let icon = match self.providers.get(&sid) {
                        Some(HostProvider::Wayland(w)) => self
                            .wayland_cursors
                            .get(&w.client_id())
                            .copied()
                            .unwrap_or(CursorIcon::Default),
                        _ => CursorIcon::Default,
                    };
                    self.set_output_cursor(output_id, icon);
                } else {
                    self.set_output_cursor(output_id, CursorIcon::Default);
                }
                if !res.surface_events.is_empty() {
                    self.route_surface_events(res.surface_events);
                    self.screens.mark_redraw(output_id);
                }
            }
            WindowEvent::CursorLeft { .. } => {
                self.alt_orbit_drag = None;
                if let Some(leave) = self.pointer_router.clear_hover() {
                    self.route_surface_events(vec![leave]);
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let pressed = state == ElementState::Pressed;
                let btn = mouse_button_from_winit(button);
                self.pointer_output = Some(output_id);
                if btn == glyph_port::MouseButton::Left {
                    self.left_mouse_down = pressed;
                }
                if pressed {
                    self.dismiss_transient_notice_on_user_action();
                }
                let logical_pt = self
                    .cursor_pos
                    .get(&window_id)
                    .copied()
                    .unwrap_or(Vec2::ZERO);

                if self.palette.is_open() {
                    if pressed {
                        self.dismiss_grabbing_popups_except(None);
                    }
                    if pressed && btn == glyph_port::MouseButton::Left {
                        let palette_layer = self.palette_layer;
                        let hit = self.hud_hit_regions.get(&output_id).and_then(|regions| {
                            regions
                                .iter()
                                .find(|r| r.layer_id == palette_layer)
                                .map(|r| {
                                    (
                                        r.rect.contains(logical_pt),
                                        r.draw_list
                                            .hit_test(
                                                logical_pt.x - r.rect.x,
                                                logical_pt.y - r.rect.y,
                                            )
                                            .map(str::to_owned),
                                    )
                                })
                        });
                        let outcome = match hit {
                            Some((true, Some(id))) if parse_palette_hit(&id).is_some() => {
                                self.palette.click_hit(&id)
                            }
                            Some((true, _)) | None => PaletteOutcome::Ignored,
                            // A click outside the rendered card dismisses the palette.
                            Some((false, _)) => {
                                self.palette.close();
                                PaletteOutcome::Closed
                            }
                        };
                        self.apply_palette_outcome(event_loop, output_id, outcome);
                    }
                    return;
                }

                // Clear ALL overlay/dock pointer captures on release BEFORE any press hit-testing,
                // so releasing a Settings/dock/PerfHud/template drag over another overlay never leaks capture.
                if !pressed && self.settings.handle_mouse_release(btn) {
                    self.set_output_cursor(output_id, CursorIcon::Default);
                    return;
                }
                if !pressed
                    && btn == glyph_port::MouseButton::Left
                    && (self.template_pointer_captured || self.perf_hud_pointer_captured)
                {
                    self.template_pointer_captured = false;
                    self.perf_hud_pointer_captured = false;
                    return;
                }
                if !pressed && self.dock.is_pointer_active() {
                    let ev = self.dock.on_mouse_release(btn);
                    if ev.consumed {
                        if let Some(icon) = ev.cursor {
                            self.set_output_cursor(output_id, icon);
                        }
                        if ev.redraw {
                            self.screens.mark_redraw_all();
                        }
                        return;
                    }
                }
                if pressed
                    && self.settings.is_open()
                    && self.active_overlay_output() == Some(output_id)
                {
                    if let Some(viewport) = self.screens.get(output_id).map(|s| s.logical_size) {
                        let mods = self.modifiers.modifiers();
                        let (consumed, outcome) = self.settings.handle_mouse_press(
                            logical_pt,
                            viewport,
                            btn,
                            mods,
                            &self.live_config,
                            &self.keybinds,
                            &self.theme,
                            self.config_path.as_deref(),
                        );
                        if consumed {
                            self.dismiss_grabbing_popups_except(None);
                            if let Some(leave) = self.pointer_router.clear_hover() {
                                self.route_surface_events(vec![leave]);
                            }
                            if self.settings.is_dragging() {
                                self.set_output_cursor(output_id, CursorIcon::Grabbing);
                            }
                            self.apply_settings_outcome(outcome);
                            return;
                        }
                        if outcome != SettingsOutcome::Ignored {
                            self.apply_settings_outcome(outcome);
                        }
                    }
                }
                // Test `template_draws` BEFORE `perf_hud_draws` to match top-to-bottom paint
                // stacking (`build_hud_for_output` appends live templates after `PerfHud`).
                if let Some(tpl_draws) = self.template_draws.get(&output_id) {
                    let hit = tpl_draws.iter().rev().find_map(|rt| {
                        let lx = logical_pt.x - rt.rect.x;
                        let ly = logical_pt.y - rt.rect.y;
                        if lx < 0.0 || ly < 0.0 || lx > rt.rect.width || ly > rt.rect.height {
                            return None;
                        }
                        rt.draw_list
                            .hit_test(lx, ly)
                            .map(|hid| (rt.id.clone(), hid.to_owned()))
                    });
                    if let Some((tpl_id, hit_id)) = hit {
                        if pressed && btn == glyph_port::MouseButton::Left {
                            self.template_pointer_captured = true;
                            if hit_id == format!("close_template:{tpl_id}")
                                || hit_id == "close_template"
                            {
                                self.remove_template_by_id(&tpl_id);
                                self.screens.mark_redraw_all();
                            }
                        }
                        return;
                    }
                }
                if self.debug_overlay.perf_hud {
                    if let Some(perf_dl) = self.perf_hud_draws.get(&output_id) {
                        let hit_id = perf_dl.hit_test(logical_pt.x, logical_pt.y);
                        let in_card = perf_dl.rects.first().is_some_and(|r| {
                            logical_pt.x >= r.rect[0]
                                && logical_pt.x <= r.rect[0] + r.rect[2]
                                && logical_pt.y >= r.rect[1]
                                && logical_pt.y <= r.rect[1] + r.rect[3]
                        });
                        if hit_id == Some("close_perf_hud") || in_card {
                            if pressed && btn == glyph_port::MouseButton::Left {
                                self.perf_hud_pointer_captured = true;
                                if hit_id == Some("close_perf_hud") {
                                    let mut next = self.debug_overlay;
                                    next.perf_hud = false;
                                    self.set_debug_overlay(next);
                                    // Keep capture latched until the matching release so an
                                    // orphan button-up never leaks to a window underneath.
                                    self.perf_hud_pointer_captured = true;
                                }
                            }
                            return;
                        }
                    }
                }

                if pressed {
                    let dock_viewport = self
                        .screens
                        .get(output_id)
                        .map_or((1600.0, 1000.0), |s| s.logical_size);
                    let dock_region = self.dock_hit_region_for(output_id);
                    let ev = self.dock.on_mouse_press(
                        output_id,
                        logical_pt,
                        dock_viewport,
                        dock_region.as_ref().map(|(r, _)| *r),
                        dock_region.as_ref().map(|(_, dl)| dl),
                        btn,
                    );
                    if ev.consumed {
                        self.dismiss_grabbing_popups_except(None);
                        if let Some(leave) = self.pointer_router.clear_hover() {
                            self.route_surface_events(vec![leave]);
                        }
                        self.apply_dock_actions(
                            event_loop,
                            output_id,
                            ev.actions,
                            ev.config_mutated,
                        );
                        if let Some(icon) = ev.cursor {
                            self.set_output_cursor(output_id, icon);
                        }
                        self.drain_wm_effects();
                        self.screens.mark_redraw_all();
                        return;
                    }
                }

                // Alt+left-drag orbits the 3D perspective stage camera.
                if btn == glyph_port::MouseButton::Left && self.modifiers.alt_key() {
                    if pressed {
                        self.alt_orbit_drag = Some((output_id, logical_pt));
                        return;
                    } else if self.alt_orbit_drag.take().is_some() {
                        return;
                    }
                } else if !pressed
                    && btn == glyph_port::MouseButton::Left
                    && self.alt_orbit_drag.take().is_some()
                {
                    return;
                }

                let Some(screen) = self.screens.get(output_id) else {
                    return;
                };
                let viewport = screen.logical_size;
                let camera = screen.camera;
                let hud = self
                    .hud_hit_regions
                    .get(&output_id)
                    .cloned()
                    .unwrap_or_default();
                let mods = self.modifiers.modifiers();

                let popups = self.active_popup_hit_regions(output_id);
                let over_popup = hit_popup_region(
                    logical_pt,
                    viewport,
                    &camera,
                    &self.wm,
                    &popups,
                    self.theme.titlebar_height,
                )
                .is_some();

                if pressed && !over_popup {
                    let ev = self.drag.on_mouse_press(
                        output_id,
                        logical_pt,
                        viewport,
                        &camera,
                        &self.wm,
                        &hud,
                        &self.window_titlebars,
                        self.theme.titlebar_height,
                        btn,
                        mods,
                        self.keybinds.wm_mod(),
                    );
                    if ev.consumed {
                        self.dismiss_grabbing_popups_except(None);
                        if let Some(leave) = self.pointer_router.clear_hover() {
                            self.route_surface_events(vec![leave]);
                        }
                        for action in ev.actions {
                            self.dispatch_wm_action(action);
                        }
                        self.drain_wm_effects();
                        self.set_output_cursor(output_id, ev.cursor.to_winit_cursor());
                        self.screens.mark_redraw_all();
                        return;
                    }
                } else if !pressed && self.drag.is_active() {
                    let ev = self
                        .drag
                        .on_mouse_release(output_id, logical_pt, viewport, &camera, &self.wm, btn);
                    if ev.consumed {
                        for action in ev.actions {
                            self.dispatch_wm_action(action);
                        }
                        self.drain_wm_effects();
                        self.set_output_cursor(output_id, ev.cursor.to_winit_cursor());
                        self.screens.mark_redraw_all();
                        return;
                    }
                }

                let res = self.pointer_router.route_button_with_popups(
                    output_id,
                    logical_pt,
                    viewport,
                    &camera,
                    &self.wm,
                    &hud,
                    &popups,
                    &self.window_titlebars,
                    self.theme.titlebar_height,
                    btn,
                    pressed,
                );
                if pressed {
                    // Dismiss any grabbing Wayland popup when the user clicks outside its surface
                    // (empty workspace, HUD, titlebar, or a different window).
                    let hit_surface = match self.pointer_router.hovered() {
                        Some(HoverOwner::WindowSurface(_, sid)) => Some(sid),
                        _ => None,
                    };
                    self.dismiss_grabbing_popups_except(hit_surface);
                }
                if let Some(win_id) = res.focus_window {
                    self.wm.dispatch(WmAction::FocusWindow(win_id));
                }
                if let Some(action) = res.wm_action {
                    self.dispatch_wm_action(action);
                }
                self.route_surface_events(res.surface_events);
                self.drain_wm_effects();
                self.screens.mark_redraw(output_id);
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if self.palette.is_open() {
                    return;
                }
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (x, y),
                    MouseScrollDelta::PixelDelta(p) => (p.x as f32 / 24.0, p.y as f32 / 24.0),
                };
                let logical_pt = self
                    .cursor_pos
                    .get(&window_id)
                    .copied()
                    .unwrap_or(Vec2::ZERO);

                if self.settings.is_open() && self.active_overlay_output() == Some(output_id) {
                    if let Some(viewport) = self.screens.get(output_id).map(|s| s.logical_size) {
                        let (consumed, redraw) = self.settings.handle_scroll(
                            logical_pt,
                            viewport,
                            dy,
                            &self.live_config,
                            &self.keybinds,
                        );
                        if consumed {
                            if redraw {
                                self.screens.mark_redraw(output_id);
                            }
                            return;
                        }
                    }
                }

                let dock_hit = self.dock_hit_region_for(output_id);
                let dock_rect = dock_hit.as_ref().map(|(r, _)| *r);
                let dock_dl = dock_hit.as_ref().map(|(_, dl)| dl);
                let (total_surfaces, max_visible) = self
                    .dock_surface_bounds
                    .get(&output_id)
                    .copied()
                    .unwrap_or((0, 0));
                let (total_hidden, max_hidden_visible) = self
                    .dock_hidden_bounds
                    .get(&output_id)
                    .copied()
                    .unwrap_or((0, 0));
                if self.dock.on_mouse_wheel_in_dock(
                    logical_pt,
                    dock_rect,
                    dock_dl,
                    dy,
                    total_surfaces,
                    max_visible,
                    total_hidden,
                    max_hidden_visible,
                ) {
                    self.screens.mark_redraw(output_id);
                    return;
                }

                // Alt+scroll zooms perspective distance smoothly.
                if self.modifiers.alt_key() {
                    if self.wm.projection == CameraProjection::Perspective {
                        self.user_orbited_3d.insert(output_id);
                        if self
                            .wm
                            .outputs
                            .get(&output_id)
                            .is_some_and(|o| o.overview && o.overview_fit_all)
                        {
                            self.wm.dispatch(WmAction::ToggleFitAllOverview);
                            self.drain_wm_effects();
                        }
                    }
                    if let Some(scr) = self.screens.get_mut(output_id) {
                        let factor = (1.0 - dy * 0.08).clamp(0.5, 1.5);
                        scr.target_camera.distance =
                            (scr.target_camera.distance * factor).clamp(150.0, 12_000.0);
                        scr.needs_redraw = true;
                        scr.window.request_redraw();
                    }
                    return;
                }

                let Some(screen) = self.screens.get(output_id) else {
                    return;
                };
                let viewport = screen.logical_size;
                let camera = screen.camera;
                let hud = self
                    .hud_hit_regions
                    .get(&output_id)
                    .cloned()
                    .unwrap_or_default();

                let popups = self.active_popup_hit_regions(output_id);
                if let Some(ev) = self.pointer_router.route_scroll_with_popups(
                    output_id,
                    logical_pt,
                    viewport,
                    &camera,
                    &self.wm,
                    &hud,
                    &popups,
                    self.theme.titlebar_height,
                    dx,
                    dy,
                ) {
                    self.route_surface_events(vec![ev]);
                    self.screens.mark_redraw(output_id);
                }
            }
            WindowEvent::RedrawRequested => {
                self.render_output(output_id);
            }
            _ => {}
        }
    }
}
