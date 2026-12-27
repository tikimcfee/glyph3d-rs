//! Native zero-`egui` movable left/right dockable, resizable, collapsible sidebar for Stage.
//!
//! Renders the dock sidebar (workspaces, projection/overview/minimap/settings controls, quick
//! launch shortcuts, notice banner, and scrollable open-surface list) and the collapsed edge
//! pull-tab as pure GPU-ready [`UiDrawList`] primitives.

mod apps;
mod lists;
mod painter;
mod rows;
mod sections;

use serde::{Deserialize, Serialize};

use self::painter::Painter;
use crate::draw::{
    clip_to_bounds, safe_border, safe_radius, text_y_centered, UiDrawList, UiHitBox, UiRect, UiText,
};
use crate::layout::clean_non_neg;
use crate::theme::ThemeTokens;

/// Width in logical pixels of the interactive inner resize edge on the expanded dock sidebar.
pub const DOCK_RESIZE_EDGE_PX: f32 = 6.0;

/// Logical `(width, height)` of the vertically centered edge pull-tab when the dock is collapsed.
pub const DOCK_COLLAPSED_TAB_SIZE: (f32, f32) = (22.0, 56.0);

/// Which horizontal screen edge the Stage dock sidebar attaches to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DockSide {
    #[default]
    Left,
    Right,
}

impl DockSide {
    /// Opposite horizontal edge (`Left <-> Right`).
    #[must_use]
    pub const fn flipped(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
        }
    }

    /// Canonical lowercase name (`"left"` or `"right"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
        }
    }

    /// Parse `"left"` or `"right"` case-insensitively.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "left" => Some(Self::Left),
            "right" => Some(Self::Right),
            _ => None,
        }
    }
}

/// Optional active expand/collapse reveal state for a dock row (`None` = fully visible at rest).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct DockRowReveal {
    /// Visible progress in `0.0..=1.0` (`0.0` = fully collapsed, `1.0` = fully open).
    pub progress: f32,
    /// Non-zero ID grouping contiguous rows that slide together as one clipped drawer block
    /// (e.g. a folding machine or group's children). `0` animates this row as a 1-row block.
    #[serde(default)]
    pub group: u32,
    /// True while the row is a retained exiting ghost collapsing out (suppresses hit boxes).
    #[serde(default)]
    pub exiting: bool,
}

/// One open Stage window/surface displayed in the dock sidebar's open-content list.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DockSurfaceEntry {
    pub window_id: u64,
    pub workspace_id: u64,
    pub workspace_name: String,
    pub on_active_workspace: bool,
    pub title: String,
    /// Compact type badge (`"TERM"`, `"RMT"`, `"REPO"`, `"APP"`, `"RING"`, `"STRM"`).
    pub kind_badge: String,
    pub focused: bool,
    pub urgent: bool,
    pub floating: bool,
    /// True when this window is an inactive tab inside a tabbed column.
    pub inactive_tab: bool,
    /// Optional compact live status pill (e.g. local fleet agent state): `(label, sRGB RGBA)`.
    #[serde(default)]
    pub status_badge: Option<(String, [f32; 4])>,
    /// Remaining permanent-kill arm progress (`1.0` freshly armed -> `0.0` expired/unarmed).
    #[serde(default)]
    pub kill_armed_progress: f32,
    /// Active expand/collapse animation state (`None` = fully visible at rest).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reveal: Option<DockRowReveal>,
}

/// How the dock draws the rows of its lists.
///
/// `Cards` (the default) draws each row as a raised 48 px card with a left kind tile and inline
/// status chip. `TwoLine`, `Adaptive` and `Compact` are the quiet borderless rows (no box around
/// a resting row, a left rail for a state worth seeing or selection, hover-revealed buttons, and
/// no pills). `Classic` is the legacy boxed one-line row with right-side status pills.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DockRowStyle {
    /// Raised 48 px cards with a 26×26 state-tinted kind tile and inline status chip.
    #[default]
    Cards,
    /// Two lines: the title, and under it `state · harness · cwd` in the caption size.
    TwoLine,
    /// Agents get the two-line row, plain terminals the compact one.
    Adaptive,
    /// One line: a state dot in its own column, the title, and at the right the state word
    /// while the row is busy, else its cwd.
    Compact,
    /// Legacy boxed one-line rows with right-side status pills.
    Classic,
}

