//! The one table of Stage settings: each entry is a stage.json key, its label and description,
//! its Settings tab, its kind (a float carries its range) and how to read and write it.
//! [`Cfg::validate`] and the Settings window both read [`SETTINGS`], so adding a
//! setting means its config field plus one entry here.

use glyph_ui::{Color, DockRowStyle, SettingsPropertyValue, ThemeTokens};
use glyph_wm::{Centering, NavigationMode};

use super::SettingsTab::{self, Behavior, Colors, Fonts, Geometry};
use crate::anim::{AnimCurveMode, PaneTransitionMode};
use crate::dock::{DockGroupSort, DOCK_MAX_WIDTH, DOCK_MIN_WIDTH};
use crate::live_config::{
    resolve_theme_bundle, CursorTrailMode, MacosOptionAsAlt, StageLiveConfig as Cfg,
    ThemeApplyScope, MAX_TERMINAL_CELL_HEIGHT, MAX_VIEWER_TEXT_SCALE, MIN_TERMINAL_CELL_HEIGHT,
    MIN_VIEWER_TEXT_SCALE, THEME_PRESET_NAMES, VIEWER_TEXT_SCALE_STEP,
};
use crate::providers::terminal::TERMINAL_ZOOM_STEP_PX;
use crate::StageModKey;

/// One Stage setting.
#[derive(Debug)]
pub struct Setting {
    /// Dotted stage.json path, e.g. `wm.gap`.
    pub key: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub tab: SettingsTab,
    /// Inline subsection heading grouping related settings inside `tab`.
    pub section: &'static str,
    pub kind: Kind,
}

/// How a setting is shown, edited and checked.
#[derive(Clone, Copy, Debug)]
pub enum Kind {
    Bool {
        get: fn(&Cfg) -> bool,
        set: fn(&mut Cfg, bool),
    },
    Float {
        range: Range,
        get: fn(&Cfg) -> f32,
        set: fn(&mut Cfg, f32),
    },
    Color {
        get: fn(&Cfg) -> Color,
        set: fn(&mut Cfg, Color),
    },
    /// One of `choices`, by index. `reset` replaces "set the default's choice" where that is
    /// not the whole default (a preset's colors, an unset modifier).
    Enum {
        choices: &'static [Choice],
        get: fn(&Cfg) -> usize,
        set: fn(&mut Cfg, usize),
        reset: Option<fn(&mut Cfg, &Cfg)>,
    },
}

/// The values a float setting takes. stage.json may hold anything in `min..=max` (above `min`
/// when `min_exclusive`); the Settings editor steps and takes typed values within the narrower
/// `edit_min..=edit_max`, and shows a value outside it as it is.
#[derive(Clone, Copy, Debug)]
pub struct Range {
    pub min: f32,
    pub max: f32,
    pub min_exclusive: bool,
    pub edit_min: f32,
    pub edit_max: f32,
    /// One stepper click.
    pub step: f32,
    pub unit: &'static str,
}

impl Range {
    /// Accept `min..=max` in stage.json, beyond what the editor offers.
    const fn accept(self, min: f32, max: f32) -> Self {
        Self {
            min,
            max,
            min_exclusive: false,
            ..self
        }
    }

    /// Accept anything above `min` up to `max` in stage.json.
    const fn above(self, min: f32, max: f32) -> Self {
        Self {
            min,
            max,
            min_exclusive: true,
            ..self
        }
    }

    /// Whether stage.json may hold `v`.
    #[must_use]
    pub fn accepts(&self, v: f32) -> bool {
        let above_min = if self.min_exclusive {
            v > self.min
        } else {
            v >= self.min
        };
        v.is_finite() && above_min && v <= self.max
    }
}

/// One value of an enum setting.
#[derive(Clone, Copy, Debug)]
pub struct Choice {
    pub label: &'static str,
    /// What search matches for this value (the label plus any spelling a user may type).
    pub search: &'static str,
}

/// The key of the primary-modifier setting, which also replaces a `--stage-mod` given at boot.
pub const WM_MOD_KEY: &str = "keybinds.wm_mod";

const THEME_APPLY_SCOPES: [ThemeApplyScope; 4] = [
    ThemeApplyScope::All,
    ThemeApplyScope::UiChrome,
    ThemeApplyScope::BordersAccent,
    ThemeApplyScope::TerminalColors,
];
const FONT_FAMILIES: [&str; 3] = ["monaspace-neon", "monaspace-argon", "cousine"];
const CENTERINGS: [Centering; 3] = [Centering::Never, Centering::OnOverflow, Centering::Always];
const MACOS_OPTION_MODES: [MacosOptionAsAlt; 4] = [
    MacosOptionAsAlt::Both,
    MacosOptionAsAlt::Left,
    MacosOptionAsAlt::Right,
    MacosOptionAsAlt::None,
];

/// A range the editor and stage.json share; widen what stage.json accepts with
/// [`Range::accept`] or [`Range::above`].
const fn range(min: f32, max: f32, step: f32, unit: &'static str) -> Range {
    Range {
        min,
        max,
        min_exclusive: false,
        edit_min: min,
        edit_max: max,
        step,
        unit,
    }
}

