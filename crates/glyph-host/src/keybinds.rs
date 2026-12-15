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
use winit::keyboard::{Key, KeyCode, NamedKey};

use crate::input::HostKeyCommand;
use crate::StageModKey;

/// Stable bindable Stage action identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeybindAction {
    FocusLeft,
    FocusRight,
    FocusUp,
    FocusDown,
    MoveLeft,
    MoveRight,
    MoveUp,
    MoveDown,
    ConsumeOrExpelLeft,
    ConsumeOrExpelRight,
    CycleWidthForward,
    CycleWidthBackward,
    ToggleFullWidth,
    ToggleFloating,
    ToggleTabbed,
    ToggleFullscreen,
    CloseFocused,
    KillFocused,
    TogglePalette,
    ToggleSettings,
    ToggleDock,
    ToggleMinimap,
    TogglePerfHud,
    ToggleProjection,
    ToggleOverview,
    ToggleFitAllOverview,
    ResetCamera,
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
    pub const ALL: [Self; 42] = [
        Self::FocusLeft,
        Self::FocusRight,
        Self::FocusUp,
        Self::FocusDown,
        Self::MoveLeft,
        Self::MoveRight,
        Self::MoveUp,
        Self::MoveDown,
        Self::ConsumeOrExpelLeft,
        Self::ConsumeOrExpelRight,
        Self::CycleWidthForward,
        Self::CycleWidthBackward,
        Self::ToggleFullWidth,
        Self::ToggleFloating,
        Self::ToggleTabbed,
        Self::ToggleFullscreen,
        Self::CloseFocused,
        Self::KillFocused,
        Self::TogglePalette,
        Self::ToggleSettings,
        Self::ToggleDock,
        Self::ToggleMinimap,
        Self::TogglePerfHud,
        Self::ToggleProjection,
        Self::ToggleOverview,
        Self::ToggleFitAllOverview,
        Self::ResetCamera,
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
            Self::MoveLeft => "move_left",
            Self::MoveRight => "move_right",
            Self::MoveUp => "move_up",
            Self::MoveDown => "move_down",
            Self::ConsumeOrExpelLeft => "consume_or_expel_left",
            Self::ConsumeOrExpelRight => "consume_or_expel_right",
            Self::CycleWidthForward => "cycle_width_forward",
            Self::CycleWidthBackward => "cycle_width_backward",
            Self::ToggleFullWidth => "toggle_full_width",
            Self::ToggleFloating => "toggle_floating",
            Self::ToggleTabbed => "toggle_tabbed",
            Self::ToggleFullscreen => "toggle_fullscreen",
            Self::CloseFocused => "close_focused",
            Self::KillFocused => "kill_focused",
            Self::TogglePalette => "toggle_palette",
            Self::ToggleSettings => "toggle_settings",
            Self::ToggleDock => "toggle_dock",
            Self::ToggleMinimap => "toggle_minimap",
            Self::TogglePerfHud => "toggle_perf_hud",
            Self::ToggleProjection => "toggle_projection",
            Self::ToggleOverview => "toggle_overview",
            Self::ToggleFitAllOverview => "toggle_fit_all_overview",
            Self::ResetCamera => "reset_camera",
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
            Self::MoveLeft => "Move Window Left",
            Self::MoveRight => "Move Window Right",
            Self::MoveUp => "Move Window Up",
            Self::MoveDown => "Move Window Down",
            Self::ConsumeOrExpelLeft => "Consume / Expel Left",
            Self::ConsumeOrExpelRight => "Consume / Expel Right",
            Self::CycleWidthForward => "Cycle Column Width (Next)",
            Self::CycleWidthBackward => "Cycle Column Width (Prev)",
            Self::ToggleFullWidth => "Toggle Full Width",
            Self::ToggleFloating => "Toggle Floating",
            Self::ToggleTabbed => "Toggle Tabbed Column",
            Self::ToggleFullscreen => "Toggle Fullscreen",
            Self::CloseFocused => "Close Focused Window",
            Self::KillFocused => "Kill Focused (Permanent)",
            Self::TogglePalette => "Toggle Command Palette",
            Self::ToggleSettings => "Toggle Settings Window",
            Self::ToggleDock => "Toggle Dock Sidebar",
            Self::ToggleMinimap => "Toggle Minimap",
            Self::TogglePerfHud => "Toggle Perf HUD",
            Self::ToggleProjection => "Toggle 3D Perspective",
            Self::ToggleOverview => "Toggle Overview",
            Self::ToggleFitAllOverview => "Fit-All Overview",
            Self::ResetCamera => "Reset Camera",
            Self::AddOutputWindow => "Open Second Output",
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
            Self::MoveLeft => "Move the focused window or column left",
            Self::MoveRight => "Move the focused window or column right",
            Self::MoveUp => "Move the focused window up",
            Self::MoveDown => "Move the focused window down",
            Self::ConsumeOrExpelLeft => "Pull neighbor into column or expel window left",
            Self::ConsumeOrExpelRight => "Pull neighbor into column or expel window right",
            Self::CycleWidthForward => "Advance focused column to the next width preset",
            Self::CycleWidthBackward => "Step focused column to the previous width preset",
            Self::ToggleFullWidth => "Toggle full viewport width on the focused column",
            Self::ToggleFloating => "Switch focused window between tiled and floating",
            Self::ToggleTabbed => "Switch focused column between stacked and tabbed mode",
            Self::ToggleFullscreen => "Toggle fullscreen presentation for focused window",
            Self::CloseFocused => "Hide focused terminal (keeps PTY running) or close window",
            Self::KillFocused => {
                "Press twice within 3s to permanently kill focused terminal or app"
            }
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
            Self::FocusLeft | Self::FocusRight | Self::FocusUp | Self::FocusDown => "Navigation",
            Self::MoveLeft
            | Self::MoveRight
            | Self::MoveUp
            | Self::MoveDown
            | Self::ConsumeOrExpelLeft
            | Self::ConsumeOrExpelRight
            | Self::CycleWidthForward
            | Self::CycleWidthBackward
            | Self::ToggleFullWidth
            | Self::ToggleFloating
            | Self::ToggleTabbed
            | Self::ToggleFullscreen
            | Self::CloseFocused
            | Self::KillFocused => "Window",
            Self::TogglePalette
            | Self::ToggleSettings
            | Self::ToggleDock
            | Self::ToggleMinimap
            | Self::TogglePerfHud
            | Self::ToggleProjection
            | Self::ToggleOverview
            | Self::ToggleFitAllOverview
            | Self::ResetCamera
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
            Self::MoveLeft => HostKeyCommand::Wm(WmAction::MoveDir(Direction::Left)),
            Self::MoveRight => HostKeyCommand::Wm(WmAction::MoveDir(Direction::Right)),
            Self::MoveUp => HostKeyCommand::Wm(WmAction::MoveDir(Direction::Up)),
            Self::MoveDown => HostKeyCommand::Wm(WmAction::MoveDir(Direction::Down)),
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
            Self::ToggleFullscreen => HostKeyCommand::Wm(WmAction::ToggleFullscreen),
            Self::CloseFocused => HostKeyCommand::Wm(WmAction::CloseFocused),
            Self::KillFocused => HostKeyCommand::KillFocused,
            Self::TogglePalette => HostKeyCommand::TogglePalette,
            Self::ToggleSettings => HostKeyCommand::ToggleSettings,
            Self::ToggleDock => HostKeyCommand::ToggleDock,
            Self::ToggleMinimap => HostKeyCommand::ToggleMinimap,
            Self::TogglePerfHud => HostKeyCommand::TogglePerfHud,
            Self::ToggleProjection => HostKeyCommand::Wm(WmAction::ToggleProjection),
            Self::ToggleOverview => HostKeyCommand::Wm(WmAction::ToggleOverview),
            Self::ToggleFitAllOverview => HostKeyCommand::Wm(WmAction::ToggleFitAllOverview),
            Self::ResetCamera => HostKeyCommand::ResetCamera,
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
        let (code, shift) = match self {
            Self::FocusLeft => (KeyCode::ArrowLeft, false),
            Self::FocusRight => (KeyCode::ArrowRight, false),
            Self::FocusUp => (KeyCode::ArrowUp, false),
            Self::FocusDown => (KeyCode::ArrowDown, false),
            Self::MoveLeft => (KeyCode::ArrowLeft, true),
            Self::MoveRight => (KeyCode::ArrowRight, true),
            Self::MoveUp => (KeyCode::ArrowUp, true),
            Self::MoveDown => (KeyCode::ArrowDown, true),
            Self::ConsumeOrExpelLeft => (KeyCode::BracketLeft, false),
            Self::ConsumeOrExpelRight => (KeyCode::BracketRight, false),
            Self::CycleWidthForward => (KeyCode::KeyR, false),
            Self::CycleWidthBackward => (KeyCode::KeyR, true),
            Self::ToggleFullWidth => (KeyCode::KeyF, false),
            Self::ToggleFloating => (KeyCode::KeyF, true),
            Self::ToggleTabbed => (KeyCode::KeyE, false),
            Self::ToggleFullscreen => (KeyCode::Enter, false),
            Self::CloseFocused => (KeyCode::KeyW, false),
            Self::KillFocused => (KeyCode::KeyX, false),
            Self::TogglePalette => (KeyCode::KeyK, false),
            Self::ToggleSettings => (KeyCode::Comma, false),
            Self::ToggleDock => (KeyCode::KeyB, false),
            Self::ToggleMinimap => (KeyCode::KeyM, false),
            Self::TogglePerfHud => (KeyCode::F1, false),
            Self::ToggleProjection => (KeyCode::Digit3, false),
            Self::ToggleOverview => (KeyCode::KeyO, false),
            Self::ToggleFitAllOverview => (KeyCode::KeyG, false),
            Self::ResetCamera => (KeyCode::Digit0, false),
            Self::AddOutputWindow => (KeyCode::KeyO, true),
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

    /// Secondary built-in alias chord active while the user has not overridden this action.
    #[must_use]
    pub const fn default_alias(self, wm_mod: StageModKey) -> Option<KeyChord> {
        let code = match self {
            Self::ToggleFloating => KeyCode::KeyV,
            Self::ToggleProjection => KeyCode::KeyP,
            Self::TogglePalette => KeyCode::Space,
            Self::SpawnTerminal => KeyCode::KeyN,
            Self::ToggleDock => KeyCode::Backslash,
            _ => return None,
        };
        Some(KeyChord::with_wm_mod(code, wm_mod, false))
    }
}

/// Whether `code` is a standalone physical modifier key (not valid as a chord trigger key).
#[must_use]
pub const fn is_modifier_keycode(code: KeyCode) -> bool {
    matches!(
        code,
        KeyCode::ShiftLeft
            | KeyCode::ShiftRight
            | KeyCode::ControlLeft
            | KeyCode::ControlRight
            | KeyCode::AltLeft
            | KeyCode::AltRight
            | KeyCode::SuperLeft
            | KeyCode::SuperRight
    )
}

/// Whether `code` is a valid, round-trip-serializable non-modifier Stage keybinding trigger.
#[must_use]
pub fn is_supported_keycode(code: KeyCode) -> bool {
    !is_modifier_keycode(code) && parse_keycode_name(&keycode_display_name(code)) == Some(code)
}

/// Complete keybinding chord combining any subset of `(Ctrl, Alt, Shift, Super)` with a physical
/// non-modifier [`KeyCode`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KeyChord {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub super_key: bool,
    pub code: KeyCode,
}

