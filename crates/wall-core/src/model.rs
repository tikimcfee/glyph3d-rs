//! The wall's terminal, camera, config, and host-effect model,
//! with no window, no GPU, no DOM, and no wire socket.
//!
//! [`WallModel`] owns the wall's durable [`WallStore`], its [`WallCamera`], its
//! born and dialled [`WallConfig`], the live terminals currently mounted on the
//! canvas, arrival order and Z-stacking order, focus and 64-deep focus history,
//! new-terminal placement (remembered spot, active viewport-anchored flow grid,
//! or fresh dock-aware viewport origin), multi-terminal selection state, timed
//! notices, and chrome [`WallSnapshot`] generation. Group layout, splits,
//! fullscreen, hit testing, and lifecycle orchestration live in [`crate::groups::Groups`]
//! and [`crate::wall::Wall`].
//!
//! ### Host seam
//! Rather than invoking asynchronous callbacks or holding references to a
//! daemon client or renderer, mutating methods update [`WallModel`]
//! synchronously, bump a monotonic [`WallModel::generation`] counter (so egui
//! chrome can rebuild [`WallModel::snapshot`] only when state changed), and
//! push typed [`WallEffect`] commands onto an internal outbox drained via
//! [`WallModel::drain_effects`]. Time (`now_ms`, `dt_secs`), viewport size, and
//! cell metrics ([`CellGeometry`]) are passed in as plain values.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::sync::{Arc, Mutex};

use crate::camera::{CameraPose, WallCamera};
use crate::config::{CopyOnSelect, GroupLayout, WallConfig};
use crate::conn::{
    PanelConnState, PanelOwnerInfo, PanelRole, PanelWriterInfo, ResizeRejectReason,
    ResizeTakeConfirm,
};
use crate::dock::dock_layout;
use crate::geom::{Point, Rect};
use crate::keymap::TerminalKey;
use crate::layout::{
    free_flow_slot, union_rect, z_stack_layout, ZStackOptions, BAR_ROOM, DEFAULT_FIT_MARGIN,
};
use crate::menu::MenuTarget;
use crate::mouse::MouseTracking;
use crate::pointer::{CursorIcon, TerminalMouseEvent};
use crate::settings::{KnobInput, KnobValue};
use crate::snap::{snap_step, snap_to, GridSpec};
use crate::store::{
    HelpPanelPatch, HelpPanelState, SettingsPanelPatch, SettingsPanelState, SidebarPatch,
    SidebarState, StatusWindowPatch, StatusWindowState, Storage, WallStore,
};

/// Screen-space half-width of the border resize grab band in pixels (`EDGE_GRAB_PX`).
pub const EDGE_GRAB_PX: f64 = 7.0;

/// Maximum on-screen row height in pixels when framing a single terminal (`FRAME_MAX_LINE_PX`).
pub const FRAME_MAX_LINE_PX: f64 = 28.0;

/// Target on-screen height of a terminal title bar or group header in pixels (`TitleBar.TITLE_BAR_PX`).
pub const TITLE_BAR_PX: f64 = 22.0;

/// Viewport fill fraction used when fitting all terminals or framing a group.
pub const FIT_ALL_MARGIN: f64 = 0.9;

/// Maximum number of entries retained in focus navigation history.
pub const FOCUS_HISTORY_CAP: usize = 64;

/// Minimum width in character cells of a split pane (`WallGroups.MIN_PANE.cols`).
pub const MIN_PANE_COLS: u32 = 20;

/// Minimum height in character rows of a split pane (`WallGroups.MIN_PANE.rows`).
pub const MIN_PANE_ROWS: u32 = 5;

/// Shared in-memory [`Storage`] implementation for tests and ephemeral walls.
///
/// Cloning a [`MemoryStorage`] shares the same underlying byte map, so opening a
/// second [`WallStore`] over a clone simulates reloading persisted state across
/// process restarts without touching the filesystem.
#[derive(Clone, Debug, Default)]
pub struct MemoryStorage {
    files: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
}

impl MemoryStorage {
    pub fn new() -> MemoryStorage {
        MemoryStorage::default()
    }
}

impl Storage for MemoryStorage {
    fn load(&self, scope: &str) -> io::Result<Option<Vec<u8>>> {
        let guard = self
            .files
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Ok(guard.get(scope).cloned())
    }

    fn save(&self, scope: &str, bytes: &[u8]) -> io::Result<()> {
        let mut guard = self
            .files
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert(scope.to_owned(), bytes.to_vec());
        Ok(())
    }
}

/// World-space cell stride, panel padding, and Z thickness shared by terminals on the wall.
///
/// A terminal's `position` is the top-left corner `(min_x, max_y)` of its body
/// panel (cells + `padding` on every side); cell `(0, 0)` starts at
/// `(position.x + padding.x, position.y - padding.y)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CellGeometry {
    /// World width and height of one character cell (`stride.x`, `stride.y`).
    pub stride: Point,
    /// Panel padding around the cell grid on each side in world units.
    pub padding: Point,
    /// Depth scale passed to [`z_stack_layout`] (`2.0` in JS `TerminalGrid`).
    pub scale_z: f64,
}

impl CellGeometry {
    pub const fn new(stride_x: f64, stride_y: f64) -> CellGeometry {
        CellGeometry {
            stride: Point::new(stride_x, stride_y),
            padding: Point::new(0.0, 0.0),
            scale_z: 2.0,
        }
    }

    pub const fn with_padding(
        stride_x: f64,
        stride_y: f64,
        pad_x: f64,
        pad_y: f64,
    ) -> CellGeometry {
        CellGeometry {
            stride: Point::new(stride_x, stride_y),
            padding: Point::new(pad_x, pad_y),
            scale_z: 2.0,
        }
    }
}

impl Default for CellGeometry {
    fn default() -> CellGeometry {
        CellGeometry::new(0.53, 1.0)
    }
}

/// Maximum cell difference on either axis between a resize ask and `termd`'s `EVENT size`
/// reply that still counts as answering that ask (for daemon clamping / rounding).
pub const ASK_ROUNDING_CELLS: u32 = 2;

/// 3-way classification of an incoming `EVENT size (cols, rows)` from `termd` against the
/// wall's pending resize asks ([`WallModel::take_resize_answer`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ResizeAnswer {
    /// Confirmed the wall's newest ask (canvas resize, explicit take+resize, or fullscreen fit).
    MatchedNewest {
        /// `true` when the matched ask came from fullscreen fit/restore (must never mutate durable size).
        fullscreen: bool,
        /// `true` when the matched ask came from an explicit non-owner `take+resize` request.
        from_take: bool,
    },
    /// Late answer to an older ask while a newer ask is still in flight — ignore completely so it
    /// cannot revert the newer ask.
    StaleAsk,
    /// Unsolicited / foreign PTY size (e.g. another viewer took ownership and resized): update
    /// live `pty_size` only, preserving durable box size with zero group relayout and zero
    /// `wall-history` step.
    Unsolicited,
}

/// Outcome of a direct user resize request ([`WallModel::push_user_resize_with_force`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UserResizeOutcome {
    /// Queued a live `ResizeTerminal` (when `Own`) or `TakeTerminal` (when `Attach`) effect.
    Sent,
    /// Recorded as a deferred resize because the `Own` panel is currently non-`Live`.
    Deferred,
    /// Non-owner panel is actively owned by another device; opened a 2-step confirmation prompt
    /// without emitting any wire effect.
    ConfirmRequired(ResizeTakeConfirm),
    /// Ignored (`Watch` panel, missing terminal, or non-`Live` non-owner).
    Ignored,
}

/// Parameters describing a newly arriving terminal session to mount on the wall.
#[derive(Clone, Debug, PartialEq)]
pub struct TerminalSpec {
    pub id: String,
    pub cols: u32,
    pub rows: u32,
    /// Optional durable canvas box dimensions when distinct from the initial live PTY grid.
    pub durable_size: Option<(u32, u32)>,
    pub shell_title: String,
    pub conn_state: PanelConnState,
    pub role: PanelRole,
    pub owner: Option<PanelOwnerInfo>,
    pub last_writer: Option<PanelWriterInfo>,
}

impl TerminalSpec {
    pub fn new(id: impl Into<String>, cols: u32, rows: u32) -> TerminalSpec {
        TerminalSpec {
            id: id.into(),
            cols,
            rows,
            durable_size: None,
            shell_title: String::new(),
            conn_state: PanelConnState::default(),
            role: PanelRole::Own,
            owner: None,
            last_writer: None,
        }
    }
}

/// Live state of one terminal mounted on the wall.
#[derive(Clone, Debug, PartialEq)]
pub struct TerminalEntry {
    pub id: String,
    /// Live PTY grid width in character cells (`pty_cols`).
    pub cols: u32,
    /// Live PTY grid height in character cells (`pty_rows`).
    pub rows: u32,
    /// Durable canvas box width in character cells (canvas layout & `wall-history` size).
    pub durable_cols: u32,
    /// Durable canvas box height in character cells (canvas layout & `wall-history` size).
    pub durable_rows: u32,
    /// Active visual panel box width in character cells (`durable_cols` on canvas, fullscreen
    /// fitted width while in fullscreen).
    pub box_cols: u32,
    /// Active visual panel box height in character cells (`durable_rows` on canvas, fullscreen
    /// fitted height while in fullscreen).
    pub box_rows: u32,
    /// Top-left corner `(min_x, max_y)` of the terminal's body panel in world units (y up).
    pub position: Point,
    /// Per-terminal scale factor (`1.0` default).
    pub scale: f64,
    /// World Z coordinate assigned by [`z_stack_layout`].
    pub z: f64,
    /// Raw window title set by the running program (`OSC 0` / `OSC 2`).
    pub shell_title: String,
    /// Last non-blank screen line shown in sidebar/palette previews.
    pub preview: String,
    /// Whether this terminal currently holds a non-empty text selection.
    pub has_selection: bool,
    /// Whether the program inside this terminal has enabled DECSET mouse tracking.
    pub mouse_reporting: bool,
    /// Latest terminal modes reported by the emulator/daemon (mouse tracking, alt screen, etc.).
    pub modes: term_cells::Modes,
    /// Split-pane title-bar room override (`None` = `BAR_ROOM`, `Some(0.0)` = hidden bar).
    pub bar_room_override: Option<f64>,
    /// Connection lifecycle state (`Live`, `Reconnecting`, `Lost`, `Ended`).
    pub conn_state: PanelConnState,
    /// Subscription ownership role (`Own`, `Attach`, `Watch`).
    pub role: PanelRole,
    /// Active PTY owner reported by `g3d-termd` 1.9 `EVENT owner` (`None` when vacant/unknown).
    pub owner: Option<PanelOwnerInfo>,
    /// Most recent interactive writer reported by `g3d-termd` 1.9 `EVENT writer`.
    pub last_writer: Option<PanelWriterInfo>,
}

impl TerminalEntry {
    /// Whether this terminal's transport is currently [`PanelConnState::Live`].
    pub const fn is_live(&self) -> bool {
        self.conn_state.is_live()
    }

    /// Whether this wall owns the terminal's PTY size (`PanelRole::Own`).
    pub const fn is_owner(&self) -> bool {
        self.role.is_owner()
    }

    /// Live PTY grid size `(pty_cols, pty_rows)`.
    pub const fn pty_size(&self) -> (u32, u32) {
        (self.cols, self.rows)
    }

    /// Durable canvas box size `(durable_cols, durable_rows)`.
    pub const fn durable_size(&self) -> (u32, u32) {
        (self.durable_cols, self.durable_rows)
    }

    /// Active visual panel box size `(box_cols, box_rows)`.
    pub const fn box_size(&self) -> (u32, u32) {
        (self.box_cols, self.box_rows)
    }

    /// Uniform scale factor fitting the live PTY grid `(cols, rows)` inside the visual panel box
    /// `(box_cols, box_rows)` (`min(box_cols / cols, box_rows / rows)`), or `1.0` when equal.
    pub fn fit_ratio(&self) -> f64 {
        if (self.cols, self.rows) == (self.box_cols, self.box_rows)
            || self.cols == 0
            || self.rows == 0
            || self.box_cols == 0
            || self.box_rows == 0
        {
            return 1.0;
        }
        let rx = f64::from(self.box_cols) / f64::from(self.cols);
        let ry = f64::from(self.box_rows) / f64::from(self.rows);
        rx.min(ry)
    }

    /// Effective per-terminal render scale (`scale * fit_ratio()`) applied to live PTY cells.
    pub fn render_scale(&self) -> f64 {
        self.scale * self.fit_ratio()
    }

    /// Top-left corner of cell `(0, 0)` in world space (inside `geometry.padding`).
    pub fn cell_origin(&self, geometry: CellGeometry) -> Point {
        let s = self.scale;
        Point::new(
            self.position.x + geometry.padding.x * s,
            self.position.y - geometry.padding.y * s,
        )
    }

    /// World-space rectangle of the terminal's body panel (visual box cells + padding).
    pub fn body_rect(&self, geometry: CellGeometry) -> Rect {
        let s = self.scale;
        let width = (f64::from(self.box_cols) * geometry.stride.x + 2.0 * geometry.padding.x) * s;
        let height = (f64::from(self.box_rows) * geometry.stride.y + 2.0 * geometry.padding.y) * s;
        Rect::from_top_left(self.position.x, self.position.y, width, height)
    }

    /// Inverse hit-test mapping world coordinates into clamped fractional/integer cell coordinates
    /// inside the live PTY grid `0..cols, 0..rows` through `1 / render_scale()`.
    pub fn world_to_cell(&self, geometry: CellGeometry, world: Point) -> crate::pointer::CellPoint {
        let origin = self.cell_origin(geometry);
        let scale = self.render_scale().max(1e-9);
        // `cell_at_point` places row 0's vertical centre at local_y = 0, whereas
        // `cell_origin` sits at row 0's top edge (+stride.y * 0.5 above centre).
        let local_x = (world.x - origin.x) / scale;
        let local_y = (world.y - origin.y) / scale + geometry.stride.y * 0.5;
        crate::pointer::cell_at_point(self.cols, self.rows, geometry.stride, local_x, local_y)
    }