/// Every Stage setting, in Settings window order within each tab and subsection.
pub static SETTINGS: &[Setting] = &[
    // Colors & Theme — Theme & Canvas
    Setting {
        key: "theme_preset",
        label: "Theme Preset",
        description: "Built-in base color palette applied according to Theme Apply Scope",
        tab: Colors,
        section: "Theme & Canvas",
        kind: Kind::Enum {
            choices: &[
                Choice {
                    label: "Dark",
                    search: "Dark dark",
                },
                Choice {
                    label: "High Contrast",
                    search: "High Contrast high_contrast",
                },
                Choice {
                    label: "Warm",
                    search: "Warm warm",
                },
                Choice {
                    label: "Catppuccin Mocha",
                    search: "Catppuccin Mocha catppuccin_mocha catppuccin mocha",
                },
                Choice {
                    label: "Tokyo Night",
                    search: "Tokyo Night tokyo_night tokyo night",
                },
                Choice {
                    label: "Gruvbox Dark",
                    search: "Gruvbox Dark gruvbox_dark gruvbox",
                },
                Choice {
                    label: "Nord",
                    search: "Nord nord",
                },
                Choice {
                    label: "Dracula",
                    search: "Dracula dracula",
                },
                Choice {
                    label: "Solarized Dark",
                    search: "Solarized Dark solarized_dark solarized",
                },
                Choice {
                    label: "Kanagawa",
                    search: "Kanagawa kanagawa",
                },
                Choice {
                    label: "One Dark",
                    search: "One Dark one_dark onedark",
                },
                Choice {
                    label: "Rose Pine",
                    search: "Rose Pine rose_pine rose pine",
                },
            ],
            get: |c| {
                let name = c.theme_preset.as_deref().unwrap_or("dark");
                THEME_PRESET_NAMES
                    .iter()
                    .position(|&p| p == name)
                    .unwrap_or(0)
            },
            set: |c, i| {
                if let Ok(bundle) = resolve_theme_bundle(THEME_PRESET_NAMES[i]) {
                    let scope = c.theme_apply_scope;
                    // Advance the label so cycling works in every scope; apply_to isolates colors.
                    c.theme_preset = Some(bundle.name.to_owned());
                    bundle.apply_to(c, scope);
                }
            },
            // The preset's colors only: its sizes belong to the Fonts and Layout tabs.
            reset: Some(|c, d| {
                c.theme_preset.clone_from(&d.theme_preset);
                copy_theme_colors(&mut c.theme, &d.theme);
                c.compose.clear_color = d.compose.clear_color;
                c.compose.floor_grid_color = d.compose.floor_grid_color;
                c.terminal.override_colors = d.terminal.override_colors;
                c.terminal.bg_color = d.terminal.bg_color;
                c.terminal.fg_color = d.terminal.fg_color;
                c.terminal.cursor_color = d.terminal.cursor_color;
                c.terminal.selection_bg = d.terminal.selection_bg;
                c.terminal.selection_fg = d.terminal.selection_fg;
            }),
        },
    },
    Setting {
        key: "theme_apply_scope",
        label: "Theme Apply Scope",
        description: "Which color group changes when cycling Theme Preset",
        tab: Colors,
        section: "Theme & Canvas",
        kind: Kind::Enum {
            choices: &[
                Choice {
                    label: "All",
                    search: "All all",
                },
                Choice {
                    label: "UI & Chrome",
                    search: "UI & Chrome ui_chrome ui chrome surfaces",
                },
                Choice {
                    label: "Borders & Accent",
                    search: "Borders & Accent borders_accent border accent text",
                },
                Choice {
                    label: "Terminal Colors",
                    search: "Terminal Colors terminal_colors terminal",
                },
            ],
            get: |c| {
                THEME_APPLY_SCOPES
                    .iter()
                    .position(|&s| s == c.theme_apply_scope)
                    .unwrap_or(0)
            },
            set: |c, i| c.theme_apply_scope = THEME_APPLY_SCOPES[i],
            reset: None,
        },
    },
    Setting {
        key: "compose.clear_color",
        label: "Canvas Clear Color",
        description: "Background color cleared behind the 3D Stage",
        tab: Colors,
        section: "Theme & Canvas",
        kind: Kind::Color {
            get: |c| Color(c.compose.clear_color),
            set: |c, v| c.compose.clear_color = v.0,
        },
    },
    Setting {
        key: "compose.floor_grid_color",
        label: "3D Floor Grid Color",
        description: "Grid line color drawn on the floor in 3D Perspective mode",
        tab: Colors,
        section: "Theme & Canvas",
        kind: Kind::Color {
            get: |c| Color(c.compose.floor_grid_color),
            set: |c, v| c.compose.floor_grid_color = v.0,
        },
    },
    Setting {
        key: "theme.accent",
        label: "Accent Color",
        description: "Primary accent highlight for active UI elements",
        tab: Colors,
        section: "Theme & Canvas",
        kind: Kind::Color {
            get: |c| c.theme.accent,
            set: |c, v| c.theme.accent = v,
        },
    },
    // Colors & Theme — Surfaces
    Setting {
        key: "theme.bg_bar",
        label: "Bar Background",
        description: "Background fill for sidebar, rail, and footer chrome",
        tab: Colors,
        section: "Surfaces",
        kind: Kind::Color {
            get: |c| c.theme.bg_bar,
            set: |c, v| c.theme.bg_bar = v,
        },
    },
    Setting {
        key: "theme.bg_panel",
        label: "Panel Background",
        description: "Base fill for floating cards, menus, and window panels",
        tab: Colors,
        section: "Surfaces",
        kind: Kind::Color {
            get: |c| c.theme.bg_panel,
            set: |c, v| c.theme.bg_panel = v,
        },
    },
    Setting {
        key: "theme.bg_raised",
        label: "Raised Control Fill",
        description: "Surface fill for buttons, pills, and input boxes",
        tab: Colors,
        section: "Surfaces",
        kind: Kind::Color {
            get: |c| c.theme.bg_raised,
            set: |c, v| c.theme.bg_raised = v,
        },
    },
    Setting {
        key: "theme.bg_selected",
        label: "Selected Fill",
        description: "Highlight fill for active tabs, rows, and toggles",
        tab: Colors,
        section: "Surfaces",
        kind: Kind::Color {
            get: |c| c.theme.bg_selected,
            set: |c, v| c.theme.bg_selected = v,
        },
    },
    Setting {
        key: "theme.bg_scrim",
        label: "Modal Scrim Tint",
        description: "Translucent dimming layer behind modal overlays",
        tab: Colors,
        section: "Surfaces",
        kind: Kind::Color {
            get: |c| c.theme.bg_scrim,
            set: |c, v| c.theme.bg_scrim = v,
        },
    },
    // Colors & Theme — Borders & Text
    Setting {
        key: "theme.border_subtle",
        label: "Subtle Border",
        description: "Default hairline border and panel divider color",
        tab: Colors,
        section: "Borders & Text",
        kind: Kind::Color {
            get: |c| c.theme.border_subtle,
            set: |c, v| c.theme.border_subtle = v,
        },
    },
    Setting {
        key: "theme.border_focused",
        label: "Focused Border",
        description: "Outline color highlighting the focused window or box",
        tab: Colors,
        section: "Borders & Text",
        kind: Kind::Color {
            get: |c| c.theme.border_focused,
            set: |c, v| c.theme.border_focused = v,
        },
    },
    Setting {
        key: "theme.border_urgent",
        label: "Urgent Border",
        description: "Alert border for urgent badges, warnings, and errors",
        tab: Colors,
        section: "Borders & Text",
        kind: Kind::Color {
            get: |c| c.theme.border_urgent,
            set: |c, v| c.theme.border_urgent = v,
        },
    },
    Setting {
        key: "theme.text_primary",
        label: "Primary Text",
        description: "Main foreground color for labels and titles",
        tab: Colors,
        section: "Borders & Text",
        kind: Kind::Color {
            get: |c| c.theme.text_primary,
            set: |c, v| c.theme.text_primary = v,
        },
    },
    Setting {
        key: "theme.text_muted",
        label: "Muted Text",
        description: "Secondary foreground color for hints and descriptions",
        tab: Colors,
        section: "Borders & Text",
        kind: Kind::Color {
            get: |c| c.theme.text_muted,
            set: |c, v| c.theme.text_muted = v,
        },
    },
    // Colors & Theme — Terminal Colors
    Setting {
        key: "terminal.override_colors",
        label: "Override Terminal Colors",
        description: "Use custom Stage terminal colors instead of daemon defaults",
        tab: Colors,
        section: "Terminal Colors",
        kind: Kind::Bool {
            get: |c| c.terminal.override_colors,
            set: |c, v| c.terminal.override_colors = v,
        },
    },
    Setting {
        key: "terminal.bg_color",
        label: "Terminal Background",
        description: "Terminal slab and default cell background color",
        tab: Colors,
        section: "Terminal Colors",
        kind: Kind::Color {
            get: |c| Color(c.terminal.bg_color),
            set: |c, v| c.terminal.bg_color = v.0,
        },
    },
    Setting {
        key: "terminal.fg_color",
        label: "Terminal Foreground",
        description: "Default terminal text color (leaves explicit ANSI colors intact)",
        tab: Colors,
        section: "Terminal Colors",
        kind: Kind::Color {
            get: |c| Color(c.terminal.fg_color),
            set: |c, v| c.terminal.fg_color = v.0,
        },
    },
    Setting {
        key: "terminal.cursor_color",
        label: "Terminal Cursor",
        description: "Color of the active terminal cursor",
        tab: Colors,
        section: "Terminal Colors",
        kind: Kind::Color {
            get: |c| Color(c.terminal.cursor_color),
            set: |c, v| c.terminal.cursor_color = v.0,
        },
    },
    Setting {
        key: "terminal.selection_bg",
        label: "Selection Background",
        description: "Highlight fill behind selected terminal text",
        tab: Colors,
        section: "Terminal Colors",
        kind: Kind::Color {
            get: |c| Color(c.terminal.selection_bg),
            set: |c, v| c.terminal.selection_bg = v.0,
        },
    },
    Setting {
        key: "terminal.selection_fg",
        label: "Selection Foreground",
        description: "Text color inside active terminal selection",
        tab: Colors,
        section: "Terminal Colors",
        kind: Kind::Color {
            get: |c| Color(c.terminal.selection_fg),
            set: |c, v| c.terminal.selection_fg = v.0,
        },
    },
    // Fonts & Text — Font Sizes
    Setting {
        key: "terminal.cell_height",
        label: "Terminal Font Size",
        description: "Default terminal cell height in logical pixels (aspect-locked width; default 20px)",
        tab: Fonts,
        section: "Font Sizes",
        kind: Kind::Float {
            range: range(
                MIN_TERMINAL_CELL_HEIGHT,
                MAX_TERMINAL_CELL_HEIGHT,
                TERMINAL_ZOOM_STEP_PX,
                "px",
            ),
            get: |c| c.terminal.cell_height,
            set: |c, v| c.terminal.cell_height = v,
        },
    },
    Setting {
        key: "viewer.text_scale",
        label: "Viewer Text Scale",
        description: "Default content text scale multiplier for File Viewer and Guide (default 1x)",
        tab: Fonts,
        section: "Font Sizes",
        kind: Kind::Float {
            range: range(
                MIN_VIEWER_TEXT_SCALE,
                MAX_VIEWER_TEXT_SCALE,
                VIEWER_TEXT_SCALE_STEP,
                "x",
            ),
            get: |c| c.viewer.text_scale,
            set: |c, v| c.viewer.text_scale = v,
        },
    },
    Setting {
        key: "theme.font_px",
        label: "UI Font Size",
        description: "Base font size for HUD bars, titlebars, and panels",
        tab: Fonts,
        section: "Font Sizes",
        kind: Kind::Float {
            range: range(8.0, 36.0, 1.0, "px").above(0.0, 1e3),
            get: |c| c.theme.font_px,
            set: |c, v| c.theme.font_px = v,
        },
    },
    // Fonts & Text — Text Rendering
    Setting {
        key: "compose.font_family",
        label: "Font Family",
        description: "Bundled monospace font family for terminals and UI",
        tab: Fonts,
        section: "Text Rendering",
        kind: Kind::Enum {
            choices: &[
                Choice {
                    label: "Monaspace Neon",
                    search: "Monaspace Neon monaspace-neon neon",
                },
                Choice {
                    label: "Monaspace Argon",
                    search: "Monaspace Argon monaspace-argon argon",
                },
                Choice {
                    label: "Cousine",
                    search: "Cousine cousine",
                },
            ],
            get: |c| {
                FONT_FAMILIES
                    .iter()
                    .position(|&f| f.eq_ignore_ascii_case(c.compose.font_family.trim()))
                    .unwrap_or(0)
            },
            set: |c, i| {
                c.compose.font_family = FONT_FAMILIES[i].to_owned();
            },
            reset: None,
        },
    },
    Setting {
        key: "compose.font_weight",
        label: "Text Optical Weight",
        description: "Monaspace Neon variable-font weight axis (200..800; default 520)",
        tab: Fonts,
        section: "Text Rendering",
        kind: Kind::Float {
            range: range(200.0, 800.0, 10.0, ""),
            get: |c| c.compose.font_weight,
            set: |c, v| c.compose.font_weight = v,
        },
    },
    Setting {
        key: "compose.text_gamma",
        label: "Text Perceptual Gamma",
        description: "Luminance-aware coverage gamma (1.0 = pure linear; default 0.75)",
        tab: Fonts,
        section: "Text Rendering",
        kind: Kind::Float {
            range: range(0.5, 2.5, 0.05, ""),
            get: |c| c.compose.text_gamma,
            set: |c, v| c.compose.text_gamma = v,
        },
    },
    Setting {
        key: "compose.text_softness",
        label: "Text AA Softness",
        description: "Slug reconstruction filter width scale (1.0 = crisp 1px; default 1.6x)",
        tab: Fonts,
        section: "Text Rendering",
        kind: Kind::Float {
            range: range(0.8, 2.0, 0.05, "x"),
            get: |c| c.compose.text_softness,
            set: |c, v| c.compose.text_softness = v,
        },
    },
    // Layout & 3D — Tiling & Chrome
    Setting {
        key: "wm.gap",
        label: "Column & Pane Gap",
        description: "Spacing between neighboring columns and stacked panes",
        tab: Geometry,
        section: "Tiling & Chrome",
        kind: Kind::Float {
            range: range(0.0, 200.0, 2.0, "px").accept(0.0, 1e5),
            get: |c| c.wm.gap,
            set: |c, v| c.wm.gap = v,
        },
    },
    Setting {
        key: "wm.pad",
        label: "Workspace Outer Padding",
        description: "Outer margin around the workspace tiled strip",
        tab: Geometry,
        section: "Tiling & Chrome",
        kind: Kind::Float {
            range: range(0.0, 200.0, 2.0, "px").accept(0.0, 1e5),
            get: |c| c.wm.pad,
            set: |c, v| c.wm.pad = v,
        },
    },
    Setting {
        key: "theme.titlebar_height",
        label: "Titlebar Height",
        description: "Height of each window's native Stage titlebar",
        tab: Geometry,
        section: "Tiling & Chrome",
        kind: Kind::Float {
            range: range(16.0, 56.0, 2.0, "px").above(0.0, 1e4),
            get: |c| c.theme.titlebar_height,
            set: |c, v| c.theme.titlebar_height = v,
        },
    },
    Setting {
        key: "theme.spacing",
        label: "UI Spacing",
        description: "Standard interior spacing between native UI elements",
        tab: Geometry,
        section: "Tiling & Chrome",
        kind: Kind::Float {
            range: range(0.0, 32.0, 1.0, "px").accept(0.0, 1e4),
            get: |c| c.theme.spacing,
            set: |c, v| c.theme.spacing = v,
        },
    },
    Setting {
        key: "theme.radius_sm",
        label: "Small Corner Radius",
        description: "Corner rounding radius for pills, badges, and buttons",
        tab: Geometry,
        section: "Tiling & Chrome",
        kind: Kind::Float {
            range: range(0.0, 24.0, 1.0, "px").accept(0.0, 1e4),
            get: |c| c.theme.radius_sm,
            set: |c, v| c.theme.radius_sm = v,
        },
    },
    Setting {
        key: "theme.radius_md",
        label: "Medium Corner Radius",
        description: "Corner rounding radius for floating panels and cards",
        tab: Geometry,
        section: "Tiling & Chrome",
        kind: Kind::Float {
            range: range(0.0, 32.0, 1.0, "px").accept(0.0, 1e4),
            get: |c| c.theme.radius_md,
            set: |c, v| c.theme.radius_md = v,
        },
    },
    Setting {
        key: "theme.border_width",
        label: "Chrome Border Width",
        description: "Stroke thickness for window and panel borders",
        tab: Geometry,
        section: "Tiling & Chrome",
        kind: Kind::Float {
            range: range(0.0, 16.0, 0.5, "px").accept(0.0, 1e4),
            get: |c| c.theme.border_width,
            set: |c, v| c.theme.border_width = v,
        },
    },
    Setting {
        key: "theme.focus_border_width",
        label: "Focused Border Width",
        description: "Outer border thickness around the focused window pane (0 disables)",
        tab: Geometry,
        section: "Tiling & Chrome",
        kind: Kind::Float {
            range: range(0.0, 16.0, 0.5, "px").accept(0.0, 64.0),
            get: |c| c.theme.focus_border_width,
            set: |c, v| c.theme.focus_border_width = v,
        },
    },
    Setting {
        key: "theme.focus_glow_width",
        label: "Focused Glow Width",
        description: "Soft outer halo width around the focused window pane (0 disables)",
        tab: Geometry,
        section: "Tiling & Chrome",
        kind: Kind::Float {
            range: range(0.0, 32.0, 0.25, "px").accept(0.0, 128.0),
            get: |c| c.theme.focus_glow_width,
            set: |c, v| c.theme.focus_glow_width = v,
        },
    },
    Setting {
        key: "theme.focus_glow_alpha",
        label: "Focused Glow Opacity",
        description: "Opacity multiplier (0..1) for the focused window outer halo",
        tab: Geometry,
        section: "Tiling & Chrome",
        kind: Kind::Float {
            range: range(0.0, 1.0, 0.05, ""),
            get: |c| c.theme.focus_glow_alpha,
            set: |c, v| c.theme.focus_glow_alpha = v,
        },
    },
    Setting {
        key: "compose.unfocused_dim",
        label: "Unfocused Pane Dim",
        description: "Dark dimming scrim opacity over unfocused panes (0 disables)",
        tab: Geometry,
        section: "Tiling & Chrome",
        kind: Kind::Float {
            range: range(0.0, 0.95, 0.05, "").accept(0.0, 1.0),
            get: |c| c.compose.unfocused_dim,
            set: |c, v| c.compose.unfocused_dim = v,
        },
    },
    Setting {
        key: "compose.unfocused_blur",
        label: "Unfocused Pane Blur",
        description: "Soft Kawase blur radius over unfocused tiled panes (0 disables, zero GPU cost)",
        tab: Geometry,
        section: "Tiling & Chrome",
        kind: Kind::Float {
            range: range(0.0, 24.0, 0.5, "px").accept(0.0, 64.0),
            get: |c| c.compose.unfocused_blur,
            set: |c, v| c.compose.unfocused_blur = v,
        },
    },
    Setting {
        key: "compose.unfocused_desaturate",
        label: "Unfocused Pane Desaturate",
        description: "Color desaturation strength (0..1) over unfocused tiled panes (0 disables)",
        tab: Geometry,
        section: "Tiling & Chrome",
        kind: Kind::Float {
            range: range(0.0, 1.0, 0.05, ""),
            get: |c| c.compose.unfocused_desaturate,
            set: |c, v| c.compose.unfocused_desaturate = v,
        },
    },
    Setting {
        key: "compose.cursor_trail",
        label: "Cursor Trail Shader",
        description: "Animate a luminous comet smear when the terminal cursor jumps across panes or lines",
        tab: Geometry,
        section: "Tiling & Chrome",
        kind: Kind::Enum {
            choices: &[
                Choice {
                    label: "Off",
                    search: "Off off none disabled",
                },
                Choice {
                    label: "Comet",
                    search: "Comet comet smear trail cursor",
                },
            ],
            get: |c| match c.compose.cursor_trail {
                CursorTrailMode::Off => 0,
                CursorTrailMode::Comet => 1,
            },
            set: |c, i| {
                c.compose.cursor_trail = match i {
                    0 => CursorTrailMode::Off,
                    _ => CursorTrailMode::Comet,
                };
            },
            reset: None,
        },
    },
    Setting {
        key: "compose.cursor_trail_duration",
        label: "Cursor Trail Duration",
        description: "Approximate settle time (seconds) for the cursor comet trail",
        tab: Geometry,
        section: "Tiling & Chrome",
        kind: Kind::Float {
            range: range(0.06, 0.60, 0.02, "s").accept(0.02, 2.0),
            get: |c| c.compose.cursor_trail_duration,
            set: |c, v| c.compose.cursor_trail_duration = v,
        },
    },
    Setting {
        key: "compose.floating_shadow",
        label: "Floating Window Shadow",
        description: "Render a soft elevated drop shadow beneath floating window slabs",
        tab: Geometry,
        section: "Tiling & Chrome",
        kind: Kind::Bool {
            get: |c| c.compose.floating_shadow,
            set: |c, v| c.compose.floating_shadow = v,
        },
    },
    Setting {
        key: "palette.width",
        label: "Command Palette Width",
        description: "Width of the Command Palette card in logical pixels (default 580px)",
        tab: Geometry,
        section: "Tiling & Chrome",
        kind: Kind::Float {
            range: range(
                glyph_ui::PALETTE_MIN_WIDTH,
                glyph_ui::PALETTE_MAX_WIDTH,
                20.0,
                "px",
            ),
            get: |c| c.palette.width,
            set: |c, v| c.palette.width = v,
        },
    },
    Setting {
        key: "palette.height",
        label: "Command Palette Height",
        description: "Maximum height of the Command Palette card in logical pixels (default 520px)",
        tab: Geometry,
        section: "Tiling & Chrome",
        kind: Kind::Float {
            range: range(
                glyph_ui::PALETTE_MIN_HEIGHT,
                glyph_ui::PALETTE_MAX_HEIGHT,
                20.0,
                "px",
            ),
            get: |c| c.palette.height,
            set: |c, v| c.palette.height = v,
        },
    },
    // Layout & 3D — Workspaces & Depth
    Setting {
        key: "wm.workspace_x_spacing",
        label: "Workspace X Spacing",
        description: "Horizontal gap between adjacent growing-grid viewports",
        tab: Geometry,
        section: "Workspaces & Depth",
        kind: Kind::Float {
            range: range(0.0, 2000.0, 10.0, "px").accept(0.0, 1e5),
            get: |c| c.wm.workspace_x_spacing,
            set: |c, v| c.wm.workspace_x_spacing = v,
        },
    },
    Setting {
        key: "wm.workspace_y_spacing",
        label: "Workspace Y Spacing",
        description: "Vertical gap between stacked workspaces in 3D/overview",
        tab: Geometry,
        section: "Workspaces & Depth",
        kind: Kind::Float {
            range: range(0.0, 2000.0, 10.0, "px").accept(0.0, 1e5),
            get: |c| c.wm.workspace_y_spacing,
            set: |c, v| c.wm.workspace_y_spacing = v,
        },
    },
    Setting {
        key: "wm.workspace_z_spacing",
        label: "Workspace Z Depth Step",
        description: "Depth offset stepping back each workspace row in 3D",
        tab: Geometry,
        section: "Workspaces & Depth",
        kind: Kind::Float {
            range: range(0.0, 2000.0, 10.0, "u").accept(0.0, 1e5),
            get: |c| c.wm.workspace_z_spacing,
            set: |c, v| c.wm.workspace_z_spacing = v,
        },
    },
    Setting {
        key: "wm.fullscreen_z_lift",
        label: "Fullscreen Z Lift",
        description: "Forward Z lift applied to presented fullscreen slabs",
        tab: Geometry,
        section: "Workspaces & Depth",
        kind: Kind::Float {
            range: range(0.0, 500.0, 1.0, "u").accept(0.0, 1e5),
            get: |c| c.wm.fullscreen_z_lift,
            set: |c, v| c.wm.fullscreen_z_lift = v,
        },
    },
    Setting {
        key: "wm.floating_z_lift",
        label: "Floating Base Z Lift",
        description: "Base forward Z lift for floating windows over the strip",
        tab: Geometry,
        section: "Workspaces & Depth",
        kind: Kind::Float {
            range: range(0.0, 500.0, 1.0, "u").accept(0.0, 1e5),
            get: |c| c.wm.floating_z_lift,
            set: |c, v| c.wm.floating_z_lift = v,
        },
    },
    Setting {
        key: "wm.floating_z_step",
        label: "Floating Stack Z Step",
        description: "Z separation between each stacked floating window",
        tab: Geometry,
        section: "Workspaces & Depth",
        kind: Kind::Float {
            range: range(0.0, 100.0, 0.5, "u").accept(0.0, 1e5),
            get: |c| c.wm.floating_z_step,
            set: |c, v| c.wm.floating_z_step = v,
        },
    },
    Setting {
        key: "wm.z_stack_step",
        label: "Pane Z-Stack Depth Step",
        description: "Z separation between companion layers behind a pane in 3D mode",
        tab: Geometry,
        section: "Workspaces & Depth",
        kind: Kind::Float {
            range: range(24.0, 200.0, 8.0, "u").accept(16.0, 400.0),
            get: |c| c.wm.z_stack_step,
            set: |c, v| c.wm.z_stack_step = v,
        },
    },
    // Layout & 3D — 3D Camera & Overview
    Setting {
        key: "compose.floor_grid",
        label: "3D Floor Grid",
        description: "Render the procedural reference floor grid in 3D mode",
        tab: Geometry,
        section: "3D Camera & Overview",
        kind: Kind::Bool {
            get: |c| c.compose.floor_grid,
            set: |c, v| c.compose.floor_grid = v,
        },
    },
    Setting {
        key: "compose.perspective_yaw_deg",
        label: "3D Landing Yaw",
        description: "Horizontal angle (deg) on 3D jump; positive shifts eye right, looking left",
        tab: Geometry,
        section: "3D Camera & Overview",
        kind: Kind::Float {
            range: range(-75.0, 75.0, 2.0, "deg"),
            get: |c| c.compose.perspective_yaw_deg,
            set: |c, v| c.compose.perspective_yaw_deg = v,
        },
    },
    Setting {
        key: "compose.perspective_pitch_deg",
        label: "3D Landing Pitch",
        description: "Vertical tilt (deg) on 3D jump; negative lifts eye above, looking down",
        tab: Geometry,
        section: "3D Camera & Overview",
        kind: Kind::Float {
            range: range(-75.0, 75.0, 2.0, "deg"),
            get: |c| c.compose.perspective_pitch_deg,
            set: |c, v| c.compose.perspective_pitch_deg = v,
        },
    },
    Setting {
        key: "compose.perspective_rows",
        label: "3D Landing Rows",
        description: "Workspace rows framed by default when jumping to 3D Perspective",
        tab: Geometry,
        section: "3D Camera & Overview",
        kind: Kind::Float {
            range: range(1.0, 8.0, 0.2, "rows"),
            get: |c| c.compose.perspective_rows,
            set: |c, v| c.compose.perspective_rows = v,
        },
    },
    Setting {
        key: "compose.overview_zoom",
        label: "2D Overview Zoom",
        description: "Zoom level for standard 2D Overview (Mod+O)",
        tab: Geometry,
        section: "3D Camera & Overview",
        kind: Kind::Float {
            range: range(0.15, 1.0, 0.05, "x"),
            get: |c| c.compose.overview_zoom,
            set: |c, v| c.compose.overview_zoom = v,
        },
    },
    Setting {
        key: "compose.fit_all_min_zoom",
        label: "Fit-All Min Zoom",
        description: "Minimum readability zoom floor for Fit-All / Fit-Most Overview (Mod+G)",
        tab: Geometry,
        section: "3D Camera & Overview",
        kind: Kind::Float {
            range: range(0.08, 0.8, 0.02, "x"),
            get: |c| c.compose.fit_all_min_zoom,
            set: |c, v| c.compose.fit_all_min_zoom = v,
        },
    },
    // Behavior & Dock — Dock Sidebar
    Setting {
        key: "dock.side",
        label: "Dock Sidebar Edge",
        description: "Screen edge where the Stage dock sidebar attaches",
        tab: Behavior,
        section: "Dock Sidebar",
        kind: Kind::Enum {
            choices: &[
                Choice {
                    label: "Left",
                    search: "Left",
                },
                Choice {
                    label: "Right",
                    search: "Right",
                },
            ],
            get: |c| usize::from(c.dock.side == glyph_ui::DockSide::Right),
            set: |c, i| c.dock.side = [glyph_ui::DockSide::Left, glyph_ui::DockSide::Right][i],
            reset: None,
        },
    },
    Setting {
        key: "dock.width",
        label: "Dock Sidebar Width",
        description: "Expanded width of the Stage dock sidebar in logical pixels",
        tab: Behavior,
        section: "Dock Sidebar",
        kind: Kind::Float {
            range: range(DOCK_MIN_WIDTH, DOCK_MAX_WIDTH, 10.0, "px"),
            get: |c| c.dock.width,
            set: |c, v| c.dock.width = v,
        },
    },
    Setting {
        key: "dock.collapsed",
        label: "Collapse Dock Sidebar",
        description: "Collapse the dock sidebar to its compact edge pull-tab",
        tab: Behavior,
        section: "Dock Sidebar",
        kind: Kind::Bool {
            get: |c| c.dock.collapsed,
            set: |c, v| c.dock.collapsed = v,
        },
    },
    Setting {
        key: "dock.minimap_visible",
        label: "Show Workspace Minimap",
        description: "Show or hide the Stage workspace minimap overlay",
        tab: Behavior,
        section: "Dock Sidebar",
        kind: Kind::Bool {
            get: |c| c.dock.minimap_visible,
            set: |c, v| c.dock.minimap_visible = v,
        },
    },
    Setting {
        key: "dock.show_hidden_terminals",
        label: "Show Hidden Terminals",
        description: "Reveal unmounted background terminals in the dock Groups list",
        tab: Behavior,
        section: "Dock Sidebar",
        kind: Kind::Bool {
            get: |c| c.dock.show_hidden_terminals,
            set: |c, v| c.dock.show_hidden_terminals = v,
        },
    },
    Setting {
        key: "dock.group_sort",
        label: "Dock Group Sort",
        description: "Order of machines, groups, and terminals in the dock Groups list",
        tab: Behavior,
        section: "Dock Sidebar",
        kind: Kind::Enum {
            choices: &[
                Choice {
                    label: "Host",
                    search: "Host host",
                },
                Choice {
                    label: "Active",
                    search: "Active active",
                },
                Choice {
                    label: "Name",
                    search: "Name name",
                },
            ],
            get: |c| match c.dock.group_sort {
                DockGroupSort::Host => 0,
                DockGroupSort::Active => 1,
                DockGroupSort::Name => 2,
            },
            set: |c, i| {
                c.dock.group_sort = [
                    DockGroupSort::Host,
                    DockGroupSort::Active,
                    DockGroupSort::Name,
                ][i];
            },
            reset: None,
        },
    },
    Setting {
        key: "dock.row_style",
        label: "Dock Row Style",
        description: "Visual layout and density of rows in the dock sidebar lists",
        tab: Behavior,
        section: "Dock Sidebar",
        kind: Kind::Enum {
            choices: &[
                Choice {
                    label: DockRowStyle::Cards.short_label(),
                    search: "Cards cards",
                },
                Choice {
                    label: DockRowStyle::TwoLine.short_label(),
                    search: "2-line two-line twoline ledger",
                },
                Choice {
                    label: DockRowStyle::Adaptive.short_label(),
                    search: "Adapt adaptive",
                },
                Choice {
                    label: DockRowStyle::Compact.short_label(),
                    search: "Compact compact grid dense",
                },
                Choice {
                    label: DockRowStyle::Classic.short_label(),
                    search: "Classic classic",
                },
            ],
            get: |c| {
                DockRowStyle::ALL
                    .iter()
                    .position(|&s| s == c.dock.row_style)
                    .unwrap_or(0)
            },
            set: |c, i| {
                c.dock.row_style = DockRowStyle::ALL[i];
            },
            reset: None,
        },
    },
    // Behavior & Dock — Fleet & Agents
    Setting {
        key: "fleet.auto_attach_chat",
        label: "Auto-Attach Agent Chat Layer",
        description: "Automatically mount a live Agent Chat Z-stack layer behind fleet agent terminals (off = lazy on Mod+Z or CHAT chip)",
        tab: Behavior,
        section: "Fleet & Agents",
        kind: Kind::Bool {
            get: |c| c.fleet.auto_attach_chat,
            set: |c, v| c.fleet.auto_attach_chat = v,
        },
    },
    Setting {
        key: "fleet.chat_enter_to_send",
        label: "Chat Enter to Send",
        description: "Send Agent Chat messages on Enter (off = editor-style: Enter inserts newline, Cmd/Ctrl+Enter sends)",
        tab: Behavior,
        section: "Fleet & Agents",
        kind: Kind::Bool {
            get: |c| c.fleet.chat_enter_to_send,
            set: |c, v| c.fleet.chat_enter_to_send = v,
        },
    },
    // Behavior & Dock — Remote Desktop
    Setting {
        key: "desk.auto_capture_on_fullscreen",
        label: "Capture Input on Fullscreen",
        description: "Automatically capture keyboard and mouse input when full-screening a desk:// stream (Mod+Enter)",
        tab: Behavior,
        section: "Remote Desktop",
        kind: Kind::Bool {
            get: |c| c.desk.auto_capture_on_fullscreen,
            set: |c, v| c.desk.auto_capture_on_fullscreen = v,
        },
    },
    Setting {
        key: "desk.auto_relative_mouse",
        label: "Auto Relative Mouse Lock",
        description: "Automatically lock and hide the local pointer for relative motion while captured and the remote hides its cursor",
        tab: Behavior,
        section: "Remote Desktop",
        kind: Kind::Bool {
            get: |c| c.desk.auto_relative_mouse,
            set: |c, v| c.desk.auto_relative_mouse = v,
        },
    },
    Setting {
        key: "desk.macos_event_tap",
        label: "macOS System-Key Tap",
        description: "Capture macOS system shortcuts (Ctrl+Arrows, Cmd+Space, Cmd+Shift+3/4/5, system F-keys) while captured; Cmd+Tab stays local (requires macOS Accessibility permission)",
        tab: Behavior,
        section: "Remote Desktop",
        kind: Kind::Bool {
            get: |c| c.desk.macos_event_tap,
            set: |c, v| c.desk.macos_event_tap = v,
        },
    },
    // Behavior & Dock — Input & Terminal
    Setting {
        key: WM_MOD_KEY,
        label: "Primary Modifier",
        description: "Primary modifier key for Stage shortcuts and drag",
        tab: Behavior,
        section: "Input & Terminal",
        kind: Kind::Enum {
            choices: &[
                Choice {
                    label: StageModKey::Super.display_label(),
                    search: "Super Cmd Meta",
                },
                Choice {
                    label: StageModKey::CtrlAlt.display_label(),
                    search: "Ctrl+Alt ctrl-alt",
                },
            ],
            get: |c| usize::from(c.keybinds.wm_mod == Some(StageModKey::CtrlAlt)),
            set: |c, i| {
                c.keybinds.wm_mod = Some([StageModKey::Super, StageModKey::CtrlAlt][i]);
            },
            // Unset, so the modifier given at boot applies again.
            reset: Some(|c, d| c.keybinds.wm_mod = d.keybinds.wm_mod),
        },
    },
    Setting {
        key: "terminal.macos_option_as_alt",
        label: "macOS Option as Alt",
        description: "Which macOS Option key sends Alt/Meta (ESC) in focused terminals",
        tab: Behavior,
        section: "Input & Terminal",
        kind: Kind::Enum {
            choices: &[
                Choice {
                    label: "Both",
                    search: "Both both Option Alt Meta",
                },
                Choice {
                    label: "Left",
                    search: "Left left Option Alt Meta",
                },
                Choice {
                    label: "Right",
                    search: "Right right Option Alt Meta",
                },
                Choice {
                    label: "None",
                    search: "None none Option composed",
                },
            ],
            get: |c| {
                MACOS_OPTION_MODES
                    .iter()
                    .position(|&m| m == c.terminal.macos_option_as_alt)
                    .unwrap_or(0)
            },
            set: |c, i| c.terminal.macos_option_as_alt = MACOS_OPTION_MODES[i],
            reset: None,
        },
    },
    Setting {
        key: "terminal.selection_clear_on_typing",
        label: "Clear Selection on Typing",
        description: "Automatically clear active terminal text selection when typing",
        tab: Behavior,
        section: "Input & Terminal",
        kind: Kind::Bool {
            get: |c| c.terminal.selection_clear_on_typing,
            set: |c, v| c.terminal.selection_clear_on_typing = v,
        },
    },
    Setting {
        key: "terminal.copy_on_select",
        label: "Copy on Select",
        description: "Copy completed terminal selections automatically (PRIMARY on Linux, clipboard on macOS)",
        tab: Behavior,
        section: "Input & Terminal",
        kind: Kind::Bool {
            get: |c| c.terminal.copy_on_select,
            set: |c, v| c.terminal.copy_on_select = v,
        },
    },
    Setting {
        key: "terminal.osc52_clipboard",
        label: "Allow OSC 52 Clipboard Writes",
        description: "Allow terminal programs to write to the host clipboard via OSC 52 (reads stay blocked)",
        tab: Behavior,
        section: "Input & Terminal",
        kind: Kind::Bool {
            get: |c| c.terminal.osc52_clipboard,
            set: |c, v| c.terminal.osc52_clipboard = v,
        },
    },
    Setting {
        key: "terminal.unfocused_hollow_cursor",
        label: "Unfocused Hollow Cursor",
        description: "Show an outlined hollow box cursor inside unfocused terminal panes",
        tab: Behavior,
        section: "Input & Terminal",
        kind: Kind::Bool {
            get: |c| c.terminal.unfocused_hollow_cursor,
            set: |c, v| c.terminal.unfocused_hollow_cursor = v,
        },
    },
    Setting {
        key: "links.remote_oauth_ssh_forward",
        label: "Remote OAuth SSH Forward",
        description: "Opt-in SSH loopback forwarding when clicking remote OAuth callbacks",
        tab: Behavior,
        section: "Input & Terminal",
        kind: Kind::Bool {
            get: |c| c.links.remote_oauth_ssh_forward,
            set: |c, v| c.links.remote_oauth_ssh_forward = v,
        },
    },
    // Behavior & Dock — Navigation & Motion
    Setting {
        key: "wm.navigation_mode",
        label: "Navigation Mode",
        description: "Pan camera across fixed columns, or slide each row",
        tab: Behavior,
        section: "Navigation & Motion",
        kind: Kind::Enum {
            choices: &[
                Choice {
                    label: "Camera Pan",
                    search: "Camera Pan camera_pan",
                },
                Choice {
                    label: "Row Slide",
                    search: "Row Slide row_slide",
                },
            ],
            get: |c| usize::from(c.wm.navigation_mode == NavigationMode::RowSlide),
            set: |c, i| {
                c.wm.navigation_mode = [NavigationMode::CameraPan, NavigationMode::RowSlide][i];
            },
            reset: None,
        },
    },
    Setting {
        key: "wm.centering",
        label: "Strip Centering Mode",
        description: "When the horizontal strip scrolls to center focus",
        tab: Behavior,
        section: "Navigation & Motion",
        kind: Kind::Enum {
            choices: &[
                Choice {
                    label: "Never",
                    search: "Never",
                },
                Choice {
                    label: "On Overflow",
                    search: "On Overflow on_overflow",
                },
                Choice {
                    label: "Always",
                    search: "Always",
                },
            ],
            get: |c| {
                CENTERINGS
                    .iter()
                    .position(|&m| m == c.wm.centering)
                    .unwrap_or(1)
            },
            set: |c, i| c.wm.centering = CENTERINGS[i],
            reset: None,
        },
    },
    Setting {
        key: "anim.enabled",
        label: "Smooth Animations",
        description: "Enable smooth easing for moves, fades, and camera motion",
        tab: Behavior,
        section: "Navigation & Motion",
        kind: Kind::Bool {
            get: |c| c.anim.enabled,
            set: |c, v| c.anim.enabled = v,
        },
    },
    Setting {
        key: "anim.curve",
        label: "Window Motion Curve",
        description: "Closed-form analytical spring (velocity-preserving) or classic exponential ease",
        tab: Behavior,
        section: "Navigation & Motion",
        kind: Kind::Enum {
            choices: &[
                Choice {
                    label: "Spring",
                    search: "Spring closed-form analytical velocity",
                },
                Choice {
                    label: "Exponential",
                    search: "Exponential classic lerp",
                },
            ],
            get: |c| match c.anim.curve {
                AnimCurveMode::Spring => 0,
                AnimCurveMode::Exponential => 1,
            },
            set: |c, i| {
                c.anim.curve = match i {
                    1 => AnimCurveMode::Exponential,
                    _ => AnimCurveMode::Spring,
                };
            },
            reset: None,
        },
    },
    Setting {
        key: "anim.pane_transition",
        label: "Pane Open / Close Effect",
        description: "Visual transition when content panes open or close (Off, Scale & Fade, Unfurl, or 3D Pop)",
        tab: Behavior,
        section: "Navigation & Motion",
        kind: Kind::Enum {
            choices: &[
                Choice {
                    label: "Off",
                    search: "Off off none instant",
                },
                Choice {
                    label: "Scale & Fade",
                    search: "Scale & Fade scale_fade glass bloom",
                },
                Choice {
                    label: "Unfurl",
                    search: "Unfurl unfurl clip drawer reveal",
                },
                Choice {
                    label: "3D Pop",
                    search: "3D Pop pop_3d tilt depth",
                },
            ],
            get: |c| match c.anim.pane_transition {
                PaneTransitionMode::Off => 0,
                PaneTransitionMode::ScaleFade => 1,
                PaneTransitionMode::Unfurl => 2,
                PaneTransitionMode::Pop3d => 3,
            },
            set: |c, i| {
                c.anim.pane_transition = match i {
                    0 => PaneTransitionMode::Off,
                    2 => PaneTransitionMode::Unfurl,
                    3 => PaneTransitionMode::Pop3d,
                    _ => PaneTransitionMode::ScaleFade,
                };
            },
            reset: None,
        },
    },
    Setting {
        key: "anim.spring_duration",
        label: "Spring Duration",
        description: "Approximate settle time (seconds) for closed-form window springs",
        tab: Behavior,
        section: "Navigation & Motion",
        kind: Kind::Float {
            range: range(0.05, 1.5, 0.02, "s").accept(0.01, 10.0),
            get: |c| c.anim.spring_duration,
            set: |c, v| c.anim.spring_duration = v,
        },
    },
    Setting {
        key: "anim.spring_bounce",
        label: "Spring Bounce",
        description: "Spring damping (-0.95 overdamped, 0.0 critically damped, >0 underdamped bounce)",
        tab: Behavior,
        section: "Navigation & Motion",
        kind: Kind::Float {
            range: range(-0.5, 0.6, 0.05, "").accept(-0.95, 0.95),
            get: |c| c.anim.spring_bounce,
            set: |c, v| c.anim.spring_bounce = v,
        },
    },
    Setting {
        key: "wm.view_ease_rate",
        label: "Strip Scroll Ease Rate",
        description: "Exponential rate (1/s) for workspace strip scrolling",
        tab: Behavior,
        section: "Navigation & Motion",
        kind: Kind::Float {
            range: range(1.0, 100.0, 1.0, "/s").above(0.0, 1e4),
            get: |c| c.wm.view_ease_rate,
            set: |c, v| c.wm.view_ease_rate = v,
        },
    },
    Setting {
        key: "wm.view_snap",
        label: "Strip Scroll Snap Threshold",
        description: "Distance (px) at which strip scroll snaps to target",
        tab: Behavior,
        section: "Navigation & Motion",
        kind: Kind::Float {
            range: range(0.05, 20.0, 0.25, "px").above(0.0, 1e4),
            get: |c| c.wm.view_snap,
            set: |c, v| c.wm.view_snap = v,
        },
    },
    Setting {
        key: "anim.pose_ease_rate",
        label: "Window Move Ease Rate",
        description: "Exponential rate (1/s) for window pose/size transitions",
        tab: Behavior,
        section: "Navigation & Motion",
        kind: Kind::Float {
            range: range(1.0, 100.0, 1.0, "/s").above(0.0, 1e4),
            get: |c| c.anim.pose_ease_rate,
            set: |c, v| c.anim.pose_ease_rate = v,
        },
    },
    Setting {
        key: "anim.opacity_ease_rate",
        label: "Window Fade Ease Rate",
        description: "Exponential rate (1/s) for window opacity fades",
        tab: Behavior,
        section: "Navigation & Motion",
        kind: Kind::Float {
            range: range(1.0, 100.0, 1.0, "/s").above(0.0, 1e4),
            get: |c| c.anim.opacity_ease_rate,
            set: |c, v| c.anim.opacity_ease_rate = v,
        },
    },
    Setting {
        key: "anim.camera_lerp_rate",
        label: "Camera Smooth Rate",
        description: "Exponential rate (1/s) for 3D camera smoothing",
        tab: Behavior,
        section: "Navigation & Motion",
        kind: Kind::Float {
            range: range(1.0, 100.0, 1.0, "/s").above(0.0, 1e4),
            get: |c| c.anim.camera_lerp_rate,
            set: |c, v| c.anim.camera_lerp_rate = v,
        },
    },
    Setting {
        key: "anim.geom_snap_px",
        label: "Window Snap Threshold",
        description: "Snap distance (px) ending window pose animations",
        tab: Behavior,
        section: "Navigation & Motion",
        kind: Kind::Float {
            range: range(0.05, 20.0, 0.25, "px").above(0.0, 1e5),
            get: |c| c.anim.geom_snap_px,
            set: |c, v| c.anim.geom_snap_px = v,
        },
    },
    Setting {
        key: "anim.spawn_z_offset",
        label: "Window Spawn Z Offset",
        description: "Starting Z offset for newly opened window fly-in",
        tab: Behavior,
        section: "Navigation & Motion",
        kind: Kind::Float {
            range: range(-200.0, 200.0, 2.0, "u").accept(-1e5, 1e5),
            get: |c| c.anim.spawn_z_offset,
            set: |c, v| c.anim.spawn_z_offset = v,
        },
    },
    Setting {
        key: "anim.spawn_y_offset",
        label: "Window Spawn Y Offset",
        description: "Starting Y offset for newly opened window fly-in",
        tab: Behavior,
        section: "Navigation & Motion",
        kind: Kind::Float {
            range: range(-200.0, 200.0, 2.0, "px").accept(-1e5, 1e5),
            get: |c| c.anim.spawn_y_offset,
            set: |c, v| c.anim.spawn_y_offset = v,
        },
    },
    Setting {
        key: "anim.tab_reveal_opacity",
        label: "Tab Reveal Start Opacity",
        description: "Initial opacity (0..1) when switching to a hidden tab",
        tab: Behavior,
        section: "Navigation & Motion",
        kind: Kind::Float {
            range: range(0.0, 1.0, 0.05, ""),
            get: |c| c.anim.tab_reveal_opacity,
            set: |c, v| c.anim.tab_reveal_opacity = v,
        },
    },
    // Behavior & Dock — Rendering & Pacing
    Setting {
        key: "compose.frame_latency",
        label: "Swapchain Frame Latency",
        description: "Maximum frames queued in the GPU swapchain (1 = lowest latency, 2 = default, 3 = max headroom)",
        tab: Behavior,
        section: "Rendering & Pacing",
        kind: Kind::Float {
            range: range(1.0, 3.0, 1.0, ""),
            get: |c| c.compose.frame_latency as f32,
            set: |c, v| c.compose.frame_latency = v.round().max(0.0) as u32,
        },
    },
];

