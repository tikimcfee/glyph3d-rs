//! Synthetic input (`stagectl input`, `ControlCommand::Input`): pointer moves, buttons, the
//! wheel, keys and committed text, made into the events winit would deliver and handed to
//! [`StageApp::handle_window_event_for_output`], the entry real window events take. Nothing
//! here calls what an event ends up doing.
//!
//! A key is the one exception in form, not in route: `winit::event::KeyEvent` cannot be built
//! outside winit, so a synthetic key enters at [`StageApp::on_key_parts`], which is all the
//! `KeyboardInput` arm does with a real one, between the same two calls around it.
//!
//! Off unless Stage was started with `--stage-allow-input-injection`: a synthetic key reaches
//! the focused terminal as a typed one does.

use glam::Vec2;
use glyph_port::{
    InputAt, InputButton, InputEvent, KeyAction, Modifiers, ScrollUnit, INPUT_INJECTION_FLAG,
    INPUT_MOD_ALT, INPUT_MOD_CTRL, INPUT_MOD_SHIFT, INPUT_MOD_SUPER,
};
use glyph_wm::OutputId;
use winit::dpi::PhysicalPosition;
use winit::event::{
    DeviceId, ElementState, Ime, MouseButton as WinitMouseButton, MouseScrollDelta, TouchPhase,
    WindowEvent,
};
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, NativeKey, PhysicalKey, SmolStr};
use winit::window::WindowId as WinitWindowId;

use super::AcquireRetryInput;
use crate::app::elements::UiElement;
use crate::app::StageApp;
use crate::input::KeyParts;
use crate::keybinds::{keycode_display_name, parse_keycode_name};
use crate::StageModKey;

/// A chord to type: the modifiers to hold and the key, if any, to strike under them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) struct InputChord {
    pub(in crate::app) mods: Modifiers,
    pub(in crate::app) code: Option<KeyCode>,
}

/// One step of typing a chord.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) enum Stroke {
    /// A key going down or up.
    Key(KeyParts),
    /// The window system's report of the modifiers now held, as it follows a modifier key.
    Modifiers(ModifiersState),
}

/// Which modifier a chord token names; `Mod` is the Stage's own WM modifier.
fn modifier_token(tok: &str, wm_mod: StageModKey) -> Option<Modifiers> {
    let none = Modifiers::default();
    Some(match tok.to_ascii_lowercase().as_str() {
        "ctrl" | "control" => Modifiers { ctrl: true, ..none },
        "alt" | "option" | "opt" => Modifiers { alt: true, ..none },
        "shift" => Modifiers {
            shift: true,
            ..none
        },
        "super" | "meta" | "cmd" | "command" | "logo" | "win" => Modifiers {
            super_key: true,
            ..none
        },
        "mod" => match wm_mod {
            StageModKey::Super => Modifiers {
                super_key: true,
                ..none
            },
            StageModKey::CtrlAlt => Modifiers {
                ctrl: true,
                alt: true,
                ..none
            },
        },
        _ => return None,
    })
}

fn union(a: Modifiers, b: Modifiers) -> Modifiers {
    Modifiers {
        shift: a.shift || b.shift,
        ctrl: a.ctrl || b.ctrl,
        alt: a.alt || b.alt,
        super_key: a.super_key || b.super_key,
    }
}

