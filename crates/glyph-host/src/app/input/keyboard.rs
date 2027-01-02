//! Keyboard event routing, IME commit delivery, overlay key dispatch, and focused surface
//! input forwarding.

use std::time::Instant;

use glyph_port::{CompositorMessage, Modifiers, SurfaceInput};
use glyph_wm::{OutputId, SurfaceId};
use winit::event::KeyEvent;
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::CursorIcon;

use super::route::{route_key, KeyRoute, KeyView};
use crate::app::StageApp;
use crate::input::KeyParts;
use crate::providers::HostProvider;

/// Per-event immutable keyboard context shared across [`StageApp::apply_key_route`].
struct KeyDispatchCtx<'a> {
    event_loop: Option<&'a ActiveEventLoop>,
    output_id: OutputId,
    event: &'a KeyParts,
    code: Option<KeyCode>,
    pressed: bool,
    mods: Modifiers,
}

fn physical_key_code(physical_key: PhysicalKey) -> Option<KeyCode> {
    match physical_key {
        PhysicalKey::Code(c) => Some(c),
        PhysicalKey::Unidentified(_) => None,
    }
}

impl StageApp {
    pub(in crate::app) fn route_surface_events(
        &mut self,
        events: Vec<(SurfaceId, SurfaceInput)>,
    ) -> bool {
        let mut dirty_ui_surfaces = Vec::new();
        for (surface, event) in events {
            if let Some(provider) = self.providers.get_mut(&surface) {
                provider
                    .as_provider_mut()
                    .handle_message(CompositorMessage::Input { surface, event });
                match provider {
                    HostProvider::AgentChat(chat) if chat.is_dirty() => {
                        dirty_ui_surfaces.push(surface);
                    }
                    HostProvider::RemoteMedia(media) if media.is_ui_dirty() => {
                        dirty_ui_surfaces.push(surface);
                    }
                    _ => {}
                }
            }
        }
        let mut changed = self.drain_terminal_side_effects();
        for surface in dirty_ui_surfaces {
            changed |= self.mark_surface_output_if_shown(surface);
        }
        if self.drain_agent_chat_commands() {
            changed = true;
        }
        if self.drain_remote_media_actions() {
            changed = true;
        }
        changed
    }

