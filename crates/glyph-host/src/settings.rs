//! Pure state machine for the native floating two-pane Stage Settings window.
//!
//! Coordinates category tabs (`Keybindings`, `Colors & Theme`, `Geometry & Layout`,
//! `Behavior & Dock`), floating header drag & viewport clamping, live keybinding recording via
//! [`LiveKeyRecorder`], typed property editing (booleans, enums, floats with steppers/text input,
//! colors with swatch/hex input), per-item/tab/global resets, and atomic Save via
//! [`crate::live_config::StageLiveConfig`].

use std::path::Path;

use glam::Vec2;
use glyph_port::{Modifiers, MouseButton};
use glyph_ui::{
    build_settings, settings_visible_rows, Color, DockSide, SettingsKeybindRow, SettingsModel,
    SettingsPaneContent, SettingsPropertyRow, SettingsPropertyValue, SettingsRecorderModel,
    SettingsSearchItem, SettingsSearchModel, SettingsStatusTone, SettingsTabItem, ThemeTokens,
    UiDrawList, SETTINGS_DEFAULT_SIZE,
};
use glyph_wm::{Centering, NavigationMode, Rect2D};
use winit::keyboard::{Key, KeyCode, NamedKey};
use winit::window::CursorIcon;

use crate::dock::{DOCK_MAX_WIDTH, DOCK_MIN_WIDTH};
use crate::keybinds::{KeyChord, KeybindAction, KeybindRegistry, LiveKeyRecorder, RecorderStep};
use crate::live_config::{resolve_theme_preset, StageLiveConfig};
use crate::StageModKey;

/// Category tabs shown in the left pane of the floating Settings window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SettingsTab {
    #[default]
    Keybindings,
    Colors,
    Geometry,
    Behavior,
}

impl SettingsTab {
    /// All tabs in sidebar display order.
    pub const ALL: [Self; 4] = [
        Self::Keybindings,
        Self::Colors,
        Self::Geometry,
        Self::Behavior,
    ];

    /// Stable identifier used in hit-box IDs and `ControlCommand::SetSettingsWindow`.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Keybindings => "keybindings",
            Self::Colors => "colors",
            Self::Geometry => "geometry",
            Self::Behavior => "behavior",
        }
    }

    /// Sidebar tab label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Keybindings => "Keybindings",
            Self::Colors => "Colors & Theme",
            Self::Geometry => "Geometry",
            Self::Behavior => "Behavior & Dock",
        }
    }

    /// Right-pane header title.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Keybindings => "Keybindings",
            Self::Colors => "Colors & Theme",
            Self::Geometry => "Geometry & Layout",
            Self::Behavior => "Behavior & Dock",
        }
    }

    /// Right-pane subtitle explaining how to interact with this category.
    #[must_use]
    pub const fn subtitle(self) -> &'static str {
        match self {
            Self::Keybindings => {
                "Click any shortcut badge to record with Ctrl, Alt, Shift, or Super live"
            }
            Self::Colors => "Theme preset, Stage canvas background, and UI token colors (#RRGGBB)",
            Self::Geometry => "Column gaps, padding, 3D Z lifts, UI chrome sizes, and floor grid",
            Self::Behavior => {
                "Primary modifier, dock edge, width, collapse, minimap, centering, and easing"
            }
        }
    }

    /// Parse a tab name or alias (case-insensitive) for `SetSettingsWindow` or hit IDs.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "keybindings" | "keybinds" | "keys" | "shortcuts" => Some(Self::Keybindings),
            "colors" | "color" | "theme" | "appearance" => Some(Self::Colors),
            "geometry" | "geom" | "layout" | "wm" => Some(Self::Geometry),
            "behavior" | "behaviour" | "anim" | "animation" | "dock" | "stage" => {
                Some(Self::Behavior)
            }
            _ => None,
        }
    }

    /// Short category badge shown beside property rows inside unified search results.
    #[must_use]
    pub const fn short_badge(self) -> &'static str {
        match self {
            Self::Keybindings => "Keybind",
            Self::Colors => "Colors",
            Self::Geometry => "Geometry",
            Self::Behavior => "Behavior",
        }
    }

    /// Concise category tags matched only by prefix (length >= 3) so category queries like
    /// `"keybind"`, `"color"`, `"theme"`, `"geom"`, or `"behavior"` work without introducing
    /// cross-word fuzzy subsequence noise into unrelated searches such as `"dock"` or `"minimap"`.
    #[must_use]
    const fn category_tags(self) -> &'static [&'static str] {
        match self {
            Self::Keybindings => &["keybindings", "keybinds"],
            Self::Colors => &["colors", "theme"],
            Self::Geometry => &["geometry", "layout"],
            Self::Behavior => &["behavior"],
        }
    }

    fn item_count(self) -> usize {
        match self {
            Self::Keybindings => KeybindAction::ALL.len(),
            Self::Colors | Self::Geometry | Self::Behavior => PropId::for_tab(self).len(),
        }
    }

    fn total_searchable_count() -> usize {
        Self::ALL.into_iter().map(Self::item_count).sum()
    }
}

/// Every configurable Stage property exposed across the property tabs (50 `StageLiveConfig`
/// properties covering colors, theme, geometry, 3D/overview camera framing, WM layout, primary
/// modifier, dock sidebar, animation, and behavior).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PropId {
    // Colors & Theme (13)
    ThemePreset,
    ComposeClearColor,
    ThemeAccent,
    ThemeBgBar,
    ThemeBgPanel,
    ThemeBgRaised,
    ThemeBgSelected,
    ThemeBgScrim,
    ThemeBorderSubtle,
    ThemeBorderFocused,
    ThemeBorderUrgent,
    ThemeTextPrimary,
    ThemeTextMuted,

    // Geometry & Layout (15)
    WmGap,
    WmPad,
    WmWorkspaceYSpacing,
    WmWorkspaceZSpacing,
    WmFullscreenZLift,
    WmFloatingZLift,
    WmFloatingZStep,
    ThemeFontPx,
    ThemeBarHeight,
    ThemeTitlebarHeight,
    ThemeSpacing,
    ThemeRadiusSm,
    ThemeRadiusMd,
    ThemeBorderWidth,
    ComposeFloorGrid,
    ComposePerspectiveYawDeg,
    ComposePerspectivePitchDeg,
    ComposePerspectiveRows,
    ComposeOverviewZoom,
    ComposeFitAllMinZoom,

    // Behavior & Dock (17)
    KeybindWmMod,
    DockSide,
    DockWidth,
    DockCollapsed,
    DockMinimapVisible,
    WmNavigationMode,
    WmCentering,
    AnimEnabled,
    WmViewEaseRate,
    WmViewSnap,
    AnimPoseEaseRate,
    AnimOpacityEaseRate,
    AnimCameraLerpRate,
    AnimGeomSnapPx,
    AnimSpawnZOffset,
    AnimSpawnYOffset,
    AnimTabRevealOpacity,
}

#[derive(Clone, Copy, Debug)]
enum PropKind {
    Bool,
    Enum,
    Float {
        step: f32,
        min: f32,
        max: f32,
        unit: &'static str,
    },
    Color,
}

impl PropId {
    const COLORS_PROPS: [Self; 13] = [
        Self::ThemePreset,
        Self::ComposeClearColor,
        Self::ThemeAccent,
        Self::ThemeBgBar,
        Self::ThemeBgPanel,
        Self::ThemeBgRaised,
        Self::ThemeBgSelected,
        Self::ThemeBgScrim,
        Self::ThemeBorderSubtle,
        Self::ThemeBorderFocused,
        Self::ThemeBorderUrgent,
        Self::ThemeTextPrimary,
        Self::ThemeTextMuted,
    ];

    const GEOMETRY_PROPS: [Self; 20] = [
        Self::WmGap,
        Self::WmPad,
        Self::WmWorkspaceYSpacing,
        Self::WmWorkspaceZSpacing,
        Self::WmFullscreenZLift,
        Self::WmFloatingZLift,
        Self::WmFloatingZStep,
        Self::ThemeFontPx,
        Self::ThemeBarHeight,
        Self::ThemeTitlebarHeight,
        Self::ThemeSpacing,
        Self::ThemeRadiusSm,
        Self::ThemeRadiusMd,
        Self::ThemeBorderWidth,
        Self::ComposeFloorGrid,
        Self::ComposePerspectiveYawDeg,
        Self::ComposePerspectivePitchDeg,
        Self::ComposePerspectiveRows,
        Self::ComposeOverviewZoom,
        Self::ComposeFitAllMinZoom,
    ];

    const BEHAVIOR_PROPS: [Self; 17] = [
        Self::KeybindWmMod,
        Self::DockSide,
        Self::DockWidth,
        Self::DockCollapsed,
        Self::DockMinimapVisible,
        Self::WmNavigationMode,
        Self::WmCentering,
        Self::AnimEnabled,
        Self::WmViewEaseRate,
        Self::WmViewSnap,
        Self::AnimPoseEaseRate,
        Self::AnimOpacityEaseRate,
        Self::AnimCameraLerpRate,
        Self::AnimGeomSnapPx,
        Self::AnimSpawnZOffset,
        Self::AnimSpawnYOffset,
        Self::AnimTabRevealOpacity,
    ];

