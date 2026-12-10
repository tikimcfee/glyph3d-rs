//! Pointer input: mouse buttons, motion, wheel, pinch and smart zoom, and which
//! of the canvas or the egui panels a pointer event goes to.

use std::time::Instant;

use wall_core::config::CopyOnSelect;
use wall_core::geom::Point;
use wall_core::input::{Button, Mods};
use wall_core::menu::Verdict;
use wall_core::pointer::{Buttons, GestureKind, PointerEvent, WheelEvent, DRAG_SLOP_PX};
use wall_core::router::CommandReply;
use wall_core::scroll::DeltaMode;
use wall_core::store::FullscreenMode;
use wall_core::wall::{screen_lookup, Wall, WallFrame as Described};
use wall_render::describe::{ConnActionHit, ConnActionKind};
use winit::dpi::PhysicalPosition;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, TouchPhase};

#[cfg(feature = "egui-ui")]
use wall_ui::ui::UiEventOutcome;

use super::App;

/// Maximum pointer drift in logical px between clicks counted as a double click
/// (interval comes live from `wall.config().click_repeat_ms`).
const DOUBLE_CLICK_PX: f64 = 5.0;

/// Lines scrolled per discrete physical mouse-wheel detent (`MouseScrollDelta::LineDelta`),
/// matching Firefox's 3-line `deltaMode = 1` notch and Chrome's ~100 CSS px notch (`~3.3` rows).
const LINES_PER_WHEEL_NOTCH: f64 = 3.0;

/// Logical pixel delta per discrete physical mouse-wheel detent when a `zoomKeys` modifier is
/// held (`WallCamera.js` `WHEEL_ZOOM.pixelsPerNotch = 100`), so a physical `Ctrl+wheel` notch
/// exceeds `WallPointer`'s `PINCH_MAX_DELTA` (`50.0`) and glides by `stepFactor = 1.12`.
const WHEEL_ZOOM_NOTCH_PX: f64 = 100.0;

pub(super) fn button_of(b: MouseButton) -> Option<Button> {
    Some(match b {
        MouseButton::Left => Button::Left,
        MouseButton::Middle => Button::Middle,
        MouseButton::Right => Button::Right,
        MouseButton::Back => Button::Back,
        MouseButton::Forward => Button::Forward,
        MouseButton::Other(_) => return None,
    })
}

#[cfg(feature = "egui-ui")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PointerTarget {
    Ui,
    Wall,
}

/// Decide whether a pointer event at logical window point `pos` belongs to an
/// open `egui` panel (`PointerTarget::Ui`) or to the canvas underneath
/// (`PointerTarget::Wall`).
///
/// - While a wall button press/drag is in flight (`wall_buttons != 0`), moves,
///   wheels, and releases stay with the wall so no gesture is stranded.
/// - While `egui` is actively dragging a widget (`ctx.is_using_pointer()`),
///   events stay with `egui` even if the cursor leads the panel box.
/// - Otherwise, any event over an active `egui` `Area` (`ctx.layer_id_at(pos)`
///   above `Order::Background`, or `egui_wants_pointer_input` / `is_pointer_over_area`
///   when `pos` matches `ctx.pointer_latest_pos()`) goes to `egui`, and
///   everything else goes to the wall.
#[cfg(feature = "egui-ui")]
pub(super) fn pointer_target(
    ui_active: bool,
    ctx: &egui::Context,
    pos: Point,
    wall_buttons: u8,
) -> PointerTarget {
    if wall_buttons != 0 || !ui_active {
        return PointerTarget::Wall;
    }
    let p = egui::pos2(pos.x as f32, pos.y as f32);
    let over_area = ctx
        .layer_id_at(p)
        .is_some_and(|layer| layer.order != egui::Order::Background);
    let over_settled = ctx.pointer_latest_pos().is_some_and(|lp| {
        (lp - p).length_sq() <= 1.0
            && (ctx.egui_wants_pointer_input() || ctx.is_pointer_over_egui())
    });
    if ctx.egui_is_using_pointer() || over_area || over_settled {
        PointerTarget::Ui
    } else {
        PointerTarget::Wall
    }
}

/// Convert a winit [`MouseScrollDelta`] + [`TouchPhase`] into the browser DOM wheel convention
/// `(delta_x, delta_y, DeltaMode)` expected by `wall_core::pointer::WallPointer`.
///
/// - **Sign & Natural Scrolling**: On macOS (`macos/view.rs`), Wayland (`libinput`), and X11,
///   winit already incorporates the OS natural-scrolling setting and reports positive deltas when
///   content moves right/down (scrolling up/left). DOM `WheelEvent` uses the opposite sign
///   (`+deltaY` scrolls down, moving content up), so both axes negate.
/// - **1:1 Trackpad Pan**: `PixelDelta` is in physical pixels (`scrollingDelta * scale_factor`),
///   so dividing by `scale_factor` produces exact 1:1 logical pixel travel at every camera zoom.
/// - **Mouse Wheel Detents (`LineDelta`)**: winit reports `±1.0` per physical wheel detent on
///   Wayland (`discrete`), X11 (`Button4/5` / `XInput2`), and macOS non-precise mice. Plain
///   scroll scales by [`LINES_PER_WHEEL_NOTCH`] (`3.0` lines in `DeltaMode::Line`, keeping
///   `TerminalScroller.trackpad = false`); wheel-zoom scales by [`WHEEL_ZOOM_NOTCH_PX`]
///   (`100.0` px in `DeltaMode::Pixel`) so one detent glides by `WHEEL_ZOOM.step_factor` (`1.12x`)
///   instead of falling under `WallPointer`'s `50 px` trackpad-pinch heuristic.
/// - **TouchPhase & Momentum**: Zero-delta bookends (`MayBegin`, `Ended`, Wayland `axis_stop`)
///   and `TouchPhase::Cancelled` return `None` so they do not extend `WheelStreamGate`'s `140 ms`
///   quiet window after a gesture ends. `TouchPhase::Started` / `Ended` deliberately do **not**
///   reset `WheelStreamGate`, because macOS emits `Ended` (finger lift) followed ~8 ms later by
///   `Started` (`momentumPhase == Began`); keeping the latch intact across that transition stops
///   a canvas pan flick from hijacking a focused terminal that slides under a stationary cursor.
fn convert_scroll_delta(
    delta: MouseScrollDelta,
    phase: TouchPhase,
    scale_factor: f64,
    mods: Mods,
    zoom_keys: &str,
) -> Option<(f64, f64, DeltaMode)> {
    if phase == TouchPhase::Cancelled {
        return None;
    }
    let sf = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    let (dx, dy, mode) = match delta {
        MouseScrollDelta::PixelDelta(PhysicalPosition { x, y }) => {
            (-x / sf, -y / sf, DeltaMode::Pixel)
        }
        MouseScrollDelta::LineDelta(x, y) => {
            let (lx, ly) = (f64::from(x), f64::from(y));
            let zooming = wall_core::chord::zooms_wheel(mods, zoom_keys).unwrap_or(false);
            if zooming {
                (
                    -lx * WHEEL_ZOOM_NOTCH_PX,
                    -ly * WHEEL_ZOOM_NOTCH_PX,
                    DeltaMode::Pixel,
                )
            } else {
                (
                    -lx * LINES_PER_WHEEL_NOTCH,
                    -ly * LINES_PER_WHEEL_NOTCH,
                    DeltaMode::Line,
                )
            }
        }
    };
    if !dx.is_finite() || !dy.is_finite() || (dx == 0.0 && dy == 0.0) {
        return None;
    }
    Some((dx, dy, mode))
}