/// Parse a chord as stage.json writes keybindings (`"K"`, `"Ctrl+Shift+P"`, `"Super++"`), with
/// `Mod` for `wm_mod` and with modifiers alone allowed (`"Shift"`, `"Ctrl+Alt"`). `extra` adds
/// modifiers as `INPUT_MOD_*` bits.
pub(in crate::app) fn parse_input_chord(
    raw: &str,
    extra: u8,
    wm_mod: StageModKey,
) -> Result<InputChord, String> {
    let trimmed = raw.trim();
    let malformed = || format!("malformed key chord '{raw}'");
    if trimmed.is_empty() {
        return Err("key chord cannot be empty".to_owned());
    }
    // A literal `+` is the key in `"+"` and after a separator (`"Ctrl++"`).
    let tokens: Vec<&str> = if trimmed == "+" {
        vec!["+"]
    } else if let Some(prefix) = trimmed.strip_suffix("++") {
        let mut toks: Vec<&str> = prefix.split('+').map(str::trim).collect();
        toks.push("+");
        toks
    } else {
        trimmed.split('+').map(str::trim).collect()
    };
    if tokens.iter().any(|t| t.is_empty()) {
        return Err(malformed());
    }
    let (last, firsts) = tokens.split_last().ok_or_else(malformed)?;
    let mut mods = Modifiers {
        shift: extra & INPUT_MOD_SHIFT != 0,
        ctrl: extra & INPUT_MOD_CTRL != 0,
        alt: extra & INPUT_MOD_ALT != 0,
        super_key: extra & INPUT_MOD_SUPER != 0,
    };
    for tok in firsts {
        let m = modifier_token(tok, wm_mod)
            .ok_or_else(|| format!("unknown modifier '{tok}' in key chord '{raw}'"))?;
        mods = union(mods, m);
    }
    let code = match modifier_token(last, wm_mod) {
        Some(m) => {
            mods = union(mods, m);
            None
        }
        None => Some(
            parse_keycode_name(last)
                .ok_or_else(|| format!("unknown key '{last}' in key chord '{raw}'"))?,
        ),
    };
    Ok(InputChord { mods, code })
}

/// The modifier keys of `mods`, in the order a hand puts them down.
fn modifier_keys(mods: Modifiers) -> Vec<(KeyCode, NamedKey, ModifiersState)> {
    let mut keys = Vec::new();
    if mods.ctrl {
        keys.push((
            KeyCode::ControlLeft,
            NamedKey::Control,
            ModifiersState::CONTROL,
        ));
    }
    if mods.alt {
        keys.push((KeyCode::AltLeft, NamedKey::Alt, ModifiersState::ALT));
    }
    if mods.shift {
        keys.push((KeyCode::ShiftLeft, NamedKey::Shift, ModifiersState::SHIFT));
    }
    if mods.super_key {
        keys.push((KeyCode::SuperLeft, NamedKey::Super, ModifiersState::SUPER));
    }
    keys
}

/// What `Shift` makes of a character key on a US layout.
fn us_shifted(c: char) -> char {
    match c {
        '1' => '!',
        '2' => '@',
        '3' => '#',
        '4' => '$',
        '5' => '%',
        '6' => '^',
        '7' => '&',
        '8' => '*',
        '9' => '(',
        '0' => ')',
        '[' => '{',
        ']' => '}',
        '\\' => '|',
        '/' => '?',
        ',' => '<',
        '.' => '>',
        ';' => ':',
        '\'' => '"',
        '-' => '_',
        '=' => '+',
        '`' => '~',
        other => other.to_ascii_uppercase(),
    }
}

