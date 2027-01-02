//! Which modifiers a remote machine has down, so a shortcut reaches it whole and a Meta that
//! Stage or the local OS used never does.

use glyph_port::{Modifiers, SurfaceInput};

use super::keyboard::{flag, ModKey};

/// A modifier key, by its W3C `KeyboardEvent.key` and `code`.
///
/// The two can name different modifiers, and either can be right: with `Alt` and `Super` swapped
/// the key does what its name says, while `Alt` pressed under `Shift` is named `Meta` by xkb's
/// default layout and is still `Alt`. So a key may be either, and the modifiers the OS reports
/// decide.
#[derive(Clone, Debug)]
struct ModifierKey {
    key: String,
    code: String,
}

impl ModifierKey {
    fn left(modifier: ModKey) -> Self {
        let (key, code) = match modifier {
            ModKey::Ctrl => ("Control", "ControlLeft"),
            ModKey::Alt => ("Alt", "AltLeft"),
            ModKey::Shift => ("Shift", "ShiftLeft"),
            ModKey::Super => ("Meta", "MetaLeft"),
        };
        Self {
            key: key.to_owned(),
            code: code.to_owned(),
        }
    }

    /// The modifiers this key can be: what its code says first, then what its name says.
    fn names(&self) -> impl Iterator<Item = ModKey> + '_ {
        [&self.code, &self.key]
            .into_iter()
            .filter_map(|n| modifier_named(n))
    }

    /// Which of the modifiers in `held` this key is.
    fn acts_as(&self, mut held: Modifiers) -> Option<ModKey> {
        self.names().find(|&m| *flag(&mut held, m))
    }

    /// Whether the remote, which goes by the code, sees a Meta key.
    fn is_meta(&self) -> bool {
        modifier_named(&self.code) == Some(ModKey::Super)
    }

    fn event(&self, pressed: bool) -> SurfaceInput {
        SurfaceInput::Key {
            key: self.key.clone(),
            code: Some(self.code.clone()),
            text: None,
            pressed,
            repeat: false,
            mods: Modifiers::default(),
        }
    }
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
            } => match modifier_key(key, code.as_deref()) {
                Some(key) if *pressed => (Vec::new(), self.modifier_pressed(key)),
                Some(key) => self.modifier_released(&key),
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
        let known = self.down.iter().any(|d| d.code == key.code);
        if key.is_meta() {
            if !known {
                self.meta_waiting.get_or_insert(key);
            }
            return false;
        }
        if !known {
            self.down.push(key);
        }
        true
    }

    /// A modifier key went up. The remote may know the modifier by another key (the left one,
    /// when [`Self::match_to`] pressed it): then that one goes up instead.
    fn modifier_released(&mut self, key: &ModifierKey) -> (Vec<SurfaceInput>, bool) {
        if key.is_meta() {
            self.meta_waiting = None;
        }
        if let Some(i) = self.down.iter().position(|d| d.code == key.code) {
            self.down.remove(i);
            return (Vec::new(), true);
        }
        let out = self.release(|d| d.names().any(|m| key.names().any(|k| k == m)));
        let forward = out.is_empty() && !key.is_meta();
        (out, forward)
    }

    /// Release what the remote has and `mods` lacks, and press what `mods` has and it lacks.
    fn match_to(&mut self, mut mods: Modifiers) -> Vec<SurfaceInput> {
        // AltGr is held without being reported.
        let mut out = self.release(|d| d.code != "AltRight" && d.acts_as(mods).is_none());
        for modifier in [ModKey::Ctrl, ModKey::Alt, ModKey::Shift, ModKey::Super] {
            if *flag(&mut mods, modifier)
                && !self.down.iter().any(|d| d.acts_as(mods) == Some(modifier))
            {
                let key = self
                    .meta_waiting
                    .take_if(|k| k.acts_as(mods) == Some(modifier))
                    .unwrap_or_else(|| ModifierKey::left(modifier));
                out.push(key.event(true));
                self.down.push(key);
            }
        }
        out
    }

    /// Release the keys `which` picks: their events.
    fn release(&mut self, which: impl Fn(&ModifierKey) -> bool) -> Vec<SurfaceInput> {
        let mut out = Vec::new();
        self.down.retain(|d| {
            let up = which(d);
            if up {
                out.push(d.event(false));
            }
            !up
        });
        out
    }
}

