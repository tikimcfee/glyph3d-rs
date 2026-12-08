//! Keyboard input: keys and chords, IME composition, the macOS Option key,
//! and window focus.

use std::time::Instant;

use wall_core::config::OptionAsAlt;
use wall_core::input::{KeyEvent, Mods, Platform};
use wall_core::keymap::FieldFocus;
#[cfg(feature = "egui-ui")]
use wall_core::keymap::KeyDecision;
use wall_core::wall::{screen_lookup, Wall, WallFrame as Described};
use winit::dpi::{LogicalPosition, LogicalSize};
use winit::event::Ime;
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::ModifiersState;

use super::App;

/// Whether `key` is a wall-level chord that must bypass a focused panel search box
/// (`SettingsPanel`, `HelpPanel`, `Palette`) when no context menu is open.
pub(super) fn chord_bypasses_panel_input(platform: Platform, key: &KeyEvent) -> bool {
    if wall_core::chord::focus_history_dir(key).is_some()
        || wall_core::chord::group_cycle_dir(key).is_some()
    {
        return true;
    }
    if !wall_core::chord::is_chord(platform, key) {
        return false;
    }
    // On macOS, `⌘A` (Select All), `⌘X` (Cut), and `⌘+Arrow` (line start/end) belong
    // to a focused `egui::TextEdit` search/input box (`WallKeys.js` `inField` rule).
    if matches!(platform, Platform::Mac)
        && matches!(
            key.code.as_str(),
            "KeyA" | "KeyX" | "ArrowLeft" | "ArrowRight" | "ArrowUp" | "ArrowDown"
        )
    {
        return false;
    }
    wall_core::keymap::KEYMAP.iter().any(|c| c.code == key.code)
        || matches!(key.code.as_str(), "KeyQ" | "F1")
}

/// Whether `code` (a W3C `KeyboardEvent.code`) names a modifier key.
fn is_modifier_code(code: &str) -> bool {
    matches!(
        code,
        "ShiftLeft"
            | "ShiftRight"
            | "ControlLeft"
            | "ControlRight"
            | "AltLeft"
            | "AltRight"
            | "MetaLeft"
            | "MetaRight"
            | "CapsLock"
            | "Fn"
    )
}

/// How long a key sent to a terminal waits for its echo before the wall draws
/// a frame anyway (a program that does not echo, or a key whose effect is
/// elsewhere): a refresh and a half at 60 Hz.
const KEY_ECHO_FALLBACK: std::time::Duration = std::time::Duration::from_millis(24);

impl App {
    pub(super) fn sync_macos_option_as_alt(&mut self) {
        #[cfg(target_os = "macos")]
        {
            use winit::platform::macos::{OptionAsAlt as WinitOptAlt, WindowExtMacOS};
            let Some(g) = &self.gfx else { return };
            let ui_text_focus = {
                #[cfg(feature = "egui-ui")]
                {
                    self.wall
                        .as_ref()
                        .is_some_and(|w| self.panels.wants_keyboard(w))
                        || self
                            .agents
                            .as_ref()
                            .is_some_and(|_| self.agent_panel_state.wants_keyboard)
                        || g.ui
                            .as_ref()
                            .is_some_and(|ui| ui.context().egui_wants_keyboard_input())
                }
                #[cfg(not(feature = "egui-ui"))]
                {
                    false
                }
            };
            let want = match self.wall.as_ref().map(|w| w.config().option_as_alt) {
                Some(OptionAsAlt::True) if !ui_text_focus => WinitOptAlt::Both,
                _ => WinitOptAlt::None,
            };
            if self.macos_option_as_alt != Some(want) {
                g.window.set_option_as_alt(want);
                self.macos_option_as_alt = Some(want);
            }
        }
    }

    pub(super) fn active_ime_preedit(&self) -> Option<&str> {
        self.script_ime_preedit
            .as_deref()
            .or(self.ime_preedit.as_deref())
    }

    fn focused_accepts_terminal_input(&self) -> bool {
        self.wall.as_ref().is_some_and(|wall| {
            wall.model()
                .focused_id()
                .is_some_and(|id| wall.model().accepts_terminal_input(id))
        })
    }

    fn is_ime_composing(&self) -> bool {
        self.active_ime_preedit().is_some() && self.focused_accepts_terminal_input()
    }

