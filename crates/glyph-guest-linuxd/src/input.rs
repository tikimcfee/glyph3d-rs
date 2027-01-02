//! Stage focus, input and paste for the guest's one `wl_seat`, as `glyph-wayland` commands.
//!
//! Every toplevel streams on its own connection, so a `Focus(false)` for the pane Stage left
//! can arrive after the `Focus(true)` for the pane it entered. [`Seat`] owns the one keyboard
//! focus and sequences it: entering a pane leaves the old one first (`ReleaseAllKeys`, then
//! `KeyboardLeave(old)`, then `KeyboardFocus(new)`), and a late blur of a pane that no longer
//! holds focus is a no-op. Keys are W3C codes mapped through the canonical
//! [`glyph_media::keymap`] table; pointer coordinates are surface-local logical px, as Stage
//! sends them.
use std::collections::BTreeSet;

use glyph_media::keymap::{mouse_button_to_evdev, w3c_to_evdev};
use glyph_port::SurfaceInput;
use glyph_wayland::{SurfaceKey, WaylandCommand};

const KEY_LEFTCTRL: u32 = 29;
const KEY_RIGHTCTRL: u32 = 97;
const KEY_LEFTMETA: u32 = 125;
const KEY_RIGHTMETA: u32 = 126;

/// The guest seat's keyboard focus, held keys, pointer surface, and swallowed grab-dismiss buttons.
#[derive(Debug, Default)]
pub struct Seat {
    focused: Option<SurfaceKey>,
    held: BTreeSet<u32>,
    pointer_on: Option<SurfaceKey>,
    swallowed_buttons: BTreeSet<u32>,
    remap_super_to_ctrl: bool,
}

impl Seat {
    /// A seat; `remap_super_to_ctrl` sends macOS Command (`Meta*`) as Linux Control.
    #[must_use]
    pub fn new(remap_super_to_ctrl: bool) -> Self {
        Self {
            remap_super_to_ctrl,
            ..Self::default()
        }
    }

    /// The surface holding keyboard focus.
    #[must_use]
    pub const fn focused(&self) -> Option<SurfaceKey> {
        self.focused
    }

    fn leave(&mut self, time_ms: u32, out: &mut Vec<WaylandCommand>) {
        if let Some(old) = self.focused.take() {
            self.held.clear();
            self.swallowed_buttons.clear();
            out.push(WaylandCommand::ReleaseAllKeys { time_ms });
            out.push(WaylandCommand::KeyboardLeave { surface: old });
        }
    }

    fn enter(&mut self, surface: SurfaceKey, time_ms: u32, out: &mut Vec<WaylandCommand>) {
        if self.focused == Some(surface) {
            return;
        }
        self.leave(time_ms, out);
        self.focused = Some(surface);
        out.push(WaylandCommand::KeyboardFocus {
            surface: Some(surface),
        });
    }

    /// Stage's `Focus { focused }` for the pane showing `surface`.
    pub fn focus(
        &mut self,
        surface: SurfaceKey,
        focused: bool,
        time_ms: u32,
    ) -> Vec<WaylandCommand> {
        let mut out = Vec::new();
        if focused {
            self.enter(surface, time_ms, &mut out);
        } else if self.focused == Some(surface) {
            self.leave(time_ms, &mut out);
        }
        out
    }

    /// Blur keyboard focus if it currently sits on any surface in `owned` (toplevel or its popups).
    pub fn blur_if_owned(&mut self, owned: &[SurfaceKey], time_ms: u32) -> Vec<WaylandCommand> {
        let mut out = Vec::new();
        if self.focused.is_some_and(|f| owned.contains(&f)) {
            self.leave(time_ms, &mut out);
        }
        out
    }

    /// Move keyboard focus to a grabbing popup (or back to its toplevel) within an already-focused
    /// pane without releasing held keys.
    pub fn switch_keyboard_surface(&mut self, surface: SurfaceKey) -> Vec<WaylandCommand> {
        if self.focused == Some(surface) {
            return Vec::new();
        }
        let mut out = Vec::new();
        if let Some(old) = self.focused.replace(surface) {
            out.push(WaylandCommand::KeyboardLeave { surface: old });
        }
        out.push(WaylandCommand::KeyboardFocus {
            surface: Some(surface),
        });
        out
    }

    /// `surface` is gone: forget it without commands (the compositor already dropped it).
    pub fn surface_gone(&mut self, surface: SurfaceKey) {
        if self.focused == Some(surface) {
            self.focused = None;
            self.held.clear();
            self.swallowed_buttons.clear();
        }
        if self.pointer_on == Some(surface) {
            self.pointer_on = None;
            self.swallowed_buttons.clear();
        }
    }

