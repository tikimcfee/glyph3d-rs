//! Which modifiers a remote machine has down, so a shortcut reaches it whole and a Meta that
//! Stage or the local OS used never does.

use glyph_port::{Modifiers, SurfaceInput};

use super::keyboard::{flag, ModKey};

/// A modifier key: what it acts as here, and the key the remote sees.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ModifierKey {
    acts_as: ModKey,
    /// Its W3C `KeyboardEvent.code`.
    code: String,
}

/// The modifiers sent to one remote machine.
///
/// - **Meta waits.** A remote desktop can bind a lone Meta tap, and the local side takes many
///   Meta chords for itself (`Cmd+Tab` never reaches Stage; Stage runs `Cmd+K`). So a Meta press
///   is held back until a key, a button or the wheel uses it, and is never sent if nothing does.
/// - **The others go straight through**, as they do at the remote's own keyboard.
/// - **Each key, button or wheel event first makes the remote's modifiers match its own**: one
///   held since before the window had focus goes down, one whose release was lost goes up.
#[derive(Debug, Default)]
pub struct RemoteModifiers {
    /// The window has keyboard focus, so it will hear a modifier's release.
    focused: bool,
    /// A Meta key held here that nothing has used yet.
    meta_waiting: Option<ModifierKey>,
    down: Vec<ModifierKey>,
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
                Some(acts_as) => {
                    let key = ModifierKey {
                        acts_as,
                        code: code.as_deref().unwrap_or(left_code(acts_as)).to_owned(),
                    };
                    if *pressed {
                        (Vec::new(), self.modifier_pressed(key))
                    } else {
                        self.modifier_released(&key)
                    }
                }
                None if *pressed => (self.match_to(*mods), true),
                None => (Vec::new(), true),
            },
            // A press gives the window focus; the wheel turns over a window without it.
            SurfaceInput::PointerButton {
                pressed: true,
                mods,
                ..
            } => (self.match_to(*mods), true),
            SurfaceInput::Scroll { mods, .. } if self.focused => (self.match_to(*mods), true),
            _ => (Vec::new(), true),
        }
    }

    /// The window gained or lost keyboard focus.
    pub fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
    }

    /// The remote was told to release every key.
    pub fn released_all(&mut self) {
        self.meta_waiting = None;
        self.down.clear();
    }

    /// A modifier key went down: whether to send the press.
    fn modifier_pressed(&mut self, key: ModifierKey) -> bool {
        if is_meta(&key.code) {
            if !self.is_down(key.acts_as) {
                self.meta_waiting.get_or_insert(key);
            }
            return false;
        }
        if !self.down.contains(&key) {
            self.down.push(key);
        }
        true
    }

    /// A modifier key went up. The remote may know the modifier by another key (the left one,
    /// when [`Self::match_to`] pressed it): then that one goes up instead.
    fn modifier_released(&mut self, key: &ModifierKey) -> (Vec<SurfaceInput>, bool) {
        if is_meta(&key.code) {
            self.meta_waiting = None;
        }
        if let Some(i) = self.down.iter().position(|d| d == key) {
            self.down.remove(i);
            return (Vec::new(), true);
        }
        let mut out = Vec::new();
        self.release(key.acts_as, &mut out);
        let forward = out.is_empty() && !is_meta(&key.code);
        (out, forward)
    }

    /// Press what `mods` has and the remote lacks, and release what it has and `mods` lacks.
    fn match_to(&mut self, mut mods: Modifiers) -> Vec<SurfaceInput> {
        let mut out = Vec::new();
        for acts_as in [ModKey::Ctrl, ModKey::Alt, ModKey::Shift, ModKey::Super] {
            if !*flag(&mut mods, acts_as) {
                self.release(acts_as, &mut out);
            } else if !self.is_down(acts_as) {
                let key = self
                    .meta_waiting
                    .take_if(|k| k.acts_as == acts_as)
                    .unwrap_or_else(|| ModifierKey {
                        acts_as,
                        code: left_code(acts_as).to_owned(),
                    });
                out.push(modifier_event(&key, true));
                self.down.push(key);
            }
        }
        out
    }

    fn is_down(&self, acts_as: ModKey) -> bool {
        self.down.iter().any(|d| d.acts_as == acts_as)
    }

    /// Release what acts as `acts_as`, except `AltGr`: it is held without being reported.
    fn release(&mut self, acts_as: ModKey, out: &mut Vec<SurfaceInput>) {
        self.down.retain(|d| {
            let up = d.acts_as == acts_as && d.code != "AltRight";
            if up {
                out.push(modifier_event(d, false));
            }
            !up
        });
    }
}

/// The modifier a key acts as: by its W3C key (a remapped key is what the OS reports), else by
/// its W3C code.
fn modifier_of(code: Option<&str>, key: &str) -> Option<ModKey> {
    modifier_named(key).or_else(|| code.and_then(modifier_named))
}

fn is_meta(code: &str) -> bool {
    modifier_named(code) == Some(ModKey::Super)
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

fn modifier_event(key: &ModifierKey, pressed: bool) -> SurfaceInput {
    let name = match key.acts_as {
        ModKey::Ctrl => "Control",
        ModKey::Alt => "Alt",
        ModKey::Shift => "Shift",
        ModKey::Super => "Meta",
    };
    SurfaceInput::Key {
        key: name.to_owned(),
        code: Some(key.code.clone()),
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
            SurfaceInput::Scroll { .. } => "wheel".to_owned(),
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
    fn a_modifier_whose_release_was_lost_goes_up_before_the_next_key() {
        for (mods, code) in [(CMD, "MetaLeft"), (CTRL, "ControlLeft")] {
            assert_eq!(
                sent(
                    &mut RemoteModifiers::default(),
                    &[
                        key(code, true, mods),
                        key("KeyC", true, mods),
                        key("KeyC", false, mods),
                        key("KeyA", true, NONE),
                    ]
                ),
                [
                    format!("+{code}"),
                    "+KeyC".to_owned(),
                    "-KeyC".to_owned(),
                    format!("-{code}"),
                    "+KeyA".to_owned()
                ]
            );
        }
    }

    #[test]
    fn the_wheel_presses_a_modifier_only_where_its_release_will_be_heard() {
        let wheel = SurfaceInput::Scroll {
            dx: 0.0,
            dy: 1.0,
            x: 0.0,
            y: 0.0,
            mods: CTRL,
        };
        let mut remote = RemoteModifiers::default();
        assert_eq!(sent(&mut remote, std::slice::from_ref(&wheel)), ["wheel"]);
        remote.set_focused(true);
        assert_eq!(sent(&mut remote, &[wheel]), ["+ControlLeft", "wheel"]);
    }

    #[test]
    fn a_remapped_modifier_arrives_once_as_the_key_that_was_pressed() {
        // xkb altwin:swap_alt_win: the Alt key acts as Super, and the Super key as Alt.
        let alt = Modifiers { alt: true, ..NONE };
        for (code, name, mods) in [("AltLeft", "Meta", CMD), ("MetaLeft", "Alt", alt)] {
            let swapped = |pressed, mods| SurfaceInput::Key {
                key: name.to_owned(),
                code: Some(code.to_owned()),
                text: None,
                pressed,
                repeat: false,
                mods,
            };
            assert_eq!(
                sent(
                    &mut RemoteModifiers::default(),
                    &[
                        swapped(true, mods),
                        key("KeyC", true, mods),
                        swapped(false, NONE),
                    ]
                ),
                [format!("+{code}"), "+KeyC".to_owned(), format!("-{code}")]
            );
        }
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
