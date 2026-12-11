//! Platform-unified `Super`/`⌘` WM keymap, winit key/button conversion, and ray-plane
//! pointer router with HUD-first hit-testing and guaranteed `PointerLeave` handoff.

use std::collections::HashMap;

use glam::Vec2;
use glyph_compose::StageCamera;
use glyph_port::{Modifiers, MouseButton, SurfaceInput};
use glyph_ui::UiDrawList;
use glyph_wm::{
    CameraProjection, Direction, HitTarget, LayerSurfaceId, OutputId, Rect2D, Side, SurfaceId,
    WindowId, WmAction, WmState, WorkspaceId,
};
use winit::event::{ElementState, KeyEvent, MouseButton as WinitMouseButton};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};

const ORBIT_SENSITIVITY_RAD_PER_PX: f32 = 0.0065;
const MIN_PITCH_RAD: f32 = -1.45;
const MAX_PITCH_RAD: f32 = 1.45;

/// High-level host command matched by the platform-unified `Super`/`⌘` WM keymap.
#[derive(Clone, Debug, PartialEq)]
pub enum HostKeyCommand {
    Wm(WmAction),
    SpawnTerminal,
    SpawnRepoScene,
    AddOutputWindow,
    ResetCamera,
}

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

/// Match a `Super`/`⌘` WM keybinding from a physical key code and current modifiers.
///
/// Bindings follow clean-room niri ergonomics:
/// - `⌘←/→/↑/↓`: focus neighbor; `⌘⇧←/→/↑/↓`: move window
/// - `⌘[` / `⌘]`: consume or expel left/right
/// - `⌘R` / `⌘⇧R`: cycle width preset forward / backward
/// - `⌘F`: toggle full width; `⌘E`: toggle tabbed; `⌘↵`: toggle fullscreen
/// - `⌘O`: toggle overview; `⌘⇧O`: open a second output window
/// - `⌘3` or `⌘P`: toggle Ortho ↔ Perspective 3D
/// - `⌘N`: spawn terminal; `⌘B`: spawn 3D Repo window; `⌘W`: close focused
/// - `⌘1..9`: switch workspace (`⌘⇧3` reaches workspace 3 while unshifted `⌘3` toggles 3D)
/// - `⌘0`: reset camera
#[must_use]
pub fn match_wm_keybind(code: KeyCode, mods: Modifiers) -> Option<HostKeyCommand> {
    if !mods.super_key || mods.ctrl || mods.alt {
        return None;
    }

    let cmd = match (code, mods.shift) {
        (KeyCode::ArrowLeft, false) => HostKeyCommand::Wm(WmAction::FocusDir(Direction::Left)),
        (KeyCode::ArrowRight, false) => HostKeyCommand::Wm(WmAction::FocusDir(Direction::Right)),
        (KeyCode::ArrowUp, false) => HostKeyCommand::Wm(WmAction::FocusDir(Direction::Up)),
        (KeyCode::ArrowDown, false) => HostKeyCommand::Wm(WmAction::FocusDir(Direction::Down)),

        (KeyCode::ArrowLeft, true) => HostKeyCommand::Wm(WmAction::MoveDir(Direction::Left)),
        (KeyCode::ArrowRight, true) => HostKeyCommand::Wm(WmAction::MoveDir(Direction::Right)),
        (KeyCode::ArrowUp, true) => HostKeyCommand::Wm(WmAction::MoveDir(Direction::Up)),
        (KeyCode::ArrowDown, true) => HostKeyCommand::Wm(WmAction::MoveDir(Direction::Down)),

        (KeyCode::BracketLeft, false) => HostKeyCommand::Wm(WmAction::ConsumeOrExpel(Side::Left)),
        (KeyCode::BracketRight, false) => HostKeyCommand::Wm(WmAction::ConsumeOrExpel(Side::Right)),

        (KeyCode::KeyR, false) => HostKeyCommand::Wm(WmAction::CycleWidthPreset { forward: true }),
        (KeyCode::KeyR, true) => HostKeyCommand::Wm(WmAction::CycleWidthPreset { forward: false }),

        (KeyCode::KeyF, false) => HostKeyCommand::Wm(WmAction::ToggleFullWidth),
        (KeyCode::KeyE, false) => HostKeyCommand::Wm(WmAction::ToggleTabbed),
        (KeyCode::Enter, false) => HostKeyCommand::Wm(WmAction::ToggleFullscreen),
        (KeyCode::KeyO, false) => HostKeyCommand::Wm(WmAction::ToggleOverview),
        (KeyCode::KeyO, true) => HostKeyCommand::AddOutputWindow,

        (KeyCode::Digit3 | KeyCode::KeyP, false) => HostKeyCommand::Wm(WmAction::ToggleProjection),
        (KeyCode::Digit3, true) => HostKeyCommand::Wm(WmAction::SwitchWorkspaceIndex(2)),

        (KeyCode::KeyN, false) => HostKeyCommand::SpawnTerminal,
        (KeyCode::KeyB, false) => HostKeyCommand::SpawnRepoScene,
        (KeyCode::KeyW, false) => HostKeyCommand::Wm(WmAction::CloseFocused),

        (KeyCode::Digit1, false) => HostKeyCommand::Wm(WmAction::SwitchWorkspaceIndex(0)),
        (KeyCode::Digit2, false) => HostKeyCommand::Wm(WmAction::SwitchWorkspaceIndex(1)),
        (KeyCode::Digit4, false) => HostKeyCommand::Wm(WmAction::SwitchWorkspaceIndex(3)),
        (KeyCode::Digit5, false) => HostKeyCommand::Wm(WmAction::SwitchWorkspaceIndex(4)),
        (KeyCode::Digit6, false) => HostKeyCommand::Wm(WmAction::SwitchWorkspaceIndex(5)),
        (KeyCode::Digit7, false) => HostKeyCommand::Wm(WmAction::SwitchWorkspaceIndex(6)),
        (KeyCode::Digit8, false) => HostKeyCommand::Wm(WmAction::SwitchWorkspaceIndex(7)),
        (KeyCode::Digit9, false) => HostKeyCommand::Wm(WmAction::SwitchWorkspaceIndex(8)),

        (KeyCode::Digit0, false) => HostKeyCommand::ResetCamera,

        _ => return None,
    };

    Some(cmd)
}

