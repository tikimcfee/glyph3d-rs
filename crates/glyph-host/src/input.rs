//! Platform-unified `Super`/`⌘` (or `Ctrl+Alt`) WM keymap, winit key/button conversion, and ray-plane
//! pointer router with HUD-first hit-testing and guaranteed `PointerLeave` handoff.

use std::borrow::Borrow;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use glam::Vec2;
use glyph_compose::StageCamera;
use glyph_port::{Modifiers, MouseButton, SurfaceInput};
use glyph_ui::UiDrawList;
use glyph_wm::{
    CameraProjection, HitTarget, LayerSurfaceId, OutputId, Rect2D, SurfaceId, WindowId, WmAction,
    WmState, WorkspaceId,
};
use winit::event::{ElementState, KeyEvent, MouseButton as WinitMouseButton, MouseScrollDelta};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};

use crate::live_config::MacosOptionAsAlt;
use crate::StageModKey;

const ORBIT_SENSITIVITY_RAD_PER_PX: f32 = 0.0065;
const MIN_PITCH_RAD: f32 = -1.45;
const MAX_PITCH_RAD: f32 = 1.45;

fn normalize_scroll_scale(scale_factor: f32) -> f32 {
    if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor.max(0.5)
    } else {
        1.0
    }
}

/// Convert a raw winit [`MouseScrollDelta`] into DPI-normalized logical scroll units:
/// `LineDelta` passes through unchanged; physical `PixelDelta` divides by `24.0 * scale_factor`
/// so 2× Retina trackpads scroll at the same logical speed as 1× displays.
#[must_use]
pub fn logical_scroll_delta(delta: MouseScrollDelta, scale_factor: f32) -> (f32, f32) {
    let scale = normalize_scroll_scale(scale_factor);
    match delta {
        MouseScrollDelta::LineDelta(x, y) => (x, y),
        MouseScrollDelta::PixelDelta(p) => {
            let denom = 24.0 * scale;
            (p.x as f32 / denom, p.y as f32 / denom)
        }
    }
}

/// Normalized vertical scroll wheel input preserving exact trackpad logical pixels vs discrete
/// mouse-wheel line notches. Positive values scroll **down** (increasing `ScrollState::offset_px`
/// for top-anchored lists and documents).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum VerticalWheel {
    Pixels(f32),
    Lines(f32),
}

impl VerticalWheel {
    /// Convert a raw winit [`MouseScrollDelta`] into normalized logical scroll input using the
    /// output's `scale_factor`.
    #[must_use]
    pub fn from_winit(delta: MouseScrollDelta, scale_factor: f32) -> Self {
        let scale = normalize_scroll_scale(scale_factor);
        match delta {
            MouseScrollDelta::PixelDelta(p) => Self::Pixels(-(p.y as f32) / scale),
            MouseScrollDelta::LineDelta(_, y) => Self::Lines(-y),
        }
    }

    /// Apply this scroll event directly to a top-anchored [`glyph_ui::ScrollState`].
    pub fn apply(self, scroll: &mut glyph_ui::ScrollState, now: std::time::Instant) -> bool {
        match self {
            Self::Pixels(px) => scroll.on_pixel_delta(px),
            Self::Lines(lines) => scroll.on_line_delta(lines, now),
        }
    }
}

