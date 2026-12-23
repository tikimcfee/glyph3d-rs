//! Host-side Stage dock sidebar configuration, WM layer synchronization, open-surface enumeration,
//! and pointer interaction controller (resize-edge drag, left/right move drag, scroll, and clicks).

use std::collections::{BTreeSet, HashSet};
use std::time::Instant;

use glam::Vec2;
use glyph_port::MouseButton;
use glyph_ui::{
    DockListScrollBounds, DockSide, DockSurfaceEntry, DockTab, DockViewportBounds, ScrollState,
    UiDrawList, DOCK_COLLAPSED_TAB_SIZE, DOCK_RESIZE_EDGE_PX,
};
use glyph_wm::{
    LayerAnchor, LayerSurfaceId, OutputId, Rect2D, Window, WindowId, WmAction, WmState,
};
use serde::{Deserialize, Serialize};
use winit::window::CursorIcon;

use crate::context_menu::MenuTarget;
use crate::input::{parse_hud_hit_action, HostKeyCommand, VerticalWheel};
use crate::providers::HostProvider;

/// Minimum expanded dock sidebar width in logical pixels.
pub const DOCK_MIN_WIDTH: f32 = 180.0;
/// Maximum expanded dock sidebar width in logical pixels.
pub const DOCK_MAX_WIDTH: f32 = 480.0;
/// Default expanded dock sidebar width in logical pixels.
pub const DOCK_DEFAULT_WIDTH: f32 = 240.0;
/// Maximum share of output logical width the expanded dock may occupy on narrow viewports.
pub const DOCK_MAX_VIEWPORT_FRACTION: f32 = 0.45;
/// Pointer drag distance (logical px) before a header press becomes a Left <-> Right move drag.
pub const DOCK_MOVE_DEADZONE_PX: f32 = 6.0;

/// Sorting mode for the Stage dock sidebar's Machine -> Group -> Terminal tree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DockGroupSort {
    /// Local machine first, then remote machines A-Z (online before offline); within each
    /// machine `default` -> `agents` -> A-Z groups; open panes first, then hidden A-Z.
    #[default]
    Host,
    /// Machines and groups containing the focused or active-workspace pane bubble to the top,
    /// then other open-pane groups, then hidden-only / empty groups.
    Active,
    /// Alphabetical A-Z by machine name, group name, and terminal display title.
    Name,
}

impl DockGroupSort {
    /// Cycle to the next sort mode (`Host -> Active -> Name -> Host`).
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Host => Self::Active,
            Self::Active => Self::Name,
            Self::Name => Self::Host,
        }
    }

    /// Short display label rendered on the `GROUPS` sort chip.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Host => "Host",
            Self::Active => "Active",
            Self::Name => "Name",
        }
    }

    /// Canonical lowercase serialization token (`"host"`, `"active"`, `"name"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Active => "active",
            Self::Name => "name",
        }
    }

    /// Parse a case-insensitive sort mode name.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "host" => Some(Self::Host),
            "active" => Some(Self::Active),
            "name" => Some(Self::Name),
            _ => None,
        }
    }
}

impl Serialize for DockGroupSort {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for DockGroupSort {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "invalid dock.group_sort {raw:?} (expected 'host', 'active', or 'name')"
            ))
        })
    }
}

/// Live-patchable and persistable configuration for the Stage dock sidebar and minimap toggle.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DockConfig {
    /// Which screen edge the dock sidebar attaches to (`left` or `right`).
    pub side: DockSide,
    /// Expanded sidebar width in logical pixels (`180.0..=480.0`).
    pub width: f32,
    /// Whether the dock sidebar is collapsed to its compact edge pull-tab.
    pub collapsed: bool,
    /// Whether the Stage minimap overlay is visible.
    pub minimap_visible: bool,
    /// Whether hidden (unmounted/background) terminal rows are shown in the dock `GROUPS` tree.
    #[serde(default)]
    pub show_hidden_terminals: bool,
    /// Ordering mode for machines, groups, and terminals in the dock `GROUPS` tree.
    #[serde(default)]
    pub group_sort: DockGroupSort,
}

impl Default for DockConfig {
    fn default() -> Self {
        Self {
            side: DockSide::Left,
            width: DOCK_DEFAULT_WIDTH,
            collapsed: false,
            minimap_visible: true,
            show_hidden_terminals: false,
            group_sort: DockGroupSort::Host,
        }
    }
}

impl DockConfig {
    /// Validate this dock config directly without constructing a full `StageLiveConfig`.
    pub fn validate(&self) -> Result<(), String> {
        if self.width.is_finite() && (DOCK_MIN_WIDTH..=DOCK_MAX_WIDTH).contains(&self.width) {
            Ok(())
        } else {
            Err(format!(
                "dock.width must be in [{DOCK_MIN_WIDTH}, {DOCK_MAX_WIDTH}] (got {})",
                self.width
            ))
        }
    }
}

/// Effective upper width limit for an output of logical width `viewport_width`.
#[must_use]
pub fn max_dock_width_for_viewport(viewport_width: f32) -> f32 {
    if !viewport_width.is_finite() || viewport_width <= 0.0 {
        return DOCK_MAX_WIDTH;
    }
    let viewport_cap = (viewport_width * DOCK_MAX_VIEWPORT_FRACTION).min(DOCK_MAX_WIDTH);
    if viewport_width * 0.8 < DOCK_MIN_WIDTH {
        (viewport_width * 0.8).max(1.0)
    } else {
        viewport_cap.max(DOCK_MIN_WIDTH)
    }
}

/// Effective rendered/exclusive width for `configured_width` on an output of `viewport_width`.
#[must_use]
pub fn effective_dock_width(configured_width: f32, viewport_width: f32) -> f32 {
    let base = if configured_width.is_finite() {
        configured_width.clamp(DOCK_MIN_WIDTH, DOCK_MAX_WIDTH)
    } else {
        DOCK_DEFAULT_WIDTH
    };
    let hi = max_dock_width_for_viewport(viewport_width);
    let lo = DOCK_MIN_WIDTH.min(hi);
    base.clamp(lo, hi)
}

/// Compute `(anchor, size, exclusive_zone)` for the dock's `LayerSurface` on an output of
/// `viewport_width`.
#[must_use]
pub fn dock_layer_layout(cfg: &DockConfig, viewport_width: f32) -> (LayerAnchor, (f32, f32), f32) {
    if cfg.collapsed {
        let anchor = LayerAnchor {
            top: false,
            bottom: false,
            left: cfg.side == DockSide::Left,
            right: cfg.side == DockSide::Right,
        };
        (anchor, DOCK_COLLAPSED_TAB_SIZE, 0.0)
    } else {
        let anchor = match cfg.side {
            DockSide::Left => LayerAnchor::LEFT_RAIL,
            DockSide::Right => LayerAnchor::RIGHT_RAIL,
        };
        let w = effective_dock_width(cfg.width, viewport_width);
        (anchor, (w, 0.0), w)
    }
}

/// Update one output's dock `LayerSurface` geometry (`anchor`, `size`, `exclusive_zone`,
/// `visible`) for a target `viewport_width` WITHOUT calling `wm.relayout_all()`.
///
/// Used before `WmAction::ResizeOutput` so one OS window resize computes layout once with the
/// already-clamped dock exclusive zone instead of emitting Configure #1 (old dock width) followed
/// by Configure #2 (new clamped dock width).
pub fn sync_output_dock_layer_for_width(
    wm: &mut WmState,
    dock_layer_id: LayerSurfaceId,
    cfg: &DockConfig,
    viewport_width: f32,
) -> bool {
    let (anchor, size, exclusive_zone) = dock_layer_layout(cfg, viewport_width);
    let Some(layer) = wm.layers.get_mut(&dock_layer_id) else {
        return false;
    };
    let geom_changed = layer.anchor != anchor
        || (layer.size.0 - size.0).abs() > 1e-3
        || (layer.size.1 - size.1).abs() > 1e-3
        || (layer.exclusive_zone - exclusive_zone).abs() > 1e-3
        || !layer.visible;
    if geom_changed {
        layer.anchor = anchor;
        layer.size = size;
        layer.exclusive_zone = exclusive_zone;
        layer.visible = true;
    }
    geom_changed
}

/// Synchronize one output's dock and minimap `LayerSurface` entries in `wm` to match `cfg`.
///
/// Returns `true` when any layer geometry or visibility changed.
pub fn sync_output_dock_and_minimap_layers(
    wm: &mut WmState,
    dock_layer_id: LayerSurfaceId,
    minimap_layer_id: LayerSurfaceId,
    cfg: &DockConfig,
) -> bool {
    let mut changed = false;

    if let Some(output_id) = wm.layers.get(&dock_layer_id).map(|l| l.output) {
        let viewport_w = wm
            .outputs
            .get(&output_id)
            .map_or(1600.0, |o| o.logical_size.0);
        changed |= sync_output_dock_layer_for_width(wm, dock_layer_id, cfg, viewport_w);
    }

    if wm
        .layers
        .get(&minimap_layer_id)
        .is_some_and(|l| l.visible != cfg.minimap_visible)
    {
        wm.dispatch(WmAction::SetLayerVisible {
            id: minimap_layer_id,
            visible: cfg.minimap_visible,
        });
        changed = true;
    }

    if changed {
        wm.relayout_all();
    }
    changed
}

/// Compact uppercase kind badge for a host surface provider.
#[must_use]
pub fn provider_kind_badge(provider: Option<&HostProvider>, app_id: &str) -> String {
    match provider {
        Some(HostProvider::Terminal(t)) => {
            if t.is_remote() {
                "RMT".to_owned()
            } else {
                "TERM".to_owned()
            }
        }
        Some(HostProvider::Scene3D(_)) => "REPO".to_owned(),
        Some(HostProvider::Wayland(_)) => "APP".to_owned(),
        Some(HostProvider::ExternalRing(_)) => "RING".to_owned(),
        Some(HostProvider::RemoteStream(_)) => "STRM".to_owned(),
        Some(HostProvider::RemoteMedia(m)) => {
            if m.app_id() == "glyph.desk" {
                "DESK".to_owned()
            } else {
                "VID".to_owned()
            }
        }
        None => {
            let clean: String = app_id
                .chars()
                .filter(char::is_ascii_alphanumeric)
                .take(4)
                .collect::<String>()
                .to_ascii_uppercase();
            if clean.is_empty() {
                "WIN".to_owned()
            } else {
                clean
            }
        }
    }
}

