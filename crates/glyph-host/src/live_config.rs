//! Live-patchable Stage configuration (`StageLiveConfig`, patched by `StageConfigPatch`), atomic safe
//! persistence (`save_live_config`), and event-driven `PathWatcher` file watchers for
//! `--stage-shader-dir` and `--stage-config`.

use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use glyph_port::StageShaderKind;
use glyph_ui::{
    resolve_desktop_theme_json, theme_preset_by_name, Color, ThemePresetSpec, ThemeTokens,
    THEME_PRESETS,
};
use glyph_wm::WmConfig;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use term_session::fs_watch::PathWatcher;

use crate::anim::AnimConfig;
use crate::dock::DockConfig;
use crate::keybinds::{KeybindConfig, KeybindConfigPatch};
use crate::links::LinksConfig;

/// Default Stage clear color (sRGB RGBA, matching the compositor's slate canvas).
pub const DEFAULT_CLEAR_COLOR: [f32; 4] = THEME_PRESETS[0].clear_color;
/// Default 3D Perspective landing yaw in degrees (`+16°`: eye to the right, looking left).
pub const DEFAULT_PERSPECTIVE_YAW_DEG: f32 = 16.0;
/// Default 3D Perspective landing pitch in degrees (`-19.5°`: eye above, looking down).
pub const DEFAULT_PERSPECTIVE_PITCH_DEG: f32 = -19.5;
/// Default number of workspace rows framed on 3D Perspective landing (~3–4 rows × ~2–3 columns).
pub const DEFAULT_PERSPECTIVE_ROWS: f32 = 3.2;
/// Default 2D Overview zoom (`Mod+O`).
pub const DEFAULT_OVERVIEW_ZOOM: f32 = 0.55;
/// Default minimum zoom floor for Fit-All / Fit-Most Overview (`Mod+G`).
pub const DEFAULT_FIT_ALL_MIN_ZOOM: f32 = 0.18;
/// Default perceptual text gamma (`1.0` = pure linear; `0.75` default paired with `1.6x` AA).
pub const DEFAULT_TEXT_GAMMA: f32 = glyph_compose::batch::DEFAULT_TEXT_GAMMA;
/// Default Slug reconstruction filter width multiplier (`1.0` = 1 px box; `1.6` = smooth AA).
pub const DEFAULT_TEXT_SOFTNESS: f32 = glyph_compose::batch::DEFAULT_TEXT_SOFTNESS;
/// Default Stage 3D perspective floor grid color (`[r, g, b, a]`).
pub const DEFAULT_FLOOR_GRID_COLOR: [f32; 4] = THEME_PRESETS[0].floor_grid_color;
/// Default terminal background color when `terminal.override_colors` is enabled.
pub const DEFAULT_TERMINAL_BG_COLOR: [f32; 4] = THEME_PRESETS[0].terminal_bg;
/// Default terminal foreground color when `terminal.override_colors` is enabled.
pub const DEFAULT_TERMINAL_FG_COLOR: [f32; 4] = THEME_PRESETS[0].terminal_fg;
/// Default terminal cursor color when `terminal.override_colors` is enabled.
pub const DEFAULT_TERMINAL_CURSOR_COLOR: [f32; 4] = THEME_PRESETS[0].terminal_cursor;
/// Default terminal selection background color when `terminal.override_colors` is enabled.
pub const DEFAULT_TERMINAL_SELECTION_BG: [f32; 4] = THEME_PRESETS[0].terminal_selection_bg;
/// Default terminal selection foreground color when `terminal.override_colors` is enabled.
pub const DEFAULT_TERMINAL_SELECTION_FG: [f32; 4] = THEME_PRESETS[0].terminal_selection_fg;

/// Default Monaspace Neon optical weight (`wght` axis in `[200, 800]`).
pub const DEFAULT_FONT_WEIGHT: f32 = glyph_compose::fonts::DEFAULT_STAGE_FONT_WEIGHT;
/// Default Stage primary monospace font family (bundled variable font).
pub const DEFAULT_FONT_FAMILY: &str = "monaspace-neon";

fn default_font_family() -> String {
    DEFAULT_FONT_FAMILY.to_owned()
}

const fn default_floating_shadow() -> bool {
    true
}

const fn default_cursor_trail_duration() -> f32 {
    0.18
}

const fn default_unfocused_hollow_cursor() -> bool {
    true
}

const fn default_desk_auto_capture() -> bool {
    true
}

const fn default_desk_auto_relative_mouse() -> bool {
    true
}

/// Visual trail shader drawn when the active terminal cursor jumps across panes or by `>= 2` cells.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorTrailMode {
    /// Disable animated cursor trails.
    Off,
    /// Tapered world-space luminous comet smear streaking from the previous cell to the active cell.
    #[default]
    Comet,
}
/// Minimum allowed `compose.frame_latency` (`wgpu::SurfaceConfiguration::desired_maximum_frame_latency`).
pub const MIN_FRAME_LATENCY: u32 = crate::screens::MIN_FRAME_LATENCY;
/// Maximum allowed `compose.frame_latency`.
pub const MAX_FRAME_LATENCY: u32 = crate::screens::MAX_FRAME_LATENCY;
/// Default terminal logical cell height (`20.0 px` line pitch on `9.0 px` cells).
pub const DEFAULT_TERMINAL_CELL_HEIGHT: f32 = crate::providers::terminal::DEFAULT_CELL_SIZE.1;
/// Minimum configurable terminal cell height in logical pixels.
pub const MIN_TERMINAL_CELL_HEIGHT: f32 = crate::providers::terminal::MIN_TERMINAL_CELL_HEIGHT;
/// Maximum configurable terminal cell height in logical pixels.
pub const MAX_TERMINAL_CELL_HEIGHT: f32 = crate::providers::terminal::MAX_TERMINAL_CELL_HEIGHT;
/// Default text scale multiplier for File Viewer and User Guide content panes.
pub const DEFAULT_VIEWER_TEXT_SCALE: f32 = 1.0;
/// Minimum configurable File Viewer / User Guide text scale multiplier.
pub const MIN_VIEWER_TEXT_SCALE: f32 = 0.6;
/// Maximum configurable File Viewer / User Guide text scale multiplier.
pub const MAX_VIEWER_TEXT_SCALE: f32 = 3.0;
/// Step size for File Viewer / User Guide text scale setting.
pub const VIEWER_TEXT_SCALE_STEP: f32 = 0.1;

/// Upper bound on live config or shader files read from disk (1 MiB, matching `PathWatcher`).
pub const MAX_WATCHED_FILE_BYTES: u64 = 1024 * 1024;

fn deserialize_rgba<'de, D: Deserializer<'de>>(deserializer: D) -> Result<[f32; 4], D::Error> {
    Color::deserialize(deserializer).map(|c| c.0)
}

fn deserialize_frame_latency<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    let val = Value::deserialize(deserializer)?;
    match val {
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                u32::try_from(u).map_err(|_| {
                    serde::de::Error::custom(format!(
                        "compose.frame_latency must be an integer in {MIN_FRAME_LATENCY}..={MAX_FRAME_LATENCY} (got {u})"
                    ))
                })
            } else {
                Err(serde::de::Error::custom(format!(
                    "compose.frame_latency must be an integer in {MIN_FRAME_LATENCY}..={MAX_FRAME_LATENCY} (got {n})"
                )))
            }
        }
        other => Err(serde::de::Error::custom(format!(
            "compose.frame_latency must be an integer in {MIN_FRAME_LATENCY}..={MAX_FRAME_LATENCY} (got {other})"
        ))),
    }
}

/// Live-patchable compositor presentation and camera framing settings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ComposeConfig {
    /// Background clear color as `[r, g, b, a]` in `0.0..=1.0` (accepts `#rrggbb`/`#rrggbbaa`
    /// hex strings or 4-float arrays on deserialize).
    #[serde(deserialize_with = "deserialize_rgba")]
    pub clear_color: [f32; 4],
    /// Whether the perspective-mode 3D floor grid is drawn.
    pub floor_grid: bool,
    /// Color of the perspective-mode 3D floor grid (`[r, g, b, a]` in `0.0..=1.0`).
    #[serde(deserialize_with = "deserialize_rgba")]
    pub floor_grid_color: [f32; 4],
    /// Default 3D Perspective landing yaw in degrees (`[-75.0, 75.0]`; positive = eye right, looking left).
    pub perspective_yaw_deg: f32,
    /// Default 3D Perspective landing pitch in degrees (`[-75.0, 75.0]`; negative = eye above, looking down).
    pub perspective_pitch_deg: f32,
    /// Target workspace rows framed by default when jumping to 3D Perspective (`[1.0, 8.0]`).
    pub perspective_rows: f32,
    /// Zoom factor for local 2D Overview (`Mod+O`, `[0.15, 1.0]`).
    pub overview_zoom: f32,
    /// Minimum readability zoom floor for Fit-All / Fit-Most Overview (`Mod+G`, `[0.08, 0.8]`).
    pub fit_all_min_zoom: f32,
    /// Luminance-aware perceptual text gamma (`[0.5, 2.5]`; `1.0` = linear, `0.75` default).
    pub text_gamma: f32,
    /// Slug reconstruction filter width multiplier (`[0.8, 2.0]`; `1.0` = 1 px, `1.6` default).
    pub text_softness: f32,
    /// Variable-font optical weight (`wght` axis for Monaspace Neon, `[200.0, 800.0]`).
    pub font_weight: f32,
    /// Primary bundled font family (`"monaspace-neon"`, `"monaspace-argon"`, or `"cousine"`).
    #[serde(default = "default_font_family")]
    pub font_family: String,
    /// Dark dimming scrim (`0.0..=1.0`, UI `0.0..=0.95`) drawn over unfocused panes (`0.0` = off).
    #[serde(default)]
    pub unfocused_dim: f32,
    /// Gentle Kawase blur radius in logical pixels (`0.0..=64.0`, UI `0.0..=24.0`) over unfocused
    /// tiled panes (`0.0` = off, zero offscreen VRAM/passes).
    #[serde(default)]
    pub unfocused_blur: f32,
    /// Chroma desaturation strength (`0.0..=1.0`) over unfocused tiled panes (`0.0` = off).
    #[serde(default)]
    pub unfocused_desaturate: f32,
    /// Animated cursor trail shader mode (`"off"` or `"comet"`).
    #[serde(default)]
    pub cursor_trail: CursorTrailMode,
    /// Approximate settle duration (seconds) for the cursor comet trail (`0.02..=2.0`, UI `0.06..=0.60`).
    #[serde(default = "default_cursor_trail_duration")]
    pub cursor_trail_duration: f32,
    /// Whether floating window slabs render an elevated SDF drop shadow.
    #[serde(default = "default_floating_shadow")]
    pub floating_shadow: bool,
    /// Desired maximum swapchain frame latency passed to `wgpu::SurfaceConfiguration`
    /// (`1..=3`, defaulting to `glyph_config::settings().gpu.frame_latency()`, i.e. `2`).
    #[serde(deserialize_with = "deserialize_frame_latency")]
    pub frame_latency: u32,
}