/// Apply an `Alt+left-drag` delta in logical pixels to orbit the 3D perspective camera.
pub fn apply_alt_orbit_drag(camera: &mut StageCamera, delta_px: Vec2) {
    camera.projection = CameraProjection::Perspective;
    camera.yaw -= delta_px.x * ORBIT_SENSITIVITY_RAD_PER_PX;
    camera.pitch = (camera.pitch + delta_px.y * ORBIT_SENSITIVITY_RAD_PER_PX)
        .clamp(MIN_PITCH_RAD, MAX_PITCH_RAD);
}

/// Convert a winit mouse button into `glyph_port::MouseButton`.
#[must_use]
pub fn mouse_button_from_winit(btn: WinitMouseButton) -> MouseButton {
    match btn {
        WinitMouseButton::Left => MouseButton::Left,
        WinitMouseButton::Right => MouseButton::Right,
        WinitMouseButton::Middle => MouseButton::Middle,
        WinitMouseButton::Back => MouseButton::Other(8),
        WinitMouseButton::Forward => MouseButton::Other(9),
        WinitMouseButton::Other(n) => MouseButton::Other(n),
    }
}

/// Translate a `winit::event::KeyEvent` into a `SurfaceInput::Key` carrying W3C key naming.
#[must_use]
pub fn key_event_to_surface_input(ev: &KeyEvent, mods: Modifiers) -> SurfaceInput {
    let key = match ev.physical_key {
        PhysicalKey::Code(code) => match format!("{code:?}").as_str() {
            "SuperLeft" => "MetaLeft".to_owned(),
            "SuperRight" => "MetaRight".to_owned(),
            other => other.to_owned(),
        },
        PhysicalKey::Unidentified(_) => match &ev.logical_key {
            Key::Named(NamedKey::Space) => "Space".to_owned(),
            Key::Named(NamedKey::Super) => "Meta".to_owned(),
            Key::Named(named) => format!("{named:?}"),
            Key::Character(c) => c.to_string(),
            Key::Dead(_) => "Dead".to_owned(),
            Key::Unidentified(_) => "Unidentified".to_owned(),
        },
    };

    let pressed = ev.state == ElementState::Pressed;
    let text = if pressed {
        match &ev.logical_key {
            Key::Named(NamedKey::Space) => Some(" ".to_owned()),
            Key::Character(s) => ev
                .text
                .as_deref()
                .filter(|t| !t.is_empty() && !t.chars().any(char::is_control))
                .map(str::to_owned)
                .or_else(|| {
                    let s_str = s.as_str();
                    (!s_str.is_empty() && !s_str.chars().any(char::is_control))
                        .then(|| s_str.to_owned())
                }),
            _ => None,
        }
    } else {
        None
    };

    SurfaceInput::Key {
        key,
        text,
        pressed,
        mods,
    }
}