/// A setting value as the window and validation compare it.
#[derive(Clone, Copy, PartialEq)]
enum Value {
    Bool(bool),
    Float(f32),
    Color(Color),
    Enum(usize),
}

/// `cfg` with the primary modifier Stage is actually using, which may come from `--stage-mod`.
/// The window reads settings through this view.
#[must_use]
pub fn view(cfg: &Cfg, active_wm_mod: StageModKey) -> Cfg {
    let mut view = cfg.clone();
    view.keybinds.wm_mod = Some(active_wm_mod);
    view
}

/// What a setting resets to: `defaults`, with the theme of `cfg`'s preset (so choosing a preset
/// does not mark each of its colors as changed).
fn baseline(cfg: &Cfg, defaults: &Cfg) -> Cfg {
    let mut base = defaults.clone();
    if let Some(Ok(bundle)) = cfg.theme_preset.as_deref().map(resolve_theme_bundle) {
        base.theme = bundle.theme;
        base.compose.clear_color = bundle.clear_color;
        base.compose.floor_grid_color = bundle.floor_grid_color;
        base.terminal.override_colors = true;
        base.terminal.bg_color = bundle.terminal_bg;
        base.terminal.fg_color = bundle.terminal_fg;
        base.terminal.cursor_color = bundle.terminal_cursor;
        base.terminal.selection_bg = bundle.terminal_selection_bg;
        base.terminal.selection_fg = bundle.terminal_selection_fg;
    }
    base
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

/// Check every setting of `cfg` against its range (floats) or `0..=1` channels (colors).
pub fn validate(cfg: &Cfg) -> Result<(), String> {
    SETTINGS.iter().try_for_each(|s| s.check(cfg))
}

impl Setting {
    /// The setting stored at stage.json path `key`.
    #[must_use]
    pub fn find(key: &str) -> Option<&'static Self> {
        SETTINGS.iter().find(|s| s.key == key)
    }

    /// The settings shown on `tab`, in order.
    pub fn for_tab(tab: SettingsTab) -> impl Iterator<Item = &'static Self> + Clone {
        SETTINGS.iter().filter(move |s| s.tab == tab)
    }

    /// Return the current color value if this setting is `Kind::Color`.
    #[must_use]
    pub fn color_value(&self, cfg: &Cfg) -> Option<Color> {
        match self.kind {
            Kind::Color { get, .. } => Some(get(cfg)),
            _ => None,
        }
    }

    /// Update this setting if it is `Kind::Color`, returning `true` when applied.
    pub fn set_color(&self, cfg: &mut Cfg, color: Color) -> bool {
        match self.kind {
            Kind::Color { set, .. } => {
                set(cfg, color);
                true
            }
            _ => false,
        }
    }

    fn value(&self, cfg: &Cfg) -> Value {
        match self.kind {
            Kind::Bool { get, .. } => Value::Bool(get(cfg)),
            Kind::Float { get, .. } => Value::Float(get(cfg)),
            Kind::Color { get, .. } => Value::Color(get(cfg)),
            Kind::Enum { get, .. } => Value::Enum(get(cfg)),
        }
    }

    fn set_value(&self, cfg: &mut Cfg, value: Value) {
        match (self.kind, value) {
            (Kind::Bool { set, .. }, Value::Bool(v)) => set(cfg, v),
            (Kind::Float { set, .. }, Value::Float(v)) => set(cfg, v),
            (Kind::Color { set, .. }, Value::Color(v)) => set(cfg, v),
            (Kind::Enum { set, .. }, Value::Enum(v)) => set(cfg, v),
            _ => unreachable!("{} given a value of another kind", self.key),
        }
    }

    /// `Err` naming the key when `cfg`'s value is outside what this setting accepts.
    pub fn check(&self, cfg: &Cfg) -> Result<(), String> {
        match self.kind {
            Kind::Float { range, get, .. } => {
                let v = get(cfg);
                if range.accepts(v) {
                    Ok(())
                } else {
                    let open = if range.min_exclusive { '(' } else { '[' };
                    Err(format!(
                        "{} must be in {open}{}, {}] (got {v})",
                        self.key, range.min, range.max
                    ))
                }
            }
            Kind::Color { get, .. } => {
                let c = get(cfg);
                if c.0
                    .iter()
                    .all(|ch| ch.is_finite() && (0.0..=1.0).contains(ch))
                {
                    Ok(())
                } else {
                    Err(format!(
                        "{} channels must be in [0, 1] (got {:?})",
                        self.key, c.0
                    ))
                }
            }
            Kind::Bool { .. } | Kind::Enum { .. } => Ok(()),
        }
    }

    /// Whether `view`'s value differs from what [`Self::reset`] would give.
    #[must_use]
    pub fn is_modified(&self, view: &Cfg, defaults: &Cfg) -> bool {
        match (self.value(view), self.value(&baseline(view, defaults))) {
            (Value::Float(a), Value::Float(b)) => (a - b).abs() > 1e-3,
            (Value::Color(a), Value::Color(b)) => {
                a.0.iter().zip(b.0).any(|(x, y)| (x - y).abs() > 1e-3)
            }
            (a, b) => a != b,
        }
    }

    /// Put this setting of `cfg` back to its default.
    pub fn reset(&self, cfg: &mut Cfg, defaults: &Cfg) {
        if let Kind::Enum {
            reset: Some(reset), ..
        } = self.kind
        {
            reset(cfg, defaults);
        } else {
            let value = self.value(&baseline(cfg, defaults));
            self.set_value(cfg, value);
        }
    }

    /// Flip a bool setting; `false` for any other kind.
    pub fn toggle(&self, cfg: &mut Cfg) -> bool {
        let Kind::Bool { get, set } = self.kind else {
            return false;
        };
        set(cfg, !get(cfg));
        true
    }

    /// Move an enum setting of `cfg` to the choice after (or before) the one `view` shows;
    /// `false` for any other kind.
    pub fn cycle(&self, view: &Cfg, cfg: &mut Cfg, forward: bool) -> bool {
        let Kind::Enum {
            choices, get, set, ..
        } = self.kind
        else {
            return false;
        };
        let n = choices.len();
        let i = get(view);
        set(
            cfg,
            if forward {
                (i + 1) % n
            } else {
                (i + n - 1) % n
            },
        );
        true
    }

    /// Step a float setting by `direction` steps, kept inside its range; `Ok(false)` when it did
    /// not move.
    pub fn step(&self, cfg: &mut Cfg, direction: f32) -> Result<bool, String> {
        let Kind::Float { range, get, set } = self.kind else {
            return Ok(false);
        };
        let cur = get(cfg);
        let (lo, hi) = (range.edit_min, range.edit_max);
        let next = ((cur + range.step * direction).clamp(lo, hi) * 100.0).round() / 100.0;
        let next = next.clamp(lo, hi);
        if (next - cur).abs() < 1e-4 {
            return Ok(false);
        }
        set(cfg, next);
        cfg.validate()?;
        Ok(true)
    }

    /// The text an inline editor starts with; `None` for kinds edited by clicking.
    #[must_use]
    pub fn initial_edit_text(&self, cfg: &Cfg) -> Option<String> {
        match self.kind {
            Kind::Color { get, .. } => Some(get(cfg).to_hex()),
            Kind::Float { get, .. } => Some(format_compact_f32(get(cfg))),
            Kind::Bool { .. } | Kind::Enum { .. } => None,
        }
    }

    /// Whether an inline editor for this setting accepts `ch`.
    #[must_use]
    pub fn accepts_edit_char(&self, ch: char) -> bool {
        match self.kind {
            Kind::Color { .. } => ch == '#' || ch.is_ascii_hexdigit(),
            Kind::Float { .. } => ch.is_ascii_digit() || matches!(ch, '.' | '-' | '+'),
            Kind::Bool { .. } | Kind::Enum { .. } => false,
        }
    }

    /// Parse an inline editor's text into `cfg`.
    pub fn apply_text(&self, cfg: &mut Cfg, raw: &str) -> Result<(), String> {
        match self.kind {
            Kind::Color { set, .. } => set(cfg, parse_hex_flexible(raw)?),
            Kind::Float { range, set, .. } => {
                let number = raw
                    .trim()
                    .trim_end_matches("rows")
                    .trim_end_matches("deg")
                    .trim_end_matches('°')
                    .trim_end_matches("px")
                    .trim_end_matches("/s")
                    .trim_end_matches('x')
                    .trim();
                let v: f32 = number
                    .parse()
                    .map_err(|_| format!("invalid number '{raw}' for {}", self.label))?;
                if !v.is_finite() || v < range.edit_min || v > range.edit_max {
                    return Err(format!(
                        "{} must be between {} and {}",
                        self.label,
                        format_compact_f32(range.edit_min),
                        format_compact_f32(range.edit_max)
                    ));
                }
                set(cfg, v);
            }
            Kind::Bool { .. } | Kind::Enum { .. } => return Ok(()),
        }
        cfg.validate()
    }

    /// The row value the window shows, with the inline editor's `(text, has_error)` if this
    /// setting is being edited.
    #[must_use]
    pub fn view_value(&self, view: &Cfg, edit: Option<(&str, bool)>) -> SettingsPropertyValue {
        match self.kind {
            Kind::Bool { get, .. } => SettingsPropertyValue::Bool { value: get(view) },
            Kind::Enum { choices, get, .. } => SettingsPropertyValue::Enum {
                value: choices[get(view)].label.to_owned(),
            },
            Kind::Float { range, get, .. } => {
                let (display, editing, has_error) = match edit {
                    Some((text, err)) => (text.to_owned(), true, err),
                    None => (format_compact_f32(get(view)), false, false),
                };
                SettingsPropertyValue::Float {
                    display,
                    unit: range.unit.to_owned(),
                    editing,
                    has_error,
                }
            }
            Kind::Color { get, .. } => {
                let color = get(view);
                let (rgba, hex, editing, has_error) = match edit {
                    Some((text, err)) => (
                        parse_hex_flexible(text).map_or(color.0, |c| c.0),
                        text.to_owned(),
                        true,
                        err,
                    ),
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

    /// The current value as search matches it.
    #[must_use]
    pub fn search_value_text(&self, view: &Cfg) -> String {
        match self.kind {
            Kind::Bool { get, .. } => if get(view) { "on true" } else { "off false" }.to_owned(),
            Kind::Enum { choices, get, .. } => choices[get(view)].search.to_owned(),
            Kind::Float { range, get, .. } => {
                format!("{}{}", format_compact_f32(get(view)), range.unit)
            }
            Kind::Color { get, .. } => get(view).to_hex(),
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Every stage.json leaf outside `keybinds` has exactly one entry, and every entry names a
    /// real leaf: a new config field without an entry fails here.
    #[test]
    fn table_covers_every_config_field_once() {
        let tree = serde_json::to_value(Cfg::default()).unwrap();
        let mut leaves = vec!["theme_apply_scope".to_owned(), "theme_preset".to_owned()];
        for (section, body) in tree.as_object().unwrap() {
            if let Some(fields) = body.as_object().filter(|_| section != "keybinds") {
                leaves.extend(fields.keys().map(|k| format!("{section}.{k}")));
            }
        }
        leaves.push(WM_MOD_KEY.to_owned());
        leaves.sort();
        let mut keys: Vec<String> = SETTINGS.iter().map(|s| s.key.to_owned()).collect();
        keys.sort();
        assert_eq!(keys, leaves);
    }

    /// stage.json accepts at least what the editor offers; the editor offers only its range.
    #[test]
    fn editor_range_sits_inside_what_validation_accepts() {
        for s in SETTINGS {
            let Kind::Float { range, .. } = s.kind else {
                continue;
            };
            assert!(
                range.accepts(range.edit_min) && range.accepts(range.edit_max),
                "{}",
                s.key
            );
            let over = range.edit_max + range.step;
            for (v, ok) in [
                (range.edit_min, true),
                (range.edit_max, true),
                (over, false),
            ] {
                let mut cfg = Cfg::default();
                let typed = s.apply_text(&mut cfg, &v.to_string());
                assert_eq!(typed.is_ok(), ok, "{} typed {v}: {typed:?}", s.key);
            }
            let mut beyond = Cfg::default();
            s.set_value(&mut beyond, Value::Float(range.max * 2.0 + 1.0));
            let err = beyond.validate().expect_err(s.key);
            assert!(err.contains(s.key), "{err}");
        }
    }

    /// A value stage.json accepts but the editor would not offer is shown as it is, and only
    /// the user's own edit of that row changes it.
    #[test]
    fn a_value_outside_the_editor_range_is_shown_untouched() {
        let gap = Setting::find("wm.gap").unwrap();
        let mut cfg = Cfg::default();
        cfg.wm.gap = 2500.0;
        cfg.validate().unwrap();
        let shown = gap.view_value(&cfg, None);
        assert!(
            matches!(&shown, SettingsPropertyValue::Float { display, .. } if display == "2500"),
            "{shown:?}"
        );
        assert!(gap.is_modified(&cfg, &Cfg::default()));
        assert_eq!(cfg.wm.gap, 2500.0);
        // Stepping is an edit: it moves into the editor's range.
        assert!(gap.step(&mut cfg, -1.0).unwrap());
        assert_eq!(cfg.wm.gap, 200.0);
    }

    #[test]
    fn every_tab_lists_its_settings_and_enums_cycle_round() {
        assert_eq!(Setting::for_tab(SettingsTab::Keybindings).count(), 0);
        for s in SETTINGS {
            if let Kind::Enum { choices, .. } = s.kind {
                let mut cfg = Cfg::default();
                let start = s.value(&cfg);
                for _ in 0..choices.len() {
                    let view = cfg.clone();
                    assert!(s.cycle(&view, &mut cfg, true));
                }
                assert!(start == s.value(&cfg), "{} cycles back", s.key);
            }
        }
    }
}