/// The named key a physical key produces, with the text winit reports for its press.
fn named_key(code: KeyCode) -> Option<(NamedKey, Option<&'static str>)> {
    Some(match code {
        KeyCode::Space => (NamedKey::Space, Some(" ")),
        KeyCode::Enter | KeyCode::NumpadEnter => (NamedKey::Enter, Some("\r")),
        KeyCode::Tab => (NamedKey::Tab, Some("\t")),
        KeyCode::Backspace => (NamedKey::Backspace, Some("\u{8}")),
        KeyCode::Delete => (NamedKey::Delete, Some("\u{7f}")),
        KeyCode::Escape => (NamedKey::Escape, Some("\u{1b}")),
        KeyCode::ArrowLeft => (NamedKey::ArrowLeft, None),
        KeyCode::ArrowRight => (NamedKey::ArrowRight, None),
        KeyCode::ArrowUp => (NamedKey::ArrowUp, None),
        KeyCode::ArrowDown => (NamedKey::ArrowDown, None),
        KeyCode::Insert => (NamedKey::Insert, None),
        KeyCode::Home => (NamedKey::Home, None),
        KeyCode::End => (NamedKey::End, None),
        KeyCode::PageUp => (NamedKey::PageUp, None),
        KeyCode::PageDown => (NamedKey::PageDown, None),
        KeyCode::PrintScreen => (NamedKey::PrintScreen, None),
        KeyCode::ScrollLock => (NamedKey::ScrollLock, None),
        KeyCode::Pause => (NamedKey::Pause, None),
        KeyCode::CapsLock => (NamedKey::CapsLock, None),
        KeyCode::NumLock => (NamedKey::NumLock, None),
        KeyCode::ContextMenu => (NamedKey::ContextMenu, None),
        KeyCode::F1 => (NamedKey::F1, None),
        KeyCode::F2 => (NamedKey::F2, None),
        KeyCode::F3 => (NamedKey::F3, None),
        KeyCode::F4 => (NamedKey::F4, None),
        KeyCode::F5 => (NamedKey::F5, None),
        KeyCode::F6 => (NamedKey::F6, None),
        KeyCode::F7 => (NamedKey::F7, None),
        KeyCode::F8 => (NamedKey::F8, None),
        KeyCode::F9 => (NamedKey::F9, None),
        KeyCode::F10 => (NamedKey::F10, None),
        KeyCode::F11 => (NamedKey::F11, None),
        KeyCode::F12 => (NamedKey::F12, None),
        KeyCode::F13 => (NamedKey::F13, None),
        KeyCode::F14 => (NamedKey::F14, None),
        KeyCode::F15 => (NamedKey::F15, None),
        KeyCode::F16 => (NamedKey::F16, None),
        KeyCode::F17 => (NamedKey::F17, None),
        KeyCode::F18 => (NamedKey::F18, None),
        KeyCode::F19 => (NamedKey::F19, None),
        KeyCode::F20 => (NamedKey::F20, None),
        KeyCode::F21 => (NamedKey::F21, None),
        KeyCode::F22 => (NamedKey::F22, None),
        KeyCode::F23 => (NamedKey::F23, None),
        KeyCode::F24 => (NamedKey::F24, None),
        _ => return None,
    })
}

/// The character a physical key types on a US layout without `Shift`, for the keys that type
/// one.
fn base_char(code: KeyCode) -> Option<char> {
    let numpad = match code {
        KeyCode::Numpad0 => Some('0'),
        KeyCode::Numpad1 => Some('1'),
        KeyCode::Numpad2 => Some('2'),
        KeyCode::Numpad3 => Some('3'),
        KeyCode::Numpad4 => Some('4'),
        KeyCode::Numpad5 => Some('5'),
        KeyCode::Numpad6 => Some('6'),
        KeyCode::Numpad7 => Some('7'),
        KeyCode::Numpad8 => Some('8'),
        KeyCode::Numpad9 => Some('9'),
        KeyCode::NumpadAdd => Some('+'),
        KeyCode::NumpadSubtract => Some('-'),
        KeyCode::NumpadMultiply => Some('*'),
        KeyCode::NumpadDivide => Some('/'),
        KeyCode::NumpadDecimal => Some('.'),
        KeyCode::NumpadEqual => Some('='),
        KeyCode::NumpadComma => Some(','),
        _ => None,
    };
    if numpad.is_some() {
        return numpad;
    }
    // The display name of a letter, digit or punctuation key is the character itself.
    let name = keycode_display_name(code);
    let mut chars = name.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_ascii_graphic() => Some(c.to_ascii_lowercase()),
        _ => None,
    }
}

