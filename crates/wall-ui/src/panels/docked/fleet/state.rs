//! Fleet panel input, persistent state, list cache, widget IDs, and palette helpers.

use crate::panels::text::RowHeights;
use std::collections::{BTreeMap, BTreeSet};

use wall_core::fleet::{FleetPanelData, FleetPrunePreview, FleetUsageLevel, FleetWork};
use wall_core::input::Platform;
use wall_core::store::FleetPanelPlacement;

use super::super::super::resize::ResizeState;
use super::super::{HeadDragState, AMBER, ERR_RED, MUTED, OK_GREEN};
use super::logic::{
    filter_history, filter_sessions, filter_sort_decisions, filter_sort_friction,
    filter_sort_tasks, FrictionDisplayItem, PendingConfirm,
};

/// Opaque `#10141c` background for the Fleet panel so terminals behind it never ghost through.
pub(crate) fn fleet_panel_bg() -> egui::Color32 {
    egui::Color32::from_rgb(16, 20, 28)
}

pub(super) const AMBER_BG: egui::Color32 = egui::Color32::from_rgb(0x33, 0x26, 0x10);
pub(super) const RED_BG: egui::Color32 = egui::Color32::from_rgb(0x36, 0x18, 0x1a);
pub(super) const GREEN_BG: egui::Color32 = egui::Color32::from_rgb(0x14, 0x33, 0x24);
pub(super) const BLUE_ACCENT: egui::Color32 = egui::Color32::from_rgb(0x74, 0xb9, 0xff);

/// Stable `egui::Id` for the Fleet panel's filter input.
pub(crate) fn filter_input_id() -> egui::Id {
    egui::Id::new("wall_fleet_filter")
}

/// Stable `egui::Id` for a task's block-reason input, keyed by task id so feed refreshes never
/// shift widget IDs and drop keyboard focus into a terminal.
pub(crate) fn block_reason_input_id(task_id: &str) -> egui::Id {
    egui::Id::new(("wall_fleet_block_reason", task_id))
}

/// Stable `egui::Id` for a decision's verbatim answer input, keyed by decision id so arriving rows
/// never shift widget IDs and leak typing/Enter into a terminal.
pub(crate) fn decision_answer_input_id(decision_id: &str) -> egui::Id {
    egui::Id::new(("wall_fleet_decision_answer", decision_id))
}

/// Stable `egui::Id` for the Friction tab's resolve-note input.
pub(crate) fn friction_note_input_id() -> egui::Id {
    egui::Id::new("wall_fleet_friction_note")
}

/// Stable `egui::Id` for the Data tab's prune-days input.
pub(crate) fn prune_days_input_id() -> egui::Id {
    egui::Id::new("wall_fleet_prune_days")
}

/// Plain-data inputs read by [`super::show`].
#[derive(Clone, Debug)]
pub struct FleetPanelInput<'a> {
    pub placement: &'a FleetPanelPlacement,
    pub work: &'a FleetWork,
    pub data: &'a FleetPanelData,
    /// Monotonic generation of `work` (`wall.work_gen()`), used to cache filtered/sorted indices.
    pub work_gen: u64,
    /// Monotonic generation of `data` (`wall.fleet_data_gen()`), used to cache filtered/sorted rows.
    pub data_gen: u64,
    /// Current wall clock timestamp in milliseconds (`wall.now_ms()`), used to expire stale
    /// prune previews.
    pub now_ms: f64,
    pub selected: Option<&'a str>,
    pub dock_rect: Option<egui::Rect>,
    pub platform: Platform,
}

