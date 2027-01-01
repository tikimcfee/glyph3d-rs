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

/// The guest seat's keyboard focus, held keys and pointer surface.
#[derive(Debug, Default)]
pub struct Seat {
    focused: Option<SurfaceKey>,
    held: BTreeSet<u32>,
    pointer_on: Option<SurfaceKey>,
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

    /// `surface` is gone: forget it without commands (the compositor already dropped it).
    pub fn surface_gone(&mut self, surface: SurfaceKey) {
        if self.focused == Some(surface) {
            self.focused = None;
            self.held.clear();
        }
        if self.pointer_on == Some(surface) {
            self.pointer_on = None;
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

    /// One Stage [`SurfaceInput`] on the pane showing `surface`. A key for a pane without focus
    /// focuses it first (Stage routes keys only to the pane it focused).
    pub fn input(
        &mut self,
        surface: SurfaceKey,
        event: SurfaceInput,
        time_ms: u32,
    ) -> Vec<WaylandCommand> {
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
                self.enter(surface, time_ms, &mut out);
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
            SurfaceInput::PointerMotion { x, y, .. } => {
                self.pointer_at(surface, x, y, time_ms, &mut out)
            }
            SurfaceInput::PointerLeave => {
                if self.pointer_on == Some(surface) {
                    self.pointer_on = None;
                    out.push(WaylandCommand::PointerLeave { surface });
                }
            }
            SurfaceInput::PointerButton {
                button,
                pressed,
                x,
                y,
                ..
            } => {
                let Some(linux_button) = mouse_button_to_evdev(button) else {
                    return out;
                };
                self.pointer_at(surface, x, y, time_ms, &mut out);
                out.push(WaylandCommand::PointerButton {
                    surface,
                    linux_button,
                    pressed,
                    time_ms,
                });
            }
            SurfaceInput::Scroll { dx, dy, x, y, .. } => {
                if !(dx.is_finite() && dy.is_finite()) || (dx == 0.0 && dy == 0.0) {
                    return out;
                }
                self.pointer_at(surface, x, y, time_ms, &mut out);
                // Stage deltas are positive for wheel-up; Wayland's axis is positive downward.
                out.push(WaylandCommand::PointerWheel {
                    surface,
                    dx_steps: -f64::from(dx),
                    dy_steps: -f64::from(dy),
                    time_ms,
                });
            }
            // The host clipboard becomes the guest selection; the app pastes it on its own key.
            SurfaceInput::Paste(text) => out.push(WaylandCommand::SetSelection { text }),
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
}