impl KeyChord {
    /// Construct a validated [`KeyChord`], rejecting standalone modifier keys and any key code
    /// that cannot round-trip cleanly through [`keycode_display_name`] / [`parse_keycode_name`].
    pub fn new(code: KeyCode, mods: Modifiers) -> Result<Self, String> {
        if is_modifier_keycode(code) {
            return Err(format!(
                "modifier key '{code:?}' cannot be used alone as a keybinding trigger"
            ));
        }
        if parse_keycode_name(&keycode_display_name(code)) != Some(code) {
            return Err(format!(
                "key '{code:?}' is not supported as a Stage keybinding trigger"
            ));
        }
        Ok(Self {
            ctrl: mods.ctrl,
            alt: mods.alt,
            shift: mods.shift,
            super_key: mods.super_key,
            code,
        })
    }

    /// Construct a chord using the host's primary WM modifier (`Super` or `Ctrl+Alt`) plus `shift`.
    #[must_use]
    pub const fn with_wm_mod(code: KeyCode, wm_mod: StageModKey, shift: bool) -> Self {
        match wm_mod {
            StageModKey::Super => Self {
                ctrl: false,
                alt: false,
                shift,
                super_key: true,
                code,
            },
            StageModKey::CtrlAlt => Self {
                ctrl: true,
                alt: true,
                shift,
                super_key: false,
                code,
            },
        }
    }

    /// Modifier flags carried by this chord.
    #[must_use]
    pub const fn modifiers(self) -> Modifiers {
        Modifiers {
            shift: self.shift,
            ctrl: self.ctrl,
            alt: self.alt,
            super_key: self.super_key,
        }
    }

    /// Whether a live `(code, mods)` keypress matches this chord exactly.
    #[must_use]
    pub const fn matches(self, code: KeyCode, mods: Modifiers) -> bool {
        self.code as u32 == code as u32
            && self.ctrl == mods.ctrl
            && self.alt == mods.alt
            && self.shift == mods.shift
            && self.super_key == mods.super_key
    }

    /// Platform-appropriate ASCII display label for the `Super`/`Cmd` modifier key
    /// (`"Cmd"` on macOS, `"Super"` on Linux and other platforms).
    #[must_use]
    pub const fn super_label_for_macos(is_macos: bool) -> &'static str {
        if is_macos {
            "Cmd"
        } else {
            "Super"
        }
    }

    /// Canonical portable serialization format (`"Ctrl+Alt+Shift+Super+K"`, always `"Super"`
    /// regardless of host OS so saved `stage.json` files stay portable across Linux and macOS).
    #[must_use]
    pub fn format_canonical(self) -> String {
        self.format_display_for(false)
    }

    /// Human-readable formatting for a specific platform (`"Cmd+T"` on macOS, `"Super+T"`
    /// elsewhere).
    #[must_use]
    pub fn format_display_for(self, is_macos: bool) -> String {
        let mut parts: Vec<String> = Vec::with_capacity(5);
        if self.ctrl {
            parts.push("Ctrl".to_owned());
        }
        if self.alt {
            parts.push("Alt".to_owned());
        }
        if self.shift {
            parts.push("Shift".to_owned());
        }
        if self.super_key {
            parts.push(Self::super_label_for_macos(is_macos).to_owned());
        }
        parts.push(keycode_display_name(self.code));
        parts.join("+")
    }

    /// Human-readable formatting for the current OS (`"Cmd+T"` on macOS, `"Super+T"` elsewhere).
    #[must_use]
    pub fn format_display(self) -> String {
        self.format_display_for(cfg!(target_os = "macos"))
    }

    /// Parse a chord string such as `"Super+,"`, `"Ctrl+Alt+Shift+F"`, `"Ctrl+Super+K"`, or `"F12"`.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("keybinding chord cannot be empty".to_owned());
        }
        let tokens: Vec<&str> = trimmed.split('+').map(str::trim).collect();
        if tokens.iter().any(|t| t.is_empty()) {
            return Err(format!("malformed keybinding chord '{raw}'"));
        }
        let Some((key_tok, mod_toks)) = tokens.split_last() else {
            return Err(format!("malformed keybinding chord '{raw}'"));
        };
        let mut mods = Modifiers::default();
        for tok in mod_toks {
            match tok.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => {
                    if mods.ctrl {
                        return Err(format!("duplicate Ctrl modifier in '{raw}'"));
                    }
                    mods.ctrl = true;
                }
                "alt" | "option" | "opt" => {
                    if mods.alt {
                        return Err(format!("duplicate Alt modifier in '{raw}'"));
                    }
                    mods.alt = true;
                }
                "shift" => {
                    if mods.shift {
                        return Err(format!("duplicate Shift modifier in '{raw}'"));
                    }
                    mods.shift = true;
                }
                "super" | "meta" | "cmd" | "command" | "logo" | "win" => {
                    if mods.super_key {
                        return Err(format!("duplicate Super modifier in '{raw}'"));
                    }
                    mods.super_key = true;
                }
                other => {
                    return Err(format!(
                        "unknown modifier '{other}' in keybinding chord '{raw}'"
                    ));
                }
            }
        }
        let code = parse_keycode_name(key_tok)
            .ok_or_else(|| format!("unknown key '{key_tok}' in keybinding chord '{raw}'"))?;
        Self::new(code, mods)
    }
}

