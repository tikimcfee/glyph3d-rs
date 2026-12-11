//! Fullscreen and maximize (first ported from `wall/WallFullscreen.js`),
//! with no DOM or CSS backdrop.
//!
//! **Fullscreen** (`⌘↵`, `wall.fullscreen`) is always one terminal: the
//! focused one ([`FullscreenMode::Single`]). **Maximize** (`⌘⇧↵`, `⌘F`,
//! `wall.maximize`; 2026-12-11) is the focused terminal's column: its stack,
//! or its shown tab ([`FullscreenMode::Group`]); a terminal in no column
//! maximizes alone, as a [`FullscreenMode::Single`] whose `solo_override`
//! is `false`. Fullscreen entered from a maximized column remembers it
//! (`return_group`) and goes back to it when left.
//!
//! Entering elevates the target above the canvas (`FULLSCREEN_Z` in
//! [`crate::layout`]), re-wraps panes to fill the viewport area left by docked
//! panels and the window's own UI (the kit's rail, side panel, status bar, and
//! any top/right chrome, [`FullscreenHost::ui_covers`]) less `fullscreenPad` at
//! the target's fullscreen text size, and eases the camera onto it while
//! remembering the pre-fullscreen canvas cols × rows, spot, and camera pose. Leaving restores
//! every re-wrapped terminal and eases the camera back to its canvas pose.
//!
//! While either is on, focus moving to another terminal carries the mode
//! there ([`WallFullscreen::on_focus`], the one place that re-targets):
//! fullscreen to that terminal, maximize to its column. Also: per-terminal
//! and per-column text size stepping and reset, debounced window/dock
//! re-fits (`REFIT_SETTLE_MS`), and reload adoption from
//! [`crate::store::FullscreenState`].

use std::collections::BTreeMap;

use crate::chord::chord_label;
use crate::config::WallConfig;
use crate::dock::{dock_layout, DockPanel, DockState, UiCovers};
use crate::geom::{Point, Rect};
use crate::input::Platform;
use crate::layout::{tile_layout, union_rect, GridSize, Size, TileOptions, BAR_ROOM};
use crate::model::{CellGeometry, MIN_PANE_COLS, MIN_PANE_ROWS};
use crate::store::{
    CameraPose, FullscreenMode, FullscreenState, SavedCanvasPane, WallGroup, WallStore,
};

/// Smallest cell grid fullscreen ever makes (`MIN` in `wall/WallFullscreen.js`).
pub const MIN_FULLSCREEN_SIZE: GridSize = GridSize::new(20, 5);

/// Quiet time in milliseconds a window or dock change waits before re-fitting (`REFIT_SETTLE_MS`).
pub const REFIT_SETTLE_MS: f64 = 150.0;

/// Minimum fullscreen row height in CSS pixels (`LINE_PX.min`).
pub const MIN_LINE_PX: f64 = 4.0;

/// Maximum fullscreen row height in CSS pixels (`LINE_PX.max`).
pub const MAX_LINE_PX: f64 = 200.0;

/// Opacity of the dimming backing veil behind fullscreen panes (`BACKDROP_OPACITY`).
pub const BACKDROP_OPACITY: f64 = 0.9;

const EDGE_EPS: f64 = 1e-6;

/// Available viewport rectangle left clear of docked side panels, in CSS pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FullscreenArea {
    pub left: f64,
    pub top: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct AreaKey {
    left: f64,
    top: f64,
    width: i64,
    height: i64,
}

impl AreaKey {
    fn of(area: FullscreenArea) -> Self {
        Self {
            left: area.left,
            top: area.top,
            width: js_round_i64(area.width),
            height: js_round_i64(area.height),
        }
    }
}

/// Configuration values read by [`WallFullscreen`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FullscreenConfig {
    pub fullscreen_min_line_px: f64,
    pub fullscreen_pad: f64,
    pub fullscreen_text_step: f64,
    pub split_gap: f64,
    pub split_bar_rows: f64,
}

impl Default for FullscreenConfig {
    fn default() -> Self {
        Self::from(&WallConfig::default())
    }
}

impl From<&WallConfig> for FullscreenConfig {
    fn from(cfg: &WallConfig) -> Self {
        Self {
            fullscreen_min_line_px: cfg.fullscreen_min_line_px,
            fullscreen_pad: cfg.fullscreen_pad,
            fullscreen_text_step: cfg.fullscreen_text_step,
            split_gap: cfg.split_gap,
            split_bar_rows: cfg.split_bar_rows,
        }
    }
}

/// Plain-data snapshot of a live terminal grid's dimensions, origin, and cell stride.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FullscreenTerminal {
    pub cols: u32,
    pub rows: u32,
    pub position: Point,
    pub cell_stride: Point,
}

/// Options for [`WallFullscreen::enter_with`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnterOptions {
    /// Group to return to when unzooming from single-pane fullscreen (`⌘⇧↵`).
    pub return_group: Option<String>,
    /// Whether single-pane mode was explicitly requested (`true`) rather than
    /// entered as a fallback for a loose/1-pane terminal (`false`).
    pub solo_override: bool,
}

impl Default for EnterOptions {
    fn default() -> Self {
        Self {
            return_group: None,
            solo_override: true,
        }
    }
}

/// Direction for [`WallFullscreen::text`]: bigger (`+1`), smaller (`-1`), or reset (`0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TextStep {
    Smaller = -1,
    Reset = 0,
    Bigger = 1,
}

impl TextStep {
    /// Signed exponent (`-1.0`, `0.0`, or `1.0`) applied to `fullscreen_text_step`.
    pub const fn exponent(self) -> i32 {
        self as i32
    }
}

/// Convert [`WallStore`]'s five panel states into a [`DockState`] for [`dock_layout`].
pub fn dock_state_from_store(store: &WallStore) -> DockState {
    let sb = store.sidebar();
    let fl = store.fleet_panel();
    let st = store.status_window();
    let se = store.settings_panel();
    let he = store.help_panel();
    DockState {
        sidebar: DockPanel::new(sb.open, sb.side),
        fleet_panel: Some(DockPanel::new(fl.open, fl.side)),
        status_window: DockPanel::new(st.open, st.side),
        settings_panel: Some(DockPanel::new(se.open, se.side)),
        help_panel: Some(DockPanel::new(he.open, he.side)),
        widths: store.dock_widths(),
    }
}

/// Everything [`WallFullscreen`] asks of the wall, camera, groups, and store.
pub trait FullscreenHost {
    /// Platform for formatting reload chord notices (`⌘↵` vs `Super+↵`).
    fn platform(&self) -> Platform {
        Platform::host()
    }

    /// Fullscreen and split configuration values.
    fn config(&self) -> FullscreenConfig;

    /// Current dock state of the four chrome panels.
    fn dock_state(&self) -> DockState;

    /// Canvas viewport dimensions `(w, h)` in CSS pixels.
    fn viewport_size(&self) -> Size;

    /// How far from each edge the window's own UI (the kit's rail, side panel,
    /// status bar, and any top/right chrome) covers the canvas, in CSS pixels:
    /// fullscreen and maximize keep clear of it as they do of docked panels.
    fn ui_covers(&self) -> UiCovers {
        UiCovers {
            left: self.ui_covers_left(),
            ..UiCovers::default()
        }
    }

    /// Left-edge shorthand when only the left cover is supplied; override
    /// [`Self::ui_covers`] to report all four edges.
    fn ui_covers_left(&self) -> f64 {
        0.0
    }

    /// Current camera world position `(x, y)` and `zoom` (`WallCamera.camera`),
    /// captured when entering fullscreen from the open canvas.
    fn camera_pose(&self) -> CameraPose;

    /// Current canvas zoom in CSS pixels per world unit (`WallCamera.zoom`;
    /// defaults to `self.camera_pose().zoom`).
    fn viewport_zoom(&self) -> f64 {
        self.camera_pose().zoom
    }

    /// Ease the camera to `pose` (`WallCamera.easeTo`).
    fn ease_camera(&mut self, pose: CameraPose);

    /// Quench any in-flight wheel momentum (`WallPointer.quenchWheel`).
    fn quench_wheel(&mut self) {}

    /// Live terminal's grid size, position, and cell stride (`TerminalWall.terminal`).
    fn terminal(&self, id: &str) -> Option<FullscreenTerminal>;

    /// Whether terminal `id` exists on the wall and is not hidden (`TerminalWall.isShown`).
    fn is_shown(&self, id: &str) -> bool;

    /// World-space body rectangle of terminal `id` (`TerminalWall.terminalRect`).
    fn terminal_rect(&self, id: &str) -> Option<Rect>;

    /// World-space window rectangle (body + title bar at `zoom`) of terminal `id`
    /// (`TerminalWall.windowRect`); defaults to [`Self::terminal_rect`] when no
    /// title-bar height manager is attached.
    fn window_rect(&self, id: &str, _zoom: f64) -> Option<Rect> {
        self.terminal_rect(id)
    }

    /// Title-bar world height at `zoom` (`WallNames.barHeight`), or `None` when
    /// no title-bar manager is attached.
    fn bar_height(&self, _id: &str, _zoom: f64) -> Option<f64> {
        None
    }

    /// Cap or restore a split pane's title-bar world height (`WallNames.setBarRoom`).
    fn set_bar_room(&mut self, _id: &str, _room: f64) {}

    /// Resize terminal `id` to `cols` × `rows` (`terminal.resize`).
    fn resize_terminal(&mut self, id: &str, cols: u32, rows: u32);

    /// Give terminal `id` back its canvas size `cols` × `rows` as fullscreen lets it go.
    /// A host whose fullscreen holds terminals it does not own gives those back by
    /// releasing the hold instead (termd restores the size from before it), and never
    /// takes one to resize it.
    fn give_back_size(&mut self, id: &str, cols: u32, rows: u32) {
        self.resize_terminal(id, cols, rows);
    }

    /// Set terminal `id`'s world-space grid origin directly.
    fn set_terminal_position(&mut self, id: &str, pos: Point);

    /// Move terminal `id` so its body's top-left corner sits at `top_left`
    /// (`TerminalWall.placeBody`).
    fn place_body(&mut self, id: &str, top_left: Point) {
        if let (Some(term), Some(rect)) = (self.terminal(id), self.terminal_rect(id)) {
            self.set_terminal_position(
                id,
                Point::new(
                    term.position.x + (top_left.x - rect.min_x),
                    term.position.y + (top_left.y - rect.max_y),
                ),
            );
        }
    }

    /// Currently focused terminal id, if any (`TerminalWall.focusedId`).
    fn focused_id(&self) -> Option<&str>;

    /// Focus navigation history oldest-to-newest (`TerminalWall._focusHistory`).
    fn focus_history(&self) -> &[String] {
        &[]
    }