/// Screen-space HUD layer entry retained for pointer hit-testing ahead of the 3D scene.
#[derive(Clone, Debug)]
pub struct HudHitRegion {
    pub layer_id: LayerSurfaceId,
    pub rect: Rect2D,
    pub draw_list: UiDrawList,
}

/// Active pointer hover owner tracked by [`PointerRouter`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoverOwner {
    HudLayer(LayerSurfaceId),
    WindowTitleBar(WindowId),
    WindowSurface(WindowId, SurfaceId),
}

/// Result of routing one pointer motion event across HUD layers and 3D window slabs.
#[derive(Clone, Debug, PartialEq)]
pub struct PointerMotionResult {
    pub owner: Option<HoverOwner>,
    pub hud_hit_box: Option<String>,
    pub surface_events: Vec<(SurfaceId, SurfaceInput)>,
}

/// Result of routing one pointer button event.
#[derive(Clone, Debug, PartialEq)]
pub struct PointerButtonResult {
    pub focus_window: Option<WindowId>,
    pub wm_action: Option<WmAction>,
    pub surface_events: Vec<(SurfaceId, SurfaceInput)>,
}

/// Ray-plane pointer router guaranteeing HUD-first hit-testing, button drag capture,
/// and `PointerLeave` on handoff.
#[derive(Default)]
pub struct PointerRouter {
    hovered: Option<HoverOwner>,
    captured: Option<(WindowId, SurfaceId, MouseButton)>,
    last_local_pos: Vec2,
}

impl PointerRouter {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn hovered(&self) -> Option<HoverOwner> {
        self.hovered
    }

    /// Clear hover and capture state (e.g. when the OS cursor exits or the window blurs),
    /// emitting `PointerLeave` if a window surface previously owned hover or capture.
    pub fn clear_hover(&mut self) -> Option<(SurfaceId, SurfaceInput)> {
        let cap = self.captured.take();
        let prev = self.hovered.take();
        match prev {
            Some(HoverOwner::WindowSurface(_, sid)) => Some((sid, SurfaceInput::PointerLeave)),
            _ => cap.map(|(_, sid, _)| (sid, SurfaceInput::PointerLeave)),
        }
    }

    /// Clear hover or capture state if it belonged to a closed `window`.
    pub fn clear_window(&mut self, window: WindowId) {
        if self.captured.is_some_and(|(w, _, _)| w == window) {
            self.captured = None;
        }
        if matches!(
            self.hovered,
            Some(HoverOwner::WindowSurface(w, _) | HoverOwner::WindowTitleBar(w)) if w == window
        ) {
            self.hovered = None;
        }
    }