impl fmt::Display for KeyChord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format_display())
    }
}

impl FromStr for KeyChord {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for KeyChord {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.format_canonical())
    }
}

impl<'de> Deserialize<'de> for KeyChord {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// Human-readable display label for a physical [`KeyCode`].
#[must_use]
pub fn keycode_display_name(code: KeyCode) -> String {
    match code {
        KeyCode::KeyA => "A",
        KeyCode::KeyB => "B",
        KeyCode::KeyC => "C",
        KeyCode::KeyD => "D",
        KeyCode::KeyE => "E",
        KeyCode::KeyF => "F",
        KeyCode::KeyG => "G",
        KeyCode::KeyH => "H",
        KeyCode::KeyI => "I",
        KeyCode::KeyJ => "J",
        KeyCode::KeyK => "K",
        KeyCode::KeyL => "L",
        KeyCode::KeyM => "M",
        KeyCode::KeyN => "N",
        KeyCode::KeyO => "O",
        KeyCode::KeyP => "P",
        KeyCode::KeyQ => "Q",
        KeyCode::KeyR => "R",
        KeyCode::KeyS => "S",
        KeyCode::KeyT => "T",
        KeyCode::KeyU => "U",
        KeyCode::KeyV => "V",
        KeyCode::KeyW => "W",
        KeyCode::KeyX => "X",
        KeyCode::KeyY => "Y",
        KeyCode::KeyZ => "Z",
        KeyCode::Digit0 => "0",
        KeyCode::Digit1 => "1",
        KeyCode::Digit2 => "2",
        KeyCode::Digit3 => "3",
        KeyCode::Digit4 => "4",
        KeyCode::Digit5 => "5",
        KeyCode::Digit6 => "6",
        KeyCode::Digit7 => "7",
        KeyCode::Digit8 => "8",
        KeyCode::Digit9 => "9",
        KeyCode::ArrowLeft => "Left",
        KeyCode::ArrowRight => "Right",
        KeyCode::ArrowUp => "Up",
        KeyCode::ArrowDown => "Down",
        KeyCode::BracketLeft => "[",
        KeyCode::BracketRight => "]",
        KeyCode::Backslash => "\\",
        KeyCode::Slash => "/",
        KeyCode::Comma => ",",
        KeyCode::Period => ".",
        KeyCode::Semicolon => ";",
        KeyCode::Quote => "'",
        KeyCode::Minus => "-",
        KeyCode::Equal => "=",
        KeyCode::Backquote => "`",
        KeyCode::Space => "Space",
        KeyCode::Enter => "Enter",
        KeyCode::Tab => "Tab",
        KeyCode::Backspace => "Backspace",
        KeyCode::Delete => "Delete",
        KeyCode::Insert => "Insert",
        KeyCode::Home => "Home",
        KeyCode::End => "End",
        KeyCode::PageUp => "PageUp",
        KeyCode::PageDown => "PageDown",
        KeyCode::Escape => "Escape",
        KeyCode::F1 => "F1",
        KeyCode::F2 => "F2",
        KeyCode::F3 => "F3",
        KeyCode::F4 => "F4",
        KeyCode::F5 => "F5",
        KeyCode::F6 => "F6",
        KeyCode::F7 => "F7",
        KeyCode::F8 => "F8",
        KeyCode::F9 => "F9",
        KeyCode::F10 => "F10",
        KeyCode::F11 => "F11",
        KeyCode::F12 => "F12",
        KeyCode::F13 => "F13",
        KeyCode::F14 => "F14",
        KeyCode::F15 => "F15",
        KeyCode::F16 => "F16",
        KeyCode::F17 => "F17",
        KeyCode::F18 => "F18",
        KeyCode::F19 => "F19",
        KeyCode::F20 => "F20",
        KeyCode::F21 => "F21",
        KeyCode::F22 => "F22",
        KeyCode::F23 => "F23",
        KeyCode::F24 => "F24",
        KeyCode::Numpad0 => "Numpad0",
        KeyCode::Numpad1 => "Numpad1",
        KeyCode::Numpad2 => "Numpad2",
        KeyCode::Numpad3 => "Numpad3",
        KeyCode::Numpad4 => "Numpad4",
        KeyCode::Numpad5 => "Numpad5",
        KeyCode::Numpad6 => "Numpad6",
        KeyCode::Numpad7 => "Numpad7",
        KeyCode::Numpad8 => "Numpad8",
        KeyCode::Numpad9 => "Numpad9",
        KeyCode::NumpadEnter => "NumpadEnter",
        KeyCode::NumpadAdd => "NumpadAdd",
        KeyCode::NumpadSubtract => "NumpadSubtract",
        KeyCode::NumpadMultiply => "NumpadMultiply",
        KeyCode::NumpadDivide => "NumpadDivide",
        KeyCode::NumpadDecimal => "NumpadDecimal",
        KeyCode::NumpadEqual => "NumpadEqual",
        KeyCode::NumpadComma => "NumpadComma",
        KeyCode::PrintScreen => "PrintScreen",
        KeyCode::ScrollLock => "ScrollLock",
        KeyCode::Pause => "Pause",
        KeyCode::CapsLock => "CapsLock",
        KeyCode::NumLock => "NumLock",
        KeyCode::IntlBackslash => "IntlBackslash",
        KeyCode::IntlRo => "IntlRo",
        KeyCode::IntlYen => "IntlYen",
        KeyCode::ContextMenu => "ContextMenu",
        other => return format!("{other:?}"),
    }
    .to_owned()
}

/// Parse a physical [`KeyCode`] from either its display symbol (`"["`, `","`, `"Left"`, `"A"`)
/// or its canonical `winit::keyboard::KeyCode` name (`"BracketLeft"`, `"Comma"`, `"KeyA"`).
#[must_use]
pub fn parse_keycode_name(raw: &str) -> Option<KeyCode> {
    let trimmed = raw.trim();
    match trimmed {
        "[" => return Some(KeyCode::BracketLeft),
        "]" => return Some(KeyCode::BracketRight),
        "\\" => return Some(KeyCode::Backslash),
        "/" => return Some(KeyCode::Slash),
        "," => return Some(KeyCode::Comma),
        "." => return Some(KeyCode::Period),
        ";" => return Some(KeyCode::Semicolon),
        "'" => return Some(KeyCode::Quote),
        "-" => return Some(KeyCode::Minus),
        "=" => return Some(KeyCode::Equal),
        "`" => return Some(KeyCode::Backquote),
        _ => {}
    }
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "a" | "keya" => Some(KeyCode::KeyA),
        "b" | "keyb" => Some(KeyCode::KeyB),
        "c" | "keyc" => Some(KeyCode::KeyC),
        "d" | "keyd" => Some(KeyCode::KeyD),
        "e" | "keye" => Some(KeyCode::KeyE),
        "f" | "keyf" => Some(KeyCode::KeyF),
        "g" | "keyg" => Some(KeyCode::KeyG),
        "h" | "keyh" => Some(KeyCode::KeyH),
        "i" | "keyi" => Some(KeyCode::KeyI),
        "j" | "keyj" => Some(KeyCode::KeyJ),
        "k" | "keyk" => Some(KeyCode::KeyK),
        "l" | "keyl" => Some(KeyCode::KeyL),
        "m" | "keym" => Some(KeyCode::KeyM),
        "n" | "keyn" => Some(KeyCode::KeyN),
        "o" | "keyo" => Some(KeyCode::KeyO),
        "p" | "keyp" => Some(KeyCode::KeyP),
        "q" | "keyq" => Some(KeyCode::KeyQ),
        "r" | "keyr" => Some(KeyCode::KeyR),
        "s" | "keys" => Some(KeyCode::KeyS),
        "t" | "keyt" => Some(KeyCode::KeyT),
        "u" | "keyu" => Some(KeyCode::KeyU),
        "v" | "keyv" => Some(KeyCode::KeyV),
        "w" | "keyw" => Some(KeyCode::KeyW),
        "x" | "keyx" => Some(KeyCode::KeyX),
        "y" | "keyy" => Some(KeyCode::KeyY),
        "z" | "keyz" => Some(KeyCode::KeyZ),
        "0" | "digit0" => Some(KeyCode::Digit0),
        "1" | "digit1" => Some(KeyCode::Digit1),
        "2" | "digit2" => Some(KeyCode::Digit2),
        "3" | "digit3" => Some(KeyCode::Digit3),
        "4" | "digit4" => Some(KeyCode::Digit4),
        "5" | "digit5" => Some(KeyCode::Digit5),
        "6" | "digit6" => Some(KeyCode::Digit6),
        "7" | "digit7" => Some(KeyCode::Digit7),
        "8" | "digit8" => Some(KeyCode::Digit8),
        "9" | "digit9" => Some(KeyCode::Digit9),
        "left" | "arrowleft" => Some(KeyCode::ArrowLeft),
        "right" | "arrowright" => Some(KeyCode::ArrowRight),
        "up" | "arrowup" => Some(KeyCode::ArrowUp),
        "down" | "arrowdown" => Some(KeyCode::ArrowDown),
        "bracketleft" | "lbracket" => Some(KeyCode::BracketLeft),
        "bracketright" | "rbracket" => Some(KeyCode::BracketRight),
        "backslash" => Some(KeyCode::Backslash),
        "slash" => Some(KeyCode::Slash),
        "comma" => Some(KeyCode::Comma),
        "period" => Some(KeyCode::Period),
        "semicolon" => Some(KeyCode::Semicolon),
        "quote" | "apostrophe" => Some(KeyCode::Quote),
        "minus" => Some(KeyCode::Minus),
        "equal" | "equals" => Some(KeyCode::Equal),
        "backquote" | "grave" => Some(KeyCode::Backquote),
        "space" => Some(KeyCode::Space),
        "enter" | "return" => Some(KeyCode::Enter),
        "tab" => Some(KeyCode::Tab),
        "backspace" => Some(KeyCode::Backspace),
        "delete" | "del" => Some(KeyCode::Delete),
        "insert" | "ins" => Some(KeyCode::Insert),
        "home" => Some(KeyCode::Home),
        "end" => Some(KeyCode::End),
        "pageup" | "pgup" => Some(KeyCode::PageUp),
        "pagedown" | "pgdn" => Some(KeyCode::PageDown),
        "escape" | "esc" => Some(KeyCode::Escape),
        "f1" => Some(KeyCode::F1),
        "f2" => Some(KeyCode::F2),
        "f3" => Some(KeyCode::F3),
        "f4" => Some(KeyCode::F4),
        "f5" => Some(KeyCode::F5),
        "f6" => Some(KeyCode::F6),
        "f7" => Some(KeyCode::F7),
        "f8" => Some(KeyCode::F8),
        "f9" => Some(KeyCode::F9),
        "f10" => Some(KeyCode::F10),
        "f11" => Some(KeyCode::F11),
        "f12" => Some(KeyCode::F12),
        "f13" => Some(KeyCode::F13),
        "f14" => Some(KeyCode::F14),
        "f15" => Some(KeyCode::F15),
        "f16" => Some(KeyCode::F16),
        "f17" => Some(KeyCode::F17),
        "f18" => Some(KeyCode::F18),
        "f19" => Some(KeyCode::F19),
        "f20" => Some(KeyCode::F20),
        "f21" => Some(KeyCode::F21),
        "f22" => Some(KeyCode::F22),
        "f23" => Some(KeyCode::F23),
        "f24" => Some(KeyCode::F24),
        "numpad0" => Some(KeyCode::Numpad0),
        "numpad1" => Some(KeyCode::Numpad1),
        "numpad2" => Some(KeyCode::Numpad2),
        "numpad3" => Some(KeyCode::Numpad3),
        "numpad4" => Some(KeyCode::Numpad4),
        "numpad5" => Some(KeyCode::Numpad5),
        "numpad6" => Some(KeyCode::Numpad6),
        "numpad7" => Some(KeyCode::Numpad7),
        "numpad8" => Some(KeyCode::Numpad8),
        "numpad9" => Some(KeyCode::Numpad9),
        "numpadenter" => Some(KeyCode::NumpadEnter),
        "numpadadd" | "plus" => Some(KeyCode::NumpadAdd),
        "numpadsubtract" => Some(KeyCode::NumpadSubtract),
        "numpadmultiply" => Some(KeyCode::NumpadMultiply),
        "numpaddivide" => Some(KeyCode::NumpadDivide),
        "numpaddecimal" => Some(KeyCode::NumpadDecimal),
        "numpadequal" => Some(KeyCode::NumpadEqual),
        "numpadcomma" => Some(KeyCode::NumpadComma),
        "printscreen" => Some(KeyCode::PrintScreen),
        "scrolllock" => Some(KeyCode::ScrollLock),
        "pause" => Some(KeyCode::Pause),
        "capslock" => Some(KeyCode::CapsLock),
        "numlock" => Some(KeyCode::NumLock),
        "intlbackslash" => Some(KeyCode::IntlBackslash),
        "intlro" => Some(KeyCode::IntlRo),
        "intlyen" => Some(KeyCode::IntlYen),
        "contextmenu" | "menu" => Some(KeyCode::ContextMenu),
        _ => None,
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
    #[must_use]
    pub fn new(wm_mod: StageModKey, config: KeybindConfig) -> Self {
        Self { wm_mod, config }
    }

    /// Active primary WM modifier (`--stage-mod`).
    #[must_use]
    pub const fn wm_mod(&self) -> StageModKey {
        self.wm_mod
    }

    /// Current sparse override config.
    #[must_use]
    pub fn config(&self) -> &KeybindConfig {
        &self.config
    }

    /// Replace the active keybinding override config.
    pub fn set_config(&mut self, config: KeybindConfig) {
        self.config = config;
    }

    /// Replace the active primary WM modifier live (re-evaluating all built-in defaults).
    pub fn set_wm_mod(&mut self, wm_mod: StageModKey) {
        self.wm_mod = wm_mod;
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

    /// Active secondary default alias for `action` (only active when `action` is not overridden).
    #[must_use]
    pub fn alias_chord(&self, action: KeybindAction) -> Option<KeyChord> {
        if self.config.overrides.contains_key(&action) {
            None
        } else {
            action.default_alias(self.wm_mod)
        }
    }

    /// Display string for `action`'s current binding (`"Unbound"` if none).
    #[must_use]
    pub fn display_for(&self, action: KeybindAction) -> String {
        self.primary_chord(action)
            .map_or_else(|| "Unbound".to_owned(), KeyChord::format_display)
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
            if let Some(alias) = action.default_alias(self.wm_mod) {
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

/// Outcome of feeding one keyboard event into [`LiveKeyRecorder`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecorderStep {
    /// Event did not change visible live recording state.
    Ignored,
    /// Held modifiers or preview key changed — redraw the Settings recording indicator live.
    Changed,
    /// User completed the shortcut chord — apply this binding to the target action.
    Committed(KeybindAction, KeyChord),
    /// User pressed bare `Escape` to cancel recording.
    Cancelled,
}

/// Live keybinding recorder tracking currently held modifier keys (`Ctrl`, `Alt`, `Shift`,
/// `Super`/`Meta`) and currently pressed trigger key so users verify every input live.
///
/// Pressing a non-modifier key captures the chord and displays it live while held; releasing
/// either that key or a modifier commits the captured chord cleanly (preventing dropped
/// modifiers when keys release out of order). Bare `Escape` cancels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveKeyRecorder {
    target: KeybindAction,
    winit_mods: Modifiers,
    held_mod_codes: Vec<KeyCode>,
    held_key: Option<KeyCode>,
    captured: Option<KeyChord>,
}

impl LiveKeyRecorder {
    /// Begin recording a new keybinding for `target`, seeded with currently held `initial_mods`.
    #[must_use]
    pub fn start(target: KeybindAction, initial_mods: Modifiers) -> Self {
        Self {
            target,
            winit_mods: initial_mods,
            held_mod_codes: Vec::new(),
            held_key: None,
            captured: None,
        }
    }

    /// Action currently being recorded.
    #[must_use]
    pub const fn target(&self) -> KeybindAction {
        self.target
    }

    /// Captured chord waiting for key release or explicit confirmation, if any.
    #[must_use]
    pub const fn captured(&self) -> Option<KeyChord> {
        self.captured
    }

    /// Currently held physical non-modifier trigger key, if any.
    #[must_use]
    pub const fn held_key(&self) -> Option<KeyCode> {
        self.held_key
    }

    /// Currently held modifiers combining `winit::ModifiersChanged` and live physical modifier keys.
    #[must_use]
    pub fn live_modifiers(&self) -> Modifiers {
        let mut m = self.winit_mods;
        for &c in &self.held_mod_codes {
            match c {
                KeyCode::ControlLeft | KeyCode::ControlRight => m.ctrl = true,
                KeyCode::AltLeft | KeyCode::AltRight => m.alt = true,
                KeyCode::ShiftLeft | KeyCode::ShiftRight => m.shift = true,
                KeyCode::SuperLeft | KeyCode::SuperRight => m.super_key = true,
                _ => {}
            }
        }
        m
    }

    /// Modifiers to highlight in the live recording pills (captured chord mods while a trigger key
    /// is captured, otherwise live currently held modifiers).
    #[must_use]
    pub fn display_modifiers(&self) -> Modifiers {
        self.captured
            .map_or_else(|| self.live_modifiers(), KeyChord::modifiers)
    }

    /// Label for the non-modifier trigger keycap pill (`None` while waiting for a key).
    #[must_use]
    pub fn display_key_label(&self) -> Option<String> {
        self.captured
            .map(|c| keycode_display_name(c.code))
            .or_else(|| self.held_key.map(keycode_display_name))
    }

    /// Live human-readable preview string updated on every modifier and key transition.
    #[must_use]
    pub fn live_preview(&self) -> String {
        self.live_preview_for(cfg!(target_os = "macos"))
    }

    /// Platform-parameterized live preview string (`"Cmd"` on macOS, `"Super"` elsewhere).
    #[must_use]
    pub fn live_preview_for(&self, is_macos: bool) -> String {
        let (mods, key_code) = match self.captured {
            Some(chord) => (chord.modifiers(), Some(chord.code)),
            None => (self.live_modifiers(), self.held_key),
        };
        let mut parts: Vec<String> = Vec::with_capacity(5);
        if mods.ctrl {
            parts.push("Ctrl".to_owned());
        }
        if mods.alt {
            parts.push("Alt".to_owned());
        }
        if mods.shift {
            parts.push("Shift".to_owned());
        }
        if mods.super_key {
            parts.push(KeyChord::super_label_for_macos(is_macos).to_owned());
        }
        if let Some(code) = key_code {
            parts.push(keycode_display_name(code));
            parts.join(" + ")
        } else if parts.is_empty() {
            "Press any key combo (Esc to cancel)".to_owned()
        } else {
            parts.push("...".to_owned());
            parts.join(" + ")
        }
    }

    /// Sync live modifier state from `WindowEvent::ModifiersChanged`.
    /// Returns `true` when the displayed live state changed (caller should redraw).
    pub fn on_modifiers_changed(&mut self, mods: Modifiers) -> bool {
        let prev = self.display_modifiers();
        self.winit_mods = mods;
        // Prune physical modifier codes whose modifier bit was cleared by the OS/seat.
        self.held_mod_codes.retain(|&c| match c {
            KeyCode::ControlLeft | KeyCode::ControlRight => mods.ctrl,
            KeyCode::AltLeft | KeyCode::AltRight => mods.alt,
            KeyCode::ShiftLeft | KeyCode::ShiftRight => mods.shift,
            KeyCode::SuperLeft | KeyCode::SuperRight => mods.super_key,
            _ => false,
        });
        self.display_modifiers() != prev
    }

    /// Process one physical + logical keyboard press or release event while recording.
    ///
    /// Live modifier state is tracked via [`LiveKeyRecorder::start`],
    /// [`LiveKeyRecorder::on_modifiers_changed`], and physical modifier press/release transitions
    /// so releasing a modifier before winit emits `ModifiersChanged` never resurrects stale bits.
    pub fn on_key_event(
        &mut self,
        code: Option<KeyCode>,
        logical: &Key,
        pressed: bool,
    ) -> RecorderStep {
        let prev_preview = self.live_preview();
        let prev_mods = self.display_modifiers();

        // Update tracked modifier key codes first because winit can deliver modifier `KeyboardInput`
        // before `ModifiersChanged`.
        let is_mod_key = code.is_some_and(is_modifier_keycode)
            || matches!(
                logical,
                Key::Named(
                    NamedKey::Shift
                        | NamedKey::Control
                        | NamedKey::Alt
                        | NamedKey::Super
                        | NamedKey::Meta
                )
            );

        if is_mod_key {
            if let Some(c) = code {
                if pressed {
                    if !self.held_mod_codes.contains(&c) {
                        self.held_mod_codes.push(c);
                    }
                } else {
                    self.held_mod_codes.retain(|&held| held != c);
                    // Clear the matching `winit_mods` bit when no twin modifier remains held.
                    self.clear_mod_bit_if_unheld(c);
                }
            } else {
                // Logical-only fallback when physical code was Unidentified.
                match logical {
                    Key::Named(NamedKey::Shift) => self.winit_mods.shift = pressed,
                    Key::Named(NamedKey::Control) => self.winit_mods.ctrl = pressed,
                    Key::Named(NamedKey::Alt) => self.winit_mods.alt = pressed,
                    Key::Named(NamedKey::Super | NamedKey::Meta) => {
                        self.winit_mods.super_key = pressed;
                    }
                    _ => {}
                }
            }
            if !pressed {
                if let Some(chord) = self.captured {
                    return RecorderStep::Committed(self.target, chord);
                }
            }
            return if self.live_preview() != prev_preview || self.display_modifiers() != prev_mods {
                RecorderStep::Changed
            } else {
                RecorderStep::Ignored
            };
        }

        let Some(c) = code else {
            return RecorderStep::Ignored;
        };

        if pressed {
            let effective = self.live_modifiers();
            let any_mod = effective.ctrl || effective.alt || effective.shift || effective.super_key;

            // Bare Escape with no modifiers cancels recording cleanly.
            if c == KeyCode::Escape && !any_mod {
                return RecorderStep::Cancelled;
            }
            match KeyChord::new(c, effective) {
                Ok(chord) => {
                    self.held_key = Some(c);
                    self.captured = Some(chord);
                    RecorderStep::Changed
                }
                Err(_) => RecorderStep::Ignored,
            }
        } else {
            if self.held_key == Some(c) {
                self.held_key = None;
            }
            if let Some(chord) = self.captured {
                return RecorderStep::Committed(self.target, chord);
            }
            if self.live_preview() != prev_preview {
                RecorderStep::Changed
            } else {
                RecorderStep::Ignored
            }
        }
    }

    fn clear_mod_bit_if_unheld(&mut self, released: KeyCode) {
        match released {
            KeyCode::ControlLeft | KeyCode::ControlRight
                if !self
                    .held_mod_codes
                    .iter()
                    .any(|c| matches!(c, KeyCode::ControlLeft | KeyCode::ControlRight)) =>
            {
                self.winit_mods.ctrl = false;
            }
            KeyCode::AltLeft | KeyCode::AltRight
                if !self
                    .held_mod_codes
                    .iter()
                    .any(|c| matches!(c, KeyCode::AltLeft | KeyCode::AltRight)) =>
            {
                self.winit_mods.alt = false;
            }
            KeyCode::ShiftLeft | KeyCode::ShiftRight
                if !self
                    .held_mod_codes
                    .iter()
                    .any(|c| matches!(c, KeyCode::ShiftLeft | KeyCode::ShiftRight)) =>
            {
                self.winit_mods.shift = false;
            }
            KeyCode::SuperLeft | KeyCode::SuperRight
                if !self
                    .held_mod_codes
                    .iter()
                    .any(|c| matches!(c, KeyCode::SuperLeft | KeyCode::SuperRight)) =>
            {
                self.winit_mods.super_key = false;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_chord_supports_all_modifiers_and_roundtrips_display_and_json() {
        let cases = [
            (
                KeyChord {
                    ctrl: true,
                    alt: true,
                    shift: true,
                    super_key: true,
                    code: KeyCode::KeyS,
                },
                "Ctrl+Alt+Shift+Super+S",
            ),
            (
                KeyChord {
                    ctrl: false,
                    alt: false,
                    shift: false,
                    super_key: true,
                    code: KeyCode::Comma,
                },
                "Super+,",
            ),
            (
                KeyChord {
                    ctrl: false,
                    alt: false,
                    shift: false,
                    super_key: true,
                    code: KeyCode::Backslash,
                },
                "Super+\\",
            ),
            (
                KeyChord {
                    ctrl: false,
                    alt: false,
                    shift: false,
                    super_key: false,
                    code: KeyCode::F12,
                },
                "F12",
            ),
            (
                KeyChord {
                    ctrl: true,
                    alt: false,
                    shift: true,
                    super_key: false,
                    code: KeyCode::ArrowLeft,
                },
                "Ctrl+Shift+Left",
            ),
            (
                KeyChord {
                    ctrl: false,
                    alt: true,
                    shift: false,
                    super_key: true,
                    code: KeyCode::BracketRight,
                },
                "Alt+Super+]",
            ),
        ];

        for (chord, expected) in cases {
            assert_eq!(chord.format_display(), expected);
            assert_eq!(KeyChord::parse(expected).expect("parse display"), chord);
            let json = serde_json::to_string(&chord).expect("serialize");
            let parsed: KeyChord = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(parsed, chord);
        }

        // Alias spellings (Meta/Cmd/Control/KeyA/ArrowLeft).
        assert_eq!(
            KeyChord::parse("Control+Option+Meta+KeyK").unwrap(),
            KeyChord {
                ctrl: true,
                alt: true,
                shift: false,
                super_key: true,
                code: KeyCode::KeyK,
            }
        );
        // Rejects empty, duplicate modifiers, unknown keys, and standalone modifier keys.
        assert!(KeyChord::parse("").is_err());
        assert!(KeyChord::parse("Ctrl+Ctrl+K").is_err());
        assert!(KeyChord::parse("Hyper+K").is_err());
        assert!(KeyChord::parse("Ctrl+").is_err());
        assert!(KeyChord::new(KeyCode::ControlLeft, Modifiers::default()).is_err());
        assert!(KeyChord::new(KeyCode::SuperLeft, Modifiers::default()).is_err());
    }

    #[test]
    fn registry_defaults_overrides_conflicts_and_reset_work() {
        let mut reg = KeybindRegistry::default_for(StageModKey::Super);
        let super_only = Modifiers {
            super_key: true,
            ..Modifiers::default()
        };
        assert_eq!(
            reg.lookup(KeyCode::Comma, super_only),
            Some(KeybindAction::ToggleSettings)
        );
        assert_eq!(
            reg.lookup(KeyCode::KeyB, super_only),
            Some(KeybindAction::ToggleDock)
        );
        assert_eq!(
            reg.lookup(KeyCode::Backslash, super_only),
            Some(KeybindAction::ToggleDock)
        );
        assert_eq!(
            reg.lookup(KeyCode::KeyT, super_only),
            Some(KeybindAction::SpawnTerminal)
        );
        assert_eq!(
            reg.lookup(KeyCode::KeyN, super_only),
            Some(KeybindAction::SpawnTerminal)
        );
        assert_eq!(
            reg.lookup(KeyCode::KeyE, super_only),
            Some(KeybindAction::ToggleTabbed)
        );
        assert_eq!(
            reg.lookup(
                KeyCode::KeyB,
                Modifiers {
                    super_key: true,
                    shift: true,
                    ..Modifiers::default()
                }
            ),
            Some(KeybindAction::SpawnRepoScene)
        );
        assert_eq!(
            reg.lookup(KeyCode::KeyM, super_only),
            Some(KeybindAction::ToggleMinimap)
        );
        // Default alias still active until overridden.
        assert_eq!(
            reg.lookup(KeyCode::Space, super_only),
            Some(KeybindAction::TogglePalette)
        );
        assert!(reg.conflicts_for(KeybindAction::ToggleDock).is_empty());

        // Override ToggleDock to Ctrl+Shift+D.
        let custom = KeyChord::parse("Ctrl+Shift+D").unwrap();
        let mut cfg = KeybindConfig::default();
        cfg.set_for(KeybindAction::ToggleDock, custom, StageModKey::Super);
        reg.set_config(cfg.clone());
        assert!(reg.is_customized(KeybindAction::ToggleDock));
        assert_eq!(reg.lookup(KeyCode::KeyB, super_only), None);
        assert_eq!(reg.lookup(KeyCode::Backslash, super_only), None);
        assert_eq!(
            reg.lookup(KeyCode::KeyD, custom.modifiers()),
            Some(KeybindAction::ToggleDock)
        );

        // Bind ToggleMinimap to the same chord -> conflict detection reports both ways.
        cfg.set_for(KeybindAction::ToggleMinimap, custom, StageModKey::Super);
        reg.set_config(cfg.clone());
        assert_eq!(
            reg.conflicts_for(KeybindAction::ToggleDock),
            vec![KeybindAction::ToggleMinimap]
        );
        assert_eq!(
            reg.conflicts_for(KeybindAction::ToggleMinimap),
            vec![KeybindAction::ToggleDock]
        );

        // Explicit override on Mod+Space beats TogglePalette's secondary alias Mod+Space.
        let mod_space = KeyChord::with_wm_mod(KeyCode::Space, StageModKey::Super, false);
        cfg.set_for(KeybindAction::ToggleDock, mod_space, StageModKey::Super);
        reg.set_config(cfg.clone());
        assert_eq!(
            reg.lookup(KeyCode::Space, super_only),
            Some(KeybindAction::ToggleDock)
        );

        // Reset restores default cleanly.
        cfg.reset_action(KeybindAction::ToggleDock);
        cfg.reset_action(KeybindAction::ToggleMinimap);
        reg.set_config(cfg);
        assert!(!reg.is_customized(KeybindAction::ToggleDock));
        assert_eq!(
            reg.lookup(KeyCode::KeyB, super_only),
            Some(KeybindAction::ToggleDock)
        );
        assert_eq!(
            reg.lookup(KeyCode::Backslash, super_only),
            Some(KeybindAction::ToggleDock)
        );
    }

    #[test]
    fn live_key_recorder_tracks_held_modifiers_and_key_live_then_commits_on_release() {
        let mut rec = LiveKeyRecorder::start(KeybindAction::ToggleDock, Modifiers::default());
        assert_eq!(rec.live_preview(), "Press any key combo (Esc to cancel)");

        // Hold Ctrl (physical key arrives before ModifiersChanged).
        assert_eq!(
            rec.on_key_event(
                Some(KeyCode::ControlLeft),
                &Key::Named(NamedKey::Control),
                true,
            ),
            RecorderStep::Changed
        );
        assert!(rec.display_modifiers().ctrl);
        assert_eq!(rec.live_preview(), "Ctrl + ...");

        // Hold Super + Alt + Shift via ModifiersChanged & key events.
        assert!(rec.on_modifiers_changed(Modifiers {
            ctrl: true,
            alt: true,
            shift: true,
            super_key: true,
        }));
        assert_eq!(rec.live_preview(), "Ctrl + Alt + Shift + Super + ...");

        // Press D while all 4 modifiers are held -> displayed live before release!
        assert_eq!(
            rec.on_key_event(Some(KeyCode::KeyD), &Key::Character("d".into()), true),
            RecorderStep::Changed
        );
        assert_eq!(rec.live_preview(), "Ctrl + Alt + Shift + Super + D");
        assert_eq!(rec.display_key_label().as_deref(), Some("D"));

        // Release Super BEFORE releasing D -> still commits the full 4-modifier chord!
        assert_eq!(
            rec.on_key_event(
                Some(KeyCode::SuperLeft),
                &Key::Named(NamedKey::Super),
                false,
            ),
            RecorderStep::Committed(
                KeybindAction::ToggleDock,
                KeyChord {
                    ctrl: true,
                    alt: true,
                    shift: true,
                    super_key: true,
                    code: KeyCode::KeyD,
                }
            )
        );
    }

    #[test]
    fn live_key_recorder_escape_cancels_bare_but_binds_with_modifier() {
        let mut rec = LiveKeyRecorder::start(KeybindAction::ToggleSettings, Modifiers::default());
        assert_eq!(
            rec.on_key_event(Some(KeyCode::Escape), &Key::Named(NamedKey::Escape), true),
            RecorderStep::Cancelled
        );

        // Ctrl+Escape is bindable!
        let mut rec2 = LiveKeyRecorder::start(
            KeybindAction::ToggleSettings,
            Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
        );
        assert_eq!(
            rec2.on_key_event(Some(KeyCode::Escape), &Key::Named(NamedKey::Escape), true),
            RecorderStep::Changed
        );
        assert_eq!(rec2.live_preview(), "Ctrl + Escape");
        assert_eq!(
            rec2.on_key_event(Some(KeyCode::Escape), &Key::Named(NamedKey::Escape), false),
            RecorderStep::Committed(
                KeybindAction::ToggleSettings,
                KeyChord {
                    ctrl: true,
                    alt: false,
                    shift: false,
                    super_key: false,
                    code: KeyCode::Escape,
                }
            )
        );
    }

    #[test]
    fn live_key_recorder_modifier_release_before_modifiers_changed_does_not_resurrect_mod() {
        let mut rec = LiveKeyRecorder::start(
            KeybindAction::ToggleSettings,
            Modifiers {
                shift: true,
                ..Modifiers::default()
            },
        );
        assert_eq!(rec.live_preview(), "Shift + ...");
        // ShiftLeft released BEFORE OS sends ModifiersChanged(empty):
        assert_eq!(
            rec.on_key_event(
                Some(KeyCode::ShiftLeft),
                &Key::Named(NamedKey::Shift),
                false,
            ),
            RecorderStep::Changed
        );
        assert!(!rec.display_modifiers().shift);
        // Pressing Escape right away cancels instead of binding Shift+Escape.
        assert_eq!(
            rec.on_key_event(Some(KeyCode::Escape), &Key::Named(NamedKey::Escape), true),
            RecorderStep::Cancelled
        );
    }

    #[test]
    fn unserializable_keycodes_are_rejected_and_supported_extra_keys_roundtrip() {
        for code in [
            KeyCode::IntlBackslash,
            KeyCode::IntlRo,
            KeyCode::IntlYen,
            KeyCode::ContextMenu,
            KeyCode::NumpadEqual,
            KeyCode::NumpadComma,
        ] {
            let chord = KeyChord::new(code, Modifiers::default())
                .unwrap_or_else(|e| panic!("{code:?} should be supported: {e}"));
            let disp = chord.format_display();
            assert_eq!(KeyChord::parse(&disp).unwrap(), chord);
            let json = serde_json::to_string(&chord).expect("serialize");
            let back: KeyChord = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(back, chord);
        }

        // Unsupported media/browser key must never be accepted into KeyChord, KeybindConfig, or recorder.
        assert!(KeyChord::new(KeyCode::BrowserHome, Modifiers::default()).is_err());
        let mut bad_cfg = KeybindConfig::default();
        bad_cfg.overrides.insert(
            KeybindAction::ToggleDock,
            Some(KeyChord {
                ctrl: false,
                alt: false,
                shift: false,
                super_key: false,
                code: KeyCode::BrowserHome,
            }),
        );
        assert!(bad_cfg.validate().is_err());

        let mut rec = LiveKeyRecorder::start(KeybindAction::ToggleDock, Modifiers::default());
        assert_eq!(
            rec.on_key_event(
                Some(KeyCode::BrowserHome),
                &Key::Named(NamedKey::BrowserHome),
                true,
            ),
            RecorderStep::Ignored
        );
        assert!(rec.captured().is_none());
        assert!(rec.held_key().is_none());
    }

    #[test]
    fn keybind_config_patch_applies_overrides_and_resets() {
        let base = KeybindConfig::default();
        let patch: KeybindConfigPatch = serde_json::from_value(serde_json::json!({
            "overrides": {
                "toggle_dock": "Ctrl+Alt+D",
                "save_state": "Super+S",
                "toggle_minimap": null
            }
        }))
        .expect("parse patch");
        let applied = patch.apply_to(&base).expect("apply");
        assert_eq!(
            applied.overrides.get(&KeybindAction::ToggleDock),
            Some(&Some(KeyChord::parse("Ctrl+Alt+D").unwrap()))
        );
        assert_eq!(
            applied.overrides.get(&KeybindAction::ToggleMinimap),
            Some(&None)
        );

        let reset_one: KeybindConfigPatch = serde_json::from_value(serde_json::json!({
            "reset": ["toggle_dock"]
        }))
        .expect("parse reset");
        let after = reset_one.apply_to(&applied).expect("apply reset");
        assert!(!after.overrides.contains_key(&KeybindAction::ToggleDock));
        assert!(after.overrides.contains_key(&KeybindAction::SaveState));
    }

    #[test]
    fn all_default_chords_and_aliases_roundtrip_display_and_json() {
        for wm_mod in [StageModKey::Super, StageModKey::CtrlAlt] {
            for action in KeybindAction::ALL {
                for chord in [action.default_chord(wm_mod), action.default_alias(wm_mod)]
                    .into_iter()
                    .flatten()
                {
                    assert!(
                        is_supported_keycode(chord.code),
                        "{action:?} default {:?} must be supported",
                        chord.code
                    );
                    let display = chord.format_canonical();
                    assert_eq!(KeyChord::parse(&display).unwrap(), chord);
                    let json = serde_json::to_string(&chord).expect("serialize");
                    let back: KeyChord = serde_json::from_str(&json).expect("deserialize");
                    assert_eq!(back, chord);
                }
            }
        }
    }

    #[test]
    fn default_chords_and_aliases_have_zero_conflicts() {
        for wm_mod in [StageModKey::Super, StageModKey::CtrlAlt] {
            let reg = KeybindRegistry::default_for(wm_mod);
            let mut seen: std::collections::HashMap<KeyChord, KeybindAction> =
                std::collections::HashMap::new();
            for action in KeybindAction::ALL {
                assert!(
                    reg.conflicts_for(action).is_empty(),
                    "default conflict for {action:?} under {wm_mod:?}"
                );
                for chord in [action.default_chord(wm_mod), action.default_alias(wm_mod)]
                    .into_iter()
                    .flatten()
                {
                    if let Some(prev) = seen.insert(chord, action) {
                        panic!(
                            "duplicate default/alias chord {} for {:?} and {:?} under {:?}",
                            chord.format_canonical(),
                            prev,
                            action,
                            wm_mod
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn platform_cmd_and_super_labels_and_canonical_json_work() {
        let chord = KeyChord::parse("Cmd+T").expect("parse Cmd+T");
        assert_eq!(chord, KeyChord::parse("Super+T").unwrap());
        assert_eq!(chord, KeyChord::parse("Meta+T").unwrap());
        assert_eq!(chord.format_display_for(true), "Cmd+T");
        assert_eq!(chord.format_display_for(false), "Super+T");
        assert_eq!(chord.format_canonical(), "Super+T");
        // JSON serialization always emits portable canonical `"Super+..."`.
        assert_eq!(serde_json::to_string(&chord).unwrap(), "\"Super+T\"");

        let mut rec = LiveKeyRecorder::start(
            KeybindAction::SpawnTerminal,
            Modifiers {
                ctrl: true,
                super_key: true,
                ..Modifiers::default()
            },
        );
        assert_eq!(rec.live_preview_for(true), "Ctrl + Cmd + ...");
        assert_eq!(rec.live_preview_for(false), "Ctrl + Super + ...");
        assert_eq!(
            rec.on_key_event(Some(KeyCode::KeyT), &Key::Character("t".into()), true),
            RecorderStep::Changed
        );
        assert_eq!(rec.live_preview_for(true), "Ctrl + Cmd + T");
        assert_eq!(rec.live_preview_for(false), "Ctrl + Super + T");

        assert_eq!(StageModKey::Super.display_label_for(true), "Cmd");
        assert_eq!(StageModKey::Super.display_label_for(false), "Super");
        assert_eq!(StageModKey::CtrlAlt.display_label_for(true), "Ctrl+Alt");
    }

    #[test]
    fn keybind_config_wm_mod_patch_precedence_and_live_switch_work() {
        // Precedence: explicit CLI override wins while active, else config.wm_mod, else Super.
        assert_eq!(
            KeybindRegistry::resolve_wm_mod(None, None),
            StageModKey::Super
        );
        assert_eq!(
            KeybindRegistry::resolve_wm_mod(None, Some(StageModKey::CtrlAlt)),
            StageModKey::CtrlAlt
        );
        assert_eq!(
            KeybindRegistry::resolve_wm_mod(Some(StageModKey::CtrlAlt), Some(StageModKey::Super)),
            StageModKey::CtrlAlt
        );

        let patch: KeybindConfigPatch = serde_json::from_value(serde_json::json!({
            "wm_mod": "ctrl-alt",
            "overrides": { "save_state": "Cmd+S" }
        }))
        .expect("parse wm_mod patch");
        assert!(patch.overrides_wm_mod());
        let reset_patch: KeybindConfigPatch = serde_json::from_value(serde_json::json!({
            "reset_all": true
        }))
        .expect("parse reset_all patch");
        assert!(reset_patch.overrides_wm_mod());
        let unrelated_patch: KeybindConfigPatch = serde_json::from_value(serde_json::json!({
            "overrides": { "save_state": "Cmd+S" }
        }))
        .expect("parse unrelated patch");
        assert!(!unrelated_patch.overrides_wm_mod());
        let applied = patch
            .apply_to(&KeybindConfig::default())
            .expect("apply wm_mod patch");
        assert_eq!(applied.wm_mod, Some(StageModKey::CtrlAlt));
        let json = serde_json::to_string(&applied).expect("serialize");
        assert!(json.contains("\"wm_mod\":\"ctrl-alt\""));
        assert!(json.contains("\"Super+S\""));

        let mut reg = KeybindRegistry::new(StageModKey::Super, applied.clone());
        reg.set_wm_mod_and_config(StageModKey::CtrlAlt, applied);
        let ctrl_alt = Modifiers {
            ctrl: true,
            alt: true,
            ..Modifiers::default()
        };
        assert_eq!(
            reg.lookup(KeyCode::KeyT, ctrl_alt),
            Some(KeybindAction::SpawnTerminal)
        );
        assert_eq!(
            reg.lookup(KeyCode::KeyB, ctrl_alt),
            Some(KeybindAction::ToggleDock)
        );
    }

    #[test]
    fn kill_focused_keybind_defaults_rebinding_and_macos_label_work() {
        let super_mods = Modifiers {
            super_key: true,
            ..Modifiers::default()
        };
        let ctrl_alt = Modifiers {
            ctrl: true,
            alt: true,
            ..Modifiers::default()
        };

        let reg_super = KeybindRegistry::default_for(StageModKey::Super);
        assert_eq!(
            reg_super.lookup_command(KeyCode::KeyX, super_mods),
            Some(HostKeyCommand::KillFocused)
        );
        let chord = reg_super
            .primary_chord(KeybindAction::KillFocused)
            .expect("KillFocused default chord");
        assert_eq!(chord.format_display_for(false), "Super+X");
        assert_eq!(chord.format_display_for(true), "Cmd+X");

        let reg_ctrl_alt = KeybindRegistry::default_for(StageModKey::CtrlAlt);
        assert_eq!(
            reg_ctrl_alt.lookup_command(KeyCode::KeyX, ctrl_alt),
            Some(HostKeyCommand::KillFocused)
        );

        let mut cfg = KeybindConfig::default();
        cfg.set_for(
            KeybindAction::KillFocused,
            KeyChord::parse("Ctrl+Shift+K").expect("parse rebind"),
            StageModKey::Super,
        );
        let rebound = KeybindRegistry::new(StageModKey::Super, cfg);
        assert_eq!(rebound.lookup_command(KeyCode::KeyX, super_mods), None);
        assert_eq!(
            rebound.lookup_command(
                KeyCode::KeyK,
                Modifiers {
                    ctrl: true,
                    shift: true,
                    ..Modifiers::default()
                }
            ),
            Some(HostKeyCommand::KillFocused)
        );
    }

    #[test]
    fn split_terminal_and_fit_all_overview_defaults_have_zero_conflicts() {
        let super_mods = Modifiers {
            super_key: true,
            ..Modifiers::default()
        };
        let super_shift = Modifiers {
            super_key: true,
            shift: true,
            ..Modifiers::default()
        };
        let reg = KeybindRegistry::default_for(StageModKey::Super);
        assert_eq!(
            reg.lookup_command(KeyCode::KeyD, super_mods),
            Some(HostKeyCommand::SplitTerminalVertical)
        );
        assert_eq!(
            reg.lookup_command(KeyCode::KeyD, super_shift),
            Some(HostKeyCommand::SplitTerminalHorizontal)
        );
        assert_eq!(
            reg.lookup_command(KeyCode::KeyG, super_mods),
            Some(HostKeyCommand::Wm(WmAction::ToggleFitAllOverview))
        );
        assert!(reg
            .conflicts_for(KeybindAction::SplitTerminalVertical)
            .is_empty());
        assert!(reg
            .conflicts_for(KeybindAction::SplitTerminalHorizontal)
            .is_empty());
        assert!(reg
            .conflicts_for(KeybindAction::ToggleFitAllOverview)
            .is_empty());
    }
}