/// The parts winit would report for `code` going down or up under `mods` on a US layout: the
/// logical key, and for a press the text it types (the control character under `Ctrl`, as xkb
/// gives it for a letter).
pub(in crate::app) fn key_parts_for(code: KeyCode, mods: Modifiers, pressed: bool) -> KeyParts {
    let numpad = base_char(code).is_some() && format!("{code:?}").starts_with("Numpad");
    let (logical_key, text): (Key, Option<SmolStr>) = if let Some((named, text)) = named_key(code) {
        (Key::Named(named), text.map(SmolStr::new))
    } else if let Some(base) = base_char(code) {
        let c = if mods.shift && !numpad {
            us_shifted(base)
        } else {
            base
        };
        let text = if !mods.ctrl {
            Some(SmolStr::new(c.to_string()))
        } else if base.is_ascii_lowercase() {
            let control = char::from(base as u8 & 0x1f);
            Some(SmolStr::new(control.to_string()))
        } else {
            None
        };
        (Key::Character(SmolStr::new(c.to_string())), text)
    } else {
        (Key::Unidentified(NativeKey::Unidentified), None)
    };
    KeyParts {
        physical_key: PhysicalKey::Code(code),
        logical_key,
        text: if pressed { text } else { None },
        state: if pressed {
            ElementState::Pressed
        } else {
            ElementState::Released
        },
        repeat: false,
    }
}

fn modifier_parts(code: KeyCode, named: NamedKey, pressed: bool) -> KeyParts {
    KeyParts {
        physical_key: PhysicalKey::Code(code),
        logical_key: Key::Named(named),
        text: None,
        state: if pressed {
            ElementState::Pressed
        } else {
            ElementState::Released
        },
        repeat: false,
    }
}

/// The strokes of `chord` as a hand makes them. A press puts the modifiers down in turn, each
/// followed by the window system's modifier report, then the key; a release lets the key up,
/// then the modifiers in reverse, each followed by its report. A tap is both.
pub(in crate::app) fn key_strokes(chord: InputChord, action: KeyAction) -> Vec<Stroke> {
    let keys = modifier_keys(chord.mods);
    let mut strokes = Vec::new();
    if matches!(action, KeyAction::Tap | KeyAction::Press) {
        let mut held = ModifiersState::empty();
        for (code, named, flag) in &keys {
            strokes.push(Stroke::Key(modifier_parts(*code, *named, true)));
            held |= *flag;
            strokes.push(Stroke::Modifiers(held));
        }
        if let Some(code) = chord.code {
            strokes.push(Stroke::Key(key_parts_for(code, chord.mods, true)));
        }
    }
    if matches!(action, KeyAction::Tap | KeyAction::Release) {
        if let Some(code) = chord.code {
            strokes.push(Stroke::Key(key_parts_for(code, chord.mods, false)));
        }
        let mut held = keys
            .iter()
            .fold(ModifiersState::empty(), |acc, (_, _, flag)| acc | *flag);
        for (code, named, flag) in keys.iter().rev() {
            strokes.push(Stroke::Key(modifier_parts(*code, *named, false)));
            held.remove(*flag);
            strokes.push(Stroke::Modifiers(held));
        }
    }
    strokes
}

const fn winit_button(button: InputButton) -> WinitMouseButton {
    match button {
        InputButton::Left => WinitMouseButton::Left,
        InputButton::Right => WinitMouseButton::Right,
        InputButton::Middle => WinitMouseButton::Middle,
    }
}

const fn button_name(button: InputButton) -> &'static str {
    match button {
        InputButton::Left => "left",
        InputButton::Right => "right",
        InputButton::Middle => "middle",
    }
}

fn key_name(parts: &KeyParts) -> String {
    match parts.physical_key {
        PhysicalKey::Code(code) => format!("{code:?}"),
        PhysicalKey::Unidentified(_) => "Unidentified".to_owned(),
    }
}

impl StageApp {
    /// The scale that turns `output_id`'s physical cursor positions into logical pixels: its
    /// screen's. A headless test has no screen and reads the WM's record of the output.
    pub(in crate::app) fn pointer_scale_factor(&self, output_id: OutputId) -> Option<f32> {
        if let Some(screen) = self.screens.get(output_id) {
            return Some(screen.scale_factor);
        }
        #[cfg(test)]
        {
            self.wm
                .outputs
                .get(&output_id)
                .map(|o| o.scale_factor.max(0.25))
        }
        #[cfg(not(test))]
        {
            None
        }
    }

