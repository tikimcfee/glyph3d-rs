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

use self::route::{route_key, KeyRoute, KeyView, UiTextChord};
use super::{PasteTarget, StageApp};
use crate::clipboard::ClipboardTarget;
use crate::input::{key_event_to_surface_input, mouse_button_from_winit, HostKeyCommand};
use crate::kill_arm::ArmedBy;
use crate::metrics::NOTICE_ACTION_WARN_COLOR;
use crate::palette::PaletteOutcome;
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
            HostKeyCommand::OpenSpawnModal { mode, host } => {
                self.open_spawn_modal(mode.unwrap_or(glyph_ui::SpawnMode::Agent), host.as_deref());
            }
            HostKeyCommand::SpawnInGroup(key) => {
                let _ = self.spawn_in_group(&key);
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
            HostKeyCommand::Copy => self.handle_host_copy(),
            HostKeyCommand::Paste => self.handle_host_paste(),
            HostKeyCommand::RenameTerminal => self.rename_focused_terminal(output_id),
        }
        self.sync_macos_option_as_alt();
        self.drain_wm_effects();
        self.screens.mark_redraw_all();
    }

    /// Write text copied from Stage (terminal selection, UI text field, or OSC 52 `"c"`) to the
    /// host OS clipboard and publish it to nested Wayland clients.
    pub(super) fn write_stage_clipboard(&mut self, text: String) {
        if text.is_empty() {
            return;
        }
        if let Some(cb) = self.clipboard.as_mut() {
            cb.write_from_stage(text.clone());
        }
        self.wayland
            .send(glyph_wayland::WaylandCommand::SetSelection { text });
    }

    /// Queue a non-blocking OS clipboard / Linux `PRIMARY` read whose completion is routed to
    /// `target` inside [`Self::drain_clipboard_reads`].
    pub(super) fn queue_clipboard_paste(
        &mut self,
        target: PasteTarget,
        clipboard_target: ClipboardTarget,
    ) {
        let Some(cb) = self.clipboard.as_mut() else {
            return;
        };
        if self.pending_paste_reqs.len() >= 32 {
            self.pending_paste_reqs.clear();
        }
        let req_id = self.next_clipboard_req_id;
        self.next_clipboard_req_id = self.next_clipboard_req_id.wrapping_add(1).max(1);
        self.pending_paste_reqs.insert(req_id, target);
        if clipboard_target == ClipboardTarget::Clipboard {
            cb.request_read(req_id);
        } else {
            cb.request_read_target(req_id, clipboard_target);
        }
    }

    /// Drain completed non-blocking clipboard reads and deliver them to the target UI input or
    /// terminal surface. Returns `true` when any UI or surface state changed.
    pub(super) fn drain_clipboard_reads(&mut self) -> bool {
        let Some(cb) = self.clipboard.as_mut() else {
            return false;
        };
        let results = cb.drain_read_results();
        if results.is_empty() {
            return false;
        }
        let mut changed = false;
        for res in results {
            let Some(target) = self.pending_paste_reqs.remove(&res.req_id) else {
                continue;
            };
            let Some(text) = res.text else {
                continue;
            };
            if text.is_empty() {
                continue;
            }
            match target {
                PasteTarget::Palette => {
                    if self.palette.is_open() {
                        let clean = sanitize_single_line_paste(&text);
                        if !clean.is_empty()
                            && self.palette.handle_text(&clean) == PaletteOutcome::Updated
                        {
                            changed = true;
                        }
                    }
                }
                PasteTarget::SpawnModal => {
                    if self.spawn_modal.is_open() {
                        let clean = sanitize_single_line_paste(&text);
                        if !clean.is_empty() {
                            let outcome = self.spawn_modal.insert_text(&clean);
                            self.apply_spawn_modal_outcome(outcome);
                            changed = true;
                        }
                    }
                }
                PasteTarget::ViewerSearch => {
                    if self.viewer.is_open() && self.viewer.is_search_focused() {
                        let clean = sanitize_single_line_paste(&text);
                        if !clean.is_empty() {
                            let outcome = self.viewer.handle_text(&clean);
                            self.apply_viewer_outcome(outcome);
                            changed = true;
                        }
                    }
                }
                PasteTarget::GuideSearch => {
                    if self.guide.is_open() && self.guide.is_search_focused() {
                        let clean = sanitize_single_line_paste(&text);
                        if !clean.is_empty() {
                            let outcome = self.guide.handle_text(&clean);
                            self.apply_guide_outcome(outcome);
                            changed = true;
                        }
                    }
                }
                PasteTarget::SettingsText => {
                    if self.settings.is_open()
                        && !self.settings.is_recording()
                        && (self.settings.is_editing_text() || self.settings.is_search_focused())
                    {
                        let clean = sanitize_single_line_paste(&text);
                        if !clean.is_empty() {
                            let outcome = self.settings.handle_text(&clean);
                            self.apply_settings_outcome(outcome);
                            changed = true;
                        }
                    }
                }
                PasteTarget::Surface(surface) => {
                    if self.providers.contains_key(&surface) {
                        self.route_surface_events(vec![(surface, SurfaceInput::Paste(text))]);
                        changed = true;
                    }
                }
            }
        }
        if changed {
            self.screens.mark_redraw_all();
        }
        changed
    }

    /// Copy the focused terminal's active selection to the clipboard and automatically clear the
    /// selection highlight.
    pub(super) fn handle_host_copy(&mut self) {
        let Some(win_id) = self.wm.seat.keyboard_focus else {
            return;
        };
        let Some(surface) = self.wm.windows.get(&win_id).map(|w| w.surface) else {
            return;
        };
        let copied = match self.providers.get_mut(&surface) {
            Some(HostProvider::Terminal(term)) => term.copy_and_clear_selection(),
            _ => None,
        };
        if let Some(text) = copied {
            self.write_stage_clipboard(text);
            self.screens.mark_redraw_all();
        }
    }

    /// Queue an asynchronous OS clipboard paste into the focused terminal surface.
    pub(super) fn handle_host_paste(&mut self) {
        let Some(win_id) = self.wm.seat.keyboard_focus else {
            return;
        };
        let Some(surface) = self.wm.windows.get(&win_id).map(|w| w.surface) else {
            return;
        };
        if matches!(
            self.providers.get(&surface),
            Some(HostProvider::Terminal(_))
        ) {
            self.queue_clipboard_paste(PasteTarget::Surface(surface), ClipboardTarget::Clipboard);
        }
    }

    /// Apply a clipboard or line-editing chord to whichever Stage UI text input is focused.
    fn handle_ui_text_chord(&mut self, chord: UiTextChord) {
        let Some(target) = self.active_ui_text_target() else {
            return;
        };
        let read_target_text = |app: &Self| -> String {
            match target {
                PasteTarget::Palette => app.palette.query_text().to_owned(),
                PasteTarget::SpawnModal => app.spawn_modal.active_text().to_owned(),
                PasteTarget::ViewerSearch => app.viewer.search_query().to_owned(),
                PasteTarget::GuideSearch => app.guide.search_query().to_owned(),
                PasteTarget::SettingsText => app.settings.active_text().unwrap_or("").to_owned(),
                PasteTarget::Surface(_) => String::new(),
            }
        };
        let clear_target = |app: &mut Self| match target {
            PasteTarget::Palette => {
                if app.palette.clear_query() == PaletteOutcome::Updated {
                    app.screens.mark_redraw_all();
                }
            }
            PasteTarget::SpawnModal => {
                let outcome = app.spawn_modal.clear_active_field();
                app.apply_spawn_modal_outcome(outcome);
            }
            PasteTarget::ViewerSearch => {
                let outcome = app.viewer.clear_search_query();
                app.apply_viewer_outcome(outcome);
            }
            PasteTarget::GuideSearch => {
                let outcome = app.guide.clear_search_query();
                app.apply_guide_outcome(outcome);
            }
            PasteTarget::SettingsText => {
                let outcome = app.settings.clear_active_text();
                app.apply_settings_outcome(outcome);
            }
            PasteTarget::Surface(_) => {}
        };
        match chord {
            UiTextChord::Copy => {
                let text = read_target_text(self);
                if !text.is_empty() {
                    self.write_stage_clipboard(text);
                }
            }
            UiTextChord::Cut => {
                let text = read_target_text(self);
                if !text.is_empty() {
                    self.write_stage_clipboard(text);
                }
                clear_target(self);
            }
            UiTextChord::ClearLine => {
                clear_target(self);
            }
            UiTextChord::Paste => {
                self.queue_clipboard_paste(target, ClipboardTarget::Clipboard);
            }
            UiTextChord::SelectAll => {}
        }
    }

    /// Drain selection redraw flags, `copy_on_select`, middle-click `PRIMARY` paste requests, and
    /// `OSC 52` clipboard writes from all live/waiting terminal providers.
    ///
    /// Security isolation: `OSC 52` clipboard writes are drained from every terminal (so stale
    /// writes never accumulate and fire later upon focus), but only writes from the currently
    /// keyboard-focused terminal are forwarded to the host / nested Wayland clipboard.
    pub(super) fn drain_terminal_side_effects(&mut self) -> bool {
        let mut changed = false;
        let mut copy_on_select_texts = Vec::new();
        let mut middle_paste_surfaces = Vec::new();
        let mut osc52_writes = Vec::new();
        let focused_surface = self
            .wm
            .seat
            .keyboard_focus
            .and_then(|win_id| self.wm.windows.get(&win_id))
            .map(|w| w.surface);
        for (&sid, provider) in &mut self.providers {
            if let HostProvider::Terminal(term) = provider {
                if term.take_selection_dirty() {
                    changed = true;
                }
                if let Some(text) = term.take_copy_on_select() {
                    copy_on_select_texts.push(text);
                }
                if term.take_middle_paste_request() {
                    middle_paste_surfaces.push(sid);
                }
                let writes = term.take_clipboard_writes();
                if focused_surface == Some(sid) {
                    osc52_writes.extend(writes);
                }
            }
        }
        for text in copy_on_select_texts {
            #[cfg(target_os = "linux")]
            {
                if let Some(cb) = self.clipboard.as_mut() {
                    cb.set_primary_text(text);
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                self.write_stage_clipboard(text);
            }
        }
        #[cfg(target_os = "linux")]
        for sid in middle_paste_surfaces {
            self.queue_clipboard_paste(PasteTarget::Surface(sid), ClipboardTarget::Primary);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = middle_paste_surfaces;

        for write in osc52_writes {
            let sel = write.selection.as_str();
            let targets_clipboard = sel.is_empty() || sel.contains('c') || sel.contains('0');
            let targets_primary = sel.contains('p') || sel.contains('s');
            if targets_clipboard {
                if write.text.is_empty() {
                    if let Some(cb) = self.clipboard.as_mut() {
                        cb.clear_target(ClipboardTarget::Clipboard);
                    }
                    self.wayland
                        .send(glyph_wayland::WaylandCommand::SetSelection {
                            text: String::new(),
                        });
                } else {
                    self.write_stage_clipboard(write.text.clone());
                }
            }
            if targets_primary {
                if let Some(cb) = self.clipboard.as_mut() {
                    if write.text.is_empty() {
                        cb.clear_target(ClipboardTarget::Primary);
                    } else {
                        cb.set_primary_text(write.text);
                    }
                }
            }
        }
        changed
    }

    pub(super) fn split_terminal(&mut self, placement: SplitPlacement) {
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
        if self.drain_terminal_side_effects() {
            self.screens.mark_redraw_all();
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
        self.context_capture = None;
        self.close_context_menu();
        self.perf_hud_pointer_captured = false;
        self.empty_cue_pointer_captured = false;
        self.template_pointer_captured = false;
        self.live_pointer_captured = false;
        self.world_field.clear_input();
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
        self.sync_macos_option_as_alt();
    }

    fn on_ime_commit(&mut self, event_loop: &ActiveEventLoop, output_id: OutputId, text: String) {
        // The context menu is modal: composed text never reaches the window under it.
        if text.is_empty() || self.context_menu.is_open() {
            return;
        }
        if self.palette.is_open() {
            let outcome = self.palette.handle_text(&text);
            self.apply_palette_outcome(event_loop, output_id, outcome);
            return;
        }
        if self.spawn_modal.is_open() {
            let outcome = self.spawn_modal.insert_text(&text);
            self.apply_spawn_modal_outcome(outcome);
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
        let ui_text_focused = self.active_ui_text_target().is_some();
        let focused_is_terminal = self
            .wm
            .seat
            .keyboard_focus
            .and_then(|win_id| self.wm.windows.get(&win_id))
            .and_then(|win| self.providers.get(&win.surface))
            .is_some_and(|p| matches!(p, HostProvider::Terminal(_)));
        let looked_up = code.and_then(|c| self.keybinds.lookup_command(c, mods));
        // Only intercept `Copy`/`Paste` keybinds when a Stage UI text field or a Stage terminal
        // owns focus so nested Wayland GUI apps keep their own `Ctrl+Shift+C/V` shortcuts.
        let keybind = looked_up.filter(|cmd| {
            !matches!(cmd, HostKeyCommand::Copy | HostKeyCommand::Paste)
                || ui_text_focused
                || focused_is_terminal
        });
        let view = KeyView {
            pressed,
            repeat: event.repeat,
            code,
            mods,
            swallowed: code.is_some_and(|c| self.swallowed_keys.contains(&c)),
            palette_open: self.palette.is_open(),
            spawn_modal_open: self.spawn_modal.is_open(),
            rename_open: self.palette.rename_prompt().is_some(),
            context_menu_open: self.context_menu.is_open(),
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
            ui_text_focused,
            kill_armed: self.kill_arm.is_active(Instant::now()),
            dock_dragging: self.dock.is_dragging(),
            window_dragging: self.drag.is_active(),
            keybind,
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
            KeyRoute::ContextMenu => {
                let input = key_event_to_surface_input(event, mods);
                self.context_menu_key(output_id, &input);
            }
            KeyRoute::UiTextEdit(chord) => {
                if pressed {
                    self.handle_ui_text_chord(chord);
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
            KeyRoute::SpawnModal => {
                if pressed {
                    let outcome =
                        self.spawn_modal
                            .handle_key_event(code, event.text.as_deref(), mods);
                    self.apply_spawn_modal_outcome(outcome);
                }
            }
            KeyRoute::Focused => {
                if self.world_field.is_keyboard_focused() {
                    if code == Some(winit::keyboard::KeyCode::Escape) && pressed {
                        self.world_field.set_focused(false);
                        self.screens.mark_redraw_all();
                        self.sync_macos_option_as_alt();
                        return;
                    }
                    if let Some(c) = code {
                        if self.world_field.handle_key(c, pressed) {
                            self.screens.mark_redraw(output_id);
                            self.sync_macos_option_as_alt();
                            return;
                        }
                    }
                }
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
                        if let Some(HostProvider::Terminal(term)) = self.providers.get_mut(&surface)
                        {
                            let opt_mode = self.modifiers.effective_macos_option_as_alt(
                                self.live_config.terminal.macos_option_as_alt,
                            );
                            term.set_active_option_as_alt(opt_mode);
                        }
                        let input = key_event_to_surface_input(event, mods);
                        self.route_surface_events(vec![(surface, input)]);
                        self.screens.mark_redraw(output_id);
                    }
                }
            }
        }
        self.sync_macos_option_as_alt();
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

/// Flatten newlines/tabs and drop other control characters when pasting into a single-line
/// Stage UI text input (palette, Settings, Guide, or File Viewer search).
pub(super) fn sanitize_single_line_paste(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push(' ');
            }
            '\n' | '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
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
    use super::route::UiTextChord;
    use super::{sanitize_single_line_paste, wayland_output_size};
    use crate::app::control::tests::{private_dir, test_app};
    use crate::clipboard::HostClipboard;
    use crate::providers::HostProvider;
    use crate::screens::physical_to_logical;
    use glyph_port::{Modifiers, MouseButton, SurfaceInput};
    use glyph_wm::{SplitPlacement, WmAction};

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

    #[test]
    fn single_line_paste_sanitizes_newlines_and_control_chars() {
        assert_eq!(
            sanitize_single_line_paste("foo\r\nbar\nbaz\tqux\x07!"),
            "foo bar baz qux!"
        );
    }

    #[test]
    fn ui_text_chords_and_terminal_copy_clear_round_trip_through_clipboard() {
        let dir = private_dir("clip-flow");
        let mut app = test_app(&dir.0);
        app.clipboard = Some(HostClipboard::in_memory());
        app.wm.add_output("out-1", (1200.0, 800.0), 1.0);

        // 1. Open palette, type, copy, cut, paste (twice -> never deduplicated!), and clear.
        app.palette.open();
        let _ = app.palette.handle_text("hello");
        app.handle_ui_text_chord(UiTextChord::Copy);
        assert_eq!(
            app.clipboard
                .as_ref()
                .unwrap()
                .get_text_in_memory()
                .as_deref(),
            Some("hello")
        );
        assert_eq!(app.palette.query_text(), "hello");

        app.handle_ui_text_chord(UiTextChord::Cut);
        assert_eq!(app.palette.query_text(), "");
        assert_eq!(
            app.clipboard
                .as_ref()
                .unwrap()
                .get_text_in_memory()
                .as_deref(),
            Some("hello")
        );

        // Paste a multi-line clipboard string into palette twice: both pastes land cleanly.
        app.clipboard
            .as_mut()
            .unwrap()
            .write_from_stage("alpha\nbeta".to_owned());
        app.handle_ui_text_chord(UiTextChord::Paste);
        assert!(app.drain_clipboard_reads());
        assert_eq!(app.palette.query_text(), "alpha beta");

        app.handle_ui_text_chord(UiTextChord::Paste);
        assert!(app.drain_clipboard_reads());
        assert_eq!(app.palette.query_text(), "alpha betaalpha beta");

        app.handle_ui_text_chord(UiTextChord::ClearLine);
        assert_eq!(app.palette.query_text(), "");
        app.palette.close();

        // 2. Open a terminal window, drag-select text on its waiting screen, and verify
        //    `handle_host_copy` writes clipboard AND clears the selection automatically.
        let (win_id, sid) = app
            .open_terminal_window(
                term_session::Target::namespace("test"),
                "t1".into(),
                None,
                "ready",
                SplitPlacement::Default,
                true,
            )
            .expect("open terminal");
        app.wm.dispatch(WmAction::FocusWindow(win_id));
        app.drain_wm_effects();

        // Select "ready" on bottom row (row 31) via drag >= 4px.
        let bottom_y = 31.0 * crate::providers::terminal::DEFAULT_CELL_SIZE.1 + 5.0;
        app.route_surface_events(vec![
            (
                sid,
                SurfaceInput::PointerButton {
                    button: MouseButton::Left,
                    pressed: true,
                    x: 1.0,
                    y: bottom_y,
                    mods: Modifiers::default(),
                },
            ),
            (
                sid,
                SurfaceInput::PointerMotion {
                    x: 46.0,
                    y: bottom_y,
                    mods: Modifiers::default(),
                },
            ),
            (
                sid,
                SurfaceInput::PointerButton {
                    button: MouseButton::Left,
                    pressed: false,
                    x: 46.0,
                    y: bottom_y,
                    mods: Modifiers::default(),
                },
            ),
        ]);
        let has_sel_before = match app.providers.get(&sid) {
            Some(HostProvider::Terminal(t)) => t.selection_bounds().is_some(),
            _ => false,
        };
        assert!(has_sel_before, "drag must create a terminal selection");

        app.handle_host_copy();
        assert_eq!(
            app.clipboard
                .as_ref()
                .unwrap()
                .get_text_in_memory()
                .as_deref(),
            Some("ready")
        );
        let has_sel_after = match app.providers.get(&sid) {
            Some(HostProvider::Terminal(t)) => t.selection_bounds().is_some(),
            _ => false,
        };
        assert!(
            !has_sel_after,
            "Copy must automatically clear the terminal selection"
        );

        // 3. OSC 52 clipboard ("c"), primary ("p"), and empty clear ("c", "") route cleanly.
        if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid) {
            t.push_clipboard_write_for_test(term_session::ClipboardWrite {
                selection: "c".to_owned(),
                text: "osc52-clip".to_owned(),
            });
            t.push_clipboard_write_for_test(term_session::ClipboardWrite {
                selection: "p".to_owned(),
                text: "osc52-prim".to_owned(),
            });
        }
        let _ = app.drain_terminal_side_effects();
        assert_eq!(
            app.clipboard
                .as_ref()
                .unwrap()
                .get_text_in_memory()
                .as_deref(),
            Some("osc52-clip")
        );
        assert_eq!(
            app.clipboard
                .as_ref()
                .unwrap()
                .get_primary_in_memory()
                .as_deref(),
            Some("osc52-prim")
        );
        if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid) {
            t.push_clipboard_write_for_test(term_session::ClipboardWrite {
                selection: "c".to_owned(),
                text: String::new(),
            });
        }
        let _ = app.drain_terminal_side_effects();
        assert_eq!(app.clipboard.as_ref().unwrap().get_text_in_memory(), None);
        assert_eq!(
            app.clipboard
                .as_ref()
                .unwrap()
                .get_primary_in_memory()
                .as_deref(),
            Some("osc52-prim")
        );

        // 4. Unfocused background terminal OSC 52 writes are drained & discarded (never clobber
        //    the clipboard now or when later focused).
        let (bg_win, bg_sid) = app
            .open_terminal_window(
                term_session::Target::namespace("test"),
                "t2-bg".into(),
                None,
                "bg",
                SplitPlacement::Default,
                false,
            )
            .expect("open background terminal");
        app.wm.dispatch(WmAction::FocusWindow(win_id));
        app.drain_wm_effects();
        app.clipboard
            .as_mut()
            .unwrap()
            .write_from_stage("keep-me".to_owned());
        if let Some(HostProvider::Terminal(bg)) = app.providers.get_mut(&bg_sid) {
            bg.push_clipboard_write_for_test(term_session::ClipboardWrite {
                selection: "c".to_owned(),
                text: "clobbered-by-bg".to_owned(),
            });
        }
        let _ = app.drain_terminal_side_effects();
        assert_eq!(
            app.clipboard
                .as_ref()
                .unwrap()
                .get_text_in_memory()
                .as_deref(),
            Some("keep-me")
        );
        // Focusing the background terminal later must NOT replay the dropped write.
        app.wm.dispatch(WmAction::FocusWindow(bg_win));
        app.drain_wm_effects();
        let _ = app.drain_terminal_side_effects();
        assert_eq!(
            app.clipboard
                .as_ref()
                .unwrap()
                .get_text_in_memory()
                .as_deref(),
            Some("keep-me")
        );
    }
}
