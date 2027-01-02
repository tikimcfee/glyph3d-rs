//! Host key command dispatch, WM action forwarding with graceful Wayland close, keybind
//! interception policy, and overlay/app/navigation command handlers.

use std::path::PathBuf;

use glyph_wm::{NavigationMode, OutputId, SplitPlacement, WindowId, WmAction};
use winit::event_loop::ActiveEventLoop;
use winit::window::CursorIcon;

use super::ZoomAction;
use crate::app::StageApp;
use crate::input::HostKeyCommand;
use crate::kill_arm::ArmedBy;
use crate::metrics::NOTICE_ACTION_WARN_COLOR;
use crate::providers::repo_scene::resolve_default_repo_dir;
use crate::providers::HostProvider;

impl StageApp {
    fn notify_wayland_output_switch(&mut self, target_out: OutputId) {
        let name = self
            .wm
            .outputs
            .get(&target_out)
            .map_or_else(|| format!("output-{}", target_out.0), |o| o.name.clone());
        let _ = self.screens.request_attention_for_output(target_out);
        let msg = format!("Switch to {name} via OS window switcher (or right-click 'Move Here')");
        self.record_diagnostic_notice(
            "info",
            "wm",
            format!("SWITCH: {name}"),
            msg,
            NOTICE_ACTION_WARN_COLOR,
        );
        self.screens.mark_redraw_all();
    }

    /// Dispatch a `WmAction`, intercepting user close requests on live Wayland windows so
    /// clients that refuse close (e.g. a "Save changes?" prompt) remain visible and interactive
    /// until the client actually closes its toplevel.
    ///
    /// On backends that cannot programmatically raise OS windows (Wayland, where winit's
    /// `focus_window()` is a no-op), cross-output moves keep seat focus on the OS-focused source
    /// window (`follow_focus = false`) and cross-output focus switches request user attention +
    /// show a notice instead of splitting `seat.active_output` away from the OS-focused window.
    pub(in crate::app) fn dispatch_wm_action(&mut self, action: WmAction) {
        if self.request_graceful_close(&action).is_some() {
            return;
        }
        if !self.screens.can_raise_os_window() {
            match action {
                WmAction::MoveWindowToOutput { window, output } => {
                    if self
                        .wm
                        .move_window_to_output_with_follow(window, output, false)
                    {
                        self.animator.snap_window(&self.wm, window);
                        if self.wm.seat.active_output != Some(output) {
                            let _ = self.screens.request_attention_for_output(output);
                        }
                        self.mark_state_dirty();
                    }
                    return;
                }
                WmAction::MoveFocusedToOutput { forward } => {
                    let moved_win = self.wm.seat.keyboard_focus;
                    if self.wm.move_focused_to_output_with_follow(forward, false) {
                        if let Some(w) = moved_win {
                            self.animator.snap_window(&self.wm, w);
                            if let Some(dest) = self.output_of_window(w) {
                                if self.wm.seat.active_output != Some(dest) {
                                    let _ = self.screens.request_attention_for_output(dest);
                                }
                            }
                        }
                        self.mark_state_dirty();
                    }
                    return;
                }
                WmAction::FocusNextOutput { forward } => {
                    let ids: Vec<OutputId> = self.wm.outputs.keys().copied().collect();
                    if ids.len() > 1 {
                        let cur = self.app_os_focused_output.or(self.wm.seat.active_output);
                        let target_out = match cur.and_then(|c| ids.iter().position(|&id| id == c))
                        {
                            Some(idx) if forward => ids[(idx + 1) % ids.len()],
                            Some(idx) => ids[(idx + ids.len() - 1) % ids.len()],
                            None => ids[0],
                        };
                        if cur != Some(target_out) {
                            self.notify_wayland_output_switch(target_out);
                        }
                    }
                    return;
                }
                WmAction::FocusWindow(win_id) => {
                    let cur_out = self.app_os_focused_output.or(self.wm.seat.active_output);
                    if let Some(win_out) = self.output_of_window(win_id) {
                        if cur_out.is_some_and(|c| c != win_out) {
                            if self.wm.outputs.get(&win_out).is_some_and(|o| {
                                self.wm.window_workspace.get(&win_id) == Some(&o.active_workspace)
                            }) {
                                self.wm.seat.output_focus.insert(win_out, win_id);
                            }
                            self.notify_wayland_output_switch(win_out);
                            return;
                        }
                    }
                }
                _ => {}
            }
        }
        let cross_output_moved = match action {
            WmAction::MoveWindowToOutput { window, .. } => Some(window),
            WmAction::MoveFocusedToOutput { .. } => self.wm.seat.keyboard_focus,
            _ => None,
        };
        let may_raise_output = matches!(
            action,
            WmAction::MoveWindowToOutput { .. }
                | WmAction::MoveFocusedToOutput { .. }
                | WmAction::FocusOutput(_)
                | WmAction::FocusNextOutput { .. }
        );
        let prev_active_output = self.wm.seat.active_output;
        let prev_keyboard_focus = self.wm.seat.keyboard_focus;
        self.wm.dispatch(action);
        if let Some(win_id) = cross_output_moved {
            self.animator.snap_window(&self.wm, win_id);
        }
        // When `keyboard_focus` changes, `focus_changed` raises the target output; handle the
        // unchanged-focus cases (empty-to-empty output switch or moving the already-focused
        // window to another output) here so we raise once without duplicating requests.
        if may_raise_output
            && self.wm.seat.active_output != prev_active_output
            && self.wm.seat.keyboard_focus == prev_keyboard_focus
        {
            if let Some(target_out) = self.wm.seat.active_output {
                if self.app_os_focused_output.is_some()
                    && self.app_os_focused_output != Some(target_out)
                {
                    let _ = self.screens.focus_output_window(target_out);
                }
            }
        }
        self.mark_state_dirty();
    }

