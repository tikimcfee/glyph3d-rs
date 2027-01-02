//! Configurable Stage keybinding catalog, full-modifier chord parser/formatter, conflict
//! detection, and live keypress recorder (`Ctrl`, `Alt`, `Shift`, `Super`/`Meta`).
//!
//! Every bindable Stage action lives in [`KeybindAction::ALL`]. Defaults match the classic
//! `--stage-mod` chord (`Super`/`Cmd` or `Ctrl+Alt`) plus optional secondary aliases (`Mod+V`,
//! `Mod+P`, `Mod+Space`, `Mod+N`, `Mod+\`). Overrides are stored sparsely in [`KeybindConfig`] so
//! new built-in actions keep working automatically across saved configs.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use glyph_port::Modifiers;
use glyph_wm::{Direction, Side, WmAction};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use winit::keyboard::{Key, KeyCode, NamedKey, NativeKeyCode, PhysicalKey};

use crate::input::{HostKeyCommand, ModifierTracker};
use crate::StageModKey;

mod chord;
mod recorder;
#[cfg(test)]
mod tests;

pub use chord::{is_modifier_keycode, keycode_display_name, parse_keycode_name, KeyChord};
pub use recorder::{LiveKeyRecorder, RecorderStep};

/// Step size (logical px) for keyboard-driven coupled split resizing (`Mod+Ctrl+Arrows/HJKL`).
pub const COUPLED_RESIZE_STEP_PX: f32 = 48.0;

/// Stable bindable Stage action identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeybindAction {
    FocusLeft,
    FocusRight,
    FocusUp,
    FocusDown,
    FocusNextOutput,
    MoveLeft,
    MoveRight,
    MoveUp,
    MoveDown,
    MoveWindowToNextOutput,
    PivotLeft,
    PivotRight,
    ResizeLeft,
    ResizeRight,
    ResizeUp,
    ResizeDown,
    EqualizeSplits,
    ConsumeOrExpelLeft,
    ConsumeOrExpelRight,
    CycleWidthForward,
    CycleWidthBackward,
    ToggleFullWidth,
    ToggleFloating,
    ToggleTabbed,
    CycleZStackNext,
    CycleZStackPrev,
    ToggleZStackPopOut,
    SwapZStackLayer,
    ToggleFullscreen,
    ToggleInputCapture,
    CloseFocused,
    KillFocused,
    QuitStage,
    HideStage,
    Copy,
    Paste,
    TogglePalette,
    ToggleSettings,
    ToggleDock,
    ToggleMinimap,
    TogglePerfHud,
    ToggleProjection,
    ToggleOverview,
    ToggleFitAllOverview,
    ResetCamera,
    ContentZoomIn,
    ContentZoomOut,
    ContentZoomReset,
    AddOutputWindow,
    SpawnTerminal,
    SplitTerminalVertical,
    SplitTerminalHorizontal,
    SpawnRepoScene,
    SaveState,
    Workspace1,
    Workspace2,
    Workspace3,
    Workspace4,
    Workspace5,
    Workspace6,
    Workspace7,
    Workspace8,
    Workspace9,
}

impl KeybindAction {
    /// Complete ordered list of every bindable Stage action.
    pub const ALL: [Self; 63] = [
        Self::FocusLeft,
        Self::FocusRight,
        Self::FocusUp,
        Self::FocusDown,
        Self::FocusNextOutput,
        Self::MoveLeft,
        Self::MoveRight,
        Self::MoveUp,
        Self::MoveDown,
        Self::MoveWindowToNextOutput,
        Self::PivotLeft,
        Self::PivotRight,
        Self::ResizeLeft,
        Self::ResizeRight,
        Self::ResizeUp,
        Self::ResizeDown,
        Self::EqualizeSplits,
        Self::ConsumeOrExpelLeft,
        Self::ConsumeOrExpelRight,
        Self::CycleWidthForward,
        Self::CycleWidthBackward,
        Self::ToggleFullWidth,
        Self::ToggleFloating,
        Self::ToggleTabbed,
        Self::CycleZStackNext,
        Self::CycleZStackPrev,
        Self::ToggleZStackPopOut,
        Self::SwapZStackLayer,
        Self::ToggleFullscreen,
        Self::ToggleInputCapture,
        Self::CloseFocused,
        Self::KillFocused,
        Self::QuitStage,
        Self::HideStage,
        Self::Copy,
        Self::Paste,
        Self::TogglePalette,
        Self::ToggleSettings,
        Self::ToggleDock,
        Self::ToggleMinimap,
        Self::TogglePerfHud,
        Self::ToggleProjection,
        Self::ToggleOverview,
        Self::ToggleFitAllOverview,
        Self::ResetCamera,
        Self::ContentZoomIn,
        Self::ContentZoomOut,
        Self::ContentZoomReset,
        Self::AddOutputWindow,
        Self::SpawnTerminal,
        Self::SplitTerminalVertical,
        Self::SplitTerminalHorizontal,
        Self::SpawnRepoScene,
        Self::SaveState,
        Self::Workspace1,
        Self::Workspace2,
        Self::Workspace3,
        Self::Workspace4,
        Self::Workspace5,
        Self::Workspace6,
        Self::Workspace7,
        Self::Workspace8,
        Self::Workspace9,
    ];

