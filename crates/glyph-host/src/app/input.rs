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
use winit::event::{ElementState, Ime, KeyEvent, TouchPhase, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::PhysicalKey;
use winit::window::{CursorIcon, WindowId as WinitWindowId};

use self::route::{route_key, KeyRoute, KeyView, UiTextChord};
use super::terminals::term_zoom_key;
use super::{PasteTarget, StageApp, GUIDE_ZOOM_KEY, VIEWER_ZOOM_KEY};
use crate::clipboard::ClipboardTarget;
use crate::input::{key_event_to_surface_input, mouse_button_from_winit, HostKeyCommand};
use crate::kill_arm::ArmedBy;
use crate::metrics::NOTICE_ACTION_WARN_COLOR;
use crate::palette::PaletteOutcome;
use crate::providers::repo_scene::resolve_default_repo_dir;
use crate::providers::terminal::{
    MAX_TERMINAL_CELL_HEIGHT, MIN_TERMINAL_CELL_HEIGHT, TERMINAL_ZOOM_STEP_PX,
};
use crate::providers::HostProvider;
use crate::viewer::VIEWER_ZOOM_STEP_PX;

/// Classification of a `WindowEvent` delivered to one output used to decide whether it should
/// arm a single acquire recovery retry when that output is currently in `acquire_hold`.
///
/// Only discrete user input targeting the window triggers a retry: high-rate passive pointer
/// motion (`CursorMoved`), leave/blur events (`CursorLeft`, `Focused(false)`), modifier-only
/// notifications (`ModifiersChanged`), key repeats, and button/key releases do NOT, preventing
/// pointer sweeps or press+release pairs from repeatedly probing a held surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AcquireRetryInput {
    FocusGained,
    FocusLost,
    Key { pressed: bool, repeat: bool },
    MouseButton { pressed: bool },
    MouseWheel,
    ImeCommit { empty: bool },
    Touch { started: bool },
    CursorMoved,
    CursorLeft,
    ModifiersChanged,
    Other,
}

impl AcquireRetryInput {
    #[must_use]
    pub(super) const fn triggers_retry(self) -> bool {
        matches!(
            self,
            Self::FocusGained
                | Self::Key {
                    pressed: true,
                    repeat: false,
                }
                | Self::MouseButton { pressed: true }
                | Self::MouseWheel
                | Self::ImeCommit { empty: false }
                | Self::Touch { started: true }
        )
    }
}

fn window_event_acquire_retry_input(event: &WindowEvent) -> AcquireRetryInput {
    match event {
        WindowEvent::Focused(true) => AcquireRetryInput::FocusGained,
        WindowEvent::Focused(false) => AcquireRetryInput::FocusLost,
        WindowEvent::KeyboardInput { event, .. } => AcquireRetryInput::Key {
            pressed: event.state == ElementState::Pressed,
            repeat: event.repeat,
        },
        WindowEvent::MouseInput { state, .. } => AcquireRetryInput::MouseButton {
            pressed: *state == ElementState::Pressed,
        },
        WindowEvent::MouseWheel { .. } => AcquireRetryInput::MouseWheel,
        WindowEvent::Ime(Ime::Commit(text)) => AcquireRetryInput::ImeCommit {
            empty: text.is_empty(),
        },
        WindowEvent::Touch(touch) => AcquireRetryInput::Touch {
            started: touch.phase == TouchPhase::Started,
        },
        WindowEvent::PinchGesture { phase, .. } => AcquireRetryInput::Touch {
            started: *phase == TouchPhase::Started,
        },
        WindowEvent::CursorMoved { .. } => AcquireRetryInput::CursorMoved,
        WindowEvent::CursorLeft { .. } => AcquireRetryInput::CursorLeft,
        WindowEvent::ModifiersChanged(_) => AcquireRetryInput::ModifiersChanged,
        _ => AcquireRetryInput::Other,
    }
}

/// Transient HUD notice color for content font-size zoom feedback.
const ZOOM_NOTICE_COLOR: [f32; 4] = [0.24, 0.78, 0.96, 1.0];
/// Maximum character budget of the dock transient notice pill (`metrics::MAX_TRANSIENT_NOTICE_CHARS`).
const ZOOM_NOTICE_MAX_CHARS: usize = 28;

/// Content zoom operation shared by keyboard bindings, Command Palette, and `ControlPort`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum ZoomAction {
    Get,
    In { repeat: bool },
    Out { repeat: bool },
    Reset,
    Set(f32),
}

/// Kind of content pane resolved by a zoom query or mutation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ZoomTargetKind {
    Terminal,
    Viewer,
    Guide,
    Other,
}

impl ZoomTargetKind {
    #[must_use]
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Terminal => "terminal",
            Self::Viewer => "viewer",
            Self::Guide => "guide",
            Self::Other => "other",
        }
    }
}

/// Structured result of querying or mutating a content pane's font size.
#[derive(Clone, Debug)]
pub(super) struct ZoomResult {
    pub(super) kind: ZoomTargetKind,
    pub(super) target: String,
    pub(super) window_id: Option<WindowId>,
    pub(super) font_px: f32,
    pub(super) default_font_px: f32,
    pub(super) override_font_px: Option<f32>,
    pub(super) scale: f32,
    pub(super) cell_size: Option<(f32, f32)>,
    pub(super) cols: Option<u16>,
    pub(super) rows: Option<u16>,
    pub(super) changed: bool,
}

/// Format `(pill_label, full_log_message)` for a terminal zoom notice so the dock pill (capped at
/// 28 chars) always keeps the new pixel size and `(cols×rows)` suffix intact.
pub(super) fn format_terminal_zoom_notice(
    title: &str,
    px: f32,
    cols: u16,
    rows: u16,
    is_reset: bool,
) -> (String, String) {
    let clean = title.trim();
    let display_name = if clean.is_empty() { "shell" } else { clean };
    let px_i = px.round() as i32;
    let suffix = if is_reset {
        format!(": default ({px_i}px)")
    } else {
        format!(": {px_i}px ({cols}×{rows})")
    };
    let full = if is_reset {
        format!("Terminal {display_name}: default ({px_i}px, {cols}×{rows})")
    } else {
        format!("Terminal {display_name}: {px_i}px ({cols}×{rows})")
    };
    let suffix_chars = suffix.chars().count();
    let budget = ZOOM_NOTICE_MAX_CHARS.saturating_sub(suffix_chars);
    let prefixed = format!("Terminal {display_name}");
    let prefix = if prefixed.chars().count() <= budget {
        prefixed
    } else if display_name.chars().count() <= budget {
        display_name.to_owned()
    } else {
        glyph_ui::truncate_with_ellipsis(display_name, budget.max(1)).into_owned()
    };
    (format!("{prefix}{suffix}"), full)
}

fn format_doc_zoom_notice(name: &str, px: f32, base_px: f32, is_reset: bool) -> (String, String) {
    let px_i = px.round() as i32;
    let scale = (px / base_px.max(1.0)).max(0.1);
    let msg = if is_reset {
        format!("{name}: default ({px_i}px)")
    } else {
        format!("{name}: {px_i}px ({scale:.1}×)")
    };
    (msg.clone(), msg)
}

impl StageApp {
    pub(super) fn set_output_cursor(&mut self, output_id: OutputId, icon: CursorIcon) {
        let Some(out) = self.outputs.get_mut(&output_id) else {
            return;
        };
        if out.cursor == Some(icon) && out.custom_cursor_hash.is_none() && !out.cursor_hidden {
            return;
        }
        if let Some(screen) = self.screens.get(output_id) {
            if out.cursor_hidden {
                screen.window.set_cursor_visible(true);
                out.cursor_hidden = false;
            }
            screen.window.set_cursor(icon);
            out.cursor = Some(icon);
            out.custom_cursor_hash = None;
        }
    }