    /// A user close of a live Wayland window asks the client to close instead of dropping the
    /// window, so a client can still show its "Save changes?" prompt. The window asked, if any.
    pub(in crate::app) fn request_graceful_close(&mut self, action: &WmAction) -> Option<WindowId> {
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
    pub(in crate::app) fn focus_and_raise(&mut self, win_id: WindowId) {
        if !self.screens.can_raise_os_window() {
            let cur_out = self.app_os_focused_output.or(self.wm.seat.active_output);
            if let Some(win_out) = self.output_of_window(win_id) {
                if cur_out.is_some_and(|c| c != win_out) {
                    self.dispatch_wm_action(WmAction::FocusWindow(win_id));
                    return;
                }
            }
        }
        self.dispatch_wm_action(WmAction::FocusWindow(win_id));
        if self.wm.is_floating_window(win_id) {
            self.dispatch_wm_action(WmAction::RaiseFloating(win_id));
        }
    }

    pub(in crate::app) fn dispatch_host_key_command(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
        output_id: OutputId,
        cmd: HostKeyCommand,
    ) {
        self.dispatch_host_key_command_with_repeat(event_loop, output_id, cmd, false);
    }

    pub(in crate::app) fn dispatch_host_key_command_with_repeat(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
        output_id: OutputId,
        cmd: HostKeyCommand,
        repeat: bool,
    ) {
        tracing::info!(
            target: "glyph_host::action",
            output_id = output_id.0,
            command = ?cmd,
            "dispatch host command"
        );
        match cmd {
            HostKeyCommand::Wm(WmAction::ToggleFullscreen) => {
                let toggle_fs_output = self
                    .wm
                    .seat
                    .keyboard_focus
                    .and_then(|w| self.output_of_window(w))
                    .or(self.wm.seat.active_output);
                let was_fs_win = toggle_fs_output.and_then(|o| self.fullscreen_window_on_output(o));
                self.dispatch_wm_action(WmAction::ToggleFullscreen);
                if let Some(out) = toggle_fs_output {
                    let now_fs_win = self.fullscreen_window_on_output(out);
                    // Only a real person takes OS fullscreen or enables input capture;
                    // `stagectl` control requests stay Stage-fullscreen only.
                    let entered = (!self.in_control_input && was_fs_win != now_fs_win)
                        .then_some(now_fs_win)
                        .flatten();
                    self.reconcile_output_os_fullscreen(out, entered);
                    if let Some(win) = entered {
                        if self.live_config.desk.auto_capture_on_fullscreen
                            && self.is_open_desk_window(win)
                        {
                            self.input_capture = Some(win);
                            self.sync_capture_state();
                        }
                    }
                }
            }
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
                self.screens.reset_camera(output_id);
                self.sync_output_camera_target(output_id);
                self.screens.mark_redraw(output_id);
            }
            HostKeyCommand::TogglePalette => {
                if self.palette_open_on(output_id) {
                    self.close_palette();
                } else {
                    self.open_palette_with_prefix(output_id, None);
                }
            }
            HostKeyCommand::SaveState => self.save_state_explicit(),
            HostKeyCommand::LaunchApp(argv) => self.launch_app_command(argv),
            HostKeyCommand::LaunchTerminalApp { title, argv } => {
                let _ = self.spawn_terminal(Some(title), Some(argv));
            }
            HostKeyCommand::OpenUrl(url) => self.open_url_command(url),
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
                self.open_spawn_modal(
                    Some(output_id),
                    mode.unwrap_or(glyph_ui::SpawnMode::Agent),
                    host.as_deref(),
                );
            }
            HostKeyCommand::SpawnInGroup(key) => {
                let _ = self.spawn_in_group(&key);
            }
            HostKeyCommand::AttachHiddenTerminal(key) => {
                self.attach_hidden_terminal(&key);
            }
            HostKeyCommand::ConnectRemoteStream(uri) => {
                match self.connect_remote_stream(&uri, None) {
                    Ok(_) => {
                        self.diagnostics.record(
                            "info",
                            "desk",
                            format!("connecting stream '{uri}'"),
                        );
                    }
                    Err(err) => {
                        let tag = if uri.contains("/virtual") {
                            "VIRT ERR"
                        } else {
                            "DESK ERR"
                        };
                        self.record_diagnostic_error("desk", tag, err);
                    }
                }
            }
            HostKeyCommand::ToggleRemoteAudioMute => {
                self.desk_audio_muted = !self.desk_audio_muted;
                for client in self.desk_audio.values() {
                    client.set_muted(self.desk_audio_muted);
                }
                let label = if self.desk_audio_muted {
                    "AUDIO MUTED"
                } else {
                    "AUDIO ON"
                };
                self.diagnostics.record("info", "desk", label.to_owned());
                self.screens.mark_redraw_all();
            }
            HostKeyCommand::ToggleInputCapture => self.toggle_input_capture(),
            HostKeyCommand::ToggleRelativeMouse => self.toggle_relative_mouse(),
            HostKeyCommand::QuitStage => {
                if let Some(el) = event_loop {
                    el.exit();
                }
            }
            HostKeyCommand::HideStage => crate::macos_capture::hide_macos_application(),
            HostKeyCommand::TogglePerfHud => {
                let mut next = self.debug_overlay;
                next.toggle_perf_hud();
                self.set_debug_overlay(next);
            }
            HostKeyCommand::CycleZStack { forward } => {
                self.handle_cycle_z_stack_command(forward);
            }
            HostKeyCommand::ToggleZStackPopOut => {
                self.dispatch_wm_action(WmAction::ToggleZStackPopOut);
            }
            HostKeyCommand::ToggleDock => {
                if let Some(dock) = self.dock_for_mut(output_id) {
                    dock.toggle_collapsed();
                }
                self.commit_dock_config_for(output_id);
            }
            HostKeyCommand::ToggleMinimap => {
                if let Some(dock) = self.dock_for_mut(output_id) {
                    dock.toggle_minimap();
                }
                self.commit_dock_config_for(output_id);
            }
            HostKeyCommand::ToggleNavigationMode => self.toggle_navigation_mode(),
            HostKeyCommand::ToggleSettings => self.toggle_settings(output_id),
            HostKeyCommand::ToggleGuide => self.toggle_guide(output_id),
            HostKeyCommand::Copy => self.handle_host_copy(),
            HostKeyCommand::Paste => self.handle_host_paste(),
            HostKeyCommand::RenameTerminal => self.rename_focused_terminal(output_id),
            HostKeyCommand::ContentZoomIn => {
                let _ = self.dispatch_content_zoom_on(output_id, ZoomAction::In { repeat });
            }
            HostKeyCommand::ContentZoomOut => {
                let _ = self.dispatch_content_zoom_on(output_id, ZoomAction::Out { repeat });
            }
            HostKeyCommand::ContentZoomReset => {
                let _ = self.dispatch_content_zoom_on(output_id, ZoomAction::Reset);
            }
        }
        self.sync_macos_option_as_alt();
        self.drain_wm_effects();
        self.screens.mark_redraw_all();
    }

    /// Whether Stage should intercept `cmd` as a host keybind for the current focus target.
    ///
    /// - `Copy` is intercepted for Stage UI text inputs and terminals (Wayland/remote apps keep
    ///   their own copy shortcuts).
    /// - `Paste` is intercepted for Stage UI text inputs and providers that handle wire
    ///   `SurfaceInput::Paste` (`Terminal`, `ExternalRing`, `RemoteStream`), while nested Wayland
    ///   GUI apps keep `wl_data_device` shortcuts, `RemoteMedia` (`glyph-desk`) lets paste chords
    ///   pass through as key events (EIS currently discards wire `Paste`), and `Scene3D` is
    ///   unaffected.
    /// - `ContentZoom*` passes through to a focused Wayland app whenever no Stage overlay, chrome
    ///   modal, or Overview intercepts keyboard focus.
    #[cfg(test)]
    pub(in crate::app) fn should_intercept_keybind(
        &self,
        cmd: &HostKeyCommand,
        ui_text_focused: bool,
    ) -> bool {
        match self.active_overlay_output() {
            Some(out) => self.should_intercept_keybind_on(out, cmd, ui_text_focused),
            None => self.should_intercept_keybind_inner(None, cmd, ui_text_focused),
        }
    }

    pub(in crate::app) fn should_intercept_keybind_on(
        &self,
        output_id: OutputId,
        cmd: &HostKeyCommand,
        ui_text_focused: bool,
    ) -> bool {
        self.should_intercept_keybind_inner(Some(output_id), cmd, ui_text_focused)
    }

    fn should_intercept_keybind_inner(
        &self,
        output_id: Option<OutputId>,
        cmd: &HostKeyCommand,
        ui_text_focused: bool,
    ) -> bool {
        let focused_provider = self
            .wm
            .seat
            .keyboard_focus
            .and_then(|win_id| self.wm.windows.get(&win_id))
            .and_then(|win| self.providers.get(&win.surface));
        match cmd {
            HostKeyCommand::ToggleInputCapture => {
                self.input_capture.is_some()
                    || self
                        .wm
                        .seat
                        .keyboard_focus
                        .is_some_and(|w| self.is_open_desk_window(w))
            }
            HostKeyCommand::Copy => {
                ui_text_focused
                    || focused_provider.is_some_and(|p| {
                        matches!(p, HostProvider::Terminal(_) | HostProvider::AgentChat(_))
                    })
            }
            HostKeyCommand::Paste => {
                ui_text_focused || focused_provider.is_some_and(HostProvider::accepts_host_paste)
            }
            HostKeyCommand::Wm(WmAction::ToggleFullscreen) => {
                // On macOS with Super/Cmd as wm_mod, Mod+Enter is Cmd+Enter (ToggleFullscreen);
                // yield it to a focused AgentChat composer so Cmd+Enter sends the message instead
                // of toggling fullscreen (when wm_mod is CtrlAlt, Ctrl+Alt+Enter stays fullscreen).
                !(cfg!(target_os = "macos")
                    && self.keybinds.wm_mod() == crate::StageModKey::Super
                    && focused_provider.is_some_and(|p| {
                        matches!(p, HostProvider::AgentChat(chat) if chat.is_composer_focused())
                    }))
            }
            HostKeyCommand::CycleZStack { forward } => {
                // On macOS with Super/Cmd as wm_mod, Mod+Z / Mod+Shift+Z are Cmd+Z / Cmd+Shift+Z
                // (Undo / Redo); yield to a focused AgentChat composer while it has matching
                // undo/redo history so typing edits can be undone naturally.
                !(cfg!(target_os = "macos")
                    && self.keybinds.wm_mod() == crate::StageModKey::Super
                    && focused_provider.is_some_and(|p| {
                        matches!(
                            p,
                            HostProvider::AgentChat(chat)
                                if chat.is_composer_focused()
                                    && if *forward {
                                        chat.can_undo()
                                    } else {
                                        chat.can_redo()
                                    }
                        )
                    }))
            }
            HostKeyCommand::ContentZoomIn
            | HostKeyCommand::ContentZoomOut
            | HostKeyCommand::ContentZoomReset => !match output_id {
                Some(out) => self.should_pass_zoom_to_wayland_on(out),
                None => self.should_pass_zoom_to_wayland(),
            },
            _ => true,
        }
    }

    pub(in crate::app) fn split_terminal(&mut self, placement: SplitPlacement) {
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

    /// Open another output window. Only winit's event loop can open one: without it (a
    /// headless test) the command fails as a refused window does.
    fn add_output_window_command(&mut self, event_loop: Option<&ActiveEventLoop>) {
        let size = self.opts.window_size;
        let opened = match event_loop {
            Some(event_loop) => self.add_output_window(event_loop, size).map(|_| ()),
            None => Err("no event loop to open a window on".to_owned()),
        };
        if let Err(err) = opened {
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

    fn open_url_command(&mut self, url: String) {
        let glyph_web = crate::launcher::resolve_glyph_web_executable();
        self.open_url_command_with(url, glyph_web);
    }

    pub(in crate::app) fn open_url_command_with(
        &mut self,
        url: String,
        glyph_web: Option<std::path::PathBuf>,
    ) {
        let surface_sock = self.frame_ring.as_ref().map(|r| r.socket_path());
        let (argv, uses_glyph_web) = match crate::launcher::plan_open_url_argv(
            &url,
            glyph_web.as_deref(),
            surface_sock,
            cfg!(target_os = "macos"),
        ) {
            Ok(planned) => planned,
            Err(err) => {
                self.record_diagnostic_error("web", "WEB ERR", format!("open {url:?}: {err}"));
                return;
            }
        };
        match self.launcher.spawn_native_app(&argv) {
            Ok(info) => {
                let via = if uses_glyph_web {
                    "glyph-web"
                } else {
                    "system browser"
                };
                self.diagnostics.record(
                    "info",
                    "web",
                    format!("opening {url} via {via} (pid {})", info.pid),
                );
                self.dismiss_transient_notice_on_user_action();
            }
            Err(err) => {
                tracing::warn!(
                    target: "glyph_host::web",
                    url = %url,
                    ?argv,
                    error = %err,
                    "opening URL failed"
                );
                self.record_diagnostic_error("web", "WEB ERR", format!("open {url}: {err}"));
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

    fn prepare_modal_overlay_open(&mut self, output_id: OutputId) {
        let _ = self.kill_arm.cancel();
        if self.cancel_window_drag() {
            self.set_output_cursor(output_id, CursorIcon::Default);
        }
        if self
            .dock_for(output_id)
            .is_some_and(crate::dock::DockController::is_dragging)
        {
            let (_, dock_committed) = self.dock_for_mut(output_id).map_or(
                (false, false),
                crate::dock::DockController::clear_interaction,
            );
            if dock_committed {
                self.commit_dock_config_for(output_id);
                self.drain_wm_effects();
            }
            self.set_output_cursor(output_id, CursorIcon::Default);
        }
        if self.palette.is_open() {
            self.close_palette();
        }
    }

    /// Opening Settings ends a kill arm, drags and the palette first; toggling while open on
    /// another output re-anchors Settings onto `output_id`.
    pub(in crate::app) fn toggle_settings(&mut self, output_id: OutputId) {
        if self.settings_open_on(output_id) {
            self.settings.close();
            self.modal_outputs.settings = None;
            self.sync_capture_state();
            return;
        }
        self.prepare_modal_overlay_open(output_id);
        self.guide.on_blur();
        self.viewer.on_blur();
        self.clear_hovered_terminal_link();
        if !self.settings.is_open() {
            self.settings.open();
        }
        self.modal_outputs.settings = Some(output_id);
        self.sync_capture_state();
    }

    /// Opening the User Guide ends a kill arm, drags, palette, and active Settings recording
    /// first; toggling while open on another output re-anchors Guide onto `output_id`.
    pub(in crate::app) fn toggle_guide(&mut self, output_id: OutputId) {
        if self.guide_open_on(output_id) {
            let _ = self.guide.set_open(false, None);
            self.modal_outputs.guide = None;
            self.sync_capture_state();
            return;
        }
        self.prepare_modal_overlay_open(output_id);
        let _ = self.settings.yield_to_overlay();
        self.viewer.on_blur();
        self.clear_hovered_terminal_link();
        if !self.guide.is_open() {
            self.guide.toggle();
        }
        self.modal_outputs.guide = Some(output_id);
        self.sync_capture_state();
    }
}