    /// The winit window of `output_id`; a headless test's outputs share a dummy one.
    fn input_window(&self, output_id: OutputId) -> Option<WinitWindowId> {
        if let Some(screen) = self.screens.get(output_id) {
            return Some(screen.window.id());
        }
        #[cfg(test)]
        {
            self.wm
                .outputs
                .contains_key(&output_id)
                .then(WinitWindowId::dummy)
        }
        #[cfg(not(test))]
        {
            None
        }
    }

    /// Where the pointer last was on `output_id`, in logical pixels.
    pub(in crate::app) fn pointer_position(&self, output_id: OutputId) -> Option<Vec2> {
        if self.pointer_output != Some(output_id) {
            return None;
        }
        let window = self.input_window(output_id)?;
        self.cursor_pos.get(&window).copied()
    }

    /// Hand one key to the key route as the `KeyboardInput` arm of
    /// [`Self::handle_window_event_for_output`] hands a real one, with what that function does
    /// before and after every event.
    fn deliver_key(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
        output_id: OutputId,
        parts: &KeyParts,
    ) {
        self.had_window_event = true;
        self.on_key_parts(event_loop, output_id, parts);
        self.on_output_input_activity(
            output_id,
            AcquireRetryInput::Key {
                pressed: parts.pressed(),
                repeat: parts.repeat,
            },
        );
    }

    /// Run one synthetic input event on `output_id` (the active output when `None`) and say
    /// what was delivered; for a pointer event also the point and the element under it, read
    /// before any button went down.
    pub(in crate::app) fn inject_input(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
        event: &InputEvent,
        output_id: Option<OutputId>,
    ) -> Result<serde_json::Value, String> {
        let prev = self.in_control_input;
        self.in_control_input = true;
        let res = self.inject_input_inner(event_loop, event, output_id);
        self.in_control_input = prev;
        res
    }

    fn inject_input_inner(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
        event: &InputEvent,
        output_id: Option<OutputId>,
    ) -> Result<serde_json::Value, String> {
        if !self.opts.allow_input_injection {
            return Err(format!(
                "input injection is off: start Stage with {INPUT_INJECTION_FLAG} to let the \
                 control socket send pointer, key and text input"
            ));
        }
        event.validate()?;
        let output = output_id
            .or_else(|| self.active_overlay_output())
            .filter(|id| self.wm.outputs.contains_key(id))
            .ok_or_else(|| match output_id {
                Some(id) => format!("no output {}", id.0),
                None => "Stage has no output".to_owned(),
            })?;
        let mut delivered: Vec<String> = Vec::new();
        let mut reply = serde_json::json!({ "output": output.0, "kind": event.kind() });
        match event {
            InputEvent::Key { key, mods, action } => {
                let chord = parse_input_chord(key, *mods, self.keybinds.wm_mod())?;
                for stroke in key_strokes(chord, *action) {
                    match stroke {
                        Stroke::Key(parts) => {
                            let dir = if parts.pressed() {
                                "key_down"
                            } else {
                                "key_up"
                            };
                            delivered.push(format!("{dir}:{}", key_name(&parts)));
                            self.deliver_key(event_loop, output, &parts);
                        }
                        Stroke::Modifiers(state) => {
                            delivered.push("modifiers".to_owned());
                            self.handle_window_event_for_output(
                                event_loop,
                                self.input_window(output),
                                output,
                                WindowEvent::ModifiersChanged(state.into()),
                            );
                        }
                    }
                }
            }
            InputEvent::Text { text } => {
                delivered.push("ime_commit".to_owned());
                self.handle_window_event_for_output(
                    event_loop,
                    self.input_window(output),
                    output,
                    WindowEvent::Ime(Ime::Commit(text.clone())),
                );
            }
            InputEvent::PointerMove { .. }
            | InputEvent::PointerDown { .. }
            | InputEvent::PointerUp { .. }
            | InputEvent::Click { .. }
            | InputEvent::Scroll { .. } => {
                let (pt, hit) = self.inject_pointer(event_loop, event, output, &mut delivered)?;
                reply["at"] = serde_json::json!([pt.x, pt.y]);
                reply["hit"] = serde_json::to_value(hit).unwrap_or(serde_json::Value::Null);
            }
        }
        reply["delivered"] = serde_json::json!(delivered);
        Ok(reply)
    }