    pub(super) fn set_output_remote_cursor(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
        output_id: OutputId,
        host: &str,
        shape: &crate::media::RemoteCursorShape,
    ) {
        let Some(out) = self.outputs.get_mut(&output_id) else {
            return;
        };
        let eff_hash = if shape.width == 0 || shape.height == 0 {
            0
        } else {
            shape.hash
        };
        if out
            .custom_cursor_hash
            .as_ref()
            .is_some_and(|(h, cur)| h == host && *cur == eff_hash)
        {
            return;
        }
        let Some(screen) = self.screens.get(output_id) else {
            return;
        };
        let key = (host.to_owned(), eff_hash);
        if shape.width == 0 || shape.height == 0 {
            if !out.cursor_hidden {
                screen.window.set_cursor_visible(false);
                out.cursor_hidden = true;
            }
            out.cursor = None;
            out.custom_cursor_hash = Some(key);
            return;
        }
        let custom = if let Some(cached) = self.remote_custom_cursors.get(&key) {
            Some(cached.clone())
        } else if let Some(el) = event_loop {
            winit::window::CustomCursor::from_rgba(
                shape.rgba.clone(),
                shape.width,
                shape.height,
                shape.hotspot_x,
                shape.hotspot_y,
            )
            .ok()
            .map(|src| {
                let cc = el.create_custom_cursor(src);
                if self.remote_custom_cursors.len() >= 32 {
                    self.remote_custom_cursors.clear();
                }
                self.remote_custom_cursors.insert(key.clone(), cc.clone());
                cc
            })
        } else {
            None
        };
        if out.cursor_hidden {
            screen.window.set_cursor_visible(true);
            out.cursor_hidden = false;
        }
        if let Some(cc) = custom {
            screen.window.set_cursor(winit::window::Cursor::Custom(cc));
            out.cursor = None;
            out.custom_cursor_hash = Some(key);
        } else {
            screen.window.set_cursor(CursorIcon::Default);
            out.cursor = Some(CursorIcon::Default);
            out.custom_cursor_hash = None;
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
        self.dispatch_host_key_command_with_repeat(event_loop, output_id, cmd, false);
    }

    pub(super) fn dispatch_host_key_command_with_repeat(
        &mut self,
        event_loop: &ActiveEventLoop,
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
            HostKeyCommand::ContentZoomIn => {
                let _ = self.dispatch_content_zoom(ZoomAction::In { repeat });
            }
            HostKeyCommand::ContentZoomOut => {
                let _ = self.dispatch_content_zoom(ZoomAction::Out { repeat });
            }
            HostKeyCommand::ContentZoomReset => {
                let _ = self.dispatch_content_zoom(ZoomAction::Reset);
            }
        }
        self.sync_macos_option_as_alt();
        self.drain_wm_effects();
        self.screens.mark_redraw_all();
    }

    /// True when content zoom chords (`Super+= / - / 0`) should pass straight through to a
    /// focused nested Wayland app rather than being intercepted by Stage.
    pub(super) fn should_pass_zoom_to_wayland(&self) -> bool {
        if self.zoom_blocked_by_chrome()
            || self.viewer.is_open()
            || self.guide.is_open()
            || self.active_output_in_overview()
        {
            return false;
        }
        self.wm
            .seat
            .keyboard_focus
            .and_then(|win_id| self.wm.windows.get(&win_id))
            .and_then(|win| self.providers.get(&win.surface))
            .is_some_and(|p| matches!(p, HostProvider::Wayland(_)))
    }

    /// Apply a zoom action to the top-most eligible focused content pane following strict focus
    /// safety:
    /// 1. Any blocking chrome modal (`Settings`, `CommandPalette`, `SpawnModal`, `ContextMenu`,
    ///    or focused UI text input) returns `None` (no-op; never scales a background pane).
    /// 2. Open `FileViewer` modal -> zooms `FileViewer`.
    /// 3. Open `Guide` modal -> zooms `Guide`.
    /// 4. Overview active -> returns `None` (no-op).
    /// 5. Focused zoomable WM window (e.g. `Terminal`) -> zooms that pane.
    pub(super) fn dispatch_content_zoom(&mut self, action: ZoomAction) -> Option<ZoomResult> {
        if self.zoom_blocked_by_chrome() {
            return None;
        }
        if self.viewer.is_open() {
            return Some(self.apply_content_zoom_to_viewer(action, true));
        }
        if self.guide.is_open() {
            return Some(self.apply_content_zoom_to_guide(action, true));
        }
        if self.active_output_in_overview() {
            return None;
        }
        let win_id = self.wm.seat.keyboard_focus?;
        let sid = self.wm.windows.get(&win_id).map(|w| w.surface)?;
        self.apply_content_zoom_to_surface(win_id, sid, action, true)
    }

    /// Query or mutate the File Viewer's per-pane content font size.
    pub(super) fn apply_content_zoom_to_viewer(
        &mut self,
        action: ZoomAction,
        emit_notice: bool,
    ) -> ZoomResult {
        let base_px = self.live_config.theme.font_px;
        let default_font_px = self.viewer.default_font_px(base_px);
        let changed = match action {
            ZoomAction::Get => false,
            ZoomAction::In { .. } => self.viewer.step_font_size(VIEWER_ZOOM_STEP_PX, base_px).0,
            ZoomAction::Out { .. } => self.viewer.step_font_size(-VIEWER_ZOOM_STEP_PX, base_px).0,
            ZoomAction::Reset => self.viewer.reset_font_size(base_px).0,
            ZoomAction::Set(px) => self.viewer.set_font_px_override(Some(px), base_px),
        };
        let font_px = self.viewer.effective_font_px(base_px);
        let override_font_px = self.viewer.font_px_override();
        let map_changed = match override_font_px {
            Some(ov) => self
                .pane_font_sizes
                .insert(VIEWER_ZOOM_KEY.to_owned(), ov)
                .is_none_or(|prev| (prev - ov).abs() > 1e-3),
            None => self.pane_font_sizes.remove(VIEWER_ZOOM_KEY).is_some(),
        };
        if !matches!(action, ZoomAction::Get) {
            if map_changed {
                self.mark_state_dirty();
            }
            if changed || map_changed {
                self.screens.mark_redraw_all();
            }
            if emit_notice {
                let (pill, msg) = format_doc_zoom_notice(
                    "File Viewer",
                    font_px,
                    base_px,
                    matches!(action, ZoomAction::Reset) || override_font_px.is_none(),
                );
                self.record_diagnostic_notice("info", "zoom", pill, msg, ZOOM_NOTICE_COLOR);
            }
        }
        ZoomResult {
            kind: ZoomTargetKind::Viewer,
            target: VIEWER_ZOOM_KEY.to_owned(),
            window_id: None,
            font_px,
            default_font_px,
            override_font_px,
            scale: font_px / base_px.max(1.0),
            cell_size: None,
            cols: None,
            rows: None,
            changed: changed || map_changed,
        }
    }

    /// Query or mutate the User Guide's per-pane content font size.
    pub(super) fn apply_content_zoom_to_guide(
        &mut self,
        action: ZoomAction,
        emit_notice: bool,
    ) -> ZoomResult {
        let base_px = self.live_config.theme.font_px;
        let default_font_px = self.guide.default_font_px(base_px);
        let changed = match action {
            ZoomAction::Get => false,
            ZoomAction::In { .. } => self.guide.step_font_size(VIEWER_ZOOM_STEP_PX, base_px).0,
            ZoomAction::Out { .. } => self.guide.step_font_size(-VIEWER_ZOOM_STEP_PX, base_px).0,
            ZoomAction::Reset => self.guide.reset_font_size(base_px).0,
            ZoomAction::Set(px) => self.guide.set_font_px_override(Some(px), base_px),
        };
        let font_px = self.guide.effective_font_px(base_px);
        let override_font_px = self.guide.font_px_override();
        let map_changed = match override_font_px {
            Some(ov) => self
                .pane_font_sizes
                .insert(GUIDE_ZOOM_KEY.to_owned(), ov)
                .is_none_or(|prev| (prev - ov).abs() > 1e-3),
            None => self.pane_font_sizes.remove(GUIDE_ZOOM_KEY).is_some(),
        };
        if !matches!(action, ZoomAction::Get) {
            if map_changed {
                self.mark_state_dirty();
            }
            if changed || map_changed {
                self.screens.mark_redraw_all();
            }
            if emit_notice {
                let (pill, msg) = format_doc_zoom_notice(
                    "Guide",
                    font_px,
                    base_px,
                    matches!(action, ZoomAction::Reset) || override_font_px.is_none(),
                );
                self.record_diagnostic_notice("info", "zoom", pill, msg, ZOOM_NOTICE_COLOR);
            }
        }
        ZoomResult {
            kind: ZoomTargetKind::Guide,
            target: GUIDE_ZOOM_KEY.to_owned(),
            window_id: None,
            font_px,
            default_font_px,
            override_font_px,
            scale: font_px / base_px.max(1.0),
            cell_size: None,
            cols: None,
            rows: None,
            changed: changed || map_changed,
        }
    }