    /// Canonical snake_case identifier matching serde representation and UI hit-box IDs.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::FocusLeft => "focus_left",
            Self::FocusRight => "focus_right",
            Self::FocusUp => "focus_up",
            Self::FocusDown => "focus_down",
            Self::FocusNextOutput => "focus_next_output",
            Self::MoveLeft => "move_left",
            Self::MoveRight => "move_right",
            Self::MoveUp => "move_up",
            Self::MoveDown => "move_down",
            Self::MoveWindowToNextOutput => "move_window_to_next_output",
            Self::PivotLeft => "pivot_left",
            Self::PivotRight => "pivot_right",
            Self::ResizeLeft => "resize_left",
            Self::ResizeRight => "resize_right",
            Self::ResizeUp => "resize_up",
            Self::ResizeDown => "resize_down",
            Self::EqualizeSplits => "equalize_splits",
            Self::ConsumeOrExpelLeft => "consume_or_expel_left",
            Self::ConsumeOrExpelRight => "consume_or_expel_right",
            Self::CycleWidthForward => "cycle_width_forward",
            Self::CycleWidthBackward => "cycle_width_backward",
            Self::ToggleFullWidth => "toggle_full_width",
            Self::ToggleFloating => "toggle_floating",
            Self::ToggleTabbed => "toggle_tabbed",
            Self::CycleZStackNext => "cycle_z_stack_next",
            Self::CycleZStackPrev => "cycle_z_stack_prev",
            Self::ToggleZStackPopOut => "toggle_z_stack_pop_out",
            Self::SwapZStackLayer => "swap_z_stack_layer",
            Self::ToggleFullscreen => "toggle_fullscreen",
            Self::ToggleInputCapture => "toggle_input_capture",
            Self::CloseFocused => "close_focused",
            Self::KillFocused => "kill_focused",
            Self::QuitStage => "quit_stage",
            Self::HideStage => "hide_stage",
            Self::Copy => "copy",
            Self::Paste => "paste",
            Self::TogglePalette => "toggle_palette",
            Self::ToggleSettings => "toggle_settings",
            Self::ToggleDock => "toggle_dock",
            Self::ToggleMinimap => "toggle_minimap",
            Self::TogglePerfHud => "toggle_perf_hud",
            Self::ToggleProjection => "toggle_projection",
            Self::ToggleOverview => "toggle_overview",
            Self::ToggleFitAllOverview => "toggle_fit_all_overview",
            Self::ResetCamera => "reset_camera",
            Self::ContentZoomIn => "content_zoom_in",
            Self::ContentZoomOut => "content_zoom_out",
            Self::ContentZoomReset => "content_zoom_reset",
            Self::AddOutputWindow => "add_output_window",
            Self::SpawnTerminal => "spawn_terminal",
            Self::SplitTerminalVertical => "split_terminal_vertical",
            Self::SplitTerminalHorizontal => "split_terminal_horizontal",
            Self::SpawnRepoScene => "spawn_repo_scene",
            Self::SaveState => "save_state",
            Self::Workspace1 => "workspace_1",
            Self::Workspace2 => "workspace_2",
            Self::Workspace3 => "workspace_3",
            Self::Workspace4 => "workspace_4",
            Self::Workspace5 => "workspace_5",
            Self::Workspace6 => "workspace_6",
            Self::Workspace7 => "workspace_7",
            Self::Workspace8 => "workspace_8",
            Self::Workspace9 => "workspace_9",
        }
    }

    /// Look up an action by its canonical [`Self::id`].
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.id() == id)
    }

    /// Human-readable label shown in the Settings Keybindings pane.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::FocusLeft => "Focus Left",
            Self::FocusRight => "Focus Right",
            Self::FocusUp => "Focus Up",
            Self::FocusDown => "Focus Down",
            Self::FocusNextOutput => "Focus Next Output",
            Self::MoveLeft => "Move Window Left",
            Self::MoveRight => "Move Window Right",
            Self::MoveUp => "Move Window Up",
            Self::MoveDown => "Move Window Down",
            Self::MoveWindowToNextOutput => "Move Window to Next Output",
            Self::PivotLeft => "Pivot Window Left",
            Self::PivotRight => "Pivot Window Right",
            Self::ResizeLeft => "Resize Split Left",
            Self::ResizeRight => "Resize Split Right",
            Self::ResizeUp => "Resize Split Up",
            Self::ResizeDown => "Resize Split Down",
            Self::EqualizeSplits => "Equalize Split Sizes",
            Self::ConsumeOrExpelLeft => "Consume / Expel Left",
            Self::ConsumeOrExpelRight => "Consume / Expel Right",
            Self::CycleWidthForward => "Cycle Column Width (Next)",
            Self::CycleWidthBackward => "Cycle Column Width (Prev)",
            Self::ToggleFullWidth => "Toggle Full Width",
            Self::ToggleFloating => "Toggle Floating",
            Self::ToggleTabbed => "Toggle Tabbed Column",
            Self::CycleZStackNext => "Cycle Pane Z-Stack (Next)",
            Self::CycleZStackPrev => "Cycle Pane Z-Stack (Prev)",
            Self::ToggleZStackPopOut => "Pop Out / Re-Stack Pane Layer",
            Self::SwapZStackLayer => "Reorder Pane Z-Stack Layer",
            Self::ToggleFullscreen => "Toggle Fullscreen",
            Self::ToggleInputCapture => "Toggle Input Capture",
            Self::CloseFocused => "Close Focused Window",
            Self::KillFocused => "Kill Focused (Permanent)",
            Self::QuitStage => "Quit Stage",
            Self::HideStage => "Hide Stage",
            Self::Copy => "Copy Selection",
            Self::Paste => "Paste Clipboard",
            Self::TogglePalette => "Toggle Command Palette",
            Self::ToggleSettings => "Toggle Settings Window",
            Self::ToggleDock => "Toggle Dock Sidebar",
            Self::ToggleMinimap => "Toggle Minimap",
            Self::TogglePerfHud => "Toggle Perf HUD",
            Self::ToggleProjection => "Toggle 3D Perspective",
            Self::ToggleOverview => "Toggle Overview",
            Self::ToggleFitAllOverview => "Fit-All Overview",
            Self::ResetCamera => "Reset Camera",
            Self::ContentZoomIn => "Zoom In Content",
            Self::ContentZoomOut => "Zoom Out Content",
            Self::ContentZoomReset => "Reset Content Zoom",
            Self::AddOutputWindow => "New Stage Window",
            Self::SpawnTerminal => "New Terminal",
            Self::SplitTerminalVertical => "Split Terminal Right (Vertical)",
            Self::SplitTerminalHorizontal => "Split Terminal Down (Horizontal)",
            Self::SpawnRepoScene => "Open 3D Repo",
            Self::SaveState => "Save Layout State",
            Self::Workspace1 => "Switch to Workspace 1",
            Self::Workspace2 => "Switch to Workspace 2",
            Self::Workspace3 => "Switch to Workspace 3",
            Self::Workspace4 => "Switch to Workspace 4",
            Self::Workspace5 => "Switch to Workspace 5",
            Self::Workspace6 => "Switch to Workspace 6",
            Self::Workspace7 => "Switch to Workspace 7",
            Self::Workspace8 => "Switch to Workspace 8",
            Self::Workspace9 => "Switch to Workspace 9",
        }
    }

    /// Short plain-English description displayed under the action label.
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::FocusLeft => "Move keyboard focus to the neighbor on the left",
            Self::FocusRight => "Move keyboard focus to the neighbor on the right",
            Self::FocusUp => "Move keyboard focus to the window or workspace above",
            Self::FocusDown => "Move keyboard focus to the window or workspace below",
            Self::FocusNextOutput => "Switch keyboard focus to the next Stage output window",
            Self::MoveLeft => "Move the focused window or column left",
            Self::MoveRight => "Move the focused window or column right",
            Self::MoveUp => "Move the focused window up",
            Self::MoveDown => "Move the focused window down",
            Self::MoveWindowToNextOutput => {
                "Move the focused window to the next Stage output window"
            }
            Self::PivotLeft => {
                "Stack focused window into left neighbor or pivot stacked window left"
            }
            Self::PivotRight => {
                "Stack focused window into right neighbor or pivot stacked window right"
            }
            Self::ResizeLeft => "Move the focused column's adjacent vertical split seam left",
            Self::ResizeRight => "Move the focused column's adjacent vertical split seam right",
            Self::ResizeUp => "Move the focused pane's adjacent horizontal stack seam up",
            Self::ResizeDown => "Move the focused pane's adjacent horizontal stack seam down",
            Self::EqualizeSplits => {
                "Reset all tiled columns and stacked panes in the viewport to equal shares"
            }
            Self::ConsumeOrExpelLeft => "Pull neighbor into column or expel window left",
            Self::ConsumeOrExpelRight => "Pull neighbor into column or expel window right",
            Self::CycleWidthForward => "Advance focused column to the next width preset",
            Self::CycleWidthBackward => "Step focused column to the previous width preset",
            Self::ToggleFullWidth => "Toggle full viewport width on the focused column",
            Self::ToggleFloating => "Switch focused window between tiled and floating",
            Self::ToggleTabbed => "Switch focused column between stacked and tabbed mode",
            Self::CycleZStackNext => {
                "Cycle to the next layer in the focused pane's Z-stack (opens Agent Chat on fleet terminals)"
            }
            Self::CycleZStackPrev => {
                "Cycle to the previous layer in the focused pane's Z-stack"
            }
            Self::ToggleZStackPopOut => {
                "Pop a Z-stack companion layer out side-by-side or tuck a popped-out pane back into its stack"
            }
            Self::SwapZStackLayer => {
                "Swap the active layer one step deeper inside the focused pane's Z-stack"
            }
            Self::ToggleFullscreen => {
                "Toggle Stage and OS fullscreen for the focused window (captures desk:// streams)"
            }
            Self::ToggleInputCapture => {
                "Capture or release all keyboard and mouse input on the focused desktop stream"
            }
            Self::CloseFocused => "Hide focused terminal (keeps PTY running) or close window",
            Self::KillFocused => {
                "Press twice within 3s to permanently kill focused terminal or app"
            }
            Self::QuitStage => "Quit Stage cleanly (saves layout state)",
            Self::HideStage => "Hide Stage application window (macOS)",
            Self::Copy => "Copy selected terminal or input text to clipboard (clears selection)",
            Self::Paste => "Paste clipboard text into focused terminal or text field",
            Self::TogglePalette => "Open or close the live command palette overlay",
            Self::ToggleSettings => "Open or close this floating Stage Settings window",
            Self::ToggleDock => "Collapse or expand the Stage dock sidebar",
            Self::ToggleMinimap => "Show or hide the Stage workspace minimap overlay",
            Self::TogglePerfHud => "Show or hide the performance & telemetry HUD card",
            Self::ToggleProjection => "Toggle between Ortho 2D and 3D Perspective Stage",
            Self::ToggleOverview => "Toggle zoomed-out workspace overview mode",
            Self::ToggleFitAllOverview => {
                "Pull camera back to fit all (or most) open windows across workspaces"
            }
            Self::ResetCamera => "Reset 3D camera orbit, pan, and zoom to defaults",
            Self::ContentZoomIn => {
                "Increase font size of the focused terminal, file viewer, or guide"
            }
            Self::ContentZoomOut => {
                "Decrease font size of the focused terminal, file viewer, or guide"
            }
            Self::ContentZoomReset => {
                "Reset focused terminal, file viewer, or guide font size to default"
            }
            Self::AddOutputWindow => "Open an additional Stage OS output window",
            Self::SpawnTerminal => "Spawn a new live terminal window",
            Self::SplitTerminalVertical => {
                "Open a new terminal side-by-side right of the focused pane (inherits CWD)"
            }
            Self::SplitTerminalHorizontal => {
                "Open a new terminal stacked below the focused pane in its column (inherits CWD)"
            }
            Self::SpawnRepoScene => "Open a new 3D Repo scene window",
            Self::SaveState => "Write current WM layout & session bindings to disk",
            Self::Workspace1 => "Activate workspace 1 on the active output",
            Self::Workspace2 => "Activate workspace 2 on the active output",
            Self::Workspace3 => "Activate workspace 3 on the active output",
            Self::Workspace4 => "Activate workspace 4 on the active output",
            Self::Workspace5 => "Activate workspace 5 on the active output",
            Self::Workspace6 => "Activate workspace 6 on the active output",
            Self::Workspace7 => "Activate workspace 7 on the active output",
            Self::Workspace8 => "Activate workspace 8 on the active output",
            Self::Workspace9 => "Activate workspace 9 on the active output",
        }
    }

    /// Logical section group shown as a subtle badge beside each action.
    #[must_use]
    pub const fn group(self) -> &'static str {
        match self {
            Self::FocusLeft
            | Self::FocusRight
            | Self::FocusUp
            | Self::FocusDown
            | Self::FocusNextOutput => "Navigation",
            Self::MoveLeft
            | Self::MoveRight
            | Self::MoveUp
            | Self::MoveDown
            | Self::MoveWindowToNextOutput
            | Self::PivotLeft
            | Self::PivotRight
            | Self::ResizeLeft
            | Self::ResizeRight
            | Self::ResizeUp
            | Self::ResizeDown
            | Self::EqualizeSplits
            | Self::ConsumeOrExpelLeft
            | Self::ConsumeOrExpelRight
            | Self::CycleWidthForward
            | Self::CycleWidthBackward
            | Self::ToggleFullWidth
            | Self::ToggleFloating
            | Self::ToggleTabbed
            | Self::CycleZStackNext
            | Self::CycleZStackPrev
            | Self::ToggleZStackPopOut
            | Self::SwapZStackLayer
            | Self::ToggleFullscreen
            | Self::CloseFocused
            | Self::KillFocused => "Window",
            Self::Copy | Self::Paste => "Clipboard",
            Self::TogglePalette
            | Self::ToggleInputCapture
            | Self::QuitStage
            | Self::HideStage
            | Self::ToggleSettings
            | Self::ToggleDock
            | Self::ToggleMinimap
            | Self::TogglePerfHud
            | Self::ToggleProjection
            | Self::ToggleOverview
            | Self::ToggleFitAllOverview
            | Self::ResetCamera
            | Self::ContentZoomIn
            | Self::ContentZoomOut
            | Self::ContentZoomReset
            | Self::AddOutputWindow
            | Self::SpawnTerminal
            | Self::SplitTerminalVertical
            | Self::SplitTerminalHorizontal
            | Self::SpawnRepoScene
            | Self::SaveState => "Stage",
            Self::Workspace1
            | Self::Workspace2
            | Self::Workspace3
            | Self::Workspace4
            | Self::Workspace5
            | Self::Workspace6
            | Self::Workspace7
            | Self::Workspace8
            | Self::Workspace9 => "Workspace",
        }
    }

    /// Convert into the host command executed by `StageApp`.
    #[must_use]
    pub fn to_host_command(self) -> HostKeyCommand {
        match self {
            Self::FocusLeft => HostKeyCommand::Wm(WmAction::FocusDir(Direction::Left)),
            Self::FocusRight => HostKeyCommand::Wm(WmAction::FocusDir(Direction::Right)),
            Self::FocusUp => HostKeyCommand::Wm(WmAction::FocusDir(Direction::Up)),
            Self::FocusDown => HostKeyCommand::Wm(WmAction::FocusDir(Direction::Down)),
            Self::FocusNextOutput => {
                HostKeyCommand::Wm(WmAction::FocusNextOutput { forward: true })
            }
            Self::MoveLeft => HostKeyCommand::Wm(WmAction::MoveDir(Direction::Left)),
            Self::MoveRight => HostKeyCommand::Wm(WmAction::MoveDir(Direction::Right)),
            Self::MoveUp => HostKeyCommand::Wm(WmAction::MoveDir(Direction::Up)),
            Self::MoveDown => HostKeyCommand::Wm(WmAction::MoveDir(Direction::Down)),
            Self::MoveWindowToNextOutput => {
                HostKeyCommand::Wm(WmAction::MoveFocusedToOutput { forward: true })
            }
            Self::PivotLeft => HostKeyCommand::Wm(WmAction::PivotWindow { dir: Side::Left }),
            Self::PivotRight => HostKeyCommand::Wm(WmAction::PivotWindow { dir: Side::Right }),
            Self::ResizeLeft => HostKeyCommand::Wm(WmAction::ResizeFocusedCoupled {
                dx_px: -COUPLED_RESIZE_STEP_PX,
                dy_px: 0.0,
            }),
            Self::ResizeRight => HostKeyCommand::Wm(WmAction::ResizeFocusedCoupled {
                dx_px: COUPLED_RESIZE_STEP_PX,
                dy_px: 0.0,
            }),
            Self::ResizeUp => HostKeyCommand::Wm(WmAction::ResizeFocusedCoupled {
                dx_px: 0.0,
                dy_px: -COUPLED_RESIZE_STEP_PX,
            }),
            Self::ResizeDown => HostKeyCommand::Wm(WmAction::ResizeFocusedCoupled {
                dx_px: 0.0,
                dy_px: COUPLED_RESIZE_STEP_PX,
            }),
            Self::EqualizeSplits => HostKeyCommand::Wm(WmAction::EqualizeSplits),
            Self::ConsumeOrExpelLeft => HostKeyCommand::Wm(WmAction::ConsumeOrExpel(Side::Left)),
            Self::ConsumeOrExpelRight => HostKeyCommand::Wm(WmAction::ConsumeOrExpel(Side::Right)),
            Self::CycleWidthForward => {
                HostKeyCommand::Wm(WmAction::CycleWidthPreset { forward: true })
            }
            Self::CycleWidthBackward => {
                HostKeyCommand::Wm(WmAction::CycleWidthPreset { forward: false })
            }
            Self::ToggleFullWidth => HostKeyCommand::Wm(WmAction::ToggleFullWidth),
            Self::ToggleFloating => HostKeyCommand::Wm(WmAction::ToggleFloating),
            Self::ToggleTabbed => HostKeyCommand::Wm(WmAction::ToggleTabbed),
            Self::CycleZStackNext => HostKeyCommand::CycleZStack { forward: true },
            Self::CycleZStackPrev => HostKeyCommand::CycleZStack { forward: false },
            Self::ToggleZStackPopOut => HostKeyCommand::ToggleZStackPopOut,
            Self::SwapZStackLayer => {
                HostKeyCommand::Wm(WmAction::SwapZStackLayer { forward: true })
            }
            Self::ToggleFullscreen => HostKeyCommand::Wm(WmAction::ToggleFullscreen),
            Self::ToggleInputCapture => HostKeyCommand::ToggleInputCapture,
            Self::CloseFocused => HostKeyCommand::Wm(WmAction::CloseFocused),
            Self::KillFocused => HostKeyCommand::KillFocused,
            Self::QuitStage => HostKeyCommand::QuitStage,
            Self::HideStage => HostKeyCommand::HideStage,
            Self::Copy => HostKeyCommand::Copy,
            Self::Paste => HostKeyCommand::Paste,
            Self::TogglePalette => HostKeyCommand::TogglePalette,
            Self::ToggleSettings => HostKeyCommand::ToggleSettings,
            Self::ToggleDock => HostKeyCommand::ToggleDock,
            Self::ToggleMinimap => HostKeyCommand::ToggleMinimap,
            Self::TogglePerfHud => HostKeyCommand::TogglePerfHud,
            Self::ToggleProjection => HostKeyCommand::Wm(WmAction::ToggleProjection),
            Self::ToggleOverview => HostKeyCommand::Wm(WmAction::ToggleOverview),
            Self::ToggleFitAllOverview => HostKeyCommand::Wm(WmAction::ToggleFitAllOverview),
            Self::ResetCamera => HostKeyCommand::ResetCamera,
            Self::ContentZoomIn => HostKeyCommand::ContentZoomIn,
            Self::ContentZoomOut => HostKeyCommand::ContentZoomOut,
            Self::ContentZoomReset => HostKeyCommand::ContentZoomReset,
            Self::AddOutputWindow => HostKeyCommand::AddOutputWindow,
            Self::SpawnTerminal => HostKeyCommand::SpawnTerminal,
            Self::SplitTerminalVertical => HostKeyCommand::SplitTerminalVertical,
            Self::SplitTerminalHorizontal => HostKeyCommand::SplitTerminalHorizontal,
            Self::SpawnRepoScene => HostKeyCommand::SpawnRepoScene,
            Self::SaveState => HostKeyCommand::SaveState,
            Self::Workspace1 => HostKeyCommand::Wm(WmAction::SwitchWorkspaceIndex(0)),
            Self::Workspace2 => HostKeyCommand::Wm(WmAction::SwitchWorkspaceIndex(1)),
            Self::Workspace3 => HostKeyCommand::Wm(WmAction::SwitchWorkspaceIndex(2)),
            Self::Workspace4 => HostKeyCommand::Wm(WmAction::SwitchWorkspaceIndex(3)),
            Self::Workspace5 => HostKeyCommand::Wm(WmAction::SwitchWorkspaceIndex(4)),
            Self::Workspace6 => HostKeyCommand::Wm(WmAction::SwitchWorkspaceIndex(5)),
            Self::Workspace7 => HostKeyCommand::Wm(WmAction::SwitchWorkspaceIndex(6)),
            Self::Workspace8 => HostKeyCommand::Wm(WmAction::SwitchWorkspaceIndex(7)),
            Self::Workspace9 => HostKeyCommand::Wm(WmAction::SwitchWorkspaceIndex(8)),
        }
    }

    /// Map a [`HostKeyCommand`] back to its [`KeybindAction`] if bindable.
    #[must_use]
    pub fn from_host_command(cmd: &HostKeyCommand) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|action| &action.to_host_command() == cmd)
    }

    /// Primary built-in keybinding chord for `wm_mod` (`None` when unbound by default).
    #[must_use]
    pub const fn default_chord(self, wm_mod: StageModKey) -> Option<KeyChord> {
        self.default_chord_for_os(wm_mod, cfg!(target_os = "macos"))
    }

    /// OS-parameterized counterpart to [`Self::default_chord`] so cross-platform defaults and
    /// conflict freedom are testable on any host.
    #[must_use]
    pub const fn default_chord_for_os(
        self,
        wm_mod: StageModKey,
        is_macos: bool,
    ) -> Option<KeyChord> {
        let (code, shift) = match self {
            Self::FocusLeft => (KeyCode::ArrowLeft, false),
            Self::FocusRight => (KeyCode::ArrowRight, false),
            Self::FocusUp => (KeyCode::ArrowUp, false),
            Self::FocusDown => (KeyCode::ArrowDown, false),
            Self::FocusNextOutput => return None,
            Self::MoveLeft => (KeyCode::ArrowLeft, true),
            Self::MoveRight => (KeyCode::ArrowRight, true),
            Self::MoveUp => (KeyCode::ArrowUp, true),
            Self::MoveDown => (KeyCode::ArrowDown, true),
            Self::MoveWindowToNextOutput => (KeyCode::KeyM, true),
            Self::PivotLeft => (KeyCode::BracketLeft, false),
            Self::PivotRight => (KeyCode::BracketRight, false),
            Self::ResizeLeft => {
                return Some(KeyChord::with_wm_mod_ctrl(KeyCode::ArrowLeft, wm_mod))
            }
            Self::ResizeRight => {
                return Some(KeyChord::with_wm_mod_ctrl(KeyCode::ArrowRight, wm_mod));
            }
            Self::ResizeUp => return Some(KeyChord::with_wm_mod_ctrl(KeyCode::ArrowUp, wm_mod)),
            Self::ResizeDown => {
                return Some(KeyChord::with_wm_mod_ctrl(KeyCode::ArrowDown, wm_mod))
            }
            Self::EqualizeSplits => {
                return Some(KeyChord::with_wm_mod_ctrl(KeyCode::Equal, wm_mod))
            }
            Self::ConsumeOrExpelLeft | Self::ConsumeOrExpelRight => return None,
            Self::CycleWidthForward => (KeyCode::KeyR, false),
            Self::CycleWidthBackward => (KeyCode::KeyR, true),
            Self::ToggleFullWidth => (KeyCode::KeyF, false),
            Self::ToggleFloating => (KeyCode::KeyF, true),
            Self::ToggleTabbed => (KeyCode::KeyE, false),
            Self::CycleZStackNext => (KeyCode::KeyZ, false),
            Self::CycleZStackPrev => (KeyCode::KeyZ, true),
            Self::ToggleZStackPopOut => {
                return Some(KeyChord::with_wm_mod_alt(KeyCode::KeyZ, wm_mod));
            }
            Self::SwapZStackLayer => {
                return Some(KeyChord::with_wm_mod_ctrl(KeyCode::KeyZ, wm_mod));
            }
            Self::ToggleFullscreen => (KeyCode::Enter, false),
            Self::ToggleInputCapture => {
                return Some(KeyChord {
                    ctrl: true,
                    alt: true,
                    shift: false,
                    super_key: true,
                    code: KeyCode::Backspace,
                });
            }
            Self::CloseFocused => (KeyCode::KeyW, false),
            Self::KillFocused => (KeyCode::KeyX, false),
            Self::QuitStage => {
                return if is_macos {
                    Some(KeyChord {
                        ctrl: false,
                        alt: false,
                        shift: false,
                        super_key: true,
                        code: KeyCode::KeyQ,
                    })
                } else {
                    None
                };
            }
            Self::HideStage => {
                return if is_macos {
                    Some(KeyChord {
                        ctrl: false,
                        alt: false,
                        shift: false,
                        super_key: true,
                        code: KeyCode::KeyH,
                    })
                } else {
                    None
                };
            }
            Self::Copy => {
                return if is_macos {
                    Some(KeyChord {
                        ctrl: false,
                        alt: false,
                        shift: false,
                        super_key: true,
                        code: KeyCode::KeyC,
                    })
                } else {
                    Some(KeyChord {
                        ctrl: true,
                        alt: false,
                        shift: true,
                        super_key: false,
                        code: KeyCode::KeyC,
                    })
                };
            }
            Self::Paste => {
                return if is_macos {
                    Some(KeyChord {
                        ctrl: false,
                        alt: false,
                        shift: false,
                        super_key: true,
                        code: KeyCode::KeyV,
                    })
                } else {
                    Some(KeyChord {
                        ctrl: true,
                        alt: false,
                        shift: true,
                        super_key: false,
                        code: KeyCode::KeyV,
                    })
                };
            }
            Self::TogglePalette => (KeyCode::KeyK, false),
            Self::ToggleSettings => (KeyCode::Comma, false),
            Self::ToggleDock => (KeyCode::KeyB, false),
            Self::ToggleMinimap => (KeyCode::KeyM, false),
            Self::TogglePerfHud => (KeyCode::F1, false),
            Self::ToggleProjection => (KeyCode::Digit3, false),
            Self::ToggleOverview => (KeyCode::KeyO, false),
            Self::ToggleFitAllOverview => (KeyCode::KeyG, false),
            Self::ResetCamera => (KeyCode::Digit0, true),
            Self::ContentZoomIn => (KeyCode::Equal, false),
            Self::ContentZoomOut => (KeyCode::Minus, false),
            Self::ContentZoomReset => (KeyCode::Digit0, false),
            Self::AddOutputWindow => (KeyCode::KeyN, false),
            Self::SpawnTerminal => (KeyCode::KeyT, false),
            Self::SplitTerminalVertical => (KeyCode::KeyD, false),
            Self::SplitTerminalHorizontal => (KeyCode::KeyD, true),
            Self::SpawnRepoScene => (KeyCode::KeyB, true),
            Self::SaveState => return None,
            Self::Workspace1 => (KeyCode::Digit1, false),
            Self::Workspace2 => (KeyCode::Digit2, false),
            Self::Workspace3 => (KeyCode::Digit3, true),
            Self::Workspace4 => (KeyCode::Digit4, false),
            Self::Workspace5 => (KeyCode::Digit5, false),
            Self::Workspace6 => (KeyCode::Digit6, false),
            Self::Workspace7 => (KeyCode::Digit7, false),
            Self::Workspace8 => (KeyCode::Digit8, false),
            Self::Workspace9 => (KeyCode::Digit9, false),
        };
        Some(KeyChord::with_wm_mod(code, wm_mod, shift))
    }

    /// Secondary built-in alias chords active while the user has not overridden this action.
    #[must_use]
    pub const fn default_aliases(self, wm_mod: StageModKey) -> [Option<KeyChord>; 2] {
        self.default_aliases_for_os(wm_mod, cfg!(target_os = "macos"))
    }

    /// OS-parameterized counterpart to [`Self::default_aliases`].
    #[must_use]
    pub const fn default_aliases_for_os(
        self,
        wm_mod: StageModKey,
        is_macos: bool,
    ) -> [Option<KeyChord>; 2] {
        match self {
            Self::FocusLeft => {
                if is_macos {
                    [None, None]
                } else {
                    [
                        Some(KeyChord::with_wm_mod(KeyCode::KeyH, wm_mod, false)),
                        None,
                    ]
                }
            }
            Self::FocusRight => [
                Some(KeyChord::with_wm_mod(KeyCode::KeyL, wm_mod, false)),
                None,
            ],
            Self::FocusDown => [
                Some(KeyChord::with_wm_mod(KeyCode::KeyJ, wm_mod, false)),
                None,
            ],
            Self::ResizeLeft => [
                Some(KeyChord::with_wm_mod_ctrl(KeyCode::KeyH, wm_mod)),
                None,
            ],
            Self::ResizeRight => [
                Some(KeyChord::with_wm_mod_ctrl(KeyCode::KeyL, wm_mod)),
                None,
            ],
            Self::ResizeUp => [
                Some(KeyChord::with_wm_mod_ctrl(KeyCode::KeyK, wm_mod)),
                None,
            ],
            Self::ResizeDown => [
                Some(KeyChord::with_wm_mod_ctrl(KeyCode::KeyJ, wm_mod)),
                None,
            ],
            Self::ToggleProjection => [
                Some(KeyChord::with_wm_mod(KeyCode::KeyP, wm_mod, false)),
                None,
            ],
            Self::TogglePalette => [
                Some(KeyChord::with_wm_mod(KeyCode::Space, wm_mod, false)),
                None,
            ],
            Self::AddOutputWindow => [
                Some(KeyChord::with_wm_mod(KeyCode::KeyO, wm_mod, true)),
                None,
            ],
            Self::ToggleDock => [
                Some(KeyChord::with_wm_mod(KeyCode::Backslash, wm_mod, false)),
                None,
            ],
            Self::ContentZoomIn => [
                Some(KeyChord::with_wm_mod(KeyCode::Equal, wm_mod, true)),
                Some(KeyChord::with_wm_mod(KeyCode::NumpadAdd, wm_mod, false)),
            ],
            Self::ContentZoomOut => [
                Some(KeyChord::with_wm_mod(KeyCode::Minus, wm_mod, true)),
                Some(KeyChord::with_wm_mod(
                    KeyCode::NumpadSubtract,
                    wm_mod,
                    false,
                )),
            ],
            Self::ContentZoomReset => [
                Some(KeyChord::with_wm_mod(KeyCode::Numpad0, wm_mod, false)),
                None,
            ],
            _ => [None, None],
        }
    }
}