    /// Strict inverse hit-test mapping world coordinates into `(row, col)` only when inside the
    /// rendered live PTY cell grid (`None` inside panel padding or letterbox margin).
    pub fn world_to_exact_cell(
        &self,
        geometry: CellGeometry,
        world: Point,
    ) -> Option<(usize, usize)> {
        if self.cols == 0 || self.rows == 0 {
            return None;
        }
        let origin = self.cell_origin(geometry);
        let scale = self.render_scale().max(1e-9);
        let cx = (world.x - origin.x) / (scale * geometry.stride.x.max(1e-9));
        let cy = (origin.y - world.y) / (scale * geometry.stride.y.max(1e-9));
        if cx < 0.0 || cy < 0.0 || cx >= f64::from(self.cols) || cy >= f64::from(self.rows) {
            return None;
        }
        Some((cy.floor() as usize, cx.floor() as usize))
    }

    /// Effective DECSET mouse-tracking mode for this terminal.
    pub fn mouse_tracking(&self) -> MouseTracking {
        let from_modes = MouseTracking::from(self.modes.mouse);
        if from_modes != MouseTracking::None {
            from_modes
        } else if self.mouse_reporting {
            MouseTracking::Normal
        } else {
            MouseTracking::None
        }
    }
}

/// Direction in which a terminal pane is split when spawning a new sibling (`'right' | 'down'`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SplitAxis {
    Right,
    Down,
}

impl SplitAxis {
    pub const fn as_str(self) -> &'static str {
        match self {
            SplitAxis::Right => "right",
            SplitAxis::Down => "down",
        }
    }
}

/// How a newly mounted terminal landed on the wall (`TerminalWall._terminalHost().landed`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LandedAs {
    /// Focused and framed on the canvas (either at a remembered spot or a flow slot).
    Canvas,
    /// Inserted into split group `group_id` beside `at`.
    Split {
        group_id: String,
        at: String,
        axis: SplitAxis,
    },
}

/// Side effect requested of the host environment (window, `termd`, renderer, OS clipboard).
#[derive(Clone, Debug, PartialEq)]
pub enum WallEffect {
    /// Ask `termd` to create a new terminal session (optionally placed at `window_top_left` once it arrives).
    SpawnTerminal {
        window_top_left: Option<Point>,
        argv: Option<Vec<String>>,
        cols: u32,
        rows: u32,
    },
    /// Ask the host to subscribe directly to extra-namespace terminal `id` (e.g. `gx-<name>` via
    /// `Sessions::reattach`), falling back to spawning `fallback_argv` in the primary namespace
    /// when `id` is not hosted in the extra namespace.
    ReattachTerminal {
        id: String,
        fallback_argv: Vec<String>,
        cols: u32,
        rows: u32,
    },
    /// Ask the host to attach a bus-addressed remote terminal `<host>/<ns>/<terminal>` (plain
    /// shell or agent) over the bus service's `mux.sock` (`Role::Attach` + `Flow::Lossy`). When
    /// `unlinked_fallback_argv` is `Some(...)` and the host is unlinked (`no_host`), the host may
    /// spawn that minimal local wrapper.
    AttachTerminal {
        id: String,
        unlinked_fallback_argv: Option<Vec<String>>,
        cols: u32,
        rows: u32,
    },
    /// Ask `termd` to kill terminal `id` (its store state has already been forgotten).
    KillTerminal { id: String },
    /// Ask the host to drop/unsubscribe terminal `id` without sending `kill` (used when
    /// dismissing a remote `[exited]` card or `Lost` panel).
    DismissTerminal { id: String },
    /// Ask the host to trigger an immediate event-driven retry/redial/probe for non-`Live`
    /// terminal `id` (zero timers).
    RetryTerminal { id: String },
    /// Ask `termd` to resize terminal `id` to `cols × rows` cells.
    ///
    /// Emitted for `PanelRole::Own` terminals; passive layout/relayout/fullscreen/undo resizes
    /// always set `take: false`, while direct user resizes set `take: true`. Non-owner (`Attach`)
    /// explicit takes and border drags emit [`WallEffect::TakeTerminal`] instead.
    ResizeTerminal {
        id: String,
        cols: u32,
        rows: u32,
        take: bool,
    },
    /// Ask `termd` / `mux` (protocol 1.9 `take`) to take PTY ownership of terminal `id` and resize
    /// it to `(cols, rows)`.
    ///
    /// - `if_vacant: true` is used for seamless non-owner border drags or non-forced takes when
    ///   no other device is known to own the PTY.
    /// - `if_vacant: false` is used for forced `terminal.take --force`, badge clicks, or confirmed
    ///   2-step `"Owned by <device> · Take & resize?"` prompts.
    TakeTerminal {
        id: String,
        cols: u32,
        rows: u32,
        if_vacant: bool,
        transient: bool,
    },
    /// Ask `termd` / `mux` (protocol 1.9 `release`) to release PTY ownership of terminal `id`
    /// in-place to `attach` without closing or unmounting the panel.
    ReleaseTerminal { id: String },
    /// Report advisory durable panel dimensions `(cols, rows)` to `termd` / `mux` (protocol 1.9
    /// `viewport` op; silently ignored on 1.8 hosts).
    SetViewport { id: String, cols: u32, rows: u32 },
    /// Ask `termd` to deliver a key event to terminal `id`.
    SendKey { id: String, key: TerminalKey },
    /// Ask `termd` to paste `text` into terminal `id`.
    PasteTerminal { id: String, text: String },
    /// Ask `termd` to deliver a DECSET mouse event to terminal `id`.
    SendMouse {
        id: String,
        event: TerminalMouseEvent,
    },
    /// Ask `termd` to scroll terminal `id`'s view by `lines` (positive = up into scrollback
    /// history, negative = down toward live output, matching `terminalScroll.js` and
    /// `terminal.scroll`) at `cell`.
    ScrollTerminal { id: String, lines: i32, cell: Point },
    /// Ask `termd` to return terminal `id`'s scrollback view immediately to live (`View::Live`, offset 0).
    ScrollTerminalLive { id: String },
    /// Ask `termd` to send a full repaint for terminal `id`.
    RefreshTerminal { id: String },
    /// Copy `text` onto the OS system clipboard (`wall.copy` or `copyOnSelect == "clipboard"`).
    WriteClipboard { text: String },
    /// Ask the host to read the OS system clipboard and call `Wall::deliver_clipboard(target, text)`.
    ReadClipboard { target: String },
    /// Ask the host OS to open a scheme-checked external URL (`http`, `https`, or `mailto`).
    OpenUrl { url: String },
    /// Ask the window to set the pointer's cursor shape.
    SetCursor { cursor: CursorIcon },
    /// A configuration knob changed or reset; renderer/emulator state may sync to it.
    ConfigKnobChanged { key: String, value: KnobValue },
    /// Visible canvas or UI chrome state changed; schedule a frame redraw.
    Redraw,
    /// Start a switch between live and compiled (`wall.mode`, [`crate::run_mode`]): the
    /// host starts the new wall from `tree` (empty for `compiled`), which takes over
    /// from this one once it is up.
    SwitchMode {
        to: crate::run_mode::ModeSwitch,
        tree: String,
    },
}

/// Open right-click context menu state (`TerminalWall.menu`).
#[derive(Clone, Debug, PartialEq)]
pub struct OpenMenu {
    pub target: MenuTarget,
    /// Viewport-local screen coordinates in pixels (y down).
    pub at: Point,
    /// World point under `at` when the menu opened.
    pub world: Point,
}

/// Summary of one terminal inside [`WallSnapshot`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalSnapshot {
    pub id: String,
    pub name: String,
    pub named: bool,
    pub attached: Option<String>,
    pub cols: u32,
    pub rows: u32,
    /// Durable canvas box dimensions (`durable_cols × durable_rows`).
    pub durable_cols: u32,
    pub durable_rows: u32,
    pub preview: String,
    pub hidden: bool,
    pub group: Option<String>,
    pub selected: bool,
    /// Per-panel connection lifecycle state (`Live`, `Reconnecting`, `Lost`, `Ended`).
    pub conn_state: PanelConnState,
    /// Live termd brain generation (`> 0`) when connected and known.
    pub generation: Option<u64>,
    /// Subscription ownership role (`Own`, `Attach`, `Watch`).
    pub role: PanelRole,
    /// Active PTY owner reported by `g3d-termd` 1.9 `EVENT owner`.
    pub owner: Option<PanelOwnerInfo>,
    /// Most recent interactive writer reported by `g3d-termd` 1.9 `EVENT writer`.
    pub last_writer: Option<PanelWriterInfo>,
}

/// Summary of one group inside [`WallSnapshot`] (`members` lists only terminals currently on the wall).
#[derive(Clone, Debug, PartialEq)]
pub struct GroupSnapshot {
    pub id: String,
    pub name: String,
    pub named: bool,
    pub layout: GroupLayout,
    pub columns: u32,
    pub gap: f64,
    pub bars: Option<bool>,
    pub members: Vec<String>,
}

/// Immutable snapshot of the wall's state for egui chrome panels and `wall.list` (`TerminalWall.snapshot`).
#[derive(Clone, Debug, PartialEq)]
pub struct WallSnapshot {
    pub connected: bool,
    pub focused_id: Option<String>,
    pub selection: Vec<String>,
    pub sidebar: SidebarState,
    pub status_window: StatusWindowState,
    pub settings_panel: SettingsPanelState,
    pub help_panel: HelpPanelState,
    pub fullscreen: Option<String>,
    pub config: WallConfig,
    pub dialled: Vec<String>,
    pub menu: Option<OpenMenu>,
    pub notice: Option<String>,
    pub terminals: Vec<TerminalSnapshot>,
    pub groups: Vec<GroupSnapshot>,
}

/// Viewport-anchored flow grid reused across consecutive unpositioned spawns while the camera stays put.
#[derive(Clone, Debug, PartialEq)]
struct FlowAnchor {
    origin: Point,
    camera: Point,
    anchor_id: Option<String>,
    spot: Point,
}

/// Strip a leading `user@host:` prompt prefix from a shell window title (`shortTitle` in `TerminalWall.js`).
pub fn short_title(title: &str) -> &str {
    if let Some((before_colon, after_colon)) = title.split_once(':') {
        if let Some((user, host)) = before_colon.split_once('@') {
            let valid_user =
                !user.is_empty() && !user.chars().any(|ch| ch.is_whitespace() || ch == '@');
            let valid_host = !host.is_empty() && !host.chars().any(char::is_whitespace);
            if valid_user && valid_host {
                return after_colon.trim();
            }
        }
    }
    title.trim()
}

/// Extract the last non-blank line from visible screen lines for `TerminalSnapshot::preview`.
pub fn preview_from_lines<S: AsRef<str>>(lines: &[S]) -> String {
    for line in lines.iter().rev() {
        let trimmed = line.as_ref().trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    String::new()
}

/// Central pure-Rust model of the terminal wall.
pub struct WallModel {
    store: WallStore,
    camera: WallCamera,
    born_config: WallConfig,
    config: WallConfig,
    rejected_dialled: Vec<(String, String)>,
    geometry: CellGeometry,
    connected: bool,
    terminals: BTreeMap<String, TerminalEntry>,
    order: Vec<String>,
    z_order: Vec<String>,
    focused_id: Option<String>,
    focus_history: Vec<String>,
    focus_index: Option<usize>,
    stepping_history: bool,
    hovered_id: Option<String>,
    selection: Vec<String>,
    menu: Option<OpenMenu>,
    selection_clipboard: String,
    notice: Option<String>,
    notice_expires_at_ms: Option<f64>,
    flow: Option<FlowAnchor>,
    pub(crate) agent_views: crate::agent_views::AgentViews,
    generation: u64,
    preview_generation: u64,
    dirty: bool,
    effects: Vec<WallEffect>,
    /// Per terminal, the sizes asked of termd it has not answered yet, oldest
    /// first ([`Self::push_effect`], [`Self::push_fullscreen_resize`], [`Self::take_resize_answer`]).
    resize_asks: HashMap<String, Vec<ResizeAsk>>,
    /// Latest `(cols, rows)` deferred while a terminal was non-`Live` (fullscreen restore,
    /// geometry rescale, undo, or split relayout), reapplied once it returns to `Live`.
    deferred_resizes: HashMap<String, (u32, u32)>,
    /// Latest direct user resize `(cols, rows)` requested on a `PanelRole::Attach` panel (which
    /// sends `TakeTerminal` without mutating local `cols`/`rows` or `resize_asks` until `termd`
    /// confirms `Role::Own` + `EVENT size`). Used to update durable layout history on confirmation.
    pending_take_resizes: HashMap<String, (u32, u32)>,
    /// Pending 2-step `"Owned by <device> · Take & resize?"` confirmation when the user attempts
    /// to resize an actively owned non-owner panel (or when an `if_vacant: true` take is refused).
    pending_resize_confirm: Option<ResizeTakeConfirm>,
    /// Pre-optimistic sizes recorded when [`Self::push_effect`] applies a canvas
    /// [`WallEffect::ResizeTerminal`] before `termd` confirms it, so a refusal (`not_owner`,
    /// `too_large`, `read_only`, `owned`) or mid-flight demotion restores the real PTY and durable
    /// box sizes cleanly.
    resize_rollback: HashMap<String, ResizeRollback>,
    /// User-requested `(cols, rows)` from an optimistic `ResizeTerminal` that was rolled back on
    /// role demotion just before the corresponding `not_owner` refusal arrived, so
    /// [`Self::reject_terminal_resize`] can open the symmetric confirmation prompt at that size.
    demoted_user_resize: HashMap<String, (u32, u32)>,
}

/// Last confirmed sizes before an optimistic canvas `WallEffect::ResizeTerminal` mutated an owned
/// terminal's entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ResizeRollback {
    pty: (u32, u32),
    durable: (u32, u32),
    box_size: (u32, u32),
    asked: (u32, u32),
    user_initiated: bool,
}

/// One unanswered resize ask sent to termd; fullscreen-machinery resizes
/// (refit and restore) never become durable canvas sizes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ResizeAsk {
    cols: u32,
    rows: u32,
    fullscreen: bool,
}

/// How many unanswered resize asks a terminal keeps: an answer to one older
/// than these is taken as termd's own size.
const RESIZE_ASKS_KEPT: usize = 8;

