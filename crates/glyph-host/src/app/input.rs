//! Keyboard, pointer, wheel and focus. `handle_window_event` hands each winit event to one
//! method; `route.rs` decides who gets a key or pointer event and the methods here apply it.
//! Host key commands and routing input to surfaces live here too.

mod pointer;
mod route;

use std::path::PathBuf;
use std::time::Instant;

use glyph_port::{CompositorMessage, SurfaceInput};
use glyph_wm::{NavigationMode, OutputId, SplitPlacement, SurfaceId, WindowId, WmAction};
use winit::dpi::PhysicalSize;
use winit::event::{ElementState, Ime, KeyEvent, MouseScrollDelta, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::PhysicalKey;
use winit::window::{CursorIcon, WindowId as WinitWindowId};

use self::route::{route_key, KeyRoute, KeyView};
use super::StageApp;
use crate::input::{key_event_to_surface_input, mouse_button_from_winit, HostKeyCommand};
use crate::kill_arm::ArmedBy;
use crate::metrics::NOTICE_ACTION_WARN_COLOR;
use crate::providers::repo_scene::resolve_default_repo_dir;
use crate::providers::HostProvider;

impl StageApp {
    pub(super) fn set_output_cursor(&mut self, output_id: OutputId, icon: CursorIcon) {
        let Some(out) = self.outputs.get_mut(&output_id) else {
            return;
        };
        if out.cursor == Some(icon) {
            return;
        }
        if let Some(screen) = self.screens.get(output_id) {
            screen.window.set_cursor(icon);
            out.cursor = Some(icon);
        }
    }

    /// Dispatch a `WmAction`, intercepting user close requests on live Wayland windows so
    /// clients that refuse close (e.g. a "Save changes?" prompt) remain visible and interactive
    /// until the client actually closes its toplevel.
    pub(super) fn dispatch_wm_action(&mut self, action: WmAction) {
        if self.request_graceful_close(&action).is_some() {
            return;
        }
        self.wm.dispatch(action);
        self.mark_state_dirty();
    }

    /// A user close of a live Wayland window asks the client to close instead of dropping the
    /// window, so a client can still show its "Save changes?" prompt. The window asked, if any.
    pub(super) fn request_graceful_close(&mut self, action: &WmAction) -> Option<WindowId> {
        let win_id = match action {
            WmAction::CloseFocused => self.wm.seat.keyboard_focus,
            WmAction::CloseWindow(w) => Some(*w),
            _ => None,
        }?;
        let sid = self.wm.windows.get(&win_id).map(|w| w.surface)?;
        let Some(HostProvider::Wayland(w)) = self.providers.get_mut(&sid) else {
            return None;
        };
        if w.is_closed() {
            return None;
        }
        w.request_graceful_close();
        self.flush_provider_outboxes();
        Some(win_id)
    }

    /// Focuses window `win_id`, raising it when it floats.
    pub(super) fn focus_and_raise(&mut self, win_id: WindowId) {
        self.dispatch_wm_action(WmAction::FocusWindow(win_id));
        if self.wm.is_floating_window(win_id) {
            self.dispatch_wm_action(WmAction::RaiseFloating(win_id));
        }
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
                if let Some(out) = self.outputs.get_mut(&output_id) {
                    out.user_orbited_3d = false;
                }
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
            HostKeyCommand::StopGroup(key) => {
                let _ = self.trigger_stop_group(&key, ArmedBy::Ui);
            }
            HostKeyCommand::TogglePerfHud => {
                let mut next = self.debug_overlay;
                next.toggle_perf_hud();
                self.set_debug_overlay(next);
            }
            HostKeyCommand::ToggleDock => {
                self.dock.toggle_collapsed();
                self.commit_dock_config();
            }
            HostKeyCommand::ToggleMinimap => {
                self.dock.toggle_minimap();
                self.commit_dock_config();
            }
            HostKeyCommand::ToggleNavigationMode => self.toggle_navigation_mode(),
            HostKeyCommand::ToggleSettings => self.toggle_settings(output_id),
            HostKeyCommand::ToggleGuide => self.toggle_guide(output_id),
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
                let (_, dock_committed) = self.dock.clear_interaction();
                if dock_committed {
                    self.commit_dock_config();
                }
                self.set_output_cursor(output_id, CursorIcon::Default);
            }
            if self.palette.is_open() {
                self.palette.close();
            }
            self.guide.on_blur();
            self.viewer.on_blur();
            self.clear_hovered_terminal_link();
        }
        self.settings.toggle();
    }

    /// Opening the User Guide ends a kill arm, drags, palette, and active Settings recording first.
    fn toggle_guide(&mut self, output_id: OutputId) {
        if !self.guide.is_open() {
            let _ = self.kill_arm.cancel();
            if self.drag.is_active() {
                self.drag.cancel();
                self.set_output_cursor(output_id, CursorIcon::Default);
            }
            if self.dock.is_dragging() {
                let (_, dock_committed) = self.dock.clear_interaction();
                if dock_committed {
                    self.commit_dock_config();
                }
                self.set_output_cursor(output_id, CursorIcon::Default);
            }
            if self.palette.is_open() {
                self.palette.close();
            }
            let _ = self.settings.yield_to_overlay();
            self.viewer.on_blur();
            self.clear_hovered_terminal_link();
        }
        self.guide.toggle();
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
            WindowEvent::Resized(new_size) => self.on_output_resized(window_id, new_size, None),
            WindowEvent::ScaleFactorChanged {
                scale_factor,
                mut inner_size_writer,
            } => {
                // Keep the physical size: the logical size changes with the scale.
                if let Some(screen) = self.screens.get_by_window(window_id) {
                    let size = screen.window.inner_size();
                    let _ = inner_size_writer.request_inner_size(size);
                    self.on_output_resized(window_id, size, Some(scale_factor));
                }
            }
            WindowEvent::ModifiersChanged(new_mods) => {
                self.modifiers.on_modifiers_changed(new_mods.state());
                if self.settings.handle_modifiers(self.modifiers.modifiers()) {
                    self.screens.mark_redraw_all();
                }
                self.refresh_hovered_terminal_link_from_cursor();
            }
            WindowEvent::KeyboardInput { event, .. } => self.on_key(event_loop, output_id, &event),
            WindowEvent::CursorMoved { position, .. } => {
                self.on_cursor_moved(output_id, window_id, (position.x, position.y));
            }
            WindowEvent::CursorLeft { .. } => {
                self.alt_orbit_drag = None;
                self.clear_hovered_terminal_link();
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
            self.forget_output(closed_out);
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
        if self.booted {
            self.refresh_groups();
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
        self.key_press_window.clear();
        self.left_mouse_down = false;
        self.link_click_captured = false;
        self.perf_hud_pointer_captured = false;
        self.template_pointer_captured = false;
        if self.pointer_output == Some(output_id) {
            self.pointer_output = None;
        }
        self.alt_orbit_drag = None;
        self.drag.cancel();
        let (_, dock_committed) = self.dock.clear_interaction();
        if dock_committed {
            self.commit_dock_config();
        }
        if self.kill_arm.cancel() {
            self.screens.mark_redraw_all();
        }
        if self.settings.on_blur() {
            self.screens.mark_redraw_all();
        }
        if self.guide.on_blur() {
            self.screens.mark_redraw_all();
        }
        if self.viewer.on_blur() {
            self.screens.mark_redraw_all();
        }
        self.clear_hovered_terminal_link();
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
        if self.viewer.is_search_focused() {
            let outcome = self.viewer.handle_text(&text);
            self.apply_viewer_outcome(outcome);
            return;
        }
        if self.guide.is_search_focused() {
            let outcome = self.guide.handle_text(&text);
            self.apply_guide_outcome(outcome);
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

    /// A resize or scale change: the swapchain, the WM, the dock layers, every provider and the
    /// nested Wayland clients learn the output's new size and scale.
    fn on_output_resized(
        &mut self,
        window_id: WinitWindowId,
        size: PhysicalSize<u32>,
        scale_factor: Option<f64>,
    ) {
        let Some(gpu) = self.gpu.as_ref() else {
            return;
        };
        let Some((out_id, logical_size, scale)) =
            self.screens.resize(gpu, window_id, size, scale_factor)
        else {
            return;
        };
        let (width, height) = wayland_output_size(logical_size);
        // `scale: 0` leaves the scale to `set_output_scale` below.
        self.wayland
            .send(glyph_wayland::WaylandCommand::SetOutputSize {
                width,
                height,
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

    fn on_key(&mut self, event_loop: &ActiveEventLoop, output_id: OutputId, event: &KeyEvent) {
        let pressed = event.state == ElementState::Pressed;
        self.modifiers
            .on_key_event(event.physical_key, &event.logical_key, pressed);
        let mods = self.modifiers.modifiers();
        let code = match event.physical_key {
            PhysicalKey::Code(c) => Some(c),
            PhysicalKey::Unidentified(_) => None,
        };
        if code.is_some_and(crate::keybinds::is_modifier_keycode) {
            self.refresh_hovered_terminal_link_from_cursor();
        }
        let viewer_blocked_by_other_search = !self.viewer.is_search_focused()
            && (self.guide.is_search_focused() || self.settings.is_search_focused());
        let guide_blocked_by_settings_search =
            !self.guide.is_search_focused() && self.settings.is_search_focused();
        let view = KeyView {
            pressed,
            repeat: event.repeat,
            code,
            mods,
            swallowed: code.is_some_and(|c| self.swallowed_keys.contains(&c)),
            palette_open: self.palette.is_open(),
            viewer_open: self.viewer.is_open(),
            viewer_key: !viewer_blocked_by_other_search
                && self
                    .viewer
                    .handles_key(code, &event.logical_key, event.text.as_deref(), mods),
            guide_open: self.guide.is_open(),
            guide_key: !guide_blocked_by_settings_search
                && self
                    .guide
                    .handles_key(code, &event.logical_key, event.text.as_deref(), mods),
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
            focus_moved_since_press: code
                .and_then(|c| self.key_press_window.get(&c))
                .is_some_and(|w| self.wm.seat.keyboard_focus != Some(*w)),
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
            KeyRoute::ViewerEscape | KeyRoute::Viewer => {
                if pressed {
                    self.viewer_key(output_id, event);
                }
            }
            KeyRoute::GuideEscape | KeyRoute::Guide => {
                if pressed {
                    self.guide_key(output_id, event);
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
            KeyRoute::IgnoreCommandRepeat
            | KeyRoute::IgnoreMovedRepeat
            | KeyRoute::IgnoreSwallowedRepeat => {}
            KeyRoute::Palette => {
                if pressed {
                    let input = key_event_to_surface_input(event, mods);
                    let outcome = self.palette.handle_key(&input);
                    self.apply_palette_outcome(event_loop, output_id, outcome);
                }
            }
            KeyRoute::Focused => {
                // Remember which window got each press so its repeats never follow focus.
                match (code, pressed, event.repeat) {
                    (Some(c), true, false) => match self.wm.seat.keyboard_focus {
                        Some(w) => {
                            self.key_press_window.insert(c, w);
                        }
                        None => {
                            self.key_press_window.remove(&c);
                        }
                    },
                    (Some(c), false, _) => {
                        self.key_press_window.remove(&c);
                    }
                    _ => {}
                }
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

    /// Hand a key press to the floating File Viewer modal.
    fn viewer_key(&mut self, output_id: OutputId, event: &KeyEvent) {
        let code = match event.physical_key {
            PhysicalKey::Code(c) => Some(c),
            PhysicalKey::Unidentified(_) => None,
        };
        let viewport = self
            .screens
            .get(output_id)
            .map_or((1600.0, 1000.0), |s| s.logical_size);
        let outcome = self.viewer.handle_key_event(
            code,
            &event.logical_key,
            event.text.as_deref(),
            self.modifiers.modifiers(),
            viewport,
            &self.live_config.theme,
        );
        self.apply_viewer_outcome(outcome);
    }

    /// Hand a key press to the floating Guide window.
    fn guide_key(&mut self, output_id: OutputId, event: &KeyEvent) {
        let code = match event.physical_key {
            PhysicalKey::Code(c) => Some(c),
            PhysicalKey::Unidentified(_) => None,
        };
        let viewport = self
            .screens
            .get(output_id)
            .map_or((1600.0, 1000.0), |s| s.logical_size);
        let outcome = self.guide.handle_key_event(
            code,
            &event.logical_key,
            event.text.as_deref(),
            self.modifiers.modifiers(),
            viewport,
            &self.live_config.theme,
        );
        self.apply_guide_outcome(outcome);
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
    pub(super) fn leave_hover(&mut self) {
        self.clear_hovered_terminal_link();
        if let Some(leave) = self.pointer_router.clear_hover() {
            self.route_surface_events(vec![leave]);
        }
    }
}

/// The output size nested Wayland clients see for an output of `logical_size`: whole logical
/// pixels, at least 1x1.
fn wayland_output_size(logical_size: (f32, f32)) -> (u32, u32) {
    (
        logical_size.0.round().max(1.0) as u32,
        logical_size.1.round().max(1.0) as u32,
    )
}

#[cfg(test)]
mod tests {
    use super::wayland_output_size;
    use crate::screens::physical_to_logical;

    #[test]
    fn a_scale_change_alone_changes_the_size_wayland_clients_see() {
        let physical = (2560, 1600);
        assert_eq!(
            wayland_output_size(physical_to_logical(physical, 1.0)),
            (2560, 1600)
        );
        assert_eq!(
            wayland_output_size(physical_to_logical(physical, 2.0)),
            (1280, 800)
        );
        assert_eq!(
            wayland_output_size(physical_to_logical(physical, 1.5)),
            (1707, 1067)
        );
        assert_eq!(wayland_output_size((0.2, 0.0)), (1, 1));
    }
}