    /// Focus terminal `id` (`TerminalWall.focus`).
    fn focus(&mut self, id: &str);

    /// Display name of terminal `id` (`TerminalWall.nameOf`).
    fn terminal_name(&self, id: &str) -> String;

    /// Display name of group `gid` (`WallGroups.nameOf`).
    fn group_name(&self, gid: &str) -> String {
        if let Some(g) = self.group(gid) {
            if !g.name.is_empty() {
                return g.name.clone();
            }
        }
        let n = gid
            .strip_prefix("g-")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        format!("group {n}")
    }

    /// Show a top-level wall notice (`TerminalWall.notify`).
    fn notify(&mut self, text: String);

    /// Sync terminal visibility and Z-stacking with `elevated_ids` (`TerminalWall.applyCanvas`).
    fn apply_canvas(&mut self, _elevated_ids: &[String]) {}

    /// Re-layout group `gid` on the canvas after fullscreen exits (`WallGroups.relayout`).
    fn relayout_group(&mut self, _gid: &str) {}

    /// Whether [`Self::relayout_group`] sizes group `gid`'s members (so leaving gives them
    /// no saved grid first): a split's or tile's here; every group on the wall (a desktop).
    fn lays_out_group(&self, gid: &str) -> bool {
        self.group(gid).is_some_and(|g| g.split.is_some())
    }

    /// Notify listeners that wall state changed (`TerminalWall._emit`).
    fn emit(&mut self) {}

    /// Look up persisted group `gid` (`WallStore.group`).
    fn group(&self, gid: &str) -> Option<&WallGroup>;

    /// Look up which group owns terminal `id`, if any (`WallStore.groupOf`).
    fn group_of(&self, id: &str) -> Option<&str>;

    /// Read persisted fullscreen state (`WallStore.fullscreen`).
    fn saved_fullscreen(&self) -> Option<&FullscreenState>;

    /// Persist or clear fullscreen state (`WallStore.setFullscreen`).
    fn set_saved_fullscreen(&mut self, state: Option<FullscreenState>);

    /// Read remembered fullscreen row height in CSS px (`WallStore.fullscreenText`).
    fn fullscreen_text(&self, key: &str) -> Option<f64>;

    /// Persist or clear remembered fullscreen row height (`WallStore.setFullscreenText`).
    fn set_fullscreen_text(&mut self, key: &str, px: Option<f64>);
}

/// Fullscreen state machine (`WallFullscreen` in `wall/WallFullscreen.js`).
#[derive(Clone, Debug, Default)]
pub struct WallFullscreen {
    state: Option<FullscreenState>,
    area_key: Option<AreaKey>,
    refit_at: Option<f64>,
    refitting: bool,
    adopted_notice_shown: bool,
}

impl WallFullscreen {
    /// Construct an inactive [`WallFullscreen`].
    pub const fn new() -> Self {
        Self {
            state: None,
            area_key: None,
            refit_at: None,
            refitting: false,
            adopted_notice_shown: false,
        }
    }

    /// Active [`FullscreenState`], if any.
    pub fn state(&self) -> Option<&FullscreenState> {
        self.state.as_ref()
    }

    /// True while fullscreen or maximize is on.
    pub const fn active(&self) -> bool {
        self.state.is_some()
    }

    /// [`FullscreenMode::Single`], [`FullscreenMode::Group`], or `None`.
    pub fn mode(&self) -> Option<FullscreenMode> {
        self.state.as_ref().map(effective_mode)
    }

    /// Solo fullscreen terminal id (`mode == Single`), else `None`.
    pub fn id(&self) -> Option<&str> {
        if self.mode() == Some(FullscreenMode::Single) {
            self.state.as_ref()?.id.as_deref()
        } else {
            None
        }
    }

    /// Alias for [`Self::id`]: the lone terminal whose own `TitleBar` is hidden in fullscreen.
    pub fn solo_id(&self) -> Option<&str> {
        self.id()
    }

    /// Fullscreen group id (`mode == Group`), else `None`.
    pub fn group_id(&self) -> Option<&str> {
        if self.mode() == Some(FullscreenMode::Group) {
            self.state.as_ref()?.group_id.as_deref()
        } else {
            None
        }
    }

    /// Identifier surfaced in `snapshot().fullscreen`: group id or solo terminal id, else `None`.
    pub fn target(&self) -> Option<&str> {
        let _ = self.state.as_ref()?;
        self.group_id().or_else(|| self.id())
    }

    /// Shown terminal ids currently elevated into the fullscreen Z-band.
    pub fn elevated_ids(&self, host: &impl FullscreenHost) -> Vec<String> {
        let Some(s) = &self.state else {
            return Vec::new();
        };
        if effective_mode(s) == FullscreenMode::Group {
            return match s.group_id.as_deref() {
                Some(gid) => shown_of(host, gid),
                None => Vec::new(),
            };
        }
        match s.id.as_deref() {
            Some(id) if host.is_shown(id) => vec![id.to_owned()],
            _ => Vec::new(),
        }
    }

    /// Whether terminal `id` is currently part of the active fullscreen view.
    pub fn has(&self, host: &impl FullscreenHost, id: &str) -> bool {
        if id.is_empty() {
            return false;
        }
        let Some(s) = &self.state else {
            return false;
        };
        if effective_mode(s) == FullscreenMode::Single {
            return s.id.as_deref() == Some(id);
        }
        s.group_id
            .as_deref()
            .is_some_and(|gid| shown_of(host, gid).iter().any(|m| m == id))
    }

    /// Whether terminal `id` has a saved pre-fullscreen canvas geometry.
    pub fn has_saved(&self, id: &str) -> bool {
        if id.is_empty() {
            return false;
        }
        let Some(s) = &self.state else {
            return false;
        };
        s.saved.as_ref().is_some_and(|m| m.contains_key(id))
            || (s.id.as_deref() == Some(id) && s.canvas.is_some())
    }

    /// Pre-fullscreen body rect of `id` (defaults to [`Self::id`] when `None`),
    /// reconstructed from its saved `{ cols, rows, x, y }` so directional pane
    /// navigation and canvas group frames read where it lives on the canvas.
    pub fn canvas_body_rect(&self, host: &impl FullscreenHost, id: Option<&str>) -> Option<Rect> {
        let target_id = id.or_else(|| self.id())?;
        let s = self.state.as_ref()?;
        let sv = saved_pane_of(s, target_id)?;
        let grid = host.terminal(target_id)?;
        let rect = host.terminal_rect(target_id)?;
        let stride = grid.cell_stride;
        let frame_x = rect.max_x - rect.min_x - f64::from(grid.cols) * stride.x;
        let frame_y = rect.max_y - rect.min_y - f64::from(grid.rows) * stride.y;
        let min_x = rect.min_x + (sv.x - grid.position.x);
        let max_y = rect.max_y + (sv.y - grid.position.y);
        Some(Rect {
            min_x,
            max_x: min_x + f64::from(sv.cols) * stride.x + frame_x,
            min_y: max_y - (f64::from(sv.rows) * stride.y + frame_y),
            max_y,
        })
    }

    /// Viewport region fullscreen fills: the viewport less docked panels and
    /// host UI covers on all four edges, in CSS pixels.
    pub fn area(&self, host: &impl FullscreenHost) -> FullscreenArea {
        let view = host.viewport_size();
        let edges = dock_layout(&host.dock_state()).edges;
        let covers = host.ui_covers().sanitized();
        let combined = UiCovers {
            left: edges.left.max(covers.left),
            right: edges.right.max(covers.right),
            top: covers.top,
            bottom: covers.bottom,
        }
        .clamp_to(view.w, view.h);
        FullscreenArea {
            left: combined.left,
            top: combined.top,
            width: (view.w - combined.left - combined.right).max(0.0),
            height: (view.h - combined.top - combined.bottom).max(0.0),
        }
    }

    /// Whether a debounced window/dock re-fit is waiting to settle (`tick`).
    pub const fn settling(&self) -> bool {
        self.refit_at.is_some()
    }

    /// Whether a column (or a lone terminal) is maximized rather than one
    /// terminal fullscreen.
    pub fn maximized(&self) -> bool {
        let Some(s) = &self.state else {
            return false;
        };
        effective_mode(s) == FullscreenMode::Group || s.solo_override == Some(false)
    }

    /// Fullscreen toggle (`⌘↵`, `wall.fullscreen toggle`), always one
    /// terminal: `target`, else the focused one. Fullscreen on `target` (or
    /// with no `target`) goes back to the column it came from
    /// (`return_group`) or to the canvas; anything else fullscreens it, a
    /// maximized column remembered to go back to.
    pub fn toggle(&mut self, host: &mut impl FullscreenHost, target: Option<&str>) {
        let fullscreen = self.state.is_some() && !self.maximized();
        if fullscreen && (target.is_none() || target == self.id()) {
            self.leave_fullscreen(host);
            return;
        }
        let resolved = target
            .map(str::to_owned)
            .or_else(|| host.focused_id().map(str::to_owned));
        if let Some(id) = resolved {
            self.enter_default(host, &id);
        }
    }

    /// Fullscreen terminal `id` alone. From a maximized column holding it,
    /// the column is remembered to go back to ([`Self::toggle`]).
    pub fn enter_default(&mut self, host: &mut impl FullscreenHost, id: &str) -> bool {
        if id.is_empty() {
            return false;
        }
        let return_group = self
            .group_id()
            .filter(|gid| host.group_of(id) == Some(*gid))
            .map(str::to_owned);
        self.enter_with(
            host,
            id,
            EnterOptions {
                return_group,
                solo_override: true,
            },
        )
    }

    /// Leave one terminal's fullscreen: back to the maximized column it came
    /// from while that column still shows something, else to the canvas.
    fn leave_fullscreen(&mut self, host: &mut impl FullscreenHost) {
        let rg = self.state.as_ref().and_then(|s| s.return_group.clone());
        if let Some(rg_id) = rg {
            if host.group(&rg_id).is_some() && !shown_of(host, &rg_id).is_empty() {
                self.enter_group(host, &rg_id);
                return;
            }
        }
        self.exit(host);
    }

    /// Maximize toggle (`⌘⇧↵`, `⌘F`, `wall.maximize toggle`): `id`'s column
    /// (else the focused terminal's) fills the view, or a maximize on goes
    /// back to the canvas. From one terminal's fullscreen it maximizes that
    /// terminal's column.
    pub fn toggle_maximize(&mut self, host: &mut impl FullscreenHost, id: Option<&str>) -> bool {
        if self.maximized() && id.is_none_or(|i| self.column_holds(host, i)) {
            self.exit(host);
            return false;
        }
        let target = id
            .map(str::to_owned)
            .or_else(|| self.id().map(str::to_owned))
            .or_else(|| host.focused_id().map(str::to_owned));
        match target {
            Some(target) => self.enter_column(host, &target),
            None => false,
        }
    }