impl Default for ComposeConfig {
    fn default() -> Self {
        Self {
            clear_color: DEFAULT_CLEAR_COLOR,
            floor_grid: true,
            floor_grid_color: DEFAULT_FLOOR_GRID_COLOR,
            perspective_yaw_deg: DEFAULT_PERSPECTIVE_YAW_DEG,
            perspective_pitch_deg: DEFAULT_PERSPECTIVE_PITCH_DEG,
            perspective_rows: DEFAULT_PERSPECTIVE_ROWS,
            overview_zoom: DEFAULT_OVERVIEW_ZOOM,
            fit_all_min_zoom: DEFAULT_FIT_ALL_MIN_ZOOM,
            text_gamma: DEFAULT_TEXT_GAMMA,
            text_softness: DEFAULT_TEXT_SOFTNESS,
            font_weight: DEFAULT_FONT_WEIGHT,
            font_family: default_font_family(),
            unfocused_dim: 0.0,
            unfocused_blur: 0.0,
            unfocused_desaturate: 0.0,
            cursor_trail: CursorTrailMode::default(),
            cursor_trail_duration: default_cursor_trail_duration(),
            floating_shadow: true,
            frame_latency: glyph_config::settings().gpu.frame_latency(),
        }
    }
}

/// Which subset of theme properties a `theme_preset` selection applies in Settings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeApplyScope {
    /// Apply UI & chrome surfaces, canvas/floor grid, borders, text/accent, and terminal colors.
    #[default]
    All,
    /// Apply only UI surface backgrounds (`bg_*`), `compose.clear_color`, and `compose.floor_grid_color`.
    UiChrome,
    /// Apply only borders (`border_*`), text (`text_*`), and `theme.accent`.
    BordersAccent,
    /// Apply only `terminal.override_colors = true` and terminal color tokens.
    TerminalColors,
}

/// Complete Stage theme preset bundle: UI tokens, canvas/floor grid, and terminal palette.
#[derive(Clone, Debug, PartialEq)]
pub struct StageThemeBundle {
    pub name: &'static str,
    pub theme: ThemeTokens,
    pub clear_color: [f32; 4],
    pub floor_grid_color: [f32; 4],
    pub terminal_bg: [f32; 4],
    pub terminal_fg: [f32; 4],
    pub terminal_cursor: [f32; 4],
    pub terminal_selection_bg: [f32; 4],
    pub terminal_selection_fg: [f32; 4],
}

fn apply_terminal_colors(bundle: &StageThemeBundle, cfg: &mut StageLiveConfig) {
    cfg.terminal.override_colors = true;
    cfg.terminal.bg_color = bundle.terminal_bg;
    cfg.terminal.fg_color = bundle.terminal_fg;
    cfg.terminal.cursor_color = bundle.terminal_cursor;
    cfg.terminal.selection_bg = bundle.terminal_selection_bg;
    cfg.terminal.selection_fg = bundle.terminal_selection_fg;
}

impl StageThemeBundle {
    /// Apply this bundle onto `cfg` restricted to `scope`.
    pub fn apply_to(&self, cfg: &mut StageLiveConfig, scope: ThemeApplyScope) {
        match scope {
            ThemeApplyScope::All => {
                cfg.theme_preset = Some(self.name.to_owned());
                cfg.theme = self.theme.clone();
                cfg.compose.clear_color = self.clear_color;
                cfg.compose.floor_grid_color = self.floor_grid_color;
                apply_terminal_colors(self, cfg);
            }
            ThemeApplyScope::UiChrome => {
                cfg.theme.bg_bar = self.theme.bg_bar;
                cfg.theme.bg_panel = self.theme.bg_panel;
                cfg.theme.bg_raised = self.theme.bg_raised;
                cfg.theme.bg_selected = self.theme.bg_selected;
                cfg.theme.bg_scrim = self.theme.bg_scrim;
                cfg.compose.clear_color = self.clear_color;
                cfg.compose.floor_grid_color = self.floor_grid_color;
            }
            ThemeApplyScope::BordersAccent => {
                cfg.theme.border_subtle = self.theme.border_subtle;
                cfg.theme.border_focused = self.theme.border_focused;
                cfg.theme.border_urgent = self.theme.border_urgent;
                cfg.theme.text_primary = self.theme.text_primary;
                cfg.theme.text_muted = self.theme.text_muted;
                cfg.theme.accent = self.theme.accent;
            }
            ThemeApplyScope::TerminalColors => apply_terminal_colors(self, cfg),
        }
    }
}

/// Canonical list of built-in Stage theme preset names in Settings order (sourced from
/// [`glyph_ui::THEME_PRESETS`]).
pub const THEME_PRESET_NAMES: [&str; THEME_PRESETS.len()] = {
    let mut names = [""; THEME_PRESETS.len()];
    let mut i = 0;
    while i < THEME_PRESETS.len() {
        names[i] = THEME_PRESETS[i].name;
        i += 1;
    }
    names
};

impl From<&ThemePresetSpec> for StageThemeBundle {
    fn from(spec: &ThemePresetSpec) -> Self {
        Self {
            name: spec.name,
            theme: (spec.build_tokens)(),
            clear_color: spec.clear_color,
            floor_grid_color: spec.floor_grid_color,
            terminal_bg: spec.terminal_bg,
            terminal_fg: spec.terminal_fg,
            terminal_cursor: spec.terminal_cursor,
            terminal_selection_bg: spec.terminal_selection_bg,
            terminal_selection_fg: spec.terminal_selection_fg,
        }
    }
}

/// Resolve a named theme preset into its full [`StageThemeBundle`].
pub fn resolve_theme_bundle(name: &str) -> Result<StageThemeBundle, String> {
    theme_preset_by_name(name)
        .map(StageThemeBundle::from)
        .ok_or_else(|| {
            format!(
                "unknown theme_preset '{}' (expected one of: {})",
                name.trim().to_ascii_lowercase(),
                THEME_PRESET_NAMES.join(", ")
            )
        })
}

/// Resolve a named theme preset to its canonical name and [`ThemeTokens`].
pub fn resolve_theme_preset(name: &str) -> Result<(&'static str, ThemeTokens), String> {
    resolve_theme_bundle(name).map(|b| (b.name, b.theme))
}

/// How macOS Option (`⌥`) behaves in focused Stage terminals.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MacosOptionAsAlt {
    /// Both left and right Option keys act as Alt/Meta (`ESC` prefix).
    #[default]
    Both,
    /// Only left Option acts as Alt/Meta; right Option types macOS composed characters.
    Left,
    /// Only right Option acts as Alt/Meta; left Option types macOS composed characters.
    Right,
    /// Neither Option key acts as Alt/Meta (macOS composed characters everywhere).
    None,
}

/// Live-patchable terminal editing, selection, and clipboard settings (`terminal.*`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TerminalConfig {
    /// How macOS Option (`⌥`) acts as Alt in focused terminals (`"both"`, `"left"`, `"right"`, `"none"`).
    pub macos_option_as_alt: MacosOptionAsAlt,
    /// Automatically clear an active terminal text selection when typing.
    pub selection_clear_on_typing: bool,
    /// Automatically copy completed mouse selections (`PRIMARY` on Linux; clipboard on macOS).
    pub copy_on_select: bool,
    /// Allow terminal programs to write the host clipboard via `OSC 52` (reads `?` remain blocked).
    pub osc52_clipboard: bool,
    /// Draw an outlined hollow cursor box in unfocused terminal panes instead of hiding the cursor.
    #[serde(default = "default_unfocused_hollow_cursor")]
    pub unfocused_hollow_cursor: bool,
    /// Terminal logical cell height / font pitch in logical pixels (`[12.0, 48.0]`).
    pub cell_height: f32,
    /// When `true`, apply custom Stage terminal background/foreground/cursor/selection colors
    /// instead of the daemon's defaults (leaving explicit app/syntax colors untouched).
    pub override_colors: bool,
    /// Custom terminal background slab and default cell background color.
    #[serde(deserialize_with = "deserialize_rgba")]
    pub bg_color: [f32; 4],
    /// Custom terminal default foreground text color.
    #[serde(deserialize_with = "deserialize_rgba")]
    pub fg_color: [f32; 4],
    /// Custom terminal cursor color.
    #[serde(deserialize_with = "deserialize_rgba")]
    pub cursor_color: [f32; 4],
    /// Custom terminal selection highlight background color.
    #[serde(deserialize_with = "deserialize_rgba")]
    pub selection_bg: [f32; 4],
    /// Custom terminal selection highlight foreground text color.
    #[serde(deserialize_with = "deserialize_rgba")]
    pub selection_fg: [f32; 4],
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            macos_option_as_alt: MacosOptionAsAlt::Both,
            selection_clear_on_typing: true,
            copy_on_select: !cfg!(target_os = "macos"),
            osc52_clipboard: true,
            unfocused_hollow_cursor: default_unfocused_hollow_cursor(),
            cell_height: DEFAULT_TERMINAL_CELL_HEIGHT,
            override_colors: false,
            bg_color: DEFAULT_TERMINAL_BG_COLOR,
            fg_color: DEFAULT_TERMINAL_FG_COLOR,
            cursor_color: DEFAULT_TERMINAL_CURSOR_COLOR,
            selection_bg: DEFAULT_TERMINAL_SELECTION_BG,
            selection_fg: DEFAULT_TERMINAL_SELECTION_FG,
        }
    }
}