    #[must_use]
    pub const fn for_tab(tab: SettingsTab) -> &'static [Self] {
        match tab {
            SettingsTab::Keybindings => &[],
            SettingsTab::Colors => &Self::COLORS_PROPS,
            SettingsTab::Geometry => &Self::GEOMETRY_PROPS,
            SettingsTab::Behavior => &Self::BEHAVIOR_PROPS,
        }
    }

    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::ThemePreset => "theme_preset",
            Self::ComposeClearColor => "compose.clear_color",
            Self::ThemeAccent => "theme.accent",
            Self::ThemeBgBar => "theme.bg_bar",
            Self::ThemeBgPanel => "theme.bg_panel",
            Self::ThemeBgRaised => "theme.bg_raised",
            Self::ThemeBgSelected => "theme.bg_selected",
            Self::ThemeBgScrim => "theme.bg_scrim",
            Self::ThemeBorderSubtle => "theme.border_subtle",
            Self::ThemeBorderFocused => "theme.border_focused",
            Self::ThemeBorderUrgent => "theme.border_urgent",
            Self::ThemeTextPrimary => "theme.text_primary",
            Self::ThemeTextMuted => "theme.text_muted",
            Self::WmGap => "wm.gap",
            Self::WmPad => "wm.pad",
            Self::WmWorkspaceYSpacing => "wm.workspace_y_spacing",
            Self::WmWorkspaceZSpacing => "wm.workspace_z_spacing",
            Self::WmFullscreenZLift => "wm.fullscreen_z_lift",
            Self::WmFloatingZLift => "wm.floating_z_lift",
            Self::WmFloatingZStep => "wm.floating_z_step",
            Self::ThemeFontPx => "theme.font_px",
            Self::ThemeBarHeight => "theme.bar_height",
            Self::ThemeTitlebarHeight => "theme.titlebar_height",
            Self::ThemeSpacing => "theme.spacing",
            Self::ThemeRadiusSm => "theme.radius_sm",
            Self::ThemeRadiusMd => "theme.radius_md",
            Self::ThemeBorderWidth => "theme.border_width",
            Self::ComposeFloorGrid => "compose.floor_grid",
            Self::ComposePerspectiveYawDeg => "compose.perspective_yaw_deg",
            Self::ComposePerspectivePitchDeg => "compose.perspective_pitch_deg",
            Self::ComposePerspectiveRows => "compose.perspective_rows",
            Self::ComposeOverviewZoom => "compose.overview_zoom",
            Self::ComposeFitAllMinZoom => "compose.fit_all_min_zoom",
            Self::KeybindWmMod => "keybinds.wm_mod",
            Self::DockSide => "dock.side",
            Self::DockWidth => "dock.width",
            Self::DockCollapsed => "dock.collapsed",
            Self::DockMinimapVisible => "dock.minimap_visible",
            Self::WmNavigationMode => "wm.navigation_mode",
            Self::WmCentering => "wm.centering",
            Self::AnimEnabled => "anim.enabled",
            Self::WmViewEaseRate => "wm.view_ease_rate",
            Self::WmViewSnap => "wm.view_snap",
            Self::AnimPoseEaseRate => "anim.pose_ease_rate",
            Self::AnimOpacityEaseRate => "anim.opacity_ease_rate",
            Self::AnimCameraLerpRate => "anim.camera_lerp_rate",
            Self::AnimGeomSnapPx => "anim.geom_snap_px",
            Self::AnimSpawnZOffset => "anim.spawn_z_offset",
            Self::AnimSpawnYOffset => "anim.spawn_y_offset",
            Self::AnimTabRevealOpacity => "anim.tab_reveal_opacity",
        }
    }

    #[must_use]
    pub fn from_key(key: &str) -> Option<Self> {
        Self::COLORS_PROPS
            .iter()
            .chain(Self::GEOMETRY_PROPS.iter())
            .chain(Self::BEHAVIOR_PROPS.iter())
            .copied()
            .find(|p| p.key() == key)
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ThemePreset => "Theme Preset",
            Self::ComposeClearColor => "Canvas Clear Color",
            Self::ThemeAccent => "Accent Color",
            Self::ThemeBgBar => "Bar Background",
            Self::ThemeBgPanel => "Panel Background",
            Self::ThemeBgRaised => "Raised Control Fill",
            Self::ThemeBgSelected => "Selected Fill",
            Self::ThemeBgScrim => "Modal Scrim Tint",
            Self::ThemeBorderSubtle => "Subtle Border",
            Self::ThemeBorderFocused => "Focused Border",
            Self::ThemeBorderUrgent => "Urgent Border",
            Self::ThemeTextPrimary => "Primary Text",
            Self::ThemeTextMuted => "Muted Text",
            Self::WmGap => "Column & Pane Gap",
            Self::WmPad => "Workspace Outer Padding",
            Self::WmWorkspaceYSpacing => "Workspace Y Spacing",
            Self::WmWorkspaceZSpacing => "Workspace Z Depth Step",
            Self::WmFullscreenZLift => "Fullscreen Z Lift",
            Self::WmFloatingZLift => "Floating Base Z Lift",
            Self::WmFloatingZStep => "Floating Stack Z Step",
            Self::ThemeFontPx => "UI Font Size",
            Self::ThemeBarHeight => "Bar Height",
            Self::ThemeTitlebarHeight => "Titlebar Height",
            Self::ThemeSpacing => "UI Spacing",
            Self::ThemeRadiusSm => "Small Corner Radius",
            Self::ThemeRadiusMd => "Medium Corner Radius",
            Self::ThemeBorderWidth => "Chrome Border Width",
            Self::ComposeFloorGrid => "3D Floor Grid",
            Self::ComposePerspectiveYawDeg => "3D Landing Yaw",
            Self::ComposePerspectivePitchDeg => "3D Landing Pitch",
            Self::ComposePerspectiveRows => "3D Landing Rows",
            Self::ComposeOverviewZoom => "2D Overview Zoom",
            Self::ComposeFitAllMinZoom => "Fit-All Min Zoom",
            Self::KeybindWmMod => "Primary Modifier",
            Self::DockSide => "Dock Sidebar Edge",
            Self::DockWidth => "Dock Sidebar Width",
            Self::DockCollapsed => "Collapse Dock Sidebar",
            Self::DockMinimapVisible => "Show Workspace Minimap",
            Self::WmNavigationMode => "Navigation Mode",
            Self::WmCentering => "Strip Centering Mode",
            Self::AnimEnabled => "Smooth Animations",
            Self::WmViewEaseRate => "Strip Scroll Ease Rate",
            Self::WmViewSnap => "Strip Scroll Snap Threshold",
            Self::AnimPoseEaseRate => "Window Move Ease Rate",
            Self::AnimOpacityEaseRate => "Window Fade Ease Rate",
            Self::AnimCameraLerpRate => "Camera Smooth Rate",
            Self::AnimGeomSnapPx => "Window Snap Threshold",
            Self::AnimSpawnZOffset => "Window Spawn Z Offset",
            Self::AnimSpawnYOffset => "Window Spawn Y Offset",
            Self::AnimTabRevealOpacity => "Tab Reveal Start Opacity",
        }
    }

    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::ThemePreset => "Built-in base color palette and sizing preset",
            Self::ComposeClearColor => "Background color cleared behind the 3D Stage",
            Self::ThemeAccent => "Primary accent highlight for active UI elements",
            Self::ThemeBgBar => "Background fill for sidebar, rail, and footer chrome",
            Self::ThemeBgPanel => "Base fill for floating cards, menus, and window panels",
            Self::ThemeBgRaised => "Surface fill for buttons, pills, and input boxes",
            Self::ThemeBgSelected => "Highlight fill for active tabs, rows, and toggles",
            Self::ThemeBgScrim => "Translucent dimming layer behind modal overlays",
            Self::ThemeBorderSubtle => "Default hairline border and panel divider color",
            Self::ThemeBorderFocused => "Outline color highlighting the focused window or box",
            Self::ThemeBorderUrgent => "Alert border for urgent badges, warnings, and errors",
            Self::ThemeTextPrimary => "Main foreground color for labels and titles",
            Self::ThemeTextMuted => "Secondary foreground color for hints and descriptions",
            Self::WmGap => "Spacing between neighboring columns and stacked panes",
            Self::WmPad => "Outer margin around the workspace tiled strip",
            Self::WmWorkspaceYSpacing => "Vertical gap between stacked workspaces in 3D/overview",
            Self::WmWorkspaceZSpacing => "Depth offset stepping back each workspace row in 3D",
            Self::WmFullscreenZLift => "Forward Z lift applied to presented fullscreen slabs",
            Self::WmFloatingZLift => "Base forward Z lift for floating windows over the strip",
            Self::WmFloatingZStep => "Z separation between each stacked floating window",
            Self::ThemeFontPx => "Base font size for HUD bars, titlebars, and panels",
            Self::ThemeBarHeight => "Height of bar chrome and horizontal header strips",
            Self::ThemeTitlebarHeight => "Height of each window's native Stage titlebar",
            Self::ThemeSpacing => "Standard interior spacing between native UI elements",
            Self::ThemeRadiusSm => "Corner rounding radius for pills, badges, and buttons",
            Self::ThemeRadiusMd => "Corner rounding radius for floating panels and cards",
            Self::ThemeBorderWidth => "Stroke thickness for window and panel borders",
            Self::ComposeFloorGrid => "Render the procedural reference floor grid in 3D mode",
            Self::ComposePerspectiveYawDeg => {
                "Horizontal angle (deg) on 3D jump; positive shifts eye right, looking left"
            }
            Self::ComposePerspectivePitchDeg => {
                "Vertical tilt (deg) on 3D jump; negative lifts eye above, looking down"
            }
            Self::ComposePerspectiveRows => {
                "Workspace rows framed by default when jumping to 3D Perspective"
            }
            Self::ComposeOverviewZoom => "Zoom level for standard 2D Overview (Mod+O)",
            Self::ComposeFitAllMinZoom => {
                "Minimum readability zoom floor for Fit-All / Fit-Most Overview (Mod+G)"
            }
            Self::KeybindWmMod => "Primary modifier key for Stage shortcuts and drag",
            Self::DockSide => "Screen edge where the Stage dock sidebar attaches",
            Self::DockWidth => "Expanded width of the Stage dock sidebar in logical pixels",
            Self::DockCollapsed => "Collapse the dock sidebar to its compact edge pull-tab",
            Self::DockMinimapVisible => "Show or hide the Stage workspace minimap overlay",
            Self::WmNavigationMode => {
                "Camera Pan moves the camera across fixed columns; Row Slide slides each row independently"
            }
            Self::WmCentering => "When the horizontal strip scrolls to center focus",
            Self::AnimEnabled => "Enable smooth easing for moves, fades, and camera motion",
            Self::WmViewEaseRate => "Exponential rate (1/s) for workspace strip scrolling",
            Self::WmViewSnap => "Distance (px) at which strip scroll snaps to target",
            Self::AnimPoseEaseRate => "Exponential rate (1/s) for window pose/size transitions",
            Self::AnimOpacityEaseRate => "Exponential rate (1/s) for window opacity fades",
            Self::AnimCameraLerpRate => "Exponential rate (1/s) for 3D camera smoothing",
            Self::AnimGeomSnapPx => "Snap distance (px) ending window pose animations",
            Self::AnimSpawnZOffset => "Starting Z offset for newly opened window fly-in",
            Self::AnimSpawnYOffset => "Starting Y offset for newly opened window fly-in",
            Self::AnimTabRevealOpacity => "Initial opacity (0..1) when switching to a hidden tab",
        }
    }

    const fn kind(self) -> PropKind {
        match self {
            Self::ThemePreset
            | Self::KeybindWmMod
            | Self::DockSide
            | Self::WmNavigationMode
            | Self::WmCentering => PropKind::Enum,
            Self::ComposeFloorGrid
            | Self::DockCollapsed
            | Self::DockMinimapVisible
            | Self::AnimEnabled => PropKind::Bool,
            Self::ComposeClearColor
            | Self::ThemeAccent
            | Self::ThemeBgBar
            | Self::ThemeBgPanel
            | Self::ThemeBgRaised
            | Self::ThemeBgSelected
            | Self::ThemeBgScrim
            | Self::ThemeBorderSubtle
            | Self::ThemeBorderFocused
            | Self::ThemeBorderUrgent
            | Self::ThemeTextPrimary
            | Self::ThemeTextMuted => PropKind::Color,
            Self::WmGap | Self::WmPad => PropKind::Float {
                step: 2.0,
                min: 0.0,
                max: 200.0,
                unit: "px",
            },
            Self::WmWorkspaceYSpacing => PropKind::Float {
                step: 10.0,
                min: 0.0,
                max: 2000.0,
                unit: "px",
            },
            Self::WmWorkspaceZSpacing => PropKind::Float {
                step: 10.0,
                min: 0.0,
                max: 2000.0,
                unit: "u",
            },
            Self::WmFullscreenZLift | Self::WmFloatingZLift => PropKind::Float {
                step: 1.0,
                min: 0.0,
                max: 500.0,
                unit: "u",
            },
            Self::WmFloatingZStep => PropKind::Float {
                step: 0.5,
                min: 0.0,
                max: 100.0,
                unit: "u",
            },
            Self::ThemeFontPx => PropKind::Float {
                step: 1.0,
                min: 8.0,
                max: 36.0,
                unit: "px",
            },
            Self::ThemeBarHeight => PropKind::Float {
                step: 2.0,
                min: 18.0,
                max: 64.0,
                unit: "px",
            },
            Self::ThemeTitlebarHeight => PropKind::Float {
                step: 2.0,
                min: 16.0,
                max: 56.0,
                unit: "px",
            },
            Self::ThemeSpacing => PropKind::Float {
                step: 1.0,
                min: 0.0,
                max: 32.0,
                unit: "px",
            },
            Self::ThemeRadiusSm => PropKind::Float {
                step: 1.0,
                min: 0.0,
                max: 24.0,
                unit: "px",
            },
            Self::ThemeRadiusMd => PropKind::Float {
                step: 1.0,
                min: 0.0,
                max: 32.0,
                unit: "px",
            },
            Self::ThemeBorderWidth => PropKind::Float {
                step: 0.5,
                min: 0.0,
                max: 8.0,
                unit: "px",
            },
            Self::DockWidth => PropKind::Float {
                step: 10.0,
                min: DOCK_MIN_WIDTH,
                max: DOCK_MAX_WIDTH,
                unit: "px",
            },
            Self::WmViewEaseRate
            | Self::AnimPoseEaseRate
            | Self::AnimOpacityEaseRate
            | Self::AnimCameraLerpRate => PropKind::Float {
                step: 1.0,
                min: 1.0,
                max: 100.0,
                unit: "/s",
            },
            Self::WmViewSnap | Self::AnimGeomSnapPx => PropKind::Float {
                step: 0.25,
                min: 0.05,
                max: 20.0,
                unit: "px",
            },
            Self::AnimSpawnZOffset => PropKind::Float {
                step: 2.0,
                min: -200.0,
                max: 200.0,
                unit: "u",
            },
            Self::AnimSpawnYOffset => PropKind::Float {
                step: 2.0,
                min: -200.0,
                max: 200.0,
                unit: "px",
            },
            Self::AnimTabRevealOpacity => PropKind::Float {
                step: 0.05,
                min: 0.0,
                max: 1.0,
                unit: "",
            },
            Self::ComposePerspectiveYawDeg | Self::ComposePerspectivePitchDeg => PropKind::Float {
                step: 2.0,
                min: -75.0,
                max: 75.0,
                unit: "deg",
            },
            Self::ComposePerspectiveRows => PropKind::Float {
                step: 0.2,
                min: 1.0,
                max: 8.0,
                unit: "rows",
            },
            Self::ComposeOverviewZoom => PropKind::Float {
                step: 0.05,
                min: 0.15,
                max: 1.0,
                unit: "x",
            },
            Self::ComposeFitAllMinZoom => PropKind::Float {
                step: 0.02,
                min: 0.08,
                max: 0.8,
                unit: "x",
            },
        }
    }

    fn get_color(self, cfg: &StageLiveConfig) -> Option<Color> {
        Some(match self {
            Self::ComposeClearColor => Color(cfg.compose.clear_color),
            Self::ThemeAccent => cfg.theme.accent,
            Self::ThemeBgBar => cfg.theme.bg_bar,
            Self::ThemeBgPanel => cfg.theme.bg_panel,
            Self::ThemeBgRaised => cfg.theme.bg_raised,
            Self::ThemeBgSelected => cfg.theme.bg_selected,
            Self::ThemeBgScrim => cfg.theme.bg_scrim,
            Self::ThemeBorderSubtle => cfg.theme.border_subtle,
            Self::ThemeBorderFocused => cfg.theme.border_focused,
            Self::ThemeBorderUrgent => cfg.theme.border_urgent,
            Self::ThemeTextPrimary => cfg.theme.text_primary,
            Self::ThemeTextMuted => cfg.theme.text_muted,
            _ => return None,
        })
    }

    fn set_color(self, cfg: &mut StageLiveConfig, c: Color) {
        match self {
            Self::ComposeClearColor => cfg.compose.clear_color = c.0,
            Self::ThemeAccent => cfg.theme.accent = c,
            Self::ThemeBgBar => cfg.theme.bg_bar = c,
            Self::ThemeBgPanel => cfg.theme.bg_panel = c,
            Self::ThemeBgRaised => cfg.theme.bg_raised = c,
            Self::ThemeBgSelected => cfg.theme.bg_selected = c,
            Self::ThemeBgScrim => cfg.theme.bg_scrim = c,
            Self::ThemeBorderSubtle => cfg.theme.border_subtle = c,
            Self::ThemeBorderFocused => cfg.theme.border_focused = c,
            Self::ThemeBorderUrgent => cfg.theme.border_urgent = c,
            Self::ThemeTextPrimary => cfg.theme.text_primary = c,
            Self::ThemeTextMuted => cfg.theme.text_muted = c,
            _ => {}
        }
    }

    fn get_float(self, cfg: &StageLiveConfig) -> Option<f32> {
        Some(match self {
            Self::WmGap => cfg.wm.gap,
            Self::WmPad => cfg.wm.pad,
            Self::WmWorkspaceYSpacing => cfg.wm.workspace_y_spacing,
            Self::WmWorkspaceZSpacing => cfg.wm.workspace_z_spacing,
            Self::WmFullscreenZLift => cfg.wm.fullscreen_z_lift,
            Self::WmFloatingZLift => cfg.wm.floating_z_lift,
            Self::WmFloatingZStep => cfg.wm.floating_z_step,
            Self::ThemeFontPx => cfg.theme.font_px,
            Self::ThemeBarHeight => cfg.theme.bar_height,
            Self::ThemeTitlebarHeight => cfg.theme.titlebar_height,
            Self::ThemeSpacing => cfg.theme.spacing,
            Self::ThemeRadiusSm => cfg.theme.radius_sm,
            Self::ThemeRadiusMd => cfg.theme.radius_md,
            Self::ThemeBorderWidth => cfg.theme.border_width,
            Self::ComposePerspectiveYawDeg => cfg.compose.perspective_yaw_deg,
            Self::ComposePerspectivePitchDeg => cfg.compose.perspective_pitch_deg,
            Self::ComposePerspectiveRows => cfg.compose.perspective_rows,
            Self::ComposeOverviewZoom => cfg.compose.overview_zoom,
            Self::ComposeFitAllMinZoom => cfg.compose.fit_all_min_zoom,
            Self::DockWidth => cfg.dock.width,
            Self::WmViewEaseRate => cfg.wm.view_ease_rate,
            Self::WmViewSnap => cfg.wm.view_snap,
            Self::AnimPoseEaseRate => cfg.anim.pose_ease_rate,
            Self::AnimOpacityEaseRate => cfg.anim.opacity_ease_rate,
            Self::AnimCameraLerpRate => cfg.anim.camera_lerp_rate,
            Self::AnimGeomSnapPx => cfg.anim.geom_snap_px,
            Self::AnimSpawnZOffset => cfg.anim.spawn_z_offset,
            Self::AnimSpawnYOffset => cfg.anim.spawn_y_offset,
            Self::AnimTabRevealOpacity => cfg.anim.tab_reveal_opacity,
            _ => return None,
        })
    }

    fn set_float(self, cfg: &mut StageLiveConfig, v: f32) {
        match self {
            Self::WmGap => cfg.wm.gap = v,
            Self::WmPad => cfg.wm.pad = v,
            Self::WmWorkspaceYSpacing => cfg.wm.workspace_y_spacing = v,
            Self::WmWorkspaceZSpacing => cfg.wm.workspace_z_spacing = v,
            Self::WmFullscreenZLift => cfg.wm.fullscreen_z_lift = v,
            Self::WmFloatingZLift => cfg.wm.floating_z_lift = v,
            Self::WmFloatingZStep => cfg.wm.floating_z_step = v,
            Self::ThemeFontPx => cfg.theme.font_px = v,
            Self::ThemeBarHeight => cfg.theme.bar_height = v,
            Self::ThemeTitlebarHeight => cfg.theme.titlebar_height = v,
            Self::ThemeSpacing => cfg.theme.spacing = v,
            Self::ThemeRadiusSm => cfg.theme.radius_sm = v,
            Self::ThemeRadiusMd => cfg.theme.radius_md = v,
            Self::ThemeBorderWidth => cfg.theme.border_width = v,
            Self::ComposePerspectiveYawDeg => cfg.compose.perspective_yaw_deg = v,
            Self::ComposePerspectivePitchDeg => cfg.compose.perspective_pitch_deg = v,
            Self::ComposePerspectiveRows => cfg.compose.perspective_rows = v,
            Self::ComposeOverviewZoom => cfg.compose.overview_zoom = v,
            Self::ComposeFitAllMinZoom => cfg.compose.fit_all_min_zoom = v,
            Self::DockWidth => cfg.dock.width = v,
            Self::WmViewEaseRate => cfg.wm.view_ease_rate = v,
            Self::WmViewSnap => cfg.wm.view_snap = v,
            Self::AnimPoseEaseRate => cfg.anim.pose_ease_rate = v,
            Self::AnimOpacityEaseRate => cfg.anim.opacity_ease_rate = v,
            Self::AnimCameraLerpRate => cfg.anim.camera_lerp_rate = v,
            Self::AnimGeomSnapPx => cfg.anim.geom_snap_px = v,
            Self::AnimSpawnZOffset => cfg.anim.spawn_z_offset = v,
            Self::AnimSpawnYOffset => cfg.anim.spawn_y_offset = v,
            Self::AnimTabRevealOpacity => cfg.anim.tab_reveal_opacity = v,
            _ => {}
        }
    }

    fn baseline_for(self, cfg: &StageLiveConfig, defaults: &StageLiveConfig) -> StageLiveConfig {
        let mut base = defaults.clone();
        // Compare individual `theme.*` tokens against the active preset's baseline so switching
        // presets doesn't flag all 18 theme tokens as individually customized.
        if !matches!(self, Self::ThemePreset) {
            if let Some(ref preset) = cfg.theme_preset {
                if let Ok((_, tokens)) = resolve_theme_preset(preset) {
                    base.theme = tokens;
                }
            }
        }
        base
    }

    fn is_modified(
        self,
        cfg: &StageLiveConfig,
        defaults: &StageLiveConfig,
        active_wm_mod: StageModKey,
    ) -> bool {
        let base = self.baseline_for(cfg, defaults);
        match self {
            Self::ThemePreset => cfg.theme_preset != defaults.theme_preset,
            Self::ComposeFloorGrid => cfg.compose.floor_grid != defaults.compose.floor_grid,
            Self::KeybindWmMod => active_wm_mod != StageModKey::Super,
            Self::DockSide => cfg.dock.side != defaults.dock.side,
            Self::DockCollapsed => cfg.dock.collapsed != defaults.dock.collapsed,
            Self::DockMinimapVisible => cfg.dock.minimap_visible != defaults.dock.minimap_visible,
            Self::AnimEnabled => cfg.anim.enabled != defaults.anim.enabled,
            Self::WmNavigationMode => cfg.wm.navigation_mode != defaults.wm.navigation_mode,
            Self::WmCentering => cfg.wm.centering != defaults.wm.centering,
            _ => {
                if let (Some(a), Some(b)) = (self.get_color(cfg), self.get_color(&base)) {
                    a.0.iter()
                        .zip(b.0.iter())
                        .any(|(x, y)| (x - y).abs() > 1e-3)
                } else if let (Some(a), Some(b)) = (self.get_float(cfg), self.get_float(&base)) {
                    (a - b).abs() > 1e-3
                } else {
                    false
                }
            }
        }
    }

    fn initial_edit_text(self, cfg: &StageLiveConfig) -> Option<String> {
        match self.kind() {
            PropKind::Color => self.get_color(cfg).map(Color::to_hex),
            PropKind::Float { .. } => self.get_float(cfg).map(format_compact_f32),
            PropKind::Bool | PropKind::Enum => None,
        }
    }

    fn view_value(
        self,
        cfg: &StageLiveConfig,
        edit: Option<&TextEditState>,
        active_wm_mod: StageModKey,
    ) -> SettingsPropertyValue {
        let active_edit = edit.filter(|e| e.prop == self);
        match self.kind() {
            PropKind::Bool => {
                let value = match self {
                    Self::ComposeFloorGrid => cfg.compose.floor_grid,
                    Self::DockCollapsed => cfg.dock.collapsed,
                    Self::DockMinimapVisible => cfg.dock.minimap_visible,
                    Self::AnimEnabled => cfg.anim.enabled,
                    _ => false,
                };
                SettingsPropertyValue::Bool { value }
            }
            PropKind::Enum => {
                let value = match self {
                    Self::ThemePreset => match cfg.theme_preset.as_deref().unwrap_or("dark") {
                        "high_contrast" => "High Contrast",
                        "warm" => "Warm",
                        _ => "Dark",
                    }
                    .to_owned(),
                    Self::KeybindWmMod => active_wm_mod.display_label().to_owned(),
                    Self::DockSide => match cfg.dock.side {
                        DockSide::Left => "Left",
                        DockSide::Right => "Right",
                    }
                    .to_owned(),
                    Self::WmNavigationMode => match cfg.wm.navigation_mode {
                        NavigationMode::CameraPan => "Camera Pan",
                        NavigationMode::RowSlide => "Row Slide",
                    }
                    .to_owned(),
                    Self::WmCentering => match cfg.wm.centering {
                        Centering::Never => "Never",
                        Centering::OnOverflow => "On Overflow",
                        Centering::Always => "Always",
                    }
                    .to_owned(),
                    _ => String::new(),
                };
                SettingsPropertyValue::Enum { value }
            }
            PropKind::Float { unit, .. } => {
                let (display, editing, has_error) = match active_edit {
                    Some(e) => (e.buffer.clone(), true, e.has_error),
                    None => (
                        format_compact_f32(self.get_float(cfg).unwrap_or(0.0)),
                        false,
                        false,
                    ),
                };
                SettingsPropertyValue::Float {
                    display,
                    unit: unit.to_owned(),
                    editing,
                    has_error,
                }
            }
            PropKind::Color => {
                let color = self
                    .get_color(cfg)
                    .unwrap_or(Color::rgba(0.0, 0.0, 0.0, 1.0));
                let (rgba, hex, editing, has_error) = match active_edit {
                    Some(e) => {
                        let live_rgba = parse_hex_flexible(&e.buffer).map_or(color.0, |c| c.0);
                        (live_rgba, e.buffer.clone(), true, e.has_error)
                    }
                    None => (color.0, color.to_hex(), false, false),
                };
                SettingsPropertyValue::Color {
                    rgba,
                    hex,
                    editing,
                    has_error,
                }
            }
        }
    }

    fn toggle_bool(self, cfg: &mut StageLiveConfig) -> bool {
        match self {
            Self::ComposeFloorGrid => {
                cfg.compose.floor_grid = !cfg.compose.floor_grid;
                true
            }
            Self::DockCollapsed => {
                cfg.dock.collapsed = !cfg.dock.collapsed;
                true
            }
            Self::DockMinimapVisible => {
                cfg.dock.minimap_visible = !cfg.dock.minimap_visible;
                true
            }
            Self::AnimEnabled => {
                cfg.anim.enabled = !cfg.anim.enabled;
                true
            }
            _ => false,
        }
    }

    fn cycle_enum(
        self,
        cfg: &mut StageLiveConfig,
        forward: bool,
        active_wm_mod: StageModKey,
    ) -> bool {
        match self {
            Self::ThemePreset => {
                const PRESETS: [&str; 3] = ["dark", "high_contrast", "warm"];
                let cur = cfg.theme_preset.as_deref().unwrap_or("dark");
                let idx = PRESETS.iter().position(|&p| p == cur).unwrap_or(0);
                let next_idx = if forward {
                    (idx + 1) % PRESETS.len()
                } else {
                    (idx + PRESETS.len() - 1) % PRESETS.len()
                };
                if let Ok((canon, tokens)) = resolve_theme_preset(PRESETS[next_idx]) {
                    cfg.theme_preset = Some(canon.to_owned());
                    cfg.theme = tokens;
                    return true;
                }
                false
            }
            Self::KeybindWmMod => {
                let next = match active_wm_mod {
                    StageModKey::Super => StageModKey::CtrlAlt,
                    StageModKey::CtrlAlt => StageModKey::Super,
                };
                cfg.keybinds.wm_mod = Some(next);
                true
            }
            Self::DockSide => {
                cfg.dock.side = match cfg.dock.side {
                    DockSide::Left => DockSide::Right,
                    DockSide::Right => DockSide::Left,
                };
                true
            }
            Self::WmNavigationMode => {
                cfg.wm.navigation_mode = match cfg.wm.navigation_mode {
                    NavigationMode::CameraPan => NavigationMode::RowSlide,
                    NavigationMode::RowSlide => NavigationMode::CameraPan,
                };
                true
            }
            Self::WmCentering => {
                const MODES: [Centering; 3] =
                    [Centering::Never, Centering::OnOverflow, Centering::Always];
                let idx = MODES
                    .iter()
                    .position(|&m| m == cfg.wm.centering)
                    .unwrap_or(1);
                let next_idx = if forward {
                    (idx + 1) % MODES.len()
                } else {
                    (idx + MODES.len() - 1) % MODES.len()
                };
                cfg.wm.centering = MODES[next_idx];
                true
            }
            _ => false,
        }
    }

    fn step_float(self, cfg: &mut StageLiveConfig, direction: f32) -> Result<bool, String> {
        let PropKind::Float { step, min, max, .. } = self.kind() else {
            return Ok(false);
        };
        let Some(cur) = self.get_float(cfg) else {
            return Ok(false);
        };
        let next = ((cur + step * direction).clamp(min, max) * 100.0).round() / 100.0;
        let next = next.clamp(min, max);
        if (next - cur).abs() < 1e-4 {
            return Ok(false);
        }
        self.set_float(cfg, next);
        cfg.validate()?;
        Ok(true)
    }

    fn apply_text(self, cfg: &mut StageLiveConfig, raw: &str) -> Result<(), String> {
        match self.kind() {
            PropKind::Color => {
                let parsed = parse_hex_flexible(raw)?;
                self.set_color(cfg, parsed);
                cfg.validate()
            }
            PropKind::Float { min, max, .. } => {
                let trimmed = raw
                    .trim()
                    .trim_end_matches("rows")
                    .trim_end_matches("deg")
                    .trim_end_matches('°')
                    .trim_end_matches("px")
                    .trim_end_matches("/s")
                    .trim_end_matches('x')
                    .trim();
                let val: f32 = trimmed
                    .parse()
                    .map_err(|_| format!("invalid number '{raw}' for {}", self.label()))?;
                if !val.is_finite() || val < min || val > max {
                    return Err(format!(
                        "{} must be between {} and {}",
                        self.label(),
                        format_compact_f32(min),
                        format_compact_f32(max)
                    ));
                }
                self.set_float(cfg, val);
                cfg.validate()
            }
            PropKind::Bool | PropKind::Enum => Ok(()),
        }
    }

    fn search_value_text(self, cfg: &StageLiveConfig, active_wm_mod: StageModKey) -> String {
        match self.kind() {
            PropKind::Bool => {
                let on = match self {
                    Self::ComposeFloorGrid => cfg.compose.floor_grid,
                    Self::DockCollapsed => cfg.dock.collapsed,
                    Self::DockMinimapVisible => cfg.dock.minimap_visible,
                    Self::AnimEnabled => cfg.anim.enabled,
                    _ => false,
                };
                if on {
                    "on true".to_owned()
                } else {
                    "off false".to_owned()
                }
            }
            PropKind::Enum => match self {
                Self::ThemePreset => {
                    let raw = cfg.theme_preset.as_deref().unwrap_or("dark");
                    let disp = match raw {
                        "high_contrast" => "High Contrast",
                        "warm" => "Warm",
                        _ => "Dark",
                    };
                    if disp.eq_ignore_ascii_case(raw) {
                        disp.to_owned()
                    } else {
                        format!("{disp} {raw}")
                    }
                }
                Self::KeybindWmMod => match active_wm_mod {
                    StageModKey::Super => "Super Cmd Meta".to_owned(),
                    StageModKey::CtrlAlt => "Ctrl+Alt ctrl-alt".to_owned(),
                },
                Self::DockSide => match cfg.dock.side {
                    DockSide::Left => "Left".to_owned(),
                    DockSide::Right => "Right".to_owned(),
                },
                Self::WmNavigationMode => match cfg.wm.navigation_mode {
                    NavigationMode::CameraPan => "Camera Pan camera_pan".to_owned(),
                    NavigationMode::RowSlide => "Row Slide row_slide".to_owned(),
                },
                Self::WmCentering => match cfg.wm.centering {
                    Centering::Never => "Never".to_owned(),
                    Centering::OnOverflow => "On Overflow on_overflow".to_owned(),
                    Centering::Always => "Always".to_owned(),
                },
                _ => String::new(),
            },
            PropKind::Float { unit, .. } => {
                let v = format_compact_f32(self.get_float(cfg).unwrap_or(0.0));
                if unit.is_empty() {
                    v
                } else {
                    format!("{v}{unit}")
                }
            }
            PropKind::Color => self.get_color(cfg).map_or_else(String::new, Color::to_hex),
        }
    }

    fn reset_to_default(self, cfg: &mut StageLiveConfig, defaults: &StageLiveConfig) {
        let base = self.baseline_for(cfg, defaults);
        match self {
            Self::ThemePreset => {
                cfg.theme_preset = defaults.theme_preset.clone();
                // Preserve Geometry tab theme dimensions (font_px, bar_height, titlebar_height,
                // spacing, radius_sm, radius_md, border_width) when resetting the Colors tab.
                copy_theme_colors(&mut cfg.theme, &defaults.theme);
            }
            Self::ComposeFloorGrid => cfg.compose.floor_grid = defaults.compose.floor_grid,
            Self::KeybindWmMod => cfg.keybinds.wm_mod = defaults.keybinds.wm_mod,
            Self::DockSide => cfg.dock.side = defaults.dock.side,
            Self::DockCollapsed => cfg.dock.collapsed = defaults.dock.collapsed,
            Self::DockMinimapVisible => cfg.dock.minimap_visible = defaults.dock.minimap_visible,
            Self::AnimEnabled => cfg.anim.enabled = defaults.anim.enabled,
            Self::WmNavigationMode => cfg.wm.navigation_mode = defaults.wm.navigation_mode,
            Self::WmCentering => cfg.wm.centering = defaults.wm.centering,
            _ => {
                if let Some(c) = self.get_color(&base) {
                    self.set_color(cfg, c);
                } else if let Some(v) = self.get_float(&base) {
                    self.set_float(cfg, v);
                }
            }
        }
    }
}

