//! Keyboard, pointer, wheel and focus. `handle_window_event` hands each winit event to one
//! method; `route.rs` decides who gets a key or pointer event and the submodules apply it:
//! - `commands`: host key command dispatch, WM action/graceful-close, and overlay toggles.
//! - `zoom`: per-pane content font-size zoom (terminal, File Viewer, Guide) and persistence.
//! - `clipboard`: host clipboard I/O, UI text-field chords, and terminal selection/OSC 52 drain.
//! - `keyboard`: keyboard & IME routing into overlays and focused surfaces.
//! - `pointer`: cursor motion, mouse buttons, and scroll wheel handling.
//! - `inject`: synthetic input from the control socket, fed to `handle_window_event_for_output`.
//! - `route`: pure read-only routing tables for keyboard and pointer events.

mod clipboard;
mod commands;
mod inject;
mod keyboard;
mod pointer;
mod route;
#[cfg(test)]
mod tests_clipboard;
#[cfg(test)]
mod tests_events;
#[cfg(test)]
mod tests_inject;
#[cfg(test)]
mod tests_zoom;
mod zoom;

use glyph_port::CompositorMessage;
use glyph_wm::{OutputId, WmAction};
use winit::dpi::PhysicalSize;
use winit::event::{ElementState, Ime, TouchPhase, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::window::{CursorIcon, WindowId as WinitWindowId};

use super::StageApp;
use crate::input::mouse_button_from_winit;

pub(super) use self::zoom::{ZoomAction, ZoomResult, ZoomTargetKind};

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

/// Maximum compiled OS hardware cursors retained in [`StageApp::remote_custom_cursors`].
pub(super) const REMOTE_CURSOR_CACHE_CAP: usize = 32;

/// Bounded LRU cache evicting only the single least-recently-used entry at capacity so hovering
/// across cursor shapes never flushes the entire 32-entry cache at once.
#[derive(Debug)]
pub(super) struct BoundedLruCache<K, V> {
    cap: usize,
    entries: Vec<(K, V)>,
}

impl<K: PartialEq, V: Clone> BoundedLruCache<K, V> {
    pub(super) fn new(cap: usize) -> Self {
        let cap = cap.max(1);
        Self {
            cap,
            entries: Vec::with_capacity(cap.min(64)),
        }
    }

    pub(super) fn get(&mut self, key: &K) -> Option<V> {
        let pos = self.entries.iter().position(|(k, _)| k == key)?;
        let entry = self.entries.remove(pos);
        let val = entry.1.clone();
        self.entries.push(entry);
        Some(val)
    }

    pub(super) fn insert(&mut self, key: K, value: V) {
        if let Some(pos) = self.entries.iter().position(|(k, _)| *k == key) {
            self.entries.remove(pos);
        } else if self.entries.len() >= self.cap {
            self.entries.remove(0);
        }
        self.entries.push((key, value));
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(super) fn contains(&self, key: &K) -> bool {
        self.entries.iter().any(|(k, _)| k == key)
    }
}

impl StageApp {
    pub(super) fn set_output_cursor(&mut self, output_id: OutputId, icon: CursorIcon) {
        if self.is_relative_mouse_locked_on(output_id) {
            return;
        }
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

    /// Apply a unified [`glyph_port::PaneCursor`] (`Shape`, `Hidden`, or inline RGBA `Image`)
    /// on `output_id`, backed by the bounded custom-cursor LRU cache.
    pub(super) fn set_output_pane_cursor(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
        output_id: OutputId,
        scope: &str,
        cursor: &glyph_port::PaneCursor,
        hash_override: Option<u64>,
    ) -> bool {
        if self.is_relative_mouse_locked_on(output_id) {
            return false;
        }
        match cursor {
            glyph_port::PaneCursor::Shape { shape } => {
                let icon = crate::providers::wayland::cursor_shape_to_winit(*shape);
                let unchanged = self.outputs.get(&output_id).is_some_and(|out| {
                    out.cursor == Some(icon)
                        && out.custom_cursor_hash.is_none()
                        && !out.cursor_hidden
                });
                if unchanged {
                    return false;
                }
                #[cfg(test)]
                self.pane_cursor_applied.push((output_id, cursor.clone()));
                self.set_output_cursor(output_id, icon);
                true
            }
            glyph_port::PaneCursor::Hidden => {
                let Some(out) = self.outputs.get_mut(&output_id) else {
                    return false;
                };
                if out
                    .custom_cursor_hash
                    .as_ref()
                    .is_some_and(|(h, cur)| h == scope && *cur == 0)
                {
                    return false;
                }
                #[cfg(test)]
                {
                    self.remote_cursor_applied
                        .push((output_id, scope.to_owned(), 0));
                    self.pane_cursor_applied.push((output_id, cursor.clone()));
                }
                let key = (scope.to_owned(), 0);
                let Some(screen) = self.screens.get(output_id) else {
                    #[cfg(test)]
                    {
                        out.cursor = None;
                        out.cursor_hidden = true;
                        out.custom_cursor_hash = Some(key);
                        return true;
                    }
                    #[cfg(not(test))]
                    return false;
                };
                if !out.cursor_hidden {
                    screen.window.set_cursor_visible(false);
                    out.cursor_hidden = true;
                }
                out.cursor = None;
                out.custom_cursor_hash = Some(key);
                true
            }
            glyph_port::PaneCursor::Image(img) => {
                if img.width == 0 || img.height == 0 {
                    return self.set_output_pane_cursor(
                        event_loop,
                        output_id,
                        scope,
                        &glyph_port::PaneCursor::Hidden,
                        None,
                    );
                }
                let eff_hash = hash_override.unwrap_or_else(|| img.content_hash()).max(1);
                let Some(out) = self.outputs.get_mut(&output_id) else {
                    return false;
                };
                if out
                    .custom_cursor_hash
                    .as_ref()
                    .is_some_and(|(h, cur)| h == scope && *cur == eff_hash)
                {
                    return false;
                }
                #[cfg(test)]
                {
                    self.remote_cursor_applied
                        .push((output_id, scope.to_owned(), eff_hash));
                    self.pane_cursor_applied.push((output_id, cursor.clone()));
                }
                let key = (scope.to_owned(), eff_hash);
                let Some(screen) = self.screens.get(output_id) else {
                    #[cfg(test)]
                    {
                        out.cursor = None;
                        out.cursor_hidden = false;
                        out.custom_cursor_hash = Some(key);
                        return true;
                    }
                    #[cfg(not(test))]
                    return false;
                };
                let custom = if let Some(cached) = self.remote_custom_cursors.get(&key) {
                    Some(cached)
                } else if let Some(el) = event_loop {
                    winit::window::CustomCursor::from_rgba(
                        img.rgba.clone(),
                        img.width,
                        img.height,
                        img.hotspot.0,
                        img.hotspot.1,
                    )
                    .ok()
                    .map(|src| {
                        let cc = el.create_custom_cursor(src);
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
                true
            }
        }
    }

    pub(super) fn set_output_remote_cursor(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
        output_id: OutputId,
        host: &str,
        shape: &crate::media::RemoteCursorShape,
    ) -> bool {
        if shape.width == 0 || shape.height == 0 {
            return self.set_output_pane_cursor(
                event_loop,
                output_id,
                host,
                &glyph_port::PaneCursor::Hidden,
                None,
            );
        }
        let cursor = glyph_port::PaneCursor::Image(glyph_port::CursorImage {
            width: shape.width,
            height: shape.height,
            hotspot: (shape.hotspot_x, shape.hotspot_y),
            rgba: shape.rgba.clone(),
        });
        self.set_output_pane_cursor(event_loop, output_id, host, &cursor, Some(shape.hash))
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
            WindowEvent::Ime(Ime::Commit(text)) => self.on_ime_commit(event_loop, output_id, text),
            WindowEvent::Ime(Ime::Preedit(text, cursor)) => {
                self.on_ime_preedit(output_id, text, cursor);
            }
            WindowEvent::Ime(Ime::Disabled) => {
                self.on_ime_preedit(output_id, String::new(), None);
            }
            WindowEvent::Resized(new_size) => {
                if let Some(wid) = window_id {
                    self.on_output_resized(wid, new_size, None);
                }
            }
            WindowEvent::Moved(pos) => {
                self.screens.refresh_output_rate(output_id);
                if self.screens.reapply_traffic_lights_for_output(output_id) {
                    self.screens.mark_redraw(output_id);
                }
                let scale = self
                    .screens
                    .get(output_id)
                    .map(|s| f64::from(s.scale_factor))
                    .or_else(|| {
                        self.wm
                            .outputs
                            .get(&output_id)
                            .map(|o| f64::from(o.scale_factor))
                    })
                    .unwrap_or(1.0)
                    .max(0.25);
                let logical_pos = pos.to_logical::<i32>(scale);
                let next_pos = (logical_pos.x, logical_pos.y);
                let moved = self
                    .outputs
                    .get_mut(&output_id)
                    .is_some_and(|out| out.outer_position.replace(next_pos) != Some(next_pos));
                if moved {
                    self.mark_state_dirty();
                }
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
                if self.settings_open_on(output_id)
                    && self.settings.handle_modifiers(self.modifiers.modifiers())
                {
                    self.screens.mark_redraw(output_id);
                }
                self.refresh_hovered_terminal_link_from_cursor();
            }
            WindowEvent::KeyboardInput { event, .. } => {
                self.on_key(event_loop, output_id, &event);
            }
            WindowEvent::CursorMoved { position, .. } => {
                if let Some(wid) = window_id {
                    self.on_cursor_moved(event_loop, output_id, wid, (position.x, position.y));
                }
            }
            WindowEvent::CursorLeft { .. } => {
                if self.pointer_output == Some(output_id) {
                    self.pointer_output = None;
                }
                self.alt_orbit_drag = None;
                self.clear_hovered_terminal_link();
                self.leave_hover();
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if let Some(wid) = window_id {
                    let pressed = state == ElementState::Pressed;
                    let btn = mouse_button_from_winit(button);
                    self.on_mouse_button(event_loop, output_id, wid, pressed, btn);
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

        self.sync_capture_state();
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
        let closed_had_os_focus = self
            .screens
            .output_for_window(window_id)
            .is_some_and(|out| self.app_os_focused_output == Some(out));
        if let Some(closed_out) = self.screens.close_window(window_id) {
            self.forget_output(closed_out);
            if !closing_last {
                self.mark_state_dirty();
                if closed_had_os_focus {
                    if let Some(surviving) = self
                        .wm
                        .seat
                        .active_output
                        .or_else(|| self.screens.output_ids().first().copied())
                    {
                        if !self.screens.focus_output_window(surviving) {
                            let _ = self.screens.request_attention_for_output(surviving);
                        }
                    }
                }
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

    pub(super) fn on_focus_gained(&mut self, output_id: OutputId) {
        self.app_os_focused_output = Some(output_id);
        self.macos_caps_monitor.reset();
        let prev_focus = self.wm.seat.keyboard_focus;
        self.wm.dispatch(WmAction::FocusOutput(output_id));
        self.drain_wm_effects();
        if self.screens.reapply_traffic_lights_for_output(output_id) {
            self.screens.mark_redraw(output_id);
        }
        if self.booted {
            self.refresh_groups();
        }
        if let Some(cb) = self.clipboard.as_ref() {
            cb.request_host_sync();
        }
        // Only send Focus(true) explicitly when keyboard_focus did not change (e.g. returning from
        // an external OS app), preventing duplicate Focus(true) after FocusChanged already sent it.
        if self.wm.seat.keyboard_focus == prev_focus {
            self.send_focus_to_focused_window(true);
        }
        self.sync_capture_state();
    }

    /// Losing focus ends every hold on `output_id`, and clears global app-level focus/keys ONLY
    /// when `output_id` is still the OS-focused Stage window (preventing an out-of-order
    /// `Focused(false)` on Window 1 from clobbering a newly focused Window 2).
    pub(super) fn on_focus_lost(&mut self, output_id: OutputId) {
        if self.context_menu.output() == Some(output_id) {
            self.context_capture = None;
            self.close_context_menu();
        }
        if self.pointer_output == Some(output_id) {
            self.pointer_output = None;
            self.leave_hover();
        }
        if self
            .hovered_link
            .as_ref()
            .is_some_and(|h| h.output_id == output_id)
        {
            self.clear_hovered_terminal_link();
        }
        if self.alt_orbit_drag.is_some_and(|(o, _)| o == output_id) {
            self.alt_orbit_drag = None;
        }
        if self.drag.active_output() == Some(output_id) {
            let _ = self.cancel_window_drag();
        }
        let (_, dock_committed) = self.dock_for_mut(output_id).map_or(
            (false, false),
            crate::dock::DockController::clear_interaction,
        );
        if dock_committed {
            self.commit_dock_config_for(output_id);
            self.drain_wm_effects();
        }
        if self.settings_open_on(output_id) && self.settings.on_blur() {
            self.screens.mark_redraw(output_id);
        }
        if self.guide_open_on(output_id) && self.guide.on_blur() {
            self.screens.mark_redraw(output_id);
        }
        if self.viewer_open_on(output_id) && self.viewer.on_blur() {
            self.screens.mark_redraw(output_id);
        }
        self.set_output_cursor(output_id, CursorIcon::Default);

        if self.app_os_focused_output == Some(output_id) {
            self.app_os_focused_output = None;
            self.modifiers.clear();
            self.swallowed_keys.clear();
            self.key_press_window.clear();
            self.left_mouse_down = false;
            self.link_click_captured = false;
            self.perf_hud_pointer_captured = false;
            self.empty_cue_pointer_captured = false;
            self.template_pointer_captured = false;
            self.spawn_modal_pointer_captured = false;
            if self.kill_arm.cancel() {
                self.screens.mark_redraw_all();
            }
            self.wayland.release_all_keys();
            self.clear_active_ime_preedit();
            self.send_focus_to_focused_window(false);
            self.sync_capture_state();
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
        self.sync_dock_layer_for_output(out_id);
        if !logical_unchanged {
            self.mark_state_dirty();
        }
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

    /// Clear hover so the window that had it gets a leave event.
    pub(super) fn leave_hover(&mut self) {
        self.clear_hovered_terminal_link();
        let mut unhovered = false;
        for out in self.outputs.values_mut() {
            unhovered |= out.dock.set_hovered(None);
            if out.minimap_hovered_ws.take().is_some() {
                unhovered = true;
            }
            if out.overview_hovered_empty_ws.take().is_some() {
                unhovered = true;
            }
        }
        if unhovered {
            self.screens.mark_redraw_all();
        }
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