impl DockRowStyle {
    /// Every style, the default first, in cycle order.
    pub const ALL: [Self; 5] = [
        Self::Cards,
        Self::TwoLine,
        Self::Adaptive,
        Self::Compact,
        Self::Classic,
    ];

    /// Canonical name (`cards`, `two-line`, `adaptive`, `compact`, `classic`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cards => "cards",
            Self::TwoLine => "two-line",
            Self::Adaptive => "adaptive",
            Self::Compact => "compact",
            Self::Classic => "classic",
        }
    }

    /// Next style in the 1-click collapse/density cycle
    /// (`Cards -> TwoLine -> Adaptive -> Compact -> Classic -> Cards`).
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Cards => Self::TwoLine,
            Self::TwoLine => Self::Adaptive,
            Self::Adaptive => Self::Compact,
            Self::Compact => Self::Classic,
            Self::Classic => Self::Cards,
        }
    }

    /// Compact display label shown on the `GROUPS` header toggle pill and in Settings.
    #[must_use]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Cards => "Cards",
            Self::TwoLine => "2-line",
            Self::Adaptive => "Adapt",
            Self::Compact => "Compact",
            Self::Classic => "Classic",
        }
    }

    /// Parse a style's name, case-insensitively (`two_line` and `twoline` are `two-line`).
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "cards" => Some(Self::Cards),
            "classic" => Some(Self::Classic),
            "compact" => Some(Self::Compact),
            "two-line" | "twoline" => Some(Self::TwoLine),
            "adaptive" => Some(Self::Adaptive),
            _ => None,
        }
    }
}

/// What a fleet agent is doing, as a dock row words and colours it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DockAgentState {
    #[default]
    Idle,
    Running,
    Waiting,
    Error,
    Ended,
    /// A status the host does not know.
    Unknown,
}

impl DockAgentState {
    /// The state as a row's meta line says it.
    #[must_use]
    pub const fn word(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Error => "error",
            Self::Ended => "ended",
            Self::Unknown => "unknown",
        }
    }

    /// Running, waiting or in error: a state worth seeing from across the room.
    #[must_use]
    pub const fn is_busy(self) -> bool {
        matches!(self, Self::Running | Self::Waiting | Self::Error)
    }

    /// The state's colour: green while running, amber while waiting, the theme's urgent
    /// colour in error, its muted text otherwise.
    #[must_use]
    pub fn color(self, theme: &ThemeTokens) -> crate::theme::Color {
        match self {
            Self::Running => crate::theme::Color([0.22, 0.82, 0.56, 1.0]),
            Self::Waiting => crate::theme::Color([0.95, 0.68, 0.18, 1.0]),
            Self::Error => theme.border_urgent.with_alpha(1.0),
            Self::Idle | Self::Ended | Self::Unknown => theme.text_muted,
        }
    }
}

/// The fleet agent a terminal's row belongs to.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DockAgent {
    pub name: String,
    #[serde(default)]
    pub state: DockAgentState,
    /// The harness it runs in (`claude`, `codex`...), empty when the fleet does not say.
    #[serde(default)]
    pub harness: String,
}

