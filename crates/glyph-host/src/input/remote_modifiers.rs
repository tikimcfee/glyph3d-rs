//! Which modifiers a remote machine has down, so a shortcut reaches it whole and a Meta that
//! Stage or the local OS used never does.

use glyph_port::{Modifiers, SurfaceInput};

use super::keyboard::{flag, ModKey};

/// A modifier that is down on the remote.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Down {
    key: ModKey,
    /// Its W3C `KeyboardEvent.code`.
    code: String,
    /// Sent by [`RemoteModifiers`] rather than by the key's own press, so it is also taken back
    /// without one.
    added: bool,
}

/// The modifiers sent to one remote machine.
///
/// - **Meta waits.** A remote desktop can bind a lone Meta tap, and the local side takes many
///   Meta chords for itself (`Cmd+Tab` never reaches Stage; Stage runs `Cmd+K`). So a Meta press
///   is held back until a key, a button or the wheel uses it, and is never sent if nothing does.
/// - **The others go straight through**, as they do at the remote's own keyboard.
/// - **Before a key, button or wheel event**, a modifier it was made with that the remote does
///   not have down (held since before the window had focus) is pressed first.
#[derive(Debug, Default)]
pub struct RemoteModifiers {
    /// The code of a Meta key held here that nothing has used yet.
    meta_waiting: Option<String>,
    down: Vec<Down>,
}

impl RemoteModifiers {
    /// What to send ahead of `event`, and whether to send `event` itself.
    pub fn admit(&mut self, event: &SurfaceInput) -> (Vec<SurfaceInput>, bool) {
        match event {
            SurfaceInput::Key {
                key,
                code,
                pressed,
                mods,
                ..
            } => match modifier_of(code.as_deref(), key) {
                Some(modifier) => {
                    let code = code.as_deref().unwrap_or(left_code(modifier));
                    if *pressed {
                        (Vec::new(), self.modifier_pressed(modifier, code))
                    } else {
                        self.modifier_released(modifier, code)
                    }
                }
                None if *pressed => (self.match_to(*mods), true),
                None => (Vec::new(), true),
            },
            SurfaceInput::PointerButton {
                pressed: true,
                mods,
                ..
            }
            | SurfaceInput::Scroll { mods, .. } => (self.match_to(*mods), true),
            _ => (Vec::new(), true),
        }
    }

    /// The remote was told to release every key.
    pub fn released_all(&mut self) {
        self.meta_waiting = None;
        self.down.clear();
    }

    /// A modifier key went down: whether to send the press.
    fn modifier_pressed(&mut self, key: ModKey, code: &str) -> bool {
        if key == ModKey::Super {
            if !self.is_down(key) {
                self.meta_waiting.get_or_insert_with(|| code.to_owned());
            }
            return false;
        }
        if !self.down.iter().any(|d| d.code == code) {
            self.down.push(Down {
                key,
                code: code.to_owned(),
                added: false,
            });
        }
        true
    }

    /// A modifier key went up. The remote may know the modifier by another key (the left one,
    /// when [`Self::match_to`] added it): then that one goes up instead.
    fn modifier_released(&mut self, key: ModKey, code: &str) -> (Vec<SurfaceInput>, bool) {
        if key == ModKey::Super {
            self.meta_waiting = None;
        }
        if let Some(i) = self.down.iter().position(|d| d.code == code) {
            self.down.remove(i);
            return (Vec::new(), true);
        }
        let mut out = Vec::new();
        self.take_back(key, &mut out);
        let forward = key != ModKey::Super && out.is_empty();
        (out, forward)
    }

    /// Press what `mods` has and the remote lacks, and take back what was added and is gone.
    fn match_to(&mut self, mut mods: Modifiers) -> Vec<SurfaceInput> {
        let mut out = Vec::new();
        for key in [ModKey::Ctrl, ModKey::Alt, ModKey::Shift, ModKey::Super] {
            if !*flag(&mut mods, key) {
                self.take_back(key, &mut out);
            } else if !self.is_down(key) {
                let waiting = (key == ModKey::Super)
                    .then(|| self.meta_waiting.take())
                    .flatten();
                let code = waiting.unwrap_or_else(|| left_code(key).to_owned());
                out.push(modifier_event(key, &code, true));
                self.down.push(Down {
                    key,
                    code,
                    added: true,
                });
            }
        }
        out
    }