/// Enumerate every open window/surface hosted on `output_id` (across all workspaces, including
/// inactive tabs in tabbed columns and floating windows) in deterministic workspace order.
#[must_use]
pub fn collect_dock_surfaces<F>(
    wm: &WmState,
    output_id: OutputId,
    mut describe: F,
) -> Vec<DockSurfaceEntry>
where
    F: FnMut(&Window) -> (String, Option<(String, [f32; 4])>),
{
    let Some(out) = wm.outputs.get(&output_id) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    let mut seen: HashSet<WindowId> = HashSet::new();

    for &ws_id in &out.workspaces {
        let Some(ws) = wm.workspaces.get(&ws_id) else {
            continue;
        };
        let on_active_workspace = ws_id == out.active_workspace;

        ws.layout.for_each_window(&mut |wid| {
            if !seen.insert(wid) {
                return;
            }
            let Some(win) = wm.windows.get(&wid) else {
                return;
            };
            let (kind_badge, status_badge) = describe(win);
            entries.push(DockSurfaceEntry {
                window_id: wid.0,
                workspace_id: ws_id.0,
                workspace_name: ws.name.clone(),
                on_active_workspace,
                title: win.title.clone(),
                kind_badge,
                focused: win.flags.focused,
                urgent: win.flags.urgent,
                floating: false,
                inactive_tab: !win.visible,
                status_badge,
                kill_armed_progress: 0.0,
            });
        });

        for &wid in &ws.floating {
            if !seen.insert(wid) {
                continue;
            }
            let Some(win) = wm.windows.get(&wid) else {
                continue;
            };
            let (kind_badge, status_badge) = describe(win);
            entries.push(DockSurfaceEntry {
                window_id: wid.0,
                workspace_id: ws_id.0,
                workspace_name: ws.name.clone(),
                on_active_workspace,
                title: win.title.clone(),
                kind_badge,
                focused: win.flags.focused,
                urgent: win.flags.urgent,
                floating: true,
                inactive_tab: false,
                status_badge,
                kill_armed_progress: 0.0,
            });
        }
    }

    entries
}

/// High-level action emitted by [`DockController`] in response to pointer clicks/drags.
#[derive(Clone, Debug, PartialEq)]
pub enum DockAction {
    Wm(WmAction),
    /// Direct host command forwarded straight to `StageApp::dispatch_host_key_command`.
    Host(HostKeyCommand),
    FocusSurface(WindowId),
    CloseSurface(WindowId),
    AttachHidden(String),
    KillHidden(String),
    /// Fold or unfold a group in the list.
    FoldGroup(String),
    /// Fold or unfold a machine section in the list (`dock:machine:<host>`).
    ToggleMachine(String),
    /// Open the Spawn Modal pre-targeted to `<host>` (`dock:spawn_host:<host>`).
    SpawnOnHost(String),
    /// Toggle visibility of hidden (unmounted/background) terminal rows (`dock:toggle_hidden_terminals`).
    ToggleHiddenTerminals,
    /// Cycle the `GROUPS` tree sort mode (`Host -> Active -> Name`, `dock:cycle_group_sort`).
    CycleGroupSort,
    /// Two-step stop of a whole group.
    StopGroup(String),
    ToggleCollapse,
    FlipSide,
    SetSide(DockSide),
    SetWidth(f32),
    ToggleMinimap,
    /// Switch active sidebar tab (`Workspace` or `Apps`).
    SetTab(DockTab),
    /// Toggle Pause/Resume (`enabled`) on a loaded resident live program.
    ToggleLiveApp(String),
    /// Toggle Keep/Drop persistence on a loaded resident live program (`live/<name>.rs`).
    ToggleKeepLiveApp(String),
    /// Unload a resident live program with immediate teardown.
    UnloadLiveApp(String),
    /// A right-click on a window or terminal row: the context menu for it.
    ContextMenu(MenuTarget),
}

/// Default discrete wheel steps (logical px per notch) for each dock list viewport.
const DOCK_SURFACE_WHEEL_PX: f32 = 46.0;
const DOCK_HIDDEN_WHEEL_PX: f32 = 40.0;
const DOCK_APP_WHEEL_PX: f32 = 53.0;

/// Outcome of routing one pointer event through [`DockController`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DockPointerOutcome {
    pub consumed: bool,
    pub actions: Vec<DockAction>,
    pub cursor: Option<CursorIcon>,
    /// Live dock geometry or visibility changed (needs layer relayout/redraw).
    pub config_mutated: bool,
    /// A discrete button toggle or completed drag changed `DockConfig` and should be persisted to
    /// `stage.json` (`false` during mid-drag motion or when a drag returned to its starting value).
    pub config_committed: bool,
    pub redraw: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum DockDragState {
    Idle,
    /// Press landed inside the dock on a non-drag region; swallow matching release.
    ButtonCapture {
        output: OutputId,
        button: MouseButton,
    },
    /// Dragging the inner vertical edge to adjust sidebar width live.
    Resize {
        output: OutputId,
        side: DockSide,
        start_x: f32,
        start_width: f32,
        original_width: f32,
    },
    /// Left press landed on the header move grip; promotes to `MoveSide` past deadzone.
    PendingMove {
        output: OutputId,
        start_pt: Vec2,
        original_side: DockSide,
    },
    /// Actively dragging the dock across the viewport midpoint to snap Left <-> Right.
    MoveSide {
        output: OutputId,
        original_side: DockSide,
    },
}

/// Pure, deterministic Stage dock sidebar controller (config + resize/move drag + smooth scroll).
#[derive(Clone, Debug)]
pub struct DockController {
    config: DockConfig,
    active_tab: DockTab,
    surface_scroll: ScrollState,
    hidden_scroll: ScrollState,
    app_scroll: ScrollState,
    collapsed_machines: BTreeSet<String>,
    drag: DockDragState,
}

impl Default for DockController {
    fn default() -> Self {
        Self::new(DockConfig::default())
    }
}

/// Test whether `screen_px` lies on the expanded dock's inner resize edge.
#[must_use]
pub fn is_on_dock_resize_edge(side: DockSide, dock_rect: Rect2D, screen_px: Vec2) -> bool {
    if !dock_rect.contains(screen_px) || dock_rect.width <= 0.0 || dock_rect.height <= 0.0 {
        return false;
    }
    let edge_w = DOCK_RESIZE_EDGE_PX.min(dock_rect.width * 0.25);
    match side {
        DockSide::Left => screen_px.x >= dock_rect.right() - edge_w,
        DockSide::Right => screen_px.x <= dock_rect.x + edge_w,
    }
}

/// Parse a dock hit-box id emitted by `glyph_ui::build_dock_sidebar` / `build_dock_collapsed_tab`.
#[must_use]
pub fn parse_dock_hit_action(hit_id: &str) -> Option<DockAction> {
    match hit_id {
        "dock:toggle_collapse" => return Some(DockAction::ToggleCollapse),
        "dock:flip_side" => return Some(DockAction::FlipSide),
        "dock:toggle_fit_all" => return Some(DockAction::Wm(WmAction::ToggleFitAllOverview)),
        "dock:toggle_minimap" => return Some(DockAction::ToggleMinimap),
        "dock:toggle_settings" => return Some(DockAction::Host(HostKeyCommand::ToggleSettings)),
        "dock:toggle_hidden_terminals" => return Some(DockAction::ToggleHiddenTerminals),
        "dock:cycle_group_sort" => return Some(DockAction::CycleGroupSort),
        "dock:spawn_terminal" => return Some(DockAction::Host(HostKeyCommand::SpawnTerminal)),
        "dock:spawn_agent" => {
            return Some(DockAction::Host(HostKeyCommand::OpenSpawnModal {
                mode: Some(glyph_ui::SpawnMode::Agent),
                host: None,
            }))
        }
        "dock:spawn_repo" => return Some(DockAction::Host(HostKeyCommand::SpawnRepoScene)),
        "dock:toggle_palette" => return Some(DockAction::Host(HostKeyCommand::TogglePalette)),
        "dock:tab:workspace" => return Some(DockAction::SetTab(DockTab::Workspace)),
        "dock:tab:apps" => return Some(DockAction::SetTab(DockTab::Apps)),
        _ => {}
    }
    if let Some(rest) = hit_id.strip_prefix("dock:machine:") {
        return (!rest.is_empty()).then(|| DockAction::ToggleMachine(rest.to_owned()));
    }
    if let Some(rest) = hit_id.strip_prefix("dock:spawn_host:") {
        return (!rest.is_empty()).then(|| DockAction::SpawnOnHost(rest.to_owned()));
    }
    if let Some(rest) = hit_id.strip_prefix("dock:stream_desk:") {
        return (!rest.is_empty()).then(|| {
            DockAction::Host(HostKeyCommand::ConnectRemoteStream(format!(
                "desk://{rest}"
            )))
        });
    }
    if let Some(rest) = hit_id.strip_prefix("dock:stream_virtual:") {
        return (!rest.is_empty()).then(|| {
            DockAction::Host(HostKeyCommand::ConnectRemoteStream(format!(
                "desk://{rest}/virtual"
            )))
        });
    }
    if let Some(rest) = hit_id.strip_prefix("dock:app:toggle:") {
        return (!rest.is_empty()).then(|| DockAction::ToggleLiveApp(rest.to_owned()));
    }
    if let Some(rest) = hit_id.strip_prefix("dock:app:keep:") {
        return (!rest.is_empty()).then(|| DockAction::ToggleKeepLiveApp(rest.to_owned()));
    }
    if let Some(rest) = hit_id.strip_prefix("dock:app:unload:") {
        return (!rest.is_empty()).then(|| DockAction::UnloadLiveApp(rest.to_owned()));
    }
    if let Some(rest) = hit_id.strip_prefix("dock:win:") {
        let id = rest.parse::<u64>().ok()?;
        return Some(DockAction::FocusSurface(WindowId(id)));
    }
    if let Some(rest) = hit_id.strip_prefix("dock:close:") {
        let id = rest.parse::<u64>().ok()?;
        return Some(DockAction::CloseSurface(WindowId(id)));
    }
    if let Some(rest) = hit_id.strip_prefix("dock:attach:") {
        if !rest.is_empty() {
            return Some(DockAction::AttachHidden(rest.to_owned()));
        }
        return None;
    }
    if let Some(rest) = hit_id.strip_prefix("dock:group:") {
        return (!rest.is_empty()).then(|| DockAction::FoldGroup(rest.to_owned()));
    }
    if let Some(rest) = hit_id.strip_prefix("dock:spawn_group:") {
        return (!rest.is_empty())
            .then(|| DockAction::Host(HostKeyCommand::SpawnInGroup(rest.to_owned())));
    }
    if let Some(rest) = hit_id.strip_prefix("dock:stop_group:") {
        return (!rest.is_empty()).then(|| DockAction::StopGroup(rest.to_owned()));
    }
    if let Some(rest) = hit_id.strip_prefix("dock:kill_hidden:") {
        if !rest.is_empty() {
            return Some(DockAction::KillHidden(rest.to_owned()));
        }
        return None;
    }
    parse_hud_hit_action(hit_id).map(DockAction::Wm)
}