/// Sparse persisted keybinding overrides inside [`crate::live_config::StageLiveConfig`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct KeybindConfig {
    /// Optional primary WM modifier (`"super"` or `"ctrl-alt"`).
    /// `None` uses the startup/default modifier (`Super` / `Cmd`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wm_mod: Option<StageModKey>,
    /// Per-action overrides: `Some(chord)` rebinds, `None` unbinds, absent uses built-in default.
    pub overrides: BTreeMap<KeybindAction, Option<KeyChord>>,
}

impl KeybindConfig {
    /// Validate every overridden chord (rejects modifier-only and unserializable trigger codes).
    pub fn validate(&self) -> Result<(), String> {
        for (action, chord) in &self.overrides {
            if let Some(c) = chord {
                KeyChord::new(c.code, c.modifiers())
                    .map_err(|err| format!("keybinds.overrides.{}: {err}", action.id()))?;
            }
        }
        Ok(())
    }

    /// Set a custom chord for `action` (or clear the override when equal to the built-in default).
    pub fn set_for(&mut self, action: KeybindAction, chord: KeyChord, wm_mod: StageModKey) {
        if action.default_chord(wm_mod) == Some(chord) {
            self.overrides.remove(&action);
        } else {
            self.overrides.insert(action, Some(chord));
        }
    }

