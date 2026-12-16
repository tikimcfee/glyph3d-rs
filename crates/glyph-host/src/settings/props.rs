//! Every Stage setting the Settings window edits: key, label, tab, kind and range.

use super::*;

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
pub(super) enum PropKind {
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

    const GEOMETRY_PROPS: [Self; 19] = [
        Self::WmGap,
        Self::WmPad,
        Self::WmWorkspaceYSpacing,
        Self::WmWorkspaceZSpacing,
        Self::WmFullscreenZLift,
        Self::WmFloatingZLift,
        Self::WmFloatingZStep,
        Self::ThemeFontPx,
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
            Self::WmNavigationMode => "Pan camera across fixed columns, or slide each row",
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

    pub(super) const fn kind(self) -> PropKind {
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

    pub(super) fn get_color(self, cfg: &StageLiveConfig) -> Option<Color> {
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

    pub(super) fn set_color(self, cfg: &mut StageLiveConfig, c: Color) {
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

    pub(super) fn get_float(self, cfg: &StageLiveConfig) -> Option<f32> {
        Some(match self {
            Self::WmGap => cfg.wm.gap,
            Self::WmPad => cfg.wm.pad,
            Self::WmWorkspaceYSpacing => cfg.wm.workspace_y_spacing,
            Self::WmWorkspaceZSpacing => cfg.wm.workspace_z_spacing,
            Self::WmFullscreenZLift => cfg.wm.fullscreen_z_lift,
            Self::WmFloatingZLift => cfg.wm.floating_z_lift,
            Self::WmFloatingZStep => cfg.wm.floating_z_step,
            Self::ThemeFontPx => cfg.theme.font_px,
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

    pub(super) fn set_float(self, cfg: &mut StageLiveConfig, v: f32) {
        match self {
            Self::WmGap => cfg.wm.gap = v,
            Self::WmPad => cfg.wm.pad = v,
            Self::WmWorkspaceYSpacing => cfg.wm.workspace_y_spacing = v,
            Self::WmWorkspaceZSpacing => cfg.wm.workspace_z_spacing = v,
            Self::WmFullscreenZLift => cfg.wm.fullscreen_z_lift = v,
            Self::WmFloatingZLift => cfg.wm.floating_z_lift = v,
            Self::WmFloatingZStep => cfg.wm.floating_z_step = v,
            Self::ThemeFontPx => cfg.theme.font_px = v,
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

    pub(super) fn baseline_for(
        self,
        cfg: &StageLiveConfig,
        defaults: &StageLiveConfig,
    ) -> StageLiveConfig {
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

    pub(super) fn is_modified(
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

    pub(super) fn initial_edit_text(self, cfg: &StageLiveConfig) -> Option<String> {
        match self.kind() {
            PropKind::Color => self.get_color(cfg).map(Color::to_hex),
            PropKind::Float { .. } => self.get_float(cfg).map(format_compact_f32),
            PropKind::Bool | PropKind::Enum => None,
        }
    }

    pub(super) fn view_value(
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

    pub(super) fn toggle_bool(self, cfg: &mut StageLiveConfig) -> bool {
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

    pub(super) fn cycle_enum(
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

    pub(super) fn step_float(
        self,
        cfg: &mut StageLiveConfig,
        direction: f32,
    ) -> Result<bool, String> {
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

    pub(super) fn apply_text(self, cfg: &mut StageLiveConfig, raw: &str) -> Result<(), String> {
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

    pub(super) fn search_value_text(
        self,
        cfg: &StageLiveConfig,
        active_wm_mod: StageModKey,
    ) -> String {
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

    pub(super) fn reset_to_default(self, cfg: &mut StageLiveConfig, defaults: &StageLiveConfig) {
        let base = self.baseline_for(cfg, defaults);
        match self {
            Self::ThemePreset => {
                cfg.theme_preset = defaults.theme_preset.clone();
                // Preserve Geometry tab theme dimensions (font_px, titlebar_height, spacing,
                // radius_sm, radius_md, border_width) when resetting the Colors tab.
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