/// The modifier key an event is for, if it is one by its name or its code.
fn modifier_key(key: &str, code: Option<&str>) -> Option<ModifierKey> {
    let named = modifier_named(key).or_else(|| code.and_then(modifier_named))?;
    Some(ModifierKey {
        key: key.to_owned(),
        code: code.map_or_else(|| ModifierKey::left(named).code, str::to_owned),
    })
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
                    key("MetaLeft", true, CMD),
                    key("MetaLeft", false, NONE),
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
    fn alt_pressed_under_shift_is_alt_though_xkb_names_it_meta() {
        let shift = Modifiers {
            shift: true,
            ..NONE
        };
        let shift_alt = Modifiers { alt: true, ..shift };
        let all = Modifiers {
            super_key: true,
            ..shift_alt
        };
        let alt = |pressed, mods| SurfaceInput::Key {
            key: "Meta".to_owned(),
            code: Some("AltLeft".to_owned()),
            text: None,
            pressed,
            repeat: false,
            mods,
        };
        assert_eq!(
            sent(
                &mut RemoteModifiers::default(),
                &[
                    key("ShiftLeft", true, shift),
                    alt(true, shift_alt),
                    key("Tab", true, shift_alt),
                    key("MetaLeft", true, all),
                    key("KeyK", true, all),
                    key("MetaLeft", false, shift_alt),
                    alt(false, shift),
                ]
            ),
            [
                "+ShiftLeft",
                "+AltLeft",
                "+Tab",
                "+MetaLeft",
                "+KeyK",
                "-MetaLeft",
                "-AltLeft"
            ]
        );
    }

    /// Every sequence of six presses and releases of four modifier keys and one plain key, where
    /// each release may also be lost on the way.
    #[test]
    fn in_every_short_sequence_the_remote_types_what_was_typed_and_no_meta_is_tapped() {
        const KEYS: [(&str, ModKey); 4] = [
            ("MetaLeft", ModKey::Super),
            ("MetaRight", ModKey::Super),
            ("ShiftLeft", ModKey::Shift),
            ("ControlRight", ModKey::Ctrl),
        ];
        const ACTIONS: u32 = 9; // toggle each key, toggle it and lose a release, type C
        const STEPS: u32 = 6;
        let mut typed = 0;
        for sequence in 0..ACTIONS.pow(STEPS) {
            let mut remote = RemoteModifiers::default();
            let mut here = [false; 4];
            let mut there: Vec<String> = Vec::new();
            let mut meta_used = true;
            for step in 0..STEPS {
                let action = (sequence / ACTIONS.pow(step) % ACTIONS) as usize;
                let plain = action == 8;
                let (i, lose) = (action % 4, action >= 4);
                let mut pressed = true;
                if !plain {
                    here[i] = !here[i];
                    pressed = here[i];
                    if lose && !pressed {
                        continue;
                    }
                }
                let mut mods = NONE;
                for (k, (_, m)) in KEYS.iter().enumerate() {
                    *flag(&mut mods, *m) |= here[k];
                }
                let code = if plain { "KeyC" } else { KEYS[i].0 };
                let event = key(code, pressed, mods);
                let (mut events, forward) = remote.admit(&event);
                events.extend(forward.then_some(event));
                for event in &events {
                    let SurfaceInput::Key {
                        code: Some(code),
                        pressed,
                        ..
                    } = event
                    else {
                        unreachable!("only keys are sent")
                    };
                    let is_meta = code.starts_with("Meta");
                    if code == "KeyC" {
                        meta_used = true;
                        typed += 1;
                        let mut has = NONE;
                        for m in there.iter().filter_map(|c| modifier_named(c)) {
                            *flag(&mut has, m) = true;
                        }
                        assert_eq!(has, mods, "typed with other modifiers in {sequence}");
                    } else if *pressed {
                        there.push(code.clone());
                        meta_used &= !is_meta;
                    } else {
                        there.retain(|c| c != code);
                        assert!(!is_meta || meta_used, "a lone Meta tap in {sequence}");
                    }
                }
            }
        }
        assert!(typed > 100_000, "the sequences typed something: {typed}");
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