/// One row of the dock sidebar's `GROUPS` list: a group's header or one of its terminals.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DockHiddenTerminalEntry {
    /// Stable `g3d-termd` session identifier (used in `dock:attach:<id>` and `dock:kill_hidden:<id>`).
    pub termd_id: String,
    /// Display title (live terminal title or `termd_id` fallback).
    pub title: String,
    /// Optional compact subtitle (e.g. shortened working directory).
    #[serde(default)]
    pub subtitle: String,
    /// Optional compact live status pill (e.g. local fleet agent state): `(label, sRGB RGBA)`.
    #[serde(default)]
    pub status_badge: Option<(String, [f32; 4])>,
    /// Remaining permanent-kill arm progress (`1.0` freshly armed -> `0.0` expired/unarmed).
    #[serde(default)]
    pub kill_armed_progress: f32,
    /// The terminal has a window. A group's header: the group is running.
    #[serde(default)]
    pub open: bool,
    /// Its window opened without focus and has not been focused since (an accent `new` pill).
    #[serde(default)]
    pub new: bool,
    /// `Some(folded)`: this row is a group's header (`termd_id` is the group, `subtitle` its
    /// count or why it is down), not a terminal.
    #[serde(default)]
    pub group: Option<bool>,
    /// `Some(folded)`: this row is a **Machine section header** (`termd_id` is the host name,
    /// `title` its display name, `open` means online, `is_local` marks the local host, `subtitle`
    /// holds an optional `"local"` / `"offline"` tag).
    #[serde(default)]
    pub machine: Option<bool>,
    /// True for the local machine header row (`machine: Some(_)`).
    #[serde(default)]
    pub is_local: bool,
    /// On a group header row (`group: Some(_)`), count of hidden (unmounted) terminals tucked away
    /// in this group when `show_hidden_terminals` is false.
    #[serde(default)]
    pub hidden_count: usize,
    /// Gentle horizontal indent for group headers and child terminals nested under a Machine header.
    #[serde(default)]
    pub indented: bool,
    /// The fleet agent this terminal belongs to, when it is one's.
    #[serde(default)]
    pub agent: Option<DockAgent>,
    /// The terminal's window on this output, as `OTHER WINDOWS` would list it: the row shows
    /// its focus, urgency and workspace, and its `×` hides the window (`dock:close:<id>`)
    /// instead of killing the terminal.
    #[serde(default)]
    pub window: Option<DockSurfaceEntry>,
    /// Active expand/collapse animation state (`None` = fully visible at rest).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reveal: Option<DockRowReveal>,
}

/// Which sidebar tab is active in the expanded Stage dock.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DockTab {
    #[default]
    Workspace,
    Apps,
}

impl DockTab {
    /// Canonical lowercase name (`"workspace"` or `"apps"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::Apps => "apps",
        }
    }

    /// Parse `"workspace"` or `"apps"` case-insensitively.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "workspace" => Some(Self::Workspace),
            "apps" => Some(Self::Apps),
            _ => None,
        }
    }
}

/// One resident live program shown in the dock sidebar's `Apps` tab.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DockLiveAppEntry {
    pub name: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub faulted: bool,
    #[serde(default)]
    pub kept: bool,
    #[serde(default)]
    pub kept_current: bool,
    #[serde(default)]
    pub hooks: Vec<String>,
    #[serde(default)]
    pub muted_hooks: Vec<String>,
    #[serde(default)]
    pub world_owner: bool,
    #[serde(default)]
    pub arrange_owner: bool,
    #[serde(default)]
    pub fuel: u64,
    #[serde(default)]
    pub alloc_bytes: u64,
    #[serde(default)]
    pub last_error: Option<String>,
}

/// Aggregate runtime summary shown in the dock sidebar's `Apps` tab header.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DockLiveSummary {
    #[serde(default)]
    pub live_runtime: bool,
    #[serde(default)]
    pub running_count: usize,
    #[serde(default)]
    pub total_count: usize,
    #[serde(default)]
    pub world_owner: Option<String>,
    #[serde(default)]
    pub arrange_owner: Option<String>,
    #[serde(default)]
    pub boot_errors: Vec<(String, String)>,
}

/// Pixel `(content_height, viewport_height)` scroll bounds for one scrollable list in the dock.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DockViewportBounds {
    pub content_height: f32,
    pub viewport_height: f32,
}

impl DockViewportBounds {
    /// Maximum legal vertical scroll offset `(content_height - viewport_height).max(0.0)`.
    #[must_use]
    pub fn max_scroll_px(self) -> f32 {
        (self.content_height - self.viewport_height).max(0.0)
    }
}

/// Pixel scroll bounds reported by [`build_dock_sidebar_with_bounds`] for all three dock lists.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DockListScrollBounds {
    pub open_surfaces: DockViewportBounds,
    pub hidden_terminals: DockViewportBounds,
    pub live_apps: DockViewportBounds,
}