impl WallModel {
    /// Build a wall over `store`, `camera`, `born_config`, and `geometry`.
    ///
    /// Loads any remembered knob overrides from `store.config()`; entries that
    /// no longer pass [`crate::config::check_config`] are cleared from `store`
    /// and recorded in [`Self::rejected_dialled`] (`TerminalWall._dialled`).
    pub fn new(
        mut store: WallStore,
        camera: WallCamera,
        born_config: WallConfig,
        geometry: CellGeometry,
    ) -> WallModel {
        let mut config = born_config.clone();
        let rejected = config.apply_dialled(&store.config().clone());
        for (bad_key, _) in &rejected {
            store.clear_config(bad_key);
        }
        let agent_views =
            crate::agent_views::AgentViews::from_store(&store, config.agent_view_side);

        WallModel {
            store,
            camera,
            born_config,
            config,
            rejected_dialled: rejected,
            geometry,
            connected: false,
            terminals: BTreeMap::new(),
            order: Vec::new(),
            z_order: Vec::new(),
            focused_id: None,
            focus_history: Vec::new(),
            focus_index: None,
            stepping_history: false,
            hovered_id: None,
            selection: Vec::new(),
            menu: None,
            selection_clipboard: String::new(),
            notice: None,
            notice_expires_at_ms: None,
            flow: None,
            agent_views,
            generation: 1,
            preview_generation: 0,
            dirty: false,
            effects: Vec::new(),
            resize_asks: HashMap::new(),
            deferred_resizes: HashMap::new(),
            pending_take_resizes: HashMap::new(),
            pending_resize_confirm: None,
            resize_rollback: HashMap::new(),
            demoted_user_resize: HashMap::new(),
        }
    }

    // ── host & seam accessors ───────────────────────────────────────────────

    /// Monotonic counter incremented on every state change that affects rendering or chrome.
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Monotonic counter bumped only when a terminal's preview line changes
    /// (used solely by the Command Palette so typing/streaming doesn't invalidate
    /// sidebar/topbar UI caches).
    pub const fn preview_generation(&self) -> u64 {
        self.preview_generation
    }

    /// Return and clear whether state changed since the last call.
    pub fn take_dirty(&mut self) -> bool {
        std::mem::replace(&mut self.dirty, false)
    }

    /// Drain all pending [`WallEffect`]s queued since the last drain.
    pub fn drain_effects(&mut self) -> Vec<WallEffect> {
        std::mem::take(&mut self.effects)
    }

    /// Invalid `(key, error)` entries dropped from `store.config()` at construction.
    pub fn rejected_dialled(&self) -> &[(String, String)] {
        &self.rejected_dialled
    }

    pub const fn store(&self) -> &WallStore {
        &self.store
    }

    pub fn store_mut(&mut self) -> &mut WallStore {
        &mut self.store
    }

    pub const fn camera(&self) -> &WallCamera {
        &self.camera
    }

    pub fn camera_mut(&mut self) -> &mut WallCamera {
        &mut self.camera
    }

    pub const fn config(&self) -> &WallConfig {
        &self.config
    }

    pub const fn born_config(&self) -> &WallConfig {
        &self.born_config
    }

    pub const fn geometry(&self) -> CellGeometry {
        self.geometry
    }

    /// Update cell stride/padding after a font family, size, or line-height change and
    /// resize every freeform/loose terminal's `(cols, rows)` grid to keep its world panel
    /// footprint, emitting [`WallEffect::ResizeTerminal`] for every terminal whose grid
    /// changed. Terminals in `managed_group_members` (`Split` and `Tile` groups) are
    /// skipped so [`crate::groups::Groups`] (the sole group layouter in [`crate::wall::Wall`])
    /// re-wraps them against their group rects.
    pub(crate) fn set_geometry_preserving_panels_for_groups(
        &mut self,
        geometry: CellGeometry,
        managed_group_members: &HashSet<String>,
    ) {
        if self.geometry == geometry {
            return;
        }
        let old = self.geometry;

        let mut resizes: Vec<(String, u32, u32)> = Vec::new();
        let mut deferred: Vec<(String, u32, u32)> = Vec::new();
        for (id, entry) in &mut self.terminals {
            // Split and Tile panes are re-wrapped against their exact group rect by `Groups`.
            if managed_group_members.contains(id) {
                continue;
            }
            let panel_w = f64::from(entry.durable_cols) * old.stride.x + 2.0 * old.padding.x;
            let panel_h = f64::from(entry.durable_rows) * old.stride.y + 2.0 * old.padding.y;
            let new_cols = MIN_PANE_COLS.max(
                ((panel_w - 2.0 * geometry.padding.x) / geometry.stride.x.max(1e-9)).round() as u32,
            );
            let new_rows = MIN_PANE_ROWS.max(
                ((panel_h - 2.0 * geometry.padding.y) / geometry.stride.y.max(1e-9)).round() as u32,
            );
            // Non-owner panels (`Attach` / `Watch`) follow `termd`'s confirmed `EVENT size` and
            // never rewrite their grid on a local font/geometry change.
            if !entry.role.is_owner() {
                continue;
            }
            // Non-live panels keep their last synced grid while disconnected so they cannot drift
            // from termd, recording the target size to reapply once they return to `Live`.
            if !entry.conn_state.is_live() {
                if entry.durable_cols != new_cols || entry.durable_rows != new_rows {
                    deferred.push((id.clone(), new_cols, new_rows));
                }
                continue;
            }
            if entry.cols != new_cols
                || entry.rows != new_rows
                || entry.durable_cols != new_cols
                || entry.durable_rows != new_rows
            {
                resizes.push((id.clone(), new_cols, new_rows));
            }
        }

        self.geometry = geometry;
        for (id, cols, rows) in deferred {
            self.deferred_resizes.insert(id, (cols, rows));
        }
        for (id, cols, rows) in resizes {
            self.push_effect(WallEffect::ResizeTerminal {
                id,
                cols,
                rows,
                take: false,
            });
        }
        self.emit_change();
    }

    /// Record whether the `termd` connection is currently live.
    pub fn set_connected(&mut self, connected: bool) {
        if self.connected == connected {
            return;
        }
        self.connected = connected;
        self.emit_change();
    }

    pub const fn connected(&self) -> bool {
        self.connected
    }

    /// Advance camera animations and notice timers by `dt_secs` at `now_ms`,
    /// updating viewport pixel size to `(view_w, view_h)`.
    ///
    /// Returns `true` while an animation (camera ease or wheel glide) remains
    /// in flight and needs another frame.
    pub fn tick(&mut self, dt_secs: f64, now_ms: f64, view_w: f64, view_h: f64) -> bool {
        self.camera.set_view(view_w, view_h);
        self.camera.step(dt_secs);
        if let Some(expires) = self.notice_expires_at_ms {
            if now_ms >= expires {
                self.notice = None;
                self.notice_expires_at_ms = None;
                self.emit_change();
            }
        }
        self.camera.moving()
    }

    /// Only the view moved (the camera): ask for a redraw without counting a
    /// change to what the wall holds ([`Self::generation`] stays, so a host
    /// can keep what it laid out from the model, e.g. its panels, while it pans).
    pub fn notify_view_changed(&mut self) {
        self.dirty = true;
        if !matches!(self.effects.last(), Some(WallEffect::Redraw)) {
            self.effects.push(WallEffect::Redraw);
        }
    }

    fn emit_change(&mut self) {
        self.prune_menu();
        self.generation += 1;
        self.dirty = true;
        if !matches!(self.effects.last(), Some(WallEffect::Redraw)) {
            self.effects.push(WallEffect::Redraw);
        }
    }

    fn grid_spec(&self) -> GridSpec {
        GridSpec::new(
            self.config.grid_minor,
            self.config.grid_major_every.max(1.0) as u32,
            self.config.grid_min_px,
        )
    }

    // ── terminals, order, z-order, rects ────────────────────────────────────

    /// Look up a live terminal by id.
    pub fn terminal(&self, id: &str) -> Option<&TerminalEntry> {
        self.terminals.get(id)
    }

    /// Arrival order of all live terminals on the wall (shown and hidden).
    pub fn order(&self) -> &[String] {
        &self.order
    }

    /// Back-to-front Z-stacking order of all live terminals.
    pub fn z_order(&self) -> &[String] {
        &self.z_order
    }

    /// Whether terminal `id` is mounted on the wall and not hidden.
    pub fn is_shown(&self, id: &str) -> bool {
        self.terminals.contains_key(id) && !self.store.hidden(id)
    }

    /// Shown terminals in arrival order.
    pub fn shown_order(&self) -> Vec<String> {
        self.order
            .iter()
            .filter(|id| !self.store.hidden(id))
            .cloned()
            .collect()
    }

    /// World-space body rectangle of terminal `id` (cells + panel padding).
    pub fn terminal_rect(&self, id: &str) -> Option<Rect> {
        self.terminals.get(id).map(|t| t.body_rect(self.geometry))
    }

    /// World height of terminal `id`'s title bar at `zoom` (`0.0` when suppressed).
    fn bar_height(&self, id: &str, zoom: f64) -> f64 {
        let Some(entry) = self.terminals.get(id) else {
            return 0.0;
        };
        if entry.bar_room_override == Some(0.0) {
            return 0.0;
        }
        let max_room = entry.bar_room_override.unwrap_or(BAR_ROOM);
        (TITLE_BAR_PX / zoom.max(1e-9)).min(max_room)
    }

    /// World-space window rectangle of terminal `id` (body plus its title bar at `zoom`).
    fn window_rect_at_zoom(&self, id: &str, zoom: f64) -> Option<Rect> {
        let body = self.terminal_rect(id)?;
        let bar = self.bar_height(id, zoom);
        Some(Rect {
            max_y: body.max_y + bar,
            ..body
        })
    }

    /// Move terminal `id` so its body panel's top-left corner sits at `top_left`.
    pub fn place_body(&mut self, id: &str, top_left: Point) -> bool {
        let Some(entry) = self.terminals.get_mut(id) else {
            return false;
        };
        entry.position = top_left;
        true
    }

    /// Persist terminal `id`'s current `position` in [`WallStore`].
    pub fn remember_position(&mut self, id: &str) {
        if let Some(pos) = self.terminals.get(id).map(|t| t.position) {
            self.store.set_position(id, pos);
        }
    }

    fn rollback_pending_resize(&mut self, id: &str) -> Option<ResizeRollback> {
        let rb = self.resize_rollback.remove(id)?;
        if let Some(entry) = self.terminals.get_mut(id) {
            if (entry.cols, entry.rows) != rb.pty
                || (entry.durable_cols, entry.durable_rows) != rb.durable
                || (entry.box_cols, entry.box_rows) != rb.box_size
            {
                entry.cols = rb.pty.0;
                entry.rows = rb.pty.1;
                entry.durable_cols = rb.durable.0;
                entry.durable_rows = rb.durable.1;
                entry.box_cols = rb.box_size.0;
                entry.box_rows = rb.box_size.1;
                self.dirty = true;
            }
        }
        Some(rb)
    }

    /// Update terminal `id`'s subscription role (`Own`, `Attach`, `Watch`).
    ///
    /// Demoting away from `Own` clears pending canvas resize asks and deferred resizes (rolling
    /// back any unconfirmed optimistic `ResizeTerminal` mutation) so future confirmed `EVENT size`
    /// updates from `termd` are always accepted verbatim.
    pub fn set_terminal_role(&mut self, id: &str, role: PanelRole) -> bool {
        let Some(entry) = self.terminals.get_mut(id) else {
            return false;
        };
        if entry.role == role {
            return false;
        }
        entry.role = role;
        if !role.is_owner() {
            self.resize_asks.remove(id);
            self.deferred_resizes.remove(id);
            self.pending_take_resizes.remove(id);
            if role == PanelRole::Watch {
                self.demoted_user_resize.remove(id);
                let _ = self.rollback_pending_resize(id);
            } else if let Some(rb) = self.rollback_pending_resize(id) {
                if rb.user_initiated {
                    self.demoted_user_resize.insert(id.to_owned(), rb.asked);
                }
            }
        } else {
            self.demoted_user_resize.remove(id);
            if let Some(entry) = self.terminals.get_mut(id) {
                let pty = (entry.cols, entry.rows);
                if self.pending_take_resizes.get(id) == Some(&pty) {
                    self.pending_take_resizes.remove(id);
                    if (entry.durable_cols, entry.durable_rows) != pty
                        || (entry.box_cols, entry.box_rows) != pty
                    {
                        entry.durable_cols = pty.0;
                        entry.durable_rows = pty.1;
                        entry.box_cols = pty.0;
                        entry.box_rows = pty.1;
                        self.dirty = true;
                    }
                }
            }
        }
        if role != PanelRole::Attach
            && self
                .pending_resize_confirm
                .as_ref()
                .is_some_and(|c| c.terminal_id == id)
        {
            self.pending_resize_confirm = None;
        }
        self.emit_change();
        true
    }

    /// Update terminal `id`'s active PTY owner metadata (`EVENT owner`).
    pub fn set_terminal_owner(&mut self, id: &str, owner: Option<PanelOwnerInfo>) -> bool {
        let Some(entry) = self.terminals.get_mut(id) else {
            return false;
        };
        if entry.owner == owner {
            return false;
        }
        entry.owner = owner.clone();
        if let Some(confirm) = self.pending_resize_confirm.as_mut() {
            if confirm.terminal_id == id {
                match owner {
                    Some(next_owner) => {
                        confirm.prompt = ResizeTakeConfirm::format_prompt(&next_owner);
                        confirm.owner = next_owner;
                    }
                    None => {
                        self.pending_resize_confirm = None;
                    }
                }
            }
        }
        self.emit_change();
        true
    }

    /// Update terminal `id`'s most recent interactive writer metadata (`EVENT writer`).
    pub fn set_terminal_writer(&mut self, id: &str, writer: Option<PanelWriterInfo>) -> bool {
        let Some(entry) = self.terminals.get_mut(id) else {
            return false;
        };
        if entry.last_writer == writer {
            return false;
        }
        entry.last_writer = writer;
        self.emit_change();
        true
    }

    /// Active 2-step resize-take confirmation prompt, if any.
    pub fn pending_resize_confirm(&self) -> Option<&ResizeTakeConfirm> {
        self.pending_resize_confirm.as_ref()
    }