    /// Route a focused key [`SurfaceInput`] to the keyboard-focused surface (applying the
    /// effective macOS `OptionAsAlt` setting for terminals) and drain terminal side effects.
    /// Returns `true` when a local visual mutation (such as clearing a selection on typing)
    /// marked a shown output dirty.
    pub(in crate::app) fn route_focused_key_input(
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
    /// keyboard-focused surface as [`SurfaceInput::ImeCommit`] and drain terminal side effects.
    /// Returns `true` when a local visual mutation marked a shown output dirty.
    pub(in crate::app) fn route_ime_text(&mut self, _output_id: OutputId, text: String) -> bool {
        if text.is_empty() {
            return false;
        }
        let Some(win_id) = self.wm.seat.keyboard_focus else {
            return false;
        };
        let Some(surface) = self.wm.windows.get(&win_id).map(|w| w.surface) else {
            return false;
        };
        if self.ime_preedit_active_surface == Some(surface) {
            self.ime_preedit_active_surface = None;
        }
        self.route_surface_events(vec![(surface, SurfaceInput::ImeCommit { text })])
    }

    /// Forward an in-progress OS IME preedit string (or empty clear) to the currently focused
    /// surface when no Stage modal owns text input on `output_id`.
    pub(in crate::app) fn on_ime_preedit(
        &mut self,
        output_id: OutputId,
        text: String,
        cursor: Option<(usize, usize)>,
    ) {
        if self.context_menu.is_open() && self.context_menu.output() == Some(output_id) {
            self.clear_active_ime_preedit();
            return;
        }
        if self.palette_open_on(output_id)
            || self.spawn_modal_open_on(output_id)
            || (self.viewer_open_on(output_id) && self.viewer.is_search_focused())
            || (self.guide_open_on(output_id) && self.guide.is_search_focused())
            || self.settings_open_on(output_id)
        {
            self.clear_active_ime_preedit();
            return;
        }
        let Some(win_id) = self.wm.seat.keyboard_focus else {
            self.clear_active_ime_preedit();
            return;
        };
        let Some(surface) = self.wm.windows.get(&win_id).map(|w| w.surface) else {
            self.clear_active_ime_preedit();
            return;
        };
        if self
            .ime_preedit_active_surface
            .is_some_and(|prev| prev != surface)
        {
            self.clear_active_ime_preedit();
        }
        let clamped_cursor = cursor.map(|(a, b)| {
            (
                a.min(u32::MAX as usize) as u32,
                b.min(u32::MAX as usize) as u32,
            )
        });
        if text.is_empty() {
            if self.ime_preedit_active_surface.take() == Some(surface) {
                self.route_surface_events(vec![(
                    surface,
                    SurfaceInput::ImePreedit {
                        text: String::new(),
                        cursor: None,
                    },
                )]);
            }
            return;
        }
        self.ime_preedit_active_surface = Some(surface);
        self.route_surface_events(vec![(
            surface,
            SurfaceInput::ImePreedit {
                text,
                cursor: clamped_cursor,
            },
        )]);
    }

    /// Clear any active IME preedit composition on the surface that last received one (called on
    /// focus switch, blur, or modal open so stale underlines never stick).
    pub(in crate::app) fn clear_active_ime_preedit(&mut self) {
        let Some(surface) = self.ime_preedit_active_surface.take() else {
            return;
        };
        if self.providers.contains_key(&surface) {
            self.route_surface_events(vec![(
                surface,
                SurfaceInput::ImePreedit {
                    text: String::new(),
                    cursor: None,
                },
            )]);
        }
    }

    pub(super) fn on_ime_commit(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
        output_id: OutputId,
        text: String,
    ) {
        // The context menu is modal on its output: composed text never reaches windows under it.
        if text.is_empty()
            || (self.context_menu.is_open() && self.context_menu.output() == Some(output_id))
        {
            return;
        }
        if self.palette_open_on(output_id) {
            let outcome = self.palette.handle_text(&text);
            self.apply_palette_outcome(event_loop, output_id, outcome);
            return;
        }
        if self.spawn_modal_open_on(output_id) {
            let outcome = self.spawn_modal.insert_text(&text);
            self.apply_spawn_modal_outcome(outcome);
            return;
        }
        if self.viewer_open_on(output_id) && self.viewer.is_search_focused() {
            let outcome = self.viewer.handle_text(&text);
            self.apply_viewer_outcome(output_id, outcome);
            return;
        }
        if self.guide_open_on(output_id) && self.guide.is_search_focused() {
            let outcome = self.guide.handle_text(&text);
            self.apply_guide_outcome(output_id, outcome);
            return;
        }
        if self.settings_open_on(output_id) && self.settings.is_recording() {
            return;
        }
        if self.settings_open_on(output_id) {
            let outcome = self.settings.handle_text(&text);
            self.apply_settings_outcome(outcome);
            return;
        }
        self.route_ime_text(output_id, text);
    }

    pub(super) fn on_key(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
        output_id: OutputId,
        event: &KeyEvent,
    ) {
        self.on_key_parts(event_loop, output_id, &KeyParts::from_event(event));
    }

    /// Route one key from its parts: a real `KeyEvent`'s ([`Self::on_key`]) or a synthetic
    /// key's (`app/input/inject.rs`). Everything a key does starts here.
    pub(in crate::app) fn on_key_parts(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
        output_id: OutputId,
        event: &KeyParts,
    ) {
        let pressed = event.pressed();
        self.modifiers
            .on_key_event(event.physical_key, &event.logical_key, pressed);
        let mods = self.modifiers.modifiers();
        let code = physical_key_code(event.physical_key);
        if code.is_some_and(crate::keybinds::is_modifier_keycode) {
            self.refresh_hovered_terminal_link_from_cursor();
        }
        let view = self.build_key_view(output_id, event, code, pressed, mods);
        let (route, dismiss_notice) = route_key(&view);
        if dismiss_notice {
            self.dismiss_transient_notice_on_user_action();
        }
        // A key Stage takes on press is remembered so its release and repeats never leak.
        if route.swallows_press() && pressed {
            // Not a modifier: it may be held into the next window, which then needs its release.
            if let Some(c) = code.filter(|&c| !crate::keybinds::is_modifier_keycode(c)) {
                self.swallowed_keys.insert(c);
            }
        }
        let ctx = KeyDispatchCtx {
            event_loop,
            output_id,
            event,
            code,
            pressed,
            mods,
        };
        self.apply_key_route(&ctx, route);
        self.sync_capture_state();
    }

    pub(super) fn build_key_view(
        &self,
        output_id: OutputId,
        event: &KeyParts,
        code: Option<KeyCode>,
        pressed: bool,
        mods: Modifiers,
    ) -> KeyView {
        let palette_open = self.palette_open_on(output_id);
        let spawn_modal_open = self.spawn_modal_open_on(output_id);
        let viewer_open = self.viewer_open_on(output_id);
        let guide_open = self.guide_open_on(output_id);
        let settings_open = self.settings_open_on(output_id);
        let viewer_search = viewer_open && self.viewer.is_search_focused();
        let guide_search = guide_open && self.guide.is_search_focused();
        let settings_search = settings_open && self.settings.is_search_focused();
        let viewer_blocked_by_other_search = !viewer_search && (guide_search || settings_search);
        let guide_blocked_by_settings_search = !guide_search && settings_search;
        let ui_text_focused = self.active_ui_text_target_on(output_id).is_some();
        let input_captured = self.active_capture_on(output_id).is_some();
        let is_capture_toggle = input_captured
            && code.is_some_and(|c| {
                self.keybinds
                    .effective_capture_release_chord()
                    .matches(c, mods)
            });
        let looked_up = code.and_then(|c| self.keybinds.lookup_command(c, mods));
        let keybind = looked_up
            .filter(|cmd| self.should_intercept_keybind_on(output_id, cmd, ui_text_focused));
        let focus = self.wm.seat.keyboard_focus;
        let press_window = code.and_then(|c| self.key_press_window.get(&c).copied());
        KeyView {
            pressed,
            repeat: event.repeat,
            code,
            mods,
            swallowed: code.is_some_and(|c| self.swallowed_keys.contains(&c)),
            palette_open,
            spawn_modal_open,
            rename_open: palette_open && self.palette.rename_prompt().is_some(),
            context_menu_open: self.context_menu.is_open()
                && self.context_menu.output() == Some(output_id),
            viewer_open,
            viewer_key: viewer_open
                && !viewer_blocked_by_other_search
                && self
                    .viewer
                    .handles_key(code, &event.logical_key, event.text.as_deref(), mods),
            guide_open,
            guide_key: guide_open
                && !guide_blocked_by_settings_search
                && self
                    .guide
                    .handles_key(code, &event.logical_key, event.text.as_deref(), mods),
            settings_open,
            settings_recording: settings_open && self.settings.is_recording(),
            settings_editing_text: settings_open && self.settings.is_editing_text(),
            settings_search_key: settings_open
                && self.settings.handles_search_key(
                    code,
                    &event.logical_key,
                    event.text.as_deref(),
                    mods,
                ),
            ui_text_focused,
            kill_armed: self.kill_arm.is_active(Instant::now()),
            dock_dragging: self
                .dock_for(output_id)
                .is_some_and(crate::dock::DockController::is_dragging),
            window_dragging: self.drag.is_active(),
            keybind,
            focus_moved_since_press: press_window.is_some_and(|w| focus != Some(w)),
            focused_has_press: press_window.is_some_and(|w| focus == Some(w)),
            input_captured,
            is_capture_toggle,
        }
    }

    fn apply_key_route(&mut self, ctx: &KeyDispatchCtx<'_>, route: KeyRoute) {
        let KeyDispatchCtx {
            event_loop,
            output_id,
            event,
            code,
            pressed,
            mods,
        } = *ctx;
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
                let input = event.to_surface_input(mods);
                self.context_menu_key(output_id, &input);
            }
            KeyRoute::UiTextEdit(chord) => {
                if pressed {
                    self.handle_ui_text_chord(output_id, chord);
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
                if self
                    .dock_for_mut(output_id)
                    .is_some_and(crate::dock::DockController::cancel_drag_revert)
                {
                    self.sync_dock_layer_for_output(output_id);
                    self.drain_wm_effects();
                }
                self.set_output_cursor(output_id, CursorIcon::Default);
                self.screens.mark_redraw(output_id);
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
                    let input = event.to_surface_input(mods);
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
                // Remember which window got each press so its repeats never follow focus.
                match (code, pressed, event.repeat) {
                    (Some(c), true, false) => {
                        // A fresh press that reached a window was not swallowed: clear any stale
                        // entry (e.g. a late release-chord callback after its key-up already ran).
                        self.swallowed_keys.remove(&c);
                        match self.wm.seat.keyboard_focus {
                            Some(w) => {
                                self.key_press_window.insert(c, w);
                            }
                            None => {
                                self.key_press_window.remove(&c);
                            }
                        }
                    }
                    (Some(c), false, _) => {
                        self.key_press_window.remove(&c);
                        self.swallowed_keys.remove(&c);
                    }
                    _ => {}
                }
                if pressed
                    && self.active_capture_on(output_id).is_some()
                    && !code.is_some_and(crate::keybinds::is_modifier_keycode)
                {
                    self.dismiss_capture_banner_on_discrete_input(output_id);
                }
                let input = event.to_surface_input(mods);
                self.route_focused_key_input(output_id, input);
            }
        }
    }

    /// Hand a key press to the floating File Viewer modal.
    fn viewer_key(&mut self, output_id: OutputId, event: &KeyParts) {
        let code = physical_key_code(event.physical_key);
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
        self.apply_viewer_outcome(output_id, outcome);
    }

    /// Hand a key press to the floating Guide window.
    fn guide_key(&mut self, output_id: OutputId, event: &KeyParts) {
        let code = physical_key_code(event.physical_key);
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
        self.apply_guide_outcome(output_id, outcome);
    }

    /// Hand a key to the Settings window as a press (`pressed`) or release.
    fn settings_key(&mut self, event: &KeyParts, pressed: bool) {
        let code = physical_key_code(event.physical_key);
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
}