    /// Explicitly unbind `action` (or clear override if already unbound by default).
    pub fn unbind(&mut self, action: KeybindAction, wm_mod: StageModKey) {
        if action.default_chord(wm_mod).is_none() {
            self.overrides.remove(&action);
        } else {
            self.overrides.insert(action, None);
        }
    }

    /// Reset a single action back to its built-in default.
    pub fn reset_action(&mut self, action: KeybindAction) {
        self.overrides.remove(&action);
    }

    /// Reset all keybinding overrides back to built-in defaults.
    pub fn reset_all(&mut self) {
        self.overrides.clear();
    }
}

/// Partial JSON patch for [`KeybindConfig`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct KeybindConfigPatch {
    /// Optional primary WM modifier override (`"super"` or `"ctrl-alt"`).
    pub wm_mod: Option<StageModKey>,
    /// Action binding overrides to merge (`Some(chord)` binds, `None` unbinds).
    pub overrides: BTreeMap<KeybindAction, Option<KeyChord>>,
    /// Specific actions to reset back to built-in defaults.
    pub reset: Vec<KeybindAction>,
    /// Reset every keybinding override before merging `overrides`.
    pub reset_all: bool,
}

impl KeybindConfigPatch {
    /// Whether this patch explicitly updates or resets `wm_mod` (and should therefore clear any
    /// boot-time CLI `--stage-mod` override).
    #[must_use]
    pub const fn overrides_wm_mod(&self) -> bool {
        self.wm_mod.is_some() || self.reset_all
    }