/// Data model for the expanded Stage dock sidebar surface.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DockSidebarModel {
    pub side: DockSide,
    pub output_name: String,
    /// Workspaces on this output: `(workspace_id, name, active, urgent)`.
    pub workspaces: Vec<(u64, String, bool, bool)>,
    pub focused_title: String,
    pub projection_label: String,
    pub overview: bool,
    /// True when the active overview uses Fit-All / Fit-Most framing (`Mod+G`).
    #[serde(default)]
    pub fit_all_overview: bool,
    pub minimap_visible: bool,
    pub settings_open: bool,
    pub window_count: usize,
    /// Optional compact status notice pill (shader/plugin/config error or active probe).
    #[serde(default)]
    pub notice: Option<(String, [f32; 4])>,
    /// Open windows/surfaces across workspaces on this output.
    pub surfaces: Vec<DockSurfaceEntry>,
    /// Vertical pixel scroll offset in `surfaces` (`0.0..=max_scroll_px`).
    #[serde(default)]
    pub surface_scroll_px: f32,
    /// Live detached `g3d-termd` terminals in this namespace not currently open on Stage.
    #[serde(default)]
    pub hidden_terminals: Vec<DockHiddenTerminalEntry>,
    /// Vertical pixel scroll offset in `hidden_terminals` (`0.0..=max_scroll_px`).
    #[serde(default)]
    pub hidden_scroll_px: f32,
    /// True while dragging the dock header to move Left <-> Right.
    #[serde(default)]
    pub moving: bool,
    /// True while dragging the inner resize edge.
    #[serde(default)]
    pub resizing: bool,
    /// Which sidebar tab is active (`Workspace` by default, or `Apps`).
    #[serde(default)]
    pub active_tab: DockTab,
    /// Aggregate live resident-program summary (runtime availability, counts, owners, boot errors).
    #[serde(default)]
    pub live_summary: DockLiveSummary,
    /// Loaded resident live programs displayed when `active_tab == DockTab::Apps`.
    #[serde(default)]
    pub live_apps: Vec<DockLiveAppEntry>,
    /// Vertical pixel scroll offset in `live_apps` (`0.0..=max_scroll_px`).
    #[serde(default)]
    pub live_app_scroll_px: f32,
    /// True when fleet agent spawning is available (`+ New` opens Spawn Modal instead of `+ Term`).
    #[serde(default)]
    pub fleet_enabled: bool,
    /// Whether hidden (unmounted/background) terminal rows are currently revealed in `GROUPS`.
    #[serde(default)]
    pub show_hidden_terminals: bool,
    /// Total count of hidden terminals across all groups (shown on the `Hidden N` toggle pill).
    #[serde(default)]
    pub hidden_terminal_count: usize,
    /// Active `GROUPS` sort pill label (`"Host"`, `"Active"`, or `"Name"`; defaults to `"Host"`).
    #[serde(default)]
    pub group_sort_label: String,
    /// How the lists' rows are drawn ([`DockRowStyle::Cards`] unless set).
    #[serde(default)]
    pub row_style: DockRowStyle,
    /// The hit id under the pointer (`dock:attach:agents/4`, `dock:close:21`...), when it is
    /// over the dock. The quiet row styles draw the row it belongs to as hovered.
    #[serde(default)]
    pub hovered: Option<String>,
    /// Horizontal space (logical px from the left edge of the dock) reserved in the header for
    /// native macOS window traffic lights when `side == DockSide::Left` (`0.0` elsewhere).
    #[serde(default)]
    pub traffic_light_inset: f32,
}