/// What a right-click on dock hit id `hit_id` opens the context menu on: a terminal row of the
/// group list (`dock:attach:<group>/<id>`, with or without a window, or its kill button) or a
/// row of the window list (`dock:win:<id>`, or its close button).
fn context_menu_target(hit_id: &str) -> Option<MenuTarget> {
    match parse_dock_hit_action(hit_id)? {
        DockAction::AttachHidden(key) | DockAction::KillHidden(key) => {
            Some(MenuTarget::DockTerminal(key))
        }
        DockAction::FocusSurface(win) | DockAction::CloseSurface(win) => {
            Some(MenuTarget::DockWindow(win))
        }
        _ => None,
    }
}

impl DockController {
    /// Construct a dock controller from initial validated [`DockConfig`].
    #[must_use]
    pub fn new(config: DockConfig) -> Self {
        Self {
            config,
            active_tab: DockTab::Workspace,
            surface_scroll: ScrollState::with_line_height(DOCK_SURFACE_WHEEL_PX),
            hidden_scroll: ScrollState::with_line_height(DOCK_HIDDEN_WHEEL_PX),
            app_scroll: ScrollState::with_line_height(DOCK_APP_WHEEL_PX),
            collapsed_machines: BTreeSet::new(),
            drag: DockDragState::Idle,
        }
    }

    /// Normalize a host name for case-insensitive collapsed-machine lookup.
    fn machine_key(host: &str) -> String {
        host.trim().to_ascii_lowercase()
    }

    /// Whether the machine section `host` is currently folded in the dock `GROUPS` tree.
    #[must_use]
    pub fn is_machine_collapsed(&self, host: &str) -> bool {
        self.collapsed_machines.contains(&Self::machine_key(host))
    }

    /// Fold or unfold machine section `host`, returning the new folded state.
    pub fn toggle_machine_collapsed(&mut self, host: &str) -> bool {
        let key = Self::machine_key(host);
        if key.is_empty() {
            return false;
        }
        if self.collapsed_machines.remove(&key) {
            false
        } else {
            self.collapsed_machines.insert(key);
            true
        }
    }

    /// Persisted set of folded machine keys (lowercased host names).
    #[must_use]
    pub fn collapsed_machines(&self) -> &BTreeSet<String> {
        &self.collapsed_machines
    }

    /// Restore folded machine keys from session state.
    pub fn set_collapsed_machines(&mut self, hosts: BTreeSet<String>) {
        self.collapsed_machines = hosts
            .into_iter()
            .map(|h| Self::machine_key(&h))
            .filter(|k| !k.is_empty())
            .collect();
    }

    #[must_use]
    pub fn config(&self) -> &DockConfig {
        &self.config
    }

    #[must_use]
    pub fn active_tab(&self) -> DockTab {
        self.active_tab
    }

    pub fn set_active_tab(&mut self, tab: DockTab) {
        self.active_tab = tab;
    }

    pub fn set_config(&mut self, config: DockConfig) {
        if config != self.config {
            self.drag = DockDragState::Idle;
        }
        self.config = config;
    }

    #[must_use]
    pub fn surface_scroll_px(&self) -> f32 {
        self.surface_scroll.offset_px()
    }

    #[must_use]
    pub fn hidden_scroll_px(&self) -> f32 {
        self.hidden_scroll.offset_px()
    }

    #[must_use]
    pub fn app_scroll_px(&self) -> f32 {
        self.app_scroll.offset_px()
    }

    /// Sync live pixel `(content_height, viewport_height)` bounds for the currently visible dock
    /// tab so shrinking lists or resizing the output never leave stale scroll overshoot.
    pub fn sync_scroll_bounds(&mut self, bounds: DockListScrollBounds) {
        match self.active_tab {
            DockTab::Workspace => {
                self.sync_surface_bounds(bounds.open_surfaces);
                self.sync_hidden_bounds(bounds.hidden_terminals);
            }
            DockTab::Apps => {
                self.sync_app_bounds(bounds.live_apps);
            }
        }
    }

    /// Sync pixel scroll bounds for `OTHER WINDOWS`.
    pub fn sync_surface_bounds(&mut self, bounds: DockViewportBounds) {
        self.surface_scroll
            .set_bounds(bounds.content_height, bounds.viewport_height);
    }

    /// Sync pixel scroll bounds for `GROUPS`.
    pub fn sync_hidden_bounds(&mut self, bounds: DockViewportBounds) {
        self.hidden_scroll
            .set_bounds(bounds.content_height, bounds.viewport_height);
    }

    /// Sync pixel scroll bounds for `RESIDENT APPS`.
    pub fn sync_app_bounds(&mut self, bounds: DockViewportBounds) {
        self.app_scroll
            .set_bounds(bounds.content_height, bounds.viewport_height);
    }

    /// Whether any dock list scroll ease is currently animating.
    #[must_use]
    pub fn is_scroll_animating(&self) -> bool {
        self.surface_scroll.is_animating()
            || self.hidden_scroll.is_animating()
            || self.app_scroll.is_animating()
    }

    /// Start a deterministic discrete-wheel smooth scroll ease on `hidden_scroll` (`GROUPS` list)
    /// for unit tests.
    #[cfg(test)]
    pub fn start_hidden_scroll_ease_for_test(
        &mut self,
        content_height: f32,
        viewport_height: f32,
        lines: f32,
        now: std::time::Instant,
    ) {
        self.hidden_scroll
            .set_bounds(content_height, viewport_height);
        let _ = self.hidden_scroll.on_line_delta(lines, now);
    }

    /// Advance all active dock scroll eases by `dt_secs`, returning `(moved, still_animating)`.
    pub fn step_scroll(&mut self, dt_secs: f32) -> (bool, bool) {
        let (m1, a1) = self.surface_scroll.step_with_change(dt_secs);
        let (m2, a2) = self.hidden_scroll.step_with_change(dt_secs);
        let (m3, a3) = self.app_scroll.step_with_change(dt_secs);
        (m1 || m2 || m3, a1 || a2 || a3)
    }

    /// Snap any in-flight dock scroll eases immediately (used when `anim.enabled == false`).
    pub fn snap_scroll(&mut self) -> bool {
        let s1 = self.surface_scroll.snap();
        let s2 = self.hidden_scroll.snap();
        let s3 = self.app_scroll.snap();
        s1 || s2 || s3
    }

    /// Whether a dock pointer capture, resize drag, or side-move drag is active.
    #[must_use]
    pub fn is_pointer_active(&self) -> bool {
        !matches!(self.drag, DockDragState::Idle)
    }

    /// Whether a resize or Left <-> Right move drag is actively underway (cancellable by `Escape`).
    #[must_use]
    pub fn is_dragging(&self) -> bool {
        matches!(
            self.drag,
            DockDragState::Resize { .. }
                | DockDragState::PendingMove { .. }
                | DockDragState::MoveSide { .. }
        )
    }

    /// Whether the user is actively moving the dock Left <-> Right.
    #[must_use]
    pub fn is_moving(&self) -> bool {
        matches!(self.drag, DockDragState::MoveSide { .. })
    }

    /// Whether the user is actively dragging the inner resize edge.
    #[must_use]
    pub fn is_resizing(&self) -> bool {
        matches!(self.drag, DockDragState::Resize { .. })
    }

    /// Toggle dock collapsed <-> expanded.
    pub fn toggle_collapsed(&mut self) -> bool {
        self.config.collapsed = !self.config.collapsed;
        self.drag = DockDragState::Idle;
        self.config.collapsed
    }

    /// Toggle minimap visibility.
    pub fn toggle_minimap(&mut self) -> bool {
        self.config.minimap_visible = !self.config.minimap_visible;
        self.config.minimap_visible
    }

    /// Cancel an active resize/move drag (e.g. on `Escape`) and restore the pre-drag width/side.
    /// Returns `true` if a drag was active and cancelled.
    pub fn cancel_drag_revert(&mut self) -> bool {
        match std::mem::replace(&mut self.drag, DockDragState::Idle) {
            DockDragState::Resize { original_width, .. } => {
                self.config.width = original_width;
                true
            }
            DockDragState::PendingMove { original_side, .. }
            | DockDragState::MoveSide { original_side, .. } => {
                self.config.side = original_side;
                true
            }
            DockDragState::ButtonCapture { .. } | DockDragState::Idle => false,
        }
    }

    /// End any active pointer capture or drag (keeping current width/side).
    /// Returns `(was_active, config_committed)` where `config_committed` is `true` only when a
    /// resize or side-move drag ended with a width/side different from before the drag began.
    fn finish_drag(&mut self) -> (bool, bool) {
        match std::mem::replace(&mut self.drag, DockDragState::Idle) {
            DockDragState::Idle => (false, false),
            DockDragState::ButtonCapture { .. } => (true, false),
            DockDragState::Resize { original_width, .. } => {
                (true, (self.config.width - original_width).abs() > 0.25)
            }
            DockDragState::PendingMove { original_side, .. }
            | DockDragState::MoveSide { original_side, .. } => {
                (true, self.config.side != original_side)
            }
        }
    }