    /// Apply this patch onto `base` and validate the resulting [`KeybindConfig`].
    pub fn apply_to(&self, base: &KeybindConfig) -> Result<KeybindConfig, String> {
        let mut next = if self.reset_all {
            KeybindConfig::default()
        } else {
            base.clone()
        };
        if let Some(wm_mod) = self.wm_mod {
            next.wm_mod = Some(wm_mod);
        }
        for action in &self.reset {
            next.overrides.remove(action);
        }
        for (&action, &chord) in &self.overrides {
            next.overrides.insert(action, chord);
        }
        next.validate()?;
        Ok(next)
    }
}

/// Live runtime keybinding resolver backed by `wm_mod` defaults + [`KeybindConfig`] overrides.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeybindRegistry {
    wm_mod: StageModKey,
    config: KeybindConfig,
}

impl KeybindRegistry {
    /// Build a registry using only built-in defaults for `wm_mod`.
    #[must_use]
    pub fn default_for(wm_mod: StageModKey) -> Self {
        Self {
            wm_mod,
            config: KeybindConfig::default(),
        }
    }

    /// Build a registry combining `wm_mod` defaults with persisted `config` overrides.
    #[cfg(test)]
    pub(crate) fn new(wm_mod: StageModKey, config: KeybindConfig) -> Self {
        Self { wm_mod, config }
    }

