//! Host key commands, scroll normalization, camera orbit drag, mouse button conversion, and HUD
//! hit-id parsing.

use std::path::PathBuf;

use glam::Vec2;
use glyph_compose::StageCamera;
use glyph_port::MouseButton;
use glyph_wm::{CameraProjection, WindowId, WmAction, WorkspaceId};
use winit::event::{MouseButton as WinitMouseButton, MouseScrollDelta};

const ORBIT_SENSITIVITY_RAD_PER_PX: f32 = 0.0065;
const MIN_PITCH_RAD: f32 = -1.45;
pub(super) const MAX_PITCH_RAD: f32 = 1.45;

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
    /// Open an `http(s)://` URL in `glyph-web` (embedded via Stage `SurfacePort` when installed
    /// and bound) or fall back to the host system browser.
    OpenUrl(String),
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
    /// Focus an already-open terminal or attach a detached live `g3d-termd` terminal (`<group>/<id>`).
    AttachHiddenTerminal(String),
    /// Connect a remote desktop, media, data, or 3D scene stream (`desk://`, `media://`, `data://`, `scene://`).
    ConnectRemoteStream(String),
    /// Toggle mute on active remote desktop audio streams (`stage.desk.rt/v1`).
    ToggleRemoteAudioMute,
    /// Toggle keyboard and pointer capture on the focused `desk://` stream (`Ctrl+Alt+Super+Backspace`).
    ToggleInputCapture,
    /// Toggle relative pointer lock on the captured `desk://` stream (for 3D/FPS mouse look).
    ToggleRelativeMouse,
    /// Quit Stage cleanly (default `Cmd+Q` on macOS, yielding to captured desktop streams).
    QuitStage,
    /// Hide Stage on macOS (default `Cmd+H` on macOS, yielding to captured desktop streams).
    HideStage,
    /// Toggle the native `glyph-ui` performance & telemetry HUD (`Mod+F1`).
    TogglePerfHud,
    /// Cycle the focused pane's Z-stack forward/backward (lazily mounting Agent Chat on a fleet
    /// terminal when it has no Z-stack yet).
    CycleZStack {
        forward: bool,
    },
    /// Toggle popping a companion layer out side-by-side or tucking a popped-out companion back
    /// into its parent pane's Z-stack (`Mod+Alt+Z`).
    ToggleZStackPopOut,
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

/// Parse a workspace id from a minimap workspace hit box id (`minimap:ws:<id>`,
/// `minimap:track:<id>`, or `minimap:label:<id>`).
#[must_use]
pub(crate) fn parse_minimap_ws_hit_id(hit_id: &str) -> Option<u64> {
    hit_id
        .strip_prefix("minimap:ws:")
        .or_else(|| hit_id.strip_prefix("minimap:track:"))
        .or_else(|| hit_id.strip_prefix("minimap:label:"))
        .and_then(|rest| rest.parse::<u64>().ok())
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
    if let Some(id) = parse_minimap_ws_hit_id(hit_id) {
        return Some(WmAction::SwitchWorkspace(WorkspaceId(id)));
    }
    if let Some(rest) = hit_id.strip_prefix("minimap:win:") {
        let id = rest.parse::<u64>().ok()?;
        return Some(WmAction::FocusWindow(WindowId(id)));
    }
    if let Some(rest) = hit_id.strip_prefix("titlebar:pin:") {
        let id = rest.parse::<u64>().ok()?;
        return Some(WmAction::ToggleFloatPin(WindowId(id)));
    }
    if let Some(rest) = hit_id.strip_prefix(glyph_ui::TITLEBAR_ZLAYER_HIT_PREFIX) {
        let id = rest.parse::<u64>().ok()?;
        return Some(WmAction::PromoteZStackLayer(WindowId(id)));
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