    fn is_down(&self, key: ModKey) -> bool {
        self.down.iter().any(|d| d.key == key)
    }

    /// Release every `key` modifier that [`Self::match_to`] added.
    fn take_back(&mut self, key: ModKey, out: &mut Vec<SurfaceInput>) {
        self.down.retain(|d| {
            let gone = d.key == key && d.added;
            if gone {
                out.push(modifier_event(key, &d.code, false));
            }
            !gone
        });
    }
}

/// The modifier a key is, by its W3C code, else by its W3C key (a remapped Caps Lock).
fn modifier_of(code: Option<&str>, key: &str) -> Option<ModKey> {
    code.and_then(modifier_named)
        .or_else(|| modifier_named(key))
}

fn modifier_named(name: &str) -> Option<ModKey> {
    match name {
        "Control" | "ControlLeft" | "ControlRight" => Some(ModKey::Ctrl),
        "Alt" | "AltLeft" | "AltRight" => Some(ModKey::Alt),
        "Shift" | "ShiftLeft" | "ShiftRight" => Some(ModKey::Shift),
        "Meta" | "MetaLeft" | "MetaRight" => Some(ModKey::Super),
        _ => None,
    }
}

const fn left_code(key: ModKey) -> &'static str {
    match key {
        ModKey::Ctrl => "ControlLeft",
        ModKey::Alt => "AltLeft",
        ModKey::Shift => "ShiftLeft",
        ModKey::Super => "MetaLeft",
    }
}

fn modifier_event(key: ModKey, code: &str, pressed: bool) -> SurfaceInput {
    let name = match key {
        ModKey::Ctrl => "Control",
        ModKey::Alt => "Alt",
        ModKey::Shift => "Shift",
        ModKey::Super => "Meta",
    };
    SurfaceInput::Key {
        key: name.to_owned(),
        code: Some(code.to_owned()),
        text: None,
        pressed,
        repeat: false,
        mods: Modifiers::default(),
    }
}

#[cfg(test)]
mod tests {
    use glyph_port::MouseButton;

    use super::*;

    const NONE: Modifiers = Modifiers {
        shift: false,
        ctrl: false,
        alt: false,
        super_key: false,
    };
    const CMD: Modifiers = Modifiers {
        super_key: true,
        ..NONE
    };
    const CTRL: Modifiers = Modifiers { ctrl: true, ..NONE };

    fn key(code: &str, pressed: bool, mods: Modifiers) -> SurfaceInput {
        SurfaceInput::Key {
            key: String::new(),
            code: Some(code.to_owned()),
            text: None,
            pressed,
            repeat: false,
            mods,
        }
    }

    fn click(mods: Modifiers) -> SurfaceInput {
        SurfaceInput::PointerButton {
            button: MouseButton::Left,
            pressed: true,
            x: 0.0,
            y: 0.0,
            mods,
        }
    }

    fn name(event: &SurfaceInput) -> String {
        match event {
            SurfaceInput::Key { code, pressed, .. } => format!(
                "{}{}",
                if *pressed { '+' } else { '-' },
                code.as_deref().unwrap_or("?")
            ),
            SurfaceInput::PointerButton { .. } => "click".to_owned(),
            SurfaceInput::PointerMotion { .. } => "move".to_owned(),
            other => format!("{other:?}"),
        }
    }

    /// What the remote gets for `events`, in order.
    fn sent(remote: &mut RemoteModifiers, events: &[SurfaceInput]) -> Vec<String> {
        let mut got = Vec::new();
        for event in events {
            let (before, forward) = remote.admit(event);
            got.extend(before.iter().map(name));
            if forward {
                got.push(name(event));
            }
        }
        got
    }

    #[test]
    fn a_meta_tap_nothing_used_is_never_sent() {
        let mut remote = RemoteModifiers::default();
        let motion = SurfaceInput::PointerMotion {
            x: 1.0,
            y: 1.0,
            mods: CMD,
        };
        assert_eq!(
            sent(
                &mut remote,
                &[
                    key("MetaLeft", true, CMD),
                    motion,
                    key("MetaLeft", false, NONE),
                    key("KeyA", true, NONE),
                ]
            ),
            ["move", "+KeyA"]
        );
    }