/// Cached filtered/sorted row indices across frames keyed on snapshot generations and filter state
/// so stationary frames do zero O(N log N) sorting or lowercase allocations.
#[derive(Clone, Debug, Default)]
pub(super) struct FleetListCache {
    tasks_key: Option<(u64, String, bool, usize)>,
    pub(super) tasks: Vec<usize>,
    decisions_key: Option<(u64, String, bool, usize)>,
    pub(super) decisions: Vec<usize>,
    sessions_key: Option<(u64, String, usize)>,
    pub(super) sessions: Vec<usize>,
    friction_key: Option<(u64, String, usize)>,
    pub(super) friction: Vec<FrictionDisplayItem>,
    history_key: Option<(u64, String, usize)>,
    pub(super) history: Vec<usize>,
    /// Each list's measured row heights, kept by row content (`RowHeights`).
    pub(super) tasks_rows: RowHeights,
    /// Counts rebuilds of the filtered rows: part of each list's generation
    /// (`RowHeights::sync`), with the data generation and the open folds.
    pub(super) epoch: u64,
    /// The height the Tasks block bar and the Decisions answer bar took when last drawn
    /// (the list under which they sit takes the rest).
    pub(super) block_bar_h: Option<f32>,
    pub(super) answer_bar_h: Option<f32>,
    pub(super) decisions_rows: RowHeights,
    pub(super) sessions_rows: RowHeights,
    pub(super) friction_rows: RowHeights,
    pub(super) history_rows: RowHeights,
}

/// Persistent view-only state for the Fleet panel across frames.
#[derive(Clone, Debug)]
pub struct FleetPanelState {
    pub wants_keyboard: bool,
    pub head_drag: HeadDragState,
    pub resize: ResizeState,
    pub last_rect: Option<egui::Rect>,
    pub header_drag_rect: Option<egui::Rect>,
    /// Last rendered tab button rectangles keyed by `tab.as_str()`.
    pub tab_rects: BTreeMap<&'static str, egui::Rect>,
    pub filter: String,
    pub show_closed_tasks: bool,
    pub show_answered_decisions: bool,
    pub block_reason: String,
    pub decision_option: String,
    pub decision_answer_text: String,
    pub friction_note: String,
    pub prune_days: String,
    pub collapsed_hosts: BTreeSet<String>,
    /// The card folds open, as `task:<id>:<fold>` / `friction:<host>:<id>:<fold>`; every
    /// fold is closed until opened.
    pub open_folds: BTreeSet<String>,
    pub pending_confirm: Option<PendingConfirm>,
    /// The Practice tab's section, open file, draft and answer note.
    pub practice: super::practice::PracticeUiState,
    /// When `Some(days)`, a `wall.fleet.prune <days> --dry-run` is in flight awaiting preview.
    pub waiting_prune_dry_run: Option<u32>,
    /// Set when a prune dry-run confirmation expired unattended (`A3`), prompting the user to
    /// re-run instead of auto-re-running every 2 minutes.
    pub prune_preview_expired: bool,
    pub(super) last_promoted_prune_preview: Option<FleetPrunePreview>,
    pub(super) last_selected_task: Option<String>,
    pub(super) last_selected_decision: Option<String>,
    pub(super) focused_input_id: Option<egui::Id>,
    /// Latched when a focused Fleet text input disappears mid-typing (for example a task turns
    /// blocked or gets filtered out) so subsequent keystrokes/Enter never leak into a terminal
    /// until an explicit `blur()`, `Escape`, click, or focus transfer (`E2`).
    pub(super) keyboard_capture_hold: bool,
    pub(super) blurred: bool,
    pub(super) cache: FleetListCache,
    #[cfg(test)]
    pub(crate) cache_rebuilds: usize,
}

impl Default for FleetPanelState {
    fn default() -> Self {
        Self {
            wants_keyboard: false,
            head_drag: HeadDragState::default(),
            resize: ResizeState::default(),
            last_rect: None,
            header_drag_rect: None,
            tab_rects: BTreeMap::new(),
            filter: String::new(),
            show_closed_tasks: false,
            show_answered_decisions: false,
            block_reason: String::new(),
            decision_option: String::new(),
            decision_answer_text: String::new(),
            friction_note: String::new(),
            prune_days: "30".to_string(),
            collapsed_hosts: BTreeSet::new(),
            open_folds: BTreeSet::new(),
            pending_confirm: None,
            practice: Default::default(),
            waiting_prune_dry_run: None,
            prune_preview_expired: false,
            last_promoted_prune_preview: None,
            last_selected_task: None,
            last_selected_decision: None,
            focused_input_id: None,
            keyboard_capture_hold: false,
            blurred: false,
            cache: FleetListCache::default(),
            #[cfg(test)]
            cache_rebuilds: 0,
        }
    }
}