    /// Active primary WM modifier (`--stage-mod`).
    #[must_use]
    pub const fn wm_mod(&self) -> StageModKey {
        self.wm_mod
    }

    /// Atomically replace both the active primary WM modifier and sparse overrides.
    pub fn set_wm_mod_and_config(&mut self, wm_mod: StageModKey, config: KeybindConfig) {
        self.wm_mod = wm_mod;
        self.config = config;
    }

    /// Resolve effective primary WM modifier given an optional boot-time CLI override and live
    /// config: explicit CLI `--stage-mod` wins while active, else `config.wm_mod`, else `Super`.
    #[must_use]
    pub const fn resolve_wm_mod(
        cli_override: Option<StageModKey>,
        config_wm_mod: Option<StageModKey>,
    ) -> StageModKey {
        match cli_override {
            Some(m) => m,
            None => match config_wm_mod {
                Some(m) => m,
                None => StageModKey::Super,
            },
        }
    }

    /// Whether `action` has an explicit user override differing from built-in default.
    #[must_use]
    pub fn is_customized(&self, action: KeybindAction) -> bool {
        self.config.overrides.contains_key(&action)
    }

    /// Primary active chord for `action` (`None` if unbound).
    #[must_use]
    pub fn primary_chord(&self, action: KeybindAction) -> Option<KeyChord> {
        match self.config.overrides.get(&action) {
            Some(over) => *over,
            None => action.default_chord(self.wm_mod),
        }
    }

