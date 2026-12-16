//! Keyboard, pointer, wheel and focus. `handle_window_event` hands each winit event to one
//! method; `route.rs` decides who gets a key or pointer event and the methods here apply it.
//! Host key commands and routing input to surfaces live here too.

mod pointer;
mod route;

use std::path::PathBuf;
use std::time::Instant;

use glyph_port::{CompositorMessage, SurfaceInput};
use glyph_wm::{NavigationMode, OutputId, SplitPlacement, SurfaceId, WmAction};
use winit::event::{ElementState, Ime, KeyEvent, MouseScrollDelta, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::PhysicalKey;
use winit::window::{CursorIcon, WindowId as WinitWindowId};

use self::route::{route_key, KeyRoute, KeyView};
use super::StageApp;
use crate::input::{key_event_to_surface_input, mouse_button_from_winit, HostKeyCommand};
use crate::metrics::NOTICE_ACTION_WARN_COLOR;
use crate::providers::repo_scene::resolve_default_repo_dir;
use crate::providers::HostProvider;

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
            HostKeyCommand::Wm(action) => self.dispatch_wm_action(action),
            HostKeyCommand::KillFocused => self.trigger_kill_focused_window(),
            HostKeyCommand::SpawnTerminal => {
                let _ = self.spawn_terminal(None, None);
            }
            HostKeyCommand::SplitTerminalVertical => self.split_terminal(SplitPlacement::Vertical),
            HostKeyCommand::SplitTerminalHorizontal => {
                self.split_terminal(SplitPlacement::Horizontal);
            }
            HostKeyCommand::SpawnRepoScene => self.spawn_default_repo_scene(output_id),
            HostKeyCommand::SpawnRepoAt(dir) => {
                let _ = self.spawn_repo_scene(dir, None);
            }
            HostKeyCommand::AddOutputWindow => self.add_output_window_command(event_loop),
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
            HostKeyCommand::SaveState => self.save_state_explicit(),
            HostKeyCommand::LaunchApp(argv) => self.launch_app_command(argv),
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
            HostKeyCommand::KillApp(pid) => self.kill_app_command(pid),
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
            HostKeyCommand::ToggleNavigationMode => self.toggle_navigation_mode(),
            HostKeyCommand::ToggleSettings => self.toggle_settings(output_id),
        }
        self.drain_wm_effects();
        self.screens.mark_redraw_all();
    }

    fn split_terminal(&mut self, placement: SplitPlacement) {
        let cwd = self.focused_terminal_cwd();
        let _ = self.spawn_terminal_with_placement(None, None, cwd, placement);
    }

    fn spawn_default_repo_scene(&mut self, output_id: OutputId) {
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
            return;
        }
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

    fn add_output_window_command(&mut self, event_loop: &ActiveEventLoop) {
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

    fn launch_app_command(&mut self, argv: Vec<String>) {
        match self.launch_wayland_app(&argv) {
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
                self.record_diagnostic_error("app", "APP ERR", format!("launch {argv:?}: {err}"));
            }
        }
    }

    fn kill_app_command(&mut self, pid: u32) {
        if let Err(err) = self.launcher.kill_pid(pid) {
            tracing::warn!(
                target: "glyph_host::app",
                pid,
                error = %err,
                "KillApp failed"
            );
            self.record_diagnostic_error("app", "KILL ERR", format!("KillApp({pid}): {err}"));
        }
    }

    fn toggle_navigation_mode(&mut self) {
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

    /// Opening Settings ends a kill arm, drags and the palette first.
    fn toggle_settings(&mut self, output_id: OutputId) {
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
            WindowEvent::CloseRequested => self.on_close_requested(event_loop, window_id),
            WindowEvent::Focused(true) => self.on_focus_gained(output_id),
            WindowEvent::Focused(false) => self.on_focus_lost(output_id),
            WindowEvent::Ime(Ime::Commit(text)) => self.on_ime_commit(event_loop, output_id, text),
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
                        self.apply_output_resize(out_id, logical_size, scale);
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
                        self.apply_output_resize(out_id, logical_size, scale);
                    }
                }
            }
            WindowEvent::ModifiersChanged(new_mods) => {
                self.modifiers.on_modifiers_changed(new_mods.state());
                if self.settings.handle_modifiers(self.modifiers.modifiers()) {
                    self.screens.mark_redraw_all();
                }
            }
            WindowEvent::KeyboardInput { event, .. } => self.on_key(event_loop, output_id, &event),
            WindowEvent::CursorMoved { position, .. } => {
                self.on_cursor_moved(output_id, window_id, (position.x, position.y));
            }
            WindowEvent::CursorLeft { .. } => {
                self.alt_orbit_drag = None;
                self.leave_hover();
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let pressed = state == ElementState::Pressed;
                let btn = mouse_button_from_winit(button);
                self.on_mouse_button(event_loop, output_id, window_id, pressed, btn);
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (x, y),
                    MouseScrollDelta::PixelDelta(p) => (p.x as f32 / 24.0, p.y as f32 / 24.0),
                };
                self.on_wheel(output_id, window_id, dx, dy);
            }
            WindowEvent::RedrawRequested => self.render_output(output_id),
            _ => {}
        }
    }

    fn on_close_requested(&mut self, event_loop: &ActiveEventLoop, window_id: WinitWindowId) {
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

    /// Tell the focused window's provider whether Stage has keyboard focus.
    fn send_focus_to_focused_window(&mut self, focused: bool) {
        let Some(win_id) = self.wm.seat.keyboard_focus else {
            return;
        };
        let Some(surface) = self.wm.windows.get(&win_id).map(|w| w.surface) else {
            return;
        };
        if let Some(provider) = self.providers.get_mut(&surface) {
            provider
                .as_provider_mut()
                .handle_message(CompositorMessage::Focus { surface, focused });
        }
    }

    fn on_focus_gained(&mut self, output_id: OutputId) {
        self.wm.seat.active_output = Some(output_id);
        if self.booted && self.refresh_hidden_terminals() {
            self.screens.mark_redraw_all();
        }
        if let Some(cb) = self.clipboard.as_ref() {
            cb.request_host_sync();
        }
        self.send_focus_to_focused_window(true);
    }

    /// Losing focus ends every hold: keys, drags, captures and hover.
    fn on_focus_lost(&mut self, output_id: OutputId) {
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
        self.leave_hover();
        self.send_focus_to_focused_window(false);
    }

    fn on_ime_commit(&mut self, event_loop: &ActiveEventLoop, output_id: OutputId, text: String) {
        if text.is_empty() {
            return;
        }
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

    /// A resize or scale change: the WM, the dock layers and every provider learn the new size.
    fn apply_output_resize(&mut self, out_id: OutputId, logical_size: (f32, f32), scale: f32) {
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

    fn on_key(&mut self, event_loop: &ActiveEventLoop, output_id: OutputId, event: &KeyEvent) {
        let pressed = event.state == ElementState::Pressed;
        self.modifiers
            .on_key_event(event.physical_key, &event.logical_key, pressed);
        let mods = self.modifiers.modifiers();
        let code = match event.physical_key {
            PhysicalKey::Code(c) => Some(c),
            PhysicalKey::Unidentified(_) => None,
        };
        let view = KeyView {
            pressed,
            repeat: event.repeat,
            code,
            mods,
            swallowed: code.is_some_and(|c| self.swallowed_keys.contains(&c)),
            palette_open: self.palette.is_open(),
            settings_open: self.settings.is_open(),
            settings_recording: self.settings.is_recording(),
            settings_editing_text: self.settings.is_editing_text(),
            settings_search_key: self.settings.handles_search_key(
                code,
                &event.logical_key,
                event.text.as_deref(),
                mods,
            ),
            kill_armed: self.kill_arm.is_active(Instant::now()),
            dock_dragging: self.dock.is_dragging(),
            window_dragging: self.drag.is_active(),
            keybind: code.and_then(|c| self.keybinds.lookup_command(c, mods)),
        };
        let (route, dismiss_notice) = route_key(&view);
        if dismiss_notice {
            self.dismiss_transient_notice_on_user_action();
        }
        // A key Stage takes on press is remembered so its release and repeats never leak.
        if route.swallows_press() && pressed {
            if let Some(c) = code {
                self.swallowed_keys.insert(c);
            }
        }
        match route {
            KeyRoute::SettingsRecord => {
                match (code, pressed) {
                    (Some(_), true) => self.wayland.release_all_keys(),
                    (Some(c), false) => {
                        self.swallowed_keys.remove(&c);
                    }
                    (None, _) => {}
                }
                self.settings_key(event, pressed);
            }
            KeyRoute::ReleaseSwallowed => {
                if let Some(c) = code {
                    self.swallowed_keys.remove(&c);
                }
            }
            KeyRoute::SettingsEdit | KeyRoute::SettingsEscape | KeyRoute::SettingsSearch => {
                if pressed {
                    self.settings_key(event, true);
                }
            }
            KeyRoute::CancelKillArm => {
                let _ = self.kill_arm.cancel();
                self.screens.mark_redraw_all();
            }
            KeyRoute::CancelDockDrag => {
                if self.dock.cancel_drag_revert() {
                    self.sync_dock_layers_all();
                }
                self.set_output_cursor(output_id, CursorIcon::Default);
                self.screens.mark_redraw_all();
            }
            KeyRoute::CancelWindowDrag => {
                self.drag.cancel();
                self.set_output_cursor(output_id, CursorIcon::Default);
                self.screens.mark_redraw_all();
            }
            KeyRoute::Keybind(cmd) => {
                // Release any modifiers/keys held in the Wayland seat before a WM chord
                // runs so switching focus or opening the palette never latches Ctrl/Alt.
                self.wayland.release_all_keys();
                self.dispatch_host_key_command(event_loop, output_id, cmd);
            }
            KeyRoute::IgnoreKillRepeat | KeyRoute::IgnoreSwallowedRepeat => {}
            KeyRoute::Palette => {
                if pressed {
                    let input = key_event_to_surface_input(event, mods);
                    let outcome = self.palette.handle_key(&input);
                    self.apply_palette_outcome(event_loop, output_id, outcome);
                }
            }
            KeyRoute::Focused => {
                if let Some(win_id) = self.wm.seat.keyboard_focus {
                    if let Some(surface) = self.wm.windows.get(&win_id).map(|w| w.surface) {
                        let input = key_event_to_surface_input(event, mods);
                        self.route_surface_events(vec![(surface, input)]);
                        self.screens.mark_redraw(output_id);
                    }
                }
            }
        }
    }

    /// Hand a key to the Settings window as a press (`pressed`) or release.
    fn settings_key(&mut self, event: &KeyEvent, pressed: bool) {
        let code = match event.physical_key {
            PhysicalKey::Code(c) => Some(c),
            PhysicalKey::Unidentified(_) => None,
        };
        let outcome = self.settings.handle_key_event(
            code,
            &event.logical_key,
            event.text.as_deref(),
            pressed,
            self.modifiers.modifiers(),
            &self.live_config,
            &self.keybinds,
        );
        self.apply_settings_outcome(outcome);
    }

    /// Clear hover so the window that had it gets a leave event.
    fn leave_hover(&mut self) {
        if let Some(leave) = self.pointer_router.clear_hover() {
            self.route_surface_events(vec![leave]);
        }
    }
}
