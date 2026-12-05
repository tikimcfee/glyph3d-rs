//! Sidebar input, persistent view state, dock geometry, and palette constants.

use std::collections::HashMap;

use wall_core::dock::{DockLayout, DockSide, PanelSize, DOCK_WIDTHS};
use wall_core::input::Platform;
use wall_core::sidebar::{build_sidebar, SidebarInput as CoreSidebarInput, SidebarModel};

use super::super::resize::ResizeState;
use super::super::HeadDragState;
use super::logic::DEFAULT_CLOSE_HOLD_MS;

pub(super) const FG_TEXT: egui::Color32 = egui::Color32::from_rgb(0xd4, 0xd9, 0xe2);
pub(super) const FG_HEAD: egui::Color32 = egui::Color32::from_rgb(0xae, 0xb7, 0xc6);
pub(super) const FG_FOCUS: egui::Color32 = egui::Color32::from_rgb(0x8e, 0xf0, 0xb8);
pub(super) const FG_FLEET: egui::Color32 = egui::Color32::from_rgb(0x6e, 0xc6, 0xff);
pub(super) const FG_MODEL: egui::Color32 = egui::Color32::from_rgb(0x9a, 0xa5, 0xb8);
pub(super) const FG_DIM: egui::Color32 = egui::Color32::from_rgb(0x6b, 0x73, 0x83);
pub(super) const FG_FAINT: egui::Color32 = egui::Color32::from_rgb(0x5d, 0x65, 0x74);
pub(super) const BG_ROW_DIV: egui::Color32 = egui::Color32::from_rgb(0x14, 0x18, 0x22);
/// The panel's fill: opaque `#0c0e14` (`Sidebar.jsx` drew it at 96 %, which
/// on the wall's linear-blended target let a terminal behind a floating
/// sidebar ghost through its rows).
pub(crate) const PANEL_BG: egui::Color32 = egui::Color32::from_rgb(12, 14, 20);
/// The stale notice: the amber of an agent that is waiting on a person.
pub(super) const FG_STALE: egui::Color32 = egui::Color32::from_rgb(0xf2, 0xb4, 0x5a);
pub(super) const BG_HOVER: egui::Color32 = egui::Color32::from_rgb(0x15, 0x1a, 0x24);
pub(super) const BG_FOCUS: egui::Color32 = egui::Color32::from_rgb(0x16, 0x25, 0x1e);

/// Compute the docked [`egui::Rect`] for the sidebar on `viewport` from
/// [`wall_core::dock::DockLayout`] (`None` when `side == DockSide::Float`).
pub fn sidebar_dock_rect(
    viewport: egui::Rect,
    side: DockSide,
    layout: &DockLayout,
) -> Option<egui::Rect> {
    let w = layout.widths.sidebar as f32;
    let offset = layout.sidebar as f32;
    match side {
        DockSide::Left => {
            let left = viewport.left() + offset;
            Some(egui::Rect::from_min_max(
                egui::pos2(left, viewport.top()),
                egui::pos2((left + w).min(viewport.right()), viewport.bottom()),
            ))
        }
        DockSide::Right => {
            let right = viewport.right() - offset;
            Some(egui::Rect::from_min_max(
                egui::pos2((right - w).max(viewport.left()), viewport.top()),
                egui::pos2(right, viewport.bottom()),
            ))
        }
        DockSide::Float => None,
    }
}

pub(super) fn fallback_dock_rect(viewport: egui::Rect, side: DockSide) -> egui::Rect {
    let w = (DOCK_WIDTHS.sidebar as f32).min(viewport.width());
    match side {
        DockSide::Left => egui::Rect::from_min_max(
            viewport.min,
            egui::pos2(viewport.left() + w, viewport.bottom()),
        ),
        DockSide::Right => egui::Rect::from_min_max(
            egui::pos2(viewport.right() - w, viewport.top()),
            viewport.max,
        ),
        DockSide::Float => viewport,
    }
}

/// Plain-data input read by [`super::show`].
#[derive(Clone, Debug)]
pub struct SidebarInput {
    /// The list's rows and mode, from [`wall_core::sidebar::build_sidebar`].
    pub model: SidebarModel,
    /// Docked rectangle from [`sidebar_dock_rect`] when `side` is `Left` or `Right`.
    /// When `None` while docked, falls back to the outer `Left`/`Right` viewport edge.
    pub dock_rect: Option<egui::Rect>,
    /// Platform used to format chord hints in button tooltips (`⌘B` vs `Ctrl+Alt+B`).
    pub platform: Platform,
    /// Hold duration in milliseconds for the terminal `×` hold-to-close ring (`closeHoldMs`).
    pub close_hold_ms: u64,
}

impl SidebarInput {
    /// Wrap an already-built [`SidebarModel`] with default Mac tooltips and 450 ms close hold.
    pub fn new(model: SidebarModel) -> Self {
        Self {
            model,
            dock_rect: None,
            platform: Platform::Mac,
            close_hold_ms: DEFAULT_CLOSE_HOLD_MS,
        }
    }

    /// Build directly from [`wall_core::sidebar::SidebarInput`].
    pub fn from_core(raw: &CoreSidebarInput) -> Self {
        Self::new(build_sidebar(raw))
    }
}