    pub(super) fn sync_ime_cursor_area(&mut self, described: &Described) {
        // On Wayland (`zwp_text_input_v3`), `set_ime_cursor_area` sends `text_input.commit()`,
        // whose `done` reply without a new `preedit_string` makes winit emit `Ime::Preedit("", None)`
        // and abort an active composition. Defer cursor-rect updates until composition finishes.
        if self.is_ime_composing() {
            return;
        }
        let (Some(g), Some(terms)) = (&self.gfx, &self.terms) else {
            return;
        };
        #[cfg(feature = "egui-ui")]
        if g.ui
            .as_ref()
            .is_some_and(|ui| ui.context().egui_wants_keyboard_input())
        {
            return;
        }
        let Some(focused) = described.terminals.iter().find(|t| t.focused) else {
            return;
        };
        let Some(screen) = terms.screen(&focused.id) else {
            return;
        };
        let metrics = g.renderer.metrics();
        let (cursor_tl, cell_size) = super::frame::ime_preedit_geometry(
            focused,
            screen.cursor.col,
            screen.cursor.row,
            g.cell_scale,
            metrics.cell_width,
            metrics.cell_height,
        );
        let cursor_world = wall_core::geom::Rect {
            min_x: f64::from(cursor_tl.x),
            min_y: f64::from(cursor_tl.y - cell_size.y),
            max_x: f64::from(cursor_tl.x + cell_size.x),
            max_y: f64::from(cursor_tl.y),
        };
        let sb = described.camera.to_screen_box(
            cursor_world,
            described.viewport.w,
            described.viewport.h,
        );
        let cw = (sb.right - sb.left).max(1.0);
        let ch = (sb.bottom - sb.top).max(1.0);
        let cx = sb.left.clamp(0.0, described.viewport.w.max(1.0));
        let cy = sb.top.clamp(0.0, described.viewport.h.max(1.0));
        let area = (
            cx.round() as i32,
            cy.round() as i32,
            cw.round().max(1.0) as u32,
            ch.round().max(1.0) as u32,
        );
        if self.last_ime_area != Some(area) {
            self.last_ime_area = Some(area);
            g.window.set_ime_cursor_area(
                LogicalPosition::new(f64::from(area.0), f64::from(area.1)),
                LogicalSize::new(f64::from(area.2), f64::from(area.3)),
            );
        }
    }

    pub(super) fn key_input(&mut self, key: KeyEvent) {
        if self.is_ime_composing() && key.pressed {
            return;
        }
        let host_chord = wall_core::chord::chord_mods(Platform::host());
        // Quitting is the window's, not the wall's (Command+Q on macOS, Ctrl+Alt+Q elsewhere).
        if key.pressed && !key.repeat && key.code == "KeyQ" && key.mods == host_chord {
            self.quit = true;
            return;
        }
        #[cfg(feature = "egui-ui")]
        if key.pressed && !key.repeat && key.code == "F1" && key.mods == host_chord {
            self.hud_open = !self.hud_open;
            self.redraw();
            return;
        }
        let now_ms = self.now_ms();
        let (Some(wall), Some(terms)) = (&mut self.wall, &self.terms) else {
            return;
        };
        wall.set_now_ms(now_ms);
        #[cfg(feature = "egui-ui")]
        if key.pressed && key.code == "Escape" && !key.mods.ctrl && !key.mods.alt && !key.mods.meta
        {
            if self.panels.close_open_on_escape(wall) {
                self.apply_effects();
                self.sync_macos_option_as_alt();
                self.redraw();
                return;
            }
            if self.hud_open {
                self.hud_open = false;
                self.redraw();
                return;
            }
        }
        let bypass_panel_focus = wall.menu().is_none()
            && chord_bypasses_panel_input(Platform::host(), &key)
            && !matches!(key.code.as_str(), "BracketLeft" | "BracketRight")
            && wall_core::chord::group_cycle_dir(&key).is_none();
        let saved_focus = bypass_panel_focus.then(|| {
            // Non-text-editing wall chords (`⌘,`, `⌘/`, `⌘K`, `⌘B`, `⌘S`, `⌘\`, `⌘D`, …)
            // execute even while a panel search field is active.
            let cur = if wall.palette_open() {
                FieldFocus::Input
            } else {
                FieldFocus::None
            };
            wall.set_field_focus(FieldFocus::None);
            cur
        });
        let lookup = screen_lookup(|id| terms.screen(id));
        let had_selection = |w: &Wall, id: &str| w.terminal(id).is_some_and(|t| t.has_selection);
        let selected_before = wall
            .model()
            .focused_id()
            .is_some_and(|id| had_selection(wall, id));
        let decision = wall.key(&key, &lookup);
        // A key that only goes to a terminal changes nothing the wall draws until
        // the program answers; drawing now would put a frame without the echo in
        // the swap chain, and the echo's frame would wait a refresh behind it.
        // A plain key's release changes nothing drawn either (a close-hold's end
        // does, and a modifier can change what a hovered link looks like).
        let quiet_release = !key.pressed
            && !decision.releases_close_hold()
            && !matches!(
                decision,
                wall_core::keymap::KeyDecision::Chord { .. }
                    | wall_core::keymap::KeyDecision::Copy { .. }
                    | wall_core::keymap::KeyDecision::Palette
            )
            && !is_modifier_code(&key.code);
        let echo_draws = (matches!(
            &decision,
            wall_core::keymap::KeyDecision::TerminalKey { .. }
        ) && !selected_before)
            || quiet_release;
        if let Some(prev) = saved_focus {
            if prev != FieldFocus::None && wall.palette_open() {
                wall.set_field_focus(prev);
            }
        }
        #[cfg(feature = "egui-ui")]
        if matches!(
            decision,
            KeyDecision::Chord {
                blur_field: true,
                ..
            }
        ) {
            self.panels.blur_docked_inputs();
            if let Some(ui) = self.gfx.as_ref().and_then(|g| g.ui.as_ref()) {
                ui.surrender_focus();
            }
        }
        #[cfg(not(feature = "egui-ui"))]
        let _ = decision;
        self.apply_effects();
        self.sync_macos_option_as_alt();
        if echo_draws {
            let at = Instant::now() + KEY_ECHO_FALLBACK;
            self.key_echo_at = Some(self.key_echo_at.map_or(at, |d| d.min(at)));
        } else {
            self.redraw();
        }
    }