fn copy_theme_colors(dst: &mut ThemeTokens, src: &ThemeTokens) {
    dst.bg_bar = src.bg_bar;
    dst.bg_panel = src.bg_panel;
    dst.bg_raised = src.bg_raised;
    dst.bg_selected = src.bg_selected;
    dst.bg_scrim = src.bg_scrim;
    dst.border_subtle = src.border_subtle;
    dst.border_focused = src.border_focused;
    dst.border_urgent = src.border_urgent;
    dst.text_primary = src.text_primary;
    dst.text_muted = src.text_muted;
    dst.accent = src.accent;
}

fn format_compact_f32(v: f32) -> String {
    if !v.is_finite() {
        return "0".to_owned();
    }
    let rounded = (v * 100.0).round() / 100.0;
    if (rounded - rounded.round()).abs() < 1e-3 {
        format!("{}", rounded.round() as i64)
    } else if ((rounded * 10.0) - (rounded * 10.0).round()).abs() < 1e-3 {
        format!("{rounded:.1}")
    } else {
        format!("{rounded:.2}")
    }
}

fn parse_hex_flexible(raw: &str) -> Result<Color, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("color hex cannot be empty (expected #RRGGBB or #RRGGBBAA)".to_owned());
    }
    let normalized = if trimmed.starts_with('#') {
        trimmed.to_owned()
    } else {
        format!("#{trimmed}")
    };
    Color::parse_hex(&normalized)
        .map_err(|_| format!("invalid color '{trimmed}' (expected #RRGGBB or #RRGGBBAA)"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TextEditState {
    prop: PropId,
    buffer: String,
    has_error: bool,
}

/// Host action requested by [`SettingsWindow`] after handling an input event.
#[derive(Clone, Debug, PartialEq)]
pub enum SettingsOutcome {
    /// Event was ignored (no redraw needed).
    Ignored,
    /// Visual state inside Settings changed (redraw needed).
    Redraw,
    /// Settings window closed cleanly.
    Closed,
    /// Apply updated [`StageLiveConfig`] live (`persist: false`) or write to disk (`persist: true`).
    ApplyConfig {
        next: Box<StageLiveConfig>,
        persist: bool,
        /// Clear any boot-time CLI `--stage-mod` override (set only when the user explicitly
        /// changed/reset `Primary Modifier`, `Reset Tab` on `Behavior`, or `Reset All`).
        clear_cli_wm_mod: bool,
    },
}

const MAX_SEARCH_QUERY_CHARS: usize = 64;

fn is_word_separator(ch: char) -> bool {
    matches!(
        ch,
        ' ' | '.' | '_' | '-' | '+' | '/' | ':' | '(' | ')' | ','
    )
}

fn is_boundary(chars: &[char], idx: usize) -> bool {
    idx == 0 || is_word_separator(chars[idx - 1])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MatchMode {
    /// Full structured fuzzy match (exact > prefix > word-boundary > substring > subsequence DP).
    Fuzzy,
    /// Contiguous match only (exact > prefix > word-boundary > substring); used for prose
    /// descriptions so unrelated queries cannot match scattered characters across a sentence.
    Substring,
    /// Prefix-only match for tokens of length >= 3; used for category tags (`colors`, `keybinds`,
    /// `geometry`, `behavior`) to prevent false-positive category dumps.
    CategoryPrefix,
}

/// Score a single lowercase query token against one lowercase candidate field using `mode`.
///
/// Strict tier hierarchy (invariant for any token length):
/// exact (`10_000`) > prefix (`8_000`) > word-boundary substring (`6_000`) >
/// arbitrary substring (`4_000`) > optimal fuzzy subsequence (`1..=2_500`).
fn score_token_with_mode(token: &[char], field: &[char], mode: MatchMode) -> Option<i32> {
    if token.is_empty() {
        return Some(0);
    }
    if token.len() > field.len() {
        return None;
    }
    if mode == MatchMode::CategoryPrefix {
        if token.len() < 3 {
            return None;
        }
        if token == field {
            return Some(10_000);
        }
        if field.starts_with(token) {
            let excess = (field.len() - token.len()).min(500) as i32;
            return Some(8_000 - excess);
        }
        return None;
    }
    if token == field {
        return Some(10_000);
    }
    if field.starts_with(token) {
        let excess = (field.len() - token.len()).min(500) as i32;
        return Some(8_000 - excess);
    }

    // Check contiguous substring match (preferring word-boundary occurrences).
    let mut best_substr: Option<i32> = None;
    for start in 0..=field.len() - token.len() {
        if &field[start..start + token.len()] == token {
            let penalty = start.min(500) as i32;
            let cand = if is_boundary(field, start) {
                6_000 - penalty
            } else {
                4_000 - penalty
            };
            best_substr = Some(best_substr.map_or(cand, |prev| prev.max(cand)));
            if is_boundary(field, start) {
                break;
            }
        }
    }
    if let Some(score) = best_substr {
        return Some(score);
    }
    if mode == MatchMode::Substring {
        return None;
    }

    // Optimal O(m * n) fuzzy subsequence alignment with consecutive and word-boundary bonuses.
    const NEG_INF: i32 = i32::MIN / 4;
    let n = field.len();
    let mut prev = vec![NEG_INF; n];
    let mut matched_first = false;
    for j in 0..n {
        if field[j] == token[0] {
            let b = if is_boundary(field, j) { 18 } else { 0 };
            prev[j] = 12 + b - (j.min(16) as i32 / 2);
            matched_first = true;
        }
    }
    if !matched_first {
        return None;
    }

    let mut cur = vec![NEG_INF; n];
    for &tc in &token[1..] {
        cur.fill(NEG_INF);
        let mut best_gap = NEG_INF;
        let mut matched_any = false;
        for j in 0..n {
            if j > 0 {
                // Advance the gapped-predecessor score by one skipped char (-1 penalty),
                // and allow starting a gap from `prev[j - 2]`.
                if best_gap > NEG_INF {
                    best_gap -= 1;
                }
                if j >= 2 && prev[j - 2] > NEG_INF {
                    best_gap = best_gap.max(prev[j - 2] - 1);
                }
            }
            if field[j] == tc {
                let consec = if j > 0 && prev[j - 1] > NEG_INF {
                    prev[j - 1] + 16
                } else {
                    NEG_INF
                };
                let base_prev = consec.max(best_gap);
                if base_prev > NEG_INF {
                    let b = if is_boundary(field, j) { 18 } else { 0 };
                    cur[j] = base_prev + 12 + b;
                    matched_any = true;
                }
            }
        }
        if !matched_any {
            return None;
        }
        std::mem::swap(&mut prev, &mut cur);
    }

    let best = prev.into_iter().max().unwrap_or(NEG_INF);
    (best > NEG_INF).then_some(best.clamp(1, 2_500))
}

fn score_search_fields(query: &str, fields: &[(&str, i32, MatchMode)]) -> Option<i32> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Some(0);
    }
    let lowered_fields: Vec<(Vec<char>, i32, MatchMode)> = fields
        .iter()
        .filter(|(text, _, _)| !text.is_empty())
        .map(|(text, weight, mode)| (text.to_lowercase().chars().collect(), *weight, *mode))
        .collect();
    if lowered_fields.is_empty() {
        return None;
    }

    let tokens: Vec<Vec<char>> = trimmed
        .split_whitespace()
        .map(|tok| tok.to_lowercase().chars().collect())
        .collect();
    let mut total: i32 = 0;
    for tok in &tokens {
        let best_for_tok = lowered_fields
            .iter()
            .filter_map(|(fchars, weight, mode)| {
                score_token_with_mode(tok, fchars, *mode).map(|s| s + *weight)
            })
            .max()?;
        total = total.saturating_add(best_for_tok);
    }

    // Bonus when the full multi-word query also matches a single field contiguously/fuzzily.
    if tokens.len() > 1 {
        let full: Vec<char> = trimmed.to_lowercase().chars().collect();
        if let Some(full_bonus) = lowered_fields
            .iter()
            .filter_map(|(fchars, weight, mode)| {
                score_token_with_mode(&full, fchars, *mode).map(|s| (s + *weight) / 2)
            })
            .max()
        {
            total = total.saturating_add(full_bonus);
        }
    }

    Some(total)
}

/// Multi-token case-insensitive fuzzy scorer across weighted candidate fields.
///
/// Every whitespace-separated query token must match at least one field; returns `Some(score)`
/// combining per-token best field scores (plus a whole-query match bonus when applicable) or
/// `None` if any token fails to match.
#[must_use]
pub fn fuzzy_match_score(query: &str, fields: &[(&str, i32)]) -> Option<i32> {
    let weighted: Vec<(&str, i32, MatchMode)> = fields
        .iter()
        .map(|&(text, weight)| (text, weight, MatchMode::Fuzzy))
        .collect();
    score_search_fields(query, &weighted)
}

/// Pure, headless-testable state machine for the native floating two-pane Settings window.
#[derive(Clone, Debug)]
pub struct SettingsWindow {
    open: bool,
    tab: SettingsTab,
    origin: Option<Vec2>,
    drag_offset: Option<Vec2>,
    captured_buttons: Vec<MouseButton>,
    scroll_offset: usize,
    search_query: String,
    search_focused: bool,
    search_scope_all: bool,
    recorder: Option<LiveKeyRecorder>,
    editing: Option<TextEditState>,
    dirty: bool,
    status_text: String,
    status_tone: SettingsStatusTone,
    last_draw: Option<UiDrawList>,
}

impl Default for SettingsWindow {
    fn default() -> Self {
        Self::new()
    }
}

impl SettingsWindow {
    /// Create a closed Settings window with default category (`Keybindings`).
    #[must_use]
    pub fn new() -> Self {
        Self {
            open: false,
            tab: SettingsTab::Keybindings,
            origin: None,
            drag_offset: None,
            captured_buttons: Vec::new(),
            scroll_offset: 0,
            search_query: String::new(),
            search_focused: false,
            search_scope_all: true,
            recorder: None,
            editing: None,
            dirty: false,
            status_text: String::new(),
            status_tone: SettingsStatusTone::Muted,
            last_draw: None,
        }
    }

    /// Whether the floating Settings window is currently visible.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.open
    }

    /// Currently active left-pane category tab.
    #[must_use]
    pub const fn active_tab(&self) -> SettingsTab {
        self.tab
    }

    /// Whether a keybinding is actively being recorded (captures all keyboard events before WM binds).
    #[must_use]
    pub const fn is_recording(&self) -> bool {
        self.open && self.recorder.is_some()
    }

    /// Whether an inline numeric/hex property text editor is currently active.
    #[must_use]
    pub const fn is_editing_text(&self) -> bool {
        self.open && self.editing.is_some()
    }

    /// Whether a floating window header drag is currently active.
    #[must_use]
    pub const fn is_dragging(&self) -> bool {
        self.open && self.drag_offset.is_some()
    }

    /// Whether Settings currently holds an active pointer button capture or header drag.
    #[must_use]
    pub fn has_pointer_capture(&self) -> bool {
        !self.captured_buttons.is_empty() || self.drag_offset.is_some()
    }

    /// Whether unsaved live edits exist since the last successful disk Save.
    #[must_use]
    pub const fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Current fuzzy search query text.
    #[must_use]
    pub fn search_query(&self) -> &str {
        &self.search_query
    }

    /// Whether the search input box currently has active focus.
    #[must_use]
    pub const fn is_search_focused(&self) -> bool {
        self.open && self.search_focused && self.recorder.is_none() && self.editing.is_none()
    }

    /// Whether a non-empty fuzzy search query is currently active.
    #[must_use]
    pub fn has_search_query(&self) -> bool {
        !self.search_query.trim().is_empty()
    }

    /// Whether a key press while Settings is open should be routed to Settings search
    /// (without leaking into the terminal behind Settings).
    #[must_use]
    pub fn handles_search_key(
        &self,
        code: Option<KeyCode>,
        logical: &Key,
        text: Option<&str>,
        mods: Modifiers,
    ) -> bool {
        if !self.open || self.is_recording() || self.is_editing_text() {
            return false;
        }
        if mods.ctrl && !mods.alt && !mods.super_key {
            return matches!(code, Some(KeyCode::KeyF | KeyCode::KeyU));
        }
        if mods.ctrl || mods.alt || mods.super_key {
            return false;
        }
        if code == Some(KeyCode::Backspace)
            || matches!(logical, Key::Named(NamedKey::Backspace))
            || code == Some(KeyCode::Escape)
            || matches!(logical, Key::Named(NamedKey::Escape))
        {
            return true;
        }
        extract_printable_text(logical, text).is_some()
    }

    /// Open the Settings window (keeping current tab & clamped position, ready to type search).
    pub fn open(&mut self) {
        self.open = true;
        self.search_focused = true;
    }

    /// Open the Settings window directly on `tab` (clearing any stale query, ready to type search).
    pub fn open_tab(&mut self, tab: SettingsTab) {
        self.open = true;
        self.search_focused = true;
        let had_query = !self.search_query.is_empty();
        self.search_query.clear();
        self.search_scope_all = true;
        if self.tab != tab || had_query {
            self.tab = tab;
            self.scroll_offset = 0;
            self.recorder = None;
            self.editing = None;
        }
    }

    /// Close the Settings window and clear transient recording/editing/search/drag state.
    pub fn close(&mut self) {
        self.open = false;
        self.drag_offset = None;
        self.captured_buttons.clear();
        self.search_query.clear();
        self.search_focused = false;
        self.search_scope_all = true;
        self.scroll_offset = 0;
        self.recorder = None;
        self.editing = None;
        self.last_draw = None;
    }

    /// Close via a pointer click on the close button, keeping the left button latched until the
    /// matching mouse release so no orphan button-up leaks to windows underneath.
    fn close_from_pointer(&mut self) {
        self.open = false;
        self.drag_offset = None;
        if !self.captured_buttons.contains(&MouseButton::Left) {
            self.captured_buttons.push(MouseButton::Left);
        }
        self.search_query.clear();
        self.search_focused = false;
        self.search_scope_all = true;
        self.scroll_offset = 0;
        self.recorder = None;
        self.editing = None;
        self.last_draw = None;
    }

    /// Toggle visibility of the Settings window.
    pub fn toggle(&mut self) {
        if self.open {
            self.close();
        } else {
            self.open();
        }
    }

    /// Clear transient drag, pointer capture, search focus, and live key recording on OS blur.
    /// Returns `true` when visible state changed.
    pub fn on_blur(&mut self) -> bool {
        let mut changed = false;
        self.drag_offset = None;
        self.captured_buttons.clear();
        if self.search_focused {
            self.search_focused = false;
            changed = true;
        }
        if self.recorder.take().is_some() {
            self.set_status(
                "Recording cancelled (window unfocused)",
                SettingsStatusTone::Muted,
            );
            changed = true;
        }
        changed
    }

    /// Record the outcome of an explicit Save (`apply_live_config(next, true)`).
    pub fn on_save_result(&mut self, result: Result<u64, String>, path: Option<&Path>) {
        match result {
            Ok(_) => {
                self.dirty = false;
                let dest = path
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .unwrap_or("stage.json");
                self.set_status(format!("Saved to {dest}"), SettingsStatusTone::Success);
            }
            Err(err) => {
                self.set_status(format!("Save failed: {err}"), SettingsStatusTone::Error);
            }
        }
    }

    fn set_status(&mut self, text: impl Into<String>, tone: SettingsStatusTone) {
        self.status_text = text.into();
        self.status_tone = tone;
    }

    /// Current floating window rectangle clamped inside `viewport`.
    #[must_use]
    pub fn rect(&self, viewport: (f32, f32)) -> Rect2D {
        let vw = if viewport.0.is_finite() {
            viewport.0.max(1.0)
        } else {
            1.0
        };
        let vh = if viewport.1.is_finite() {
            viewport.1.max(1.0)
        } else {
            1.0
        };
        let w = SETTINGS_DEFAULT_SIZE.0.min((vw - 40.0).max(240.0)).min(vw);
        let h = SETTINGS_DEFAULT_SIZE.1.min((vh - 56.0).max(220.0)).min(vh);
        let max_x = (vw - w).max(0.0);
        let max_y = (vh - h).max(0.0);
        let (x, y) = match self.origin {
            Some(pos) => (pos.x.clamp(0.0, max_x), pos.y.clamp(0.0, max_y)),
            None => (((vw - w) * 0.5).max(0.0), ((vh - h) * 0.5).max(0.0)),
        };
        Rect2D::new(x, y, w, h)
    }

    fn build_recorder_model(&self) -> Option<SettingsRecorderModel> {
        self.recorder.as_ref().map(|rec| {
            let mods = rec.display_modifiers();
            SettingsRecorderModel {
                action_id: rec.target().id().to_owned(),
                action_label: rec.target().label().to_owned(),
                ctrl_held: mods.ctrl,
                alt_held: mods.alt,
                shift_held: mods.shift,
                super_held: mods.super_key,
                key_label: rec.display_key_label(),
                live_preview: rec.live_preview(),
                can_confirm: rec.captured().is_some(),
            }
        })
    }

    fn build_keybind_row(
        &self,
        action: KeybindAction,
        keybinds: &KeybindRegistry,
    ) -> SettingsKeybindRow {
        let recording = self.recorder.as_ref().is_some_and(|r| r.target() == action);
        let binding = if recording {
            self.recorder.as_ref().map_or_else(
                || keybinds.display_for(action),
                |rec| {
                    let mods = rec.display_modifiers();
                    let any = mods.ctrl
                        || mods.alt
                        || mods.shift
                        || mods.super_key
                        || rec.display_key_label().is_some();
                    if any {
                        rec.live_preview()
                    } else {
                        "Recording...".to_owned()
                    }
                },
            )
        } else {
            keybinds.display_for(action)
        };
        let conflicts = keybinds.conflicts_for(action);
        let conflict_label = if conflicts.is_empty() {
            None
        } else {
            Some(
                conflicts
                    .into_iter()
                    .map(KeybindAction::label)
                    .collect::<Vec<_>>()
                    .join(", "),
            )
        };
        SettingsKeybindRow {
            action_id: action.id().to_owned(),
            group: action.group().to_owned(),
            label: action.label().to_owned(),
            description: action.description().to_owned(),
            binding,
            modified: keybinds.is_customized(action),
            recording,
            conflict_label,
        }
    }

    fn build_property_row(
        &self,
        prop: PropId,
        cfg: &StageLiveConfig,
        defaults: &StageLiveConfig,
        active_wm_mod: StageModKey,
    ) -> SettingsPropertyRow {
        SettingsPropertyRow {
            key: prop.key().to_owned(),
            label: prop.label().to_owned(),
            description: prop.description().to_owned(),
            value: prop.view_value(cfg, self.editing.as_ref(), active_wm_mod),
            modified: prop.is_modified(cfg, defaults, active_wm_mod),
        }
    }

    fn score_keybind_action(
        action: KeybindAction,
        query: &str,
        keybinds: &KeybindRegistry,
    ) -> Option<i32> {
        let display = keybinds.display_for(action);
        let canonical = keybinds
            .primary_chord(action)
            .map_or_else(String::new, KeyChord::format_canonical);
        let mac_display = keybinds
            .primary_chord(action)
            .map_or_else(String::new, |c| c.format_display_for(true));
        let alias_display = keybinds
            .alias_chord(action)
            .map_or_else(String::new, KeyChord::format_display);
        let alias_canonical = keybinds
            .alias_chord(action)
            .map_or_else(String::new, KeyChord::format_canonical);
        let mut fields = vec![
            (action.label(), 600, MatchMode::Fuzzy),
            (display.as_str(), 580, MatchMode::Fuzzy),
            (canonical.as_str(), 540, MatchMode::Fuzzy),
            (mac_display.as_str(), 520, MatchMode::Fuzzy),
            (alias_display.as_str(), 440, MatchMode::Fuzzy),
            (alias_canonical.as_str(), 420, MatchMode::Fuzzy),
            (action.id(), 400, MatchMode::Fuzzy),
            (action.group(), 260, MatchMode::Fuzzy),
            (action.description(), 160, MatchMode::Substring),
        ];
        for &tag in SettingsTab::Keybindings.category_tags() {
            fields.push((tag, 120, MatchMode::CategoryPrefix));
        }
        score_search_fields(query, &fields)
    }

    fn score_property(
        prop: PropId,
        tab: SettingsTab,
        query: &str,
        cfg: &StageLiveConfig,
        active_wm_mod: StageModKey,
    ) -> Option<i32> {
        let value_text = prop.search_value_text(cfg, active_wm_mod);
        let mut fields = vec![
            (prop.label(), 600, MatchMode::Fuzzy),
            (prop.key(), 540, MatchMode::Fuzzy),
            (value_text.as_str(), 260, MatchMode::Fuzzy),
            (prop.description(), 160, MatchMode::Substring),
        ];
        for &tag in tab.category_tags() {
            fields.push((tag, 220, MatchMode::CategoryPrefix));
        }
        score_search_fields(query, &fields)
    }

    fn matched_keybinds_ranked(
        &self,
        query: &str,
        keybinds: &KeybindRegistry,
    ) -> Vec<(i32, usize, KeybindAction)> {
        let mut hits: Vec<(i32, usize, KeybindAction)> = KeybindAction::ALL
            .into_iter()
            .enumerate()
            .filter_map(|(idx, action)| {
                Self::score_keybind_action(action, query, keybinds).map(|s| (s, idx, action))
            })
            .collect();
        hits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        hits
    }

    fn matched_props_ranked(
        &self,
        tab: SettingsTab,
        query: &str,
        cfg: &StageLiveConfig,
        active_wm_mod: StageModKey,
    ) -> Vec<(i32, usize, PropId)> {
        let mut hits: Vec<(i32, usize, PropId)> = PropId::for_tab(tab)
            .iter()
            .copied()
            .enumerate()
            .filter_map(|(idx, prop)| {
                Self::score_property(prop, tab, query, cfg, active_wm_mod).map(|s| (s, idx, prop))
            })
            .collect();
        hits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        hits
    }

    fn current_row_count_and_kind(
        &self,
        cfg: &StageLiveConfig,
        keybinds: &KeybindRegistry,
    ) -> (usize, bool) {
        let query = self.search_query.trim();
        if query.is_empty() {
            return (self.tab.item_count(), self.tab == SettingsTab::Keybindings);
        }
        let active_wm_mod = keybinds.wm_mod();
        if self.search_scope_all {
            let kb_count = KeybindAction::ALL
                .into_iter()
                .filter(|&a| Self::score_keybind_action(a, query, keybinds).is_some())
                .count();
            let prop_count: usize = [
                SettingsTab::Colors,
                SettingsTab::Geometry,
                SettingsTab::Behavior,
            ]
            .into_iter()
            .map(|tab| {
                PropId::for_tab(tab)
                    .iter()
                    .filter(|&&p| Self::score_property(p, tab, query, cfg, active_wm_mod).is_some())
                    .count()
            })
            .sum();
            (kb_count + prop_count, false)
        } else {
            match self.tab {
                SettingsTab::Keybindings => {
                    let count = KeybindAction::ALL
                        .into_iter()
                        .filter(|&a| Self::score_keybind_action(a, query, keybinds).is_some())
                        .count();
                    (count, true)
                }
                tab => {
                    let count = PropId::for_tab(tab)
                        .iter()
                        .filter(|&&p| {
                            Self::score_property(p, tab, query, cfg, active_wm_mod).is_some()
                        })
                        .count();
                    (count, false)
                }
            }
        }
    }

    fn max_scroll_for(
        &self,
        viewport: (f32, f32),
        cfg: &StageLiveConfig,
        keybinds: &KeybindRegistry,
    ) -> usize {
        let r = self.rect(viewport);
        let (total, is_kb) = self.current_row_count_and_kind(cfg, keybinds);
        let recording = self.recorder.is_some()
            && (is_kb || (self.has_search_query() && self.search_scope_all));
        let visible = settings_visible_rows((r.width, r.height), is_kb, recording);
        total.saturating_sub(visible.max(1))
    }

    /// Build the [`SettingsModel`] snapshot for `glyph_ui::build_settings`.
    #[must_use]
    pub fn model(
        &self,
        cfg: &StageLiveConfig,
        keybinds: &KeybindRegistry,
        config_path: Option<&Path>,
    ) -> SettingsModel {
        let defaults = StageLiveConfig::default();
        let active_wm_mod = keybinds.wm_mod();
        let query = self.search_query.trim();
        let searching = !query.is_empty();
        let total_searchable = SettingsTab::total_searchable_count();

        let (tabs, pane, active_title, active_subtitle, match_count) = if searching {
            let kb_hits = self.matched_keybinds_ranked(query, keybinds);
            let color_hits =
                self.matched_props_ranked(SettingsTab::Colors, query, cfg, active_wm_mod);
            let geom_hits =
                self.matched_props_ranked(SettingsTab::Geometry, query, cfg, active_wm_mod);
            let behav_hits =
                self.matched_props_ranked(SettingsTab::Behavior, query, cfg, active_wm_mod);

            let tab_counts = [
                (SettingsTab::Keybindings, kb_hits.len()),
                (SettingsTab::Colors, color_hits.len()),
                (SettingsTab::Geometry, geom_hits.len()),
                (SettingsTab::Behavior, behav_hits.len()),
            ];
            let tabs: Vec<SettingsTabItem> = tab_counts
                .into_iter()
                .map(|(t, count)| SettingsTabItem {
                    id: t.id().to_owned(),
                    label: t.label().to_owned(),
                    count,
                    active: !self.search_scope_all && t == self.tab,
                })
                .collect();

            if self.search_scope_all {
                enum RankedEntry {
                    Keybind(KeybindAction),
                    Prop(SettingsTab, PropId),
                }
                let mut combined: Vec<(i32, usize, RankedEntry)> = Vec::with_capacity(
                    kb_hits.len() + color_hits.len() + geom_hits.len() + behav_hits.len(),
                );
                let mut order = 0usize;
                for (score, _, action) in kb_hits {
                    combined.push((score, order, RankedEntry::Keybind(action)));
                    order += 1;
                }
                for (tab, hits) in [
                    (SettingsTab::Colors, color_hits),
                    (SettingsTab::Geometry, geom_hits),
                    (SettingsTab::Behavior, behav_hits),
                ] {
                    for (score, _, prop) in hits {
                        combined.push((score, order, RankedEntry::Prop(tab, prop)));
                        order += 1;
                    }
                }
                combined.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                let rows: Vec<SettingsSearchItem> = combined
                    .into_iter()
                    .map(|(_, _, entry)| match entry {
                        RankedEntry::Keybind(action) => {
                            SettingsSearchItem::Keybind(self.build_keybind_row(action, keybinds))
                        }
                        RankedEntry::Prop(tab, prop) => SettingsSearchItem::Property {
                            category: tab.short_badge().to_owned(),
                            row: self.build_property_row(prop, cfg, &defaults, active_wm_mod),
                        },
                    })
                    .collect();
                let count = rows.len();
                let pane = SettingsPaneContent::SearchResults {
                    recorder: self.build_recorder_model(),
                    rows,
                };
                (
                    tabs,
                    pane,
                    "Search Results".to_owned(),
                    format!("Searching all categories for \"{query}\" — click a tab to filter"),
                    count,
                )
            } else {
                match self.tab {
                    SettingsTab::Keybindings => {
                        let rows: Vec<SettingsKeybindRow> = kb_hits
                            .into_iter()
                            .map(|(_, _, action)| self.build_keybind_row(action, keybinds))
                            .collect();
                        let count = rows.len();
                        (
                            tabs,
                            SettingsPaneContent::Keybindings {
                                recorder: self.build_recorder_model(),
                                rows,
                            },
                            format!("{} (Filtered)", self.tab.title()),
                            format!(
                                "Filtered by \"{query}\" — click All or press Esc to clear search"
                            ),
                            count,
                        )
                    }
                    tab => {
                        let hits = match tab {
                            SettingsTab::Colors => color_hits,
                            SettingsTab::Geometry => geom_hits,
                            SettingsTab::Behavior => behav_hits,
                            SettingsTab::Keybindings => Vec::new(),
                        };
                        let rows: Vec<SettingsPropertyRow> = hits
                            .into_iter()
                            .map(|(_, _, prop)| {
                                self.build_property_row(prop, cfg, &defaults, active_wm_mod)
                            })
                            .collect();
                        let count = rows.len();
                        (
                            tabs,
                            SettingsPaneContent::Properties { rows },
                            format!("{} (Filtered)", tab.title()),
                            format!(
                                "Filtered by \"{query}\" — click All or press Esc to clear search"
                            ),
                            count,
                        )
                    }
                }
            }
        } else {
            let tabs: Vec<SettingsTabItem> = SettingsTab::ALL
                .into_iter()
                .map(|t| SettingsTabItem {
                    id: t.id().to_owned(),
                    label: t.label().to_owned(),
                    count: t.item_count(),
                    active: t == self.tab,
                })
                .collect();

            let pane = match self.tab {
                SettingsTab::Keybindings => {
                    let rows: Vec<SettingsKeybindRow> = KeybindAction::ALL
                        .into_iter()
                        .map(|action| self.build_keybind_row(action, keybinds))
                        .collect();
                    SettingsPaneContent::Keybindings {
                        recorder: self.build_recorder_model(),
                        rows,
                    }
                }
                tab => {
                    let rows: Vec<SettingsPropertyRow> = PropId::for_tab(tab)
                        .iter()
                        .copied()
                        .map(|prop| self.build_property_row(prop, cfg, &defaults, active_wm_mod))
                        .collect();
                    SettingsPaneContent::Properties { rows }
                }
            };
            let active_subtitle = match self.tab {
                SettingsTab::Keybindings => format!(
                    "Primary modifier: {} (Behavior & Dock) — click any badge to record live",
                    active_wm_mod.display_label()
                ),
                tab => tab.subtitle().to_owned(),
            };
            (
                tabs,
                pane,
                self.tab.title().to_owned(),
                active_subtitle,
                self.tab.item_count(),
            )
        };

        let (status_text, status_tone) = if !self.status_text.is_empty() {
            (self.status_text.clone(), self.status_tone)
        } else if let Some(path) = config_path {
            let label = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("stage.json");
            (format!("Config: {label}"), SettingsStatusTone::Muted)
        } else {
            (
                "Changes apply live; set --stage-config to save".to_owned(),
                SettingsStatusTone::Muted,
            )
        };

        SettingsModel {
            tabs,
            active_title,
            active_subtitle,
            search: SettingsSearchModel {
                query: self.search_query.clone(),
                focused: self.is_search_focused(),
                scope_all: self.search_scope_all,
                match_count,
                total_count: total_searchable,
            },
            pane,
            scroll_offset: self.scroll_offset,
            dirty: self.dirty,
            status_text,
            status_tone,
        }
    }

    /// Build and cache the current HUD `(Rect2D, UiDrawList)` for `viewport`.
    pub fn build_draw_list(
        &mut self,
        viewport: (f32, f32),
        cfg: &StageLiveConfig,
        keybinds: &KeybindRegistry,
        theme: &ThemeTokens,
        config_path: Option<&Path>,
    ) -> (Rect2D, UiDrawList) {
        let rect = self.rect(viewport);
        let max_scroll = self.max_scroll_for(viewport, cfg, keybinds);
        self.scroll_offset = self.scroll_offset.min(max_scroll);
        let model = self.model(cfg, keybinds, config_path);
        let dl = build_settings(&model, (rect.width, rect.height), theme);
        self.last_draw = Some(dl.clone());
        (rect, dl)
    }

    /// Sync live OS modifier state while recording; returns `true` when redraw is needed.
    pub fn handle_modifiers(&mut self, mods: Modifiers) -> bool {
        if !self.open {
            return false;
        }
        self.recorder
            .as_mut()
            .is_some_and(|rec| rec.on_modifiers_changed(mods))
    }

    /// Handle one keyboard press or release while Settings is open.
    #[expect(
        clippy::too_many_arguments,
        reason = "pure keyboard handler mirrors winit KeyEvent parts for headless unit tests"
    )]
    pub fn handle_key_event(
        &mut self,
        code: Option<KeyCode>,
        logical: &Key,
        text: Option<&str>,
        pressed: bool,
        mods: Modifiers,
        cfg: &StageLiveConfig,
        keybinds: &KeybindRegistry,
    ) -> SettingsOutcome {
        if !self.open {
            return SettingsOutcome::Ignored;
        }

        // 1. Live keybinding recorder captures both press and release events.
        if let Some(rec) = self.recorder.as_mut() {
            match rec.on_key_event(code, logical, pressed) {
                RecorderStep::Ignored => return SettingsOutcome::Ignored,
                RecorderStep::Changed => return SettingsOutcome::Redraw,
                RecorderStep::Cancelled => {
                    self.recorder = None;
                    self.set_status("Recording cancelled", SettingsStatusTone::Muted);
                    return SettingsOutcome::Redraw;
                }
                RecorderStep::Committed(action, chord) => {
                    self.recorder = None;
                    return self.commit_recorded_chord(action, chord, cfg, keybinds);
                }
            }
        }

        if !pressed {
            return SettingsOutcome::Ignored;
        }

        // 2. Active inline text editor for color hex or numeric float values.
        if self.editing.is_some() {
            if code == Some(KeyCode::Escape) || matches!(logical, Key::Named(NamedKey::Escape)) {
                self.editing = None;
                self.set_status("Edit cancelled", SettingsStatusTone::Muted);
                return SettingsOutcome::Redraw;
            }
            if matches!(code, Some(KeyCode::Enter | KeyCode::NumpadEnter))
                || matches!(logical, Key::Named(NamedKey::Enter))
            {
                return self.commit_text_edit(cfg);
            }
            if code == Some(KeyCode::Backspace)
                || matches!(logical, Key::Named(NamedKey::Backspace))
            {
                if let Some(ed) = self.editing.as_mut() {
                    ed.buffer.pop();
                    ed.has_error = false;
                }
                return SettingsOutcome::Redraw;
            }
            if mods.ctrl && code == Some(KeyCode::KeyU) {
                if let Some(ed) = self.editing.as_mut() {
                    ed.buffer.clear();
                    ed.has_error = false;
                }
                return SettingsOutcome::Redraw;
            }
            if mods.ctrl || mods.alt || mods.super_key {
                return SettingsOutcome::Ignored;
            }
            let typed = extract_printable_text(logical, text);
            if let Some(t) = typed {
                return self.append_edit_text(t);
            }
            return SettingsOutcome::Ignored;
        }

        // 3. Bare Escape cascade: clear non-empty search query first, then close Settings.
        if (code == Some(KeyCode::Escape) || matches!(logical, Key::Named(NamedKey::Escape)))
            && !mods.ctrl
            && !mods.alt
            && !mods.shift
            && !mods.super_key
        {
            if !self.search_query.is_empty() {
                self.search_query.clear();
                self.scroll_offset = 0;
                self.search_scope_all = true;
                self.search_focused = true;
                return SettingsOutcome::Redraw;
            }
            self.close();
            return SettingsOutcome::Closed;
        }

        // 4. Fuzzy search input controls (Ctrl+F focus, Ctrl+U clear, Backspace, `/` focus, typing).
        if mods.ctrl && !mods.alt && !mods.super_key {
            if code == Some(KeyCode::KeyF) {
                self.search_focused = true;
                return SettingsOutcome::Redraw;
            }
            if code == Some(KeyCode::KeyU) {
                self.search_focused = true;
                if !self.search_query.is_empty() {
                    self.search_query.clear();
                    self.scroll_offset = 0;
                    self.search_scope_all = true;
                }
                return SettingsOutcome::Redraw;
            }
            return SettingsOutcome::Ignored;
        }
        if mods.ctrl || mods.alt || mods.super_key {
            return SettingsOutcome::Ignored;
        }
        if code == Some(KeyCode::Backspace) || matches!(logical, Key::Named(NamedKey::Backspace)) {
            let mut changed = !self.search_focused;
            self.search_focused = true;
            if self.search_query.pop().is_some() {
                self.scroll_offset = 0;
                if self.search_query.trim().is_empty() {
                    self.search_scope_all = true;
                }
                changed = true;
            }
            return if changed {
                SettingsOutcome::Redraw
            } else {
                SettingsOutcome::Ignored
            };
        }
        if let Some(t) = extract_printable_text(logical, text) {
            if t == "/" && !self.search_focused {
                self.search_focused = true;
                return SettingsOutcome::Redraw;
            }
            return self.append_search_text(t);
        }

        SettingsOutcome::Ignored
    }

    /// Append committed IME text into the active property editor or fuzzy search box.
    pub fn handle_text(&mut self, text: &str) -> SettingsOutcome {
        if !self.open || self.is_recording() {
            return SettingsOutcome::Ignored;
        }
        if self.is_editing_text() {
            return self.append_edit_text(text);
        }
        self.append_search_text(text)
    }

    fn append_search_text(&mut self, text: &str) -> SettingsOutcome {
        let mut added = false;
        let mut char_count = self.search_query.chars().count();
        for ch in text.chars() {
            if ch.is_control() || char_count >= MAX_SEARCH_QUERY_CHARS {
                continue;
            }
            self.search_query.push(ch);
            char_count += 1;
            added = true;
        }
        if added {
            self.search_focused = true;
            self.scroll_offset = 0;
            SettingsOutcome::Redraw
        } else {
            SettingsOutcome::Ignored
        }
    }

    fn append_edit_text(&mut self, text: &str) -> SettingsOutcome {
        let Some(ed) = self.editing.as_mut() else {
            return SettingsOutcome::Ignored;
        };
        let mut added = false;
        for ch in text.chars() {
            if ch.is_control() || ed.buffer.len() >= 32 {
                continue;
            }
            let allowed = match ed.prop.kind() {
                PropKind::Color => ch == '#' || ch.is_ascii_hexdigit(),
                PropKind::Float { .. } => ch.is_ascii_digit() || matches!(ch, '.' | '-' | '+'),
                PropKind::Bool | PropKind::Enum => false,
            };
            if allowed {
                ed.buffer.push(ch);
                ed.has_error = false;
                added = true;
            }
        }
        if added {
            SettingsOutcome::Redraw
        } else {
            SettingsOutcome::Ignored
        }
    }

    fn commit_text_edit(&mut self, cfg: &StageLiveConfig) -> SettingsOutcome {
        let Some(ed) = self.editing.clone() else {
            return SettingsOutcome::Ignored;
        };
        let mut next = cfg.clone();
        match ed.prop.apply_text(&mut next, &ed.buffer) {
            Ok(()) => {
                self.editing = None;
                self.dirty = true;
                self.set_status(
                    format!("Updated {} (click Save to persist)", ed.prop.label()),
                    SettingsStatusTone::Muted,
                );
                SettingsOutcome::ApplyConfig {
                    next: Box::new(next),
                    persist: false,
                    clear_cli_wm_mod: false,
                }
            }
            Err(err) => {
                if let Some(cur) = self.editing.as_mut() {
                    cur.has_error = true;
                }
                self.set_status(err, SettingsStatusTone::Error);
                SettingsOutcome::Redraw
            }
        }
    }

    fn commit_recorded_chord(
        &mut self,
        action: KeybindAction,
        chord: KeyChord,
        cfg: &StageLiveConfig,
        keybinds: &KeybindRegistry,
    ) -> SettingsOutcome {
        let mut next = cfg.clone();
        next.keybinds.set_for(action, chord, keybinds.wm_mod());
        let conflicts = keybinds.actions_bound_to(chord, Some(action));
        self.dirty = true;
        if conflicts.is_empty() {
            self.set_status(
                format!("Bound {} -> {}", action.label(), chord.format_display()),
                SettingsStatusTone::Success,
            );
        } else {
            let names = conflicts
                .into_iter()
                .map(KeybindAction::label)
                .collect::<Vec<_>>()
                .join(", ");
            self.set_status(
                format!(
                    "Bound {} -> {} (conflicts with {names})",
                    action.label(),
                    chord.format_display()
                ),
                SettingsStatusTone::Error,
            );
        }
        SettingsOutcome::ApplyConfig {
            next: Box::new(next),
            persist: false,
            clear_cli_wm_mod: false,
        }
    }

    /// Handle a mouse button press at output-local `pt`.
    /// Returns `(consumed, outcome)` where `consumed == true` prevents leaking to surfaces below.
    #[expect(
        clippy::too_many_arguments,
        reason = "pure pointer handler builds/hit-tests settings draw list deterministically"
    )]
    pub fn handle_mouse_press(
        &mut self,
        pt: Vec2,
        viewport: (f32, f32),
        button: MouseButton,
        mods: Modifiers,
        cfg: &StageLiveConfig,
        keybinds: &KeybindRegistry,
        theme: &ThemeTokens,
        config_path: Option<&Path>,
    ) -> (bool, SettingsOutcome) {
        if !self.open {
            return (false, SettingsOutcome::Ignored);
        }
        let rect = self.rect(viewport);
        if !rect.contains(pt) {
            // Clicking outside Settings cancels active recording, commits active inline edit,
            // and yields search cursor highlight without blocking clicks on windows behind.
            let mut changed = false;
            if self.search_focused {
                self.search_focused = false;
                changed = true;
            }
            if self.recorder.take().is_some() {
                self.set_status("Recording cancelled", SettingsStatusTone::Muted);
                changed = true;
            }
            if self.editing.is_some() {
                let outcome = self.commit_text_edit(cfg);
                return (false, outcome);
            }
            return (
                false,
                if changed {
                    SettingsOutcome::Redraw
                } else {
                    SettingsOutcome::Ignored
                },
            );
        }

        if !self.captured_buttons.contains(&button) {
            self.captured_buttons.push(button);
        }
        if button != MouseButton::Left {
            return (true, SettingsOutcome::Ignored);
        }

        if self.last_draw.is_none() {
            let _ = self.build_draw_list(viewport, cfg, keybinds, theme, config_path);
        }
        let hit_id = self
            .last_draw
            .as_ref()
            .and_then(|dl| dl.hit_test(pt.x - rect.x, pt.y - rect.y).map(str::to_owned));
        let Some(hit) = hit_id else {
            // Clicking empty card space commits any active text edit.
            if self.editing.is_some() {
                return (true, self.commit_text_edit(cfg));
            }
            return (true, SettingsOutcome::Ignored);
        };

        let outcome = self.handle_hit(&hit, pt, rect, viewport, mods, cfg, keybinds);
        (true, outcome)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "hit dispatcher keeps press routing flat and readable"
    )]
    fn handle_hit(
        &mut self,
        hit: &str,
        pt: Vec2,
        rect: Rect2D,
        viewport: (f32, f32),
        mods: Modifiers,
        cfg: &StageLiveConfig,
        keybinds: &KeybindRegistry,
    ) -> SettingsOutcome {
        if hit == "settings:close" {
            self.close_from_pointer();
            return SettingsOutcome::Closed;
        }
        if hit == "settings:header" {
            self.origin = Some(Vec2::new(rect.x, rect.y));
            self.drag_offset = Some(Vec2::new(pt.x - rect.x, pt.y - rect.y));
            return SettingsOutcome::Redraw;
        }
        if hit == "settings:search:input" {
            self.recorder = None;
            self.search_focused = true;
            if self.editing.is_some() {
                return self.commit_text_edit(cfg);
            }
            return SettingsOutcome::Redraw;
        }
        if hit == "settings:search:clear" {
            self.search_query.clear();
            self.scroll_offset = 0;
            self.search_scope_all = true;
            self.search_focused = true;
            self.recorder = None;
            self.editing = None;
            return SettingsOutcome::Redraw;
        }
        if hit == "settings:search:scope_all" {
            self.search_scope_all = true;
            self.scroll_offset = 0;
            self.search_focused = true;
            self.recorder = None;
            self.editing = None;
            return SettingsOutcome::Redraw;
        }
        if let Some(tab_id) = hit.strip_prefix("settings:tab:") {
            if let Some(tab) = SettingsTab::parse(tab_id) {
                if self.has_search_query() {
                    if !self.search_scope_all && self.tab == tab {
                        self.search_scope_all = true;
                    } else {
                        self.tab = tab;
                        self.search_scope_all = false;
                    }
                    self.scroll_offset = 0;
                    self.recorder = None;
                    self.editing = None;
                    return SettingsOutcome::Redraw;
                }
                if self.tab != tab {
                    self.tab = tab;
                    self.scroll_offset = 0;
                    self.recorder = None;
                    self.editing = None;
                    return SettingsOutcome::Redraw;
                }
            }
            return SettingsOutcome::Ignored;
        }
        if hit == "settings:scroll_up" {
            if self.scroll_offset > 0 {
                self.scroll_offset -= 1;
                return SettingsOutcome::Redraw;
            }
            return SettingsOutcome::Ignored;
        }
        if hit == "settings:scroll_down" {
            let max_s = self.max_scroll_for(viewport, cfg, keybinds);
            if self.scroll_offset < max_s {
                self.scroll_offset += 1;
                return SettingsOutcome::Redraw;
            }
            return SettingsOutcome::Ignored;
        }

        // Keybindings recording controls.
        if hit == "settings:kb:cancel" {
            if self.recorder.take().is_some() {
                self.set_status("Recording cancelled", SettingsStatusTone::Muted);
                return SettingsOutcome::Redraw;
            }
            return SettingsOutcome::Ignored;
        }
        if hit == "settings:kb:confirm" {
            if let Some(rec) = self.recorder.take() {
                if let Some(chord) = rec.captured() {
                    return self.commit_recorded_chord(rec.target(), chord, cfg, keybinds);
                }
            }
            return SettingsOutcome::Ignored;
        }
        if hit == "settings:kb:unbind" {
            if let Some(rec) = self.recorder.take() {
                let action = rec.target();
                let mut next = cfg.clone();
                next.keybinds.unbind(action, keybinds.wm_mod());
                self.dirty = true;
                self.set_status(
                    format!("Unbound {} (click Save to persist)", action.label()),
                    SettingsStatusTone::Muted,
                );
                return SettingsOutcome::ApplyConfig {
                    next: Box::new(next),
                    persist: false,
                    clear_cli_wm_mod: false,
                };
            }
            return SettingsOutcome::Ignored;
        }
        if let Some(action_id) = hit.strip_prefix("settings:kb:rec:") {
            if let Some(action) = KeybindAction::from_id(action_id) {
                self.editing = None;
                self.recorder = Some(LiveKeyRecorder::start(action, mods));
                self.set_status(
                    format!(
                        "Recording {} — hold modifiers and press a key (Esc to cancel)",
                        action.label()
                    ),
                    SettingsStatusTone::Muted,
                );
                return SettingsOutcome::Redraw;
            }
            return SettingsOutcome::Ignored;
        }
        if let Some(action_id) = hit.strip_prefix("settings:kb:reset:") {
            if let Some(action) = KeybindAction::from_id(action_id) {
                self.recorder = None;
                self.editing = None;
                let mut next = cfg.clone();
                next.keybinds.reset_action(action);
                self.dirty = true;
                self.set_status(
                    format!("Reset {} to default", action.label()),
                    SettingsStatusTone::Muted,
                );
                return SettingsOutcome::ApplyConfig {
                    next: Box::new(next),
                    persist: false,
                    clear_cli_wm_mod: false,
                };
            }
            return SettingsOutcome::Ignored;
        }

        // Property row controls.
        if let Some(prop_key) = hit.strip_prefix("settings:prop:edit:") {
            if let Some(prop) = PropId::from_key(prop_key) {
                if self.editing.as_ref().is_some_and(|e| e.prop == prop) {
                    return SettingsOutcome::Ignored;
                }
                if let Some(initial) = prop.initial_edit_text(cfg) {
                    self.recorder = None;
                    self.editing = Some(TextEditState {
                        prop,
                        buffer: initial,
                        has_error: false,
                    });
                    self.set_status(
                        format!(
                            "Editing {} — press Enter to apply, Esc to cancel",
                            prop.label()
                        ),
                        SettingsStatusTone::Muted,
                    );
                    return SettingsOutcome::Redraw;
                }
            }
            return SettingsOutcome::Ignored;
        }
        if let Some(prop_key) = hit.strip_prefix("settings:prop:toggle:") {
            if let Some(prop) = PropId::from_key(prop_key) {
                self.recorder = None;
                self.editing = None;
                let mut next = cfg.clone();
                if prop.toggle_bool(&mut next) {
                    self.dirty = true;
                    self.set_status(
                        format!("Updated {} (click Save to persist)", prop.label()),
                        SettingsStatusTone::Muted,
                    );
                    return SettingsOutcome::ApplyConfig {
                        next: Box::new(next),
                        persist: false,
                        clear_cli_wm_mod: false,
                    };
                }
            }
            return SettingsOutcome::Ignored;
        }
        if let Some(prop_key) = hit.strip_prefix("settings:prop:prev:") {
            return self.handle_enum_click(prop_key, false, cfg, keybinds.wm_mod());
        }
        if let Some(prop_key) = hit.strip_prefix("settings:prop:next:") {
            return self.handle_enum_click(prop_key, true, cfg, keybinds.wm_mod());
        }
        if let Some(prop_key) = hit.strip_prefix("settings:prop:dec:") {
            return self.handle_step_click(prop_key, -1.0, cfg);
        }
        if let Some(prop_key) = hit.strip_prefix("settings:prop:inc:") {
            return self.handle_step_click(prop_key, 1.0, cfg);
        }
        if let Some(prop_key) = hit.strip_prefix("settings:prop:reset:") {
            if let Some(prop) = PropId::from_key(prop_key) {
                self.recorder = None;
                self.editing = None;
                let mut next = cfg.clone();
                let defaults = StageLiveConfig::default();
                prop.reset_to_default(&mut next, &defaults);
                self.dirty = true;
                self.set_status(
                    format!("Reset {} to default", prop.label()),
                    SettingsStatusTone::Muted,
                );
                return SettingsOutcome::ApplyConfig {
                    next: Box::new(next),
                    persist: false,
                    clear_cli_wm_mod: prop == PropId::KeybindWmMod,
                };
            }
            return SettingsOutcome::Ignored;
        }

        // Footer actions.
        if hit == "settings:reset_tab" {
            self.recorder = None;
            self.editing = None;
            let mut next = cfg.clone();
            let defaults = StageLiveConfig::default();
            match self.tab {
                SettingsTab::Keybindings => next.keybinds.reset_all(),
                tab => {
                    for &prop in PropId::for_tab(tab) {
                        prop.reset_to_default(&mut next, &defaults);
                    }
                }
            }
            self.dirty = true;
            self.set_status(
                format!(
                    "Reset {} to defaults (click Save to persist)",
                    self.tab.title()
                ),
                SettingsStatusTone::Muted,
            );
            return SettingsOutcome::ApplyConfig {
                next: Box::new(next),
                persist: false,
                clear_cli_wm_mod: self.tab == SettingsTab::Behavior,
            };
        }
        if hit == "settings:reset_all" {
            self.recorder = None;
            self.editing = None;
            self.dirty = true;
            self.set_status(
                "Reset all settings & keybindings to defaults (click Save to persist)",
                SettingsStatusTone::Muted,
            );
            return SettingsOutcome::ApplyConfig {
                next: Box::new(StageLiveConfig::default()),
                persist: false,
                clear_cli_wm_mod: true,
            };
        }
        if hit == "settings:save" {
            self.recorder = None;
            let mut to_save = cfg.clone();
            if let Some(ed) = self.editing.clone() {
                if let Err(err) = ed.prop.apply_text(&mut to_save, &ed.buffer) {
                    if let Some(cur) = self.editing.as_mut() {
                        cur.has_error = true;
                    }
                    self.set_status(err, SettingsStatusTone::Error);
                    return SettingsOutcome::Redraw;
                }
                self.editing = None;
            }
            return SettingsOutcome::ApplyConfig {
                next: Box::new(to_save),
                persist: true,
                clear_cli_wm_mod: false,
            };
        }

        SettingsOutcome::Ignored
    }

    fn handle_enum_click(
        &mut self,
        prop_key: &str,
        forward: bool,
        cfg: &StageLiveConfig,
        active_wm_mod: StageModKey,
    ) -> SettingsOutcome {
        let Some(prop) = PropId::from_key(prop_key) else {
            return SettingsOutcome::Ignored;
        };
        self.recorder = None;
        self.editing = None;
        let mut next = cfg.clone();
        if prop.cycle_enum(&mut next, forward, active_wm_mod) {
            self.dirty = true;
            self.set_status(
                format!("Updated {} (click Save to persist)", prop.label()),
                SettingsStatusTone::Muted,
            );
            return SettingsOutcome::ApplyConfig {
                next: Box::new(next),
                persist: false,
                clear_cli_wm_mod: prop == PropId::KeybindWmMod,
            };
        }
        SettingsOutcome::Ignored
    }

    fn handle_step_click(
        &mut self,
        prop_key: &str,
        dir: f32,
        cfg: &StageLiveConfig,
    ) -> SettingsOutcome {
        let Some(prop) = PropId::from_key(prop_key) else {
            return SettingsOutcome::Ignored;
        };
        self.recorder = None;
        self.editing = None;
        let mut next = cfg.clone();
        match prop.step_float(&mut next, dir) {
            Ok(true) => {
                self.dirty = true;
                self.set_status(
                    format!("Updated {} (click Save to persist)", prop.label()),
                    SettingsStatusTone::Muted,
                );
                SettingsOutcome::ApplyConfig {
                    next: Box::new(next),
                    persist: false,
                    clear_cli_wm_mod: false,
                }
            }
            Ok(false) => SettingsOutcome::Ignored,
            Err(err) => {
                self.set_status(err, SettingsStatusTone::Error);
                SettingsOutcome::Redraw
            }
        }
    }

    /// Handle cursor motion while Settings is open.
    /// Returns `(consumed, cursor_icon, needs_redraw)`.
    pub fn handle_mouse_move(
        &mut self,
        pt: Vec2,
        viewport: (f32, f32),
    ) -> (bool, CursorIcon, bool) {
        if !self.open {
            return (false, CursorIcon::Default, false);
        }
        if let Some(offset) = self.drag_offset {
            let rect = self.rect(viewport);
            let max_x = (viewport.0 - rect.width).max(0.0);
            let max_y = (viewport.1 - rect.height).max(0.0);
            let next_pos = Vec2::new(
                (pt.x - offset.x).clamp(0.0, max_x),
                (pt.y - offset.y).clamp(0.0, max_y),
            );
            let changed = self
                .origin
                .is_none_or(|old| (old - next_pos).length() > 0.1);
            self.origin = Some(next_pos);
            return (true, CursorIcon::Grabbing, changed);
        }
        if !self.captured_buttons.is_empty() {
            return (true, CursorIcon::Default, false);
        }
        let rect = self.rect(viewport);
        if !rect.contains(pt) {
            return (false, CursorIcon::Default, false);
        }
        let hit = self
            .last_draw
            .as_ref()
            .and_then(|dl| dl.hit_test(pt.x - rect.x, pt.y - rect.y));
        let cursor = match hit {
            Some("settings:header") => CursorIcon::Grab,
            Some("settings:search:input") => CursorIcon::Text,
            _ => CursorIcon::Default,
        };
        (true, cursor, false)
    }

    /// Handle mouse button release; returns `true` when Settings consumed the release
    /// (including non-left presses inside Settings and the matching button-up right after clicking
    /// `settings:close`).
    pub fn handle_mouse_release(&mut self, button: MouseButton) -> bool {
        let mut consumed = false;
        if let Some(pos) = self.captured_buttons.iter().position(|&b| b == button) {
            self.captured_buttons.swap_remove(pos);
            consumed = true;
        }
        if button == MouseButton::Left && self.drag_offset.take().is_some() {
            consumed = true;
        }
        if !self.open && self.captured_buttons.is_empty() {
            self.drag_offset = None;
        }
        consumed
    }

    /// Handle scroll wheel inside the Settings window; returns `(consumed, needs_redraw)`.
    pub fn handle_scroll(
        &mut self,
        pt: Vec2,
        viewport: (f32, f32),
        dy: f32,
        cfg: &StageLiveConfig,
        keybinds: &KeybindRegistry,
    ) -> (bool, bool) {
        if !self.open {
            return (false, false);
        }
        let rect = self.rect(viewport);
        if !rect.contains(pt) {
            return (false, false);
        }
        let max_s = self.max_scroll_for(viewport, cfg, keybinds);
        let prev = self.scroll_offset;
        if dy < 0.0 {
            self.scroll_offset = (self.scroll_offset + 1).min(max_s);
        } else if dy > 0.0 {
            self.scroll_offset = self.scroll_offset.saturating_sub(1);
        }
        (true, self.scroll_offset != prev)
    }
}