impl Default for SidebarInput {
    fn default() -> Self {
        Self::from_core(&CoreSidebarInput::default())
    }
}

/// Persistent view state for the sidebar held across frames by the caller.
#[derive(Clone, Debug)]
pub struct SidebarState {
    /// Whether the sidebar panel is open.
    pub open: bool,
    /// Placement mode (`Left`, `Right`, or `Float`).
    pub side: DockSide,
    /// Top-left position in viewport points when `side == DockSide::Float`.
    pub float_pos: egui::Pos2,
    /// The sizes set on the panel (the store's): its floating width and
    /// height are read here; its docked width arrives in `dock_rect`.
    pub size: PanelSize,
    /// The edge grips, and a resize drag in progress.
    pub resize: ResizeState,
    /// Always `false`: sidebar controls never steal keyboard focus from terminals.
    pub wants_keyboard: bool,
    /// Tracks `(last_input_collapsed, effective_collapsed)` per group id so
    /// folding works immediately on click AND stays synchronized when the
    /// caller updates `SidebarModel` via `wall.sidebar.collapse`.
    fold_state: HashMap<String, (bool, bool)>,
    /// Active floating header drag state.
    pub(super) head_drag: HeadDragState,
    /// Active hold-to-close press `(terminal_id, start_time_secs)`.
    pub(super) hold_close: Option<(String, f64)>,
    /// Latched when a hold-to-close completes so keeping primary down past
    /// completion does not restart a second hold until pointer release.
    pub(super) hold_close_latched: bool,
    /// Last rendered panel bounding box when open.
    pub last_rect: Option<egui::Rect>,
    /// Header drag hit rectangle when open.
    pub header_drag_rect: Option<egui::Rect>,
    /// Header dock button rectangles `[left, float, right, close]`.
    pub dock_btn_rects: [Option<egui::Rect>; 4],
    /// Group fold chevron rectangles keyed by group id.
    pub group_fold_rects: HashMap<String, egui::Rect>,
    /// Terminal row click rectangles keyed by terminal id.
    pub term_row_rects: HashMap<String, egui::Rect>,
    /// Click rectangles of the agents with no terminal on the wall, keyed by target.
    pub agent_row_rects: HashMap<String, egui::Rect>,
    /// Inline manager offer button rectangles (`(target, action)`).
    pub agent_offer_rects: HashMap<(String, &'static str), egui::Rect>,
    /// The header's mode switch halves `[group, host]`.
    pub mode_btn_rects: [Option<egui::Rect>; 2],
    /// Whether the header had room for its title beside the switch.
    pub title_shown: bool,
    /// Every row drawn last frame, top to bottom, as `app.where` prints it:
    /// `g:<group>[<host>=<n>,...]`, `s:none[...]`, `h:<host>[<n>]`,
    /// `t:<terminal>`, `t:<terminal>+<agent>=<status>`, `a:<agent>=<status>`.
    pub rows_drawn: Vec<String>,
    /// The stale notice drawn last frame (`agents: last seen 14:32`), while the fleet
    /// feed is down; `None` when the list is live.
    pub stale_drawn: Option<String>,
    /// How many agents' rows were drawn dimmed last frame for that reason.
    pub stale_rows_dimmed: usize,
}

impl Default for SidebarState {
    fn default() -> Self {
        Self::new(false, DockSide::Right)
    }
}

impl SidebarState {
    /// Construct a sidebar state with explicit `open` and `side` (`float_pos` defaults to `(16, 48)`).
    pub fn new(open: bool, side: DockSide) -> Self {
        Self {
            open,
            side,
            float_pos: egui::pos2(16.0, 48.0),
            size: PanelSize::default(),
            resize: ResizeState::default(),
            wants_keyboard: false,
            fold_state: HashMap::new(),
            head_drag: HeadDragState::default(),
            hold_close: None,
            hold_close_latched: false,
            last_rect: None,
            header_drag_rect: None,
            dock_btn_rects: [None; 4],
            group_fold_rects: HashMap::new(),
            term_row_rects: HashMap::new(),
            agent_row_rects: HashMap::new(),
            agent_offer_rects: HashMap::new(),
            mode_btn_rects: [None; 2],
            title_shown: false,
            rows_drawn: Vec::new(),
            stale_drawn: None,
            stale_rows_dimmed: 0,
        }
    }

    /// Whether the sidebar wants keyboard input (`false`).
    pub const fn wants_keyboard(&self) -> bool {
        self.wants_keyboard
    }

    /// Whether group `gid` is currently folded in the view.
    pub fn is_group_collapsed(&mut self, gid: &str, model_collapsed: bool) -> bool {
        let entry = self
            .fold_state
            .entry(gid.to_string())
            .or_insert((model_collapsed, model_collapsed));
        if entry.0 != model_collapsed {
            *entry = (model_collapsed, model_collapsed);
        }
        entry.1
    }

    pub(super) fn toggle_group_collapsed(&mut self, gid: &str, model_collapsed: bool) {
        let cur = self.is_group_collapsed(gid, model_collapsed);
        self.fold_state
            .insert(gid.to_string(), (model_collapsed, !cur));
    }
}