    pub(super) fn key(&mut self, ev: &winit::event::KeyEvent, event_loop: &ActiveEventLoop) {
        let opt_alt = self
            .wall
            .as_ref()
            .map_or(OptionAsAlt::Auto, |w| w.config().option_as_alt);
        let key = crate::keys::key_event(ev, self.modifiers, opt_alt);
        self.key_input(key);
        if self.quit {
            event_loop.exit();
        }
    }

    pub(super) fn ime(&mut self, ime: &Ime) {
        match ime {
            Ime::Enabled => {}
            Ime::Preedit(text, _) => {
                let next = (!text.is_empty() && self.focused_accepts_terminal_input())
                    .then(|| text.clone());
                if self.ime_preedit != next {
                    self.ime_preedit = next;
                    self.redraw();
                }
            }
            Ime::Commit(text) => {
                self.ime_preedit = None;
                self.ime_commit(text);
            }
            Ime::Disabled => {
                if self.ime_preedit.take().is_some() {
                    self.redraw();
                }
            }
        }
    }

    pub(super) fn ime_commit(&mut self, text: &str) {
        let cleaned: String = text.chars().filter(|c| !c.is_control()).collect();
        if cleaned.is_empty() {
            return;
        }
        let (Some(wall), Some(terms)) = (&mut self.wall, &self.terms) else {
            return;
        };
        let lookup = screen_lookup(|id| terms.screen(id));
        let mut rest = cleaned.as_str();
        while !rest.is_empty() {
            let mut end = rest.len().min(4096);
            while end > 0 && !rest.is_char_boundary(end) {
                end -= 1;
            }
            let chunk = &rest[..end];
            rest = &rest[end..];
            let key_name = match chunk {
                "Shift" | "Control" | "Alt" | "Meta" | "AltGraph" | "CapsLock" | "NumLock"
                | "ScrollLock" | "Fn" | "FnLock" | "Hyper" | "Super" | "Symbol" | "SymbolLock"
                | "Dead" | "Process" | "Unidentified" | "Escape" => " ".to_string(),
                other => other.to_string(),
            };
            let ev = KeyEvent {
                code: String::new(),
                key: key_name,
                text: Some(chunk.to_string()),
                mods: Mods::default(),
                repeat: false,
                pressed: true,
            };
            let _ = wall.key(&ev, &lookup);
        }
        self.apply_effects();
        self.redraw();
    }

    pub(super) fn focused(&mut self, focused: bool) {
        self.win.set_window_focused(focused);
        if !focused {
            self.modifiers = ModifiersState::empty();
            self.ime_preedit = None;
            self.hovered_files.clear();
            self.pressed_scrollback_pill = None;
            self.pressed_conn_action = None;
            self.hovered_conn_action = None;
            self.script_ime_preedit = None;
            self.buttons = 0;
            if let Some(wall) = &mut self.wall {
                wall.blur();
            }
            self.apply_effects();
            self.redraw();
        } else {
            if let Some(g) = &self.gfx {
                g.window.set_ime_allowed(true);
            }
            self.sync_macos_option_as_alt();
            self.redraw();
        }
    }
}