    /// Dismiss any active 2-step resize-take confirmation prompt (when `id` is `None` or matches).
    pub fn cancel_resize_take(&mut self, id: Option<&str>) -> bool {
        let matches = self
            .pending_resize_confirm
            .as_ref()
            .is_some_and(|c| id.is_none_or(|tid| c.terminal_id == tid));
        if !matches {
            return false;
        }
        self.pending_resize_confirm = None;
        self.emit_change();
        true
    }

    /// Clear all pending resize asks and deferred/take asks for terminal `id` (e.g. on
    /// `not_owner`, `too_large`, or `owned` error replies from `termd`).
    pub fn clear_pending_resizes(&mut self, id: &str) {
        self.resize_asks.remove(id);
        self.deferred_resizes.remove(id);
        self.pending_take_resizes.remove(id);
        self.resize_rollback.remove(id);
        self.demoted_user_resize.remove(id);
    }

    /// Handle a `termd` / `mux` refusal to resize or `if_vacant`-take terminal `id`.
    ///
    /// Immediately clears pending `resize_asks[id]` (and deferred/take asks), rolling back any
    /// unconfirmed optimistic `ResizeTerminal` size mutation to the last confirmed PTY and durable
    /// box sizes. When refused with [`ResizeRejectReason::Owned`] (or [`ResizeRejectReason::NotOwner`]
    /// on a live `Attach` panel that already knows its active owner), opens the symmetric 2-step
    /// `"Owned by <device> · Take & resize?"` confirmation prompt for the attempted size.
    pub fn reject_terminal_resize(&mut self, id: &str, reason: ResizeRejectReason) -> bool {
        if !self.terminals.contains_key(id) {
            return false;
        }
        let pending_size = self.pending_take_resizes.remove(id);
        let rolled_back = self.rollback_pending_resize(id);
        let demoted_ask = self.demoted_user_resize.remove(id);
        self.resize_asks.remove(id);
        self.deferred_resizes.remove(id);
        let user_asked = pending_size
            .or_else(|| rolled_back.filter(|r| r.user_initiated).map(|r| r.asked))
            .or(demoted_ask);
        match reason {
            ResizeRejectReason::Owned(owner) => {
                let mut changed = rolled_back.is_some();
                if let Some(entry) = self.terminals.get_mut(id) {
                    if entry.owner != owner {
                        entry.owner = owner.clone();
                        changed = true;
                    }
                    if entry.is_live() && entry.role == PanelRole::Attach {
                        if let Some(owner_info) = owner {
                            let (cols, rows) = user_asked.unwrap_or_else(|| entry.durable_size());
                            let confirm = ResizeTakeConfirm::new(id, cols, rows, owner_info);
                            if self.pending_resize_confirm.as_ref() != Some(&confirm) {
                                self.pending_resize_confirm = Some(confirm);
                                changed = true;
                            }
                        }
                    }
                }
                if changed {
                    self.emit_change();
                }
                return true;
            }
            ResizeRejectReason::NotOwner => {
                if let Some(entry) = self.terminals.get(id) {
                    if entry.is_live() && entry.role == PanelRole::Attach {
                        if let (Some(owner_info), Some((cols, rows))) =
                            (entry.owner.clone(), user_asked)
                        {
                            let confirm = ResizeTakeConfirm::new(id, cols, rows, owner_info);
                            if self.pending_resize_confirm.as_ref() != Some(&confirm) {
                                self.pending_resize_confirm = Some(confirm);
                            }
                        }
                    }
                }
            }
            ResizeRejectReason::TooLarge | ResizeRejectReason::ReadOnly => {}
        }
        self.emit_change();
        true
    }

    /// Update terminal `id`'s OSC shell title.
    pub fn set_terminal_title(&mut self, id: &str, title: impl Into<String>) -> bool {
        let Some(entry) = self.terminals.get_mut(id) else {
            return false;
        };
        let title = title.into();
        if entry.shell_title == title {
            return false;
        }
        entry.shell_title = title;
        self.emit_change();
        true
    }

    /// Update terminal `id`'s visible preview line.
    ///
    /// Preview lines are only displayed in the Command Palette, so this bumps
    /// [`Self::preview_generation`] without bumping [`Self::generation`] (which
    /// invalidates the cached sidebar/topbar UI frame on every keystroke/stream line).
    pub fn set_terminal_preview(&mut self, id: &str, preview: impl Into<String>) -> bool {
        let Some(entry) = self.terminals.get_mut(id) else {
            return false;
        };
        let preview = preview.into();
        if entry.preview == preview {
            return false;
        }
        entry.preview = preview;
        self.preview_generation += 1;
        true
    }

    /// Update whether terminal `id` currently holds a non-empty text selection.
    pub fn set_terminal_has_selection(&mut self, id: &str, has_selection: bool) -> bool {
        let Some(entry) = self.terminals.get_mut(id) else {
            return false;
        };
        if entry.has_selection == has_selection {
            return false;
        }
        entry.has_selection = has_selection;
        self.emit_change();
        true
    }

    /// Update whether terminal `id`'s running program has DECSET mouse tracking enabled.
    pub fn set_mouse_reporting(&mut self, id: &str, on: bool) -> bool {
        let Some(entry) = self.terminals.get_mut(id) else {
            return false;
        };
        if entry.mouse_reporting == on {
            return false;
        }
        entry.mouse_reporting = on;
        true
    }

    /// Whether terminal `id` currently reports mouse events to its program.
    pub fn mouse_reporting(&self, id: &str) -> bool {
        self.terminals
            .get(id)
            .is_some_and(|entry| entry.mouse_reporting)
    }

    /// Display name of terminal `id`: custom store name, else attached agent target,
    /// else shortened shell title, else `id` (`TerminalWall.nameOf`).
    pub fn name_of(&self, id: &str) -> String {
        if let Some(custom) = self.store.name(id) {
            return custom.to_owned();
        }
        if let Some(attached) = self.store.attached(id) {
            return attached.to_owned();
        }
        if let Some(entry) = self.terminals.get(id) {
            let shortened = short_title(&entry.shell_title);
            if !shortened.is_empty() {
                return shortened.to_owned();
            }
        }
        id.to_owned()
    }

    /// Set or clear (when empty/whitespace) a custom name for terminal `id`.
    pub fn rename(&mut self, id: &str, name: &str) -> bool {
        if !self.terminals.contains_key(id) {
            return false;
        }
        self.store.set_name(id, name);
        self.emit_change();
        true
    }

    /// Currently hovered terminal id, if any.
    pub fn hovered_id(&self) -> Option<&str> {
        self.hovered_id.as_deref()
    }

    /// Update the hovered terminal id.
    pub fn set_hovered(&mut self, id: Option<&str>) {
        let next = id
            .filter(|tid| self.terminals.contains_key(*tid))
            .map(str::to_owned);
        if self.hovered_id == next {
            return;
        }
        self.hovered_id = next;
        self.emit_change();
    }

    /// Raise terminal `id` to the front of `z_order` (caller runs `apply_z_order_with`).
    pub fn bring_to_front(&mut self, id: &str) {
        if !self.terminals.contains_key(id) {
            return;
        }
        if let Some(pos) = self.z_order.iter().position(|x| x == id) {
            if pos + 1 == self.z_order.len() {
                return;
            }
            let item = self.z_order.remove(pos);
            self.z_order.push(item);
        } else {
            self.z_order.push(id.to_owned());
        }
    }

    /// Raise every terminal in `members` to the front of `z_order`, preserving their relative
    /// order (caller runs `apply_z_order_with`).
    pub(crate) fn bring_members_to_front(&mut self, members: &[String]) {
        if members.is_empty() {
            return;
        }
        let member_set: HashSet<&str> = members.iter().map(String::as_str).collect();
        let mut outside = Vec::with_capacity(self.z_order.len());
        let mut inside = Vec::new();
        for id in &self.z_order {
            if member_set.contains(id.as_str()) {
                inside.push(id.clone());
            } else {
                outside.push(id.clone());
            }
        }
        outside.extend(inside);
        self.z_order = outside;
    }

    /// Recompute normalized `z_order` and world Z coordinates using explicit `elevated_ids`
    /// (from [`crate::fullscreen::WallFullscreen::elevated_ids`]) and group membership from
    /// [`crate::groups::Groups`], returning the assigned per-group depths.
    pub(crate) fn apply_z_order_with<G, P>(
        &mut self,
        elevated_ids: &[String],
        group_of: G,
        parent_of: P,
    ) -> HashMap<String, f64>
    where
        G: Fn(&str) -> Option<String>,
        P: Fn(&str) -> Option<String>,
    {
        let scale_z = self.geometry.scale_z;
        let scale_fn = |_: &str| scale_z;

        let stack = z_stack_layout(
            &self.z_order,
            ZStackOptions {
                fullscreen_id: None,
                fullscreen_ids: Some(elevated_ids.to_vec()),
                scale_of: Some(&scale_fn),
                group_of: Some(&group_of),
                parent_of: Some(&parent_of),
            },
        );
        self.z_order = stack.order;
        for (id, z) in stack.terminals {
            if let Some(entry) = self.terminals.get_mut(&id) {
                entry.z = z;
            }
        }
        stack.groups
    }

    /// Push a host effect onto the unified outbox drained by [`Self::drain_effects`].
    /// Queue `effect`. A [`WallEffect::ResizeTerminal`] is also the
    /// terminal's size from now on, before termd answers it: whatever lays out
    /// next (a fullscreen exit, a group's relayout) compares against the size
    /// asked for, not the one termd last reported, and the ask is remembered
    /// so a late answer to an older ask cannot undo it
    /// ([`Self::take_resize_answer`]).
    pub fn push_effect(&mut self, effect: WallEffect) {
        if let WallEffect::ResizeTerminal {
            id,
            cols,
            rows,
            take,
        } = &effect
        {
            if let Some(entry) = self.terminals.get(id) {
                // Passive/layout resizes (split relayout, font/geometry rescale, undo, deferred
                // Live reapply) NEVER steal a non-owner (`Attach`/`Watch`) PTY; only an explicit
                // user resize (`Self::push_user_resize`) may send `take` + `resize` for `Attach`.
                if !entry.role.is_owner() {
                    return;
                }
                if !entry.conn_state.is_live() {
                    self.deferred_resizes.insert(id.clone(), (*cols, *rows));
                    return;
                }
                let entry_pty = (entry.cols, entry.rows);
                let entry_durable = (entry.durable_cols, entry.durable_rows);
                let entry_box = (entry.box_cols, entry.box_rows);
                let rb = self
                    .resize_rollback
                    .entry(id.clone())
                    .or_insert(ResizeRollback {
                        pty: entry_pty,
                        durable: entry_durable,
                        box_size: entry_box,
                        asked: (*cols, *rows),
                        user_initiated: *take,
                    });
                rb.asked = (*cols, *rows);
                rb.user_initiated |= *take;
            }
            self.deferred_resizes.remove(id);
            self.pending_take_resizes.remove(id);
            self.demoted_user_resize.remove(id);
            self.note_resize_ask(id, *cols, *rows, false);
            if let Some(entry) = self.terminals.get_mut(id) {
                if (entry.cols, entry.rows) != (*cols, *rows)
                    || (entry.durable_cols, entry.durable_rows) != (*cols, *rows)
                    || (entry.box_cols, entry.box_rows) != (*cols, *rows)
                {
                    entry.cols = *cols;
                    entry.rows = *rows;
                    entry.durable_cols = *cols;
                    entry.durable_rows = *rows;
                    entry.box_cols = *cols;
                    entry.box_rows = *rows;
                    self.dirty = true;
                }
            }
        }
        self.effects.push(effect);
    }

    /// Queue a direct user-initiated resize (border drag, split divider/frame drag,
    /// `terminal.resize` verb) with symmetric 2-step ownership confirmation on actively owned
    /// non-owner (`Attach`) panels.
    pub fn push_user_resize(&mut self, id: &str, cols: u32, rows: u32) -> UserResizeOutcome {
        self.push_user_resize_with_force(id, cols, rows, false)
    }

    /// Queue a direct user-initiated resize with explicit `force` override (`--force` or confirmed
    /// 2-step `"Owned by <device> · Take & resize?"` action).
    ///
    /// - `PanelRole::Own`: updates the live grid & durable box size and queues
    ///   [`WallEffect::ResizeTerminal`].
    /// - `PanelRole::Attach` (when `Live`):
    ///   - if `!force` and `entry.owner` is `Some(owner)` (actively owned by another device):
    ///     opens `pending_resize_confirm` (`"Owned by <device> · Take & resize?"`) and emits
    ///     no wire effect.
    ///   - otherwise (`force` or vacant `owner.is_none()`): records `(cols, rows)` in
    ///     `pending_take_resizes` without mutating local sizes and queues
    ///     [`WallEffect::TakeTerminal`] (`if_vacant: !force`, `transient: false`).
    /// - `PanelRole::Watch` or non-`Live` non-owner: ignored.
    pub fn push_user_resize_with_force(
        &mut self,
        id: &str,
        cols: u32,
        rows: u32,
        force: bool,
    ) -> UserResizeOutcome {
        let Some(entry) = self.terminals.get(id) else {
            return UserResizeOutcome::Ignored;
        };
        if entry.role == PanelRole::Watch {
            return UserResizeOutcome::Ignored;
        }
        if !entry.conn_state.is_live() {
            if entry.role.is_owner() {
                self.deferred_resizes.insert(id.to_owned(), (cols, rows));
                return UserResizeOutcome::Deferred;
            }
            return UserResizeOutcome::Ignored;
        }
        if !entry.role.is_owner() {
            if !force {
                if let Some(owner) = entry.owner.clone() {
                    let confirm = ResizeTakeConfirm::new(id, cols, rows, owner);
                    self.pending_resize_confirm = Some(confirm.clone());
                    self.emit_change();
                    return UserResizeOutcome::ConfirmRequired(confirm);
                }
            }
            if self
                .pending_resize_confirm
                .as_ref()
                .is_some_and(|c| c.terminal_id == id)
            {
                self.pending_resize_confirm = None;
            }
            self.demoted_user_resize.remove(id);
            self.pending_take_resizes
                .insert(id.to_owned(), (cols, rows));
            self.effects.push(WallEffect::TakeTerminal {
                id: id.to_owned(),
                cols,
                rows,
                if_vacant: !force,
                transient: false,
            });
            self.emit_change();
            return UserResizeOutcome::Sent;
        }
        if self
            .pending_resize_confirm
            .as_ref()
            .is_some_and(|c| c.terminal_id == id)
        {
            self.pending_resize_confirm = None;
        }
        self.push_effect(WallEffect::ResizeTerminal {
            id: id.to_owned(),
            cols,
            rows,
            take: true,
        });
        UserResizeOutcome::Sent
    }