/// Live-patchable Command Palette card dimensions (`palette.*`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PaletteConfig {
    /// Command Palette card width in logical pixels (`320.0..=960.0`).
    pub width: f32,
    /// Command Palette card height in logical pixels (`240.0..=900.0`).
    pub height: f32,
}

impl Default for PaletteConfig {
    fn default() -> Self {
        Self {
            width: glyph_ui::PALETTE_DEFAULT_WIDTH,
            height: glyph_ui::PALETTE_DEFAULT_HEIGHT,
        }
    }
}

/// Live-patchable File Viewer and User Guide content presentation settings (`viewer.*`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ViewerConfig {
    /// Default text scale multiplier for File Viewer and Guide content (`[0.6, 3.0]`, default `1.0`).
    pub text_scale: f32,
}

impl Default for ViewerConfig {
    fn default() -> Self {
        Self {
            text_scale: DEFAULT_VIEWER_TEXT_SCALE,
        }
    }
}

/// Live-patchable fleet & companion-layer preferences (`fleet.*`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FleetConfig {
    /// Automatically mount a live Agent Chat Z-stack layer behind fleet-matched agent terminals
    /// (`false` = lazy on-demand via `CHAT` chip or `Mod+Z`).
    #[serde(default)]
    pub auto_attach_chat: bool,
    /// When `false` (default, editor-style), `Enter` inserts a newline in the Agent Chat composer
    /// and `Cmd+Enter` (macOS) / `Ctrl+Enter` sends. When `true`, `Enter` sends and `Shift+Enter`
    /// inserts a newline.
    #[serde(default)]
    pub chat_enter_to_send: bool,
}

/// Streamed desktop (`desk://`) input capture and pointer settings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeskConfig {
    /// Automatically capture keyboard and pointer input when full-screening a `desk://` window
    /// (`Mod+Enter`).
    #[serde(default = "default_desk_auto_capture")]
    pub auto_capture_on_fullscreen: bool,
    /// Automatically lock and hide the local pointer for relative motion while captured and the
    /// remote desktop hides its cursor.
    #[serde(default = "default_desk_auto_relative_mouse")]
    pub auto_relative_mouse: bool,
    /// Opt-in macOS `CGEventTap` active strictly while capturing a `desk://` stream so
    /// macOS-intercepted keys (`Ctrl+Arrows`, `Cmd+Space`, `Cmd+Shift+3/4/5`, system F-keys)
    /// reach the remote desktop (`Cmd+Tab` stays with macOS). Requires macOS Accessibility
    /// permission.
    #[serde(default)]
    pub macos_event_tap: bool,
}

impl Default for DeskConfig {
    fn default() -> Self {
        Self {
            auto_capture_on_fullscreen: true,
            auto_relative_mouse: true,
            macos_event_tap: false,
        }
    }
}

/// Complete authoritative live-patchable Stage configuration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StageLiveConfig {
    pub theme_preset: Option<String>,
    #[serde(default)]
    pub theme_apply_scope: ThemeApplyScope,
    pub theme: ThemeTokens,
    pub wm: WmConfig,
    pub anim: AnimConfig,
    pub compose: ComposeConfig,
    pub dock: DockConfig,
    pub fleet: FleetConfig,
    pub desk: DeskConfig,
    pub palette: PaletteConfig,
    pub links: LinksConfig,
    pub terminal: TerminalConfig,
    pub viewer: ViewerConfig,
    pub keybinds: KeybindConfig,
}

impl Default for StageLiveConfig {
    fn default() -> Self {
        Self {
            theme_preset: Some("dark".to_owned()),
            theme_apply_scope: ThemeApplyScope::default(),
            theme: ThemeTokens::dark(),
            wm: WmConfig::default(),
            anim: AnimConfig::default(),
            compose: ComposeConfig::default(),
            dock: DockConfig::default(),
            fleet: FleetConfig::default(),
            desk: DeskConfig::default(),
            palette: PaletteConfig::default(),
            links: LinksConfig::default(),
            terminal: TerminalConfig::default(),
            viewer: ViewerConfig::default(),
            keybinds: KeybindConfig::default(),
        }
    }
}

impl StageLiveConfig {
    /// Check the preset name, every setting against its entry in
    /// the settings table (`settings/table.rs`), and the keybinding overrides.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(ref preset) = self.theme_preset {
            let _ = resolve_theme_preset(preset)?;
        }
        crate::settings::table::validate(self)?;
        self.keybinds.validate()
    }

    /// Parses a stage.json file's bytes. A key Stage does not know is skipped and returned by
    /// its full path (`theme.bar_height`), so a removed setting never costs the rest of the
    /// file. Bad JSON, bytes that are not UTF-8, a wrong type or an out-of-range value reject it.
    pub fn from_json_bytes(raw: &[u8]) -> Result<(Self, Vec<String>), String> {
        let text = std::str::from_utf8(raw)
            .map_err(|e| format!("invalid stage config: not UTF-8 ({e})"))?;
        let val =
            serde_json::from_str(text).map_err(|e| format!("invalid stage config JSON: {e}"))?;
        let (patch, skipped) = StageConfigPatch::parse(val)?;
        Ok((patch.apply_to(&Self::default())?, skipped))
    }
}

/// A partial stage.json: any subset of [`StageLiveConfig`]'s keys, where `null` leaves a key as
/// it is (`ControlCommand::PatchConfig`, `--stage-config`). Unknown keys are refused by name when
/// parsing; values are checked when the patch is applied.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StageConfigPatch {
    /// A known preset name: the theme resets to it before `fields.theme` applies.
    theme_preset: Option<String>,
    /// Keybindings merge rather than replace, so they keep their own patch with `reset`.
    keybinds: Option<KeybindConfigPatch>,
    /// Every other key, shaped like the serialized [`StageLiveConfig`].
    fields: serde_json::Map<String, Value>,
}

impl StageConfigPatch {
    /// Parse a patch from a JSON object, refusing keys [`StageLiveConfig`] does not have.
    pub fn from_json_value(val: Value) -> Result<Self, String> {
        let (patch, unknown) = Self::parse(val)?;
        match unknown.first() {
            Some(at) => Err(format!("invalid stage config patch: unknown key `{at}`")),
            None => Ok(patch),
        }
    }

    /// Parse a patch from a JSON object, leaving out the keys [`StageLiveConfig`] does not have
    /// and returning their paths.
    fn parse(val: Value) -> Result<(Self, Vec<String>), String> {
        let Value::Object(mut fields) = val else {
            return Err("invalid stage config patch: expected a JSON object".to_owned());
        };
        let mut unknown = Vec::new();
        let shape = file_shape()?;
        drop_unknown_keys(&mut fields, shape, "", &mut unknown);
        let theme_preset = match fields.remove("theme_preset") {
            None | Some(Value::Null) => None,
            Some(Value::String(name)) => Some(name),
            Some(other) => {
                return Err(format!(
                    "invalid stage config patch: theme_preset must be a string (got {other})"
                ))
            }
        };
        let keybinds = match fields.remove("keybinds") {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                serde_json::from_value(v)
                    .map_err(|e| format!("invalid stage config patch: keybinds: {e}"))?,
            ),
        };
        Ok((
            Self {
                theme_preset,
                keybinds,
                fields,
            },
            unknown,
        ))
    }

    /// Whether the patch sets or resets the primary modifier (which then replaces `--stage-mod`).
    #[must_use]
    pub fn overrides_wm_mod(&self) -> bool {
        self.keybinds
            .as_ref()
            .is_some_and(KeybindConfigPatch::overrides_wm_mod)
    }

    /// Merge this patch onto `base` and validate the whole result.
    pub fn apply_to(&self, base: &StageLiveConfig) -> Result<StageLiveConfig, String> {
        let mut tree = config_tree(base)?;
        if let Some(name) = &self.theme_preset {
            let bundle = resolve_theme_bundle(name)?;
            let mut patched = base.clone();
            bundle.apply_to(&mut patched, ThemeApplyScope::All);
            tree = config_tree(&patched)?;
        }
        for (key, value) in &self.fields {
            merge_json(&mut tree[key.as_str()], value);
        }
        let desktop_theme = resolve_desktop_theme_json(&tree)?;
        let mut next: StageLiveConfig =
            serde_json::from_value(tree).map_err(|e| format!("invalid stage config: {e}"))?;
        next.theme = desktop_theme.tokens;
        next.compose.clear_color = desktop_theme.clear_color;
        if let Some(family) = desktop_theme.font_family {
            next.compose.font_family = family;
        }
        if let Some(weight) = desktop_theme.font_weight {
            next.compose.font_weight = weight;
        }
        next.keybinds = match &self.keybinds {
            Some(patch) => patch.apply_to(&base.keybinds)?,
            None => base.keybinds.clone(),
        };
        next.validate()?;
        Ok(next)
    }
}

/// `cfg` as JSON, without `keybinds` (which [`StageConfigPatch`] merges on its own).
fn config_tree(cfg: &StageLiveConfig) -> Result<Value, String> {
    let mut tree = serde_json::to_value(cfg).map_err(|e| e.to_string())?;
    if let Some(map) = tree.as_object_mut() {
        map.remove("keybinds");
    }
    Ok(tree)
}