    /// Clear any active pointer capture/drag on window blur or overlay open (keeping current
    /// width/side). Returns `(was_active, config_committed)`.
    pub fn clear_interaction(&mut self) -> (bool, bool) {
        self.finish_drag()
    }

    /// Clear active interaction if it belonged to a closed `output_id` (keeping current
    /// width/side). Returns `(was_active, config_committed)`.
    pub fn clear_output(&mut self, output_id: OutputId) -> (bool, bool) {
        let matches = match self.drag {
            DockDragState::Idle => false,
            DockDragState::ButtonCapture { output, .. }
            | DockDragState::Resize { output, .. }
            | DockDragState::PendingMove { output, .. }
            | DockDragState::MoveSide { output, .. } => output == output_id,
        };
        if matches {
            self.finish_drag()
        } else {
            (false, false)
        }
    }

    /// Cursor icon hint when hovering `screen_px` over `dock_rect` (or during an active dock drag).
    /// Returns `None` when idle and outside `dock_rect`.
    #[must_use]
    pub fn hover_cursor(
        &self,
        dock_rect: Option<Rect2D>,
        dock_draw_list: Option<&UiDrawList>,
        screen_px: Vec2,
    ) -> Option<CursorIcon> {
        match self.drag {
            DockDragState::Resize { .. } => return Some(CursorIcon::EwResize),
            DockDragState::MoveSide { .. } => return Some(CursorIcon::Grabbing),
            DockDragState::PendingMove { .. } => return Some(CursorIcon::Grab),
            DockDragState::ButtonCapture { .. } => return Some(CursorIcon::Default),
            DockDragState::Idle => {}
        }
        let rect = dock_rect?;
        if !rect.contains(screen_px) {
            return None;
        }
        if !self.config.collapsed && is_on_dock_resize_edge(self.config.side, rect, screen_px) {
            return Some(CursorIcon::EwResize);
        }
        if let Some(dl) = dock_draw_list {
            let lx = screen_px.x - rect.x;
            let ly = screen_px.y - rect.y;
            match dl.hit_test(lx, ly) {
                Some("dock:resize_edge") if !self.config.collapsed => {
                    return Some(CursorIcon::EwResize);
                }
                Some("dock:drag_move") => return Some(CursorIcon::Grab),
                Some(id)
                    if id != "dock:surface_list"
                        && id != "dock:hidden_list"
                        && id != "dock:app_list" =>
                {
                    return Some(CursorIcon::Pointer);
                }
                _ => {}
            }
        }
        Some(CursorIcon::Default)
    }

    /// Handle a mouse button press at `screen_px`.
    pub fn on_mouse_press(
        &mut self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
        dock_rect: Option<Rect2D>,
        dock_draw_list: Option<&UiDrawList>,
        button: MouseButton,
    ) -> DockPointerOutcome {
        if self.is_pointer_active() {
            let captured_btn = match self.drag {
                DockDragState::ButtonCapture { button: b, .. } => b,
                _ => MouseButton::Left,
            };
            return DockPointerOutcome {
                consumed: button == captured_btn,
                cursor: self.hover_cursor(dock_rect, dock_draw_list, screen_px),
                ..DockPointerOutcome::default()
            };
        }
        let Some(rect) = dock_rect else {
            return DockPointerOutcome::default();
        };
        if !rect.contains(screen_px) {
            return DockPointerOutcome::default();
        }
        let lx = screen_px.x - rect.x;
        let ly = screen_px.y - rect.y;
        let hit_id = dock_draw_list.and_then(|dl| dl.hit_test(lx, ly));

        // Any click inside the dock surface is captured so neither press nor release leaks below.
        if button != MouseButton::Left {
            self.drag = DockDragState::ButtonCapture {
                output: output_id,
                button,
            };
            let menu = (button == MouseButton::Right)
                .then(|| hit_id.and_then(context_menu_target))
                .flatten();
            return DockPointerOutcome {
                consumed: true,
                actions: menu.map(DockAction::ContextMenu).into_iter().collect(),
                ..DockPointerOutcome::default()
            };
        }

        if !self.config.collapsed
            && (is_on_dock_resize_edge(self.config.side, rect, screen_px)
                || hit_id == Some("dock:resize_edge"))
        {
            let max_w =
                max_dock_width_for_viewport(viewport.0).clamp(DOCK_MIN_WIDTH, DOCK_MAX_WIDTH);
            let start_width = self.config.width.clamp(DOCK_MIN_WIDTH, max_w);
            self.drag = DockDragState::Resize {
                output: output_id,
                side: self.config.side,
                start_x: screen_px.x,
                start_width,
                original_width: self.config.width,
            };
            return DockPointerOutcome {
                consumed: true,
                actions: Vec::new(),
                cursor: Some(CursorIcon::EwResize),
                config_mutated: false,
                config_committed: false,
                redraw: true,
            };
        }

        if hit_id == Some("dock:drag_move") && !self.config.collapsed {
            self.drag = DockDragState::PendingMove {
                output: output_id,
                start_pt: screen_px,
                original_side: self.config.side,
            };
            return DockPointerOutcome {
                consumed: true,
                actions: Vec::new(),
                cursor: Some(CursorIcon::Grab),
                config_mutated: false,
                config_committed: false,
                redraw: false,
            };
        }

        self.drag = DockDragState::ButtonCapture {
            output: output_id,
            button: MouseButton::Left,
        };
        let mut actions = Vec::new();
        let mut config_mutated = false;
        let mut config_committed = false;

        if let Some(action) = hit_id.and_then(parse_dock_hit_action) {
            match &action {
                DockAction::ToggleCollapse => {
                    self.config.collapsed = !self.config.collapsed;
                    config_mutated = true;
                    config_committed = true;
                }
                DockAction::FlipSide => {
                    self.config.side = self.config.side.flipped();
                    config_mutated = true;
                    config_committed = true;
                }
                DockAction::ToggleMinimap => {
                    self.config.minimap_visible = !self.config.minimap_visible;
                    config_mutated = true;
                    config_committed = true;
                }
                DockAction::ToggleHiddenTerminals => {
                    self.config.show_hidden_terminals = !self.config.show_hidden_terminals;
                    config_mutated = true;
                    config_committed = true;
                }
                DockAction::CycleGroupSort => {
                    self.config.group_sort = self.config.group_sort.next();
                    config_mutated = true;
                    config_committed = true;
                }
                DockAction::ToggleMachine(host) => {
                    self.toggle_machine_collapsed(host);
                }
                DockAction::SetTab(tab) => {
                    self.active_tab = *tab;
                }
                _ => {}
            }
            actions.push(action);
        }

        DockPointerOutcome {
            consumed: true,
            actions,
            cursor: Some(CursorIcon::Default),
            config_mutated,
            config_committed,
            redraw: true,
        }
    }

    /// Handle cursor motion while a dock interaction may be active.
    pub fn on_mouse_move(
        &mut self,
        output_id: OutputId,
        screen_px: Vec2,
        viewport: (f32, f32),
    ) -> DockPointerOutcome {
        match self.drag {
            DockDragState::Idle => DockPointerOutcome::default(),
            DockDragState::ButtonCapture { output, .. } if output == output_id => {
                DockPointerOutcome {
                    consumed: true,
                    cursor: Some(CursorIcon::Default),
                    ..DockPointerOutcome::default()
                }
            }
            DockDragState::Resize {
                output,
                side,
                start_x,
                start_width,
                ..
            } if output == output_id => {
                let dx = screen_px.x - start_x;
                let raw = match side {
                    DockSide::Left => start_width + dx,
                    DockSide::Right => start_width - dx,
                };
                // Keep stored `DockConfig::width` strictly within `[DOCK_MIN_WIDTH, DOCK_MAX_WIDTH]`
                // even on sub-225px viewports (`effective_dock_width` handles visual clamping).
                let max_w =
                    max_dock_width_for_viewport(viewport.0).clamp(DOCK_MIN_WIDTH, DOCK_MAX_WIDTH);
                let next_w = raw.clamp(DOCK_MIN_WIDTH, max_w).round();
                let mut actions = Vec::new();
                let mut config_mutated = false;
                if (next_w - self.config.width).abs() > 0.25 {
                    self.config.width = next_w;
                    config_mutated = true;
                    actions.push(DockAction::SetWidth(next_w));
                }
                DockPointerOutcome {
                    consumed: true,
                    actions,
                    cursor: Some(CursorIcon::EwResize),
                    config_mutated,
                    config_committed: false,
                    redraw: true,
                }
            }
            DockDragState::PendingMove {
                output,
                start_pt,
                original_side,
            } if output == output_id => {
                if (screen_px - start_pt).length() < DOCK_MOVE_DEADZONE_PX {
                    return DockPointerOutcome {
                        consumed: true,
                        cursor: Some(CursorIcon::Grab),
                        ..DockPointerOutcome::default()
                    };
                }
                self.drag = DockDragState::MoveSide {
                    output,
                    original_side,
                };
                self.apply_move_side(screen_px, viewport)
            }
            DockDragState::MoveSide { output, .. } if output == output_id => {
                self.apply_move_side(screen_px, viewport)
            }
            _ => DockPointerOutcome {
                consumed: true,
                ..DockPointerOutcome::default()
            },
        }
    }

    fn apply_move_side(&mut self, screen_px: Vec2, viewport: (f32, f32)) -> DockPointerOutcome {
        let mid_x = viewport.0 * 0.5;
        let target_side = if screen_px.x < mid_x {
            DockSide::Left
        } else {
            DockSide::Right
        };
        let mut actions = Vec::new();
        let mut config_mutated = false;
        if target_side != self.config.side {
            self.config.side = target_side;
            config_mutated = true;
            actions.push(DockAction::SetSide(target_side));
        }
        DockPointerOutcome {
            consumed: true,
            actions,
            cursor: Some(CursorIcon::Grabbing),
            config_mutated,
            config_committed: false,
            redraw: true,
        }
    }

    /// Handle mouse button release.
    pub fn on_mouse_release(&mut self, button: MouseButton) -> DockPointerOutcome {
        if !self.is_pointer_active() {
            return DockPointerOutcome::default();
        }
        let expected_button = match self.drag {
            DockDragState::ButtonCapture { button: b, .. } => b,
            _ => MouseButton::Left,
        };
        if button != expected_button {
            return DockPointerOutcome::default();
        }
        let was_drag = self.is_dragging();
        let (_, config_committed) = self.finish_drag();
        DockPointerOutcome {
            consumed: true,
            actions: Vec::new(),
            cursor: Some(CursorIcon::Default),
            config_mutated: false,
            config_committed,
            redraw: was_drag,
        }
    }