    #[test]
    fn a_key_or_a_click_sends_the_waiting_meta_first_with_its_own_side() {
        let mut remote = RemoteModifiers::default();
        assert_eq!(
            sent(
                &mut remote,
                &[
                    key("MetaRight", true, CMD),
                    key("KeyC", true, CMD),
                    key("KeyC", false, CMD),
                    click(CMD),
                    key("MetaRight", false, NONE),
                ]
            ),
            ["+MetaRight", "+KeyC", "-KeyC", "click", "-MetaRight"]
        );
    }

    #[test]
    fn shift_in_a_chord_the_os_takes_does_not_send_meta() {
        // Cmd+Shift+4 on a Mac: the 4 never arrives.
        let cmd_shift = Modifiers { shift: true, ..CMD };
        assert_eq!(
            sent(
                &mut RemoteModifiers::default(),
                &[
                    key("MetaLeft", true, CMD),
                    key("ShiftLeft", true, cmd_shift),
                    key("ShiftLeft", false, CMD),
                    key("MetaLeft", false, NONE),
                ]
            ),
            ["+ShiftLeft", "-ShiftLeft"]
        );
    }

    #[test]
    fn a_modifier_held_since_before_focus_is_pressed_before_the_key_and_released_with_it() {
        for (mods, left, right) in [
            (CMD, "MetaLeft", "MetaRight"),
            (CTRL, "ControlLeft", "ControlRight"),
        ] {
            let mut remote = RemoteModifiers::default();
            assert_eq!(
                sent(
                    &mut remote,
                    &[
                        key("KeyC", true, mods),
                        key("KeyC", false, mods),
                        // The key really held is the right one; the remote knows the left.
                        key(right, false, NONE),
                        key("KeyC", true, NONE),
                    ]
                ),
                [
                    format!("+{left}"),
                    "+KeyC".to_owned(),
                    "-KeyC".to_owned(),
                    format!("-{left}"),
                    "+KeyC".to_owned()
                ]
            );
        }
    }

    #[test]
    fn a_meta_whose_release_was_lost_goes_up_before_the_next_key() {
        let mut remote = RemoteModifiers::default();
        assert_eq!(
            sent(
                &mut remote,
                &[
                    key("MetaLeft", true, CMD),
                    key("KeyC", true, CMD),
                    key("KeyC", false, CMD),
                    key("KeyA", true, NONE),
                ]
            ),
            ["+MetaLeft", "+KeyC", "-KeyC", "-MetaLeft", "+KeyA"]
        );
    }

    #[test]
    fn other_modifiers_go_straight_through_and_stay_down_when_the_os_stops_reporting_them() {
        // AltGr on Linux: held, but not part of the reported modifiers.
        assert_eq!(
            sent(
                &mut RemoteModifiers::default(),
                &[
                    key("AltRight", true, NONE),
                    key("KeyQ", true, NONE),
                    key("AltRight", false, NONE),
                ]
            ),
            ["+AltRight", "+KeyQ", "-AltRight"]
        );
    }

    #[test]
    fn a_remapped_caps_lock_is_the_modifier_it_acts_as() {
        let caps = |pressed, mods| SurfaceInput::Key {
            key: "Control".to_owned(),
            code: Some("CapsLock".to_owned()),
            text: None,
            pressed,
            repeat: false,
            mods,
        };
        assert_eq!(
            sent(
                &mut RemoteModifiers::default(),
                &[caps(true, CTRL), key("KeyC", true, CTRL), caps(false, NONE)]
            ),
            ["+CapsLock", "+KeyC", "-CapsLock"]
        );
    }

    #[test]
    fn after_a_release_of_everything_a_still_held_modifier_is_pressed_again() {
        let mut remote = RemoteModifiers::default();
        let _ = sent(
            &mut remote,
            &[key("MetaLeft", true, CMD), key("KeyC", true, CMD)],
        );
        remote.released_all();
        assert_eq!(
            sent(&mut remote, &[key("KeyV", true, CMD)]),
            ["+MetaLeft", "+KeyV"]
        );
    }
}
