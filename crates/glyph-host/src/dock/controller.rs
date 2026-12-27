//! Stage dock sidebar controller state, per-list scroll manager, and drag lifecycle helpers.

use std::collections::{BTreeMap, BTreeSet};

use glam::Vec2;
use glyph_port::MouseButton;
use glyph_ui::{
    DockListScrollBounds, DockSide, DockSidebarModel, DockTab, DockViewportBounds, ScrollState,
};
use glyph_wm::OutputId;
use winit::window::CursorIcon;

use super::actions::DockAction;
use super::anim::DockAnimator;
use super::config::DockConfig;

/// Default discrete wheel steps (logical px per notch) for each dock list viewport.
pub(super) const DOCK_SURFACE_WHEEL_PX: f32 = 46.0;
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
pub(super) enum DockDragState {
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

/// Cohesive scroll state bundle for the three independent scrollable dock lists
/// (`OTHER WINDOWS`, `GROUPS`, and `RESIDENT APPS`).
#[derive(Clone, Debug)]
pub(super) struct DockScrollSet {
    pub(super) surface: ScrollState,
    pub(super) hidden: ScrollState,
    pub(super) app: ScrollState,
}

impl DockScrollSet {
    fn new() -> Self {
        Self {
            surface: ScrollState::with_line_height(DOCK_SURFACE_WHEEL_PX),
            hidden: ScrollState::with_line_height(DOCK_HIDDEN_WHEEL_PX),
            app: ScrollState::with_line_height(DOCK_APP_WHEEL_PX),
        }
    }

    fn is_animating(&self) -> bool {
        self.surface.is_animating() || self.hidden.is_animating() || self.app.is_animating()
    }

    fn step(&mut self, dt_secs: f32) -> (bool, bool) {
        let (m1, a1) = self.surface.step_with_change(dt_secs);
        let (m2, a2) = self.hidden.step_with_change(dt_secs);
        let (m3, a3) = self.app.step_with_change(dt_secs);
        (m1 || m2 || m3, a1 || a2 || a3)
    }

    fn snap(&mut self) -> bool {
        let s1 = self.surface.snap();
        let s2 = self.hidden.snap();
        let s3 = self.app.snap();
        s1 || s2 || s3
    }
}

/// Pure, deterministic Stage dock sidebar controller (config + resize/move drag + smooth scroll).
#[derive(Clone, Debug)]
pub struct DockController {
    pub(super) config: DockConfig,
    pub(super) active_tab: DockTab,
    pub(super) scroll: DockScrollSet,
    pub(super) anim: DockAnimator,
    group_folds: BTreeMap<String, bool>,
    /// Ephemeral per-output hidden-only group peeks while `Hidden` is OFF (never persisted).
    pub(super) group_peeks: BTreeSet<String>,
    collapsed_machines: BTreeSet<String>,
    pub(super) drag: DockDragState,
    /// The hit id under the pointer, kept only while the row style draws hover.
    hovered: Option<String>,
}

impl Default for DockController {
    fn default() -> Self {
        Self::new(DockConfig::default())
    }
}

impl DockController {
    /// Construct a dock controller from initial validated [`DockConfig`].
    #[must_use]
    pub fn new(config: DockConfig) -> Self {
        let collapsed = config.collapsed;
        Self {
            config,
            active_tab: DockTab::Workspace,
            scroll: DockScrollSet::new(),
            anim: DockAnimator::new(collapsed),
            group_folds: BTreeMap::new(),
            group_peeks: BTreeSet::new(),
            collapsed_machines: BTreeSet::new(),
            drag: DockDragState::Idle,
            hovered: None,
        }
    }

    /// The dock hit id under the pointer, for the row styles that draw hover.
    #[must_use]
    pub fn hovered(&self) -> Option<&str> {
        self.hovered.as_deref()
    }

    /// The pointer is on the dock hit box `id` (`None`: on none). `true` when what the dock
    /// draws changed: the classic rows draw no hover, so for them nothing is kept and
    /// nothing changes.
    pub fn set_hovered(&mut self, id: Option<&str>) -> bool {
        let id = id.filter(|_| self.config.row_style != glyph_ui::DockRowStyle::Classic);
        if self.hovered.as_deref() == id {
            return false;
        }
        self.hovered = id.map(str::to_owned);
        true
    }

    /// Per-output explicit fold override for group `key`, if set on this output's dock.
    #[must_use]
    pub fn group_fold(&self, key: &str) -> Option<bool> {
        self.group_folds.get(key).copied()
    }

    /// Set the explicit fold override for group `key` on this output's dock.
    pub fn set_group_fold(&mut self, key: impl Into<String>, folded: bool) {
        let key = key.into();
        if folded {
            self.group_peeks.remove(&key);
        }
        self.group_folds.insert(key, folded);
    }

    /// Remove any explicit fold override (and active peek) for group `key`, restoring default rules.
    pub fn clear_group_fold(&mut self, key: &str) {
        self.group_folds.remove(key);
        self.group_peeks.remove(key);
    }

    /// Persisted map of per-group fold overrides on this output's dock.
    #[must_use]
    pub fn group_folds(&self) -> &BTreeMap<String, bool> {
        &self.group_folds
    }

    /// Restore per-group fold overrides from session state or default seeds.
    pub fn set_group_folds(&mut self, folds: BTreeMap<String, bool>) {
        self.group_folds = folds;
        self.group_peeks.clear();
    }

    /// Whether group `key` currently has an ephemeral per-group peek revealing its hidden rows.
    #[must_use]
    pub fn is_group_peeked(&self, key: &str) -> bool {
        self.group_peeks.contains(key)
    }