/// High-level host command matched by the WM keymap or chosen in the command palette.
#[derive(Clone, Debug, PartialEq)]
pub enum HostKeyCommand {
    Wm(WmAction),
    SpawnTerminal,
    /// Open a new terminal split vertically (side-by-side right of focused, fitting both in view).
    SplitTerminalVertical,
    /// Open a new terminal split horizontally (stacked below focused in the same column).
    SplitTerminalHorizontal,
    SpawnRepoScene,
    /// Open a 3D Repo window at an explicit directory path (e.g. from Command Palette `repo <path>`).
    SpawnRepoAt(PathBuf),
    /// Two-step permanent kill (`Mod+X` twice within 3 s): arm on first press, permanently kill on second.
    KillFocused,
    /// Copy the focused terminal's selection (clearing it) or active UI text input to clipboard.
    Copy,
    /// Paste clipboard text into the focused terminal or active UI text input.
    Paste,
    /// Open the rename prompt for the focused terminal's shared label.
    RenameTerminal,
    AddOutputWindow,
    ResetCamera,
    /// Open or close the live command palette.
    TogglePalette,
    /// Save the current WM layout and session bindings to disk.
    SaveState,
    /// Launch an app into the nested Wayland compositor (or natively on macOS).
    LaunchApp(Vec<String>),
    /// Launch a `Terminal=true` application inside a live Stage terminal window.
    LaunchTerminalApp {
        title: String,
        argv: Vec<String>,
    },
    /// Force-refresh the write-through application launcher cache.
    RefreshAppCache,
    /// Terminate a tracked child process launched by this host (by exact PID).
    KillApp(u32),
    /// Two-step stop of a whole terminal group, by its dock key (`ns`, `ns@host`).
    StopGroup(String),
    /// Open the native Fleet Spawn Modal (optionally preselecting `mode` and `host`).
    OpenSpawnModal {
        mode: Option<glyph_ui::SpawnMode>,
        host: Option<String>,
    },
    /// Spawn a new shell inside a local or remote `ns@host` group key.
    SpawnInGroup(String),
    /// Connect a remote desktop, media, data, or 3D scene stream (`desk://`, `media://`, `data://`, `scene://`).
    ConnectRemoteStream(String),
    /// Toggle mute on active remote desktop audio streams (`stage.desk.rt/v1`).
    ToggleRemoteAudioMute,
    /// Toggle the native `glyph-ui` performance & telemetry HUD (`Mod+F1`).
    TogglePerfHud,
    /// Open or close the native floating Stage Settings window (`Mod+,`).
    ToggleSettings,
    /// Open or close the native floating Stage User Guide window.
    ToggleGuide,
    /// Collapse or expand the Stage dock sidebar (`Mod+B` or `Mod+\`).
    ToggleDock,
    /// Show or hide the Stage minimap overlay (`Mod+M`).
    ToggleMinimap,
    /// Toggle horizontal navigation mode between Camera Pan (default) and Row Slide.
    ToggleNavigationMode,
    /// Increase content font size of the focused zoomable pane (`Mod+=` / `Shift+Mod+=` / `Mod+NumpadAdd`).
    ContentZoomIn,
    /// Decrease content font size of the focused zoomable pane (`Mod+-` / `Shift+Mod+-` / `Mod+NumpadSubtract`).
    ContentZoomOut,
    /// Reset content font size of the focused zoomable pane to the configured default (`Mod+0` / `Mod+Numpad0`).
    ContentZoomReset,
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum ModKey {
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

fn flag(m: &mut Modifiers, key: ModKey) -> &mut bool {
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

/// Translate a `winit::event::KeyEvent` into a `SurfaceInput::Key` with W3C naming.
#[must_use]
pub fn key_event_to_surface_input(ev: &KeyEvent, mods: Modifiers) -> SurfaceInput {
    key_parts_to_surface_input(
        ev.physical_key,
        &ev.logical_key,
        ev.text.as_deref(),
        ev.state,
        ev.repeat,
        mods,
    )
}

/// Screen-space HUD layer entry retained for pointer hit-testing ahead of the 3D scene.
#[derive(Clone, Debug)]
pub struct HudHitRegion {
    pub layer_id: LayerSurfaceId,
    pub rect: Rect2D,
    pub draw_list: Arc<UiDrawList>,
}

/// Active unclipped popup overlay region on a window's content plane (may extend past the window
/// slab bounds, e.g. dropdown or context menus overhanging an adjacent column or background).
#[derive(Clone, Copy, Debug)]
pub struct PopupHitRegion {
    pub window: WindowId,
    pub surface: SurfaceId,
    /// Popup bounds in parent window's content-local coordinates (Y-down, origin below titlebar).
    pub content_rect: Rect2D,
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
    /// Precomputed 3D window ray-hit `(window_id, slab_local_pos)` from the motion hit-test so
    /// callers (e.g. `DragController::hover_cursor_with_ray_hit`) never cast the same ray twice.
    pub window_ray_hit: Option<(WindowId, Vec2)>,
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

    /// Routes pointer motion, hit-testing unclipped `popups` ahead of window slabs so
    /// popup menus overhanging a parent window remain hoverable.
    #[expect(
        clippy::too_many_arguments,
        reason = "pure pointer router takes immutable output/camera/wm/hud/popup inputs for deterministic testing"
    )]
    pub fn route_motion_with_popups(
        &mut self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
        hud_layers: &[HudHitRegion],
        popups: &[PopupHitRegion],
        titlebar_height: f32,
        mods: Modifiers,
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
                        mods,
                    },
                )],
                window_ray_hit: None,
            };
        }

        let mut surface_events = Vec::new();
        let ResolvedHit {
            owner: new_owner,
            hud_hit_id: hud_hit_box,
            local_pt: local_for_surface,
            window_ray_hit,
        } = resolve_hit_detailed(
            output_id,
            screen_px,
            viewport,
            camera,
            wm,
            hud_layers,
            popups,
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
                    mods,
                },
            ));
        }

        PointerMotionResult {
            owner: new_owner,
            hud_hit_box,
            surface_events,
            window_ray_hit,
        }
    }

    /// Routes a button press or release, hit-testing unclipped `popups` ahead of window slabs.
    #[expect(
        clippy::too_many_arguments,
        reason = "pure pointer router takes immutable output/camera/wm/hud/popup inputs for deterministic testing"
    )]
    pub fn route_button_with_popups<D: Borrow<UiDrawList>>(
        &mut self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
        hud_layers: &[HudHitRegion],
        popups: &[PopupHitRegion],
        title_bars: &HashMap<WindowId, D>,
        titlebar_height: f32,
        button: MouseButton,
        pressed: bool,
        mods: Modifiers,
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
                            mods,
                        },
                    ));
                    let (new_owner, _, _) = resolve_hit(
                        output_id,
                        screen_px,
                        viewport,
                        camera,
                        wm,
                        hud_layers,
                        popups,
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
            popups,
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
                            .and_then(|dl| dl.borrow().hit_test(local.x, local.y))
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
                        mods,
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

    /// Route a scroll wheel delta at logical `screen_px` to the surface under the cursor,
    /// hit-testing unclipped `popups` ahead of window slabs.
    #[expect(
        clippy::too_many_arguments,
        reason = "pure scroll router takes immutable output/camera/wm/hud/popup inputs for deterministic testing"
    )]
    pub fn route_scroll_with_popups(
        &mut self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
        camera: &StageCamera,
        wm: &WmState,
        hud_layers: &[HudHitRegion],
        popups: &[PopupHitRegion],
        titlebar_height: f32,
        dx: f32,
        dy: f32,
        mods: Modifiers,
    ) -> Option<(SurfaceId, SurfaceInput)> {
        let (owner, _, local_opt) = resolve_hit(
            output_id,
            screen_px,
            viewport,
            camera,
            wm,
            hud_layers,
            popups,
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
                        mods,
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
    if t < 0.0 {
        return None;
    }
    let hit = local_origin + local_dir * t;
    let th = if win.flags.fullscreen {
        0.0
    } else {
        titlebar_height
    };
    Some(Vec2::new(hit.x, -hit.y - th))
}

/// Hit-test active unclipped popup overlays at `screen_px` (topmost first). Used by `StageApp`
/// ahead of `DragController` so clicks/hovers on popups overhanging another window's titlebar or
/// resize border always go to the popup instead of starting a drag.
#[must_use]
pub fn hit_popup_region(
    screen_px: Vec2,
    viewport: (f32, f32),
    camera: &StageCamera,
    wm: &WmState,
    popups: &[PopupHitRegion],
    titlebar_height: f32,
) -> Option<(WindowId, SurfaceId, Vec2)> {
    let ray = camera.screen_ray(screen_px, viewport);
    for popup in popups.iter().rev() {
        let Some(win) = wm.windows.get(&popup.window) else {
            continue;
        };
        if !win.visible {
            continue;
        }
        let local_origin = win.pose.inverse_transform_point(ray.origin);
        let local_dir = win.pose.inverse_transform_dir(ray.dir);
        if local_dir.z.abs() < 1e-6 {
            continue;
        }
        let t = -local_origin.z / local_dir.z;
        if t < 0.0 {
            continue;
        }
        let hit = local_origin + local_dir * t;
        let th = if win.flags.fullscreen {
            0.0
        } else {
            titlebar_height
        };
        let content_local = Vec2::new(hit.x, -hit.y - th);
        if popup.content_rect.contains(content_local) {
            return Some((popup.window, popup.surface, content_local));
        }
    }
    None
}

struct ResolvedHit {
    owner: Option<HoverOwner>,
    hud_hit_id: Option<String>,
    local_pt: Option<Vec2>,
    window_ray_hit: Option<(WindowId, Vec2)>,
}

/// Resolve screen-space HUD layers first, then unclipped popup overlays (topmost first),
/// then cast a 3D world ray into [`WmState::hit_test_ray`].
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper mirrors router arguments without extra wrapper allocation"
)]
fn resolve_hit_detailed(
    output_id: OutputId,
    screen_px: Vec2,
    viewport: (f32, f32),
    camera: &StageCamera,
    wm: &WmState,
    hud_layers: &[HudHitRegion],
    popups: &[PopupHitRegion],
    titlebar_height: f32,
) -> ResolvedHit {
    // 1. HUD layers take priority in reverse draw order (topmost first).
    for hud in hud_layers.iter().rev() {
        if hud.rect.contains(screen_px) {
            let lx = screen_px.x - hud.rect.x;
            let ly = screen_px.y - hud.rect.y;
            let hit_box = hud.draw_list.hit_test(lx, ly).map(str::to_owned);
            return ResolvedHit {
                owner: Some(HoverOwner::HudLayer(hud.layer_id)),
                hud_hit_id: hit_box,
                local_pt: Some(Vec2::new(lx, ly)),
                window_ray_hit: None,
            };
        }
    }

    // 2. Unclipped popup overlays take priority over window slabs (topmost first) so overhanging
    // dropdowns and context menus stay hoverable and clickable outside their parent slab.
    if !popups.is_empty() {
        if let Some((win_id, surface, content_local)) =
            hit_popup_region(screen_px, viewport, camera, wm, popups, titlebar_height)
        {
            return ResolvedHit {
                owner: Some(HoverOwner::WindowSurface(win_id, surface)),
                hud_hit_id: None,
                local_pt: Some(content_local),
                window_ray_hit: None,
            };
        }
    }

    // 3. Ray-plane intersection against 3D window slabs.
    let ray = camera.screen_ray(screen_px, viewport);
    let hit = wm.hit_test_ray(output_id, ray);
    match hit.target {
        HitTarget::Window(win_id) => {
            let Some(win) = wm.windows.get(&win_id) else {
                return ResolvedHit {
                    owner: None,
                    hud_hit_id: None,
                    local_pt: None,
                    window_ray_hit: None,
                };
            };
            let th = if win.flags.fullscreen {
                0.0
            } else {
                titlebar_height
            };
            let ray_hit = Some((win_id, hit.local_pos));
            if th > 0.0 && hit.local_pos.y < th {
                ResolvedHit {
                    owner: Some(HoverOwner::WindowTitleBar(win_id)),
                    hud_hit_id: None,
                    local_pt: Some(hit.local_pos),
                    window_ray_hit: ray_hit,
                }
            } else {
                let content_local = Vec2::new(hit.local_pos.x, (hit.local_pos.y - th).max(0.0));
                ResolvedHit {
                    owner: Some(HoverOwner::WindowSurface(win_id, win.surface)),
                    hud_hit_id: None,
                    local_pt: Some(content_local),
                    window_ray_hit: ray_hit,
                }
            }
        }
        HitTarget::Layer(layer_id) => ResolvedHit {
            owner: Some(HoverOwner::HudLayer(layer_id)),
            hud_hit_id: None,
            local_pt: Some(hit.local_pos),
            window_ray_hit: None,
        },
        HitTarget::Chrome(win_id, _) => ResolvedHit {
            owner: Some(HoverOwner::WindowTitleBar(win_id)),
            hud_hit_id: None,
            local_pt: Some(hit.local_pos),
            window_ray_hit: Some((win_id, hit.local_pos)),
        },
        HitTarget::Empty => ResolvedHit {
            owner: None,
            hud_hit_id: None,
            local_pt: None,
            window_ray_hit: None,
        },
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "pure hit-test helper matching router arguments without extra wrapper allocation"
)]
pub(crate) fn resolve_hit(
    output_id: OutputId,
    screen_px: Vec2,
    viewport: (f32, f32),
    camera: &StageCamera,
    wm: &WmState,
    hud_layers: &[HudHitRegion],
    popups: &[PopupHitRegion],
    titlebar_height: f32,
) -> (Option<HoverOwner>, Option<String>, Option<Vec2>) {
    let hit = resolve_hit_detailed(
        output_id,
        screen_px,
        viewport,
        camera,
        wm,
        hud_layers,
        popups,
        titlebar_height,
    );
    (hit.owner, hit.hud_hit_id, hit.local_pt)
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
    if let Some(rest) = hit_id
        .strip_prefix("minimap:ws:")
        .or_else(|| hit_id.strip_prefix("minimap:track:"))
        .or_else(|| hit_id.strip_prefix("minimap:label:"))
    {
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
    use glyph_ui::{build_minimap, MinimapModel, MinimapWorkspace, ThemeTokens};
    use glyph_wm::{Direction, Side, WindowSpec};

    use super::*;

    impl PointerRouter {
        #[expect(
            clippy::too_many_arguments,
            reason = "the router's inputs, without popups"
        )]
        pub(crate) fn route_motion(
            &mut self,
            output_id: OutputId,
            screen_px: Vec2,
            viewport: (f32, f32),
            camera: &StageCamera,
            wm: &WmState,
            hud_layers: &[HudHitRegion],
            titlebar_height: f32,
        ) -> PointerMotionResult {
            self.route_motion_with_popups(
                output_id,
                screen_px,
                viewport,
                camera,
                wm,
                hud_layers,
                &[],
                titlebar_height,
                Modifiers::default(),
            )
        }

        #[expect(
            clippy::too_many_arguments,
            reason = "the router's inputs, without popups"
        )]
        pub(crate) fn route_button(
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
            self.route_button_with_popups(
                output_id,
                screen_px,
                viewport,
                camera,
                wm,
                hud_layers,
                &[],
                title_bars,
                titlebar_height,
                button,
                pressed,
                Modifiers::default(),
            )
        }
    }

    fn match_wm_keybind(
        code: KeyCode,
        mods: Modifiers,
        wm_mod: StageModKey,
    ) -> Option<HostKeyCommand> {
        crate::keybinds::KeybindRegistry::default_for(wm_mod).lookup_command(code, mods)
    }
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
            match_wm_keybind(KeyCode::ArrowLeft, super_only(), StageModKey::Super),
            Some(HostKeyCommand::Wm(WmAction::FocusDir(Direction::Left)))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::ArrowRight, super_shift(), StageModKey::Super),
            Some(HostKeyCommand::Wm(WmAction::MoveDir(Direction::Right)))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::BracketLeft, super_only(), StageModKey::Super),
            Some(HostKeyCommand::Wm(WmAction::PivotWindow {
                dir: Side::Left
            }))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::BracketRight, super_only(), StageModKey::Super),
            Some(HostKeyCommand::Wm(WmAction::PivotWindow {
                dir: Side::Right
            }))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::Equal, super_only(), StageModKey::Super),
            Some(HostKeyCommand::ContentZoomIn)
        );
        assert_eq!(
            match_wm_keybind(KeyCode::Equal, super_shift(), StageModKey::Super),
            Some(HostKeyCommand::ContentZoomIn)
        );
        assert_eq!(
            match_wm_keybind(KeyCode::NumpadAdd, super_only(), StageModKey::Super),
            Some(HostKeyCommand::ContentZoomIn)
        );
        assert_eq!(
            match_wm_keybind(KeyCode::Minus, super_only(), StageModKey::Super),
            Some(HostKeyCommand::ContentZoomOut)
        );
        assert_eq!(
            match_wm_keybind(KeyCode::Minus, super_shift(), StageModKey::Super),
            Some(HostKeyCommand::ContentZoomOut)
        );
        assert_eq!(
            match_wm_keybind(KeyCode::NumpadSubtract, super_only(), StageModKey::Super),
            Some(HostKeyCommand::ContentZoomOut)
        );
        assert_eq!(
            match_wm_keybind(
                KeyCode::Equal,
                Modifiers {
                    ctrl: true,
                    super_key: true,
                    ..Modifiers::default()
                },
                StageModKey::Super
            ),
            Some(HostKeyCommand::Wm(WmAction::EqualizeSplits))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::KeyR, super_only(), StageModKey::Super),
            Some(HostKeyCommand::Wm(WmAction::CycleWidthPreset {
                forward: true
            }))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::KeyR, super_shift(), StageModKey::Super),
            Some(HostKeyCommand::Wm(WmAction::CycleWidthPreset {
                forward: false
            }))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::KeyF, super_only(), StageModKey::Super),
            Some(HostKeyCommand::Wm(WmAction::ToggleFullWidth))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::KeyF, super_shift(), StageModKey::Super),
            Some(HostKeyCommand::Wm(WmAction::ToggleFloating))
        );
        // Mod+V is no longer aliased to ToggleFloating so macOS Cmd+V maps cleanly to Paste.
        assert_ne!(
            match_wm_keybind(KeyCode::KeyV, super_only(), StageModKey::Super),
            Some(HostKeyCommand::Wm(WmAction::ToggleFloating))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::KeyE, super_only(), StageModKey::Super),
            Some(HostKeyCommand::Wm(WmAction::ToggleTabbed))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::Enter, super_only(), StageModKey::Super),
            Some(HostKeyCommand::Wm(WmAction::ToggleFullscreen))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::KeyO, super_only(), StageModKey::Super),
            Some(HostKeyCommand::Wm(WmAction::ToggleOverview))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::KeyG, super_only(), StageModKey::Super),
            Some(HostKeyCommand::Wm(WmAction::ToggleFitAllOverview))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::KeyD, super_only(), StageModKey::Super),
            Some(HostKeyCommand::SplitTerminalVertical)
        );
        assert_eq!(
            match_wm_keybind(KeyCode::KeyD, super_shift(), StageModKey::Super),
            Some(HostKeyCommand::SplitTerminalHorizontal)
        );
        assert_eq!(
            match_wm_keybind(KeyCode::KeyO, super_shift(), StageModKey::Super),
            Some(HostKeyCommand::AddOutputWindow)
        );
        assert_eq!(
            match_wm_keybind(KeyCode::KeyP, super_only(), StageModKey::Super),
            Some(HostKeyCommand::Wm(WmAction::ToggleProjection))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::Digit3, super_only(), StageModKey::Super),
            Some(HostKeyCommand::Wm(WmAction::ToggleProjection))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::KeyT, super_only(), StageModKey::Super),
            Some(HostKeyCommand::SpawnTerminal)
        );
        assert_eq!(
            match_wm_keybind(KeyCode::KeyN, super_only(), StageModKey::Super),
            Some(HostKeyCommand::SpawnTerminal)
        );
        assert_eq!(
            match_wm_keybind(KeyCode::KeyB, super_only(), StageModKey::Super),
            Some(HostKeyCommand::ToggleDock)
        );
        assert_eq!(
            match_wm_keybind(KeyCode::KeyB, super_shift(), StageModKey::Super),
            Some(HostKeyCommand::SpawnRepoScene)
        );
        assert_eq!(
            match_wm_keybind(KeyCode::KeyW, super_only(), StageModKey::Super),
            Some(HostKeyCommand::Wm(WmAction::CloseFocused))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::Digit1, super_only(), StageModKey::Super),
            Some(HostKeyCommand::Wm(WmAction::SwitchWorkspaceIndex(0)))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::Digit9, super_only(), StageModKey::Super),
            Some(HostKeyCommand::Wm(WmAction::SwitchWorkspaceIndex(8)))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::Digit0, super_only(), StageModKey::Super),
            Some(HostKeyCommand::ContentZoomReset)
        );
        assert_eq!(
            match_wm_keybind(KeyCode::Numpad0, super_only(), StageModKey::Super),
            Some(HostKeyCommand::ContentZoomReset)
        );
        assert_eq!(
            match_wm_keybind(KeyCode::Digit0, super_shift(), StageModKey::Super),
            Some(HostKeyCommand::ResetCamera)
        );
        assert_eq!(
            match_wm_keybind(KeyCode::Backslash, super_only(), StageModKey::Super),
            Some(HostKeyCommand::ToggleDock)
        );
        assert_eq!(
            match_wm_keybind(KeyCode::KeyM, super_only(), StageModKey::Super),
            Some(HostKeyCommand::ToggleMinimap)
        );
        assert_eq!(
            match_wm_keybind(KeyCode::Comma, super_only(), StageModKey::Super),
            Some(HostKeyCommand::ToggleSettings)
        );
        // Plain keys without Super are never intercepted as WM bindings.
        assert_eq!(
            match_wm_keybind(KeyCode::KeyW, Modifiers::default(), StageModKey::Super),
            None
        );
    }

    #[test]
    fn wall_muscle_memory_aliases_and_palette_binds() {
        for wm_mod in [StageModKey::Super, StageModKey::CtrlAlt] {
            let m = match wm_mod {
                StageModKey::Super => super_only(),
                StageModKey::CtrlAlt => Modifiers {
                    ctrl: true,
                    alt: true,
                    ..Modifiers::default()
                },
            };
            assert_eq!(
                match_wm_keybind(KeyCode::KeyE, m, wm_mod),
                Some(HostKeyCommand::Wm(WmAction::ToggleTabbed)),
                "KeyE under {wm_mod:?}"
            );
            for code in [KeyCode::KeyT, KeyCode::KeyN] {
                assert_eq!(
                    match_wm_keybind(code, m, wm_mod),
                    Some(HostKeyCommand::SpawnTerminal),
                    "{code:?} under {wm_mod:?}"
                );
            }
            for code in [KeyCode::KeyB, KeyCode::Backslash] {
                assert_eq!(
                    match_wm_keybind(code, m, wm_mod),
                    Some(HostKeyCommand::ToggleDock),
                    "{code:?} under {wm_mod:?}"
                );
            }
            for code in [KeyCode::Digit3, KeyCode::KeyP] {
                assert_eq!(
                    match_wm_keybind(code, m, wm_mod),
                    Some(HostKeyCommand::Wm(WmAction::ToggleProjection))
                );
            }
            for code in [KeyCode::KeyK, KeyCode::Space] {
                assert_eq!(
                    match_wm_keybind(code, m, wm_mod),
                    Some(HostKeyCommand::TogglePalette)
                );
            }
        }
    }

    #[test]
    fn modifier_tracker_handles_fast_super_tap_twin_keys_and_blur_cleanup() {
        let mut tracker = ModifierTracker::new();
        // Fast SuperLeft press arrives BEFORE ModifiersChanged -> Super+T matches immediately!
        tracker.on_key_event(
            PhysicalKey::Code(KeyCode::SuperLeft),
            &Key::Named(NamedKey::Super),
            true,
        );
        let mods = tracker.modifiers();
        assert!(mods.super_key);
        assert_eq!(
            match_wm_keybind(KeyCode::KeyT, mods, StageModKey::Super),
            Some(HostKeyCommand::SpawnTerminal)
        );

        // Twin SuperRight press + SuperLeft release keeps super_key held until both release.
        tracker.on_key_event(
            PhysicalKey::Code(KeyCode::SuperRight),
            &Key::Named(NamedKey::Super),
            true,
        );
        tracker.on_modifiers_changed(ModifiersState::SUPER);
        tracker.on_key_event(
            PhysicalKey::Code(KeyCode::SuperLeft),
            &Key::Named(NamedKey::Super),
            false,
        );
        assert!(tracker.modifiers().super_key);

        // Releasing the last held Super clears super_key even before ModifiersChanged(empty).
        tracker.on_key_event(
            PhysicalKey::Code(KeyCode::SuperRight),
            &Key::Named(NamedKey::Super),
            false,
        );
        assert!(!tracker.modifiers().super_key);

        // Blur (`Focused(false)`) clears both physical codes and winit modifier state cleanly.
        tracker.on_key_event(
            PhysicalKey::Code(KeyCode::ControlLeft),
            &Key::Named(NamedKey::Control),
            true,
        );
        tracker.on_modifiers_changed(ModifiersState::CONTROL | ModifiersState::ALT);
        assert!(tracker.alt_key());
        tracker.clear();
        assert_eq!(tracker.modifiers(), Modifiers::default());
        assert!(!tracker.alt_key());
    }

    #[test]
    fn ctrl_alt_mod_requires_exact_chord() {
        let ctrl_alt = Modifiers {
            ctrl: true,
            alt: true,
            ..Modifiers::default()
        };
        let ctrl_alt_shift = Modifiers {
            shift: true,
            ..ctrl_alt
        };
        assert_eq!(
            match_wm_keybind(KeyCode::ArrowLeft, ctrl_alt, StageModKey::CtrlAlt),
            Some(HostKeyCommand::Wm(WmAction::FocusDir(Direction::Left)))
        );
        assert_eq!(
            match_wm_keybind(KeyCode::ArrowLeft, ctrl_alt_shift, StageModKey::CtrlAlt),
            Some(HostKeyCommand::Wm(WmAction::MoveDir(Direction::Left)))
        );
        // Super alone does nothing under Ctrl+Alt, and Ctrl+Alt does nothing under Super.
        assert_eq!(
            match_wm_keybind(KeyCode::KeyN, super_only(), StageModKey::CtrlAlt),
            None
        );
        assert_eq!(
            match_wm_keybind(KeyCode::KeyN, ctrl_alt, StageModKey::Super),
            None
        );
        // Ctrl alone, Alt alone, or Ctrl+Alt+Super never match Ctrl+Alt.
        for m in [
            Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
            Modifiers {
                alt: true,
                ..Modifiers::default()
            },
            Modifiers {
                super_key: true,
                ..ctrl_alt
            },
        ] {
            assert_eq!(
                match_wm_keybind(KeyCode::KeyN, m, StageModKey::CtrlAlt),
                None
            );
        }
        assert!(wm_chord_held(ctrl_alt, StageModKey::CtrlAlt));
        assert!(!wm_chord_held(ctrl_alt, StageModKey::Super));
    }

    #[test]
    fn key_parts_carry_w3c_logical_key_and_physical_code() {
        use winit::keyboard::SmolStr;

        // Ctrl+[ : winit hands ESC as text; the logical key stays "[" on press and release.
        let ctrl = Modifiers {
            ctrl: true,
            ..Modifiers::default()
        };
        let bracket = Key::Character(SmolStr::new("["));
        let press = key_parts_to_surface_input(
            PhysicalKey::Code(KeyCode::BracketLeft),
            &bracket,
            Some("\u{1b}"),
            ElementState::Pressed,
            true,
            ctrl,
        );
        assert_eq!(
            press,
            SurfaceInput::Key {
                key: "[".to_owned(),
                code: Some("BracketLeft".to_owned()),
                text: Some("[".to_owned()),
                pressed: true,
                repeat: true,
                mods: ctrl,
            }
        );
        let release = key_parts_to_surface_input(
            PhysicalKey::Code(KeyCode::BracketLeft),
            &bracket,
            None,
            ElementState::Released,
            true,
            ctrl,
        );
        assert!(matches!(
            release,
            SurfaceInput::Key { ref key, text: None, pressed: false, repeat: false, .. } if key == "["
        ));

        let enter = key_parts_to_surface_input(
            PhysicalKey::Code(KeyCode::Enter),
            &Key::Named(NamedKey::Enter),
            Some("\r"),
            ElementState::Pressed,
            false,
            Modifiers::default(),
        );
        assert!(matches!(
            enter,
            SurfaceInput::Key { ref key, ref code, text: None, .. }
                if key == "Enter" && code.as_deref() == Some("Enter")
        ));

        let space = key_parts_to_surface_input(
            PhysicalKey::Code(KeyCode::Space),
            &Key::Named(NamedKey::Space),
            Some(" "),
            ElementState::Pressed,
            false,
            Modifiers::default(),
        );
        assert!(matches!(
            space,
            SurfaceInput::Key { ref key, ref text, .. } if key == " " && text.as_deref() == Some(" ")
        ));

        // A modifier key's own press reports itself held; Super is the web's Meta.
        let meta = key_parts_to_surface_input(
            PhysicalKey::Code(KeyCode::SuperLeft),
            &Key::Named(NamedKey::Super),
            None,
            ElementState::Pressed,
            false,
            Modifiers::default(),
        );
        assert!(matches!(
            meta,
            SurfaceInput::Key { ref key, ref code, mods, .. }
                if key == "Meta" && code.as_deref() == Some("MetaLeft") && mods.super_key
        ));
        let ctrl_up = key_parts_to_surface_input(
            PhysicalKey::Code(KeyCode::ControlLeft),
            &Key::Named(NamedKey::Control),
            None,
            ElementState::Released,
            false,
            ctrl,
        );
        assert!(matches!(ctrl_up, SurfaceInput::Key { mods, .. } if !mods.ctrl));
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
        let bar_dl = build_minimap(
            &MinimapModel {
                workspaces: vec![MinimapWorkspace {
                    workspace_id: ws_id.0,
                    name: "1".to_owned(),
                    active: true,
                    view_offset: 0.0,
                    view_width: viewport.0,
                    windows: Vec::new(),
                }],
            },
            (viewport.0, 28.0),
            &theme,
        );
        let bar_height = bar_dl.size.1;
        let hud = vec![HudHitRegion {
            layer_id: LayerSurfaceId(99),
            rect: Rect2D::new(0.0, 0.0, viewport.0, bar_height),
            draw_list: Arc::new(bar_dl),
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

        // 3. Move onto top HUD minimap workspace strip -> HUD wins and emits PointerLeave for s2!
        let ws_hit_id = format!("minimap:ws:{}", ws_id.0);
        let ws_hb = hud[0]
            .draw_list
            .hit_boxes
            .iter()
            .find(|hb| hb.id == ws_hit_id)
            .expect("minimap must emit minimap:ws:<id> hitbox");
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
            parse_hud_hit_action("minimap:ws:5"),
            Some(WmAction::SwitchWorkspace(WorkspaceId(5)))
        );
        assert_eq!(
            parse_hud_hit_action("minimap:track:5"),
            Some(WmAction::SwitchWorkspace(WorkspaceId(5)))
        );
        assert_eq!(
            parse_hud_hit_action("minimap:label:5"),
            Some(WmAction::SwitchWorkspace(WorkspaceId(5)))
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
        wm.dispatch(WmAction::ToggleFullWidth);
        let _w2 = wm
            .open_window(WindowSpec::new(SurfaceId(11), "t2", "glyph.terminal"))
            .expect("w2");
        wm.dispatch(WmAction::ToggleFullWidth);
        let w3 = wm
            .open_window(WindowSpec::new(SurfaceId(12), "t3", "glyph.terminal"))
            .expect("w3");
        wm.dispatch(WmAction::ToggleFullWidth);
        // Settle WM view_offset via WmState::tick (single scroll owner).
        for _ in 0..120 {
            if !wm.tick(0.05) {
                break;
            }
        }
        // Default `CameraPan`: camera pans to `target_view_offset` while windows stay fixed in world X.
        let wa = wm.working_area(out_id);
        let (target, zoom) =
            crate::camera_framing::compute_ortho_camera(&wm, out_id, viewport, wa, false, 0.55);
        let mut cam = default_camera_for_viewport(viewport);
        cam.target = target;
        cam.zoom = zoom;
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
        let win1 = &wm.windows[&w1];
        assert!(win1.pose.translation.x < win3.pose.translation.x);

        // Switching to `RowSlide` slides windows left by `-view_offset` while camera stays at anchor.
        let mut rs_cfg = wm.config();
        rs_cfg.navigation_mode = glyph_wm::NavigationMode::RowSlide;
        wm.apply_config(rs_cfg);
        let (rs_target, rs_zoom) =
            crate::camera_framing::compute_ortho_camera(&wm, out_id, viewport, wa, false, 0.55);
        cam.target = rs_target;
        cam.zoom = rs_zoom;
        let ray_rs = cam.screen_ray(Vec2::new(viewport.0 * 0.6, 120.0), viewport);
        assert_eq!(
            wm.hit_test_ray(out_id, ray_rs).target,
            HitTarget::Window(w3)
        );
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
        let empty_tbs: HashMap<WindowId, UiDrawList> = HashMap::new();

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

        // Drag far outside window bounds (into the outer margin past w1): motion still routes to
        // captured surface s1 with no PointerLeave.
        let outside = Vec2::new(viewport.0 - 2.0, viewport.1 - 2.0);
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

    #[test]
    fn overhanging_popup_hit_region_wins_over_neighbor_window_slab() {
        let mut wm = WmState::new();
        let viewport = (1600.0, 1000.0);
        let (out_id, _ws_id) = wm.add_output("out-1", viewport, 1.0);
        let s1 = SurfaceId(10);
        let s2 = SurfaceId(20);
        let w1 = wm
            .open_window(WindowSpec::new(s1, "win-1", "glyph.wayland"))
            .expect("open w1");
        let _w2 = wm
            .open_window(WindowSpec::new(s2, "win-2", "glyph.wayland"))
            .expect("open w2");
        let cam = default_camera_for_viewport(viewport);
        let mut router = PointerRouter::new();
        let empty_tbs: HashMap<WindowId, UiDrawList> = HashMap::new();
        let w1_pose = wm.windows[&w1].pose;
        let w1_bounds = wm.windows[&w1].bounds;

        // Popup anchored on w1 extending 150px past w1's right edge over w2.
        let popup = PopupHitRegion {
            window: w1,
            surface: s1,
            content_rect: Rect2D::new(w1_bounds.width - 20.0, 40.0, 170.0, 120.0),
        };
        let overhang_screen = Vec2::new(
            w1_pose.translation.x + w1_bounds.width + 60.0,
            -w1_pose.translation.y + 24.0 + 80.0,
        );
        let m = router.route_motion_with_popups(
            out_id,
            overhang_screen,
            viewport,
            &cam,
            &wm,
            &[],
            &[popup],
            24.0,
            Modifiers::default(),
        );
        assert_eq!(m.owner, Some(HoverOwner::WindowSurface(w1, s1)));
        assert!(matches!(
            m.surface_events.as_slice(),
            [(s, SurfaceInput::PointerMotion { x, y, .. })]
                if *s == s1 && (*x - (w1_bounds.width + 60.0)).abs() < 1.0 && (*y - 80.0).abs() < 1.0
        ));
        let click = router.route_button_with_popups(
            out_id,
            overhang_screen,
            viewport,
            &cam,
            &wm,
            &[],
            &[popup],
            &empty_tbs,
            24.0,
            MouseButton::Left,
            true,
            Modifiers::default(),
        );
        assert_eq!(click.focus_window, Some(w1));
        assert!(matches!(
            click.surface_events.as_slice(),
            [(s, SurfaceInput::PointerButton { pressed: true, .. })] if *s == s1
        ));
    }

    #[test]
    fn modifier_tracker_resolves_macos_option_as_alt_per_side() {
        use crate::live_config::MacosOptionAsAlt;
        use term_session::OptionAsAlt;
        use winit::keyboard::{Key, NamedKey, PhysicalKey};

        let mut tracker = ModifierTracker::new();
        assert_eq!(
            tracker.effective_macos_option_as_alt_for_os(MacosOptionAsAlt::Both, false),
            OptionAsAlt::Auto
        );

        tracker.on_key_event(
            PhysicalKey::Code(KeyCode::AltLeft),
            &Key::Named(NamedKey::Alt),
            true,
        );
        assert_eq!(
            tracker.effective_macos_option_as_alt_for_os(MacosOptionAsAlt::Both, true),
            OptionAsAlt::True
        );
        assert_eq!(
            tracker.effective_macos_option_as_alt_for_os(MacosOptionAsAlt::Left, true),
            OptionAsAlt::True
        );
        assert_eq!(
            tracker.effective_macos_option_as_alt_for_os(MacosOptionAsAlt::Right, true),
            OptionAsAlt::False
        );
        assert_eq!(
            tracker.effective_macos_option_as_alt_for_os(MacosOptionAsAlt::None, true),
            OptionAsAlt::False
        );

        tracker.on_key_event(
            PhysicalKey::Code(KeyCode::AltLeft),
            &Key::Named(NamedKey::Alt),
            false,
        );
        tracker.on_key_event(
            PhysicalKey::Code(KeyCode::AltRight),
            &Key::Named(NamedKey::Alt),
            true,
        );
        assert_eq!(
            tracker.effective_macos_option_as_alt_for_os(MacosOptionAsAlt::Left, true),
            OptionAsAlt::False
        );
        assert_eq!(
            tracker.effective_macos_option_as_alt_for_os(MacosOptionAsAlt::Right, true),
            OptionAsAlt::True
        );
    }

    #[test]
    fn logical_scroll_delta_normalizes_retina_pixel_delta_by_scale_factor() {
        use winit::dpi::PhysicalPosition;

        let line = MouseScrollDelta::LineDelta(1.5, -3.0);
        assert_eq!(logical_scroll_delta(line, 1.0), (1.5, -3.0));
        assert_eq!(logical_scroll_delta(line, 2.0), (1.5, -3.0));

        // Same logical gesture produces 2x physical pixels on a 2.0x Retina output and must
        // normalize to the exact same logical scroll units as 1.0x.
        let phys_1x = MouseScrollDelta::PixelDelta(PhysicalPosition::new(24.0, -48.0));
        let phys_2x = MouseScrollDelta::PixelDelta(PhysicalPosition::new(48.0, -96.0));
        assert_eq!(logical_scroll_delta(phys_1x, 1.0), (1.0, -2.0));
        assert_eq!(logical_scroll_delta(phys_2x, 2.0), (1.0, -2.0));

        // Invalid / non-positive scale falls back safely to 1.0.
        assert_eq!(logical_scroll_delta(phys_1x, 0.0), (1.0, -2.0));
        assert_eq!(logical_scroll_delta(phys_1x, f32::NAN), (1.0, -2.0));
    }
}