impl FleetPanelState {
    /// Whether an inline text input in the Fleet panel currently claims keyboard events.
    pub const fn wants_keyboard(&self) -> bool {
        self.wants_keyboard
    }

    /// Release keyboard focus from every inline Fleet text input (for example when clicking the
    /// canvas or running a navigation chord).
    pub fn blur(&mut self) {
        self.blurred = true;
        self.keyboard_capture_hold = false;
        self.wants_keyboard = false;
    }

    pub(super) fn ensure_tasks_cache(&mut self, input: &FleetPanelInput<'_>) {
        let key = (
            input.work_gen,
            self.filter.clone(),
            self.show_closed_tasks,
            input.work.tasks.len(),
        );
        if self.cache.tasks_key.as_ref() == Some(&key) {
            return;
        }
        self.cache.tasks =
            filter_sort_tasks(&input.work.tasks, &self.filter, self.show_closed_tasks);
        self.cache.tasks_key = Some(key);
        self.cache.epoch += 1;
        #[cfg(test)]
        {
            self.cache_rebuilds += 1;
        }
    }

    pub(super) fn ensure_decisions_cache(&mut self, input: &FleetPanelInput<'_>) {
        let key = (
            input.work_gen,
            self.filter.clone(),
            self.show_answered_decisions,
            input.work.decisions.len(),
        );
        if self.cache.decisions_key.as_ref() == Some(&key) {
            return;
        }
        self.cache.decisions = filter_sort_decisions(
            &input.work.decisions,
            &self.filter,
            self.show_answered_decisions,
        );
        self.cache.decisions_key = Some(key);
        self.cache.epoch += 1;
        #[cfg(test)]
        {
            self.cache_rebuilds += 1;
        }
    }

    pub(super) fn ensure_sessions_cache(&mut self, input: &FleetPanelInput<'_>) {
        let key = (
            input.data_gen,
            self.filter.clone(),
            input.data.sessions.len(),
        );
        if self.cache.sessions_key.as_ref() == Some(&key) {
            return;
        }
        self.cache.sessions = filter_sessions(&input.data.sessions, &self.filter);
        self.cache.sessions_key = Some(key);
        self.cache.epoch += 1;
        #[cfg(test)]
        {
            self.cache_rebuilds += 1;
        }
    }

    pub(super) fn ensure_friction_cache(&mut self, input: &FleetPanelInput<'_>) {
        let total_entries: usize = input.data.friction.iter().map(|h| h.entries.len()).sum();
        let key = (input.data_gen, self.filter.clone(), total_entries);
        if self.cache.friction_key.as_ref() == Some(&key) {
            return;
        }
        self.cache.friction = filter_sort_friction(&input.data.friction, &self.filter);
        self.cache.friction_key = Some(key);
        self.cache.epoch += 1;
        #[cfg(test)]
        {
            self.cache_rebuilds += 1;
        }
    }

    pub(super) fn ensure_history_cache(&mut self, input: &FleetPanelInput<'_>) {
        let key = (
            input.data_gen,
            self.filter.clone(),
            input.data.history.len(),
        );
        if self.cache.history_key.as_ref() == Some(&key) {
            return;
        }
        self.cache.history = filter_history(&input.data.history, &self.filter);
        self.cache.history_key = Some(key);
        self.cache.epoch += 1;
        #[cfg(test)]
        {
            self.cache_rebuilds += 1;
        }
    }
}

pub(super) fn task_state_color(state: &str) -> egui::Color32 {
    match state {
        "in_progress" => BLUE_ACCENT,
        "review" | "green" => OK_GREEN,
        "blocked" => ERR_RED,
        "open" => AMBER,
        _ => MUTED,
    }
}

pub(super) fn usage_level_color(level: FleetUsageLevel) -> egui::Color32 {
    match level {
        FleetUsageLevel::Ok => OK_GREEN,
        FleetUsageLevel::Warn => AMBER,
        FleetUsageLevel::Over => ERR_RED,
    }
}