    /// Whether the maximized column (or lone terminal) holds terminal `id`.
    fn column_holds(&self, host: &impl FullscreenHost, id: &str) -> bool {
        match self.group_id() {
            Some(gid) => host.group_of(id) == Some(gid),
            None => self.id() == Some(id),
        }
    }

    /// Maximize terminal `id`'s column: its group's shown stack or tab, or
    /// `id` alone when it is in no column.
    pub fn enter_column(&mut self, host: &mut impl FullscreenHost, id: &str) -> bool {
        if let Some(gid) = host.group_of(id).map(str::to_owned) {
            if !shown_of(host, &gid).is_empty() {
                return self.enter_group(host, &gid);
            }
        }
        self.enter_with(
            host,
            id,
            EnterOptions {
                return_group: None,
                solo_override: false,
            },
        )
    }

    /// Put terminal `id` into single-pane fullscreen with default [`EnterOptions`].
    pub fn enter(&mut self, host: &mut impl FullscreenHost, id: &str) -> bool {
        self.enter_with(host, id, EnterOptions::default())
    }

    /// Put terminal `id` into single-pane fullscreen (`mode == Single`).
    pub fn enter_with(
        &mut self,
        host: &mut impl FullscreenHost,
        id: &str,
        opts: EnterOptions,
    ) -> bool {
        let Some(grid) = host.terminal(id) else {
            return false;
        };
        if !host.is_shown(id) {
            return false;
        }
        if self.mode() == Some(FullscreenMode::Single) && self.id() == Some(id) {
            if let Some(s) = self.state.as_mut() {
                s.return_group = opts.return_group;
                s.solo_override = Some(opts.solo_override);
                // Kept: a restart comes back to the same mode.
                host.set_saved_fullscreen(Some(s.clone()));
            }
            self.refit(host);
            return true;
        }

        let prev = self.state.take();
        let camera = prev
            .as_ref()
            .map(|p| p.camera)
            .unwrap_or_else(|| host.camera_pose());
        let prior_canvas = prev.as_ref().and_then(|p| saved_pane_of(p, id));
        if let Some(ref prev_state) = prev {
            restore_state(
                host,
                prev_state,
                if prior_canvas.is_some() {
                    Some(id)
                } else {
                    None
                },
            );
        }

        let canvas_snap = prior_canvas.unwrap_or(SavedCanvasPane {
            cols: grid.cols,
            rows: grid.rows,
            x: grid.position.x,
            y: grid.position.y,
        });
        let cfg = host.config();
        let canvas_px = grid.cell_stride.y * host.viewport_zoom();
        let entry_line_px = prev
            .as_ref()
            .map(|p| p.entry_line_px)
            .unwrap_or_else(|| clamp_line(canvas_px.max(cfg.fullscreen_min_line_px)));

        let line_px = host.fullscreen_text(id).unwrap_or(entry_line_px);
        let new_state = FullscreenState {
            mode: Some(FullscreenMode::Single),
            id: Some(id.to_owned()),
            group_id: None,
            return_group: opts.return_group,
            solo_override: Some(opts.solo_override),
            canvas: Some(canvas_snap),
            saved: Some(BTreeMap::from([(id.to_owned(), canvas_snap)])),
            camera,
            line_px,
            entry_line_px,
            zoom_scale: Some(1.0),
        };
        host.set_saved_fullscreen(Some(new_state.clone()));
        self.state = Some(new_state);

        host.quench_wheel();
        if host.focused_id() != Some(id) {
            host.focus(id);
        }
        let elevated = self.elevated_ids(host);
        host.apply_canvas(&elevated);
        self.refit(host);
        host.emit();
        true
    }

    /// Maximize column `gid` (`mode == Group`): its shown stack, or its
    /// shown tab. Already maximized, the members it shows are taken again
    /// (a tab switched, a member come or gone) and refit.
    pub fn enter_group(&mut self, host: &mut impl FullscreenHost, gid: &str) -> bool {
        if host.group(gid).is_none() {
            return false;
        }
        let shown = shown_of(host, gid);
        if shown.is_empty() {
            return false;
        }
        if self.mode() == Some(FullscreenMode::Group) && self.group_id() == Some(gid) {
            self.retake_members(host, &shown);
            return true;
        }

        let prev = self.state.take();
        let camera = prev
            .as_ref()
            .map(|p| p.camera)
            .unwrap_or_else(|| host.camera_pose());
        let prev_saved: BTreeMap<String, SavedCanvasPane> = match &prev {
            Some(p) => {
                if let Some(ref map) = p.saved {
                    map.clone()
                } else if let (Some(ref pid), Some(c)) = (&p.id, p.canvas) {
                    BTreeMap::from([(pid.clone(), c)])
                } else {
                    BTreeMap::new()
                }
            }
            None => BTreeMap::new(),
        };
        if let Some(ref prev_state) = prev {
            restore_state(host, prev_state, None);
        }

        let mut saved = BTreeMap::new();
        for member in &shown {
            let Some(mg) = host.terminal(member) else {
                continue;
            };
            let pane = prev_saved.get(member).copied().unwrap_or(SavedCanvasPane {
                cols: mg.cols,
                rows: mg.rows,
                x: mg.position.x,
                y: mg.position.y,
            });
            saved.insert(member.clone(), pane);
        }

        let Some(ref_term) = host.terminal(&shown[0]) else {
            return false;
        };
        let cfg = host.config();
        let canvas_px = ref_term.cell_stride.y * host.viewport_zoom();
        let entry_line_px = prev
            .as_ref()
            .map(|p| p.entry_line_px)
            .unwrap_or_else(|| clamp_line(canvas_px.max(cfg.fullscreen_min_line_px)));
        let text_key = format!("group:{gid}");
        let line_px = host.fullscreen_text(&text_key).unwrap_or(entry_line_px);

        let new_state = FullscreenState {
            mode: Some(FullscreenMode::Group),
            id: None,
            group_id: Some(gid.to_owned()),
            return_group: None,
            solo_override: None,
            canvas: None,
            saved: Some(saved),
            camera,
            line_px,
            entry_line_px,
            zoom_scale: Some(1.0),
        };
        host.set_saved_fullscreen(Some(new_state.clone()));
        self.state = Some(new_state);

        host.quench_wheel();
        let already_in_group = host
            .focused_id()
            .is_some_and(|f| shown.iter().any(|m| m == f));
        if !already_in_group {
            let mut pick = shown[0].clone();
            for entry in host.focus_history().iter().rev() {
                if shown.iter().any(|m| m == entry) {
                    pick = entry.clone();
                    break;
                }
            }
            host.focus(&pick);
        }

        let elevated = self.elevated_ids(host);
        host.apply_canvas(&elevated);
        self.refit(host);
        host.emit();
        true
    }

    /// Carry the mode to `id`, focus having moved there while fullscreen or
    /// maximize is on: fullscreen goes to `id` (keeping `return_group` while
    /// `id` is in it); maximize goes to `id`'s column, staying put (but
    /// taking its members again: a tab may have switched) when that is the
    /// column already maximized. The one place either re-targets on focus.
    pub fn on_focus(&mut self, host: &mut impl FullscreenHost, id: &str) {
        if id.is_empty() || self.state.is_none() {
            return;
        }
        if self.maximized() {
            match self.group_id().map(str::to_owned) {
                Some(gid) if host.group_of(id) == Some(gid.as_str()) => {
                    let shown = shown_of(host, &gid);
                    self.retake_members(host, &shown);
                }
                _ if self.id() == Some(id) => {}
                _ => {
                    self.enter_column(host, id);
                }
            }
            return;
        }
        if self.id() != Some(id) {
            let rg = self.state.as_ref().and_then(|s| s.return_group.clone());
            let keep_rg = rg.filter(|g| host.group_of(id) == Some(g.as_str()));
            self.enter_with(
                host,
                id,
                EnterOptions {
                    return_group: keep_rg,
                    solo_override: true,
                },
            );
        }
    }

    /// Refit after the column under a maximize changed (a tab switched, its
    /// layout toggled, a member come or gone): a maximized column takes its
    /// members again first, so one shown newly has its canvas size saved
    /// before the refit resizes it, and one no longer shown gets its own back.
    pub fn refresh(&mut self, host: &mut impl FullscreenHost) {
        match self.group_id().map(str::to_owned) {
            Some(gid) => {
                // A column ungrouped or dissolved under it: the maximize ends.
                let shown = if host.group(&gid).is_some() {
                    shown_of(host, &gid)
                } else {
                    Vec::new()
                };
                if shown.is_empty() {
                    self.exit(host);
                } else {
                    self.retake_members(host, &shown);
                }
            }
            None => {
                self.refit(host);
            }
        }
    }

    /// The maximized column now shows `shown`: give back what it no longer
    /// shows (a tab switched away from, keeping its canvas size and spot),
    /// remember the canvas of what it shows newly, and refit.
    fn retake_members(&mut self, host: &mut impl FullscreenHost, shown: &[String]) {
        let Some(s) = self.state.as_mut() else {
            return;
        };
        let saved = s.saved.get_or_insert_with(BTreeMap::new);
        let left: Vec<String> = saved
            .keys()
            .filter(|id| !shown.contains(id))
            .cloned()
            .collect();
        let mut given = Vec::new();
        for id in left {
            if let Some(sv) = saved.remove(&id) {
                given.push((id, sv));
            }
        }
        for id in shown {
            if saved.contains_key(id) {
                continue;
            }
            if let Some(grid) = host.terminal(id) {
                saved.insert(
                    id.clone(),
                    SavedCanvasPane {
                        cols: grid.cols,
                        rows: grid.rows,
                        x: grid.position.x,
                        y: grid.position.y,
                    },
                );
            }
        }
        let snapshot = s.clone();
        for (id, sv) in given {
            give_back_one(host, &id, sv, true);
        }
        host.set_saved_fullscreen(Some(snapshot));
        let elevated = self.elevated_ids(host);
        host.apply_canvas(&elevated);
        self.refit(host);
    }

    /// Leave fullscreen, restoring all saved canvas geometries and easing the
    /// camera back to its saved canvas pose.
    pub fn exit(&mut self, host: &mut impl FullscreenHost) {
        let Some(s) = self.state.take() else {
            return;
        };
        let gid = s.group_id.clone().or_else(|| {
            s.id.as_deref()
                .and_then(|id| host.group_of(id))
                .map(str::to_owned)
        });
        self.adopted_notice_shown = false;

        host.set_saved_fullscreen(None);
        host.quench_wheel();
        // A desktop's members are sized by the relayout below: giving each its
        // saved grid first would ask termd for a size it leaves at once (a flash,
        // and after a font change the wrong one).
        let relaid = gid.as_deref().filter(|g| host.lays_out_group(g));
        restore_state_sized_by(host, &s, None, relaid);
        host.apply_canvas(&[]);
        if let Some(ref g) = gid {
            if host.group(g).is_some() {
                host.relayout_group(g);
            }
        }
        host.ease_camera(s.camera);
        host.emit();
    }