    /// Hit-aware mouse wheel handler over the dock sidebar: scrolls `Apps` when the `Apps` tab is
    /// active (or over `dock:app_list`), `GROUPS` when over `dock:hidden_list`, otherwise
    /// `OTHER WINDOWS`. Consumes all scroll events inside `dock_rect` so they never leak below;
    /// returns `(consumed, moved)`.
    pub fn on_mouse_wheel_in_dock(
        &mut self,
        screen_px: Vec2,
        dock_rect: Option<Rect2D>,
        dock_draw_list: Option<&UiDrawList>,
        wheel: VerticalWheel,
        now: Instant,
        bounds: DockListScrollBounds,
    ) -> (bool, bool) {
        let Some(rect) = dock_rect else {
            return (false, false);
        };
        if !rect.contains(screen_px) {
            return (false, false);
        }
        let hits_region = |region_id: &str| {
            dock_draw_list.is_some_and(|dl| {
                let lx = screen_px.x - rect.x;
                let ly = screen_px.y - rect.y;
                dl.hit_boxes.iter().any(|hb| {
                    hb.id == region_id
                        && lx >= hb.rect[0]
                        && lx <= hb.rect[0] + hb.rect[2]
                        && ly >= hb.rect[1]
                        && ly <= hb.rect[1] + hb.rect[3]
                })
            })
        };
        let over_apps = self.active_tab == DockTab::Apps || hits_region("dock:app_list");
        let over_hidden = !over_apps && hits_region("dock:hidden_list");

        let moved = if over_apps {
            self.sync_app_bounds(bounds.live_apps);
            !self.config.collapsed && wheel.apply(&mut self.app_scroll, now)
        } else if over_hidden {
            self.sync_hidden_bounds(bounds.hidden_terminals);
            !self.config.collapsed && wheel.apply(&mut self.hidden_scroll, now)
        } else {
            self.sync_surface_bounds(bounds.open_surfaces);
            !self.config.collapsed && wheel.apply(&mut self.surface_scroll, now)
        };
        (true, moved)
    }
}

#[cfg(test)]
mod tests {
    use glyph_ui::{build_dock_collapsed_tab, build_dock_sidebar, DockSidebarModel, ThemeTokens};
    use glyph_wm::{KeyboardInteractivity, LayerZ, SurfaceId, WindowSpec, WmState, WorkspaceId};

    use super::*;

    fn test_wm_with_dock_and_minimap() -> (WmState, OutputId, LayerSurfaceId, LayerSurfaceId) {
        let mut wm = WmState::new();
        let (out, _ws) = wm.add_output("DP-1", (1440.0, 900.0), 1.0);
        let cfg = DockConfig::default();
        let (anchor, size, excl) = dock_layer_layout(&cfg, 1440.0);
        let dock_id = wm
            .add_layer_surface(
                out,
                SurfaceId(1001),
                LayerZ::Top,
                anchor,
                size,
                [0.0; 4],
                excl,
                KeyboardInteractivity::None,
            )
            .expect("dock layer");
        let minimap_id = wm
            .add_layer_surface(
                out,
                SurfaceId(1002),
                LayerZ::Overlay,
                LayerAnchor {
                    top: false,
                    bottom: true,
                    left: false,
                    right: true,
                },
                (240.0, 128.0),
                [0.0, 12.0, 12.0, 0.0],
                0.0,
                KeyboardInteractivity::None,
            )
            .expect("minimap layer");
        (wm, out, dock_id, minimap_id)
    }

    #[test]
    fn dock_config_validation_and_patch_round_trip() {
        let base = DockConfig::default();
        assert!(base.validate().is_ok());

        let mut bad_low = base.clone();
        bad_low.width = DOCK_MIN_WIDTH - 1.0;
        assert!(bad_low.validate().is_err());

        let mut bad_high = base.clone();
        bad_high.width = DOCK_MAX_WIDTH + 1.0;
        assert!(bad_high.validate().is_err());

        let mut bad_nan = base.clone();
        bad_nan.width = f32::NAN;
        assert!(bad_nan.validate().is_err());
    }

    #[test]
    fn layer_sync_updates_working_area_shifts_minimap_and_toggles_visibility() {
        let (mut wm, out, dock_id, minimap_id) = test_wm_with_dock_and_minimap();

        // Default Left 240px: working area starts at x=240, width=1200; minimap at right edge.
        let (wa, placed) = wm.layers_for_output(out);
        assert_eq!(wa, Rect2D::new(240.0, 0.0, 1200.0, 900.0));
        let map_left = placed.iter().find(|p| p.id == minimap_id).unwrap();
        assert!((map_left.rect.x - (1440.0 - 12.0 - 240.0)).abs() < 1e-3);

        // Dock Right 300px: working area x=0, width=1140; minimap shifts left of right dock!
        let mut cfg = DockConfig {
            side: DockSide::Right,
            width: 300.0,
            collapsed: false,
            minimap_visible: true,
            ..DockConfig::default()
        };
        assert!(sync_output_dock_and_minimap_layers(
            &mut wm, dock_id, minimap_id, &cfg
        ));
        let (wa, placed) = wm.layers_for_output(out);
        assert_eq!(wa, Rect2D::new(0.0, 0.0, 1140.0, 900.0));
        let map_right = placed.iter().find(|p| p.id == minimap_id).unwrap();
        assert!(
            (map_right.rect.x - (1440.0 - 300.0 - 12.0 - 240.0)).abs() < 1e-3,
            "minimap must clear right dock: {:?}",
            map_right.rect
        );

        // Hide minimap: minimap disappears from placed layers completely.
        cfg.minimap_visible = false;
        assert!(sync_output_dock_and_minimap_layers(
            &mut wm, dock_id, minimap_id, &cfg
        ));
        let (_, placed) = wm.layers_for_output(out);
        assert!(placed.iter().all(|p| p.id != minimap_id));

        // Collapse dock: full 1440x900 working area reclaimed, pull-tab vertically centered on right.
        cfg.collapsed = true;
        assert!(sync_output_dock_and_minimap_layers(
            &mut wm, dock_id, minimap_id, &cfg
        ));
        let (wa, placed) = wm.layers_for_output(out);
        assert_eq!(wa, Rect2D::new(0.0, 0.0, 1440.0, 900.0));
        let tab = placed.iter().find(|p| p.id == dock_id).unwrap();
        assert!((tab.rect.width - DOCK_COLLAPSED_TAB_SIZE.0).abs() < 1e-3);
        assert!((tab.rect.height - DOCK_COLLAPSED_TAB_SIZE.1).abs() < 1e-3);
        assert!((tab.rect.x - (1440.0 - DOCK_COLLAPSED_TAB_SIZE.0)).abs() < 1e-3);
    }

    #[test]
    fn resize_drag_clamps_width_both_sides_and_escape_reverts() {
        let mut ctrl = DockController::new(DockConfig::default());
        let out = OutputId(1);
        let viewport = (1440.0, 900.0);
        let dock_rect = Rect2D::new(0.0, 0.0, 240.0, 900.0);

        // Hover on right inner edge of left dock shows EwResize.
        assert_eq!(
            ctrl.hover_cursor(Some(dock_rect), None, Vec2::new(238.0, 400.0)),
            Some(CursorIcon::EwResize)
        );

        // Press on inner edge starts resize drag.
        let ev = ctrl.on_mouse_press(
            out,
            Vec2::new(238.0, 400.0),
            viewport,
            Some(dock_rect),
            None,
            MouseButton::Left,
        );
        assert!(ev.consumed);
        assert!(ctrl.is_resizing());

        // Drag right by +100px -> width 340 (live preview only: not committed until release).
        let mv = ctrl.on_mouse_move(out, Vec2::new(338.0, 400.0), viewport);
        assert!(mv.consumed && mv.config_mutated && !mv.config_committed);
        assert_eq!(ctrl.config().width, 340.0);

        // Drag way past max -> clamps to DOCK_MAX_WIDTH (480).
        let _ = ctrl.on_mouse_move(out, Vec2::new(900.0, 400.0), viewport);
        assert_eq!(ctrl.config().width, DOCK_MAX_WIDTH);

        // Escape cancels and reverts to pre-drag width (240).
        assert!(ctrl.cancel_drag_revert());
        assert!(!ctrl.is_pointer_active());
        assert_eq!(ctrl.config().width, 240.0);

        // Right-docked resize: dragging LEFT widens the sidebar.
        ctrl.config.side = ctrl.config.side.flipped();
        let right_rect = Rect2D::new(1440.0 - 240.0, 0.0, 240.0, 900.0);
        let ev = ctrl.on_mouse_press(
            out,
            Vec2::new(1440.0 - 238.0, 300.0),
            viewport,
            Some(right_rect),
            None,
            MouseButton::Left,
        );
        assert!(ev.consumed && ctrl.is_resizing());
        let mv = ctrl.on_mouse_move(out, Vec2::new(1440.0 - 318.0, 300.0), viewport);
        assert!(mv.config_mutated && !mv.config_committed);
        assert_eq!(ctrl.config().width, 320.0);
        let rel = ctrl.on_mouse_release(MouseButton::Left);
        assert!(rel.consumed && rel.config_committed && !ctrl.is_pointer_active());
        assert_eq!(ctrl.config().width, 320.0);

        // Dragging away and back to the starting width commits nothing on release.
        let right_rect = Rect2D::new(1440.0 - 320.0, 0.0, 320.0, 900.0);
        let _ = ctrl.on_mouse_press(
            out,
            Vec2::new(1440.0 - 318.0, 300.0),
            viewport,
            Some(right_rect),
            None,
            MouseButton::Left,
        );
        let _ = ctrl.on_mouse_move(out, Vec2::new(1440.0 - 380.0, 300.0), viewport);
        let _ = ctrl.on_mouse_move(out, Vec2::new(1440.0 - 318.0, 300.0), viewport);
        let rel = ctrl.on_mouse_release(MouseButton::Left);
        assert!(rel.consumed && !rel.config_committed);
        assert_eq!(ctrl.config().width, 320.0);
    }

