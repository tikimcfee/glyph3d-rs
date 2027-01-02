//! Live modifier tracking, WM chord matching, and winit-to-W3C keyboard event translation.

use glyph_port::{Modifiers, SurfaceInput};
use winit::event::{ElementState, KeyEvent};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey, SmolStr};

use crate::live_config::MacosOptionAsAlt;
use crate::StageModKey;

/// Convert `winit::keyboard::ModifiersState` into `glyph_port::Modifiers`.
#[must_use]
pub fn modifiers_from_winit(state: ModifiersState) -> Modifiers {
    Modifiers {
        shift: state.shift_key(),
        ctrl: state.control_key(),
        alt: state.alt_key(),
        super_key: state.super_key(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ModKey {
    Ctrl,
    Alt,
    Shift,
    Super,
}

fn mod_key_of(code: KeyCode) -> Option<ModKey> {
    match code {
        KeyCode::ControlLeft | KeyCode::ControlRight => Some(ModKey::Ctrl),
        KeyCode::AltLeft | KeyCode::AltRight => Some(ModKey::Alt),
        KeyCode::ShiftLeft | KeyCode::ShiftRight => Some(ModKey::Shift),
        KeyCode::SuperLeft | KeyCode::SuperRight => Some(ModKey::Super),
        _ => None,
    }
}

pub(super) fn flag(m: &mut Modifiers, key: ModKey) -> &mut bool {
    match key {
        ModKey::Ctrl => &mut m.ctrl,
        ModKey::Alt => &mut m.alt,
        ModKey::Shift => &mut m.shift,
        ModKey::Super => &mut m.super_key,
    }
}

/// Live modifier tracker combining the OS's modifier reports (`WindowEvent::ModifiersChanged`)
/// with physical modifier press/release transitions, so fast `Super+<key>` taps arriving before
/// `ModifiersChanged` never miss and window blur clears cleanly.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModifierTracker {
    reported: Modifiers,
    held_mod_codes: Vec<KeyCode>,
}

impl ModifierTracker {
    /// Create an empty modifier tracker with no modifiers held.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A tracker starting from modifiers already reported as held.
    #[must_use]
    pub fn with_reported(reported: Modifiers) -> Self {
        Self {
            reported,
            held_mod_codes: Vec::new(),
        }
    }

    /// Synchronize authoritative OS modifier state from `WindowEvent::ModifiersChanged`.
    pub fn on_modifiers_changed(&mut self, state: ModifiersState) {
        self.on_reported(modifiers_from_winit(state));
    }

    /// Take an OS modifier report as truth, forgetting held keys whose modifier it clears.
    pub fn on_reported(&mut self, reported: Modifiers) {
        self.reported = reported;
        self.held_mod_codes.retain(|&c| {
            let mut m = reported;
            mod_key_of(c).is_some_and(|k| *flag(&mut m, k))
        });
    }

    /// Reflect a physical/logical modifier press or release immediately before `ModifiersChanged`.
    pub fn on_key_event(&mut self, physical: PhysicalKey, logical: &Key, pressed: bool) {
        match physical {
            PhysicalKey::Code(c) => {
                let Some(key) = mod_key_of(c) else {
                    return;
                };
                if pressed {
                    if !self.held_mod_codes.contains(&c) {
                        self.held_mod_codes.push(c);
                    }
                } else {
                    self.held_mod_codes.retain(|&held| held != c);
                    // The OS report may lag the release: clear it unless the twin key is held.
                    if !self
                        .held_mod_codes
                        .iter()
                        .any(|&h| mod_key_of(h) == Some(key))
                    {
                        *flag(&mut self.reported, key) = false;
                    }
                }
            }
            PhysicalKey::Unidentified(_) => {
                let key = match logical {
                    Key::Named(NamedKey::Shift) => ModKey::Shift,
                    Key::Named(NamedKey::Control) => ModKey::Ctrl,
                    Key::Named(NamedKey::Alt) => ModKey::Alt,
                    Key::Named(NamedKey::Super | NamedKey::Meta) => ModKey::Super,
                    _ => return,
                };
                *flag(&mut self.reported, key) = pressed;
            }
        }
    }

    /// Current effective [`Modifiers`]: the OS report plus every modifier key held.
    #[must_use]
    pub fn modifiers(&self) -> Modifiers {
        let mut m = self.reported;
        for key in self.held_mod_codes.iter().filter_map(|&c| mod_key_of(c)) {
            *flag(&mut m, key) = true;
        }
        m
    }

    /// Whether `Alt` is currently held.
    #[must_use]
    pub fn alt_key(&self) -> bool {
        self.modifiers().alt
    }

    /// Resolve effective `term_session::OptionAsAlt` for a keypress given the configured
    /// [`MacosOptionAsAlt`] mode and which physical Option/Alt key(s) (`AltLeft`/`AltRight`)
    /// are currently held.
    #[must_use]
    pub fn effective_macos_option_as_alt(
        &self,
        mode: MacosOptionAsAlt,
    ) -> term_session::OptionAsAlt {
        self.effective_macos_option_as_alt_for_os(mode, cfg!(target_os = "macos"))
    }

    /// Pure testable core of [`Self::effective_macos_option_as_alt`].
    #[must_use]
    pub fn effective_macos_option_as_alt_for_os(
        &self,
        mode: MacosOptionAsAlt,
        is_macos: bool,
    ) -> term_session::OptionAsAlt {
        if !is_macos {
            return term_session::OptionAsAlt::Auto;
        }
        let left = self.held_mod_codes.contains(&KeyCode::AltLeft);
        let right = self.held_mod_codes.contains(&KeyCode::AltRight);
        match mode {
            MacosOptionAsAlt::Both => term_session::OptionAsAlt::True,
            MacosOptionAsAlt::None => term_session::OptionAsAlt::False,
            MacosOptionAsAlt::Left => {
                if right && !left {
                    term_session::OptionAsAlt::False
                } else {
                    term_session::OptionAsAlt::True
                }
            }
            MacosOptionAsAlt::Right => {
                if left && !right {
                    term_session::OptionAsAlt::False
                } else {
                    term_session::OptionAsAlt::True
                }
            }
        }
    }

    /// Clear all held modifiers (call on `WindowEvent::Focused(false)`).
    pub fn clear(&mut self) {
        self.reported = Modifiers::default();
        self.held_mod_codes.clear();
    }
}

/// Whether `mods` hold exactly the WM chord `wm_mod` (Shift is free; it selects variants).
#[must_use]
pub fn wm_chord_held(mods: Modifiers, wm_mod: StageModKey) -> bool {
    match wm_mod {
        StageModKey::Super => mods.super_key && !mods.ctrl && !mods.alt,
        StageModKey::CtrlAlt => mods.ctrl && mods.alt && !mods.super_key,
    }
}

/// The W3C `KeyboardEvent.code` of a physical key (winit's `Super*` is the web's `Meta*`);
/// `None` when winit could not identify the key.
#[must_use]
pub fn w3c_code_of(key: PhysicalKey) -> Option<String> {
    match key {
        PhysicalKey::Code(code) => Some(match format!("{code:?}").as_str() {
            "SuperLeft" => "MetaLeft".to_owned(),
            "SuperRight" => "MetaRight".to_owned(),
            other => other.to_owned(),
        }),
        PhysicalKey::Unidentified(_) => None,
    }
}

/// The W3C `KeyboardEvent.key` of a logical key (the space bar's key is `" "`).
#[must_use]
pub fn w3c_key_of(key: &Key) -> String {
    match key {
        Key::Named(NamedKey::Space) => " ".to_owned(),
        Key::Named(NamedKey::Super) => "Meta".to_owned(),
        Key::Named(named) => format!("{named:?}"),
        Key::Character(c) => c.to_string(),
        Key::Dead(_) => "Dead".to_owned(),
        Key::Unidentified(_) => "Unidentified".to_owned(),
    }
}

fn non_control_text(s: &str) -> Option<String> {
    (!s.is_empty() && !s.chars().any(char::is_control)).then(|| s.to_owned())
}

/// What a press typed: the character without Control's change, never a control character.
/// Named keys type nothing except the space bar.
pub(crate) fn typed_text(logical: &Key, text: Option<&str>) -> Option<String> {
    match logical {
        Key::Named(NamedKey::Space) => Some(" ".to_owned()),
        Key::Character(s) => text
            .and_then(non_control_text)
            .or_else(|| non_control_text(s)),
        Key::Unidentified(_) => text.and_then(non_control_text),
        _ => None,
    }
}

/// A modifier key's own event carries its new state (winit can deliver the key before
/// `ModifiersChanged`): the W3C `keydown` of Control has `ctrlKey`, its `keyup` does not.
fn mods_for_key(
    physical: PhysicalKey,
    logical: &Key,
    pressed: bool,
    mut m: Modifiers,
) -> Modifiers {
    match (physical, logical) {
        (PhysicalKey::Code(KeyCode::ShiftLeft | KeyCode::ShiftRight), _)
        | (_, Key::Named(NamedKey::Shift)) => m.shift = pressed,
        (PhysicalKey::Code(KeyCode::ControlLeft | KeyCode::ControlRight), _)
        | (_, Key::Named(NamedKey::Control)) => m.ctrl = pressed,
        (PhysicalKey::Code(KeyCode::AltLeft | KeyCode::AltRight), _)
        | (_, Key::Named(NamedKey::Alt)) => m.alt = pressed,
        (PhysicalKey::Code(KeyCode::SuperLeft | KeyCode::SuperRight), _)
        | (_, Key::Named(NamedKey::Super | NamedKey::Meta)) => m.super_key = pressed,
        _ => {}
    }
    m
}

/// Build a `SurfaceInput::Key` from a key event's parts: `key` is the W3C logical key
/// (`"a"`, `"["`, `"Enter"`), `code` the W3C physical code (`"KeyA"`, `"BracketLeft"`), and
/// `text` what a press typed. Releases keep the same logical `key`.
#[must_use]
pub fn key_parts_to_surface_input(
    physical: PhysicalKey,
    logical: &Key,
    text: Option<&str>,
    state: ElementState,
    repeat: bool,
    mods: Modifiers,
) -> SurfaceInput {
    let pressed = state == ElementState::Pressed;
    let typed = typed_text(logical, text);
    let key = match (logical, &typed) {
        (Key::Unidentified(_), Some(t)) => t.clone(),
        _ => w3c_key_of(logical),
    };
    SurfaceInput::Key {
        key,
        code: w3c_code_of(physical),
        text: if pressed { typed } else { None },
        pressed,
        repeat: pressed && repeat,
        mods: mods_for_key(physical, logical, pressed, mods),
    }
}

/// The parts of a key event that Stage's key route reads. A `winit::event::KeyEvent` cannot be
/// built outside winit, so the route takes these: a real event's parts
/// ([`KeyParts::from_event`]) or a synthetic key's (`stagectl input key`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyParts {
    pub physical_key: PhysicalKey,
    pub logical_key: Key,
    /// What the press typed, as winit reports it (a control character under `Ctrl`).
    pub text: Option<SmolStr>,
    pub state: ElementState,
    pub repeat: bool,
}

impl KeyParts {
    /// The parts of a real key event.
    #[must_use]
    pub fn from_event(ev: &KeyEvent) -> Self {
        Self {
            physical_key: ev.physical_key,
            logical_key: ev.logical_key.clone(),
            text: ev.text.clone(),
            state: ev.state,
            repeat: ev.repeat,
        }
    }

    /// Whether this is a press (or a repeat of one).
    #[must_use]
    pub fn pressed(&self) -> bool {
        self.state == ElementState::Pressed
    }

    /// This key as a `SurfaceInput::Key` with W3C naming.
    #[must_use]
    pub fn to_surface_input(&self, mods: Modifiers) -> SurfaceInput {
        key_parts_to_surface_input(
            self.physical_key,
            &self.logical_key,
            self.text.as_deref(),
            self.state,
            self.repeat,
            mods,
        )
    }
}