    /// Active secondary default alias chords for `action` (only active when `action` is not overridden).
    #[must_use]
    pub fn alias_chords(&self, action: KeybindAction) -> Vec<KeyChord> {
        if self.config.overrides.contains_key(&action) {
            Vec::new()
        } else {
            action
                .default_aliases(self.wm_mod)
                .into_iter()
                .flatten()
                .collect()
        }
    }

    /// Display string for `action`'s current binding (`"Unbound"` if none).
    #[must_use]
    pub fn display_for(&self, action: KeybindAction) -> String {
        self.primary_chord(action)
            .map_or_else(|| "Unbound".to_owned(), KeyChord::format_display)
    }

    /// Effective local release chord while input capture is active.
    ///
    /// Returns the user's configured `ToggleInputCapture` chord when bound, or falls back to the
    /// built-in default (`Ctrl+Alt+Super+Backspace`) whenever `overrides.toggle_input_capture` is
    /// unbound (`None`), guaranteeing there is always a local escape hatch out of capture.
    #[must_use]
    pub fn effective_capture_release_chord(&self) -> KeyChord {
        self.primary_chord(KeybindAction::ToggleInputCapture)
            .or_else(|| {
                KeybindAction::ToggleInputCapture
                    .default_chord_for_os(self.wm_mod, cfg!(target_os = "macos"))
            })
            .unwrap_or(KeyChord {
                code: KeyCode::Backspace,
                ctrl: true,
                alt: true,
                shift: false,
                super_key: true,
            })
    }