    fn pointer_at(
        &mut self,
        surface: SurfaceKey,
        x: f32,
        y: f32,
        time_ms: u32,
        out: &mut Vec<WaylandCommand>,
    ) {
        let (x, y) = (f64::from(x), f64::from(y));
        if self.pointer_on == Some(surface) {
            out.push(WaylandCommand::PointerMotion {
                surface,
                x,
                y,
                time_ms,
            });
        } else {
            if let Some(old) = self.pointer_on.replace(surface) {
                out.push(WaylandCommand::PointerLeave { surface: old });
            }
            out.push(WaylandCommand::PointerEnter { surface, x, y });
        }
    }

    /// One Stage [`SurfaceInput`] on the pane showing `surface` (toplevel-only shortcut).
    #[cfg(test)]
    pub fn input(
        &mut self,
        surface: SurfaceKey,
        event: SurfaceInput,
        time_ms: u32,
    ) -> Vec<WaylandCommand> {
        let target = match &event {
            SurfaceInput::PointerMotion { x, y, .. }
            | SurfaceInput::PointerButton { x, y, .. }
            | SurfaceInput::Scroll { x, y, .. } => (surface, *x, *y, false),
            _ => (surface, 0.0, 0.0, false),
        };
        self.input_routed(surface, &[surface], target, None, event, time_ms)
    }

