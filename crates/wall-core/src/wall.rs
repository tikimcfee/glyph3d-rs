//! The wall as one object (`wall/TerminalWall.js`), with no window, no renderer
//! and no daemon in it.
//!
//! [`Wall`] is the composition root of `wall-core`. It owns every rule subsystem
//! — [`WallModel`] (terminals, order, Z-stack, focus & history, camera, config,
//! store, effects), [`Groups`] (tile, freeform, and binary-split layouts),
//! [`WallFullscreen`] (single and group fullscreen, zoom/unzoom, text scaling,
//! reload adoption), [`WallNames`] (title bars and map labels), [`WallPointer`]
//! (drag/resize/pan/zoom/lasso/divider/pane/mouse/scroll state machine),
//! [`PressedKeys`] (chords and key encoding), per-terminal [`TerminalSelection`],
//! [`TermdStatus`], and [`CommandRouter`] with every `wall.*` and `terminal.*`
//! verb registered — and implements their host traits so the subsystems talk to
//! each other directly.
//!
//! ### Event and frame contract
//! 1. **Input in as plain data**: pointer down/move/up/cancel/double-click,
//!    wheel, pinch, context menu, keyboard ([`KeyEvent`]), paste text,
//!    clipboard replies, viewport size + scale factor, clock (`tick`), and
//!    terminal/daemon news (`terminal_appeared`, `terminal_resized`,
//!    `terminal_title`, `terminal_modes`, `terminal_ended`,
//!    `set_live_terminals`).
//! 2. **Side effects out**: drain [`Wall::drain_effects`] after input, ticks, or
//!    verbs and execute each [`WallEffect`] against the daemon, window, or OS
//!    clipboard.
//! 3. **Frame out**: call [`Wall::frame`] once per redraw to obtain a plain-data
//!    [`WallFrame`] in world units (and screen px for map labels and docked
//!    panels) describing everything to draw.
//! 4. **Screens stay with the caller**: gestures and verbs that read terminal
//!    text take a [`ScreenLookup`] reference and never copy [`term_cells::Screen`]
//!    into [`Wall`].

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::str::FromStr;

use serde_json::{json, Value};
use term_cells::{Modes, Screen};

use crate::agent_view::{self, AgentViewDims};
use crate::arrange::ArrangeBy;
use crate::bus::{
    agent_screen_id, attach_argv, bus_attachable, bus_hosts, find_bus_agent,
    find_departed_bus_agent, is_bus_target, local_bus_name, AgentsSnapshot,
};
use crate::camera::{CameraPose, ScreenBox, WallCamera};
use crate::chord::{self, is_link_open_mods, is_paste_chord};
use crate::commands::{
    self, AgentBulkExpandResult, AgentEarlierResult, AgentJumpResult, AgentOpenResult,
    AgentSideResult, AgentToggleEventResult, AttachOutcome, BusAgentEntry, BusHostGroup, BusView,
    ConfigSearchGroup, FullscreenStatus, GroupSummary, MenuTarget as CmdMenuTarget, PanelKind,
    PanelPatch, PanelPlacement, PointPayload, TerminalSummary, WallApi,
    WallSnapshot as CmdWallSnapshot,
};
use crate::config::{AgentSide, GroupLayout, WallConfig, WALL_CONFIG_KEYS};
use crate::conn::{
    client_display_label, role_is_owner, OwnerInfo, PanelConnState, PanelOwnerBadge,
    ResizeRejectReason, ResizeTakeConfirm, Role, WriterInfo,
};
use crate::dock::{dock_layout, DockLayout, DockSide, DockState, PanelSize, UiCovers};
use crate::fullscreen::{
    dock_state_from_store, EnterOptions, FullscreenArea, FullscreenConfig, FullscreenHost,
    FullscreenTerminal, TextStep, WallFullscreen, BACKDROP_OPACITY,
};
use crate::geom::{Point, Rect};
use crate::groups::{
    CreateGroupOptions, Group, GroupConfig, GroupDrag, Groups, PaneInset, SetLayoutOptions,
    SplitInsertDir, TerminalGeometry, TileMetrics, WallHost,
};
use crate::history::{Actor, LayoutHistory, LayoutProjection, TermLayout};
use crate::input::{Button, KeyEvent, Mods, Platform};
use crate::keymap::{self, FieldFocus, KeyContext, KeyDecision, PressedKeys, WallCommand};
use crate::labels::Leader;
use crate::layout::{
    cycle, hit_test, reading_order, union_rect, Edges, GridSize, HitPart, HitTarget, ReadingItem,
    Size, BAR_ROOM, DEFAULT_FIT_MARGIN, FULLSCREEN_Z,
};
use crate::links::{is_allowed_url_scheme, link_at_cell, HoveredLink, ScreenView};
use crate::menu::{self, ContextDecision, ContextEvent, MenuTarget, TerminalPart, Verdict};
use crate::model::{
    CellGeometry, GroupSnapshot, LandedAs, MemoryStorage, OpenMenu, ResizeSettle, SplitAxis,
    TerminalEntry, TerminalSpec, UserResizeOutcome, WallEffect, WallModel, WallSnapshot,
    EDGE_GRAB_PX, FIT_ALL_MARGIN, FRAME_MAX_LINE_PX,
};
use crate::mouse::MouseTracking;
use crate::names::{self, NamedTerminal, NamesFrame, TitleBarModel, WallNames, GROUP_HEADER_STYLE};
use crate::pointer::{
    CanvasHit, CellPoint, CursorIcon, DropPreview, FullscreenState as PointerFullscreenState,
    PointerConfig, PointerEvent, PointerHost, SelectionMode, SplitEdge, TerminalMouseEvent,
    WallPointer, WheelEvent, ZoomKeys, DRAG_SLOP_PX,
};
use crate::router::{CommandInput, CommandMeta, CommandReply, CommandRouter, RegisterMeta};
use crate::selection::TerminalSelection;
use crate::settings::{KnobInput, KnobValue};
use crate::sidebar::{AgentStatus, SidebarMode};
use crate::snap::{grid_levels, snap_step, snap_to, GridLevels, GridSpec};
use crate::split::{self, Direction, PaneMap};
use crate::status::{self, StatusNotice, TermdStatus};
use crate::store::{
    AgentViewState, FullscreenMode, FullscreenState, HelpPanelPatch, HelpPanelState,
    SettingsPanelPatch, SettingsPanelState, SidebarPatch, SidebarState, StatusWindowPatch,
    StatusWindowState, WallGroup, WallStore,
};
use crate::strips::StripDir;

/// The column count taken for a terminal whose screen has not arrived yet
/// (`session::NEW_COLS`). A NEW terminal's size is the `newTerminalSize` knob
/// ([`crate::config::NEW_TERMINAL_SIZE_DEFAULT`], the same 100x30).
pub const DEFAULT_SPAWN_COLS: u32 = 100;
/// The row count taken for a terminal whose screen has not arrived yet
/// (`session::NEW_ROWS`).
pub const DEFAULT_SPAWN_ROWS: u32 = 30;
/// Default logical viewport width when none has been reported yet.
pub const DEFAULT_VIEWPORT_W: f64 = 1400.0;
/// Default logical viewport height when none has been reported yet.
pub const DEFAULT_VIEWPORT_H: f64 = 900.0;
/// Fallback unit width per character used to size title bars and group headers
/// when the window does not supply a measured font advance (`advance / line_height`).
pub const DEFAULT_TITLE_CHAR_UNIT_WIDTH: f64 = 0.6;
/// World Z offset for the fullscreen backdrop, just beneath `FULLSCREEN_Z`.
const FULLSCREEN_BACKDROP_Z: f64 = FULLSCREEN_Z - 1.0;

// ── Screen lookup seam ───────────────────────────────────────────────────────

/// Read-only lookup for live [`Screen`] instances owned by the caller.
///
/// [`Wall`] never copies terminal screens; callers hand a lookup to gestures or
/// verbs that inspect cell text (text selection drag, double/triple-click, copy).
pub trait ScreenLookup {
    fn screen(&self, id: &str) -> Option<&Screen>;

    /// Optional [`ScreenView`] providing `OSC 8` hyperlinks alongside [`Self::screen`].
    /// Defaults to forwarding [`Self::screen`] (`term_cells::Screen` implements [`ScreenView`]).
    fn screen_view(&self, id: &str) -> Option<&dyn ScreenView> {
        self.screen(id).map(|s| s as &dyn ScreenView)
    }
}

/// Empty [`ScreenLookup`] returning `None` for every terminal id.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoScreens;

impl ScreenLookup for NoScreens {
    fn screen(&self, _id: &str) -> Option<&Screen> {
        None
    }
}

impl<T: ScreenLookup + ?Sized> ScreenLookup for &T {
    fn screen(&self, id: &str) -> Option<&Screen> {
        (**self).screen(id)
    }

    fn screen_view(&self, id: &str) -> Option<&dyn ScreenView> {
        (**self).screen_view(id)
    }
}

/// Closure adapter implementing [`ScreenLookup`] without copying screens.
pub struct FnScreenLookup<'a, F> {
    f: F,
    _marker: std::marker::PhantomData<&'a Screen>,
}

/// Wrap a lookup closure `Fn(&str) -> Option<&Screen>` as a [`ScreenLookup`].
pub fn screen_lookup<'a, F>(f: F) -> FnScreenLookup<'a, F>
where
    F: Fn(&str) -> Option<&'a Screen>,
{
    FnScreenLookup {
        f,
        _marker: std::marker::PhantomData,
    }
}

impl<'a, F> ScreenLookup for FnScreenLookup<'a, F>
where
    F: Fn(&str) -> Option<&'a Screen>,
{
    fn screen(&self, id: &str) -> Option<&Screen> {
        (self.f)(id)
    }
}

impl ScreenLookup for HashMap<String, Screen> {
    fn screen(&self, id: &str) -> Option<&Screen> {
        self.get(id)
    }
}

impl ScreenLookup for BTreeMap<String, Screen> {
    fn screen(&self, id: &str) -> Option<&Screen> {
        self.get(id)
    }
}

// ── Construction options & terminal news ─────────────────────────────────────

/// Measured monospace character advances supplied by the host renderer for
/// sizing title bars, group headers, and map-label pills without coupling
/// `wall-core` to a font rasterizer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CharWidths {
    /// Character advance divided by line height (`advance / line_height`), used
    /// to size terminal title bars and group headers (default `0.6`).
    pub title_unit_width: f64,
    /// Character advance in logical CSS pixels at the `12 px` map-label font
    /// size, used to size map-label pills (default `7.2`, matching `MapLabels.js`).
    pub map_label_char_px: f64,
}

impl Default for CharWidths {
    fn default() -> Self {
        Self {
            title_unit_width: DEFAULT_TITLE_CHAR_UNIT_WIDTH,
            map_label_char_px: names::DEFAULT_MAP_LABEL_CHAR_PX,
        }
    }
}

impl CharWidths {
    /// Construct from explicit `(title_unit_width, map_label_char_px)` measurements.
    pub const fn new(title_unit_width: f64, map_label_char_px: f64) -> Self {
        Self {
            title_unit_width,
            map_label_char_px,
        }
    }

    /// Construct from a monospace font's `advance / line_height` ratio, deriving
    /// `map_label_char_px = unit_width * 12.0` (the default `12 px` map-label font).
    pub const fn from_unit_width(unit_width: f64) -> Self {
        Self {
            title_unit_width: unit_width,
            map_label_char_px: unit_width * 12.0,
        }
    }

    fn sanitized(self) -> Self {
        let defaults = Self::default();
        Self {
            title_unit_width: if self.title_unit_width.is_finite() && self.title_unit_width > 0.0 {
                self.title_unit_width
            } else {
                defaults.title_unit_width
            },
            map_label_char_px: if self.map_label_char_px.is_finite() && self.map_label_char_px > 0.0
            {
                self.map_label_char_px
            } else {
                defaults.map_label_char_px
            },
        }
    }
}

/// Construction parameters for [`Wall`].
#[derive(Clone, Debug)]
pub struct WallOptions {
    /// Base configuration before persisted dialled overrides from [`WallStore`].
    pub born_config: WallConfig,
    /// Cell advance stride, panel padding, and depth scale in world units.
    pub geometry: CellGeometry,
    /// Measured monospace character advances for title bars, group headers, and map labels.
    pub char_widths: CharWidths,
    /// Host platform conventions (chord key, block-select modifier, copy/paste chords).
    pub platform: Platform,
    /// Initial logical viewport dimensions in px.
    pub viewport: Size,
    /// Initial display scale factor (physical px per logical px).
    pub scale_factor: f64,
    /// `g3d-termd` namespace name carried by [`TermdStatus`].
    pub namespace: String,
    /// Initial camera pose before any framing occurs.
    pub initial_camera: CameraPose,
}

impl Default for WallOptions {
    fn default() -> Self {
        Self {
            born_config: WallConfig::default(),
            geometry: CellGeometry::default(),
            char_widths: CharWidths::default(),
            platform: Platform::host(),
            viewport: Size::new(DEFAULT_VIEWPORT_W, DEFAULT_VIEWPORT_H),
            scale_factor: 1.0,
            namespace: "rs-wall".to_owned(),
            initial_camera: CameraPose::new(0.0, 0.0, 20.0),
        }
    }
}

/// Atomic `EVENT state` update applied by [`Wall::terminal_state_updated`].
#[derive(Clone, Debug)]
pub struct TerminalStateUpdate<'a> {
    pub role: Role,
    pub owner: Option<OwnerInfo>,
    pub last_writer: Option<WriterInfo>,
    pub cols: u32,
    pub rows: u32,
    pub title: Option<&'a str>,
    pub modes: Option<Modes>,
}

/// News that a terminal session has appeared on the daemon (`terminal_appeared`).
#[derive(Clone, Debug, PartialEq)]
pub struct TerminalAppeared {
    pub id: String,
    pub cols: u32,
    pub rows: u32,
    /// Optional durable canvas box size when distinct from the initial live PTY grid.
    pub durable_size: Option<(u32, u32)>,
    pub title: String,
    pub modes: Modes,
    /// Initial connection lifecycle state (defaults to [`PanelConnState::Live`]).
    pub conn_state: PanelConnState,
    /// Subscription ownership role (defaults to [`Role::Own`]).
    pub role: Role,
    /// Initial active PTY owner from `g3d-termd` (`None` when vacant/unknown).
    pub owner: Option<OwnerInfo>,
    /// Initial most recent interactive writer from `g3d-termd`.
    pub last_writer: Option<WriterInfo>,
    /// `false` for a newly appeared terminal; `true` for a pre-existing session adopted on
    /// connect or restart (restores its saved spot and fullscreen state).
    pub adopted: bool,
    /// The [`WallEffect::SpawnTerminal`] / [`WallEffect::ReattachTerminal`] request this
    /// terminal answers ([`TerminalAppeared::answering`]): it takes that request's placement,
    /// split, attach target and focus. `None` for a terminal nobody here asked for, which
    /// joins the wall where it lands and never takes another request's place.
    pub request: Option<u64>,
}

impl TerminalAppeared {
    /// A terminal newly appeared on the daemon. Answering a [`WallEffect::SpawnTerminal`] or
    /// [`WallEffect::ReattachTerminal`], chain [`TerminalAppeared::answering`] with its
    /// `request`; without it the terminal is one nobody here asked for.
    pub fn new(id: impl Into<String>, cols: u32, rows: u32) -> Self {
        Self {
            id: id.into(),
            cols,
            rows,
            durable_size: None,
            title: String::new(),
            modes: Modes::default(),
            conn_state: PanelConnState::default(),
            role: Role::Own,
            owner: None,
            last_writer: None,
            adopted: false,
            request: None,
        }
    }

    /// The terminal the host started for spawn request `request`.
    pub fn answering(mut self, request: u64) -> Self {
        self.request = Some(request);
        self
    }

    /// A pre-existing terminal adopted on daemon connect / restart.
    pub fn adopted(id: impl Into<String>, cols: u32, rows: u32) -> Self {
        Self {
            adopted: true,
            ..Self::new(id, cols, rows)
        }
    }

    pub fn with_durable_size(mut self, cols: u32, rows: u32) -> Self {
        self.durable_size = Some((cols, rows));
        self
    }

    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = title.into();
        self
    }

    pub fn with_modes(mut self, modes: Modes) -> Self {
        self.modes = modes;
        self
    }

    pub fn with_conn_state(mut self, conn_state: PanelConnState) -> Self {
        self.conn_state = conn_state;
        self
    }

    pub fn with_role(mut self, role: Role) -> Self {
        self.role = role;
        self
    }

    pub fn with_owner(mut self, owner: Option<OwnerInfo>) -> Self {
        self.owner = owner;
        self
    }

    pub fn with_last_writer(mut self, last_writer: Option<WriterInfo>) -> Self {
        self.last_writer = last_writer;
        self
    }
}

/// Plain-data summary of how one terminal's [`Screen`] changed on an emulator
/// fill (mirrors `glyph_vt::FillDelta` without coupling `wall-core` to
/// `glyph-vt`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScreenFillDelta<'a> {
    /// Whether the terminal grid resized since the previous fill.
    pub resized: bool,
    /// Number of rows scrolled off row `0` since the previous fill.
    pub scrolled_top: u32,
    /// Whether scrolling was confined to margins (`DECSTBM` / `DECSLRM`) rather
    /// than shifting the whole screen upward.
    pub within_margins: bool,
    /// Per-row half-open column ranges `(lo, hi)` rewritten in place (`lo >= hi`
    /// or omitted trailing rows mean unchanged).
    pub rewritten_cols: &'a [(u16, u16)],
}

/// Extract the last non-blank line from `screen`, trimmed at both ends, into
/// `buf` (reusing `buf`'s capacity so unchanged screens do zero allocation).
fn extract_preview_into(screen: &Screen, buf: &mut String) {
    buf.clear();
    for r in (0..screen.rows).rev() {
        let row = screen.row(r);
        let mut has_non_space = false;
        for cell in row {
            if cell.width == 0 || cell.content == 0 {
                continue;
            }
            if cell.content < term_cells::CLUSTER_BASE {
                if let Some(ch) = char::from_u32(cell.content) {
                    if !ch.is_whitespace() {
                        has_non_space = true;
                        break;
                    }
                }
            } else if !screen.content_str(cell).trim().is_empty() {
                has_non_space = true;
                break;
            }
        }
        if !has_non_space {
            continue;
        }
        for cell in row {
            if cell.width == 0 {
                continue;
            }
            if cell.content == 0 {
                buf.push(' ');
            } else {
                buf.push_str(&screen.content_str(cell));
            }
        }
        let trimmed = buf.trim();
        let start = trimmed.as_ptr() as usize - buf.as_ptr() as usize;
        let len = trimmed.len();
        if start > 0 {
            buf.drain(..start);
        }
        buf.truncate(len);
        return;
    }
}

/// Extract the last non-blank line from `screen` for sidebar/palette previews.
pub fn preview_from_screen(screen: &Screen) -> String {
    let mut buf = String::new();
    extract_preview_into(screen, &mut buf);
    buf
}

// ── Plain-data frame description (`WallFrame`) ───────────────────────────────

/// Drafting-paper background and grid parameters for one frame.
#[derive(Clone, Debug, PartialEq)]
pub struct PaperFrame {
    pub background: String,
    pub grid_show: bool,
    pub grid: GridSpec,
    pub levels: GridLevels,
    pub line_px: f64,
    pub minor_color: String,
    pub major_color: String,
}

/// Terminal border visual flags (`BORDER_FLAGS` in JS).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BorderState {
    pub edge: bool,
    pub focused: bool,
    pub hovered: bool,
}

/// Highlighted text selection cell span inside one terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextSelectionFrame {
    pub r0: usize,
    pub c0: usize,
    pub r1: usize,
    pub c1: usize,
    pub block: bool,
    pub background: String,
    pub foreground: String,
}

/// One shown terminal to draw on the canvas.
#[derive(Clone, Debug, PartialEq)]
pub struct TerminalFrame {
    pub id: String,
    /// Top-left corner of cell `(0, 0)` in world units (+X right, +Y up).
    pub cell_origin: Point,
    /// World-space rectangle of the terminal's body panel (visual box cells + padding).
    pub body_rect: Rect,
    /// Live PTY columns (`pty_cols`).
    pub cols: u32,
    /// Live PTY rows (`pty_rows`).
    pub rows: u32,
    /// Live PTY columns (same as `cols`, named explicitly for multi-viewer callers).
    pub pty_cols: u32,
    /// Live PTY rows (same as `rows`, named explicitly for multi-viewer callers).
    pub pty_rows: u32,
    /// Durable canvas box columns (canvas footprint & `wall-history`).
    pub durable_cols: u32,
    /// Durable canvas box rows (canvas footprint & `wall-history`).
    pub durable_rows: u32,
    /// Active visual panel box columns (`durable_cols` on canvas, fullscreen width in fullscreen).
    pub box_cols: u32,
    /// Active visual panel box rows (`durable_rows` on canvas, fullscreen height in fullscreen).
    pub box_rows: u32,
    /// Per-terminal user scale factor (`1.0` default).
    pub scale: f64,
    /// Uniform scale ratio fitting `(pty_cols, pty_rows)` inside `(box_cols, box_rows)`.
    pub fit_ratio: f64,
    pub z: f64,
    pub focused: bool,
    pub hovered: bool,
    pub selected: bool,
    pub border: BorderState,
    /// Live rmuxai status of the agent this terminal runs or is attached to, for its border:
    /// `None` unless the panel is live and the bus feed is fresh (the title bar keeps naming a
    /// stale status). [`AgentStatus::shows_border`] picks the ones drawn as a border.
    pub agent_status: Option<AgentStatus>,
    pub text_selection: Option<TextSelectionFrame>,
    /// Active link span under the pointer when the link-open modifier (`⌘` / `Ctrl`) is held.
    pub hovered_link: Option<HoveredLink>,
    pub fullscreen: bool,
    /// Fill fraction (`0.0..=1.0`) while hold-to-close is active on this terminal.
    pub close_hold_progress: Option<f64>,
    /// Per-panel connection lifecycle state (`Live`, `Reconnecting`, `Lost`, `Ended`).
    pub conn_state: PanelConnState,
    /// Subscription ownership role (`Own`, `Attach`, `Watch`).
    pub role: Role,
    /// Active PTY owner metadata from `g3d-termd` (`None` when vacant/unknown).
    pub owner: Option<OwnerInfo>,
    /// Most recent interactive writer metadata from `g3d-termd`.
    pub last_writer: Option<WriterInfo>,
    /// Active 2-step `"Owned by <device> · Take & resize?"` prompt targeting this panel, if any.
    pub resize_confirm: Option<ResizeTakeConfirm>,
}

impl TerminalFrame {
    /// Effective per-terminal render scale (`scale * fit_ratio`) applied to the live PTY grid.
    pub fn render_scale(&self) -> f64 {
        self.scale * self.fit_ratio
    }

    /// Whether the live PTY grid differs from the visual panel box and renders scaled/letterboxed.
    pub const fn is_letterboxed(&self) -> bool {
        self.pty_cols != self.box_cols || self.pty_rows != self.box_rows
    }
}

/// One terminal title bar in world space.
#[derive(Clone, Debug, PartialEq)]
pub struct TitleBarFrame {
    pub terminal_id: String,
    pub rect: Rect,
    /// Resolved display name without any `" · <status>"` agent suffix.
    pub name: String,
    /// Full display text (`name`, or `"<name> · <status>"` when a status pill applies).
    pub text: String,
    /// Attached rmuxai agent target (`name` or `name@host`) from the store, if any.
    pub attached_agent: Option<String>,
    /// Live rmuxai agent status when attached and present in the bus snapshot.
    pub agent_status: Option<AgentStatus>,
    /// Per-panel connection lifecycle state (`Live`, `Reconnecting`, `Lost`, `Ended`).
    pub conn_state: PanelConnState,
    /// Subscription ownership role (`Own`, `Attach`, `Watch`).
    pub role: Role,
    /// Active PTY owner metadata from `g3d-termd` (`None` when vacant/unknown).
    pub owner: Option<OwnerInfo>,
    /// Compact non-owner ownership badge (`"48×28 · device"` / `"127×40 · read-only"`), present
    /// when another device holds a live panel's size, or it is read-only ([`PanelOwnerBadge::for_panel`]).
    pub owner_badge: Option<PanelOwnerBadge>,
    /// `false` when the terminal's name has been handed off to its map label.
    pub text_visible: bool,
    pub text_left: f64,
    pub text_height: f64,
    pub text_px: f64,
    pub fill_color: u32,
    pub text_color: u32,
    pub z: f64,
    pub focused: bool,
    pub hovered: bool,
}

/// One group backdrop frame and header bar in world space.
#[derive(Clone, Debug, PartialEq)]
pub struct GroupFrame {
    pub id: String,
    pub name: String,
    pub layout: GroupLayout,
    pub frame_rect: Rect,
    pub header_rect: Rect,
    pub text_left: f64,
    pub text_height: f64,
    pub text_px: f64,
    pub fill_color: u32,
    pub text_color: u32,
    pub z: f64,
    pub focused: bool,
    pub hovered: bool,
    /// How many groups hold it (0 when it is not nested).
    pub level: usize,
    /// A team group's members' open tasks, as chips in its header
    /// ([`crate::team_chips`]); empty for any other group, and for a `tabs`
    /// column, whose header holds its tabs.
    pub chips: Vec<crate::team_chips::TeamChip>,
    /// A `tabs` column's tabs, one per member, in its header; empty for a
    /// stack.
    pub tabs: Vec<crate::team_chips::ColumnTab>,
}

/// World-space selection outline around a selected terminal.
#[derive(Clone, Debug, PartialEq)]
pub struct SelectionOutline {
    pub terminal_id: String,
    pub rect: Rect,
    pub z: f64,
}

/// Screen-space map label and optional leader line for a zoomed-out terminal.
#[derive(Clone, Debug, PartialEq)]
pub struct MapLabelFrame {
    pub terminal_id: String,
    /// Resolved display name without any `" · <status>"` agent suffix.
    pub name: String,
    /// Full display text (`name`, or `"<name> · <status>"` when `agent_status` is `Some`).
    pub text: String,
    /// Attached rmuxai agent target (`name` or `name@host`) from the store, if any.
    pub attached_agent: Option<String>,
    /// Live rmuxai agent status when attached and present in the bus snapshot.
    pub agent_status: Option<AgentStatus>,
    pub focused: bool,
    pub hovered: bool,
    pub label_box: ScreenBox,
    pub target: ScreenBox,
    pub leader: Option<Leader>,
}

/// Backdrop covering the canvas behind the elevated fullscreen target.
#[derive(Clone, Debug, PartialEq)]
pub struct FullscreenBackdrop {
    pub mode: FullscreenMode,
    pub target: String,
    pub area: FullscreenArea,
    pub background: String,
    /// Veil alpha (`BACKDROP_OPACITY = 0.9` in `WallFullscreen.js`).
    pub opacity: f64,
    /// World-space cutout rectangles left uncovered around the active fullscreen
    /// pane(s), mirroring `WallFullscreen._cutoutBoxes`.
    pub cutouts: Vec<Rect>,
    pub z: f64,
}

/// Chrome panel open/dock states and computed pixel offsets.
#[derive(Clone, Debug, PartialEq)]
pub struct PanelsFrame {
    pub sidebar: SidebarState,
    pub fleet_panel: crate::store::FleetPanelPlacement,
    pub status_window: StatusWindowState,
    pub settings_panel: SettingsPanelState,
    pub help_panel: HelpPanelState,
    pub dock: DockLayout,
    /// The command palette's size (the floating half; it has no docked form).
    pub palette: PanelSize,
}

/// One relationship drawn between two terminals on the wall (`wall.graph`).
#[derive(Clone, Debug, PartialEq)]
pub struct GraphEdgeFrame {
    pub kind: crate::graph::EdgeKind,
    /// The nodes it runs between (`name@host`, or a terminal id).
    pub from: String,
    pub to: String,
    pub from_terminal: String,
    pub to_terminal: String,
    /// The two windows in world units, title bars included.
    pub from_rect: Rect,
    pub to_rect: Rect,
    /// Just under the nearer-back of the two windows, so it passes beneath both.
    pub z: f64,
    /// Messages sent (1 for spawn and link).
    pub count: u32,
    /// A link's label, or the last message's start.
    pub label: Option<String>,
    /// Its curve in world units, from `from`'s window to `to`'s, routed
    /// through the group frames between them ([`crate::bundle`]).
    pub points: Vec<Point>,
    /// Drawn faint: the history of messages sent (`messageHistory`).
    pub faint: bool,
    /// A tie line being drawn crosses it: drawn lit.
    pub lit: bool,
}

/// The tie line being drawn across wires (an Option-Shift drag), and what
/// letting go would do.
#[derive(Clone, Debug, PartialEq)]
pub struct TieLineFrame {
    pub from: Point,
    pub to: Point,
    pub would: crate::clips::CutPreview,
}

/// A clip on the graph's wires, as drawn this frame (`wall.clip.*`).
#[derive(Clone, Debug, PartialEq)]
pub struct ClipFrame {
    pub bar: crate::clips::ClipBar,
    /// Just over the wires it holds.
    pub z: f64,
}

/// A tie mark along a run two clips share, as drawn this frame.
#[derive(Clone, Debug, PartialEq)]
pub struct TieMarkFrame {
    pub mark: crate::clips::TieMark,
    pub z: f64,
}

/// One message travelling from the terminal that sent it to the one it was
/// sent to (edges v2): where it is this frame, as data.
#[derive(Clone, Debug, PartialEq)]
pub struct MessageFlightFrame {
    /// The nodes it runs between (`name@host`, or a terminal id).
    pub from: String,
    pub to: String,
    pub from_terminal: String,
    pub to_terminal: String,
    /// The whole route, as a message edge between the two would be drawn.
    pub points: Vec<Point>,
    /// How far along, `0.0` at the sender to `1.0` at the receiver.
    pub progress: f64,
    /// `1.0` while it travels, fading to `0.0` once it has arrived.
    pub alpha: f64,
    /// Where the message is.
    pub head: Point,
    /// The stretch of the route just behind it, its trail.
    pub trail: Vec<Point>,
    pub z: f64,
    /// The start of the message.
    pub preview: String,
}

/// Complete plain-data description of one rendered frame of the wall.
#[derive(Clone, Debug, PartialEq)]
pub struct WallFrame {
    pub camera: CameraPose,
    pub viewport: Size,
    pub scale_factor: f64,
    /// Something moves every frame (the camera, a glide, a fullscreen settle,
    /// a close hold): the host draws at the display's rate.
    pub animating: bool,
    /// Corner radius of terminals, their title bars and the panels, in CSS
    /// px (the `cornerRadius` knob; `0` = square).
    pub corner_radius: f64,
    pub paper: PaperFrame,
    pub terminals: Vec<TerminalFrame>,
    pub title_bars: Vec<TitleBarFrame>,
    pub groups: Vec<GroupFrame>,
    pub selection_outlines: Vec<SelectionOutline>,
    /// Active lasso polygon in world units while Shift-dragging.
    pub lasso: Option<Vec<Point>>,
    /// Active tile/pane drop preview outline in world units (`ok = false` draws red dashed).
    pub drop_preview: Option<DropPreview>,
    pub map_labels: Vec<MapLabelFrame>,
    pub fullscreen_backdrop: Option<FullscreenBackdrop>,
    /// Transient amber wall notice (e.g. fullscreen reload reminder or clipboard hint).
    pub notice: Option<String>,
    /// Daemon outage / compatibility banner computed via [`crate::status::notice_for`]
    /// (`tone` is `Amber` for `Restarting` or `Red` for `Lost` / `Lacks` / `Unreachable` /
    /// `Failed`; `dismiss` is `true` for the sticky `Lost` latch).
    pub status_notice: Option<StatusNotice>,
    pub menu: Option<OpenMenu>,
    pub palette_open: bool,
    pub panels: PanelsFrame,
    /// The relationships drawn between terminals (`wall.graph`); empty when hidden.
    pub graph_edges: Vec<GraphEdgeFrame>,
    /// The messages in flight between terminals; empty when the graph is hidden.
    pub message_flights: Vec<MessageFlightFrame>,
    /// The clips on the wires, and the tie marks along the runs they share.
    pub clips: Vec<ClipFrame>,
    pub tie_marks: Vec<TieMarkFrame>,
    /// The tie line being drawn, if one is.
    pub tie_line: Option<TieLineFrame>,
    /// Active 2-step `"Owned by <device> · Take & resize?"` prompt, if any.
    pub resize_confirm: Option<ResizeTakeConfirm>,
}

/// The graph as drawn this frame ([`WallFrame::graph_edges`] and the rest).
#[derive(Clone, Debug, Default)]
struct GraphFrames {
    edges: Vec<GraphEdgeFrame>,
    flights: Vec<MessageFlightFrame>,
    clips: Vec<ClipFrame>,
    ties: Vec<TieMarkFrame>,
}

/// How much of its route a message's trail covers behind it.
const FLIGHT_TRAIL: f64 = 0.18;

// ── Internal pending state ───────────────────────────────────────────────────

#[derive(Clone, Debug)]
struct PendingSpawn {
    window_top_left: Option<Point>,
    zoom_when_asked: f64,
    split: Option<(String, SplitInsertDir)>,
    attach_target: Option<String>,
    /// Open the terminal's Agent View when it arrives (`wall.attach <target> view`).
    open_agent_view: bool,
    /// Focus and frame the terminal when it arrives: true for whatever a person asked for,
    /// false for a remote agent's terminal the fleet attaches on its own
    /// ([`Wall::auto_attach_terminal`]), which joins the wall where it lands.
    take_focus: bool,
    /// How it meets the rows when it lands ([`WallCore::place_on_rows`]).
    rows: SpawnRows,
}

/// How a terminal a person asked for meets the rows (`crate::strips`) when it lands.
#[derive(Clone, Debug, PartialEq)]
enum SpawnRows {
    /// The rows' own rule: right of the focused unit, of its spawner's, or at its
    /// row's end.
    Auto,
    /// Asked for at a point: it floats there, off the rows.
    Float,
    /// Right of this terminal's unit, on that unit's row.
    RightOf(String),
}

/// An agent a person started from the wall, waiting for its terminal ([`WallCore::agent_new`]).
#[derive(Clone, Debug)]
struct ExpectedAgent {
    /// The terminal id its host gives it.
    id: String,
    pending: PendingSpawn,
    /// What had focus when it was asked for: it takes focus on arrival only if that still has.
    focused_when_asked: Option<String>,
    /// The form it was started from, given back to the person if the bus refuses it.
    form: Option<crate::new_agent::AgentForm>,
}

#[derive(Clone, Debug)]
struct CloseHold {
    terminal_id: String,
    started_ms: f64,
}

/// The graph's edges and flights between two terminals, as of one generation.
#[derive(Clone, Debug)]
struct GraphCache {
    key: (u64, u64, u64),
    edges: Vec<crate::graph::GraphEdge>,
    flights: Vec<crate::graph::Flight>,
}

/// What team chips read, once per change: the teams the graph plans, the
/// agent each terminal shows, every owner's open tasks (owners and agents
/// qualified alike), and whether the work is stale.
#[derive(Debug)]
struct TeamWork {
    plans: Vec<crate::teams::TeamPlan>,
    agent_of: HashMap<String, String>,
    open: BTreeMap<String, Vec<crate::team_chips::ChipTask>>,
    host: String,
    stale: bool,
}

/// [`TeamWork`] as of `(bus_gen, model generation, graph_gen)`.
type TeamWorkCache = ((u64, u64, u64), Option<std::sync::Arc<TeamWork>>);

/// How far past the viewport (as a share of its size) a team's header still
/// keeps the tasks wanted once wanted: a pan across the edge does not flip it.
const TEAM_WANT_MARGIN: f64 = 0.5;

// ── WallCore: everything inside CommandRouter<WallCore> ──────────────────────

/// What the rows' layout hangs on ([`WallCore::strips_key`]): the rows, and each shown
/// unit's id and size in whole world units at [`WallCore::arrange_zoom`].
type StripsKey = (crate::strips::StripsState, Vec<(String, i64, i64)>);

/// One unit ([`WallCore::units`]): a top-level group (a column) or a terminal in no
/// group, its shown terminals in pane order, and its outer box.
#[derive(Clone, Debug)]
struct WallUnit {
    id: String,
    group: bool,
    members: Vec<String>,
    rect: Rect,
}

/// How far in from the view's edges (beside the UI) [`WallCore::reveal`] keeps what it
/// brings into view, in px.
const REVEAL_MARGIN_PX: f64 = 24.0;

/// The reading zoom: a terminal line at [`FRAME_MAX_LINE_PX`] on screen. Rows and desktops
/// are laid out at it, and entering a desktop frames it at it.
pub(crate) fn reading_zoom(model: &WallModel) -> f64 {
    let line = model.geometry().stride.y;
    if line > 0.0 {
        FRAME_MAX_LINE_PX / line
    } else {
        1.0
    }
}

/// What of the viewport docked panels and the kit's UI (`ui_covers`) cover, px.
pub(crate) fn dock_edges_of(model: &WallModel, ui_covers: UiCovers) -> UiCovers {
    let docked = dock_layout(&dock_state_from_store(model.store())).edges;
    let covers = ui_covers.sanitized();
    UiCovers {
        left: docked.left.max(covers.left),
        right: docked.right.max(covers.right),
        top: covers.top,
        bottom: covers.bottom,
    }
}

/// The `deskCentering` knob as a [`crate::desktop::Centering`] (`never`, `always`,
/// `on-overflow`; anything else is `never`).
fn desk_centering(knob: &str) -> crate::desktop::Centering {
    match knob {
        "always" => crate::desktop::Centering::Always,
        "on-overflow" => crate::desktop::Centering::OnOverflow,
        _ => crate::desktop::Centering::Never,
    }
}

/// How wide the insert hint is drawn while a unit is dragged along the rows, in px.
const INSERT_HINT_PX: f64 = 6.0;

/// How much of a column's width, on each side, still drops a dragged terminal into
/// a slot beside the column rather than into it.
const JOIN_SIDE: f64 = 0.2;

/// Where a drag lands on the rows ([`WallCore::strip_drop_target`]).
enum StripDrop {
    /// Into column `gid` before its member at `at` of `members` (`None`: last), the
    /// hint drawn at `hint`.
    Join {
        gid: String,
        at: Option<usize>,
        hint: Rect,
    },
    /// Into row `row` at store slot `at`.
    Slot { row: String, at: usize, hint: Rect },
    /// Off every row: it floats where it is.
    Float,
}

struct WallCore {
    model: WallModel,
    groups: Groups,
    fullscreen: WallFullscreen,
    names: WallNames,
    selections: HashMap<String, TerminalSelection>,
    selection_text_cache: HashMap<String, String>,
    /// Last `Screen::title` observed per terminal so unchanged fills never allocate
    /// and an empty `Screen::title` never clobbers a title delivered by `Event::Title`.
    last_screen_titles: HashMap<String, String>,
    /// Per-terminal Agent View stick-to-bottom pin state (`wall.agent.follow`, defaults to `true`).
    agent_stick_bottom: HashMap<String, bool>,
    preview_scratch: String,
    pressed_keys: PressedKeys,
    termd: TermdStatus,
    /// Latest clock timestamp (ms) observed on `termd` status transitions or ticks,
    /// supporting callers that pass either monotonic or Unix epoch ms into `on_termd_*`.
    termd_now_ms: Option<u64>,
    /// Anchor `(epoch_ms, wall_ms)` linking an out-of-band epoch-ms `on_termd_*` timestamp
    /// to `WallCore::now_ms` once `tick()` begins advancing, so real elapsed time drives
    /// grace escalation without sub-ms rounding drift or clamped-`dt_secs` lag.
    termd_epoch_anchor: Option<(u64, f64)>,
    bus: Option<AgentsSnapshot>,
    /// O(1) lookup from `bus_target(a)` (and bare local `name`) -> index in `bus.agents`.
    bus_index: HashMap<String, usize>,
    /// Monotonic counter bumped whenever `bus` or `bus_stale` changes.
    bus_gen: u64,
    work_gen: u64,
    bus_reason: String,
    /// `Some` while the host's fleet feed is down: `bus` is the fleet as it last was.
    bus_stale: Option<crate::sidebar::BusStale>,
    /// Docked Fleet panel state (`wall.fleet.open <tab> [id]`).
    fleet_panel: crate::fleet::FleetPanelState,
    /// Plain-data per-tab contents for the docked Fleet panel (`sessions`, `friction`,
    /// `history`, `data`, `usage`, plus task/decision detail maps).
    fleet_data: crate::fleet::FleetPanelData,
    /// Monotonic counter bumped whenever `fleet_data` changes.
    fleet_data_gen: u64,
    /// How the wall is running and a switch under way (`wall.mode`).
    run_mode: crate::run_mode::RunModeState,
    /// Who is related to whom: recorded messages and drawn links (`wall.graph`).
    graph: crate::graph::AgentGraph,
    /// Monotonic counter bumped whenever `graph` edges/links/visibility change.
    graph_gen: u64,
    /// Cached surviving wall-to-wall graph edges and flights keyed by `(model_gen, bus_gen,
    /// graph_gen)` so camera pan/zoom frames skip rebuilding `AgentGraph::view()`.
    cached_graph_edges: Option<GraphCache>,
    /// The wires drawn last frame, and the strand spacing then (world units):
    /// what a tie line crosses (`wall.clip.cut`).
    drawn_wires: (Vec<(crate::clips::Pair, Vec<Point>)>, f64),
    /// What the host last published of the focus, and how it went (`wall.focus.publish`).
    focus_report: Option<String>,
    /// Bumped whenever `focusPublish` or `focusForBot` is set, from anywhere: the host
    /// tries again an `agent` that refused, however quickly it was toggled.
    focus_epoch: u64,
    /// True when the local `agents` extra `termd` namespace is connected (`--wall-extra-ns agents`),
    /// so `wall.attach` prefers direct local subscription (`gx-<name>`) over spawning a shell wrapper.
    agents_extra_connected: bool,
    /// The `agent` binary the host's fleet feed runs, when it resolved one to a path: what a
    /// `wall.attach` terminal runs ([`attach_argv`]).
    agent_program: Option<String>,
    platform: Platform,
    char_widths: CharWidths,
    scale_factor: f64,
    now_ms: f64,
    base_cursor: CursorIcon,
    cursor: CursorIcon,
    hovered_group_id: Option<String>,
    hovered_label_id: Option<String>,
    hovered_link: Option<(String, HoveredLink)>,
    pending_link_click: Option<(String, Point, String)>,
    last_pointer_screen: Option<Point>,
    /// Whether a team chip was on screen at the last frame (it keeps the
    /// fleet's tasks wanted), and the chips drawn then, for the pointer.
    team_chips_on_screen: bool,
    drawn_chips: Vec<(String, crate::team_chips::TeamChip)>,
    /// The `tabs` columns' tabs as last drawn, by group: what a click on a
    /// header finds ([`WallCore::group_tab_at`]).
    drawn_tabs: Vec<(String, crate::team_chips::ColumnTab)>,
    /// The chip the pointer is over: its group and the task it stands for
    /// (`None` for the group's "+N" chip). Keyed by task, so tasks closing or
    /// arriving never move the hover to another chip.
    hovered_chip: Option<(String, Option<String>)>,
    /// What team chips read, kept while the bus, the layout and the graph are
    /// as they were ([`Self::team_work`]).
    team_work_cache: Option<TeamWorkCache>,
    last_pointer_mods: Mods,
    last_map_labels: Vec<(String, ScreenBox)>,
    lasso_screen: Option<Vec<Point>>,
    active_group_drag: Option<GroupDrag>,
    /// The clips riding the group being dragged, where each started, and a
    /// member of the group and where it started: the clips settle by how far
    /// that member really went (a refused drop moves the group back).
    drag_clips: Vec<(String, Point)>,
    drag_anchor: Vec<(String, Point)>,
    /// Pairs whose last edge was removed on purpose (an unlink, a clear): an
    /// undo never puts their strands back while they still have no edge.
    forgotten_pairs: BTreeSet<crate::clips::Pair>,
    /// A notice for the first tick (stored clips left out at load).
    start_notice: Option<String>,
    /// The tie line being drawn (world units), and whether the next drag on
    /// the empty canvas draws one (`wall.clip.draw`).
    tie_line: Option<(Point, Point)>,
    tie_armed: bool,
    /// How far the last finished header drag moved its group: a refused
    /// nest moves it back ([`Groups::drop_group`]).
    ended_group_drag: Option<Point>,
    /// Agent teams have something new to read (the fleet, a terminal, the
    /// knob): [`WallCore::form_teams`] runs at the end of the change.
    teams_due: bool,
    /// Spawn requests in flight, keyed by the request number their effect carries; only a
    /// terminal answering that number ([`TerminalAppeared::request`]) takes one.
    pending_spawns: VecDeque<(u64, PendingSpawn)>,
    /// The number the next spawn request gets.
    next_spawn_request: u64,
    /// Named pending attaches keyed by expected terminal id (`<host>/<ns>/<terminal>`), kept
    /// separate from `pending_spawns` so a local spawn finishing first can never take an async
    /// remote attach's placement or agent-view metadata.
    pending_named_spawns: VecDeque<(String, PendingSpawn)>,
    /// Agents a person started from the wall (`wall.agent.new`), by the terminal id their
    /// host gives them, with where each lands: taken when it arrives, dropped when the bus
    /// refuses the spawn ([`Wall::agent_spawn_failed`]).
    expected_agents: Vec<ExpectedAgent>,
    /// A started form the bus refused, with why: the next form opened shows it again.
    refused_agent_form: Option<crate::new_agent::AgentForm>,
    /// The folder last used for a new agent, per host.
    agent_last_dirs: std::collections::BTreeMap<String, String>,
    /// The UI kit's gallery page while it shows (`wall.kit`).
    kit_gallery: Option<String>,
    close_hold: Option<CloseHold>,
    palette_open: bool,
    field_focus: FieldFocus,
    pending_quench_wheel: bool,
    pending_cancel_scroll: bool,
    closing_group: Option<String>,
    /// Canonical panel id that should inherit focus when its replacement mounts after an in-place
    /// legacy SSH panel rekey ([`Self::rekey_legacy_ssh_panel`]). Cleared on any explicit focus
    /// change or once the replacement panel mounts.
    pending_rekey_focus: Option<String>,
    /// Saved group members whose `adopt()` failed during boot/reconnect so surviving
    /// siblings in the same group subtree do not defer relayout indefinitely.
    adopt_failed: HashSet<String>,
    /// The layout history, when the host keeps one (`wall.undo`, `crate::history`).
    history: Option<Box<dyn LayoutHistory>>,
    /// The open burst (`wall.history.begin`): who makes the verbs' steps
    /// until it ends. No timer or bus closes it; another begin ends it.
    history_group: Option<Actor>,
    /// Set while the host runs a person's verbs (palette, menus, panels):
    /// they are the person's even during an agent's burst.
    person_input: bool,
    /// The layout last handed to `history`, so an unchanged one costs a comparison.
    history_last: Option<LayoutProjection>,
    /// What the rows were laid out from last ([`WallCore::keep_arranged`]): a change to
    /// it lays them out again.
    strips_laid: Option<StripsKey>,
    /// A verb changed the rows: lay them out at the next [`WallCore::keep_arranged`]
    /// even if nothing else changed (a drop into the slot a unit had).
    strips_due: bool,
    /// Each unit's terminals as of the last reconcile: a unit that goes hands its slot
    /// to what holds them next ([`crate::strips::Hints::members_before`]).
    strip_members: HashMap<String, Vec<String>>,
    /// Where each unit's slot was at the last layout (top-left, world): the camera
    /// follows the focused unit only when the rows moved its slot.
    strip_spots: HashMap<String, Point>,
    /// The unit a person just dropped into a slot by hand: the next layout moves
    /// no camera for it.
    strip_dropped: Option<String>,
    /// The desktop entered (desktops D2): the camera frames its view and follows its
    /// active column; `None` on the canvas.
    entered: Option<String>,
    /// Where the camera was on the canvas when a desktop was entered, for leaving.
    entered_from: Option<CameraPose>,
    /// A pointer gesture is under way (as the pointer said after its last event):
    /// the rows wait for it to end before they are laid out again.
    pointer_busy: bool,
    /// How far from each edge the window's UI (the kit's rail, side panel, status
    /// bar, and any top/right chrome) covers the canvas, in px, as the UI last drew
    /// it ([`Wall::set_ui_covers`]): fullscreen, framing, reveal, and the minimap's
    /// viewport keep clear of it as they do of docked panels.
    ui_covers: UiCovers,
    /// The window is not shown (minimised, hidden, as the host says): fullscreen's holds
    /// are let go meanwhile and asked again when it is shown ([`Wall::set_window_visible`]).
    window_hidden: bool,
    /// Each terminal's durable size: what it appeared at or termd answered to
    /// the wall's own ask, never another viewer's take (`crate::history`).
    durable_sizes: HashMap<String, (u32, u32)>,
    /// Terminals that entered fullscreen while carrying an unconfirmed user-initiated canvas
    /// resize, so fullscreen exit preserves passive vs user-initiated provenance (N9).
    carried_fullscreen_user_resize: HashSet<String>,
    /// Saved camera pose while overview mode (`wall.overview`, `⌘O`) is active.
    overview_saved_camera: Option<CameraPose>,
    /// The view the desktops were last laid out for ([`desk_view_of`]), and when a changed
    /// one settles ([`WallCore::settle_desktops`]).
    desk_view_laid: Option<(f64, f64)>,
    desk_pending: Option<((f64, f64), f64)>,
    /// Pending click on a unit while overview mode is active: `(unit_id, is_group,
    /// clicked_terminal_id, press_screen_point)`.
    pending_overview_pick: Option<(String, bool, Option<String>, Point)>,
}

/// The view a desktop lays out for, in world units: the canvas viewport beside the docked
/// panels and the kit's covers, at the reading zoom (desktops, 2026-12-11). Entering a
/// desktop frames exactly this at that zoom, so no pane resizes on the way in. `(0, 0)`
/// before the window has a size.
pub(crate) fn desk_view_of(model: &WallModel, ui_covers: UiCovers) -> (f64, f64) {
    let (vw, vh) = model.camera().view();
    let line = model.geometry().stride.y;
    if vw <= 0.0 || vh <= 0.0 || line <= 0.0 {
        return (0.0, 0.0);
    }
    let docked = dock_layout(&dock_state_from_store(model.store())).edges;
    let covers = ui_covers.sanitized();
    let edges = UiCovers {
        left: docked.left.max(covers.left),
        right: docked.right.max(covers.right),
        top: covers.top,
        bottom: covers.bottom,
    }
    .clamp_to(vw, vh);
    let zoom = FRAME_MAX_LINE_PX / line;
    (
        (vw - edges.left - edges.right).max(0.0) / zoom,
        (vh - edges.top - edges.bottom).max(0.0) / zoom,
    )
}

// ── Zero-cost borrow bridges implementing host traits ────────────────────────

struct GroupsBridge<'a> {
    /// The view a desktop lays out for ([`desk_view_of`]), taken when the bridge is made.
    desk_view: (f64, f64),
    model: &'a mut WallModel,
    fullscreen: &'a WallFullscreen,
    names: &'a mut WallNames,
    needs_fullscreen_refit: bool,
    allow_non_owner_take: bool,
}

impl GroupsBridge<'_> {
    fn agent_dims(&self) -> AgentViewDims {
        let cfg = self.model.config();
        AgentViewDims::new(
            cfg.agent_view_width,
            cfg.agent_view_height,
            cfg.agent_view_gap,
        )
    }

    fn open_agent_side(&self, id: &str) -> Option<AgentSide> {
        self.model
            .store()
            .agent_view(id)
            .filter(|av| av.open)
            .map(|av| av.side)
    }

    fn canvas_body_rect_of(&self, id: &str) -> Option<Rect> {
        if self.fullscreen.has_saved(id) {
            if let Some(sv) = self
                .fullscreen
                .state()
                .and_then(|s| s.saved.as_ref().and_then(|m| m.get(id)).copied())
                .or_else(|| {
                    self.fullscreen
                        .state()
                        .filter(|s| s.id.as_deref() == Some(id))
                        .and_then(|s| s.canvas)
                })
            {
                let geom = self.model.geometry();
                let scale = self.model.terminal(id).map_or(1.0, |t| t.scale);
                let width = (f64::from(sv.cols) * geom.stride.x + 2.0 * geom.padding.x) * scale;
                let height = (f64::from(sv.rows) * geom.stride.y + 2.0 * geom.padding.y) * scale;
                return Some(Rect::from_top_left(sv.x, sv.y, width, height));
            }
        }
        self.model.terminal_rect(id)
    }
}

impl WallHost for GroupsBridge<'_> {
    fn desk_view(&self) -> (f64, f64) {
        self.desk_view
    }

    fn group_config(&self) -> GroupConfig {
        GroupConfig::from(self.model.config())
    }

    fn terminal(&self, id: &str) -> Option<TerminalGeometry> {
        let entry = self.model.terminal(id)?;
        let geom = self.model.geometry();
        Some(TerminalGeometry {
            position: entry.position,
            rect: entry.body_rect(geom),
            cols: entry.box_cols,
            rows: entry.box_rows,
            cell_stride: Point::new(geom.stride.x * entry.scale, geom.stride.y * entry.scale),
        })
    }

    fn terminal_ids(&self) -> Vec<String> {
        self.model.order().to_vec()
    }

    // A column's layout decides which of its tabs it shows ([`Groups`]).
    fn is_shown(&self, id: &str) -> bool {
        self.model.is_unhidden(id)
    }

    fn on_canvas(&self, id: &str) -> bool {
        self.model.is_unhidden(id) && !self.fullscreen.active()
    }

    fn place_body(&mut self, id: &str, pos: Point) {
        self.model.place_body(id, pos);
    }

    fn remember_position(&mut self, id: &str) {
        self.model.remember_position(id);
    }

    fn resize_terminal(&mut self, id: &str, cols: u32, rows: u32) {
        if self.allow_non_owner_take {
            self.model.push_user_resize(id, cols, rows);
        } else if self
            .model
            .terminal(id)
            .is_some_and(|entry| !entry.is_owner())
        {
            // Passive group layout takes a vacant terminal for good (the wall owns what
            // nobody owns) and otherwise fits a non-owner (`Attach`/`Watch`) panel inside its
            // assigned visual box (letterboxed via `fit_ratio()`) without touching its PTY.
            self.model.push_layout_resize(id, cols, rows);
        } else {
            self.model.push_effect(WallEffect::ResizeTerminal {
                id: id.to_owned(),
                cols,
                rows,
                take: false,
            });
        }
    }

    fn restore_terminal_box(&mut self, id: &str) {
        if self
            .model
            .terminal(id)
            .is_some_and(|entry| !entry.is_owner())
        {
            self.model.restore_box_to_durable(id);
        }
    }

    fn set_bar_room(&mut self, id: &str, room: Option<f64>) {
        self.names.set_bar_room(id, room);
        self.model.set_bar_room_override(id, room);
    }

    fn fullscreen_terminal_id(&self) -> Option<&str> {
        self.fullscreen.solo_id()
    }

    fn fullscreen_group_id(&self) -> Option<&str> {
        self.fullscreen.group_id()
    }

    fn refit_fullscreen(&mut self) {
        self.needs_fullscreen_refit = true;
    }

    fn agent_inset(&self, id: &str) -> PaneInset {
        let side = self.open_agent_side(id);
        let inset = agent_view::agent_inset(side, self.agent_dims());
        PaneInset {
            left: inset.left,
            right: inset.right,
            top: inset.top,
            bottom: inset.bottom,
        }
    }

    fn agent_tile_metrics(&self, id: &str) -> Option<TileMetrics> {
        let side = self.open_agent_side(id)?;
        let body = self.canvas_body_rect_of(id)?;
        let m = agent_view::footprint_tile_metrics(body, Some(side), self.agent_dims());
        Some(TileMetrics {
            w: m.w,
            h: m.h,
            shift_x: m.shift_x,
            shift_y: m.shift_y,
            tile_box: m.tile_box,
        })
    }

    fn canvas_window_rect(&self, id: &str, zoom: f64) -> Option<Rect> {
        let body = self.canvas_body_rect_of(id)?;
        let bar = self.names.bar_height(id, zoom);
        Some(Rect {
            max_y: body.max_y + bar,
            ..body
        })
    }

    fn canvas_footprint_rect(&self, id: &str, zoom: f64) -> Option<Rect> {
        let body = self.canvas_body_rect_of(id)?;
        let bar = self.names.bar_height(id, zoom);
        let win = Rect {
            max_y: body.max_y + bar,
            ..body
        };
        if let Some(side) = self.open_agent_side(id) {
            let ag = agent_view::agent_view_rect(body, bar, side, self.agent_dims());
            union_rect(&[win, ag])
        } else {
            Some(win)
        }
    }

    fn group_header_height(&self, _gid: &str, zoom: f64) -> f64 {
        names::bar_world_height(zoom, BAR_ROOM)
    }
}

struct FullscreenBridge<'a> {
    model: &'a mut WallModel,
    groups: &'a mut Groups,
    names: &'a mut WallNames,
    platform: Platform,
    now_ms: f64,
    quench_wheel: &'a mut bool,
    cancel_scroll: &'a mut bool,
    relayout_gids: Vec<String>,
    /// What the window's UI covers of each canvas edge, px.
    ui_covers: UiCovers,
}

impl FullscreenHost for FullscreenBridge<'_> {
    fn lays_out_group(&self, gid: &str) -> bool {
        self.groups.group(gid).is_some()
    }

    fn platform(&self) -> Platform {
        self.platform
    }

    fn config(&self) -> FullscreenConfig {
        FullscreenConfig::from(self.model.config())
    }

    fn dock_state(&self) -> DockState {
        dock_state_from_store(self.model.store())
    }

    fn ui_covers(&self) -> UiCovers {
        self.ui_covers
    }

    fn ui_covers_left(&self) -> f64 {
        self.ui_covers.left
    }

    fn viewport_size(&self) -> Size {
        let (w, h) = self.model.camera().view();
        Size::new(w, h)
    }

    fn camera_pose(&self) -> CameraPose {
        self.model.camera().pose()
    }

    fn ease_camera(&mut self, pose: CameraPose) {
        self.model.camera_mut().ease_to(pose);
        self.model.notify_changed();
    }

    fn quench_wheel(&mut self) {
        *self.quench_wheel = true;
    }

    fn terminal(&self, id: &str) -> Option<FullscreenTerminal> {
        let entry = self.model.terminal(id)?;
        let geom = self.model.geometry();
        Some(FullscreenTerminal {
            cols: entry.box_cols,
            rows: entry.box_rows,
            position: entry.position,
            cell_stride: Point::new(geom.stride.x * entry.scale, geom.stride.y * entry.scale),
        })
    }

    fn is_shown(&self, id: &str) -> bool {
        self.model.is_shown(id)
    }

    fn terminal_rect(&self, id: &str) -> Option<Rect> {
        self.model.terminal_rect(id)
    }

    fn window_rect(&self, id: &str, zoom: f64) -> Option<Rect> {
        let body = self.model.terminal_rect(id)?;
        let bar = self.names.bar_height(id, zoom);
        Some(Rect {
            max_y: body.max_y + bar,
            ..body
        })
    }

    fn bar_height(&self, id: &str, zoom: f64) -> Option<f64> {
        Some(self.names.bar_height(id, zoom))
    }

    fn set_bar_room(&mut self, id: &str, room: f64) {
        self.names.set_bar_room(id, Some(room));
        self.model.set_bar_room_override(id, Some(room));
    }

    fn resize_terminal(&mut self, id: &str, cols: u32, rows: u32) {
        self.model.push_fullscreen_resize(id, cols, rows);
    }

    fn give_back_size(&mut self, id: &str, cols: u32, rows: u32) {
        // A held or unowned terminal gets its size back from termd when the hold goes
        // (`WallCore::with_fullscreen`): resizing it here would take it again.
        let owned = self.model.terminal(id).is_some_and(TerminalEntry::is_owner);
        if owned && !self.model.holds_lease(id) {
            self.model.push_fullscreen_resize(id, cols, rows);
        }
    }

    fn set_terminal_position(&mut self, id: &str, pos: Point) {
        self.model.set_terminal_position(id, pos);
    }

    fn focused_id(&self) -> Option<&str> {
        self.model.focused_id()
    }

    fn focus_history(&self) -> &[String] {
        self.model.focus_history()
    }

    fn focus(&mut self, id: &str) {
        if self.model.focused_id() != Some(id) {
            *self.cancel_scroll = true;
        }
        self.model.set_focused_raw(Some(id), true);
    }

    fn terminal_name(&self, id: &str) -> String {
        self.model.name_of(id)
    }

    fn group_name(&self, gid: &str) -> String {
        self.groups
            .name_of(gid, &|id| self.model.shown_name(id))
            .unwrap_or_else(|_| gid.to_owned())
    }

    fn notify(&mut self, text: String) {
        self.model.notify(text, self.now_ms);
    }

    fn apply_canvas(&mut self, elevated_ids: &[String]) {
        let groups_ref = &*self.groups;
        let depths =
            self.model
                .apply_z_order_with(elevated_ids, |id| groups_ref.group_of(id), |_| None);
        self.groups.set_depths(depths);
    }

    fn relayout_group(&mut self, gid: &str) {
        self.relayout_gids.push(gid.to_owned());
    }

    fn emit(&mut self) {
        self.model.notify_changed();
    }

    fn group(&self, gid: &str) -> Option<&WallGroup> {
        self.model.store().group(gid)
    }

    fn group_of(&self, id: &str) -> Option<&str> {
        self.model.store().group_of(id)
    }

    fn saved_fullscreen(&self) -> Option<&FullscreenState> {
        self.model.store().fullscreen()
    }

    fn set_saved_fullscreen(&mut self, state: Option<FullscreenState>) {
        self.model.store_mut().set_fullscreen(state);
    }

    fn fullscreen_text(&self, key: &str) -> Option<f64> {
        self.model.store().fullscreen_text(key)
    }

    fn set_fullscreen_text(&mut self, key: &str, px: Option<f64>) {
        self.model.store_mut().set_fullscreen_text(key, px);
    }
}

/// Read-only `FullscreenHost` view used for pure queries (`elevated_ids`, `has`).
struct ReadFullscreenView<'a> {
    model: &'a WallModel,
    groups: &'a Groups,
    names: &'a WallNames,
    platform: Platform,
    ui_covers: UiCovers,
}

impl FullscreenHost for ReadFullscreenView<'_> {
    fn platform(&self) -> Platform {
        self.platform
    }

    fn config(&self) -> FullscreenConfig {
        FullscreenConfig::from(self.model.config())
    }

    fn dock_state(&self) -> DockState {
        dock_state_from_store(self.model.store())
    }

    fn ui_covers(&self) -> UiCovers {
        self.ui_covers
    }

    fn ui_covers_left(&self) -> f64 {
        self.ui_covers.left
    }

    fn viewport_size(&self) -> Size {
        let (w, h) = self.model.camera().view();
        Size::new(w, h)
    }

    fn camera_pose(&self) -> CameraPose {
        self.model.camera().pose()
    }

    fn ease_camera(&mut self, _pose: CameraPose) {}

    fn terminal(&self, id: &str) -> Option<FullscreenTerminal> {
        let entry = self.model.terminal(id)?;
        let geom = self.model.geometry();
        Some(FullscreenTerminal {
            cols: entry.box_cols,
            rows: entry.box_rows,
            position: entry.position,
            cell_stride: Point::new(geom.stride.x * entry.scale, geom.stride.y * entry.scale),
        })
    }

    fn is_shown(&self, id: &str) -> bool {
        self.model.is_shown(id)
    }

    fn terminal_rect(&self, id: &str) -> Option<Rect> {
        self.model.terminal_rect(id)
    }

    fn window_rect(&self, id: &str, zoom: f64) -> Option<Rect> {
        let body = self.model.terminal_rect(id)?;
        let bar = self.names.bar_height(id, zoom);
        Some(Rect {
            max_y: body.max_y + bar,
            ..body
        })
    }

    fn bar_height(&self, id: &str, zoom: f64) -> Option<f64> {
        Some(self.names.bar_height(id, zoom))
    }

    fn resize_terminal(&mut self, _id: &str, _cols: u32, _rows: u32) {}
    fn set_terminal_position(&mut self, _id: &str, _pos: Point) {}

    fn focused_id(&self) -> Option<&str> {
        self.model.focused_id()
    }

    fn focus_history(&self) -> &[String] {
        self.model.focus_history()
    }

    fn focus(&mut self, _id: &str) {}

    fn terminal_name(&self, id: &str) -> String {
        self.model.name_of(id)
    }

    fn group_name(&self, gid: &str) -> String {
        self.groups
            .name_of(gid, &|id| self.model.shown_name(id))
            .unwrap_or_else(|_| gid.to_owned())
    }

    fn notify(&mut self, _text: String) {}

    fn group(&self, gid: &str) -> Option<&WallGroup> {
        self.model.store().group(gid)
    }

    fn group_of(&self, id: &str) -> Option<&str> {
        self.model.store().group_of(id)
    }

    fn saved_fullscreen(&self) -> Option<&FullscreenState> {
        self.model.store().fullscreen()
    }

    fn set_saved_fullscreen(&mut self, _state: Option<FullscreenState>) {}

    fn fullscreen_text(&self, key: &str) -> Option<f64> {
        self.model.store().fullscreen_text(key)
    }

    fn set_fullscreen_text(&mut self, _key: &str, _px: Option<f64>) {}
}

/// Read-only `WallHost` view used for pure group queries (`frame_rect`, `header_rect`, `hit`).
struct ReadGroupsView<'a> {
    desk_view: (f64, f64),
    model: &'a WallModel,
    fullscreen: &'a WallFullscreen,
    names: &'a WallNames,
}

impl ReadGroupsView<'_> {
    fn agent_dims(&self) -> AgentViewDims {
        let cfg = self.model.config();
        AgentViewDims::new(
            cfg.agent_view_width,
            cfg.agent_view_height,
            cfg.agent_view_gap,
        )
    }

    fn open_agent_side(&self, id: &str) -> Option<AgentSide> {
        self.model
            .store()
            .agent_view(id)
            .filter(|av| av.open)
            .map(|av| av.side)
    }

    fn canvas_body_rect_of(&self, id: &str) -> Option<Rect> {
        if self.fullscreen.has_saved(id) {
            if let Some(sv) = self
                .fullscreen
                .state()
                .and_then(|s| s.saved.as_ref().and_then(|m| m.get(id)).copied())
                .or_else(|| {
                    self.fullscreen
                        .state()
                        .filter(|s| s.id.as_deref() == Some(id))
                        .and_then(|s| s.canvas)
                })
            {
                let geom = self.model.geometry();
                let scale = self.model.terminal(id).map_or(1.0, |t| t.scale);
                let width = (f64::from(sv.cols) * geom.stride.x + 2.0 * geom.padding.x) * scale;
                let height = (f64::from(sv.rows) * geom.stride.y + 2.0 * geom.padding.y) * scale;
                return Some(Rect::from_top_left(sv.x, sv.y, width, height));
            }
        }
        self.model.terminal_rect(id)
    }
}

impl WallHost for ReadGroupsView<'_> {
    fn desk_view(&self) -> (f64, f64) {
        self.desk_view
    }

    fn group_config(&self) -> GroupConfig {
        GroupConfig::from(self.model.config())
    }

    fn terminal(&self, id: &str) -> Option<TerminalGeometry> {
        let entry = self.model.terminal(id)?;
        let geom = self.model.geometry();
        Some(TerminalGeometry {
            position: entry.position,
            rect: entry.body_rect(geom),
            cols: entry.box_cols,
            rows: entry.box_rows,
            cell_stride: Point::new(geom.stride.x * entry.scale, geom.stride.y * entry.scale),
        })
    }

    fn terminal_ids(&self) -> Vec<String> {
        self.model.order().to_vec()
    }

    // A column's layout decides which of its tabs it shows ([`Groups`]).
    fn is_shown(&self, id: &str) -> bool {
        self.model.is_unhidden(id)
    }

    fn on_canvas(&self, id: &str) -> bool {
        self.model.is_unhidden(id) && !self.fullscreen.active()
    }

    fn place_body(&mut self, _id: &str, _pos: Point) {}

    fn fullscreen_terminal_id(&self) -> Option<&str> {
        self.fullscreen.solo_id()
    }

    fn fullscreen_group_id(&self) -> Option<&str> {
        self.fullscreen.group_id()
    }

    fn agent_inset(&self, id: &str) -> PaneInset {
        let side = self.open_agent_side(id);
        let inset = agent_view::agent_inset(side, self.agent_dims());
        PaneInset {
            left: inset.left,
            right: inset.right,
            top: inset.top,
            bottom: inset.bottom,
        }
    }

    fn agent_tile_metrics(&self, id: &str) -> Option<TileMetrics> {
        let side = self.open_agent_side(id)?;
        let body = self.canvas_body_rect_of(id)?;
        let m = agent_view::footprint_tile_metrics(body, Some(side), self.agent_dims());
        Some(TileMetrics {
            w: m.w,
            h: m.h,
            shift_x: m.shift_x,
            shift_y: m.shift_y,
            tile_box: m.tile_box,
        })
    }

    fn canvas_window_rect(&self, id: &str, zoom: f64) -> Option<Rect> {
        let body = self.canvas_body_rect_of(id)?;
        let bar = self.names.bar_height(id, zoom);
        Some(Rect {
            max_y: body.max_y + bar,
            ..body
        })
    }

    fn canvas_footprint_rect(&self, id: &str, zoom: f64) -> Option<Rect> {
        let body = self.canvas_body_rect_of(id)?;
        let bar = self.names.bar_height(id, zoom);
        let win = Rect {
            max_y: body.max_y + bar,
            ..body
        };
        if let Some(side) = self.open_agent_side(id) {
            let ag = agent_view::agent_view_rect(body, bar, side, self.agent_dims());
            union_rect(&[win, ag])
        } else {
            Some(win)
        }
    }

    fn group_header_height(&self, _gid: &str, zoom: f64) -> f64 {
        names::bar_world_height(zoom, BAR_ROOM)
    }
}

/// Split-borrow adapter wiring [`crate::agent_views::AgentViews::footprint_changed`]
/// against `WallCore` (`TerminalWall.footprintChanged` / `_giveRoomBack`).
struct AgentFootprintBridge<'a> {
    desk_view: (f64, f64),
    model: &'a mut WallModel,
    groups: &'a mut Groups,
    fullscreen: &'a WallFullscreen,
    names: &'a mut WallNames,
    needs_fullscreen_refit: bool,
}

impl crate::agent_views::AgentViewsHost for AgentFootprintBridge<'_> {
    fn agent_views_config(&self) -> crate::agent_views::AgentViewsConfig {
        let cfg = self.model.config();
        crate::agent_views::AgentViewsConfig {
            default_side: cfg.agent_view_side,
            dims: AgentViewDims::new(
                cfg.agent_view_width,
                cfg.agent_view_height,
                cfg.agent_view_gap,
            ),
            group_gap: cfg.group_gap,
            snap: cfg.snap,
            grid: GridSpec::new(
                cfg.grid_minor,
                cfg.grid_major_every.max(1.0) as u32,
                cfg.grid_min_px,
            ),
        }
    }

    fn terminal(&self, id: &str) -> Option<crate::agent_views::AgentTerminalSnapshot> {
        let entry = self.model.terminal(id)?;
        let rgv = ReadGroupsView {
            desk_view: self.desk_view,
            model: self.model,
            fullscreen: self.fullscreen,
            names: self.names,
        };
        let body_rect = rgv.canvas_body_rect_of(id)?;
        Some(crate::agent_views::AgentTerminalSnapshot {
            body_rect,
            position: entry.position,
            scrolled_rows: 0,
            cursor_row: 0,
            alt_screen: entry.modes.alt_screen,
            window_title: entry.shell_title.clone(),
            on_canvas: self.model.is_shown(id) && !self.fullscreen.active(),
        })
    }

    fn bar_height(&self, id: &str, zoom: f64) -> f64 {
        self.names.bar_height(id, zoom)
    }

    fn terminal_name(&self, id: &str) -> String {
        self.model.name_of(id)
    }

    fn store_name(&self, id: &str) -> Option<String> {
        self.model.store().name(id).map(str::to_owned)
    }

    fn focused_id(&self) -> Option<&str> {
        self.model.focused_id()
    }

    fn fullscreen_active(&self) -> bool {
        self.fullscreen.active()
    }

    fn zoom(&self) -> f64 {
        self.model.camera().zoom()
    }
}

impl crate::agent_views::FootprintCanvas for AgentFootprintBridge<'_> {
    fn terminal_order(&self) -> Vec<String> {
        self.model.order().to_vec()
    }

    fn group_of(&self, id: &str) -> Option<String> {
        self.groups.group_of(id)
    }

    fn group_stand(&self, gid: &str) -> Option<crate::agent_views::GroupStand> {
        let g = self.groups.group(gid)?;
        Some(crate::agent_views::GroupStand {
            layout: g.layout,
            origin: g.origin,
            members: g.members.clone(),
        })
    }

    fn relayout_group(&mut self, _views: &crate::agent_views::AgentViews, gid: &str) {
        let mut gb = GroupsBridge {
            desk_view: self.desk_view,
            model: self.model,
            fullscreen: self.fullscreen,
            names: self.names,
            needs_fullscreen_refit: false,
            allow_non_owner_take: false,
        };
        let _ = self.groups.relayout(&mut gb, gid);
        self.needs_fullscreen_refit |= gb.needs_fullscreen_refit;
    }

    fn group_box_rect(
        &self,
        _views: &crate::agent_views::AgentViews,
        gid: &str,
        zoom: f64,
        bare: Option<&str>,
    ) -> Option<Rect> {
        let rgv = ReadGroupsView {
            desk_view: self.desk_view,
            model: self.model,
            fullscreen: self.fullscreen,
            names: self.names,
        };
        self.groups.box_rect(&rgv, gid, zoom, bare).ok().flatten()
    }

    fn move_group(&mut self, gid: &str, dx: f64, dy: f64) {
        let mut gb = GroupsBridge {
            desk_view: self.desk_view,
            model: self.model,
            fullscreen: self.fullscreen,
            names: self.names,
            needs_fullscreen_refit: false,
            allow_non_owner_take: false,
        };
        let _ = self.groups.move_group(&mut gb, gid, dx, dy);
        self.needs_fullscreen_refit |= gb.needs_fullscreen_refit;
    }

    fn move_terminal(&mut self, id: &str, dx: f64, dy: f64) {
        if let Some(pos) = self
            .model
            .terminal(id)
            .map(|t| Point::new(t.position.x + dx, t.position.y + dy))
        {
            self.model.set_terminal_position(id, pos);
            self.model.remember_position(id);
        }
    }
}

// ── WallCore orchestration helpers ───────────────────────────────────────────

impl WallCore {
    fn new(store: WallStore, opts: WallOptions) -> Self {
        let initial_groups: HashMap<String, Group> = store
            .groups()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let camera = WallCamera::new(opts.initial_camera, opts.viewport.w, opts.viewport.h);
        let model = WallModel::new(store, camera, opts.born_config, opts.geometry);
        // A stored clip the store could not read was left out: say so.
        let dropped: Vec<String> = model
            .store()
            .rejected_clips()
            .iter()
            .map(|(id, why)| format!("{id} ({why})"))
            .collect();
        // Said at the first tick, on the host's clock (a notice stamped now
        // could expire before the first frame).
        let start_notice = (!dropped.is_empty()).then(|| {
            format!(
                "left out stored clips it could not read: {}",
                dropped.join(", ")
            )
        });
        let initial_fleet = model.store().fleet_panel().clone();
        let fleet_panel = crate::fleet::FleetPanelState {
            open: initial_fleet.open,
            tab: initial_fleet.tab,
            selected: None,
        };
        let groups = Groups::from_map(initial_groups);
        Self {
            model,
            groups,
            fullscreen: WallFullscreen::new(),
            names: WallNames::new(None),
            selections: HashMap::new(),
            selection_text_cache: HashMap::new(),
            last_screen_titles: HashMap::new(),
            agent_stick_bottom: HashMap::new(),
            preview_scratch: String::new(),
            pressed_keys: PressedKeys::new(),
            termd: TermdStatus::new(opts.namespace),
            termd_now_ms: None,
            termd_epoch_anchor: None,
            bus: None,
            bus_index: HashMap::new(),
            bus_gen: 0,
            work_gen: 0,
            bus_reason: "no agent snapshot yet".to_owned(),
            bus_stale: None,
            fleet_panel,
            fleet_data: crate::fleet::FleetPanelData::default(),
            fleet_data_gen: 0,
            run_mode: crate::run_mode::RunModeState::default(),
            graph: crate::graph::AgentGraph::default(),
            graph_gen: 0,
            cached_graph_edges: None,
            drawn_wires: (Vec::new(), 6.0),
            focus_report: None,
            focus_epoch: 0,
            agents_extra_connected: false,
            agent_program: None,
            platform: opts.platform,
            char_widths: opts.char_widths.sanitized(),
            scale_factor: opts.scale_factor.max(0.1),
            now_ms: 0.0,
            base_cursor: CursorIcon::Default,
            cursor: CursorIcon::Default,
            hovered_group_id: None,
            hovered_label_id: None,
            hovered_link: None,
            pending_link_click: None,
            last_pointer_screen: None,
            team_chips_on_screen: false,
            drawn_chips: Vec::new(),
            drawn_tabs: Vec::new(),
            hovered_chip: None,
            team_work_cache: None,
            last_pointer_mods: Mods::default(),
            last_map_labels: Vec::new(),
            lasso_screen: None,
            active_group_drag: None,
            drag_clips: Vec::new(),
            drag_anchor: Vec::new(),
            forgotten_pairs: BTreeSet::new(),
            start_notice,
            tie_line: None,
            tie_armed: false,
            ended_group_drag: None,
            teams_due: false,
            pending_spawns: VecDeque::new(),
            next_spawn_request: 1,
            pending_named_spawns: VecDeque::new(),
            expected_agents: Vec::new(),
            refused_agent_form: None,
            agent_last_dirs: std::collections::BTreeMap::new(),
            kit_gallery: None,
            close_hold: None,
            palette_open: false,
            field_focus: FieldFocus::None,
            pending_quench_wheel: false,
            pending_cancel_scroll: false,
            closing_group: None,
            pending_rekey_focus: None,
            adopt_failed: HashSet::new(),
            history: None,
            history_group: None,
            person_input: false,
            history_last: None,
            strips_laid: None,
            strips_due: false,
            strip_members: HashMap::new(),
            pointer_busy: false,
            strip_spots: HashMap::new(),
            strip_dropped: None,
            entered: None,
            entered_from: None,
            ui_covers: UiCovers::default(),
            window_hidden: false,
            durable_sizes: HashMap::new(),
            carried_fullscreen_user_resize: HashSet::new(),
            overview_saved_camera: None,
            desk_view_laid: None,
            desk_pending: None,
            pending_overview_pick: None,
        }
    }

    fn read_fs_view(&self) -> ReadFullscreenView<'_> {
        ReadFullscreenView {
            model: &self.model,
            groups: &self.groups,
            names: &self.names,
            platform: self.platform,
            ui_covers: self.ui_covers,
        }
    }

    fn read_groups_view(&self) -> ReadGroupsView<'_> {
        ReadGroupsView {
            desk_view: desk_view_of(&self.model, self.ui_covers),
            model: &self.model,
            fullscreen: &self.fullscreen,
            names: &self.names,
        }
    }

    /// Which edges of split group `gid`'s frame `point` grabs: the padding
    /// between its panes and the frame's border, `tol` either side of the
    /// border, with a corner reaching three bands along each edge so it is
    /// easy to take. `None` off the frame and for any other layout.
    fn split_frame_edges(
        &self,
        view: &ReadGroupsView<'_>,
        gid: &str,
        point: Point,
        zoom: f64,
        tol: f64,
    ) -> Option<Edges> {
        self.groups.get(gid).ok()?;
        let frame = self.groups.frame_rect(view, gid, zoom, None).ok()??;
        let band = tol.max(view.group_config().group_pad);
        let outer = crate::layout::pad_rect(frame, tol);
        let inner = crate::layout::pad_rect(frame, -band);
        if !outer.contains(point) || inner.contains(point) {
            return None;
        }
        let corner = band * 3.0;
        let mut edges = Edges {
            left: point.x < frame.min_x + band,
            right: point.x > frame.max_x - band,
            top: point.y > frame.max_y - band,
            bottom: point.y < frame.min_y + band,
        };
        if edges.left || edges.right {
            edges.top |= point.y > frame.max_y - corner;
            edges.bottom |= point.y < frame.min_y + corner;
        }
        if edges.top || edges.bottom {
            edges.left |= point.x < frame.min_x + corner;
            edges.right |= point.x > frame.max_x - corner;
        }
        edges.right &= !edges.left;
        edges.bottom &= !edges.top;
        Some(edges)
    }

    fn with_groups<R>(&mut self, f: impl FnOnce(&mut Groups, &mut GroupsBridge<'_>) -> R) -> R {
        self.with_groups_mode(false, f)
    }

    fn with_groups_user_resize<R>(
        &mut self,
        f: impl FnOnce(&mut Groups, &mut GroupsBridge<'_>) -> R,
    ) -> R {
        self.with_groups_mode(true, f)
    }

    fn with_groups_mode<R>(
        &mut self,
        allow_non_owner_take: bool,
        f: impl FnOnce(&mut Groups, &mut GroupsBridge<'_>) -> R,
    ) -> R {
        let mut bridge = GroupsBridge {
            desk_view: desk_view_of(&self.model, self.ui_covers),
            model: &mut self.model,
            fullscreen: &self.fullscreen,
            names: &mut self.names,
            needs_fullscreen_refit: false,
            allow_non_owner_take,
        };
        let out = f(&mut self.groups, &mut bridge);
        let refit = bridge.needs_fullscreen_refit;
        self.sync_groups_to_store();
        if refit {
            self.flush_cross_effects(true, Vec::new());
        }
        out
    }

    fn with_fullscreen<R>(
        &mut self,
        f: impl FnOnce(&mut WallFullscreen, &mut FullscreenBridge<'_>) -> R,
    ) -> R {
        let was_in_fs: HashSet<String> = if self.fullscreen.active() {
            self.fullscreen
                .elevated_ids(&self.read_fs_view())
                .into_iter()
                .collect()
        } else {
            HashSet::new()
        };
        let pre_fs_user_canvas = self.model.pending_user_canvas_resize_ids();
        let mut bridge = FullscreenBridge {
            model: &mut self.model,
            groups: &mut self.groups,
            names: &mut self.names,
            platform: self.platform,
            now_ms: self.now_ms,
            quench_wheel: &mut self.pending_quench_wheel,
            cancel_scroll: &mut self.pending_cancel_scroll,
            relayout_gids: Vec::new(),
            ui_covers: self.ui_covers,
        };
        let out = f(&mut self.fullscreen, &mut bridge);
        let relayout_gids = bridge.relayout_gids;
        let now_in_fs: HashSet<String> = if self.fullscreen.active() {
            self.fullscreen
                .elevated_ids(&self.read_fs_view())
                .into_iter()
                .collect()
        } else {
            HashSet::new()
        };
        // Record whether any terminal entering fullscreen carried an unconfirmed user-initiated
        // canvas resize so leaving fullscreen preserves passive vs user provenance (N9).
        for id in &now_in_fs {
            if !was_in_fs.contains(id) {
                if pre_fs_user_canvas.contains(id) {
                    self.carried_fullscreen_user_resize.insert(id.clone());
                } else {
                    self.carried_fullscreen_user_resize.remove(id);
                }
            }
        }
        // Fullscreen's holds end with the terminal's place in it: every terminal it no longer
        // shows is released here (exit, carry to another, a tab switched, a column changed),
        // so termd gives back the size and owner it had, before the boxes below settle.
        // A hidden window holds nothing: another device has its size back meanwhile.
        for id in self.model.fullscreen_holds() {
            if !now_in_fs.contains(&id) || self.window_hidden {
                self.model.release_fullscreen_hold(&id);
            }
        }
        // Any terminal leaving fullscreen:
        // - Non-owners restore their visual panel box to durable BEFORE `Groups::relayout` re-fits
        //   grouped panes.
        // - Owned terminals whose fullscreen-exit restore differs from their confirmed durable size
        //   (e.g. an unconfirmed canvas resize carried across fullscreen) settle as a canvas resize
        //   once `g3d-termd` confirms it, keeping its original user-initiated vs passive provenance.
        for id in &was_in_fs {
            if !now_in_fs.contains(id) {
                let carried_user = self.carried_fullscreen_user_resize.remove(id);
                if let Some(entry) = self.model.terminal(id) {
                    if !entry.is_owner() {
                        self.model.restore_box_to_durable(id);
                    } else if entry.box_size() != entry.durable_size() {
                        self.model.mark_pending_resize_canvas(id, carried_user);
                    }
                }
            }
        }
        if !relayout_gids.is_empty() {
            self.flush_cross_effects(false, relayout_gids);
        }
        out
    }

    /// Drain deferred cross-subsystem follow-ups (`Fullscreen::refit` requested by `Groups`
    /// and `Groups::relayout` requested by `Fullscreen`) without generic closure recursion.
    fn flush_cross_effects(&mut self, mut refit_fs: bool, mut relayout_gids: Vec<String>) {
        // Bounded to 4 iterations so a degenerate layout never oscillates infinitely.
        for _ in 0..4 {
            if !refit_fs && relayout_gids.is_empty() {
                break;
            }
            let next_gids = std::mem::take(&mut relayout_gids);
            let mut next_refit = false;
            for gid in next_gids {
                let mut bridge = GroupsBridge {
                    desk_view: desk_view_of(&self.model, self.ui_covers),
                    model: &mut self.model,
                    fullscreen: &self.fullscreen,
                    names: &mut self.names,
                    needs_fullscreen_refit: false,
                    allow_non_owner_take: false,
                };
                let _ = self.groups.relayout(&mut bridge, &gid);
                next_refit |= bridge.needs_fullscreen_refit;
                self.sync_groups_to_store();
            }
            if refit_fs {
                let mut bridge = FullscreenBridge {
                    model: &mut self.model,
                    groups: &mut self.groups,
                    names: &mut self.names,
                    platform: self.platform,
                    now_ms: self.now_ms,
                    quench_wheel: &mut self.pending_quench_wheel,
                    cancel_scroll: &mut self.pending_cancel_scroll,
                    relayout_gids: Vec::new(),
                    ui_covers: self.ui_covers,
                };
                self.fullscreen.refresh(&mut bridge);
                relayout_gids.extend(bridge.relayout_gids);
            }
            refit_fs = next_refit;
        }
    }

    fn sync_groups_to_store(&mut self) {
        let live_gids: HashSet<String> = self.groups.as_map().keys().cloned().collect();
        let stale_gids: Vec<String> = self
            .model
            .store()
            .groups()
            .keys()
            .filter(|gid| !live_gids.contains(*gid))
            .cloned()
            .collect();
        for gid in stale_gids {
            self.model.store_mut().delete_group(&gid);
        }
        if let Some(ref gid) = self.hovered_group_id {
            if !live_gids.contains(gid) {
                self.hovered_group_id = None;
            }
        }
        let updates: Vec<(String, WallGroup)> = self
            .groups
            .as_map()
            .iter()
            .filter(|(gid, grp)| self.model.store().group(gid) != Some(*grp))
            .map(|(gid, grp)| (gid.clone(), grp.clone()))
            .collect();
        for (gid, grp) in updates {
            self.model.store_mut().set_group(&gid, grp);
        }
    }

    fn apply_z_order(&mut self) {
        let elevated = self.fullscreen.elevated_ids(&self.read_fs_view());
        let groups_ref = &self.groups;
        let depths =
            self.model
                .apply_z_order_with(&elevated, |id| groups_ref.group_of(id), |_| None);
        self.groups.set_depths(depths);
    }

    fn grid_spec(&self) -> GridSpec {
        let cfg = self.model.config();
        GridSpec::new(
            cfg.grid_minor,
            cfg.grid_major_every.max(1.0) as u32,
            cfg.grid_min_px,
        )
    }

    fn pointer_config(&self) -> PointerConfig {
        let cfg = self.model.config();
        PointerConfig {
            snap: cfg.snap,
            grid: self.grid_spec(),
            group_pad: cfg.group_pad,
            click_repeat_ms: cfg.click_repeat_ms,
            zoom_keys: ZoomKeys::parse(&cfg.zoom_keys).unwrap_or(ZoomKeys::DEFAULT),
            scroll_multiplier: cfg.scroll_multiplier,
            glide_scroll: true,
        }
    }

    fn canvas_order(&self) -> Vec<String> {
        if self.fullscreen.active() {
            Vec::new()
        } else {
            self.model.shown_order()
        }
    }

    fn bar_height(&self, id: &str, zoom: f64) -> f64 {
        self.names.bar_height(id, zoom)
    }

    /// The wall's own bus host (`""` until the bus has said).
    fn own_host(&self) -> String {
        self.bus
            .as_ref()
            .and_then(|b| b.host.clone())
            .unwrap_or_default()
    }

    /// What a new-agent form opened at `place` starts from: the terminal it was opened beside
    /// (its host when it shows another host's agent, its folder from `dir` or its agent's
    /// record), the configured `agentDir`, and the folders last used.
    fn agent_form_seed(
        &self,
        place: &crate::new_agent::AgentPlace,
        dir: Option<String>,
    ) -> crate::new_agent::FormSeed {
        let own_host = self.own_host();
        let mut seed = crate::new_agent::FormSeed {
            own_host: own_host.clone(),
            configured_dir: self.model.config().agent_dir.clone(),
            last_dirs: self.agent_last_dirs.clone(),
            ..Default::default()
        };
        if let crate::new_agent::AgentPlace::Beside(id) = place {
            let agent = crate::names::agent_of_terminal_id(id);
            let (name, host) = match agent.as_deref().map(|a| a.split_once('@')) {
                Some(Some((name, host))) => (Some(name.to_owned()), host.to_owned()),
                Some(None) => (agent.clone(), own_host.clone()),
                // A plain shell: on its own host (another's, for `<host>/<ns>/<terminal>`).
                None => (
                    None,
                    crate::conn::remote_terminal_host(id)
                        .map_or_else(|| own_host.clone(), str::to_owned),
                ),
            };
            let agent_dir = name.and_then(|name| {
                self.bus.as_ref()?.agents.iter().find_map(|a| {
                    let a_host = a.host.as_deref().unwrap_or(&own_host);
                    (a.name == name && a_host.eq_ignore_ascii_case(&host))
                        .then(|| a.cwd.clone())
                        .flatten()
                })
            });
            seed.terminal_host = (!host.eq_ignore_ascii_case(&own_host)).then_some(host);
            seed.terminal_dir = dir.filter(|d| !d.is_empty()).or(agent_dir);
        }
        seed
    }

    fn window_rect_at_zoom(&self, id: &str, zoom: f64) -> Option<Rect> {
        let body = self.model.terminal_rect(id)?;
        let bar = self.bar_height(id, zoom);
        Some(Rect {
            max_y: body.max_y + bar,
            ..body
        })
    }

    fn window_rect(&self, id: &str) -> Option<Rect> {
        self.window_rect_at_zoom(id, self.model.camera().zoom())
    }

    fn canvas_window_rect(&self, id: &str, zoom: f64) -> Option<Rect> {
        self.read_groups_view().canvas_window_rect(id, zoom)
    }

    fn footprint_rect(&self, id: &str, zoom: f64) -> Option<Rect> {
        let body = self.model.terminal_rect(id)?;
        let bar = self.bar_height(id, zoom);
        let win = Rect {
            max_y: body.max_y + bar,
            ..body
        };
        if let Some(av) = self.model.store().agent_view(id).filter(|a| a.open) {
            let cfg = self.model.config();
            let dims = AgentViewDims::new(
                cfg.agent_view_width,
                cfg.agent_view_height,
                cfg.agent_view_gap,
            );
            let ag = agent_view::agent_view_rect(body, bar, av.side, dims);
            union_rect(&[win, ag])
        } else {
            Some(win)
        }
    }

    fn rebuild_bus_index(&mut self) {
        self.bus_index.clear();
        let Some(snap) = &self.bus else {
            return;
        };
        let local_host = snap.host.as_deref().unwrap_or("");
        self.bus_index.reserve(snap.agents.len() * 2);
        // First pass: exact `bus_target(a)` entries.
        for (idx, a) in snap.agents.iter().enumerate() {
            if !a.live || a.name.is_empty() {
                continue;
            }
            self.bus_index
                .entry(crate::bus::bus_target(a))
                .or_insert(idx);
        }
        // Second pass: bare `name` aliases for agents on `snap.host` (never overwrite exact).
        if !local_host.is_empty() {
            for (idx, a) in snap.agents.iter().enumerate() {
                if !a.live || a.name.is_empty() {
                    continue;
                }
                if a.host.as_deref() == Some(local_host) {
                    self.bus_index.entry(a.name.clone()).or_insert(idx);
                }
            }
        }
    }

    fn find_bus_agent_fast(&self, target: &str) -> Option<&crate::bus::AgentRecord> {
        let snap = self.bus.as_ref()?;
        let &idx = self.bus_index.get(target)?;
        snap.agents.get(idx)
    }

    /// Live rmuxai agent status of terminal `id`, if it shows a live agent on the bus.
    fn agent_status_of(&self, id: &str) -> Option<AgentStatus> {
        let attached_agent = self
            .model
            .store()
            .attached(id)
            .map(str::to_owned)
            .or_else(|| names::agent_of_terminal_id(id));
        attached_agent
            .as_deref()
            .and_then(|target| self.find_bus_agent_fast(target))
            .map(|a| {
                if !a.host_reachable {
                    AgentStatus::Offline
                } else {
                    AgentStatus::parse(a.status.as_deref().unwrap_or(""))
                }
            })
    }

    /// Whether terminal `id` shows a live agent waiting on a person on a fresh bus feed.
    fn terminal_needs_attention(&self, id: &str) -> bool {
        if self.bus_stale.is_some() {
            return false;
        }
        let live = self
            .model
            .terminal(id)
            .is_some_and(|e| e.conn_state.is_live());
        live && self.agent_status_of(id) == Some(AgentStatus::Waiting)
    }

    fn title_parts(&self, id: &str) -> (String, Option<String>, Option<AgentStatus>, String) {
        let name = self.model.name_of(id);
        let attached_agent = self
            .model
            .store()
            .attached(id)
            .map(str::to_owned)
            .or_else(|| names::agent_of_terminal_id(id));
        let agent_status = attached_agent
            .as_deref()
            .and_then(|target| self.find_bus_agent_fast(target))
            .map(|a| {
                if !a.host_reachable {
                    AgentStatus::Offline
                } else {
                    AgentStatus::parse(a.status.as_deref().unwrap_or(""))
                }
            });
        let conn_pill = self
            .model
            .terminal(id)
            .and_then(|entry| entry.conn_state.title_pill());
        let suffix = conn_pill.or_else(|| agent_status.map(AgentStatus::word));
        let text = names::bar_title(&name, suffix);
        (name, attached_agent, agent_status, text)
    }

    fn title_of(&self, id: &str) -> String {
        self.title_parts(id).3
    }

    fn set_hovered_group(&mut self, group_id: Option<&str>) {
        if self.hovered_group_id.as_deref() != group_id {
            self.hovered_group_id = group_id.map(str::to_owned);
            self.model.notify_view_changed();
        }
    }

    fn set_hovered_label(&mut self, label_id: Option<&str>) {
        if self.hovered_label_id.as_deref() != label_id {
            self.hovered_label_id = label_id.map(str::to_owned);
            self.model.notify_view_changed();
        }
    }

    fn hit_map_label(&self, screen_x: f64, screen_y: f64) -> Option<String> {
        if self.fullscreen.active() {
            return None;
        }
        self.last_map_labels
            .iter()
            .rev()
            .find(|(_, b)| {
                screen_x >= b.left
                    && screen_x <= b.right
                    && screen_y >= b.top
                    && screen_y <= b.bottom
            })
            .map(|(id, _)| id.clone())
    }

    fn record_termd_now_ms(&mut self, now_ms: u64) {
        self.termd_now_ms = Some(self.termd_now_ms.map_or(now_ms, |prev| prev.max(now_ms)));
        self.termd_epoch_anchor = None;
    }

    fn effective_termd_now_ms(&self) -> u64 {
        let wall_ms = self.now_ms.max(0.0) as u64;
        let since_ms = self.termd.since_ms();
        match self.termd_now_ms {
            Some(t) => t.max(since_ms).max(if t > wall_ms.saturating_add(60_000) {
                t
            } else {
                wall_ms
            }),
            None => wall_ms.max(since_ms),
        }
    }

    fn status_notice(&self) -> Option<StatusNotice> {
        let now_ms = self.effective_termd_now_ms();
        status::notice_for(&self.termd, self.termd.since_ms(), now_ms)
    }

    fn advance_termd_clock(&mut self, dt_secs: f64, now_ms: f64) {
        let prev_notice = self.status_notice();
        let wall_ms = now_ms.max(0.0) as u64;
        if let Some(t) = self.termd_now_ms {
            if t > wall_ms.saturating_add(60_000) {
                let advanced = match self.termd_epoch_anchor {
                    Some((base_epoch, base_wall)) => {
                        let elapsed = (now_ms - base_wall).max(0.0).floor() as u64;
                        base_epoch.saturating_add(elapsed)
                    }
                    None => {
                        let first_delta = (dt_secs.max(0.0) * 1000.0).round() as u64;
                        let base_epoch = t.saturating_add(first_delta);
                        self.termd_epoch_anchor = Some((base_epoch, now_ms));
                        base_epoch
                    }
                };
                self.termd_now_ms = Some(advanced.max(t));
            } else {
                self.termd_now_ms = Some(wall_ms.max(t));
                self.termd_epoch_anchor = None;
            }
        }
        let next_notice = self.status_notice();
        if next_notice != prev_notice {
            self.model.notify_changed();
        }
    }

    fn cell_at(&self, id: &str, screen_x: f64, screen_y: f64) -> Option<CellPoint> {
        let entry = self.model.terminal(id)?;
        let geom = self.model.geometry();
        let world = self.model.camera().to_world(Point::new(screen_x, screen_y));
        Some(entry.world_to_cell(geom, world))
    }

    fn hit(&self, point: Point) -> Option<CanvasHit> {
        let zoom = self.model.camera().zoom().max(1e-9);
        let tol = EDGE_GRAB_PX / zoom;

        if self.fullscreen.active() {
            if self.fullscreen.mode() == Some(FullscreenMode::Single) {
                let id = self.fullscreen.id()?;
                let body = self.model.terminal_rect(id)?;
                return body.contains(point).then(|| CanvasHit::Terminal {
                    id: id.to_owned(),
                    part: HitPart::Body,
                });
            }
            let fs_view = self.read_fs_view();
            for id in self.model.z_order().iter().rev() {
                if !self.model.is_shown(id) || !self.fullscreen.has(&fs_view, id) {
                    continue;
                }
                if let (Some(win), Some(body)) = (
                    self.window_rect_at_zoom(id, zoom),
                    self.model.terminal_rect(id),
                ) {
                    if win.contains(point) {
                        let part = if point.y > body.max_y {
                            HitPart::Title
                        } else {
                            HitPart::Body
                        };
                        return Some(CanvasHit::Terminal {
                            id: id.clone(),
                            part,
                        });
                    }
                }
            }
            return None;
        }

        let shown_front_to_back: Vec<String> = self
            .model
            .z_order()
            .iter()
            .rev()
            .filter(|id| self.model.is_shown(id))
            .cloned()
            .collect();

        let mut last_idx_of_group: HashMap<String, usize> = HashMap::new();
        for (idx, id) in shown_front_to_back.iter().enumerate() {
            if let Some(gid) = self.groups.group_of(id) {
                last_idx_of_group.insert(gid, idx);
            }
        }

        let groups_view = self.read_groups_view();
        let mut checked_headers: HashSet<String> = HashSet::new();

        for (idx, id) in shown_front_to_back.iter().enumerate() {
            let gid_opt = self.groups.group_of(id);
            if let (Some(win), Some(body)) = (
                self.window_rect_at_zoom(id, zoom),
                self.model.terminal_rect(id),
            ) {
                let target = [HitTarget::new(id.clone(), win, body)];
                if let Some(hit) = hit_test(&target, point.x, point.y, tol) {
                    // A terminal's outer border-grab halo (`tol` outside `win`) must not steal
                    // hits that fall inside any group's header bar (its own, a nested child's,
                    // or a neighbouring group's) at low zoom; hits inside `win` itself still
                    // beat any header behind it.
                    let halo = matches!(hit.part, HitPart::Edge(_)) && !win.contains(point);
                    let halo_over_header =
                        halo && self.groups.header_at(&groups_view, point, zoom).is_some();
                    // Nor hits inside another terminal's window behind it: the member
                    // below in a column, whose thin title bar starts a gap's width
                    // under this one's bottom edge (rvr #2).
                    let halo_over_window = halo
                        && shown_front_to_back[idx + 1..].iter().any(|other| {
                            self.window_rect_at_zoom(other, zoom)
                                .is_some_and(|r| r.contains(point))
                        });
                    if !halo_over_header && !halo_over_window {
                        return Some(CanvasHit::from(hit));
                    }
                }
            }
            if let Some(gid) = gid_opt {
                if last_idx_of_group.get(&gid) == Some(&idx) {
                    checked_headers.insert(gid.clone());
                    if let Ok(Some(header)) =
                        self.groups.header_rect(&groups_view, &gid, zoom, None)
                    {
                        if header.contains(point) {
                            return Some(CanvasHit::GroupHeader { group: gid });
                        }
                    }
                    if let Some(edges) =
                        self.split_frame_edges(&groups_view, &gid, point, zoom, tol)
                    {
                        return Some(CanvasHit::GroupFrame { group: gid, edges });
                    }
                }
            }
        }

        if let Some(gid) = self.groups.header_at(&groups_view, point, zoom) {
            if !checked_headers.contains(&gid) {
                return Some(CanvasHit::GroupHeader { group: gid });
            }
        }
        // A group holding only groups has no terminal of its own to reach
        // its frame by.
        for gid in self.groups.ids() {
            if !checked_headers.contains(&gid) {
                if let Some(edges) = self.split_frame_edges(&groups_view, &gid, point, zoom, tol) {
                    return Some(CanvasHit::GroupFrame { group: gid, edges });
                }
            }
        }
        None
    }

    /// Record a spawn request; its effect carries the returned number and the terminal that
    /// answers it ([`TerminalAppeared::answering`]) takes `pending`.
    fn ask_spawn(&mut self, pending: PendingSpawn) -> u64 {
        let request = self.next_spawn_request;
        self.next_spawn_request += 1;
        self.pending_spawns.push_back((request, pending));
        request
    }

    /// Take spawn request `request` out of the queue, if it's still there.
    fn take_pending_spawn(&mut self, request: u64) -> Option<PendingSpawn> {
        let pos = self
            .pending_spawns
            .iter()
            .position(|(r, _)| *r == request)?;
        self.pending_spawns.remove(pos).map(|(_, pending)| pending)
    }

    /// Refuse `what` unless a person runs it (the wall's menus and palette): rmuxai starts an
    /// agent for a person only, and the control socket can be any process on the host (an
    /// agent, which runs `agent spawn` itself).
    fn person_only(&self, what: &str) -> Result<(), String> {
        if self.person_input {
            Ok(())
        } else {
            Err(format!(
                "{what} starts an agent as the person at this wall: from its menus or palette only (an agent runs `agent spawn`)"
            ))
        }
    }

    /// Take the expected agent `id` as its terminal arrives: placed where it was asked for, and
    /// focused only if focus hasn't moved since (a start's arrival can be seconds later).
    fn take_expected_agent(&mut self, id: &str) -> Option<PendingSpawn> {
        let pos = self.expected_agents.iter().position(|e| e.id == id)?;
        let expected = self.expected_agents.remove(pos);
        let mut pending = expected.pending;
        pending.take_focus =
            pending.take_focus && self.model.focused_id() == expected.focused_when_asked.as_deref();
        Some(pending)
    }

    fn focus(&mut self, id: Option<&str>, frame: bool) -> bool {
        self.pending_rekey_focus = None;
        let prev_focused = self.model.focused_id().map(str::to_owned);
        let Some(target_id) = id else {
            if prev_focused.is_some() {
                self.pending_cancel_scroll = true;
            }
            return self.model.set_focused_raw(None, false);
        };
        if self.model.terminal(target_id).is_none() {
            return false;
        }
        if prev_focused.as_deref() != Some(target_id) {
            self.pending_cancel_scroll = true;
        }
        if self.model.store().hidden(target_id) {
            self.show_terminal(target_id);
        }
        // A tab its column isn't showing: focus shows it (a tab clicked,
        // `⌘↑`/`⌘↓` along the column, a jump from the palette).
        if self.model.tab_hidden(target_id) {
            if let Some(gid) = self.groups.group_of(target_id) {
                let owned = target_id.to_owned();
                let _ = self.with_groups(|g, host| g.show_tab(host, &gid, &owned));
            }
        }
        self.model.set_focused_raw(Some(target_id), true);
        self.apply_z_order();
        if self.fullscreen.active() {
            let owned = target_id.to_owned();
            self.with_fullscreen(|fs, host| fs.on_focus(host, &owned));
        } else if self.desk_on_focus(target_id) {
            // Inside an entered desktop, its view follows (the one camera controller).
        } else if frame {
            self.frame_terminal(target_id);
        }
        self.model.notify_changed();
        true
    }

    /// The terminal `dir` steps along `from`'s column (negative is up), in
    /// member order, a `tabs` column's hidden tabs included (focusing it
    /// shows its tab, and carries fullscreen or maximize to it); `None` when
    /// `from` is in no column or the step goes past its end, where
    /// `wall.strip.focus up|down` moves on to the row above or below.
    fn column_step(&self, from: &str, dir: isize) -> Option<String> {
        let gid = self.groups.group_of(from)?;
        self.groups
            .column_step(&self.read_groups_view(), &gid, from, dir)
    }

    /// The `(cols, rows)` every new terminal is asked for: the
    /// `newTerminalSize` knob (`wall.spawn`, the `+` button, `wall.split`,
    /// `wall.attach`, `terminal.spawn`).
    fn new_terminal_cells(&self) -> (u32, u32) {
        self.model.config().new_terminal_cells()
    }

    fn dock_edges_with(&self, ui_covers: UiCovers) -> UiCovers {
        dock_edges_of(&self.model, ui_covers)
    }

    fn dock_edges(&self) -> UiCovers {
        self.dock_edges_with(self.ui_covers)
    }

    /// Compute the [`CameraPose`] that fits `rect` inside the viewport area left
    /// clear of docked panels and host UI covers (`dock_edges`), shifting the
    /// camera so `rect` centres in `[edges.left, view_w - edges.right]` and
    /// `[edges.top, view_h - edges.bottom]`.
    fn fit_target_in_dock(&self, rect: Rect, margin: f64, max_zoom: f64) -> CameraPose {
        let (vw, vh) = self.model.camera().view();
        let edges = self.dock_edges().clamp_to(vw, vh);
        let avail_w = (vw - edges.left - edges.right).max(1.0);
        let avail_h = (vh - edges.top - edges.bottom).max(1.0);
        let mut pose = crate::layout::fit_rect(rect, avail_w, avail_h, margin, max_zoom);
        let area_cx = (edges.left + avail_w * 0.5).clamp(0.0, vw);
        let area_cy = (edges.top + avail_h * 0.5).clamp(0.0, vh);
        if pose.zoom > 0.0 {
            pose.x += (vw * 0.5 - area_cx) / pose.zoom;
            pose.y -= (vh * 0.5 - area_cy) / pose.zoom;
        }
        pose
    }

    /// Focus `id` and bring it into view the least way ([`Self::reveal`]): the camera
    /// follow for focus cycling and history.
    fn focus_in_view(&mut self, id: &str) {
        self.focus_and_reveal(id);
    }

    fn frame_target(&self, id: &str) -> Option<CameraPose> {
        let entry = self.model.terminal(id)?;
        let geom = self.model.geometry();
        let cap = FRAME_MAX_LINE_PX / (geom.stride.y * entry.scale);
        let body = entry.body_rect(geom);
        let initial_rect = self
            .footprint_rect(id, self.model.camera().zoom())
            .unwrap_or(body);
        let first = self.fit_target_in_dock(initial_rect, DEFAULT_FIT_MARGIN, cap);
        let second_rect = self.footprint_rect(id, first.zoom).unwrap_or(body);
        Some(self.fit_target_in_dock(second_rect, DEFAULT_FIT_MARGIN, cap))
    }

    fn frame_terminal(&mut self, id: &str) -> bool {
        let Some(target) = self.frame_target(id) else {
            return false;
        };
        self.overview_saved_camera = None;
        self.pending_overview_pick = None;
        self.pending_quench_wheel = true;
        self.model.camera_mut().ease_to(target);
        self.model.notify_changed();
        true
    }

    fn fit_all(&mut self) -> bool {
        if self.fullscreen.active() {
            self.with_fullscreen(|fs, host| fs.exit(host));
        }
        let shown = self.model.shown_order();
        let zoom = self.model.camera().zoom();
        let first_rects: Vec<Rect> = shown
            .iter()
            .filter_map(|id| self.footprint_rect(id, zoom))
            .collect();
        let Some(all) = union_rect(&first_rects) else {
            return false;
        };
        self.pending_quench_wheel = true;
        let first = self.fit_target_in_dock(all, FIT_ALL_MARGIN, f64::INFINITY);
        let second_rects: Vec<Rect> = shown
            .iter()
            .filter_map(|id| self.footprint_rect(id, first.zoom))
            .collect();
        let target = union_rect(&second_rects)
            .map(|r| self.fit_target_in_dock(r, FIT_ALL_MARGIN, f64::INFINITY))
            .unwrap_or(first);
        self.model.camera_mut().ease_to(target);
        self.model.notify_changed();
        true
    }

    fn frame_group(&mut self, gid: &str) -> Result<bool, String> {
        self.groups.get(gid).map_err(|e| e.to_string())?;
        if self.fullscreen.active() {
            self.with_fullscreen(|fs, host| fs.exit(host));
        }
        let zoom = self.model.camera().zoom();
        let at = {
            let view = self.read_groups_view();
            self.groups
                .box_rect(&view, gid, zoom, None)
                .map_err(|e| e.to_string())?
        };
        let Some(first_box) = at else {
            return Ok(false);
        };
        self.overview_saved_camera = None;
        self.pending_overview_pick = None;
        self.pending_quench_wheel = true;
        let first = self.fit_target_in_dock(first_box, FIT_ALL_MARGIN, f64::INFINITY);
        let second_box = {
            let view = self.read_groups_view();
            self.groups
                .box_rect(&view, gid, first.zoom, None)
                .map_err(|e| e.to_string())?
        };
        let target = second_box
            .map(|b| self.fit_target_in_dock(b, FIT_ALL_MARGIN, f64::INFINITY))
            .unwrap_or(first);
        self.model.camera_mut().ease_to(target);
        self.model.notify_changed();
        Ok(true)
    }

    // ── units and strips (`wall.strip.*`, [`crate::strips`], 2026-12-11) ─────────

    /// Every terminal column `gid` holds that is not hidden, in member order,
    /// a `tabs` column's tabs it isn't showing included: the column's
    /// membership (its slot's heirs, its row, its waiting agents), not what
    /// it draws ([`Self::group_pane_order`]).
    fn unit_members(&self, gid: &str) -> Vec<String> {
        self.groups.group(gid).map_or_else(Vec::new, |g| {
            g.members
                .iter()
                .filter(|m| self.model.is_unhidden(m))
                .cloned()
                .collect()
        })
    }

    /// The unit terminal `id` is in: its column, or itself.
    fn unit_of(&self, id: &str) -> String {
        self.groups.group_of(id).unwrap_or_else(|| id.to_owned())
    }

    /// Whether `id` names a unit on the wall, shown or not: a column, or a
    /// terminal in none, mounted or still kept by the store (one that has not come
    /// back yet after a restart or a reconnect keeps its slot until it is forgotten).
    fn unit_exists(&self, id: &str) -> bool {
        self.groups.group(id).is_some()
            || ((self.model.terminal(id).is_some() || self.model.store().knows_terminal(id))
                && self.groups.group_of(id).is_none())
    }

    /// Every shown unit with its outer box (frame and header, or window, title bar
    /// and Agent View) at `zoom`, in no set order: what [`Self::units`] orders.
    fn unit_list(&self, zoom: f64) -> Vec<WallUnit> {
        let view = self.read_groups_view();
        let mut units = Vec::new();
        for gid in self.groups.ids() {
            let members = self.unit_members(&gid);
            if members.is_empty() {
                continue;
            }
            let Ok(Some(rect)) = self.groups.box_rect(&view, &gid, zoom, None) else {
                continue;
            };
            units.push(WallUnit {
                id: gid,
                group: true,
                members,
                rect,
            });
        }
        for id in self.model.shown_order() {
            if self.groups.group_of(&id).is_some() {
                continue;
            }
            let Some(rect) = self.footprint_rect(&id, zoom) else {
                continue;
            };
            units.push(WallUnit {
                members: vec![id.clone()],
                id,
                group: false,
                rect,
            });
        }
        units
    }

    /// The wall's units, the one list of them (`⌘1`…`⌘9`, group cycling, the strips):
    /// each top-level group with a shown terminal (nested groups ride in it) and each
    /// shown terminal in no group, with its box at `zoom`. With strips on, in row
    /// order (rows top to bottom, each left to right), then the ones off the rows in
    /// reading order; with strips off, all in reading order.
    fn units(&self, zoom: f64) -> Vec<WallUnit> {
        let mut units = self.unit_list(zoom);
        let items: Vec<ReadingItem> = units
            .iter()
            .map(|u| ReadingItem::new(u.id.clone(), u.rect))
            .collect();
        let rank: HashMap<String, usize> = reading_order(&items)
            .into_iter()
            .enumerate()
            .map(|(i, id)| (id, i))
            .collect();
        let strips = self.model.store().strips();
        let on = self.model.config().strips;
        units.sort_by_cached_key(|u| {
            let slot = if on { strips.find(&u.id) } else { None };
            (
                slot.is_none(),
                slot.unwrap_or((0, 0)),
                rank.get(&u.id).copied().unwrap_or(usize::MAX),
            )
        });
        units
    }

    /// The units as the strips see them: each with the row its section gives it.
    fn strip_units(&self, units: &[WallUnit]) -> Vec<crate::strips::StripUnit> {
        let by = self.model.config().arrange_by;
        units
            .iter()
            .map(|u| crate::strips::StripUnit {
                id: u.id.clone(),
                row: crate::strips::row_for_section(by, &by.section_of(&u.members[0])),
                members: u.members.clone(),
                w: u.rect.width(),
                h: u.rect.height(),
            })
            .collect()
    }

    /// The unit last focused that is on a row: a new unit goes right of it.
    fn strip_anchor(&self) -> Option<String> {
        let strips = self.model.store().strips();
        self.model
            .focused_id()
            .map(str::to_owned)
            .into_iter()
            .chain(self.model.focus_history().iter().rev().cloned())
            .filter(|t| self.model.terminal(t).is_some())
            .map(|t| self.unit_of(&t))
            .find(|u| strips.find(u).is_some())
    }

    /// Each terminal an agent spawned, with the unit of the agent that spawned it.
    fn spawner_units(&self) -> HashMap<String, String> {
        self.graph_view()
            .edges
            .iter()
            .filter(|e| e.kind == crate::graph::EdgeKind::Spawn)
            .filter_map(|e| {
                let to = e.to_terminal.clone()?;
                let from = e.from_terminal.as_deref()?;
                Some((to, self.unit_of(from)))
            })
            .collect()
    }

    /// Bring the store's rows in step with the wall ([`crate::strips::reconcile`]):
    /// gone units give up their slots (to whatever now holds their terminals), new
    /// ones get one. Whether the rows changed.
    fn reconcile_strips(&mut self, units: &[WallUnit]) -> bool {
        let strip_units = self.strip_units(units);
        let mut state = self.model.store().strips().clone();
        let new_ones = strip_units.iter().any(|u| !state.holds(&u.id));
        let spawners = if new_ones {
            self.spawner_units()
        } else {
            HashMap::new()
        };
        let anchor = self.strip_anchor();
        let changed = {
            let exists = |id: &str| self.unit_exists(id);
            // A column a store from before columns had nested goes right of
            // its old parent's; any other new unit, right of its spawner's.
            let spawner = |u: &crate::strips::StripUnit| {
                self.model
                    .store()
                    .unnested_from(&u.id)
                    .filter(|p| self.unit_exists(p))
                    .map(str::to_owned)
                    .or_else(|| {
                        u.members
                            .iter()
                            .find_map(|m| spawners.get(m).cloned())
                            .filter(|s| *s != u.id)
                    })
            };
            crate::strips::reconcile(
                &mut state,
                &strip_units,
                &crate::strips::Hints {
                    exists: &exists,
                    anchor: anchor.as_deref(),
                    spawner: &spawner,
                    members_before: &self.strip_members,
                },
            )
        };
        let mut members = std::mem::take(&mut self.strip_members);
        members.retain(|id, _| self.unit_exists(id));
        members.extend(units.iter().map(|u| (u.id.clone(), u.members.clone())));
        self.strip_members = members;
        if changed {
            self.model.store_mut().set_strips(state);
        }
        changed
    }

    /// The gap between two units on a row, and between two rows.
    fn strip_gaps(&self) -> (f64, f64) {
        let cfg = self.model.config();
        (cfg.arrange_gap, cfg.arrange_row_gap)
    }

    /// Where the rows sit (their origin, kept in the store once set) and their units'
    /// boxes, laid out at the reading zoom from `units` measured at it.
    fn strip_bands_of(&self, units: &[WallUnit]) -> Vec<crate::strips::RowBand> {
        let state = self.model.store().strips();
        let sizes: HashMap<String, (f64, f64)> = units
            .iter()
            .map(|u| (u.id.clone(), (u.rect.width(), u.rect.height())))
            .collect();
        let origin = match state.origin {
            Some([x, y]) => Point::new(x, y),
            None => {
                let on_rows: Vec<Rect> = units
                    .iter()
                    .filter(|u| state.find(&u.id).is_some())
                    .map(|u| u.rect)
                    .collect();
                match union_rect(&on_rows) {
                    Some(all) => Point::new(all.min_x, all.max_y),
                    None => return Vec::new(),
                }
            }
        };
        let (gap, row_gap) = self.strip_gaps();
        crate::strips::layout(state, &sizes, origin, gap, row_gap)
    }

    /// The rows as they are laid out now.
    fn strip_bands(&self) -> Vec<crate::strips::RowBand> {
        self.strip_bands_of(&self.unit_list(self.arrange_zoom()))
    }

    /// What the rows' layout hangs on: the rows, and each shown unit's size in whole
    /// world units at the reading zoom (so a zoom alone lays nothing out).
    fn strips_key(&self, units: &[WallUnit]) -> StripsKey {
        let mut sizes: Vec<(String, i64, i64)> = units
            .iter()
            .map(|u| {
                (
                    u.id.clone(),
                    u.rect.width().round() as i64,
                    u.rect.height().round() as i64,
                )
            })
            .collect();
        sizes.sort();
        (self.model.store().strips().clone(), sizes)
    }

    /// Move every unit on a row to its spot ([`crate::strips::layout`]); `units` are
    /// measured at the reading zoom. The first layout keeps the rows' origin where the
    /// top-left of what is on them was. When the rows moved the focused terminal's
    /// slot (a unit left of it came, went or grew; a keyboard move), or it got its
    /// first slot, the camera goes with it (an ease in flight too), so what a person
    /// reads stays where it was on screen; a unit put back in its own slot (a
    /// cancelled drag) or dropped by hand moves no camera. How many moved.
    fn lay_strips(&mut self, units: &[WallUnit]) -> usize {
        let bands = self.strip_bands_of(units);
        if self.model.store().strips().origin.is_none() {
            if let Some(first) = bands.first() {
                let mut state = self.model.store().strips().clone();
                state.origin = Some([first.rect.min_x, first.rect.max_y]);
                self.model.store_mut().set_strips(state);
            }
        }
        let focused_unit = self.model.focused_id().map(|id| self.unit_of(id));
        let dropped = self.strip_dropped.take();
        let mut moved = 0;
        let mut focused_shift = None;
        let spots = crate::strips::spots(&bands);
        for spot in &spots {
            // A drop by hand moves no camera, whichever unit has focus: what was
            // dropped stays where it was let go on screen.
            if focused_unit.as_deref() != Some(spot.id.as_str()) || dropped.is_some() {
                continue;
            }
            // A unit that had a slot: how far its slot moved (none when it is only
            // put back in it). One getting its first slot (new, or the session's
            // first layout): how far it moved, so a framing of it follows it.
            focused_shift = match self.strip_spots.get(&spot.id) {
                Some(was) => Some((spot.top_left.x - was.x, spot.top_left.y - was.y, false)),
                None => units.iter().find(|u| u.id == spot.id).map(|u| {
                    (
                        spot.top_left.x - u.rect.min_x,
                        spot.top_left.y - u.rect.max_y,
                        true,
                    )
                }),
            };
        }
        self.strip_spots = spots.iter().map(|s| (s.id.clone(), s.top_left)).collect();
        for spot in spots {
            let Some(unit) = units.iter().find(|u| u.id == spot.id) else {
                continue;
            };
            let (dx, dy) = (
                spot.top_left.x - unit.rect.min_x,
                spot.top_left.y - unit.rect.max_y,
            );
            if dx.abs() < 1e-6 && dy.abs() < 1e-6 {
                continue;
            }
            if unit.group {
                if WallApi::group_move(self, &spot.id, dx, dy).is_err() {
                    continue;
                }
            } else if let Some(pos) = self
                .model
                .terminal(&spot.id)
                .map(|t| Point::new(t.position.x + dx, t.position.y + dy))
            {
                self.model.set_terminal_position(&spot.id, pos);
                self.model.remember_position(&spot.id);
            }
            moved += 1;
        }
        if let Some((dx, dy, first)) =
            focused_shift.filter(|(dx, dy, _)| dx.abs() > 1e-6 || dy.abs() > 1e-6)
        {
            let cam = self.model.camera_mut();
            // A unit getting its first slot was never seen where it landed: a framing
            // of it in flight just lands on its slot, the view does not jump. Else
            // the camera goes where the slot went, an ease in flight with it.
            if !(first && cam.shift_target_by(dx, dy)) {
                cam.shift_by(dx, dy);
            }
        }
        if moved > 0 {
            self.model.notify_changed();
        }
        moved
    }

    /// The zoom arranging measures title bars and headers at, whatever the camera's: the
    /// one that frames a terminal for reading (a row [`FRAME_MAX_LINE_PX`] tall), so an
    /// arrangement does not hang on how far out the camera was when it was made.
    /// Per-frame: when the desktops' view changed (the window, the docked panels, the
    /// kit's covers, the font), every desktop is laid out for the new one once it has
    /// settled ([`crate::fullscreen::REFIT_SETTLE_MS`] after the last change, as a
    /// fullscreen refit does), so a window dragged to a new size resizes each pane once.
    /// The first view is laid at once. Whether a relayout is still waiting.
    fn settle_desktops(&mut self, now_ms: f64) -> bool {
        let view = desk_view_of(&self.model, self.ui_covers);
        if view.0 <= 0.0 || view.1 <= 0.0 || self.desk_view_laid == Some(view) {
            self.desk_pending = None;
            return false;
        }
        if self.desk_view_laid.is_some() {
            // Each further change starts the wait again.
            let at = match self.desk_pending {
                Some((pending, at)) if pending == view => at,
                _ => {
                    let at = now_ms + crate::fullscreen::REFIT_SETTLE_MS;
                    self.desk_pending = Some((view, at));
                    at
                }
            };
            if now_ms < at {
                return true;
            }
        }
        self.desk_view_laid = Some(view);
        self.desk_pending = None;
        let _ = self.with_groups(|g, host| g.relayout_all(host));
        self.desk_keep_framed();
        self.model.notify_changed();
        false
    }

    fn arrange_zoom(&self) -> f64 {
        reading_zoom(&self.model)
    }

    /// With strips on, keep the rows in step with the wall and laid out: the one place
    /// units are placed (called at the top of [`Self::record_layout`]). A unit that
    /// came, went or changed size, or a verb that changed the rows, lays them out
    /// again; a move alone does not, so a unit a person drags stays until it is
    /// dropped. Fullscreen lays nothing out.
    fn keep_arranged(&mut self) {
        if !self.model.config().strips || self.fullscreen.active() {
            return;
        }
        let units = self.unit_list(self.arrange_zoom());
        self.reconcile_strips(&units);
        // A unit being dragged stays under the pointer: the rows are laid out when
        // the gesture ends (dropped or cancelled).
        if self.pointer_busy {
            return;
        }
        let due = std::mem::take(&mut self.strips_due);
        if !due && self.strips_laid.as_ref() == Some(&self.strips_key(&units)) {
            return;
        }
        self.lay_strips(&units);
        self.strips_laid = Some(self.strips_key(&units));
    }

    /// `wall.arrange`: every unit on a row of its section goes to that row (a person's
    /// own rows and floating units stay), the rows are laid out, and the camera shows
    /// it all. Works with strips off too, once. How many units moved.
    fn arrange_wall(&mut self) -> usize {
        if self.fullscreen.active() {
            self.with_fullscreen(|fs, host| fs.exit(host));
        }
        let units = self.unit_list(self.arrange_zoom());
        self.reconcile_strips(&units);
        let mut state = self.model.store().strips().clone();
        for unit in self.strip_units(&units) {
            let Some((r, _)) = state.find(&unit.id) else {
                continue;
            };
            let row = state.rows[r].id.clone();
            if row != unit.row && crate::strips::row_rank(&row).is_some() {
                let end = state
                    .rows
                    .iter()
                    .find(|x| x.id == unit.row)
                    .map_or(0, |x| x.slots.len());
                state.insert(&unit.id, &unit.row, end);
            }
        }
        self.model.store_mut().set_strips(state);
        let moved = self.lay_strips(&units);
        self.strips_laid = Some(self.strips_key(&units));
        self.fit_all();
        moved
    }

    /// The units in the order a person counts them (`⌘1`…`⌘9`, `wall.go`).
    fn units_in_reading_order(&self) -> Vec<(String, bool)> {
        self.units(self.model.camera().zoom())
            .into_iter()
            .map(|u| (u.id, u.group))
            .collect()
    }

    /// Focus and frame unit `id` (a group or a lone shown terminal).
    fn focus_and_frame_unit(&mut self, id: &str, is_group: bool) -> Result<String, String> {
        if !is_group {
            self.focus(Some(id), true);
            return Ok(id.to_owned());
        }
        let focused = self.model.focused_id().map(str::to_owned);
        let target = focused
            .filter(|f| self.unit_of(f) == id)
            .or_else(|| self.group_pane_order(id).into_iter().next());
        if let Some(t) = &target {
            self.focus(Some(t), false);
        }
        self.frame_group(id)?;
        Ok(id.to_owned())
    }

    /// Go to the `n`th unit (from 1) in reading order: focus its terminal (the one
    /// focused already when it is in that unit, else its first) and frame it.
    fn go_to_unit(&mut self, n: usize) -> Result<String, String> {
        let units = self.units_in_reading_order();
        let Some((id, is_group)) = n.checked_sub(1).and_then(|i| units.get(i)).cloned() else {
            return Err(format!("no unit {n}: the wall has {}", units.len()));
        };
        // A desktop is entered (⌘1…⌘9).
        if self.groups.desktop(&id).is_some() {
            self.desk_enter(&id)?;
            return Ok(id);
        }
        self.focus_and_frame_unit(&id, is_group)
    }

    /// Go to unit `id` (a group id or a lone shown terminal id): focus and frame it.
    fn go_to_unit_id(&mut self, id: &str) -> Result<String, String> {
        if self.groups.group(id).is_some() {
            if self.unit_members(id).is_empty() {
                return Err(format!("no shown terminal in unit '{id}'"));
            }
            return self.focus_and_frame_unit(id, true);
        }
        if self.model.is_shown(id) && self.groups.group_of(id).is_none() {
            return self.focus_and_frame_unit(id, false);
        }
        Err(format!("no unit '{id}'"))
    }

    /// Focus and frame the next (`dir >= 0`) or previous (`dir < 0`) shown terminal
    /// whose agent is waiting on a person, in [`crate::desktop_view::DesktopsView`] row
    /// and column order.
    fn attention(&mut self, dir: i32) -> Option<String> {
        let view = self.desktops_view();
        let order: Vec<String> = view
            .desktops()
            .flat_map(|d| d.panes().map(str::to_owned))
            .collect();
        let waiting: Vec<bool> = order
            .iter()
            .map(|id| self.terminal_needs_attention(id))
            .collect();
        if !waiting.iter().any(|&w| w) {
            return None;
        }
        let cur = self
            .model
            .focused_id()
            .and_then(|f| order.iter().position(|id| id == f));
        let pick = if dir >= 0 {
            match cur {
                Some(i) => (i + 1..order.len()).chain(0..=i).find(|&idx| waiting[idx]),
                None => (0..order.len()).find(|&idx| waiting[idx]),
            }
        } else {
            match cur {
                Some(i) => (0..i)
                    .rev()
                    .chain((i..order.len()).rev())
                    .find(|&idx| waiting[idx]),
                None => (0..order.len()).rev().find(|&idx| waiting[idx]),
            }
        }?;
        let target = order[pick].clone();
        self.focus(Some(&target), true);
        Some(target)
    }

    /// Move the camera immediately so the visible viewport beside the UI centers on
    /// world `(x, y)` at the current zoom (used by the minimap's viewport drag).
    fn pan_to(&mut self, x: f64, y: f64) -> Result<(), String> {
        if !x.is_finite() || !y.is_finite() {
            return Err("wall.pan: coordinates must be finite numbers".into());
        }
        if self.fullscreen.active() {
            return Err("cannot pan while fullscreen".into());
        }
        let mut pose = self.model.camera().pose();
        let zoom = pose.zoom;
        let (vw, vh) = self.model.camera().view();
        let edges = self.dock_edges().clamp_to(vw, vh);
        let (ui_shift_x, ui_shift_y) = if zoom > 0.0 {
            (
                0.5 * ((edges.left - edges.right) / zoom),
                0.5 * ((edges.bottom - edges.top) / zoom),
            )
        } else {
            (0.0, 0.0)
        };
        pose.x = x - ui_shift_x;
        pose.y = y - ui_shift_y;
        self.pending_quench_wheel = true;
        self.model.camera_mut().set_pose(pose);
        self.model.notify_view_changed();
        Ok(())
    }

    /// Cycle the focused unit's (column or lone terminal's) width through the
    /// `columnWidths` presets (fractions of the view width beside docked UI at
    /// [`Self::arrange_zoom`]), resizing every shown member of the unit.
    fn cycle_column_width(&mut self, step: i32) -> Result<(String, f64, usize), String> {
        if self.fullscreen.active() {
            return Err("cannot change column width while fullscreen".into());
        }
        let Some(focused) = self.model.focused_id().map(str::to_owned) else {
            return Err("nothing focused: focus a terminal first".into());
        };
        let unit_id = self.unit_of(&focused);
        let group_id = self.groups.group(&unit_id).map(|_| unit_id.clone());
        let zoom = self.arrange_zoom().max(1e-6);
        let (vw, _) = self.model.camera().view();
        let edges = self.dock_edges();
        let avail_w = (vw - edges.left - edges.right).max(1.0);
        let view_world_w = avail_w / zoom;
        let presets = self.model.config().column_width_presets();
        let geom = self.model.geometry();
        let focused_scale = self
            .model
            .terminal(&focused)
            .map_or(1.0, |e| e.scale.max(1e-6));
        let cur_w = if let Some(gid) = &group_id {
            let gv = self.read_groups_view();
            self.groups
                .box_rect(&gv, gid, zoom, None)
                .ok()
                .flatten()
                .map_or(0.0, |r| r.width())
        } else {
            self.model
                .terminal(&focused)
                .map_or(0.0, |e| e.body_rect(geom).width())
        };
        let cur_frac = cur_w / view_world_w;
        // Half a character column (plus small slack) so integer-col rounding doesn't stall cycling.
        let eps = (0.55 * geom.stride.x * focused_scale / view_world_w).max(0.015);
        let target_frac = pick_width_preset(&presets, cur_frac, eps, step);
        let target_unit_w = view_world_w * target_frac;

        let Some(gid) = group_id else {
            let Some((rows, scale)) = self.model.terminal(&focused).map(|e| (e.box_rows, e.scale))
            else {
                return Err(format!("no terminal '{focused}'"));
            };
            let cols = cols_for_world_width(target_unit_w, scale, geom);
            self.model.push_user_resize(&focused, cols, rows);
            self.model.notify_changed();
            return Ok((unit_id, target_frac, 1));
        };

        let pad = self.model.config().group_pad;
        let inner_w = (target_unit_w - 2.0 * pad).max(0.0);
        let members = self.unit_members(&gid);
        if let Some((origin, split_h)) = self
            .groups
            .group(&gid)
            .and_then(|g| g.origin.zip(g.split.as_ref().map(|s| s.h)))
        {
            let rect = Rect::from_top_left(origin.x, origin.y, inner_w, split_h);
            self.with_groups_user_resize(|g, host| g.resize_split(host, &gid, rect))
                .map_err(|e| e.to_string())?;
            self.model.notify_changed();
            return Ok((unit_id, target_frac, members.len()));
        }
        let mut count = 0usize;
        for tid in &members {
            if let Some((rows, scale)) = self.model.terminal(tid).map(|e| (e.box_rows, e.scale)) {
                let cols = cols_for_world_width(inner_w, scale, geom);
                self.model.push_user_resize(tid, cols, rows);
                count += 1;
            }
        }
        let _ = self.with_groups(|g, host| g.relayout(host, &gid));
        self.model.notify_changed();
        Ok((unit_id, target_frac, count))
    }

    /// Enter overview mode (`wall.overview on|toggle`, `⌘O`): save the current camera
    /// pose (exiting fullscreen first if active) and ease the camera to fit every row
    /// from [`Self::desktops_view`] beside docked UI.
    fn overview_enter(&mut self) -> Result<bool, String> {
        if self.fullscreen.active() {
            self.with_fullscreen(|fs, host| fs.exit(host));
        }
        let view = self.desktops_view();
        let mut units: Vec<(String, bool, Rect)> = view
            .rows
            .iter()
            .flat_map(|r| r.desktops.iter())
            .map(|d| (d.id.clone(), d.group, d.rect))
            .collect();
        if units.is_empty() {
            units = view
                .floating
                .iter()
                .map(|d| (d.id.clone(), d.group, d.rect))
                .collect();
        }
        let first_rects: Vec<Rect> = units.iter().map(|(_, _, r)| *r).collect();
        let Some(all) = union_rect(&first_rects) else {
            return Err("no shown terminal for overview".into());
        };
        if self.overview_saved_camera.is_none() {
            let saved = self
                .model
                .camera()
                .target()
                .unwrap_or_else(|| self.model.camera().pose());
            self.overview_saved_camera = Some(saved);
        }
        self.pending_overview_pick = None;
        self.pending_quench_wheel = true;
        let first = self.fit_target_in_dock(all, FIT_ALL_MARGIN, f64::INFINITY);
        let gv = self.read_groups_view();
        let second_rects: Vec<Rect> = units
            .iter()
            .filter_map(|(id, is_group, _)| {
                if *is_group {
                    self.groups
                        .box_rect(&gv, id, first.zoom, None)
                        .ok()
                        .flatten()
                } else {
                    self.footprint_rect(id, first.zoom)
                }
            })
            .collect();
        let target = union_rect(&second_rects)
            .map(|r| self.fit_target_in_dock(r, FIT_ALL_MARGIN, f64::INFINITY))
            .unwrap_or(first);
        self.model.camera_mut().ease_to(target);
        self.model.notify_changed();
        Ok(true)
    }

    /// Exit overview mode; when `restore_camera` is true (`Esc` or `⌘O`), ease the
    /// camera back to the pose saved when overview began.
    fn overview_exit(&mut self, restore_camera: bool) -> bool {
        self.pending_overview_pick = None;
        let Some(saved) = self.overview_saved_camera.take() else {
            return false;
        };
        if restore_camera {
            self.pending_quench_wheel = true;
            self.model.camera_mut().ease_to(saved);
        }
        self.model.notify_changed();
        true
    }

    /// Complete a click on desktop `uid` from overview: leave overview, focus
    /// `clicked_tid` if a specific pane was clicked, and enter/frame the desktop.
    fn overview_pick_desktop(&mut self, uid: &str, is_group: bool, clicked_tid: Option<&str>) {
        self.overview_exit(false);
        if let Some(tid) = clicked_tid {
            self.focus(Some(tid), false);
        }
        let _ = self.focus_and_frame_unit(uid, is_group);
    }

    /// Resolve a terminal id to `(unit_id, is_group, clicked_terminal_id)` for overview picking.
    fn overview_unit_for_terminal(&self, tid: &str) -> (String, bool, Option<String>) {
        let uid = self.unit_of(tid);
        if self.groups.group(&uid).is_some() {
            (uid, true, Some(tid.to_owned()))
        } else {
            (tid.to_owned(), false, None)
        }
    }

    /// Desktop under logical screen coordinates `(screen_x, screen_y)` for overview click-to-enter.
    fn overview_unit_at(
        &self,
        screen_x: f64,
        screen_y: f64,
    ) -> Option<(String, bool, Option<String>)> {
        if let Some(tid) = self.hit_map_label(screen_x, screen_y) {
            return Some(self.overview_unit_for_terminal(&tid));
        }
        let world = self.model.camera().to_world(Point::new(screen_x, screen_y));
        match self.hit(world) {
            Some(CanvasHit::Terminal { id, .. }) => Some(self.overview_unit_for_terminal(&id)),
            Some(CanvasHit::GroupHeader { group } | CanvasHit::GroupFrame { group, .. }) => {
                Some((group, true, None))
            }
            None => self
                .desktops_view()
                .desktops()
                .find(|d| d.rect.contains(world))
                .map(|d| (d.id.clone(), d.group, None)),
        }
    }

    /// The terminal to focus in `unit`: the one focused there last, else the
    /// tab a `tabs` column shows, else its last (`last`) or first.
    fn unit_target(&self, unit: &WallUnit, last: bool) -> Option<String> {
        // A tabs column's shown tab, what the person sees; else the member
        // focused last; else the first (or last) in order.
        unit.group
            .then(|| self.groups.shown_tab(&self.read_groups_view(), &unit.id))
            .flatten()
            .or_else(|| {
                self.model
                    .focus_history()
                    .iter()
                    .rev()
                    .find(|h| unit.members.contains(h))
                    .cloned()
            })
            .or_else(|| {
                if last {
                    unit.members.last().cloned()
                } else {
                    unit.members.first().cloned()
                }
            })
    }

    /// The shown units on each row, by row, as the camera's zoom measures them.
    fn rows_of_units(&self) -> Vec<Vec<WallUnit>> {
        let units = self.unit_list(self.model.camera().zoom());
        self.model
            .store()
            .strips()
            .rows
            .iter()
            .map(|row| {
                row.slots
                    .iter()
                    .filter_map(|id| units.iter().find(|u| &u.id == id).cloned())
                    .collect::<Vec<_>>()
            })
            .filter(|row: &Vec<WallUnit>| !row.is_empty())
            .collect()
    }

    /// Where the focused terminal's unit is among [`Self::rows_of_units`]: row, slot.
    fn focused_slot(&self, rows: &[Vec<WallUnit>]) -> Option<(usize, usize)> {
        let unit = self.unit_of(self.model.focused_id()?);
        rows.iter()
            .enumerate()
            .find_map(|(r, row)| row.iter().position(|u| u.id == unit).map(|i| (r, i)))
    }

    /// The unit on `row` nearest `x` across: the one a step up or down lands on.
    fn nearest_across(row: &[WallUnit], x: f64) -> usize {
        let mut best = 0;
        let mut best_d = f64::INFINITY;
        for (i, u) in row.iter().enumerate() {
            let d = if x < u.rect.min_x {
                u.rect.min_x - x
            } else if x > u.rect.max_x {
                x - u.rect.max_x
            } else {
                0.0
            };
            if d < best_d {
                best = i;
                best_d = d;
            }
        }
        best
    }

    /// `wall.strip.focus <dir>`: focus along the rows ([`StripDir`]); the camera
    /// follows ([`Self::reveal`]). With strips off, or on a floating unit, the arrows
    /// fall back to spatial focus (`wall.pane`). The terminal focused, if focus moved.
    fn strip_focus(&mut self, dir: StripDir) -> Result<Option<String>, String> {
        let rows = self.rows_of_units();
        let at = self.focused_slot(&rows);
        let spatial = |dir: StripDir| match dir {
            StripDir::Left => Some(Direction::Left),
            StripDir::Right => Some(Direction::Right),
            StripDir::Up => Some(Direction::Up),
            StripDir::Down => Some(Direction::Down),
            StripDir::First | StripDir::Last => None,
        };
        if !self.model.config().strips || (at.is_none() && self.model.focused_id().is_some()) {
            return match spatial(dir) {
                Some(d) => Ok(self.focus_pane(d)),
                None => Err(if self.model.config().strips {
                    "the focused terminal floats: it is on no row".into()
                } else {
                    "strips are off (wall.arrange auto on)".into()
                }),
            };
        }
        let Some((r, i)) = at else {
            // Nothing focused: the first unit of the first row.
            let Some(unit) = rows.first().and_then(|row| row.first()) else {
                return Ok(None);
            };
            let target = self.unit_target(unit, false);
            if let Some(t) = &target {
                self.focus_and_reveal(t);
            }
            return Ok(target);
        };
        let focused = self.model.focused_id().map(str::to_owned);
        let unit = &rows[r][i];
        let (unit, last) = match dir {
            StripDir::Left if i > 0 => (&rows[r][i - 1], false),
            StripDir::Right if i + 1 < rows[r].len() => (&rows[r][i + 1], false),
            StripDir::First if i > 0 => (&rows[r][0], false),
            StripDir::Last if i + 1 < rows[r].len() => (&rows[r][rows[r].len() - 1], false),
            StripDir::Up | StripDir::Down => {
                let down = dir == StripDir::Down;
                // Along the column first, its tabs included (the focus shows
                // the tab it lands on).
                let inside = focused
                    .as_deref()
                    .and_then(|f| self.column_step(f, if down { 1 } else { -1 }));
                if let Some(next) = inside {
                    self.focus_and_reveal(&next);
                    return Ok(Some(next));
                }
                let other = if down {
                    rows.get(r + 1)
                } else {
                    r.checked_sub(1).and_then(|q| rows.get(q))
                };
                let Some(other) = other else {
                    return Ok(None);
                };
                let x = unit.rect.centre().x;
                (&other[Self::nearest_across(other, x)], !down)
            }
            _ => return Ok(None),
        };
        let target = self.unit_target(unit, last);
        if let Some(t) = &target {
            self.focus_and_reveal(t);
        }
        Ok(target)
    }

    /// Focus `id` and bring it into view the least way ([`Self::reveal_focus`]).
    fn focus_and_reveal(&mut self, id: &str) {
        if self.fullscreen.active() {
            self.focus(Some(id), true);
            return;
        }
        self.focus(Some(id), false);
        self.reveal_focus(id);
    }

    /// Bring the focused terminal `id` into view: its whole unit when that fits at
    /// this zoom, else the terminal itself ([`Self::reveal`]).
    fn reveal_focus(&mut self, id: &str) -> bool {
        let zoom = self.camera_goal().zoom;
        let unit = self.unit_of(id);
        let unit_rect = self
            .unit_list(zoom)
            .into_iter()
            .find(|u| u.id == unit)
            .map(|u| u.rect);
        let own = self.footprint_rect(id, zoom);
        let rect = match (unit_rect, own) {
            (Some(u), _) if self.fits_view(u, zoom) => u,
            (_, Some(own)) => own,
            (Some(u), None) => u,
            (None, None) => return false,
        };
        self.reveal(rect)
    }

    /// Where the camera is going: its ease target, else where it is.
    fn camera_goal(&self) -> CameraPose {
        let cam = self.model.camera();
        cam.target().unwrap_or(cam.pose())
    }

    /// The part of the view framing keeps to, in screen px: beside docked panels and
    /// the kit's UI, a margin in from each edge (left, top, right, bottom).
    fn reveal_area(&self) -> (f64, f64, f64, f64) {
        let (vw, vh) = self.model.camera().view();
        let edges = self.dock_edges().clamp_to(vw, vh);
        let m = REVEAL_MARGIN_PX;
        (
            edges.left + m,
            edges.top + m,
            (vw - edges.right - m).max(edges.left + m),
            (vh - edges.bottom - m).max(edges.top + m),
        )
    }

    /// Whether `rect` fits [`Self::reveal_area`] at `zoom`.
    fn fits_view(&self, rect: Rect, zoom: f64) -> bool {
        let (l, t, r, b) = self.reveal_area();
        rect.width() * zoom <= r - l + 1e-6 && rect.height() * zoom <= b - t + 1e-6
    }

    /// Bring `rect` into the view beside the UI, panning the least it takes; zoom out
    /// (and centre it) only when it cannot fit at this zoom. The one camera follow for
    /// focus (strip focus, focus cycling, history). Whether the camera moves.
    fn reveal(&mut self, rect: Rect) -> bool {
        if self.fullscreen.active() {
            return false;
        }
        let goal = self.camera_goal();
        let zoom = goal.zoom;
        if zoom <= 0.0 {
            return false;
        }
        let target = if self.fits_view(rect, zoom) {
            let (vw, vh) = self.model.camera().view();
            let (l, t, r, b) = self.reveal_area();
            let sbox = goal.to_screen_box(rect, vw, vh);
            let dx = if sbox.left < l {
                sbox.left - l
            } else if sbox.right > r {
                sbox.right - r
            } else {
                0.0
            };
            let dy = if sbox.top < t {
                sbox.top - t
            } else if sbox.bottom > b {
                sbox.bottom - b
            } else {
                0.0
            };
            if dx.abs() < 0.5 && dy.abs() < 0.5 {
                return false;
            }
            CameraPose {
                x: goal.x + dx / zoom,
                y: goal.y - dy / zoom,
                zoom,
            }
        } else {
            self.fit_target_in_dock(rect, DEFAULT_FIT_MARGIN, zoom)
        };
        self.pending_quench_wheel = true;
        self.model.camera_mut().ease_to(target);
        self.model.notify_changed();
        true
    }

    /// The focused terminal's unit if it is on a row: its id, row and slot in the
    /// store's rows (hidden units included).
    fn focused_unit_slot(&self) -> Result<(String, usize, usize), String> {
        let focused = self
            .model
            .focused_id()
            .ok_or_else(|| "no terminal is focused".to_owned())?;
        let unit = self.unit_of(focused);
        let (r, i) = self
            .model
            .store()
            .strips()
            .find(&unit)
            .ok_or_else(|| format!("{unit} floats: it is on no row (wall.strip.float off)"))?;
        Ok((unit, r, i))
    }

    /// Give terminal `id`, just landed, its place on the rows as it was asked for
    /// ([`SpawnRows`]): floating, or right of another terminal's unit on that unit's
    /// row. Left to the rows' own rule otherwise, or when `id` joined a column, or
    /// the other unit is on no row.
    fn place_on_rows(&mut self, id: &str, how: &SpawnRows) {
        if self.groups.group_of(id).is_some() {
            return;
        }
        let mut state = self.model.store().strips().clone();
        match how {
            SpawnRows::Auto => return,
            SpawnRows::Float => {
                state.remove(id);
                state.floating.insert(id.to_owned());
            }
            SpawnRows::RightOf(of) => {
                let unit = self.unit_of(of);
                let Some((r, i)) = state.find(&unit) else {
                    return;
                };
                let row = state.rows[r].id.clone();
                state.insert(id, &row, i + 1);
            }
        }
        self.set_strips(state);
    }

    /// Write `state` as the rows and lay them out at the next layout.
    fn set_strips(&mut self, state: crate::strips::StripsState) {
        self.model.store_mut().set_strips(state);
        self.strips_due = true;
        self.model.notify_changed();
    }

    /// On the rows, terminals taken out of a column (`(terminal, column)`) go right
    /// beside it, in the order given: the counterpart of joining it. One out of a
    /// floating column floats; a column that dissolved leaves its slot to all its
    /// members ([`crate::strips::reconcile`]).
    fn beside_their_columns(&mut self, columns: &[(String, String)]) {
        if !self.model.config().strips || columns.is_empty() {
            return;
        }
        let mut state = self.model.store().strips().clone();
        let before = state.clone();
        for (id, gid) in columns.iter().rev() {
            if self.groups.group(gid).is_none() || self.groups.group_of(id).is_some() {
                continue;
            }
            if let Some((r, i)) = state.find(gid) {
                let row = state.rows[r].id.clone();
                state.insert(id, &row, i + 1);
            } else if state.floating.contains(gid) {
                state.remove(id);
                state.floating.insert(id.clone());
            }
        }
        if state != before {
            self.set_strips(state);
        }
    }

    /// The slot a unit centred at `x` takes on row `row_id`, among its other units.
    fn slot_by_x(&self, row_id: &str, unit: &str, x: f64) -> usize {
        let bands = self.strip_bands();
        let state = self.model.store().strips();
        let Some(band) = bands.iter().find(|b| b.id == row_id) else {
            return state
                .rows
                .iter()
                .find(|r| r.id == row_id)
                .map_or(0, |r| r.slots.len());
        };
        // Count in the store's slots, hidden units included, up to the shown unit
        // the drop lands after.
        let after: Vec<&String> = band
            .units
            .iter()
            .filter(|(id, r)| id != unit && r.centre().x < x)
            .map(|(id, _)| id)
            .collect();
        let row = state.rows.iter().find(|r| r.id == row_id);
        match (after.last(), row) {
            (Some(last), Some(row)) => row
                .slots
                .iter()
                .filter(|s| s.as_str() != unit)
                .position(|s| s == *last)
                .map_or(0, |p| p + 1),
            _ => 0,
        }
    }

    /// `wall.strip.move <dir>`: move the focused terminal along the rows. Left and
    /// right trade its unit's slot with the next unit's; up and down move the
    /// terminal within its column, and past the column's end move the unit to the row
    /// above or below (past the last row, a new row). With strips off, the arrows move
    /// a pane within its group (`wall.pane.move`).
    fn strip_move(&mut self, dir: StripDir) -> Result<String, String> {
        if !self.model.config().strips {
            let id = self
                .model
                .focused_id()
                .map(str::to_owned)
                .ok_or_else(|| "no terminal is focused".to_owned())?;
            let d = match dir {
                StripDir::Left => "left",
                StripDir::Right => "right",
                StripDir::Up => "up",
                StripDir::Down => "down",
                StripDir::First | StripDir::Last => {
                    return Err("strips are off (wall.arrange auto on)".into())
                }
            };
            return Ok(match WallApi::group_move_pane(self, &id, d)? {
                Some(o) => format!("{id} traded places with {o}"),
                None => format!("nothing {d} of {id} in its group"),
            });
        }
        let (unit, r, i) = self.focused_unit_slot()?;
        let mut state = self.model.store().strips().clone();
        match dir {
            StripDir::Left | StripDir::Right | StripDir::First | StripDir::Last => {
                let shown: Vec<String> = self
                    .rows_of_units()
                    .into_iter()
                    .flatten()
                    .map(|u| u.id)
                    .collect();
                let slots = &state.rows[r].slots;
                // The next shown unit that way, past hidden ones.
                let to = match dir {
                    StripDir::Left => slots[..i].iter().rposition(|s| shown.contains(s)),
                    StripDir::Right => slots[i + 1..]
                        .iter()
                        .position(|s| shown.contains(s))
                        .map(|p| p + i + 1),
                    StripDir::First => (i > 0).then_some(0),
                    _ => (i + 1 < slots.len()).then_some(slots.len() - 1),
                };
                let Some(to) = to else {
                    return Ok(format!("{unit} is at the row's end"));
                };
                let row_id = state.rows[r].id.clone();
                state.insert(&unit, &row_id, to);
                self.set_strips(state);
                Ok(format!("moved {unit} {}", dir.as_str()))
            }
            StripDir::Up | StripDir::Down => {
                let focused = self
                    .model
                    .focused_id()
                    .map(str::to_owned)
                    .unwrap_or_default();
                if unit != focused {
                    let d = if dir == StripDir::Up { "up" } else { "down" };
                    if let Ok(Some(other)) = WallApi::group_move_pane(self, &focused, d) {
                        return Ok(format!("{focused} traded places with {other}"));
                    }
                }
                let x = self
                    .unit_list(self.arrange_zoom())
                    .iter()
                    .find(|u| u.id == unit)
                    .map(|u| u.rect.centre().x)
                    .unwrap_or(0.0);
                let alone = state.rows[r].slots.len() == 1;
                let to_row = match dir {
                    StripDir::Up if r == 0 => {
                        return Ok(format!("{unit} is on the top row"));
                    }
                    StripDir::Up => state.rows[r - 1].id.clone(),
                    _ if r + 1 < state.rows.len() => state.rows[r + 1].id.clone(),
                    _ if alone => return Ok(format!("{unit} is alone on the last row")),
                    _ => state.new_row_id(),
                };
                let slot = self.slot_by_x(&to_row, &unit, x);
                state.insert(&unit, &to_row, slot);
                self.set_strips(state);
                Ok(format!("moved {unit} to row {to_row}"))
            }
        }
    }

    /// `wall.strip.consume <left|right>` (niri's consume-or-expel): a terminal in a
    /// column of two or more leaves it for a column of its own on that side; a
    /// terminal alone joins the column on that side (a lone terminal there and it
    /// make a new one). With strips off, `⌘[`/`⌘]` cycle focus as before.
    fn strip_consume(&mut self, right: bool) -> Result<String, String> {
        if !self.model.config().strips {
            return Ok(match self.cycle_focus(if right { 1 } else { -1 }) {
                Some(id) => format!("focused {id}"),
                None => "nothing to focus".into(),
            });
        }
        let focused = self
            .model
            .focused_id()
            .map(str::to_owned)
            .ok_or_else(|| "no terminal is focused".to_owned())?;
        let (unit, r, i) = self.focused_unit_slot()?;
        if unit != focused {
            // Expel: out of its column, into a column of its own beside it.
            WallApi::group_remove(self, std::slice::from_ref(&focused))?;
            let mut state = self.model.store().strips().clone();
            let row_id = state.rows[r].id.clone();
            let at = state.find(&unit).map_or(i, |(_, j)| j);
            state.insert(&focused, &row_id, if right { at + 1 } else { at });
            self.set_strips(state);
            return Ok(format!("{focused} left {unit}"));
        }
        let rows = self.rows_of_units();
        let (sr, si) = self
            .focused_slot(&rows)
            .ok_or_else(|| format!("{unit} is not shown on a row"))?;
        let next = if right {
            rows[sr].get(si + 1)
        } else {
            si.checked_sub(1).and_then(|j| rows[sr].get(j))
        };
        let Some(next) = next.cloned() else {
            return Ok(format!(
                "no column {} of {focused}",
                if right { "right" } else { "left" }
            ));
        };
        if next.group {
            WallApi::group_add(self, &next.id, std::slice::from_ref(&focused))?;
            self.strips_due = true;
            Ok(format!("{focused} joined {}", next.id))
        } else {
            let gid = WallApi::group_create(self, &[next.id.clone(), focused.clone()])?;
            self.strips_due = true;
            Ok(format!("{focused} and {} made {gid}", next.id))
        }
    }

    /// `wall.strip.float [on|off|toggle] [id]`: take terminal `id`'s unit (default: the
    /// focused terminal's) off the rows (it stays where it is), or put it back on its
    /// section's row where it stands across.
    fn strip_float(&mut self, mode: Option<&str>, id: Option<&str>) -> Result<String, String> {
        let focused = id
            .map(str::to_owned)
            .or_else(|| self.model.focused_id().map(str::to_owned))
            .ok_or_else(|| "no terminal is focused".to_owned())?;
        // A column's id names the column; a terminal's, the unit it is in.
        let unit = if self.groups.group(&focused).is_some() {
            focused.clone()
        } else {
            self.unit_of(&focused)
        };
        let mut state = self.model.store().strips().clone();
        let floats = state.floating.contains(&unit) || state.find(&unit).is_none();
        let on = match mode {
            None | Some("toggle") => !floats,
            Some("on") => true,
            Some("off") => false,
            Some(other) => {
                return Err(format!(
                    "wall.strip.float: expected on, off or toggle, got '{other}'"
                ))
            }
        };
        if on {
            state.remove(&unit);
            state.floating.insert(unit.clone());
            self.set_strips(state);
            return Ok(format!("{unit} floats"));
        }
        let units = self.unit_list(self.arrange_zoom());
        let Some(u) = units.iter().find(|u| u.id == unit) else {
            return Err(format!("{unit} is not shown"));
        };
        let row = self.strip_units(std::slice::from_ref(u))[0].row.clone();
        let slot = self.slot_by_x(&row, &unit, u.rect.centre().x);
        state.insert(&unit, &row, slot);
        self.set_strips(state);
        Ok(format!("{unit} is on row {row}"))
    }

    /// `wall.strip.sort`: put each row's units in name order, once. How many rows
    /// changed order.
    fn strip_sort(&mut self) -> usize {
        let mut state = self.model.store().strips().clone();
        let before = state.clone();
        let key = |id: &str| -> String {
            if self.groups.group(id).is_some() {
                self.groups
                    .name_of(id, &|t| self.model.shown_name(t))
                    .unwrap_or_else(|_| id.to_owned())
                    .to_lowercase()
            } else {
                self.model.name_of(id).to_lowercase()
            }
        };
        crate::strips::sort(&mut state, &key);
        let changed = state
            .rows
            .iter()
            .zip(&before.rows)
            .filter(|(a, b)| a != b)
            .count();
        self.set_strips(state);
        changed
    }

    // ── Inside a desktop (desktops D1) ──────────────────────────────────────

    /// Pane `id`'s desktop makes it its active pane, if it is not already.
    fn desk_remember_focus(&mut self, id: &str) {
        let Some(gid) = self.groups.group_of(id) else {
            return;
        };
        if self
            .groups
            .desktop(&gid)
            .is_none_or(|d| d.active_pane().map(String::as_str) == Some(id))
        {
            return;
        }
        let pane = id.to_owned();
        let _ = self.with_groups(|g, host| g.edit_desktop(host, &gid, |d| d.focus(&pane)));
    }

    /// The focused pane's desktop, with a copy of it.
    fn focused_desktop(&self) -> Option<(String, crate::desktop::Desktop)> {
        let gid = self.groups.group_of(self.model.focused_id()?)?;
        let d = self.groups.desktop(&gid)?.clone();
        Some((gid, d))
    }

    /// Edit the focused pane's desktop with `f` (given its view and spacing), lay it out
    /// again, keep focus on its active pane, and let the view of an entered desktop follow
    /// ([`Self::desk_follow`]). `None` when the focused pane is in no desktop.
    fn edit_focused_desktop<R>(
        &mut self,
        f: impl FnOnce(&mut crate::desktop::Desktop, (f64, f64), crate::desktop::Spacing) -> R,
    ) -> Option<Result<R, String>> {
        let (gid, d) = self.focused_desktop()?;
        let view = self.desk_view_size(&d);
        let spacing = self.desk_spacing();
        let out =
            match self.with_groups(|g, host| g.edit_desktop(host, &gid, |d| f(d, view, spacing))) {
                Ok(out) => out,
                Err(e) => return Some(Err(e.to_string())),
            };
        let active = self
            .groups
            .desktop(&gid)
            .and_then(|d| d.active_pane().cloned());
        if let Some(pane) = active {
            if self.model.focused_id() != Some(pane.as_str()) {
                self.model.set_focused_raw(Some(&pane), true);
            }
        }
        self.apply_z_order();
        if self.entered() == Some(gid.as_str()) {
            self.desk_follow(&gid, None);
        }
        self.model.notify_changed();
        Some(Ok(out))
    }

    /// `wall.desk.focus`: see [`crate::commands::WallApi::desk_focus`]. The pane that way
    /// is found on a copy of the desktop and focused through [`Self::focus`], so the
    /// desktop and its view take it the one way every focus move does.
    fn desk_focus_verb(&mut self, dir: &str) -> Result<Option<String>, String> {
        use crate::desktop::{Side, Vert};
        let strip = StripDir::parse(dir).ok_or_else(|| {
            format!("focus goes left, right, up, down, first or last, not '{dir}'")
        })?;
        let Some((_, d)) = self.focused_desktop() else {
            return WallCore::strip_focus(self, strip);
        };
        let mut next = d.clone();
        let moved = match strip {
            StripDir::Left => next.focus_column(Side::Left),
            StripDir::Right => next.focus_column(Side::Right),
            StripDir::Up => next.focus_pane(Vert::Up),
            StripDir::Down => next.focus_pane(Vert::Down),
            StripDir::First => {
                next.focus_column_first();
                next.active != d.active
            }
            StripDir::Last => {
                next.focus_column_last();
                next.active != d.active
            }
        };
        if moved {
            let target = next.active_pane().cloned();
            if let Some(t) = &target {
                self.focus(Some(t), true);
            }
            return Ok(target);
        }
        match strip {
            StripDir::Up | StripDir::Down => {
                let vert = if strip == StripDir::Up {
                    Vert::Up
                } else {
                    Vert::Down
                };
                Ok(self
                    .desk_cross(vert)
                    .then(|| self.model.focused_id().map(str::to_owned))
                    .flatten())
            }
            // At the strip's end: inside a desktop, nothing; on the canvas, along the rows.
            _ if self.entered().is_some() => Ok(None),
            _ => WallCore::strip_focus(self, strip),
        }
    }

    /// `wall.desk.move`: see [`crate::commands::WallApi::desk_move`].
    fn desk_move_verb(&mut self, dir: &str) -> Result<String, String> {
        use crate::desktop::{Side, Vert};
        let strip = StripDir::parse(dir)
            .filter(|d| !matches!(d, StripDir::First | StripDir::Last))
            .ok_or_else(|| format!("a pane moves left, right, up or down, not '{dir}'"))?;
        let moved = self.edit_focused_desktop(|d, _, _| match strip {
            StripDir::Left => d.move_column(Side::Left),
            StripDir::Right => d.move_column(Side::Right),
            StripDir::Up => d.move_pane(Vert::Up),
            _ => d.move_pane(Vert::Down),
        });
        match moved {
            None => WallCore::strip_move(self, strip),
            Some(Err(e)) => Err(e),
            Some(Ok(true)) => Ok(format!("moved {dir}")),
            Some(Ok(false)) => match strip {
                StripDir::Up | StripDir::Down => {
                    let vert = if strip == StripDir::Up {
                        Vert::Up
                    } else {
                        Vert::Down
                    };
                    if self.desk_send(vert) {
                        Ok(format!("moved to the desktop {dir}"))
                    } else {
                        Ok("nothing that way".into())
                    }
                }
                _ if self.entered().is_some() => Ok("at the end".into()),
                _ => WallCore::strip_move(self, strip),
            },
        }
    }

    /// `wall.desk.consume`: see [`crate::commands::WallApi::desk_consume`]. A pane whose
    /// desktop has nothing that way, on the canvas, goes along the rows as before.
    fn desk_consume_verb(&mut self, dir: &str) -> Result<String, String> {
        use crate::desktop::Side;
        let side = match dir {
            "left" => Side::Left,
            "right" => Side::Right,
            other => return Err(format!("consume takes left or right, not '{other}'")),
        };
        match self.edit_focused_desktop(|d, _, _| d.consume_or_expel(side)) {
            None => WallCore::strip_consume(self, side == Side::Right),
            Some(Err(e)) => Err(e),
            Some(Ok(true)) => Ok(format!("consumed or expelled {dir}")),
            Some(Ok(false)) if self.entered().is_some() => Ok("nothing that way".into()),
            Some(Ok(false)) => WallCore::strip_consume(self, side == Side::Right),
        }
    }

    /// `wall.desk.width`: the focused pane's column through `columnWidths`; a terminal in
    /// no desktop, as `wall.column.width` sizes it.
    fn desk_width_verb(&mut self, forward: bool) -> Result<String, String> {
        let presets = self.model.config().column_width_presets();
        match self.edit_focused_desktop(|d, view, spacing| {
            d.cycle_width(&presets, forward, view.0, spacing);
            d.columns.get(d.active).map(|c| c.width)
        }) {
            None => {
                let (id, fraction, _) = self.cycle_column_width(if forward { 1 } else { -1 })?;
                Ok(format!("{id}: width {}%", (fraction * 100.0).round()))
            }
            Some(Err(e)) => Err(e),
            Some(Ok(width)) => Ok(match width {
                Some(crate::desktop::Width::Proportion(p)) => {
                    format!("column width {}%", (p * 100.0).round())
                }
                Some(crate::desktop::Width::Fixed(w)) => format!("column width {w}"),
                None => "no column".into(),
            }),
        }
    }

    /// `wall.desk.height`: the focused pane through `deskHeights` (`None`: equal shares).
    fn desk_height_verb(&mut self, step: Option<bool>) -> Result<String, String> {
        let presets = self.model.config().desk_height_presets();
        self.edit_focused_desktop(|d, view, spacing| match step {
            Some(forward) => d.cycle_height(&presets, forward, view.1, spacing),
            None => d.reset_height(),
        })
        .unwrap_or_else(|| Err("the focused pane is in no desktop".into()))
        .map(|()| match step {
            Some(_) => "pane height stepped".into(),
            None => "pane heights shared equally".into(),
        })
    }

    /// `wall.desk.full`: the focused pane's column at full width (`None`: toggle).
    fn desk_full_verb(&mut self, on: Option<bool>) -> Result<String, String> {
        self.edit_focused_desktop(|d, _, _| {
            let now = d.columns.get(d.active).is_some_and(|c| c.full_width);
            if on.is_none_or(|want| want != now) {
                d.toggle_full_width();
            }
            d.columns.get(d.active).is_some_and(|c| c.full_width)
        })
        .unwrap_or_else(|| Err("the focused pane is in no desktop".into()))
        .map(|full| {
            if full {
                "full width".into()
            } else {
                "its own width".into()
            }
        })
    }

    /// `wall.desk.display`: the focused pane's column tabbed or stacked (`None`: toggle).
    fn desk_display_verb(&mut self, tabbed: Option<bool>) -> Result<String, String> {
        use crate::desktop::Display;
        match self.edit_focused_desktop(|d, _, _| {
            let now = d.columns.get(d.active).map(|c| c.display);
            let want = match tabbed {
                Some(true) => Display::Tabbed,
                Some(false) => Display::Normal,
                None if now == Some(Display::Tabbed) => Display::Normal,
                None => Display::Tabbed,
            };
            d.set_display(want);
            want
        }) {
            None => Err("the focused pane is in no desktop".into()),
            Some(Err(e)) => Err(e),
            Some(Ok(Display::Tabbed)) => Ok("tabbed".into()),
            Some(Ok(Display::Normal)) => Ok("stacked".into()),
        }
    }

    // ── Desktops on the canvas (desktops D2) ────────────────────────────────

    /// The spacing desktops lay their columns out with (`deskGap`, `deskPad`).
    fn desk_spacing(&self) -> crate::desktop::Spacing {
        let view = self.read_groups_view();
        self.groups.spacing(&view)
    }

    /// Desktop `d`'s view (w, h) in world units at scale 1: its own `size`, else the
    /// canvas viewport's ([`desk_view`]).
    fn desk_view_size(&self, d: &crate::desktop::Desktop) -> (f64, f64) {
        d.size
            .unwrap_or_else(|| desk_view_of(&self.model, self.ui_covers))
    }

    /// Where desktop `gid`'s view is in the world now: from its strip's top-left (the
    /// group's origin), the view's left edge along the strip ([`Desktop::view_x`]), the
    /// view's size, all drawn at the desktop's `scale`.
    ///
    /// [`Desktop::view_x`]: crate::desktop::Desktop::view_x
    fn desk_view_rect(&self, gid: &str) -> Option<Rect> {
        let d = self.groups.desktop(gid)?;
        let origin = self.groups.group(gid)?.origin?;
        let (w, h) = self.desk_view_size(d);
        let x = d.view_x(w, self.desk_spacing());
        let s = d.scale.max(1e-6);
        Some(Rect {
            min_x: origin.x + x * s,
            max_x: origin.x + (x + w) * s,
            min_y: origin.y - h * s,
            max_y: origin.y,
        })
    }

    /// The camera pose that frames desktop `gid`'s view exactly in the area beside the
    /// UI: at the reading zoom (over the desktop's scale), so its panes, laid out for
    /// that view, need no resize.
    fn desk_view_pose(&self, gid: &str) -> Option<CameraPose> {
        let rect = self.desk_view_rect(gid)?;
        Some(self.fit_target_in_dock(rect, 1.0, f64::INFINITY))
    }

    /// The desktop entered, if any.
    fn entered(&self) -> Option<&str> {
        self.entered
            .as_deref()
            .filter(|gid| self.groups.desktop(gid).is_some())
    }

    /// `wall.desk.enter <id>`: enter desktop `gid` (a desktop's id, or a pane's: its
    /// desktop): the camera eases to frame its view, and its active pane takes focus. From
    /// the canvas, where the camera was is kept for [`Self::desk_leave`].
    fn desk_enter(&mut self, id: &str) -> Result<String, String> {
        let gid = if self.groups.desktop(id).is_some() {
            id.to_owned()
        } else {
            self.groups
                .group_of(id)
                .filter(|g| self.groups.desktop(g).is_some())
                .ok_or_else(|| format!("no desktop '{id}'"))?
        };
        if self.fullscreen.active() {
            self.with_fullscreen(|fs, host| fs.exit(host));
        }
        if self.entered().is_none() {
            self.entered_from = Some(self.camera_goal());
        }
        self.entered = Some(gid.clone());
        // A pane named: it becomes the desktop's active one.
        if id != gid {
            let pane = id.to_owned();
            let _ = self.with_groups(|g, host| g.edit_desktop(host, &gid, |d| d.focus(&pane)));
        }
        let active = self
            .groups
            .desktop(&gid)
            .and_then(|d| d.active_pane().cloned());
        if let Some(pane) = active {
            self.model.set_focused_raw(Some(&pane), true);
            self.apply_z_order();
        }
        self.desk_frame(&gid);
        self.model.notify_changed();
        Ok(format!("entered {gid}"))
    }

    /// `wall.desk.leave`: back to the canvas, the camera where it was before entering
    /// (else showing the whole desktop). Focus stays.
    fn desk_leave(&mut self) -> Result<String, String> {
        let Some(gid) = self.entered.take() else {
            return Err("no desktop is entered".into());
        };
        let back = self.entered_from.take();
        match back {
            Some(pose) => self.model.camera_mut().ease_to(pose),
            None => {
                if let Some(rect) = self
                    .unit_list(self.model.camera().zoom())
                    .into_iter()
                    .find(|u| u.id == gid)
                    .map(|u| u.rect)
                {
                    self.reveal(rect);
                }
            }
        }
        self.model.notify_changed();
        Ok(format!("left {gid}"))
    }

    /// Ease the camera onto entered desktop `gid`'s view.
    fn desk_frame(&mut self, gid: &str) {
        if let Some(pose) = self.desk_view_pose(gid) {
            self.pending_quench_wheel = true;
            self.model.camera_mut().ease_to(pose);
        }
    }

    /// Focus moved to pane `id`. In the entered desktop, it becomes that desktop's active
    /// pane and the view follows its column ([`Desktop::view_target`], from the column
    /// active before); in another desktop while one is entered, that one is entered.
    /// Whether this desktop controller moves the camera (nothing else should then).
    ///
    /// [`Desktop::view_target`]: crate::desktop::Desktop::view_target
    fn desk_on_focus(&mut self, id: &str) -> bool {
        let Some(entered) = self.entered().map(str::to_owned) else {
            // On the canvas the desktop still remembers its active pane (a tabbed column
            // shows it); the camera is the canvas's.
            self.desk_remember_focus(id);
            return false;
        };
        let Some(gid) = self.groups.group_of(id) else {
            return false;
        };
        if gid != entered {
            return self.desk_enter(id).is_ok();
        }
        let pane = id.to_owned();
        let came_from = self.groups.desktop(&gid).map(|d| d.active);
        let _ = self.with_groups(|g, host| g.edit_desktop(host, &gid, |d| d.focus(&pane)));
        self.desk_follow(&gid, came_from);
        true
    }

    /// The view of entered desktop `gid` follows its active column the niri way
    /// (`deskCentering`), from column `came_from`; the offset is stored back and the
    /// camera eases there.
    fn desk_follow(&mut self, gid: &str, came_from: Option<usize>) {
        let Some(d) = self.groups.desktop(gid) else {
            return;
        };
        let spacing = self.desk_spacing();
        let (w, _) = self.desk_view_size(d);
        let centering = desk_centering(&self.model.config().desk_centering);
        let came_from = came_from.filter(|&c| c != d.active);
        let x = d.view_target(w, spacing, centering, came_from);
        let _ =
            self.with_groups(|g, host| g.edit_desktop(host, gid, |d| d.set_view_x(x, w, spacing)));
        self.desk_frame(gid);
    }

    /// The desktop `id` names (a desktop's id, or a pane's: its desktop), default the
    /// focused pane's.
    fn desk_named(&self, id: Option<&str>) -> Result<String, String> {
        let id = match id {
            Some(id) => id.to_owned(),
            None => self
                .model
                .focused_id()
                .map(str::to_owned)
                .ok_or_else(|| "no pane is focused".to_owned())?,
        };
        if self.groups.desktop(&id).is_some() {
            return Ok(id);
        }
        self.groups
            .group_of(&id)
            .filter(|g| self.groups.desktop(g).is_some())
            .ok_or_else(|| format!("no desktop '{id}'"))
    }

    /// Desktop `gid` changed its view (size, scale): the rows lay out again, and when it
    /// is the one entered, the camera frames its view again.
    fn desk_reframe(&mut self, gid: &str) {
        self.strips_due = true;
        if self.entered() == Some(gid) {
            self.desk_frame(gid);
        }
        self.model.notify_changed();
    }

    /// The desktops laid out again for a changed view ([`Self::settle_desktops`]): the
    /// entered one stays framed exactly (a jump: the view itself changed under the camera).
    fn desk_keep_framed(&mut self) {
        if let Some(gid) = self.entered().map(str::to_owned) {
            if let Some(pose) = self.desk_view_pose(&gid) {
                self.model.camera_mut().set_pose(pose);
            }
        }
    }

    /// Whether the wall keeps every terminal in a desktop.
    fn desktops_on(&self) -> bool {
        self.model.config().strips
    }

    /// The terminal whose agent spawned terminal `id` (a team's lead), if any.
    fn spawner_of(&self, id: &str) -> Option<String> {
        self.graph_view()
            .edges
            .iter()
            .filter(|e| e.kind == crate::graph::EdgeKind::Spawn)
            .find(|e| e.to_terminal.as_deref() == Some(id))
            .and_then(|e| e.from_terminal.clone())
    }

    /// Every terminal lives in a desktop (desktops D2): one that arrived in none goes, in
    /// order, as a new column right of its lead in the lead's desktop (a team's agent); as
    /// a new column right of the active one in the entered desktop; else into a desktop of
    /// its own, which takes over the row slot it had ([`crate::strips::reconcile`]).
    fn adopt_loose_terminals(&mut self) {
        if !self.desktops_on() || self.fullscreen.active() {
            return;
        }
        let loose: Vec<String> = self
            .model
            .order()
            .iter()
            .filter(|id| self.groups.group_of(id).is_none())
            .cloned()
            .collect();
        for id in loose {
            let width = self.desk_new_width();
            let lead = self
                .spawner_of(&id)
                .and_then(|lead| Some((self.groups.group_of(&lead)?, lead)))
                .filter(|(g, _)| self.groups.desktop(g).is_some());
            let into = match lead {
                Some((gid, lead)) => {
                    let at = self
                        .groups
                        .desktop(&gid)
                        .and_then(|d| d.find(&lead))
                        .map(|(c, _)| c + 1);
                    Some((gid, at))
                }
                None => self.entered().map(|g| (g.to_owned(), None)),
            };
            let pane = id.clone();
            let placed = match into {
                Some((gid, at)) => self
                    .with_groups(|g, host| {
                        g.edit_desktop(host, &gid, |d| {
                            d.add_column(pane.clone(), width, at, true);
                        })
                    })
                    .is_ok(),
                None => self
                    .with_groups(|g, host| g.create_desktop(host, &pane))
                    .is_ok(),
            };
            if placed {
                self.strips_due = true;
            }
        }
    }

    /// The width a pane arriving in a desktop as a new column gets.
    fn desk_new_width(&self) -> crate::desktop::Width {
        crate::desktop::Width::Proportion(self.model.config().desk_new_width)
    }

    /// The desktop above or below desktop `gid` on the rows: on the next row that way,
    /// the one nearest across to it.
    fn desk_beside(&self, gid: &str, dir: crate::desktop::Vert) -> Option<String> {
        let rows = self.rows_of_units();
        let (r, i) = rows
            .iter()
            .enumerate()
            .find_map(|(r, row)| row.iter().position(|u| u.id == gid).map(|i| (r, i)))?;
        let to = match dir {
            crate::desktop::Vert::Up => r.checked_sub(1)?,
            crate::desktop::Vert::Down => r + 1,
        };
        let row = rows.get(to)?;
        let x = rows[r][i].rect.centre().x;
        let j = Self::nearest_across(row, x);
        Some(row[j].id.clone()).filter(|id| self.groups.desktop(id).is_some())
    }

    /// Go to desktop `gid`'s active pane: entered, when a desktop is; else focused, the
    /// camera revealing it on the canvas.
    fn desk_go(&mut self, gid: &str) -> Result<Option<String>, String> {
        if self.entered().is_some() {
            self.desk_enter(gid)?;
            return Ok(self.model.focused_id().map(str::to_owned));
        }
        let pane = self
            .groups
            .desktop(gid)
            .and_then(|d| d.active_pane().cloned())
            .ok_or_else(|| format!("desktop '{gid}' has no pane"))?;
        self.focus_and_reveal(&pane);
        Ok(Some(pane))
    }

    /// `⌘↑` `⌘↓` past the end of a column: to the desktop above or below on the rows.
    /// Called by the in-desktop focus verb (D1) when the focused pane's column has nothing
    /// further that way. Whether it crossed.
    pub(crate) fn desk_cross(&mut self, dir: crate::desktop::Vert) -> bool {
        let Some(gid) = self
            .model
            .focused_id()
            .and_then(|f| self.groups.group_of(f))
        else {
            return false;
        };
        match self.desk_beside(&gid, dir) {
            Some(to) => self.desk_go(&to).is_ok(),
            None => false,
        }
    }

    /// Move pane `id` out of its desktop into desktop `to`, as a new column right of the
    /// active one there, and go with it. A desktop left with no pane goes.
    fn desk_move_pane_to(&mut self, id: &str, to: &str) -> Result<String, String> {
        let from = self
            .groups
            .group_of(id)
            .ok_or_else(|| format!("{id} is in no desktop"))?;
        if from == to {
            return Ok(format!("{id} is in {to} already"));
        }
        if self.groups.desktop(to).is_none() {
            return Err(format!("no desktop '{to}'"));
        }
        let width = self.desk_new_width();
        let pane = id.to_owned();
        self.with_groups(|g, host| g.edit_desktop(host, &from, |d| d.remove(&pane)))
            .map_err(|e| e.to_string())?;
        self.with_groups(|g, host| {
            g.edit_desktop(host, to, |d| {
                d.add_column(pane.clone(), width, None, true);
            })
        })
        .map_err(|e| e.to_string())?;
        self.strips_due = true;
        self.desk_go(to)?;
        Ok(format!("{id} moved to {to}"))
    }

    /// `⌘⇧↑` `⌘⇧↓` past the end of a column: the focused pane to the desktop above or
    /// below on the rows. Called by the in-desktop move verb (D1) when the pane can move
    /// no further in its column. Whether it moved.
    pub(crate) fn desk_send(&mut self, dir: crate::desktop::Vert) -> bool {
        let Some(focused) = self.model.focused_id().map(str::to_owned) else {
            return false;
        };
        let Some(gid) = self.groups.group_of(&focused) else {
            return false;
        };
        let Some(to) = self.desk_beside(&gid, dir) else {
            return false;
        };
        self.desk_move_pane_to(&focused, &to).is_ok()
    }

    /// Desktop `gid`'s strip on the canvas: its origin (the strip's top-left in world),
    /// its scale, its view size and the spacing it lays out with.
    fn desk_frame_of(
        &self,
        gid: &str,
    ) -> Option<(Point, f64, (f64, f64), crate::desktop::Spacing)> {
        let d = self.groups.desktop(gid)?;
        let origin = self.groups.group(gid)?.origin?;
        Some((
            origin,
            d.scale.max(1e-6),
            self.desk_view_size(d),
            self.desk_spacing(),
        ))
    }

    /// Desktop `gid`'s whole strip in the world: `strip_width × view height`, at its scale.
    fn desk_box(&self, gid: &str) -> Option<Rect> {
        let (o, s, view, spacing) = self.desk_frame_of(gid)?;
        let w = self.groups.desktop(gid)?.strip_width(view.0, spacing);
        Some(Rect {
            min_x: o.x,
            max_x: o.x + w * s,
            min_y: o.y - view.1 * s,
            max_y: o.y,
        })
    }

    /// Whether a title-bar drag of `id` is a pane's drag between desktops: `id` is a pane of
    /// a desktop, and nothing is fullscreen.
    fn desk_drags(&self, id: &str) -> bool {
        !self.fullscreen.active()
            && self
                .groups
                .group_of(id)
                .is_some_and(|g| self.groups.desktop(&g).is_some())
    }

    /// Where pane `id` dropped at `world` lands (niri's drop rule,
    /// [`Desktop::insert_position`]): in the frontmost desktop whose strip holds `world`,
    /// with the hint in the world; `None` off every desktop.
    ///
    /// [`Desktop::insert_position`]: crate::desktop::Desktop::insert_position
    fn desk_drop_target(&self, world: Point) -> Option<(String, crate::desktop::Insert, Rect)> {
        use crate::desktop::Insert;
        let gid = self
            .groups
            .ids()
            .into_iter()
            .filter(|g| self.desk_box(g).is_some_and(|b| b.contains(world)))
            .max_by(|a, b| self.groups.depth_of(a).total_cmp(&self.groups.depth_of(b)))?;
        let d = self.groups.desktop(&gid)?;
        let (o, s, view, spacing) = self.desk_frame_of(&gid)?;
        let local = Point::new((world.x - o.x) / s, (o.y - world.y) / s);
        let at = d.insert_position(local, view, spacing);
        let placed = d.layout(view, spacing);
        let rect_of = |pid: &str| {
            placed
                .iter()
                .find(|p| p.id == pid && p.shown)
                .map(|p| p.rect)
        };
        // A column's extent: the union of its shown panes.
        let col_rect = |c: usize| -> Option<Rect> {
            let rects: Vec<Rect> = d
                .columns
                .get(c)?
                .panes
                .iter()
                .filter_map(|p| rect_of(&p.id))
                .collect();
            union_rect(&rects)
        };
        let zoom = self.model.camera().zoom().max(1e-9);
        let bar = INSERT_HINT_PX / zoom / s;
        let (top, bottom) = (spacing.pad, view.1 - spacing.pad);
        let local_hint = match at {
            Insert::NewColumn(i) => {
                let left = i.checked_sub(1).and_then(col_rect).map(|r| r.max_x);
                let right = col_rect(i).map(|r| r.min_x);
                let x = match (left, right) {
                    (Some(l), Some(r)) => (l + r) * 0.5,
                    (Some(l), None) => l + spacing.gap * 0.5,
                    (None, Some(r)) => r - spacing.gap * 0.5,
                    (None, None) => spacing.pad,
                };
                Rect {
                    min_x: x - bar * 0.5,
                    max_x: x + bar * 0.5,
                    min_y: top,
                    max_y: bottom,
                }
            }
            Insert::InColumn { column, pane } => {
                let col = col_rect(column)?;
                let panes = &d.columns.get(column)?.panes;
                let above = pane
                    .checked_sub(1)
                    .and_then(|p| panes.get(p))
                    .and_then(|p| rect_of(&p.id));
                let below = panes.get(pane).and_then(|p| rect_of(&p.id));
                let y = match (above, below) {
                    (Some(a), Some(b)) => (a.max_y + b.min_y) * 0.5,
                    (Some(a), None) => a.max_y + spacing.gap * 0.5,
                    (None, Some(b)) => b.min_y - spacing.gap * 0.5,
                    (None, None) => col.min_y,
                };
                Rect {
                    min_x: col.min_x,
                    max_x: col.max_x,
                    min_y: y - bar * 0.5,
                    max_y: y + bar * 0.5,
                }
            }
        };
        let hint = Rect {
            min_x: o.x + local_hint.min_x * s,
            max_x: o.x + local_hint.max_x * s,
            min_y: o.y - local_hint.max_y * s,
            max_y: o.y - local_hint.min_y * s,
        };
        Some((gid, at, hint))
    }

    /// The hint for dropping pane `id` at `world`: where it lands in a desktop, or the row
    /// slot a new desktop of it would take (`None` off every row: it would float).
    fn desk_drop_hint(&self, id: &str, world: Point) -> Option<DropPreview> {
        if let Some((_, _, rect)) = self.desk_drop_target(world) {
            return Some(DropPreview { rect, ok: true });
        }
        match self.desk_slot_target(id, world)? {
            StripDrop::Slot { hint, .. } | StripDrop::Join { hint, .. } => Some(DropPreview {
                rect: hint,
                ok: true,
            }),
            StripDrop::Float => None,
        }
    }

    /// Off every desktop: the row slot under `world` a new desktop of pane `id` takes, or
    /// [`StripDrop::Float`] off every row.
    fn desk_slot_target(&self, id: &str, world: Point) -> Option<StripDrop> {
        let units = self.unit_list(self.arrange_zoom());
        let bands = self.strip_bands_of(&units);
        let w = self.window_rect(id).map_or(0.0, |r| r.width());
        let (gap, row_gap) = self.strip_gaps();
        let Some((row, slot)) = crate::strips::slot_at(&bands, id, world, w * 0.5, row_gap * 0.5)
        else {
            return Some(StripDrop::Float);
        };
        let band = bands.iter().find(|b| b.id == row)?;
        let zoom = self.model.camera().zoom().max(1e-9);
        let bar = (INSERT_HINT_PX / zoom).max(gap * 0.25);
        let hint = crate::strips::insert_hint(band, id, slot, gap, bar);
        let x = band
            .units
            .iter()
            .filter(|(u, _)| u != id)
            .nth(slot)
            .map_or(f64::INFINITY, |(_, r)| r.centre().x - 1e-3);
        let at = self.slot_by_x(&row, id, x);
        Some(StripDrop::Slot { row, at, hint })
    }

    /// Drop pane `id` at `world`: into the desktop under it where niri's rule puts it (its
    /// own, or another: it moves there), else as a new one-pane desktop in the row slot
    /// under it, or floating off the rows. Focus stays on it. Whether it was a pane's drop.
    fn desk_drop(&mut self, id: &str, world: Point) -> bool {
        use crate::desktop::Insert;
        let Some(from) = self
            .groups
            .group_of(id)
            .filter(|g| self.groups.desktop(g).is_some())
        else {
            return false;
        };
        let pane = id.to_owned();
        if let Some((to, at, _)) = self.desk_drop_target(world) {
            // `at` counts the strip as drawn, with `id` still in it: once it is taken out,
            // a column it was alone in is gone and a pane above it in its column moved up.
            let at = if to == from {
                let d = self.groups.desktop(&from);
                let (c0, p0) = d.and_then(|d| d.find(id)).unwrap_or((usize::MAX, 0));
                let lone = d.is_some_and(|d| d.columns.get(c0).is_some_and(|c| c.panes.len() == 1));
                match at {
                    Insert::NewColumn(i) if lone && i > c0 => Insert::NewColumn(i - 1),
                    Insert::InColumn { column, pane } if column == c0 && pane > p0 => {
                        Insert::InColumn {
                            column,
                            pane: pane - 1,
                        }
                    }
                    Insert::InColumn { column, pane } if lone && column > c0 => Insert::InColumn {
                        column: column - 1,
                        pane,
                    },
                    other => other,
                }
            } else {
                at
            };
            self.strip_dropped = Some(to.clone());
            if to == from {
                let _ = self.with_groups(|g, host| {
                    g.edit_desktop(host, &to, |d| {
                        d.remove(&pane);
                        d.insert(pane.clone(), at);
                    })
                });
            } else {
                let _ =
                    self.with_groups(|g, host| g.edit_desktop(host, &from, |d| d.remove(&pane)));
                let _ = self.with_groups(|g, host| {
                    g.edit_desktop(host, &to, |d| d.insert(pane.clone(), at))
                });
            }
            self.strips_due = true;
            self.apply_z_order();
            self.model.notify_changed();
            return true;
        }
        // Off every desktop: a desktop of its own.
        let target = self.desk_slot_target(id, world);
        let _ = self.with_groups(|g, host| g.edit_desktop(host, &from, |d| d.remove(&pane)));
        let Ok(gid) = self.with_groups(|g, host| g.create_desktop(host, &pane)) else {
            return true;
        };
        self.model.remember_position(id);
        self.strip_dropped = Some(gid.clone());
        let mut state = self.model.store().strips().clone();
        match target {
            Some(StripDrop::Slot { row, at, .. }) => state.insert(&gid, &row, at),
            _ => {
                state.remove(&gid);
                state.floating.insert(gid.clone());
            }
        }
        self.set_strips(state);
        self.apply_z_order();
        true
    }

    /// The unit a drag of `id` (a title bar, a header) moves on the rows: a lone
    /// terminal or a top-level group, while strips are on and not in fullscreen.
    fn strip_drag_unit(&self, id: &str) -> Option<String> {
        if !self.model.config().strips || self.fullscreen.active() || !self.unit_exists(id) {
            return None;
        }
        Some(id.to_owned())
    }

    /// Whether the rows take a drag of `id` (a title bar, a header) at `world`: a
    /// unit's always (strips on, not in fullscreen); a column member's once it is off
    /// its own column (inside it, the drag reorders the column).
    fn strip_takes(&self, id: &str, world: Point) -> bool {
        if self.strip_drag_unit(id).is_some() {
            return true;
        }
        if !self.model.config().strips || self.fullscreen.active() {
            return false;
        }
        let Some(gid) = self.groups.group_of(id) else {
            return false;
        };
        let zoom = self.model.camera().zoom().max(1e-9);
        let view = self.read_groups_view();
        self.groups
            .box_rect(&view, &gid, zoom, None)
            .ok()
            .flatten()
            .is_none_or(|own| !own.contains(world))
    }

    /// Where a drag of `id` released at `world` lands on the rows, or `None` when
    /// the rows don't take it ([`Self::strip_takes`]). A terminal over a column,
    /// away from its sides, joins it ([`JOIN_SIDE`]); anywhere else in reach of a
    /// row it takes a slot; off every row it floats.
    fn strip_drop_target(&self, id: &str, world: Point) -> Option<StripDrop> {
        if !self.strip_takes(id, world) {
            return None;
        }
        let zoom = self.model.camera().zoom().max(1e-9);
        if self.groups.group(id).is_none() {
            if let Some(join) = self.join_target(id, world, zoom) {
                return Some(join);
            }
        }
        let units = self.unit_list(self.arrange_zoom());
        let bands = self.strip_bands_of(&units);
        let w = units
            .iter()
            .find(|u| u.id == id)
            .map(|u| u.rect.width())
            .or_else(|| self.window_rect(id).map(|r| r.width()))
            .unwrap_or(0.0);
        let (gap, row_gap) = self.strip_gaps();
        let Some((row, slot)) = crate::strips::slot_at(&bands, id, world, w * 0.5, row_gap * 0.5)
        else {
            return Some(StripDrop::Float);
        };
        let band = bands.iter().find(|b| b.id == row)?;
        let bar = (INSERT_HINT_PX / zoom).max(gap * 0.25);
        let hint = crate::strips::insert_hint(band, id, slot, gap, bar);
        // `slot` counts shown units; the store's row may hold hidden ones too.
        let x = band
            .units
            .iter()
            .filter(|(u, _)| u != id)
            .nth(slot)
            .map_or(f64::INFINITY, |(_, r)| r.centre().x - 1e-3);
        let at = self.slot_by_x(&row, id, x);
        Some(StripDrop::Slot { row, at, hint })
    }

    /// The column terminal `id` dragged to `world` would join: the column whose box
    /// holds `world` away from its sides (not `id`'s own), before the member whose
    /// middle is below `world` (a tabs column: as a tab, its header lit).
    fn join_target(&self, id: &str, world: Point, zoom: f64) -> Option<StripDrop> {
        let own = self.groups.group_of(id);
        let view = self.read_groups_view();
        // The frontmost column under it, as `group_frame_at` picks (rvr #5).
        let gid = self
            .groups
            .ids()
            .into_iter()
            .filter(|gid| {
                own.as_deref() != Some(gid.as_str())
                    && self
                        .groups
                        .box_rect(&view, gid, zoom, None)
                        .ok()
                        .flatten()
                        .is_some_and(|b| {
                            let side = b.width() * JOIN_SIDE;
                            b.contains(world)
                                && world.x > b.min_x + side
                                && world.x < b.max_x - side
                        })
            })
            .max_by(|a, b| self.groups.depth_of(a).total_cmp(&self.groups.depth_of(b)))?;
        let group = self.groups.group(&gid)?;
        let frame = self.groups.frame_rect(&view, &gid, zoom, None).ok()??;
        let bar = INSERT_HINT_PX / zoom;
        if group.layout == crate::config::GroupLayout::Tabs {
            let hint = self.groups.header_rect(&view, &gid, zoom, None).ok()??;
            return Some(StripDrop::Join {
                gid,
                at: None,
                hint,
            });
        }
        let shown = self.groups.shown_members(&view, &gid).ok()?;
        let rects: Vec<Rect> = shown
            .iter()
            .filter_map(|m| self.window_rect_at_zoom(m, zoom))
            .collect();
        if rects.len() != shown.len() || rects.is_empty() {
            return None;
        }
        // y grows up: insert before the first member whose middle is below `world`.
        let i = rects
            .iter()
            .position(|r| r.centre().y < world.y)
            .unwrap_or(rects.len());
        let y = match (i.checked_sub(1).map(|j| rects[j]), rects.get(i)) {
            (Some(above), Some(below)) => (above.min_y + below.max_y) * 0.5,
            (None, Some(first)) => first.max_y,
            (Some(last), None) => last.min_y,
            (None, None) => return None,
        };
        let hint = Rect {
            min_x: frame.min_x,
            max_x: frame.max_x,
            min_y: y - bar * 0.5,
            max_y: y + bar * 0.5,
        };
        let at = shown
            .get(i)
            .and_then(|m| group.members.iter().position(|x| x == m));
        Some(StripDrop::Join { gid, at, hint })
    }

    /// The insert hint for dropping `id` at `world`: a bar in the gap it would take
    /// or between the column members it would go between, a tabs column's header;
    /// `None` off every row (it would float) or when the rows don't take the drag.
    fn strip_drop_hint(&self, id: &str, world: Point) -> Option<DropPreview> {
        match self.strip_drop_target(id, world)? {
            StripDrop::Join { hint, .. } | StripDrop::Slot { hint, .. } => Some(DropPreview {
                rect: hint,
                ok: true,
            }),
            StripDrop::Float => None,
        }
    }

    /// Drop `id` at `world` ([`Self::strip_drop_target`]): into the column or slot
    /// under it, or off every row (it floats where it is); a column member dragged
    /// off its column leaves it. Whether the rows took it.
    fn strip_drop(&mut self, id: &str, world: Point) -> bool {
        let Some(target) = self.strip_drop_target(id, world) else {
            return false;
        };
        let member = self.groups.group(id).is_none() && self.groups.group_of(id).is_some();
        if let StripDrop::Join { gid, at, .. } = &target {
            let owned = id.to_owned();
            if let Err(err) =
                self.with_groups(|g, host| g.add_at(host, gid, &[owned.as_str()], *at))
            {
                self.notify(&format!("couldn't move {id} into {gid}: {}", err.message()));
                return true;
            }
            self.strip_dropped = Some(gid.clone());
            self.apply_z_order();
            let mut state = self.model.store().strips().clone();
            state.remove(id);
            self.set_strips(state);
            return true;
        }
        if member {
            let owned = id.to_owned();
            if let Err(err) = self.with_groups(|g, host| g.remove(host, &[owned.as_str()])) {
                self.notify(&format!("couldn't take {id} out: {}", err.message()));
                return true;
            }
            self.model.remember_position(id);
            self.apply_z_order();
        }
        self.strip_dropped = Some(id.to_owned());
        let mut state = self.model.store().strips().clone();
        match target {
            StripDrop::Slot { row, at, .. } => state.insert(id, &row, at),
            StripDrop::Float | StripDrop::Join { .. } => {
                state.remove(id);
                state.floating.insert(id.to_owned());
            }
        }
        self.set_strips(state);
        true
    }

    /// The currently entered desktop id, if any (single D2 integration hook).
    fn entered_desktop_id(&self) -> Option<&str> {
        None
    }

    /// Build the ordered [`crate::desktop_view::DesktopColumnView`] list and active
    /// column index for desktop unit `u` (single D1 integration hook).
    fn desktop_columns_for(
        &self,
        u: &WallUnit,
        zoom: f64,
    ) -> (Vec<crate::desktop_view::DesktopColumnView>, usize) {
        use crate::desktop_view::DesktopColumnView;

        let focused_tid = self.model.focused_id();
        if !u.group {
            let col = DesktopColumnView {
                rect: u.rect,
                panes: vec![u.id.clone()],
                active_pane: 0,
                active: true,
                tabbed: false,
                full_width: false,
                attention: self.terminal_needs_attention(&u.id),
            };
            return (vec![col], 0);
        }

        let group = self.groups.group(&u.id);
        let tabbed = group.is_some_and(|g| g.layout == GroupLayout::Tabs);
        let cols_count = if tabbed {
            1
        } else {
            group
                .map_or(1, |g| g.columns.max(1))
                .min(u.members.len().max(1))
        };
        let mut buckets: Vec<Vec<String>> = vec![Vec::new(); cols_count];
        for (idx, tid) in u.members.iter().enumerate() {
            buckets[idx % cols_count].push(tid.clone());
        }
        let active_tab = group.and_then(|g| g.active.as_deref());
        let mut columns = Vec::with_capacity(cols_count);
        let mut active_col = 0usize;
        for (c_idx, panes) in buckets.into_iter().enumerate() {
            if panes.is_empty() {
                continue;
            }
            let active_pane = active_tab
                .and_then(|a| panes.iter().position(|p| p == a))
                .or_else(|| focused_tid.and_then(|f| panes.iter().position(|p| p == f)))
                .unwrap_or(0);
            let rect = if tabbed {
                panes
                    .get(active_pane)
                    .and_then(|tid| {
                        self.window_rect_at_zoom(tid, zoom)
                            .or_else(|| self.model.terminal_rect(tid))
                    })
                    .unwrap_or(u.rect)
            } else {
                let pane_rects: Vec<Rect> = panes
                    .iter()
                    .filter_map(|tid| {
                        self.window_rect_at_zoom(tid, zoom)
                            .or_else(|| self.model.terminal_rect(tid))
                    })
                    .collect();
                union_rect(&pane_rects).unwrap_or(u.rect)
            };
            if focused_tid.is_some_and(|f| panes.iter().any(|p| p == f)) {
                active_col = columns.len();
            } else if c_idx == 0 {
                active_col = 0;
            }
            let attention = panes.iter().any(|tid| self.terminal_needs_attention(tid));
            columns.push(DesktopColumnView {
                rect,
                panes,
                active_pane,
                active: false,
                tabbed,
                full_width: false,
                attention,
            });
        }
        if let Some(col) = columns.get_mut(active_col) {
            col.active = true;
        }
        (columns, active_col)
    }

    /// Read-only view of all desktops on the canvas (rows, columns, entered state,
    /// attention, uncovered viewport, bounds) for the minimap, overview, and Wall list.
    fn desktops_view(&self) -> crate::desktop_view::DesktopsView {
        self.desktops_view_with_covers(self.ui_covers)
    }

    /// Like [`Self::desktops_view`], projecting the visible viewport with `ui_covers`
    /// (the live host UI covers measured on the current UI pass before `sync_after_pass`).
    fn desktops_view_with_covers(&self, ui_covers: UiCovers) -> crate::desktop_view::DesktopsView {
        use crate::desktop_view::{DesktopRowView, DesktopView, DesktopsView};

        let cam = self.model.camera();
        let zoom = cam.zoom();
        let focused = self.model.focused_id().map(|f| self.unit_of(f));
        let entered = self.entered_desktop_id().map(str::to_owned);
        let units = self.units(zoom);
        let view_of = |u: &WallUnit| {
            let (columns, active_column) = self.desktop_columns_for(u, zoom);
            let pane_count = columns.iter().map(|c| c.panes.len()).sum();
            let attention = columns.iter().any(|c| c.attention);
            let is_entered = entered.as_deref() == Some(u.id.as_str());
            DesktopView {
                id: u.id.clone(),
                group: u.group,
                label: if u.group {
                    self.groups
                        .name_of(&u.id, &|id| self.model.shown_name(id))
                        .unwrap_or_else(|_| u.id.clone())
                } else {
                    self.model.name_of(&u.id)
                },
                rect: u.rect,
                columns,
                active_column,
                pane_count,
                entered: is_entered,
                focused: focused.as_deref() == Some(u.id.as_str()),
                attention,
            }
        };
        let state = self.model.store().strips();
        let mut rows: Vec<DesktopRowView> = Vec::new();
        let mut floating = Vec::new();
        for u in &units {
            let row = if self.model.config().strips {
                state.find(&u.id).map(|(r, _)| &state.rows[r].id)
            } else {
                None
            };
            match row {
                Some(row_id) => match rows.iter_mut().find(|r| &r.id == row_id) {
                    Some(r) => r.desktops.push(view_of(u)),
                    None => rows.push(DesktopRowView {
                        id: row_id.clone(),
                        label: crate::strips::row_label(row_id),
                        desktops: vec![view_of(u)],
                    }),
                },
                None => floating.push(view_of(u)),
            }
        }
        let mut viewport = cam.visible_rect();
        if zoom > 0.0 {
            let (vw, vh) = cam.view();
            let edges = self.dock_edges_with(ui_covers).clamp_to(vw, vh);
            viewport.min_x = (viewport.min_x + edges.left / zoom).min(viewport.max_x);
            viewport.max_x = (viewport.max_x - edges.right / zoom).max(viewport.min_x);
            viewport.min_y = (viewport.min_y + edges.bottom / zoom).min(viewport.max_y);
            viewport.max_y = (viewport.max_y - edges.top / zoom).max(viewport.min_y);
        }
        let mut all: Vec<Rect> = units.iter().map(|u| u.rect).collect();
        all.push(viewport);
        let bounds = crate::layout::union_rect(&all).unwrap_or(viewport);
        DesktopsView {
            rows,
            floating,
            entered,
            viewport,
            bounds,
        }
    }

    /// What the strips look like, for a reader (the minimap, the overview): the rows
    /// in order with their shown units' world boxes at the camera's zoom, the units
    /// off the rows (every unit while strips are off), and the part of the world in
    /// view beside the UI. Built fresh on each call.
    fn strips_view(&self) -> crate::strips::StripsView {
        self.strips_view_with_covers(self.ui_covers)
    }

    /// Like [`Self::strips_view`], projecting the visible viewport with `ui_covers`
    /// (the live host UI covers measured on the current UI pass before `sync_after_pass`).
    fn strips_view_with_covers(&self, ui_covers: UiCovers) -> crate::strips::StripsView {
        self.desktops_view_with_covers(ui_covers).to_strips_view()
    }

    fn hide_terminal(&mut self, id: &str) -> bool {
        if self.model.terminal(id).is_none() || self.model.store().hidden(id) {
            return false;
        }
        let was_focused = self.model.focused_id() == Some(id);
        let prev_group = self.groups.group_of(id);
        let fs_has = self.fullscreen.has(&self.read_fs_view(), id);
        let was_fs_group = self.fullscreen.mode() == Some(FullscreenMode::Group) && fs_has;
        if fs_has {
            let owned = id.to_owned();
            self.with_fullscreen(|fs, host| fs.on_hide(host, &owned));
        }
        self.model.store_mut().set_hidden(id, true);
        self.model.prune_focus_history_raw();
        if was_fs_group {
            self.with_fullscreen(|fs, host| fs.after_member_left(host));
        }
        if was_focused {
            self.restore_focus_after(id, prev_group.as_deref());
        }
        if self.model.hovered_id() == Some(id) {
            self.model.set_hovered(None);
        }
        if self.hovered_label_id.as_deref() == Some(id) {
            self.hovered_label_id = None;
        }
        self.model.deselect_one_raw(id);
        let owned = id.to_owned();
        let _ = self.with_groups(|g, host| g.relayout_of(host, &owned));
        self.apply_z_order();
        self.model.notify_changed();
        true
    }

    fn show_terminal(&mut self, id: &str) -> bool {
        if self.model.terminal(id).is_none() || !self.model.store().hidden(id) {
            return false;
        }
        self.model.store_mut().set_hidden(id, false);
        let owned = id.to_owned();
        let _ = self.with_groups(|g, host| g.relayout_of(host, &owned));
        self.apply_z_order();
        self.model.notify_changed();
        true
    }

    fn restore_focus_after(&mut self, gone_id: &str, preferred_group: Option<&str>) {
        let preferred_members: Vec<String> = preferred_group
            .map(|gid| {
                let view = self.read_groups_view();
                self.groups
                    .shown_members(&view, gid)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|m| m != gone_id)
                    .collect()
            })
            .unwrap_or_default();
        if let Some(next_id) = self.model.pick_focus_fallback(gone_id, &preferred_members) {
            self.focus(Some(&next_id), false);
        } else {
            self.model.clear_focused_raw();
        }
    }

    fn close_terminal(&mut self, id: &str) -> CommandReply {
        let dismiss_only = self
            .model
            .terminal(id)
            .is_some_and(|t| t.conn_state.can_dismiss());
        self.close_or_dismiss_terminal(id, dismiss_only)
    }

    fn dismiss_terminal(&mut self, id: &str) -> CommandReply {
        let Some(entry) = self.model.terminal(id) else {
            return CommandReply::err(format!("no terminal '{id}'"));
        };
        if entry.conn_state.is_live() {
            return CommandReply::err(format!(
                "terminal '{id}' is still live; use wall.close or terminal.kill"
            ));
        }
        if !entry.conn_state.can_dismiss() {
            return CommandReply::err(format!(
                "terminal '{id}' is reconnecting locally; retry with terminal.retry {id} or close with wall.close {id}"
            ));
        }
        self.close_or_dismiss_terminal(id, true)
    }

    fn retry_terminal(&mut self, id: &str) -> CommandReply {
        let Some(entry) = self.model.terminal(id) else {
            return CommandReply::err(format!("no terminal '{id}'"));
        };
        if entry.conn_state.is_live() {
            return CommandReply::err(format!("terminal '{id}' is already live"));
        }
        if entry.conn_state.is_ended() {
            return CommandReply::err(format!(
                "terminal '{id}' has ended; dismiss it with terminal.dismiss {id}"
            ));
        }
        self.model
            .push_effect(WallEffect::RetryTerminal { id: id.to_owned() });
        self.model.notify_changed();
        CommandReply::ok(format!("retrying {id}"), Some(json!({ "id": id })))
    }

    /// Reusable terminal-first remote attach seam: attaches any `<host>/<ns>/<terminal>` or
    /// `<name>@<host>` panel over the wall-owned mux bridge, optionally layering an agent target,
    /// an unlinked-host SSH fallback, or an Agent View auto-open on top (also reused by `t118`).
    fn attach_remote_terminal(
        &mut self,
        remote_id: &str,
        attach_agent_target: Option<String>,
        unlinked_fallback_argv: Option<Vec<String>>,
        open_agent_view: bool,
    ) -> Result<AttachOutcome, String> {
        if !crate::conn::is_remote_terminal_id(remote_id) {
            return Err(format!(
                "'{remote_id}' isn't a remote terminal id (<host>/<ns>/<terminal>)"
            ));
        }
        if self.model.terminal(remote_id).is_some() {
            let id = remote_id.to_owned();
            self.show_terminal(&id);
            self.focus(Some(&id), true);
            if open_agent_view {
                let _ = WallApi::agent_set_open(self, &id, "open");
            }
            return Ok(AttachOutcome { id, existing: true });
        }
        let zoom = self.model.camera().zoom();
        self.pending_named_spawns.retain(|(k, _)| k != remote_id);
        self.pending_named_spawns.push_back((
            remote_id.to_owned(),
            PendingSpawn {
                window_top_left: None,
                zoom_when_asked: zoom,
                split: None,
                attach_target: attach_agent_target,
                open_agent_view,
                take_focus: true,
                rows: SpawnRows::Auto,
            },
        ));
        let (cols, rows) = self.new_terminal_cells();
        self.model.push_effect(WallEffect::AttachTerminal {
            id: remote_id.to_owned(),
            unlinked_fallback_argv,
            cols,
            rows,
        });
        self.termd.dismiss_lost();
        self.model.notify_changed();
        Ok(AttachOutcome {
            id: remote_id.to_owned(),
            existing: false,
        })
    }

    fn close_or_dismiss_terminal(&mut self, id: &str, dismiss_only: bool) -> CommandReply {
        let gid = self.groups.group_of(id);
        self.closing_group = if self.model.focused_id() == Some(id) {
            gid.clone()
        } else {
            None
        };
        let existed = self.model.terminal(id).is_some();
        self.model.store_mut().forget(id);
        self.groups.forget_terminal(id);
        self.sync_groups_to_store();
        self.selections.remove(id);
        self.selection_text_cache.remove(id);
        self.last_screen_titles.remove(id);
        self.agent_stick_bottom.remove(id);
        if self.hovered_label_id.as_deref() == Some(id) {
            self.hovered_label_id = None;
        }
        if self.hovered_link.as_ref().is_some_and(|(tid, _)| tid == id) {
            self.set_hovered_link(None);
        }
        self.model.deselect_one_raw(id);
        if self.fullscreen.active() {
            let owned = id.to_owned();
            self.with_fullscreen(|fs, host| fs.gone(host, &owned));
        }
        let (_, was_focused) = self.model.unmount_terminal_raw(id);
        self.durable_sizes.remove(id);
        self.carried_fullscreen_user_resize.remove(id);
        self.names.prune(|tid| self.model.terminal(tid).is_some());
        if let Some(ref g) = gid {
            if self.groups.group(g).is_some() {
                let _ = self.with_groups(|grps, host| grps.relayout(host, g));
            }
        }
        if was_focused {
            let pref = self.closing_group.clone().or(gid);
            self.restore_focus_after(id, pref.as_deref());
        }
        self.closing_group = None;
        self.apply_z_order();
        if dismiss_only {
            self.model
                .push_effect(WallEffect::DismissTerminal { id: id.to_owned() });
        } else {
            self.model
                .push_effect(WallEffect::KillTerminal { id: id.to_owned() });
        }
        self.model.notify_changed();
        if dismiss_only {
            CommandReply::ok(
                format!("dismissed {id}"),
                Some(json!({ "id": id, "dismissed": true })),
            )
        } else if existed {
            CommandReply::ok(format!("closed {id}"), Some(json!({ "id": id })))
        } else {
            CommandReply::ok(format!("forgotten {id}"), Some(json!({ "id": id })))
        }
    }

    fn terminal_appeared(&mut self, info: TerminalAppeared) -> LandedAs {
        let id = info.id;
        // The request a terminal answers is taken (and so never left waiting) whatever else
        // holds; an adopted terminal takes none of what was asked for.
        let answered = info
            .request
            .and_then(|request| self.take_pending_spawn(request));
        // An agent a person started from the wall lands where they asked, however its terminal
        // arrives (adopted from the agents namespace, or attached from another host).
        let expected = self.take_expected_agent(&id);
        let adopted = info.adopted && expected.is_none();
        let pending = if expected.is_some() {
            self.pending_named_spawns.retain(|(k, _)| k != &id);
            expected
        } else if adopted {
            self.pending_named_spawns.retain(|(k, _)| k != &id);
            None
        } else if answered.is_some() {
            answered
        } else if let Some(pos) = self.pending_named_spawns.iter().position(|(k, _)| k == &id) {
            self.pending_named_spawns.remove(pos).map(|(_, p)| p)
        } else {
            None
        };
        let track_flow = pending
            .as_ref()
            .is_none_or(|p| p.split.is_none() && p.window_top_left.is_none())
            && !adopted;
        let canvas_cam = self.fullscreen.state().map(|s| s.camera);
        let cur_zoom = self.model.camera().zoom().max(1e-9);
        let taken_rects: Vec<Rect> = {
            let rgv = self.read_groups_view();
            let dims = rgv.agent_dims();
            self.model
                .order()
                .iter()
                .filter(|tid| tid.as_str() != id.as_str())
                .filter_map(|tid| {
                    let tr = rgv.canvas_body_rect_of(tid)?;
                    if let Some(side) = rgv.open_agent_side(tid) {
                        let ar = agent_view::agent_view_rect(
                            tr,
                            self.names.bar_height(tid, cur_zoom),
                            side,
                            dims,
                        );
                        union_rect(&[tr, ar])
                    } else {
                        Some(tr)
                    }
                })
                .collect()
        };
        let anchor_ft = self
            .model
            .flow_anchor_id()
            .and_then(|aid| self.frame_target(aid));
        let durable_size = info.durable_size.unwrap_or((info.cols, info.rows));
        let non_owner_live = !role_is_owner(info.role) && info.conn_state.is_live();
        let spec = TerminalSpec {
            id: id.clone(),
            cols: info.cols,
            rows: info.rows,
            durable_size: info.durable_size,
            shell_title: info.title,
            conn_state: info.conn_state,
            role: info.role,
            owner: info.owner,
            last_writer: info.last_writer,
        };
        self.model.mount_terminal_with_taken(
            spec,
            info.modes,
            canvas_cam,
            track_flow,
            Some(&taken_rects),
            anchor_ft,
        );
        if non_owner_live {
            self.model.push_effect(WallEffect::SetViewport {
                id: id.clone(),
                cols: durable_size.0,
                rows: durable_size.1,
            });
        }
        self.names.attach(&id);
        let word_chars = self.model.config().selection_word_chars.clone();
        self.selections
            .entry(id.clone())
            .or_insert_with(|| TerminalSelection::with_word_chars(&word_chars));

        if let Some(ref target) = pending.as_ref().and_then(|p| p.attach_target.clone()) {
            self.model.store_mut().set_attached(&id, Some(target));
        }
        if pending.as_ref().is_some_and(|p| p.open_agent_view) {
            // Asked for with the attach; the terminal is here now.
            let _ = WallApi::agent_set_open(self, &id, "open");
        }

        self.adopt_failed.remove(&id);
        if adopted {
            // Adopt saved fullscreen BEFORE group relayout so `Groups::relayout` sees an active
            // fullscreen group/terminal and does not clobber it to canvas size on boot/reconnect.
            let owned = id.clone();
            self.with_fullscreen(|fs, host| fs.adopt(host, &owned));
            if let Some(gid) = self.groups.group_of(&id) {
                if !self.has_awaiting_siblings(&gid) {
                    let _ = self.with_groups(|g, host| g.relayout(host, &gid));
                }
            }
            if self.pending_rekey_focus.as_deref() == Some(id.as_str()) {
                self.pending_rekey_focus = None;
                self.focus(Some(&id), false);
            }
            self.apply_z_order();
            self.model.notify_changed();
            return LandedAs::Canvas;
        }
        if let Some(gid) = self.groups.group_of(&id) {
            let _ = self.with_groups(|g, host| g.relayout(host, &gid));
        }
        self.apply_z_order();

        if let Some(PendingSpawn {
            split: Some((at, dir)),
            ..
        }) = pending.as_ref()
        {
            let at = at.clone();
            let dir = *dir;
            // In fullscreen or maximize the canvas sizes come back first (the
            // new terminal joins the column at its canvas size, not its
            // fullscreen one), and the mode goes on around the new terminal:
            // fullscreen on it, maximize on its column. The camera eases from
            // where it is, so the view never visits the canvas.
            let was = self
                .fullscreen
                .active()
                .then(|| self.fullscreen.maximized());
            // `⌘D` in a maximize joins the maximized column without leaving it: the
            // column takes the new member in (`WallFullscreen::enter_column`), and what
            // it showed stays put, a hold on another device's terminal held throughout
            // rather than given back and asked again.
            // Only into the column maximized: a lone terminal maximized makes a new column
            // (laid out on the canvas first), and another column's split carries the mode
            // away (the column left behind relaid by the exit).
            let stays = dir == SplitInsertDir::Down
                && self.fullscreen.group_id().is_some()
                && self.fullscreen.group_id() == self.groups.group_of(&at).as_deref();
            if was.is_some() && !stays {
                self.with_fullscreen(|fs, host| fs.exit(host));
            }
            let landed = self.land_split(&at, &id, dir);
            self.apply_z_order();
            self.focus(Some(&id), was.is_none());
            match was {
                Some(true) => {
                    self.with_fullscreen(|fs, host| fs.enter_column(host, &id));
                }
                Some(false) => {
                    self.with_fullscreen(|fs, host| fs.enter_default(host, &id));
                }
                None => {}
            }
            self.model.notify_changed();
            return landed;
        }

        // Only a terminal a person asked for takes focus and the camera. One that arrives on
        // its own (another client, a remote agent the fleet attaches) joins where it lands.
        if pending.as_ref().is_some_and(|p| p.take_focus) {
            self.focus(Some(&id), true);
        }
        if let Some(PendingSpawn {
            window_top_left: Some(at),
            zoom_when_asked,
            take_focus,
            rows,
            ..
        }) = pending
        {
            self.model.clear_flow();
            let bar = self.bar_height(&id, zoom_when_asked);
            let raw_body = Point::new(at.x, at.y - bar);
            let step = if self.model.config().snap {
                snap_step(self.grid_spec(), zoom_when_asked)
            } else {
                0.0
            };
            let target_body = if step > 0.0 {
                Point::new(snap_to(raw_body.x, step), snap_to(raw_body.y, step))
            } else {
                raw_body
            };
            self.model.place_body(&id, target_body);
            self.model.remember_position(&id);
            let owned = id.clone();
            let _ = self.with_groups(|g, host| g.relayout_of(host, &owned));
            self.place_on_rows(&id, &rows);
            // The camera goes where focus goes: a person who moved on keeps their view.
            if take_focus {
                self.frame_terminal(&id);
            }
        }
        self.model.notify_changed();
        LandedAs::Canvas
    }

    /// Land `id`, asked for by `wall.split <dir> <at>`: `down` (`⌘D`) puts it
    /// below `at` in `at`'s column (a column of the two when `at` is in
    /// none); `right` (`⌘⇧D`) sets it as its own unit just right of `at`'s.
    fn land_split(&mut self, at: &str, id: &str, dir: SplitInsertDir) -> LandedAs {
        if let Some(landed) = self.land_split_in_desktop(at, id, dir) {
            return landed;
        }
        match dir {
            SplitInsertDir::Down => {
                let landed = match self.groups.group_of(at) {
                    Some(gid) => self
                        .with_groups(|g, host| g.insert_below(host, &gid, at, id))
                        .map(|()| gid),
                    // A desktop of the two, `id` below `at` in its one column.
                    None => self.with_groups(|g, host| {
                        let gid = g.create(host, &[at, id], CreateGroupOptions::default())?;
                        g.edit_desktop(host, &gid, |d| {
                            if d.focus(id) {
                                d.consume_or_expel(crate::desktop::Side::Left);
                            }
                        })?;
                        Ok::<_, crate::groups::GroupError>(gid)
                    }),
                };
                match landed {
                    Ok(group_id) => LandedAs::Split {
                        group_id,
                        at: at.to_owned(),
                        axis: SplitAxis::Down,
                    },
                    Err(err) => {
                        self.model
                            .notify(format!("new terminal below {at}: {err}"), self.now_ms);
                        LandedAs::Canvas
                    }
                }
            }
            SplitInsertDir::Right => {
                let zoom = self.model.camera().zoom();
                let unit = match self.groups.group_of(at) {
                    Some(gid) => self
                        .groups
                        .box_rect(&self.read_groups_view(), &gid, zoom, None)
                        .ok()
                        .flatten(),
                    None => self.canvas_window_rect(at, zoom),
                };
                if let Some(unit) = unit {
                    let gap = self
                        .model
                        .config()
                        .group_gap
                        .max(self.model.config().group_pad);
                    let bar = self.bar_height(id, zoom);
                    self.model
                        .place_body(id, Point::new(unit.max_x + gap, unit.max_y - bar));
                    self.model.remember_position(id);
                }
                // On the rows too: right of `at`'s unit, on its row (an agent's
                // row as much as the shells').
                self.place_on_rows(id, &SpawnRows::RightOf(at.to_owned()));
                LandedAs::Canvas
            }
        }
    }

    /// A split in a desktop (desktops D1): `right` (`⌘D`) opens `id` as a new column just
    /// right of `at`'s, `down` (`⌘⇧D`) as a pane just below `at` in its column; either way
    /// active, at the new column width. `None` when `at` is in no desktop.
    fn land_split_in_desktop(
        &mut self,
        at: &str,
        id: &str,
        dir: SplitInsertDir,
    ) -> Option<LandedAs> {
        let gid = self.groups.group_of(at)?;
        self.groups.desktop(&gid)?;
        // Placed anywhere already (another desktop took it as it arrived): out of there first.
        if let Some(was) = self.groups.group_of(id).filter(|g| *g != gid) {
            let pane = id.to_owned();
            let _ = self.with_groups(|g, host| g.edit_desktop(host, &was, |d| d.remove(&pane)));
        }
        let width = self.desk_new_width();
        let (pane, target) = (id.to_owned(), at.to_owned());
        let landed = self.with_groups(|g, host| {
            g.edit_desktop(host, &gid, |d| {
                d.remove(&pane);
                let Some((c, p)) = d.find(&target) else {
                    return false;
                };
                match dir {
                    SplitInsertDir::Right => {
                        d.add_column(pane.clone(), width, Some(c + 1), true);
                    }
                    SplitInsertDir::Down => d.add_pane(c, Some(p + 1), pane.clone(), true),
                }
                true
            })
        });
        match landed {
            Ok(true) => {
                self.strips_due = true;
                Some(LandedAs::Split {
                    group_id: gid,
                    at: at.to_owned(),
                    axis: match dir {
                        SplitInsertDir::Right => SplitAxis::Right,
                        SplitInsertDir::Down => SplitAxis::Down,
                    },
                })
            }
            _ => None,
        }
    }

    fn terminal_resized(&mut self, id: &str, cols: u32, rows: u32) -> ResizeOutcome {
        let Some((prev_pty, is_owner)) = self
            .model
            .terminal(id)
            .map(|t| (t.pty_size(), t.is_owner()))
        else {
            return ResizeOutcome::Ignored;
        };
        let currently_in_fs =
            self.fullscreen.active() && self.fullscreen.has(&self.read_fs_view(), id);

        if currently_in_fs {
            if is_owner {
                let _ = self.model.take_settled_resize(id, prev_pty, cols, rows);
                if !self.model.set_terminal_fullscreen_size_raw(id, cols, rows) {
                    return ResizeOutcome::Ignored;
                }
                if prev_pty != (cols, rows) {
                    self.clear_text_selection(id);
                }
                self.with_fullscreen(|fs, host| {
                    fs.refit(host);
                });
                self.apply_z_order();
                self.model.notify_changed();
                return ResizeOutcome::Matched;
            }
            if !self.model.set_terminal_pty_size_raw(id, cols, rows) {
                return ResizeOutcome::Ignored;
            }
            if prev_pty != (cols, rows) {
                self.clear_text_selection(id);
            }
            self.model.notify_changed();
            return ResizeOutcome::Unsolicited;
        }

        if is_owner {
            if let ResizeSettle::Settled(settled) =
                self.model.take_settled_resize(id, prev_pty, cols, rows)
            {
                let ok = if settled.fullscreen {
                    if self
                        .model
                        .terminal(id)
                        .is_some_and(|t| t.durable_size() == (cols, rows))
                    {
                        self.model.set_terminal_fullscreen_size_raw(id, cols, rows)
                    } else {
                        self.model.set_terminal_pty_size_raw(id, cols, rows)
                    }
                } else {
                    self.model.set_terminal_size_raw(id, cols, rows)
                };
                if !ok {
                    return ResizeOutcome::Ignored;
                }
                if !settled.fullscreen {
                    self.durable_sizes.insert(id.to_owned(), (cols, rows));
                }
                if prev_pty != (cols, rows) {
                    self.clear_text_selection(id);
                }
                if !settled.fullscreen {
                    let owned = id.to_owned();
                    let _ = self.with_groups(|g, host| g.relayout_of(host, &owned));
                }
                self.apply_z_order();
                self.model.notify_changed();
                return if !settled.fullscreen && settled.user_initiated {
                    ResizeOutcome::ConfirmedTake
                } else {
                    ResizeOutcome::Matched
                };
            }
        }

        // Non-owner, unsolicited, or stale intermediate PTY size: update read-only live PTY
        // grid ONLY; keep durable box intact with zero group relayout and zero `wall-history` step.
        if !self.model.set_terminal_pty_size_raw(id, cols, rows) {
            return ResizeOutcome::Ignored;
        }
        if prev_pty != (cols, rows) {
            self.clear_text_selection(id);
        }
        self.model.notify_changed();
        ResizeOutcome::Unsolicited
    }

    fn terminal_screen_filled(
        &mut self,
        id: &str,
        screen: &Screen,
        delta: ScreenFillDelta<'_>,
    ) -> bool {
        if self.model.terminal(id).is_none() {
            return false;
        }
        let mut changed = false;

        // 1. Maintain active text selection lifetime across scroll, rewrite, or resize.
        if let Some(sel) = self.selections.get_mut(id) {
            if sel.sync_after_fill(
                screen,
                delta.resized,
                delta.scrolled_top,
                delta.within_margins,
                delta.rewritten_cols,
            ) {
                if sel.is_empty() {
                    self.selection_text_cache.remove(id);
                    self.model.set_terminal_has_selection(id, false);
                } else {
                    let text = sel.text(screen);
                    self.selection_text_cache.insert(id.to_owned(), text);
                    self.model.set_terminal_has_selection(id, true);
                }
                changed = true;
            }
        }

        // 2. Refresh the last non-blank preview line when cells changed (or preview is still empty).
        let cells_changed = delta.resized
            || delta.scrolled_top > 0
            || delta.within_margins
            || delta.rewritten_cols.iter().any(|&(lo, hi)| lo < hi);
        let cur_preview_empty = self
            .model
            .terminal(id)
            .is_some_and(|t| t.preview.is_empty());
        let mut preview_changed = false;
        if cells_changed || cur_preview_empty {
            extract_preview_into(screen, &mut self.preview_scratch);
            let unchanged = self
                .model
                .terminal(id)
                .is_some_and(|t| t.preview == self.preview_scratch);
            if !unchanged {
                let next = self.preview_scratch.clone();
                preview_changed = self.model.set_terminal_preview(id, next);
            }
        }

        // 3. Propagate `Screen::title` when the emulator's title changed (including an
        //    adopted terminal's initial `Repaint` OSC title), without clobbering a title
        //    delivered out-of-band by `Event::Title` when `screen.title` stays empty.
        let prev_screen_title = self.last_screen_titles.get(id).map_or("", String::as_str);
        if screen.title != prev_screen_title {
            let next_title = screen.title.clone();
            if let Some(slot) = self.last_screen_titles.get_mut(id) {
                slot.clone_from(&next_title);
            } else {
                self.last_screen_titles
                    .insert(id.to_owned(), next_title.clone());
            }
            changed |= self.model.set_terminal_title(id, next_title);
        }

        if (changed || preview_changed)
            && self.hovered_link.as_ref().is_some_and(|(tid, _)| tid == id)
            && (delta.resized || delta.scrolled_top > 0 || !delta.rewritten_cols.is_empty())
        {
            self.set_hovered_link(None);
        }
        if changed {
            self.model.notify_changed();
        }
        changed || preview_changed
    }

    fn terminal_conn_state(&mut self, id: &str, state: PanelConnState) -> bool {
        let prev = self.model.terminal(id).map(|t| {
            (
                t.conn_state.is_live(),
                t.conn_state.generation(),
                t.durable_size(),
            )
        });
        let was_live = prev.is_some_and(|(live, _, _)| live);
        let prev_gen = prev.and_then(|(_, g, _)| g);
        let prev_durable = prev.map(|(_, _, d)| d);
        let next_gen = state.generation();
        let leaving_live = !state.is_live();
        let changed = self.model.set_terminal_conn_state(id, state);
        let next_durable = self.model.terminal(id).map(TerminalEntry::durable_size);
        if leaving_live && prev_durable != next_durable {
            if let Some(d) = next_durable {
                self.durable_sizes.insert(id.to_owned(), d);
            }
            self.relayout_tile_group_of(id);
            self.apply_z_order();
        }
        if leaving_live {
            self.carried_fullscreen_user_resize.remove(id);
            self.clear_text_selection(id);
            if self.hovered_link.as_ref().is_some_and(|(tid, _)| tid == id) {
                self.set_hovered_link(None);
            }
            if self
                .pending_link_click
                .as_ref()
                .is_some_and(|(tid, _, _)| tid == id)
            {
                self.pending_link_click = None;
            }
            self.model.set_terminal_preview(id, "");
        } else if was_live && changed {
            // A new engine ended any hold: fullscreen fits it again (asking afresh).
            if prev_gen != next_gen
                && self.fullscreen.active()
                && self.fullscreen.has(&self.read_fs_view(), id)
            {
                self.with_fullscreen(|fs, host| {
                    fs.refit(host);
                });
            }
            if let (Some(old_g), Some(new_g)) = (prev_gen, next_gen) {
                if new_g > old_g {
                    let label = self.model.name_of(id);
                    self.model.notify(
                        format!("{label}: termd upgraded (gen {old_g} -> {new_g})"),
                        self.now_ms,
                    );
                }
            }
        } else if !was_live {
            if let Some(entry) = self.model.terminal(id) {
                if !entry.is_owner() {
                    let (cols, rows) = entry.durable_size();
                    self.model.push_effect(WallEffect::SetViewport {
                        id: id.to_owned(),
                        cols,
                        rows,
                    });
                }
            }
        }
        // Back to `Live` in fullscreen without owning it: its hold went with the old
        // connection, so fullscreen fits it again (asking a fresh one).
        if !leaving_live
            && !was_live
            && self.model.terminal(id).is_some_and(|t| !t.is_owner())
            && self.fullscreen.active()
            && self.fullscreen.has(&self.read_fs_view(), id)
        {
            self.with_fullscreen(|fs, host| {
                fs.refit(host);
            });
        }
        if !leaving_live
            && !was_live
            && self.model.terminal(id).is_some_and(TerminalEntry::is_owner)
        {
            // Returning to `Live` as PTY owner: reapply any fullscreen fit, split relayout, or
            // deferred canvas resize that was suppressed while this panel was non-`Live`.
            let in_fs = self.fullscreen.active() && self.fullscreen.has(&self.read_fs_view(), id);
            if in_fs {
                self.model.clear_deferred_resize(id);
                self.with_fullscreen(|fs, host| {
                    fs.refit(host);
                });
            } else if let Some(gid) = self.groups.group_of(id) {
                if let Some((cols, rows)) = self.model.take_deferred_resize(id) {
                    if self
                        .model
                        .terminal(id)
                        .is_some_and(|t| (t.cols, t.rows) != (cols, rows))
                    {
                        self.model.push_effect(WallEffect::ResizeTerminal {
                            id: id.to_owned(),
                            cols,
                            rows,
                            take: false,
                        });
                        let _ = self.with_groups(|g, host| g.relayout(host, &gid));
                    }
                }
            } else if let Some((cols, rows)) = self.model.take_deferred_resize(id) {
                if self
                    .model
                    .terminal(id)
                    .is_some_and(|t| (t.cols, t.rows) != (cols, rows))
                {
                    self.model.push_effect(WallEffect::ResizeTerminal {
                        id: id.to_owned(),
                        cols,
                        rows,
                        take: false,
                    });
                }
            }
        }
        changed
    }

    /// Re-lays out `id`'s column, if it is in one.
    fn relayout_tile_group_of(&mut self, id: &str) {
        if let Some(gid) = self.groups.group_of(id) {
            let _ = self.with_groups(|g, host| g.relayout(host, &gid));
        }
    }

    fn terminal_role(&mut self, id: &str, role: Role) -> bool {
        let changed = self.model.set_terminal_role(id, role);
        if changed && !role_is_owner(role) {
            self.carried_fullscreen_user_resize.remove(id);
            if let Some(entry) = self.model.terminal(id) {
                if entry.is_live() {
                    let (cols, rows) = entry.durable_size();
                    self.model.push_effect(WallEffect::SetViewport {
                        id: id.to_owned(),
                        cols,
                        rows,
                    });
                }
            }
        }
        changed
    }

    fn terminal_owner(&mut self, id: &str, owner: Option<OwnerInfo>) -> bool {
        self.model.set_terminal_owner(id, owner)
    }

    fn terminal_writer(&mut self, id: &str, writer: Option<WriterInfo>) -> bool {
        self.model.set_terminal_writer(id, writer)
    }

    fn terminal_resize_rejected(&mut self, id: &str, reason: ResizeRejectReason) -> bool {
        if !matches!(reason, ResizeRejectReason::TooLarge) {
            self.carried_fullscreen_user_resize.remove(id);
        }
        self.model.reject_terminal_resize(id, reason)
    }

    fn take_terminal(&mut self, id: &str, force: bool, explicit_if_vacant: bool) -> CommandReply {
        let Some(entry) = self.model.terminal(id) else {
            return CommandReply::err(format!("no terminal '{id}'"));
        };
        if !entry.is_live() {
            return CommandReply::err(format!("terminal '{id}' is not live"));
        }
        if entry.role == Role::Watch {
            return CommandReply::err(format!("terminal '{id}' is read-only (watch)"));
        }
        let (durable_cols, durable_rows) = entry.durable_size();
        if entry.is_owner() && !force {
            let pty = entry.pty_size();
            self.model.cancel_resize_take(Some(id));
            if pty != (durable_cols, durable_rows) {
                self.model
                    .push_user_resize_with_force(id, durable_cols, durable_rows, true);
            }
            return CommandReply::ok(
                format!("already own {id}"),
                Some(json!({
                    "id": id,
                    "already_owner": true,
                    "cols": durable_cols,
                    "rows": durable_rows,
                })),
            );
        }
        if !force && !explicit_if_vacant {
            if let Some(owner) = entry.owner.clone() {
                let label = client_display_label(&owner.client);
                let who = if label.is_empty() {
                    "another viewer"
                } else {
                    label
                };
                return CommandReply::err(format!(
                    "terminal '{id}' is owned by {who}; pass --force to take"
                ));
            }
        }
        let if_vacant = !force;
        let _ = self.model.push_take_durable(id, if_vacant);
        CommandReply::ok(
            format!("taking {id} at {durable_cols}x{durable_rows}"),
            Some(json!({
                "id": id,
                "cols": durable_cols,
                "rows": durable_rows,
                "if_vacant": if_vacant,
                "forced": force,
            })),
        )
    }

    fn release_ownership(&mut self, id: &str) -> CommandReply {
        let Some(entry) = self.model.terminal(id) else {
            return CommandReply::err(format!("no terminal '{id}'"));
        };
        if !entry.is_live() {
            return CommandReply::err(format!("terminal '{id}' is not live"));
        }
        if !entry.is_owner() {
            return CommandReply::ok(
                format!("terminal '{id}' is already not owned"),
                Some(json!({ "id": id, "already_attached": true })),
            );
        }
        self.model.clear_pending_resizes(id);
        self.model.cancel_resize_take(Some(id));
        self.model
            .push_effect(WallEffect::ReleaseTerminal { id: id.to_owned() });
        self.model.notify_changed();
        CommandReply::ok(format!("releasing {id}"), Some(json!({ "id": id })))
    }

    fn confirm_resize_take(&mut self, id: &str) -> CommandReply {
        let Some(confirm) = self
            .model
            .pending_resize_confirm()
            .filter(|c| c.terminal_id == id)
            .cloned()
        else {
            return CommandReply::err(format!("no pending resize confirmation for '{id}'"));
        };
        match self.model.push_user_resize_with_force(
            &confirm.terminal_id,
            confirm.cols,
            confirm.rows,
            true,
        ) {
            UserResizeOutcome::Sent | UserResizeOutcome::Deferred => CommandReply::ok(
                format!(
                    "taking and resizing {} to {}x{}",
                    confirm.terminal_id, confirm.cols, confirm.rows
                ),
                Some(json!({
                    "id": confirm.terminal_id,
                    "cols": confirm.cols,
                    "rows": confirm.rows,
                    "confirmed": true,
                })),
            ),
            UserResizeOutcome::ConfirmRequired(_) | UserResizeOutcome::Ignored => {
                CommandReply::err(format!("could not resize '{id}'"))
            }
        }
    }

    /// Atomically migrates a legacy local SSH panel (`old_id`) onto canonical remote id `new_id`
    /// in `WallStore` and live `Groups`, unmounts `old_id`, relayouts affected groups, and
    /// preserves focus onto `new_id` (immediately if already mounted, or upon adoption).
    fn rekey_legacy_ssh_panel(&mut self, old_id: &str, new_id: &str) -> bool {
        if old_id.is_empty() || new_id.is_empty() || old_id == new_id {
            return false;
        }
        let existed = self.model.terminal(old_id).is_some();
        let in_store = self.model.store().known_terminal_ids().contains(old_id);
        let gid = self.groups.group_of(old_id);
        if !existed && !in_store && gid.is_none() {
            return false;
        }
        // Persist live group state and live canvas position before rekeying `WallStore` so the
        // converted remote panel lands at the exact spot and group cell of the legacy SSH panel.
        self.sync_groups_to_store();
        if let Some(pos) = self.model.terminal(old_id).map(|t| t.position) {
            if self.model.store().position(old_id).is_none() {
                self.model.store_mut().set_position(old_id, pos);
            }
        }
        let _ = self.model.store_mut().rekey_terminal(old_id, new_id);
        self.groups = Groups::from_map(self.model.store().groups().clone().into_iter().collect());

        self.selections.remove(old_id);
        self.selection_text_cache.remove(old_id);
        self.last_screen_titles.remove(old_id);
        self.agent_stick_bottom.remove(old_id);
        if self.hovered_label_id.as_deref() == Some(old_id) {
            self.hovered_label_id = None;
        }
        if self
            .hovered_link
            .as_ref()
            .is_some_and(|(tid, _)| tid == old_id)
        {
            self.set_hovered_link(None);
        }
        if self
            .pending_link_click
            .as_ref()
            .is_some_and(|(tid, _, _)| tid == old_id)
        {
            self.pending_link_click = None;
        }
        self.model.deselect_one_raw(old_id);
        if self.fullscreen.active() {
            let owned = old_id.to_owned();
            self.with_fullscreen(|fs, host| fs.gone(host, &owned));
        }
        let existing_pending_focus = self.pending_rekey_focus.clone();
        let had_pending_focus = existing_pending_focus.as_deref() == Some(old_id);
        let (_, was_focused) = self.model.unmount_terminal_raw(old_id);
        self.durable_sizes.remove(old_id);
        self.carried_fullscreen_user_resize.remove(old_id);
        self.names.prune(|tid| self.model.terminal(tid).is_some());

        let new_gid = self.groups.group_of(new_id);
        if let Some(ref g) = new_gid {
            if self.groups.group(g).is_some() && !self.has_awaiting_siblings(g) {
                let _ = self.with_groups(|grps, host| grps.relayout(host, g));
            }
        }
        if let Some(ref g) = gid {
            if new_gid.as_deref() != Some(g.as_str())
                && self.groups.group(g).is_some()
                && !self.has_awaiting_siblings(g)
            {
                let _ = self.with_groups(|grps, host| grps.relayout(host, g));
            }
        }

        if was_focused || had_pending_focus {
            if self.model.terminal(new_id).is_some() {
                if existing_pending_focus.is_none() || had_pending_focus {
                    self.focus(Some(new_id), false);
                } else {
                    let pref = new_gid.clone().or(gid);
                    self.restore_focus_after(old_id, pref.as_deref());
                    self.pending_rekey_focus = existing_pending_focus;
                }
            } else {
                let pref = new_gid.clone().or(gid);
                self.restore_focus_after(old_id, pref.as_deref());
                // M3d: preserve an earlier batch item's `pending_rekey_focus` rather than letting
                // a sibling that only received temporary fallback focus steal it.
                if existing_pending_focus.is_none() || had_pending_focus {
                    self.pending_rekey_focus = Some(new_id.to_owned());
                } else {
                    self.pending_rekey_focus = existing_pending_focus;
                }
            }
        }
        self.apply_z_order();
        self.model.notify_changed();
        true
    }

    /// Releases a cleaned-up agent's terminal panel from the canvas, store, and any group (even if
    /// it was holding a dismissible `[exited]` card), collapsing empty nested groups cleanly
    /// without emitting `KillTerminal` or `DismissTerminal`.
    fn release_terminal(&mut self, id: &str) -> bool {
        if self.pending_rekey_focus.as_deref() == Some(id) {
            self.pending_rekey_focus = None;
        }
        let gid = self.groups.group_of(id);
        let existed = self.model.terminal(id).is_some();
        let in_store = self.model.store().known_terminal_ids().contains(id);
        if !existed && !in_store && gid.is_none() {
            return false;
        }
        self.closing_group = if self.model.focused_id() == Some(id) {
            gid.clone()
        } else {
            None
        };
        self.model.store_mut().forget(id);
        self.groups.forget_terminal(id);
        self.sync_groups_to_store();
        self.selections.remove(id);
        self.selection_text_cache.remove(id);
        self.last_screen_titles.remove(id);
        self.agent_stick_bottom.remove(id);
        if self.hovered_label_id.as_deref() == Some(id) {
            self.hovered_label_id = None;
        }
        if self.hovered_link.as_ref().is_some_and(|(tid, _)| tid == id) {
            self.set_hovered_link(None);
        }
        if self
            .pending_link_click
            .as_ref()
            .is_some_and(|(tid, _, _)| tid == id)
        {
            self.pending_link_click = None;
        }
        self.model.deselect_one_raw(id);
        if self.fullscreen.active() {
            let owned = id.to_owned();
            self.with_fullscreen(|fs, host| fs.gone(host, &owned));
        }
        let (_, was_focused) = self.model.unmount_terminal_raw(id);
        self.durable_sizes.remove(id);
        self.carried_fullscreen_user_resize.remove(id);
        self.names.prune(|tid| self.model.terminal(tid).is_some());
        if let Some(ref g) = gid {
            if self.groups.group(g).is_some() {
                let _ = self.with_groups(|grps, host| grps.relayout(host, g));
            }
        }
        if was_focused {
            let pref = self.closing_group.clone().or(gid);
            self.restore_focus_after(id, pref.as_deref());
        }
        self.closing_group = None;
        self.apply_z_order();
        self.model.notify_changed();
        true
    }

    fn terminal_ended(&mut self, id: &str) {
        // Remote panels in dismissible `[exited]` card state stay mounted at their durable box
        // until explicitly dismissed via `wall.close` or `terminal.dismiss <id>`.
        if self
            .model
            .terminal(id)
            .is_some_and(|t| t.conn_state.is_dismissible_ended())
        {
            return;
        }
        let prev_group = self.groups.group_of(id);
        let (existed, was_focused) = self.model.unmount_terminal_raw(id);
        if !existed {
            return;
        }
        self.carried_fullscreen_user_resize.remove(id);
        if self.pending_rekey_focus.as_deref() == Some(id) {
            self.pending_rekey_focus = None;
        }
        self.selections.remove(id);
        self.selection_text_cache.remove(id);
        self.last_screen_titles.remove(id);
        self.agent_stick_bottom.remove(id);
        if self.hovered_label_id.as_deref() == Some(id) {
            self.hovered_label_id = None;
        }
        if self.hovered_link.as_ref().is_some_and(|(tid, _)| tid == id) {
            self.set_hovered_link(None);
        }
        if self
            .pending_link_click
            .as_ref()
            .is_some_and(|(tid, _, _)| tid == id)
        {
            self.pending_link_click = None;
        }
        self.adopt_failed.remove(id);
        self.names.prune(|tid| self.model.terminal(tid).is_some());
        if self.fullscreen.active() {
            let owned = id.to_owned();
            self.with_fullscreen(|fs, host| fs.gone(host, &owned));
        }
        if let Some(ref gid) = prev_group {
            let _ = self.with_groups(|g, host| g.relayout(host, gid));
        }
        if was_focused {
            self.restore_focus_after(id, prev_group.as_deref());
        }
        self.apply_z_order();
        self.model.notify_changed();
    }

    fn has_awaiting_siblings(&self, gid: &str) -> bool {
        self.groups.group(gid).is_some_and(|grp| {
            grp.members.iter().any(|m| {
                !self.model.store().hidden(m)
                    && !self.adopt_failed.contains(m)
                    && self.model.terminal(m).is_none()
            })
        })
    }

    fn terminal_adopt_failed(&mut self, id: &str) {
        self.adopt_failed.insert(id.to_owned());
        if let Some(gid) = self.groups.group_of(id) {
            if !self.has_awaiting_siblings(&gid) {
                let _ = self.with_groups(|g, host| g.relayout(host, &gid));
                self.apply_z_order();
                self.model.notify_changed();
            }
        }
    }

    fn set_live_terminals<S: AsRef<str>>(&mut self, live_ids: &[S]) -> Vec<String> {
        let mut keep: HashSet<String> = live_ids.iter().map(|s| s.as_ref().to_owned()).collect();
        keep.extend(self.model.order().iter().cloned());
        let sizes_before: HashMap<String, usize> = self
            .model
            .store()
            .groups()
            .iter()
            .map(|(gid, g)| (gid.clone(), g.members.len()))
            .collect();
        let gone = self.model.store_mut().prune(keep);
        for id in &gone {
            self.adopt_failed.remove(id);
        }
        if !gone.is_empty() {
            let mut map: HashMap<String, Group> = self
                .model
                .store()
                .groups()
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            for (gid, g) in &mut map {
                if self.groups.reconcile_pruned_tile(gid, g) {
                    self.model.store_mut().set_group(gid, g.clone());
                }
            }
            // A column the prune left with one member (or none) dissolves
            // into a lone terminal, as one left so on the wall does.
            let lone: Vec<String> = map
                .iter()
                .filter(|(gid, g)| {
                    g.members.len() <= 1 && sizes_before.get(*gid).is_some_and(|&n| n > 1)
                })
                .map(|(gid, _)| gid.clone())
                .collect();
            for gid in &lone {
                map.remove(gid);
                self.model.store_mut().delete_group(gid);
            }
            self.groups = Groups::from_map(map);
            let _ = self.with_groups(|g, host| g.relayout_all(host));
            self.apply_z_order();
            self.model.notify_changed();
        }
        gone
    }

    fn group_pane_order(&self, gid: &str) -> Vec<String> {
        let view = self.read_groups_view();
        self.groups.shown_members(&view, gid).unwrap_or_default()
    }

    fn cycle_focus(&mut self, dir: i32) -> Option<String> {
        let zoom = self.model.camera().zoom();
        let focused = self.model.focused_id().map(str::to_owned);
        let gid = focused.as_deref().and_then(|id| self.groups.group_of(id));
        let mut scope: Option<Vec<String>> = None;
        if let Some(g) = gid {
            let members = self.group_pane_order(&g);
            if members.len() >= 2 {
                scope = Some(members);
            }
        }
        let scope = scope.unwrap_or_else(|| {
            let loose: Vec<String> = self
                .model
                .shown_order()
                .into_iter()
                .filter(|id| self.groups.group_of(id).is_none())
                .collect();
            if loose.len() >= 2
                && focused
                    .as_deref()
                    .is_none_or(|f| loose.iter().any(|x| x == f))
            {
                let items: Vec<ReadingItem> = loose
                    .iter()
                    .filter_map(|id| {
                        self.canvas_window_rect(id, zoom)
                            .map(|rect| ReadingItem::new(id.clone(), rect))
                    })
                    .collect();
                reading_order(&items)
            } else {
                self.units(zoom)
                    .into_iter()
                    .flat_map(|u| u.members)
                    .collect()
            }
        });
        let next = cycle(&scope, focused.as_deref(), dir as isize)?.to_owned();
        self.focus_in_view(&next);
        Some(next)
    }

    fn cycle_group_focus(&mut self, dir: i32) -> Option<String> {
        let units = self.units(self.model.camera().zoom());
        if units.is_empty() {
            return None;
        }
        let focused = self.model.focused_id().map(str::to_owned);
        let cur_idx = focused
            .as_deref()
            .and_then(|f| units.iter().position(|u| u.members.iter().any(|m| m == f)));
        let idx = match cur_idx {
            None => {
                if dir > 0 {
                    0
                } else {
                    units.len() - 1
                }
            }
            Some(i) => {
                let step = if dir < 0 { -1_isize } else { 1_isize };
                (i as isize + step).rem_euclid(units.len() as isize) as usize
            }
        };
        let WallUnit {
            group: is_group,
            id: unit_id,
            members,
            rect: unit_rect,
        } = &units[idx];
        let target = self
            .unit_target(&units[idx], false)
            .unwrap_or_else(|| members[0].clone());
        if self.fullscreen.active() {
            self.focus(Some(&target), true);
        } else if *is_group {
            let sbox = self.model.camera().to_screen_box(*unit_rect);
            let (vw, vh) = self.model.camera().view();
            let edges = self.dock_edges().clamp_to(vw, vh);
            self.focus(Some(&target), false);
            if sbox.left < edges.left
                || sbox.top < edges.top
                || sbox.right > vw - edges.right
                || sbox.bottom > vh - edges.bottom
            {
                let _ = self.frame_group(unit_id);
            }
        } else {
            self.focus_in_view(&target);
        }
        Some(target)
    }

    fn step_focus_history(&mut self, dir: i32) -> Option<String> {
        let id = self.model.step_focus_history_pick(dir)?;
        self.model.set_stepping_history(true);
        self.focus_in_view(&id);
        self.model.set_stepping_history(false);
        Some(id)
    }

    fn focus_pane(&mut self, dir: Direction) -> Option<String> {
        let current = self.model.focused_id()?.to_owned();
        let zoom = self.model.camera().zoom();
        let mut rects = PaneMap::new();
        for id in self.model.shown_order() {
            if let Some(win) = self.canvas_window_rect(&id, zoom) {
                rects.insert(id, win);
            }
        }
        let next = split::neighbor(&rects, &current, dir)?;
        self.focus_in_view(&next);
        Some(next)
    }

    fn sync_effective_cursor(&mut self) {
        let desired = if self.hovered_link.is_some() {
            CursorIcon::Pointer
        } else {
            self.base_cursor
        };
        if self.cursor != desired {
            self.cursor = desired;
            self.model
                .push_effect(WallEffect::SetCursor { cursor: desired });
        }
    }

    fn set_cursor(&mut self, cursor: CursorIcon) {
        self.base_cursor = cursor;
        self.sync_effective_cursor();
    }

    fn set_hovered_link(&mut self, next: Option<(String, HoveredLink)>) {
        if self.hovered_link != next {
            self.hovered_link = next;
            self.sync_effective_cursor();
            self.model.notify_view_changed();
        }
    }

    fn exact_cell_at(&self, id: &str, screen_x: f64, screen_y: f64) -> Option<(usize, usize)> {
        let entry = self.model.terminal(id)?;
        let geom = self.model.geometry();
        let world = self.model.camera().to_world(Point::new(screen_x, screen_y));
        entry.world_to_exact_cell(geom, world)
    }

    fn link_at_screen_point(
        &self,
        screen_x: f64,
        screen_y: f64,
        screens: &dyn ScreenLookup,
    ) -> Option<(String, HoveredLink)> {
        let world = self.model.camera().to_world(Point::new(screen_x, screen_y));
        let CanvasHit::Terminal {
            id,
            part: HitPart::Body,
        } = self.hit(world)?
        else {
            return None;
        };
        if self.fullscreen.active() {
            let fs_view = self.read_fs_view();
            let elevated = self.fullscreen.elevated_ids(&fs_view);
            if !elevated.iter().any(|e| e == &id) {
                return None;
            }
        }
        let (row, col) = self.exact_cell_at(&id, screen_x, screen_y)?;
        let view = screens.screen_view(&id)?;
        let link = link_at_cell(view, row, col)?;
        Some((id, link))
    }

    fn update_hovered_link(&mut self, mods: Mods, screens: &dyn ScreenLookup) {
        self.last_pointer_mods = mods;
        let next = if is_link_open_mods(mods) {
            self.last_pointer_screen
                .and_then(|pt| self.link_at_screen_point(pt.x, pt.y, screens))
        } else {
            None
        };
        self.set_hovered_link(next);
    }

    fn refresh_selection_text(&mut self, id: &str, screens: &dyn ScreenLookup) -> String {
        let Some(sel) = self.selections.get(id) else {
            return String::new();
        };
        if sel.is_empty() {
            self.selection_text_cache.remove(id);
            self.model.set_terminal_has_selection(id, false);
            return String::new();
        }
        if let Some(screen) = screens.screen(id) {
            let text = sel.text(screen);
            self.selection_text_cache
                .insert(id.to_owned(), text.clone());
            self.model.set_terminal_has_selection(id, !text.is_empty());
            text
        } else {
            self.selection_text_cache
                .get(id)
                .cloned()
                .unwrap_or_default()
        }
    }

    fn refresh_all_selection_texts(&mut self, screens: &dyn ScreenLookup) {
        let ids: Vec<String> = self
            .selections
            .iter()
            .filter(|(_, s)| !s.is_empty())
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            let _ = self.refresh_selection_text(&id, screens);
        }
    }

    fn clear_text_selection(&mut self, id: &str) {
        if let Some(sel) = self.selections.get_mut(id) {
            sel.clear();
        }
        self.selection_text_cache.remove(id);
        self.model.set_terminal_has_selection(id, false);
    }

    fn apply_config_side_effects(&mut self, key: &str) {
        if key == "agentTeams" {
            self.teams_due = true;
        }
        if matches!(key, "focusPublish" | "focusForBot") {
            self.focus_epoch += 1;
        }
        // The rows' spacing changed, or they were turned back on: lay them out
        // again even though no unit changed.
        if matches!(key, "arrangeGap" | "arrangeRowGap" | "arrangeBy" | "strips") {
            self.strips_due = true;
        }
        if key == "selectionWordChars" {
            let word_chars = self.model.config().selection_word_chars.clone();
            for sel in self.selections.values_mut() {
                sel.set_word_chars(&word_chars);
            }
        }
        if matches!(key, "agentViewWidth" | "agentViewHeight" | "agentViewGap") {
            let open_ids: Vec<String> = self
                .model
                .order()
                .iter()
                .filter(|id| self.model.store().agent_view(id).is_some_and(|av| av.open))
                .cloned()
                .collect();
            for id in open_ids {
                self.agent_footprint_changed(&id);
            }
        } else if matches!(key, "splitGap" | "tileGap" | "groupPad") {
            let _ = self.with_groups(|g, host| g.relayout_all(host));
        }
        if self.fullscreen.active()
            && matches!(key, "fullscreenRowPx" | "fullscreenMargin" | "splitGap")
        {
            self.with_fullscreen(|fs, host| {
                fs.refit(host);
            });
        }
    }

    fn start_close_hold(&mut self, id: &str) {
        if self.model.terminal(id).is_none() {
            return;
        }
        if self.model.config().close_hold_ms <= 0.0 {
            self.close_hold = None;
            let _ = self.close_terminal(id);
            return;
        }
        let already = self
            .close_hold
            .as_ref()
            .is_some_and(|h| h.terminal_id == id);
        if !already {
            self.close_hold = Some(CloseHold {
                terminal_id: id.to_owned(),
                started_ms: self.now_ms,
            });
            self.model.notify_changed();
        }
    }

    fn cancel_close_hold(&mut self) {
        if self.close_hold.take().is_some() {
            self.model.notify_changed();
        }
    }

    fn tick_close_hold(&mut self) -> bool {
        let Some(hold) = self.close_hold.clone() else {
            return false;
        };
        if self.model.terminal(&hold.terminal_id).is_none() {
            self.close_hold = None;
            return false;
        }
        let duration = self.model.config().close_hold_ms;
        if self.now_ms - hold.started_ms >= duration {
            self.close_hold = None;
            let _ = self.close_terminal(&hold.terminal_id);
            false
        } else {
            self.model.notify_changed();
            true
        }
    }

    fn build_frame(
        &mut self,
        drop_preview: Option<DropPreview>,
        pointer_gliding: bool,
    ) -> WallFrame {
        let camera = self.model.camera().pose();
        let (vw, vh) = self.model.camera().view();
        let zoom = camera.zoom.max(1e-9);
        let geom = self.model.geometry();
        let fs_view_elevated = self.fullscreen.elevated_ids(&self.read_fs_view());
        let elevated_set: HashSet<&str> = fs_view_elevated.iter().map(String::as_str).collect();

        let shown = self.model.shown_order();
        let focused_id = self.model.focused_id().map(str::to_owned);
        let hovered_id = self.model.hovered_id().map(str::to_owned);

        // Ensure every shown terminal is attached to `self.names` before group
        // frames read `bar_height`, so group header rects are available as hard
        // obstacles for map-label placement below.
        for id in &shown {
            if self.names.bar(id).is_none() {
                self.names.attach(id);
            }
        }

        // Group frames and headers.
        let team_work = self.team_work();
        // Where the pointer is now (a wheel pan or pinch moves the wall under
        // a still pointer): a hovered chip no longer under it is not lit.
        let pointer_world = self
            .last_pointer_screen
            .map(|p| self.model.camera().to_world(p));
        let groups_view = self.read_groups_view();
        let mut group_frames = Vec::new();
        let mut chips_on_screen = false;
        let visible_world = self.model.camera().visible_rect();
        // Once wanted, a team's header keeps the tasks wanted until it is well
        // past the viewport; only then does it let go.
        let margin_world = {
            let (w, h) = (visible_world.width(), visible_world.height());
            Rect::new(
                visible_world.min_x - w * TEAM_WANT_MARGIN,
                visible_world.min_y - h * TEAM_WANT_MARGIN,
                visible_world.max_x + w * TEAM_WANT_MARGIN,
                visible_world.max_y + h * TEAM_WANT_MARGIN,
            )
        };
        let want_rect = if self.team_chips_on_screen {
            margin_world
        } else {
            visible_world
        };
        for gid in self.groups.ids() {
            let Ok(group) = self.groups.get(&gid) else {
                continue;
            };
            let Ok(Some(frame_rect)) = self.groups.frame_rect(&groups_view, &gid, zoom, None)
            else {
                continue;
            };
            let Ok(Some(header_rect)) = self.groups.header_rect(&groups_view, &gid, zoom, None)
            else {
                continue;
            };
            let name = self
                .groups
                .name_of(&gid, &|id| self.model.shown_name(id))
                .unwrap_or_else(|_| gid.clone());
            // A team whose lead the fleet no longer lists keeps its group.
            let name = match group.team.as_deref() {
                Some(lead) if self.bus.is_some() && self.find_bus_agent_fast(lead).is_none() => {
                    format!("{name} · ended")
                }
                _ => name,
            };
            let focused = focused_id
                .as_deref()
                .is_some_and(|f| group.members.iter().any(|m| m == f));
            let hovered =
                !self.fullscreen.active() && self.hovered_group_id.as_deref() == Some(gid.as_str());
            let mut header_model = TitleBarModel::group_header();
            header_model.set_name(name.clone());
            header_model.set_focused(focused);
            let unit_w = (name.chars().count() as f64) * self.char_widths.title_unit_width;
            let header_layout = header_model.layout(
                frame_rect.min_x,
                frame_rect.max_x,
                frame_rect.max_y,
                1.0,
                unit_w,
                zoom,
            );
            let (fill_color, text_color) = if focused {
                (
                    GROUP_HEADER_STYLE.fill_focused,
                    GROUP_HEADER_STYLE.text_focused,
                )
            } else {
                (GROUP_HEADER_STYLE.fill_idle, GROUP_HEADER_STYLE.text_idle)
            };
            // A team's members' open tasks, as chips after its name: laid out
            // only for a team near the screen, and only big enough to draw.
            let tabbed = group.layout == GroupLayout::Tabs;
            let draws = group.team.is_some()
                && !tabbed
                && !self.fullscreen.active()
                && crate::team_chips::header_draws_chips(&header_rect, zoom);
            let mut chips = match (group.team.as_deref(), &team_work) {
                (Some(lead), Some(work)) if draws && header_rect.overlaps(&margin_world) => {
                    let lone = crate::teams::TeamPlan {
                        lead: lead.to_string(),
                        cells: Vec::new(),
                        level: 1,
                    };
                    let plan = work.plans.iter().find(|p| p.lead == lead).unwrap_or(&lone);
                    let members: Vec<String> =
                        crate::team_chips::members(plan, &|t: &str| work.agent_of.get(t).cloned())
                            .iter()
                            // With the bus's host not yet known a member
                            // stays bare and matches no qualified owner:
                            // no chips until the host is read (safe).
                            .map(|m| crate::team_chips::qualify(m, &work.host))
                            .collect();
                    let owners = crate::team_chips::team_tasks(&members, &work.open);
                    crate::team_chips::layout(
                        &crate::team_chips::ChipRoom {
                            header: header_rect,
                            name_right: header_layout.text_left
                                + unit_w * header_layout.line_height,
                            zoom,
                            char_unit: self.char_widths.title_unit_width,
                        },
                        &owners,
                    )
                }
                _ => Vec::new(),
            };
            for c in chips.iter_mut() {
                c.hovered = self
                    .hovered_chip
                    .as_ref()
                    .is_some_and(|(g, t)| *g == gid && *t == c.task_id)
                    && pointer_world.is_some_and(|p| c.contains(p));
                c.stale = team_work.as_ref().is_some_and(|w| w.stale);
            }
            // A team's header on screen, big enough for chips, is where its
            // chips show: it wants the fleet's tasks (with none yet there are
            // no chips to count, so the header is what counts).
            chips_on_screen |= draws && header_rect.overlaps(&want_rect);
            // A tabs column's header: a tab per member after its name.
            let tabs = if tabbed && !self.fullscreen.active() {
                let members: Vec<(String, String)> = group
                    .members
                    .iter()
                    .filter(|m| self.model.is_unhidden(m))
                    .map(|m| (m.clone(), self.title_parts(m).3))
                    .collect();
                let shown = self.groups.shown_tab(&groups_view, &gid);
                crate::team_chips::tab_layout(
                    &crate::team_chips::ChipRoom {
                        header: header_rect,
                        name_right: header_layout.text_left + unit_w * header_layout.line_height,
                        zoom,
                        char_unit: self.char_widths.title_unit_width,
                    },
                    &members,
                    shown.as_deref(),
                )
            } else {
                Vec::new()
            };
            group_frames.push(GroupFrame {
                id: gid.clone(),
                name,
                layout: group.layout,
                frame_rect,
                header_rect,
                text_left: header_layout.text_left,
                text_height: header_layout.line_height,
                text_px: header_layout.text_px,
                fill_color,
                text_color,
                z: self.groups.depth_of(&gid),
                focused,
                hovered,
                level: 0,
                chips,
                tabs,
            });
        }
        group_frames.sort_by(|a, b| a.z.total_cmp(&b.z));
        // A team chip on screen is showing work: it keeps the tasks wanted.
        self.team_chips_on_screen = chips_on_screen;
        self.drawn_chips = group_frames
            .iter()
            .flat_map(|g| g.chips.iter().map(|c| (g.id.clone(), c.clone())))
            .collect();
        self.drawn_tabs = group_frames
            .iter()
            .flat_map(|g| g.tabs.iter().map(|t| (g.id.clone(), t.clone())))
            .collect();
        // A hovered chip gone (its task closed) or no longer under the
        // pointer lets go of the hover.
        if self.hovered_chip.is_some() && !self.drawn_chips.iter().any(|(_, c)| c.hovered) {
            self.hovered_chip = None;
        }

        // Update title bars and map labels for all shown terminals.
        let mut title_meta: HashMap<String, (String, Option<String>, Option<AgentStatus>, String)> =
            HashMap::with_capacity(shown.len());
        let named_terminals: Vec<NamedTerminal> = shown
            .iter()
            .filter_map(|id| {
                let body_rect = self.model.terminal_rect(id)?;
                let (name, attached_agent, agent_status, title) = self.title_parts(id);
                let unit_text_width =
                    (title.chars().count() as f64) * self.char_widths.title_unit_width;
                let map_label_width_px = Some(names::estimate_map_label_width_with(
                    &title,
                    self.char_widths.map_label_char_px,
                ));
                title_meta.insert(
                    id.clone(),
                    (name, attached_agent, agent_status, title.clone()),
                );
                Some(NamedTerminal {
                    id: id.clone(),
                    name: title,
                    body_rect,
                    unit_text_width,
                    map_label_width_px,
                })
            })
            .collect();
        let group_headers: Vec<Rect> = group_frames.iter().map(|g| g.header_rect).collect();
        let names_plan = self.names.update(&NamesFrame {
            camera,
            view_w: vw,
            view_h: vh,
            terminals: named_terminals,
            focused_id: focused_id.clone(),
            hovered_id: hovered_id.clone(),
            fullscreen_solo_id: self.fullscreen.solo_id().map(str::to_owned),
            fullscreen_active: self.fullscreen.active(),
            group_headers,
        });

        let selected_set: HashSet<&str> =
            self.model.selection().iter().map(String::as_str).collect();

        // Terminals in back-to-front draw order by Z.
        let mut terminals: Vec<TerminalFrame> = shown
            .iter()
            .filter_map(|id| {
                let entry = self.model.terminal(id)?;
                let focused = focused_id.as_deref() == Some(id.as_str());
                let hovered = hovered_id.as_deref() == Some(id.as_str());
                let text_selection = self.selections.get(id).and_then(|sel| {
                    (!sel.is_empty()).then(|| {
                        let cfg = self.model.config();
                        TextSelectionFrame {
                            r0: sel.r0,
                            c0: sel.c0,
                            r1: sel.r1,
                            c1: sel.c1,
                            block: sel.block,
                            background: cfg.selection_color.clone(),
                            foreground: cfg.selection_foreground.clone(),
                        }
                    })
                });
                let close_hold_progress = self
                    .close_hold
                    .as_ref()
                    .filter(|h| h.terminal_id == *id)
                    .map(|h| {
                        let dur = self.model.config().close_hold_ms.max(1e-6);
                        ((self.now_ms - h.started_ms) / dur).clamp(0.0, 1.0)
                    });
                let resize_confirm = self
                    .model
                    .pending_resize_confirm()
                    .filter(|c| c.terminal_id == *id)
                    .cloned();
                Some(TerminalFrame {
                    id: id.clone(),
                    cell_origin: entry.cell_origin(geom),
                    body_rect: entry.body_rect(geom),
                    cols: entry.cols,
                    rows: entry.rows,
                    pty_cols: entry.cols,
                    pty_rows: entry.rows,
                    durable_cols: entry.durable_cols,
                    durable_rows: entry.durable_rows,
                    box_cols: entry.box_cols,
                    box_rows: entry.box_rows,
                    scale: entry.scale,
                    fit_ratio: entry.fit_ratio(),
                    z: entry.z,
                    focused,
                    hovered,
                    selected: selected_set.contains(id.as_str()),
                    border: BorderState {
                        edge: true,
                        focused,
                        hovered,
                    },
                    // Only a live panel on a fresh feed: an exited or reconnecting card wears
                    // its own frame, and a stale snapshot's "processing" may be long over.
                    agent_status: title_meta
                        .get(id)
                        .and_then(|meta| meta.2)
                        .filter(|_| entry.conn_state.is_live() && self.bus_stale.is_none()),
                    text_selection,
                    hovered_link: self
                        .hovered_link
                        .as_ref()
                        .filter(|(tid, _)| tid == id)
                        .map(|(_, link)| link.clone()),
                    fullscreen: elevated_set.contains(id.as_str()),
                    close_hold_progress,
                    conn_state: entry.conn_state.clone(),
                    role: entry.role,
                    owner: entry.owner.clone(),
                    last_writer: entry.last_writer.clone(),
                    resize_confirm,
                })
            })
            .collect();
        terminals.sort_by(|a, b| a.z.total_cmp(&b.z));

        // Title bars.
        let mut title_bars = Vec::new();
        for bar in &names_plan.bars {
            if !bar.visible {
                continue;
            }
            let Some(layout) = bar.layout else {
                continue;
            };
            let (z, conn_state, role, owner, owner_badge) = self.model.terminal(&bar.id).map_or(
                (0.0, PanelConnState::default(), Role::Own, None, None),
                |t| {
                    let badge = PanelOwnerBadge::for_panel(
                        t.is_live(),
                        t.role,
                        t.cols,
                        t.rows,
                        t.owner.as_ref(),
                    );
                    (t.z, t.conn_state.clone(), t.role, t.owner.clone(), badge)
                },
            );
            let (fill_color, text_color) = self.names.bar(&bar.id).map_or(
                (
                    names::TERMINAL_BAR_STYLE.fill_idle,
                    names::TERMINAL_BAR_STYLE.text_idle,
                ),
                TitleBarModel::active_colors,
            );
            let (name, attached_agent, agent_status) = match title_meta.get(&bar.id) {
                Some((name, attached, status, _)) => (name.clone(), attached.clone(), *status),
                None => (bar.name.clone(), None, None),
            };
            title_bars.push(TitleBarFrame {
                terminal_id: bar.id.clone(),
                rect: layout.strip_rect,
                name,
                text: bar.name.clone(),
                attached_agent,
                agent_status,
                conn_state,
                role,
                owner,
                owner_badge,
                text_visible: bar.name_visible,
                text_left: layout.text_left,
                text_height: layout.line_height,
                text_px: layout.text_px,
                fill_color,
                text_color,
                z,
                focused: bar.focused,
                hovered: hovered_id.as_deref() == Some(bar.id.as_str()),
            });
        }

        // Selection outlines (canvas only, hidden while fullscreen veils the canvas).
        let mut selection_outlines = Vec::new();
        if !self.fullscreen.active() {
            for id in self.model.selection() {
                if self.model.is_shown(id) {
                    if let Some(rect) = self.window_rect_at_zoom(id, zoom) {
                        let z = self.model.terminal(id).map_or(0.0, |t| t.z);
                        selection_outlines.push(SelectionOutline {
                            terminal_id: id.clone(),
                            rect,
                            z,
                        });
                    }
                }
            }
        }

        // Lasso polygon converted from screen px to world space.
        let lasso = self.lasso_screen.as_ref().map(|pts| {
            pts.iter()
                .map(|p| self.model.camera().to_world(*p))
                .collect()
        });

        // Map labels placed in screen space.
        let hovered_label = (!self.fullscreen.active())
            .then_some(self.hovered_label_id.as_deref())
            .flatten();
        let map_labels: Vec<MapLabelFrame> = names_plan
            .map_labels
            .into_iter()
            .filter_map(|m| {
                let placement = m.placement?;
                let (name, attached_agent, agent_status) = match title_meta.get(&m.id) {
                    Some((name, attached, status, _)) => (name.clone(), attached.clone(), *status),
                    None => (m.name.clone(), None, None),
                };
                let hovered = m.hovered || hovered_label == Some(m.id.as_str());
                Some(MapLabelFrame {
                    terminal_id: m.id,
                    name,
                    text: m.name,
                    attached_agent,
                    agent_status,
                    focused: m.focused,
                    hovered,
                    label_box: placement.label_box,
                    target: m.target,
                    leader: placement.leader,
                })
            })
            .collect();
        self.last_map_labels = map_labels
            .iter()
            .map(|ml| (ml.terminal_id.clone(), ml.label_box))
            .collect();

        // Fullscreen backdrop.
        let fullscreen_backdrop = if self.fullscreen.active() {
            let fs_view = self.read_fs_view();
            let area = self.fullscreen.area(&fs_view);
            let mode = self.fullscreen.mode().unwrap_or(FullscreenMode::Single);
            let target = self.fullscreen.target().unwrap_or_default().to_owned();
            let cutouts = match mode {
                FullscreenMode::Single => self
                    .fullscreen
                    .id()
                    .and_then(|id| self.model.terminal_rect(id))
                    .into_iter()
                    .collect(),
                FullscreenMode::Group => fs_view_elevated
                    .iter()
                    .filter_map(|id| {
                        self.window_rect_at_zoom(id, zoom)
                            .or_else(|| self.model.terminal_rect(id))
                    })
                    .collect(),
            };
            Some(FullscreenBackdrop {
                mode,
                target,
                area,
                background: self.model.config().background.clone(),
                opacity: BACKDROP_OPACITY,
                cutouts,
                z: FULLSCREEN_BACKDROP_Z,
            })
        } else {
            None
        };

        // Paper & grid levels.
        let grid = self.grid_spec();
        let cfg = self.model.config();
        let paper = PaperFrame {
            background: cfg.background.clone(),
            grid_show: cfg.grid_show,
            grid,
            levels: grid_levels(grid, zoom),
            line_px: cfg.grid_line_px,
            minor_color: cfg.grid_minor_color.clone(),
            major_color: cfg.grid_major_color.clone(),
        };

        // Docked panels.
        let dock_state = dock_state_from_store(self.model.store());
        let panels = PanelsFrame {
            sidebar: self.model.store().sidebar().clone(),
            fleet_panel: self.model.store().fleet_panel().clone(),
            status_window: self.model.store().status_window().clone(),
            settings_panel: self.model.store().settings_panel().clone(),
            help_panel: self.model.store().help_panel().clone(),
            dock: dock_layout(&dock_state),
            palette: self.model.store().palette_size(),
        };

        let GraphFrames {
            edges: graph_edges,
            flights: message_flights,
            clips,
            ties: tie_marks,
        } = self.graph_edge_frames(&terminals, &title_bars, &group_frames);
        let tie_line = self.tie_line.map(|(from, to)| TieLineFrame {
            from,
            to,
            would: crate::clips::preview(
                self.model.store().clips(),
                &self.clip_context(),
                from,
                to,
            ),
        });
        let mut graph_edges = graph_edges;
        if let Some(t) = &tie_line {
            let lit = t.would.wires();
            for e in &mut graph_edges {
                e.lit = lit.contains(&crate::clips::Pair::new(&e.from, &e.to));
            }
        }
        let animating = self.model.camera().moving()
            || pointer_gliding
            || self.fullscreen.settling()
            || self.close_hold.is_some()
            || !message_flights.is_empty();

        WallFrame {
            camera,
            viewport: Size::new(vw, vh),
            scale_factor: self.scale_factor,
            animating,
            corner_radius: self.model.config().corner_radius,
            paper,
            terminals,
            title_bars,
            groups: group_frames,
            selection_outlines,
            lasso,
            drop_preview,
            map_labels,
            fullscreen_backdrop,
            notice: self.model.notice().map(str::to_owned),
            status_notice: self.status_notice(),
            menu: self.model.menu().cloned(),
            palette_open: self.palette_open,
            panels,
            graph_edges,
            message_flights,
            clips,
            tie_marks,
            tie_line,
            resize_confirm: self.model.pending_resize_confirm().cloned(),
        }
    }

    /// The node `name` names: an agent as the fleet names it (`name@host`; a bare
    /// name is this host's), a terminal an agent is in as that agent, and any other
    /// terminal by its id.
    fn graph_node_id(&self, name: &str) -> String {
        let name = name.trim();
        if self.model.terminal(name).is_some() {
            return match self.title_parts(name).1 {
                Some(agent) if self.model.terminal(&agent).is_none() => self.graph_node_id(&agent),
                _ => name.to_string(),
            };
        }
        if let Some(a) = self.find_bus_agent_fast(name) {
            return crate::bus::bus_target(a);
        }
        match self
            .bus
            .as_ref()
            .and_then(|s| s.host.as_deref())
            .filter(|h| !h.is_empty())
        {
            Some(host) if !name.contains('@') => format!("{name}@{host}"),
            _ => name.to_string(),
        }
    }

    /// Both ends of an edge as node ids, or why they name none.
    fn graph_ends(&self, from: &str, to: &str) -> Result<(String, String), String> {
        let f = self.graph_node_id(from);
        let t = self.graph_node_id(to);
        if f.is_empty() || t.is_empty() {
            return Err(
                "an edge needs two ends: an agent (name or name@host) or a terminal id".to_string(),
            );
        }
        if f == t {
            return Err(format!("an edge needs two different ends, not {f} twice"));
        }
        Ok((f, t))
    }

    /// The fleet and the shown terminals, joined with what the graph records.
    fn graph_view(&self) -> crate::graph::GraphView {
        use crate::graph::{FleetNode, WallTerminal};
        let mut fleet = Vec::new();
        for h in bus_hosts(self.bus.as_ref()) {
            for a in h.agents {
                let parent = (!a.agent.parent.is_empty()).then(|| {
                    if a.agent.parent.contains('@') || h.host.is_empty() {
                        a.agent.parent.clone()
                    } else {
                        format!("{}@{}", a.agent.parent, h.host)
                    }
                });
                fleet.push(FleetNode {
                    target: a.target.clone(),
                    parent,
                    status: a.agent.status.clone(),
                });
            }
        }
        let terminals: Vec<WallTerminal> = self
            .model
            .shown_order()
            .iter()
            .map(|id| WallTerminal {
                id: id.clone(),
                agent: self.title_parts(id).1.map(|a| self.graph_node_id(&a)),
            })
            .collect();
        self.graph.view(&fleet, &terminals)
    }

    /// Form agent teams (`agentTeams` on) when what they read changed: each
    /// team's change one step, its lead's ([`crate::teams`]).
    fn form_teams(&mut self) {
        if !std::mem::take(&mut self.teams_due) || !self.model.config().agent_teams {
            return;
        }
        let view = self.graph_view();
        // Columns are one level deep: every team plans, however deep its
        // lead sits, and each forms its own column.
        let plans = crate::teams::plan(&view, usize::MAX);
        // A `team:<lead>` record goes with its team's group, never because a
        // read plans no team for it (an empty or not yet connected fleet, a
        // team a cell short for a while): it is what keeps a sub-team a
        // person took out from nesting again.
        let leads: std::collections::BTreeSet<String> = self
            .groups
            .ids()
            .into_iter()
            .filter_map(|g| self.groups.group(&g).and_then(|x| x.team.clone()))
            .collect();
        self.model
            .store_mut()
            .mark_teamed::<&str>(&[], Some(&leads));
        for p in &plans {
            if let Some(what) = self.form_team(p) {
                self.apply_z_order();
                self.model.notify_changed();
                self.record_layout(&what, Source::Agent(&p.lead));
            }
        }
    }

    /// Form or grow one team's column: its lead's terminal first, then its
    /// workers' terminals in no group, each only if no team placed it
    /// before. A sub-team is a column of its own (its lead first), not a
    /// cell of this one. A new team needs two terminals to place; a lead
    /// that sat in its own lead's column as a worker leaves it for its own
    /// when it spawns its first agent. A team column grown past
    /// `teamTabsOver` members turns to tabs (once, as it crosses: a person
    /// who stacks it again keeps the stack). What it did, if anything.
    fn form_team(&mut self, plan: &crate::teams::TeamPlan) -> Option<String> {
        use crate::teams::TeamCell;
        let lead = plan.lead.clone();
        let lead_terminal = match plan.cells.first() {
            Some(TeamCell::Terminal(t)) => Some(t.clone()),
            _ => None,
        };
        let (mut place, mut seen) = (Vec::new(), Vec::new());
        for cell in &plan.cells {
            match cell {
                TeamCell::Terminal(t) if self.model.store().teamed(t) => {}
                TeamCell::Terminal(t) if self.groups.group_of(t).is_none() => place.push(t.clone()),
                TeamCell::Terminal(t) => seen.push(t.clone()),
                // A sub-team forms its own column, beside this one.
                TeamCell::Team(_) => {}
            }
        }
        let existing = self.groups.team_of(&lead);
        // A sub-lead placed as a worker in an ancestor's team column (before
        // it had agents of its own) that now spawns its first one takes its
        // own column, never overriding a person's move out to the canvas or
        // into a column that is no team.
        let promote_from_team = if existing.is_none() && !place.is_empty() {
            lead_terminal.as_ref().and_then(|lt| {
                if place.contains(lt) {
                    return None;
                }
                let anc_gid = self.groups.group_of(lt)?;
                self.groups.group(&anc_gid)?.team.as_ref()?;
                Some(anc_gid)
            })
        } else {
            None
        };
        if existing.is_none() && promote_from_team.is_none() && place.len() < 2 {
            return None;
        }
        let tabs_over = self.model.config().team_tabs_over.max(0.0) as usize;
        let mut marks = seen;
        let acted = !place.is_empty() || promote_from_team.is_some();
        let (gid, before) = match existing {
            Some(gid) => {
                let before = self.groups.group(&gid).map_or(0, |g| g.members.len());
                (gid, before)
            }
            None => {
                let name = lead.split('@').next().unwrap_or(&lead).to_owned();
                let mut first = Vec::new();
                let promoted_lt = promote_from_team
                    .as_ref()
                    .and_then(|_| lead_terminal.clone());
                if let Some(ref lt) = promoted_lt {
                    first.push(lt.clone());
                }
                first.extend(place.iter().cloned());
                let options = CreateGroupOptions {
                    name: Some(name),
                    layout: Some(GroupLayout::Stack),
                    ..CreateGroupOptions::default()
                };
                let made = self.with_groups(|g, host| {
                    let gid = g.create(host, &first, options)?;
                    g.set_team(&gid, Some(&lead))?;
                    Ok::<_, crate::groups::GroupError>(gid)
                });
                let gid = made.ok()?;
                if promote_from_team.is_some() {
                    marks.push(format!("team:{lead}"));
                }
                marks.append(&mut place);
                (gid, 0)
            }
        };
        let more = place.clone();
        self.with_groups(|g, host| {
            if !more.is_empty() {
                let _ = g.add(host, &gid, &more);
            }
            if let Some(t) = lead_terminal.as_ref().filter(|t| more.contains(t)) {
                let _ = g.put_first(host, &gid, t);
            }
            let after = g.group(&gid).map_or(0, |x| x.members.len());
            let stacked = g
                .group(&gid)
                .is_some_and(|x| x.layout == GroupLayout::Stack);
            if stacked && before <= tabs_over && after > tabs_over {
                let _ = g.set_layout(
                    host,
                    &gid,
                    GroupLayout::Tabs,
                    crate::groups::SetLayoutOptions::default(),
                );
            }
        });
        marks.extend(place);
        self.model.store_mut().mark_teamed(&marks, None);
        acted.then(|| format!("agent teams: {lead}'s team ({gid})"))
    }

    /// The edges to draw this frame and the messages in flight, each routed
    /// through the group frames between its ends ([`crate::bundle`]).
    ///
    /// The routes are built again every frame, pans included, on purpose: a
    /// route is a few dozen de Boor evaluations (microseconds for a hundred
    /// edges), while a cache would have to key on the zoom as well (title bars
    /// and group headers are sized in screen px, so their world rects change
    /// with it) and would draw a stale route whenever a rect moved without a
    /// model generation bump. The join with the fleet is cached
    /// ([`GraphCache`]), since that is the cost.
    fn graph_edge_frames(
        &mut self,
        terminals: &[TerminalFrame],
        title_bars: &[TitleBarFrame],
        group_frames: &[GroupFrame],
    ) -> GraphFrames {
        if self.graph.land_flights(self.now_ms) > 0 {
            self.graph_gen += 1;
        }
        if !self.graph.shown || self.fullscreen.active() {
            // Nothing is drawn: a tie line has nothing to cross.
            self.drawn_wires.0.clear();
            return GraphFrames::default();
        }
        let cache_key = (self.model.generation(), self.bus_gen, self.graph_gen);
        if self.cached_graph_edges.as_ref().map(|c| c.key) != Some(cache_key) {
            let view = self.graph_view();
            let on_wall =
                |f: Option<&str>, t: Option<&str>| matches!((f, t), (Some(f), Some(t)) if f != t);
            let edges = view
                .edges
                .into_iter()
                .filter(|e| on_wall(e.from_terminal.as_deref(), e.to_terminal.as_deref()))
                .collect();
            let flights = view
                .flights
                .into_iter()
                .filter(|f| on_wall(f.from_terminal.as_deref(), f.to_terminal.as_deref()))
                .collect();
            self.cached_graph_edges = Some(GraphCache {
                key: cache_key,
                edges,
                flights,
            });
        }
        let Some(cache) = &self.cached_graph_edges else {
            return GraphFrames::default();
        };
        let clips = self.model.store().clips();
        if cache.edges.is_empty() && cache.flights.is_empty() && clips.is_empty() {
            self.drawn_wires.0.clear();
            return GraphFrames::default();
        }
        let window = |id: &str| -> Option<(Rect, f64)> {
            let t = terminals.iter().find(|t| t.id == id)?;
            let mut r = t.body_rect;
            if let Some(b) = title_bars.iter().find(|b| b.terminal_id == id) {
                r.min_x = r.min_x.min(b.rect.min_x);
                r.min_y = r.min_y.min(b.rect.min_y);
                r.max_x = r.max_x.max(b.rect.max_x);
                r.max_y = r.max_y.max(b.rect.max_y);
            }
            Some((r, t.z))
        };
        let cfg = self.model.config();
        let zoom = self.model.camera().zoom().max(1e-9);
        let routing = crate::bundle::Routing {
            tree: self.group_tree(group_frames),
            strength: cfg.edge_bundling,
            clips: clips
                .iter()
                .map(|(id, c)| (id.clone(), c.clone()))
                .collect(),
            clip_spacing: cfg.clip_spacing / zoom,
            tie_every: cfg.clip_tie_every / zoom,
        };
        let history = cfg.message_history;

        // Every wire to route this frame, edges then flights, with what each needs:
        // the item, each end's window and z, and each end's terminal.
        enum Item<'c> {
            Edge(&'c crate::graph::GraphEdge),
            Flight(&'c crate::graph::Flight, crate::graph::FlightState),
        }
        type Window = (Rect, f64);
        let mut items: Vec<(Item<'_>, Window, Window, &str, &str)> = Vec::new();
        for e in &cache.edges {
            if e.kind == crate::graph::EdgeKind::Message && !history {
                continue;
            }
            let (Some(ft), Some(tt)) = (e.from_terminal.as_deref(), e.to_terminal.as_deref())
            else {
                continue;
            };
            if let (Some(f), Some(t)) = (window(ft), window(tt)) {
                items.push((Item::Edge(e), f, t, ft, tt));
            }
        }
        for fl in &cache.flights {
            let Some(state) = crate::graph::flight_state(fl.sent_ms, self.now_ms) else {
                continue;
            };
            let (Some(ft), Some(tt)) = (fl.from_terminal.as_deref(), fl.to_terminal.as_deref())
            else {
                continue;
            };
            if let (Some(f), Some(t)) = (window(ft), window(tt)) {
                items.push((Item::Flight(fl, state), f, t, ft, tt));
            }
        }
        let wires: Vec<crate::bundle::Wire<'_>> = items
            .iter()
            .map(|(item, (fr, _), (tr, _), ft, tt)| {
                let (from, to, kind) = match item {
                    Item::Edge(e) => (e.from.as_str(), e.to.as_str(), e.kind),
                    Item::Flight(f, _) => (
                        f.from.as_str(),
                        f.to.as_str(),
                        crate::graph::EdgeKind::Message,
                    ),
                };
                let pair = crate::clips::Pair::new(from, to);
                crate::bundle::Wire {
                    reversed: pair.a != from,
                    pair,
                    ends: crate::bundle::EdgeEnds {
                        from: ft,
                        to: tt,
                        from_rect: *fr,
                        to_rect: *tr,
                    },
                    bow: kind.bow(),
                }
            })
            .collect();
        let layout = routing.layout(&wires);
        self.drawn_wires = (
            wires
                .iter()
                .zip(&layout.curves)
                .map(|(w, c)| (w.pair.clone(), c.clone()))
                .collect(),
            routing.clip_spacing,
        );

        let mut out = GraphFrames::default();
        // How high each clip draws: just over the highest wire it holds.
        let mut clip_z: HashMap<&str, f64> = HashMap::new();
        for ((item, (fr, fz), (tr, tz), ft, tt), (wire, points)) in
            items.iter().zip(wires.iter().zip(layout.curves))
        {
            let z = fz.min(*tz) - 0.05;
            for (id, c) in &routing.clips {
                if c.holds(&wire.pair) {
                    let at = clip_z.entry(id.as_str()).or_insert(f64::MIN);
                    *at = at.max(z + 0.02);
                }
            }
            match item {
                Item::Edge(e) => out.edges.push(GraphEdgeFrame {
                    kind: e.kind,
                    from: e.from.clone(),
                    to: e.to.clone(),
                    from_terminal: (*ft).to_string(),
                    to_terminal: (*tt).to_string(),
                    from_rect: *fr,
                    to_rect: *tr,
                    z,
                    count: e.count,
                    label: e.label.clone(),
                    points,
                    faint: e.kind == crate::graph::EdgeKind::Message,
                    lit: false,
                }),
                Item::Flight(f, state) => {
                    let Some(head) = crate::bundle::along(&points, state.progress) else {
                        continue;
                    };
                    let trail = crate::bundle::stretch(
                        &points,
                        state.progress - FLIGHT_TRAIL,
                        state.progress,
                    );
                    out.flights.push(MessageFlightFrame {
                        from: f.from.clone(),
                        to: f.to.clone(),
                        from_terminal: (*ft).to_string(),
                        to_terminal: (*tt).to_string(),
                        points,
                        progress: state.progress,
                        alpha: state.alpha,
                        head,
                        trail,
                        z: z + 0.01,
                        preview: f.preview.clone(),
                    });
                }
            }
        }
        // A clip no wire runs through sits on the canvas under every window.
        let floor = terminals.iter().map(|t| t.z).fold(f64::MAX, f64::min) - 0.05;
        let floor = if floor.is_finite() { floor } else { 0.0 };
        let z_of = |id: &str| clip_z.get(id).copied().unwrap_or(floor);
        out.ties = layout
            .ties
            .into_iter()
            .map(|mark| TieMarkFrame {
                z: z_of(&mark.from).min(z_of(&mark.to)),
                mark,
            })
            .collect();
        out.clips = layout
            .bars
            .into_iter()
            .map(|bar| ClipFrame {
                z: z_of(&bar.id),
                bar,
            })
            .collect();
        out
    }

    /// The clips that move with group `gid`, and where each is: those whose
    /// every wire has both ends on terminals in it (nested groups included).
    /// A clip holding a wire that leaves the group stays where it was put.
    fn clips_riding(&self, gid: &str) -> Vec<(String, Point)> {
        let clips = self.model.store().clips();
        if clips.is_empty() {
            return Vec::new();
        }
        let mut inside: HashSet<String> = HashSet::new();
        let mut todo = vec![gid.to_string()];
        while let Some(g) = todo.pop() {
            if let Some(group) = self.groups.group(&g) {
                inside.extend(group.members.iter().cloned());
            }
        }
        let view = self.graph_view();
        let in_group = |node: &str| {
            view.node(node)
                .and_then(|n| n.terminal.as_deref())
                .is_some_and(|t| inside.contains(t))
        };
        clips
            .iter()
            .filter(|(_, c)| {
                !c.strands.is_empty() && c.strands.iter().all(|p| in_group(&p.a) && in_group(&p.b))
            })
            .map(|(id, c)| (id.clone(), c.at()))
            .collect()
    }

    /// Put each clip of `riding` at where it was plus `(dx, dy)`, and persist.
    fn place_clips(&mut self, riding: &[(String, Point)], dx: f64, dy: f64) {
        if !riding.is_empty() {
            self.place_clips_unsaved(riding, dx, dy);
            self.model.store().save_clips();
        }
    }

    /// [`Self::place_clips`] without persisting: a drag's each step.
    fn place_clips_unsaved(&mut self, riding: &[(String, Point)], dx: f64, dy: f64) {
        if riding.is_empty() {
            return;
        }
        let mut clips = self.model.store().clips().clone();
        for (id, at) in riding {
            if let Some(c) = clips.get_mut(id) {
                (c.x, c.y) = (at.x + dx, at.y + dy);
            }
        }
        self.model.store_mut().set_clips_unsaved(clips);
    }

    /// A group drag is over (ended, dropped, refused or cancelled): put its
    /// riding clips where its anchor member really went, and persist.
    fn settle_drag_clips(&mut self) {
        // Any member still there says how far the group went (one may have
        // closed mid-drag).
        let Some((start, now)) = self
            .drag_anchor
            .iter()
            .find_map(|(id, start)| self.model.terminal(id).map(|t| (*start, t.position)))
        else {
            return;
        };
        let riding = self.drag_clips.clone();
        self.place_clips(&riding, now.x - start.x, now.y - start.y);
    }

    /// Whether clips are drawn now (the graph shown, no fullscreen): only a
    /// drawn clip can be grabbed or given a menu.
    fn clips_drawn(&self) -> bool {
        self.graph.shown && !self.fullscreen.active()
    }

    /// Every pair of nodes the graph has an edge between, now.
    fn graph_pairs(&self) -> BTreeSet<crate::clips::Pair> {
        self.graph_view()
            .edges
            .iter()
            .map(|e| crate::clips::Pair::new(&e.from, &e.to))
            .collect()
    }

    /// After an edge was removed on purpose (an unlink, `wall.graph.clear`):
    /// each pair of `before` with no edge left leaves every clip. Only here: a
    /// pair merely missing from the graph (the fleet not read yet after a
    /// restart, an agent gone from its feed) keeps its strands.
    ///
    /// The strand follows its edge, so it is no one's layout step: it is
    /// recorded as the system's (never undone on its own), and the pair is
    /// remembered so an undo of an earlier step does not put the strand back
    /// while the pair still has no edge ([`Self::apply_layout`]).
    fn forget_removed_wires(&mut self, before: &BTreeSet<crate::clips::Pair>) {
        let now = self.graph_pairs();
        let mut clips = self.model.store().clips().clone();
        let mut any = false;
        for gone in before.difference(&now) {
            self.forgotten_pairs.insert(gone.clone());
            any |= crate::clips::forget_wire(&mut clips, gone);
        }
        if any {
            self.model.store_mut().set_clips(clips);
            self.record_layout(
                "a wire left its clips with its edge",
                Source::System("graph"),
            );
        }
    }

    /// What a clip op reads of the wall: each wire's two windows' centres,
    /// the wires drawn last frame, and the strand spacing then.
    fn clip_context(&self) -> crate::clips::ClipContext {
        let view = self.graph_view();
        let centre = |node: &str| -> Option<Point> {
            let t = view.node(node)?.terminal.as_deref()?;
            Some(self.model.terminal_rect(t)?.centre())
        };
        let ends = view
            .edges
            .iter()
            .filter_map(|e| {
                Some((
                    crate::clips::Pair::new(&e.from, &e.to),
                    (centre(&e.from)?, centre(&e.to)?),
                ))
            })
            .collect();
        crate::clips::ClipContext {
            ends,
            drawn: self.drawn_wires.0.clone(),
            spacing: self.drawn_wires.1,
        }
    }

    /// What team chips read ([`TeamWork`]), kept while the bus, the layout
    /// and the graph are as they were; `None` when no group is a team or no
    /// task is open (nothing to plan).
    fn team_work(&mut self) -> Option<std::sync::Arc<TeamWork>> {
        let key = (self.bus_gen, self.model.generation(), self.graph_gen);
        if let Some((k, work)) = &self.team_work_cache {
            if *k == key {
                return work.clone();
            }
        }
        let work = self.build_team_work().map(std::sync::Arc::new);
        self.team_work_cache = Some((key, work.clone()));
        work
    }

    fn build_team_work(&self) -> Option<TeamWork> {
        let open = self.open_tasks_by_owner();
        let any_team = self
            .groups
            .ids()
            .iter()
            .any(|g| self.groups.group(g).is_some_and(|x| x.team.is_some()));
        if open.is_empty() || !any_team {
            return None;
        }
        let view = self.graph_view();
        // Columns are one level deep: every team plans, however deep its
        // lead sits, and each forms its own column.
        let plans = crate::teams::plan(&view, usize::MAX);
        let agent_of = view
            .nodes
            .iter()
            .filter(|n| n.agent)
            .filter_map(|n| n.terminal.clone().map(|t| (t, n.id.clone())))
            .collect();
        let snap = self.bus.as_ref()?;
        Some(TeamWork {
            plans,
            agent_of,
            open,
            host: snap.host.clone().unwrap_or_default(),
            stale: snap.work.stale,
        })
    }

    /// Every owner's open tasks, as team chips show them, from the fleet's
    /// work on the bus snapshot (the last known, when the feed is stale).
    fn open_tasks_by_owner(&self) -> BTreeMap<String, Vec<crate::team_chips::ChipTask>> {
        let Some(work) = self.bus.as_ref().map(|s| &s.work) else {
            return BTreeMap::new();
        };
        // Owners qualified with the work's host, as the graph's agents are
        // with the bus's ([`crate::team_chips::qualify`]).
        work.open_tasks_by_owner()
            .into_iter()
            .map(|(owner, tasks)| {
                let chips: Vec<crate::team_chips::ChipTask> = tasks
                    .into_iter()
                    .map(|t| crate::team_chips::ChipTask {
                        id: t.id.clone(),
                        title: t.title.clone(),
                        state: t.state.clone(),
                        blocked_by_decision: t.blocked_by_decision,
                    })
                    .collect();
                (crate::team_chips::qualify(owner, &work.tasks_host), chips)
            })
            .fold(
                BTreeMap::new(),
                |mut acc: BTreeMap<String, Vec<_>>, (k, v)| {
                    acc.entry(k).or_default().extend(v);
                    acc
                },
            )
    }

    /// The task a chip of `group`'s header at world point `at` opens
    /// (`Some(None)` for a "+N" chip), if one is there.
    fn team_chip_at(&self, at: Point, group: &str) -> Option<Option<String>> {
        self.drawn_chips
            .iter()
            .find(|(g, c)| g == group && c.contains(at))
            .map(|(_, c)| c.task_id.clone())
    }

    /// The terminal a tab of `group`'s header at world point `at` shows, if
    /// one is there.
    fn group_tab_at(&self, at: Point, group: &str) -> Option<String> {
        self.drawn_tabs
            .iter()
            .find(|(g, t)| g == group && t.contains(at))
            .map(|(_, t)| t.id.clone())
    }

    /// The pointer is over `chip` (group and task), or over none: a change
    /// redraws, as a hovered link does.
    fn set_hovered_chip(&mut self, chip: Option<(String, Option<String>)>) {
        if self.hovered_chip != chip {
            self.hovered_chip = chip;
            self.model.notify_view_changed();
        }
    }

    /// The wall's group tree as edge routing reads it: every group and its
    /// parent, each drawn group's frame (header included), and the terminals in
    /// each.
    fn group_tree(&self, group_frames: &[GroupFrame]) -> crate::bundle::GroupTree {
        let frames: HashMap<&str, Rect> = group_frames
            .iter()
            .map(|g| {
                let (f, h) = (g.frame_rect, g.header_rect);
                let rect = Rect::new(
                    f.min_x.min(h.min_x),
                    f.min_y.min(h.min_y),
                    f.max_x.max(h.max_x),
                    f.max_y.max(h.max_y),
                );
                (g.id.as_str(), rect)
            })
            .collect();
        let mut tree = crate::bundle::GroupTree::new();
        for gid in self.groups.ids() {
            tree.group(&gid, None, frames.get(gid.as_str()).copied());
            if let Some(group) = self.groups.group(&gid) {
                for m in &group.members {
                    tree.member(m, &gid);
                }
            }
        }
        tree
    }

    fn agent_footprint_changed(&mut self, id: &str) {
        let mut av = std::mem::take(&mut self.model.agent_views);
        let default_side = self.model.config().agent_view_side;
        av.sync_open_from_store(self.model.store(), default_side);
        let mut bridge = AgentFootprintBridge {
            desk_view: desk_view_of(&self.model, self.ui_covers),
            model: &mut self.model,
            groups: &mut self.groups,
            fullscreen: &self.fullscreen,
            names: &mut self.names,
            needs_fullscreen_refit: false,
        };
        av.prune(&bridge, |tid| {
            bridge.model.terminal(tid).is_some() || bridge.model.store().agent_view(tid).is_some()
        });
        av.footprint_changed(&mut bridge, id);
        let refit = bridge.needs_fullscreen_refit;
        let _ = av.drain_effects();
        self.model.agent_views = av;
        self.sync_groups_to_store();
        self.apply_z_order();
        if refit {
            self.flush_cross_effects(true, Vec::new());
        }
    }
}

// ── WallApi implementation for WallCore (all 54 wall.* verbs) ────────────────

fn knob_to_json(val: KnobValue) -> Value {
    match val {
        KnobValue::Bool(b) => Value::Bool(b),
        KnobValue::Number(n) => json!(n),
        KnobValue::Text(s) => Value::String(s),
    }
}

fn json_to_knob_input(val: Value) -> KnobInput {
    match val {
        Value::Bool(b) => KnobInput::Bool(b),
        Value::Number(n) => KnobInput::Number(n.as_f64().unwrap_or(f64::NAN)),
        Value::String(s) => KnobInput::Text(s),
        other => KnobInput::Text(other.to_string()),
    }
}

fn parse_split_dir(dir: &str) -> Result<SplitInsertDir, String> {
    SplitInsertDir::from_str(dir).map_err(|e| e.to_string())
}

fn parse_direction(dir: &str) -> Result<Direction, String> {
    match dir {
        "left" => Ok(Direction::Left),
        "right" => Ok(Direction::Right),
        "up" => Ok(Direction::Up),
        "down" => Ok(Direction::Down),
        other => Err(format!(
            "direction must be left, right, up or down, not '{other}'"
        )),
    }
}

impl WallApi for WallCore {
    fn history_undo(&mut self) -> Result<String, String> {
        self.history_move(false)
    }

    fn history_redo(&mut self) -> Result<String, String> {
        self.history_move(true)
    }

    fn history_log(
        &self,
        n: usize,
        by: Option<&str>,
    ) -> Result<Vec<crate::history::HistoryEntry>, String> {
        match self.history.as_ref() {
            Some(h) => Ok(h.log(n, by)),
            None => Err("this wall keeps no layout history".into()),
        }
    }

    fn history_depth(&self) -> (usize, usize) {
        self.history.as_ref().map_or((0, 0), |h| h.depth())
    }

    fn history_begin(&mut self, actor: Actor) -> Result<(), String> {
        let Some(h) = self.history.as_mut() else {
            return Err("this wall keeps no layout history".into());
        };
        // An open burst, anyone's, ends here (the history logs whose begin
        // ended it).
        h.begin(&actor)?;
        self.history_group = Some(actor);
        Ok(())
    }

    fn history_end(&mut self, actor: Option<Actor>) -> Result<(), String> {
        if self.history.is_none() {
            return Err("this wall keeps no layout history".into());
        }
        match (&self.history_group, actor) {
            (None, _) => Err("no history burst is open".into()),
            (Some(owner), Some(who)) if *owner != who => Err(format!(
                "the open history burst is {}'s, not {}'s",
                owner.label(),
                who.label()
            )),
            _ => {
                self.close_history_group();
                Ok(())
            }
        }
    }

    fn snapshot(&self) -> CmdWallSnapshot {
        let terminals = self
            .model
            .order()
            .iter()
            .map(|id| {
                let entry = self.model.terminal(id);
                let generation = entry.and_then(|e| e.conn_state.generation());
                let conn_state = entry
                    .map(|e| &e.conn_state)
                    .filter(|s| !s.is_live() || s.generation().is_some())
                    .cloned();
                TerminalSummary {
                    id: id.clone(),
                    name: self.model.name_of(id),
                    hidden: self.model.store().hidden(id),
                    group: self.groups.group_of(id),
                    generation,
                    conn_state,
                }
            })
            .collect();
        let groups = self
            .groups
            .ids()
            .into_iter()
            .filter_map(|gid| {
                let g = self.groups.group(&gid)?;
                Some(GroupSummary {
                    id: gid.clone(),
                    name: self
                        .groups
                        .name_of(&gid, &|id| self.model.shown_name(id))
                        .unwrap_or_else(|_| gid.clone()),
                    layout: g.layout.as_str().to_owned(),
                    columns: g.columns,
                    gap: g.gap,
                    bars: g.split.as_ref().map(|s| s.bars),
                    members: g
                        .members
                        .iter()
                        .filter(|id| self.model.terminal(id).is_some())
                        .cloned()
                        .collect(),
                    parent: None,
                    team: g.team.clone(),
                })
            })
            .collect();
        CmdWallSnapshot {
            terminals,
            groups,
            selection: self.model.selection().to_vec(),
        }
    }

    fn has_terminal(&self, id: &str) -> bool {
        self.model.terminal(id).is_some()
    }

    fn is_shown(&self, id: &str) -> bool {
        self.model.is_shown(id)
    }

    fn shown_order(&self) -> Vec<String> {
        self.model.shown_order()
    }

    fn focused_id(&self) -> Option<String> {
        self.model.focused_id().map(str::to_owned)
    }

    fn hide(&mut self, id: &str) -> Result<(), String> {
        self.hide_terminal(id);
        Ok(())
    }

    fn show(&mut self, id: &str) -> Result<(), String> {
        self.show_terminal(id);
        Ok(())
    }

    fn focus(&mut self, id: &str) -> Result<(), String> {
        if !self.focus(Some(id), false) {
            return Err(format!("no terminal '{id}'"));
        }
        Ok(())
    }

    fn focus_and_frame(&mut self, id: &str) -> Result<(), String> {
        if !self.focus(Some(id), true) {
            return Err(format!("no terminal '{id}'"));
        }
        Ok(())
    }

    fn spawn(&mut self, at: Option<Point>) -> Result<String, String> {
        let zoom = self.model.camera().zoom();
        self.termd.dismiss_lost();
        let request = self.ask_spawn(PendingSpawn {
            window_top_left: at,
            zoom_when_asked: zoom,
            split: None,
            attach_target: None,
            open_agent_view: false,
            take_focus: true,
            // One asked for at a point stays there, off the rows.
            rows: if at.is_some() {
                SpawnRows::Float
            } else {
                SpawnRows::Auto
            },
        });
        self.model.push_effect(WallEffect::SpawnTerminal {
            request,
            window_top_left: at,
            argv: None,
            cols: self.new_terminal_cells().0,
            rows: self.new_terminal_cells().1,
        });
        self.model.notify_changed();
        Ok("pending".to_owned())
    }

    fn fit_all(&mut self) -> Result<(), String> {
        WallCore::fit_all(self);
        Ok(())
    }

    fn close_terminal(&mut self, id: &str) -> Result<CommandReply, String> {
        Ok(WallCore::close_terminal(self, id))
    }

    fn rename_terminal(&mut self, id: &str, name: &str) -> Result<(), String> {
        if !self.model.rename(id, name) {
            return Err(format!("no terminal '{id}'"));
        }
        Ok(())
    }

    fn terminal_name(&self, id: &str) -> String {
        self.model.name_of(id)
    }

    fn selection(&self) -> Vec<String> {
        self.model.selection().to_vec()
    }

    fn select(&mut self, ids: &[String]) -> Result<(), String> {
        self.model.select(ids);
        Ok(())
    }

    fn terminal_selection_text(&self, id: &str) -> String {
        self.selection_text_cache
            .get(id)
            .cloned()
            .unwrap_or_default()
    }

    fn selection_clipboard(&self) -> String {
        self.model.selection_clipboard().to_owned()
    }

    fn write_clipboard(&mut self, text: &str) -> Result<(), String> {
        self.model.push_effect(WallEffect::WriteClipboard {
            text: text.to_owned(),
        });
        Ok(())
    }

    fn read_clipboard(&mut self) -> Result<String, String> {
        Err("clipboard read requires host delivery".to_owned())
    }

    fn request_clipboard_paste(&mut self, id: &str) -> Result<Option<String>, String> {
        if !self.model.accepts_terminal_input(id) {
            return Ok(None);
        }
        self.model.push_effect(WallEffect::ReadClipboard {
            target: id.to_owned(),
        });
        Ok(None)
    }

    fn paste_into_terminal(&mut self, id: &str, text: &str) -> Result<bool, String> {
        if !self.model.accepts_terminal_input(id) {
            return Ok(false);
        }
        if self.model.config().selection_clear_on_typing {
            self.clear_text_selection(id);
        }
        self.model.push_effect(WallEffect::PasteTerminal {
            id: id.to_owned(),
            text: text.to_owned(),
        });
        Ok(true)
    }

    fn notify(&mut self, message: &str) {
        self.model.notify(message, self.now_ms);
    }

    fn fullscreen_info(&self) -> FullscreenStatus {
        let state = self.fullscreen.state();
        let mode = match self.fullscreen.mode() {
            Some(FullscreenMode::Single) => "single".to_owned(),
            Some(FullscreenMode::Group) => "group".to_owned(),
            None => String::new(),
        };
        FullscreenStatus {
            active: self.fullscreen.active(),
            mode,
            target: self.fullscreen.target().map(str::to_owned),
            id: self.fullscreen.id().map(str::to_owned),
            group_id: self.fullscreen.group_id().map(str::to_owned),
            return_group: state.and_then(|s| s.return_group.clone()),
            maximized: self.fullscreen.maximized(),
            line_px: state.map_or(0.0, |s| s.line_px),
            state: state.and_then(|s| serde_json::to_value(s).ok()),
        }
    }

    fn fullscreen_exit(&mut self) -> Result<(), String> {
        self.with_fullscreen(|fs, host| fs.exit(host));
        Ok(())
    }

    fn fullscreen_enter_default(&mut self, id: &str) -> Result<bool, String> {
        self.overview_exit(false);
        Ok(self.with_fullscreen(|fs, host| fs.enter_default(host, id)))
    }

    fn fullscreen_enter(&mut self, id: &str, return_group: Option<&str>) -> Result<bool, String> {
        self.overview_exit(false);
        let opts = EnterOptions {
            return_group: return_group.map(str::to_owned),
            solo_override: true,
        };
        Ok(self.with_fullscreen(|fs, host| fs.enter_with(host, id, opts)))
    }

    fn fullscreen_enter_group(&mut self, gid: &str) -> Result<bool, String> {
        self.overview_exit(false);
        Ok(self.with_fullscreen(|fs, host| fs.enter_group(host, gid)))
    }

    fn maximize_enter(&mut self, id: &str) -> Result<bool, String> {
        self.overview_exit(false);
        Ok(self.with_fullscreen(|fs, host| fs.enter_column(host, id)))
    }

    fn fullscreen_text(&mut self, dir: i32) -> Result<Option<f64>, String> {
        let step = if dir > 0 {
            TextStep::Bigger
        } else if dir < 0 {
            TextStep::Smaller
        } else {
            TextStep::Reset
        };
        Ok(self.with_fullscreen(|fs, host| fs.text(host, step)))
    }

    fn has_group(&self, gid: &str) -> bool {
        self.groups.group(gid).is_some()
    }

    fn group_of(&self, id: &str) -> Option<String> {
        self.groups.group_of(id)
    }

    fn group_info(&self, gid: &str) -> Result<GroupSummary, String> {
        let g = self.groups.get(gid).map_err(|e| e.to_string())?;
        Ok(GroupSummary {
            id: gid.to_owned(),
            name: self
                .groups
                .name_of(gid, &|id| self.model.shown_name(id))
                .map_err(|e| e.to_string())?,
            layout: g.layout_name().to_owned(),
            columns: g.desk.columns.len(),
            gap: g.gap,
            bars: g.split.as_ref().map(|s| s.bars),
            members: g.members.clone(),
            parent: None,
            team: g.team.clone(),
        })
    }

    fn group_name(&self, gid: &str) -> Result<String, String> {
        self.groups
            .name_of(gid, &|id| self.model.shown_name(id))
            .map_err(|e| e.to_string())
    }

    fn group_create(&mut self, ids: &[String]) -> Result<String, String> {
        let gid = self
            .with_groups(|g, host| g.create(host, ids, CreateGroupOptions::default()))
            .map_err(|e| e.to_string())?;
        self.apply_z_order();
        self.model.notify_changed();
        Ok(gid)
    }

    fn group_add(&mut self, gid: &str, ids: &[String]) -> Result<(), String> {
        self.with_groups(|g, host| g.add(host, gid, ids))
            .map_err(|e| e.to_string())?;
        self.apply_z_order();
        self.model.notify_changed();
        Ok(())
    }

    fn group_remove(&mut self, ids: &[String]) -> Result<(), String> {
        let columns: Vec<(String, String)> = ids
            .iter()
            .filter_map(|id| Some((id.clone(), self.groups.group_of(id)?)))
            .collect();
        self.with_groups(|g, host| g.remove(host, ids))
            .map_err(|e| e.to_string())?;
        self.beside_their_columns(&columns);
        self.apply_z_order();
        self.model.notify_changed();
        Ok(())
    }

    fn group_ungroup(&mut self, gid: &str) -> Result<(), String> {
        let members = {
            let view = self.read_groups_view();
            self.groups.shown_members(&view, gid).unwrap_or_default()
        };
        self.with_groups(|g, host| g.ungroup(host, gid))
            .map_err(|e| e.to_string())?;
        if !members.is_empty() {
            self.model.select(&members);
        }
        self.apply_z_order();
        self.model.notify_changed();
        Ok(())
    }

    fn group_set_layout(
        &mut self,
        gid: &str,
        layout: &str,
        gap: Option<f64>,
    ) -> Result<(), String> {
        let parsed = GroupLayout::from_str(layout)?;
        self.with_groups(|g, host| g.set_layout(host, gid, parsed, SetLayoutOptions { gap }))
            .map_err(|e| e.to_string())?;
        self.apply_z_order();
        self.model.notify_changed();
        Ok(())
    }

    fn group_set_bars(&mut self, gid: &str, on: bool) -> Result<(), String> {
        self.with_groups(|g, host| g.set_bars(host, gid, on))
            .map_err(|e| e.to_string())?;
        self.model.notify_changed();
        Ok(())
    }

    fn group_set_gap(&mut self, gid: &str, gap: f64) -> Result<(), String> {
        self.with_groups(|g, host| g.set_gap(host, gid, gap))
            .map_err(|e| e.to_string())?;
        self.model.notify_changed();
        Ok(())
    }

    fn group_rename(&mut self, gid: &str, name: &str) -> Result<(), String> {
        self.with_groups(|g, host| g.rename(host, gid, name))
            .map_err(|e| e.to_string())?;
        self.model.notify_changed();
        Ok(())
    }

    fn arrange(&mut self, by: Option<ArrangeBy>) -> Result<usize, String> {
        if let Some(by) = by {
            self.config_set("arrangeBy", json!(by.as_str()))?;
        }
        Ok(self.arrange_wall())
    }

    fn strip_focus(&mut self, dir: &str) -> Result<Option<String>, String> {
        let dir = StripDir::parse(dir).ok_or_else(|| {
            format!("a strip goes left, right, up, down, first or last, not '{dir}'")
        })?;
        WallCore::strip_focus(self, dir)
    }

    fn strip_move(&mut self, dir: &str) -> Result<String, String> {
        let dir = StripDir::parse(dir)
            .filter(|d| !matches!(d, StripDir::First | StripDir::Last))
            .ok_or_else(|| format!("a unit moves left, right, up or down, not '{dir}'"))?;
        WallCore::strip_move(self, dir)
    }

    fn strip_consume(&mut self, dir: &str, id: Option<&str>) -> Result<String, String> {
        let right = match dir {
            "left" => false,
            "right" => true,
            other => return Err(format!("consume takes left or right, not '{other}'")),
        };
        if let Some(id) = id {
            if !self.focus(Some(id), false) {
                return Err(format!("no terminal '{id}'"));
            }
        }
        WallCore::strip_consume(self, right)
    }

    fn strip_float(&mut self, mode: Option<&str>, id: Option<&str>) -> Result<String, String> {
        WallCore::strip_float(self, mode, id)
    }

    fn strip_sort(&mut self) -> Result<usize, String> {
        Ok(WallCore::strip_sort(self))
    }

    fn go_to_unit(&mut self, n: usize) -> Result<String, String> {
        WallCore::go_to_unit(self, n)
    }

    fn desk_enter(&mut self, id: &str) -> Result<String, String> {
        WallCore::desk_enter(self, id)
    }

    fn desk_leave(&mut self) -> Result<String, String> {
        WallCore::desk_leave(self)
    }

    fn desktops_on(&self) -> bool {
        WallCore::desktops_on(self)
    }

    fn desk_entered(&self) -> Option<String> {
        self.entered().map(str::to_owned)
    }

    fn desk_focus(&mut self, dir: &str) -> Result<Option<String>, String> {
        WallCore::desk_focus_verb(self, dir)
    }

    fn desk_move(&mut self, dir: &str) -> Result<String, String> {
        WallCore::desk_move_verb(self, dir)
    }

    fn desk_consume(&mut self, dir: &str) -> Result<String, String> {
        WallCore::desk_consume_verb(self, dir)
    }

    fn desk_width(&mut self, forward: bool) -> Result<String, String> {
        WallCore::desk_width_verb(self, forward)
    }

    fn desk_height(&mut self, step: Option<bool>) -> Result<String, String> {
        WallCore::desk_height_verb(self, step)
    }

    fn desk_full(&mut self, on: Option<bool>) -> Result<String, String> {
        WallCore::desk_full_verb(self, on)
    }

    fn desk_display(&mut self, tabbed: Option<bool>) -> Result<String, String> {
        WallCore::desk_display_verb(self, tabbed)
    }

    fn desk_size(&mut self, size: Option<(f64, f64)>, id: Option<&str>) -> Result<String, String> {
        let gid = WallCore::desk_named(self, id)?;
        self.with_groups(|g, host| g.edit_desktop(host, &gid, |d| d.size = size))
            .map_err(|e| e.to_string())?;
        WallCore::desk_reframe(self, &gid);
        Ok(match size {
            Some((w, h)) => format!("{gid} is {w} x {h}"),
            None => format!("{gid} fits the viewport"),
        })
    }

    fn desk_scale(&mut self, scale: f64, id: Option<&str>) -> Result<String, String> {
        let gid = WallCore::desk_named(self, id)?;
        self.with_groups(|g, host| g.edit_desktop(host, &gid, |d| d.scale = scale))
            .map_err(|e| e.to_string())?;
        WallCore::desk_reframe(self, &gid);
        Ok(format!("{gid} drawn at {scale}"))
    }

    fn desk_send_to(&mut self, to: &str, id: Option<&str>) -> Result<String, String> {
        let pane = id
            .map(str::to_owned)
            .or_else(|| self.model.focused_id().map(str::to_owned))
            .ok_or_else(|| "no pane is focused".to_owned())?;
        WallCore::desk_move_pane_to(self, &pane, to)
    }

    fn go_to_unit_id(&mut self, id: &str) -> Result<String, String> {
        WallCore::go_to_unit_id(self, id)
    }

    fn attention(&mut self, dir: i32) -> Result<Option<String>, String> {
        Ok(WallCore::attention(self, dir))
    }

    fn pan_to(&mut self, x: f64, y: f64) -> Result<(), String> {
        WallCore::pan_to(self, x, y)
    }

    fn overview(&mut self, mode: &str) -> Result<bool, String> {
        match mode {
            "on" => self.overview_enter(),
            "off" => {
                self.overview_exit(true);
                Ok(false)
            }
            "toggle" => {
                if self.overview_saved_camera.is_some() {
                    self.overview_exit(true);
                    Ok(false)
                } else {
                    self.overview_enter()
                }
            }
            other => Err(format!(
                "wall.overview takes toggle, on or off, not '{other}'"
            )),
        }
    }

    fn cycle_column_width(&mut self, step: i32) -> Result<(String, f64, usize), String> {
        WallCore::cycle_column_width(self, step)
    }

    fn group_move(&mut self, gid: &str, dx: f64, dy: f64) -> Result<(), String> {
        let riding = self.clips_riding(gid);
        self.with_groups(|g, host| g.move_group(host, gid, dx, dy))
            .map_err(|e| e.to_string())?;
        self.place_clips(&riding, dx, dy);
        self.model.notify_changed();
        Ok(())
    }

    fn frame_group(&mut self, gid: &str) -> Result<bool, String> {
        WallCore::frame_group(self, gid)
    }

    fn split_terminal(&mut self, dir: &str, id: Option<&str>) -> Result<String, String> {
        let split_dir = parse_split_dir(dir)?;
        let Some(target) = id
            .map(str::to_owned)
            .or_else(|| self.model.focused_id().map(str::to_owned))
        else {
            return Err("no terminal to split: focus one, or name it".to_owned());
        };
        if !self.model.is_shown(&target) {
            return Err(if self.model.terminal(&target).is_some() {
                format!("terminal '{target}' is hidden")
            } else {
                format!("no terminal '{target}'")
            });
        }
        // One made in fullscreen or maximize stays there: the new terminal
        // lands (`land_split`) and the mode carries on around it.
        let zoom = self.model.camera().zoom();
        let request = self.ask_spawn(PendingSpawn {
            window_top_left: None,
            zoom_when_asked: zoom,
            split: Some((target, split_dir)),
            attach_target: None,
            open_agent_view: false,
            take_focus: true,
            rows: SpawnRows::Auto,
        });
        self.model.push_effect(WallEffect::SpawnTerminal {
            request,
            window_top_left: None,
            argv: None,
            cols: self.new_terminal_cells().0,
            rows: self.new_terminal_cells().1,
        });
        self.model.notify_changed();
        Ok("pending".to_owned())
    }

    fn focus_pane(&mut self, dir: &str) -> Result<Option<String>, String> {
        let parsed = parse_direction(dir)?;
        Ok(WallCore::focus_pane(self, parsed))
    }

    fn group_move_pane(&mut self, id: &str, dir: &str) -> Result<Option<String>, String> {
        let parsed = parse_direction(dir)?;
        let res = self
            .with_groups(|g, host| g.move_pane(host, id, parsed))
            .map_err(|e| e.to_string())?;
        self.model.notify_changed();
        Ok(res)
    }

    fn step_focus_history(&mut self, dir: i32) -> Result<Option<String>, String> {
        Ok(WallCore::step_focus_history(self, dir))
    }

    fn panel(&self, kind: PanelKind) -> PanelPlacement {
        let store = self.model.store();
        match kind {
            PanelKind::Sidebar => {
                let s = store.sidebar();
                PanelPlacement {
                    open: s.open,
                    side: s.side.as_str().to_owned(),
                    float: Some(PointPayload::from(s.float)),
                    collapsed: s.collapsed.clone(),
                    mode: Some(s.mode.as_str().to_owned()),
                    size: s.size,
                    section: None,
                }
            }
            PanelKind::Status => {
                let s = store.status_window();
                PanelPlacement {
                    open: s.open,
                    side: s.side.as_str().to_owned(),
                    float: s.float.map(PointPayload::from),
                    collapsed: Vec::new(),
                    mode: None,
                    size: s.size,
                    section: None,
                }
            }
            PanelKind::Settings => {
                let s = store.settings_panel();
                PanelPlacement {
                    open: s.open,
                    side: s.side.as_str().to_owned(),
                    float: s.float.map(PointPayload::from),
                    collapsed: s.collapsed.clone(),
                    mode: None,
                    size: s.size,
                    section: s.section.clone(),
                }
            }
            PanelKind::Help => {
                let s = store.help_panel();
                PanelPlacement {
                    open: s.open,
                    side: s.side.as_str().to_owned(),
                    float: s.float.map(PointPayload::from),
                    collapsed: Vec::new(),
                    mode: None,
                    size: s.size,
                    section: None,
                }
            }
            PanelKind::Fleet => {
                let s = store.fleet_panel();
                PanelPlacement {
                    open: s.open,
                    side: s.side.as_str().to_owned(),
                    float: s.float.map(PointPayload::from),
                    collapsed: Vec::new(),
                    mode: None,
                    size: s.size,
                    section: Some(s.tab.as_str().to_owned()),
                }
            }
        }
    }

    fn set_panel(&mut self, kind: PanelKind, patch: PanelPatch) {
        let side = patch.side.as_deref().and_then(DockSide::parse);
        match kind {
            PanelKind::Sidebar => self.model.set_sidebar(SidebarPatch {
                open: patch.open,
                side,
                float: patch.float,
                collapsed: patch.collapsed,
                mode: patch.mode.as_deref().and_then(SidebarMode::parse),
                size: patch.size,
            }),
            PanelKind::Status => self.model.set_status_window(StatusWindowPatch {
                open: patch.open,
                side,
                float: patch.float.map(Some),
                size: patch.size,
            }),
            PanelKind::Settings => self.model.set_settings_panel(SettingsPanelPatch {
                open: patch.open,
                side,
                float: patch.float.map(Some),
                collapsed: patch.collapsed,
                size: patch.size,
                section: patch.section,
            }),
            PanelKind::Help => self.model.set_help_panel(HelpPanelPatch {
                open: patch.open,
                side,
                float: patch.float.map(Some),
                size: patch.size,
            }),
            PanelKind::Fleet => {
                let tab = patch
                    .section
                    .as_deref()
                    .and_then(crate::fleet::FleetTab::parse);
                self.model
                    .set_fleet_panel(crate::store::FleetPanelPlacementPatch {
                        open: patch.open,
                        side,
                        float: patch.float.map(Some),
                        size: patch.size,
                        tab,
                    });
                let stored = self.model.store().fleet_panel();
                self.fleet_panel.open = stored.open;
                self.fleet_panel.tab = stored.tab;
            }
        }
        if self.fullscreen.active() {
            self.with_fullscreen(|fs, host| {
                fs.refit(host);
            });
        }
    }

    fn termd_state(&self) -> String {
        self.termd.state().as_str().to_owned()
    }

    fn termd_dismiss_lost(&mut self) -> bool {
        let dismissed = self.termd.dismiss_lost();
        if dismissed {
            self.model.notify_changed();
        }
        dismissed
    }

    fn view_size(&self) -> (f64, f64) {
        self.model.camera().view()
    }

    fn terminal_screen_box(&self, id: &str) -> Result<ScreenBox, String> {
        let win = self
            .window_rect(id)
            .ok_or_else(|| format!("no terminal '{id}'"))?;
        Ok(self.model.camera().to_screen_box(win))
    }

    fn group_header_screen_box(&self, gid: &str) -> Result<Option<ScreenBox>, String> {
        let zoom = self.model.camera().zoom();
        let view = self.read_groups_view();
        let rect = self
            .groups
            .header_rect(&view, gid, zoom, None)
            .map_err(|e| e.to_string())?;
        Ok(rect.map(|r| self.model.camera().to_screen_box(r)))
    }

    fn open_menu(&mut self, target: CmdMenuTarget, at: Point) -> Result<Value, String> {
        let world = self.model.camera().to_world(at);
        let menu_target = match &target {
            // Its row in the sidebar: there for a hidden terminal too.
            CmdMenuTarget::Terminal { id, part } if part == "row" => {
                if self.model.terminal(id).is_none() {
                    return Err(format!("no terminal '{id}'"));
                }
                MenuTarget::Terminal {
                    id: id.clone(),
                    part: TerminalPart::Row,
                }
            }
            CmdMenuTarget::Agent { target } => {
                let Some(found) = find_bus_agent(self.bus.as_ref(), target) else {
                    return Err(format!("no agent '{target}'"));
                };
                MenuTarget::Agent {
                    target: found.target,
                }
            }
            CmdMenuTarget::Terminal { id, part } => {
                if !self.model.is_shown(id) {
                    return Err(if self.model.terminal(id).is_some() {
                        format!("terminal '{id}' is hidden")
                    } else {
                        format!("no terminal '{id}'")
                    });
                }
                let p = match part.as_str() {
                    "title" => TerminalPart::Title,
                    "edge" => TerminalPart::Edge,
                    _ => TerminalPart::Body,
                };
                MenuTarget::Terminal {
                    id: id.clone(),
                    part: p,
                }
            }
            CmdMenuTarget::Group { id } => {
                self.groups.get(id).map_err(|e| e.to_string())?;
                MenuTarget::Group { id: id.clone() }
            }
            CmdMenuTarget::Canvas => MenuTarget::Canvas { world: Some(world) },
        };
        self.model.open_menu(menu_target, at)?;
        Ok(json!({
            "target": target,
            "at": { "x": at.x, "y": at.y },
            "world": { "x": world.x, "y": world.y },
        }))
    }

    fn close_menu(&mut self) {
        self.model.close_menu();
    }

    fn config_entries(&self) -> Vec<(String, Value)> {
        WALL_CONFIG_KEYS
            .iter()
            .filter_map(|&k| {
                self.model
                    .config()
                    .get(k)
                    .map(|v| (k.to_owned(), knob_to_json(v)))
            })
            .collect()
    }

    fn config_get(&self, key: &str) -> Result<Value, String> {
        self.model
            .config()
            .get(key)
            .map(knob_to_json)
            .ok_or_else(|| {
                let names = WALL_CONFIG_KEYS.join(", ");
                format!("unknown wall knob '{key}' (knobs: {names})")
            })
    }

    fn config_check(&self, key: &str, raw: &str) -> Result<Value, String> {
        commands::check_fallback_knob(key, raw)
    }

    fn config_set(&mut self, key: &str, value: Value) -> Result<Value, String> {
        let val = self.model.set_config(key, json_to_knob_input(value))?;
        self.apply_config_side_effects(key);
        Ok(knob_to_json(val))
    }

    fn config_reset(&mut self, key: &str) -> Result<Value, String> {
        let val = self.model.reset_config(key)?;
        self.apply_config_side_effects(key);
        Ok(knob_to_json(val))
    }

    fn config_search(&self, query: &str) -> Vec<ConfigSearchGroup> {
        commands::search_fallback_knobs(query)
    }

    fn run_mode(&self) -> crate::run_mode::RunModeState {
        self.run_mode.clone()
    }

    fn begin_mode_switch(
        &mut self,
        to: crate::run_mode::ModeSwitch,
        tree: Option<&str>,
    ) -> Result<crate::run_mode::Switching, String> {
        let s = self.run_mode.begin(to, tree)?;
        self.model.push_effect(WallEffect::SwitchMode {
            to,
            tree: s.tree.clone(),
        });
        self.model.notify(
            format!("switching to {}: {}", to.lands_in().as_str(), to.doing()),
            self.now_ms,
        );
        Ok(s)
    }

    fn report_mode_switch(&mut self, text: &str) -> Result<crate::run_mode::ModeSwitch, String> {
        let to = self.run_mode.report(text)?;
        self.model.notify(
            format!("switching to {}: {}", to.lands_in().as_str(), text.trim()),
            self.now_ms,
        );
        Ok(to)
    }

    fn fail_mode_switch(&mut self, text: &str) -> Option<crate::run_mode::ModeSwitch> {
        let to = self.run_mode.fail()?;
        self.model.notify(
            format!("the switch to {} failed: {}", to.as_str(), text.trim()),
            self.now_ms,
        );
        Some(to)
    }

    fn graph_view(&self) -> crate::graph::GraphView {
        WallCore::graph_view(self)
    }

    fn focus_publish_report(&self) -> Option<String> {
        self.focus_report.clone()
    }

    fn graph_shown(&self) -> bool {
        self.graph.shown
    }

    fn set_graph_shown(&mut self, on: bool) -> Result<(), String> {
        self.graph.shown = on;
        self.graph_gen += 1;
        self.model.notify_changed();
        Ok(())
    }

    /// `wall.graph.message`: a live message, stamped with the wall's own clock.
    /// That is safe only because every host path that runs a verb (keys, the
    /// control socket, the palette) calls `set_now_ms` before it; the fleet
    /// feed gives its clock to [`Wall::note_message`] instead.
    fn graph_message(
        &mut self,
        from: &str,
        to: &str,
        text: &str,
    ) -> Result<(String, String, u32), String> {
        let (f, t) = self.graph_ends(from, to)?;
        let n = self
            .graph
            .note_message(&f, &t, text, None, Some(self.now_ms));
        self.graph_gen += 1;
        self.model.notify_changed();
        Ok((f, t, n))
    }

    fn graph_link(
        &mut self,
        from: &str,
        to: &str,
        label: &str,
    ) -> Result<(String, String, bool), String> {
        let (f, t) = self.graph_ends(from, to)?;
        let new = self.graph.link(&f, &t, label);
        // An edge again: its pair is no longer one removed on purpose.
        self.forgotten_pairs
            .remove(&crate::clips::Pair::new(&f, &t));
        self.graph_gen += 1;
        self.model.notify_changed();
        Ok((f, t, new))
    }

    fn graph_unlink(&mut self, from: &str, to: &str) -> Result<bool, String> {
        let (f, t) = self.graph_ends(from, to)?;
        let pairs = self.graph_pairs();
        let had = self.graph.unlink(&f, &t);
        if had {
            self.graph_gen += 1;
            self.forget_removed_wires(&pairs);
            self.model.notify_changed();
        }
        Ok(had)
    }

    fn graph_clear(&mut self, messages: bool, links: bool) -> usize {
        let pairs = self.graph_pairs();
        let n = self.graph.clear(messages, links);
        if n > 0 {
            self.graph_gen += 1;
            self.forget_removed_wires(&pairs);
            self.model.notify_changed();
        }
        n
    }

    fn clips(&self) -> BTreeMap<String, crate::clips::Clip> {
        self.model.store().clips().clone()
    }

    fn clip_op(&mut self, op: crate::clips::ClipOp) -> Result<String, String> {
        let mut clips = self.model.store().clips().clone();
        let held = |clips: &BTreeMap<String, crate::clips::Clip>| -> BTreeSet<(String, crate::clips::Pair)> {
            clips
                .iter()
                .flat_map(|(id, c)| c.strands.iter().map(move |p| (id.clone(), p.clone())))
                .collect()
        };
        let before = held(&clips);
        let cx = self.clip_context();
        let said = crate::clips::apply(&mut clips, op, &cx)?;
        // A wire the op tied (an add, a tie, a tie line, a gather) is tied on
        // purpose: no longer one whose edge was removed on purpose.
        for (_, w) in held(&clips).difference(&before) {
            self.forgotten_pairs.remove(w);
        }
        self.model.store_mut().set_clips(clips);
        self.model.notify_changed();
        Ok(said)
    }

    fn arm_tie_line(&mut self) {
        self.tie_armed = true;
    }

    fn graph_pair(&self, a: &str, b: &str) -> Result<crate::clips::Pair, String> {
        let (f, t) = self.graph_ends(a, b)?;
        // An agent named without its host before the bus is read stays a bare
        // name, which would never match the `name@host` its edges come with.
        // Once the bus is read, a bare name is what the bus calls it (an
        // agent with no host); and a node the graph already has (a link drawn
        // with bare names) is taken as it is.
        let known: BTreeSet<String> = if self.bus.is_none() {
            self.graph_pairs()
                .into_iter()
                .flat_map(|p| [p.a, p.b])
                .collect()
        } else {
            BTreeSet::new()
        };
        for (said, node) in [(a, &f), (b, &t)] {
            if self.bus.is_none()
                && !node.contains('@')
                && self.model.terminal(node).is_none()
                && !known.contains(node.as_str())
            {
                return Err(format!(
                    "'{said}' is no terminal, and the agent bus is not read yet to name its host: name it as name@host"
                ));
            }
        }
        Ok(crate::clips::Pair::new(&f, &t))
    }

    fn bus_view(&self) -> BusView {
        let Some(ref snap) = self.bus else {
            return BusView {
                snapshot_host: None,
                reason: self.bus_reason.clone(),
                hosts: Vec::new(),
                stale: None,
            };
        };
        let hosts = bus_hosts(Some(snap))
            .into_iter()
            .map(|h| BusHostGroup {
                host: h.host,
                agents: h
                    .agents
                    .into_iter()
                    .map(|a| BusAgentEntry {
                        name: a.agent.name.clone(),
                        target: a.target,
                        status: a.agent.status.clone(),
                        end_reason: a.agent.end_reason.clone(),
                        detail: a.agent.detail.clone(),
                        attached: a.agent.attached,
                    })
                    .collect(),
            })
            .collect();
        BusView {
            snapshot_host: snap.host.clone(),
            reason: self.bus_reason.clone(),
            hosts,
            stale: self.bus_stale.clone(),
        }
    }

    fn fleet_open(
        &mut self,
        tab: crate::fleet::FleetTab,
        selected: Option<&str>,
    ) -> crate::fleet::FleetPanelState {
        self.fleet_panel = crate::fleet::FleetPanelState {
            open: true,
            tab,
            selected: selected.map(str::to_string),
        };
        self.model
            .set_fleet_panel(crate::store::FleetPanelPlacementPatch {
                open: Some(true),
                tab: Some(tab),
                ..crate::store::FleetPanelPlacementPatch::default()
            });
        self.fleet_panel.clone()
    }

    fn fleet_close(&mut self) -> crate::fleet::FleetPanelState {
        self.fleet_panel.open = false;
        self.model
            .set_fleet_panel(crate::store::FleetPanelPlacementPatch {
                open: Some(false),
                ..crate::store::FleetPanelPlacementPatch::default()
            });
        self.fleet_panel.clone()
    }

    fn fleet_work(&self) -> crate::fleet::FleetWork {
        self.bus
            .as_ref()
            .map(|s| s.work.clone())
            .unwrap_or_default()
    }

    fn agent_form_open(
        &mut self,
        place: crate::new_agent::AgentPlace,
        dir: Option<String>,
    ) -> Result<Value, String> {
        self.person_only("the new-agent form")?;
        let Some(roster) = self.fleet_data.roster.clone() else {
            return Err("this bus starts no agents for the wall yet (it serves no roster)".into());
        };
        if self.model.menu().is_none() {
            return Err("the form opens in the menu: open one first (wall.menu)".into());
        }
        let seed = self.agent_form_seed(&place, dir);
        // A start the bus refused comes back, with why, wherever the next form opens.
        let form = match self.refused_agent_form.take() {
            Some(mut refused) => {
                refused.place = place;
                refused.refresh(&roster);
                refused
            }
            None => crate::new_agent::AgentForm::new(place, &seed, &roster),
        };
        let data = json!({
            "host": form.host,
            "harness": form.harness,
            "name": form.effective_name(),
            "dir": form.dir,
        });
        self.model.set_menu_agent_form(Some(form));
        Ok(data)
    }

    fn agent_form_set(
        &mut self,
        field: crate::new_agent::FormField,
        value: &str,
    ) -> Result<Value, String> {
        self.person_only("the new-agent form")?;
        let roster = self.fleet_data.roster.clone().unwrap_or_default();
        let place = self
            .model
            .menu()
            .and_then(|m| m.agent_form.as_ref())
            .map(|f| f.place.clone())
            .ok_or("no new-agent form is open")?;
        let mut seed = self.agent_form_seed(&place, None);
        let form = self
            .model
            .menu_agent_form_mut()
            .ok_or("no new-agent form is open")?;
        // The terminal it was opened beside keeps its folder (a shell's came with the open).
        seed.terminal_host.clone_from(&form.terminal_host);
        seed.terminal_dir.clone_from(&form.terminal_dir);
        let result = form.set(field, value, &seed, &roster);
        if let Err(e) = &result {
            form.error = Some(e.clone());
        }
        self.model.notify_changed();
        result.map(|()| json!({ "field": field.word(), "value": value }))
    }

    fn agent_form_start(&mut self) -> Result<Value, String> {
        let own_host = self.own_host();
        let form = self
            .model
            .menu()
            .and_then(|m| m.agent_form.clone())
            .ok_or("no new-agent form is open")?;
        let started = form
            .request(&own_host)
            .and_then(|request| self.agent_new(request));
        match &started {
            Ok(data) => {
                if !form.dir.is_empty() {
                    self.agent_last_dirs
                        .insert(form.host.clone(), form.dir.clone());
                }
                // Kept with the start, so a refusal can give it back.
                let id = data["id"].as_str().unwrap_or_default();
                if let Some(e) = self.expected_agents.iter_mut().find(|e| e.id == id) {
                    e.form = Some(form.clone());
                }
                self.model.close_menu();
            }
            Err(e) => {
                if let Some(f) = self.model.menu_agent_form_mut() {
                    f.error = Some(e.clone());
                }
                self.model.notify_changed();
            }
        }
        started
    }

    fn agent_new(&mut self, request: crate::new_agent::NewAgentRequest) -> Result<Value, String> {
        // rmuxai starts an agent for a person only. The wall's own menus and palette are the
        // person at it; a line from its control socket may be any process on the host (an
        // agent), whose start the wall won't vouch for: that one runs `agent spawn` itself.
        self.person_only("wall.agent.new")?;
        request.check()?;
        let own_host = self.own_host();
        let host = if request.host.is_empty() {
            own_host.clone()
        } else {
            request.host.clone()
        };
        let id = crate::new_agent::agent_terminal_id(&request.name, &host, &own_host)
            .ok_or_else(|| format!("'{}' can't name an agent on {host}", request.name))?;
        if self.model.terminal(&id).is_some() {
            return Err(format!("{} is already on the wall", request.name));
        }
        // One start a name: a second would take the first one's landing, and a refusal of
        // either would cancel it.
        if self.expected_agents.iter().any(|e| e.id == id) {
            return Err(format!("{} is already starting", request.name));
        }
        // In fullscreen the camera is fullscreen's; where things land is the canvas's.
        let zoom = self
            .fullscreen
            .state()
            .map_or_else(|| self.model.camera().zoom(), |s| s.camera.zoom);
        let (window_top_left, rows) = match &request.place {
            crate::new_agent::AgentPlace::At(p) => (Some(*p), SpawnRows::Float),
            crate::new_agent::AgentPlace::Beside(of) => {
                let r = self
                    .canvas_window_rect(of, zoom)
                    .ok_or_else(|| format!("no terminal '{of}' to start beside"))?;
                (
                    Some(Point::new(r.max_x + crate::layout::FLOW_GAP, r.max_y)),
                    SpawnRows::RightOf(of.clone()),
                )
            }
            crate::new_agent::AgentPlace::Anywhere => (None, SpawnRows::Auto),
        };
        self.expected_agents.push(ExpectedAgent {
            id: id.clone(),
            pending: PendingSpawn {
                window_top_left,
                zoom_when_asked: zoom,
                split: None,
                attach_target: None,
                open_agent_view: false,
                take_focus: true,
                rows,
            },
            focused_when_asked: self.model.focused_id().map(str::to_owned),
            form: None,
        });
        self.model.push_effect(WallEffect::SpawnAgent {
            request: request.clone(),
        });
        self.model.notify_changed();
        Ok(json!({ "name": request.name, "host": host, "id": id }))
    }

    fn terminals_attached_to(&self, target: &str) -> Vec<String> {
        self.model.store().attached_to(target)
    }

    fn shell_cmd(&mut self, cmd: crate::views::ShellCmd) -> Result<Value, String> {
        self.model.update_shell(|s| s.apply(cmd));
        let shell = self.model.store().shell();
        Ok(json!({
            "view": shell.view.map(crate::views::ShellView::as_str),
            "detail": shell.detail,
            "width": shell.width,
        }))
    }

    fn set_kit_gallery(&mut self, page: Option<String>) -> Result<Value, String> {
        self.kit_gallery.clone_from(&page);
        self.model.notify_changed();
        Ok(json!({ "page": page }))
    }

    fn attach_agent(&mut self, target: &str) -> Result<AttachOutcome, String> {
        // Terminal-first: `wall.attach <host>/<ns>/<terminal>` attaches any remote shell directly.
        if crate::conn::is_remote_terminal_id(target) {
            return self.attach_remote_terminal(target, None, None, false);
        }
        if !is_bus_target(target) {
            return Err(format!(
                "'{target}' isn't an agent name (name, name@host, or <host>/<ns>/<terminal>)"
            ));
        }
        let local_name = local_bus_name(target, self.bus.as_ref()).map(str::to_owned);
        let found = find_bus_agent(self.bus.as_ref(), target);
        let remote_id = if local_name.is_none() {
            if let Some(ref a) = found {
                let host = a.agent.host.as_deref().unwrap_or("");
                let ns = a
                    .agent
                    .namespace
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("agents");
                if !a.agent.session.is_empty() {
                    crate::conn::remote_terminal_id(host, ns, &a.agent.session)
                } else {
                    crate::conn::remote_agent_terminal_id(host, &a.agent.name)
                }
            } else {
                target
                    .split_once('@')
                    .and_then(|(name, host)| crate::conn::remote_agent_terminal_id(host, name))
            }
        } else {
            None
        };
        let mut aliases = vec![target.to_owned()];
        if let Some(ref ln) = local_name {
            aliases.push(ln.clone());
            if let Some(host) = self.bus.as_ref().and_then(|s| s.host.as_deref()) {
                aliases.push(format!("{ln}@{host}"));
            }
        }
        let open = aliases
            .iter()
            .flat_map(|a| self.model.store().attached_to(a))
            .find(|id| self.model.terminal(id).is_some())
            .or_else(|| {
                local_name
                    .as_deref()
                    .map(agent_screen_id)
                    .filter(|gx| self.model.terminal(gx).is_some())
            })
            .or_else(|| {
                remote_id
                    .as_ref()
                    .filter(|rid| self.model.terminal(rid).is_some())
                    .cloned()
            });
        if let Some(id) = open {
            self.show_terminal(&id);
            self.focus(Some(&id), true);
            return Ok(AttachOutcome { id, existing: true });
        }
        if let Some(ref a) = found {
            if !bus_attachable(&a.agent) {
                let status = a.agent.status.as_deref().unwrap_or("unknown");
                let why = if status == "ended" {
                    match a.agent.end_reason.as_deref() {
                        Some(r) if !r.is_empty() => format!("ended ({r})"),
                        _ => "ended".to_owned(),
                    }
                } else {
                    status.to_owned()
                };
                return Err(format!("{target} has no live session to attach to ({why})"));
            }
        } else if let Some(gone) = find_departed_bus_agent(self.bus.as_ref(), target) {
            // The fleet holds the record of its end: a terminal for it could only say
            // `agent "x" not found` (2026-11-27, a click on a stale row did exactly that).
            let how = match gone.end_reason.as_deref() {
                Some(r) if !r.is_empty() => format!("ended ({r})"),
                _ => "ended".to_owned(),
            };
            return Err(format!(
                "{target} is not an agent any more: it {how} and was cleaned up"
            ));
        }
        let argv = attach_argv(target, self.agent_program.as_deref())?;
        let canonical_target = found.map(|a| a.target).unwrap_or_else(|| target.to_owned());
        if let Some(ref rid) = remote_id {
            return self.attach_remote_terminal(rid, Some(canonical_target), Some(argv), false);
        }
        let zoom = self.model.camera().zoom();
        let request = self.ask_spawn(PendingSpawn {
            window_top_left: None,
            zoom_when_asked: zoom,
            split: None,
            attach_target: Some(canonical_target),
            open_agent_view: false,
            take_focus: true,
            rows: SpawnRows::Auto,
        });
        if self.agents_extra_connected {
            if let Some(ref ln) = local_name {
                let gx_id = agent_screen_id(ln);
                self.model.push_effect(WallEffect::ReattachTerminal {
                    request,
                    id: gx_id.clone(),
                    fallback_argv: argv,
                    cols: self.new_terminal_cells().0,
                    rows: self.new_terminal_cells().1,
                });
                self.termd.dismiss_lost();
                self.model.notify_changed();
                return Ok(AttachOutcome {
                    id: gx_id,
                    existing: false,
                });
            }
        }
        self.model.push_effect(WallEffect::SpawnTerminal {
            request,
            window_top_left: None,
            argv: Some(argv),
            cols: self.new_terminal_cells().0,
            rows: self.new_terminal_cells().1,
        });
        self.termd.dismiss_lost();
        self.model.notify_changed();
        Ok(AttachOutcome {
            id: local_name
                .as_deref()
                .map(agent_screen_id)
                .unwrap_or_else(|| "pending".to_owned()),
            existing: false,
        })
    }

    fn attach_agent_with_view(&mut self, target: &str) -> Result<AttachOutcome, String> {
        let asked_before = self.pending_spawns.len();
        let outcome = self.attach_agent(target)?;
        if outcome.existing {
            self.agent_set_open(&outcome.id, "open")?;
        } else if let Some((_, pending)) = self
            .pending_named_spawns
            .iter_mut()
            .find(|(k, _)| k == &outcome.id)
        {
            pending.open_agent_view = true;
        } else if self.pending_spawns.len() > asked_before {
            // The terminal is on its way: its view opens when it lands.
            if let Some((_, pending)) = self.pending_spawns.back_mut() {
                pending.open_agent_view = true;
            }
        }
        Ok(outcome)
    }

    fn agent_set_open(&mut self, id: &str, how: &str) -> Result<AgentOpenResult, String> {
        if self.model.terminal(id).is_none() {
            return Err(format!("no terminal '{id}'"));
        }
        let prev = self.model.store().agent_view(id).cloned();
        let default_side = self.model.config().agent_view_side;
        let cur_open = prev.as_ref().is_some_and(|p| p.open);
        let cur_side = prev.as_ref().map_or(default_side, |p| p.side);
        let (open, side) = match how {
            "toggle" => (!cur_open, cur_side),
            "open" | "on" => (true, cur_side),
            "close" | "off" => (false, cur_side),
            other => match AgentSide::parse(other) {
                Some(s) => (true, s),
                None => {
                    return Err(format!(
                        "agent view takes toggle|open|close|right|left|top|bottom, not '{other}'"
                    ));
                }
            },
        };
        let next = AgentViewState {
            open,
            side,
            session: prev
                .as_ref()
                .map_or_else(|| "auto".to_owned(), |p| p.session.clone()),
            filters: prev.and_then(|p| p.filters),
        };
        let session = (next.session != "auto").then(|| next.session.clone());
        self.model.store_mut().set_agent_view(id, Some(next));
        let owned = id.to_owned();
        self.agent_footprint_changed(&owned);
        self.model.notify_changed();
        Ok(AgentOpenResult {
            open,
            side: side.as_str().to_owned(),
            session,
            missing: None,
        })
    }

    fn agent_set_side(&mut self, id: &str, side: &str) -> Result<AgentSideResult, String> {
        let parsed = AgentSide::parse(side)
            .ok_or_else(|| format!("side takes right, left, top or bottom, not '{side}'"))?;
        let res = self.agent_set_open(id, parsed.as_str())?;
        Ok(AgentSideResult { side: res.side })
    }

    fn agent_set_filter(
        &mut self,
        id: &str,
        mode: &str,
        categories: &[String],
    ) -> Result<Value, String> {
        let parsed = agent_view::FilterMode::parse(mode)?;
        let prev = self.model.store().agent_view(id).cloned();
        let next_filters = agent_view::apply_filter_change(
            prev.as_ref().and_then(|p| p.filters.as_ref()),
            parsed,
            categories,
        )?;
        let mut state = prev.unwrap_or(AgentViewState {
            open: true,
            side: self.model.config().agent_view_side,
            session: "auto".to_owned(),
            filters: None,
        });
        state.filters = Some(next_filters.clone());
        self.model.store_mut().set_agent_view(id, Some(state));
        self.model.notify_changed();
        Ok(json!({ "id": id, "filters": next_filters }))
    }

    fn agent_set_bulk_expanded(
        &mut self,
        _id: &str,
        _expanded: bool,
        _categories: &[String],
    ) -> Result<AgentBulkExpandResult, String> {
        Ok(AgentBulkExpandResult { changed: 0 })
    }

    fn agent_toggle_event(
        &mut self,
        _id: &str,
        event_id: &str,
        how: &str,
    ) -> Result<AgentToggleEventResult, String> {
        Ok(AgentToggleEventResult {
            event_id: event_id.to_owned(),
            expanded: how != "off",
        })
    }

    fn agent_show_full_body(&mut self, _id: &str, _event_id: &str) -> Result<(), String> {
        Ok(())
    }

    fn agent_jump(&mut self, id: &str, target: &str) -> Result<AgentJumpResult, String> {
        if self.model.terminal(id).is_some_and(|t| t.modes.alt_screen) {
            let msg = format!(
                "{} is on the alternate screen — primary scrollback jump is unavailable while a full-screen TUI is active",
                self.model.name_of(id)
            );
            self.model.notify(msg.clone(), self.now_ms);
            return Err(msg);
        }
        if target == "live" {
            self.model
                .push_effect(WallEffect::ScrollTerminalLive { id: id.to_owned() });
            self.model.notify_changed();
            return Ok(AgentJumpResult {
                live: true,
                event_id: String::new(),
                offset: 0,
            });
        }
        Err("agent transcript streams are not joined in wall-core yet".to_owned())
    }

    fn agent_load_earlier(&mut self, _id: &str) -> Result<AgentEarlierResult, String> {
        Ok(AgentEarlierResult { loaded: 0 })
    }

    fn palette_open(&self) -> bool {
        self.palette_open
    }

    fn set_palette_open(&mut self, open: bool) {
        if self.palette_open != open {
            self.palette_open = open;
            self.model.notify_changed();
        }
    }

    fn palette_size(&self) -> PanelSize {
        self.model.store().palette_size()
    }

    fn set_palette_size(&mut self, size: PanelSize) {
        self.model.set_palette_size(size);
    }

    fn agent_set_stick_bottom(&mut self, id: &str, mode: &str) -> Result<bool, String> {
        if self.model.terminal(id).is_none() {
            return Err(format!("no terminal '{id}'"));
        }
        let cur = self.agent_stick_bottom.get(id).copied().unwrap_or(true);
        let next = match mode {
            "off" => false,
            "toggle" => !cur,
            "on" | "tail" => true,
            other => {
                return Err(format!(
                    "agent follow takes tail|on|off|toggle, not '{other}'"
                ));
            }
        };
        self.agent_stick_bottom.insert(id.to_owned(), next);
        self.model.notify_changed();
        Ok(next)
    }

    fn relay_endpoint(&self) -> Option<(String, u16)> {
        None
    }

    fn set_relay_token(&mut self, _token: &str) -> Result<(), String> {
        Err("native wall talks to g3d-termd directly (no browser relay)".to_owned())
    }
}

/// Pick the next (`step >= 0`) or previous (`step < 0`) fraction from sorted `presets`,
/// treating widths within `eps` of a preset as sitting on that preset so integer-column
/// quantization never stalls cycling.
fn pick_width_preset(presets: &[f64], cur_frac: f64, eps: f64, step: i32) -> f64 {
    debug_assert!(!presets.is_empty());
    let closest = presets
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| (*a - cur_frac).abs().total_cmp(&(*b - cur_frac).abs()));
    if let Some((idx, &val)) = closest {
        if (val - cur_frac).abs() <= eps {
            let next = if step >= 0 {
                (idx + 1) % presets.len()
            } else {
                (idx + presets.len() - 1) % presets.len()
            };
            return presets[next];
        }
    }
    if step >= 0 {
        presets
            .iter()
            .copied()
            .find(|&p| p > cur_frac + eps)
            .unwrap_or(presets[0])
    } else {
        presets
            .iter()
            .rev()
            .copied()
            .find(|&p| p < cur_frac - eps)
            .unwrap_or(presets[presets.len() - 1])
    }
}

/// Character columns needed so a terminal body (`(cols * stride.x + 2 * padding.x) * scale`)
/// matches `world_w`, clamped to `[MIN_PANE_COLS, MAX_CELLS]`.
fn cols_for_world_width(world_w: f64, scale: f64, geom: CellGeometry) -> u32 {
    let s = scale.max(1e-6);
    let stride_x = geom.stride.x.max(1e-6);
    let raw = ((world_w / s - 2.0 * geom.padding.x) / stride_x).round();
    if !raw.is_finite() {
        return crate::model::MIN_PANE_COLS;
    }
    (raw as i64).clamp(
        i64::from(crate::model::MIN_PANE_COLS),
        i64::from(crate::menu::MAX_CELLS),
    ) as u32
}

// ── Core `terminal.*` verbs on the shared router ─────────────────────────────

fn register_terminal_commands(router: &mut CommandRouter<WallCore>) {
    router.register(
        "terminal.resize",
        RegisterMeta {
            description: "Request a terminal resize in character cells",
            usage: "<id> <cols> <rows> [--force]",
            returns: "",
        },
        |args, core, _meta| {
            let mut force = false;
            let mut pos = Vec::new();
            for arg in args {
                if arg == "--force" {
                    force = true;
                } else {
                    pos.push(arg.as_str());
                }
            }
            let Some(id) = pos.first().copied().filter(|s| !s.is_empty()) else {
                return Ok(CommandReply::err("name a terminal"));
            };
            if core.model.terminal(id).is_none() {
                return Ok(CommandReply::err(format!("no terminal '{id}'")));
            }
            let cols: u32 = match pos.get(1).and_then(|s| s.parse().ok()) {
                Some(c) if c >= 1 => c,
                _ => return Ok(CommandReply::err("cols must be a positive integer")),
            };
            let rows: u32 = match pos.get(2).and_then(|s| s.parse().ok()) {
                Some(r) if r >= 1 => r,
                _ => return Ok(CommandReply::err("rows must be a positive integer")),
            };
            if !core.model.is_terminal_live(id) {
                return Ok(CommandReply::ok(
                    format!("ignored resize for non-live terminal {id}"),
                    Some(json!({ "id": id, "ignored": true })),
                ));
            }
            match core
                .model
                .push_user_resize_with_force(id, cols, rows, force)
            {
                UserResizeOutcome::ConfirmRequired(confirm) => Ok(CommandReply::ok(
                    confirm.prompt.clone(),
                    Some(json!({
                        "id": id,
                        "cols": cols,
                        "rows": rows,
                        "confirm_required": true,
                        "prompt": confirm.prompt,
                        "owner": confirm.owner,
                    })),
                )),
                UserResizeOutcome::Ignored => Ok(CommandReply::ok(
                    format!("ignored resize for {id}"),
                    Some(json!({ "id": id, "ignored": true })),
                )),
                UserResizeOutcome::Sent | UserResizeOutcome::Deferred => {
                    core.model.notify_changed();
                    Ok(CommandReply::ok(
                        format!("resized {id} to {cols}x{rows}"),
                        Some(json!({ "id": id, "cols": cols, "rows": rows })),
                    ))
                }
            }
        },
    );

    router.register(
        "terminal.take",
        RegisterMeta {
            description: "Take durable PTY ownership of a terminal at its durable box size",
            usage: "[id] [--force] [--if-vacant]",
            returns: "",
        },
        |args, core, _meta| {
            let mut force = false;
            let mut explicit_if_vacant = false;
            let mut target: Option<String> = None;
            for arg in args {
                match arg.as_str() {
                    "--force" => force = true,
                    "--if-vacant" => explicit_if_vacant = true,
                    s if !s.is_empty() && target.is_none() => target = Some(arg.clone()),
                    _ => {}
                }
            }
            let target = target.or_else(|| core.model.focused_id().map(str::to_owned));
            let Some(id) = target else {
                return Ok(CommandReply::err("name a terminal"));
            };
            Ok(core.take_terminal(&id, force, explicit_if_vacant))
        },
    );

    router.register(
        "terminal.release",
        RegisterMeta {
            description: "Release PTY ownership of a terminal in-place without closing it",
            usage: "[id]",
            returns: "",
        },
        |args, core, _meta| {
            let target = args
                .first()
                .filter(|s| !s.is_empty())
                .cloned()
                .or_else(|| core.model.focused_id().map(str::to_owned));
            let Some(id) = target else {
                return Ok(CommandReply::err("name a terminal"));
            };
            Ok(core.release_ownership(&id))
        },
    );

    router.register(
        "terminal.scroll",
        RegisterMeta {
            description: "Scroll a terminal's scrollback view (+ = up into history, - = down toward live, or `live`)",
            usage: "<id> <lines | live> [cell_x cell_y]",
            returns: "",
        },
        |args, core, _meta| {
            let Some(id) = args.first().filter(|s| !s.is_empty()) else {
                return Ok(CommandReply::err("name a terminal"));
            };
            if core.model.terminal(id).is_none() {
                return Ok(CommandReply::err(format!("no terminal '{id}'")));
            }
            if !core.model.is_terminal_live(id) {
                return Ok(CommandReply::ok(
                    format!("ignored scroll for non-live terminal {id}"),
                    Some(json!({ "id": id, "ignored": true })),
                ));
            }
            if args.get(1).map(String::as_str) == Some("live") {
                core.model
                    .push_effect(WallEffect::ScrollTerminalLive { id: id.clone() });
                core.model.notify_view_changed();
                return Ok(CommandReply::ok(
                    format!("terminal '{id}' scroll live"),
                    Some(json!({ "id": id, "live": true, "offset": 0 })),
                ));
            }
            let lines: i32 = match args.get(1).and_then(|s| s.parse().ok()) {
                Some(n) => n,
                None => return Ok(CommandReply::err("lines must be an integer or 'live'")),
            };
            if lines != 0
                && core
                    .model
                    .terminal(id)
                    .is_some_and(|e| e.role == Role::Watch && e.modes.alt_screen)
            {
                return Ok(CommandReply::ok(
                    format!("ignored alt-screen scroll for read-only terminal {id}"),
                    Some(json!({ "id": id, "ignored": true })),
                ));
            }
            let cx: f64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(0.0);
            let cy: f64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(0.0);
            core.model.push_effect(WallEffect::ScrollTerminal {
                id: id.clone(),
                lines,
                cell: Point::new(cx, cy),
            });
            core.model.notify_view_changed();
            Ok(CommandReply::ok(
                format!("scrolled {id} by {lines}"),
                Some(json!({ "id": id, "lines": lines, "cell": { "x": cx, "y": cy } })),
            ))
        },
    );

    router.register(
        "terminal.move",
        RegisterMeta {
            description: "Place a terminal at world coordinates (x, y) and remember the spot",
            usage: "<id> <x> <y> [z]",
            returns: "",
        },
        |args, core, _meta| {
            let Some(id) = args.first().filter(|s| !s.is_empty()) else {
                return Ok(CommandReply::err("name a terminal"));
            };
            if core.model.terminal(id).is_none() {
                return Ok(CommandReply::err(format!("no terminal '{id}'")));
            }
            let x: f64 = match args.get(1).and_then(|s| s.parse::<f64>().ok()) {
                Some(v) if v.is_finite() => v,
                _ => return Ok(CommandReply::err("x must be a number")),
            };
            let y: f64 = match args.get(2).and_then(|s| s.parse::<f64>().ok()) {
                Some(v) if v.is_finite() => v,
                _ => return Ok(CommandReply::err("y must be a number")),
            };
            core.model.set_terminal_position(id, Point::new(x, y));
            core.model.remember_position(id);
            let owned = id.clone();
            let _ = core.with_groups(|g, host| g.relayout_of(host, &owned));
            core.model.notify_changed();
            Ok(CommandReply::ok(
                format!("moved {id} to ({x}, {y})"),
                Some(json!({ "id": id, "x": x, "y": y })),
            ))
        },
    );

    router.register(
        "terminal.focus",
        RegisterMeta {
            description: "Focus a terminal so keyboard input reaches it",
            usage: "<id>",
            returns: "",
        },
        |args, core, _meta| {
            let Some(id) = args.first().filter(|s| !s.is_empty()) else {
                return Ok(CommandReply::err("name a terminal"));
            };
            if !core.focus(Some(id), false) {
                return Ok(CommandReply::err(format!("no terminal '{id}'")));
            }
            Ok(CommandReply::ok(
                format!("focused {id}"),
                Some(json!({ "id": id })),
            ))
        },
    );

    router.register(
        "terminal.spawn",
        RegisterMeta {
            description: "Request a new terminal session (optional `-- argv...`)",
            usage: "[-- argv…]",
            returns: "",
        },
        |args, core, _meta| {
            let argv = args
                .iter()
                .position(|a| a == "--")
                .map(|idx| args[idx + 1..].to_vec())
                .filter(|v| !v.is_empty());
            let zoom = core.model.camera().zoom();
            let request = core.ask_spawn(PendingSpawn {
                window_top_left: None,
                zoom_when_asked: zoom,
                split: None,
                attach_target: None,
                open_agent_view: false,
                take_focus: true,
                rows: SpawnRows::Auto,
            });
            core.model.push_effect(WallEffect::SpawnTerminal {
                request,
                window_top_left: None,
                argv: argv.clone(),
                cols: core.new_terminal_cells().0,
                rows: core.new_terminal_cells().1,
            });
            core.model.notify_changed();
            Ok(CommandReply::ok(
                "spawn requested",
                Some(json!({ "pending": true, "argv": argv })),
            ))
        },
    );

    router.register(
        "terminal.kill",
        RegisterMeta {
            description: "Kill a terminal session on the daemon",
            usage: "<id>",
            returns: "",
        },
        |args, core, _meta| {
            let Some(id) = args.first().filter(|s| !s.is_empty()) else {
                return Ok(CommandReply::err("name a terminal"));
            };
            Ok(core.close_terminal(id))
        },
    );

    router.register(
        "terminal.refresh",
        RegisterMeta {
            description: "Ask the daemon to repaint a terminal",
            usage: "<id>",
            returns: "",
        },
        |args, core, _meta| {
            let Some(id) = args.first().filter(|s| !s.is_empty()) else {
                return Ok(CommandReply::err("name a terminal"));
            };
            if core.model.terminal(id).is_none() {
                return Ok(CommandReply::err(format!("no terminal '{id}'")));
            }
            if !core.model.is_terminal_live(id) {
                return Ok(CommandReply::ok(
                    format!("ignored refresh for non-live terminal {id}"),
                    Some(json!({ "id": id, "ignored": true })),
                ));
            }
            core.model
                .push_effect(WallEffect::RefreshTerminal { id: id.clone() });
            Ok(CommandReply::ok(
                format!("refreshed {id}"),
                Some(json!({ "id": id })),
            ))
        },
    );

    router.register(
        "terminal.dismiss",
        RegisterMeta {
            description: "Dismiss an ended or lost terminal card without sending kill",
            usage: "[id]",
            returns: "",
        },
        |args, core, _meta| {
            let target = args
                .first()
                .filter(|s| !s.is_empty())
                .cloned()
                .or_else(|| core.model.focused_id().map(str::to_owned));
            let Some(id) = target else {
                return Ok(CommandReply::err("name a terminal"));
            };
            Ok(core.dismiss_terminal(&id))
        },
    );

    router.register(
        "terminal.attach",
        RegisterMeta {
            description: "Attach a remote terminal (<host>/<ns>/<terminal> or <name>@<host>) over the bus mux bridge",
            usage: "<host>/<ns>/<terminal>|<name>@<host>",
            returns: "",
        },
        |args, core, _meta| {
            let Some(remote_id) = args.first().filter(|s| !s.is_empty()) else {
                return Ok(CommandReply::err(
                    "usage: terminal.attach <host>/<ns>/<terminal>|<name>@<host>",
                ));
            };
            match core.attach_remote_terminal(remote_id, None, None, false) {
                Ok(out) => {
                    let text = if out.existing {
                        format!("focused {}", out.id)
                    } else {
                        format!("attaching {}", out.id)
                    };
                    Ok(CommandReply::ok(
                        text,
                        Some(json!({ "id": out.id, "existing": out.existing })),
                    ))
                }
                Err(msg) => Ok(CommandReply::err(msg)),
            }
        },
    );

    router.register(
        "terminal.retry",
        RegisterMeta {
            description: "Trigger an immediate reconnect/probe retry on a non-live terminal",
            usage: "[id]",
            returns: "",
        },
        |args, core, _meta| {
            let target = args
                .first()
                .filter(|s| !s.is_empty())
                .cloned()
                .or_else(|| core.model.focused_id().map(str::to_owned));
            let Some(id) = target else {
                return Ok(CommandReply::err("name a terminal"));
            };
            Ok(core.retry_terminal(&id))
        },
    );
}

// ── PointerBridge: connects WallPointer to CommandRouter<WallCore> ───────────

struct PointerBridge<'a, 's> {
    router: &'a mut CommandRouter<WallCore>,
    screens: Option<&'s dyn ScreenLookup>,
}

impl PointerHost for PointerBridge<'_, '_> {
    fn config(&self) -> PointerConfig {
        self.router.context.pointer_config()
    }

    fn camera_pos(&self) -> Point {
        let p = self.router.context.model.camera().pose();
        Point::new(p.x, p.y)
    }

    fn camera_zoom(&self) -> f64 {
        self.router.context.model.camera().zoom()
    }

    fn viewport_height(&self) -> f64 {
        self.router.context.model.camera().view().1
    }

    fn to_world(&self, screen_x: f64, screen_y: f64) -> Point {
        self.router
            .context
            .model
            .camera()
            .to_world(Point::new(screen_x, screen_y))
    }

    fn focused_id(&self) -> Option<&str> {
        self.router.context.model.focused_id()
    }

    fn fullscreen(&self) -> Option<PointerFullscreenState> {
        let core = &self.router.context;
        if !core.fullscreen.active() {
            return None;
        }
        match core.fullscreen.mode()? {
            FullscreenMode::Single => Some(PointerFullscreenState::Single {
                id: core.fullscreen.id()?.to_owned(),
            }),
            FullscreenMode::Group => {
                let elevated_ids = core.fullscreen.elevated_ids(&core.read_fs_view());
                Some(PointerFullscreenState::Group { elevated_ids })
            }
        }
    }

    fn hit(&self, world: Point) -> Option<CanvasHit> {
        self.router.context.hit(world)
    }

    fn has_terminal(&self, id: &str) -> bool {
        self.router.context.model.terminal(id).is_some()
    }

    fn is_shown(&self, id: &str) -> bool {
        self.router.context.model.is_shown(id)
    }

    fn is_terminal_live(&self, id: &str) -> bool {
        self.router
            .context
            .model
            .terminal(id)
            .is_some_and(|t| t.conn_state.is_live() && t.role != Role::Watch)
    }

    fn terminal_position(&self, id: &str) -> Option<Point> {
        self.router.context.model.terminal(id).map(|t| t.position)
    }

    fn terminal_size(&self, id: &str) -> Option<GridSize> {
        self.router
            .context
            .model
            .terminal(id)
            .map(|t| GridSize::new(t.box_cols, t.box_rows))
    }

    fn terminal_stride(&self, id: &str) -> Option<Point> {
        let entry = self.router.context.model.terminal(id)?;
        let geom = self.router.context.model.geometry();
        Some(Point::new(
            geom.stride.x * entry.scale,
            geom.stride.y * entry.scale,
        ))
    }

    fn terminal_rect(&self, id: &str) -> Option<Rect> {
        self.router.context.model.terminal_rect(id)
    }

    fn window_rect(&self, id: &str) -> Option<Rect> {
        self.router.context.window_rect(id)
    }

    fn canvas_order(&self) -> Vec<String> {
        self.router.context.canvas_order()
    }

    fn cell_at(&self, id: &str, screen_x: f64, screen_y: f64) -> Option<CellPoint> {
        self.router.context.cell_at(id, screen_x, screen_y)
    }

    fn mouse_tracking(&self, id: &str) -> MouseTracking {
        if !self.router.context.model.accepts_terminal_input(id) {
            return MouseTracking::None;
        }
        self.router.context.model.mouse_tracking(id)
    }

    fn has_selection(&self, id: &str) -> bool {
        self.router
            .context
            .selections
            .get(id)
            .is_some_and(|s| !s.is_empty())
    }

    fn has_selection_clipboard(&self) -> bool {
        !self.router.context.model.selection_clipboard().is_empty()
    }

    fn has_group(&self, group_id: &str) -> bool {
        self.router.context.groups.group(group_id).is_some()
    }

    fn group_of(&self, id: &str) -> Option<String> {
        self.router.context.groups.group_of(id)
    }

    fn is_tiled_member(&self, id: &str) -> bool {
        self.router.context.groups.tiles(id)
    }

    fn resizes_with_group(&self, id: &str) -> bool {
        self.router.context.groups.tiles(id)
    }

    fn shown_group_members(&self, group_id: &str) -> Vec<String> {
        let core = &self.router.context;
        let view = core.read_groups_view();
        core.groups
            .shown_members(&view, group_id)
            .unwrap_or_default()
    }

    fn split_edge(&self, id: &str, edges: Edges) -> Option<SplitEdge> {
        let core = &self.router.context;
        let view = core.read_groups_view();
        let target = core.groups.split_edge(&view, id, edges).ok()?;
        target.outer.map(|outer_edges| SplitEdge::Outer {
            group: target.gid,
            edges: outer_edges,
        })
    }

    fn split_rect(&self, group_id: &str) -> Option<Rect> {
        let core = &self.router.context;
        let view = core.read_groups_view();
        core.groups.split_rect(&view, group_id).ok()
    }

    fn cancel_camera_ease(&mut self) {
        let pose = self.router.context.model.camera().pose();
        if self.router.context.model.camera().target().is_some() {
            self.router.context.model.camera_mut().set_pose(pose);
        }
    }

    fn camera_move_to(&mut self, x: f64, y: f64) {
        self.router.context.model.camera_mut().move_to(x, y);
        self.router.context.model.notify_view_changed();
    }

    fn camera_pan_by(&mut self, dx_px: f64, dy_px: f64) {
        self.router.context.model.camera_mut().pan_by(dx_px, dy_px);
        self.router.context.model.notify_view_changed();
    }

    fn camera_zoom_at(&mut self, screen_x: f64, screen_y: f64, factor: f64) {
        self.router
            .context
            .model
            .camera_mut()
            .zoom_at(Point::new(screen_x, screen_y), factor);
        self.router.context.model.notify_view_changed();
    }

    fn camera_wheel_zoom_at(&mut self, screen_x: f64, screen_y: f64, dy_px: f64) {
        self.router
            .context
            .model
            .camera_mut()
            .wheel_zoom_at(Point::new(screen_x, screen_y), dy_px);
        self.router.context.model.notify_view_changed();
    }

    fn fit_all(&mut self) {
        self.router.context.fit_all();
    }

    fn focus(&mut self, id: Option<&str>, frame: bool) {
        self.router.context.focus(id, frame);
    }

    fn set_hovered(&mut self, id: Option<&str>) {
        self.router.context.model.set_hovered(id);
    }

    fn set_hovered_group(&mut self, group_id: Option<&str>) {
        self.router.context.set_hovered_group(group_id);
    }

    fn set_cursor(&mut self, cursor: CursorIcon) {
        self.router.context.set_cursor(cursor);
    }

    fn bring_to_front(&mut self, id: &str) {
        self.router.context.model.bring_to_front(id);
        self.router.context.apply_z_order();
    }

    fn bring_group_to_front(&mut self, group_id: &str) {
        let members: Vec<String> = self
            .router
            .context
            .groups
            .group(group_id)
            .map(|g| g.members.clone())
            .unwrap_or_default();
        self.router.context.model.bring_members_to_front(&members);
        self.router.context.apply_z_order();
    }

    fn set_terminal_position(&mut self, id: &str, pos: Point) {
        self.router.context.model.set_terminal_position(id, pos);
    }

    fn remember_position(&mut self, id: &str) {
        self.router.context.model.remember_position(id);
    }

    fn clear_selection(&mut self, id: &str) {
        self.router.context.clear_text_selection(id);
    }

    fn select_start(
        &mut self,
        id: &str,
        cell_x: f64,
        cell_y: f64,
        mode: SelectionMode,
        block: bool,
    ) {
        let Some(screen) = self.screens.and_then(|s| s.screen(id)) else {
            return;
        };
        let core = &mut self.router.context;
        let word_chars = core.model.config().selection_word_chars.clone();
        let sel = core
            .selections
            .entry(id.to_owned())
            .or_insert_with(|| TerminalSelection::with_word_chars(&word_chars));
        sel.start(screen, cell_x, cell_y, mode, block);
        let text = sel.text(screen);
        let non_empty = !sel.is_empty();
        if non_empty {
            core.selection_text_cache.insert(id.to_owned(), text);
        } else {
            core.selection_text_cache.remove(id);
        }
        core.model.set_terminal_has_selection(id, non_empty);
    }

    fn select_extend(&mut self, id: &str, cell_x: f64, cell_y: f64) {
        let Some(screen) = self.screens.and_then(|s| s.screen(id)) else {
            return;
        };
        let core = &mut self.router.context;
        if let Some(sel) = core.selections.get_mut(id) {
            if sel.extend(screen, cell_x, cell_y) {
                let text = sel.text(screen);
                let non_empty = !sel.is_empty();
                if non_empty {
                    core.selection_text_cache.insert(id.to_owned(), text);
                } else {
                    core.selection_text_cache.remove(id);
                }
                core.model.set_terminal_has_selection(id, non_empty);
            }
        }
    }

    fn selection_made(&mut self, id: &str) {
        let text = if let Some(screens) = self.screens {
            self.router.context.refresh_selection_text(id, screens)
        } else {
            self.router
                .context
                .selection_text_cache
                .get(id)
                .cloned()
                .unwrap_or_default()
        };
        self.router.context.model.selection_made(&text);
    }

    fn set_lasso(&mut self, points: Option<&[Point]>) {
        self.router.context.lasso_screen = points.map(|pts| pts.to_vec());
        self.router.context.model.notify_changed();
    }

    fn team_chip_at(&self, at: Point, group: &str) -> Option<Option<String>> {
        self.router.context.team_chip_at(at, group)
    }

    fn group_tab_at(&self, at: Point, group: &str) -> Option<String> {
        self.router.context.group_tab_at(at, group)
    }

    fn set_hovered_chip(&mut self, chip: Option<(String, Option<String>)>) {
        self.router.context.set_hovered_chip(chip);
    }

    fn clip_at(&self, at: Point) -> Option<String> {
        let core = &self.router.context;
        if !core.clips_drawn() {
            return None;
        }
        crate::clips::clip_at(core.model.store().clips(), at, core.drawn_wires.1)
    }

    fn clip_pose(&self, id: &str) -> Option<(Point, f64)> {
        let c = self.router.context.model.store().clips().get(id)?;
        Some((c.at(), c.angle))
    }

    fn set_clip_pose(&mut self, id: &str, at: Point, angle: f64) {
        let core = &mut self.router.context;
        let mut clips = core.model.store().clips().clone();
        if let Some(c) = clips.get_mut(id) {
            (c.x, c.y, c.angle) = (at.x, at.y, angle);
            core.model.store_mut().set_clips_unsaved(clips);
            core.model.notify_changed();
        }
    }

    fn end_clip_drag(&mut self, id: &str, gather: bool) {
        let core = &mut self.router.context;
        if gather {
            // Dropped across no new wire: it simply stays where it was put.
            let _ = core.clip_op(crate::clips::ClipOp::Gather { id: id.to_string() });
        }
        core.model.store().save_clips();
    }

    fn set_tie_line(&mut self, line: Option<(Point, Point)>) {
        self.router.context.tie_line = line;
        self.router.context.model.notify_changed();
    }

    fn take_tie_armed(&mut self) -> bool {
        std::mem::take(&mut self.router.context.tie_armed)
    }

    fn send_mouse(&mut self, id: &str, event: TerminalMouseEvent) {
        if !self.router.context.model.accepts_terminal_input(id) {
            return;
        }
        self.router
            .context
            .model
            .push_effect(WallEffect::SendMouse {
                id: id.to_owned(),
                event,
            });
    }

    fn run_command(&mut self, args: &[String]) {
        let _ = self.router.execute(args.to_vec());
    }

    fn group_drag_start(&mut self, group_id: &str) {
        let drag = {
            let view = self.router.context.read_groups_view();
            self.router.context.groups.drag_start(&view, group_id).ok()
        };
        let core = &mut self.router.context;
        core.drag_clips = core.clips_riding(group_id);
        core.drag_anchor = drag.as_ref().map(|d| d.members.clone()).unwrap_or_default();
        core.active_group_drag = drag;
    }

    fn group_drag_to(&mut self, group_id: &str, dx: f64, dy: f64) {
        let core = &mut self.router.context;
        let Some(mut drag) = core.active_group_drag.take() else {
            return;
        };
        if drag.gid == group_id {
            core.with_groups(|g, host| g.drag_to(host, &mut drag, dx, dy));
            let riding = core.drag_clips.clone();
            core.place_clips_unsaved(&riding, dx, dy);
        }
        core.active_group_drag = Some(drag);
    }

    fn group_drag_end(&mut self, group_id: &str) {
        let core = &mut self.router.context;
        if let Some(drag) = core.active_group_drag.take() {
            if drag.gid == group_id {
                core.ended_group_drag = drag.delta;
                core.with_groups(|g, host| g.drag_end(host, &drag));
                core.settle_drag_clips();
            }
        }
    }

    fn group_drag_cancel(&mut self, group_id: &str) {
        self.group_drag_end(group_id);
        let gid = group_id.to_owned();
        let core = &mut self.router.context;
        core.ended_group_drag = None;
        let _ = gid;
        core.settle_drag_clips();
    }

    fn drop_tiled_member(&mut self, id: &str) {
        let owned = id.to_owned();
        let _ = self
            .router
            .context
            .with_groups(|g, host| g.drop_member(host, &owned));
    }

    fn relayout_member_group(&mut self, id: &str) {
        let owned = id.to_owned();
        let _ = self
            .router
            .context
            .with_groups(|g, host| g.relayout_of(host, &owned));
    }

    fn tile_drop(&mut self, id: &str) -> Option<DropPreview> {
        let core = &self.router.context;
        let view = core.read_groups_view();
        core.groups.tile_drop(&view, id).map(|drop| DropPreview {
            rect: drop.rect,
            ok: true,
        })
    }

    // A pane of a desktop: the desktops' drop rule (desktops D2) takes every drag of it.
    fn strip_takes(&self, id: &str, world: Point) -> bool {
        let core = &self.router.context;
        core.desk_drags(id) || core.strip_takes(id, world)
    }

    fn is_desktop(&self, group_id: &str) -> bool {
        self.router.context.groups.desktop(group_id).is_some()
    }

    fn strip_drop(&mut self, id: &str, world: Point) -> Option<DropPreview> {
        let core = &self.router.context;
        if core.desk_drags(id) {
            return core.desk_drop_hint(id, world);
        }
        core.strip_drop_hint(id, world)
    }

    fn strip_drop_end(&mut self, id: &str, world: Point) -> bool {
        let core = &mut self.router.context;
        if core.desk_drags(id) {
            return core.desk_drop(id, world);
        }
        core.strip_drop(id, world)
    }

    fn resize_split(&mut self, group_id: &str, rect: Rect) {
        let gid = group_id.to_owned();
        let _ = self
            .router
            .context
            .with_groups_user_resize(|g, host| g.resize_split(host, &gid, rect));
    }

    fn group_frame_rect(&self, group_id: &str) -> Option<Rect> {
        let core = &self.router.context;
        if core.fullscreen.active() {
            return None;
        }
        let zoom = core.model.camera().zoom().max(1e-9);
        let view = core.read_groups_view();
        core.groups
            .frame_rect(&view, group_id, zoom, None)
            .ok()
            .flatten()
    }

    fn group_box_rect(&self, group_id: &str) -> Option<Rect> {
        let core = &self.router.context;
        if core.fullscreen.active() {
            return None;
        }
        let zoom = core.model.camera().zoom().max(1e-9);
        let view = core.read_groups_view();
        core.groups
            .box_rect(&view, group_id, zoom, None)
            .ok()
            .flatten()
    }

    fn group_frame_at(
        &self,
        world: Point,
        except: Option<&str>,
        skip_except: bool,
    ) -> Option<String> {
        let core = &self.router.context;
        if core.fullscreen.active() {
            return None;
        }
        let zoom = core.model.camera().zoom().max(1e-9);
        let view = core.read_groups_view();
        core.groups
            .ids()
            .into_iter()
            .filter(|gid| !skip_except || Some(gid.as_str()) != except)
            .filter(|gid| {
                core.groups
                    .frame_rect(&view, gid, zoom, None)
                    .ok()
                    .flatten()
                    .is_some_and(|r| r.contains(world))
            })
            .max_by(|a, b| core.groups.depth_of(a).total_cmp(&core.groups.depth_of(b)))
            .filter(|gid| Some(gid.as_str()) != except)
    }

    // Columns are one level deep: a header dropped anywhere changes what
    // holds nothing; it only settles where the drag left it.
    fn drop_group(&mut self, _group_id: &str) {
        let core = &mut self.router.context;
        core.ended_group_drag = None;
        core.apply_z_order();
        core.settle_drag_clips();
    }

    fn move_into_group(&mut self, id: &str, group_id: &str) -> bool {
        let (id, gid) = (id.to_owned(), group_id.to_owned());
        let core = &mut self.router.context;
        match core.with_groups(|g, host| g.add(host, &gid, &[id.as_str()])) {
            Ok(()) => {
                core.apply_z_order();
                core.model.notify_changed();
                true
            }
            Err(err) => {
                core.notify(&format!("couldn't move {id} into {gid}: {}", err.message()));
                false
            }
        }
    }

    fn leave_group(&mut self, id: &str) {
        let owned = id.to_owned();
        let core = &mut self.router.context;
        if let Err(err) = core.with_groups(|g, host| g.remove(host, &[owned.as_str()])) {
            core.notify(&format!("couldn't remove {owned}: {}", err.message()));
            return;
        }
        core.model.remember_position(&owned);
        core.apply_z_order();
        core.model.notify_changed();
    }
}

// ── Layout history: what undo returns to, and putting it back ───────────────

impl WallCore {
    /// The wall's undoable layout now ([`crate::history`]).
    fn layout_projection(&self) -> LayoutProjection {
        let store = self.model.store();
        let terminals = self
            .model
            .order()
            .iter()
            .filter_map(|id| {
                let t = self.model.terminal(id)?;
                let (cols, rows) = self.durable_size(id);
                let (x, y) = self
                    .saved_fullscreen_canvas(id)
                    .map_or((t.position.x, t.position.y), |sv| (sv.x, sv.y));
                Some((
                    id.clone(),
                    TermLayout {
                        x,
                        y,
                        cols,
                        rows,
                        name: store.name(id).map(str::to_owned),
                        hidden: store.hidden(id),
                    },
                ))
            })
            .collect();
        let groups = self
            .groups
            .as_map()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        LayoutProjection {
            terminals,
            groups,
            clips: store.clips().clone(),
            strips: store.strips().clone(),
        }
    }

    /// The pre-fullscreen canvas geometry saved for `id` while `id` is
    /// actively shown in fullscreen, so group fullscreen refits never record
    /// fullscreen positions into the layout history.
    fn saved_fullscreen_canvas(&self, id: &str) -> Option<crate::store::SavedCanvasPane> {
        if !(self.fullscreen.active() && self.fullscreen.has(&self.read_fs_view(), id)) {
            return None;
        }
        self.fullscreen
            .state()
            .and_then(|s| s.saved.as_ref().and_then(|m| m.get(id)).copied())
            .or_else(|| {
                self.fullscreen
                    .state()
                    .filter(|s| s.id.as_deref() == Some(id))
                    .and_then(|s| s.canvas)
            })
    }

    /// The durable size the history keeps for `id`: an in-flight passive (font re-wrap, group
    /// layout, reconnect reapply, or undo-applied) canvas resize target while waiting for `termd`
    /// to confirm it, else the confirmed durable size. Unconfirmed user-initiated resizes are
    /// excluded until `termd` confirms them, while passive resizes are projected immediately so a
    /// person's subsequent move never records the stale pre-rewrap size (B10).
    fn durable_size(&self, id: &str) -> (u32, u32) {
        if let Some(passive) = self.model.pending_passive_canvas_resize(id) {
            return passive;
        }
        if let Some(sv) = self.saved_fullscreen_canvas(id) {
            if self.model.terminal(id).is_some_and(TerminalEntry::is_owner)
                && !self.carried_fullscreen_user_resize.contains(id)
            {
                return (sv.cols, sv.rows);
            }
        }
        let entry_durable = self
            .model
            .terminal(id)
            .map_or((0, 0), TerminalEntry::durable_size);
        self.durable_sizes.get(id).copied().unwrap_or(entry_durable)
    }

    /// Hand the layout to the history as the state after `what`, made by
    /// `source`'s maker; a change no one made (termd answering, a terminal
    /// coming or going, an undo settling) is kept, never undone on its own.
    fn record_layout(&mut self, what: &str, source: Source<'_>) {
        self.adopt_loose_terminals();
        self.keep_arranged();
        if self.history.is_none() {
            return;
        }
        let layout = self.layout_projection();
        // Most calls (a key typed into a terminal, a click) change nothing:
        // that is one comparison, and the history is not asked.
        let Some(last) = self.history_last.as_ref() else {
            self.commit_layout(layout, what, &Actor::System("start".into()));
            return;
        };
        if *last == layout {
            return;
        }
        // A terminal came or went: if the surviving terminals' layout did not
        // change beyond closing up the closed terminal's own group, this is a
        // pure barrier (`sys:terminals`), never undone on its own. When a verb
        // both closes a terminal and moves/changes survivors, keep it as one
        // undoable step under the verb's maker; undo restores the survivors
        // while the close stays logged under `sys:terminals` as not undoable.
        let same_terminals = last.terminals.len() == layout.terminals.len()
            && last
                .terminals
                .keys()
                .all(|k| layout.terminals.contains_key(k));
        // The rows were reconciled (and laid out) for this record only with strips
        // on and nothing fullscreen ([`Self::keep_arranged`]).
        let rows_kept = self.model.config().strips && !self.fullscreen.active();
        let actor = match source {
            Source::System(why) => Actor::System(why.to_owned()),
            Source::Agent(who) => Actor::Agent(who.to_owned()),
            _ if !same_terminals && !survivor_layout_changed(last, &layout, rows_kept) => {
                Actor::System("terminals".into())
            }
            // A gesture or chord is a person's, open group or not: the
            // history keeps it apart from the agent's step.
            Source::Input => Actor::Person(String::new()),
            Source::Verb if self.person_input => Actor::Person(String::new()),
            Source::Verb => self
                .history_group
                .clone()
                .unwrap_or(Actor::Person(String::new())),
        };
        self.commit_layout(layout, what, &actor);
    }

    fn commit_layout(&mut self, layout: LayoutProjection, what: &str, actor: &Actor) {
        if let Some(h) = self.history.as_mut() {
            h.record(&layout, what, actor);
        }
        self.history_last = Some(layout);
    }

    fn close_history_group(&mut self) {
        if self.history_group.take().is_some() {
            if let Some(h) = self.history.as_mut() {
                h.end();
            }
        }
    }

    /// Put the wall back to `to`, through its own setters: groups, then each
    /// terminal's place, size (asked of termd), name and visibility. A terminal
    /// the wall no longer has is skipped and a group keeps only members it has;
    /// a terminal `to` does not know stays as it is.
    fn apply_layout(&mut self, to: &LayoutProjection) {
        // A group holding a terminal `to` does not know (one that appeared
        // since: a split's new pane) stays exactly as it is now, members,
        // tree and places: `to` cannot say where that terminal belongs.
        let kept: HashMap<String, Group> = self
            .groups
            .as_map()
            .iter()
            .filter(|(_, g)| g.members.iter().any(|m| !to.terminals.contains_key(m)))
            .map(|(gid, g)| (gid.clone(), g.clone()))
            .collect();
        let held: HashSet<String> = kept
            .values()
            .flat_map(|g| g.members.iter().cloned())
            .collect();
        let mut groups: HashMap<String, Group> = kept.clone();
        for (gid, g) in &to.groups {
            if kept.contains_key(gid) {
                continue;
            }
            let mut g = g.clone();
            g.members
                .retain(|id| self.model.terminal(id).is_some() && !held.contains(id));
            groups.insert(gid.clone(), g);
        }
        // A group left with no terminal goes. Its tree is rebuilt (and its
        // `split.h` scaled on row drop) by `Groups::tile_grid` during the
        // relayout below, keeping `Groups` the one builder of a column's tree.
        groups.retain(|_, g| !g.members.is_empty());
        self.groups = Groups::from_map(groups);
        self.sync_groups_to_store();
        // A maximize on a column the step takes away ends, giving its members
        // their canvas back, before the step's places and sizes go on.
        if self
            .fullscreen
            .group_id()
            .is_some_and(|gid| self.groups.group(gid).is_none())
        {
            self.with_fullscreen(|fs, host| fs.exit(host));
        }
        // Clips name graph nodes, not terminals: they go back whole, less the
        // strands of pairs whose last edge was removed on purpose since and
        // has not come back.
        let mut clips = to.clips.clone();
        let live = self.graph_pairs();
        self.forgotten_pairs.retain(|p| !live.contains(p));
        if !self.forgotten_pairs.is_empty() {
            for c in clips.values_mut() {
                c.strands
                    .retain(|p| !self.forgotten_pairs.contains(p) || live.contains(p));
            }
            crate::clips::sweep(&mut clips);
        }
        self.model.store_mut().set_clips(clips);
        // The rows go back as `to` had them; a unit `to` does not know (newer than
        // it) keeps its place, and the next layout drops what the wall no longer has.
        let rows = {
            let known_to = |id: &str| to.terminals.contains_key(id) || to.groups.contains_key(id);
            crate::strips::keep_unknown(&to.strips, self.model.store().strips(), &known_to)
        };
        self.model.store_mut().set_strips(rows);
        self.strips_due = true;

        for (id, t) in &to.terminals {
            let Some(now) = self.model.terminal(id) else {
                continue;
            };
            // Compared with the durable size, not what is shown: another
            // viewer's take is theirs, and undo must not ask it back.
            let pos = now.position;
            let (cols, rows) = self.durable_size(id);
            let in_fullscreen =
                self.fullscreen.active() && self.fullscreen.has(&self.read_fs_view(), id);
            // A kept group's member keeps its place and size; its name and
            // visibility still go back.
            let held = held.contains(id);
            if !held && (pos.x != t.x || pos.y != t.y) {
                self.model.place_body(id, Point::new(t.x, t.y));
                self.model.remember_position(id);
            }
            if !held && !in_fullscreen && (cols != t.cols || rows != t.rows) {
                self.model.push_effect(WallEffect::ResizeTerminal {
                    id: id.clone(),
                    cols: t.cols,
                    rows: t.rows,
                    take: false,
                });
            }
            if self.model.store().name(id) != t.name.as_deref() {
                self.model.rename(id, t.name.as_deref().unwrap_or(""));
            }
            if self.model.store().hidden(id) != t.hidden {
                if t.hidden {
                    self.hide_terminal(id);
                } else {
                    self.show_terminal(id);
                }
            }
        }
        // Restore non-owner boxes to their durable canvas size (skipping held groups and
        // fullscreen panels) BEFORE `Groups::relayout_all` re-fits any non-owners that belong
        // to Tile/Split groups in the target layout.
        let restore_non_owners: Vec<String> = self
            .model
            .order()
            .iter()
            .filter(|id| {
                !held.contains(*id)
                    && !(self.fullscreen.active() && self.fullscreen.has(&self.read_fs_view(), id))
                    && self.model.terminal(id).is_some_and(|t| !t.is_owner())
            })
            .cloned()
            .collect();
        for id in restore_non_owners {
            self.model.restore_box_to_durable(&id);
        }
        // A terminal the step takes out of a column gets its own title bar back.
        let _ = self.with_groups(|g, host| {
            let laid = g.relayout_all(host);
            g.sync_bars(host);
            laid
        });
        self.apply_z_order();
        self.model.notify_changed();
        // Whatever the wall made of it (a relayout, a size not yet answered) is
        // settled into the history without a step, so redo stays.
        self.record_layout("undo applied", Source::System("apply"));
    }

    fn history_move(&mut self, redo: bool) -> Result<String, String> {
        if self.history.is_none() {
            return Err("this wall keeps no layout history".into());
        }
        // An open burst stays open: undo inside it is a plain linear undo.
        let label = if redo { "redo" } else { "undo" };
        // A step that only touched terminals since closed would change
        // nothing here: pass over it. Judged on the step's own layout against
        // the wall's before anything is applied, so a relayout cannot make
        // an unrelated step look empty.
        let now = self.layout_projection();
        let mut passed: Vec<String> = Vec::new();
        let passed_note = |passed: &[String]| {
            passed
                .iter()
                .map(|said| {
                    format!("passed over: {said} (nothing it changed is on the wall as it was)")
                })
                .collect::<Vec<_>>()
                .join("; ")
        };
        while let Some(h) = self.history.as_mut() {
            let to = if redo { h.redo()? } else { h.undo()? };
            let Some(to) = to else { break };
            if self.step_part(&to.layout, &now) != Self::known_part(&now, &to.layout) {
                self.apply_layout(&to.layout);
                return Ok(if passed.is_empty() {
                    to.said
                } else {
                    format!("{}; then {}", passed_note(&passed), to.said)
                });
            }
            passed.push(to.said);
        }
        if passed.is_empty() {
            return Err(format!("nothing to {label}"));
        }
        // The history moved its record to each passed-over step's layout, but
        // the wall did not move: put the record back to the wall as it is.
        let layout = self.layout_projection();
        self.commit_layout(
            layout,
            "resync after passing over",
            &Actor::System("resync".into()),
        );
        Err(format!("{}; nothing else to {label}", passed_note(&passed)))
    }

    /// `now` less what `step` does not know: terminals that appeared since,
    /// and the groups holding them (those [`Self::apply_layout`] keeps).
    fn known_part(now: &LayoutProjection, step: &LayoutProjection) -> LayoutProjection {
        let (terminals, groups) = Self::known_split(now, step);
        let strips = crate::strips::only_known(&now.strips, &|id| {
            terminals.contains_key(id) || groups.contains_key(id)
        });
        LayoutProjection {
            terminals,
            groups,
            clips: now.clips.clone(),
            strips,
        }
    }

    /// The step's view of what it can change: its terminals still here, its
    /// groups less those (and the members of those) [`Self::apply_layout`]
    /// keeps as they are.
    fn step_part(&self, step: &LayoutProjection, now: &LayoutProjection) -> LayoutProjection {
        let mut part = self.live_part(step);
        let held: HashSet<&String> = now
            .groups
            .values()
            .filter(|g| g.members.iter().any(|m| !step.terminals.contains_key(m)))
            .flat_map(|g| g.members.iter())
            .collect();
        let kept_gids: HashSet<&String> = now
            .groups
            .iter()
            .filter(|(_, g)| g.members.iter().any(|m| !step.terminals.contains_key(m)))
            .map(|(gid, _)| gid)
            .collect();
        part.groups.retain(|gid, g| {
            g.members.retain(|m| !held.contains(m));
            !kept_gids.contains(gid) && !g.members.is_empty()
        });
        for (id, t) in part.terminals.iter_mut() {
            if held.contains(id) {
                *t = names_only(t);
            }
        }
        part.strips = crate::strips::only_known(&part.strips, &|id| {
            part.terminals.contains_key(id) || part.groups.contains_key(id)
        });
        part
    }

    fn known_split(
        now: &LayoutProjection,
        step: &LayoutProjection,
    ) -> (BTreeMap<String, TermLayout>, BTreeMap<String, Group>) {
        let held: HashSet<&String> = now
            .groups
            .values()
            .filter(|g| g.members.iter().any(|m| !step.terminals.contains_key(m)))
            .flat_map(|g| g.members.iter())
            .collect();
        let terminals = now
            .terminals
            .iter()
            .filter(|(id, _)| step.terminals.contains_key(*id))
            .map(|(id, t)| {
                (
                    id.clone(),
                    if held.contains(id) {
                        names_only(t)
                    } else {
                        t.clone()
                    },
                )
            })
            .collect();
        let groups = now
            .groups
            .iter()
            .filter(|(_, g)| g.members.iter().all(|m| step.terminals.contains_key(m)))
            .map(|(gid, g)| (gid.clone(), g.clone()))
            .collect();
        (terminals, groups)
    }

    /// `layout` less what the wall no longer has: closed terminals, and
    /// groups' closed members (a group left with one member or none by them
    /// goes, as it dissolves on the wall).
    fn live_part(&self, layout: &LayoutProjection) -> LayoutProjection {
        let live = |id: &str| self.model.terminal(id).is_some();
        let terminals = layout
            .terminals
            .iter()
            .filter(|(id, _)| live(id))
            .map(|(id, t)| (id.clone(), t.clone()))
            .collect();
        let groups = layout
            .groups
            .iter()
            .filter_map(|(gid, g)| {
                let mut g = g.clone();
                g.members.retain(|m| live(m));
                let lost = g.members.len() < layout.groups[gid].members.len();
                let kept = if lost {
                    g.members.len() > 1
                } else {
                    !g.members.is_empty()
                };
                kept.then(|| (gid.clone(), g))
            })
            .collect();
        // The rows as recorded: `step_part` keeps of them what both sides know.
        LayoutProjection {
            terminals,
            groups,
            clips: layout.clips.clone(),
            strips: layout.strips.clone(),
        }
    }
}

/// `t` with only what undo changes on a kept group's member: name, hidden.
fn names_only(t: &TermLayout) -> TermLayout {
    TermLayout {
        x: 0.0,
        y: 0.0,
        cols: 0,
        rows: 0,
        name: t.name.clone(),
        hidden: t.hidden,
    }
}

/// Whether `after`'s rows are `before`'s less what closed and plus what came: each
/// unit `after` no longer has goes, a column that went hands its place to its
/// members now standing alone, a unit of terminals `before` did not have is left
/// out, and nothing else moved between or along the rows.
fn rows_only_closed_up(before: &LayoutProjection, after: &LayoutProjection) -> bool {
    let lone = |id: &str| {
        after.terminals.contains_key(id)
            && !after
                .groups
                .values()
                .any(|g| g.members.iter().any(|m| m == id))
    };
    let unit = |id: &str| after.groups.contains_key(id) || lone(id);
    let heirs = |id: &str| -> Vec<String> {
        if unit(id) {
            return vec![id.to_owned()];
        }
        before
            .groups
            .get(id)
            .map(|g| g.members.iter().filter(|m| lone(m)).cloned().collect())
            .unwrap_or_default()
    };
    let close_up =
        |ids: &[String]| -> Vec<String> { ids.iter().flat_map(|id| heirs(id)).collect() };
    let new_unit = |id: &str| match after.groups.get(id) {
        Some(g) => {
            !before.groups.contains_key(id)
                && g.members.iter().all(|m| !before.terminals.contains_key(m))
        }
        None => !before.terminals.contains_key(id),
    };
    let rows = |s: &crate::strips::StripsState| -> Vec<(String, Vec<String>)> {
        s.rows
            .iter()
            .map(|r| {
                let slots = r.slots.iter().filter(|id| !new_unit(id)).cloned().collect();
                (r.id.clone(), slots)
            })
            .filter(|(_, slots): &(String, Vec<String>)| !slots.is_empty())
            .collect()
    };
    let closed: Vec<(String, Vec<String>)> = before
        .strips
        .rows
        .iter()
        .map(|r| (r.id.clone(), close_up(&r.slots)))
        .filter(|(_, slots)| !slots.is_empty())
        .collect();
    // Floating units have no order: compared as sets.
    let floating: BTreeSet<String> =
        close_up(&before.strips.floating.iter().cloned().collect::<Vec<_>>())
            .into_iter()
            .collect();
    closed == rows(&after.strips)
        && floating
            == after
                .strips
                .floating
                .iter()
                .filter(|id| !new_unit(id))
                .cloned()
                .collect::<BTreeSet<_>>()
}

/// Every terminal on `layout`'s rows: a lone one, or a member of a column on them.
fn on_rows(layout: &LayoutProjection) -> Vec<&str> {
    layout
        .strips
        .rows
        .iter()
        .flat_map(|r| r.slots.iter())
        .flat_map(|id| match layout.groups.get(id) {
            Some(g) => g.members.iter().map(String::as_str).collect::<Vec<_>>(),
            None => vec![id.as_str()],
        })
        .collect()
}

/// Whether `layout` changed surviving terminals or surviving groups beyond the
/// automatic group cleanup/relayout triggered by closing terminal(s). `rows_kept`:
/// the rows were reconciled and laid out for `after` (strips on, nothing
/// fullscreen); otherwise they are left out, as on a wall without them.
fn survivor_layout_changed(
    before: &LayoutProjection,
    after: &LayoutProjection,
    rows_kept: bool,
) -> bool {
    if before.clips != after.clips {
        return true;
    }
    let mut auto_relayout_members: HashSet<&str> = HashSet::new();

    for (gid, g_before) in &before.groups {
        let had_closed = g_before
            .members
            .iter()
            .any(|m| !after.terminals.contains_key(m));
        let surv_members: Vec<&String> = g_before
            .members
            .iter()
            .filter(|m| after.terminals.contains_key(*m))
            .collect();
        if had_closed && surv_members.len() <= 1 {
            // Left with one member or none, the column dissolved on its own.
            if after.groups.contains_key(gid) {
                return true;
            }
            auto_relayout_members.extend(surv_members.iter().map(|m| m.as_str()));
            continue;
        }
        let Some(g_after) = after.groups.get(gid) else {
            return true;
        };
        let after_surv: Vec<&String> = g_after
            .members
            .iter()
            .filter(|m| before.terminals.contains_key(*m))
            .collect();
        let split_dims_unchanged = if had_closed {
            // Closing a column's member may drop a row (`split.h`) on its
            // own; only `bars` stays invariant.
            g_before.split.as_ref().map(|s| s.bars) == g_after.split.as_ref().map(|s| s.bars)
        } else {
            g_before.split.as_ref().map(|s| (s.w, s.h, s.bars))
                == g_after.split.as_ref().map(|s| (s.w, s.h, s.bars))
        };
        let unchanged = g_after.name == g_before.name
            && g_after.layout == g_before.layout
            && g_after.columns == g_before.columns
            && g_after.gap == g_before.gap
            && g_after.origin == g_before.origin
            && split_dims_unchanged
            && after_surv == surv_members
            && (had_closed || g_after.split == g_before.split);
        if !unchanged {
            return true;
        }
        if had_closed {
            for m in surv_members {
                auto_relayout_members.insert(m.as_str());
            }
        }
    }

    // The rows closing up around what closed move their units on their own: when
    // the rows hold the same units in the same order (a closed terminal gone, a
    // column it dissolved handing its place to what is left of it), the survivors
    // on them moved by the reflow, not by anyone.
    if rows_kept {
        if rows_only_closed_up(before, after) {
            for id in on_rows(after) {
                auto_relayout_members.insert(id);
            }
        } else {
            return true;
        }
    }

    // Any brand-new group that pulls in surviving terminals is a layout change.
    for (gid, g_after) in &after.groups {
        if !before.groups.contains_key(gid)
            && g_after
                .members
                .iter()
                .any(|m| before.terminals.contains_key(m))
        {
            return true;
        }
    }

    for (id, t_after) in &after.terminals {
        let Some(t_before) = before.terminals.get(id) else {
            continue;
        };
        if auto_relayout_members.contains(id.as_str()) {
            // A non-freeform group closing up around a closed member shifts its
            // own cells automatically; name/visibility edits are still steps.
            if t_before.name != t_after.name || t_before.hidden != t_after.hidden {
                return true;
            }
        } else if t_before != t_after {
            return true;
        }
    }
    false
}

/// Who a layout change is from, for [`WallCore::record_layout`].
#[derive(Clone, Copy)]
enum Source<'a> {
    /// A verb: the open group's maker's, else a person's.
    Verb,
    /// A pointer gesture or key chord: always a person's.
    Input,
    /// No one's: kept, never undone on its own.
    System(&'a str),
    /// An agent's, made for it by the wall (agent teams placing its own).
    Agent(&'a str),
}

/// Result of applying an incoming `EVENT size` in [`WallCore::terminal_resized`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResizeOutcome {
    /// Confirmed an explicit non-owner `take+resize` request (`Source::Input` history step).
    ConfirmedTake,
    /// Confirmed our own `Own` resize or fullscreen fit/restore (`Source::System("termd")`).
    Matched,
    /// Foreign / unsolicited PTY resize: updated `pty_size` only (zero history / zero relayout).
    Unsolicited,
    /// Stale answer or unknown terminal: ignored completely.
    Ignored,
}

// ── Public Wall composition root ─────────────────────────────────────────────

/// The wall as one self-contained object, with no window, no renderer, and no daemon.
pub struct Wall {
    router: CommandRouter<WallCore>,
    pointer: WallPointer,
}

impl Wall {
    /// Construct a wall backed by an existing [`WallStore`].
    pub fn new(store: WallStore, opts: WallOptions) -> Self {
        let core = WallCore::new(store, opts);
        let mut router = CommandRouter::new(core);
        router.use_middleware(|name, _args, core, _meta| {
            if name == "terminal.scroll" {
                core.model.notify_view_changed();
            } else {
                core.model.notify_changed();
            }
        });
        register_terminal_commands(&mut router);
        commands::register_wall_commands(&mut router);
        Self {
            router,
            pointer: WallPointer::new(),
        }
    }

    /// Open a disk-backed wall whose durable state lives at `<store_dir>/wall-<scope>.json`.
    pub fn open(
        store_dir: impl Into<PathBuf>,
        scope: impl Into<String>,
        opts: WallOptions,
    ) -> Self {
        let store = WallStore::open(store_dir, scope);
        Self::new(store, opts)
    }

    /// Construct a wall backed by an in-memory [`MemoryStorage`] (for tests and ephemeral runs).
    pub fn in_memory(opts: WallOptions) -> Self {
        let store = WallStore::with_storage(Box::new(MemoryStorage::new()), "memory");
        Self::new(store, opts)
    }

    fn sync_pointer_flags(&mut self) {
        self.router.context.pointer_busy = self.pointer.busy();
        if self.router.context.pending_quench_wheel {
            self.router.context.pending_quench_wheel = false;
            self.pointer.quench_wheel(self.router.context.now_ms);
        }
        if self.router.context.pending_cancel_scroll {
            self.router.context.pending_cancel_scroll = false;
            self.pointer.cancel_scroll();
        }
    }

    // ── Viewport & clock ─────────────────────────────────────────────────────

    /// How far from each edge the window's UI covers the canvas, in px (the kit's
    /// rail and open side panel on the left, the status bar on the bottom, plus any
    /// top or right chrome), as it drew it last: framing (`wall.fit`, `wall.go`,
    /// `wall.overview`, a focus that frames), `reveal`, and the minimap's viewport
    /// keep clear of it.
    ///
    /// Fullscreen and maximize keep clear of it too, refitting as a window or
    /// dock change does: once it has held still for
    /// [`crate::fullscreen::REFIT_SETTLE_MS`] ([`Self::tick`]), so a panel
    /// dragged or animating asks termd for one size, not one a frame. The
    /// redraw asked here starts the ticks that settle it.
    ///
    /// Returns whether the wall changed in a way that wants frames (a
    /// fullscreen or maximize to settle beside the new cover): a host
    /// drawing on demand schedules a redraw on it.
    pub fn set_ui_covers(&mut self, covers: UiCovers) -> bool {
        let core = &mut self.router.context;
        let covers = covers.sanitized();
        if core.ui_covers.approx_eq(covers, 0.5) {
            return false;
        }
        core.ui_covers = covers;
        if core.fullscreen.active() {
            core.model.notify_changed();
            return true;
        }
        // Desktops fit the view: they settle beside the new cover (`tick`).
        core.desktops_on()
    }

    /// Last reported host UI edge covers ([`Self::set_ui_covers`]).
    pub fn ui_covers(&self) -> UiCovers {
        self.router.context.ui_covers
    }

    /// Shorthand updating only the left edge of [`Self::set_ui_covers`] while
    /// preserving the remaining edges.
    pub fn set_ui_covers_left(&mut self, px: f64) -> bool {
        let mut covers = self.router.context.ui_covers;
        covers.left = px;
        self.set_ui_covers(covers)
    }

    /// Whether the window is shown (not minimised or hidden; one merely covered by other
    /// windows still is), as the host tracks it. While it is not, fullscreen holds
    /// nothing: every hold is released, so another
    /// device has its size back meanwhile, and none is asked; shown again, fullscreen fits
    /// its terminals afresh, asking its holds again. Returns whether it changed.
    pub fn set_window_visible(&mut self, visible: bool) -> bool {
        let core = &mut self.router.context;
        if core.window_hidden != visible {
            return false;
        }
        core.window_hidden = !visible;
        core.model.pause_holds(!visible);
        core.with_fullscreen(|fs, host| {
            if visible {
                fs.refit(host);
            }
        });
        core.model.notify_changed();
        true
    }

    /// Read-only view of all desktops on the canvas ([`crate::desktop_view::DesktopsView`]):
    /// what the kit's minimap, overview, and Wall list draw. Built fresh on each call.
    pub fn desktops_view(&self) -> crate::desktop_view::DesktopsView {
        self.router.context.desktops_view()
    }

    /// Like [`Self::desktops_view`], using `covers` (the live host UI covers measured on
    /// the current UI pass) so the minimap's viewport outline tracks cover changes on
    /// the same frame with zero lag.
    pub fn desktops_view_with_covers(&self, covers: UiCovers) -> crate::desktop_view::DesktopsView {
        self.router.context.desktops_view_with_covers(covers)
    }

    /// Read-only view of a single desktop by id ([`crate::desktop_view::DesktopView`]).
    pub fn desktop_view(&self, id: &str) -> Option<crate::desktop_view::DesktopView> {
        self.desktops_view().find(id).cloned()
    }

    /// The rows and units as a reader sees them ([`crate::strips::StripsView`]): what
    /// the kit's minimap and the overview draw. Read-only, built on each call.
    pub fn strips_view(&self) -> crate::strips::StripsView {
        self.router.context.strips_view()
    }

    /// Like [`Self::strips_view`], using `covers` (the live host UI covers measured on
    /// the current UI pass) so the minimap's viewport outline tracks cover changes on
    /// the same frame with zero lag.
    pub fn strips_view_with_covers(&self, covers: UiCovers) -> crate::strips::StripsView {
        self.router.context.strips_view_with_covers(covers)
    }

    /// Whether overview mode (`wall.overview`, `⌘O`) is currently active.
    pub fn in_overview(&self) -> bool {
        self.router.context.overview_saved_camera.is_some()
    }

    /// Update the logical viewport size in px and display scale factor.
    pub fn set_viewport(&mut self, width: f64, height: f64, scale_factor: f64) {
        let w = width.max(1.0);
        let h = height.max(1.0);
        let sf = scale_factor.max(0.1);
        let core = &mut self.router.context;
        let (prev_w, prev_h) = core.model.camera().view();
        if (prev_w - w).abs() < 1e-9
            && (prev_h - h).abs() < 1e-9
            && (core.scale_factor - sf).abs() < 1e-9
        {
            return;
        }
        core.model.camera_mut().set_view(w, h);
        core.scale_factor = sf;
        if core.fullscreen.active() {
            core.with_fullscreen(|fs, host| {
                fs.refit(host);
            });
        }
        core.model.notify_changed();
        self.sync_pointer_flags();
    }

    /// Update cell stride/padding after a font family, size, or line-height change,
    /// re-wrapping every terminal's grid to keep its panel footprint and re-laying out groups
    /// through [`Groups`] (the sole owner of group layout).
    pub fn set_geometry_preserving_panels(&mut self, geometry: CellGeometry) {
        let core = &mut self.router.context;
        let old = core.model.geometry();
        if old == geometry {
            return;
        }
        let managed_group_members: HashSet<String> = core
            .groups
            .ids()
            .into_iter()
            .filter_map(|gid| core.groups.group(&gid))
            .flat_map(|g| g.members.iter().cloned())
            .collect();
        core.model
            .set_geometry_preserving_panels_for_groups(geometry, &managed_group_members);
        let _ = core.with_groups(|g, host| g.relayout_all(host));
        core.apply_z_order();
        if core.fullscreen.active() {
            core.with_fullscreen(|fs, host| {
                fs.rescale_saved_canvas_for_geometry(host, old, geometry);
                fs.refit(host);
            });
        }
        core.model.notify_changed();
        // Every terminal re-wraps to keep its panel under the new font: the
        // font's doing, not a step anyone would undo.
        core.record_layout("the font changed", Source::System("font"));
    }

    /// The wall's clock, in ms: the latest the host has given it (a tick, or
    /// [`Self::set_now_ms`] before an input or a verb).
    pub fn now_ms(&self) -> f64 {
        self.router.context.now_ms
    }

    /// Advance the wall's monotonic clock (`now_ms`) before out-of-band actions
    /// (`run`, `notify`, `key`, `deliver_clipboard`) on an idle window so timed
    /// notices and hold timers do not stamp a stale pre-idle timestamp.
    pub fn set_now_ms(&mut self, now_ms: f64) {
        if now_ms.is_finite() {
            self.router.context.now_ms = self.router.context.now_ms.max(now_ms);
        }
    }

    /// Show a timed notice line at the top of the wall (expires after `config.notice_ms`).
    pub fn notify(&mut self, message: &str) {
        let now_ms = self.router.context.now_ms;
        self.router.context.model.notify(message, now_ms);
    }

    /// Advance the wall's clock to `now_ms` and show a timed notice line for `config.notice_ms`.
    pub fn notify_at(&mut self, message: &str, now_ms: f64) {
        self.set_now_ms(now_ms);
        self.notify(message);
    }

    /// Advance camera easing, wheel scroll glides, fullscreen refit settlement,
    /// hold-to-close timers, daemon restart grace timers, and timed notices.
    /// Returns `true` if another animation frame should be scheduled.
    pub fn tick(&mut self, dt_secs: f64, now_ms: f64) -> bool {
        // Assigned, not raised as `set_now_ms` does: the host's clock is monotonic,
        // and a test may start a fresh timeline (settling a camera from 0).
        self.router.context.now_ms = now_ms;
        if let Some(text) = self.router.context.start_notice.take() {
            self.router.context.model.notify(text, now_ms);
        }
        self.router.context.advance_termd_clock(dt_secs, now_ms);
        let cam_moving = self
            .router
            .context
            .model
            .step_camera_and_notice(dt_secs, now_ms);
        {
            let mut bridge = PointerBridge {
                router: &mut self.router,
                screens: None,
            };
            self.pointer.step(&mut bridge, dt_secs);
        }
        let was_settling = self.router.context.fullscreen.settling();
        self.router.context.with_fullscreen(|fs, host| {
            fs.tick(host, now_ms);
        });
        // A settle that refit this frame has just started the camera's ease:
        // the next frame is wanted to draw it.
        let refit_now = was_settling && !self.router.context.fullscreen.settling();
        let holding = self.router.context.tick_close_hold();
        let desks_settling = self.router.context.settle_desktops(now_ms);
        self.sync_pointer_flags();
        cam_moving
            || desks_settling
            || self.pointer.gliding()
            || self.router.context.fullscreen.settling()
            || refit_now
            || holding
    }

    /// Update the measured monospace character advances used to size title bars,
    /// group headers, and map-label pills (e.g. after loading or switching fonts).
    pub fn set_char_widths(&mut self, widths: CharWidths) {
        let next = widths.sanitized();
        if self.router.context.char_widths != next {
            self.router.context.char_widths = next;
            self.router.context.model.notify_changed();
        }
    }

    /// Measured monospace character advances currently configured on this wall.
    pub fn char_widths(&self) -> CharWidths {
        self.router.context.char_widths
    }

    // ── Pointer, wheel, pinch & context menu ─────────────────────────────────

    /// Handle a pointer button press.
    pub fn pointer_down(&mut self, event: &PointerEvent, screens: &dyn ScreenLookup) {
        self.router.context.now_ms = event.time_ms.max(self.router.context.now_ms);
        // A press ends a chip's hover (a header drag carries no tooltip with it).
        self.router.context.set_hovered_chip(None);
        self.router.context.last_pointer_screen = Some(Point::new(event.x, event.y));
        self.router.context.last_pointer_mods = event.mods;
        self.router.context.model.close_menu();
        if event.button == Some(Button::Left) && is_link_open_mods(event.mods) {
            if let Some((tid, link)) = self
                .router
                .context
                .link_at_screen_point(event.x, event.y, screens)
            {
                self.router.context.pending_link_click =
                    Some((tid.clone(), Point::new(event.x, event.y), link.url.clone()));
                self.router.context.set_hovered_link(Some((tid, link)));
                self.sync_pointer_flags();
                self.router.context.model.notify_changed();
                return;
            }
        }
        self.router.context.pending_link_click = None;
        self.router.context.set_hovered_link(None);
        if self.router.context.overview_saved_camera.is_some()
            && event.button == Some(Button::Left)
            && !event.mods.ctrl
            && !event.mods.alt
            && !event.mods.shift
        {
            if let Some((uid, is_group, clicked_tid)) =
                self.router.context.overview_unit_at(event.x, event.y)
            {
                self.router.context.pending_overview_pick =
                    Some((uid, is_group, clicked_tid, Point::new(event.x, event.y)));
                self.sync_pointer_flags();
                self.router.context.model.notify_changed();
                return;
            }
        }
        self.router.context.pending_overview_pick = None;
        {
            let mut bridge = PointerBridge {
                router: &mut self.router,
                screens: Some(screens),
            };
            self.pointer.on_down(&mut bridge, event);
        }
        self.sync_pointer_flags();
        self.router.context.model.notify_changed();
    }

    /// Handle pointer movement (hover cursor, drags, lasso, text selection, mouse tracking, links).
    pub fn pointer_move(&mut self, event: &PointerEvent, screens: &dyn ScreenLookup) {
        self.router.context.now_ms = event.time_ms.max(self.router.context.now_ms);
        self.router.context.last_pointer_screen = Some(Point::new(event.x, event.y));
        self.router.context.last_pointer_mods = event.mods;
        if let Some((_, start, _)) = &self.router.context.pending_link_click {
            if (event.x - start.x).hypot(event.y - start.y) > DRAG_SLOP_PX {
                self.router.context.pending_link_click = None;
            }
        }
        if let Some((_, _, _, start)) = &self.router.context.pending_overview_pick {
            if (event.x - start.x).hypot(event.y - start.y) > DRAG_SLOP_PX {
                self.router.context.pending_overview_pick = None;
            }
        }
        {
            let mut bridge = PointerBridge {
                router: &mut self.router,
                screens: Some(screens),
            };
            self.pointer.on_move(&mut bridge, event);
        }
        if !self.pointer.busy() {
            let hit_label = self.router.context.hit_map_label(event.x, event.y);
            self.router.context.set_hovered_label(hit_label.as_deref());
            self.router.context.update_hovered_link(event.mods, screens);
            if self.router.context.overview_saved_camera.is_some()
                && self
                    .router
                    .context
                    .overview_unit_at(event.x, event.y)
                    .is_some()
            {
                self.router.context.set_cursor(CursorIcon::Pointer);
            }
        } else {
            self.router.context.set_hovered_link(None);
        }
        self.sync_pointer_flags();
    }

    /// Handle a pointer button release.
    pub fn pointer_up(&mut self, event: &PointerEvent, screens: &dyn ScreenLookup) {
        self.router.context.now_ms = event.time_ms.max(self.router.context.now_ms);
        self.router.context.last_pointer_screen = Some(Point::new(event.x, event.y));
        self.router.context.last_pointer_mods = event.mods;
        if event.button == Some(Button::Left) {
            if let Some((uid, is_group, clicked_tid, start)) =
                self.router.context.pending_overview_pick.take()
            {
                if (event.x - start.x).hypot(event.y - start.y) <= DRAG_SLOP_PX {
                    self.router.context.overview_pick_desktop(
                        &uid,
                        is_group,
                        clicked_tid.as_deref(),
                    );
                }
                self.sync_pointer_flags();
                self.router.context.model.notify_changed();
                return;
            }
            if let Some((tid, start, url)) = self.router.context.pending_link_click.take() {
                if (event.x - start.x).hypot(event.y - start.y) <= DRAG_SLOP_PX
                    && is_allowed_url_scheme(&url)
                    && self.router.context.model.terminal(&tid).is_some()
                {
                    self.router
                        .context
                        .model
                        .push_effect(WallEffect::OpenUrl { url });
                }
                self.router.context.update_hovered_link(event.mods, screens);
                self.sync_pointer_flags();
                self.router.context.model.notify_changed();
                return;
            }
        }
        {
            let mut bridge = PointerBridge {
                router: &mut self.router,
                screens: Some(screens),
            };
            self.pointer.on_up(&mut bridge, event);
        }
        if !self.pointer.busy() {
            self.router.context.update_hovered_link(event.mods, screens);
        }
        self.sync_pointer_flags();
        self.router.context.model.notify_changed();
        // A group drag's clips are settled by now.
        self.router.context.drag_clips.clear();
        self.router.context.drag_anchor.clear();
        // A gesture that moved, resized or regrouped is one step.
        self.router
            .context
            .record_layout("pointer gesture", Source::Input);
    }

    /// Re-evaluate hovered link underline and cursor when modifier keys change
    /// without pointer movement (e.g. pressing or releasing `⌘` / `Ctrl` over a URL).
    pub fn modifiers_changed(&mut self, mods: Mods, screens: &dyn ScreenLookup) {
        if !self.pointer.busy() {
            self.router.context.update_hovered_link(mods, screens);
        } else {
            self.router.context.last_pointer_mods = mods;
            self.router.context.set_hovered_link(None);
        }
    }

    /// Handle window focus loss (`WindowEvent::Focused(false)` / browser `blur` &
    /// `visibilitychange`): clears tracked pressed keys, cancels any held close chord,
    /// cancels any in-flight pointer gesture and buffered wheel scroll glide, and clears
    /// transient hover highlights while preserving terminal keyboard focus (`focused_id`).
    pub fn blur(&mut self) {
        self.router.context.pressed_keys.clear();
        self.router.context.tie_armed = false;
        self.router.context.cancel_close_hold();
        self.router.context.pending_link_click = None;
        self.router.context.pending_overview_pick = None;
        self.router.context.last_pointer_mods = Mods::default();
        {
            let mut bridge = PointerBridge {
                router: &mut self.router,
                screens: None,
            };
            self.pointer.cancel_active(&mut bridge);
        }
        // A strip drag cancelled puts its unit back in its slot.
        self.router.context.pointer_busy = self.pointer.busy();
        self.router.context.strips_due = true;
        // A gesture put back is a step like any (the layout may have been
        // recorded mid-gesture).
        self.router
            .context
            .record_layout("pointer gesture cancelled", Source::Input);
        self.router.context.model.set_hovered(None);
        self.router.context.set_hovered_group(None);
        self.router.context.set_hovered_label(None);
        self.router.context.set_hovered_link(None);
        self.router.context.set_hovered_chip(None);
        self.sync_pointer_flags();
        self.router.context.model.notify_changed();
    }

    /// Handle pointer leaving the window (`WindowEvent::CursorLeft`): clears passive
    /// terminal, group-header, map-label, and hyperlink hover highlights and restores
    /// `CursorIcon::Default` when no pointer drag is in flight. Returns `true` if any
    /// hover state changed.
    pub fn pointer_leave(&mut self) -> bool {
        if self.pointer.busy() {
            return false;
        }
        let had_hover = self.router.context.model.hovered_id().is_some()
            || self.router.context.hovered_group_id.is_some()
            || self.router.context.hovered_label_id.is_some()
            || self.router.context.hovered_link.is_some()
            || self.router.context.hovered_chip.is_some()
            || self.router.context.cursor != CursorIcon::Default;
        if !had_hover {
            return false;
        }
        self.router.context.model.set_hovered(None);
        self.router.context.set_hovered_group(None);
        self.router.context.set_hovered_label(None);
        self.router.context.set_hovered_link(None);
        self.router.context.set_hovered_chip(None);
        self.router.context.set_cursor(CursorIcon::Default);
        self.sync_pointer_flags();
        self.router.context.model.notify_changed();
        true
    }

    /// Handle pointer cancellation (window blur, capture lost).
    pub fn pointer_cancel(&mut self, event: &PointerEvent) {
        self.router.context.now_ms = event.time_ms.max(self.router.context.now_ms);
        self.router.context.pending_link_click = None;
        self.router.context.pending_overview_pick = None;
        {
            let mut bridge = PointerBridge {
                router: &mut self.router,
                screens: None,
            };
            self.pointer.on_cancel(&mut bridge, event);
        }
        // A strip drag cancelled puts its unit back in its slot.
        self.router.context.pointer_busy = self.pointer.busy();
        self.router.context.strips_due = true;
        self.router
            .context
            .record_layout("pointer gesture cancelled", Source::Input);
        self.router.context.set_hovered_group(None);
        self.router.context.set_hovered_label(None);
        self.router.context.set_hovered_link(None);
        self.sync_pointer_flags();
        self.router.context.model.notify_changed();
    }

    /// Handle a double-click (frames a terminal on its title bar, a group on its
    /// header, or fits all on empty canvas).
    pub fn pointer_double_click(&mut self, event: &PointerEvent) {
        self.router.context.now_ms = event.time_ms.max(self.router.context.now_ms);
        if self.router.context.overview_saved_camera.is_some() {
            return;
        }
        {
            let mut bridge = PointerBridge {
                router: &mut self.router,
                screens: None,
            };
            self.pointer.on_double_click(&mut bridge, event);
        }
        self.sync_pointer_flags();
    }

    /// Handle a pointer press on terminal `id`'s map label (click focuses + frames;
    /// drag moves the terminal).
    pub fn press_label(&mut self, id: &str, event: &PointerEvent) {
        self.router.context.now_ms = event.time_ms.max(self.router.context.now_ms);
        self.router.context.model.close_menu();
        if self.router.context.overview_saved_camera.is_some() && event.button == Some(Button::Left)
        {
            let (uid, is_group, clicked_tid) = self.router.context.overview_unit_for_terminal(id);
            self.router.context.pending_overview_pick =
                Some((uid, is_group, clicked_tid, Point::new(event.x, event.y)));
            self.sync_pointer_flags();
            self.router.context.model.notify_changed();
            return;
        }
        {
            let mut bridge = PointerBridge {
                router: &mut self.router,
                screens: None,
            };
            self.pointer.press_label(&mut bridge, id, event);
        }
        self.sync_pointer_flags();
        self.router.context.model.notify_changed();
    }

    /// Handle a mouse wheel or trackpad scroll event (pans, zooms with a zoom key,
    /// or scrolls the focused terminal).
    ///
    /// While the context menu is open the wheel does nothing, and the menu stays: a
    /// two-finger right-click on a trackpad comes with scroll and magnify events of its
    /// own, so a menu that closed on them closed as it opened (see [`Self::menu_holds_gestures`]).
    pub fn wheel(&mut self, event: &WheelEvent) {
        self.router.context.now_ms = event.time_ms.max(self.router.context.now_ms);
        if self.menu_holds_gestures() {
            return;
        }
        {
            let mut bridge = PointerBridge {
                router: &mut self.router,
                screens: None,
            };
            self.pointer.on_wheel(&mut bridge, event);
        }
        self.sync_pointer_flags();
        self.router.context.model.notify_view_changed(); // the view moved (a terminal scroll or a closed menu counts where it happens)
    }

    /// Handle a trackpad pinch gesture zooming by `factor` about logical screen
    /// point `(screen_x, screen_y)`. Ignored while fullscreen is active.
    pub fn pinch(&mut self, screen_x: f64, screen_y: f64, factor: f64) {
        if self.menu_holds_gestures() || self.router.context.fullscreen.active() {
            return;
        }
        self.router
            .context
            .model
            .camera_mut()
            .zoom_at(Point::new(screen_x, screen_y), factor);
        self.router.context.model.notify_view_changed();
    }

    /// Whether an open context menu takes the trackpad's and wheel's gestures (scroll,
    /// pinch, smart zoom) for itself: they neither move the view nor close the menu, as
    /// with a native menu. A press outside it, `Escape` or a picked row closes it.
    pub fn menu_holds_gestures(&self) -> bool {
        self.router.context.model.menu().is_some()
    }

    /// Evaluate and act on a right-click / context-menu request at logical screen
    /// coordinates `(screen_x, screen_y)` (`WallMenu.js:57-79`).
    pub fn context_menu(&mut self, screen_x: f64, screen_y: f64, mods: Mods) -> ContextDecision {
        let world = self
            .router
            .context
            .model
            .camera()
            .to_world(Point::new(screen_x, screen_y));
        let (target, mouse_reporting, focused) = if let Some(fs_id) =
            self.router.context.fullscreen.id().map(str::to_owned)
        {
            // Solo fullscreen: every click on the canvas (including edge padding) targets the
            // fullscreen terminal body (`WallMenu.js:62-64`).
            let mr = self.router.context.model.accepts_terminal_input(&fs_id)
                && self.router.context.model.mouse_tracking(&fs_id) != MouseTracking::None;
            let foc = self.router.context.model.focused_id() == Some(fs_id.as_str());
            (
                Some(MenuTarget::Terminal {
                    id: fs_id,
                    part: TerminalPart::Body,
                }),
                mr,
                foc,
            )
        } else if let Some(fs_gid) = self.router.context.fullscreen.group_id().map(str::to_owned) {
            // Group fullscreen: hitting a pane targets that terminal; empty padding or divider
            // targets the fullscreen group (`WallMenu.js:66-69`).
            match self.router.context.hit(world) {
                Some(CanvasHit::Terminal { id, part }) => {
                    let tp = match part {
                        HitPart::Body => TerminalPart::Body,
                        HitPart::Title => TerminalPart::Title,
                        HitPart::Edge(_) => TerminalPart::Edge,
                    };
                    let mr = self.router.context.model.accepts_terminal_input(&id)
                        && self.router.context.model.mouse_tracking(&id) != MouseTracking::None;
                    let foc = self.router.context.model.focused_id() == Some(id.as_str());
                    (Some(MenuTarget::Terminal { id, part: tp }), mr, foc)
                }
                _ => (Some(MenuTarget::Group { id: fs_gid }), false, false),
            }
        } else if let Some(label_id) = self.router.context.hit_map_label(screen_x, screen_y) {
            // Zoomed-out map label pill sits above the canvas and targets its terminal's title
            // even when the pill extends over empty canvas (`WallMenu.js:74-75`).
            let mr = self.router.context.model.accepts_terminal_input(&label_id)
                && self.router.context.model.mouse_tracking(&label_id) != MouseTracking::None;
            let foc = self.router.context.model.focused_id() == Some(label_id.as_str());
            (
                Some(MenuTarget::Terminal {
                    id: label_id,
                    part: TerminalPart::Title,
                }),
                mr,
                foc,
            )
        } else {
            let hit = self.router.context.hit(world);
            match &hit {
                Some(CanvasHit::Terminal { id, part }) => {
                    let tp = match part {
                        HitPart::Body => TerminalPart::Body,
                        HitPart::Title => TerminalPart::Title,
                        HitPart::Edge(_) => TerminalPart::Edge,
                    };
                    (
                        Some(MenuTarget::Terminal {
                            id: id.clone(),
                            part: tp,
                        }),
                        self.router.context.model.accepts_terminal_input(id)
                            && self.router.context.model.mouse_tracking(id) != MouseTracking::None,
                        self.router.context.model.focused_id() == Some(id.as_str()),
                    )
                }
                Some(CanvasHit::GroupHeader { group }) => {
                    (Some(MenuTarget::Group { id: group.clone() }), false, false)
                }
                Some(CanvasHit::GroupFrame { group, .. }) => {
                    (Some(MenuTarget::Group { id: group.clone() }), false, false)
                }
                None => (
                    Some(MenuTarget::Canvas { world: Some(world) }),
                    false,
                    false,
                ),
            }
        };
        let decision = menu::context_policy(&ContextEvent {
            shift_key: mods.shift,
            editable: self.router.context.field_focus == FieldFocus::Input,
            chrome: false,
            menu_open: self.router.context.model.menu().is_some(),
            keyboard: false,
            target: target.clone(),
            mouse_reporting,
            focused,
        });
        match decision.verdict {
            Verdict::Ours => {
                if let Some(t) = target {
                    let _ = self
                        .router
                        .context
                        .model
                        .open_menu(t, Point::new(screen_x, screen_y));
                }
            }
            Verdict::Native => {
                if self.router.context.model.menu().is_some() {
                    self.router.context.model.close_menu();
                }
            }
            Verdict::Program => {}
        }
        decision
    }

    // ── Keyboard & clipboard ─────────────────────────────────────────────────

    /// Handle a keyboard press or release (`WallKeys` + `WallPointer::on_key`).
    pub fn key(&mut self, event: &KeyEvent, screens: &dyn ScreenLookup) -> KeyDecision {
        {
            let mut bridge = PointerBridge {
                router: &mut self.router,
                screens: Some(screens),
            };
            self.pointer.on_key(&mut bridge, event);
        }

        // Escape dismisses open wall overlays before reaching terminals.
        if event.pressed
            && event.code == "Escape"
            && !event.mods.ctrl
            && !event.mods.alt
            && !event.mods.meta
        {
            // And "tie wires", armed and not yet used.
            self.router.context.tie_armed = false;
            if self.router.context.model.menu().is_some() {
                self.router.context.model.close_menu();
                return KeyDecision::Chord {
                    command: None,
                    blur_field: false,
                    release_close_hold: true,
                };
            }
            if self.router.context.palette_open {
                self.router.context.palette_open = false;
                self.router.context.model.notify_changed();
                return KeyDecision::Chord {
                    command: None,
                    blur_field: false,
                    release_close_hold: true,
                };
            }
            if self.router.context.overview_exit(true) {
                self.sync_pointer_flags();
                return KeyDecision::Chord {
                    command: None,
                    blur_field: false,
                    release_close_hold: true,
                };
            }
            if self.router.context.model.cancel_resize_take(None) {
                return KeyDecision::Chord {
                    command: None,
                    blur_field: false,
                    release_close_hold: true,
                };
            }
        }

        let decision = {
            let core = &mut self.router.context;
            let focused_id = core.model.focused_id().map(str::to_owned);
            let focused_has_selection = focused_id
                .as_deref()
                .and_then(|id| core.selections.get(id))
                .is_some_and(|s| !s.is_empty());
            let focused_group = focused_id
                .as_deref()
                .and_then(|id| core.groups.group_of(id));
            let ctx = KeyContext {
                menu_open: core.model.menu().is_some(),
                field_focus: core.field_focus,
                fullscreen: core.fullscreen.active(),
                focused_id: focused_id.as_deref(),
                focused_has_selection,
                focused_group: focused_group.as_deref(),
                has_wall_selection: !core.model.selection().is_empty(),
                option_as_alt: core.model.config().option_as_alt,
                selection_clear_on_typing: core.model.config().selection_clear_on_typing,
                down_terminal: None,
            };
            core.pressed_keys.decide(event, &ctx)
        };

        if decision.releases_close_hold() {
            self.router.context.cancel_close_hold();
        }

        match &decision {
            KeyDecision::Chord { command, .. } => {
                if let Some(cmd) = command {
                    match cmd {
                        WallCommand::Verb(argv) => {
                            let _ = self.router.execute(argv.clone());
                        }
                        WallCommand::CycleFocus(dir) => {
                            self.router.context.cycle_focus(dir.step());
                        }
                        WallCommand::CycleGroupFocus(dir) => {
                            self.router.context.cycle_group_focus(dir.step());
                        }
                        WallCommand::StepFocusHistory(dir) => {
                            self.router.context.step_focus_history(dir.step());
                        }
                        WallCommand::Spawn => {
                            let _ = self.router.execute(["wall.spawn"]);
                        }
                        WallCommand::FitAll => {
                            self.router.context.fit_all();
                        }
                        WallCommand::HoldClose(id) => {
                            self.router.context.start_close_hold(id);
                        }
                        WallCommand::OpenMenu => {
                            if let Some(id) =
                                self.router.context.model.focused_id().map(str::to_owned)
                            {
                                let _ = self.router.execute(["wall.menu", "terminal", &id]);
                            } else {
                                let _ = self.router.execute(["wall.menu", "canvas"]);
                            }
                        }
                    }
                }
            }
            KeyDecision::Copy { terminal } => {
                let target = terminal
                    .clone()
                    .or_else(|| self.router.context.model.focused_id().map(str::to_owned));
                if let Some(id) = target {
                    let _ = self.router.context.refresh_selection_text(&id, screens);
                    let _ = self.router.execute(["wall.copy", &id]);
                }
            }
            KeyDecision::Palette => {
                self.router.context.palette_open = !self.router.context.palette_open;
                self.router.context.model.notify_changed();
            }
            KeyDecision::TerminalKey {
                terminal,
                key,
                clear_selection,
                ..
            } => {
                if self.router.context.model.accepts_terminal_input(terminal) {
                    if *clear_selection {
                        self.router.context.clear_text_selection(terminal);
                    }
                    self.router.context.model.push_effect(WallEffect::SendKey {
                        id: terminal.clone(),
                        key: key.clone(),
                    });
                }
            }
            KeyDecision::Pass { .. } => {
                // Native paste chord (`⌘V` on macOS, `Super+V` elsewhere) asks the host
                // for clipboard text when no UI text field has focus.
                let core = &mut self.router.context;
                if event.pressed && core.field_focus == FieldFocus::None && is_paste_chord(event) {
                    if let Some(focused) = core.model.focused_id().map(str::to_owned) {
                        if core.model.accepts_terminal_input(&focused) {
                            core.model
                                .push_effect(WallEffect::ReadClipboard { target: focused });
                        }
                    }
                }
            }
        }
        if !self.pointer.busy() {
            self.router.context.update_hovered_link(event.mods, screens);
        }
        self.sync_pointer_flags();
        // A chord that moved, closed or regrouped is one step. A key a
        // terminal takes (typing) changes no layout: not even compared.
        if matches!(
            decision,
            KeyDecision::Chord {
                command: Some(_),
                ..
            }
        ) {
            self.router
                .context
                .record_layout("key chord", Source::Input);
        }
        decision
    }

    /// Deliver pasted text directly into the focused terminal (e.g. from a window paste event).
    pub fn paste(&mut self, text: &str) {
        let Some(id) = self.router.context.model.focused_id().map(str::to_owned) else {
            return;
        };
        self.deliver_clipboard(&id, text);
    }

    /// Answer a [`WallEffect::ReadClipboard`] request for terminal `target_id`.
    pub fn deliver_clipboard(&mut self, target_id: &str, text: &str) {
        if !self.router.context.model.accepts_terminal_input(target_id) {
            return;
        }
        if text.is_empty() {
            let now = self.router.context.now_ms;
            self.router
                .context
                .model
                .notify("paste: the clipboard holds no text", now);
            return;
        }
        if self.router.context.model.config().selection_clear_on_typing {
            self.router.context.clear_text_selection(target_id);
        }
        self.router
            .context
            .model
            .push_effect(WallEffect::PasteTerminal {
                id: target_id.to_owned(),
                text: text.to_owned(),
            });
    }

    // ── News from terminals & daemon ─────────────────────────────────────────

    /// Notify the wall that a terminal has appeared (either spawned or adopted).
    pub fn terminal_appeared(&mut self, info: TerminalAppeared) -> LandedAs {
        let id = info.id.clone();
        let size = info.durable_size.unwrap_or((info.cols, info.rows));
        let landed = self.router.context.terminal_appeared(info);
        self.router.context.durable_sizes.entry(id).or_insert(size);
        self.sync_pointer_flags();
        self.router
            .context
            .record_layout("a terminal appeared", Source::System("terminals"));
        self.router.context.teams_due = true;
        self.router.context.form_teams();
        landed
    }

    /// Notify the wall that adopting saved terminal `id` failed during boot or reconnect so
    /// surviving mounted siblings in its group subtree do not defer relayout indefinitely.
    pub fn terminal_adopt_failed(&mut self, id: &str) {
        self.router.context.terminal_adopt_failed(id);
        self.sync_pointer_flags();
    }

    /// Notify the wall that terminal `id`'s grid size changed (`EVENT size` / `Repaint`).
    pub fn terminal_resized(&mut self, id: &str, cols: u32, rows: u32) {
        let outcome = self.router.context.terminal_resized(id, cols, rows);
        self.sync_pointer_flags();
        match outcome {
            ResizeOutcome::ConfirmedTake => {
                self.router
                    .context
                    .record_layout("terminal.resize", Source::Input);
            }
            ResizeOutcome::Matched => {
                self.router
                    .context
                    .record_layout("termd answered a size", Source::System("termd"));
            }
            ResizeOutcome::Unsolicited | ResizeOutcome::Ignored => {}
        }
    }

    /// Notify the wall that terminal `id`'s OSC window title changed.
    pub fn terminal_title(&mut self, id: &str, title: impl Into<String>) {
        self.router.context.model.set_terminal_title(id, title);
    }

    /// Notify the wall that terminal `id`'s emulator modes changed (mouse tracking,
    /// alternate screen, bracketed paste, etc.).
    pub fn terminal_modes(&mut self, id: &str, modes: Modes) {
        self.router.context.model.set_terminal_modes(id, modes);
    }

    /// Update terminal `id`'s last non-blank preview line (for palette/sidebar).
    pub fn terminal_preview(&mut self, id: &str, preview: impl Into<String>) {
        self.router.context.model.set_terminal_preview(id, preview);
    }

    /// Notify the wall that terminal `id`'s [`Screen`] was refilled by its emulator.
    ///
    /// Maintains text-selection lifetime ([`TerminalSelection::sync_after_fill`]),
    /// refreshes the terminal's last non-blank preview line when cells changed, and
    /// propagates `screen.title` when the emulator's title changed (covering adopted
    /// terminals whose initial `Repaint` sets `Screen::title`).
    ///
    /// Returns `true` when any wall state changed (selection shifted/cleared,
    /// preview changed, or title changed).
    pub fn terminal_screen_filled(
        &mut self,
        id: &str,
        screen: &Screen,
        delta: ScreenFillDelta<'_>,
    ) -> bool {
        self.router
            .context
            .terminal_screen_filled(id, screen, delta)
    }

    /// Update terminal `id`'s connection lifecycle state ([`PanelConnState`]).
    ///
    /// Leaving `Live` clears text selection, hovered link, and preview while keeping the panel
    /// mounted at its durable position and box size.
    pub fn terminal_conn_state(&mut self, id: &str, state: PanelConnState) -> bool {
        let leaving_live = !state.is_live();
        let changed = self.router.context.terminal_conn_state(id, state);
        if changed {
            let label = if leaving_live {
                "termd disconnected"
            } else {
                "termd reconnected"
            };
            self.router
                .context
                .record_layout(label, Source::System("termd"));
        }
        changed
    }

    /// Atomically apply a confirmed `g3d-termd` 1.10 `EVENT state` snapshot to terminal `id`.
    ///
    /// Applies `role`, `owner`, and `last_writer` strictly before `cols`/`rows` so a simultaneous
    /// demotion + foreign resize never misclassifies the foreign size as our own canvas size.
    pub fn terminal_state_updated(&mut self, id: &str, update: TerminalStateUpdate<'_>) -> bool {
        let mut changed = self.terminal_role(id, update.role);
        changed |= self.terminal_owner(id, update.owner);
        changed |= self.terminal_writer(id, update.last_writer);
        if update.cols > 0 && update.rows > 0 {
            let prev = self
                .router
                .context
                .model
                .terminal(id)
                .map(|t| (t.cols, t.rows, t.durable_size(), t.box_size()));
            self.terminal_resized(id, update.cols, update.rows);
            let next = self
                .router
                .context
                .model
                .terminal(id)
                .map(|t| (t.cols, t.rows, t.durable_size(), t.box_size()));
            changed |= prev != next;
        }
        if let Some(title) = update.title {
            changed |= self.router.context.model.set_terminal_title(id, title);
        }
        if let Some(modes) = update.modes {
            changed |= self.router.context.model.set_terminal_modes(id, modes);
        }
        changed
    }

    /// Update terminal `id`'s subscription ownership role (`Own`, `Attach`, `Watch`) as reported
    /// by `termd`.
    pub fn terminal_role(&mut self, id: &str, role: Role) -> bool {
        let changed = self.router.context.terminal_role(id, role);
        if changed {
            self.router
                .context
                .record_layout("termd changed role", Source::System("termd"));
        }
        changed
    }

    /// Update terminal `id`'s active PTY owner metadata (`EVENT state`).
    pub fn terminal_owner(&mut self, id: &str, owner: Option<OwnerInfo>) -> bool {
        self.router.context.terminal_owner(id, owner)
    }

    /// Update terminal `id`'s most recent interactive writer metadata (`EVENT state`).
    pub fn terminal_writer(&mut self, id: &str, writer: Option<WriterInfo>) -> bool {
        self.router.context.terminal_writer(id, writer)
    }

    /// Notify the wall that a `take` (`if_vacant: true`) request on `id` was refused as actively
    /// owned (`News::TakeRefused`), clearing pending resize asks and opening the symmetric
    /// `"Owned by <device> · Take & resize?"` confirmation when an owner is reported.
    pub fn terminal_take_refused(&mut self, id: &str, owner: Option<OwnerInfo>) -> bool {
        self.terminal_resize_rejected(id, ResizeRejectReason::Owned(owner))
    }

    /// Notify the wall that a resize or `if_vacant` take request on `id` was rejected by
    /// `termd` (`not_owner`, `too_large`, `owned`, or `read_only`), immediately clearing pending
    /// `resize_asks[id]` and recording any durable size rollback in layout history.
    pub fn terminal_resize_rejected(&mut self, id: &str, reason: ResizeRejectReason) -> bool {
        let changed = self.router.context.terminal_resize_rejected(id, reason);
        if changed {
            self.router
                .context
                .record_layout("termd refused a size", Source::System("termd"));
        }
        changed
    }

    /// Take durable PTY ownership of terminal `id` at its durable box size (`terminal.take`).
    /// Pass `force = true` for explicit UI Take clicks (badge click) or `--force`.
    pub fn take_terminal(&mut self, id: &str, force: bool) -> CommandReply {
        if force {
            self.run(["terminal.take", id, "--force"])
        } else {
            self.run(["terminal.take", id])
        }
    }

    /// Release PTY ownership of terminal `id` in-place without closing it (`terminal.release`).
    pub fn release_ownership(&mut self, id: &str) -> CommandReply {
        self.run(["terminal.release", id])
    }

    /// Confirm an active 2-step `"Owned by <device> · Take & resize?"` prompt for terminal `id`,
    /// emitting `TakeTerminal { if_vacant: false }` at the dragged `(cols, rows)`.
    pub fn confirm_resize_take(&mut self, id: &str) -> CommandReply {
        self.router.context.confirm_resize_take(id)
    }

    /// Cancel an active 2-step resize-take confirmation prompt (`None` cancels any terminal).
    pub fn cancel_resize_take(&mut self, id: Option<&str>) -> bool {
        self.router.context.model.cancel_resize_take(id)
    }

    /// Dismiss a non-live (`Ended` or `Lost`) terminal card without sending `kill`, recording
    /// the layout change in history.
    pub fn dismiss_terminal(&mut self, id: &str) -> CommandReply {
        self.run(["terminal.dismiss", id])
    }

    /// Trigger an immediate event-driven reconnect/probe retry on a non-live, non-ended terminal.
    pub fn retry_terminal(&mut self, id: &str) -> CommandReply {
        self.run(["terminal.retry", id])
    }

    /// Attach any bus-addressed remote terminal `<host>/<ns>/<terminal>` (plain shell or agent)
    /// over the wall-owned mux bridge, focusing it if already mounted.
    pub fn attach_terminal(&mut self, remote_id: &str) -> CommandReply {
        self.run(["terminal.attach", remote_id])
    }

    /// Attach a remote terminal nobody at this wall asked for (another host's agent the fleet
    /// just spawned): like [`Wall::attach_terminal`], but it joins the wall where it lands,
    /// leaving focus and the camera alone.
    pub fn auto_attach_terminal(&mut self, remote_id: &str) -> CommandReply {
        let reply = self.attach_terminal(remote_id);
        if let Some((_, pending)) = self
            .router
            .context
            .pending_named_spawns
            .iter_mut()
            .find(|(id, _)| id == remote_id)
        {
            pending.take_focus = false;
        }
        reply
    }

    /// Forget spawn request `request` when the host can't start its terminal (or never got
    /// to ask), so nothing waits for it. `true` when a person had asked for it (worth telling
    /// them it didn't happen).
    pub fn cancel_pending_spawn(&mut self, request: u64) -> bool {
        self.router
            .context
            .take_pending_spawn(request)
            .is_some_and(|p| p.take_focus)
    }

    /// Discard pending spawn metadata keyed by `id` (used when an async named attach fails).
    ///
    /// `true` when a person had asked for it; `false` for a fleet attach
    /// ([`Wall::auto_attach_terminal`]) or nothing pending.
    pub fn cancel_pending_spawn_for(&mut self, id: &str) -> bool {
        // A cleaned-up or failed agent a person started never lands.
        self.router.context.expected_agents.retain(|e| e.id != id);
        let named = &mut self.router.context.pending_named_spawns;
        let asked = named.iter().any(|(k, p)| k == id && p.take_focus);
        named.retain(|(k, _)| k != id);
        asked
    }

    /// Re-key a named pending attach's placement/agent-view metadata onto `fallback_id` when a
    /// remote attach falls back to a local shell wrapper terminal.
    pub fn rekey_pending_spawn(&mut self, id: &str, fallback_id: &str) {
        // An agent a person started lands as its fallback does.
        for e in &mut self.router.context.expected_agents {
            if e.id == id {
                fallback_id.clone_into(&mut e.id);
            }
        }
        if let Some(pos) = self
            .router
            .context
            .pending_named_spawns
            .iter()
            .position(|(k, _)| k == id)
        {
            if let Some((_, pending)) = self.router.context.pending_named_spawns.remove(pos) {
                self.router
                    .context
                    .pending_named_spawns
                    .push_back((fallback_id.to_owned(), pending));
            }
        }
    }

    /// Migrates any legacy `<name>@<host>` shorthand keys in `WallStore` to canonical
    /// `<host>/agents/agent-<name>` keys and refreshes live `Groups` membership (A1 / B7).
    pub fn migrate_legacy_remote_shorthand_ids(&mut self) -> Vec<(String, String)> {
        let migrated = self
            .router
            .context
            .model
            .store_mut()
            .migrate_legacy_remote_shorthand_ids();
        if !migrated.is_empty() {
            self.router.context.groups = Groups::from_map(
                self.router
                    .context
                    .model
                    .store()
                    .groups()
                    .clone()
                    .into_iter()
                    .collect(),
            );
            self.sync_pointer_flags();
        }
        migrated
    }

    /// Converts a legacy local SSH agent panel `old_id` (e.g. `t3` with `attached = "x@host"`)
    /// into canonical remote panel `new_id` (`<host>/<ns>/<session>`) in place: atomically rekeys
    /// every `WallStore` section and live `Groups` membership (preserving spot, group, split leaf,
    /// name, hidden state, and agent views) and unmounts `old_id` without deleting `new_id`'s
    /// saved layout. Idempotent: returns `false` if `old_id` is absent or equals `new_id`.
    pub fn rekey_legacy_ssh_panel(&mut self, old_id: &str, new_id: &str) -> bool {
        let converted = self.router.context.rekey_legacy_ssh_panel(old_id, new_id);
        if converted {
            self.sync_pointer_flags();
            self.router.context.record_layout(
                "converted legacy SSH panel to stream",
                Source::System("terminals"),
            );
        }
        converted
    }

    /// Releases a cleaned-up agent's panel from the canvas, durable store, and any nested group
    /// (including a kept `[exited]` card), collapsing empty groups without killing any process.
    pub fn release_terminal(&mut self, id: &str) -> bool {
        let released = self.router.context.release_terminal(id);
        if released {
            self.sync_pointer_flags();
            self.router
                .context
                .record_layout("an agent was cleaned up", Source::System("terminals"));
        }
        released
    }

    /// Notify the wall that terminal `id` ended or closed on the daemon.
    pub fn terminal_ended(&mut self, id: &str) {
        if self
            .router
            .context
            .model
            .terminal(id)
            .is_some_and(|t| t.conn_state.is_dismissible_ended())
        {
            return;
        }
        self.router.context.terminal_ended(id);
        self.router.context.durable_sizes.remove(id);
        self.sync_pointer_flags();
        self.router
            .context
            .record_layout("a terminal ended", Source::System("terminals"));
    }

    /// Reconcile durable store entries against the daemon's live terminal list on connect.
    /// Call before adopting existing terminals with [`Self::terminal_appeared`] so dead
    /// group members are pruned before surviving groups lay out. Returns the forgotten ids.
    pub fn set_live_terminals<S: AsRef<str>>(&mut self, live_ids: &[S]) -> Vec<String> {
        let gone = self.router.context.set_live_terminals(live_ids);
        for id in &gone {
            self.router.context.durable_sizes.remove(id);
        }
        self.sync_pointer_flags();
        self.router
            .context
            .record_layout("termd's terminals", Source::System("terminals"));
        gone
    }

    /// Record whether the daemon connection is up. Independent of [`Self::set_live_terminals`]
    /// and [`Self::terminal_appeared`]; calling `set_connected(true)` after adopting existing
    /// terminals keeps `WallSnapshot::connected` false until adoption finishes.
    pub fn set_connected(&mut self, connected: bool) {
        self.router.context.model.set_connected(connected);
    }

    /// Record a `WELCOME` handshake from `g3d-termd` (`instance` and advertised `features`).
    pub fn on_termd_welcome<S: AsRef<str>>(&mut self, instance: &str, features: &[S], now_ms: u64) {
        self.router.context.record_termd_now_ms(now_ms);
        self.router
            .context
            .termd
            .on_welcome(instance, features, now_ms);
        self.router.context.model.notify_changed();
    }

    /// Ingest a `termd` status document pushed by the daemon.
    pub fn on_termd_status(&mut self, value: Value, now_ms: u64) -> Result<(), String> {
        self.router.context.record_termd_now_ms(now_ms);
        self.router.context.termd.on_status_json(value, now_ms)?;
        self.router.context.model.notify_changed();
        Ok(())
    }

    /// Notify that the `termd` status connection dropped (`Restarting` or clean `Absent`).
    pub fn on_termd_disconnected(&mut self, planned_restart: bool, now_ms: u64) {
        self.router.context.record_termd_now_ms(now_ms);
        self.router
            .context
            .termd
            .on_disconnected(planned_restart, now_ms);
        self.router.context.model.notify_changed();
    }

    /// Notify that the `termd` connection ended for good: `Lost` at once, saying which way
    /// it left, when the namespace left on purpose with shells in it (its last status
    /// document said so: [`Self::on_termd_status`] comes first), else as
    /// [`Self::on_termd_disconnected`] ([`TermdStatus::on_gone`]).
    pub fn on_termd_gone(&mut self, now_ms: u64) {
        self.router.context.record_termd_now_ms(now_ms);
        self.router.context.termd.on_gone(now_ms);
        self.router.context.model.notify_changed();
    }

    /// Notify that nothing listens on the namespace socket (`Absent`, or `Lost` if live shells vanished).
    pub fn on_termd_socket_absent(&mut self, now_ms: u64) {
        self.router.context.record_termd_now_ms(now_ms);
        self.router.context.termd.on_socket_absent(now_ms);
        self.router.context.model.notify_changed();
    }

    /// Notify that the holder accepted the socket while waiting for a brain (`Restarting`).
    pub fn on_termd_holder_waiting(&mut self, now_ms: u64) {
        self.router.context.record_termd_now_ms(now_ms);
        self.router.context.termd.on_holder_waiting(now_ms);
        self.router.context.model.notify_changed();
    }

    /// Notify that the holder reported `brain_failed` (`Failed`).
    pub fn on_termd_brain_failed(&mut self, now_ms: u64) {
        self.router.context.record_termd_now_ms(now_ms);
        self.router.context.termd.on_brain_failed(now_ms);
        self.router.context.model.notify_changed();
    }

    /// Notify that the daemon socket path is unreachable or inaccessible (`Unreachable`).
    pub fn on_termd_socket_unreachable(&mut self, now_ms: u64) {
        self.router.context.record_termd_now_ms(now_ms);
        self.router.context.termd.on_socket_unreachable(now_ms);
        self.router.context.model.notify_changed();
    }

    /// Dismiss any sticky `termd lost` notice banner. Returns `true` if one was active.
    pub fn dismiss_termd_lost(&mut self) -> bool {
        let dismissed = self.router.context.termd.dismiss_lost();
        if dismissed {
            self.router.context.model.notify_changed();
        }
        dismissed
    }

    /// Update the rmuxai agent bus snapshot.
    pub fn set_bus_snapshot(
        &mut self,
        snapshot: Option<AgentsSnapshot>,
        reason: impl Into<String>,
    ) {
        let reason = reason.into();
        // If only `work` changed (e.g. a tasks/decisions update or stale flip) and the
        // agents/hosts/reason are identical, update `work` in place without re-forming
        // teams or bumping `bus_gen`.
        if let (Some(prev), Some(next)) = (&mut self.router.context.bus, &snapshot) {
            if prev.host == next.host
                && prev.agents == next.agents
                && prev.dirs == next.dirs
                && prev.unreachable_hosts == next.unreachable_hosts
                && self.router.context.bus_reason == reason
            {
                prev.gen = next.gen;
                if prev.work != next.work {
                    prev.work = next.work.clone();
                    self.router.context.work_gen += 1;
                    self.router.context.model.notify_changed();
                }
                return;
            }
        }
        self.router.context.bus = snapshot;
        self.router.context.rebuild_bus_index();
        self.router.context.bus_gen += 1;
        self.router.context.work_gen += 1;
        self.router.context.bus_reason = reason;
        self.router.context.model.notify_changed();
        self.router.context.teams_due = true;
        self.router.context.form_teams();
    }

    /// Update only the fleet work (`tasks` / `decisions`) on the current bus snapshot
    /// without re-forming teams or bumping `bus_gen`. Returns `true` iff `work` changed.
    pub fn set_fleet_work(&mut self, work: crate::fleet::FleetWork) -> bool {
        let Some(bus) = self.router.context.bus.as_mut() else {
            return false;
        };
        if bus.work == work {
            return false;
        }
        bus.work = work;
        self.router.context.work_gen += 1;
        self.router.context.model.notify_changed();
        true
    }

    /// Monotonic counter bumped whenever the bus snapshot or stale state changes.
    pub fn bus_gen(&self) -> u64 {
        self.router.context.bus_gen
    }

    /// Monotonic counter bumped whenever fleet work (`tasks` / `decisions` / `stale`) is assigned
    /// or updated, including in-place `set_fleet_work` updates that intentionally leave `bus_gen`
    /// unchanged.
    pub fn work_gen(&self) -> u64 {
        self.router.context.work_gen
    }

    /// Record a message `from` sent `to` (agents or terminals, as `wall.graph.message`
    /// takes them), seen by the host: `at` is when its source says it was sent, and
    /// `arrived_ms` the host's clock when it arrived live (it travels its edge from
    /// then, [`crate::graph::flight_state`]), `None` for one read from a backlog.
    /// The clock is the caller's to give: a wall that has gone idle has not ticked,
    /// and its own clock may be minutes behind. The edge's count.
    pub fn note_message(
        &mut self,
        from: &str,
        to: &str,
        text: &str,
        at: Option<&str>,
        arrived_ms: Option<f64>,
    ) -> u32 {
        if let Some(now) = arrived_ms {
            self.set_now_ms(now);
        }
        let c = &mut self.router.context;
        let (f, t) = (c.graph_node_id(from), c.graph_node_id(to));
        if f.is_empty() || t.is_empty() || f == t {
            return 0;
        }
        let arrived = arrived_ms.map(|_| c.now_ms);
        let n = c.graph.note_message(&f, &t, text, at, arrived);
        c.graph_gen += 1;
        c.model.notify_view_changed();
        n
    }

    /// What the wall has focused, as the agent bus is told (`wall.focus.publish`): the
    /// agent a focused terminal shows, else the terminal, else nothing.
    pub fn focus_target(&self) -> crate::focus_publish::FocusTarget {
        use crate::focus_publish::FocusTarget;
        let c = &self.router.context;
        match c.model.focused_id() {
            None => FocusTarget::Nothing,
            Some(id) => match c.title_parts(id).1 {
                Some(agent) => FocusTarget::Agent(agent),
                None => FocusTarget::for_terminal(id),
            },
        }
    }

    /// Bumped each time publishing is set (`focusPublish` or `focusForBot`), from any path.
    pub fn focus_epoch(&self) -> u64 {
        self.router.context.focus_epoch
    }

    /// Say what the host last published of the focus and how it went (`wall.focus.publish`).
    pub fn set_focus_report(&mut self, report: Option<String>) {
        self.router.context.focus_report = report;
    }

    /// The clip under world point `at`, as a canvas menu lists it.
    pub fn clip_menu_at(&self, at: Point) -> Option<crate::menu::MenuClip> {
        let c = &self.router.context;
        if !c.clips_drawn() {
            return None;
        }
        let id = crate::clips::clip_at(c.model.store().clips(), at, c.drawn_wires.1)?;
        let clip = c.model.store().clips().get(&id)?;
        Some(crate::menu::MenuClip {
            id,
            pinned: clip.pinned,
            wires: clip
                .strands
                .iter()
                .map(|p| (p.a.clone(), p.b.clone()))
                .collect(),
        })
    }

    /// Whether the wall draws the graph's edges (`wall.graph show|hide`).
    pub fn graph_shown(&self) -> bool {
        self.router.context.graph.shown
    }

    /// Who is related to whom, now (`wall.graph`).
    pub fn graph_view(&self) -> crate::graph::GraphView {
        self.router.context.graph_view()
    }

    /// Say how this wall was started (live or compiled, its tree, build and log), which
    /// lets it offer a switch (`wall.mode`, the topbar's mode button).
    pub fn set_run_mode(&mut self, info: crate::run_mode::RunModeInfo) {
        self.router.context.run_mode.info = Some(info);
        self.router.context.model.notify_changed();
    }

    /// How the wall is running, and a switch under way.
    pub fn run_mode(&self) -> &crate::run_mode::RunModeState {
        &self.router.context.run_mode
    }

    /// Say that the host's fleet feed is down (`Some`, with since when) or up again (`None`).
    /// While it is down the snapshot from [`Self::set_bus_snapshot`] is the fleet as it last
    /// was, and the sidebar and `wall.bus` say so ([`crate::sidebar::BusStale`]) instead of
    /// showing a frozen list as live. Returns whether anything changed.
    pub fn set_bus_stale(&mut self, stale: Option<crate::sidebar::BusStale>) -> bool {
        if self.router.context.bus_stale == stale {
            return false;
        }
        self.router.context.bus_stale = stale;
        self.router.context.bus_gen += 1;
        self.router.context.model.notify_changed();
        true
    }

    /// The feed's outage, while it is down ([`Self::set_bus_stale`]).
    pub fn bus_stale(&self) -> Option<&crate::sidebar::BusStale> {
        self.router.context.bus_stale.as_ref()
    }

    /// Record whether the local `agents` extra `termd` namespace is currently connected
    /// (`--wall-extra-ns agents`), so `wall.attach` prefers direct local subscription (`gx-<name>`)
    /// over spawning an `agent attach` shell wrapper.
    pub fn set_agents_extra_connected(&mut self, connected: bool) {
        self.router.context.agents_extra_connected = connected;
    }

    /// Whether the local `agents` extra `termd` namespace is marked connected.
    pub fn agents_extra_connected(&self) -> bool {
        self.router.context.agents_extra_connected
    }

    /// Name the `agent` binary a `wall.attach` terminal runs: the one the host's own fleet
    /// feed runs, so the agents the wall lists and the ones it attaches come from one CLI.
    /// `None` (or a bare name the host could not resolve) leaves the terminal to look
    /// `agent` up on its own PATH, then its login shell's.
    pub fn set_agent_program(&mut self, program: Option<String>) {
        self.router.context.agent_program = program.filter(|p| !p.is_empty());
    }

    /// The binary [`Self::set_agent_program`] named, if any.
    pub fn agent_program(&self) -> Option<&str> {
        self.router.context.agent_program.as_deref()
    }

    // ── Verbs ────────────────────────────────────────────────────────────────

    /// Execute a verb line or argv through the command router (as the CLI,
    /// palette, menus, and panels all do).
    pub fn run<'a, I: Into<CommandInput<'a>>>(&mut self, cmd: I) -> CommandReply {
        let input: CommandInput<'a> = cmd.into();
        let what = match &input {
            CommandInput::Line(line) => line.trim().to_owned(),
            CommandInput::OwnedLine(line) => line.trim().to_owned(),
            CommandInput::Argv(argv) => argv.join(" "),
        };
        let reply = self.router.execute(input);
        self.sync_pointer_flags();
        // The history's own verbs settle what they apply themselves.
        if !(what.starts_with("wall.undo")
            || what.starts_with("wall.redo")
            || what.starts_with("wall.history"))
        {
            self.router.context.record_layout(&what, Source::Verb);
        }
        self.router.context.form_teams();
        reply
    }

    /// Execute a compound sequence of verb lines as one logical verb labelled
    /// `what`, recording the combined layout delta once at the end.
    pub fn run_batch(&mut self, what: &str, cmds: &[&str]) -> Vec<CommandReply> {
        let mut replies = Vec::with_capacity(cmds.len());
        for cmd in cmds {
            replies.push(self.router.execute(CommandInput::Line(cmd)));
        }
        self.sync_pointer_flags();
        if !(what.starts_with("wall.undo")
            || what.starts_with("wall.redo")
            || what.starts_with("wall.history"))
        {
            self.router.context.record_layout(what, Source::Verb);
        }
        self.router.context.form_teams();
        replies
    }

    /// Execute a verb line or argv with live screen access (refreshing active
    /// text selections before `wall.copy` reads them).
    pub fn run_with_screens<'a, I: Into<CommandInput<'a>>>(
        &mut self,
        cmd: I,
        screens: &dyn ScreenLookup,
    ) -> CommandReply {
        self.router.context.refresh_all_selection_texts(screens);
        self.run(cmd)
    }

    /// The wall, with the verbs run through it a person's (the host's
    /// palette, menus and panels), even during an agent's history burst.
    /// Dropping it ends that, a panic's unwind included.
    pub fn as_person(&mut self) -> AsPerson<'_> {
        self.router.context.person_input = true;
        AsPerson { wall: self }
    }

    /// Keep a layout history ([`crate::history`]): from now on each verb,
    /// gesture and chord that changes the layout is one step of it, and
    /// `wall.undo` / `wall.redo` / `wall.history` use it.
    pub fn set_history(&mut self, history: Box<dyn LayoutHistory>) {
        let core = &mut self.router.context;
        core.history = Some(history);
        core.record_layout("the wall as it was", Source::System("start"));
    }

    /// All registered verbs and their metadata (feeds the Help panel).
    pub fn list_commands(&self) -> Vec<CommandMeta> {
        self.router.list_commands()
    }

    // ── Effects & frame description ──────────────────────────────────────────

    /// Drain every pending host side effect emitted since the last drain.
    pub fn drain_effects(&mut self) -> Vec<WallEffect> {
        self.router.context.model.drain_effects()
    }

    /// Build the plain-data [`WallFrame`] describing everything to draw this frame.
    pub fn frame(&mut self) -> WallFrame {
        let drop_preview = self.pointer.drop_preview();
        let gliding = self.pointer.gliding();
        self.router.context.build_frame(drop_preview, gliding)
    }

    // ── Read-only inspection & UI state ──────────────────────────────────────

    pub fn camera(&self) -> &WallCamera {
        self.router.context.model.camera()
    }

    pub fn config(&self) -> &WallConfig {
        self.router.context.model.config()
    }

    pub fn store(&self) -> &WallStore {
        self.router.context.model.store()
    }

    pub fn model(&self) -> &WallModel {
        &self.router.context.model
    }

    pub fn groups(&self) -> &Groups {
        &self.router.context.groups
    }

    pub fn fullscreen(&self) -> &WallFullscreen {
        &self.router.context.fullscreen
    }

    pub fn pointer(&self) -> &WallPointer {
        &self.pointer
    }

    pub fn termd(&self) -> &TermdStatus {
        &self.router.context.termd
    }

    /// Host platform conventions configured on this wall (`Platform::Mac` or `Platform::Other`).
    pub fn platform(&self) -> Platform {
        self.router.context.platform
    }

    /// Latest rmuxai agent bus snapshot set via [`Self::set_bus_snapshot`], if any.
    pub fn bus_snapshot(&self) -> Option<&AgentsSnapshot> {
        self.router.context.bus.as_ref()
    }

    /// Projected fleet work (`tasks` and `decisions`) from the latest bus snapshot, if any.
    pub fn fleet_work(&self) -> Option<&crate::fleet::FleetWork> {
        self.router.context.bus.as_ref().map(|s| &s.work)
    }

    /// Current docked Fleet panel state (`wall.fleet.open <tab> [id]`).
    pub fn fleet_panel(&self) -> &crate::fleet::FleetPanelState {
        &self.router.context.fleet_panel
    }

    /// Open the docked Fleet panel on `tab`, optionally selecting `selected`.
    pub fn open_fleet_panel(&mut self, tab: crate::fleet::FleetTab, selected: Option<String>) {
        self.router.context.fleet_panel = crate::fleet::FleetPanelState {
            open: true,
            tab,
            selected,
        };
        self.router
            .context
            .model
            .set_fleet_panel(crate::store::FleetPanelPlacementPatch {
                open: Some(true),
                tab: Some(tab),
                ..crate::store::FleetPanelPlacementPatch::default()
            });
    }

    /// Latest plain-data per-tab contents for the docked Fleet panel.
    pub fn fleet_data(&self) -> &crate::fleet::FleetPanelData {
        &self.router.context.fleet_data
    }

    /// Monotonic counter bumped whenever [`Self::fleet_data`] changes.
    pub fn fleet_data_gen(&self) -> u64 {
        self.router.context.fleet_data_gen
    }

    /// Replace the docked Fleet panel's per-tab plain data (preserving any transient
    /// `last_action_output` or `prune_preview` unless the incoming data sets one). Returns `true`
    /// iff changed.
    pub fn set_fleet_data(&mut self, mut data: crate::fleet::FleetPanelData) -> bool {
        if data.last_action_output.is_none() {
            data.last_action_output = self.router.context.fleet_data.last_action_output.clone();
        }
        if data.prune_preview.is_none() {
            data.prune_preview = self.router.context.fleet_data.prune_preview.clone();
        }
        if self.router.context.fleet_data == data {
            return false;
        }
        let roster_changed = self.router.context.fleet_data.roster != data.roster;
        self.router.context.fleet_data = data;
        // An open new-agent form follows the rosters: a suggestion the bus took, a model a
        // host dropped.
        if roster_changed {
            let roster = self
                .router
                .context
                .fleet_data
                .roster
                .clone()
                .unwrap_or_default();
            if let Some(form) = self.router.context.model.menu_agent_form_mut() {
                form.refresh(&roster);
            }
        }
        self.router.context.fleet_data_gen = self.router.context.fleet_data_gen.wrapping_add(1);
        self.router.context.model.notify_changed();
        true
    }

    /// Record the latest `wall.fleet.prune <days> --dry-run` preview on `fleet_data`.
    pub fn set_fleet_prune_preview(
        &mut self,
        preview: Option<crate::fleet::FleetPrunePreview>,
    ) -> bool {
        if self.router.context.fleet_data.prune_preview == preview {
            return false;
        }
        self.router.context.fleet_data.prune_preview = preview;
        self.router.context.fleet_data_gen = self.router.context.fleet_data_gen.wrapping_add(1);
        self.router.context.model.notify_changed();
        true
    }

    /// Record concise output from the latest Fleet action verb (`wall.agent.*`, `wall.task.*`,
    /// `wall.decision.*`, `wall.friction.*`) so the docked Fleet panel can display it.
    pub fn set_fleet_action_output(&mut self, output: Option<String>) {
        if self.router.context.fleet_data.last_action_output != output {
            self.router.context.fleet_data.last_action_output = output;
            self.router.context.fleet_data_gen = self.router.context.fleet_data_gen.wrapping_add(1);
            self.router.context.model.notify_changed();
        }
    }

    /// Whether a team's header was on screen at the last frame: where its
    /// chips show the fleet's tasks, so the tasks are wanted. A team scrolled
    /// off screen, or not drawn (fullscreen), does not keep them wanted.
    pub fn has_team_chips(&self) -> bool {
        self.router.context.team_chips_on_screen
    }

    /// Diagnostic reason paired with [`Self::bus_snapshot`] when rmuxai is unavailable.
    pub fn bus_reason(&self) -> &str {
        &self.router.context.bus_reason
    }

    /// Projected [`crate::sidebar::BusSnapshot`] ready for the sidebar and command palette panels.
    pub fn sidebar_bus_snapshot(&self) -> crate::sidebar::BusSnapshot {
        let Some(snap) = self.router.context.bus.as_ref() else {
            return crate::sidebar::BusSnapshot {
                host: String::new(),
                reason: self.router.context.bus_reason.clone(),
                agents: Vec::new(),
                unreachable_hosts: Vec::new(),
                stale: None,
            };
        };
        crate::sidebar::BusSnapshot {
            host: snap.host.clone().unwrap_or_default(),
            reason: self.router.context.bus_reason.clone(),
            stale: self.router.context.bus_stale.clone(),
            unreachable_hosts: snap.unreachable_hosts.clone(),
            agents: snap
                .agents
                .iter()
                .map(|a| crate::sidebar::BusAgentInput {
                    name: a.name.clone(),
                    host: a.host.clone().unwrap_or_default(),
                    live: a.live,
                    status: if !a.host_reachable {
                        "offline".to_owned()
                    } else {
                        a.status.clone().unwrap_or_default()
                    },
                    end_reason: a.end_reason.clone().unwrap_or_default(),
                    attached: a.attached,
                    detail: a
                        .detail
                        .clone()
                        .filter(|d| !d.is_empty())
                        .or_else(|| (!a.host_reachable).then(|| a.host_error.clone()).flatten())
                        .unwrap_or_default(),
                    cwd: a.cwd.clone().unwrap_or_default(),
                    backend: a.backend.clone(),
                    model: a.model.clone().unwrap_or_default(),
                    tool: a.tool.clone().unwrap_or_default(),
                    offers: a.offers.clone(),
                })
                .collect(),
        }
    }

    /// Whether terminal `id`'s Agent View scroll list is currently pinned to its live tail
    /// (`wall.agent.follow`; defaults to `true`).
    pub fn agent_stick_bottom(&self, id: &str) -> bool {
        self.router
            .context
            .agent_stick_bottom
            .get(id)
            .copied()
            .unwrap_or(true)
    }

    pub fn cursor(&self) -> CursorIcon {
        self.router.context.cursor
    }

    pub fn focused_id(&self) -> Option<&str> {
        self.router.context.model.focused_id()
    }

    pub fn hovered_id(&self) -> Option<&str> {
        self.router.context.model.hovered_id()
    }

    /// Currently hovered group header ID, if any.
    pub fn hovered_group_id(&self) -> Option<&str> {
        self.router.context.hovered_group_id.as_deref()
    }

    pub fn selection(&self) -> &[String] {
        self.router.context.model.selection()
    }

    pub fn terminal(&self, id: &str) -> Option<&TerminalEntry> {
        self.router.context.model.terminal(id)
    }

    pub fn terminal_rect(&self, id: &str) -> Option<Rect> {
        self.router.context.model.terminal_rect(id)
    }

    pub fn window_rect(&self, id: &str) -> Option<Rect> {
        self.router.context.window_rect(id)
    }

    pub fn terminal_selection(&self, id: &str) -> Option<&TerminalSelection> {
        self.router.context.selections.get(id)
    }

    /// Read terminal `id`'s currently selected text directly against live `screens`.
    pub fn selection_text(&self, id: &str, screens: &dyn ScreenLookup) -> String {
        let Some(sel) = self.router.context.selections.get(id) else {
            return String::new();
        };
        if sel.is_empty() {
            return String::new();
        }
        screens.screen(id).map(|s| sel.text(s)).unwrap_or_else(|| {
            self.router
                .context
                .selection_text_cache
                .get(id)
                .cloned()
                .unwrap_or_default()
        })
    }

    pub fn name_of(&self, id: &str) -> String {
        self.router.context.model.name_of(id)
    }

    pub fn title_of(&self, id: &str) -> String {
        self.router.context.title_of(id)
    }

    pub fn menu(&self) -> Option<&OpenMenu> {
        self.router.context.model.menu()
    }

    /// Whether the bus starts agents for this wall: it serves a roster (`wall.agent.new`).
    pub fn starts_agents(&self) -> bool {
        self.router
            .context
            .fleet_data
            .roster
            .as_ref()
            .is_some_and(|r| !r.is_empty())
    }

    /// The open menu's new-agent form as menu rows, when it shows one.
    pub fn agent_form_items(&self) -> Option<Vec<crate::menu::MenuItem>> {
        let ctx = &self.router.context;
        let form = ctx.model.menu()?.agent_form.as_ref()?;
        let roster = ctx.fleet_data.roster.as_deref().unwrap_or_default();
        Some(form.menu_items(roster, &ctx.own_host()))
    }

    /// Forget every agent a person started that hasn't arrived: the bus went down, so no
    /// start in flight will be answered or its agent announced.
    pub fn drop_expected_agents(&mut self) {
        let ctx = &mut self.router.context;
        let dropped = std::mem::take(&mut ctx.expected_agents);
        let why = "the bus went down before it started";
        for e in &dropped {
            let name = crate::names::agent_of_terminal_id(&e.id).unwrap_or_else(|| e.id.clone());
            let now = ctx.now_ms;
            ctx.model.notify(format!("new agent {name}: {why}"), now);
        }
        if let Some(mut form) = dropped.into_iter().rev().find_map(|e| e.form) {
            form.error = Some(why.to_owned());
            ctx.refused_agent_form = Some(form);
        }
    }

    /// Whether an agent a person started is still on its way: the fleet feed stays on to
    /// announce it, whatever else shows the fleet.
    pub fn expects_agents(&self) -> bool {
        !self.router.context.expected_agents.is_empty()
    }

    /// The bus refused to start agent `name` on `host` (`""`: this wall's): it lands nowhere,
    /// and the person reads why.
    pub fn agent_spawn_failed(&mut self, name: &str, host: &str, error: &str) {
        let ctx = &mut self.router.context;
        let own_host = ctx.own_host();
        let on = if host.is_empty() {
            own_host.as_str()
        } else {
            host
        };
        if let Some(id) = crate::new_agent::agent_terminal_id(name, on, &own_host) {
            if let Some(pos) = ctx.expected_agents.iter().position(|e| e.id == id) {
                let expected = ctx.expected_agents.remove(pos);
                if let Some(mut form) = expected.form {
                    form.error = Some(error.to_owned());
                    ctx.refused_agent_form = Some(form);
                }
            }
        }
        let now = ctx.now_ms;
        ctx.model.notify(format!("new agent {name}: {error}"), now);
    }

    /// The UI kit's gallery page while it shows (`wall.kit`).
    pub fn kit_gallery(&self) -> Option<&str> {
        self.router.context.kit_gallery.as_deref()
    }

    /// What the shell shows (`wall.view*`).
    pub fn shell_state(&self) -> &crate::views::ShellState {
        self.router.context.model.store().shell()
    }

    /// The fleet tab whose data shows: the shell's open view's while the `uiShell` setting is
    /// on and it shows one, else the Fleet panel's while it is open. The agents feed reads
    /// that tab's slice.
    pub fn fleet_tab_shown(&self) -> Option<crate::fleet::FleetTab> {
        let ctx = &self.router.context;
        let from_shell = ctx
            .model
            .config()
            .ui_shell
            .then(|| ctx.model.store().shell().view)
            .flatten()
            .and_then(crate::views::ShellView::fleet_tab);
        let panel = &ctx.fleet_panel;
        from_shell.or_else(|| panel.open.then_some(panel.tab))
    }

    /// The task or decision whose detail page is showing (the shell's, else the Fleet
    /// panel's selection), so its full record is read (`task show`, `decide show`).
    pub fn work_item_shown(&self) -> Option<(crate::fleet::FleetTab, &str)> {
        use crate::fleet::FleetTab;
        use crate::views::ShellView;
        let ctx = &self.router.context;
        let shell = ctx.model.store().shell();
        let from_shell = ctx
            .model
            .config()
            .ui_shell
            .then_some(())
            .and(shell.detail.as_deref())
            .and_then(|id| match shell.view {
                Some(ShellView::Tasks) => Some((FleetTab::Tasks, id)),
                Some(ShellView::Decisions) => Some((FleetTab::Decisions, id)),
                _ => None,
            });
        let panel = &ctx.fleet_panel;
        from_shell.or_else(|| {
            panel
                .open
                .then_some(())
                .and(panel.selected.as_deref())
                .filter(|_| panel.tab.shows_work())
                .map(|id| (panel.tab, id))
        })
    }

    /// The shell, built from the wall's state, while the `uiShell` setting is on.
    pub fn shell(&self) -> Option<ui_kit::Shell> {
        let ctx = &self.router.context;
        if !ctx.model.config().ui_shell {
            return None;
        }
        let bus = self.sidebar_bus_snapshot();
        let snap = self.snapshot();
        let terminals: Vec<crate::views::ShellTerminal> = snap
            .terminals
            .iter()
            .map(|t| crate::views::ShellTerminal {
                id: t.id.clone(),
                name: t.name.clone(),
                group: t.group.clone(),
                hidden: t.hidden,
                attached: t.attached.clone(),
            })
            .collect();
        let groups: std::collections::HashMap<String, String> = snap
            .groups
            .iter()
            .map(|g| (g.id.clone(), g.name.clone()))
            .collect();
        let chip = crate::status::chip_look(&ctx.termd);
        let termd_tone = match chip.tone {
            crate::status::StatusTone::Ok => ui_kit::Tone::Ok,
            crate::status::StatusTone::Muted => ui_kit::Tone::Idle,
            crate::status::StatusTone::Amber => ui_kit::Tone::Warn,
            crate::status::StatusTone::Red => ui_kit::Tone::Error,
        };
        let known = self.fleet_work().filter(|w| w.known);
        let store = ctx.model.store();
        let desktops = self.desktops_view();
        let input = crate::views::ShellInput {
            state: store.shell(),
            bus: &bus,
            terminals: &terminals,
            groups: &groups,
            desktops: Some(&desktops),
            focused: snap.focused_id.as_deref(),
            termd: (termd_tone, chip.text),
            mode: ctx.run_mode.button(),
            restart: ctx.run_mode.restart_button(),
            open_tasks: known.map(|w| w.open_tasks().len()),
            open_decisions: known.map(|w| w.open_decisions().len()),
            work: known,
            work_data: self.fleet_data(),
            settings_open: store.settings_panel().open,
            help_open: store.help_panel().open,
        };
        Some(crate::views::shell(&input))
    }

    pub fn notice(&self) -> Option<&str> {
        self.router.context.model.notice()
    }

    /// Current daemon outage / compatibility notice computed via [`crate::status::notice_for`].
    pub fn status_notice(&self) -> Option<StatusNotice> {
        self.router.context.status_notice()
    }

    pub fn palette_open(&self) -> bool {
        self.router.context.palette_open
    }

    pub fn set_palette_open(&mut self, open: bool) {
        if self.router.context.palette_open != open {
            self.router.context.palette_open = open;
            self.router.context.model.notify_changed();
        }
    }

    /// Tell the wall whether an egui text field or panel control currently holds keyboard focus.
    pub fn set_field_focus(&mut self, focus: FieldFocus) {
        self.router.context.field_focus = focus;
    }

    /// Set terminal `id`'s visual scale factor (`> 0`).
    pub fn set_terminal_scale(&mut self, id: &str, scale: f64) -> bool {
        self.router.context.model.set_terminal_scale(id, scale)
    }

    /// Hit-test world point `world` against terminals, dividers, and group headers.
    pub fn hit(&self, world: Point) -> Option<CanvasHit> {
        self.router.context.hit(world)
    }

    /// Apply live-reloaded config-file knob changes (`t120`), running all knob side
    /// effects (team re-formation, group relayout, fullscreen refit, focus publish epoch, and
    /// pointer flags) immediately. Returns the canonical knob keys whose active value changed.
    pub fn apply_live_config_delta(
        &mut self,
        delta: &crate::live_config::WallConfigDelta,
    ) -> Vec<String> {
        let changed = self.router.context.model.apply_live_config_delta(delta);
        if changed.is_empty() {
            return changed;
        }
        for key in &changed {
            self.router.context.apply_config_side_effects(key);
        }
        self.sync_pointer_flags();
        self.router.context.form_teams();
        // A knob the rows hang on (the gap, strips back on) lays them out now, as
        // the same change through `wall.config` does.
        if self.router.context.strips_due {
            self.router
                .context
                .record_layout("the config changed", Source::System("config"));
        }
        changed
    }

    /// Immutable state snapshot for egui chrome panels (`WallModel::snapshot` shape,
    /// reflecting live fullscreen state and group state from [`Groups`]).
    pub fn snapshot(&self) -> WallSnapshot {
        let core = &self.router.context;
        let mut snap = core.model.snapshot();
        snap.fullscreen = core.fullscreen.target().map(str::to_owned);
        for t in &mut snap.terminals {
            t.group = core.groups.group_of(&t.id);
        }
        snap.groups = core
            .groups
            .ids()
            .into_iter()
            .filter_map(|gid| {
                let g = core.groups.group(&gid)?;
                let name = core
                    .groups
                    .name_of(&gid, &|id| core.model.shown_name(id))
                    .ok()?;
                Some(GroupSnapshot {
                    id: gid,
                    name,
                    named: !g.name.is_empty(),
                    layout: g.layout,
                    columns: g.columns as u32,
                    gap: g.gap,
                    bars: g.split.as_ref().map(|s| s.bars),
                    members: g
                        .members
                        .iter()
                        .filter(|id| core.model.terminal(id).is_some())
                        .cloned()
                        .collect(),
                })
            })
            .collect();
        snap
    }
}

/// Format a zoom key chord using [`chord::zoom_wheel_label`] for UI displays.
pub fn zoom_wheel_label(platform: Platform, zoom_keys: &str) -> Result<String, String> {
    chord::zoom_wheel_label(platform, zoom_keys)
}

/// Re-export [`keymap::help_sections`] helper convenience for panels.
pub fn help_sections(
    platform: Platform,
    zoom_keys: &str,
    verbs: &[CommandMeta],
) -> Result<Vec<keymap::HelpGroup>, String> {
    let help_verbs: Vec<keymap::HelpVerb<'_>> = verbs
        .iter()
        .map(|v| keymap::HelpVerb {
            name: &v.name,
            usage: &v.usage,
            description: &v.description,
        })
        .collect();
    keymap::help_sections(platform, zoom_keys, &help_verbs)
}

/// [`Wall::as_person`]'s guard: the wall, its verbs a person's until dropped.
pub struct AsPerson<'a> {
    wall: &'a mut Wall,
}

impl std::ops::Deref for AsPerson<'_> {
    type Target = Wall;
    fn deref(&self) -> &Wall {
        self.wall
    }
}

impl std::ops::DerefMut for AsPerson<'_> {
    fn deref_mut(&mut self) -> &mut Wall {
        self.wall
    }
}

impl Drop for AsPerson<'_> {
    fn drop(&mut self) {
        self.wall.router.context.person_input = false;
    }
}
