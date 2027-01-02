//! Host keyboard and pointer input delivered to a Wayland window and its popups.

use super::*;

impl WaylandSurfaceProvider {
    /// Point the pointer at whatever takes input under content-space `(x, y)`
    /// ([`Self::pointer_target_at`]): motion on the same surface, else a leave of the old one
    /// and an enter of the new. While any pointer button is depressed (`buttons_down`), holds an
    /// implicit pointer grab on the pressed surface so drags across subsurface edges never detach.
    pub(super) fn ensure_pointer_at(&mut self, x: f32, y: f32, time_ms: u32) -> SurfaceKey {
        if !self.buttons_down.is_empty() {
            if let Some(grabbed) = self.pointer_target {
                if let Some(orig) = self.surface_origin_in_content(grabbed) {
                    self.outbox.push(WaylandCommand::PointerMotion {
                        surface: grabbed,
                        x: f64::from(x) - orig.0,
                        y: f64::from(y) - orig.1,
                        time_ms,
                    });
                    return grabbed;
                }
                self.buttons_down.clear();
            }
        }
        let (target, lx, ly) = self.pointer_target_at(f64::from(x), f64::from(y));
        if self.pointer_target == Some(target) {
            self.outbox.push(WaylandCommand::PointerMotion {
                surface: target,
                x: lx,
                y: ly,
                time_ms,
            });
        } else {
            if let Some(old) = self.pointer_target.replace(target) {
                self.outbox
                    .push(WaylandCommand::PointerLeave { surface: old });
            }
            self.outbox.push(WaylandCommand::PointerEnter {
                surface: target,
                x: lx,
                y: ly,
            });
        }
        target
    }

    pub(super) fn release_held_keys(&mut self, time_ms: u32) {
        let mut held: Vec<u32> = self.keys_down.drain().collect();
        held.sort_unstable();
        for evdev_keycode in held {
            self.outbox.push(WaylandCommand::Key {
                evdev_keycode,
                pressed: false,
                time_ms,
            });
        }
    }

    /// Keyboard focus left the window: held keys are released, grabbing popups dismissed, and
    /// the focused surface left (surface-scoped, so an out-of-order flush never strips a newly
    /// focused window).
    pub(super) fn keyboard_left(&mut self) {
        let time_ms = self.now_ms();
        self.release_held_keys(time_ms);
        self.dismiss_grab();
        let surface = self.kb_target.take().unwrap_or(self.key);
        self.outbox.push(WaylandCommand::KeyboardLeave { surface });
    }

    pub(super) fn handle_input(&mut self, event: SurfaceInput) {
        let time_ms = self.now_ms();
        match event {
            SurfaceInput::Key {
                key, code, pressed, ..
            } => {
                let evdev =
                    code.as_deref()
                        .and_then(w3c_code_to_evdev)
                        .or_else(|| match key.as_str() {
                            " " => Some(57),
                            other => w3c_code_to_evdev(other),
                        });
                let Some(evdev_keycode) = evdev else {
                    log::debug!("glyph-host: no evdev code for key {key:?} / {code:?}");
                    return;
                };
                // Clients run their own key repeat (wl_keyboard.repeat_info): forward each
                // physical press once, and always forward releases so seat modifiers never latch.
                let forward = if pressed {
                    self.keys_down.insert(evdev_keycode)
                } else {
                    self.keys_down.remove(&evdev_keycode);
                    true
                };
                if forward {
                    self.outbox.push(WaylandCommand::Key {
                        evdev_keycode,
                        pressed,
                        time_ms,
                    });
                }
            }
            SurfaceInput::PointerMotion { x, y, .. } => {
                self.ensure_pointer_at(x, y, time_ms);
            }
            SurfaceInput::PointerLeave => {
                self.buttons_down.clear();
                if let Some(surface) = self.pointer_target.take() {
                    self.outbox.push(WaylandCommand::PointerLeave { surface });
                }
            }
            SurfaceInput::PointerButton {
                button,
                pressed,
                x,
                y,
                ..
            } => {
                let Some(linux_button) = mouse_button_to_linux(button) else {
                    return;
                };
                if !pressed && self.swallowed_buttons.remove(&linux_button) {
                    return;
                }
                if pressed {
                    let (hit, _, _) = self.pointer_target_at(f64::from(x), f64::from(y));
                    let on_popup = self.in_popup_tree(hit);
                    // A press outside a grabbing popup dismisses it and goes nowhere else.
                    if !on_popup && self.dismiss_grab() {
                        self.swallowed_buttons.insert(linux_button);
                        return;
                    }
                    let surface = self.ensure_pointer_at(x, y, time_ms);
                    self.buttons_down.insert(linux_button);
                    self.outbox.push(WaylandCommand::PointerButton {
                        surface,
                        linux_button,
                        pressed: true,
                        time_ms,
                    });
                } else {
                    let surface = self.ensure_pointer_at(x, y, time_ms);
                    self.outbox.push(WaylandCommand::PointerButton {
                        surface,
                        linux_button,
                        pressed: false,
                        time_ms,
                    });
                    self.buttons_down.remove(&linux_button);
                    if self.buttons_down.is_empty() {
                        // Re-evaluate hover now that the implicit pointer grab ended.
                        let _ = self.ensure_pointer_at(x, y, time_ms);
                    }
                }
            }
            SurfaceInput::Scroll { dx, dy, x, y, .. } => {
                if !(dx.is_finite() && dy.is_finite()) || (dx == 0.0 && dy == 0.0) {
                    return;
                }
                let surface = self.ensure_pointer_at(x, y, time_ms);
                // Host deltas are positive for wheel-up; Wayland axis is positive downward.
                self.outbox.push(WaylandCommand::PointerWheel {
                    surface,
                    dx_steps: -f64::from(dx),
                    dy_steps: -f64::from(dy),
                    time_ms,
                });
            }
            SurfaceInput::Paste(_)
            | SurfaceInput::ImeCommit { .. }
            | SurfaceInput::ImePreedit { .. } => {
                // Do not clobber the user's clipboard on IME commits; text-input-v3 will route
                // composed text directly without mutating wl_data_device selection.
            }
        }
    }
}