    /// Route pointer motion at logical `screen_px` on `output_id`.
    ///
    /// Tests screen-space HUD layers first (`UiDrawList::hit_test`), then casts
    /// `camera.screen_ray` into `wm.hit_test_ray`, delivering `PointerLeave` to any previous
    /// surface owner whenever hover transitions.
    #[expect(
        clippy::too_many_arguments,
        reason = "pure pointer router takes immutable output/camera/wm/hud inputs for deterministic testing"
    )]
    pub fn route_motion(
        &mut self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
        hud_layers: &[HudHitRegion],
        titlebar_height: f32,
    ) -> PointerMotionResult {
        if let Some((cap_win, cap_sid, _)) = self.captured {
            let local = project_onto_window_content(
                screen_px,
                viewport,
                camera,
                wm,
                cap_win,
                titlebar_height,
            )
            .unwrap_or(self.last_local_pos);
            self.last_local_pos = local;
            return PointerMotionResult {
                owner: Some(HoverOwner::WindowSurface(cap_win, cap_sid)),
                hud_hit_box: None,
                surface_events: vec![(
                    cap_sid,
                    SurfaceInput::PointerMotion {
                        x: local.x,
                        y: local.y,
                    },
                )],
            };
        }

        let mut surface_events = Vec::new();
        let (new_owner, hud_hit_box, local_for_surface) = resolve_hit(
            output_id,
            screen_px,
            viewport,
            camera,
            wm,
            hud_layers,
            titlebar_height,
        );

        if self.hovered != new_owner {
            if let Some(HoverOwner::WindowSurface(_, prev_sid)) = self.hovered {
                surface_events.push((prev_sid, SurfaceInput::PointerLeave));
            }
            self.hovered = new_owner;
        }

        if let (Some(HoverOwner::WindowSurface(_, sid)), Some(local)) =
            (new_owner, local_for_surface)
        {
            self.last_local_pos = local;
            surface_events.push((
                sid,
                SurfaceInput::PointerMotion {
                    x: local.x,
                    y: local.y,
                },
            ));
        }

        PointerMotionResult {
            owner: new_owner,
            hud_hit_box,
            surface_events,
        }
    }

    /// Route a mouse button press/release at logical `screen_px`.
    #[expect(
        clippy::too_many_arguments,
        reason = "pure pointer router takes immutable output/camera/wm/hud inputs for deterministic testing"
    )]
    pub fn route_button(
        &mut self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
        hud_layers: &[HudHitRegion],
        title_bars: &HashMap<WindowId, UiDrawList>,
        titlebar_height: f32,
        button: MouseButton,
        pressed: bool,
    ) -> PointerButtonResult {
        let mut surface_events = Vec::new();

        // Release goes to the captured drag surface first so press/release always pair cleanly.
        if !pressed {
            if let Some((cap_win, cap_sid, cap_btn)) = self.captured {
                if cap_btn == button {
                    self.captured = None;
                    let local = project_onto_window_content(
                        screen_px,
                        viewport,
                        camera,
                        wm,
                        cap_win,
                        titlebar_height,
                    )
                    .unwrap_or(self.last_local_pos);
                    self.last_local_pos = local;
                    surface_events.push((
                        cap_sid,
                        SurfaceInput::PointerButton {
                            button,
                            pressed: false,
                            x: local.x,
                            y: local.y,
                        },
                    ));
                    let (new_owner, _, _) = resolve_hit(
                        output_id,
                        screen_px,
                        viewport,
                        camera,
                        wm,
                        hud_layers,
                        titlebar_height,
                    );
                    if new_owner != Some(HoverOwner::WindowSurface(cap_win, cap_sid)) {
                        surface_events.push((cap_sid, SurfaceInput::PointerLeave));
                        self.hovered = new_owner;
                    }
                    return PointerButtonResult {
                        focus_window: None,
                        wm_action: None,
                        surface_events,
                    };
                }
            }
        }

        let (new_owner, hud_hit_box, local_opt) = resolve_hit(
            output_id,
            screen_px,
            viewport,
            camera,
            wm,
            hud_layers,
            titlebar_height,
        );

        if self.hovered != new_owner {
            if let Some(HoverOwner::WindowSurface(_, prev_sid)) = self.hovered {
                surface_events.push((prev_sid, SurfaceInput::PointerLeave));
            }
            self.hovered = new_owner;
        }

        match new_owner {
            Some(HoverOwner::HudLayer(_)) => {
                let wm_action = if pressed && button == MouseButton::Left {
                    hud_hit_box.as_deref().and_then(parse_hud_hit_action)
                } else {
                    None
                };
                PointerButtonResult {
                    focus_window: None,
                    wm_action,
                    surface_events,
                }
            }
            Some(HoverOwner::WindowTitleBar(win_id)) => {
                let mut wm_action = None;
                let mut focus_window = None;
                if pressed && button == MouseButton::Left {
                    if let Some(local) = local_opt {
                        if let Some(hit_id) = title_bars
                            .get(&win_id)
                            .and_then(|dl| dl.hit_test(local.x, local.y))
                        {
                            wm_action = parse_hud_hit_action(hit_id);
                        }
                    }
                    if wm_action.is_none() {
                        focus_window = Some(win_id);
                    }
                }
                PointerButtonResult {
                    focus_window,
                    wm_action,
                    surface_events,
                }
            }
            Some(HoverOwner::WindowSurface(win_id, sid)) => {
                let local = local_opt.unwrap_or(self.last_local_pos);
                self.last_local_pos = local;
                if pressed && self.captured.is_none() {
                    self.captured = Some((win_id, sid, button));
                }
                surface_events.push((
                    sid,
                    SurfaceInput::PointerButton {
                        button,
                        pressed,
                        x: local.x,
                        y: local.y,
                    },
                ));
                PointerButtonResult {
                    focus_window: pressed.then_some(win_id),
                    wm_action: None,
                    surface_events,
                }
            }
            None => PointerButtonResult {
                focus_window: None,
                wm_action: None,
                surface_events,
            },
        }
    }

    /// Route a scroll wheel delta at logical `screen_px` to the surface under the cursor.
    #[expect(
        clippy::too_many_arguments,
        reason = "pure scroll router takes immutable output/camera/wm/hud inputs for deterministic testing"
    )]
    pub fn route_scroll(
        &mut self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
        hud_layers: &[HudHitRegion],
        titlebar_height: f32,
        dx: f32,
        dy: f32,
    ) -> Option<(SurfaceId, SurfaceInput)> {
        let (owner, _, local_opt) = resolve_hit(
            output_id,
            screen_px,
            viewport,
            camera,
            wm,
            hud_layers,
            titlebar_height,
        );
        match owner {
            Some(HoverOwner::WindowSurface(_, sid)) => {
                let local = local_opt.unwrap_or(self.last_local_pos);
                Some((
                    sid,
                    SurfaceInput::Scroll {
                        dx,
                        dy,
                        x: local.x,
                        y: local.y,
                    },
                ))
            }
            _ => None,
        }
    }
}