    #[test]
    fn header_drag_moves_dock_left_and_right_across_midpoint() {
        let theme = ThemeTokens::dark();
        let mut ctrl = DockController::new(DockConfig::default());
        let out = OutputId(1);
        let viewport = (1440.0, 900.0);
        let dock_rect = Rect2D::new(0.0, 0.0, 240.0, 900.0);
        let dl = build_dock_sidebar(&DockSidebarModel::default(), (240.0, 900.0), &theme);
        let grip = dl
            .hit_boxes
            .iter()
            .find(|h| h.id == "dock:drag_move")
            .unwrap();
        let start = Vec2::new(grip.rect[0] + 20.0, grip.rect[1] + grip.rect[3] * 0.5);

        assert_eq!(
            ctrl.hover_cursor(Some(dock_rect), Some(&dl), start),
            Some(CursorIcon::Grab)
        );
        let ev = ctrl.on_mouse_press(
            out,
            start,
            viewport,
            Some(dock_rect),
            Some(&dl),
            MouseButton::Left,
        );
        assert!(ev.consumed);

        // Moving past viewport midpoint snaps to Right (mid-drag preview, not yet committed).
        let mv = ctrl.on_mouse_move(out, Vec2::new(900.0, start.y), viewport);
        assert!(mv.consumed && mv.config_mutated && !mv.config_committed);
        assert_eq!(ctrl.config().side, DockSide::Right);
        assert_eq!(mv.actions, vec![DockAction::SetSide(DockSide::Right)]);
        assert!(ctrl.is_moving());

        // Moving back left of midpoint snaps back to Left -> releasing does not commit.
        let mv2 = ctrl.on_mouse_move(out, Vec2::new(300.0, start.y), viewport);
        assert!(mv2.config_mutated && !mv2.config_committed);
        assert_eq!(ctrl.config().side, DockSide::Left);

        let rel = ctrl.on_mouse_release(MouseButton::Left);
        assert!(rel.consumed && !rel.config_committed);
        assert!(!ctrl.is_pointer_active());

        // Releasing on Right commits the side change.
        let _ = ctrl.on_mouse_press(
            out,
            start,
            viewport,
            Some(dock_rect),
            Some(&dl),
            MouseButton::Left,
        );
        let _ = ctrl.on_mouse_move(out, Vec2::new(900.0, start.y), viewport);
        let rel = ctrl.on_mouse_release(MouseButton::Left);
        assert!(rel.consumed && rel.config_committed);
        assert_eq!(ctrl.config().side, DockSide::Right);
    }

    #[test]
    fn dock_button_clicks_and_collapsed_tab_expand_dispatch_cleanly() {
        let theme = ThemeTokens::dark();
        let mut ctrl = DockController::new(DockConfig::default());
        let out = OutputId(1);
        let viewport = (1440.0, 900.0);
        let dock_rect = Rect2D::new(0.0, 0.0, 240.0, 900.0);
        let model = DockSidebarModel {
            workspaces: vec![(1, "main".into(), true, false)],
            minimap_visible: true,
            fleet_enabled: true,
            show_hidden_terminals: false,
            hidden_terminal_count: 2,
            group_sort_label: "Host".into(),
            surfaces: vec![DockSurfaceEntry {
                window_id: 42,
                workspace_id: 1,
                workspace_name: "main".into(),
                on_active_workspace: true,
                title: "shell".into(),
                kind_badge: "TERM".into(),
                focused: true,
                ..DockSurfaceEntry::default()
            }],
            hidden_terminals: vec![glyph_ui::DockHiddenTerminalEntry {
                termd_id: "workstation".into(),
                title: "workstation".into(),
                subtitle: "local".into(),
                open: true,
                machine: Some(false),
                is_local: true,
                ..glyph_ui::DockHiddenTerminalEntry::default()
            }],
            ..DockSidebarModel::default()
        };
        let dl = build_dock_sidebar(&model, (240.0, 900.0), &theme);

        let click_id = |ctrl: &mut DockController, id: &str| {
            let hb = dl.hit_boxes.iter().find(|h| h.id == id).expect(id);
            let pt = Vec2::new(hb.rect[0] + hb.rect[2] * 0.5, hb.rect[1] + hb.rect[3] * 0.5);
            let res = ctrl.on_mouse_press(
                out,
                pt,
                viewport,
                Some(dock_rect),
                Some(&dl),
                MouseButton::Left,
            );
            let rel = ctrl.on_mouse_release(MouseButton::Left);
            assert!(!rel.config_committed);
            res
        };

        assert_eq!(
            parse_dock_hit_action("dock:toggle_minimap"),
            Some(DockAction::ToggleMinimap)
        );
        let r = click_id(&mut ctrl, "dock:toggle_hidden_terminals");
        assert!(r.config_mutated && r.config_committed);
        assert_eq!(r.actions, vec![DockAction::ToggleHiddenTerminals]);
        assert!(ctrl.config().show_hidden_terminals);

        let r = click_id(&mut ctrl, "dock:cycle_group_sort");
        assert!(r.config_mutated && r.config_committed);
        assert_eq!(r.actions, vec![DockAction::CycleGroupSort]);
        assert_eq!(ctrl.config().group_sort, DockGroupSort::Active);

        let r = click_id(&mut ctrl, "dock:machine:workstation");
        assert!(!r.config_mutated && !r.config_committed);
        assert_eq!(
            r.actions,
            vec![DockAction::ToggleMachine("workstation".into())]
        );
        assert!(ctrl.is_machine_collapsed("WORKSTATION"));

        let r = click_id(&mut ctrl, "dock:spawn_host:workstation");
        assert_eq!(
            r.actions,
            vec![DockAction::SpawnOnHost("workstation".into())]
        );

        let r = click_id(&mut ctrl, "dock:toggle_settings");
        assert!(!r.config_mutated && !r.config_committed);
        assert_eq!(
            r.actions,
            vec![DockAction::Host(HostKeyCommand::ToggleSettings)]
        );

        let r = click_id(&mut ctrl, "dock:close:42");
        assert_eq!(r.actions, vec![DockAction::CloseSurface(WindowId(42))]);

        let r = click_id(&mut ctrl, "ws:1");
        assert_eq!(
            r.actions,
            vec![DockAction::Wm(WmAction::SwitchWorkspace(WorkspaceId(1)))]
        );

        let r = click_id(&mut ctrl, "dock:toggle_collapse");
        assert_eq!(r.actions, vec![DockAction::ToggleCollapse]);
        assert!(ctrl.config().collapsed);

        // Clicking collapsed pull-tab expands dock back.
        let tab_dl =
            build_dock_collapsed_tab(DockSide::Left, false, DOCK_COLLAPSED_TAB_SIZE, &theme);
        let tab_rect = Rect2D::new(
            0.0,
            422.0,
            DOCK_COLLAPSED_TAB_SIZE.0,
            DOCK_COLLAPSED_TAB_SIZE.1,
        );
        let exp = ctrl.on_mouse_press(
            out,
            Vec2::new(11.0, 450.0),
            viewport,
            Some(tab_rect),
            Some(&tab_dl),
            MouseButton::Left,
        );
        assert_eq!(exp.actions, vec![DockAction::ToggleCollapse]);
        assert!(!ctrl.config().collapsed);
        let _ = ctrl.on_mouse_release(MouseButton::Left);
    }

    #[test]
    fn wheel_scroll_advances_and_clamps_without_dead_zone_or_leaking() {
        let mut ctrl = DockController::new(DockConfig::default());
        let rect = Rect2D::new(0.0, 0.0, 240.0, 900.0);
        let now = Instant::now();

        let b = |surfaces: (f32, f32), hidden: (f32, f32)| DockListScrollBounds {
            open_surfaces: DockViewportBounds {
                content_height: surfaces.0,
                viewport_height: surfaces.1,
            },
            hidden_terminals: DockViewportBounds {
                content_height: hidden.0,
                viewport_height: hidden.1,
            },
            live_apps: DockViewportBounds::default(),
        };

        // Outside dock -> not consumed.
        assert_eq!(
            ctrl.on_mouse_wheel_in_dock(
                Vec2::new(400.0, 400.0),
                Some(rect),
                None,
                VerticalWheel::Lines(1.0),
                now,
                b((400.0, 300.0), (0.0, 0.0)),
            ),
            (false, false)
        );

        // Trackpad pixel scroll moves 1:1 exact and clamps cleanly at max_scroll_px = 100.
        assert_eq!(
            ctrl.on_mouse_wheel_in_dock(
                Vec2::new(100.0, 400.0),
                Some(rect),
                None,
                VerticalWheel::Pixels(250.0),
                now,
                b((400.0, 300.0), (0.0, 0.0)),
            ),
            (true, true)
        );
        assert!((ctrl.surface_scroll_px() - 100.0).abs() < 1e-3);
        assert_eq!(ctrl.step_scroll(1.0 / 60.0), (false, false));

        // Single upward pixel delta immediately pulls back from 100 (zero dead-zone overshoot).
        assert_eq!(
            ctrl.on_mouse_wheel_in_dock(
                Vec2::new(100.0, 400.0),
                Some(rect),
                None,
                VerticalWheel::Pixels(-35.0),
                now,
                b((400.0, 300.0), (0.0, 0.0)),
            ),
            (true, true)
        );
        assert!((ctrl.surface_scroll_px() - 65.0).abs() < 1e-3);

        // Discrete line scroll glides crisply and settles to 0 Hz idle.
        assert_eq!(
            ctrl.on_mouse_wheel_in_dock(
                Vec2::new(100.0, 400.0),
                Some(rect),
                None,
                VerticalWheel::Lines(-1.0),
                now,
                b((400.0, 300.0), (0.0, 0.0)),
            ),
            (true, true)
        );
        assert!(ctrl.surface_scroll_px() < 65.0);
        let mut steps = 0;
        loop {
            let (_, anim) = ctrl.step_scroll(1.0 / 60.0);
            steps += 1;
            assert!(steps < 30, "dock scroll should settle briskly");
            if !anim {
                break;
            }
        }
        assert!((ctrl.surface_scroll_px() - (65.0 - DOCK_SURFACE_WHEEL_PX)).abs() < 1e-3);

        // When all surfaces fit (`content <= viewport`), scrolling is consumed without redrawing.
        assert_eq!(
            ctrl.on_mouse_wheel_in_dock(
                Vec2::new(100.0, 400.0),
                Some(rect),
                None,
                VerticalWheel::Lines(3.0),
                now,
                b((150.0, 300.0), (0.0, 0.0)),
            ),
            (true, false)
        );
        assert_eq!(ctrl.surface_scroll_px(), 0.0);

        // Shrinking the list clamps existing scroll cleanly.
        assert_eq!(
            ctrl.on_mouse_wheel_in_dock(
                Vec2::new(100.0, 400.0),
                Some(rect),
                None,
                VerticalWheel::Pixels(200.0),
                now,
                b((600.0, 200.0), (0.0, 0.0)),
            ),
            (true, true)
        );
        assert!((ctrl.surface_scroll_px() - 200.0).abs() < 1e-3);
        ctrl.sync_surface_bounds(DockViewportBounds {
            content_height: 240.0,
            viewport_height: 200.0,
        });
        assert!((ctrl.surface_scroll_px() - 40.0).abs() < 1e-3);
    }