    /// Rescale every saved pre-fullscreen canvas grid (`canvas` / `saved`) from `old`
    /// to `next` cell geometry so leaving fullscreen after a font family, size, or
    /// line-height change restores each terminal's world panel footprint rather than
    /// snapping back to pre-font-change `(cols, rows)`.
    ///
    /// Split and tile members are left untouched because `relayout_group` re-wraps
    /// them against their group's rectangle on fullscreen exit.
    pub fn rescale_saved_canvas_for_geometry(
        &mut self,
        host: &mut impl FullscreenHost,
        old: CellGeometry,
        next: CellGeometry,
    ) {
        if old == next {
            return;
        }
        let Some(ref mut s) = self.state else {
            return;
        };
        let is_split_member = |id: &str| host.group_of(id).is_some();
        let rescale = |pane: &mut SavedCanvasPane| {
            let panel_w = f64::from(pane.cols) * old.stride.x + 2.0 * old.padding.x;
            let panel_h = f64::from(pane.rows) * old.stride.y + 2.0 * old.padding.y;
            pane.cols = MIN_PANE_COLS
                .max(((panel_w - 2.0 * next.padding.x) / next.stride.x.max(1e-9)).round() as u32);
            pane.rows = MIN_PANE_ROWS
                .max(((panel_h - 2.0 * next.padding.y) / next.stride.y.max(1e-9)).round() as u32);
        };
        if let Some(ref mut canvas) = s.canvas {
            let skip = s.id.as_deref().is_some_and(&is_split_member);
            if !skip {
                rescale(canvas);
            }
        }
        if let Some(ref mut saved) = s.saved {
            for (id, pane) in saved.iter_mut() {
                if !is_split_member(id) {
                    rescale(pane);
                }
            }
        }
        host.set_saved_fullscreen(Some(s.clone()));
    }

    /// Give `id` its canvas size and spot back before it hides; in single-pane
    /// fullscreen exits immediately, while in group fullscreen [`Self::after_member_left`]
    /// finishes refitting or exiting once the hidden mark is committed.
    pub fn on_hide(&mut self, host: &mut impl FullscreenHost, id: &str) {
        if self.state.is_none() {
            return;
        }
        if self.mode() == Some(FullscreenMode::Single) {
            if self.id() == Some(id) {
                self.exit(host);
            }
            return;
        }
        let removed = self
            .state
            .as_mut()
            .and_then(|s| s.saved.as_mut()?.remove(id));
        if let Some(sv) = removed {
            give_back_one(host, id, sv, true);
        }
    }

    /// Re-fit remaining members of a fullscreen group after a member hid or left,
    /// or exit when none remain shown.
    pub fn after_member_left(&mut self, host: &mut impl FullscreenHost) {
        if self.mode() != Some(FullscreenMode::Group) {
            return;
        }
        let shown = self
            .group_id()
            .filter(|gid| host.group(gid).is_some())
            .map(|gid| shown_of(host, gid))
            .unwrap_or_default();
        if shown.is_empty() {
            self.exit(host);
            return;
        }
        // A tab hidden or gone shows the next: it is taken in.
        self.retake_members(host, &shown);
    }

    /// Handle terminal `id` closing or dying: ends single-pane fullscreen on `id`,
    /// or re-fits remaining group members (ending fullscreen when none remain).
    pub fn gone(&mut self, host: &mut impl FullscreenHost, id: &str) {
        let Some(ref s) = self.state else {
            return;
        };
        if effective_mode(s) == FullscreenMode::Single {
            if s.id.as_deref() != Some(id) {
                return;
            }
            let cam = s.camera;
            self.state = None;
            host.set_saved_fullscreen(None);
            host.quench_wheel();
            host.apply_canvas(&[]);
            host.ease_camera(cam);
            host.emit();
            return;
        }

        if let Some(ref mut state) = self.state {
            if let Some(ref mut saved) = state.saved {
                saved.remove(id);
            }
        }
        let shown = self
            .group_id()
            .filter(|gid| host.group(gid).is_some())
            .map(|gid| shown_of(host, gid))
            .unwrap_or_default();
        if shown.is_empty() {
            // The column went with it (a column left with one member
            // dissolves): leave, giving whoever is left their canvas back.
            self.exit(host);
            return;
        }
        // A tab shown newly in its place has its canvas size saved before
        // the refit resizes it.
        self.retake_members(host, &shown);
        host.emit();
    }

    /// When terminal `id` registers on startup/reload, resume any saved fullscreen
    /// state naming it (or its group) and post the one-time reload notice.
    pub fn adopt(&mut self, host: &mut impl FullscreenHost, id: &str) {
        if self.state.is_some() {
            if self.mode() == Some(FullscreenMode::Group)
                && host.group_of(id) == self.group_id()
                && host.is_shown(id)
            {
                {
                    let already = self
                        .state
                        .as_ref()
                        .and_then(|s| s.saved.as_ref())
                        .is_some_and(|m| m.contains_key(id));
                    if !already {
                        if let (Some(grid), Some(s)) = (host.terminal(id), self.state.as_mut()) {
                            s.saved.get_or_insert_with(BTreeMap::new).insert(
                                id.to_owned(),
                                SavedCanvasPane {
                                    cols: grid.cols,
                                    rows: grid.rows,
                                    x: grid.position.x,
                                    y: grid.position.y,
                                },
                            );
                        }
                    }
                }
                let elevated = self.elevated_ids(host);
                host.apply_canvas(&elevated);
                self.refit(host);
                host.emit();
            }
            return;
        }

        let Some(saved) = host.saved_fullscreen().cloned() else {
            return;
        };
        if let Some(ref gid) = saved.group_id {
            if host.group_of(id) != Some(gid.as_str()) || !host.is_shown(id) {
                return;
            }
            if host.group(gid).is_none() {
                return;
            }
            let mut resumed = saved.clone();
            resumed.mode = Some(FullscreenMode::Group);
            {
                let map = resumed.saved.get_or_insert_with(BTreeMap::new);
                for member in shown_of(host, gid) {
                    if let std::collections::btree_map::Entry::Vacant(vacant) = map.entry(member) {
                        if let Some(grid) = host.terminal(vacant.key()) {
                            vacant.insert(SavedCanvasPane {
                                cols: grid.cols,
                                rows: grid.rows,
                                x: grid.position.x,
                                y: grid.position.y,
                            });
                        }
                    }
                }
            }
            self.state = Some(resumed);
            let elevated = self.elevated_ids(host);
            host.apply_canvas(&elevated);
            self.refit(host);
            if !self.adopted_notice_shown {
                self.adopted_notice_shown = true;
                let label = host.group_name(gid);
                let chord = chord_label(host.platform(), &["↵"], true);
                host.notify(format!(
                    "maximized: {label} — {chord} shows the whole wall again"
                ));
            }
            host.emit();
            return;
        }

        if saved.id.as_deref() != Some(id) || !host.is_shown(id) {
            return;
        }
        let fallback_canvas = saved
            .canvas
            .or_else(|| saved.saved.as_ref()?.get(id).copied())
            .or_else(|| {
                host.terminal(id).map(|g| SavedCanvasPane {
                    cols: g.cols,
                    rows: g.rows,
                    x: g.position.x,
                    y: g.position.y,
                })
            });
        let saved_map = match &saved.saved {
            Some(m) => Some(m.clone()),
            None => fallback_canvas.map(|c| BTreeMap::from([(id.to_owned(), c)])),
        };
        self.state = Some(FullscreenState {
            mode: Some(FullscreenMode::Single),
            canvas: fallback_canvas,
            saved: saved_map,
            ..saved
        });
        let elevated = self.elevated_ids(host);
        host.apply_canvas(&elevated);
        self.refit(host);
        let name = host.terminal_name(id);
        let (what, chord) = if self.maximized() {
            ("maximized", chord_label(host.platform(), &["↵"], true))
        } else {
            ("fullscreen", chord_label(host.platform(), &["↵"], false))
        };
        host.notify(format!(
            "{what}: {name} — {chord} shows the whole wall again"
        ));
        host.emit();
    }

    /// Step or reset the active fullscreen text size (`+1` bigger, `-1` smaller,
    /// `0` back to entry size), returning the new row height in CSS pixels.
    pub fn text(&mut self, host: &mut impl FullscreenHost, step_dir: TextStep) -> Option<f64> {
        self.state.as_ref()?;
        let step = host.config().fullscreen_text_step;
        let key = if self.mode() == Some(FullscreenMode::Group) {
            self.group_id().map(|gid| format!("group:{gid}"))
        } else {
            self.id().map(str::to_owned)
        };
        let line_px = {
            let s = self.state.as_mut().expect("checked Some above");
            if step_dir == TextStep::Reset {
                s.line_px = s.entry_line_px;
                if let Some(ref k) = key {
                    host.set_fullscreen_text(k, None);
                }
            } else {
                s.line_px = clamp_line(s.line_px * step.powi(step_dir.exponent()));
                if let Some(ref k) = key {
                    host.set_fullscreen_text(k, Some(s.line_px));
                }
            }
            host.set_saved_fullscreen(Some(s.clone()));
            s.line_px
        };
        self.refit(host);
        host.emit();
        Some(line_px)
    }

    /// Fit the active fullscreen view (single terminal, or split / tile / freeform
    /// group) into [`Self::area`].
    pub fn refit(&mut self, host: &mut impl FullscreenHost) -> Option<GridSize> {
        if self.refitting || self.state.is_none() {
            return None;
        }
        self.refitting = true;
        let area = self.area(host);
        self.area_key = Some(AreaKey::of(area));
        self.refit_at = None;
        let result = if self.mode() == Some(FullscreenMode::Group) {
            self.refit_group(host, area)
        } else {
            self.refit_single(host, area)
        };
        self.refitting = false;
        result
    }

    /// Per-frame settle check: when [`Self::area`] changes, schedules a re-fit
    /// [`REFIT_SETTLE_MS`] after the last change and executes it once `now_ms`
    /// reaches that deadline.
    pub fn tick(&mut self, host: &mut impl FullscreenHost, now_ms: f64) {
        if self.state.is_none() {
            return;
        }
        let key = AreaKey::of(self.area(host));
        if self.area_key != Some(key) {
            self.area_key = Some(key);
            self.refit_at = Some(now_ms + REFIT_SETTLE_MS);
        }
        if let Some(deadline) = self.refit_at {
            if now_ms >= deadline {
                self.refit(host);
            }
        }
    }