/// Convert a winit [`WindowEvent::PinchGesture`] `delta` (`NSEvent.magnification`) into the
/// multiplicative zoom factor passed to `Wall::pinch`.
///
/// Browsers map `magnification` to `WheelEvent { ctrlKey: true, deltaY: -100 * delta }`, which
/// `WallPointer.js` turns into `Math.exp(-dy * 0.01) = Math.exp(delta)`. `delta.exp()` matches
/// that exact rate, stays strictly positive for every finite `delta`, and composes exact across
/// frame subdivisions (`exp(a) * exp(b) == exp(a + b)`).
fn pinch_zoom_factor(delta: f64, phase: TouchPhase) -> Option<f64> {
    if phase == TouchPhase::Cancelled || !delta.is_finite() || delta == 0.0 {
        return None;
    }
    Some(delta.exp())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SmartZoomTarget {
    Terminal(String),
    Group(String),
    Canvas,
}

pub(super) fn smart_zoom_target_at(described: &Described, pt: Point) -> SmartZoomTarget {
    let vw = described.viewport.w;
    let vh = described.viewport.h;
    let cam = described.camera;

    let mut best_term: Option<(f64, &str)> = None;
    for t in &described.terminals {
        let sb = cam.to_screen_box(t.body_rect, vw, vh);
        let in_body = pt.x >= sb.left && pt.x <= sb.right && pt.y >= sb.top && pt.y <= sb.bottom;
        let in_bar = described.title_bars.iter().any(|b| {
            if b.terminal_id != t.id {
                return false;
            }
            let bb = cam.to_screen_box(b.rect, vw, vh);
            pt.x >= bb.left && pt.x <= bb.right && pt.y >= bb.top && pt.y <= bb.bottom
        });
        if (in_body || in_bar) && best_term.is_none_or(|(z, _)| t.z >= z) {
            best_term = Some((t.z, t.id.as_str()));
        }
    }
    if let Some((_, id)) = best_term {
        return SmartZoomTarget::Terminal(id.to_string());
    }
    for g in &described.groups {
        let hb = cam.to_screen_box(g.header_rect, vw, vh);
        if pt.x >= hb.left && pt.x <= hb.right && pt.y >= hb.top && pt.y <= hb.bottom {
            return SmartZoomTarget::Group(g.id.clone());
        }
    }
    SmartZoomTarget::Canvas
}

/// Find the terminal body hit by a middle-click paste at `pt`, matching `WallPointer::on_down`
/// (`HitPart::Body` inside the 6 px resize-edge band on the open canvas, or the active pane in
/// fullscreen).
fn middle_paste_target_at(described: &Described, pt: Point) -> Option<String> {
    const EDGE_GRAB_PX: f64 = 6.0;
    if let Some(fb) = &described.fullscreen_backdrop {
        if fb.mode == FullscreenMode::Single {
            return Some(fb.target.clone());
        }
    }
    let vw = described.viewport.w;
    let vh = described.viewport.h;
    let cam = described.camera;
    let mut best: Option<(f64, &str)> = None;
    for t in &described.terminals {
        let sb = cam.to_screen_box(t.body_rect, vw, vh);
        let inset_x = if sb.right - sb.left > EDGE_GRAB_PX * 3.0 {
            EDGE_GRAB_PX
        } else {
            0.0
        };
        let inset_y = if sb.bottom - sb.top > EDGE_GRAB_PX * 3.0 {
            EDGE_GRAB_PX
        } else {
            0.0
        };
        if pt.x >= sb.left + inset_x
            && pt.x <= sb.right - inset_x
            && pt.y >= sb.top + inset_y
            && pt.y <= sb.bottom - inset_y
            && best.is_none_or(|(z, _)| t.z >= z)
        {
            best = Some((t.z, t.id.as_str()));
        }
    }
    best.map(|(_, id)| id.to_string())
}

/// Dispatch a canvas pointer press (`!ui_pointer`) after docked inputs have been blurred
/// and egui focus surrendered. Clears stale `FieldFocus`, then opens (or moves) the wall's
/// context menu on a secondary press unless a focused mouse-reporting program claims it.
///
/// Returns `true` when the secondary press was handled as a context menu (no wall drag
/// started); `false` when the press was forwarded to `Wall::pointer_down`.
fn dispatch_canvas_press(
    wall: &mut Wall,
    ev: &PointerEvent,
    secondary: bool,
    lookup: &dyn wall_core::wall::ScreenLookup,
) -> bool {
    wall.set_field_focus(wall_core::keymap::FieldFocus::None);
    // A secondary press (right-click, or Ctrl+left-click on macOS) opens (or moves) the wall's
    // menu unless a focused mouse-reporting program claims it; no browser-menu passthrough.
    if secondary {
        if wall.menu().is_some() {
            let _ = wall.run("wall.menu close");
        }
        if wall.context_menu(ev.x, ev.y, ev.mods).verdict != Verdict::Program {
            return true;
        }
    }
    wall.pointer_down(ev, lookup);
    false
}

/// Executes a clicked title-bar pill (`Retry`, `Dismiss`, `Take`) or in-panel overlay /
/// 2-step resize-confirm button against `wall`.
pub(super) fn apply_conn_action(wall: &mut Wall, tid: &str, kind: ConnActionKind) -> CommandReply {
    match kind {
        ConnActionKind::Retry => wall.retry_terminal(tid),
        ConnActionKind::Dismiss => wall.dismiss_terminal(tid),
        ConnActionKind::Take => wall.take_terminal(tid, true),
        ConnActionKind::ConfirmTakeResize => wall.confirm_resize_take(tid),
        ConnActionKind::CancelTakeResize => {
            let cleared = wall.cancel_resize_take(Some(tid));
            CommandReply::ok(
                if cleared {
                    format!("cancelled resize for {tid}")
                } else {
                    format!("no pending resize for {tid}")
                },
                None,
            )
        }
        ConnActionKind::ConfirmTakeResizeBackdrop => CommandReply::ok("confirm card", None),
    }
}

/// Resolves a clickable non-`Live` badge/button or floating confirm card at logical screen point
/// `(x, y)` while ensuring an overlapping higher-Z panel, group header, group frame, or split
/// divider cannot click through to an occluded card.
fn hit_conn_action_at<'a>(
    wall: Option<&Wall>,
    hits: &'a [ConnActionHit],
    x: f64,
    y: f64,
) -> Option<(&'a str, ConnActionKind)> {
    if hits.is_empty() {
        return None;
    }
    let wall = wall?;
    let world = wall.camera().to_world(Point::new(x, y));
    let frontmost = match wall.hit(world) {
        Some(wall_core::pointer::CanvasHit::Terminal { id, .. }) => id,
        _ => return None,
    };
    hits.iter()
        .rev()
        .find(|h| h.terminal_id == frontmost && h.contains_screen(x, y))
        .map(|h| (h.terminal_id.as_str(), h.kind))
}

impl App {
    pub(super) fn pointer(&self, button: Option<Button>) -> PointerEvent {
        PointerEvent {
            pointer_id: 1,
            x: self.cursor.x,
            y: self.cursor.y,
            button,
            buttons: Buttons(self.buttons),
            mods: self.mods(),
            time_ms: self.now_ms(),
        }
    }

    #[cfg(feature = "egui-ui")]
    pub(super) fn pointer_goes_to_ui(&self, ui_outcome: &UiEventOutcome) -> bool {
        if self.buttons != 0 {
            return false;
        }
        if ui_outcome.consumed {
            return true;
        }
        self.gfx
            .as_ref()
            .and_then(|g| g.ui.as_ref())
            .is_some_and(|ui| {
                pointer_target(ui.is_active(), ui.context(), self.cursor, self.buttons)
                    == PointerTarget::Ui
            })
    }

    fn hit_scrollback_pill(&self, x: f64, y: f64) -> Option<&str> {
        self.scrollback_pills
            .iter()
            .rev()
            .find(|p| p.contains_screen(x, y))
            .map(|p| p.terminal_id.as_str())
    }

    fn hit_conn_action(&self, x: f64, y: f64) -> Option<(&str, ConnActionKind)> {
        hit_conn_action_at(self.wall.as_ref(), &self.conn_actions, x, y)
    }