/// Build the expanded movable left/right Stage dock sidebar surface.
///
/// Emits deterministic, non-overlapping SDF rects, Slug text runs, GPU-clipped list regions, and
/// interactive hit boxes:
/// - Header drag handle (`dock:drag_move`), side-flip (`dock:flip_side`), collapse (`dock:toggle_collapse`)
/// - Workspace pills (`ws:<id>`)
/// - Utility row (`dock:spawn_agent` when `fleet_enabled` else `dock:spawn_terminal`,
///   `dock:toggle_palette`, `dock:toggle_settings`)
/// - Scrollable `OTHER WINDOWS` (auto-hidden when empty) and `GROUPS` lists (`dock:surface_list`,
///   `dock:win:<id>`, `dock:close:<id>`, `dock:cycle_row_style`, `dock:cycle_group_sort`,
///   `dock:toggle_hidden_terminals`, `dock:machine:<host>`, `dock:spawn_host:<host>`,
///   `dock:group:<group>`, `dock:spawn_group:<group>`, `dock:stop_group:<group>`)
/// - Full-height inner resize edge (`dock:resize_edge`)
#[must_use]
pub fn build_dock_sidebar(
    model: &DockSidebarModel,
    size: (f32, f32),
    theme: &ThemeTokens,
) -> UiDrawList {
    build_dock_sidebar_with_bounds(model, size, theme).0
}

/// Build the expanded Stage dock sidebar and return exact pixel `(content_height, viewport_height)`
/// bounds for each scrollable list (`OTHER WINDOWS`, `GROUPS`, `RESIDENT APPS`) so callers can
/// sync [`ScrollState`](crate::scroll::ScrollState) cleanly.
#[must_use]
pub fn build_dock_sidebar_with_bounds(
    model: &DockSidebarModel,
    size: (f32, f32),
    theme: &ThemeTokens,
) -> (UiDrawList, DockListScrollBounds) {
    let mut dock = Painter::new(model, size, theme);
    if dock.background().is_none() {
        return (dock.canvas.finish(), DockListScrollBounds::default());
    }
    dock.header();
    dock.tab_bar();
    dock.notice();
    let bounds = match model.active_tab {
        DockTab::Workspace => {
            dock.workspaces();
            dock.controls();
            dock.lists()
        }
        DockTab::Apps => dock.apps_view(),
    };
    dock.footer();
    dock.resize_edge();
    (dock.canvas.finish(), bounds)
}

/// Build the compact vertically centered edge pull-tab shown when the dock sidebar is collapsed.
#[must_use]
pub fn build_dock_collapsed_tab(
    side: DockSide,
    has_notice: bool,
    size: (f32, f32),
    theme: &ThemeTokens,
) -> UiDrawList {
    let w = clean_non_neg(size.0);
    let h = clean_non_neg(size.1);
    let bounds = (w, h);
    let mut dl = UiDrawList::new(w, h);
    let Some(rect) = clip_to_bounds([0.0, 0.0, w, h], bounds) else {
        return dl;
    };

    // Round only the inner corners so the outer edge sits flush against the screen border.
    // Corner mask: 1=BL, 2=BR, 4=TR, 8=TL.
    let corners = match side {
        DockSide::Left => 2 | 4,
        DockSide::Right => 1 | 8,
    };
    let border = if has_notice {
        theme.border_urgent.0
    } else {
        theme.border_subtle.with_alpha(0.65).0
    };
    dl.rects.push(UiRect {
        rect,
        fill: theme.bg_bar.0,
        border,
        border_width: safe_border(1.0, rect),
        radius: safe_radius(theme.radius_md, rect),
        corners,
        z: 0.0,
    });

    let font_px = clean_non_neg(theme.font_px).clamp(9.0, 20.0);
    let glyph = match side {
        DockSide::Left => ">",
        DockSide::Right => "<",
    };
    if rect[2] > 6.0 && rect[3] > font_px {
        let est_w = theme.text_width(glyph, font_px);
        let tx = rect[0] + ((rect[2] - est_w).max(0.0) * 0.5);
        dl.texts.push(UiText {
            pos: [tx, text_y_centered(rect, font_px)],
            text: glyph.to_owned(),
            color: if has_notice {
                theme.border_urgent.0
            } else {
                theme.accent.0
            },
            font_px,
            max_width: Some(rect[2]),
            z: 0.2,
        });
    }

    dl.hit_boxes.push(UiHitBox {
        id: "dock:toggle_collapse".to_owned(),
        rect,
    });

    dl
}

#[cfg(test)]
mod tests;