/// Every key a stage.json may hold, shaped like the file (`OnceLock`-cached). `keybinds.overrides`
/// is a map of actions, which its own parser checks.
fn file_shape() -> Result<&'static serde_json::Map<String, Value>, String> {
    static FILE_SHAPE: OnceLock<Result<serde_json::Map<String, Value>, String>> = OnceLock::new();
    FILE_SHAPE
        .get_or_init(|| {
            let mut shape = config_tree(&StageLiveConfig::default())?;
            let mut keybinds =
                serde_json::to_value(KeybindConfigPatch::default()).map_err(|e| e.to_string())?;
            keybinds["overrides"] = Value::Null;
            shape["keybinds"] = keybinds;
            match shape {
                Value::Object(map) => Ok(map),
                _ => Err("stage config is not an object".to_owned()),
            }
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// Remove every key of `patch` (at any depth) that `shape` does not have, pushing its path.
fn drop_unknown_keys(
    patch: &mut serde_json::Map<String, Value>,
    shape: &serde_json::Map<String, Value>,
    path: &str,
    unknown: &mut Vec<String>,
) {
    patch.retain(|key, value| {
        let at = if path.is_empty() {
            key.clone()
        } else {
            format!("{path}.{key}")
        };
        match (shape.get(key), value) {
            (None, _) => {
                unknown.push(at);
                false
            }
            (Some(Value::Object(inner_shape)), Value::Object(inner)) => {
                drop_unknown_keys(inner, inner_shape, &at, unknown);
                true
            }
            _ => true,
        }
    });
}

/// Write `patch` into `dst`: objects merge key by key, `null` leaves `dst` alone, and anything
/// else replaces it.
fn merge_json(dst: &mut Value, patch: &Value) {
    match (dst, patch) {
        (_, Value::Null) => {}
        (Value::Object(dst), Value::Object(patch)) => {
            for (key, value) in patch {
                merge_json(dst.entry(key.as_str()).or_insert(Value::Null), value);
            }
        }
        (dst, value) => *dst = value.clone(),
    }
}

/// Read a watched config or shader file with [`local_sock::read_bounded`], capped at
/// [`MAX_WATCHED_FILE_BYTES`].
pub(crate) fn read_bounded_regular_file(path: &Path) -> io::Result<Vec<u8>> {
    local_sock::read_bounded(path, MAX_WATCHED_FILE_BYTES)
}

/// Refuse to replace a symlink or non-regular file at `path` ([`local_sock::check_replaceable`]).
pub(crate) fn reject_symlink_leaf(path: &Path, label: &str) -> Result<(), String> {
    local_sock::check_replaceable(path).map_err(|e| format!("{label}: {e}"))
}

pub(crate) fn format_live_config_bytes(cfg: &StageLiveConfig) -> Result<Vec<u8>, String> {
    let mut payload = serde_json::to_string_pretty(cfg)
        .map_err(|e| format!("failed serializing stage config: {e}"))?;
    payload.push('\n');
    Ok(payload.into_bytes())
}

/// Write validated config bytes to `path` with [`local_sock::write_atomic`] (`0o600`), creating a
/// missing parent directory `0o700` and refusing an untrusted one or a symlink leaf.
pub(crate) fn write_private_config_bytes(path: &Path, payload: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        local_sock::ensure_private_dir(parent, "stage config")?;
    }
    local_sock::write_atomic(path, payload).map_err(|e| format!("failed saving stage config: {e}"))
}

/// Patch only the `"dock"` section onto `base_json` (or `{}` when no `stage.json` exists yet)
/// and return pretty-formatted UTF-8 JSON bytes ending in `'\n'`.
///
/// Preserves sparse hand-written config files and unknown keys, and never persists unsaved
/// in-memory edits from elsewhere in [`StageLiveConfig`].
pub(crate) fn format_dock_patch_bytes(
    base_json: Option<&[u8]>,
    dock: &DockConfig,
) -> Result<Vec<u8>, String> {
    dock.validate()?;
    let mut map = match base_json {
        Some(raw) => {
            let text =
                std::str::from_utf8(raw).map_err(|e| format!("stage config is not UTF-8: {e}"))?;
            match serde_json::from_str::<Value>(text)
                .map_err(|e| format!("stage config is not valid JSON: {e}"))?
            {
                Value::Object(map) => map,
                _ => return Err("stage config root must be a JSON object".to_owned()),
            }
        }
        None => serde_json::Map::new(),
    };
    let dock_val =
        serde_json::to_value(dock).map_err(|e| format!("failed serializing dock config: {e}"))?;
    map.insert("dock".to_owned(), dock_val);
    let mut payload = serde_json::to_string_pretty(&Value::Object(map))
        .map_err(|e| format!("failed serializing stage config: {e}"))?;
    payload.push('\n');
    Ok(payload.into_bytes())
}

/// Validate `cfg` and write it to `path` with [`local_sock::write_atomic`] (`0o600`), creating a
/// missing parent directory `0o700` and refusing an untrusted one. A symlinked `path` (a
/// dotfiles-managed config) is refused rather than replaced. Returns the bytes written.
#[cfg(test)]
pub(crate) fn save_live_config(path: &Path, cfg: &StageLiveConfig) -> Result<Vec<u8>, String> {
    cfg.validate()?;
    let payload = format_live_config_bytes(cfg)?;
    write_private_config_bytes(path, &payload)?;
    Ok(payload)
}

// ── Event-driven zero-timer file watchers ────────────────────────────────────

/// Change event emitted by [`ShaderDirWatcher`] for one watched Stage WGSL file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShaderFileChange {
    /// Watched override file was created or modified with new UTF-8 WGSL text.
    Updated(String),
    /// Previously present override file was deleted (caller should reset to built-in WGSL).
    Removed,
}

/// Event-driven watcher over `--stage-shader-dir` for `stage_shapes.wgsl`, `stage_quad.wgsl`,
/// and `stage_cells.wgsl`.
///
/// Backed by [`PathWatcher`] (`inotify` / `kqueue` + self-pipe): ignores unrelated sibling files
/// and byte-identical saves, setting an atomic dirty flag and firing `wake()` only when one of
/// the 3 watched WGSL files actually changed bytes.
pub struct ShaderDirWatcher {
    dir: PathBuf,
    dirty: Arc<AtomicBool>,
    _watch: PathWatcher,
    last_bytes: [Option<Vec<u8>>; 3],
}

impl ShaderDirWatcher {
    /// Start watching `dir` for edits to the 3 Stage WGSL shaders.
    ///
    /// Captures the initial baseline snapshot atomically after arming OS watches so edits made
    /// immediately after `start` are never missed.
    pub fn start(dir: PathBuf, wake: Arc<dyn Fn() + Send + Sync>) -> Option<Self> {
        let paths: Vec<PathBuf> = StageShaderKind::ALL
            .iter()
            .map(|kind| dir.join(kind.file_name()))
            .collect();
        let dirty = Arc::new(AtomicBool::new(false));
        let dirty_cb = Arc::clone(&dirty);
        let on_change: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            dirty_cb.store(true, Ordering::Release);
            wake();
        });
        let (watch, snap) =
            PathWatcher::start_with_snapshot("stage-shader-watch", paths, on_change)?;
        let mut snap_iter = snap.into_iter();
        let last_bytes = [
            snap_iter.next().flatten(),
            snap_iter.next().flatten(),
            snap_iter.next().flatten(),
        ];
        Some(Self {
            dir,
            dirty,
            _watch: watch,
            last_bytes,
        })
    }

    /// Return any watched WGSL shaders that were already present when [`Self::start`] armed
    /// watches (useful for initial startup override loading).
    #[must_use]
    pub fn initial_shaders(&self) -> Vec<(StageShaderKind, String)> {
        let mut out = Vec::new();
        for (idx, kind) in StageShaderKind::ALL.into_iter().enumerate() {
            if let Some(ref bytes) = self.last_bytes[idx] {
                if let Ok(src) = String::from_utf8(bytes.clone()) {
                    out.push((kind, src));
                }
            }
        }
        out
    }

    /// Drain pending changes on the main thread and return every watched shader whose bytes
    /// actually changed or whose override file was removed since the previous baseline/read.
    pub fn take_changed(&mut self) -> Vec<(StageShaderKind, ShaderFileChange)> {
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return Vec::new();
        }
        let mut changed = Vec::new();
        for (idx, kind) in StageShaderKind::ALL.into_iter().enumerate() {
            let path = self.dir.join(kind.file_name());
            match read_bounded_regular_file(&path) {
                Ok(bytes) => {
                    if self.last_bytes[idx].as_deref() == Some(bytes.as_slice()) {
                        continue;
                    }
                    self.last_bytes[idx] = Some(bytes.clone());
                    match String::from_utf8(bytes) {
                        Ok(src) => changed.push((kind, ShaderFileChange::Updated(src))),
                        Err(err) => {
                            log::warn!(
                                "stage shader watcher ignoring non-UTF-8 {}: {err}",
                                path.display()
                            );
                        }
                    }
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    if self.last_bytes[idx].take().is_some() {
                        changed.push((kind, ShaderFileChange::Removed));
                    }
                }
                Err(e) => {
                    log::warn!("stage shader watcher read failed ({}): {e}", path.display());
                }
            }
        }
        changed
    }
}

/// Event-driven watcher over `--stage-config` JSON file.
///
/// Backed by [`PathWatcher`]: handles in-place saves, editor atomic renames, late file/dir
/// creation, and byte-level deduplication so no-op saves and sibling churn emit zero wakes.
pub struct ConfigFileWatcher {
    path: PathBuf,
    dirty: Arc<AtomicBool>,
    _watch: PathWatcher,
    last_bytes: Option<Vec<u8>>,
}