    /// Queue an explicit [`WallEffect::TakeTerminal`] for terminal `id` at its durable canvas box
    /// size (`durable_cols × durable_rows`), recording the ask in `pending_take_resizes`.
    pub(crate) fn push_take_durable(&mut self, id: &str, if_vacant: bool) -> Option<(u32, u32)> {
        let (cols, rows, pty) = self
            .terminals
            .get(id)
            .map(|e| (e.durable_cols, e.durable_rows, e.pty_size()))?;
        if self
            .pending_resize_confirm
            .as_ref()
            .is_some_and(|c| c.terminal_id == id)
        {
            self.pending_resize_confirm = None;
        }
        self.demoted_user_resize.remove(id);
        if pty != (cols, rows) {
            self.pending_take_resizes
                .insert(id.to_owned(), (cols, rows));
        } else {
            // No-size-change take emits `EVENT role own` with no `EVENT size` (PROTOCOL.md);
            // never leave a dangling `pending_take_resizes` that could misclassify later resizes.
            self.pending_take_resizes.remove(id);
        }
        self.effects.push(WallEffect::TakeTerminal {
            id: id.to_owned(),
            cols,
            rows,
            if_vacant,
            transient: false,
        });
        self.emit_change();
        Some((cols, rows))
    }

    /// Queue a [`WallEffect::ResizeTerminal`] on behalf of fullscreen (refit or
    /// restore): updates the live grid and active visual box while preserving
    /// `durable_cols`/`durable_rows` untouched so fullscreen sizes never enter
    /// layout history. Non-owner panels (`Attach` / `Watch`) are never resized.
    pub fn push_fullscreen_resize(&mut self, id: &str, cols: u32, rows: u32) {
        if let Some(entry) = self.terminals.get(id) {
            if !entry.role.is_owner() {
                return;
            }
            if !entry.conn_state.is_live() {
                self.deferred_resizes.insert(id.to_owned(), (cols, rows));
                return;
            }
            let entry_pty = (entry.cols, entry.rows);
            let entry_durable = (entry.durable_cols, entry.durable_rows);
            let entry_box = (entry.box_cols, entry.box_rows);
            let rb = self
                .resize_rollback
                .entry(id.to_owned())
                .or_insert(ResizeRollback {
                    pty: entry_pty,
                    durable: entry_durable,
                    box_size: entry_box,
                    asked: (cols, rows),
                    user_initiated: false,
                });
            rb.asked = (cols, rows);
        }
        self.deferred_resizes.remove(id);
        self.pending_take_resizes.remove(id);
        self.demoted_user_resize.remove(id);
        self.note_resize_ask(id, cols, rows, true);
        if let Some(entry) = self.terminals.get_mut(id) {
            if (entry.cols, entry.rows) != (cols, rows)
                || (entry.box_cols, entry.box_rows) != (cols, rows)
            {
                entry.cols = cols;
                entry.rows = rows;
                entry.box_cols = cols;
                entry.box_rows = rows;
                self.dirty = true;
            }
        }
        self.effects.push(WallEffect::ResizeTerminal {
            id: id.to_owned(),
            cols,
            rows,
            take: false,
        });
    }

    /// Drains any `(cols, rows)` resize deferred while terminal `id` was non-`Live`.
    pub(crate) fn take_deferred_resize(&mut self, id: &str) -> Option<(u32, u32)> {
        self.deferred_resizes.remove(id)
    }

    /// Drops any deferred resize recorded for `id` (used when fullscreen refit or split relayout
    /// computes `id`'s fresh size directly on return to `Live`).
    pub(crate) fn clear_deferred_resize(&mut self, id: &str) {
        self.deferred_resizes.remove(id);
    }

    fn note_resize_ask(&mut self, id: &str, cols: u32, rows: u32, fullscreen: bool) {
        let asks = self.resize_asks.entry(id.to_owned()).or_default();
        asks.push(ResizeAsk {
            cols,
            rows,
            fullscreen,
        });
        if asks.len() > RESIZE_ASKS_KEPT {
            asks.remove(0);
        }
    }

    /// Whether the wall asked termd for exactly `cols`x`rows` for `id` and has
    /// had no answer yet.
    pub fn resize_asked(&self, id: &str, cols: u32, rows: u32) -> bool {
        self.resize_asks
            .get(id)
            .is_some_and(|asks| asks.iter().any(|a| (a.cols, a.rows) == (cols, rows)))
    }

    /// Whether the wall has an unanswered non-fullscreen (canvas) resize ask
    /// for exactly `cols`x`rows` on `id`.
    pub fn canvas_resize_asked(&self, id: &str, cols: u32, rows: u32) -> bool {
        self.resize_asks.get(id).is_some_and(|asks| {
            asks.iter()
                .any(|a| !a.fullscreen && (a.cols, a.rows) == (cols, rows))
        })
    }

    /// The newest size the wall asked of termd for `id` and has had no answer
    /// to, if any.
    pub fn pending_resize(&self, id: &str) -> Option<(u32, u32)> {
        self.resize_asks
            .get(id)
            .and_then(|asks| asks.last().map(|a| (a.cols, a.rows)))
    }

    /// The newest unanswered resize ask for `id` when it is a canvas resize
    /// (not a fullscreen refit or restore).
    pub fn pending_canvas_resize(&self, id: &str) -> Option<(u32, u32)> {
        self.resize_asks
            .get(id)
            .and_then(|asks| asks.last())
            .filter(|a| !a.fullscreen)
            .map(|a| (a.cols, a.rows))
    }

    /// Classify an incoming `termd` `EVENT size (cols, rows)` for terminal `id` into a 3-way
    /// [`ResizeAnswer`]:
    ///
    /// - [`ResizeAnswer::MatchedNewest`]: confirms the newest pending canvas/fullscreen ask (or
    ///   an explicit `Attach` take+resize ask once the panel is `Own`), clearing pending asks.
    /// - [`ResizeAnswer::StaleAsk`]: late answer to an older ask while a newer ask is still on
    ///   its way — drains up to that ask and returns `StaleAsk` so the caller ignores it.
    /// - [`ResizeAnswer::Unsolicited`]: foreign / unasked PTY size (e.g. another device took
    ///   ownership and resized) — caller updates live `pty_size` only, preserving durable box
    ///   size with zero group relayout and zero `wall-history` step.
    pub fn take_resize_answer(&mut self, id: &str, cols: u32, rows: u32) -> ResizeAnswer {
        if self.terminals.get(id).is_some_and(TerminalEntry::is_owner)
            && self.pending_take_resizes.get(id).is_some_and(|&(c, r)| {
                c.abs_diff(cols) <= ASK_ROUNDING_CELLS && r.abs_diff(rows) <= ASK_ROUNDING_CELLS
            })
        {
            self.pending_take_resizes.remove(id);
            self.resize_asks.remove(id);
            self.resize_rollback.remove(id);
            self.demoted_user_resize.remove(id);
            return ResizeAnswer::MatchedNewest {
                fullscreen: false,
                from_take: true,
            };
        }

        let Some(asks) = self.resize_asks.get_mut(id) else {
            return ResizeAnswer::Unsolicited;
        };
        let Some(newest) = asks.last().copied() else {
            self.resize_asks.remove(id);
            return ResizeAnswer::Unsolicited;
        };

        // 1. Exact match on newest ask.
        if (newest.cols, newest.rows) == (cols, rows) {
            self.resize_asks.remove(id);
            self.resize_rollback.remove(id);
            self.demoted_user_resize.remove(id);
            return ResizeAnswer::MatchedNewest {
                fullscreen: newest.fullscreen,
                from_take: false,
            };
        }

        // 2. Exact match on an older ask while a newer one is still in flight.
        let older = &asks[..asks.len() - 1];
        if let Some(i) = older.iter().position(|a| (a.cols, a.rows) == (cols, rows)) {
            asks.drain(..=i);
            return ResizeAnswer::StaleAsk;
        }

        // 3. Daemon rounding/clamping match on the newest ask.
        if newest.cols.abs_diff(cols) <= ASK_ROUNDING_CELLS
            && newest.rows.abs_diff(rows) <= ASK_ROUNDING_CELLS
        {
            self.resize_asks.remove(id);
            self.resize_rollback.remove(id);
            self.demoted_user_resize.remove(id);
            return ResizeAnswer::MatchedNewest {
                fullscreen: newest.fullscreen,
                from_take: false,
            };
        }

        // 4. Daemon rounding/clamping match on an older ask.
        if let Some(i) = older.iter().position(|a| {
            a.cols.abs_diff(cols) <= ASK_ROUNDING_CELLS
                && a.rows.abs_diff(rows) <= ASK_ROUNDING_CELLS
        }) {
            asks.drain(..=i);
            return ResizeAnswer::StaleAsk;
        }

        // 5. Foreign / unsolicited resize: keep any still-in-flight ask intact so a later answer
        //    to our own ask (e.g. fullscreen restore) still matches when it lands.
        ResizeAnswer::Unsolicited
    }

    /// Bump generation, mark dirty, prune an invalid menu, and queue [`WallEffect::Redraw`].
    pub fn notify_changed(&mut self) {
        self.emit_change();
    }

    /// Mutable access to terminal `id`'s live entry.
    pub fn terminal_mut(&mut self, id: &str) -> Option<&mut TerminalEntry> {
        self.terminals.get_mut(id)
    }

    /// Update terminal `id`'s world position directly (without persisting or relayout).
    pub fn set_terminal_position(&mut self, id: &str, pos: Point) -> bool {
        let Some(entry) = self.terminals.get_mut(id) else {
            return false;
        };
        entry.position = pos;
        self.emit_change();
        true
    }

    /// Set terminal `id`'s visual scale factor (`> 0`).
    pub fn set_terminal_scale(&mut self, id: &str, scale: f64) -> bool {
        if !scale.is_finite() || scale <= 0.0 {
            return false;
        }
        let Some(entry) = self.terminals.get_mut(id) else {
            return false;
        };
        if (entry.scale - scale).abs() <= 1e-12 {
            return true;
        }
        entry.scale = scale;
        self.emit_change();
        true
    }

    /// Update terminal `id`'s connection lifecycle state ([`PanelConnState`]). Returns `true`
    /// when `id` exists and its state changed.
    pub fn set_terminal_conn_state(&mut self, id: &str, state: PanelConnState) -> bool {
        let Some((same_state, is_owner)) = self
            .terminals
            .get(id)
            .map(|e| (e.conn_state == state, e.role.is_owner()))
        else {
            return false;
        };
        if same_state {
            return false;
        }
        if !state.is_live() {
            let pending_canvas = self.pending_canvas_resize(id);
            self.resize_asks.remove(id);
            self.pending_take_resizes.remove(id);
            self.demoted_user_resize.remove(id);
            let _ = self.rollback_pending_resize(id);
            if is_owner {
                if let Some(asked) = pending_canvas {
                    self.deferred_resizes.insert(id.to_owned(), asked);
                }
            }
            if self
                .pending_resize_confirm
                .as_ref()
                .is_some_and(|c| c.terminal_id == id)
            {
                self.pending_resize_confirm = None;
            }
        }
        if let Some(entry) = self.terminals.get_mut(id) {
            entry.conn_state = state;
        }
        self.emit_change();
        true
    }

    /// Current [`PanelConnState`] for terminal `id`, if mounted.
    pub fn terminal_conn_state(&self, id: &str) -> Option<&PanelConnState> {
        self.terminals.get(id).map(|t| &t.conn_state)
    }

    /// Whether terminal `id` is mounted and currently [`PanelConnState::Live`].
    pub fn is_terminal_live(&self, id: &str) -> bool {
        self.terminals.get(id).is_some_and(TerminalEntry::is_live)
    }

    /// Whether terminal `id` accepts interactive PTY input (`Live` and not read-only `Watch`).
    pub fn accepts_terminal_input(&self, id: &str) -> bool {
        self.terminals
            .get(id)
            .is_some_and(|t| t.is_live() && t.role != PanelRole::Watch)
    }

    /// Update terminal `id`'s emulator modes (mouse tracking, alternate screen, etc.).
    pub fn set_terminal_modes(&mut self, id: &str, modes: term_cells::Modes) -> bool {
        let Some(entry) = self.terminals.get_mut(id) else {
            return false;
        };
        let reporting = modes.mouse != term_cells::MouseTracking::Off;
        if entry.modes == modes && entry.mouse_reporting == reporting {
            return true;
        }
        entry.modes = modes;
        entry.mouse_reporting = reporting;
        self.emit_change();
        true
    }

    /// Effective DECSET mouse-tracking mode for terminal `id`.
    pub fn mouse_tracking(&self, id: &str) -> MouseTracking {
        self.terminals
            .get(id)
            .map_or(MouseTracking::None, TerminalEntry::mouse_tracking)
    }

    /// Override a split pane's title-bar room (`None` restores default `BAR_ROOM`).
    pub fn set_bar_room_override(&mut self, id: &str, room: Option<f64>) {
        if let Some(entry) = self.terminals.get_mut(id) {
            entry.bar_room_override = room;
        }
    }

    /// Update terminal `id`'s live PTY, visual box, and durable canvas dimensions without
    /// triggering inline group relayout (used when our own canvas resize ask is confirmed).
    pub fn set_terminal_size_raw(&mut self, id: &str, cols: u32, rows: u32) -> bool {
        let Some(entry) = self.terminals.get_mut(id) else {
            return false;
        };
        if entry.cols == cols
            && entry.rows == rows
            && entry.durable_cols == cols
            && entry.durable_rows == rows
            && entry.box_cols == cols
            && entry.box_rows == rows
        {
            return true;
        }
        entry.cols = cols;
        entry.rows = rows;
        entry.durable_cols = cols;
        entry.durable_rows = rows;
        entry.box_cols = cols;
        entry.box_rows = rows;
        self.emit_change();
        true
    }