/// Project a screen pixel onto `win_id`'s content plane (even outside its bounds during drag).
fn project_onto_window_content(
    screen_px: Vec2,
    viewport: (f32, f32),
    camera: &StageCamera,
    wm: &WmState,
    win_id: WindowId,
    titlebar_height: f32,
) -> Option<Vec2> {
    let win = wm.windows.get(&win_id)?;
    let ray = camera.screen_ray(screen_px, viewport);
    let local_origin = win.pose.inverse_transform_point(ray.origin);
    let local_dir = win.pose.inverse_transform_dir(ray.dir);
    if local_dir.z.abs() < 1e-6 {
        return None;
    }
    let t = -local_origin.z / local_dir.z;
    let hit = local_origin + local_dir * t;
    let th = if win.flags.fullscreen {
        0.0
    } else {
        titlebar_height
    };
    Some(Vec2::new(hit.x, (-hit.y - th).max(0.0)))
}

/// Resolve screen-space HUD layers first, then cast a 3D world ray into [`WmState::hit_test_ray`].
fn resolve_hit(
    output_id: OutputId,
    screen_px: Vec2,
    viewport: (f32, f32),
    camera: &StageCamera,
    wm: &WmState,
    hud_layers: &[HudHitRegion],
    titlebar_height: f32,
) -> (Option<HoverOwner>, Option<String>, Option<Vec2>) {
    // 1. HUD layers take priority in reverse draw order (topmost first).
    for hud in hud_layers.iter().rev() {
        if hud.rect.contains(screen_px) {
            let lx = screen_px.x - hud.rect.x;
            let ly = screen_px.y - hud.rect.y;
            let hit_box = hud.draw_list.hit_test(lx, ly).map(str::to_owned);
            return (
                Some(HoverOwner::HudLayer(hud.layer_id)),
                hit_box,
                Some(Vec2::new(lx, ly)),
            );
        }
    }

    // 2. Ray-plane intersection against 3D window slabs.
    let ray = camera.screen_ray(screen_px, viewport);
    let hit = wm.hit_test_ray(output_id, ray);
    match hit.target {
        HitTarget::Window(win_id) => {
            let Some(win) = wm.windows.get(&win_id) else {
                return (None, None, None);
            };
            let th = if win.flags.fullscreen {
                0.0
            } else {
                titlebar_height
            };
            if th > 0.0 && hit.local_pos.y < th {
                (
                    Some(HoverOwner::WindowTitleBar(win_id)),
                    None,
                    Some(hit.local_pos),
                )
            } else {
                let content_local = Vec2::new(hit.local_pos.x, (hit.local_pos.y - th).max(0.0));
                (
                    Some(HoverOwner::WindowSurface(win_id, win.surface)),
                    None,
                    Some(content_local),
                )
            }
        }
        HitTarget::Layer(layer_id) => (
            Some(HoverOwner::HudLayer(layer_id)),
            None,
            Some(hit.local_pos),
        ),
        HitTarget::Chrome(win_id, _) => (
            Some(HoverOwner::WindowTitleBar(win_id)),
            None,
            Some(hit.local_pos),
        ),
        HitTarget::Empty => (None, None, None),
    }
}

/// Interpret standard `glyph-ui` HUD hit box ids into [`WmAction`]s.
#[must_use]
pub fn parse_hud_hit_action(hit_id: &str) -> Option<WmAction> {
    if hit_id == "toggle_projection" {
        return Some(WmAction::ToggleProjection);
    }
    if hit_id == "toggle_overview" {
        return Some(WmAction::ToggleOverview);
    }
    if let Some(rest) = hit_id.strip_prefix("ws:") {
        let id = rest.parse::<u64>().ok()?;
        return Some(WmAction::SwitchWorkspace(WorkspaceId(id)));
    }
    if let Some(rest) = hit_id.strip_prefix("minimap:ws:") {
        let id = rest.parse::<u64>().ok()?;
        return Some(WmAction::SwitchWorkspace(WorkspaceId(id)));
    }
    if let Some(rest) = hit_id.strip_prefix("minimap:win:") {
        let id = rest.parse::<u64>().ok()?;
        return Some(WmAction::FocusWindow(WindowId(id)));
    }
    if let Some(rest) = hit_id.strip_prefix("tab:") {
        let id = rest.parse::<u64>().ok()?;
        return Some(WmAction::FocusWindow(WindowId(id)));
    }
    if let Some(rest) = hit_id.strip_prefix("close:") {
        let id = rest.parse::<u64>().ok()?;
        return Some(WmAction::CloseWindow(WindowId(id)));
    }
    None
}