    pub(super) fn move_cursor(&mut self, x: f64, y: f64) {
        self.cursor = Point::new(x, y);
        if self.buttons == 0 {
            self.camera_gesture_until = None;
        }
        if (self.buttons & Buttons::MIDDLE.0) != 0
            && self
                .middle_press_pos
                .is_some_and(|p| (x - p.x).hypot(y - p.y) > DRAG_SLOP_PX)
        {
            self.middle_dragged = true;
        }
        if let Some(pressed_tid) = self.pressed_scrollback_pill.as_deref() {
            let over = (self.hit_scrollback_pill(x, y) == Some(pressed_tid))
                .then(|| pressed_tid.to_owned());
            if over != self.hovered_scrollback_pill {
                self.hovered_scrollback_pill = over;
                self.redraw();
            }
            return;
        }
        if let Some((pressed_tid, pressed_kind)) = self.pressed_conn_action.as_ref() {
            let pressed_tid = pressed_tid.as_str();
            let pressed_kind = *pressed_kind;
            let over = (self.hit_conn_action(x, y) == Some((pressed_tid, pressed_kind)))
                .then(|| (pressed_tid.to_owned(), pressed_kind));
            if over != self.hovered_conn_action {
                self.hovered_conn_action = over;
                self.redraw();
            }
            return;
        }
        let hovered_pill = if self.buttons == 0 {
            self.hit_scrollback_pill(x, y).map(str::to_owned)
        } else {
            None
        };
        let hovered_conn = if self.buttons == 0 {
            self.hit_conn_action(x, y)
                .map(|(id, kind)| (id.to_owned(), kind))
        } else {
            None
        };
        let pill_hover_changed = hovered_pill != self.hovered_scrollback_pill
            || hovered_conn != self.hovered_conn_action;
        self.hovered_scrollback_pill = hovered_pill;
        self.hovered_conn_action = hovered_conn;
        let ev = self.pointer(None);
        if let (Some(wall), Some(terms)) = (&mut self.wall, &self.terms) {
            let lookup = screen_lookup(|id| terms.screen(id));
            wall.pointer_move(&ev, &lookup);
        }
        self.apply_effects();
        if self.hovered_scrollback_pill.is_some()
            || self
                .hovered_conn_action
                .as_ref()
                .is_some_and(|(_, kind)| kind.is_interactive_button())
        {
            if let Some(g) = &self.gfx {
                g.window.set_cursor(winit::window::CursorIcon::Pointer);
            }
        }
        if pill_hover_changed {
            self.redraw();
        }
    }

    pub(super) fn cursor_left(&mut self) {
        let mut changed = self.hovered_scrollback_pill.take().is_some();
        if self.hovered_conn_action.take().is_some() {
            changed = true;
        }
        if let Some(wall) = &mut self.wall {
            if wall.pointer_leave() {
                changed = true;
            }
        }
        self.apply_effects();
        if changed {
            self.redraw();
        }
    }

    pub(super) fn pinch(&mut self, delta: f64, phase: TouchPhase) {
        let factor = pinch_zoom_factor(delta, phase);
        if let Some(wall) = &mut self.wall {
            // An open menu holds the gesture: nothing moves, nothing to redraw.
            if wall.menu_holds_gestures() {
                return;
            }
            if wall.fullscreen().active() {
                self.apply_effects();
                self.redraw();
                return;
            }
            if let Some(f) = factor {
                wall.pinch(self.cursor.x, self.cursor.y, f);
                self.camera_gesture_until =
                    Some(Instant::now() + std::time::Duration::from_millis(150));
            }
        }
        self.apply_effects();
        self.redraw();
    }

    pub(super) fn smart_zoom(&mut self) {
        if let Some(wall) = &mut self.wall {
            // A two-finger double tap is also two right-clicks: the menu they open stays.
            if wall.menu_holds_gestures() {
                return;
            }
            if wall.fullscreen().active() {
                self.apply_effects();
                self.redraw();
                return;
            }
            let described = wall.frame();
            match smart_zoom_target_at(&described, self.cursor) {
                SmartZoomTarget::Terminal(id) => {
                    let pre = wall.camera().clone();
                    let _ = wall.run(format!("wall.reveal {id}"));
                    if wall.camera().target().is_some_and(|t| pre.is_at(t)) {
                        let _ = wall.run("wall.fit");
                    }
                }
                SmartZoomTarget::Group(gid) => {
                    let pre = wall.camera().clone();
                    let _ = wall.run(format!("wall.group.frame {gid}"));
                    if wall.camera().target().is_some_and(|t| pre.is_at(t)) {
                        let _ = wall.run("wall.fit");
                    }
                }
                SmartZoomTarget::Canvas => {
                    let _ = wall.run("wall.fit");
                }
            }
        }
        self.apply_effects();
        self.redraw();
    }

    pub(super) fn wheel_at(&mut self, delta: MouseScrollDelta, phase: TouchPhase, time_ms: f64) {
        let sf = self.scale_factor();
        let mods = self.mods();
        let zoom_keys = self
            .wall
            .as_ref()
            .map_or("ctrl alt meta", |w| w.config().zoom_keys.as_str());
        // A trackpad's touch-down (`Started` with no motion) moves nothing; it used to close
        // the menu, which a two-finger right-click sends with it (`Wall::menu_holds_gestures`).
        let Some((dx, dy, mode)) = convert_scroll_delta(delta, phase, sf, mods, zoom_keys) else {
            return;
        };
        if self.wall.as_ref().is_some_and(|w| w.menu_holds_gestures()) {
            return;
        }
        let ev = WheelEvent {
            x: self.cursor.x,
            y: self.cursor.y,
            delta_x: dx,
            delta_y: dy,
            delta_mode: mode,
            mods,
            time_ms,
        };
        if let Some(wall) = &mut self.wall {
            wall.wheel(&ev);
            self.camera_gesture_until =
                Some(Instant::now() + std::time::Duration::from_millis(150));
        }
        self.apply_effects();
        self.redraw();
    }

    pub(super) fn wheel(&mut self, delta: MouseScrollDelta, phase: TouchPhase) {
        let time_ms = self.now_ms();
        self.wheel_at(delta, phase, time_ms);
    }

    pub(super) fn mouse(&mut self, state: ElementState, button: MouseButton) {
        let Some(b) = button_of(button) else { return };
        let bit = Buttons::from_button(b).0;
        let pressed = state == ElementState::Pressed;
        if pressed {
            self.buttons |= bit;
        } else {
            self.buttons &= !bit;
        }
        let ev = self.pointer(Some(b));
        let secondary = wall_core::menu::is_secondary_press(b, ev.mods);
        if b == Button::Left && !secondary {
            if pressed {
                if let Some(tid) = self.hit_scrollback_pill(ev.x, ev.y).map(str::to_owned) {
                    self.pressed_scrollback_pill = Some(tid);
                    return;
                }
                if let Some((tid, kind)) = self
                    .hit_conn_action(ev.x, ev.y)
                    .map(|(id, k)| (id.to_owned(), k))
                {
                    self.pressed_conn_action = Some((tid, kind));
                    return;
                }
            } else if let Some(pressed_tid) = self.pressed_scrollback_pill.take() {
                let still_inside =
                    self.hit_scrollback_pill(ev.x, ev.y) == Some(pressed_tid.as_str());
                if still_inside {
                    if let (Some(wall), Some(terms)) = (&mut self.wall, &self.terms) {
                        let lookup = screen_lookup(|id| terms.screen(id));
                        let _ = wall.run_with_screens(
                            format!("terminal.scroll {pressed_tid} live"),
                            &lookup,
                        );
                    }
                    self.hovered_scrollback_pill = None;
                    self.apply_effects();
                    self.redraw();
                }
                return;
            } else if let Some((pressed_tid, pressed_kind)) = self.pressed_conn_action.take() {
                let still_inside =
                    self.hit_conn_action(ev.x, ev.y) == Some((pressed_tid.as_str(), pressed_kind));
                if still_inside && pressed_kind.is_interactive_button() {
                    if let Some(wall) = &mut self.wall {
                        let _ = apply_conn_action(wall, &pressed_tid, pressed_kind);
                    }
                    self.hovered_conn_action = None;
                    self.ui_epoch += 1;
                    self.apply_effects();
                    self.redraw();
                }
                return;
            }
        }
        if pressed && b == Button::Middle {
            self.middle_press_pos = Some(Point::new(ev.x, ev.y));
            self.middle_dragged = false;
        }
        // On Linux (or in `GLYPH_WALL_CLIPBOARD=memory` tests), an un-dragged middle-click on a
        // terminal body pastes the OS `PRIMARY` selection when non-empty (unless a focused DECSET
        // mouse-reporting program claimed the middle press), falling back to the wall's internal
        // `selection_clipboard` when `PRIMARY` is empty.
        if !pressed && b == Button::Middle && !self.middle_dragged {
            self.middle_press_pos = None;
            let primary_target = self.wall.as_mut().and_then(|wall| {
                if !matches!(
                    wall.pointer().active_gesture(),
                    Some(GestureKind::Pan | GestureKind::FsPaste)
                ) {
                    return None;
                }
                let described = wall.frame();
                middle_paste_target_at(&described, Point::new(ev.x, ev.y))
            });
            if let Some(tid) = primary_target {
                if let Some(primary_text) = self.read_primary_selection() {
                    if let Some(wall) = &mut self.wall {
                        wall.pointer_cancel(&ev);
                        wall.deliver_clipboard(&tid, &primary_text);
                    }
                    self.apply_effects();
                    self.redraw();
                    return;
                }
            }
        }
        let mut new_primary: Option<String> = None;
        {
            let (Some(wall), Some(terms)) = (&mut self.wall, &self.terms) else {
                return;
            };
            let lookup = screen_lookup(|id| terms.screen(id));
            if pressed {
                #[cfg(feature = "egui-ui")]
                {
                    self.panels.blur_docked_inputs();
                    if let Some(ui) = self.gfx.as_ref().and_then(|g| g.ui.as_ref()) {
                        ui.surrender_focus();
                    }
                }
                if dispatch_canvas_press(wall, &ev, secondary, &lookup) {
                    self.apply_effects();
                    self.redraw();
                    return;
                }
            } else {
                wall.pointer_up(&ev, &lookup);
                if b == Button::Left && !secondary {
                    if wall.config().copy_on_select != CopyOnSelect::False {
                        let sel_clip = wall.model().selection_clipboard();
                        if !sel_clip.is_empty() && sel_clip != self.last_synced_selection_clip {
                            self.last_synced_selection_clip = sel_clip.to_owned();
                            new_primary = Some(sel_clip.to_owned());
                        }
                    }
                    let here = Point::new(ev.x, ev.y);
                    let click_repeat_ms = wall.config().click_repeat_ms;
                    let double = self.last_release.is_some_and(|(t, p)| {
                        ev.time_ms - t <= click_repeat_ms
                            && (p.x - here.x).abs() <= DOUBLE_CLICK_PX
                            && (p.y - here.y).abs() <= DOUBLE_CLICK_PX
                    });
                    if double {
                        wall.pointer_double_click(&ev);
                        self.last_release = None;
                    } else {
                        self.last_release = Some((ev.time_ms, here));
                    }
                }
            }
        }
        if let Some(primary_text) = new_primary {
            self.write_primary_selection(primary_text);
        }
        self.apply_effects();
        self.redraw();
    }
}