    /// Update terminal `id`'s live PTY grid `(cols, rows)` ONLY, preserving durable canvas box
    /// dimensions `(durable_cols, durable_rows)` and active visual box `(box_cols, box_rows)`.
    /// Used for [`ResizeAnswer::Unsolicited`] foreign resizes so the panel scales inside its
    /// durable box with zero group relayout and zero `wall-history` mutation.
    pub fn set_terminal_pty_size_raw(&mut self, id: &str, cols: u32, rows: u32) -> bool {
        if let Some(rb) = self.resize_rollback.get_mut(id) {
            rb.pty = (cols, rows);
        }
        let Some(entry) = self.terminals.get_mut(id) else {
            return false;
        };
        if entry.cols == cols && entry.rows == rows {
            return true;
        }
        entry.cols = cols;
        entry.rows = rows;
        self.emit_change();
        true
    }

    /// Update terminal `id`'s live PTY grid and active visual box while keeping
    /// `durable_cols`/`durable_rows` untouched (used when a fullscreen fit/restore ask settles).
    pub fn set_terminal_fullscreen_size_raw(&mut self, id: &str, cols: u32, rows: u32) -> bool {
        let Some(entry) = self.terminals.get_mut(id) else {
            return false;
        };
        if entry.cols == cols
            && entry.rows == rows
            && entry.box_cols == cols
            && entry.box_rows == rows
        {
            return true;
        }
        entry.cols = cols;
        entry.rows = rows;
        entry.box_cols = cols;
        entry.box_rows = rows;
        self.emit_change();
        true
    }

    /// Restore terminal `id`'s visual box `(box_cols, box_rows)` back to its durable canvas size
    /// `(durable_cols, durable_rows)` when leaving fullscreen without touching live PTY size.
    pub fn restore_box_to_durable(&mut self, id: &str) -> bool {
        let Some(entry) = self.terminals.get_mut(id) else {
            return false;
        };
        if entry.box_cols == entry.durable_cols && entry.box_rows == entry.durable_rows {
            return false;
        }
        entry.box_cols = entry.durable_cols;
        entry.box_rows = entry.durable_rows;
        self.emit_change();
        true
    }

    /// Update terminal `id`'s visual box `(box_cols, box_rows)` ONLY (drawn uniformly scaled /
    /// letterboxed via `fit_ratio()`), leaving live PTY `(cols, rows)` and durable canvas size
    /// `(durable_cols, durable_rows)` untouched and emitting no wire resize/take effects.
    ///
    /// Used by passive group layout (`Groups::layout_split`) so non-owner (`Attach` / `Watch`)
    /// panels fit cleanly inside their assigned pane without overflowing or stealing ownership.
    pub fn set_terminal_box_size(&mut self, id: &str, cols: u32, rows: u32) -> bool {
        let Some(entry) = self.terminals.get_mut(id) else {
            return false;
        };
        if entry.box_cols == cols && entry.box_rows == rows {
            return false;
        }
        entry.box_cols = cols;
        entry.box_rows = rows;
        self.emit_change();
        true
    }

    /// Clear the active spawn flow grid anchor (e.g. after explicit `at` placement).
    pub fn clear_flow(&mut self) {
        self.flow = None;
    }

    /// Anchor terminal id of the active spawn flow, if any.
    pub(crate) fn flow_anchor_id(&self) -> Option<&str> {
        self.flow.as_ref().and_then(|f| f.anchor_id.as_deref())
    }

    /// Focus navigation history (oldest to newest).
    pub fn focus_history(&self) -> &[String] {
        &self.focus_history
    }

    /// Mount terminal `spec` into `terminals`, `order`, and `z_order` using either a saved
    /// store spot or the next free flow slot, with optional pre-computed canvas footprint
    /// rectangles (`body_rect` unioned with any open Agent View) and anchor frame target.
    pub(crate) fn mount_terminal_with_taken(
        &mut self,
        spec: TerminalSpec,
        modes: term_cells::Modes,
        canvas_camera_override: Option<CameraPose>,
        track_flow: bool,
        taken_override: Option<&[Rect]>,
        anchor_frame_target: Option<CameraPose>,
    ) -> Point {
        let id = spec.id;
        let (durable_cols, durable_rows) = spec.durable_size.unwrap_or((spec.cols, spec.rows));
        let position = self.compute_initial_position_with(
            &id,
            (durable_cols, durable_rows),
            canvas_camera_override,
            track_flow,
            taken_override,
            anchor_frame_target,
        );

        let entry = TerminalEntry {
            id: id.clone(),
            cols: spec.cols,
            rows: spec.rows,
            durable_cols,
            durable_rows,
            box_cols: durable_cols,
            box_rows: durable_rows,
            position,
            scale: 1.0,
            z: 0.0,
            shell_title: spec.shell_title,
            preview: String::new(),
            has_selection: false,
            mouse_reporting: modes.mouse != term_cells::MouseTracking::Off,
            modes,
            bar_room_override: None,
            conn_state: spec.conn_state,
            role: spec.role,
            owner: spec.owner,
            last_writer: spec.last_writer,
        };
        self.terminals.insert(id.clone(), entry);
        if !self.order.contains(&id) {
            self.order.push(id.clone());
        }
        if !self.z_order.contains(&id) {
            self.z_order.push(id);
        }
        position
    }

    /// Unmount `id` from the live maps and prune focus history without running inline
    /// group relayout or focus restoration. Returns `(existed, was_focused)`.
    pub(crate) fn unmount_terminal_raw(&mut self, id: &str) -> (bool, bool) {
        self.resize_asks.remove(id);
        self.deferred_resizes.remove(id);
        self.pending_take_resizes.remove(id);
        self.resize_rollback.remove(id);
        self.demoted_user_resize.remove(id);
        if self
            .pending_resize_confirm
            .as_ref()
            .is_some_and(|c| c.terminal_id == id)
        {
            self.pending_resize_confirm = None;
        }
        let existed = self.terminals.remove(id).is_some();
        if self.store.agent_view(id).is_none() {
            self.agent_views.forget_terminal(id);
        }
        let was_focused = self.focused_id.as_deref() == Some(id);
        if was_focused {
            self.focused_id = None;
        }
        self.order.retain(|x| x != id);
        self.z_order.retain(|x| x != id);
        self.selection.retain(|x| x != id);
        if self.hovered_id.as_deref() == Some(id) {
            self.hovered_id = None;
        }
        self.prune_focus_history();
        (existed, was_focused)
    }

    /// Update `focused_id`, optionally recording focus history and raising `z_order`,
    /// without invoking inline solo-fullscreen logic.
    pub(crate) fn set_focused_raw(&mut self, id: Option<&str>, record_history: bool) -> bool {
        let Some(target_id) = id else {
            if self.focused_id.is_some() {
                self.focused_id = None;
                self.emit_change();
            }
            return true;
        };
        if !self.terminals.contains_key(target_id) {
            return false;
        }
        if self.store.hidden(target_id) {
            self.store.set_hidden(target_id, false);
        }
        self.focused_id = Some(target_id.to_owned());
        if record_history && !self.stepping_history {
            self.record_focus(target_id);
        }
        if let Some(pos) = self.z_order.iter().position(|x| x == target_id) {
            if pos + 1 != self.z_order.len() {
                self.z_order.remove(pos);
                self.z_order.push(target_id.to_owned());
            }
        }
        self.emit_change();
        true
    }

    /// Choose the best remaining shown terminal to focus after `gone_id` hid or closed,
    /// preferring `preferred_members` (shown siblings from the caller's [`crate::groups::Groups`]),
    /// without focusing it directly.
    pub(crate) fn pick_focus_fallback(
        &mut self,
        gone_id: &str,
        preferred_members: &[String],
    ) -> Option<String> {
        self.focused_id = None;
        self.prune_focus_history();

        if !preferred_members.is_empty() {
            for hist_id in self.focus_history.iter().rev() {
                if preferred_members.contains(hist_id) {
                    return Some(hist_id.clone());
                }
            }
            return Some(preferred_members[0].clone());
        }
        if let Some(cur_idx) = self.focus_index {
            for i in (0..=cur_idx.min(self.focus_history.len().saturating_sub(1))).rev() {
                let candidate = &self.focus_history[i];
                if candidate != gone_id && self.is_shown(candidate) {
                    return Some(candidate.clone());
                }
            }
        }
        for candidate in self.z_order.iter().rev() {
            if candidate != gone_id && self.is_shown(candidate) {
                return Some(candidate.clone());
            }
        }
        None
    }

    /// Advance `focus_index` by `dir` (`-1` back, `+1` forward) and return the chosen
    /// terminal id without mutating focus or camera.
    pub(crate) fn step_focus_history_pick(&mut self, dir: i32) -> Option<String> {
        self.prune_focus_history();
        if self.focus_history.is_empty() {
            return None;
        }
        if self.focused_id.is_none() {
            if dir > 0 {
                return None;
            }
            let idx = self.focus_index?;
            return self.focus_history.get(idx).cloned();
        }
        let cur = self.focus_index?;
        let next_idx = if dir < 0 {
            cur.checked_sub(1)?
        } else if cur + 1 < self.focus_history.len() {
            cur + 1
        } else {
            return None;
        };
        self.focus_index = Some(next_idx);
        self.focus_history.get(next_idx).cloned()
    }

    /// Mark whether a focus change is stepping through focus history (suppressing history push).
    pub(crate) fn set_stepping_history(&mut self, stepping: bool) {
        self.stepping_history = stepping;
    }

    /// Clear `focused_id` without pushing to history (used when hiding/closing focused).
    pub(crate) fn clear_focused_raw(&mut self) {
        self.focused_id = None;
    }

    /// Prune hidden or removed terminals from focus history.
    pub(crate) fn prune_focus_history_raw(&mut self) {
        self.prune_focus_history();
    }

    /// Remove `id` from `selection` without emitting.
    pub(crate) fn deselect_one_raw(&mut self, id: &str) {
        self.selection.retain(|x| x != id);
    }

    /// Step the camera ease/wheel glide and clear expired notices at `now_ms`.
    pub(crate) fn step_camera_and_notice(&mut self, dt_secs: f64, now_ms: f64) -> bool {
        let was_moving = self.camera.moving();
        self.camera.step(dt_secs);
        let still_moving = self.camera.moving();
        let mut changed = false;
        if let Some(expires) = self.notice_expires_at_ms {
            if now_ms >= expires {
                self.notice = None;
                self.notice_expires_at_ms = None;
                changed = true;
            }
        }
        if changed {
            self.emit_change();
        } else if was_moving || still_moving {
            self.notify_view_changed();
        }
        still_moving
    }

    // ── placement ───────────────────────────────────────────────────────────

    fn canvas_camera_pose(&self, canvas_camera_override: Option<CameraPose>) -> CameraPose {
        if let Some(saved) = canvas_camera_override {
            return saved;
        }
        if let Some(target) = self.camera.target() {
            return target;
        }
        self.camera.pose()
    }

    fn keep_flow(
        &self,
        pose: CameraPose,
        zoom: f64,
        fullscreen_active: bool,
        anchor_frame_target: Option<CameraPose>,
    ) -> bool {
        let Some(flow) = &self.flow else {
            return false;
        };
        if let Some(anchor_id) = &flow.anchor_id {
            if !self.terminals.contains_key(anchor_id) {
                return (pose.x - flow.camera.x).hypot(pose.y - flow.camera.y) * zoom < 4.0;
            }
            if let Some(saved) = self.store.position(anchor_id) {
                if (saved.x - flow.spot.x).abs() > 1e-3 || (saved.y - flow.spot.y).abs() > 1e-3 {
                    return false;
                }
            }
            if !fullscreen_active {
                if let Some(ft) = anchor_frame_target.or_else(|| self.frame_target(anchor_id)) {
                    if (pose.x - ft.x).hypot(pose.y - ft.y) * zoom < 4.0 {
                        return true;
                    }
                }
            }
        }
        (pose.x - flow.camera.x).hypot(pose.y - flow.camera.y) * zoom < 4.0
    }

    fn terminal_taken_rect(&self, id: &str, entry: &TerminalEntry, zoom: f64) -> Rect {
        let tr = entry.body_rect(self.geometry);
        if let Some(av) = self.store.agent_view(id).filter(|a| a.open) {
            let dims = crate::agent_view::AgentViewDims::new(
                self.config.agent_view_width,
                self.config.agent_view_height,
                self.config.agent_view_gap,
            );
            let ar =
                crate::agent_view::agent_view_rect(tr, self.bar_height(id, zoom), av.side, dims);
            union_rect(&[tr, ar]).unwrap_or(tr)
        } else {
            tr
        }
    }

    fn compute_initial_position_with(
        &mut self,
        id: &str,
        (cols, rows): (u32, u32),
        canvas_camera_override: Option<CameraPose>,
        track_flow: bool,
        taken_override: Option<&[Rect]>,
        anchor_frame_target: Option<CameraPose>,
    ) -> Point {
        if let Some(saved) = self.store.position(id) {
            return saved;
        }
        let body_w = f64::from(cols) * self.geometry.stride.x + 2.0 * self.geometry.padding.x;
        let body_h = f64::from(rows) * self.geometry.stride.y + 2.0 * self.geometry.padding.y;
        let cur_zoom = self.camera.zoom().max(1e-9);
        let computed_taken: Vec<Rect>;
        let taken: &[Rect] = match taken_override {
            Some(slice) => slice,
            None => {
                computed_taken = self
                    .terminals
                    .iter()
                    .filter(|(tid, _)| tid.as_str() != id)
                    .map(|(tid, entry)| self.terminal_taken_rect(tid, entry, cur_zoom))
                    .collect();
                &computed_taken
            }
        };

        let pose = self.canvas_camera_pose(canvas_camera_override);
        let zoom = if pose.zoom > 0.0 { pose.zoom } else { 1.0 };
        let fullscreen_active = canvas_camera_override.is_some();
        let origin =
            if track_flow && self.keep_flow(pose, zoom, fullscreen_active, anchor_frame_target) {
                self.flow
                    .as_ref()
                    .expect("keep_flow checked flow is Some")
                    .origin
            } else {
                let docked = dock_layout(&crate::fullscreen::dock_state_from_store(&self.store));
                let (view_w, _) = self.camera.view();
                let dx_px = if view_w > docked.edges.left + docked.edges.right {
                    (docked.edges.left - docked.edges.right) * 0.5
                } else {
                    0.0
                };
                let cx = pose.x + dx_px / zoom;
                let cy = pose.y;
                let step = if self.config.snap {
                    snap_step(self.grid_spec(), zoom)
                } else {
                    0.0
                };
                let raw_x = cx - body_w * 0.5;
                let raw_y = cy + body_h * 0.5;
                if step > 0.0 {
                    Point::new(snap_to(raw_x, step), snap_to(raw_y, step))
                } else {
                    Point::new(raw_x, raw_y)
                }
            };

        let slot = free_flow_slot(body_w, body_h, taken, Some(origin)).unwrap_or(origin);
        self.store.set_position(id, slot);
        if track_flow {
            self.flow = Some(FlowAnchor {
                origin,
                camera: Point::new(pose.x, pose.y),
                anchor_id: Some(id.to_owned()),
                spot: slot,
            });
        }
        slot
    }