    fn refit_single(
        &mut self,
        host: &mut impl FullscreenHost,
        area: FullscreenArea,
    ) -> Option<GridSize> {
        let s = self.state.as_ref()?;
        let id = s.id.as_deref()?;
        let line_px = s.line_px;
        let grid = host.terminal(id)?;
        let rect = host.terminal_rect(id)?;

        let stride = grid.cell_stride;
        let zoom = line_px / stride.y;
        let cell_w = stride.x * zoom;
        let cell_h = line_px;
        let pad = host.config().fullscreen_pad;
        let view = host.viewport_size();
        let frame_x = (rect.max_x - rect.min_x - f64::from(grid.cols) * stride.x) * zoom;
        let frame_y = (rect.max_y - rect.min_y - f64::from(grid.rows) * stride.y) * zoom;

        let raw_cols = ((area.width - 2.0 * pad - frame_x) / cell_w).floor();
        let raw_rows = ((area.height - 2.0 * pad - frame_y) / cell_h).floor();
        let cols = MIN_FULLSCREEN_SIZE.cols.max(raw_cols.max(0.0) as u32);
        let rows = MIN_FULLSCREEN_SIZE.rows.max(raw_rows.max(0.0) as u32);
        if cols != grid.cols || rows != grid.rows {
            host.resize_terminal(id, cols, rows);
        }

        let (actual_cols, actual_rows) =
            host.terminal(id).map_or((cols, rows), |t| (t.cols, t.rows));
        let left =
            area.left + ((area.width - f64::from(actual_cols) * cell_w - frame_x) / 2.0).max(0.0);
        let top =
            area.top + ((area.height - f64::from(actual_rows) * cell_h - frame_y) / 2.0).max(0.0);
        host.ease_camera(CameraPose {
            x: rect.min_x + (view.w / 2.0 - left) / zoom,
            y: rect.max_y - (view.h / 2.0 - top) / zoom,
            zoom,
        });
        Some(GridSize::new(actual_cols, actual_rows))
    }

    fn refit_group(
        &mut self,
        host: &mut impl FullscreenHost,
        area: FullscreenArea,
    ) -> Option<GridSize> {
        let gid = self.group_id()?.to_owned();
        let group = host.group(&gid)?.clone();
        let shown = shown_of(host, &gid);
        if shown.is_empty() {
            return None;
        }
        self.refit_tile(host, &group, &shown, area)
    }

    fn refit_tile(
        &mut self,
        host: &mut impl FullscreenHost,
        group: &WallGroup,
        shown: &[String],
        area: FullscreenArea,
    ) -> Option<GridSize> {
        let s = self.state.as_ref()?;
        let line_px = s.line_px;
        let ref_term = host.terminal(&shown[0])?;
        let stride = ref_term.cell_stride;
        let pad = host.config().fullscreen_pad;
        let gap = group.gap;
        let cols_count = group.columns.min(shown.len()).max(1);
        let rows_count = shown.len().div_ceil(cols_count);

        struct OrigPane {
            id: String,
            grid: FullscreenTerminal,
            frame: Point,
            w0: f64,
            h0: f64,
        }

        let mut orig = Vec::with_capacity(shown.len());
        for id in shown {
            let grid = host.terminal(id)?;
            let frame = frame_of(host, id)?;
            let sv = s
                .saved
                .as_ref()
                .and_then(|m| m.get(id).copied())
                .unwrap_or(SavedCanvasPane {
                    cols: grid.cols,
                    rows: grid.rows,
                    x: grid.position.x,
                    y: grid.position.y,
                });
            orig.push(OrigPane {
                id: id.clone(),
                grid,
                frame,
                w0: f64::from(sv.cols) * stride.x + frame.x,
                h0: f64::from(sv.rows) * stride.y + frame.y,
            });
        }

        let mut col_w0 = vec![0.0_f64; cols_count];
        let mut row_h0 = vec![0.0_f64; rows_count];
        for (idx, item) in orig.iter().enumerate() {
            let c = idx % cols_count;
            let r = idx / cols_count;
            col_w0[c] = col_w0[c].max(item.w0);
            row_h0[r] = row_h0[r].max(item.h0);
        }
        let sum_col_w0 = {
            let sum: f64 = col_w0.iter().sum();
            if sum == 0.0 {
                1.0
            } else {
                sum
            }
        };
        let sum_row_h0 = {
            let sum: f64 = row_h0.iter().sum();
            if sum == 0.0 {
                1.0
            } else {
                sum
            }
        };

        let mut zoom = line_px / stride.y;
        let bar_room_init = BAR_ROOM.min(22.0 / zoom);
        let f0 = orig[0].frame;
        let min_total_w = cols_count as f64
            * (f64::from(MIN_FULLSCREEN_SIZE.cols) * stride.x + f0.x)
            + (cols_count.saturating_sub(1)) as f64 * gap;
        let min_total_h = rows_count as f64
            * (f64::from(MIN_FULLSCREEN_SIZE.rows) * stride.y + f0.y + bar_room_init)
            + (rows_count.saturating_sub(1)) as f64 * gap;
        let fit_w = (area.width - 2.0 * pad).max(1.0);
        let fit_h = (area.height - 2.0 * pad).max(1.0);
        if fit_w / zoom < min_total_w || fit_h / zoom < min_total_h {
            zoom = 0.05_f64.max((fit_w / min_total_w).min(fit_h / min_total_h));
        }

        let default_bar_h = BAR_ROOM.min(22.0 / zoom);
        let mut max_named_bar = 0.0_f64;
        for id in shown {
            if let Some(bh) = host.bar_height(id, zoom) {
                max_named_bar = max_named_bar.max(bh);
            }
        }
        let bar_h = if max_named_bar > 0.0 {
            max_named_bar
        } else {
            default_bar_h
        };

        let usable_w = (cols_count as f64
            * (f64::from(MIN_FULLSCREEN_SIZE.cols) * stride.x + f0.x))
            .max(fit_w / zoom - (cols_count.saturating_sub(1)) as f64 * gap);
        let usable_h =
            (rows_count as f64 * (f64::from(MIN_FULLSCREEN_SIZE.rows) * stride.y + f0.y)).max(
                fit_h / zoom
                    - rows_count as f64 * bar_h
                    - (rows_count.saturating_sub(1)) as f64 * gap,
            );
        let kx = usable_w / sum_col_w0;
        let ky = usable_h / sum_row_h0;

        let saved_first = self
            .state
            .as_ref()
            .and_then(|st| st.saved.as_ref()?.get(&shown[0]).copied());
        let mut first_size: Option<GridSize> = None;
        let mut new_sizes = Vec::with_capacity(orig.len());
        // A regular grid: every cell of a column is the column's width and every cell of a
        // row the row's height, so a member that joined at another size (no canvas size of
        // the column's saved for it) comes out like the rest, not ragged.
        for (idx, item) in orig.iter().enumerate() {
            let (w0, h0) = (col_w0[idx % cols_count], row_h0[idx / cols_count]);
            let cols = MIN_FULLSCREEN_SIZE
                .cols
                .max((((w0 * kx - item.frame.x) / stride.x + EDGE_EPS).floor()).max(0.0) as u32);
            let rows = MIN_FULLSCREEN_SIZE
                .rows
                .max((((h0 * ky - item.frame.y) / stride.y + EDGE_EPS).floor()).max(0.0) as u32);
            if cols != item.grid.cols || rows != item.grid.rows {
                host.resize_terminal(&item.id, cols, rows);
            }
            first_size.get_or_insert(GridSize::new(cols, rows));
            let r = host.terminal_rect(&item.id)?;
            new_sizes.push(Size::new(r.max_x - r.min_x, r.max_y - r.min_y));
        }

        let origin = group.origin.unwrap_or_else(|| {
            let sx = saved_first.map_or(0.0, |sv| sv.x);
            let sy = saved_first.map_or(0.0, |sv| sv.y) + bar_h;
            Point::new(sx, sy)
        });
        let tiled = tile_layout(
            &new_sizes,
            TileOptions {
                origin,
                columns: cols_count,
                gap,
                bar_room: bar_h,
            },
        )
        .expect("cols_count >= 1 and group gap >= 0");
        for (id, place) in shown.iter().zip(tiled.places) {
            host.place_body(id, place);
        }

        let win_rects: Vec<Rect> = shown
            .iter()
            .filter_map(|id| host.window_rect(id, zoom))
            .collect();
        if let Some(u) = union_rect(&win_rects) {
            center_rect_in_area(host, u, area, zoom);
        }
        first_size
    }
}

fn effective_mode(state: &FullscreenState) -> FullscreenMode {
    state.mode.unwrap_or(if state.group_id.is_some() {
        FullscreenMode::Group
    } else {
        FullscreenMode::Single
    })
}

fn saved_pane_of(state: &FullscreenState, id: &str) -> Option<SavedCanvasPane> {
    state
        .saved
        .as_ref()
        .and_then(|m| m.get(id).copied())
        .or_else(|| {
            (state.id.as_deref() == Some(id))
                .then_some(state.canvas)
                .flatten()
        })
}

fn shown_of(host: &impl FullscreenHost, gid: &str) -> Vec<String> {
    let Some(group) = host.group(gid) else {
        return Vec::new();
    };
    group
        .members
        .iter()
        .filter(|id| host.is_shown(id))
        .cloned()
        .collect()
}

fn frame_of(host: &impl FullscreenHost, id: &str) -> Option<Point> {
    let grid = host.terminal(id)?;
    let rect = host.terminal_rect(id)?;
    Some(Point::new(
        rect.max_x - rect.min_x - f64::from(grid.cols) * grid.cell_stride.x,
        rect.max_y - rect.min_y - f64::from(grid.rows) * grid.cell_stride.y,
    ))
}

fn center_rect_in_area(
    host: &mut impl FullscreenHost,
    rect: Rect,
    area: FullscreenArea,
    zoom: f64,
) {
    let view = host.viewport_size();
    let cx =
        (rect.min_x + rect.max_x) / 2.0 + (view.w / 2.0 - (area.left + area.width / 2.0)) / zoom;
    let cy =
        (rect.min_y + rect.max_y) / 2.0 - (view.h / 2.0 - (area.top + area.height / 2.0)) / zoom;
    host.ease_camera(CameraPose { x: cx, y: cy, zoom });
}

fn restore_state(host: &mut impl FullscreenHost, state: &FullscreenState, except_id: Option<&str>) {
    restore_state_sized_by(host, state, except_id, None);
}

/// [`restore_state`], leaving the size of group `sized_by`'s members to that
/// group's relayout.
fn restore_state_sized_by(
    host: &mut impl FullscreenHost,
    state: &FullscreenState,
    except_id: Option<&str>,
    sized_by: Option<&str>,
) {
    if let Some(ref map) = state.saved {
        for (id, sv) in map {
            if except_id == Some(id.as_str()) {
                continue;
            }
            let resize = sized_by.is_none_or(|g| host.group_of(id) != Some(g));
            give_back_one(host, id, *sv, resize);
        }
    } else if let (Some(ref id), Some(sv)) = (&state.id, state.canvas) {
        if except_id != Some(id.as_str()) {
            let resize = sized_by.is_none_or(|g| host.group_of(id) != Some(g));
            give_back_one(host, id, sv, resize);
        }
    }
}