    /// One Stage [`SurfaceInput`] routed against `pane_toplevel` and its open popups (`owned` =
    /// toplevel + open popups; `target` = `(hit_surface, local_x, local_y, on_popup)`;
    /// `grab_popup` = oldest grabbing popup to dismiss on outside presses).
    pub fn input_routed(
        &mut self,
        pane_toplevel: SurfaceKey,
        owned: &[SurfaceKey],
        target: (SurfaceKey, f32, f32, bool),
        grab_popup: Option<SurfaceKey>,
        event: SurfaceInput,
        time_ms: u32,
    ) -> Vec<WaylandCommand> {
        let (target_surf, lx, ly, on_popup) = target;
        let mut out = Vec::new();
        match event {
            SurfaceInput::Key {
                key, code, pressed, ..
            } => {
                let Some(mut evdev_keycode) = w3c_to_evdev(code.as_deref(), &key) else {
                    return out;
                };
                if self.remap_super_to_ctrl {
                    evdev_keycode = match evdev_keycode {
                        KEY_LEFTMETA => KEY_LEFTCTRL,
                        KEY_RIGHTMETA => KEY_RIGHTCTRL,
                        k => k,
                    };
                }
                if !self.focused.is_some_and(|f| owned.contains(&f)) {
                    self.enter(pane_toplevel, time_ms, &mut out);
                }
                // Clients repeat keys themselves: forward a press once, a release always.
                let forward = if pressed {
                    self.held.insert(evdev_keycode)
                } else {
                    self.held.remove(&evdev_keycode);
                    true
                };
                if forward {
                    out.push(WaylandCommand::Key {
                        evdev_keycode,
                        pressed,
                        time_ms,
                    });
                }
            }
            SurfaceInput::PointerMotion { .. } => {
                self.pointer_at(target_surf, lx, ly, time_ms, &mut out)
            }
            SurfaceInput::PointerLeave => {
                if let Some(cur) = self.pointer_on {
                    if owned.contains(&cur) {
                        self.pointer_on = None;
                        self.swallowed_buttons.clear();
                        out.push(WaylandCommand::PointerLeave { surface: cur });
                    }
                }
            }
            SurfaceInput::PointerButton {
                button, pressed, ..
            } => {
                let Some(linux_button) = mouse_button_to_evdev(button) else {
                    return out;
                };
                if !pressed && self.swallowed_buttons.remove(&linux_button) {
                    return out;
                }
                if pressed && !on_popup {
                    if let Some(grab_surf) = grab_popup {
                        out.push(WaylandCommand::DismissPopup { surface: grab_surf });
                        self.swallowed_buttons.insert(linux_button);
                        return out;
                    }
                }
                if pressed {
                    // A fresh normal press supersedes any prior orphaned swallow state so its
                    // matching release is never dropped.
                    self.swallowed_buttons.remove(&linux_button);
                }
                self.pointer_at(target_surf, lx, ly, time_ms, &mut out);
                out.push(WaylandCommand::PointerButton {
                    surface: target_surf,
                    linux_button,
                    pressed,
                    time_ms,
                });
            }
            SurfaceInput::Scroll { dx, dy, .. } => {
                if !(dx.is_finite() && dy.is_finite()) || (dx == 0.0 && dy == 0.0) {
                    return out;
                }
                self.pointer_at(target_surf, lx, ly, time_ms, &mut out);
                // Stage deltas are positive for wheel-up; Wayland's axis is positive downward.
                out.push(WaylandCommand::PointerWheel {
                    surface: target_surf,
                    dx_steps: -f64::from(dx),
                    dy_steps: -f64::from(dy),
                    time_ms,
                });
            }
            // The host clipboard becomes the guest selection; the app pastes it on its own key.
            SurfaceInput::Paste(text) => out.push(WaylandCommand::SetSelection { text }),
            // Never clobber wl_data_device selection on IME commit/preedit (text-input-v3 is
            // the proper future path; raw keys / compose still flow via Key events).
            SurfaceInput::ImeCommit { .. } | SurfaceInput::ImePreedit { .. } => {}
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glyph_port::{Modifiers, MouseButton};
    use glyph_wayland::ClientId;

    fn key(object_id: u32) -> SurfaceKey {
        SurfaceKey {
            client: ClientId(1),
            object_id,
        }
    }

    fn k(code: &str, pressed: bool) -> SurfaceInput {
        SurfaceInput::Key {
            key: String::new(),
            code: Some(code.to_owned()),
            text: None,
            pressed,
            repeat: false,
            mods: Modifiers::default(),
        }
    }

    fn names(cmds: &[WaylandCommand]) -> Vec<String> {
        cmds.iter()
            .map(|c| match c {
                WaylandCommand::KeyboardFocus { surface } => {
                    format!("focus {}", surface.map_or(0, |s| s.object_id))
                }
                WaylandCommand::KeyboardLeave { surface } => format!("leave {}", surface.object_id),
                WaylandCommand::ReleaseAllKeys { .. } => "release-all".to_owned(),
                WaylandCommand::Key {
                    evdev_keycode,
                    pressed,
                    ..
                } => format!("key {evdev_keycode} {pressed}"),
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn entering_a_pane_leaves_the_old_one_first_and_a_late_blur_is_a_no_op() {
        let mut seat = Seat::new(false);
        assert_eq!(names(&seat.focus(key(1), true, 0)), ["focus 1"]);
        assert_eq!(
            names(&seat.input(key(1), k("KeyA", true), 1)),
            ["key 30 true"]
        );
        // Stage focused pane 2; its Focus(true) beat pane 1's Focus(false).
        assert_eq!(
            names(&seat.focus(key(2), true, 2)),
            ["release-all", "leave 1", "focus 2"]
        );
        assert!(seat.focus(key(1), false, 3).is_empty(), "stale blur");
        assert_eq!(seat.focused(), Some(key(2)));
        assert_eq!(
            names(&seat.focus(key(2), false, 4)),
            ["release-all", "leave 2"]
        );
        assert!(seat.focus(key(2), false, 5).is_empty());
    }

    #[test]
    fn keys_press_once_release_always_and_focus_an_unfocused_pane() {
        let mut seat = Seat::new(false);
        assert_eq!(
            names(&seat.input(key(3), k("KeyB", true), 0)),
            ["focus 3", "key 48 true"]
        );
        assert!(
            seat.input(key(3), k("KeyB", true), 1).is_empty(),
            "repeat press"
        );
        assert_eq!(
            names(&seat.input(key(3), k("KeyB", false), 2)),
            ["key 48 false"]
        );
        assert_eq!(
            names(&seat.input(key(3), k("KeyB", false), 3)),
            ["key 48 false"]
        );
    }

    #[test]
    fn super_remaps_to_control_only_when_asked() {
        let mut plain = Seat::new(false);
        assert_eq!(
            names(&plain.input(key(1), k("MetaLeft", true), 0)),
            ["focus 1", "key 125 true"]
        );
        let mut mac = Seat::new(true);
        assert_eq!(
            names(&mac.input(key(1), k("MetaLeft", true), 0)),
            ["focus 1", "key 29 true"]
        );
        assert_eq!(
            names(&mac.input(key(1), k("MetaRight", true), 0)),
            ["key 97 true"]
        );
    }

    #[test]
    fn pointer_enters_moves_clicks_scrolls_and_paste_sets_the_selection() {
        let mut seat = Seat::new(false);
        let s = key(5);
        let cmds = seat.input(
            s,
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: true,
                x: 4.0,
                y: 6.0,
                mods: Modifiers::default(),
            },
            7,
        );
        assert!(
            matches!(cmds[0], WaylandCommand::PointerEnter { x, y, .. } if x == 4.0 && y == 6.0)
        );
        assert!(matches!(
            cmds[1],
            WaylandCommand::PointerButton {
                linux_button: 0x110,
                pressed: true,
                ..
            }
        ));
        let cmds = seat.input(
            s,
            SurfaceInput::Scroll {
                dx: 0.0,
                dy: 1.0,
                x: 5.0,
                y: 6.0,
                mods: Modifiers::default(),
            },
            8,
        );
        assert!(matches!(cmds[0], WaylandCommand::PointerMotion { .. }));
        assert!(
            matches!(cmds[1], WaylandCommand::PointerWheel { dy_steps, .. } if dy_steps == -1.0)
        );
        assert!(matches!(
            seat.input(s, SurfaceInput::PointerLeave, 9)[..],
            [WaylandCommand::PointerLeave { .. }]
        ));
        assert!(matches!(
            &seat.input(s, SurfaceInput::Paste("hi".into()), 10)[..],
            [WaylandCommand::SetSelection { text }] if text == "hi"
        ));
    }

    #[test]
    fn ime_commit_does_not_clobber_selection_and_outside_click_dismisses_grab_swallowing_release() {
        let mut seat = Seat::new(false);
        let root = key(10);
        let popup = key(11);
        let owned = [root, popup];

        // IME commits & preedits must NEVER overwrite wl_data_device selection.
        assert!(seat
            .input_routed(
                root,
                &owned,
                (root, 0.0, 0.0, false),
                None,
                SurfaceInput::ImeCommit {
                    text: "漢字".to_owned()
                },
                1,
            )
            .is_empty());
        assert!(seat
            .input_routed(
                root,
                &owned,
                (root, 0.0, 0.0, false),
                None,
                SurfaceInput::ImePreedit {
                    text: "kan".to_owned(),
                    cursor: Some((0, 3)),
                },
                2,
            )
            .is_empty());

        // Clicking outside a grabbing popup emits DismissPopup and swallows press + release.
        let press_cmds = seat.input_routed(
            root,
            &owned,
            (root, 5.0, 5.0, false),
            Some(popup),
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: true,
                x: 5.0,
                y: 5.0,
                mods: Modifiers::default(),
            },
            3,
        );
        assert_eq!(press_cmds.len(), 1);
        assert!(matches!(
            press_cmds[0],
            WaylandCommand::DismissPopup { surface } if surface == popup
        ));
        let rel_cmds = seat.input_routed(
            root,
            &owned,
            (root, 5.0, 5.0, false),
            None,
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: false,
                x: 5.0,
                y: 5.0,
                mods: Modifiers::default(),
            },
            4,
        );
        assert!(
            rel_cmds.is_empty(),
            "release of grab-dismissing button must be swallowed: {rel_cmds:?}"
        );

        // If a grab-dismiss release is lost, PointerLeave / blur / a fresh normal press must
        // clear swallowed_buttons so the next normal click's release is never stuck.
        let _ = seat.input_routed(
            root,
            &owned,
            (root, 5.0, 5.0, false),
            Some(popup),
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: true,
                x: 5.0,
                y: 5.0,
                mods: Modifiers::default(),
            },
            5,
        );
        // No release delivered! Now a normal click arrives on root: both press AND release must forward.
        let normal_press = seat.input_routed(
            root,
            &owned,
            (root, 5.0, 5.0, false),
            None,
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: true,
                x: 5.0,
                y: 5.0,
                mods: Modifiers::default(),
            },
            6,
        );
        assert!(normal_press
            .iter()
            .any(|c| matches!(c, WaylandCommand::PointerButton { pressed: true, .. })));
        let normal_rel = seat.input_routed(
            root,
            &owned,
            (root, 5.0, 5.0, false),
            None,
            SurfaceInput::PointerButton {
                button: MouseButton::Left,
                pressed: false,
                x: 5.0,
                y: 5.0,
                mods: Modifiers::default(),
            },
            7,
        );
        assert!(
            normal_rel
                .iter()
                .any(|c| matches!(c, WaylandCommand::PointerButton { pressed: false, .. })),
            "fresh normal press must clear stale swallowed_buttons so release forwards: {normal_rel:?}"
        );
    }
}