    /// Display string for a [`HostKeyCommand`]'s current primary shortcut (for palette hints).
    #[must_use]
    pub fn shortcut_hint_for_command(&self, cmd: &HostKeyCommand) -> Option<String> {
        let action = KeybindAction::from_host_command(cmd)?;
        Some(
            self.primary_chord(action)
                .map_or_else(String::new, KeyChord::format_display),
        )
    }

    /// Look up the [`KeybindAction`] triggered by `(code, mods)`.
    ///
    /// Priority: explicit user overrides -> default primary chords -> default aliases.
    #[must_use]
    pub fn lookup(&self, code: KeyCode, mods: Modifiers) -> Option<KeybindAction> {
        if is_modifier_keycode(code) {
            return None;
        }
        // 1. Explicit user overrides take precedence over built-in defaults and aliases.
        for action in KeybindAction::ALL {
            if let Some(Some(chord)) = self.config.overrides.get(&action) {
                if chord.matches(code, mods) {
                    return Some(action);
                }
            }
        }
        // 2. Built-in primary defaults for non-overridden actions.
        for action in KeybindAction::ALL {
            if self.config.overrides.contains_key(&action) {
                continue;
            }
            if let Some(chord) = action.default_chord(self.wm_mod) {
                if chord.matches(code, mods) {
                    return Some(action);
                }
            }
        }
        // 3. Built-in aliases for non-overridden actions.
        for action in KeybindAction::ALL {
            if self.config.overrides.contains_key(&action) {
                continue;
            }
            for alias in action.default_aliases(self.wm_mod).into_iter().flatten() {
                if alias.matches(code, mods) {
                    return Some(action);
                }
            }
        }
        None
    }

    /// Look up the [`HostKeyCommand`] triggered by `(code, mods)`.
    #[must_use]
    pub fn lookup_command(&self, code: KeyCode, mods: Modifiers) -> Option<HostKeyCommand> {
        self.lookup(code, mods).map(KeybindAction::to_host_command)
    }

    /// Return any OTHER actions whose active primary chord equals `action`'s active primary chord.
    #[must_use]
    pub fn conflicts_for(&self, action: KeybindAction) -> Vec<KeybindAction> {
        let Some(target) = self.primary_chord(action) else {
            return Vec::new();
        };
        KeybindAction::ALL
            .into_iter()
            .filter(|&other| other != action && self.primary_chord(other) == Some(target))
            .collect()
    }

    /// Return all actions whose active primary chord equals `chord` (excluding `ignore`).
    #[must_use]
    pub fn actions_bound_to(
        &self,
        chord: KeyChord,
        ignore: Option<KeybindAction>,
    ) -> Vec<KeybindAction> {
        KeybindAction::ALL
            .into_iter()
            .filter(|&a| Some(a) != ignore && self.primary_chord(a) == Some(chord))
            .collect()
    }
}