#[cfg(all(test, feature = "egui-ui"))]
mod tests {
    use super::*;

    fn draw_right_sidebar_area(ctx: &egui::Context, events: Vec<egui::Event>) -> bool {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 800.0),
            )),
            events,
            ..Default::default()
        };
        let full = wall_ui::ui::headless_pass(ctx, raw, |root_ui| {
            egui::Area::new(egui::Id::new("test_panel"))
                .order(egui::Order::Foreground)
                .fixed_pos(egui::pos2(952.0, 0.0))
                .default_size(egui::vec2(248.0, 800.0))
                .interactable(true)
                .show(root_ui.ctx(), |ui| {
                    if ui.is_sizing_pass() {
                        ui.ctx().request_discard("test_panel initial sizing");
                    }
                    let (rect, _) = ui.allocate_exact_size(
                        egui::vec2(248.0, 800.0),
                        egui::Sense::click_and_drag(),
                    );
                    ui.painter().rect_filled(rect, 0.0, egui::Color32::BLACK);
                });
        });
        !full.shapes.is_empty()
    }

    #[test]
    fn pointer_target_blocks_clicks_wheels_and_drags_over_open_panels_and_passes_canvas() {
        let ctx = egui::Context::default();

        // Inactive UI: every point goes to the wall.
        assert_eq!(
            pointer_target(false, &ctx, Point::new(1050.0, 200.0), 0),
            PointerTarget::Wall
        );

        // Open docked right panel covering x in [952..1200], y in [0..800].
        let active = draw_right_sidebar_area(&ctx, Vec::new());
        assert!(active);

        // Points inside the open panel route to `Ui` (even before any `PointerMoved` ran in `ctx`);
        // points on the uncovered canvas route to `Wall`.
        assert_eq!(
            pointer_target(true, &ctx, Point::new(1050.0, 200.0), 0),
            PointerTarget::Ui
        );
        assert_eq!(
            pointer_target(true, &ctx, Point::new(400.0, 300.0), 0),
            PointerTarget::Wall
        );

        // Settled hover over the panel sets `is_pointer_over_egui()` / `egui_wants_pointer_input()`;
        // moving off onto the canvas between frames still routes the live canvas point to `Wall`.
        let _ = draw_right_sidebar_area(
            &ctx,
            vec![egui::Event::PointerMoved(egui::pos2(1050.0, 200.0))],
        );
        assert!(ctx.is_pointer_over_egui());
        assert_eq!(
            pointer_target(true, &ctx, Point::new(1050.0, 200.0), 0),
            PointerTarget::Ui
        );
        assert_eq!(
            pointer_target(true, &ctx, Point::new(300.0, 300.0), 0),
            PointerTarget::Wall
        );

        // An active egui drag (`egui_is_using_pointer()`) keeps the pointer even if the cursor moves
        // outside the panel's bounds mid-drag.
        let _ = draw_right_sidebar_area(
            &ctx,
            vec![
                egui::Event::PointerMoved(egui::pos2(1050.0, 200.0)),
                egui::Event::PointerButton {
                    pos: egui::pos2(1050.0, 200.0),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        let _ = draw_right_sidebar_area(
            &ctx,
            vec![egui::Event::PointerMoved(egui::pos2(900.0, 200.0))],
        );
        assert!(ctx.egui_is_using_pointer());
        assert_eq!(
            pointer_target(true, &ctx, Point::new(900.0, 200.0), 0),
            PointerTarget::Ui
        );

        // Release egui drag; a drag started on the wall (`wall_buttons != 0`) stays with `Wall`
        // even when passing across an open panel.
        let _ = draw_right_sidebar_area(
            &ctx,
            vec![egui::Event::PointerButton {
                pos: egui::pos2(900.0, 200.0),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(!ctx.egui_is_using_pointer());
        assert_eq!(
            pointer_target(true, &ctx, Point::new(1050.0, 200.0), Buttons::LEFT.0),
            PointerTarget::Wall
        );
    }
}

#[cfg(test)]
mod pointer_fidelity_tests {
    use super::*;
    use wall_core::layout::Size;
    use wall_core::model::WallEffect;
    use wall_core::wall::TerminalAppeared;
    use wall_core::wall::Wall;
    use wall_core::wall::WallOptions as RulesOptions;

    fn drain_scroll_lines(wall: &mut Wall) -> i32 {
        wall.drain_effects()
            .into_iter()
            .filter_map(|e| match e {
                WallEffect::ScrollTerminal { lines, .. } => Some(lines),
                _ => None,
            })
            .sum()
    }

    #[test]
    fn trackpad_pixel_delta_pans_one_to_one_at_every_zoom_and_respects_natural_sign() {
        for &zoom in &[0.45_f64, 1.0, 3.75, 20.0] {
            let mut wall = Wall::in_memory(RulesOptions {
                viewport: Size::new(1600.0, 1000.0),
                scale_factor: 2.0,
                ..RulesOptions::default()
            });
            let cur_z = wall.camera().zoom();
            wall.pinch(800.0, 500.0, zoom / cur_z);
            assert!((wall.camera().zoom() - zoom).abs() < 1e-6);
            let anchor_world = Point::new(12.0, -8.0);
            let before_px = wall.camera().to_screen(anchor_world);

            // Recorded macOS two-finger swipe right (+42 pt) & down (+18 pt) on a 2x Retina
            // display: winit delivers `PhysicalPosition(84.0, 36.0)` across Started -> Moved -> Ended.
            let recorded = [
                (TouchPhase::Started, 0.0, 0.0, 0.0),
                (TouchPhase::Moved, 50.0, 20.0, 8.0),
                (TouchPhase::Moved, 34.0, 16.0, 16.0),
                (TouchPhase::Ended, 0.0, 0.0, 24.0),
            ];
            for (phase, px_x, px_y, t_ms) in recorded {
                if let Some((dx, dy, mode)) = convert_scroll_delta(
                    MouseScrollDelta::PixelDelta(PhysicalPosition::new(px_x, px_y)),
                    phase,
                    2.0,
                    Mods::default(),
                    "ctrl alt meta",
                ) {
                    wall.wheel(&WheelEvent {
                        x: 800.0,
                        y: 500.0,
                        delta_x: dx,
                        delta_y: dy,
                        delta_mode: mode,
                        mods: Mods::default(),
                        time_ms: t_ms,
                    });
                }
            }

            let after_px = wall.camera().to_screen(anchor_world);
            assert!(
                (after_px.x - (before_px.x + 42.0)).abs() < 1e-6
                    && (after_px.y - (before_px.y + 18.0)).abs() < 1e-6,
                "zoom={zoom}: world content moved ({:.4}, {:.4}) logical px instead of (+42, +18)",
                after_px.x - before_px.x,
                after_px.y - before_px.y,
            );
        }
    }

    #[test]
    fn canvas_pan_flick_with_macos_momentum_never_hijacks_sliding_terminal_until_pointer_moves() {
        let mut wall = Wall::in_memory(RulesOptions {
            viewport: Size::new(1600.0, 1000.0),
            scale_factor: 2.0,
            ..RulesOptions::default()
        });
        wall.terminal_appeared(TerminalAppeared::new("t1", 80, 24));
        wall.run("wall.focus t1");
        wall.run("wall.fit");
        for i in 1..=60 {
            wall.tick(1.0 / 60.0, f64::from(i) * 16.0);
        }
        wall.pinch(800.0, 500.0, 0.5);
        let _ = wall.drain_effects();

        let described = wall.frame();
        let t1_box = described.camera.to_screen_box(
            described.terminals[0].body_rect,
            described.viewport.w,
            described.viewport.h,
        );
        // Place stationary cursor 80 px to the left of focused `t1` (empty paper), then flick
        // left (`scrollingDeltaX < 0`) so `t1` slides directly underneath `(cursor_x, cursor_y)`
        // right as macOS switches from finger lift (`Ended`) to `momentumPhase::Began` (`Started`).
        let cursor_x = t1_box.left - 80.0;
        let cursor_y = 0.5 * (t1_box.top + t1_box.bottom);
        assert!(cursor_x > 20.0);

        let flick_and_momentum = [
            (TouchPhase::Started, 0.0, 0.0, 1000.0),
            (TouchPhase::Moved, -60.0, -10.0, 1008.0),
            (TouchPhase::Moved, -60.0, -10.0, 1016.0),
            (TouchPhase::Ended, 0.0, 0.0, 1024.0), // fingers lift
            (TouchPhase::Started, -50.0, -24.0, 1032.0), // macOS momentumPhase == Began!
            (TouchPhase::Moved, -40.0, -30.0, 1040.0), // t1 is now squarely under cursor!
            (TouchPhase::Moved, -20.0, -30.0, 1048.0),
            (TouchPhase::Ended, 0.0, 0.0, 1056.0), // momentum ends
        ];
        for (phase, pt_x, pt_y, t_ms) in flick_and_momentum {
            if let Some((dx, dy, mode)) = convert_scroll_delta(
                MouseScrollDelta::PixelDelta(PhysicalPosition::new(pt_x * 2.0, pt_y * 2.0)),
                phase,
                2.0,
                Mods::default(),
                "ctrl alt meta",
            ) {
                wall.wheel(&WheelEvent {
                    x: cursor_x,
                    y: cursor_y,
                    delta_x: dx,
                    delta_y: dy,
                    delta_mode: mode,
                    mods: Mods::default(),
                    time_ms: t_ms,
                });
            }
        }
        // Confirm `t1` really slid under `(cursor_x, cursor_y)` yet received 0 scroll lines.
        let after = wall.frame();
        let slid_box = after.camera.to_screen_box(
            after.terminals[0].body_rect,
            after.viewport.w,
            after.viewport.h,
        );
        assert!(
            cursor_x >= slid_box.left && cursor_x <= slid_box.right,
            "expected t1 ({:.1}..{:.1}) to slide under cursor_x={cursor_x:.1}",
            slid_box.left,
            slid_box.right
        );
        assert_eq!(drain_scroll_lines(&mut wall), 0);

        // Moving the pointer > LATCH_SLOP_PX (24 px) inside `t1` breaks the canvas latch so the
        // user can immediately scroll `t1` without waiting 140 ms; then moving the pointer > 24 px
        // off `t1` mid-momentum stops scrolling `t1`.
        let inside_x = cursor_x + 40.0;
        let (dx, dy, mode) = convert_scroll_delta(
            MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, 120.0)),
            TouchPhase::Moved,
            2.0,
            Mods::default(),
            "ctrl alt meta",
        )
        .unwrap();
        wall.wheel(&WheelEvent {
            x: inside_x,
            y: cursor_y,
            delta_x: dx,
            delta_y: dy,
            delta_mode: mode,
            mods: Mods::default(),
            time_ms: 1064.0,
        });
        assert!(
            drain_scroll_lines(&mut wall) > 0,
            "moving >24px onto focused t1 should scroll t1"
        );

        let outside_x = slid_box.left - 40.0;
        wall.wheel(&WheelEvent {
            x: outside_x,
            y: cursor_y,
            delta_x: dx,
            delta_y: dy,
            delta_mode: mode,
            mods: Mods::default(),
            time_ms: 1072.0,
        });
        assert_eq!(
            drain_scroll_lines(&mut wall),
            0,
            "momentum must stop scrolling t1 once pointer moves >24px off it"
        );
    }

    #[test]
    fn mouse_wheel_line_delta_scrolls_three_lines_per_notch_and_zooms_by_step_factor() {
        let mut wall = Wall::in_memory(RulesOptions {
            viewport: Size::new(1600.0, 1000.0),
            scale_factor: 1.0,
            ..RulesOptions::default()
        });
        wall.terminal_appeared(TerminalAppeared::new("t1", 80, 24));
        wall.run("wall.focus t1");
        wall.run("wall.fit");
        for i in 1..=60 {
            wall.tick(1.0 / 60.0, f64::from(i) * 16.0);
        }
        wall.pinch(800.0, 500.0, 0.5);
        let _ = wall.drain_effects();
        let described = wall.frame();
        let sb = described.camera.to_screen_box(
            described.terminals[0].body_rect,
            described.viewport.w,
            described.viewport.h,
        );
        let (cx, cy) = (0.5 * (sb.left + sb.right), 0.5 * (sb.top + sb.bottom));

        // One upward wheel detent (`LineDelta(0, 1)`): 1 immediate lead line + 2 glided = 3 lines.
        let (dx, dy, mode) = convert_scroll_delta(
            MouseScrollDelta::LineDelta(0.0, 1.0),
            TouchPhase::Moved,
            1.0,
            Mods::default(),
            "ctrl alt meta",
        )
        .unwrap();
        assert_eq!(mode, DeltaMode::Line);
        assert_eq!(dy, -3.0);
        wall.wheel(&WheelEvent {
            x: cx,
            y: cy,
            delta_x: dx,
            delta_y: dy,
            delta_mode: mode,
            mods: Mods::default(),
            time_ms: 2000.0,
        });
        let mut total_lines = drain_scroll_lines(&mut wall);
        for i in 1..=30 {
            wall.tick(1.0 / 60.0, 2000.0 + f64::from(i) * 16.0);
            total_lines += drain_scroll_lines(&mut wall);
        }
        assert_eq!(total_lines, 3);

        // `Ctrl + LineDelta(0, 1)` glides camera zoom by exact `WHEEL_ZOOM.step_factor` (`1.12x`).
        let z0 = wall.camera().zoom();
        let anchor_before = wall.camera().to_world(Point::new(420.0, 310.0));
        let ctrl = Mods {
            ctrl: true,
            ..Mods::default()
        };
        let (zdx, zdy, zmode) = convert_scroll_delta(
            MouseScrollDelta::LineDelta(0.0, 1.0),
            TouchPhase::Moved,
            1.0,
            ctrl,
            "ctrl alt meta",
        )
        .unwrap();
        assert_eq!(zmode, DeltaMode::Pixel);
        assert_eq!(zdy, -100.0);
        wall.wheel(&WheelEvent {
            x: 420.0,
            y: 310.0,
            delta_x: zdx,
            delta_y: zdy,
            delta_mode: zmode,
            mods: ctrl,
            time_ms: 3000.0,
        });
        for i in 1..=60 {
            wall.tick(1.0 / 60.0, 3000.0 + f64::from(i) * 16.0);
        }
        let z1 = wall.camera().zoom();
        let anchor_after = wall.camera().to_world(Point::new(420.0, 310.0));
        assert!(
            ((z1 / z0) - 1.12).abs() < 1e-4,
            "expected 1.12x zoom step per mouse notch, got {:.6}",
            z1 / z0
        );
        assert!((anchor_after.x - anchor_before.x).hypot(anchor_after.y - anchor_before.y) < 1e-4);
    }

    #[test]
    fn pinch_uses_exponential_browser_rate_keeps_anchor_and_stays_positive_on_large_outward_deltas()
    {
        assert_eq!(pinch_zoom_factor(0.0, TouchPhase::Started), None);
        assert_eq!(pinch_zoom_factor(0.2, TouchPhase::Cancelled), None);

        // Symmetric round-trip (`+0.35` then `-0.35`) returns to exact 1.0x, unlike `1 + delta`.
        let f_in = pinch_zoom_factor(0.35, TouchPhase::Moved).unwrap();
        let f_out = pinch_zoom_factor(-0.35, TouchPhase::Moved).unwrap();
        assert!((f_in * f_out - 1.0).abs() < 1e-12);
        assert!(pinch_zoom_factor(-1.5, TouchPhase::Moved).unwrap() > 0.0);

        let mut wall = Wall::in_memory(RulesOptions {
            viewport: Size::new(1600.0, 1000.0),
            scale_factor: 2.0,
            ..RulesOptions::default()
        });
        let cur_z = wall.camera().zoom();
        wall.pinch(800.0, 500.0, 4.0 / cur_z);
        assert!((wall.camera().zoom() - 4.0).abs() < 1e-6);
        let pt = Point::new(510.0, 290.0);
        let world_before = wall.camera().to_world(pt);
        for d in [0.08, 0.12, 0.05] {
            wall.pinch(pt.x, pt.y, pinch_zoom_factor(d, TouchPhase::Moved).unwrap());
        }
        let world_after = wall.camera().to_world(pt);
        assert!((wall.camera().zoom() - 4.0 * (0.25_f64).exp()).abs() < 1e-6);
        assert!((world_after.x - world_before.x).hypot(world_after.y - world_before.y) < 1e-6);
    }

    #[test]
    fn middle_paste_target_hits_interior_body_and_excludes_resize_perimeter_and_empty_paper() {
        let mut wall = Wall::in_memory(RulesOptions {
            viewport: Size::new(1600.0, 1000.0),
            scale_factor: 1.0,
            ..RulesOptions::default()
        });
        wall.terminal_appeared(TerminalAppeared::new("t1", 80, 24));
        wall.run("wall.focus t1");
        wall.run("wall.fit");
        for i in 1..=60 {
            wall.tick(1.0 / 60.0, f64::from(i) * 16.0);
        }
        wall.pinch(800.0, 500.0, 0.5);
        let described = wall.frame();
        let sb = described.camera.to_screen_box(
            described.terminals[0].body_rect,
            described.viewport.w,
            described.viewport.h,
        );
        let center = Point::new(0.5 * (sb.left + sb.right), 0.5 * (sb.top + sb.bottom));
        assert_eq!(
            middle_paste_target_at(&described, center).as_deref(),
            Some("t1")
        );
        // Right on the outer resize edge (`sb.left + 2.0`) is `HitPart::Edge`, not `Body`.
        assert_eq!(
            middle_paste_target_at(&described, Point::new(sb.left + 2.0, center.y)),
            None
        );
        assert_eq!(
            middle_paste_target_at(&described, Point::new(20.0, 20.0)),
            None
        );
    }

    #[test]
    fn apply_conn_action_dispatches_retry_and_dismiss_cleanly() {
        use wall_core::conn::{PanelConnState, PanelExitInfo, ReconnectReason};
        use wall_core::model::WallEffect;

        let mut wall = Wall::in_memory(RulesOptions::default());
        wall.terminal_appeared(
            TerminalAppeared::new("peer-a/rs-wall/t1", 80, 24).with_conn_state(
                PanelConnState::Reconnecting {
                    reason: ReconnectReason::HostOffline,
                    host: Some("peer-a".into()),
                },
            ),
        );
        wall.terminal_appeared(
            TerminalAppeared::new("peer-a/agents/agent-done", 80, 24).with_conn_state(
                PanelConnState::Ended {
                    exit: Some(PanelExitInfo {
                        code: Some(0),
                        signal: None,
                    }),
                    ended_at_ms: Some(1_796_662_800_000),
                    ended_at_approx: false,
                    dismissible: true,
                },
            ),
        );
        wall.drain_effects();

        // Clicking `Retry` on a Reconnecting panel emits `RetryTerminal` without unmounting.
        let r_retry = apply_conn_action(&mut wall, "peer-a/rs-wall/t1", ConnActionKind::Retry);
        assert!(!r_retry.is_err(), "{}", r_retry.text);
        let eff_retry = wall.drain_effects();
        assert!(eff_retry.contains(&WallEffect::RetryTerminal {
            id: "peer-a/rs-wall/t1".into(),
        }));
        assert!(wall.model().terminal("peer-a/rs-wall/t1").is_some());

        // Clicking `Dismiss` on a dismissible `[exited]` card emits `DismissTerminal` (never
        // `KillTerminal`) and cleanly unmounts the card.
        let r_dismiss = apply_conn_action(
            &mut wall,
            "peer-a/agents/agent-done",
            ConnActionKind::Dismiss,
        );
        assert!(!r_dismiss.is_err(), "{}", r_dismiss.text);
        let eff_dismiss = wall.drain_effects();
        assert!(eff_dismiss.contains(&WallEffect::DismissTerminal {
            id: "peer-a/agents/agent-done".into(),
        }));
        assert!(!eff_dismiss
            .iter()
            .any(|e| matches!(e, WallEffect::KillTerminal { .. })));
        assert!(wall.model().terminal("peer-a/agents/agent-done").is_none());
    }

    #[test]
    fn hit_conn_action_at_respects_frontmost_terminal_occlusion() {
        use glam::Vec2;
        use wall_core::conn::{PanelConnState, ReconnectReason};
        use wall_render::metrics::WorldRect;

        let mut wall = Wall::in_memory(RulesOptions::default());
        wall.set_viewport(1200.0, 800.0, 1.0);
        wall.terminal_appeared(
            TerminalAppeared::new("peer-a/rs-wall/t1", 80, 24).with_conn_state(
                PanelConnState::Reconnecting {
                    reason: ReconnectReason::HostOffline,
                    host: Some("peer-a".into()),
                },
            ),
        );
        let _ = wall.run("wall.fit");
        for step in 1..=30 {
            let _ = wall.tick(1.0 / 30.0, f64::from(step) * 33.3);
        }
        let body = wall.model().terminal_rect("peer-a/rs-wall/t1").unwrap();
        let center_world = Point::new(
            0.5 * (body.min_x + body.max_x),
            0.5 * (body.min_y + body.max_y),
        );
        let center_screen = wall.camera().to_screen(center_world);
        let hits = vec![ConnActionHit {
            terminal_id: "peer-a/rs-wall/t1".into(),
            kind: ConnActionKind::Retry,
            z: 1.0,
            world_rect: WorldRect::new(
                Vec2::new(center_world.x as f32 - 5.0, center_world.y as f32 - 2.0),
                Vec2::new(center_world.x as f32 + 5.0, center_world.y as f32 + 2.0),
            ),
            screen_rect: [
                center_screen.x - 40.0,
                center_screen.y - 12.0,
                center_screen.x + 40.0,
                center_screen.y + 12.0,
            ],
        }];

        // Unoccluded non-Live card hits its Retry button cleanly.
        assert_eq!(
            hit_conn_action_at(Some(&wall), &hits, center_screen.x, center_screen.y),
            Some(("peer-a/rs-wall/t1", ConnActionKind::Retry))
        );

        // Place a higher-Z Live panel directly on top of the exact same position: must NOT
        // click through to the occluded Retry button underneath!
        wall.terminal_appeared(TerminalAppeared::new("t-live-top", 80, 24));
        let pos = wall.model().terminal("peer-a/rs-wall/t1").unwrap().position;
        assert!(wall
            .run(format!("terminal.move t-live-top {} {}", pos.x, pos.y))
            .text
            .starts_with("OK"));
        assert!(wall.run("terminal.focus t-live-top").text.starts_with("OK"));
        assert_eq!(
            hit_conn_action_at(Some(&wall), &hits, center_screen.x, center_screen.y),
            None,
            "higher-Z Live panel must block clicks from reaching an occluded Retry button"
        );
    }

    #[test]
    fn clicking_owner_badge_takes_durable_size_and_confirm_buttons_confirm_or_cancel() {
        use wall_core::conn::{OwnerInfo, Role};
        use wall_core::model::WallEffect;

        let mut wall = Wall::in_memory(RulesOptions::default());
        let tid = "peer-a/rs-wall/t1";
        wall.terminal_appeared(
            TerminalAppeared::new(tid, 127, 40)
                .with_role(Role::Attach)
                .with_owner(Some(OwnerInfo {
                    conn: 5,
                    client: "rmuxai-input/handset".into(),
                    transient: true,
                })),
        );
        wall.terminal_resized(tid, 48, 28);
        wall.drain_effects();

        // 1. Clicking the title-bar owner badge (`ConnActionKind::Take`) runs forced take at 127x40.
        let r_take = apply_conn_action(&mut wall, tid, ConnActionKind::Take);
        assert!(!r_take.is_err(), "{}", r_take.text);
        let effs = wall.drain_effects();
        assert!(
            effs.iter().any(|e| matches!(
                e,
                WallEffect::TakeTerminal {
                    id,
                    cols: 127,
                    rows: 40,
                    if_vacant: false,
                    transient: false,
                } if id == tid
            )),
            "clicking owner badge must emit TakeTerminal(127x40, if_vacant=false): {effs:?}"
        );

        // 2. Attempting to resize opens 2-step confirm; Cancel dismisses without effects.
        let _ = wall.run(format!("terminal.resize {tid} 140 42"));
        wall.drain_effects();
        assert!(wall.frame().resize_confirm.is_some());
        let r_cancel = apply_conn_action(&mut wall, tid, ConnActionKind::CancelTakeResize);
        assert!(!r_cancel.is_err(), "{}", r_cancel.text);
        assert!(wall.frame().resize_confirm.is_none());
        assert!(
            !wall
                .drain_effects()
                .iter()
                .any(|e| matches!(e, WallEffect::TakeTerminal { .. })),
            "CancelTakeResize must emit no TakeTerminal"
        );

        // 3. Re-opening and clicking ConfirmTakeResize emits forced TakeTerminal at 140x42.
        let _ = wall.run(format!("terminal.resize {tid} 140 42"));
        wall.drain_effects();
        let r_confirm = apply_conn_action(&mut wall, tid, ConnActionKind::ConfirmTakeResize);
        assert!(!r_confirm.is_err(), "{}", r_confirm.text);
        assert!(wall.frame().resize_confirm.is_none());
        let effs2 = wall.drain_effects();
        assert!(
            effs2.iter().any(|e| matches!(
                e,
                WallEffect::TakeTerminal {
                    id,
                    cols: 140,
                    rows: 42,
                    if_vacant: false,
                    transient: false,
                } if id == tid
            )),
            "ConfirmTakeResize must emit TakeTerminal(140x42, if_vacant=false): {effs2:?}"
        );
    }

    #[test]
    fn hit_conn_action_at_blocks_group_header_occlusion_and_consumes_confirm_backdrop() {
        use glam::Vec2;
        use wall_core::conn::{OwnerInfo, Role};
        use wall_render::metrics::WorldRect;

        let mut wall = Wall::in_memory(RulesOptions::default());
        wall.set_viewport(1200.0, 800.0, 1.0);
        let tid = "peer-a/rs-wall/t1";
        wall.terminal_appeared(
            TerminalAppeared::new(tid, 127, 40)
                .with_role(Role::Attach)
                .with_owner(Some(OwnerInfo {
                    conn: 5,
                    client: "g3d".into(),
                    transient: true,
                })),
        );
        wall.terminal_resized(tid, 48, 28);
        let _ = wall.run(format!("terminal.resize {tid} 140 42"));
        wall.drain_effects();
        assert!(wall.frame().resize_confirm.is_some());

        let body = wall.model().terminal_rect(tid).unwrap();
        let center_w = Point::new(
            0.5 * (body.min_x + body.max_x),
            0.5 * (body.min_y + body.max_y),
        );
        let center_s = wall.camera().to_screen(center_w);
        let btn_s = Point::new(center_s.x - 15.0, center_s.y + 10.0);
        let text_s = Point::new(center_s.x, center_s.y - 12.0);
        let hits = vec![
            ConnActionHit {
                terminal_id: tid.into(),
                kind: ConnActionKind::ConfirmTakeResizeBackdrop,
                z: 1.08,
                world_rect: WorldRect::new(
                    Vec2::new(center_w.x as f32 - 8.0, center_w.y as f32 - 4.0),
                    Vec2::new(center_w.x as f32 + 8.0, center_w.y as f32 + 4.0),
                ),
                screen_rect: [
                    center_s.x - 90.0,
                    center_s.y - 36.0,
                    center_s.x + 90.0,
                    center_s.y + 36.0,
                ],
            },
            ConnActionHit {
                terminal_id: tid.into(),
                kind: ConnActionKind::ConfirmTakeResize,
                z: 1.095,
                world_rect: WorldRect::new(
                    Vec2::new(center_w.x as f32 - 6.0, center_w.y as f32 - 3.0),
                    Vec2::new(center_w.x as f32, center_w.y as f32 - 1.0),
                ),
                screen_rect: [
                    btn_s.x - 30.0,
                    btn_s.y - 10.0,
                    btn_s.x + 30.0,
                    btn_s.y + 10.0,
                ],
            },
        ];

        // Clicking button area resolves ConfirmTakeResize; clicking card text/padding resolves
        // ConfirmTakeResizeBackdrop (absorbing the click without passing through to the terminal).
        assert_eq!(
            hit_conn_action_at(Some(&wall), &hits, btn_s.x, btn_s.y),
            Some((tid, ConnActionKind::ConfirmTakeResize))
        );
        assert_eq!(
            hit_conn_action_at(Some(&wall), &hits, text_s.x, text_s.y),
            Some((tid, ConnActionKind::ConfirmTakeResizeBackdrop))
        );
        assert!(!ConnActionKind::ConfirmTakeResizeBackdrop.is_interactive_button());

        // Raise a tiled group above `tid` and place `tid` directly beneath the group's header bar:
        // GroupHeader occlusion MUST block BOTH the button and the backdrop!
        wall.terminal_appeared(TerminalAppeared::new("g-a", 80, 24));
        wall.terminal_appeared(TerminalAppeared::new("g-b", 80, 24));
        assert!(wall.run("wall.group g-a g-b").text.starts_with("OK"));
        let _ = wall.run("wall.fit");
        for step in 1..=30 {
            let _ = wall.tick(1.0 / 30.0, f64::from(step) * 33.3);
        }
        assert!(wall.run("terminal.focus g-a").text.starts_with("OK"));
        let gid = wall.model().store().group_of("g-a").unwrap().to_owned();
        let header = wall
            .frame()
            .groups
            .into_iter()
            .find(|g| g.id == gid)
            .unwrap()
            .header_rect;
        let hc = Point::new(
            0.5 * (header.min_x + header.max_x),
            0.5 * (header.min_y + header.max_y),
        );
        let pos = wall.model().terminal(tid).unwrap().position;
        let b2 = wall.model().terminal_rect(tid).unwrap();
        let dx = hc.x - 0.5 * (b2.min_x + b2.max_x);
        let dy = hc.y - 0.5 * (b2.min_y + b2.max_y);
        assert!(wall
            .run(format!("terminal.move {tid} {} {}", pos.x + dx, pos.y + dy))
            .text
            .starts_with("OK"));
        assert!(wall.run("terminal.focus g-a").text.starts_with("OK"));
        assert!(matches!(
            wall.hit(hc),
            Some(wall_core::pointer::CanvasHit::GroupHeader { .. })
        ));
        let hs = wall.camera().to_screen(hc);
        let occluded_hits = vec![
            ConnActionHit {
                terminal_id: tid.into(),
                kind: ConnActionKind::Take,
                z: 1.0,
                world_rect: WorldRect::new(
                    Vec2::new(hc.x as f32 - 5.0, hc.y as f32 - 2.0),
                    Vec2::new(hc.x as f32 + 5.0, hc.y as f32 + 2.0),
                ),
                screen_rect: [hs.x - 40.0, hs.y - 12.0, hs.x + 40.0, hs.y + 12.0],
            },
            ConnActionHit {
                terminal_id: tid.into(),
                kind: ConnActionKind::ConfirmTakeResize,
                z: 1.095,
                world_rect: WorldRect::new(
                    Vec2::new(hc.x as f32 - 5.0, hc.y as f32 - 2.0),
                    Vec2::new(hc.x as f32 + 5.0, hc.y as f32 + 2.0),
                ),
                screen_rect: [hs.x - 40.0, hs.y - 12.0, hs.x + 40.0, hs.y + 12.0],
            },
        ];
        assert_eq!(hit_conn_action_at(Some(&wall), &[], hs.x, hs.y), None);
        assert_eq!(
            hit_conn_action_at(Some(&wall), &occluded_hits, hs.x, hs.y),
            None,
            "higher-Z GroupHeader must block Take badge and ConfirmTakeResize click-through"
        );
    }

    #[test]
    fn hit_conn_action_at_blocks_click_through_higher_z_group_header() {
        use glam::Vec2;
        use wall_core::conn::{PanelConnState, PanelExitInfo};
        use wall_render::metrics::WorldRect;

        let mut wall = Wall::in_memory(RulesOptions::default());
        wall.set_viewport(1200.0, 800.0, 1.0);
        wall.terminal_appeared(
            TerminalAppeared::new("peer-a/agents/agent-done", 80, 24).with_conn_state(
                PanelConnState::Ended {
                    exit: Some(PanelExitInfo {
                        code: Some(0),
                        signal: None,
                    }),
                    ended_at_ms: Some(1_796_662_800_000),
                    ended_at_approx: false,
                    dismissible: true,
                },
            ),
        );
        wall.terminal_appeared(TerminalAppeared::new("g-a", 80, 24));
        wall.terminal_appeared(TerminalAppeared::new("g-b", 80, 24));
        assert!(wall.run("wall.group g-a g-b").text.starts_with("OK"));
        let _ = wall.run("wall.fit");
        for step in 1..=30 {
            let _ = wall.tick(1.0 / 30.0, f64::from(step) * 33.3);
        }

        // Raise the group above the exited card and place the exited card's body directly beneath
        // the group's header bar so `wall.hit(world)` returns `CanvasHit::GroupHeader`.
        assert!(wall.run("terminal.focus g-a").text.starts_with("OK"));
        let group_id = wall.model().store().group_of("g-a").unwrap().to_owned();
        let header = wall
            .frame()
            .groups
            .into_iter()
            .find(|g| g.id == group_id)
            .unwrap()
            .header_rect;
        let header_center = Point::new(
            0.5 * (header.min_x + header.max_x),
            0.5 * (header.min_y + header.max_y),
        );
        let card_body = wall
            .model()
            .terminal_rect("peer-a/agents/agent-done")
            .unwrap();
        let card_pos = wall
            .model()
            .terminal("peer-a/agents/agent-done")
            .unwrap()
            .position;
        let dx = header_center.x - 0.5 * (card_body.min_x + card_body.max_x);
        let dy = header_center.y - 0.5 * (card_body.min_y + card_body.max_y);
        assert!(wall
            .run(format!(
                "terminal.move peer-a/agents/agent-done {} {}",
                card_pos.x + dx,
                card_pos.y + dy
            ))
            .text
            .starts_with("OK"));
        // Re-focus a member of the group so the group stays strictly higher-Z than the card.
        assert!(wall.run("terminal.focus g-a").text.starts_with("OK"));
        let hit_check = wall.hit(header_center);
        assert!(
            matches!(
                hit_check,
                Some(wall_core::pointer::CanvasHit::GroupHeader { .. })
            ),
            "expected GroupHeader at test point, got {hit_check:?}"
        );

        let screen = wall.camera().to_screen(header_center);
        let hits = vec![ConnActionHit {
            terminal_id: "peer-a/agents/agent-done".into(),
            kind: ConnActionKind::Dismiss,
            z: 1.0,
            world_rect: WorldRect::new(
                Vec2::new(header_center.x as f32 - 5.0, header_center.y as f32 - 2.0),
                Vec2::new(header_center.x as f32 + 5.0, header_center.y as f32 + 2.0),
            ),
            screen_rect: [
                screen.x - 40.0,
                screen.y - 12.0,
                screen.x + 40.0,
                screen.y + 12.0,
            ],
        }];

        // Empty `hits` returns None immediately.
        assert_eq!(
            hit_conn_action_at(Some(&wall), &[], screen.x, screen.y),
            None
        );
        // GroupHeader over the Dismiss button must strictly block the click.
        assert_eq!(
            hit_conn_action_at(Some(&wall), &hits, screen.x, screen.y),
            None,
            "higher-Z GroupHeader must block clicks from reaching an occluded Dismiss button"
        );
    }

    #[test]
    fn secondary_press_on_group_bar_replaces_open_menu_despite_stale_field_focus() {
        use wall_core::keymap::FieldFocus;
        use wall_core::menu::MenuTarget;
        use wall_core::wall::NoScreens;

        let mut wall = Wall::in_memory(RulesOptions {
            viewport: Size::new(1600.0, 1000.0),
            scale_factor: 1.0,
            ..RulesOptions::default()
        });
        wall.terminal_appeared(TerminalAppeared::new("t1", 80, 24));
        wall.terminal_appeared(TerminalAppeared::new("t2", 80, 24));
        wall.terminal_appeared(TerminalAppeared::new("t3", 80, 24));
        assert!(wall.run("wall.group t1 t2").text.starts_with("OK"));
        assert!(wall.run("wall.fit").text.starts_with("OK"));
        for i in 1..=60 {
            wall.tick(1.0 / 60.0, f64::from(i) * 16.0);
        }
        let _ = wall.drain_effects();

        let described = wall.frame();
        let t3_body = described
            .terminals
            .iter()
            .find(|t| t.id == "t3")
            .expect("t3")
            .body_rect;
        let t3_screen = wall.camera().to_screen(Point::new(
            0.5 * (t3_body.min_x + t3_body.max_x),
            0.5 * (t3_body.min_y + t3_body.max_y),
        ));
        let g1 = described
            .groups
            .iter()
            .find(|g| g.id == "g-1")
            .expect("g-1");
        let g1_screen = wall.camera().to_screen(Point::new(
            0.5 * (g1.header_rect.min_x + g1.header_rect.max_x),
            0.5 * (g1.header_rect.min_y + g1.header_rect.max_y),
        ));

        // 1. Open t3's menu and simulate `Panels::sync_after_pass` setting `FieldFocus::Input`
        //    while a menu is open.
        let open_t3 = PointerEvent {
            pointer_id: 1,
            x: t3_screen.x,
            y: t3_screen.y,
            button: Some(Button::Right),
            buttons: Buttons::RIGHT,
            mods: Mods::default(),
            time_ms: 1000.0,
        };
        assert!(dispatch_canvas_press(&mut wall, &open_t3, true, &NoScreens));
        assert!(matches!(
            wall.menu().map(|m| &m.target),
            Some(MenuTarget::Terminal { id, .. }) if id == "t3"
        ));
        wall.set_field_focus(FieldFocus::Input);

        // 2. Right-click g-1's group bar while t3's menu is still open: must close t3's menu
        //    and immediately open g-1's group menu rather than dropping the click as `editable`.
        let open_g1 = PointerEvent {
            pointer_id: 1,
            x: g1_screen.x,
            y: g1_screen.y,
            button: Some(Button::Right),
            buttons: Buttons::RIGHT,
            mods: Mods::default(),
            time_ms: 1100.0,
        };
        assert!(dispatch_canvas_press(&mut wall, &open_g1, true, &NoScreens));
        assert_eq!(
            wall.menu().map(|m| &m.target),
            Some(&MenuTarget::Group {
                id: "g-1".to_owned(),
            }),
            "right-clicking a group bar while another menu is open must open the group menu"
        );
    }
}