    // ── focus, focus history, cycling, directional focus ────────────────────

    /// Currently focused terminal id, if any.
    pub fn focused_id(&self) -> Option<&str> {
        self.focused_id.as_deref()
    }

    fn record_focus(&mut self, id: &str) {
        self.prune_focus_history();
        if let Some(idx) = self.focus_index {
            if self.focus_history.get(idx).map(String::as_str) == Some(id) {
                return;
            }
            self.focus_history.truncate(idx + 1);
        } else {
            self.focus_history.clear();
        }
        self.focus_history.push(id.to_owned());
        if self.focus_history.len() > FOCUS_HISTORY_CAP {
            self.focus_history.remove(0);
        }
        self.focus_index = Some(self.focus_history.len() - 1);
    }

    fn prune_focus_history(&mut self) {
        let mut out: Vec<String> = Vec::with_capacity(self.focus_history.len());
        let mut next_idx: Option<usize> = None;
        for (i, id) in self.focus_history.iter().enumerate() {
            let at_or_before = self.focus_index.is_some_and(|cur| i <= cur);
            if !self.is_shown(id) {
                if at_or_before {
                    next_idx = out.len().checked_sub(1);
                }
                continue;
            }
            if out.last() != Some(id) {
                out.push(id.clone());
            }
            if at_or_before {
                next_idx = out.len().checked_sub(1);
            }
        }
        self.focus_history = out;
        self.focus_index = if self.focus_history.is_empty() {
            None
        } else {
            Some(next_idx.unwrap_or(0).min(self.focus_history.len() - 1))
        };
    }

    // ── framing ─────────────────────────────────────────────────────────────

    /// Compute the [`CameraPose`] that frames terminal `id`, its screen-sized
    /// title bar, and any open Agent View, capped at [`FRAME_MAX_LINE_PX`] pixels per row.
    fn frame_target(&self, id: &str) -> Option<CameraPose> {
        let body = self.terminal_rect(id)?;
        let cap = FRAME_MAX_LINE_PX / self.geometry.stride.y.max(1e-9);
        let cur_zoom = self.camera.zoom().max(1e-9);
        let dims = crate::agent_view::AgentViewDims::new(
            self.config.agent_view_width,
            self.config.agent_view_height,
            self.config.agent_view_gap,
        );
        let open_side = self
            .store
            .agent_view(id)
            .filter(|av| av.open)
            .map(|av| av.side);
        let initial = match open_side {
            Some(side) => {
                let ag = crate::agent_view::agent_view_rect(
                    body,
                    self.bar_height(id, cur_zoom),
                    side,
                    dims,
                );
                union_rect(&[body, ag]).unwrap_or(body)
            }
            None => body,
        };
        let first = self.camera.fit_target(initial, DEFAULT_FIT_MARGIN, cap);
        let win = self.window_rect_at_zoom(id, first.zoom)?;
        let second = match open_side {
            Some(side) => {
                let ag = crate::agent_view::agent_view_rect(
                    body,
                    self.bar_height(id, first.zoom),
                    side,
                    dims,
                );
                union_rect(&[win, ag]).unwrap_or(win)
            }
            None => win,
        };
        Some(self.camera.fit_target(second, DEFAULT_FIT_MARGIN, cap))
    }

    // ── multi-terminal selection (Shift-click & lasso) ──────────────────────

    /// Selected shown terminal ids in selection order.
    pub fn selection(&self) -> &[String] {
        &self.selection
    }

    /// Select exactly `ids` (filtering out hidden or unknown terminals).
    pub fn select<I, S>(&mut self, ids: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut next: Vec<String> = Vec::new();
        for raw in ids {
            let id = raw.as_ref();
            if self.is_shown(id) && !next.iter().any(|existing| existing == id) {
                next.push(id.to_owned());
            }
        }
        if next == self.selection {
            return;
        }
        self.selection = next;
        self.emit_change();
    }

    // ── knobs, panels, context menu, notices, clipboard, snapshot ───────────

    /// Validate and set knob `key` to `value`, persisting it in [`WallStore`] (`wall.config`).
    pub fn set_config(
        &mut self,
        key: &str,
        value: impl Into<KnobInput>,
    ) -> Result<KnobValue, String> {
        let checked = self.config.set(key, value)?;
        let json_val = serde_json::to_value(&checked).expect("KnobValue always serializes");
        self.store.set_config(key, json_val);
        self.effects.push(WallEffect::ConfigKnobChanged {
            key: key.to_owned(),
            value: checked.clone(),
        });
        self.emit_change();
        Ok(checked)
    }

    /// Reset knob `key` back to [`Self::born_config`] and clear its stored override (`wall.config <k> default`).
    pub fn reset_config(&mut self, key: &str) -> Result<KnobValue, String> {
        let restored = self.config.reset_from(key, &self.born_config)?;
        self.store.clear_config(key);
        self.effects.push(WallEffect::ConfigKnobChanged {
            key: key.to_owned(),
            value: restored.clone(),
        });
        self.emit_change();
        Ok(restored)
    }

    /// Apply live-reloaded config-file knob changes (`t120`), updating
    /// [`Self::born_config`] and applying newly edited values immediately (clearing any older
    /// per-namespace store entry for an explicitly edited key so a config-file edit takes effect).
    /// Returns the canonical knob keys whose active value in [`Self::config`] changed.
    pub fn apply_live_config_delta(
        &mut self,
        delta: &crate::live_config::WallConfigDelta,
    ) -> Vec<String> {
        let mut changed = Vec::new();
        let default_cfg = WallConfig::default();

        for (key, val) in &delta.knobs_set {
            let input = crate::live_config::knob_value_to_input(val);
            if self.born_config.set(key, input.clone()).is_err() {
                continue;
            }
            // An explicit live edit to the config file supersedes any older stored dialled value
            // for that key so saving the file visibly updates the running wall.
            self.store.clear_config(key);
            let prev = self.config.get(key);
            if let Ok(checked) = self.config.set(key, input) {
                if prev.as_ref() != Some(&checked) {
                    self.effects.push(WallEffect::ConfigKnobChanged {
                        key: key.clone(),
                        value: checked,
                    });
                    changed.push(key.clone());
                }
            }
        }

        for key in &delta.knobs_removed {
            if self.born_config.reset_from(key, &default_cfg).is_err() {
                continue;
            }
            if self.store.config().contains_key(key) {
                continue;
            }
            let prev = self.config.get(key);
            if let Ok(restored) = self.config.reset_from(key, &self.born_config) {
                if prev.as_ref() != Some(&restored) {
                    self.effects.push(WallEffect::ConfigKnobChanged {
                        key: key.clone(),
                        value: restored,
                    });
                    changed.push(key.clone());
                }
            }
        }

        if !changed.is_empty() {
            self.emit_change();
        }
        changed
    }

    pub fn set_sidebar(&mut self, patch: impl Into<SidebarPatch>) {
        self.store.set_sidebar(patch);
        self.emit_change();
    }

    pub fn set_status_window(&mut self, patch: impl Into<StatusWindowPatch>) {
        self.store.set_status_window(patch);
        self.emit_change();
    }

    pub fn set_settings_panel(&mut self, patch: impl Into<SettingsPanelPatch>) {
        self.store.set_settings_panel(patch);
        self.emit_change();
    }

    /// Set the command palette's size (`wall.palette size`).
    pub fn set_palette_size(&mut self, size: crate::dock::PanelSize) {
        self.store.set_palette_size(size);
        self.notify_changed();
    }

    pub fn set_help_panel(&mut self, patch: impl Into<HelpPanelPatch>) {
        self.store.set_help_panel(patch);
        self.emit_change();
    }

    pub fn set_fleet_panel(&mut self, patch: impl Into<crate::store::FleetPanelPlacementPatch>) {
        self.store.set_fleet_panel(patch);
        self.emit_change();
    }

    /// Open the right-click context menu on `target` at viewport-local pixel coordinates `at` (`wall.menu`).
    pub fn open_menu(&mut self, target: MenuTarget, at: Point) -> Result<(), String> {
        match &target {
            // A row in the sidebar is there for a hidden terminal too.
            MenuTarget::Terminal {
                id,
                part: crate::menu::TerminalPart::Row,
            } => {
                if !self.terminals.contains_key(id) {
                    return Err(format!("no terminal '{id}'"));
                }
            }
            MenuTarget::Terminal { id, .. } => {
                if !self.is_shown(id) {
                    return Err(if self.terminals.contains_key(id) {
                        format!("terminal '{id}' is hidden")
                    } else {
                        format!("no terminal '{id}'")
                    });
                }
            }
            MenuTarget::Group { id } => {
                if self.store.group(id).is_none() {
                    return Err(format!("no group '{id}'"));
                }
            }
            MenuTarget::Canvas { .. } | MenuTarget::Agent { .. } => {}
        }
        let client = self.camera.bounds().to_client(at);
        let world = self.camera.to_world(client);
        self.menu = Some(OpenMenu { target, at, world });
        self.emit_change();
        Ok(())
    }

    /// Close the open context menu, if any.
    pub fn close_menu(&mut self) {
        if self.menu.take().is_some() {
            self.emit_change();
        }
    }

    pub fn menu(&self) -> Option<&OpenMenu> {
        self.menu.as_ref()
    }

    fn prune_menu(&mut self) {
        let should_drop = match self.menu.as_ref().map(|m| &m.target) {
            // A row's menu outlives its terminal being hidden (its rows
            // change); a window's does not.
            Some(MenuTarget::Terminal {
                id,
                part: crate::menu::TerminalPart::Row,
            }) => !self.terminals.contains_key(id),
            Some(MenuTarget::Terminal { id, .. }) => !self.is_shown(id),
            Some(MenuTarget::Group { id }) => self.store.group(id).is_none(),
            Some(MenuTarget::Canvas { .. } | MenuTarget::Agent { .. }) | None => false,
        };
        if should_drop {
            self.menu = None;
        }
    }

    /// Current wall notice text, if any.
    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// Show a notice banner for `config.notice_ms` milliseconds starting at `now_ms`.
    pub fn notify(&mut self, text: impl Into<String>, now_ms: f64) {
        self.notice = Some(text.into());
        self.notice_expires_at_ms = Some(now_ms + self.config.notice_ms);
        self.emit_change();
    }

    /// Clear any active notice immediately.
    pub fn clear_notice(&mut self) {
        if self.notice.take().is_some() {
            self.notice_expires_at_ms = None;
            self.emit_change();
        }
    }

    /// Contents of the wall's middle-click selection clipboard.
    pub fn selection_clipboard(&self) -> &str {
        &self.selection_clipboard
    }

    /// Record a finished text selection from a terminal according to `config.copy_on_select`.
    pub fn selection_made(&mut self, text: &str) {
        if text.is_empty() || self.config.copy_on_select == CopyOnSelect::False {
            return;
        }
        self.selection_clipboard = text.to_owned();
        if self.config.copy_on_select == CopyOnSelect::Clipboard {
            self.effects.push(WallEffect::WriteClipboard {
                text: text.to_owned(),
            });
        }
    }

