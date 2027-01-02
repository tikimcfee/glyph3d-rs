//! Keyboard fly-camera tracking, pointer drag/click dispatch, and W3C key mapping for
//! [`super::Scene3DProvider`].

use glyph_engine::scene::SceneKey;
use glyph_engine::SceneLike;
use glyph_port::{MouseButton, SurfaceInput};

const CLICK_DRAG_THRESHOLD_PX: f32 = 4.0;

/// Held fly-camera keys and pointer drag/click tracking for a 3D scene surface.
#[derive(Default)]
pub(super) struct SceneInputState {
    held_fly_keys: Vec<SceneKey>,
    pointer_pos: (f32, f32),
    drag_origin: Option<(f32, f32)>,
    drag_button: Option<MouseButton>,
    dragged: bool,
}

impl SceneInputState {
    pub(super) fn has_held_fly_keys(&self) -> bool {
        !self.held_fly_keys.is_empty()
    }

    pub(super) fn clear_drag(&mut self) {
        self.drag_button = None;
        self.drag_origin = None;
        self.dragged = false;
    }

    pub(super) fn release_all_fly_keys(&mut self, scene: Option<&mut (dyn SceneLike + 'static)>) {
        let held: Vec<SceneKey> = std::mem::take(&mut self.held_fly_keys);
        if let Some(scene) = scene {
            for sk in held {
                scene.on_key(sk, false);
            }
        }
    }

    /// Route one [`SurfaceInput`] event to `scene` (when ready), returning `true` when the scene
    /// must be marked dirty for redraw.
    pub(super) fn handle_input(
        &mut self,
        event: SurfaceInput,
        scale: f32,
        scene: Option<&mut (dyn SceneLike + 'static)>,
    ) -> bool {
        let Some(scene) = scene else {
            if matches!(event, SurfaceInput::PointerLeave) {
                self.clear_drag();
            }
            return false;
        };
        match event {
            SurfaceInput::Key {
                key,
                code,
                pressed,
                mods,
                ..
            } => {
                // Always deliver key releases so fly-camera keys never latch on focus loss.
                if pressed && (mods.ctrl || mods.super_key) {
                    return false;
                }
                let mapped = code
                    .as_deref()
                    .and_then(super::map_scene_key)
                    .or_else(|| super::map_scene_key(&key));
                if let Some(sk) = mapped {
                    if is_fly_motion_key(sk) {
                        if pressed {
                            if !self.held_fly_keys.contains(&sk) {
                                self.held_fly_keys.push(sk);
                            }
                        } else {
                            self.held_fly_keys.retain(|&k| k != sk);
                        }
                    }
                    scene.on_key(sk, pressed);
                    return true;
                }
                false
            }
            SurfaceInput::PointerMotion { x, y, .. } => {
                let (px, py) = (x * scale, y * scale);
                let (prev_x, prev_y) = self.pointer_pos;
                self.pointer_pos = (px, py);
                scene.on_cursor(px, py);

                if let Some(btn) = self.drag_button {
                    let dx = px - prev_x;
                    let dy = py - prev_y;
                    if let Some((ox, oy)) = self.drag_origin {
                        if (px - ox).hypot(py - oy) >= CLICK_DRAG_THRESHOLD_PX {
                            self.dragged = true;
                        }
                    }
                    if matches!(btn, MouseButton::Left | MouseButton::Right)
                        && (self.dragged || btn == MouseButton::Right)
                    {
                        scene.on_mouse_look(dx, dy);
                        return true;
                    }
                }
                false
            }
            SurfaceInput::PointerButton {
                button,
                pressed,
                x,
                y,
                ..
            } => {
                let (px, py) = (x * scale, y * scale);
                self.pointer_pos = (px, py);
                scene.on_cursor(px, py);
                if pressed {
                    self.drag_button = Some(button);
                    self.drag_origin = Some((px, py));
                    self.dragged = false;
                    false
                } else {
                    let was_click = button == MouseButton::Left && !self.dragged;
                    self.clear_drag();
                    if was_click {
                        scene.on_click(px, py);
                        return true;
                    }
                    false
                }
            }
            SurfaceInput::Scroll { dy, .. } => {
                if dy.abs() > f32::EPSILON {
                    scene.on_scroll(dy);
                    return true;
                }
                false
            }
            SurfaceInput::PointerLeave => {
                self.clear_drag();
                false
            }
            SurfaceInput::Paste(_)
            | SurfaceInput::ImeCommit { .. }
            | SurfaceInput::ImePreedit { .. } => false,
        }
    }
}

/// Map a W3C key code / key name from [`SurfaceInput::Key`] into `glyph-engine`'s [`SceneKey`].
#[must_use]
pub fn map_scene_key(key: &str) -> Option<SceneKey> {
    Some(match key {
        "KeyW" | "w" | "W" => SceneKey::W,
        "KeyA" | "a" | "A" => SceneKey::A,
        "KeyS" | "s" | "S" => SceneKey::S,
        "KeyD" | "d" | "D" => SceneKey::D,
        "KeyE" | "e" | "E" => SceneKey::E,
        "KeyR" | "r" | "R" => SceneKey::R,
        "KeyQ" | "q" | "Q" => SceneKey::Q,
        "KeyF" | "f" | "F" => SceneKey::F,
        "KeyH" | "h" | "H" => SceneKey::H,
        "KeyT" | "t" | "T" => SceneKey::T,
        "KeyX" | "x" | "X" => SceneKey::X,
        "KeyB" | "b" | "B" => SceneKey::B,
        "KeyG" | "g" | "G" => SceneKey::G,
        "KeyC" | "c" | "C" => SceneKey::C,
        "KeyV" | "v" | "V" => SceneKey::V,
        "KeyN" | "n" | "N" => SceneKey::N,
        "KeyP" | "p" | "P" => SceneKey::P,
        "BracketLeft" | "[" => SceneKey::BracketLeft,
        "BracketRight" | "]" => SceneKey::BracketRight,
        "ArrowLeft" => SceneKey::ArrowLeft,
        "ArrowRight" => SceneKey::ArrowRight,
        "Comma" | "," => SceneKey::Comma,
        "Period" | "." => SceneKey::Period,
        "Home" => SceneKey::Home,
        "End" => SceneKey::End,
        _ => return None,
    })
}

fn is_fly_motion_key(key: SceneKey) -> bool {
    matches!(
        key,
        SceneKey::W
            | SceneKey::A
            | SceneKey::S
            | SceneKey::D
            | SceneKey::Q
            | SceneKey::E
            | SceneKey::R
            | SceneKey::F
    )
}