fn extract_printable_text<'a>(logical: &'a Key, text: Option<&'a str>) -> Option<&'a str> {
    text.filter(|t| !t.is_empty() && !t.chars().any(char::is_control))
        .or_else(|| match logical {
            Key::Named(NamedKey::Space) => Some(" "),
            Key::Character(s) if !s.is_empty() && !s.chars().any(char::is_control) => {
                Some(s.as_str())
            }
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use glyph_ui::validate_draw_list;

    use crate::StageModKey;

    use super::*;

    fn click_hit(
        win: &mut SettingsWindow,
        hit_id: &str,
        viewport: (f32, f32),
        cfg: &StageLiveConfig,
        reg: &KeybindRegistry,
        theme: &ThemeTokens,
    ) -> (bool, SettingsOutcome) {
        let (rect, dl) = win.build_draw_list(viewport, cfg, reg, theme, None);
        let hb = dl
            .hit_boxes
            .iter()
            .find(|h| h.id == hit_id)
            .unwrap_or_else(|| panic!("missing hit box '{hit_id}'"));
        let pt = Vec2::new(
            rect.x + hb.rect[0] + hb.rect[2] * 0.5,
            rect.y + hb.rect[1] + hb.rect[3] * 0.5,
        );
        win.handle_mouse_press(
            pt,
            viewport,
            MouseButton::Left,
            Modifiers::default(),
            cfg,
            reg,
            theme,
            None,
        )
    }

    #[test]
    fn settings_window_header_drag_moves_clamped_and_close_works() {
        let viewport = (1440.0, 900.0);
        let cfg = StageLiveConfig::default();
        let reg = KeybindRegistry::default_for(StageModKey::Super);
        let theme = ThemeTokens::dark();
        let mut win = SettingsWindow::new();
        win.open();

        let (initial, dl) = win.build_draw_list(viewport, &cfg, &reg, &theme, None);
        validate_draw_list(&dl).expect("valid initial draw list");

        // Grab header near its left-middle (clear of close button) and drag.
        let grab_pt = Vec2::new(initial.x + 80.0, initial.y + 18.0);
        let (consumed, outcome) = win.handle_mouse_press(
            grab_pt,
            viewport,
            MouseButton::Left,
            Modifiers::default(),
            &cfg,
            &reg,
            &theme,
            None,
        );
        assert!(consumed);
        assert_eq!(outcome, SettingsOutcome::Redraw);
        assert!(win.is_dragging());

        // Drag far beyond bottom-right: position clamps strictly inside viewport.
        let (c_move, cursor, redraw) = win.handle_mouse_move(Vec2::new(5000.0, 5000.0), viewport);
        assert!(c_move && redraw);
        assert_eq!(cursor, CursorIcon::Grabbing);
        let moved = win.rect(viewport);
        assert!(moved.x + moved.width <= viewport.0 + 0.01);
        assert!(moved.y + moved.height <= viewport.1 + 0.01);
        assert!(win.handle_mouse_release(MouseButton::Left));
        assert!(!win.is_dragging());

        // Close button dismisses Settings and keeps pointer release captured so no orphan up leaks.
        let (c_close, close_out) =
            click_hit(&mut win, "settings:close", viewport, &cfg, &reg, &theme);
        assert!(c_close);
        assert_eq!(close_out, SettingsOutcome::Closed);
        assert!(!win.is_open());
        assert!(
            win.handle_mouse_release(MouseButton::Left),
            "matching release after clicking close must be consumed"
        );
        assert!(!win.handle_mouse_release(MouseButton::Left));
    }

    #[test]
    fn keybindings_recording_shows_live_keys_commits_and_resets_and_blur_cancels() {
        let viewport = (1440.0, 900.0);
        let mut cfg = StageLiveConfig::default();
        let mut reg = KeybindRegistry::default_for(StageModKey::Super);
        let theme = ThemeTokens::dark();
        let mut win = SettingsWindow::new();
        win.open_tab(SettingsTab::Keybindings);

        // Start recording FocusLeft (row 0, always visible without scrolling).
        let (consumed, out) = click_hit(
            &mut win,
            "settings:kb:rec:focus_left",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        assert!(consumed);
        assert_eq!(out, SettingsOutcome::Redraw);
        assert!(win.is_recording());

        // Hold Ctrl+Alt+Super -> ModifiersChanged triggers live redraw and lights up pills.
        let mods = Modifiers {
            ctrl: true,
            alt: true,
            shift: false,
            super_key: true,
        };
        assert!(win.handle_modifiers(mods));
        let model = win.model(&cfg, &reg, None);
        let SettingsPaneContent::Keybindings {
            recorder: Some(rec_m),
            ..
        } = model.pane
        else {
            panic!("expected active recorder");
        };
        assert!(rec_m.ctrl_held && rec_m.alt_held && rec_m.super_held && !rec_m.shift_held);
        assert_eq!(rec_m.live_preview, "Ctrl + Alt + Super + ...");

        // Press H -> live preview includes H, draw list validates cleanly.
        assert_eq!(
            win.handle_key_event(
                Some(KeyCode::KeyH),
                &Key::Character("h".into()),
                Some("h"),
                true,
                mods,
                &cfg,
                &reg
            ),
            SettingsOutcome::Redraw
        );
        let (_, rec_dl) = win.build_draw_list(viewport, &cfg, &reg, &theme, None);
        validate_draw_list(&rec_dl).expect("recording draw list validates");

        // Release H -> commits Ctrl+Alt+Super+H to StageLiveConfig.
        let commit = win.handle_key_event(
            Some(KeyCode::KeyH),
            &Key::Character("h".into()),
            None,
            false,
            mods,
            &cfg,
            &reg,
        );
        let SettingsOutcome::ApplyConfig { next, persist, .. } = commit else {
            panic!("expected ApplyConfig, got {commit:?}");
        };
        assert!(!persist);
        cfg = *next;
        reg.set_config(cfg.keybinds.clone());
        assert!(!win.is_recording());
        assert_eq!(
            reg.display_for(KeybindAction::FocusLeft),
            "Ctrl+Alt+Super+H"
        );

        // Reset FocusLeft restores default.
        let (_, rst) = click_hit(
            &mut win,
            "settings:kb:reset:focus_left",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        let SettingsOutcome::ApplyConfig { next, .. } = rst else {
            panic!("expected ApplyConfig on reset");
        };
        cfg = *next;
        reg.set_config(cfg.keybinds.clone());
        assert!(!reg.is_customized(KeybindAction::FocusLeft));

        // Blur cancels active recording cleanly.
        let _ = click_hit(
            &mut win,
            "settings:kb:rec:focus_left",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        assert!(win.is_recording());
        assert!(win.on_blur());
        assert!(!win.is_recording());
    }

    #[test]
    fn properties_edit_color_float_enum_bool_save_and_reset_work() {
        let viewport = (1440.0, 900.0);
        let mut cfg = StageLiveConfig::default();
        let reg = KeybindRegistry::default_for(StageModKey::Super);
        let theme = ThemeTokens::dark();
        let mut win = SettingsWindow::new();
        win.open_tab(SettingsTab::Colors);

        // 1. Enum cycle: ThemePreset dark -> high_contrast.
        let (_, out) = click_hit(
            &mut win,
            "settings:prop:next:theme_preset",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        let SettingsOutcome::ApplyConfig { next, .. } = out else {
            panic!("expected ApplyConfig for preset");
        };
        cfg = *next;
        assert_eq!(cfg.theme_preset.as_deref(), Some("high_contrast"));
        assert_eq!(cfg.theme, ThemeTokens::high_contrast());

        // 2. Color inline hex edit (invalid rejected cleanly, valid applies live).
        let _ = click_hit(
            &mut win,
            "settings:prop:edit:theme.accent",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        assert!(win.is_editing_text());
        // Clear buffer with Ctrl+U and type bad hex.
        win.handle_key_event(
            Some(KeyCode::KeyU),
            &Key::Character("u".into()),
            None,
            true,
            Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
            &cfg,
            &reg,
        );
        win.handle_text("#123");
        let bad = win.handle_key_event(
            Some(KeyCode::Enter),
            &Key::Named(NamedKey::Enter),
            None,
            true,
            Modifiers::default(),
            &cfg,
            &reg,
        );
        assert_eq!(bad, SettingsOutcome::Redraw);
        assert!(win.is_editing_text(), "invalid color keeps editor open");
        assert_eq!(win.status_tone, SettingsStatusTone::Error);

        // Replace with valid hex (without leading '#' to test flexible parsing).
        win.handle_key_event(
            Some(KeyCode::KeyU),
            &Key::Character("u".into()),
            None,
            true,
            Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
            &cfg,
            &reg,
        );
        win.handle_text("ff8800");
        let good = win.handle_key_event(
            Some(KeyCode::Enter),
            &Key::Named(NamedKey::Enter),
            None,
            true,
            Modifiers::default(),
            &cfg,
            &reg,
        );
        let SettingsOutcome::ApplyConfig { next, persist, .. } = good else {
            panic!("expected ApplyConfig on valid color");
        };
        assert!(!persist);
        cfg = *next;
        assert_eq!(cfg.theme.accent, Color::parse_hex("#ff8800").unwrap());

        // 3. Geometry tab: float stepper increments wm.gap.
        win.open_tab(SettingsTab::Geometry);
        let (_, inc) = click_hit(
            &mut win,
            "settings:prop:inc:wm.gap",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        let SettingsOutcome::ApplyConfig { next, .. } = inc else {
            panic!("expected ApplyConfig on wm.gap inc");
        };
        cfg = *next;
        assert!((cfg.wm.gap - 10.0).abs() < 1e-3);

        // 4. Behavior tab: enum toggle flips wm.navigation_mode, scroll reveals anim.enabled bool toggle.
        win.open_tab(SettingsTab::Behavior);
        let (_, nav_next) = click_hit(
            &mut win,
            "settings:prop:next:wm.navigation_mode",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        let SettingsOutcome::ApplyConfig { next, .. } = nav_next else {
            panic!("expected ApplyConfig on wm.navigation_mode next");
        };
        cfg = *next;
        assert_eq!(cfg.wm.navigation_mode, NavigationMode::RowSlide);
        let (rect, _) = win.build_draw_list(viewport, &cfg, &reg, &theme, None);
        win.handle_scroll(
            Vec2::new(rect.x + rect.width * 0.65, rect.y + rect.height * 0.5),
            viewport,
            -2.0,
            &cfg,
            &reg,
        );
        let (_, tog) = click_hit(
            &mut win,
            "settings:prop:toggle:anim.enabled",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        let SettingsOutcome::ApplyConfig { next, .. } = tog else {
            panic!("expected ApplyConfig on anim.enabled toggle");
        };
        cfg = *next;
        assert!(!cfg.anim.enabled);

        // 5. Save emits persist: true; on_save_result clears dirty flag.
        let (_, save) = click_hit(&mut win, "settings:save", viewport, &cfg, &reg, &theme);
        assert!(matches!(
            save,
            SettingsOutcome::ApplyConfig { persist: true, .. }
        ));
        win.on_save_result(Ok(1), Some(Path::new("/cfg/stage.json")));
        assert!(!win.is_dirty());
        assert_eq!(win.status_tone, SettingsStatusTone::Success);

        // 6. Reset All restores defaults cleanly.
        let (_, reset_all) =
            click_hit(&mut win, "settings:reset_all", viewport, &cfg, &reg, &theme);
        let SettingsOutcome::ApplyConfig { next, persist, .. } = reset_all else {
            panic!("expected ApplyConfig on reset_all");
        };
        assert!(!persist);
        assert_eq!(*next, StageLiveConfig::default());
    }

    #[test]
    fn all_tabs_validate_draw_list_cleanly() {
        let viewport = (1440.0, 900.0);
        let cfg = StageLiveConfig::default();
        let reg = KeybindRegistry::default_for(StageModKey::Super);
        let theme = ThemeTokens::dark();
        let mut win = SettingsWindow::new();
        for tab in SettingsTab::ALL {
            win.open_tab(tab);
            let (_, dl) = win.build_draw_list(viewport, &cfg, &reg, &theme, None);
            validate_draw_list(&dl).unwrap_or_else(|e| panic!("tab {tab:?} invalid: {e}"));
        }
    }

    #[test]
    fn dock_properties_edit_validate_and_reset_through_settings() {
        let viewport = (1440.0, 900.0);
        let mut cfg = StageLiveConfig::default();
        let reg = KeybindRegistry::default_for(StageModKey::Super);
        let theme = ThemeTokens::dark();
        let mut win = SettingsWindow::new();
        win.open_tab(SettingsTab::Behavior);

        // 1. Enum cycle dock.side Left -> Right.
        let (_, out) = click_hit(
            &mut win,
            "settings:prop:next:dock.side",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        let SettingsOutcome::ApplyConfig { next, .. } = out else {
            panic!("expected ApplyConfig for dock.side");
        };
        cfg = *next;
        assert_eq!(cfg.dock.side, DockSide::Right);

        // 2. Float stepper increments dock.width (240 -> 250).
        let (_, inc) = click_hit(
            &mut win,
            "settings:prop:inc:dock.width",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        let SettingsOutcome::ApplyConfig { next, .. } = inc else {
            panic!("expected ApplyConfig for dock.width inc");
        };
        cfg = *next;
        assert!((cfg.dock.width - 250.0).abs() < 1e-3);

        // 3. Inline text edit on dock.width rejects out-of-range values and applies valid width.
        let _ = click_hit(
            &mut win,
            "settings:prop:edit:dock.width",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        assert!(win.is_editing_text());
        win.handle_key_event(
            Some(KeyCode::KeyU),
            &Key::Character("u".into()),
            None,
            true,
            Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
            &cfg,
            &reg,
        );
        win.handle_text("999");
        assert_eq!(
            win.handle_key_event(
                Some(KeyCode::Enter),
                &Key::Named(NamedKey::Enter),
                None,
                true,
                Modifiers::default(),
                &cfg,
                &reg,
            ),
            SettingsOutcome::Redraw
        );
        assert!(
            win.is_editing_text(),
            "out-of-range dock.width stays in edit"
        );
        assert_eq!(win.status_tone, SettingsStatusTone::Error);

        win.handle_key_event(
            Some(KeyCode::KeyU),
            &Key::Character("u".into()),
            None,
            true,
            Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
            &cfg,
            &reg,
        );
        win.handle_text("320");
        let SettingsOutcome::ApplyConfig { next, .. } = win.handle_key_event(
            Some(KeyCode::Enter),
            &Key::Named(NamedKey::Enter),
            None,
            true,
            Modifiers::default(),
            &cfg,
            &reg,
        ) else {
            panic!("expected ApplyConfig for valid dock.width");
        };
        cfg = *next;
        assert!((cfg.dock.width - 320.0).abs() < 1e-3);

        // 4. Bool toggles flip dock.collapsed and dock.minimap_visible.
        let (_, tog_col) = click_hit(
            &mut win,
            "settings:prop:toggle:dock.collapsed",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        let SettingsOutcome::ApplyConfig { next, .. } = tog_col else {
            panic!("expected ApplyConfig for dock.collapsed");
        };
        cfg = *next;
        assert!(cfg.dock.collapsed);

        let (_, tog_mm) = click_hit(
            &mut win,
            "settings:prop:toggle:dock.minimap_visible",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        let SettingsOutcome::ApplyConfig { next, .. } = tog_mm else {
            panic!("expected ApplyConfig for dock.minimap_visible");
        };
        cfg = *next;
        assert!(!cfg.dock.minimap_visible);

        // DockController accepts the edited DockConfig verbatim.
        let mut dock = crate::dock::DockController::new(crate::dock::DockConfig::default());
        dock.set_config(cfg.dock.clone());
        assert_eq!(dock.config(), &cfg.dock);

        // Reset Tab restores all 4 DockConfig properties to defaults.
        let (_, reset_tab) =
            click_hit(&mut win, "settings:reset_tab", viewport, &cfg, &reg, &theme);
        let SettingsOutcome::ApplyConfig { next, .. } = reset_tab else {
            panic!("expected ApplyConfig on Behavior reset_tab");
        };
        assert_eq!(next.dock, crate::dock::DockConfig::default());
    }

    #[test]
    fn colors_tab_reset_preserves_geometry_theme_dimensions() {
        let viewport = (1440.0, 900.0);
        let mut cfg = StageLiveConfig::default();
        let reg = KeybindRegistry::default_for(StageModKey::Super);
        let theme = ThemeTokens::dark();
        let mut win = SettingsWindow::new();

        // Customize colors AND Geometry tab theme dimensions.
        cfg.theme_preset = Some("warm".to_owned());
        cfg.theme = ThemeTokens::warm();
        cfg.theme.accent = Color::parse_hex("#ff00aa").unwrap();
        cfg.theme.font_px = 18.0;
        cfg.theme.bar_height = 40.0;
        cfg.theme.titlebar_height = 34.0;
        cfg.theme.spacing = 12.0;
        cfg.theme.radius_sm = 6.0;
        cfg.theme.radius_md = 14.0;
        cfg.theme.border_width = 3.5;

        win.open_tab(SettingsTab::Colors);
        let (_, reset_tab) =
            click_hit(&mut win, "settings:reset_tab", viewport, &cfg, &reg, &theme);
        let SettingsOutcome::ApplyConfig { next, .. } = reset_tab else {
            panic!("expected ApplyConfig on Colors reset_tab");
        };
        assert_eq!(next.theme_preset, StageLiveConfig::default().theme_preset);
        assert_eq!(next.theme.accent, ThemeTokens::dark().accent);
        assert_eq!(next.theme.bg_panel, ThemeTokens::dark().bg_panel);
        assert!((next.theme.font_px - 18.0).abs() < 1e-3);
        assert!((next.theme.bar_height - 40.0).abs() < 1e-3);
        assert!((next.theme.titlebar_height - 34.0).abs() < 1e-3);
        assert!((next.theme.spacing - 12.0).abs() < 1e-3);
        assert!((next.theme.radius_sm - 6.0).abs() < 1e-3);
        assert!((next.theme.radius_md - 14.0).abs() < 1e-3);
        assert!((next.theme.border_width - 3.5).abs() < 1e-3);
    }

    #[test]
    fn non_left_mouse_press_captures_and_consumes_matching_release() {
        let viewport = (1440.0, 900.0);
        let cfg = StageLiveConfig::default();
        let reg = KeybindRegistry::default_for(StageModKey::Super);
        let theme = ThemeTokens::dark();
        let mut win = SettingsWindow::new();
        win.open();
        let (rect, _) = win.build_draw_list(viewport, &cfg, &reg, &theme, None);
        let inside = Vec2::new(rect.x + rect.width * 0.5, rect.y + rect.height * 0.5);

        for btn in [MouseButton::Right, MouseButton::Middle] {
            let (consumed, outcome) = win.handle_mouse_press(
                inside,
                viewport,
                btn,
                Modifiers::default(),
                &cfg,
                &reg,
                &theme,
                None,
            );
            assert!(consumed);
            assert_eq!(outcome, SettingsOutcome::Ignored);
            assert!(win.has_pointer_capture());
            assert!(win.handle_mouse_release(btn));
            assert!(!win.has_pointer_capture());
            assert!(!win.handle_mouse_release(btn));
        }
    }

    #[test]
    fn recording_stale_mods_after_shift_release_still_cancels_on_escape() {
        let viewport = (1440.0, 900.0);
        let cfg = StageLiveConfig::default();
        let reg = KeybindRegistry::default_for(StageModKey::Super);
        let theme = ThemeTokens::dark();
        let mut win = SettingsWindow::new();
        win.open_tab(SettingsTab::Keybindings);

        let shift = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        let (rect, dl) = win.build_draw_list(viewport, &cfg, &reg, &theme, None);
        let hb = dl
            .hit_boxes
            .iter()
            .find(|h| h.id == "settings:kb:rec:focus_left")
            .expect("rec hit box");
        let pt = Vec2::new(
            rect.x + hb.rect[0] + hb.rect[2] * 0.5,
            rect.y + hb.rect[1] + hb.rect[3] * 0.5,
        );
        let (consumed, _) = win.handle_mouse_press(
            pt,
            viewport,
            MouseButton::Left,
            shift,
            &cfg,
            &reg,
            &theme,
            None,
        );
        assert!(consumed);
        assert!(win.is_recording());

        // Release ShiftLeft BEFORE ModifiersChanged arrives (host still passes stale `shift`).
        assert_eq!(
            win.handle_key_event(
                Some(KeyCode::ShiftLeft),
                &Key::Named(NamedKey::Shift),
                None,
                false,
                shift,
                &cfg,
                &reg,
            ),
            SettingsOutcome::Redraw
        );
        // Press Escape while host still has stale `shift`: must cancel, NOT bind Shift+Escape.
        assert_eq!(
            win.handle_key_event(
                Some(KeyCode::Escape),
                &Key::Named(NamedKey::Escape),
                None,
                true,
                shift,
                &cfg,
                &reg,
            ),
            SettingsOutcome::Redraw
        );
        assert!(!win.is_recording());
    }

    #[test]
    fn settings_and_dock_roundtrip_stage_config_keybinds_and_palette_shortcuts() {
        let mut cfg = StageLiveConfig {
            dock: crate::dock::DockConfig {
                side: DockSide::Right,
                width: 310.0,
                collapsed: true,
                minimap_visible: false,
            },
            ..StageLiveConfig::default()
        };
        let dock_chord = KeyChord::parse("Ctrl+Alt+D").unwrap();
        let minimap_chord = KeyChord::parse("Ctrl+Shift+M").unwrap();
        let settings_chord = KeyChord::parse("Ctrl+Alt+S").unwrap();
        cfg.keybinds
            .set_for(KeybindAction::ToggleDock, dock_chord, StageModKey::Super);
        cfg.keybinds.set_for(
            KeybindAction::ToggleMinimap,
            minimap_chord,
            StageModKey::Super,
        );
        cfg.keybinds.set_for(
            KeybindAction::ToggleSettings,
            settings_chord,
            StageModKey::Super,
        );

        let dir =
            std::env::temp_dir().join(format!("glyph3d-stui-integration-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp config dir");
        let tmp = dir.join("stage.json");
        crate::live_config::save_live_config(&tmp, &cfg).expect("save combined stage.json");
        let loaded = crate::live_config::load_live_config(&tmp).expect("load combined stage.json");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(loaded, cfg);

        let reg = KeybindRegistry::new(StageModKey::Super, loaded.keybinds.clone());
        assert_eq!(
            reg.lookup_command(dock_chord.code, dock_chord.modifiers()),
            Some(crate::input::HostKeyCommand::ToggleDock)
        );
        assert_eq!(
            reg.lookup_command(minimap_chord.code, minimap_chord.modifiers()),
            Some(crate::input::HostKeyCommand::ToggleMinimap)
        );
        assert_eq!(
            reg.lookup_command(settings_chord.code, settings_chord.modifiers()),
            Some(crate::input::HostKeyCommand::ToggleSettings)
        );
        let super_only = Modifiers {
            super_key: true,
            ..Modifiers::default()
        };
        assert_eq!(reg.lookup_command(KeyCode::KeyB, super_only), None);
        assert_eq!(reg.lookup_command(KeyCode::Backslash, super_only), None);
        assert_eq!(reg.lookup_command(KeyCode::KeyM, super_only), None);
        assert_eq!(reg.lookup_command(KeyCode::Comma, super_only), None);

        let mut palette = crate::palette::CommandPalette::new(StageModKey::Super);
        palette.refresh_shortcuts(&reg);
        let items = palette.model().items;
        let find_shortcut = |title: &str| {
            items
                .iter()
                .find(|(t, _)| t == title)
                .map(|(_, s)| s.clone())
        };
        assert_eq!(
            find_shortcut("Open Settings").as_deref(),
            Some("Ctrl+Alt+S")
        );
        assert_eq!(
            find_shortcut("Toggle Dock Sidebar").as_deref(),
            Some("Ctrl+Alt+D")
        );
        assert_eq!(
            find_shortcut("Toggle Minimap").as_deref(),
            Some("Ctrl+Shift+M")
        );

        // Verify DockSidebarModel reflects SettingsWindow::is_open() cleanly.
        let mut win = SettingsWindow::new();
        let theme = ThemeTokens::dark();
        for open in [false, true] {
            if open {
                win.open();
            } else {
                win.close();
            }
            let dock_model = glyph_ui::DockSidebarModel {
                side: loaded.dock.side,
                output_name: "stage-0".to_owned(),
                workspaces: vec![(1, "1".to_owned(), true, false)],
                focused_title: "shell".to_owned(),
                projection_label: "2D".to_owned(),
                overview: false,
                fit_all_overview: false,
                minimap_visible: loaded.dock.minimap_visible,
                settings_open: win.is_open(),
                window_count: 1,
                notice: None,
                surfaces: Vec::new(),
                surface_scroll: 0,
                hidden_terminals: Vec::new(),
                hidden_scroll: 0,
                moving: false,
                resizing: false,
            };
            let dl = glyph_ui::build_dock_sidebar(&dock_model, (loaded.dock.width, 900.0), &theme);
            validate_draw_list(&dl).expect("dock sidebar draw list valid");
        }
    }

    #[test]
    fn primary_modifier_switches_live_persists_and_resets_in_settings() {
        let viewport = (1440.0, 900.0);
        let mut cfg = StageLiveConfig::default();
        let mut reg = KeybindRegistry::default_for(StageModKey::Super);
        let theme = ThemeTokens::dark();
        let mut win = SettingsWindow::new();
        win.open_tab(SettingsTab::Behavior);

        // 1. Cycle Primary Modifier Super -> Ctrl+Alt live via Settings Behavior & Dock tab.
        let (_, out) = click_hit(
            &mut win,
            "settings:prop:next:keybinds.wm_mod",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        let SettingsOutcome::ApplyConfig {
            next,
            persist,
            clear_cli_wm_mod,
        } = out
        else {
            panic!("expected ApplyConfig for keybinds.wm_mod");
        };
        assert!(!persist);
        assert!(clear_cli_wm_mod);
        cfg = *next;
        assert_eq!(cfg.keybinds.wm_mod, Some(StageModKey::CtrlAlt));
        reg.set_wm_mod_and_config(StageModKey::CtrlAlt, cfg.keybinds.clone());

        // Palette shortcuts and Keybindings tab reflect Ctrl+Alt immediately.
        let mut palette = crate::palette::CommandPalette::new(StageModKey::Super);
        palette.refresh_shortcuts(&reg);
        let items = palette.model().items;
        let find_shortcut = |title: &str| {
            items
                .iter()
                .find(|(t, _)| t == title)
                .map(|(_, s)| s.clone())
        };
        assert_eq!(find_shortcut("New Terminal").as_deref(), Some("Ctrl+Alt+T"));
        assert_eq!(
            find_shortcut("Toggle Dock Sidebar").as_deref(),
            Some("Ctrl+Alt+B")
        );
        assert_eq!(
            find_shortcut("Open 3D Repo").as_deref(),
            Some("Ctrl+Alt+Shift+B")
        );

        // 2. Persist through stage.json save/load round-trip.
        let dir = std::env::temp_dir().join(format!("glyph3d-wm-mod-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let tmp = dir.join("stage.json");
        crate::live_config::save_live_config(&tmp, &cfg).expect("save stage.json");
        let loaded = crate::live_config::load_live_config(&tmp).expect("load stage.json");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(loaded.keybinds.wm_mod, Some(StageModKey::CtrlAlt));

        // 3. Reset on Primary Modifier restores Super (clearing wm_mod override + CLI override).
        let (_, rst) = click_hit(
            &mut win,
            "settings:prop:reset:keybinds.wm_mod",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        let SettingsOutcome::ApplyConfig {
            next,
            clear_cli_wm_mod,
            ..
        } = rst
        else {
            panic!("expected ApplyConfig on wm_mod reset");
        };
        assert_eq!(next.keybinds.wm_mod, None);
        assert!(clear_cli_wm_mod);

        // 4. Booting with CLI `--stage-mod ctrl-alt` while stage.json already has
        // `keybinds.wm_mod = Some(Super)`: UI must display active `Ctrl+Alt` (modified=true),
        // flipping must switch to Super + signal `clear_cli_wm_mod = true`, Reset/ResetAll must
        // restore `None` + `clear_cli_wm_mod = true`, while unrelated edits/Save keep CLI override.
        let mut cli_cfg = StageLiveConfig::default();
        cli_cfg.keybinds.wm_mod = Some(StageModKey::Super);
        let cli_reg = KeybindRegistry::new(StageModKey::CtrlAlt, cli_cfg.keybinds.clone());

        let m = win.model(&cli_cfg, &cli_reg, None);
        let SettingsPaneContent::Properties { rows } = m.pane else {
            panic!("expected Behavior properties pane");
        };
        let wm_row = rows
            .iter()
            .find(|r| r.key == "keybinds.wm_mod")
            .expect("keybinds.wm_mod row");
        assert!(
            wm_row.modified,
            "active Ctrl+Alt must show modified=true even when stage.json has wm_mod=super"
        );
        assert_eq!(
            wm_row.value,
            SettingsPropertyValue::Enum {
                value: "Ctrl+Alt".to_owned()
            }
        );

        let (_, flip) = click_hit(
            &mut win,
            "settings:prop:next:keybinds.wm_mod",
            viewport,
            &cli_cfg,
            &cli_reg,
            &theme,
        );
        let SettingsOutcome::ApplyConfig {
            next,
            clear_cli_wm_mod,
            ..
        } = flip
        else {
            panic!("expected ApplyConfig when flipping CLI CtrlAlt -> Super");
        };
        assert_eq!(next.keybinds.wm_mod, Some(StageModKey::Super));
        assert!(clear_cli_wm_mod);

        let (_, rst_prop) = click_hit(
            &mut win,
            "settings:prop:reset:keybinds.wm_mod",
            viewport,
            &cli_cfg,
            &cli_reg,
            &theme,
        );
        let SettingsOutcome::ApplyConfig {
            next,
            clear_cli_wm_mod,
            ..
        } = rst_prop
        else {
            panic!("expected ApplyConfig on wm_mod reset with CLI override");
        };
        assert_eq!(next.keybinds.wm_mod, None);
        assert!(clear_cli_wm_mod);

        let (_, rst_cli) = click_hit(
            &mut win,
            "settings:reset_all",
            viewport,
            &cli_cfg,
            &cli_reg,
            &theme,
        );
        let SettingsOutcome::ApplyConfig {
            next,
            clear_cli_wm_mod,
            ..
        } = rst_cli
        else {
            panic!("expected ApplyConfig on reset_all");
        };
        assert_eq!(next.keybinds.wm_mod, None);
        assert!(clear_cli_wm_mod);

        // Unrelated setting edit & Save preserve active CLI `--stage-mod` override.
        let (_, dock_inc) = click_hit(
            &mut win,
            "settings:prop:inc:dock.width",
            viewport,
            &cli_cfg,
            &cli_reg,
            &theme,
        );
        let SettingsOutcome::ApplyConfig {
            clear_cli_wm_mod, ..
        } = dock_inc
        else {
            panic!("expected ApplyConfig on dock.width inc");
        };
        assert!(!clear_cli_wm_mod);

        let (_, save) = click_hit(
            &mut win,
            "settings:save",
            viewport,
            &cli_cfg,
            &cli_reg,
            &theme,
        );
        let SettingsOutcome::ApplyConfig {
            persist,
            clear_cli_wm_mod,
            ..
        } = save
        else {
            panic!("expected ApplyConfig on save");
        };
        assert!(persist);
        assert!(!clear_cli_wm_mod);
    }

    #[test]
    fn fuzzy_match_score_ranks_exact_prefix_boundary_subsequence_and_multi_token() {
        let exact = fuzzy_match_score("dock.width", &[("dock.width", 40)]).unwrap();
        let prefix = fuzzy_match_score("dock", &[("dock.width", 40)]).unwrap();
        let boundary = fuzzy_match_score("width", &[("dock.width", 40)]).unwrap();
        let subseq = fuzzy_match_score("dkw", &[("dock.width", 40)]).unwrap();
        assert!(exact > prefix);
        assert!(prefix > boundary);
        assert!(boundary > subseq);
        assert!(subseq > 0);

        // Multi-token query matches across separate fields and rejects missing tokens.
        assert!(fuzzy_match_score("dock width", &[("Dock Sidebar Width", 50)]).is_some());
        assert!(fuzzy_match_score("super t", &[("Super+T", 50)]).is_some());
        assert!(fuzzy_match_score("dock zzz", &[("Dock Sidebar Width", 50)]).is_none());

        // UTF-8 multi-byte queries never panic.
        assert!(fuzzy_match_score("café", &[("Café Theme", 50)]).is_some());
        assert!(fuzzy_match_score("日本語", &[("Dock Width", 50)]).is_none());
    }

    #[test]
    fn fuzzy_search_across_keybindings_and_properties_ranks_scopes_and_edits_in_place() {
        let viewport = (1440.0, 900.0);
        let mut cfg = StageLiveConfig::default();
        let mut reg = KeybindRegistry::default_for(StageModKey::Super);
        let theme = ThemeTokens::dark();
        let mut win = SettingsWindow::new();
        win.open();
        assert!(win.is_search_focused());

        // 1. Search by keybinding chord `"super+t"` ranks New Terminal #1.
        assert_eq!(win.handle_text("super+t"), SettingsOutcome::Redraw);
        let m = win.model(&cfg, &reg, None);
        let SettingsPaneContent::SearchResults { rows, .. } = &m.pane else {
            panic!("expected unified SearchResults pane");
        };
        assert!(!rows.is_empty());
        assert!(matches!(
            &rows[0],
            SettingsSearchItem::Keybind(kb) if kb.action_id == "spawn_terminal"
        ));

        // 2. Search `"shift+b"` ranks Open 3D Repo #1.
        win.handle_key_event(
            Some(KeyCode::KeyU),
            &Key::Character("u".into()),
            None,
            true,
            Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
            &cfg,
            &reg,
        );
        win.handle_text("shift+b");
        let m = win.model(&cfg, &reg, None);
        let SettingsPaneContent::SearchResults { rows, .. } = &m.pane else {
            panic!("expected SearchResults for shift+b");
        };
        assert!(matches!(
            &rows[0],
            SettingsSearchItem::Keybind(kb) if kb.action_id == "spawn_repo_scene"
        ));

        // 3. Cross-category search `"minimap"` matches BOTH keybind + property, updates left tab
        // badge counts, and allows in-place toggle + in-place live keybind recording!
        win.handle_key_event(
            Some(KeyCode::KeyU),
            &Key::Character("u".into()),
            None,
            true,
            Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
            &cfg,
            &reg,
        );
        win.handle_text("minimap");
        let m = win.model(&cfg, &reg, None);
        assert_eq!(m.search.query, "minimap");
        assert!(m.search.scope_all);
        assert!(m.search.match_count >= 2);
        let kb_tab = m.tabs.iter().find(|t| t.id == "keybindings").unwrap();
        let behav_tab = m.tabs.iter().find(|t| t.id == "behavior").unwrap();
        assert!(kb_tab.count >= 1);
        assert!(behav_tab.count >= 1);

        let (_, dl) = win.build_draw_list(viewport, &cfg, &reg, &theme, None);
        validate_draw_list(&dl).expect("minimap SearchResults draw list valid");

        // Toggle Show Workspace Minimap property in-place directly from SearchResults.
        let (_, tog) = click_hit(
            &mut win,
            "settings:prop:toggle:dock.minimap_visible",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        let SettingsOutcome::ApplyConfig { next, .. } = tog else {
            panic!("expected ApplyConfig toggling dock.minimap_visible inside search results");
        };
        cfg = *next;
        assert!(!cfg.dock.minimap_visible);
        assert_eq!(win.search_query(), "minimap");

        // Start live keybind recording directly inside SearchResults and commit a new chord.
        let (_, rec_start) = click_hit(
            &mut win,
            "settings:kb:rec:toggle_minimap",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        assert_eq!(rec_start, SettingsOutcome::Redraw);
        assert!(win.is_recording());
        let (_, rec_dl) = win.build_draw_list(viewport, &cfg, &reg, &theme, None);
        validate_draw_list(&rec_dl).expect("recording inside SearchResults validates");

        let ctrl_alt = Modifiers {
            ctrl: true,
            alt: true,
            ..Modifiers::default()
        };
        win.handle_modifiers(ctrl_alt);
        win.handle_key_event(
            Some(KeyCode::KeyM),
            &Key::Character("m".into()),
            Some("m"),
            true,
            ctrl_alt,
            &cfg,
            &reg,
        );
        let SettingsOutcome::ApplyConfig { next, .. } = win.handle_key_event(
            Some(KeyCode::KeyM),
            &Key::Character("m".into()),
            None,
            false,
            ctrl_alt,
            &cfg,
            &reg,
        ) else {
            panic!("expected ApplyConfig committing keybind inside search results");
        };
        cfg = *next;
        reg.set_config(cfg.keybinds.clone());
        assert_eq!(reg.display_for(KeybindAction::ToggleMinimap), "Ctrl+Alt+M");
        assert_eq!(win.search_query(), "minimap");

        // 4. Clicking a left tab scopes search to that tab; clicking All restores cross-category.
        let (_, scoped) = click_hit(
            &mut win,
            "settings:tab:behavior",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        assert_eq!(scoped, SettingsOutcome::Redraw);
        let m_scoped = win.model(&cfg, &reg, None);
        assert!(!m_scoped.search.scope_all);
        assert!(matches!(
            m_scoped.pane,
            SettingsPaneContent::Properties { .. }
        ));
        let (_, scoped_dl) = win.build_draw_list(viewport, &cfg, &reg, &theme, None);
        validate_draw_list(&scoped_dl).expect("scoped search draw list valid");

        let (_, all_again) = click_hit(
            &mut win,
            "settings:search:scope_all",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        assert_eq!(all_again, SettingsOutcome::Redraw);
        assert!(win.model(&cfg, &reg, None).search.scope_all);

        // 5. Search by config key (`dock.width`) and current value (`240px`) works.
        let (_, cleared) = click_hit(
            &mut win,
            "settings:search:clear",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        assert_eq!(cleared, SettingsOutcome::Redraw);
        assert!(win.search_query().is_empty());

        win.handle_text("240px");
        let m_val = win.model(&cfg, &reg, None);
        let SettingsPaneContent::SearchResults { rows, .. } = &m_val.pane else {
            panic!("expected SearchResults for value search");
        };
        assert!(rows.iter().any(|item| matches!(
            item,
            SettingsSearchItem::Property { row, .. } if row.key == "dock.width"
        )));

        // 6. Zero-match query renders clean empty state and passes draw-list validation.
        win.handle_text("zzzz_no_match");
        let m_empty = win.model(&cfg, &reg, None);
        assert_eq!(m_empty.search.match_count, 0);
        let (_, empty_dl) = win.build_draw_list(viewport, &cfg, &reg, &theme, None);
        validate_draw_list(&empty_dl).expect("empty search draw list valid");
        assert!(empty_dl
            .texts
            .iter()
            .any(|t| t.text == "No matching settings or keybindings"));
    }

    #[test]
    fn search_escape_cascade_scroll_reset_utf8_and_blur_work() {
        let viewport = (1440.0, 900.0);
        let cfg = StageLiveConfig::default();
        let reg = KeybindRegistry::default_for(StageModKey::Super);
        let theme = ThemeTokens::dark();
        let mut win = SettingsWindow::new();
        win.open_tab(SettingsTab::Keybindings);

        // Scroll down first, then typing into search must reset scroll_offset to 0.
        let _ = win.handle_scroll(Vec2::new(720.0, 450.0), viewport, -3.0, &cfg, &reg);
        assert!(win.scroll_offset > 0);
        win.handle_text("dock");
        assert_eq!(win.scroll_offset, 0);

        // UTF-8 IME text append and Backspace pop one full scalar cleanly.
        win.handle_text("é");
        assert_eq!(win.search_query(), "docké");
        win.handle_key_event(
            Some(KeyCode::Backspace),
            &Key::Named(NamedKey::Backspace),
            None,
            true,
            Modifiers::default(),
            &cfg,
            &reg,
        );
        assert_eq!(win.search_query(), "dock");

        // Blur clears search_focused cursor highlight while keeping query; `/` or Ctrl+F re-focuses.
        assert!(win.on_blur());
        assert!(!win.is_search_focused());
        assert_eq!(win.search_query(), "dock");
        assert_eq!(
            win.handle_key_event(
                Some(KeyCode::Slash),
                &Key::Character("/".into()),
                Some("/"),
                true,
                Modifiers::default(),
                &cfg,
                &reg,
            ),
            SettingsOutcome::Redraw
        );
        assert!(win.is_search_focused());
        assert_eq!(win.search_query(), "dock");

        // 4-step Escape cascade:
        // (1) Recording active -> Esc cancels recording only.
        let _ = click_hit(
            &mut win,
            "settings:kb:rec:toggle_dock",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        assert!(win.is_recording());
        assert_eq!(
            win.handle_key_event(
                Some(KeyCode::Escape),
                &Key::Named(NamedKey::Escape),
                None,
                true,
                Modifiers::default(),
                &cfg,
                &reg,
            ),
            SettingsOutcome::Redraw
        );
        assert!(!win.is_recording());
        assert_eq!(win.search_query(), "dock");
        assert!(win.is_open());

        // (2) Property text edit active -> Esc cancels edit only.
        let _ = click_hit(
            &mut win,
            "settings:prop:edit:dock.width",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        assert!(win.is_editing_text());
        assert_eq!(
            win.handle_key_event(
                Some(KeyCode::Escape),
                &Key::Named(NamedKey::Escape),
                None,
                true,
                Modifiers::default(),
                &cfg,
                &reg,
            ),
            SettingsOutcome::Redraw
        );
        assert!(!win.is_editing_text());
        assert_eq!(win.search_query(), "dock");
        assert!(win.is_open());

        // (3) Non-empty search query -> Esc clears search query (keeps Settings open).
        assert_eq!(
            win.handle_key_event(
                Some(KeyCode::Escape),
                &Key::Named(NamedKey::Escape),
                None,
                true,
                Modifiers::default(),
                &cfg,
                &reg,
            ),
            SettingsOutcome::Redraw
        );
        assert!(win.search_query().is_empty());
        assert!(win.is_open());

        // (4) Empty search query -> Esc closes Settings window.
        assert_eq!(
            win.handle_key_event(
                Some(KeyCode::Escape),
                &Key::Named(NamedKey::Escape),
                None,
                true,
                Modifiers::default(),
                &cfg,
                &reg,
            ),
            SettingsOutcome::Closed
        );
        assert!(!win.is_open());
    }

    #[test]
    fn search_precision_and_transient_recorder_editor_cleanup_regressions() {
        let viewport = (1440.0, 900.0);
        let mut cfg = StageLiveConfig::default();
        let mut reg = KeybindRegistry::default_for(StageModKey::Super);
        let theme = ThemeTokens::dark();
        let mut win = SettingsWindow::new();
        win.open_tab(SettingsTab::Colors);

        // 1. `"minimap"` matches ONLY the 2 minimap items (Toggle Minimap + Show Minimap),
        // never dumping all 16 Behavior properties via loose category keywords.
        win.handle_text("minimap");
        let m_mini = win.model(&cfg, &reg, None);
        assert_eq!(m_mini.search.match_count, 2);
        let kb_tab = m_mini.tabs.iter().find(|t| t.id == "keybindings").unwrap();
        let behav_tab = m_mini.tabs.iter().find(|t| t.id == "behavior").unwrap();
        assert_eq!(kb_tab.count, 1);
        assert_eq!(behav_tab.count, 1);

        // 2. Starting recording inside SearchResults while underlying tab is Colors, then
        // clicking `[×]` clear must clear `recorder` so it never invisibly hijacks keys on Colors.
        let _ = click_hit(
            &mut win,
            "settings:kb:rec:toggle_minimap",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        assert!(win.is_recording());
        let (_, cleared) = click_hit(
            &mut win,
            "settings:search:clear",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        assert_eq!(cleared, SettingsOutcome::Redraw);
        assert!(!win.is_recording());
        assert!(!win.is_editing_text());

        // 3. `"dock"` matches only actual dock items (1 keybind + 4 dock properties = 5),
        // never matching all 38 keybindings or all 16 Behavior properties.
        win.handle_text("dock");
        let m_dock = win.model(&cfg, &reg, None);
        let kb_dock = m_dock.tabs.iter().find(|t| t.id == "keybindings").unwrap();
        let behav_dock = m_dock.tabs.iter().find(|t| t.id == "behavior").unwrap();
        assert_eq!(kb_dock.count, 1);
        assert_eq!(behav_dock.count, 4);
        assert_eq!(m_dock.search.match_count, 5);

        // Category prefix queries still match their whole category cleanly.
        win.open_tab(SettingsTab::Colors);
        win.handle_text("behavior");
        assert_eq!(
            win.model(&cfg, &reg, None).search.match_count,
            PropId::for_tab(SettingsTab::Behavior).len()
        );
        win.open_tab(SettingsTab::Colors);
        win.handle_text("keybind");
        let m_kb = win.model(&cfg, &reg, None);
        let kb_only = m_kb.tabs.iter().find(|t| t.id == "keybindings").unwrap();
        let behav_kb = m_kb.tabs.iter().find(|t| t.id == "behavior").unwrap();
        assert_eq!(kb_only.count, KeybindAction::ALL.len());
        // `keybinds.wm_mod` (Primary Modifier) also legitimately matches `"keybind"`.
        assert_eq!(behav_kb.count, 1);
        assert_eq!(m_kb.search.match_count, KeybindAction::ALL.len() + 1);

        // 4. Clicking any property control (`toggle`, `next`, `inc`, `reset`) inside unified
        // SearchResults cancels active recording; clicking `kb:reset` cancels active text edit;
        // clicking `scope_all` cancels active recording/editing.
        win.open_tab(SettingsTab::Keybindings);
        win.handle_text("dock");
        for hit_id in [
            "settings:prop:toggle:dock.collapsed",
            "settings:prop:next:dock.side",
            "settings:prop:inc:dock.width",
            "settings:prop:reset:dock.width",
        ] {
            let _ = click_hit(
                &mut win,
                "settings:kb:rec:toggle_dock",
                viewport,
                &cfg,
                &reg,
                &theme,
            );
            assert!(win.is_recording(), "recorder active before {hit_id}");
            let (_, out) = click_hit(&mut win, hit_id, viewport, &cfg, &reg, &theme);
            if let SettingsOutcome::ApplyConfig { next, .. } = out {
                cfg = *next;
            }
            assert!(!win.is_recording(), "{hit_id} must clear active recorder");
        }

        // Active text editor is cleared by clicking a keybind reset button.
        cfg.keybinds.set_for(
            KeybindAction::ToggleDock,
            KeyChord::parse("Ctrl+Alt+D").unwrap(),
            StageModKey::Super,
        );
        reg.set_config(cfg.keybinds.clone());
        let _ = click_hit(
            &mut win,
            "settings:prop:edit:dock.width",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        assert!(win.is_editing_text());
        let _ = click_hit(
            &mut win,
            "settings:kb:reset:toggle_dock",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        assert!(!win.is_editing_text());

        // Clicking `scope_all` clears active editing on a scoped tab.
        let _ = click_hit(
            &mut win,
            "settings:tab:behavior",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        let _ = click_hit(
            &mut win,
            "settings:prop:edit:dock.width",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        assert!(win.is_editing_text());
        let _ = click_hit(
            &mut win,
            "settings:search:scope_all",
            viewport,
            &cfg,
            &reg,
            &theme,
        );
        assert!(!win.is_editing_text());
    }

    #[test]
    fn settings_search_finds_kill_focused_by_label_and_shortcut() {
        let cfg = StageLiveConfig::default();
        let reg = KeybindRegistry::default_for(StageModKey::Super);
        let theme = ThemeTokens::dark();
        let mut win = SettingsWindow::new();
        win.open_tab(SettingsTab::Keybindings);

        // Search by "kill" must surface `kill_focused`.
        for ch in "kill".chars() {
            let s = ch.to_string();
            let _ = win.handle_text(&s);
        }
        let (_, dl_kill) = win.build_draw_list((1440.0, 900.0), &cfg, &reg, &theme, None);
        validate_draw_list(&dl_kill).expect("settings kill search valid");
        assert!(
            dl_kill
                .hit_boxes
                .iter()
                .any(|h| h.id == "settings:kb:rec:kill_focused"),
            "search 'kill' must list KillFocused keybind row"
        );

        // Clear and search by shortcut ("super+x" / "cmd+x") must also surface `kill_focused`.
        let _ = click_hit(
            &mut win,
            "settings:search:clear",
            (1440.0, 900.0),
            &cfg,
            &reg,
            &theme,
        );
        let shortcut_query = reg
            .display_for(KeybindAction::KillFocused)
            .to_ascii_lowercase();
        let _ = win.handle_text(&shortcut_query);
        let (_, dl_key) = win.build_draw_list((1440.0, 900.0), &cfg, &reg, &theme, None);
        validate_draw_list(&dl_key).expect("settings shortcut search valid");
        assert!(
            dl_key
                .hit_boxes
                .iter()
                .any(|h| h.id == "settings:kb:rec:kill_focused"),
            "search '{shortcut_query}' must list KillFocused keybind row"
        );
    }

    #[test]
    fn settings_search_finds_split_keybinds_fit_all_and_3d_camera_props() {
        let cfg = StageLiveConfig::default();
        let reg = KeybindRegistry::default_for(StageModKey::Super);
        let theme = ThemeTokens::dark();
        let mut win = SettingsWindow::new();
        win.open_tab(SettingsTab::Keybindings);

        // Search "split" surfaces both Mod+D and Mod+Shift+D keybinds.
        let _ = win.handle_text("split");
        let (_, dl_split) = win.build_draw_list((1440.0, 900.0), &cfg, &reg, &theme, None);
        validate_draw_list(&dl_split).expect("split search valid");
        assert!(dl_split
            .hit_boxes
            .iter()
            .any(|h| h.id == "settings:kb:rec:split_terminal_vertical"));
        assert!(dl_split
            .hit_boxes
            .iter()
            .any(|h| h.id == "settings:kb:rec:split_terminal_horizontal"));

        // Clear and search "yaw" across all tabs surfaces `compose.perspective_yaw_deg`.
        let _ = click_hit(
            &mut win,
            "settings:search:clear",
            (1440.0, 900.0),
            &cfg,
            &reg,
            &theme,
        );
        let _ = win.handle_text("yaw");
        let (_, dl_yaw) = win.build_draw_list((1440.0, 900.0), &cfg, &reg, &theme, None);
        validate_draw_list(&dl_yaw).expect("yaw search valid");
        assert!(dl_yaw
            .hit_boxes
            .iter()
            .any(|h| h.id == "settings:prop:inc:compose.perspective_yaw_deg"));

        // Clear and search "navigation" surfaces `wm.navigation_mode`, and stepping cycles
        // Camera Pan <-> Row Slide cleanly.
        let mut cfg = cfg;
        let _ = click_hit(
            &mut win,
            "settings:search:clear",
            (1440.0, 900.0),
            &cfg,
            &reg,
            &theme,
        );
        let _ = win.handle_text("navigation");
        let (_, dl_nav) = win.build_draw_list((1440.0, 900.0), &cfg, &reg, &theme, None);
        validate_draw_list(&dl_nav).expect("navigation search valid");
        assert!(dl_nav
            .hit_boxes
            .iter()
            .any(|h| h.id == "settings:prop:next:wm.navigation_mode"));
        let (_, outcome) = click_hit(
            &mut win,
            "settings:prop:next:wm.navigation_mode",
            (1440.0, 900.0),
            &cfg,
            &reg,
            &theme,
        );
        match outcome {
            SettingsOutcome::ApplyConfig { next, .. } => {
                assert_eq!(next.wm.navigation_mode, NavigationMode::RowSlide);
                cfg = *next;
            }
            other => panic!("expected ApplyConfig for wm.navigation_mode, got {other:?}"),
        }
        assert_eq!(cfg.wm.navigation_mode, NavigationMode::RowSlide);
    }
}