fn give_back_one(host: &mut impl FullscreenHost, id: &str, sv: SavedCanvasPane, resize: bool) {
    let Some(grid) = host.terminal(id) else {
        return;
    };
    if resize && (grid.cols != sv.cols || grid.rows != sv.rows) {
        host.give_back_size(id, sv.cols, sv.rows);
    }
    host.set_terminal_position(id, Point::new(sv.x, sv.y));
}

fn clamp_line(px: f64) -> f64 {
    px.clamp(MIN_LINE_PX, MAX_LINE_PX)
}

fn js_round_i64(value: f64) -> i64 {
    if !value.is_finite() || value == 0.0 {
        return 0;
    }
    let rounded = if value > 0.0 {
        let f = value.floor();
        if value - f >= 0.5 {
            f + 1.0
        } else {
            f
        }
    } else {
        let c = value.ceil();
        if c - value > 0.5 {
            c - 1.0
        } else {
            c
        }
    };
    rounded as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::GroupLayout;
    use crate::layout::{z_stack_layout, ZStackOptions, FULLSCREEN_Z};
    use crate::store::PanelSide;
    use crate::store::{SidebarPatch, Storage};
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::io;
    use std::rc::Rc;

    const PAD: f64 = 0.3;

    #[derive(Clone, Default)]
    struct MemStorage {
        data: Rc<RefCell<HashMap<String, Vec<u8>>>>,
    }

    impl Storage for MemStorage {
        fn load(&self, scope: &str) -> io::Result<Option<Vec<u8>>> {
            Ok(self.data.borrow().get(scope).cloned())
        }

        fn save(&self, scope: &str, bytes: &[u8]) -> io::Result<()> {
            self.data
                .borrow_mut()
                .insert(scope.to_owned(), bytes.to_vec());
            Ok(())
        }
    }

    #[derive(Clone, Debug)]
    struct MockGrid {
        cols: u32,
        rows: u32,
        position: Point,
        cell_stride: Point,
        scale_z: f64,
    }

    /// Stand-in wall mirroring `tools/wall-fullscreen.test.mjs`.
    struct StandIn {
        platform: Platform,
        store: WallStore,
        config: WallConfig,
        focused_id: Option<String>,
        focus_history: Vec<String>,
        view: Size,
        viewport_zoom: f64,
        camera: CameraPose,
        terminals: BTreeMap<String, MockGrid>,
        z_order: Vec<String>,
        z_positions: HashMap<String, f64>,
        bar_height: Option<f64>,
        /// What the window's UI covers of each canvas edge, px.
        ui_covers: UiCovers,
        ran: Vec<Vec<String>>,
        eased: Vec<CameraPose>,
        notices: Vec<String>,
    }

    impl StandIn {
        fn new_with_storage(mem: MemStorage) -> Self {
            let mut terminals = BTreeMap::new();
            terminals.insert("a".to_owned(), mock_grid(80, 24, 0.0, 0.0));
            terminals.insert("b".to_owned(), mock_grid(100, 30, 100.0, 0.0));
            Self {
                platform: Platform::Mac,
                store: WallStore::with_storage(Box::new(mem), "relay-8099"),
                config: WallConfig::default(),
                focused_id: Some("a".to_owned()),
                focus_history: vec!["a".to_owned()],
                view: Size::new(1000.0, 600.0),
                viewport_zoom: 15.0,
                camera: CameraPose {
                    x: 5.0,
                    y: -3.0,
                    zoom: 15.0,
                },
                terminals,
                z_order: vec!["a".to_owned(), "b".to_owned()],
                z_positions: HashMap::new(),
                bar_height: None,
                ui_covers: UiCovers::default(),
                ran: Vec::new(),
                eased: Vec::new(),
                notices: Vec::new(),
            }
        }

        fn new() -> Self {
            Self::new_with_storage(MemStorage::default())
        }

        fn group_screen() -> Self {
            let mem = MemStorage::default();
            let mut s = Self {
                platform: Platform::Mac,
                store: WallStore::with_storage(Box::new(mem), "relay-8097"),
                config: WallConfig::default(),
                focused_id: None,
                focus_history: Vec::new(),
                view: Size::new(1200.0, 800.0),
                viewport_zoom: 6.0,
                camera: CameraPose {
                    x: 40.0,
                    y: -20.0,
                    zoom: 6.0,
                },
                terminals: BTreeMap::new(),
                z_order: Vec::new(),
                z_positions: HashMap::new(),
                bar_height: Some(2.0),
                ui_covers: UiCovers::default(),
                ran: Vec::new(),
                eased: Vec::new(),
                notices: Vec::new(),
            };
            s.insert_scaled_grid("a", 60, 20, 0.0, 0.0);
            s.insert_scaled_grid("b", 60, 20, 80.0, 0.0);
            s.insert_scaled_grid("loose", 60, 20, 300.0, 0.0);
            s
        }

        fn insert_scaled_grid(&mut self, id: &str, cols: u32, rows: u32, x: f64, y: f64) {
            self.terminals.insert(
                id.to_owned(),
                MockGrid {
                    cols,
                    rows,
                    position: Point::new(x, y),
                    cell_stride: Point::new(1.2, 2.4),
                    scale_z: 2.0,
                },
            );
            self.z_order.push(id.to_owned());
            self.store.set_position(id, Point::new(x, y));
        }

        fn focus_terminal(&mut self, fs: &mut WallFullscreen, id: &str) {
            self.focus(id);
            if fs.active() {
                fs.on_focus(self, id);
            }
        }
    }

    fn mock_grid(cols: u32, rows: u32, x: f64, y: f64) -> MockGrid {
        MockGrid {
            cols,
            rows,
            position: Point::new(x, y),
            cell_stride: Point::new(0.6, 1.2),
            scale_z: 1.0,
        }
    }

    impl FullscreenHost for StandIn {
        fn platform(&self) -> Platform {
            self.platform
        }

        fn config(&self) -> FullscreenConfig {
            FullscreenConfig::from(&self.config)
        }

        fn dock_state(&self) -> DockState {
            dock_state_from_store(&self.store)
        }

        fn viewport_size(&self) -> Size {
            self.view
        }

        fn ui_covers(&self) -> UiCovers {
            self.ui_covers
        }

        fn ui_covers_left(&self) -> f64 {
            self.ui_covers.left
        }

        fn camera_pose(&self) -> CameraPose {
            self.camera
        }

        fn viewport_zoom(&self) -> f64 {
            self.viewport_zoom
        }

        fn ease_camera(&mut self, pose: CameraPose) {
            self.eased.push(pose);
        }

        fn terminal(&self, id: &str) -> Option<FullscreenTerminal> {
            let g = self.terminals.get(id)?;
            Some(FullscreenTerminal {
                cols: g.cols,
                rows: g.rows,
                position: g.position,
                cell_stride: g.cell_stride,
            })
        }

        fn is_shown(&self, id: &str) -> bool {
            // As the wall's model: a tab its `tabs` column isn't showing is
            // not shown.
            let up = |m: &str| self.terminals.contains_key(m) && !self.store.hidden(m);
            let tab_hidden = self
                .store
                .group_of(id)
                .and_then(|g| self.store.group(g))
                .and_then(|g| g.shown_tab(up))
                .is_some_and(|tab| tab != id);
            up(id) && !tab_hidden
        }

        fn terminal_rect(&self, id: &str) -> Option<Rect> {
            let g = self.terminals.get(id)?;
            let pad_world = PAD * g.scale_z;
            Some(Rect {
                min_x: g.position.x,
                max_x: g.position.x + f64::from(g.cols) * g.cell_stride.x + 2.0 * pad_world,
                min_y: g.position.y - f64::from(g.rows) * g.cell_stride.y - 2.0 * pad_world,
                max_y: g.position.y,
            })
        }

        fn window_rect(&self, id: &str, _zoom: f64) -> Option<Rect> {
            let mut r = self.terminal_rect(id)?;
            if let Some(bh) = self.bar_height {
                r.max_y += bh;
            }
            Some(r)
        }

        fn bar_height(&self, _id: &str, _zoom: f64) -> Option<f64> {
            self.bar_height
        }

        fn resize_terminal(&mut self, id: &str, cols: u32, rows: u32) {
            self.ran.push(vec![
                "terminal.resize".to_owned(),
                id.to_owned(),
                cols.to_string(),
                rows.to_string(),
            ]);
            if let Some(g) = self.terminals.get_mut(id) {
                g.cols = cols;
                g.rows = rows;
            }
        }

        fn set_terminal_position(&mut self, id: &str, pos: Point) {
            if let Some(g) = self.terminals.get_mut(id) {
                g.position = pos;
            }
        }

        fn focused_id(&self) -> Option<&str> {
            self.focused_id.as_deref()
        }

        fn focus_history(&self) -> &[String] {
            &self.focus_history
        }

        fn focus(&mut self, id: &str) {
            self.focused_id = Some(id.to_owned());
            if self.focus_history.last().map(String::as_str) != Some(id) {
                self.focus_history.push(id.to_owned());
            }
            if let Some(pos) = self.z_order.iter().position(|x| x == id) {
                let item = self.z_order.remove(pos);
                self.z_order.push(item);
            }
        }

        fn terminal_name(&self, id: &str) -> String {
            format!("name-{id}")
        }

        fn notify(&mut self, text: String) {
            self.notices.push(text);
        }

        fn apply_canvas(&mut self, elevated_ids: &[String]) {
            let scale_fn = |id: &str| self.terminals.get(id).map_or(2.0, |g| g.scale_z);
            let group_fn = |id: &str| self.store.group_of(id).map(str::to_owned);
            let parent_fn = |_: &str| None;
            let stack = z_stack_layout(
                &self.z_order,
                ZStackOptions {
                    fullscreen_id: None,
                    fullscreen_ids: Some(elevated_ids.to_vec()),
                    scale_of: Some(&scale_fn),
                    group_of: Some(&group_fn),
                    parent_of: Some(&parent_fn),
                },
            );
            self.z_order = stack.order;
            self.z_positions = stack.terminals;
        }

        fn group(&self, gid: &str) -> Option<&WallGroup> {
            self.store.group(gid)
        }

        fn group_of(&self, id: &str) -> Option<&str> {
            self.store.group_of(id)
        }

        fn saved_fullscreen(&self) -> Option<&FullscreenState> {
            self.store.fullscreen()
        }

        fn set_saved_fullscreen(&mut self, state: Option<FullscreenState>) {
            self.store.set_fullscreen(state);
        }

        fn fullscreen_text(&self, key: &str) -> Option<f64> {
            self.store.fullscreen_text(key)
        }

        fn set_fullscreen_text(&mut self, key: &str, px: Option<f64>) {
            self.store.set_fullscreen_text(key, px);
        }
    }

    struct FitExpect {
        cols: u32,
        rows: u32,
        left: f64,
        top: f64,
        zoom: f64,
        frame: f64,
    }

    fn fit_of(line_px: f64, left: f64, width: f64, height: f64, pad: f64) -> FitExpect {
        let zoom = line_px / 1.2;
        let cell_w = 0.6 * zoom;
        let frame = 2.0 * PAD * zoom;
        let cols = ((width - 2.0 * pad - frame) / cell_w).floor() as u32;
        let rows = ((height - 2.0 * pad - frame) / line_px).floor() as u32;
        FitExpect {
            cols,
            rows,
            left: left + (width - f64::from(cols) * cell_w - frame) / 2.0,
            top: (height - f64::from(rows) * line_px - frame) / 2.0,
            zoom,
            frame,
        }
    }

    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-6,
            "expected {actual} to be close to {expected}"
        );
    }

    #[test]
    fn entering_keeps_canvas_text_size_and_fills_canvas() {
        let mut wall = StandIn::new();
        let mut fs = WallFullscreen::new();
        assert!(fs.enter(&mut wall, "a"));
        let pad = wall.config.fullscreen_pad;
        let f = fit_of(18.0, 0.0, 1000.0, 600.0, pad);
        assert_eq!(
            wall.ran,
            vec![vec![
                "terminal.resize".to_owned(),
                "a".to_owned(),
                f.cols.to_string(),
                f.rows.to_string(),
            ]]
        );
        assert_eq!(fs.state().unwrap().line_px, 18.0);

        let pose = *wall.eased.last().unwrap();
        assert_close(pose.zoom, f.zoom);
        assert_close((0.0 - pose.x) * pose.zoom + 500.0, f.left);
        assert_close((pose.y - 0.0) * pose.zoom + 300.0, f.top);
        assert_eq!(wall.store.fullscreen().unwrap().id.as_deref(), Some("a"));
        assert_eq!(wall.terminals["a"].cols, f.cols);

        let right = f.left + f64::from(f.cols) * 0.6 * f.zoom + f.frame;
        let bottom = f.top + f64::from(f.rows) * 18.0 + f.frame;
        assert!(right <= 1000.0 - pad);
        assert!(bottom <= 600.0 - pad);
        assert!(f.left >= pad);
    }

    #[test]
    fn from_far_out_entry_text_is_at_least_fullscreen_min_line_px() {
        let mut wall = StandIn::new();
        let mut fs = WallFullscreen::new();
        wall.viewport_zoom = 1.0;
        fs.enter(&mut wall, "a");
        assert_eq!(
            fs.state().unwrap().line_px,
            wall.config.fullscreen_min_line_px
        );
    }

    #[test]
    fn leaving_gives_back_canvas_cols_rows_spot_and_camera_pose() {
        let mut wall = StandIn::new();
        let mut fs = WallFullscreen::new();
        fs.enter(&mut wall, "a");
        wall.terminals.get_mut("a").unwrap().position.x = 7.0;
        fs.exit(&mut wall);
        assert_eq!(
            wall.ran.last().unwrap(),
            &vec![
                "terminal.resize".to_owned(),
                "a".to_owned(),
                "80".to_owned(),
                "24".to_owned(),
            ]
        );
        assert_eq!(wall.terminals["a"].position, Point::new(0.0, 0.0));
        assert_eq!(
            *wall.eased.last().unwrap(),
            CameraPose {
                x: 5.0,
                y: -3.0,
                zoom: 15.0,
            }
        );
        assert_eq!(fs.id(), None);
    }

    #[test]
    fn text_keys_step_size_rewrap_and_are_remembered_until_reset() {
        let mut wall = StandIn::new();
        let mut fs = WallFullscreen::new();
        fs.enter(&mut wall, "a");
        let px = fs.text(&mut wall, TextStep::Bigger).unwrap();
        assert_close(px, 18.0 * wall.config.fullscreen_text_step);
        let f = fit_of(px, 0.0, 1000.0, 600.0, wall.config.fullscreen_pad);
        assert_eq!(
            wall.ran.last().unwrap(),
            &vec![
                "terminal.resize".to_owned(),
                "a".to_owned(),
                f.cols.to_string(),
                f.rows.to_string(),
            ]
        );
        assert_close(wall.store.fullscreen_text("a").unwrap(), px);

        fs.exit(&mut wall);
        wall.viewport_zoom = 3.0;
        fs.enter(&mut wall, "a");
        assert_close(fs.state().unwrap().line_px, px);
        assert_eq!(
            fs.text(&mut wall, TextStep::Reset),
            Some(wall.config.fullscreen_min_line_px)
        );
        assert_eq!(wall.store.fullscreen_text("a"), None);
    }

    #[test]
    fn docked_panels_and_pad_narrow_what_fullscreen_fills() {
        let mut wall = StandIn::new();
        let mut fs = WallFullscreen::new();
        wall.store.set_sidebar(SidebarPatch {
            open: Some(true),
            side: Some(PanelSide::Left),
            ..SidebarPatch::default()
        });
        wall.config.fullscreen_pad = 0.0;
        fs.enter(&mut wall, "a");
        let sb_w = crate::dock::DOCK_WIDTHS.sidebar;
        let f = fit_of(18.0, sb_w, 1000.0 - sb_w, 600.0, 0.0);
        assert_eq!(
            wall.ran.last().unwrap(),
            &vec![
                "terminal.resize".to_owned(),
                "a".to_owned(),
                f.cols.to_string(),
                f.rows.to_string(),
            ]
        );
    }

    #[test]
    fn focusing_another_moves_fullscreen_to_it_and_keeps_canvas_pose() {
        let mut wall = StandIn::new();
        let mut fs = WallFullscreen::new();
        fs.enter(&mut wall, "a");
        wall.camera.x = 99.0;
        fs.enter(&mut wall, "b");
        assert!(wall.ran.contains(&vec![
            "terminal.resize".to_owned(),
            "a".to_owned(),
            "80".to_owned(),
            "24".to_owned(),
        ]));
        assert_eq!(fs.id(), Some("b"));
        assert_eq!(wall.focused_id.as_deref(), Some("b"));

        fs.exit(&mut wall);
        assert_eq!(
            *wall.eased.last().unwrap(),
            CameraPose {
                x: 5.0,
                y: -3.0,
                zoom: 15.0,
            }
        );
        assert_eq!(
            wall.ran.last().unwrap(),
            &vec![
                "terminal.resize".to_owned(),
                "b".to_owned(),
                "100".to_owned(),
                "30".to_owned(),
            ]
        );
    }

    #[test]
    fn window_change_refits_once_it_has_settled_not_before() {
        let mut wall = StandIn::new();
        let mut fs = WallFullscreen::new();
        fs.enter(&mut wall, "a");
        let before_len = wall.ran.len();
        wall.view.w = 1400.0;
        fs.tick(&mut wall, 1000.0);
        fs.tick(&mut wall, 1100.0);
        assert!(fs.settling());
        assert_eq!(wall.ran.len(), before_len);
        fs.tick(&mut wall, 1200.0);
        assert!(!fs.settling());
        let f = fit_of(18.0, 0.0, 1400.0, 600.0, wall.config.fullscreen_pad);
        assert_eq!(
            wall.ran.last().unwrap(),
            &vec![
                "terminal.resize".to_owned(),
                "a".to_owned(),
                f.cols.to_string(),
                f.rows.to_string(),
            ]
        );
    }

    #[test]
    fn reload_adopts_saved_fullscreen_and_gone_terminal_ends_it() {
        let mem = MemStorage::default();
        let mut first_wall = StandIn::new_with_storage(mem.clone());
        let mut first_fs = WallFullscreen::new();
        first_fs.enter(&mut first_wall, "a");

        let mut next_wall = StandIn::new_with_storage(mem);
        let mut next_fs = WallFullscreen::new();
        assert_eq!(next_fs.id(), None);
        next_fs.adopt(&mut next_wall, "b");
        assert_eq!(next_fs.id(), None);
        assert!(next_wall.notices.is_empty());

        next_fs.adopt(&mut next_wall, "a");
        assert_eq!(next_fs.id(), Some("a"));
        assert_eq!(
            next_fs.state().unwrap().canvas,
            Some(SavedCanvasPane {
                cols: 80,
                rows: 24,
                x: 0.0,
                y: 0.0,
            })
        );
        assert_eq!(next_wall.notices.len(), 1);
        assert_eq!(
            next_wall.notices[0],
            "fullscreen: name-a — ⌘↵ shows the whole wall again"
        );
        assert!(first_wall.notices.is_empty());

        next_fs.gone(&mut next_wall, "a");
        assert_eq!(next_fs.id(), None);
        assert_eq!(next_wall.store.fullscreen(), None);
        assert_eq!(
            *next_wall.eased.last().unwrap(),
            CameraPose {
                x: 5.0,
                y: -3.0,
                zoom: 15.0,
            }
        );
    }

    #[test]
    fn canvas_body_rect_preserves_pre_fullscreen_canvas_rect() {
        let mut wall = StandIn::new();
        let mut fs = WallFullscreen::new();
        let before = wall.terminal_rect("a").unwrap();
        fs.enter(&mut wall, "a");
        assert!(wall.terminal_rect("a").unwrap().max_x > before.max_x);
        let cb = fs.canvas_body_rect(&wall, None).unwrap();
        assert!(
            (cb.min_x - before.min_x).abs() < 1e-9
                && (cb.max_x - before.max_x).abs() < 1e-9
                && (cb.min_y - before.min_y).abs() < 1e-9
                && (cb.max_y - before.max_y).abs() < 1e-9
        );
    }

    /// `group_screen` with `a` and `b` stacked in column `g-1`, `loose` in
    /// none, and `a` focused.
    fn stacked_screen() -> StandIn {
        let mut wall = StandIn::group_screen();
        wall.store.set_group(
            "g-1",
            WallGroup {
                desk: Default::default(),
                team: None,
                active: None,
                name: String::new(),
                layout: GroupLayout::Stack,
                columns: 1,
                gap: 2.0,
                origin: Some(Point::new(0.0, BAR_ROOM)),
                members: vec!["a".to_owned(), "b".to_owned()],
                split: None,
            },
        );
        wall.focus("a");
        wall
    }

    #[test]
    fn fullscreen_is_always_the_focused_terminal_and_carries_to_the_next_focused() {
        let mut wall = stacked_screen();
        let mut fs = WallFullscreen::new();
        let a_cols = wall.terminals["a"].cols;

        // ⌘↵ on a terminal in a two-member column: the terminal, not the column.
        fs.toggle(&mut wall, None);
        assert_eq!(fs.mode(), Some(FullscreenMode::Single));
        assert_eq!(fs.id(), Some("a"));
        assert!(!fs.maximized());
        assert_eq!(fs.elevated_ids(&wall), ["a"]);
        assert!(wall.z_positions["a"] >= FULLSCREEN_Z);
        assert!(wall.z_positions["b"] < FULLSCREEN_Z);
        assert!(wall.terminals["a"].cols > a_cols);

        // Focus moving carries it: in the column, and out of it.
        wall.focus_terminal(&mut fs, "b");
        assert_eq!(fs.id(), Some("b"));
        assert_eq!(
            wall.terminals["a"].cols, a_cols,
            "a got its canvas size back"
        );
        wall.focus_terminal(&mut fs, "loose");
        assert_eq!(fs.id(), Some("loose"));
        assert!(!fs.maximized());

        // ⌘↵ again: back to the canvas.
        fs.toggle(&mut wall, None);
        assert!(!fs.active());
    }

    #[test]
    fn maximize_fills_the_view_with_the_column_and_carries_to_the_focused_ones_column() {
        let mut wall = stacked_screen();
        let mut fs = WallFullscreen::new();
        let (a_cols, b_cols) = (wall.terminals["a"].cols, wall.terminals["b"].cols);

        assert!(fs.toggle_maximize(&mut wall, None));
        assert_eq!(fs.mode(), Some(FullscreenMode::Group));
        assert_eq!(fs.group_id(), Some("g-1"));
        assert!(fs.maximized());
        assert!(wall.z_positions["a"] >= FULLSCREEN_Z);
        assert!(wall.z_positions["b"] >= FULLSCREEN_Z);
        assert!(wall.z_positions["loose"] < FULLSCREEN_Z);
        assert!(wall.terminals["a"].cols > a_cols);
        // One column: its members one above the other, as wide as each other.
        assert_eq!(wall.terminals["a"].cols, wall.terminals["b"].cols);
        assert_eq!(
            wall.terminals["a"].position.x,
            wall.terminals["b"].position.x
        );
        assert!(wall.terminals["a"].position.y > wall.terminals["b"].position.y);

        // Focus inside the column stays; outside, the mode goes to that
        // terminal's column (alone when it is in none), and back.
        wall.focus_terminal(&mut fs, "b");
        assert_eq!(fs.group_id(), Some("g-1"));
        wall.focus_terminal(&mut fs, "loose");
        assert_eq!(fs.mode(), Some(FullscreenMode::Single));
        assert_eq!(fs.id(), Some("loose"));
        assert!(fs.maximized(), "a lone terminal maximized, not fullscreen");
        assert_eq!(wall.terminals["a"].cols, a_cols);
        wall.focus_terminal(&mut fs, "a");
        assert_eq!(fs.group_id(), Some("g-1"));

        // ⌘↵ from the maximized column: the terminal alone, and back to it.
        fs.toggle(&mut wall, None);
        assert_eq!(fs.id(), Some("a"));
        assert!(!fs.maximized());
        assert_eq!(fs.state().unwrap().return_group.as_deref(), Some("g-1"));
        fs.toggle(&mut wall, None);
        assert_eq!(fs.group_id(), Some("g-1"));
        assert!(fs.maximized());

        // ⌘⇧↵ again: the canvas, every size given back.
        assert!(!fs.toggle_maximize(&mut wall, None));
        assert!(!fs.active());
        assert_eq!(
            (wall.terminals["a"].cols, wall.terminals["b"].cols),
            (a_cols, b_cols)
        );
    }

    #[test]
    fn a_maximized_tabs_column_takes_the_tab_focus_switches_to() {
        let mut wall = stacked_screen();
        let mut g = wall.store.group("g-1").unwrap().clone();
        g.layout = GroupLayout::Tabs;
        wall.store.set_group("g-1", g);
        let b_cols = wall.terminals["b"].cols;
        let mut fs = WallFullscreen::new();
        assert!(fs.toggle_maximize(&mut wall, None));
        assert_eq!(fs.elevated_ids(&wall), ["a"]);

        // A tab switch (the column's shown tab) then focus: b is taken in, a
        // given back.
        let mut g = wall.store.group("g-1").unwrap().clone();
        g.active = Some("b".into());
        wall.store.set_group("g-1", g);
        let a_cols_maxed = wall.terminals["a"].cols;
        wall.focus_terminal(&mut fs, "b");
        assert_eq!(fs.group_id(), Some("g-1"));
        assert_eq!(fs.elevated_ids(&wall), ["b"]);
        assert!(wall.terminals["b"].cols > b_cols);
        assert!(
            wall.terminals["a"].cols < a_cols_maxed,
            "a got its size back"
        );
        fs.exit(&mut wall);
        assert_eq!(wall.terminals["b"].cols, b_cols);
    }

    #[test]
    fn fullscreen_and_maximize_keep_clear_of_the_ui_covering_the_left() {
        let mut wall = stacked_screen();
        let mut fs = WallFullscreen::new();
        fs.toggle(&mut wall, None);
        let wide = fs.area(&wall);
        let cols = wall.terminals["a"].cols;
        fs.exit(&mut wall);

        wall.ui_covers.left = 300.0;
        fs.toggle(&mut wall, None);
        let area = fs.area(&wall);
        assert_eq!(area.left, 300.0);
        assert_eq!(area.width, wide.width - 300.0);
        assert!(
            wall.terminals["a"].cols < cols,
            "re-wrapped to the narrower area"
        );
        // The camera centres it in the area beside the UI.
        let pose = *wall.eased.last().unwrap();
        let body = wall.terminal_rect("a").unwrap();
        let left_px = (body.min_x - pose.x) * pose.zoom + wall.view.w / 2.0;
        assert!(left_px >= 300.0, "{left_px}");

        assert!(fs.toggle_maximize(&mut wall, None));
        assert_eq!(fs.area(&wall).left, 300.0);
    }

    #[test]
    fn fullscreen_and_maximize_keep_clear_of_bottom_and_top_ui_covers() {
        let mut wall = stacked_screen();
        let mut fs = WallFullscreen::new();
        fs.toggle(&mut wall, None);
        let full_area = fs.area(&wall);
        let full_rows = wall.terminals["a"].rows;
        fs.exit(&mut wall);

        wall.ui_covers = UiCovers {
            left: 44.0,
            right: 0.0,
            top: 32.0,
            bottom: 80.0,
        };
        fs.toggle(&mut wall, None);
        let area = fs.area(&wall);
        assert_eq!(area.left, 44.0);
        assert_eq!(area.top, 32.0);
        assert_eq!(area.width, full_area.width - 44.0);
        assert_eq!(area.height, full_area.height - 32.0 - 80.0);
        assert!(
            wall.terminals["a"].rows < full_rows,
            "re-wrapped shorter for top+bottom covers: {} < {full_rows}",
            wall.terminals["a"].rows
        );
        let pose = *wall.eased.last().unwrap();
        let body = wall.terminal_rect("a").unwrap();
        let top_px = wall.view.h / 2.0 - (body.max_y - pose.y) * pose.zoom;
        let bottom_px = wall.view.h / 2.0 - (body.min_y - pose.y) * pose.zoom;
        assert!(top_px >= 32.0 - 0.5, "below top cover: {top_px}");
        assert!(
            bottom_px <= wall.view.h - 80.0 + 0.5,
            "above bottom cover: {bottom_px} <= {}",
            wall.view.h - 80.0
        );

        assert!(fs.toggle_maximize(&mut wall, None));
        let max_area = fs.area(&wall);
        assert_eq!(max_area.top, 32.0);
        assert_eq!(max_area.height, full_area.height - 32.0 - 80.0);
        let max_pose = *wall.eased.last().unwrap();
        for id in ["a", "b"] {
            let win = wall.window_rect(id, max_pose.zoom).unwrap();
            let top_px = wall.view.h / 2.0 - (win.max_y - max_pose.y) * max_pose.zoom;
            let bottom_px = wall.view.h / 2.0 - (win.min_y - max_pose.y) * max_pose.zoom;
            assert!(top_px >= 32.0 - 0.5, "{id} below top cover: {top_px}");
            assert!(
                bottom_px <= wall.view.h - 80.0 + 0.5,
                "{id} above bottom cover: {bottom_px} <= {}",
                wall.view.h - 80.0
            );
        }
    }

    #[test]
    fn group_fullscreen_hide_recovery_and_reload_adoption() {
        let mem = MemStorage::default();
        let mut wall = StandIn::new_with_storage(mem.clone());
        wall.store.set_group(
            "g-1",
            WallGroup {
                desk: Default::default(),
                team: None,
                active: None,
                name: "ops".to_owned(),
                layout: GroupLayout::Stack,
                columns: 2,
                gap: 2.0,
                origin: Some(Point::new(0.0, BAR_ROOM)),
                members: vec!["a".to_owned(), "b".to_owned()],
                split: None,
            },
        );
        let mut fs = WallFullscreen::new();
        assert!(fs.enter_group(&mut wall, "g-1"));
        assert!(fs.has(&wall, "a") && fs.has(&wall, "b"));

        // Reload adopts group fullscreen on the first member and emits one notice; second member re-fits silently.
        let mut reloaded_wall = StandIn::new_with_storage(mem);
        let mut reloaded_fs = WallFullscreen::new();
        reloaded_fs.adopt(&mut reloaded_wall, "a");
        assert_eq!(reloaded_fs.group_id(), Some("g-1"));
        assert_eq!(
            reloaded_wall.notices,
            vec!["maximized: ops — ⌘⇧↵ shows the whole wall again"]
        );
        reloaded_fs.adopt(&mut reloaded_wall, "b");
        assert_eq!(reloaded_wall.notices.len(), 1);

        // Hiding 'a' restores 'a' to 80×24 while keeping 'b' in group fullscreen; hiding 'b' exits.
        reloaded_fs.on_hide(&mut reloaded_wall, "a");
        reloaded_wall.store.set_hidden("a", true);
        reloaded_fs.after_member_left(&mut reloaded_wall);
        assert_eq!(
            (
                reloaded_wall.terminals["a"].cols,
                reloaded_wall.terminals["a"].rows
            ),
            (80, 24)
        );
        assert!(reloaded_fs.active());
        assert_eq!(reloaded_fs.elevated_ids(&reloaded_wall), vec!["b"]);

        reloaded_fs.on_hide(&mut reloaded_wall, "b");
        reloaded_wall.store.set_hidden("b", true);
        reloaded_fs.after_member_left(&mut reloaded_wall);
        assert!(!reloaded_fs.active());
    }
}