    #[test]
    fn narrow_sub_225px_viewport_resize_keeps_dock_config_valid() {
        let mut ctrl = DockController::new(DockConfig::default());
        let out = OutputId(1);
        let tiny_viewport = (200.0, 600.0);
        let visual_w = effective_dock_width(ctrl.config().width, tiny_viewport.0);
        assert!(visual_w < DOCK_MIN_WIDTH);
        let dock_rect = Rect2D::new(0.0, 0.0, visual_w, 600.0);

        let ev = ctrl.on_mouse_press(
            out,
            Vec2::new(visual_w - 2.0, 200.0),
            tiny_viewport,
            Some(dock_rect),
            None,
            MouseButton::Left,
        );
        assert!(ev.consumed && ctrl.is_resizing());

        // Dragging further left on a tiny 200px viewport must never drop stored width below 180px.
        let _ = ctrl.on_mouse_move(out, Vec2::new(50.0, 200.0), tiny_viewport);
        assert!(ctrl.config().width >= DOCK_MIN_WIDTH);
        assert!(
            ctrl.config().validate().is_ok(),
            "DockConfig must remain valid after tiny-viewport resize: {:?}",
            ctrl.config()
        );
        let _ = ctrl.on_mouse_release(MouseButton::Left);
    }

    #[test]
    fn collect_dock_surfaces_enumerates_tiled_tabs_floating_and_multiple_workspaces() {
        let mut wm = WmState::new();
        let (out, _ws) = wm.add_output("DP-1", (1440.0, 900.0), 1.0);
        let w1 = wm
            .open_window(WindowSpec::new(SurfaceId(1), "shell-1", "term"))
            .unwrap();
        let w2 = wm
            .open_window(WindowSpec::new(SurfaceId(2), "shell-2", "term"))
            .unwrap();
        // Stack w2 into w1's column and enable tabbed mode so one becomes an inactive tab.
        wm.dispatch(WmAction::ConsumeOrExpel(glyph_wm::Side::Left));
        wm.dispatch(WmAction::ToggleTabbed);

        // Add a floating window on workspace 2.
        wm.dispatch(WmAction::CreateWorkspace {
            output: out,
            name: "work".into(),
        });
        let w3 = wm
            .open_window(WindowSpec::new(SurfaceId(3), "repo", "glyph.repo"))
            .unwrap();
        wm.dispatch(WmAction::ToggleFloating);

        let surfaces = collect_dock_surfaces(&wm, out, |w| (w.app_id.to_uppercase(), None));
        assert_eq!(surfaces.len(), 3);
        let ids: Vec<u64> = surfaces.iter().map(|s| s.window_id).collect();
        assert!(ids.contains(&w1.0));
        assert!(ids.contains(&w2.0));
        assert!(ids.contains(&w3.0));
        assert!(
            surfaces.iter().any(|s| s.inactive_tab),
            "inactive tab must still appear in open surfaces list"
        );
        let s3 = surfaces.iter().find(|s| s.window_id == w3.0).unwrap();
        assert!(s3.floating);
        assert!(s3.on_active_workspace);
        let s1 = surfaces.iter().find(|s| s.window_id == w1.0).unwrap();
        assert!(!s1.on_active_workspace);
    }

    #[test]
    fn focus_loss_escape_move_revert_narrow_viewport_and_non_left_capture() {
        let theme = ThemeTokens::dark();
        let mut ctrl = DockController::new(DockConfig::default());
        let out = OutputId(1);
        let viewport = (1440.0, 900.0);
        let dock_rect = Rect2D::new(0.0, 0.0, 240.0, 900.0);
        let dl = build_dock_sidebar(&DockSidebarModel::default(), (240.0, 900.0), &theme);
        let grip = dl
            .hit_boxes
            .iter()
            .find(|h| h.id == "dock:drag_move")
            .unwrap();
        let start = Vec2::new(grip.rect[0] + 20.0, grip.rect[1] + grip.rect[3] * 0.5);

        // Start header move, drag across midpoint to Right, then cancel via Escape -> reverts Left.
        let _ = ctrl.on_mouse_press(
            out,
            start,
            viewport,
            Some(dock_rect),
            Some(&dl),
            MouseButton::Left,
        );
        let _ = ctrl.on_mouse_move(out, Vec2::new(1000.0, start.y), viewport);
        assert_eq!(ctrl.config().side, DockSide::Right);
        assert!(ctrl.cancel_drag_revert());
        assert_eq!(ctrl.config().side, DockSide::Left);
        assert!(!ctrl.is_pointer_active());

        // Blur / focus-loss (`clear_interaction`) ends resize drag keeping & committing new width.
        let _ = ctrl.on_mouse_press(
            out,
            Vec2::new(238.0, 400.0),
            viewport,
            Some(dock_rect),
            None,
            MouseButton::Left,
        );
        let _ = ctrl.on_mouse_move(out, Vec2::new(300.0, 400.0), viewport);
        assert!(ctrl.is_resizing());
        assert_eq!(ctrl.clear_interaction(), (true, true));
        assert!(!ctrl.is_pointer_active());
        assert_eq!(ctrl.config().width, 302.0);

        // Output close clears drag scoped to that output only and reports whether width changed.
        let resized_rect = Rect2D::new(0.0, 0.0, 302.0, 900.0);
        let _ = ctrl.on_mouse_press(
            out,
            Vec2::new(300.0, 400.0),
            viewport,
            Some(resized_rect),
            None,
            MouseButton::Left,
        );
        assert_eq!(ctrl.clear_output(OutputId(99)), (false, false));
        assert!(ctrl.is_pointer_active());
        assert_eq!(ctrl.clear_output(out), (true, false));
        assert!(!ctrl.is_pointer_active());

        let _ = ctrl.on_mouse_press(
            out,
            Vec2::new(300.0, 400.0),
            viewport,
            Some(resized_rect),
            None,
            MouseButton::Left,
        );
        let _ = ctrl.on_mouse_move(out, Vec2::new(340.0, 400.0), viewport);
        assert_eq!(ctrl.clear_output(out), (true, true));
        assert_eq!(ctrl.config().width, 342.0);

        // Right-click inside dock captures press AND matching release so nothing leaks.
        let rc = ctrl.on_mouse_press(
            out,
            Vec2::new(80.0, 200.0),
            viewport,
            Some(dock_rect),
            Some(&dl),
            MouseButton::Right,
        );
        assert!(rc.consumed && ctrl.is_pointer_active());
        assert!(!ctrl.on_mouse_release(MouseButton::Left).consumed);
        assert!(ctrl.on_mouse_release(MouseButton::Right).consumed);
        assert!(!ctrl.is_pointer_active());

        // Narrow viewport caps effective dock width cleanly so windows keep workspace area.
        assert!(effective_dock_width(480.0, 600.0) <= 600.0 * DOCK_MAX_VIEWPORT_FRACTION + 1e-3);
        assert_eq!(provider_kind_badge(None, "firefox"), "FIRE");
        assert_eq!(provider_kind_badge(None, ""), "WIN");
    }