    /// Set or clear an ephemeral per-group peek for `key`.
    pub fn set_group_peek(&mut self, key: impl Into<String>, peeked: bool) {
        let key = key.into();
        if peeked {
            self.group_peeks.insert(key);
        } else {
            self.group_peeks.remove(&key);
        }
    }

    /// Active ephemeral per-group peeks on this output's dock (used for dock cache invalidation).
    #[must_use]
    pub fn group_peeks(&self) -> &BTreeSet<String> {
        &self.group_peeks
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
        if self.active_tab != tab {
            self.active_tab = tab;
            let _ = self.anim.snap_lists();
        }
    }

    pub fn set_config(&mut self, config: DockConfig) {
        if config != self.config {
            self.drag = DockDragState::Idle;
        }
        if config.collapsed != self.config.collapsed {
            self.anim.set_collapsed(config.collapsed);
        }
        if config.side != self.config.side && (config.collapsed || self.anim.is_drawer_animating())
        {
            let _ = self.anim.snap_drawer(config.collapsed);
        }
        if config.group_sort != self.config.group_sort {
            let _ = self.anim.snap_lists();
        }
        if config.show_hidden_terminals != self.config.show_hidden_terminals {
            self.group_peeks.clear();
        }
        if config.row_style == glyph_ui::DockRowStyle::Classic {
            self.hovered = None;
        }
        self.config = config;
    }

    #[must_use]
    pub fn surface_scroll_px(&self) -> f32 {
        self.scroll.surface.offset_px()
    }

    #[must_use]
    pub fn hidden_scroll_px(&self) -> f32 {
        self.scroll.hidden.offset_px()
    }

    #[must_use]
    pub fn app_scroll_px(&self) -> f32 {
        self.scroll.app.offset_px()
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
        self.scroll
            .surface
            .set_bounds(bounds.content_height, bounds.viewport_height);
    }

    /// Sync pixel scroll bounds for `GROUPS`.
    pub fn sync_hidden_bounds(&mut self, bounds: DockViewportBounds) {
        self.scroll
            .hidden
            .set_bounds(bounds.content_height, bounds.viewport_height);
    }

    /// Sync pixel scroll bounds for `RESIDENT APPS`.
    pub fn sync_app_bounds(&mut self, bounds: DockViewportBounds) {
        self.scroll
            .app
            .set_bounds(bounds.content_height, bounds.viewport_height);
    }

    /// Whether any dock list scroll ease is currently animating.
    #[must_use]
    pub fn is_scroll_animating(&self) -> bool {
        self.scroll.is_animating()
    }

    /// Whether the whole-sidebar collapse/expand drawer slide spring is currently moving.
    #[must_use]
    pub fn is_drawer_animating(&self) -> bool {
        self.anim.is_drawer_animating()
    }

    /// Current normalized sidebar drawer open fraction (`0.0` = collapsed, `1.0` = expanded).
    #[must_use]
    pub fn drawer_open_progress(&self) -> f32 {
        self.anim.drawer_open_progress()
    }

    /// Whether any sidebar list disclosure or card enter/exit spring is currently moving.
    #[must_use]
    pub fn is_list_animating(&self) -> bool {
        self.anim.is_list_animating()
    }

    /// Whether any dock animation (drawer slide, list reveal, or smooth scroll) is active.
    #[must_use]
    pub fn is_animating(&self) -> bool {
        self.anim.is_animating() || self.scroll.is_animating()
    }

    /// Reconcile `model`'s `surfaces` and `hidden_terminals` against previous rendered slots so
    /// newly revealed rows glide open and disappeared rows collapse smoothly out as ghosts.
    pub fn reconcile_list_animations(&mut self, model: &mut DockSidebarModel, anim_enabled: bool) {
        self.anim.reconcile_lists(model, anim_enabled);
    }

    /// Snap only in-flight list reveal animations (dropping ghosts, setting live rows to `1.0`).
    pub fn snap_list_animations(&mut self) -> bool {
        self.anim.snap_lists()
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
        self.scroll
            .hidden
            .set_bounds(content_height, viewport_height);
        let _ = self.scroll.hidden.on_line_delta(lines, now);
    }

    /// Advance all active dock scroll eases by `dt_secs`, returning `(moved, still_animating)`.
    #[cfg(test)]
    pub fn step_scroll(&mut self, dt_secs: f32) -> (bool, bool) {
        self.scroll.step(dt_secs)
    }

    /// Advance all active dock animations (drawer slide, list reveals, and smooth scroll) by
    /// `dt_secs`, returning `(changed, still_animating)`.
    pub fn step_animations(&mut self, dt_secs: f32) -> (bool, bool) {
        let (mut a_changed, a_anim) = self.anim.step(dt_secs);
        let (s_changed, s_anim) = if !self.config.collapsed
            || self.anim.drawer_open_progress() > super::anim::DRAWER_TAB_HANDOFF
        {
            self.scroll.step(dt_secs)
        } else {
            // Once collapsed past the pull-tab handoff, snap any lingering scroll ease so
            // `is_animating()` settles cleanly to false and the collapsed pull-tab hits cache.
            a_changed |= self.scroll.snap();
            (false, false)
        };
        (a_changed || s_changed, a_anim || s_anim)
    }

    /// Snap all dock animations (drawer slide, list reveals, and scroll eases) immediately.
    pub fn snap_all_animations(&mut self) -> bool {
        let s = self.scroll.snap();
        let a = self.anim.snap_all(self.config.collapsed);
        s || a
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
        self.anim.set_collapsed(self.config.collapsed);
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
    pub(super) fn finish_drag(&mut self) -> (bool, bool) {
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
    #[cfg(test)]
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
}