impl ConfigFileWatcher {
    /// Start watching `path` for configuration changes.
    pub fn start(path: PathBuf, wake: Arc<dyn Fn() + Send + Sync>) -> Option<Self> {
        let dirty = Arc::new(AtomicBool::new(false));
        let dirty_cb = Arc::clone(&dirty);
        let on_change: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            dirty_cb.store(true, Ordering::Release);
            wake();
        });
        let (watch, snap) =
            PathWatcher::start_with_snapshot("stage-config-watch", vec![path.clone()], on_change)?;
        let last_bytes = snap.into_iter().next().flatten();
        Some(Self {
            path,
            dirty,
            _watch: watch,
            last_bytes,
        })
    }

    /// Watched config file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The file's bytes captured at watcher startup, if it existed.
    #[must_use]
    pub fn initial_contents(&self) -> Option<Vec<u8>> {
        self.last_bytes.clone()
    }

    /// Stage wrote `bytes` to the file: the watcher does not hand them back as a change.
    pub fn record_written(&mut self, bytes: Vec<u8>) {
        self.last_bytes = Some(bytes);
    }

    /// Drain pending changes on the main thread and return the file's new bytes if they actually
    /// changed.
    pub fn take_changed(&mut self) -> Option<Vec<u8>> {
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return None;
        }
        match read_bounded_regular_file(&self.path) {
            Ok(bytes) => {
                if self.last_bytes.as_deref() == Some(bytes.as_slice()) {
                    return None;
                }
                self.last_bytes = Some(bytes.clone());
                Some(bytes)
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                self.last_bytes = None;
                None
            }
            Err(e) => {
                log::warn!(
                    "stage config watcher read failed ({}): {e}",
                    self.path.display()
                );
                None
            }
        }
    }
}

/// Combined handle owning optional [`ShaderDirWatcher`] and [`ConfigFileWatcher`] instances.
#[derive(Default)]
pub struct StageWatchers {
    pub shaders: Option<ShaderDirWatcher>,
    pub config: Option<ConfigFileWatcher>,
}

impl StageWatchers {
    /// Start any requested event-driven watchers sharing a single main-loop `wake` callback.
    #[must_use]
    pub fn start(
        shader_dir: Option<PathBuf>,
        config_path: Option<PathBuf>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let shaders = shader_dir.and_then(|dir| ShaderDirWatcher::start(dir, Arc::clone(&wake)));
        let config = config_path.and_then(|path| ConfigFileWatcher::start(path, wake));
        Self { shaders, config }
    }

    /// Drain changed shaders from the shader directory watcher, if active.
    pub fn take_changed_shaders(&mut self) -> Vec<(StageShaderKind, ShaderFileChange)> {
        self.shaders
            .as_mut()
            .map_or_else(Vec::new, ShaderDirWatcher::take_changed)
    }

    /// Drain changed config text from the config file watcher, if active.
    pub fn take_changed_config(&mut self) -> Option<Vec<u8>> {
        self.config
            .as_mut()
            .and_then(ConfigFileWatcher::take_changed)
    }
}