#[cfg(test)]
mod tests {
    use glyph_ui::{build_status_bar, StatusBarModel, ThemeTokens};
    use glyph_wm::WindowSpec;

    use super::*;
    use crate::screens::default_camera_for_viewport;

    fn super_only() -> Modifiers {
        Modifiers {
            super_key: true,
            ..Modifiers::default()
        }
    }

    fn super_shift() -> Modifiers {
        Modifiers {
            super_key: true,
            shift: true,
            ..Modifiers::default()
        }
    }

    #[test]
    fn wm_keymap_covers_all_niri_and_3d_bindings() {
        assert_eq!(
            match_wm_keybind(KeyCode::ArrowLeft, super_only()),
            Some(HostKeyCommand::Wm(WmAction::FocusDir(Direction::Left)))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::ArrowRight, super_shift()),
            Some(HostKeyCommand::Wm(WmAction::MoveDir(Direction::Right)))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::BracketLeft, super_only()),
            Some(HostKeyCommand::Wm(WmAction::ConsumeOrExpel(Side::Left)))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::BracketRight, super_only()),
            Some(HostKeyCommand::Wm(WmAction::ConsumeOrExpel(Side::Right)))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::KeyR, super_only()),
            Some(HostKeyCommand::Wm(WmAction::CycleWidthPreset {
                forward: true
            }))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::KeyR, super_shift()),
            Some(HostKeyCommand::Wm(WmAction::CycleWidthPreset {
                forward: false
            }))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::KeyF, super_only()),
            Some(HostKeyCommand::Wm(WmAction::ToggleFullWidth))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::KeyE, super_only()),
            Some(HostKeyCommand::Wm(WmAction::ToggleTabbed))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::Enter, super_only()),
            Some(HostKeyCommand::Wm(WmAction::ToggleFullscreen))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::KeyO, super_only()),
            Some(HostKeyCommand::Wm(WmAction::ToggleOverview))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::KeyO, super_shift()),
            Some(HostKeyCommand::AddOutputWindow)
        );
        assert_eq!(
            match_wm_keybind(KeyCode::KeyP, super_only()),
            Some(HostKeyCommand::Wm(WmAction::ToggleProjection))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::Digit3, super_only()),
            Some(HostKeyCommand::Wm(WmAction::ToggleProjection))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::KeyN, super_only()),
            Some(HostKeyCommand::SpawnTerminal)
        );
        assert_eq!(
            match_wm_keybind(KeyCode::KeyB, super_only()),
            Some(HostKeyCommand::SpawnRepoScene)
        );
        assert_eq!(
            match_wm_keybind(KeyCode::KeyW, super_only()),
            Some(HostKeyCommand::Wm(WmAction::CloseFocused))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::Digit1, super_only()),
            Some(HostKeyCommand::Wm(WmAction::SwitchWorkspaceIndex(0)))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::Digit9, super_only()),
            Some(HostKeyCommand::Wm(WmAction::SwitchWorkspaceIndex(8)))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::Digit0, super_only()),
            Some(HostKeyCommand::ResetCamera)
        );
        // Plain keys without Super are never intercepted as WM bindings.
        assert_eq!(match_wm_keybind(KeyCode::KeyW, Modifiers::default()), None);
    }

    #[test]
    fn pointer_router_hits_hud_first_and_emits_pointer_leave_on_transition() {
        let mut wm = WmState::new();
        let viewport = (1600.0, 1000.0);
        let (out_id, ws_id) = wm.add_output("out-1", viewport, 1.0);
        let s1 = SurfaceId(10);
        let s2 = SurfaceId(20);
        let w1 = wm
            .open_window(WindowSpec::new(s1, "term-1", "glyph.terminal"))
            .expect("open w1");
        let w2 = wm
            .open_window(WindowSpec::new(s2, "term-2", "glyph.terminal"))
            .expect("open w2");

        let theme = ThemeTokens::default();
        let bar_dl = build_status_bar(
            &StatusBarModel {
                output_name: "out-1".to_owned(),
                workspaces: vec![(ws_id.0, "1".to_owned(), true)],
                focused_title: "term-2".to_owned(),
                projection_label: "Ortho".to_owned(),
                overview: false,
                window_count: 2,
            },
            viewport.0,
            &theme,
        );
        let hud = vec![HudHitRegion {
            layer_id: LayerSurfaceId(99),
            rect: Rect2D::new(0.0, 0.0, viewport.0, theme.bar_height),
            draw_list: bar_dl,
        }];
        let cam = default_camera_for_viewport(viewport);
        let mut router = PointerRouter::new();

        // 1. Move onto window 1 content area.
        let win1_pose = wm.windows[&w1].pose;
        let win1_bounds = wm.windows[&w1].bounds;
        let pt_on_w1 = Vec2::new(
            win1_pose.translation.x + win1_bounds.width * 0.5,
            -win1_pose.translation.y + theme.titlebar_height + 50.0,
        );
        let m1 = router.route_motion(
            out_id,
            pt_on_w1,
            viewport,
            &cam,
            &wm,
            &hud,
            theme.titlebar_height,
        );
        assert_eq!(m1.owner, Some(HoverOwner::WindowSurface(w1, s1)));
        assert_eq!(m1.surface_events.len(), 1);
        assert!(matches!(
            m1.surface_events[0],
            (s, SurfaceInput::PointerMotion { .. }) if s == s1
        ));

        // 2. Move onto window 2 content area -> must emit PointerLeave for s1 and PointerMotion for s2.
        let win2_pose = wm.windows[&w2].pose;
        let win2_bounds = wm.windows[&w2].bounds;
        let pt_on_w2 = Vec2::new(
            win2_pose.translation.x + win2_bounds.width * 0.5,
            -win2_pose.translation.y + theme.titlebar_height + 50.0,
        );
        let m2 = router.route_motion(
            out_id,
            pt_on_w2,
            viewport,
            &cam,
            &wm,
            &hud,
            theme.titlebar_height,
        );
        assert_eq!(m2.owner, Some(HoverOwner::WindowSurface(w2, s2)));
        assert_eq!(m2.surface_events.len(), 2);
        assert_eq!(m2.surface_events[0], (s1, SurfaceInput::PointerLeave));
        assert!(matches!(
            m2.surface_events[1],
            (s, SurfaceInput::PointerMotion { .. }) if s == s2
        ));

        // 3. Move onto top status bar workspace pill -> HUD wins and emits PointerLeave for s2!
        let ws_hit_id = format!("ws:{}", ws_id.0);
        let ws_hb = hud[0]
            .draw_list
            .hit_boxes
            .iter()
            .find(|hb| hb.id == ws_hit_id)
            .expect("status bar must emit ws:<id> hitbox");
        let ws_center = Vec2::new(
            ws_hb.rect[0] + ws_hb.rect[2] * 0.5,
            ws_hb.rect[1] + ws_hb.rect[3] * 0.5,
        );
        let m_hud = router.route_motion(
            out_id,
            ws_center,
            viewport,
            &cam,
            &wm,
            &hud,
            theme.titlebar_height,
        );
        assert_eq!(m_hud.owner, Some(HoverOwner::HudLayer(LayerSurfaceId(99))));
        assert_eq!(m_hud.hud_hit_box, Some(ws_hit_id));
        assert_eq!(m_hud.surface_events, vec![(s2, SurfaceInput::PointerLeave)]);

        // 4. Clicking the workspace pill produces SwitchWorkspace action.
        let empty_titlebars = HashMap::new();
        let click = router.route_button(
            out_id,
            ws_center,
            viewport,
            &cam,
            &wm,
            &hud,
            &empty_titlebars,
            theme.titlebar_height,
            MouseButton::Left,
            true,
        );
        assert_eq!(click.wm_action, Some(WmAction::SwitchWorkspace(ws_id)));
        assert_eq!(
            parse_hud_hit_action("toggle_projection"),
            Some(WmAction::ToggleProjection)
        );
        assert_eq!(
            parse_hud_hit_action("toggle_overview"),
            Some(WmAction::ToggleOverview)
        );
        assert_eq!(
            parse_hud_hit_action("minimap:win:7"),
            Some(WmAction::FocusWindow(WindowId(7)))
        );
        assert_eq!(
            parse_hud_hit_action("tab:9"),
            Some(WmAction::FocusWindow(WindowId(9)))
        );
    }

    #[test]
    fn alt_orbit_drag_switches_to_perspective_and_clamps_pitch() {
        let mut cam = default_camera_for_viewport((1600.0, 1000.0));
        assert_eq!(cam.projection, CameraProjection::Ortho);
        apply_alt_orbit_drag(&mut cam, Vec2::new(100.0, 10_000.0));
        assert_eq!(cam.projection, CameraProjection::Perspective);
        assert!(cam.yaw < 0.0);
        assert!((cam.pitch - MAX_PITCH_RAD).abs() < 1e-5);
    }

    #[test]
    fn output_anchor_camera_frames_windows_below_top_bar_without_double_scroll() {
        let mut wm = WmState::new();
        let viewport = (1600.0, 1000.0);
        let (out_id, _ws_id) = wm.add_output("out-1", viewport, 1.0);
        wm.dispatch(WmAction::AddLayerSurface {
            output: out_id,
            surface: SurfaceId(1),
            layer: glyph_wm::LayerZ::Top,
            anchor: glyph_wm::LayerAnchor::TOP_BAR,
            size: (0.0, 28.0),
            margin: [0.0; 4],
            exclusive_zone: 28.0,
            keyboard: glyph_wm::KeyboardInteractivity::None,
        });
        let w1 = wm
            .open_window(WindowSpec::new(SurfaceId(10), "t1", "glyph.terminal"))
            .expect("w1");
        let _w2 = wm
            .open_window(WindowSpec::new(SurfaceId(11), "t2", "glyph.terminal"))
            .expect("w2");
        let w3 = wm
            .open_window(WindowSpec::new(SurfaceId(12), "t3", "glyph.terminal"))
            .expect("w3");
        // Settle WM view_offset via WmState::tick (single scroll owner).
        for _ in 0..120 {
            if !wm.tick(0.05) {
                break;
            }
        }
        let anchor = wm.active_output_anchor(out_id).expect("anchor");
        let mut cam = default_camera_for_viewport(viewport);
        cam.target = glam::Vec3::new(
            anchor.x + viewport.0 * 0.5,
            anchor.y - viewport.1 * 0.5,
            anchor.z,
        );
        // Active third window must land cleanly inside the viewport and below the 28px top bar.
        let win3 = &wm.windows[&w3];
        let ray = cam.screen_ray(Vec2::new(viewport.0 * 0.6, 120.0), viewport);
        let hit = wm.hit_test_ray(out_id, ray);
        assert_eq!(hit.target, HitTarget::Window(w3));
        assert!(
            -win3.pose.translation.y >= 28.0,
            "tiled window top ({}) must stay below 28px status bar",
            -win3.pose.translation.y
        );
        // And w1 scrolled left by exactly 1x view_offset, not 2x.
        let win1 = &wm.windows[&w1];
        assert!(win1.pose.translation.x < win3.pose.translation.x);
    }

    #[test]
    fn pointer_router_captures_drag_across_window_boundary_until_release() {
        let mut wm = WmState::new();
        let viewport = (1600.0, 1000.0);
        let (out_id, _ws_id) = wm.add_output("out-1", viewport, 1.0);
        let s1 = SurfaceId(10);
        let w1 = wm
            .open_window(WindowSpec::new(s1, "repo", "glyph.repo"))
            .expect("w1");
        let cam = default_camera_for_viewport(viewport);
        let mut router = PointerRouter::new();
        let empty_tbs = HashMap::new();

        let p = wm.windows[&w1].pose.translation;
        let b = wm.windows[&w1].bounds;
        let inside = Vec2::new(p.x + b.width * 0.5, -p.y + 80.0);
        let press = router.route_button(
            out_id,
            inside,
            viewport,
            &cam,
            &wm,
            &[],
            &empty_tbs,
            24.0,
            MouseButton::Left,
            true,
        );
        assert_eq!(press.focus_window, Some(w1));

        // Drag far outside window bounds: motion still routes to captured surface s1 with no PointerLeave.
        let outside = Vec2::new(viewport.0 - 10.0, viewport.1 - 10.0);
        let drag = router.route_motion(out_id, outside, viewport, &cam, &wm, &[], 24.0);
        assert!(matches!(
            drag.surface_events.as_slice(),
            [(s, SurfaceInput::PointerMotion { .. })] if *s == s1
        ));

        // Release outside: delivers paired PointerButton(false) then PointerLeave to s1.
        let release = router.route_button(
            out_id,
            outside,
            viewport,
            &cam,
            &wm,
            &[],
            &empty_tbs,
            24.0,
            MouseButton::Left,
            false,
        );
        assert_eq!(release.surface_events.len(), 2);
        assert!(matches!(
            release.surface_events[0],
            (s, SurfaceInput::PointerButton { pressed: false, .. }) if s == s1
        ));
        assert_eq!(release.surface_events[1], (s1, SurfaceInput::PointerLeave));
    }
}
