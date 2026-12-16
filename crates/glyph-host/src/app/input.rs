//! Keyboard, pointer, wheel and focus. `handle_window_event` hands each winit event to one
//! method; `route.rs` decides who gets a key or pointer event and the methods here apply it.
//! Host key commands and routing input to surfaces live here too.

mod route;

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;

use glam::Vec2;
use glyph_port::{CompositorMessage, MouseButton, SurfaceInput};
use glyph_wm::{CameraProjection, NavigationMode, OutputId, SplitPlacement, SurfaceId, WmAction};
use winit::event::{ElementState, Ime, KeyEvent, MouseScrollDelta, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::PhysicalKey;
use winit::window::{CursorIcon, WindowId as WinitWindowId};

use self::route::{
    route_button, route_key, route_motion, route_wheel, ButtonStage, ButtonView, KeyRoute, KeyView,
    MotionStage, MotionView, WheelStage, WheelView,
};
use super::hud::OutputHudIds;
use super::StageApp;
use crate::camera_framing::perspective_ortho_equivalent_distance;
use crate::drag::DragCursorHint;
use crate::input::{
    apply_alt_orbit_drag, hit_popup_region, key_event_to_surface_input, mouse_button_from_winit,
    HostKeyCommand, HoverOwner, HudHitRegion,
};
use crate::metrics::NOTICE_ACTION_WARN_COLOR;
use crate::palette::{parse_palette_hit, PaletteOutcome};
use crate::providers::repo_scene::resolve_default_repo_dir;
use crate::providers::HostProvider;
use crate::settings::SettingsOutcome;

/// The dock's hit region on `output_id`, borrowed from the HUD regions drawn last frame.
fn dock_region<'a>(
    output_huds: &HashMap<OutputId, OutputHudIds>,
    hud_hit_regions: &'a HashMap<OutputId, Vec<HudHitRegion>>,
    output_id: OutputId,
) -> Option<&'a HudHitRegion> {
    let ids = output_huds.get(&output_id)?;
    hud_hit_regions
        .get(&output_id)?
        .iter()
        .find(|r| r.layer_id == ids.dock)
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
                if pressed {
                    self.wayland.release_all_keys();
                } else if let Some(c) = code {
                    self.swallowed_keys.remove(&c);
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

    fn on_cursor_moved(
        &mut self,
        output_id: OutputId,
        window_id: WinitWindowId,
        position: (f64, f64),
    ) {
        let Some(screen) = self.screens.get(output_id) else {
            return;
        };
        let pt = Vec2::new(
            position.0 as f32 / screen.scale_factor,
            position.1 as f32 / screen.scale_factor,
        );
        self.cursor_pos.insert(window_id, pt);
        self.pointer_output = Some(output_id);

        let view = MotionView {
            palette_open: self.palette.is_open(),
            settings_here: self.active_overlay_output() == Some(output_id),
            settings_open: self.settings.is_open(),
            settings_captured: self.settings.has_pointer_capture(),
            orbiting_here: self.alt_orbit_drag.is_some_and(|(o, _)| o == output_id),
            dock_pointer_active: self.dock.is_pointer_active(),
            window_dragging: self.drag.is_active(),
        };
        for stage in route_motion(&view) {
            let consumed = match stage {
                MotionStage::Palette => true,
                MotionStage::SettingsCapture | MotionStage::SettingsHover => {
                    self.settings_motion(output_id, pt)
                }
                MotionStage::Orbit => {
                    self.orbit_motion(output_id, pt);
                    true
                }
                MotionStage::DockDrag => {
                    self.dock_motion(output_id, pt);
                    true
                }
                MotionStage::WindowDrag => {
                    self.window_drag_motion(output_id, pt);
                    true
                }
                MotionStage::Hover => {
                    self.hover_motion(output_id, pt);
                    true
                }
            };
            if consumed {
                return;
            }
        }
    }

    /// Offer a move to the Settings window; `true` when it took it.
    fn settings_motion(&mut self, output_id: OutputId, pt: Vec2) -> bool {
        let Some(viewport) = self.screens.get(output_id).map(|s| s.logical_size) else {
            return false;
        };
        let (consumed, cursor, redraw) = self.settings.handle_mouse_move(pt, viewport);
        if !consumed {
            return false;
        }
        self.leave_hover();
        self.set_output_cursor(output_id, cursor);
        if redraw {
            self.screens.mark_redraw_all();
        }
        true
    }

    fn orbit_motion(&mut self, output_id: OutputId, pt: Vec2) {
        let Some((_, prev_pt)) = self.alt_orbit_drag else {
            return;
        };
        let delta = pt - prev_pt;
        self.alt_orbit_drag = Some((output_id, pt));
        let entering_perspective = self.wm.projection != CameraProjection::Perspective;
        self.user_orbited_3d.insert(output_id);
        if let Some(scr) = self.screens.get_mut(output_id) {
            if entering_perspective && scr.camera.projection == CameraProjection::Ortho {
                let vis_h = scr.logical_size.1 / scr.camera.zoom.max(0.08);
                let d = perspective_ortho_equivalent_distance(vis_h, scr.target_camera.fov_y);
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
    }

    fn dock_motion(&mut self, output_id: OutputId, pt: Vec2) {
        let Some(viewport) = self.screens.get(output_id).map(|s| s.logical_size) else {
            return;
        };
        let ev = self.dock.on_mouse_move(output_id, pt, viewport);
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
    }

    fn window_drag_motion(&mut self, output_id: OutputId, pt: Vec2) {
        let Some((viewport, camera)) = self
            .screens
            .get(output_id)
            .map(|s| (s.logical_size, s.camera))
        else {
            return;
        };
        let ev = self
            .drag
            .on_mouse_move(output_id, pt, viewport, &camera, &self.wm);
        for action in ev.actions {
            self.dispatch_wm_action(action);
        }
        self.drain_wm_effects();
        self.set_output_cursor(output_id, ev.cursor.to_winit_cursor());
        self.screens.mark_redraw_all();
    }

    /// Hover over popups, windows, title bars, the dock and the canvas: pointer focus and the
    /// cursor. Borrows last frame's HUD regions instead of cloning their draw lists.
    fn hover_motion(&mut self, output_id: OutputId, pt: Vec2) {
        let Some((viewport, camera)) = self
            .screens
            .get(output_id)
            .map(|s| (s.logical_size, s.camera))
        else {
            return;
        };
        let titlebar_height = self.theme.titlebar_height;
        let popups = self.active_popup_hit_regions(output_id);
        let hud: &[HudHitRegion] = self
            .hud_hit_regions
            .get(&output_id)
            .map_or(&[], Vec::as_slice);
        let over_popup =
            hit_popup_region(pt, viewport, &camera, &self.wm, &popups, titlebar_height).is_some();
        let drag_cursor = if over_popup {
            DragCursorHint::Default
        } else {
            self.drag.hover_cursor(
                output_id,
                pt,
                viewport,
                &camera,
                &self.wm,
                hud,
                &self.window_titlebars,
                titlebar_height,
            )
        };
        let res = self.pointer_router.route_motion_with_popups(
            output_id,
            pt,
            viewport,
            &camera,
            &self.wm,
            hud,
            &popups,
            titlebar_height,
        );
        let dock = dock_region(&self.output_huds, &self.hud_hit_regions, output_id);
        let dock_cursor = dock
            .filter(|r| !over_popup && res.owner == Some(HoverOwner::HudLayer(r.layer_id)))
            .and_then(|r| self.dock.hover_cursor(Some(r.rect), Some(&r.draw_list), pt));
        let icon = if let Some(icon) = dock_cursor {
            icon
        } else if drag_cursor != DragCursorHint::Default {
            drag_cursor.to_winit_cursor()
        } else if let Some(HoverOwner::WindowSurface(_, sid)) = res.owner {
            match self.providers.get(&sid) {
                Some(HostProvider::Wayland(w)) => self
                    .wayland_cursors
                    .get(&w.client_id())
                    .copied()
                    .unwrap_or(CursorIcon::Default),
                _ => CursorIcon::Default,
            }
        } else {
            CursorIcon::Default
        };
        self.set_output_cursor(output_id, icon);
        if !res.surface_events.is_empty() {
            self.route_surface_events(res.surface_events);
            self.screens.mark_redraw(output_id);
        }
    }

    fn on_mouse_button(
        &mut self,
        event_loop: &ActiveEventLoop,
        output_id: OutputId,
        window_id: WinitWindowId,
        pressed: bool,
        btn: MouseButton,
    ) {
        self.pointer_output = Some(output_id);
        let left = btn == MouseButton::Left;
        if left {
            self.left_mouse_down = pressed;
        }
        if pressed {
            self.dismiss_transient_notice_on_user_action();
        }
        let pt = self
            .cursor_pos
            .get(&window_id)
            .copied()
            .unwrap_or(Vec2::ZERO);
        let view = ButtonView {
            pressed,
            left,
            alt: self.modifiers.alt_key(),
            palette_open: self.palette.is_open(),
            settings_here: self.settings.is_open()
                && self.active_overlay_output() == Some(output_id),
            overlay_captured: self.template_pointer_captured || self.perf_hud_pointer_captured,
            dock_pointer_active: self.dock.is_pointer_active(),
            over_template: self.template_hit(output_id, pt).is_some(),
            over_perf_hud: self.perf_hud_hit(output_id, pt).is_some(),
            orbiting: self.alt_orbit_drag.is_some(),
            window_dragging: self.drag.is_active(),
            over_popup: self.over_popup(output_id, pt),
            has_screen: self.screens.get(output_id).is_some(),
        };
        for stage in route_button(&view) {
            if self.apply_button_stage(event_loop, output_id, pt, pressed, btn, stage) {
                return;
            }
        }
    }

    /// Whether a Wayland popup is under `pt` on `output_id`.
    fn over_popup(&self, output_id: OutputId, pt: Vec2) -> bool {
        let Some(screen) = self.screens.get(output_id) else {
            return false;
        };
        let popups = self.active_popup_hit_regions(output_id);
        hit_popup_region(
            pt,
            screen.logical_size,
            &screen.camera,
            &self.wm,
            &popups,
            self.theme.titlebar_height,
        )
        .is_some()
    }

    /// The PerfHud under `pt`: `Some(true)` over its close button, `Some(false)` over the card.
    fn perf_hud_hit(&self, output_id: OutputId, pt: Vec2) -> Option<bool> {
        if !self.debug_overlay.perf_hud {
            return None;
        }
        let perf_dl = self.perf_hud_draws.get(&output_id)?;
        let close = perf_dl.hit_test(pt.x, pt.y) == Some("close_perf_hud");
        let in_card = perf_dl.rects.first().is_some_and(|r| {
            pt.x >= r.rect[0]
                && pt.x <= r.rect[0] + r.rect[2]
                && pt.y >= r.rect[1]
                && pt.y <= r.rect[1] + r.rect[3]
        });
        (close || in_card).then_some(close)
    }

    /// Offer a button event to one receiver; `true` when it took it.
    fn apply_button_stage(
        &mut self,
        event_loop: &ActiveEventLoop,
        output_id: OutputId,
        pt: Vec2,
        pressed: bool,
        btn: MouseButton,
        stage: ButtonStage,
    ) -> bool {
        let left_press = pressed && btn == MouseButton::Left;
        match stage {
            ButtonStage::Palette => {
                self.palette_button(event_loop, output_id, pt, left_press, pressed);
                true
            }
            ButtonStage::SettingsRelease => {
                let consumed = self.settings.handle_mouse_release(btn);
                if consumed {
                    self.set_output_cursor(output_id, CursorIcon::Default);
                }
                consumed
            }
            ButtonStage::OverlayCaptureRelease => {
                self.template_pointer_captured = false;
                self.perf_hud_pointer_captured = false;
                true
            }
            ButtonStage::DockRelease => {
                let ev = self.dock.on_mouse_release(btn);
                if ev.consumed {
                    if let Some(icon) = ev.cursor {
                        self.set_output_cursor(output_id, icon);
                    }
                    if ev.redraw {
                        self.screens.mark_redraw_all();
                    }
                }
                ev.consumed
            }
            ButtonStage::SettingsPress => self.settings_press(output_id, pt, btn),
            ButtonStage::Template => {
                if let Some((tpl_id, hit_id)) = self.template_hit(output_id, pt) {
                    if left_press {
                        self.press_template(&tpl_id, &hit_id);
                    }
                }
                true
            }
            ButtonStage::PerfHud => {
                if left_press {
                    if self.perf_hud_hit(output_id, pt) == Some(true) {
                        let mut next = self.debug_overlay;
                        next.perf_hud = false;
                        self.set_debug_overlay(next);
                    }
                    // Latched after closing the HUD too, until the matching release, so an
                    // orphan button-up never leaks to a window underneath.
                    self.perf_hud_pointer_captured = true;
                }
                true
            }
            ButtonStage::DockPress => self.dock_press(event_loop, output_id, pt, btn),
            ButtonStage::OrbitStart => {
                self.alt_orbit_drag = Some((output_id, pt));
                true
            }
            ButtonStage::OrbitEnd => {
                self.alt_orbit_drag = None;
                true
            }
            ButtonStage::DragPress => self.drag_press(output_id, pt, btn),
            ButtonStage::DragRelease => self.drag_release(output_id, pt, btn),
            ButtonStage::Router => {
                self.router_button(output_id, pt, pressed, btn);
                true
            }
        }
    }

    /// The palette is modal: a press dismisses grabbing popups, and a left press clicks the
    /// palette card (or, outside it, closes the palette).
    fn palette_button(
        &mut self,
        event_loop: &ActiveEventLoop,
        output_id: OutputId,
        pt: Vec2,
        left_press: bool,
        pressed: bool,
    ) {
        if pressed {
            self.dismiss_grabbing_popups_except(None);
        }
        if !left_press {
            return;
        }
        let palette_layer = self.palette_layer;
        let hit = self.hud_hit_regions.get(&output_id).and_then(|regions| {
            regions
                .iter()
                .find(|r| r.layer_id == palette_layer)
                .map(|r| {
                    (
                        r.rect.contains(pt),
                        r.draw_list
                            .hit_test(pt.x - r.rect.x, pt.y - r.rect.y)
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

    /// Offer a press to the Settings window; `true` when it took it. An outcome it reports
    /// without taking the press still applies.
    fn settings_press(&mut self, output_id: OutputId, pt: Vec2, btn: MouseButton) -> bool {
        let Some(viewport) = self.screens.get(output_id).map(|s| s.logical_size) else {
            return false;
        };
        let mods = self.modifiers.modifiers();
        let (consumed, outcome) = self.settings.handle_mouse_press(
            pt,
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
            self.leave_hover();
            if self.settings.is_dragging() {
                self.set_output_cursor(output_id, CursorIcon::Grabbing);
            }
            self.apply_settings_outcome(outcome);
            return true;
        }
        if outcome != SettingsOutcome::Ignored {
            self.apply_settings_outcome(outcome);
        }
        false
    }

    /// Offer a press to the dock; `true` when it took it.
    fn dock_press(
        &mut self,
        event_loop: &ActiveEventLoop,
        output_id: OutputId,
        pt: Vec2,
        btn: MouseButton,
    ) -> bool {
        let dock_viewport = self
            .screens
            .get(output_id)
            .map_or((1600.0, 1000.0), |s| s.logical_size);
        let dock = dock_region(&self.output_huds, &self.hud_hit_regions, output_id);
        let ev = self.dock.on_mouse_press(
            output_id,
            pt,
            dock_viewport,
            dock.map(|r| r.rect),
            dock.map(|r| &r.draw_list),
            btn,
        );
        if !ev.consumed {
            return false;
        }
        self.dismiss_grabbing_popups_except(None);
        self.leave_hover();
        self.apply_dock_actions(event_loop, output_id, ev.actions, ev.config_mutated);
        if let Some(icon) = ev.cursor {
            self.set_output_cursor(output_id, icon);
        }
        self.drain_wm_effects();
        self.screens.mark_redraw_all();
        true
    }

    /// Offer a press to window move/resize; `true` when it started one.
    fn drag_press(&mut self, output_id: OutputId, pt: Vec2, btn: MouseButton) -> bool {
        let Some((viewport, camera)) = self
            .screens
            .get(output_id)
            .map(|s| (s.logical_size, s.camera))
        else {
            return false;
        };
        let mods = self.modifiers.modifiers();
        let hud: &[HudHitRegion] = self
            .hud_hit_regions
            .get(&output_id)
            .map_or(&[], Vec::as_slice);
        let ev = self.drag.on_mouse_press(
            output_id,
            pt,
            viewport,
            &camera,
            &self.wm,
            hud,
            &self.window_titlebars,
            self.theme.titlebar_height,
            btn,
            mods,
            self.keybinds.wm_mod(),
        );
        if !ev.consumed {
            return false;
        }
        self.dismiss_grabbing_popups_except(None);
        self.leave_hover();
        for action in ev.actions {
            self.dispatch_wm_action(action);
        }
        self.drain_wm_effects();
        self.set_output_cursor(output_id, ev.cursor.to_winit_cursor());
        self.screens.mark_redraw_all();
        true
    }

    /// Offer a release to the window move/resize under way; `true` when it ended it.
    fn drag_release(&mut self, output_id: OutputId, pt: Vec2, btn: MouseButton) -> bool {
        let Some((viewport, camera)) = self
            .screens
            .get(output_id)
            .map(|s| (s.logical_size, s.camera))
        else {
            return false;
        };
        let ev = self
            .drag
            .on_mouse_release(output_id, pt, viewport, &camera, &self.wm, btn);
        if !ev.consumed {
            return false;
        }
        for action in ev.actions {
            self.dispatch_wm_action(action);
        }
        self.drain_wm_effects();
        self.set_output_cursor(output_id, ev.cursor.to_winit_cursor());
        self.screens.mark_redraw_all();
        true
    }

    /// Popups, windows, title bars and the canvas: focus, WM actions and surface input.
    fn router_button(&mut self, output_id: OutputId, pt: Vec2, pressed: bool, btn: MouseButton) {
        let Some((viewport, camera)) = self
            .screens
            .get(output_id)
            .map(|s| (s.logical_size, s.camera))
        else {
            return;
        };
        let popups = self.active_popup_hit_regions(output_id);
        let hud: &[HudHitRegion] = self
            .hud_hit_regions
            .get(&output_id)
            .map_or(&[], Vec::as_slice);
        let res = self.pointer_router.route_button_with_popups(
            output_id,
            pt,
            viewport,
            &camera,
            &self.wm,
            hud,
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

    fn on_wheel(&mut self, output_id: OutputId, window_id: WinitWindowId, dx: f32, dy: f32) {
        let pt = self
            .cursor_pos
            .get(&window_id)
            .copied()
            .unwrap_or(Vec2::ZERO);
        let view = WheelView {
            palette_open: self.palette.is_open(),
            settings_here: self.settings.is_open()
                && self.active_overlay_output() == Some(output_id),
            alt: self.modifiers.alt_key(),
            has_screen: self.screens.get(output_id).is_some(),
        };
        for stage in route_wheel(&view) {
            let consumed = match stage {
                WheelStage::Settings => self.settings_wheel(output_id, pt, dy),
                WheelStage::Dock => self.dock_wheel(output_id, pt, dy),
                WheelStage::AltZoom => {
                    self.alt_zoom(output_id, dy);
                    true
                }
                WheelStage::Router => {
                    self.router_wheel(output_id, pt, dx, dy);
                    true
                }
            };
            if consumed {
                return;
            }
        }
    }

    fn settings_wheel(&mut self, output_id: OutputId, pt: Vec2, dy: f32) -> bool {
        let Some(viewport) = self.screens.get(output_id).map(|s| s.logical_size) else {
            return false;
        };
        let (consumed, redraw) =
            self.settings
                .handle_scroll(pt, viewport, dy, &self.live_config, &self.keybinds);
        if consumed && redraw {
            self.screens.mark_redraw(output_id);
        }
        consumed
    }

    fn dock_wheel(&mut self, output_id: OutputId, pt: Vec2, dy: f32) -> bool {
        let dock = dock_region(&self.output_huds, &self.hud_hit_regions, output_id);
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
        let consumed = self.dock.on_mouse_wheel_in_dock(
            pt,
            dock.map(|r| r.rect),
            dock.map(|r| &r.draw_list),
            dy,
            total_surfaces,
            max_visible,
            total_hidden,
            max_hidden_visible,
        );
        if consumed {
            self.screens.mark_redraw(output_id);
        }
        consumed
    }

    /// Alt+wheel zooms the perspective camera's distance (and leaves a fit-all overview).
    fn alt_zoom(&mut self, output_id: OutputId, dy: f32) {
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
    }

    fn router_wheel(&mut self, output_id: OutputId, pt: Vec2, dx: f32, dy: f32) {
        let Some((viewport, camera)) = self
            .screens
            .get(output_id)
            .map(|s| (s.logical_size, s.camera))
        else {
            return;
        };
        let popups = self.active_popup_hit_regions(output_id);
        let hud: &[HudHitRegion] = self
            .hud_hit_regions
            .get(&output_id)
            .map_or(&[], Vec::as_slice);
        if let Some(ev) = self.pointer_router.route_scroll_with_popups(
            output_id,
            pt,
            viewport,
            &camera,
            &self.wm,
            hud,
            &popups,
            self.theme.titlebar_height,
            dx,
            dy,
        ) {
            self.route_surface_events(vec![ev]);
            self.screens.mark_redraw(output_id);
        }
    }
}