    /// Build a [`WallSnapshot`] of terminal, chrome, config, and notice state.
    /// Fullscreen and group summaries are populated by [`crate::wall::Wall::snapshot`]
    /// from [`crate::fullscreen::WallFullscreen`] and [`crate::groups::Groups`].
    pub fn snapshot(&self) -> WallSnapshot {
        let terminals = self
            .order
            .iter()
            .filter_map(|id| {
                let entry = self.terminals.get(id)?;
                Some(TerminalSnapshot {
                    id: id.clone(),
                    name: self.name_of(id),
                    named: self.store.name(id).is_some(),
                    attached: self.store.attached(id).map(str::to_owned),
                    cols: entry.cols,
                    rows: entry.rows,
                    durable_cols: entry.durable_cols,
                    durable_rows: entry.durable_rows,
                    preview: entry.preview.clone(),
                    hidden: self.store.hidden(id),
                    group: None,
                    selected: entry.has_selection,
                    conn_state: entry.conn_state.clone(),
                    generation: entry.conn_state.generation(),
                    role: entry.role,
                    owner: entry.owner.clone(),
                    last_writer: entry.last_writer.clone(),
                })
            })
            .collect();

        WallSnapshot {
            connected: self.connected,
            focused_id: self.focused_id.clone(),
            selection: self.selection.clone(),
            sidebar: self.store.sidebar().clone(),
            status_window: self.store.status_window().clone(),
            settings_panel: self.store.settings_panel().clone(),
            help_panel: self.store.help_panel().clone(),
            fullscreen: None,
            config: self.config.clone(),
            dialled: self.store.config().keys().cloned().collect(),
            menu: self.menu.clone(),
            notice: self.notice.clone(),
            terminals,
            groups: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::menu::TerminalPart;
    use crate::store::PanelSide;

    fn make_wall_with_storage(storage: MemoryStorage, scope: &str) -> WallModel {
        let store = WallStore::with_storage(Box::new(storage), scope);
        let camera = WallCamera::new(CameraPose::new(0.0, 0.0, 4.0), 1600.0, 1000.0);
        WallModel::new(
            store,
            camera,
            WallConfig::default(),
            CellGeometry::with_padding(1.0, 2.0, 0.3, 0.3),
        )
    }

    fn make_wall() -> WallModel {
        make_wall_with_storage(MemoryStorage::new(), "relay-9")
    }

    fn mount(wall: &mut WallModel, id: &str, cols: u32, rows: u32) {
        wall.mount_terminal_with_taken(
            TerminalSpec::new(id, cols, rows),
            term_cells::Modes::default(),
            None,
            true,
            None,
            None,
        );
    }

    #[test]
    fn config_persists_per_scope_resets_to_born_and_drops_invalid_stored_knobs() {
        let mem = MemoryStorage::new();
        let mut wall = make_wall_with_storage(mem.clone(), "relay-9");

        assert_eq!(
            wall.set_config("snap", "off").unwrap(),
            KnobValue::Bool(false)
        );
        assert_eq!(
            wall.set_config("snap", "on").unwrap(),
            KnobValue::Bool(true)
        );
        assert_eq!(
            wall.set_config("gridShow", "off").unwrap(),
            KnobValue::Bool(false)
        );
        assert_eq!(
            wall.set_config("background", "#203040").unwrap(),
            KnobValue::Text("#203040".to_owned())
        );
        assert!(wall.set_config("gridMinor", "-2").is_err());

        // Reload on same scope preserves dialled values; another scope stays on defaults.
        let mut reloaded = make_wall_with_storage(mem.clone(), "relay-9");
        assert!(reloaded.config().snap);
        assert!(!reloaded.config().grid_show);
        assert_eq!(reloaded.config().background, "#203040");
        assert_eq!(
            reloaded.snapshot().dialled,
            vec!["background", "gridShow", "snap"]
        );

        let other_scope = make_wall_with_storage(mem.clone(), "relay-10");
        assert_eq!(
            other_scope.config().background,
            WallConfig::default().background
        );

        // Resetting `background` restores born default and forgets it in the store.
        assert_eq!(
            reloaded.reset_config("background").unwrap(),
            KnobValue::Text(WallConfig::default().background)
        );
        assert!(!reloaded
            .snapshot()
            .dialled
            .contains(&"background".to_owned()));
        assert_eq!(
            make_wall_with_storage(mem.clone(), "relay-9")
                .config()
                .background,
            WallConfig::default().background
        );

        // Inject invalid remembered values (`gridMinor: 0` and unknown `gone: 1`): dropped at boot.
        let mut corrupt_store = WallStore::with_storage(Box::new(mem.clone()), "relay-bad");
        corrupt_store.set_config("gridMinor", serde_json::json!(0));
        corrupt_store.set_config("snap", serde_json::json!(false));
        corrupt_store.set_config("gone", serde_json::json!(1));

        let cleaned = make_wall_with_storage(mem.clone(), "relay-bad");
        assert_eq!(
            cleaned.config().grid_minor,
            WallConfig::default().grid_minor
        );
        assert!(!cleaned.config().snap);
        let rejected_keys: Vec<&str> = cleaned
            .rejected_dialled()
            .iter()
            .map(|(k, _)| k.as_str())
            .collect();
        assert_eq!(rejected_keys, vec!["gone", "gridMinor"]);

        let reloaded_clean = WallStore::with_storage(Box::new(mem), "relay-bad");
        assert_eq!(
            reloaded_clean.config().keys().cloned().collect::<Vec<_>>(),
            vec!["snap"]
        );
    }

    #[test]
    fn settings_panel_and_short_title_and_snapshot_reflect_wall_state() {
        let mem = MemoryStorage::new();
        let mut wall = make_wall_with_storage(mem.clone(), "relay-9");

        wall.set_settings_panel(SettingsPanelPatch {
            open: Some(true),
            side: Some(PanelSide::Right),
            collapsed: Some(vec!["groups".to_owned()]),
            ..Default::default()
        });
        let snap = wall.snapshot();
        assert!(snap.settings_panel.open);
        assert_eq!(snap.settings_panel.side, PanelSide::Right);
        assert_eq!(snap.settings_panel.collapsed, vec!["groups"]);

        let reloaded = make_wall_with_storage(mem, "relay-9");
        assert_eq!(reloaded.snapshot().settings_panel, snap.settings_panel);

        assert_eq!(short_title("user@laptop-2:~/dev/glyph3d "), "~/dev/glyph3d");
        assert_eq!(short_title("cargo test"), "cargo test");
    }

    #[test]
    fn placement_reuses_viewport_flow_until_camera_pans_and_respects_remembered_spots() {
        let mut wall = make_wall();
        wall.store_mut()
            .set_position("remembered", Point::new(500.0, -300.0));

        mount(&mut wall, "remembered", 80, 24);
        assert_eq!(
            wall.terminal("remembered").unwrap().position,
            Point::new(500.0, -300.0)
        );

        // Move camera back to origin and spawn two unpositioned terminals: second flows right of first.
        wall.camera_mut().set_pose(CameraPose::new(0.0, 0.0, 4.0));
        mount(&mut wall, "t1", 80, 24);
        let p1 = wall.terminal("t1").unwrap().position;
        let r1 = wall.terminal_rect("t1").unwrap();

        mount(&mut wall, "t2", 80, 24);
        let p2 = wall.terminal("t2").unwrap().position;
        let r2 = wall.terminal_rect("t2").unwrap();
        assert!(!r1.overlaps(&r2));
        assert!(
            p2.x > p1.x,
            "t2 ({p2:?}) should flow to the right of t1 ({p1:?})"
        );
        assert_eq!(p2.y, p1.y);

        // Panning far away resets the flow origin around the new camera centre.
        wall.camera_mut()
            .set_pose(CameraPose::new(2000.0, 1200.0, 4.0));
        mount(&mut wall, "t3", 80, 24);
        let p3 = wall.terminal("t3").unwrap().position;
        assert!((p3.x - 2000.0).abs() < 200.0);
        assert!((p3.y - 1200.0).abs() < 200.0);
    }

    #[test]
    fn frame_target_caps_line_height_and_notices_clipboard_and_menu_work() {
        let mut wall = make_wall();
        // Tiny 20x5 terminal in a huge 1600x1000 viewport: uncapped zoom would exceed FRAME_MAX_LINE_PX / stride.y = 14.0.
        mount(&mut wall, "tiny", 20, 5);
        wall.place_body("tiny", Point::new(0.0, 0.0));
        let target = wall.frame_target("tiny").unwrap();
        let max_zoom = FRAME_MAX_LINE_PX / wall.geometry().stride.y;
        assert!(
            (target.zoom - max_zoom).abs() < 1e-9,
            "expected zoom capped at {max_zoom}, got {}",
            target.zoom
        );

        // Notices expire at `now_ms + notice_ms`, and menu closes if its target hides.
        mount(&mut wall, "far", 20, 5);
        wall.open_menu(
            MenuTarget::Terminal {
                id: "far".to_owned(),
                part: TerminalPart::Body,
            },
            Point::new(200.0, 200.0),
        )
        .unwrap();
        assert!(wall.menu().is_some());
        wall.store_mut().set_hidden("far", true);
        wall.notify_changed();
        assert!(wall.menu().is_none());

        wall.notify("clipboard denied", 1_000.0);
        assert_eq!(wall.notice(), Some("clipboard denied"));
        wall.tick(0.016, 5_999.0, 1600.0, 1000.0);
        assert_eq!(wall.notice(), Some("clipboard denied"));
        wall.tick(0.016, 6_000.0, 1600.0, 1000.0);
        assert_eq!(wall.notice(), None);

        // Selection clipboard + WriteClipboard effect under `copyOnSelect = clipboard`.
        wall.set_config("copyOnSelect", "clipboard").unwrap();
        wall.drain_effects();
        wall.selection_made("hello wall");
        assert_eq!(wall.selection_clipboard(), "hello wall");
        assert!(wall.drain_effects().contains(&WallEffect::WriteClipboard {
            text: "hello wall".to_owned()
        }));
    }

    #[test]
    fn set_geometry_preserving_panels_resizes_terminals_and_emits_effects() {
        let mut wall = make_wall();
        mount(&mut wall, "t1", 100, 30);
        wall.drain_effects();
        let old_rect = wall.terminal_rect("t1").unwrap();

        // Doubling cell stride (e.g. fontSize 14 -> 28) halves cols & rows to keep panel footprint.
        let old_geom = wall.geometry();
        let bigger = CellGeometry {
            stride: Point::new(old_geom.stride.x * 2.0, old_geom.stride.y * 2.0),
            padding: old_geom.padding,
            scale_z: old_geom.scale_z,
        };
        wall.set_geometry_preserving_panels_for_groups(bigger, &HashSet::new());
        let t1 = wall.terminal("t1").unwrap();
        assert_eq!((t1.cols, t1.rows), (50, 15));
        let new_rect = wall.terminal_rect("t1").unwrap();
        assert!((new_rect.width() - old_rect.width()).abs() < 1e-6);
        assert!((new_rect.height() - old_rect.height()).abs() < 1e-6);
        let effects = wall.drain_effects();
        assert!(effects.contains(&WallEffect::ResizeTerminal {
            id: "t1".to_owned(),
            cols: 50,
            rows: 15,
            take: false,
        }));

        // Line-height increase (stride.y * 1.5, stride.x unchanged) keeps cols and trims rows.
        let taller = CellGeometry {
            stride: Point::new(old_geom.stride.x, old_geom.stride.y * 1.5),
            padding: old_geom.padding,
            scale_z: old_geom.scale_z,
        };
        wall.set_geometry_preserving_panels_for_groups(taller, &HashSet::new());
        let t1 = wall.terminal("t1").unwrap();
        assert_eq!((t1.cols, t1.rows), (100, 20));
    }

    #[test]
    fn take_resize_answer_is_three_way_and_clears_on_reject_or_demotion() {
        let mut wall = make_wall();
        mount(&mut wall, "t1", 80, 24);
        wall.drain_effects();

        // No pending ask -> Unsolicited.
        assert_eq!(
            wall.take_resize_answer("t1", 48, 28),
            ResizeAnswer::Unsolicited
        );

        // Two canvas asks in flight: older -> StaleAsk, foreign -> Unsolicited (keeping newest
        // ask alive), newest rounded -> MatchedNewest.
        wall.push_user_resize("t1", 100, 30);
        wall.push_user_resize("t1", 110, 34);
        wall.drain_effects();
        assert_eq!(
            wall.take_resize_answer("t1", 100, 30),
            ResizeAnswer::StaleAsk
        );
        assert_eq!(
            wall.take_resize_answer("t1", 48, 28),
            ResizeAnswer::Unsolicited
        );
        assert_eq!(
            wall.take_resize_answer("t1", 109, 34),
            ResizeAnswer::MatchedNewest {
                fullscreen: false,
                from_take: false,
            }
        );
        assert_eq!(wall.pending_resize("t1"), None);

        // Rejection (`not_owner`, `too_large`, `owned`) clears resize_asks immediately.
        for reason in [
            ResizeRejectReason::NotOwner,
            ResizeRejectReason::TooLarge,
            ResizeRejectReason::Owned(Some(PanelOwnerInfo {
                conn: 7,
                client: "rmuxai-input/handset".into(),
                transient: true,
            })),
        ] {
            wall.push_user_resize("t1", 120, 36);
            wall.drain_effects();
            assert_eq!(wall.pending_resize("t1"), Some((120, 36)));
            assert!(wall.reject_terminal_resize("t1", reason));
            assert_eq!(wall.pending_resize("t1"), None);
            assert_eq!(
                wall.take_resize_answer("t1", 120, 36),
                ResizeAnswer::Unsolicited
            );
        }

        // Demoting away from Own clears resize_asks immediately and rolls back unconfirmed sizes.
        wall.push_user_resize("t1", 130, 38);
        wall.drain_effects();
        assert_eq!(wall.pending_resize("t1"), Some((130, 38)));
        assert_eq!(wall.terminal("t1").unwrap().pty_size(), (130, 38));
        assert!(wall.set_terminal_role("t1", PanelRole::Attach));
        assert_eq!(wall.pending_resize("t1"), None);
        assert_eq!(wall.terminal("t1").unwrap().pty_size(), (110, 34));
        assert_eq!(wall.terminal("t1").unwrap().durable_size(), (110, 34));
    }

    #[test]
    fn rejected_optimistic_resize_rolls_back_and_opens_confirm_on_not_owner() {
        let mut wall = make_wall();
        mount(&mut wall, "t1", 104, 34);
        wall.set_terminal_role("t1", PanelRole::Own);
        // Simulate a foreign 48x28 take whose `EVENT owner` + `EVENT size` arrived before
        // `EVENT role attach` (e.g. a race or idle remote mux demotion).
        let peer = PanelOwnerInfo {
            conn: 4,
            client: "g3d".into(),
            transient: true,
        };
        wall.set_terminal_owner("t1", Some(peer.clone()));
        wall.set_terminal_pty_size_raw("t1", 48, 28);
        assert_eq!(wall.terminal("t1").unwrap().pty_size(), (48, 28));
        assert_eq!(wall.terminal("t1").unwrap().durable_size(), (104, 34));

        // User requests resize while role is still stale `Own`: optimistic resize mutates entry,
        // then `News::Role(Attach)` + `News::TakeRefused(NotOwner)` arrive in order.
        assert!(matches!(
            wall.push_user_resize("t1", 90, 30),
            UserResizeOutcome::Sent
        ));
        wall.drain_effects();
        assert_eq!(wall.terminal("t1").unwrap().pty_size(), (90, 30));

        assert!(wall.set_terminal_role("t1", PanelRole::Attach));
        assert!(wall.reject_terminal_resize("t1", ResizeRejectReason::NotOwner));

        // Both live PTY size (48x28) and durable canvas size (104x34) are restored cleanly,
        // and the symmetric 2-step confirmation card opens at the user's attempted 90x30 size.
        let t1 = wall.terminal("t1").unwrap();
        assert_eq!(t1.pty_size(), (48, 28));
        assert_eq!(t1.durable_size(), (104, 34));
        assert_eq!(t1.box_size(), (104, 34));
        let confirm = wall
            .pending_resize_confirm()
            .expect("not_owner refusal with active foreign owner must open confirm card");
        assert_eq!(confirm.terminal_id, "t1");
        assert_eq!((confirm.cols, confirm.rows), (90, 30));
        assert_eq!(confirm.owner, peer);
    }
}