    /// The pointer part of [`Self::inject_input`]: move to the place the event names (resolved
    /// against the element table as the state is now), then the buttons or the wheel.
    fn inject_pointer(
        &mut self,
        event_loop: Option<&ActiveEventLoop>,
        event: &InputEvent,
        output: OutputId,
        delivered: &mut Vec<String>,
    ) -> Result<(Vec2, Option<UiElement>), String> {
        let window = self
            .input_window(output)
            .ok_or_else(|| format!("output {} has no window", output.0))?;
        let scale = self
            .pointer_scale_factor(output)
            .ok_or_else(|| format!("output {} has no window", output.0))?;
        self.rebuild_frame_tables(output);
        let target = match event.at()? {
            None | Some(InputAt::Pointer) => None,
            Some(InputAt::Point { x, y }) => {
                let size = self.wm.outputs.get(&output).map(|o| o.logical_size);
                if let Some((w, h)) = size {
                    if x < 0.0 || y < 0.0 || x > w || y > h {
                        return Err(format!("{x},{y} is outside output {} ({w}x{h})", output.0));
                    }
                }
                Some(Vec2::new(x, y))
            }
            Some(InputAt::Element { id }) => Some(self.point_on_element(output, id)?.0),
        };
        let deliver = |app: &mut Self, ev: WindowEvent| {
            app.handle_window_event_for_output(event_loop, Some(window), output, ev);
        };
        if let Some(pt) = target {
            delivered.push("cursor_moved".to_owned());
            deliver(
                self,
                WindowEvent::CursorMoved {
                    device_id: DeviceId::dummy(),
                    position: PhysicalPosition::new(
                        f64::from(pt.x * scale),
                        f64::from(pt.y * scale),
                    ),
                },
            );
        }
        let pt = target
            .or_else(|| self.pointer_position(output))
            .ok_or_else(|| {
                format!(
                    "the pointer has not been on output {} yet: give a point or an element id",
                    output.0
                )
            })?;
        let hit = self.element_at(output, pt);
        let mut button = |app: &mut Self, button: InputButton, state: ElementState| {
            let dir = if state == ElementState::Pressed {
                "mouse_down"
            } else {
                "mouse_up"
            };
            delivered.push(format!("{dir}:{}", button_name(button)));
            deliver(
                app,
                WindowEvent::MouseInput {
                    device_id: DeviceId::dummy(),
                    state,
                    button: winit_button(button),
                },
            );
        };
        match *event {
            InputEvent::PointerDown { button: b, .. } => button(self, b, ElementState::Pressed),
            InputEvent::PointerUp { button: b, .. } => button(self, b, ElementState::Released),
            InputEvent::Click {
                button: b, count, ..
            } => {
                for _ in 0..count {
                    button(self, b, ElementState::Pressed);
                    button(self, b, ElementState::Released);
                }
            }
            InputEvent::Scroll { dx, dy, unit, .. } => {
                delivered.push("wheel".to_owned());
                let delta = match unit {
                    ScrollUnit::Lines => MouseScrollDelta::LineDelta(dx, dy),
                    ScrollUnit::Pixels => MouseScrollDelta::PixelDelta(PhysicalPosition::new(
                        f64::from(dx * scale),
                        f64::from(dy * scale),
                    )),
                };
                deliver(
                    self,
                    WindowEvent::MouseWheel {
                        device_id: DeviceId::dummy(),
                        delta,
                        phase: TouchPhase::Moved,
                    },
                );
            }
            InputEvent::PointerMove { .. } | InputEvent::Key { .. } | InputEvent::Text { .. } => {}
        }
        Ok((pt, hit))
    }
}