    #[test]
    fn hidden_hit_actions_and_dual_wheel_scroll_work_independently() {
        use glyph_ui::{build_dock_sidebar_with_bounds, DockHiddenTerminalEntry};

        assert_eq!(
            parse_dock_hit_action("dock:attach:stage-123-4"),
            Some(DockAction::AttachHidden("stage-123-4".into()))
        );
        assert_eq!(
            parse_dock_hit_action("dock:kill_hidden:stage-123-4"),
            Some(DockAction::KillHidden("stage-123-4".into()))
        );
        assert_eq!(
            parse_dock_hit_action("dock:toggle_fit_all"),
            Some(DockAction::Wm(WmAction::ToggleFitAllOverview))
        );
        assert_eq!(parse_dock_hit_action("dock:attach:"), None);
        assert_eq!(parse_dock_hit_action("dock:kill_hidden:"), None);

        let theme = ThemeTokens::dark();
        let mut ctrl = DockController::new(DockConfig::default());
        let rect = Rect2D::new(0.0, 0.0, 240.0, 620.0);
        let now = Instant::now();
        let model = DockSidebarModel {
            surfaces: (0..12)
                .map(|i| DockSurfaceEntry {
                    window_id: 10 + i,
                    workspace_id: 1,
                    workspace_name: "1".into(),
                    on_active_workspace: true,
                    title: format!("open-{i}"),
                    kind_badge: "TERM".into(),
                    ..DockSurfaceEntry::default()
                })
                .collect(),
            hidden_terminals: (0..10)
                .map(|i| DockHiddenTerminalEntry {
                    termd_id: format!("hid-{i}"),
                    title: format!("hid-{i}"),
                    subtitle: "~/dev".into(),
                    ..DockHiddenTerminalEntry::default()
                })
                .collect(),
            ..DockSidebarModel::default()
        };
        let (dl, bounds) = build_dock_sidebar_with_bounds(&model, (240.0, 620.0), &theme);
        assert!(bounds.open_surfaces.max_scroll_px() > 0.0);
        assert!(bounds.hidden_terminals.max_scroll_px() > 0.0);

        let hidden_box = dl
            .hit_boxes
            .iter()
            .find(|h| h.id == "dock:hidden_list")
            .expect("hidden_list hit box");
        let open_box = dl
            .hit_boxes
            .iter()
            .find(|h| h.id == "dock:surface_list")
            .expect("surface_list hit box");

        // Scrolling over hidden list advances only hidden_scroll.
        let h_pt = Vec2::new(hidden_box.rect[0] + 40.0, hidden_box.rect[1] + 20.0);
        let h_step = 24.0_f32.min(bounds.hidden_terminals.max_scroll_px());
        assert!(h_step > 0.0);
        assert_eq!(
            ctrl.on_mouse_wheel_in_dock(
                h_pt,
                Some(rect),
                Some(&dl),
                VerticalWheel::Pixels(h_step),
                now,
                bounds,
            ),
            (true, true)
        );
        assert!((ctrl.hidden_scroll_px() - h_step).abs() < 1e-3);
        assert_eq!(ctrl.surface_scroll_px(), 0.0);

        // Scrolling over open list advances only surface_scroll.
        let o_pt = Vec2::new(open_box.rect[0] + 40.0, open_box.rect[1] + 20.0);
        let o_step = 30.0_f32.min(bounds.open_surfaces.max_scroll_px());
        assert!(o_step > 0.0);
        assert_eq!(
            ctrl.on_mouse_wheel_in_dock(
                o_pt,
                Some(rect),
                Some(&dl),
                VerticalWheel::Pixels(o_step),
                now,
                bounds,
            ),
            (true, true)
        );
        assert!((ctrl.surface_scroll_px() - o_step).abs() < 1e-3);
        assert!((ctrl.hidden_scroll_px() - h_step).abs() < 1e-3);

        ctrl.sync_hidden_bounds(DockViewportBounds {
            content_height: 60.0,
            viewport_height: bounds.hidden_terminals.viewport_height,
        });
        assert_eq!(ctrl.hidden_scroll_px(), 0.0);

        // Scrolling over an open terminal's hide `×` (`dock:close:<id>`) inside `GROUPS`
        // must still scroll `GROUPS`, never `OTHER WINDOWS`.
        let mut mixed_model = model;
        mixed_model.hidden_terminals[0].open = true;
        mixed_model.hidden_terminals[0].window = Some(DockSurfaceEntry {
            window_id: 77,
            workspace_id: 1,
            workspace_name: "1".into(),
            on_active_workspace: true,
            title: "open-term".into(),
            kind_badge: "TERM".into(),
            ..DockSurfaceEntry::default()
        });
        let (mixed_dl, mixed_bounds) =
            build_dock_sidebar_with_bounds(&mixed_model, (240.0, 620.0), &theme);
        let close_box = mixed_dl
            .hit_boxes
            .iter()
            .find(|h| h.id == "dock:close:77")
            .expect("open terminal close button inside GROUPS");
        let c_pt = Vec2::new(
            close_box.rect[0] + close_box.rect[2] * 0.5,
            close_box.rect[1] + close_box.rect[3] * 0.5,
        );
        assert_eq!(mixed_dl.hit_test(c_pt.x, c_pt.y), Some("dock:close:77"));
        let mut ctrl2 = DockController::new(DockConfig::default());
        let c_step = 20.0_f32.min(mixed_bounds.hidden_terminals.max_scroll_px());
        assert_eq!(
            ctrl2.on_mouse_wheel_in_dock(
                c_pt,
                Some(rect),
                Some(&mixed_dl),
                VerticalWheel::Pixels(c_step),
                now,
                mixed_bounds,
            ),
            (true, true)
        );
        assert!((ctrl2.hidden_scroll_px() - c_step).abs() < 1e-3);
        assert_eq!(ctrl2.surface_scroll_px(), 0.0);
    }

    #[test]
    fn dock_apps_tab_clicks_hover_cursor_and_wheel_scroll() {
        use glyph_ui::{build_dock_sidebar_with_bounds, DockLiveAppEntry, DockLiveSummary};

        assert_eq!(
            parse_dock_hit_action("dock:tab:workspace"),
            Some(DockAction::SetTab(DockTab::Workspace))
        );
        assert_eq!(
            parse_dock_hit_action("dock:tab:apps"),
            Some(DockAction::SetTab(DockTab::Apps))
        );
        assert_eq!(
            parse_dock_hit_action("dock:app:toggle:arc_stage"),
            Some(DockAction::ToggleLiveApp("arc_stage".into()))
        );
        assert_eq!(
            parse_dock_hit_action("dock:app:keep:arc_stage"),
            Some(DockAction::ToggleKeepLiveApp("arc_stage".into()))
        );
        assert_eq!(
            parse_dock_hit_action("dock:app:unload:arc_stage"),
            Some(DockAction::UnloadLiveApp("arc_stage".into()))
        );
        assert_eq!(parse_dock_hit_action("dock:app:toggle:"), None);
        assert_eq!(parse_dock_hit_action("dock:app:keep:"), None);
        assert_eq!(parse_dock_hit_action("dock:app:unload:"), None);
        assert_eq!(
            parse_dock_hit_action("dock:stream_desk:workstation"),
            Some(DockAction::Host(HostKeyCommand::ConnectRemoteStream(
                "desk://workstation".into(),
            )))
        );
        assert_eq!(
            parse_dock_hit_action("dock:stream_virtual:workstation"),
            Some(DockAction::Host(HostKeyCommand::ConnectRemoteStream(
                "desk://workstation/virtual".into(),
            )))
        );
        assert_eq!(parse_dock_hit_action("dock:stream_desk:"), None);
        assert_eq!(parse_dock_hit_action("dock:stream_virtual:"), None);

        let theme = ThemeTokens::dark();
        let mut ctrl = DockController::new(DockConfig::default());
        let out = OutputId(1);
        let viewport = (1440.0, 900.0);
        let rect = Rect2D::new(0.0, 0.0, 240.0, 480.0);

        let ws_dl = build_dock_sidebar(&DockSidebarModel::default(), (240.0, 480.0), &theme);
        let apps_tab = ws_dl
            .hit_boxes
            .iter()
            .find(|h| h.id == "dock:tab:apps")
            .expect("dock:tab:apps hit box");
        let tab_pt = Vec2::new(
            apps_tab.rect[0] + apps_tab.rect[2] * 0.5,
            apps_tab.rect[1] + apps_tab.rect[3] * 0.5,
        );
        assert_eq!(
            ctrl.hover_cursor(Some(rect), Some(&ws_dl), tab_pt),
            Some(CursorIcon::Pointer)
        );
        let ev = ctrl.on_mouse_press(
            out,
            tab_pt,
            viewport,
            Some(rect),
            Some(&ws_dl),
            MouseButton::Left,
        );
        assert!(ev.consumed && ev.redraw);
        assert!(!ev.config_mutated && !ev.config_committed);
        assert_eq!(ev.actions, vec![DockAction::SetTab(DockTab::Apps)]);
        assert_eq!(ctrl.active_tab(), DockTab::Apps);
        let _ = ctrl.on_mouse_release(MouseButton::Left);

        let apps_model = DockSidebarModel {
            active_tab: DockTab::Apps,
            live_summary: DockLiveSummary {
                live_runtime: true,
                running_count: 10,
                total_count: 10,
                ..DockLiveSummary::default()
            },
            live_apps: (0..10)
                .map(|i| DockLiveAppEntry {
                    name: format!("app_{i}"),
                    enabled: true,
                    hooks: vec!["hud".into()],
                    ..DockLiveAppEntry::default()
                })
                .collect(),
            ..DockSidebarModel::default()
        };
        let (apps_dl, bounds) = build_dock_sidebar_with_bounds(&apps_model, (240.0, 480.0), &theme);
        assert!(bounds.live_apps.max_scroll_px() > 0.0);

        // Empty list space inside `dock:app_list` shows default cursor, not pointer.
        let empty_model = DockSidebarModel {
            active_tab: DockTab::Apps,
            ..DockSidebarModel::default()
        };
        let (empty_dl, _) = build_dock_sidebar_with_bounds(&empty_model, (240.0, 480.0), &theme);
        let list_hb = empty_dl
            .hit_boxes
            .iter()
            .find(|h| h.id == "dock:app_list")
            .expect("dock:app_list");
        let list_pt = Vec2::new(list_hb.rect[0] + 20.0, list_hb.rect[1] + 20.0);
        assert_eq!(
            ctrl.hover_cursor(Some(rect), Some(&empty_dl), list_pt),
            Some(CursorIcon::Default)
        );

        // Wheel scroll on Apps tab scrolls only app_scroll.
        let now = Instant::now();
        assert_eq!(
            ctrl.on_mouse_wheel_in_dock(
                Vec2::new(80.0, 220.0),
                Some(rect),
                Some(&apps_dl),
                VerticalWheel::Pixels(74.0),
                now,
                bounds,
            ),
            (true, true)
        );
        assert!((ctrl.app_scroll_px() - 74.0).abs() < 1e-3);
        assert_eq!(ctrl.surface_scroll_px(), 0.0);
        assert_eq!(ctrl.hidden_scroll_px(), 0.0);
        ctrl.sync_app_bounds(DockViewportBounds {
            content_height: 50.0,
            viewport_height: bounds.live_apps.viewport_height,
        });
        assert_eq!(ctrl.app_scroll_px(), 0.0);
    }

    #[test]
    fn dock_config_validate_covers_all_ranged_dock_settings_in_table() {
        let ranged_dock_keys: Vec<&str> = crate::settings::table::SETTINGS
            .iter()
            .filter(|s| s.key.starts_with("dock."))
            .filter(|s| {
                matches!(
                    s.kind,
                    crate::settings::table::Kind::Float { .. }
                        | crate::settings::table::Kind::Color { .. }
                )
            })
            .map(|s| s.key)
            .collect();
        assert_eq!(
            ranged_dock_keys,
            vec!["dock.width"],
            "update DockConfig::validate when adding new ranged dock.* settings"
        );
        assert!(DockConfig::default().validate().is_ok());
        assert!(DockConfig {
            width: DOCK_MIN_WIDTH - 1.0,
            ..DockConfig::default()
        }
        .validate()
        .is_err());
    }
}