#[cfg(test)]
#[path = "live_config_pin_tests.rs"]
mod pin_tests;

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    impl StageLiveConfig {
        /// Parse a full or partial JSON config document layered over defaults, rejecting unknown
        /// fields and validating the resulting [`StageLiveConfig`].
        pub(crate) fn from_json_str(raw: &str) -> Result<Self, String> {
            StageConfigPatch::from_json_str(raw)?.apply_to(&Self::default())
        }
    }

    impl StageConfigPatch {
        /// Parse a patch from JSON text, refusing unknown keys.
        pub(crate) fn from_json_str(raw: &str) -> Result<Self, String> {
            let val = serde_json::from_str(raw)
                .map_err(|e| format!("invalid stage config patch JSON: {e}"))?;
            Self::from_json_value(val)
        }
    }

    /// Load and validate a live config file from `path` (accepts full or partial JSON config).
    pub(crate) fn load_live_config(path: &Path) -> Result<StageLiveConfig, String> {
        let bytes = read_bounded_regular_file(path)
            .map_err(|e| format!("failed reading stage config {}: {e}", path.display()))?;
        StageLiveConfig::from_json_bytes(&bytes).map(|(cfg, _)| cfg)
    }

    impl ShaderDirWatcher {
        /// Whether the watcher thread has signaled a pending change.
        pub(crate) fn is_dirty(&self) -> bool {
            self.dirty.load(Ordering::Acquire)
        }
    }

    impl ConfigFileWatcher {
        /// Whether the watcher thread has signaled a pending change.
        pub(crate) fn is_dirty(&self) -> bool {
            self.dirty.load(Ordering::Acquire)
        }
    }

    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new(tag: &str) -> Self {
            use std::sync::atomic::AtomicU64;
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "glyph-stage-livecfg-{tag}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create scratch dir");
            Self(dir)
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn live_config_validation_rejects_invalid_values_and_unknown_fields() {
        let base = StageLiveConfig::default();
        assert!(base.validate().is_ok());

        // Non-finite and negative WM/anim/theme/compose values must be rejected.
        let mut bad_gap = base.clone();
        bad_gap.wm.gap = -1.0;
        assert!(bad_gap.validate().is_err());

        let mut bad_pad = base.clone();
        bad_pad.wm.pad = f32::NAN;
        assert!(bad_pad.validate().is_err());

        let mut bad_title = base.clone();
        bad_title.theme.titlebar_height = -4.0;
        assert!(bad_title.validate().is_err());

        let mut bad_radius = base.clone();
        bad_radius.theme.radius_md = -0.5;
        assert!(bad_radius.validate().is_err());

        let mut bad_spacing = base.clone();
        bad_spacing.theme.spacing = -1.0;
        assert!(bad_spacing.validate().is_err());

        let mut bad_font = base.clone();
        bad_font.theme.font_px = 0.0;
        assert!(bad_font.validate().is_err());

        let mut huge_title = base.clone();
        huge_title.theme.titlebar_height = 1e4 + 1.0;
        assert!(huge_title.validate().is_err());

        let mut huge_font = base.clone();
        huge_font.theme.font_px = 1e3 + 1.0;
        assert!(huge_font.validate().is_err());

        let mut huge_gap = base.clone();
        huge_gap.wm.gap = 3.0e38;
        assert!(huge_gap.validate().is_err());

        let mut bad_theme_color = base.clone();
        bad_theme_color.theme.accent = Color::rgba(1.5, 0.0, 0.0, 1.0);
        assert!(bad_theme_color.validate().is_err());

        let mut bad_pose_rate = base.clone();
        bad_pose_rate.anim.pose_ease_rate = 0.0;
        assert!(bad_pose_rate.validate().is_err());

        let mut bad_clear_nan = base.clone();
        bad_clear_nan.compose.clear_color = [f32::NAN, 0.0, 0.0, 1.0];
        assert!(bad_clear_nan.validate().is_err());

        let mut bad_clear_inf = base.clone();
        bad_clear_inf.compose.clear_color = [0.0, f32::INFINITY, 0.0, 1.0];
        assert!(bad_clear_inf.validate().is_err());

        let mut bad_clear_range = base.clone();
        bad_clear_range.compose.clear_color = [0.0, 0.0, 1.2, 1.0];
        assert!(bad_clear_range.validate().is_err());

        let mut bad_preset = base.clone();
        bad_preset.theme_preset = Some("neon_vapor".to_owned());
        assert!(bad_preset.validate().is_err());

        // Patch JSON rejects unknown top-level and nested keys (`deny_unknown_fields`).
        assert!(StageConfigPatch::from_json_str(r#"{"bogus": 1}"#).is_err());
        assert!(StageConfigPatch::from_json_str(r#"{"wm": {"bogus": 1}}"#).is_err());
        assert!(StageConfigPatch::from_json_str(r#"{"anim": {"bogus": 1}}"#).is_err());
        assert!(StageConfigPatch::from_json_str(r#"{"theme": {"bogus": 1}}"#).is_err());
        assert!(StageConfigPatch::from_json_str(r#"{"compose": {"bogus": 1}}"#).is_err());
        assert!(StageConfigPatch::from_json_str(r#"{"dock": {"bogus": 1}}"#).is_err());

        // Patch JSON rejecting invalid preset and invalid numeric values on apply.
        let invalid_preset = StageConfigPatch::from_json_str(r#"{"theme_preset": "nope"}"#)
            .expect("parses as patch");
        assert!(invalid_preset.apply_to(&base).is_err());

        let invalid_title =
            StageConfigPatch::from_json_str(r#"{"theme": {"titlebar_height": 0.0}}"#)
                .expect("parses as patch");
        assert!(invalid_title.apply_to(&base).is_err());

        let invalid_wm =
            StageConfigPatch::from_json_str(r#"{"wm": {"gap": -5.0}}"#).expect("parses as patch");
        assert!(invalid_wm.apply_to(&base).is_err());

        let invalid_anim = StageConfigPatch::from_json_str(r#"{"anim": {"pose_ease_rate": 0.0}}"#)
            .expect("parses as patch");
        assert!(invalid_anim.apply_to(&base).is_err());

        let invalid_dock = StageConfigPatch::from_json_str(r#"{"dock": {"width": 999.0}}"#)
            .expect("parses as patch");
        assert!(invalid_dock.apply_to(&base).is_err());
    }

    #[test]
    fn theme_preset_and_partial_overrides_merge_and_compose_accepts_hex_and_rgba() {
        let base = StageLiveConfig::default();
        let patch = StageConfigPatch::from_json_value(serde_json::json!({
            "theme_preset": "warm",
            "theme": {
                "accent": "#ff5500",
                "titlebar_height": 32.0
            },
            "wm": {
                "gap": 14.0,
                "pad": 10.0
            },
            "anim": {
                "pose_ease_rate": 24.0,
                "enabled": false
            },
            "compose": {
                "clear_color": "#101820",
                "floor_grid": false
            },
            "dock": {
                "side": "right",
                "width": 310.0,
                "collapsed": false,
                "minimap_visible": false
            }
        }))
        .expect("parse patch");

        let merged = patch.apply_to(&base).expect("apply patch");
        assert_eq!(merged.theme_preset.as_deref(), Some("warm"));
        assert_eq!(merged.theme.bg_bar, ThemeTokens::warm().bg_bar);
        assert_eq!(merged.theme.accent, Color::parse_hex("#ff5500").unwrap());
        assert_eq!(merged.theme.titlebar_height, 32.0);
        assert_eq!(merged.wm.gap, 14.0);
        assert_eq!(merged.wm.pad, 10.0);
        assert_eq!(merged.anim.pose_ease_rate, 24.0);
        assert!(!merged.anim.enabled);
        assert_eq!(
            merged.compose.clear_color,
            Color::parse_hex("#101820").unwrap().0
        );
        assert!(!merged.compose.floor_grid);
        assert_eq!(merged.dock.side, glyph_ui::DockSide::Right);
        assert_eq!(merged.dock.width, 310.0);
        assert!(!merged.dock.collapsed);
        assert!(!merged.dock.minimap_visible);

        // Subsequent partial theme patch preserves preset tokens and updates only specified key.
        let patch2 = StageConfigPatch::from_json_str(
            r#"{"theme": {"spacing": 12.0}, "compose": {"clear_color": [0.1, 0.2, 0.3, 1.0]}}"#,
        )
        .expect("parse patch2");
        let merged2 = patch2.apply_to(&merged).expect("apply patch2");
        assert_eq!(merged2.theme_preset.as_deref(), Some("warm"));
        assert_eq!(merged2.theme.accent, merged.theme.accent);
        assert_eq!(merged2.theme.spacing, 12.0);
        assert_eq!(merged2.compose.clear_color, [0.1, 0.2, 0.3, 1.0]);
    }

    #[test]
    fn save_live_config_writes_atomic_0600_roundtrips_and_rejects_symlinks() {
        let dir = ScratchDir::new("save");
        let cfg_path = dir.0.join("nested").join("stage.json");

        let patch = StageConfigPatch::from_json_str(
            r##"{"theme_preset": "high_contrast", "theme": {"accent": "#22ddff"}, "wm": {"gap": 12.0}}"##,
        )
        .expect("patch");
        let cfg = patch.apply_to(&StageLiveConfig::default()).expect("apply");

        save_live_config(&cfg_path, &cfg).expect("save_live_config");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::symlink_metadata(&cfg_path)
                .expect("stat saved config")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "saved config must have 0o600 permissions");
        }

        // No leftover temp files next to stage.json.
        let leftover_tmps: Vec<_> = fs::read_dir(cfg_path.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(
            leftover_tmps.is_empty(),
            "leftover tmp files: {leftover_tmps:?}"
        );

        let loaded = load_live_config(&cfg_path).expect("reload saved config");
        assert_eq!(loaded, cfg);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            // Symlink leaf target must be rejected without modifying the target file.
            let real_target = dir.0.join("real-target.json");
            fs::write(&real_target, "UNTOUCHED").unwrap();
            let leaf_link = dir.0.join("link-stage.json");
            std::os::unix::fs::symlink(&real_target, &leaf_link).unwrap();
            assert!(
                save_live_config(&leaf_link, &cfg).is_err(),
                "symlink leaf target must be rejected"
            );
            assert_eq!(fs::read_to_string(&real_target).unwrap(), "UNTOUCHED");

            // Symlinked immediate parent directory (user-owned) must be rejected.
            let real_dir = dir.0.join("real-dir");
            let real_nested = real_dir.join("existing-sub");
            fs::create_dir_all(&real_nested).unwrap();
            let dir_link = dir.0.join("link-dir");
            std::os::unix::fs::symlink(&real_dir, &dir_link).unwrap();
            assert!(
                save_live_config(&dir_link.join("stage.json"), &cfg).is_err(),
                "symlinked immediate parent dir must be rejected"
            );
            assert!(!real_dir.join("stage.json").exists());

            // Symlinked ancestor pointing to a group/world-writable target must be rejected.
            fs::set_permissions(&real_dir, fs::Permissions::from_mode(0o777)).unwrap();
            assert!(
                save_live_config(&dir_link.join("existing-sub").join("stage.json"), &cfg).is_err(),
                "symlinked ancestor targeting world-writable dir must be rejected"
            );
            assert!(!real_nested.join("stage.json").exists());

            // Symlinked ancestor owned by euid targeting a private 0o700 dir (e.g. dotfiles ~/.config)
            // is trusted and allowed.
            fs::set_permissions(&real_dir, fs::Permissions::from_mode(0o700)).unwrap();
            save_live_config(&dir_link.join("existing-sub").join("stage.json"), &cfg)
                .expect("private euid-owned symlinked ancestor should be allowed");
            assert!(real_nested.join("stage.json").exists());

            // Group-writable 0o770 leaf parent directory must be rejected.
            let gw_dir = dir.0.join("group-writable");
            fs::create_dir(&gw_dir).unwrap();
            fs::set_permissions(&gw_dir, fs::Permissions::from_mode(0o770)).unwrap();
            assert!(
                save_live_config(&gw_dir.join("stage.json"), &cfg).is_err(),
                "group-writable 0o770 parent dir must be rejected"
            );
            assert!(!gw_dir.join("stage.json").exists());

            // Non-blocking FIFO read guard must reject a FIFO immediately without blocking.
            let fifo = dir.0.join("block.fifo");
            let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
            // SAFETY: valid nul-terminated path pointer for `mkfifo`.
            assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
            let err = read_bounded_regular_file(&fifo).expect_err("FIFO must be rejected");
            assert_eq!(err.kind(), ErrorKind::InvalidInput);
        }
    }

    #[cfg(unix)]
    #[test]
    fn shader_dir_watcher_zero_false_wakes_and_atomic_rename_delivery() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = ScratchDir::new("shader-watch");
        let shapes = dir.0.join(StageShaderKind::Shapes.file_name());
        let quad = dir.0.join(StageShaderKind::Quad.file_name());
        let sibling = dir.0.join("notes.txt");

        let shapes_v1 = "// stage_shapes v1\n";
        let shapes_v2 = "// stage_shapes v2\n";
        let quad_v1 = "// stage_quad v1\n";
        fs::write(&shapes, shapes_v1).unwrap();

        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let (tx, rx) = mpsc::channel::<()>();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
            let _ = tx.send(());
        });

        let mut watcher =
            ShaderDirWatcher::start(dir.0.clone(), wake).expect("ShaderDirWatcher should start");
        assert!(!watcher.is_dirty());
        assert_eq!(
            watcher.initial_shaders(),
            vec![(StageShaderKind::Shapes, shapes_v1.to_owned())]
        );

        // 1. Sibling file churn + byte-identical atomic replace must emit 0 wakes.
        fs::write(&sibling, "unrelated notes\n").unwrap();
        fs::remove_file(&sibling).unwrap();
        let identical = dir.0.join(".stage_shapes.wgsl.same");
        fs::write(&identical, shapes_v1).unwrap();
        fs::rename(&identical, &shapes).unwrap();

        // 2. Atomic rename creating `stage_quad.wgsl` wakes immediately via OS event.
        //    Because kernel events are FIFO, receiving this single wake proves steps above emitted 0 wakes.
        let staged_quad = dir.0.join(".stage_quad.wgsl.tmp");
        fs::write(&staged_quad, quad_v1).unwrap();
        fs::rename(&staged_quad, &quad).unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("atomic rename of stage_quad.wgsl must wake immediately");
        assert_eq!(
            wakes.load(Ordering::SeqCst),
            1,
            "sibling file + identical save + 1 real edit must emit exactly 1 wake"
        );
        assert!(rx.try_recv().is_err());
        assert_eq!(
            watcher.take_changed(),
            vec![(
                StageShaderKind::Quad,
                ShaderFileChange::Updated(quad_v1.to_owned())
            )]
        );
        assert!(watcher.take_changed().is_empty());

        // 3. Atomic rename updating `stage_shapes.wgsl` wakes immediately and delivers exact text.
        let staged_shapes = dir.0.join(".stage_shapes.wgsl.tmp");
        fs::write(&staged_shapes, shapes_v2).unwrap();
        fs::rename(&staged_shapes, &shapes).unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("atomic rename of stage_shapes.wgsl must wake immediately");
        assert_eq!(
            watcher.take_changed(),
            vec![(
                StageShaderKind::Shapes,
                ShaderFileChange::Updated(shapes_v2.to_owned())
            )]
        );

        // 3b. Removing `stage_quad.wgsl` wakes immediately and reports `Removed` so host resets
        //     to the built-in shader.
        fs::remove_file(&quad).unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("deleting stage_quad.wgsl must wake immediately");
        assert_eq!(
            watcher.take_changed(),
            vec![(StageShaderKind::Quad, ShaderFileChange::Removed)]
        );

        // 4. Drop joins cleanly and disconnects the wake sender.
        drop(watcher);
        while rx.try_recv().is_ok() {}
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }

    #[cfg(unix)]
    #[test]
    fn config_file_watcher_zero_false_wakes_and_handles_atomic_and_inplace_saves() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = ScratchDir::new("config-watch");
        let cfg = dir.0.join("stage.json");
        let sibling = dir.0.join("notes.txt");

        let v1 = r#"{"wm":{"gap":8.0}}"#;
        let v2 = r#"{"wm":{"gap":16.0}}"#;
        let v3 = r#"{"wm":{"gap":24.0}}"#;
        fs::write(&cfg, v1).unwrap();

        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let (tx, rx) = mpsc::channel::<()>();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
            let _ = tx.send(());
        });

        let mut watcher =
            ConfigFileWatcher::start(cfg.clone(), wake).expect("ConfigFileWatcher should start");
        assert!(!watcher.is_dirty());
        assert_eq!(watcher.initial_contents().as_deref(), Some(v1.as_bytes()));

        // 1. Sibling file churn + byte-identical atomic replace must emit 0 wakes.
        fs::write(&sibling, "ignored\n").unwrap();
        fs::remove_file(&sibling).unwrap();
        let same = dir.0.join(".stage.json.same");
        fs::write(&same, v1).unwrap();
        fs::rename(&same, &cfg).unwrap();

        // 2. Atomic rename with new JSON wakes immediately (proving step 1 emitted 0 wakes).
        let staged = dir.0.join(".stage.json.tmp");
        fs::write(&staged, v2).unwrap();
        fs::rename(&staged, &cfg).unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("atomic rename of stage.json must wake immediately");
        assert_eq!(
            wakes.load(Ordering::SeqCst),
            1,
            "sibling + identical save + 1 atomic rename must emit exactly 1 wake"
        );
        assert!(rx.try_recv().is_err());
        assert_eq!(watcher.take_changed().as_deref(), Some(v2.as_bytes()));
        assert_eq!(watcher.take_changed(), None);

        // 3. In-place save also wakes immediately and delivers updated contents.
        fs::write(&cfg, v3).unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("in-place save of stage.json must wake immediately");
        while rx.try_recv().is_ok() {}
        assert_eq!(watcher.take_changed().as_deref(), Some(v3.as_bytes()));

        // 4. Drop joins cleanly and disconnects the wake sender.
        drop(watcher);
        while rx.try_recv().is_ok() {}
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_config_file_is_handed_over_and_rejected_not_treated_as_missing() {
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = ScratchDir::new("config-non-utf8");
        let cfg = dir.0.join("stage.json");
        let bad: &[u8] = b"{\"wm\":{\"gap\":8.0}} \xff";
        fs::write(&cfg, bad).unwrap();
        let (tx, rx) = mpsc::channel::<()>();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = tx.send(());
        });
        let mut watcher = ConfigFileWatcher::start(cfg.clone(), wake).expect("watcher starts");

        // At boot: the bytes arrive, and loading them fails, so Stage marks the file rejected
        // and will not save over it.
        let initial = watcher
            .initial_contents()
            .expect("existing file is not missing");
        let err = StageLiveConfig::from_json_bytes(&initial).expect_err("not UTF-8");
        assert!(err.contains("UTF-8"), "{err}");
        assert!(load_live_config(&cfg).is_err());

        // Live: an edit that leaves the file non-UTF-8 is delivered too.
        fs::write(&cfg, b"{} \xfe").unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("in-place save wakes");
        let changed = watcher.take_changed().expect("non-UTF-8 edit is delivered");
        assert!(StageLiveConfig::from_json_bytes(&changed).is_err());
    }

    #[test]
    fn keybinds_config_roundtrips_through_save_and_load_live_config() {
        use crate::keybinds::{KeyChord, KeybindAction};
        use crate::StageModKey;

        let dir = ScratchDir::new("kb-roundtrip");
        let path = dir.0.join("stage.json");
        let mut cfg = StageLiveConfig::default();
        cfg.keybinds.set_for(
            KeybindAction::ToggleSettings,
            KeyChord::parse("Ctrl+Alt+Shift+Super+S").unwrap(),
            StageModKey::Super,
        );
        cfg.keybinds
            .unbind(KeybindAction::ToggleMinimap, StageModKey::Super);
        save_live_config(&path, &cfg).expect("save config with keybinds");
        let loaded = load_live_config(&path).expect("reload config with keybinds");
        assert_eq!(loaded, cfg);
    }

    #[test]
    fn compose_camera_framing_knobs_patch_validate_and_default_for_legacy_json() {
        let base = StageLiveConfig::default();
        assert!((base.compose.perspective_yaw_deg - 16.0).abs() < 1e-4);
        assert!((base.compose.perspective_pitch_deg - (-19.5)).abs() < 1e-4);
        assert!((base.compose.perspective_rows - 3.2).abs() < 1e-4);
        assert!((base.compose.overview_zoom - 0.55).abs() < 1e-4);
        assert!((base.compose.fit_all_min_zoom - 0.18).abs() < 1e-4);

        // Older `stage.json` without the 5 new compose fields deserializes cleanly to defaults.
        let legacy: StageLiveConfig = serde_json::from_str(
            r#"{"compose":{"clear_color":[0.05,0.06,0.08,1.0],"floor_grid":true}}"#,
        )
        .expect("legacy stage.json without new compose fields must deserialize");
        assert!(legacy.validate().is_ok());
        assert_eq!(legacy.compose.perspective_yaw_deg, 16.0);
        assert_eq!(legacy.compose.perspective_pitch_deg, -19.5);
        assert_eq!(legacy.compose.perspective_rows, 3.2);
        assert_eq!(legacy.compose.overview_zoom, 0.55);
        assert_eq!(legacy.compose.fit_all_min_zoom, 0.18);

        // Valid patch updates all 5 fields cleanly (plus wm.navigation_mode).
        let patch = StageConfigPatch::from_json_value(serde_json::json!({
            "wm": {
                "navigation_mode": "row_slide"
            },
            "compose": {
                "perspective_yaw_deg": 22.0,
                "perspective_pitch_deg": -24.0,
                "perspective_rows": 3.8,
                "overview_zoom": 0.48,
                "fit_all_min_zoom": 0.14
            }
        }))
        .expect("valid compose framing patch");
        let merged = patch.apply_to(&base).expect("apply valid compose framing");
        assert_eq!(base.wm.navigation_mode, glyph_wm::NavigationMode::CameraPan);
        assert_eq!(
            legacy.wm.navigation_mode,
            glyph_wm::NavigationMode::CameraPan
        );
        assert_eq!(
            merged.wm.navigation_mode,
            glyph_wm::NavigationMode::RowSlide
        );
        assert_eq!(merged.compose.perspective_yaw_deg, 22.0);
        assert_eq!(merged.compose.perspective_pitch_deg, -24.0);
        assert_eq!(merged.compose.perspective_rows, 3.8);
        assert_eq!(merged.compose.overview_zoom, 0.48);
        assert_eq!(merged.compose.fit_all_min_zoom, 0.14);

        // Out-of-range values must fail validation.
        for bad in [
            r#"{"compose":{"perspective_yaw_deg":90.0}}"#,
            r#"{"compose":{"perspective_pitch_deg":-85.0}}"#,
            r#"{"compose":{"perspective_rows":0.5}}"#,
            r#"{"compose":{"perspective_rows":12.0}}"#,
            r#"{"compose":{"overview_zoom":0.05}}"#,
            r#"{"compose":{"overview_zoom":1.5}}"#,
            r#"{"compose":{"fit_all_min_zoom":0.02}}"#,
            r#"{"compose":{"fit_all_min_zoom":0.95}}"#,
        ] {
            let p = StageConfigPatch::from_json_str(bad).expect("parse bad patch");
            assert!(
                p.apply_to(&base).is_err(),
                "expected validation failure for {bad}"
            );
        }
    }

    #[test]
    fn all_theme_presets_validate_and_apply_scopes_isolate_fields() {
        assert_eq!(THEME_PRESET_NAMES.len(), 12);
        let base = StageLiveConfig::default();

        // Legacy JSON without theme_apply_scope defaults to All.
        let legacy: StageLiveConfig = serde_json::from_str(r#"{"theme_preset":"dark"}"#)
            .expect("legacy json without theme_apply_scope");
        assert_eq!(legacy.theme_apply_scope, ThemeApplyScope::All);

        for name in THEME_PRESET_NAMES {
            let bundle = resolve_theme_bundle(name).expect("bundle resolves");
            assert_eq!(bundle.name, name);
            let (canon, tokens) = resolve_theme_preset(name).expect("preset resolves");
            assert_eq!(canon, name);
            assert_eq!(tokens, bundle.theme);

            for scope in [
                ThemeApplyScope::All,
                ThemeApplyScope::UiChrome,
                ThemeApplyScope::BordersAccent,
                ThemeApplyScope::TerminalColors,
            ] {
                let mut cfg = base.clone();
                bundle.apply_to(&mut cfg, scope);
                cfg.validate()
                    .unwrap_or_else(|e| panic!("{name} / {scope:?} failed validate: {e}"));
            }
        }

        let nord = resolve_theme_bundle("nord").unwrap();

        // UiChrome mutates only bg_*, clear_color, floor_grid_color.
        let mut ui = base.clone();
        nord.apply_to(&mut ui, ThemeApplyScope::UiChrome);
        assert_eq!(ui.theme.bg_bar, nord.theme.bg_bar);
        assert_eq!(ui.theme.bg_panel, nord.theme.bg_panel);
        assert_eq!(ui.theme.bg_raised, nord.theme.bg_raised);
        assert_eq!(ui.theme.bg_selected, nord.theme.bg_selected);
        assert_eq!(ui.theme.bg_scrim, nord.theme.bg_scrim);
        assert_eq!(ui.compose.clear_color, nord.clear_color);
        assert_eq!(ui.compose.floor_grid_color, nord.floor_grid_color);
        assert_eq!(ui.theme.border_subtle, base.theme.border_subtle);
        assert_eq!(ui.theme.border_focused, base.theme.border_focused);
        assert_eq!(ui.theme.border_urgent, base.theme.border_urgent);
        assert_eq!(ui.theme.text_primary, base.theme.text_primary);
        assert_eq!(ui.theme.text_muted, base.theme.text_muted);
        assert_eq!(ui.theme.accent, base.theme.accent);
        assert_eq!(ui.terminal, base.terminal);

        // BordersAccent mutates only border_*, text_*, accent.
        let mut ba = base.clone();
        nord.apply_to(&mut ba, ThemeApplyScope::BordersAccent);
        assert_eq!(ba.theme.border_subtle, nord.theme.border_subtle);
        assert_eq!(ba.theme.border_focused, nord.theme.border_focused);
        assert_eq!(ba.theme.border_urgent, nord.theme.border_urgent);
        assert_eq!(ba.theme.text_primary, nord.theme.text_primary);
        assert_eq!(ba.theme.text_muted, nord.theme.text_muted);
        assert_eq!(ba.theme.accent, nord.theme.accent);
        assert_eq!(ba.theme.bg_bar, base.theme.bg_bar);
        assert_eq!(ba.theme.bg_panel, base.theme.bg_panel);
        assert_eq!(ba.theme.bg_raised, base.theme.bg_raised);
        assert_eq!(ba.theme.bg_selected, base.theme.bg_selected);
        assert_eq!(ba.theme.bg_scrim, base.theme.bg_scrim);
        assert_eq!(ba.compose.clear_color, base.compose.clear_color);
        assert_eq!(ba.compose.floor_grid_color, base.compose.floor_grid_color);
        assert_eq!(ba.terminal, base.terminal);

        // TerminalColors mutates only terminal.override_colors and terminal color fields.
        let mut term = base.clone();
        nord.apply_to(&mut term, ThemeApplyScope::TerminalColors);
        assert!(term.terminal.override_colors);
        assert_eq!(term.terminal.bg_color, nord.terminal_bg);
        assert_eq!(term.terminal.fg_color, nord.terminal_fg);
        assert_eq!(term.terminal.cursor_color, nord.terminal_cursor);
        assert_eq!(term.terminal.selection_bg, nord.terminal_selection_bg);
        assert_eq!(term.terminal.selection_fg, nord.terminal_selection_fg);
        assert_eq!(term.theme, base.theme);
        assert_eq!(term.compose, base.compose);

        // All updates all three groups and theme_preset.
        let mut all = base.clone();
        nord.apply_to(&mut all, ThemeApplyScope::All);
        assert_eq!(all.theme_preset.as_deref(), Some("nord"));
        assert_eq!(all.theme, nord.theme);
        assert_eq!(all.compose.clear_color, nord.clear_color);
        assert_eq!(all.compose.floor_grid_color, nord.floor_grid_color);
        assert!(all.terminal.override_colors);
        assert_eq!(all.terminal.bg_color, nord.terminal_bg);
        assert_eq!(all.terminal.fg_color, nord.terminal_fg);
        assert_eq!(all.terminal.cursor_color, nord.terminal_cursor);
        assert_eq!(all.terminal.selection_bg, nord.terminal_selection_bg);
        assert_eq!(all.terminal.selection_fg, nord.terminal_selection_fg);
    }

    #[test]
    fn patch_theme_preset_applies_full_bundle_and_respects_overrides() {
        let base = StageLiveConfig::default();
        let val = serde_json::json!({
            "theme_preset": "nord",
            "terminal": { "bg_color": [0.1, 0.2, 0.3, 1.0] }
        });
        let patch = StageConfigPatch::from_json_value(val).expect("parse");
        let next = patch.apply_to(&base).expect("apply");
        let nord = resolve_theme_bundle("nord").expect("nord");
        assert_eq!(next.theme_preset.as_deref(), Some("nord"));
        assert_eq!(next.theme, nord.theme);
        assert_eq!(next.compose.clear_color, nord.clear_color);
        assert_eq!(next.compose.floor_grid_color, nord.floor_grid_color);
        assert!(next.terminal.override_colors);
        assert_eq!(next.terminal.bg_color, [0.1, 0.2, 0.3, 1.0]);
        assert_eq!(next.terminal.fg_color, nord.terminal_fg);
        assert_eq!(next.terminal.cursor_color, nord.terminal_cursor);
    }

    #[test]
    fn pane_display_polish_fields_validate_roundtrip_and_respect_theme_scopes() {
        let base = StageLiveConfig::default();
        assert!((base.theme.focus_border_width - 1.5).abs() < 1e-4);
        assert!((base.theme.focus_glow_width - 2.75).abs() < 1e-4);
        assert!((base.theme.focus_glow_alpha - 0.22).abs() < 1e-4);
        assert_eq!(base.compose.unfocused_dim, 0.0);
        assert!(base.compose.floating_shadow);

        // Legacy stage.json omitting all 5 fields deserializes cleanly to defaults.
        let legacy: StageLiveConfig =
            serde_json::from_str(r#"{"compose":{"floor_grid":true}}"#).expect("legacy");
        assert!(legacy.validate().is_ok());
        assert!((legacy.theme.focus_border_width - 1.5).abs() < 1e-4);
        assert!((legacy.theme.focus_glow_width - 2.75).abs() < 1e-4);
        assert!((legacy.theme.focus_glow_alpha - 0.22).abs() < 1e-4);
        assert_eq!(legacy.compose.unfocused_dim, 0.0);
        assert!(legacy.compose.floating_shadow);

        // Valid boundary values pass validation and patch cleanly.
        let patch = StageConfigPatch::from_json_value(serde_json::json!({
            "theme": {
                "focus_border_width": 8.0,
                "focus_glow_width": 12.0,
                "focus_glow_alpha": 1.0
            },
            "compose": {
                "unfocused_dim": 0.5,
                "floating_shadow": false
            }
        }))
        .expect("parse boundary patch");
        let max_cfg = patch.apply_to(&base).expect("boundary values valid");
        assert_eq!(max_cfg.theme.focus_border_width, 8.0);
        assert_eq!(max_cfg.theme.focus_glow_width, 12.0);
        assert_eq!(max_cfg.theme.focus_glow_alpha, 1.0);
        assert_eq!(max_cfg.compose.unfocused_dim, 0.5);
        assert!(!max_cfg.compose.floating_shadow);

        let zero_patch = StageConfigPatch::from_json_value(serde_json::json!({
            "theme": {
                "focus_border_width": 0.0,
                "focus_glow_width": 0.0,
                "focus_glow_alpha": 0.0
            },
            "compose": {
                "unfocused_dim": 0.0,
                "floating_shadow": true
            }
        }))
        .expect("parse zero patch");
        let zero_cfg = zero_patch.apply_to(&max_cfg).expect("zero values valid");
        assert_eq!(zero_cfg.theme.focus_border_width, 0.0);
        assert_eq!(zero_cfg.theme.focus_glow_width, 0.0);
        assert_eq!(zero_cfg.theme.focus_glow_alpha, 0.0);
        assert_eq!(zero_cfg.compose.unfocused_dim, 0.0);
        assert!(zero_cfg.compose.floating_shadow);

        // Out-of-range values fail validation.
        for bad in [
            r#"{"theme":{"focus_border_width":-0.1}}"#,
            r#"{"theme":{"focus_border_width":65.0}}"#,
            r#"{"theme":{"focus_glow_width":-1.0}}"#,
            r#"{"theme":{"focus_glow_width":129.0}}"#,
            r#"{"theme":{"focus_glow_alpha":-0.05}}"#,
            r#"{"theme":{"focus_glow_alpha":1.1}}"#,
            r#"{"compose":{"unfocused_dim":-0.1}}"#,
            r#"{"compose":{"unfocused_dim":1.05}}"#,
            r#"{"compose":{"unfocused_blur":-0.5}}"#,
            r#"{"compose":{"unfocused_blur":65.0}}"#,
            r#"{"compose":{"unfocused_desaturate":-0.1}}"#,
            r#"{"compose":{"unfocused_desaturate":1.1}}"#,
            r#"{"compose":{"cursor_trail_duration":0.01}}"#,
            r#"{"compose":{"cursor_trail_duration":2.5}}"#,
        ] {
            let p = StageConfigPatch::from_json_str(bad).expect("parse bad patch");
            assert!(
                p.apply_to(&base).is_err(),
                "expected validation failure for {bad}"
            );
        }

        // Non-finite floats also fail validation.
        for mutate in [
            |c: &mut StageLiveConfig| c.theme.focus_border_width = f32::NAN,
            |c: &mut StageLiveConfig| c.theme.focus_glow_width = f32::INFINITY,
            |c: &mut StageLiveConfig| c.theme.focus_glow_alpha = f32::NAN,
            |c: &mut StageLiveConfig| c.compose.unfocused_dim = f32::NAN,
        ] {
            let mut c = base.clone();
            mutate(&mut c);
            assert!(c.validate().is_err());
        }

        // StageThemeBundle::apply_to: `All` applies preset focus border/glow tokens while
        // preserving compose.unfocused_dim & compose.floating_shadow; partial scopes preserve
        // custom focus border/glow dimensions.
        let hc = resolve_theme_bundle("high_contrast").expect("high_contrast");
        let mut scoped = max_cfg.clone();
        hc.apply_to(&mut scoped, ThemeApplyScope::BordersAccent);
        assert_eq!(scoped.theme.focus_border_width, 8.0);
        assert_eq!(scoped.theme.focus_glow_width, 12.0);
        assert_eq!(scoped.theme.focus_glow_alpha, 1.0);
        assert_eq!(scoped.compose.unfocused_dim, 0.5);
        assert!(!scoped.compose.floating_shadow);

        let mut all = max_cfg.clone();
        hc.apply_to(&mut all, ThemeApplyScope::All);
        assert_eq!(all.theme.focus_border_width, 2.5);
        assert_eq!(all.theme.focus_glow_width, 3.5);
        assert_eq!(all.theme.focus_glow_alpha, 0.32);
        assert_eq!(all.compose.unfocused_dim, 0.5);
        assert!(!all.compose.floating_shadow);
        assert!(all.validate().is_ok());
    }

    #[test]
    fn shared_desktop_theme_resolver_matches_stage_live_config_across_presets_and_overrides() {
        for name in THEME_PRESET_NAMES {
            let doc = serde_json::json!({
                "theme_preset": name,
                "theme": {
                    "accent": "#22cc88",
                    "spacing": 11.0
                },
                "compose": {
                    "clear_color": "#112233",
                    "font_family": "monaspace-argon",
                    "font_weight": 550.0
                }
            });
            let stage_cfg = StageConfigPatch::from_json_value(doc.clone())
                .expect("parse stage patch")
                .apply_to(&StageLiveConfig::default())
                .expect("apply stage patch");
            let shared = resolve_desktop_theme_json(&doc).expect("resolve shared desktop theme");
            assert_eq!(shared.preset_name, name);
            assert_eq!(shared.tokens, stage_cfg.theme);
            assert_eq!(shared.clear_color, stage_cfg.compose.clear_color);
            assert_eq!(
                shared.font_family.as_deref(),
                Some(stage_cfg.compose.font_family.as_str())
            );
            assert_eq!(shared.font_weight, Some(stage_cfg.compose.font_weight));
        }
    }
}