    /// Query or mutate one WM surface's content font size (terminals and any future zoomable
    /// `HostProvider`). Returns `None` for non-zoomable surfaces (e.g. Wayland, 3D Repo).
    pub(super) fn apply_content_zoom_to_surface(
        &mut self,
        win_id: WindowId,
        sid: SurfaceId,
        action: ZoomAction,
        emit_notice: bool,
    ) -> Option<ZoomResult> {
        let font_aspect = self.compositor_font_aspect();
        let title = self
            .wm
            .windows
            .get(&win_id)
            .map(|w| w.title.clone())
            .unwrap_or_default();

        let is_floating = self.wm.is_floating_window(win_id);
        match self.providers.get_mut(&sid)? {
            HostProvider::Terminal(term) => {
                let zoom_key = term_zoom_key(term.target(), term.id());
                let default_font_px = self
                    .live_config
                    .terminal
                    .cell_height
                    .clamp(MIN_TERMINAL_CELL_HEIGHT, MAX_TERMINAL_CELL_HEIGHT)
                    .round();
                // For floating terminals, defer `send_size` synchronously across
                // `wm.set_window_constraints` so outer bounds re-clamp to the new `(step_x, step_y)`
                // before 1 exact resize is sent (zero timers, zero double resize).
                let send_immediately = !is_floating;
                if send_immediately {
                    term.set_font_aspect(font_aspect);
                } else {
                    let _ = term.set_font_aspect_deferred_resize(font_aspect);
                }
                let changed = match action {
                    ZoomAction::Get => false,
                    ZoomAction::In { .. } => {
                        term.step_font_size_detailed(TERMINAL_ZOOM_STEP_PX, send_immediately)
                            .0
                    }
                    ZoomAction::Out { .. } => {
                        term.step_font_size_detailed(-TERMINAL_ZOOM_STEP_PX, send_immediately)
                            .0
                    }
                    ZoomAction::Reset => term.reset_font_size_detailed(send_immediately).0,
                    ZoomAction::Set(px) => {
                        term.set_font_size_override_inner(Some(px), send_immediately)
                    }
                };
                let font_px = term.effective_font_px();
                let override_font_px = term.font_size_override();
                let cell_size = term.cell_size();
                let (mut cols, mut rows) = term.desired_cells();
                let fresh_constraints =
                    glyph_port::SurfaceProvider::meta(term.as_ref()).constraints;
                let fallback_name = term.id().to_owned();

                let constraints_changed = self
                    .wm
                    .windows
                    .get(&win_id)
                    .is_some_and(|w| w.constraints != fresh_constraints);
                if constraints_changed {
                    self.wm.set_window_constraints(win_id, fresh_constraints);
                }
                if !matches!(action, ZoomAction::Get) && is_floating {
                    if constraints_changed {
                        self.drain_wm_effects();
                    }
                    if let Some(HostProvider::Terminal(term)) = self.providers.get_mut(&sid) {
                        term.flush_deferred_config_resize();
                        (cols, rows) = term.desired_cells();
                    }
                }

                let map_changed = match override_font_px {
                    Some(ov) => self
                        .pane_font_sizes
                        .insert(zoom_key.clone(), ov)
                        .is_none_or(|prev| (prev - ov).abs() > 1e-3),
                    None => self.pane_font_sizes.remove(&zoom_key).is_some(),
                };

                if !matches!(action, ZoomAction::Get) {
                    if changed {
                        self.clear_hovered_terminal_link();
                        self.refresh_hovered_terminal_link_from_cursor();
                    }
                    if map_changed {
                        self.mark_state_dirty();
                    }
                    if emit_notice {
                        let name = if title.trim().is_empty() {
                            fallback_name.as_str()
                        } else {
                            title.as_str()
                        };
                        let (pill, msg) = format_terminal_zoom_notice(
                            name,
                            font_px,
                            cols,
                            rows,
                            matches!(action, ZoomAction::Reset) || override_font_px.is_none(),
                        );
                        self.record_diagnostic_notice("info", "zoom", pill, msg, ZOOM_NOTICE_COLOR);
                    }
                    if changed || constraints_changed || map_changed || emit_notice {
                        self.screens.mark_redraw_all();
                    }
                }

                Some(ZoomResult {
                    kind: ZoomTargetKind::Terminal,
                    target: zoom_key,
                    window_id: Some(win_id),
                    font_px,
                    default_font_px,
                    override_font_px,
                    scale: font_px / default_font_px.max(1.0),
                    cell_size: Some(cell_size),
                    cols: Some(cols),
                    rows: Some(rows),
                    changed: changed || map_changed,
                })
            }
            other => {
                let current_px = other.font_px()?;
                let changed = match action {
                    ZoomAction::Get => false,
                    ZoomAction::In { .. } => {
                        other.set_font_px_override(Some(current_px + VIEWER_ZOOM_STEP_PX))
                    }
                    ZoomAction::Out { .. } => {
                        other.set_font_px_override(Some(current_px - VIEWER_ZOOM_STEP_PX))
                    }
                    ZoomAction::Reset => other.set_font_px_override(None),
                    ZoomAction::Set(px) => other.set_font_px_override(Some(px)),
                };
                let font_px = other.font_px().unwrap_or(current_px);
                let override_font_px = other.font_px_override();
                let cell_size = other.cell_size();
                if !matches!(action, ZoomAction::Get) && changed {
                    self.screens.mark_redraw_all();
                }
                Some(ZoomResult {
                    kind: ZoomTargetKind::Other,
                    target: format!("window:{}", win_id.0),
                    window_id: Some(win_id),
                    font_px,
                    default_font_px: font_px,
                    override_font_px,
                    scale: 1.0,
                    cell_size,
                    cols: None,
                    rows: None,
                    changed,
                })
            }
        }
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

    /// Queue an asynchronous OS clipboard paste into the focused paste-capable surface
    /// (`Terminal`, `ExternalRing`, or `RemoteStream`).
    pub(super) fn handle_host_paste(&mut self) {
        let Some(win_id) = self.wm.seat.keyboard_focus else {
            return;
        };
        let Some(surface) = self.wm.windows.get(&win_id).map(|w| w.surface) else {
            return;
        };
        if self
            .providers
            .get(&surface)
            .is_some_and(HostProvider::accepts_host_paste)
        {
            self.queue_clipboard_paste(PasteTarget::Surface(surface), ClipboardTarget::Clipboard);
        }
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
    pub(super) fn should_intercept_keybind(
        &self,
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
            HostKeyCommand::Copy => {
                ui_text_focused
                    || focused_provider.is_some_and(|p| matches!(p, HostProvider::Terminal(_)))
            }
            HostKeyCommand::Paste => {
                ui_text_focused || focused_provider.is_some_and(HostProvider::accepts_host_paste)
            }
            HostKeyCommand::ContentZoomIn
            | HostKeyCommand::ContentZoomOut
            | HostKeyCommand::ContentZoomReset => !self.should_pass_zoom_to_wayland(),
            _ => true,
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
        let mut selection_dirty_surfaces = Vec::new();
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
                    selection_dirty_surfaces.push(sid);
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
        let mut changed = false;
        for sid in selection_dirty_surfaces {
            changed |= self.mark_surface_output_if_shown(sid);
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
            if self.cancel_window_drag() {
                self.set_output_cursor(output_id, CursorIcon::Default);
            }
            if self.dock.is_dragging() {
                let (_, dock_committed) = self.dock.clear_interaction();
                if dock_committed {
                    self.commit_dock_config();
                    self.drain_wm_effects();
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
            if self.cancel_window_drag() {
                self.set_output_cursor(output_id, CursorIcon::Default);
            }
            if self.dock.is_dragging() {
                let (_, dock_committed) = self.dock.clear_interaction();
                if dock_committed {
                    self.commit_dock_config();
                    self.drain_wm_effects();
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

    pub(super) fn route_surface_events(&mut self, events: Vec<(SurfaceId, SurfaceInput)>) -> bool {
        for (surface, event) in events {
            if let Some(provider) = self.providers.get_mut(&surface) {
                provider
                    .as_provider_mut()
                    .handle_message(CompositorMessage::Input { surface, event });
            }
        }
        self.drain_terminal_side_effects()
    }

    /// Route a focused key [`SurfaceInput`] to the keyboard-focused surface (applying the
    /// effective macOS `OptionAsAlt` setting for terminals) and drain terminal side effects.
    /// Returns `true` when a local visual mutation (such as clearing a selection on typing)
    /// marked a shown output dirty.
    pub(super) fn route_focused_key_input(
        &mut self,
        _output_id: OutputId,
        input: SurfaceInput,
    ) -> bool {
        let Some(win_id) = self.wm.seat.keyboard_focus else {
            return false;
        };
        let Some(surface) = self.wm.windows.get(&win_id).map(|w| w.surface) else {
            return false;
        };
        if let Some(HostProvider::Terminal(term)) = self.providers.get_mut(&surface) {
            let opt_mode = self
                .modifiers
                .effective_macos_option_as_alt(self.live_config.terminal.macos_option_as_alt);
            term.set_active_option_as_alt(opt_mode);
        }
        self.route_surface_events(vec![(surface, input)])
    }

    /// Route committed IME text (after Stage modal text boxes have been checked) to the
    /// keyboard-focused surface and drain terminal side effects. Returns `true` when a local
    /// visual mutation marked a shown output dirty.
    pub(super) fn route_ime_text(&mut self, _output_id: OutputId, text: String) -> bool {
        if text.is_empty() {
            return false;
        }
        let Some(win_id) = self.wm.seat.keyboard_focus else {
            return false;
        };
        let Some(surface) = self.wm.windows.get(&win_id).map(|w| w.surface) else {
            return false;
        };
        self.route_surface_events(vec![(surface, SurfaceInput::Paste(text))])
    }

    pub(super) fn on_output_occluded(&mut self, output_id: OutputId, occluded: bool) {
        self.screens.set_occluded(output_id, occluded);
        if occluded {
            if let Some(out) = self.outputs.get_mut(&output_id) {
                out.last_anim_step = None;
            }
            self.clear_pending_latencies_for_output(output_id);
        }
        self.sync_provider_output_state();
    }

    /// If `input` is discrete user activity targeting `output_id` and that output is currently
    /// held after an acquire give-up (and neither occluded nor `0x0`), arm one reconfiguring
    /// recovery retry for `output_id` alone.
    pub(super) fn on_output_input_activity(
        &mut self,
        output_id: OutputId,
        input: AcquireRetryInput,
    ) -> bool {
        if !input.triggers_retry() {
            return false;
        }
        let released = self.screens.note_output_input_activity(output_id);
        if released {
            self.sync_provider_output_state();
        }
        released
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
        self.handle_window_event_for_output(Some(event_loop), Some(window_id), output_id, event);
    }

    /// Process a `WindowEvent` already resolved to `output_id`, then notify acquire-hold
    /// recovery for discrete user input. Shared by production [`Self::handle_window_event`] and
    /// headless unit tests so the `on_output_input_activity` wiring is tested directly (Q4).
    pub(super) fn handle_window_event_for_output(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
        window_id: Option<WinitWindowId>,
        output_id: OutputId,
        event: WindowEvent,
    ) {
        self.had_window_event = true;
        let retry_input = window_event_acquire_retry_input(&event);

        match event {
            WindowEvent::CloseRequested => {
                if let (Some(el), Some(wid)) = (event_loop, window_id) {
                    self.on_close_requested(el, wid);
                }
            }
            WindowEvent::Focused(true) => self.on_focus_gained(output_id),
            WindowEvent::Focused(false) => self.on_focus_lost(output_id),
            WindowEvent::Occluded(occluded) => self.on_output_occluded(output_id, occluded),
            WindowEvent::Ime(Ime::Commit(text)) => {
                if let Some(el) = event_loop {
                    self.on_ime_commit(el, output_id, text);
                }
            }
            WindowEvent::Resized(new_size) => {
                if let Some(wid) = window_id {
                    self.on_output_resized(wid, new_size, None);
                }
            }
            WindowEvent::Moved(_) => {
                self.screens.refresh_output_rate(output_id);
                self.sync_provider_output_state();
            }
            WindowEvent::ScaleFactorChanged {
                scale_factor,
                mut inner_size_writer,
            } => {
                // Keep the physical size: the logical size changes with the scale.
                if let Some(wid) = window_id {
                    if let Some(screen) = self.screens.get_by_window(wid) {
                        let size = screen.window.inner_size();
                        let _ = inner_size_writer.request_inner_size(size);
                        self.on_output_resized(wid, size, Some(scale_factor));
                    }
                }
            }
            WindowEvent::ModifiersChanged(new_mods) => {
                self.modifiers.on_modifiers_changed(new_mods.state());
                if self.settings.handle_modifiers(self.modifiers.modifiers()) {
                    self.screens.mark_redraw_all();
                }
                self.refresh_hovered_terminal_link_from_cursor();
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if let Some(el) = event_loop {
                    self.on_key(el, output_id, &event);
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                if let Some(wid) = window_id {
                    self.on_cursor_moved(event_loop, output_id, wid, (position.x, position.y));
                }
            }
            WindowEvent::CursorLeft { .. } => {
                self.alt_orbit_drag = None;
                self.clear_hovered_terminal_link();
                self.leave_hover();
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if let (Some(el), Some(wid)) = (event_loop, window_id) {
                    let pressed = state == ElementState::Pressed;
                    let btn = mouse_button_from_winit(button);
                    self.on_mouse_button(el, output_id, wid, pressed, btn);
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if let Some(wid) = window_id {
                    self.on_wheel(output_id, wid, delta);
                }
            }
            WindowEvent::RedrawRequested => self.render_output(output_id),
            _ => {}
        }

        self.on_output_input_activity(output_id, retry_input);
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
        let _ = self.cancel_window_drag();
        let (_, dock_committed) = self.dock.clear_interaction();
        if dock_committed {
            self.commit_dock_config();
            self.drain_wm_effects();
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
        self.route_ime_text(output_id, text);
    }

    /// A resize or scale change: the swapchain, the WM, the dock layers, every provider and the
    /// nested Wayland clients learn the output's new size and scale.
    fn on_output_resized(
        &mut self,
        window_id: WinitWindowId,
        size: PhysicalSize<u32>,
        scale_factor: Option<f64>,
    ) {
        if size.width == 0 || size.height == 0 {
            if let Some(out_id) = self.screens.output_for_window(window_id) {
                self.clear_pending_latencies_for_output(out_id);
            }
        }
        let Some(gpu) = self.gpu.as_ref() else {
            return;
        };
        let Some((out_id, logical_size, scale)) =
            self.screens.resize(gpu, window_id, size, scale_factor)
        else {
            self.sync_provider_output_state();
            return;
        };
        self.apply_output_resize_state(out_id, logical_size, scale, scale_factor.is_some());
    }

    pub(super) fn apply_output_resize_state(
        &mut self,
        out_id: OutputId,
        logical_size: (f32, f32),
        scale: f32,
        from_scale_change: bool,
    ) {
        let prev_logical = self.wm.outputs.get(&out_id).map(|o| o.logical_size);
        let logical_unchanged = prev_logical.is_some_and(|(pw, ph)| {
            (pw - logical_size.0).abs() <= 0.5 && (ph - logical_size.1).abs() <= 0.5
        });

        // If `ScaleFactorChanged` fires without a genuine logical-size change, update scale
        // metadata + redraw ONLY and never dispatch a stale-size PTY resize.
        if from_scale_change && logical_unchanged {
            if let Some(out) = self.wm.outputs.get_mut(&out_id) {
                out.scale_factor = scale.max(0.25);
            }
            self.wayland.set_output_scale(f64::from(scale));
            self.screens.mark_redraw(out_id);
            self.sync_provider_output_state();
            return;
        }

        let (width, height) = wayland_output_size(logical_size);
        // `scale: 0` leaves the scale to `set_output_scale` below.
        self.wayland
            .send(glyph_wayland::WaylandCommand::SetOutputSize {
                width,
                height,
                scale: 0,
            });
        // Sync this output's dock exclusive zone for `logical_size.0` BEFORE `ResizeOutput` so
        // ONE OS window resize computes layout once with the clamped dock width instead of
        // emitting Configure #1 (old dock width) then Configure #2 (new clamped dock width).
        self.sync_dock_layer_for_output_width(out_id, logical_size.0);
        self.wm.dispatch(WmAction::ResizeOutput {
            output: out_id,
            logical_size,
            scale_factor: scale,
        });
        let _ = self.wm.snap_views_for_output(out_id);
        self.sync_dock_layers_all();
        self.sync_provider_output_state();
        self.wayland.set_output_scale(f64::from(scale));
        // Snap `WindowAnimator` bounds for this output immediately so slabs track the OS swapchain
        // 1:1 with zero rubber-band lag.
        self.animator.snap_output(&self.wm, out_id);
        self.drain_wm_effects();
        // Snap `screen.camera` unconditionally AFTER draining `WorkingAreaChanged` so the 3D
        // world never detaches from the screen-space Dock HUD or rubber-bands during OS resizes.
        self.sync_and_snap_camera(out_id);
    }

    /// Headless equivalent of `WindowEvent::Resized` / `WindowEvent::ScaleFactorChanged` for one
    /// output without an OS window, exercising the exact production `ScreenSet::note_output_resized`
    /// and `apply_output_resize_state` path. Mirrors `ScreenSet::resize`, where every non-zero
    /// resize already ran `screen.reconfigure(...)` before calling `note_output_resized` (R4).
    #[cfg(test)]
    pub(super) fn on_output_resized_for_test(
        &mut self,
        output_id: OutputId,
        size: (u32, u32),
        scale_factor: Option<f32>,
    ) {
        let already_reconfigured = size.0 > 0 && size.1 > 0;
        let _ = self.screens.note_output_resized(
            output_id,
            size,
            scale_factor.is_some(),
            already_reconfigured,
        );
        if size.0 == 0 || size.1 == 0 {
            self.clear_pending_latencies_for_output(output_id);
            self.sync_provider_output_state();
            return;
        }
        let scale = scale_factor
            .or_else(|| self.wm.outputs.get(&output_id).map(|o| o.scale_factor))
            .unwrap_or(1.0)
            .max(0.25);
        let logical = crate::screens::physical_to_logical(size, scale);
        self.screens.update_test_camera_size(output_id, logical);
        self.apply_output_resize_state(output_id, logical, scale, scale_factor.is_some());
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
        let looked_up = code.and_then(|c| self.keybinds.lookup_command(c, mods));
        let keybind = looked_up.filter(|cmd| self.should_intercept_keybind(cmd, ui_text_focused));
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
                    self.drain_wm_effects();
                }
                self.set_output_cursor(output_id, CursorIcon::Default);
                self.screens.mark_redraw_all();
            }
            KeyRoute::CancelWindowDrag => {
                let _ = self.cancel_window_drag();
                self.set_output_cursor(output_id, CursorIcon::Default);
                self.screens.mark_redraw_all();
            }
            KeyRoute::Keybind(cmd) => {
                // Release any modifiers/keys held in the Wayland seat before a WM chord
                // runs so switching focus or opening the palette never latches Ctrl/Alt.
                self.wayland.release_all_keys();
                self.dispatch_host_key_command_with_repeat(
                    event_loop,
                    output_id,
                    cmd,
                    event.repeat,
                );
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
                    let roster = self.fleet.roster();
                    let outcome = self.spawn_modal.handle_key_event(
                        code,
                        event.text.as_deref(),
                        mods,
                        &roster,
                    );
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
                let input = key_event_to_surface_input(event, mods);
                self.route_focused_key_input(output_id, input);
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
    fn acquire_retry_input_accepts_discrete_window_input_and_rejects_cursor_motion_and_blur() {
        use super::{window_event_acquire_retry_input, AcquireRetryInput};
        use winit::dpi::PhysicalPosition;
        use winit::event::{
            DeviceId, ElementState, Ime, MouseButton as WinitMouseButton, MouseScrollDelta, Touch,
            TouchPhase, WindowEvent,
        };

        // Discrete user input targeting the window triggers a single recovery retry.
        for ev in [
            WindowEvent::Focused(true),
            WindowEvent::MouseInput {
                device_id: DeviceId::dummy(),
                state: ElementState::Pressed,
                button: WinitMouseButton::Left,
            },
            WindowEvent::MouseWheel {
                device_id: DeviceId::dummy(),
                delta: MouseScrollDelta::LineDelta(0.0, 1.0),
                phase: TouchPhase::Moved,
            },
            WindowEvent::Ime(Ime::Commit("x".to_owned())),
            WindowEvent::Touch(Touch {
                device_id: DeviceId::dummy(),
                phase: TouchPhase::Started,
                location: PhysicalPosition::new(10.0, 10.0),
                force: None,
                id: 1,
            }),
            WindowEvent::PinchGesture {
                device_id: DeviceId::dummy(),
                delta: 0.1,
                phase: TouchPhase::Started,
            },
        ] {
            assert!(
                window_event_acquire_retry_input(&ev).triggers_retry(),
                "discrete window input {ev:?} must trigger acquire recovery retry"
            );
        }
        assert!(AcquireRetryInput::Key {
            pressed: true,
            repeat: false,
        }
        .triggers_retry());

        // Passive pointer motion, blur/leave, empty IME, releases, repeats, and non-started touch
        // phases MUST NOT trigger recovery retries (preventing 1000 Hz cursor-sweep stalls or
        // double-firing on press+release).
        for ev in [
            WindowEvent::CursorMoved {
                device_id: DeviceId::dummy(),
                position: PhysicalPosition::new(50.0, 50.0),
            },
            WindowEvent::CursorLeft {
                device_id: DeviceId::dummy(),
            },
            WindowEvent::Focused(false),
            WindowEvent::CloseRequested,
            WindowEvent::MouseInput {
                device_id: DeviceId::dummy(),
                state: ElementState::Released,
                button: WinitMouseButton::Left,
            },
            WindowEvent::Ime(Ime::Commit(String::new())),
            WindowEvent::Touch(Touch {
                device_id: DeviceId::dummy(),
                phase: TouchPhase::Moved,
                location: PhysicalPosition::new(12.0, 12.0),
                force: None,
                id: 1,
            }),
            WindowEvent::PinchGesture {
                device_id: DeviceId::dummy(),
                delta: 0.1,
                phase: TouchPhase::Moved,
            },
        ] {
            assert!(
                !window_event_acquire_retry_input(&ev).triggers_retry(),
                "non-discrete or release/blur event {ev:?} must NOT trigger acquire retry"
            );
        }
        assert!(!AcquireRetryInput::Key {
            pressed: true,
            repeat: true,
        }
        .triggers_retry());
        assert!(!AcquireRetryInput::Key {
            pressed: false,
            repeat: false,
        }
        .triggers_retry());
        assert!(!AcquireRetryInput::ModifiersChanged.triggers_retry());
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

    #[test]
    fn content_zoom_focus_safety_wayland_passthrough_notices_and_persistence() {
        use super::{
            format_terminal_zoom_notice, ZoomAction, ZoomTargetKind, GUIDE_ZOOM_KEY,
            VIEWER_ZOOM_KEY,
        };
        use crate::app::terminals::term_zoom_key;
        use crate::context_menu::{MenuTarget, TargetFacts};
        use crate::fleet_spawn::RosterSnapshot;
        use crate::providers::WaylandSurfaceProvider;
        use glyph_ui::links::{LinkOrigin, LoadedViewerFile};
        use glyph_ui::DocumentMode;
        use glyph_wayland::{ClientId, SurfaceKey};
        use std::path::PathBuf;

        // 1. Notice formatter preserves `px (cols×rows)` suffix within 28-char pill budget.
        let (short_pill, short_full) = format_terminal_zoom_notice("zsh", 24.0, 82, 28, false);
        assert_eq!(short_pill, "Terminal zsh: 24px (82×28)");
        assert_eq!(short_full, "Terminal zsh: 24px (82×28)");
        assert!(short_pill.chars().count() <= 28);

        let (long_pill, long_full) =
            format_terminal_zoom_notice("very-long-workspace-terminal-title", 24.0, 82, 28, false);
        assert!(
            long_pill.chars().count() <= 28,
            "pill too long: {long_pill}"
        );
        assert!(
            long_pill.ends_with(": 24px (82×28)"),
            "size & grid suffix must never be clipped: {long_pill}"
        );
        assert!(long_full.contains("very-long-workspace-terminal-title"));

        let dir = private_dir("zoom-focus-persist");
        let mut app = test_app(&dir.0);
        app.booted = true;
        let (out_id, _ws) = app.wm.add_output("out-1", (1280.0, 800.0), 1.0);
        app.drain_wm_effects();

        let local_target = app.terms.local.clone();
        let (win_a, sid_a) = app
            .open_terminal_window(
                local_target.clone(),
                "term-a".into(),
                Some("zsh".into()),
                "ready",
                SplitPlacement::Default,
                true,
            )
            .expect("open term-a");
        let (_win_b, sid_b) = app
            .open_terminal_window(
                local_target.clone(),
                "term-b".into(),
                Some("bash".into()),
                "ready",
                SplitPlacement::Default,
                false,
            )
            .expect("open term-b");
        app.wm.dispatch(WmAction::FocusWindow(win_a));
        app.drain_wm_effects();

        // 2. Focus safety: blocking chrome modals NEVER silently zoom a background terminal.
        app.settings.open();
        assert!(app
            .dispatch_content_zoom(ZoomAction::In { repeat: false })
            .is_none());
        app.settings.close();

        app.palette.open();
        assert!(app
            .dispatch_content_zoom(ZoomAction::In { repeat: false })
            .is_none());
        app.palette.close();

        let roster = RosterSnapshot::default();
        app.spawn_modal.open(
            glyph_ui::SpawnMode::Agent,
            None,
            Vec::new(),
            &roster,
            false,
            None,
            "~".into(),
            Vec::new(),
            "default".into(),
            "agent-1".into(),
        );
        assert!(app
            .dispatch_content_zoom(ZoomAction::In { repeat: false })
            .is_none());
        app.spawn_modal.close();

        app.context_menu.open(
            out_id,
            (40.0, 40.0),
            MenuTarget::Window(win_a),
            &TargetFacts {
                title: "zsh".into(),
                window: Some(win_a),
                focused: true,
                terminal_window: true,
                terminal: true,
                ..TargetFacts::default()
            },
        );
        assert!(app
            .dispatch_content_zoom(ZoomAction::In { repeat: false })
            .is_none());
        app.close_context_menu();

        // Overview mode -> no-op, terminal stays at 20px.
        app.wm.dispatch(WmAction::ToggleOverview);
        app.drain_wm_effects();
        assert!(app
            .dispatch_content_zoom(ZoomAction::In { repeat: false })
            .is_none());
        app.wm.dispatch(WmAction::ToggleOverview);
        app.drain_wm_effects();

        // 3. Focused terminal zoom: updates override, cell_size, notice, and pane_font_sizes.
        let res = app
            .dispatch_content_zoom(ZoomAction::Set(26.0))
            .expect("zoom focused term-a");
        assert_eq!(res.kind, ZoomTargetKind::Terminal);
        assert_eq!(res.kind.as_str(), "terminal");
        assert_eq!(res.window_id, Some(win_a));
        assert_eq!(res.font_px, 26.0);
        assert_eq!(res.default_font_px, 20.0);
        assert_eq!(res.override_font_px, Some(26.0));
        assert!((res.scale - 1.3).abs() < 0.01);
        assert!(res.cell_size.is_some() && res.cols.is_some() && res.rows.is_some());
        assert!(res.changed);
        let notice = app.diagnostics.notice().expect("zoom notice emitted").0;
        assert!(
            notice.contains("26px"),
            "notice must include new size: {notice}"
        );
        let key_a = term_zoom_key(&local_target, "term-a");
        assert_eq!(app.pane_font_sizes.get(&key_a), Some(&26.0));
        assert!(app.autosave.is_dirty());

        // 4. Precedence: FileViewer > Guide > Terminal, and Viewer search focus blocks zoom.
        app.guide.open();
        let g_res = app
            .dispatch_content_zoom(ZoomAction::Set(18.0))
            .expect("zoom open guide");
        assert_eq!(g_res.kind, ZoomTargetKind::Guide);
        assert_eq!(g_res.target, GUIDE_ZOOM_KEY);
        assert_eq!(g_res.font_px, 18.0);
        assert_eq!(app.pane_font_sizes.get(GUIDE_ZOOM_KEY), Some(&18.0));

        app.viewer.open_loaded(
            LoadedViewerFile {
                path: PathBuf::from("/tmp/readme.md"),
                title: "readme.md".into(),
                subtitle: "/tmp/readme.md".into(),
                mode: DocumentMode::Markdown,
                text: "# Hello\n\nBody text.\n".into(),
            },
            LinkOrigin::Local,
            None,
            false,
        );
        // Viewer open takes precedence over Guide!
        let v_res = app
            .dispatch_content_zoom(ZoomAction::Set(20.0))
            .expect("zoom open viewer");
        assert_eq!(v_res.kind, ZoomTargetKind::Viewer);
        assert_eq!(v_res.target, VIEWER_ZOOM_KEY);
        assert_eq!(v_res.font_px, 20.0);
        assert_eq!(app.pane_font_sizes.get(VIEWER_ZOOM_KEY), Some(&20.0));
        assert_eq!(app.guide.effective_font_px(13.0), 18.0);

        // Focusing Viewer search input (`UiTextEdit`) blocks zoom!
        let _ = app.viewer.handle_key_event(
            Some(winit::keyboard::KeyCode::Slash),
            &winit::keyboard::Key::Character("/".into()),
            Some("/"),
            Modifiers::default(),
            (1280.0, 800.0),
            &app.live_config.theme,
        );
        assert!(app.viewer.is_search_focused());
        assert!(app
            .dispatch_content_zoom(ZoomAction::In { repeat: false })
            .is_none());
        app.viewer.close();
        app.guide.close();

        // 5. Wayland pass-through: focused Wayland app passes zoom chords through when clear,
        //    but NOT while Settings/Guide/Overview intercepts focus.
        let wl_sid = app.alloc_surface_id();
        let wl_provider = WaylandSurfaceProvider::new(
            wl_sid,
            SurfaceKey {
                client: ClientId(7),
                object_id: 1,
            },
            77,
            "browser".into(),
            "Browser".into(),
            std::time::Instant::now(),
        );
        let (wl_win, _) = app
            .register_provider_window(HostProvider::Wayland(Box::new(wl_provider)), None)
            .expect("open wayland window");
        app.wm.dispatch(WmAction::FocusWindow(wl_win));
        app.drain_wm_effects();
        assert!(app.should_pass_zoom_to_wayland());
        assert!(app
            .dispatch_content_zoom(ZoomAction::In { repeat: false })
            .is_none());

        app.settings.open();
        assert!(!app.should_pass_zoom_to_wayland());
        app.settings.close();
        app.wm.dispatch(WmAction::ToggleOverview);
        assert!(!app.should_pass_zoom_to_wayland());
        app.wm.dispatch(WmAction::ToggleOverview);

        // 6. Settings default change updates un-overridden term-b only, preserving term-a/viewer/guide.
        let mut next_cfg = app.live_config.clone();
        next_cfg.terminal.cell_height = 24.0;
        next_cfg.viewer.text_scale = 1.4;
        app.apply_live_config_inner(next_cfg, false, false)
            .expect("apply live config");
        let px_a = match app.providers.get(&sid_a) {
            Some(HostProvider::Terminal(t)) => t.effective_font_px(),
            _ => panic!("missing term-a"),
        };
        let px_b = match app.providers.get(&sid_b) {
            Some(HostProvider::Terminal(t)) => t.effective_font_px(),
            _ => panic!("missing term-b"),
        };
        assert_eq!(px_a, 26.0, "explicitly zoomed term-a must stay 26px");
        assert_eq!(
            px_b, 24.0,
            "un-overridden term-b must track new default 24px"
        );
        assert_eq!(app.viewer.effective_font_px(13.0), 20.0);
        assert_eq!(app.guide.effective_font_px(13.0), 18.0);

        // 7. Hide (CloseWindow) retains saved zoom -> reattach restores 26px immediately!
        app.wm.dispatch(WmAction::CloseWindow(win_a));
        app.drain_wm_effects();
        assert_eq!(
            app.pane_font_sizes.get(&key_a),
            Some(&26.0),
            "hiding a terminal must retain its saved font size"
        );
        let (reattached_win, reattached_sid) = app
            .open_terminal_window(
                local_target.clone(),
                "term-a".into(),
                Some("zsh".into()),
                "reattached",
                SplitPlacement::Default,
                true,
            )
            .expect("reopen term-a");
        let reattached_px = match app.providers.get(&reattached_sid) {
            Some(HostProvider::Terminal(t)) => t.effective_font_px(),
            _ => panic!("missing reattached term-a"),
        };
        assert_eq!(reattached_px, 26.0, "reattached terminal must restore 26px");

        // 8. State file persistence round-trip survives Stage restart.
        assert!(app.write_stage_state());
        let mut restarted = test_app(&dir.0);
        let (r_out, _) = restarted.wm.add_output("out-1", (1280.0, 800.0), 1.0);
        let saved = restarted
            .load_persisted_state_for_boot()
            .expect("saved state file");
        assert_eq!(saved.pane_font_sizes.get(&key_a), Some(&26.0));
        assert_eq!(saved.pane_font_sizes.get(VIEWER_ZOOM_KEY), Some(&20.0));
        assert_eq!(saved.pane_font_sizes.get(GUIDE_ZOOM_KEY), Some(&18.0));
        restarted.apply_persisted_state(r_out, saved);
        assert_eq!(restarted.viewer.effective_font_px(13.0), 20.0);
        assert_eq!(restarted.guide.effective_font_px(13.0), 18.0);
        let (_, r_sid_a) = restarted
            .open_terminal_window(
                local_target.clone(),
                "term-a".into(),
                Some("zsh".into()),
                "restarted",
                SplitPlacement::Default,
                true,
            )
            .expect("reopen term-a after restart");
        let restarted_px = match restarted.providers.get(&r_sid_a) {
            Some(HostProvider::Terminal(t)) => t.effective_font_px(),
            _ => panic!("missing restarted term-a"),
        };
        assert_eq!(restarted_px, 26.0);

        // 9. Query (`Get`) and Reset (`Super+0`) clears override back to Settings default.
        app.wm.dispatch(WmAction::FocusWindow(reattached_win));
        app.drain_wm_effects();
        let got = app
            .apply_content_zoom_to_surface(reattached_win, reattached_sid, ZoomAction::Get, false)
            .expect("get zoom");
        assert_eq!(got.font_px, 26.0);
        let reset = app
            .dispatch_content_zoom(ZoomAction::Reset)
            .expect("reset focused term-a");
        assert_eq!(reset.font_px, 24.0);
        assert_eq!(reset.override_font_px, None);
        assert!(!app.pane_font_sizes.contains_key(&key_a));
    }

    #[test]
    fn focused_key_and_ime_do_not_unconditionally_mark_redraw_but_selection_clear_and_cells_do() {
        use std::time::{Duration, Instant};

        use crate::providers::terminal::{MockSent, TerminalProvider, DEFAULT_CELL_SIZE};
        use term_cells::Screen;
        use term_session::Role;

        let dir = private_dir("focused-key-no-unconditional-redraw");
        let mut app = test_app(&dir.0);
        app.live_config.anim.enabled = false;

        let out_a = *app.wm.outputs.keys().next().expect("output A");
        let ws_a = app.wm.outputs[&out_a].active_workspace;
        let (out_b, _ws_b) = app.wm.add_output("out-b", (1280.0, 800.0), 1.0);
        app.install_output_hud_layers(out_a);
        app.install_output_hud_layers(out_b);
        app.screens.register_test_output(out_a, (1280, 800));
        app.screens.register_test_output(out_b, (1280, 800));

        // Mount a Mock terminal shown and focused on out_a.
        let sid = app.alloc_surface_id();
        let target = app.terms.local.clone();
        let mock_term = TerminalProvider::mock_for_stage_test(
            sid,
            target,
            "mock-term".into(),
            Role::Own,
            80,
            24,
            DEFAULT_CELL_SIZE,
        );
        let (win_id, _) = app
            .register_provider_window_split(
                HostProvider::Terminal(Box::new(mock_term)),
                Some(ws_a),
                SplitPlacement::Default,
                true,
            )
            .expect("register mock terminal");
        app.wm.dispatch(WmAction::FocusWindow(win_id));
        app.drain_wm_effects();
        assert_eq!(app.wm.seat.keyboard_focus, Some(win_id));
        assert!(app.wm.window_shown(win_id));

        // Push a screen with selectable text on row 0 and settle completely.
        let mut initial_scr = Screen::new(80, 24);
        initial_scr.generation = 2;
        for (col, ch) in "hello world".chars().enumerate() {
            initial_scr.row_mut(0)[col].content = u32::from(ch);
        }
        if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid) {
            t.push_mock_screen_for_test(initial_scr);
        }
        let t0 = Instant::now();
        let _ = app.tick_frame(t0);
        let _ = app.tick_frame(t0 + Duration::from_millis(1));
        app.screens.clear_redraw(out_a);
        app.screens.clear_redraw(out_b);
        if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid) {
            let _ = t.take_mock_sent_for_test();
        }
        assert!(!app.screens.needs_redraw(out_a));
        assert!(!app.screens.needs_redraw(out_b));

        // 1. Key press then release into settled Mock terminal: redraw_requests(out_a) unchanged
        //    AND Mock `sent` holds 2 Keys (non-vacuous!).
        let req_a0 = app.screens.redraw_requests(out_a);
        let req_b0 = app.screens.redraw_requests(out_b);
        let press_a = SurfaceInput::Key {
            key: "a".into(),
            code: Some("KeyA".into()),
            text: Some("a".into()),
            pressed: true,
            repeat: false,
            mods: Modifiers::default(),
        };
        let release_a = SurfaceInput::Key {
            key: "a".into(),
            code: Some("KeyA".into()),
            text: None,
            pressed: false,
            repeat: false,
            mods: Modifiers::default(),
        };
        assert!(!app.route_focused_key_input(out_a, press_a));
        assert!(!app.route_focused_key_input(out_a, release_a));
        assert_eq!(
            app.screens.redraw_requests(out_a),
            req_a0,
            "key press+release without local mutation must NOT schedule redraw"
        );
        assert!(!app.screens.needs_redraw(out_a));
        let sent_keys = match app.providers.get_mut(&sid) {
            Some(HostProvider::Terminal(t)) => t.take_mock_sent_for_test(),
            _ => panic!("missing mock terminal"),
        };
        assert_eq!(
            sent_keys.len(),
            2,
            "Mock sent must hold 2 Keys (non-vacuous), got {sent_keys:?}"
        );
        assert!(matches!(sent_keys[0], MockSent::Key(_)));
        assert!(matches!(sent_keys[1], MockSent::Key(_)));

        // 2. IME paste text without selection: redraw_requests(out_a) unchanged AND Mock `sent`
        //    holds the Paste.
        assert!(!app.route_ime_text(out_a, "nihao".into()));
        assert_eq!(
            app.screens.redraw_requests(out_a),
            req_a0,
            "IME paste without selection must NOT schedule redraw"
        );
        assert!(!app.screens.needs_redraw(out_a));
        let sent_paste = match app.providers.get_mut(&sid) {
            Some(HostProvider::Terminal(t)) => t.take_mock_sent_for_test(),
            _ => panic!("missing mock terminal"),
        };
        assert_eq!(sent_paste, vec![MockSent::Paste("nihao".into())]);

        // 3. Active selection + selection_clear_on_typing: key press DOES clear selection and
        //    increments redraw_requests(out_a) by 1 — routing to out_a (focused surface's output)
        //    even when the key event arrived on out_b!
        assert!(app.live_config.terminal.selection_clear_on_typing);
        let sel_changed = app.route_surface_events(vec![
            (
                sid,
                SurfaceInput::PointerButton {
                    button: MouseButton::Left,
                    pressed: true,
                    x: 1.0,
                    y: 4.0,
                    mods: Modifiers::default(),
                },
            ),
            (
                sid,
                SurfaceInput::PointerMotion {
                    x: 46.0,
                    y: 4.0,
                    mods: Modifiers::default(),
                },
            ),
            (
                sid,
                SurfaceInput::PointerButton {
                    button: MouseButton::Left,
                    pressed: false,
                    x: 46.0,
                    y: 4.0,
                    mods: Modifiers::default(),
                },
            ),
        ]);
        assert!(sel_changed, "drag selection must mark out_a dirty");
        app.screens.clear_redraw(out_a);
        let req_a_sel = app.screens.redraw_requests(out_a);
        let req_b_sel = app.screens.redraw_requests(out_b);
        assert_eq!(req_b_sel, req_b0);
        let has_sel_before = match app.providers.get(&sid) {
            Some(HostProvider::Terminal(t)) => t.has_selection(),
            _ => false,
        };
        assert!(has_sel_before);

        // Send key press arriving on out_b while focused terminal lives on out_a.
        let press_b = SurfaceInput::Key {
            key: "b".into(),
            code: Some("KeyB".into()),
            text: Some("b".into()),
            pressed: true,
            repeat: false,
            mods: Modifiers::default(),
        };
        assert!(
            app.route_focused_key_input(out_b, press_b),
            "clearing selection on typing must return true"
        );
        let has_sel_after = match app.providers.get(&sid) {
            Some(HostProvider::Terminal(t)) => t.has_selection(),
            _ => false,
        };
        assert!(!has_sel_after, "key press must clear active selection");
        assert_eq!(
            app.screens.redraw_requests(out_a),
            req_a_sel + 1,
            "selection clear must mark focused surface's output (out_a) dirty by 1"
        );
        assert_eq!(
            app.screens.redraw_requests(out_b),
            req_b_sel,
            "event-receiving out_b must NOT be marked dirty for out_a's terminal"
        );
        app.screens.clear_redraw(out_a);

        // 4. Pending mock screen commit increments redraw_requests(out_a) by 1 after tick_frame(t).
        let req_a_pre_commit = app.screens.redraw_requests(out_a);
        let mut next_scr = Screen::new(80, 24);
        next_scr.generation = 3;
        next_scr.row_mut(0)[0].content = u32::from('x');
        if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid) {
            t.push_mock_screen_for_test(next_scr);
        }
        let _ = app.tick_frame(t0 + Duration::from_millis(10));
        assert_eq!(
            app.screens.redraw_requests(out_a),
            req_a_pre_commit + 1,
            "mock screen commit must increment redraw_requests(out_a) by 1"
        );
        assert!(app.screens.needs_redraw(out_a));
        assert_eq!(app.screens.redraw_requests(out_b), req_b_sel);
    }

    #[test]
    fn host_paste_intercepts_terminal_ring_and_remote_stream_but_preserves_media_and_wayland() {
        use std::os::unix::net::UnixStream;
        use std::sync::Arc;
        use std::time::Instant;

        use glyph_port::{SurfaceMeta, SurfacePortResponse};
        use glyph_wayland::{ClientId, SurfaceKey};
        use glyph_wm::SurfaceId;
        use term_session::Role;

        use crate::input::HostKeyCommand;
        use crate::providers::terminal::{TerminalProvider, DEFAULT_CELL_SIZE};

        let dir = crate::app::control::tests::private_dir("host-paste-providers");
        let mut app = crate::app::control::tests::test_app(&dir.0);
        let out_a = *app.wm.outputs.keys().next().expect("output A");
        let ws_a = app.wm.outputs[&out_a].active_workspace;

        // 0. Terminal: both Copy and Paste are intercepted.
        let term_sid = app.alloc_surface_id();
        let term_target = app.terms.local.clone();
        let term = TerminalProvider::mock_for_stage_test(
            term_sid,
            term_target,
            "paste-term".into(),
            Role::Own,
            80,
            24,
            DEFAULT_CELL_SIZE,
        );
        let (term_win, _) = app
            .register_provider_window_split(
                HostProvider::Terminal(Box::new(term)),
                Some(ws_a),
                SplitPlacement::Default,
                true,
            )
            .expect("register Terminal");
        app.wm.dispatch(WmAction::FocusWindow(term_win));
        assert!(app.should_intercept_keybind(&HostKeyCommand::Paste, false));
        assert!(app.should_intercept_keybind(&HostKeyCommand::Copy, false));

        // 1. ExternalRing: Paste intercepted and forwarded via SurfacePortResponse::Input(Paste).
        let ring_sid = app.alloc_surface_id();
        let ring_tex = app.alloc_texture_id();
        let ring = crate::providers::ExternalRingProvider::new(
            ring_sid,
            SurfaceId(1),
            ring_tex,
            SurfaceMeta::default(),
        );
        let (ring_win, _) = app
            .register_provider_window_split(
                HostProvider::ExternalRing(Box::new(ring)),
                Some(ws_a),
                SplitPlacement::Default,
                true,
            )
            .expect("register ExternalRing");
        app.wm.dispatch(WmAction::FocusWindow(ring_win));
        assert!(app.should_intercept_keybind(&HostKeyCommand::Paste, false));
        assert!(!app.should_intercept_keybind(&HostKeyCommand::Copy, false));
        app.route_surface_events(vec![(
            ring_sid,
            SurfaceInput::Paste("hello ring".to_owned()),
        )]);
        if let Some(HostProvider::ExternalRing(r)) = app.providers.get_mut(&ring_sid) {
            assert!(r.take_responses().contains(&SurfacePortResponse::Input {
                event: SurfaceInput::Paste("hello ring".to_owned()),
            }));
        }

        // 2. RemoteStream: Paste intercepted, Copy not intercepted.
        let (rs_client, _rs_server) = UnixStream::pair().expect("pair");
        let rs_sid = app.alloc_surface_id();
        let rs_tex = app.alloc_texture_id();
        let rs = crate::providers::RemoteStreamProvider::from_unix_stream(
            rs_sid,
            rs_tex,
            rs_client,
            "unix:paste".to_owned(),
            Some("paste".to_owned()),
            Arc::new(|| {}),
        )
        .expect("remote stream");
        let (rs_win, _) = app
            .register_provider_window_split(
                HostProvider::RemoteStream(Box::new(rs)),
                Some(ws_a),
                SplitPlacement::Default,
                true,
            )
            .expect("register RemoteStream");
        app.wm.dispatch(WmAction::FocusWindow(rs_win));
        assert!(app.should_intercept_keybind(&HostKeyCommand::Paste, false));
        assert!(!app.should_intercept_keybind(&HostKeyCommand::Copy, false));

        // 3. RemoteMedia (glyph-desk): Paste MUST NOT be intercepted because EIS currently
        //    discards wire `SurfaceInput::Paste`; letting chords pass as key events preserves
        //    remote desktop clipboard paste.
        let (ctrl_c, _ctrl_s) = UnixStream::pair().expect("ctrl pair");
        let (data_c, _data_s) = UnixStream::pair().expect("data pair");
        let media_sid = app.alloc_surface_id();
        let media_tex = app.alloc_texture_id();
        let media = crate::media::RemoteMediaProvider::from_split_streams(
            media_sid,
            media_tex,
            ctrl_c,
            data_c,
            Box::new(glyph_media::RawBgraCodec::new()),
            "media:peer/stage.desk.v1".to_owned(),
            Some("desk".to_owned()),
            Arc::new(|| {}),
        )
        .expect("remote media");
        let (media_win, _) = app
            .register_provider_window_split(
                HostProvider::RemoteMedia(Box::new(media)),
                Some(ws_a),
                SplitPlacement::Default,
                true,
            )
            .expect("register RemoteMedia");
        app.wm.dispatch(WmAction::FocusWindow(media_win));
        assert!(
            !app.should_intercept_keybind(&HostKeyCommand::Paste, false),
            "RemoteMedia surfaces must pass paste chords as key events until glyph-desk handles Paste"
        );
        assert!(!app.should_intercept_keybind(&HostKeyCommand::Copy, false));

        // 4. Wayland: Paste MUST NOT be intercepted (preserves wl_data_device shortcuts).
        let wl_sid = app.alloc_surface_id();
        let wl_tex = app.alloc_texture_id();
        let wl = crate::providers::WaylandSurfaceProvider::new(
            wl_sid,
            SurfaceKey {
                client: ClientId(7),
                object_id: 3,
            },
            wl_tex,
            "app".to_owned(),
            "org.example.App".to_owned(),
            Instant::now(),
        );
        let (wl_win, _) = app
            .register_provider_window_split(
                HostProvider::Wayland(Box::new(wl)),
                Some(ws_a),
                SplitPlacement::Default,
                true,
            )
            .expect("register Wayland");
        app.wm.dispatch(WmAction::FocusWindow(wl_win));
        assert!(
            !app.should_intercept_keybind(&HostKeyCommand::Paste, false),
            "nested Wayland surfaces must keep their own wl_data_device Paste shortcut"
        );
        assert!(!app.should_intercept_keybind(&HostKeyCommand::Copy, false));
    }
}
