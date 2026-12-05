//! Docked/floating Fleet panel (`Tasks`, `Decisions`, `Sessions`, `Friction`, `History`, `Data`,
//! `Usage`) driven by plain-data snapshots built in `wall_core::fleet` and projected by
//! `wall::agents` (never borrowing `agent_manager_core::Model` into egui).
//!
//! Stateless draw contract: `show(ctx, state, input, out) -> bool` reads `FleetPanelInput`, keeps
//! view-only filter/draft/confirm/cache state in `FleetPanelState`, and emits first-class `wall.*`
//! verbs (`wall.fleet.*`, `wall.task.*`, `wall.decision.answer`, `wall.friction.resolve`).

use std::collections::{BTreeMap, BTreeSet};

use wall_core::dock::{PanelKind, DOCK_WIDTHS};
use wall_core::fleet::{
    FleetDataLine, FleetDecision, FleetDecisionDetail, FleetPanelData, FleetPrunePreview, FleetTab,
    FleetTask, FleetTaskDetail, FleetUsageLevel, FleetUsageLine, FleetWork, OfferState,
    PRUNE_PREVIEW_TTL_MS,
};
use wall_core::input::Platform;
use wall_core::store::{FleetPanelPlacement, PanelSide};

use super::super::card::{self, Card, CardRow};
use super::super::resize::{self, ResizeSpec, ResizeState};
use super::super::sanitize_egui_text;
use super::{
    dock_buttons_rtl, handle_head_drag, panel_viewport_rect, resolve_panel_box, HeadDragState,
    ACTIVE_ROW_BG, AMBER, BAR_TRACK_BG, BORDER, BRIGHT, BTN_ON_BG, DESC_TEXT, ERR_RED, FIELD_BG,
    HEAD_BORDER, LABEL, MUTED, NOTICE_BG, OK_GREEN, TEXT,
};

/// Opaque `#10141c` background for the Fleet panel so terminals behind it never ghost through.
pub(crate) fn fleet_panel_bg() -> egui::Color32 {
    egui::Color32::from_rgb(16, 20, 28)
}

const AMBER_BG: egui::Color32 = egui::Color32::from_rgb(0x33, 0x26, 0x10);
const RED_BG: egui::Color32 = egui::Color32::from_rgb(0x36, 0x18, 0x1a);
const GREEN_BG: egui::Color32 = egui::Color32::from_rgb(0x14, 0x33, 0x24);
const BLUE_ACCENT: egui::Color32 = egui::Color32::from_rgb(0x74, 0xb9, 0xff);

/// Fixed single-line height for virtualized list rows rendered via `ScrollArea::show_rows`.
const LIST_ROW_H: f32 = 28.0;

/// Upper bound on detail text bodies so an enormous note or task body never stalls layout.
const MAX_DETAIL_CHARS: usize = 8192;

const ALL_TABS: &[FleetTab] = &[
    FleetTab::Tasks,
    FleetTab::Decisions,
    FleetTab::Sessions,
    FleetTab::Friction,
    FleetTab::History,
    FleetTab::Data,
    FleetTab::Usage,
];

/// Inline note shown when confirming a terminal-staged decision answer (`TASKS.md §5`).
pub const DECIDE_ANSWER_PERSON_NOTE: &str =
    "Decision answers require direct person proof in a clean terminal. Confirming stages the exact `agent decide answer` command in a display terminal for you to inspect and press Enter.";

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

/// Item identity that a [`PendingConfirm`] belongs to; when that item leaves the open set or
/// selection/tab changes, the confirmation is dropped automatically.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfirmItemKey {
    Task(String),
    Decision(String),
    Session(String),
    Friction { host: String, id: i64 },
    Prune(u32),
}

/// Pending inline confirmation for destructive or terminal-staged fleet actions.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingConfirm {
    pub tab: FleetTab,
    pub item_key: ConfirmItemKey,
    pub title: String,
    pub body: String,
    pub yes_label: String,
    pub verb: String,
    pub danger: bool,
    /// Optional wall-clock expiry (`now_ms`) after which a preview-based confirmation (such as
    /// `wall.fleet.prune`) expires and triggers a fresh dry run instead of running stale copy.
    pub expires_at_ms: Option<f64>,
}

/// Plain-data inputs read by [`show`].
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

#[derive(Clone, Debug, PartialEq, Eq)]
enum FrictionDisplayItem {
    HostHeader(usize),
    HostError(usize),
    Entry(usize, usize),
}

/// Cached filtered/sorted row indices across frames keyed on snapshot generations and filter state
/// so stationary frames do zero O(N log N) sorting or lowercase allocations.
#[derive(Clone, Debug, Default)]
struct FleetListCache {
    tasks_key: Option<(u64, String, bool, usize)>,
    tasks: Vec<usize>,
    decisions_key: Option<(u64, String, bool, usize)>,
    decisions: Vec<usize>,
    sessions_key: Option<(u64, String, usize)>,
    sessions: Vec<usize>,
    friction_key: Option<(u64, String, usize)>,
    friction: Vec<FrictionDisplayItem>,
    history_key: Option<(u64, String, usize)>,
    history: Vec<usize>,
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
    pub pending_confirm: Option<PendingConfirm>,
    /// When `Some(days)`, a `wall.fleet.prune <days> --dry-run` is in flight awaiting preview.
    pub waiting_prune_dry_run: Option<u32>,
    /// Set when a prune dry-run confirmation expired unattended (`A3`), prompting the user to
    /// re-run instead of auto-re-running every 2 minutes.
    pub prune_preview_expired: bool,
    last_promoted_prune_preview: Option<FleetPrunePreview>,
    last_selected_task: Option<String>,
    last_selected_decision: Option<String>,
    focused_input_id: Option<egui::Id>,
    /// Latched when a focused Fleet text input disappears mid-typing (for example a task turns
    /// blocked or gets filtered out) so subsequent keystrokes/Enter never leak into a terminal
    /// until an explicit `blur()`, `Escape`, click, or focus transfer (`E2`).
    keyboard_capture_hold: bool,
    blurred: bool,
    cache: FleetListCache,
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
            pending_confirm: None,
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

    fn ensure_tasks_cache(&mut self, input: &FleetPanelInput<'_>) {
        let key = (
            input.work_gen,
            self.filter.clone(),
            self.show_closed_tasks,
            input.work.tasks.len(),
        );
        if self.cache.tasks_key.as_ref() == Some(&key) {
            return;
        }
        let needle = self.filter.trim().to_ascii_lowercase();
        let mut indices: Vec<usize> = input
            .work
            .tasks
            .iter()
            .enumerate()
            .filter(|(_, t)| self.show_closed_tasks || t.is_open())
            .filter(|(_, t)| {
                needle.is_empty()
                    || t.id.to_ascii_lowercase().contains(&needle)
                    || t.title.to_ascii_lowercase().contains(&needle)
                    || t.owner.to_ascii_lowercase().contains(&needle)
                    || t.state.to_ascii_lowercase().contains(&needle)
                    || t.source.to_ascii_lowercase().contains(&needle)
            })
            .map(|(idx, _)| idx)
            .collect();
        indices.sort_by(|&ai, &bi| {
            let a = &input.work.tasks[ai];
            let b = &input.work.tasks[bi];
            task_state_rank(&a.state)
                .cmp(&task_state_rank(&b.state))
                .then_with(|| a.priority.cmp(&b.priority))
                .then_with(|| a.id.cmp(&b.id))
        });
        self.cache.tasks = indices;
        self.cache.tasks_key = Some(key);
        #[cfg(test)]
        {
            self.cache_rebuilds += 1;
        }
    }

    fn ensure_decisions_cache(&mut self, input: &FleetPanelInput<'_>) {
        let key = (
            input.work_gen,
            self.filter.clone(),
            self.show_answered_decisions,
            input.work.decisions.len(),
        );
        if self.cache.decisions_key.as_ref() == Some(&key) {
            return;
        }
        let needle = self.filter.trim().to_ascii_lowercase();
        let mut indices: Vec<usize> = input
            .work
            .decisions
            .iter()
            .enumerate()
            .filter(|(_, d)| self.show_answered_decisions || d.is_open())
            .filter(|(_, d)| {
                needle.is_empty()
                    || d.id.to_ascii_lowercase().contains(&needle)
                    || d.question.to_ascii_lowercase().contains(&needle)
                    || d.item_id.to_ascii_lowercase().contains(&needle)
                    || d.kind.to_ascii_lowercase().contains(&needle)
            })
            .map(|(idx, _)| idx)
            .collect();
        indices.sort_by(|&ai, &bi| {
            let a = &input.work.decisions[ai];
            let b = &input.work.decisions[bi];
            let a_open = u8::from(!a.is_open());
            let b_open = u8::from(!b.is_open());
            a_open
                .cmp(&b_open)
                .then_with(|| b.blocking.cmp(&a.blocking))
                .then_with(|| a.id.cmp(&b.id))
        });
        self.cache.decisions = indices;
        self.cache.decisions_key = Some(key);
        #[cfg(test)]
        {
            self.cache_rebuilds += 1;
        }
    }

    fn ensure_sessions_cache(&mut self, input: &FleetPanelInput<'_>) {
        let key = (
            input.data_gen,
            self.filter.clone(),
            input.data.sessions.len(),
        );
        if self.cache.sessions_key.as_ref() == Some(&key) {
            return;
        }
        let needle = self.filter.trim().to_ascii_lowercase();
        let indices: Vec<usize> = input
            .data
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                needle.is_empty()
                    || s.session_id.to_ascii_lowercase().contains(&needle)
                    || s.host.to_ascii_lowercase().contains(&needle)
                    || s.agent.to_ascii_lowercase().contains(&needle)
                    || s.project.to_ascii_lowercase().contains(&needle)
                    || s.title.to_ascii_lowercase().contains(&needle)
                    || s.harness.to_ascii_lowercase().contains(&needle)
            })
            .map(|(idx, _)| idx)
            .collect();
        self.cache.sessions = indices;
        self.cache.sessions_key = Some(key);
        #[cfg(test)]
        {
            self.cache_rebuilds += 1;
        }
    }

    fn ensure_friction_cache(&mut self, input: &FleetPanelInput<'_>) {
        let total_entries: usize = input.data.friction.iter().map(|h| h.entries.len()).sum();
        let key = (input.data_gen, self.filter.clone(), total_entries);
        if self.cache.friction_key.as_ref() == Some(&key) {
            return;
        }
        let needle = self.filter.trim().to_ascii_lowercase();
        let mut items = Vec::new();
        for (hi, host) in input.data.friction.iter().enumerate() {
            items.push(FrictionDisplayItem::HostHeader(hi));
            if !host.error.is_empty() {
                items.push(FrictionDisplayItem::HostError(hi));
            }
            let mut entries: Vec<usize> = host
                .entries
                .iter()
                .enumerate()
                .filter(|(_, r)| {
                    needle.is_empty()
                        || r.summary.to_ascii_lowercase().contains(&needle)
                        || r.kind.to_ascii_lowercase().contains(&needle)
                        || r.id.to_string().contains(&needle)
                })
                .map(|(ei, _)| ei)
                .collect();
            entries.sort_by_key(|&ei| {
                let r = &host.entries[ei];
                (u8::from(!r.is_open()), std::cmp::Reverse(r.votes), r.id)
            });
            for ei in entries {
                items.push(FrictionDisplayItem::Entry(hi, ei));
            }
        }
        self.cache.friction = items;
        self.cache.friction_key = Some(key);
        #[cfg(test)]
        {
            self.cache_rebuilds += 1;
        }
    }

    fn ensure_history_cache(&mut self, input: &FleetPanelInput<'_>) {
        let key = (
            input.data_gen,
            self.filter.clone(),
            input.data.history.len(),
        );
        if self.cache.history_key.as_ref() == Some(&key) {
            return;
        }
        let needle = self.filter.trim().to_ascii_lowercase();
        let indices: Vec<usize> = input
            .data
            .history
            .iter()
            .enumerate()
            .filter(|(_, h)| {
                needle.is_empty()
                    || h.command_line.to_ascii_lowercase().contains(&needle)
                    || h.host.to_ascii_lowercase().contains(&needle)
                    || h.agent.to_ascii_lowercase().contains(&needle)
                    || h.error.to_ascii_lowercase().contains(&needle)
            })
            .map(|(idx, _)| idx)
            .collect();
        self.cache.history = indices;
        self.cache.history_key = Some(key);
        #[cfg(test)]
        {
            self.cache_rebuilds += 1;
        }
    }
}

fn is_unsafe_display_char(c: char) -> bool {
    (c.is_control() && c != '\n' && c != '\t')
        || matches!(
            c,
            '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{061C}'
        )
}

/// Sanitize untrusted multiline text for egui display: replaces modifier glyphs missing from
/// Hack (`sanitize_egui_text`), strips control/bidi characters, and caps total length.
fn clean_text(raw: &str) -> String {
    let sanitized = sanitize_egui_text(raw);
    let mut out = String::with_capacity(sanitized.len().min(MAX_DETAIL_CHARS));
    let mut count = 0usize;
    let mut truncated = false;
    for c in sanitized.chars() {
        if is_unsafe_display_char(c) {
            continue;
        }
        if count >= MAX_DETAIL_CHARS {
            truncated = true;
            break;
        }
        out.push(c);
        count += 1;
    }
    if truncated {
        out.push('…');
    }
    out
}

/// Sanitize and elide an untrusted single-line string for fixed-height virtualized rows.
fn clean_single_line(raw: &str, max_chars: usize) -> String {
    let sanitized = sanitize_egui_text(raw);
    let mut out = String::with_capacity(sanitized.len().min(max_chars.saturating_mul(2)));
    let mut count = 0usize;
    let mut truncated = false;
    for c in sanitized.chars() {
        if is_unsafe_display_char(c) {
            continue;
        }
        let mapped = match c {
            '\n' | '\r' | '\t' => ' ',
            other => other,
        };
        if count >= max_chars {
            truncated = true;
            break;
        }
        out.push(mapped);
        count += 1;
    }
    if truncated {
        out.push('…');
    }
    out
}

/// Compute an approximate character budget for single-line monospace text inside `avail_px`.
fn mono_char_budget(avail_px: f32, font_px: f32) -> usize {
    let char_w = (font_px * 0.62).max(4.0);
    ((avail_px / char_w).floor() as usize).clamp(8, 220)
}

/// Quote a single argument for a wall command line (`wall_core::commands::split_args`).
fn quote_verb_arg(raw: &str) -> String {
    if !raw.is_empty()
        && !raw
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\'))
    {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for ch in raw.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' | '\r' => out.push(' '),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

fn tab_label(tab: FleetTab) -> &'static str {
    match tab {
        FleetTab::Tasks => "Tasks",
        FleetTab::Decisions => "Decisions",
        FleetTab::Sessions => "Sessions",
        FleetTab::Friction => "Friction",
        FleetTab::History => "History",
        FleetTab::Data => "Data",
        FleetTab::Usage => "Usage",
    }
}

fn task_state_color(state: &str) -> egui::Color32 {
    match state {
        "in_progress" => BLUE_ACCENT,
        "review" | "green" => OK_GREEN,
        "blocked" => ERR_RED,
        "open" => AMBER,
        _ => MUTED,
    }
}

fn task_state_rank(state: &str) -> u8 {
    match state {
        "blocked" => 0,
        "in_progress" => 1,
        "review" => 2,
        "green" => 3,
        "open" => 4,
        _ => 5,
    }
}

fn confirm_still_valid(
    confirm: &PendingConfirm,
    active_tab: FleetTab,
    input: &FleetPanelInput<'_>,
) -> bool {
    if confirm.tab != active_tab {
        return false;
    }
    match &confirm.item_key {
        ConfirmItemKey::Task(id) => {
            if let Some(sel) = input.selected {
                if sel != id {
                    return false;
                }
            }
            input
                .work
                .tasks
                .iter()
                .find(|t| t.id == *id)
                .is_some_and(FleetTask::is_open)
        }
        ConfirmItemKey::Decision(id) => {
            if let Some(sel) = input.selected {
                if sel != id {
                    return false;
                }
            }
            input
                .work
                .decisions
                .iter()
                .find(|d| d.id == *id)
                .is_some_and(FleetDecision::is_open)
        }
        ConfirmItemKey::Session(key) => input
            .data
            .sessions
            .iter()
            .any(|s| s.local && !s.untracked && s.key() == *key),
        ConfirmItemKey::Friction { host, id } => input.data.friction.iter().any(|h| {
            h.local && h.host == *host && h.entries.iter().any(|e| e.id == *id && e.is_open())
        }),
        ConfirmItemKey::Prune(_) => !confirm.expires_at_ms.is_some_and(|exp| input.now_ms >= exp),
    }
}

/// Draw the docked or floating Fleet panel for one frame, appending emitted `wall.*` verbs to `out`.
///
/// Returns `true` iff an inline text box inside the panel wants keyboard input this frame.
pub fn show(
    ctx: &egui::Context,
    state: &mut FleetPanelState,
    input: &FleetPanelInput<'_>,
    out: &mut Vec<String>,
) -> bool {
    state.wants_keyboard = false;
    state.tab_rects.clear();

    let prev_focused_id = state.focused_input_id;
    let do_blur = std::mem::take(&mut state.blurred);
    if do_blur {
        state.keyboard_capture_hold = false;
        let prev_focus = state.focused_input_id.take();
        let last_task = state.last_selected_task.clone();
        let last_dec = state.last_selected_decision.clone();
        ctx.memory_mut(|m| {
            if let Some(id) = prev_focus {
                m.surrender_focus(id);
            }
            m.surrender_focus(filter_input_id());
            m.surrender_focus(friction_note_input_id());
            m.surrender_focus(prune_days_input_id());
            if let Some(tid) = last_task.as_deref() {
                m.surrender_focus(block_reason_input_id(tid));
            }
            if let Some(did) = last_dec.as_deref() {
                m.surrender_focus(decision_answer_input_id(did));
            }
        });
    }

    if !input.placement.open {
        state.last_rect = None;
        state.header_drag_rect = None;
        state.head_drag = HeadDragState::default();
        state.resize = ResizeState::default();
        state.pending_confirm = None;
        state.waiting_prune_dry_run = None;
        state.prune_preview_expired = false;
        state.focused_input_id = None;
        state.keyboard_capture_hold = false;
        return false;
    }

    let viewport = panel_viewport_rect(ctx);
    let side = input.placement.side;
    let limits = PanelKind::Fleet.limits();
    let default_w = match side {
        PanelSide::Float => resize::float_width(
            &state.resize,
            &input.placement.size,
            limits.float_default_width as f32,
            viewport,
        ),
        PanelSide::Left | PanelSide::Right => DOCK_WIDTHS.fleet as f32,
    };
    let (mut origin, width, mut max_height) = resolve_panel_box(
        viewport,
        side,
        input.dock_rect,
        input.placement.float,
        &state.head_drag,
        default_w,
    );
    let held_height = match side {
        PanelSide::Float => resize::float_height(&state.resize, &input.placement.size, viewport)
            .or(Some(
                (limits.float_default_height.unwrap_or(560.0) as f32).min(max_height),
            )),
        PanelSide::Left | PanelSide::Right => Some(max_height),
    };
    if side == PanelSide::Float {
        if let Some(at) = resize::float_origin(&state.resize) {
            origin = at;
        }
        if let Some(h) = held_height {
            max_height = h;
        }
        max_height = max_height.min(resize::room_below(origin.y, viewport));
    }
    let rim = if side == PanelSide::Float {
        resize::FLOAT_RIM_PX
    } else {
        0.0
    };
    let width = (width - 2.0 * rim).max(200.0);
    let max_height = (max_height - 2.0 * rim).max(160.0);

    let rounding = match side {
        PanelSide::Float => ctx.global_style().visuals.window_corner_radius,
        PanelSide::Left | PanelSide::Right => egui::CornerRadius::ZERO,
    };
    let frame_stroke = match side {
        PanelSide::Float => egui::Stroke::new(1.0, BORDER),
        PanelSide::Left | PanelSide::Right => egui::Stroke::NONE,
    };

    let open_decisions = input.work.open_decisions().len();
    let active_tab = input.placement.tab;

    // Promote a newly completed `wall.fleet.prune <days> --dry-run --preview` into the inline
    // confirmation box (quoting the dry-run stdout before actual deletion), ignoring previews
    // that have already expired past `PRUNE_PREVIEW_TTL_MS`.
    if let Some(preview) = input.data.prune_preview.as_ref() {
        if active_tab == FleetTab::Data
            && !preview.is_expired(input.now_ms)
            && state.last_promoted_prune_preview.as_ref() != Some(preview)
        {
            state.last_promoted_prune_preview = Some(preview.clone());
            state.waiting_prune_dry_run = None;
            state.prune_preview_expired = false;
            state.pending_confirm = Some(PendingConfirm {
                tab: FleetTab::Data,
                item_key: ConfirmItemKey::Prune(preview.days),
                title: clean_text(&preview.title),
                body: clean_text(&preview.body),
                yes_label: "Prune".to_string(),
                verb: format!("wall.fleet.prune {}", preview.days),
                danger: true,
                expires_at_ms: Some(preview.created_at_ms + PRUNE_PREVIEW_TTL_MS),
            });
        }
    } else {
        state.last_promoted_prune_preview = None;
    }

    // Drop any stale confirmation whose item closed, whose tab/selection moved away, or whose
    // prune preview expired (dropping with a "preview expired, run again" notice and NO automatic
    // re-run so an unattended confirm never loops forever — `A3`).
    if let Some(confirm) = state.pending_confirm.as_ref() {
        if !confirm_still_valid(confirm, active_tab, input) {
            let expired_prune = matches!(
                (&confirm.item_key, confirm.expires_at_ms),
                (ConfirmItemKey::Prune(_), Some(exp))
                    if confirm.tab == active_tab && input.now_ms >= exp
            );
            state.pending_confirm = None;
            if expired_prune {
                state.prune_preview_expired = true;
            }
        }
    }

    if state.keyboard_capture_hold {
        let esc_released =
            ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        let click_released = ctx.input(|i| i.pointer.any_pressed());
        if esc_released || click_released {
            state.keyboard_capture_hold = false;
        }
    }

    let mut focused_id: Option<egui::Id> = None;
    let mut rendered_input_ids: Vec<egui::Id> = Vec::with_capacity(4);

    let area_resp = egui::Area::new(egui::Id::new("wall_fleet_panel"))
        .fixed_pos(origin)
        .order(egui::Order::Foreground)
        .constrain(false)
        .show(ctx, |ui| {
            if ui.is_sizing_pass() {
                ui.ctx().request_discard("wall_fleet initial sizing");
            }
            let panel_frame = egui::Frame::NONE
                .fill(fleet_panel_bg())
                .corner_radius(rounding)
                .stroke(frame_stroke);

            let frame_resp = panel_frame.show(ui, |ui| {
                ui.set_width(width);
                ui.set_min_height(max_height);
                ui.set_max_height(max_height);
                ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);

                // ── Header ───────────────────────────────────────────────
                let head_rect = egui::Frame::NONE
                    .inner_margin(egui::Margin {
                        left: 10,
                        right: 6,
                        top: 6,
                        bottom: 6,
                    })
                    .show(ui, |ui| {
                        let header_w = (width - 16.0).max(60.0);
                        ui.allocate_ui_with_layout(
                            egui::vec2(header_w, 18.0),
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(2.0, 0.0);
                                dock_buttons_rtl(ui, "wall.fleet", side, "close fleet panel", out);

                                let mut title = "fleet".to_string();
                                if !input.work.tasks_host.is_empty() {
                                    title.push_str(" · ");
                                    title.push_str(&clean_single_line(&input.work.tasks_host, 40));
                                }
                                if input.work.stale {
                                    title.push_str(" · stale");
                                }
                                let title_col = if input.work.stale { AMBER } else { BRIGHT };
                                let galley = ui.painter().layout_no_wrap(
                                    title,
                                    egui::FontId::monospace(12.0),
                                    title_col,
                                );
                                let avail = ui.available_width().max(galley.size().x + 8.0);
                                let (title_rect, title_resp) = ui.allocate_exact_size(
                                    egui::vec2(avail, 18.0),
                                    if side == PanelSide::Float {
                                        egui::Sense::drag()
                                    } else {
                                        egui::Sense::hover()
                                    },
                                );
                                ui.painter().galley(
                                    egui::pos2(
                                        title_rect.left(),
                                        title_rect.center().y - galley.size().y * 0.5,
                                    ),
                                    galley,
                                    title_col,
                                );
                                state.header_drag_rect = Some(title_rect);
                                handle_head_drag(
                                    ui,
                                    &title_resp,
                                    side,
                                    origin,
                                    &mut state.head_drag,
                                    "wall.fleet",
                                    out,
                                );
                            },
                        );
                    })
                    .response
                    .rect;
                ui.painter().line_segment(
                    [head_rect.left_bottom(), head_rect.right_bottom()],
                    egui::Stroke::new(1.0, HEAD_BORDER),
                );

                // ── 7-tab strip ──────────────────────────────────────────
                let tab_rect = egui::Frame::NONE
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.set_width((width - 20.0).max(80.0));
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                            for &tab in ALL_TABS {
                                let is_active = tab == active_tab;
                                let label = if tab == FleetTab::Decisions && open_decisions > 0 {
                                    format!("Decisions ({open_decisions})")
                                } else {
                                    tab_label(tab).to_string()
                                };
                                let (fg, bg, stroke_col) = if is_active {
                                    (BRIGHT, ACTIVE_ROW_BG, BLUE_ACCENT)
                                } else if tab == FleetTab::Decisions && open_decisions > 0 {
                                    if input.work.stale {
                                        (MUTED, BTN_ON_BG, BORDER)
                                    } else {
                                        (AMBER, AMBER_BG, AMBER)
                                    }
                                } else {
                                    (DESC_TEXT, BTN_ON_BG, BORDER)
                                };
                                let btn = egui::Button::new(
                                    egui::RichText::new(label)
                                        .font(egui::FontId::monospace(11.0))
                                        .color(fg),
                                )
                                .fill(bg)
                                .stroke(egui::Stroke::new(1.0, stroke_col))
                                .corner_radius(egui::CornerRadius::same(4));
                                let resp =
                                    ui.add(btn).on_hover_cursor(egui::CursorIcon::PointingHand);
                                state.tab_rects.insert(tab.as_str(), resp.rect);
                                if resp.clicked() {
                                    state.pending_confirm = None;
                                    state.keyboard_capture_hold = false;
                                    out.push(format!("wall.fleet.open {}", tab.as_str()));
                                }
                            }
                        });
                    })
                    .response
                    .rect;
                ui.painter().line_segment(
                    [tab_rect.left_bottom(), tab_rect.right_bottom()],
                    egui::Stroke::new(1.0, HEAD_BORDER),
                );

                // ── Filter bar ───────────────────────────────────────────
                let filter_rect = egui::Frame::NONE
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.set_width((width - 20.0).max(80.0));
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(6.0, 0.0);
                            let fid = filter_input_id();
                            rendered_input_ids.push(fid);
                            let edit = egui::TextEdit::singleline(&mut state.filter)
                                .id(fid)
                                .hint_text("filter…")
                                .font(egui::FontId::monospace(11.5))
                                .desired_width((width - 140.0).max(90.0))
                                .background_color(FIELD_BG);
                            if ui.add(edit).has_focus() {
                                focused_id = Some(fid);
                            }
                            if !state.filter.is_empty() && small_button(ui, "×", MUTED, BTN_ON_BG)
                            {
                                state.filter.clear();
                            }
                            match active_tab {
                                FleetTab::Tasks => {
                                    ui.checkbox(
                                        &mut state.show_closed_tasks,
                                        egui::RichText::new("closed")
                                            .font(egui::FontId::monospace(11.0))
                                            .color(DESC_TEXT),
                                    );
                                }
                                FleetTab::Decisions => {
                                    ui.checkbox(
                                        &mut state.show_answered_decisions,
                                        egui::RichText::new("answered")
                                            .font(egui::FontId::monospace(11.0))
                                            .color(DESC_TEXT),
                                    );
                                }
                                _ => {}
                            }
                        });
                    })
                    .response
                    .rect;
                ui.painter().line_segment(
                    [filter_rect.left_bottom(), filter_rect.right_bottom()],
                    egui::Stroke::new(1.0, HEAD_BORDER),
                );

                // ── Global error / last action feedback / confirmation ───
                if !input.data.error.is_empty() {
                    draw_banner(ui, width, &clean_text(&input.data.error), ERR_RED, RED_BG);
                }
                if let Some(msg) = input
                    .data
                    .last_action_output
                    .as_deref()
                    .filter(|s| !s.is_empty())
                {
                    let clean_msg = clean_text(msg);
                    let is_err = clean_msg.contains("failed:") || clean_msg.starts_with("ERR");
                    let (fg, bg) = if is_err {
                        (ERR_RED, RED_BG)
                    } else {
                        (OK_GREEN, GREEN_BG)
                    };
                    draw_banner(ui, width, &clean_msg, fg, bg);
                }
                if let Some(confirm) = state.pending_confirm.clone() {
                    draw_confirm_box(ui, width, &confirm, &mut state.pending_confirm, out);
                }
                if state.keyboard_capture_hold {
                    draw_banner(
                        ui,
                        width,
                        "focused input closed — press Esc or click to return keys to terminal",
                        AMBER,
                        AMBER_BG,
                    );
                }

                // ── Active tab body ──────────────────────────────────────
                let body_h = (max_height - (ui.cursor().top() - origin.y) - 6.0).max(80.0);
                let inner_w = (width - 20.0).max(120.0);
                egui::Frame::NONE
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.set_width(inner_w);
                        ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                        match active_tab {
                            FleetTab::Tasks => {
                                if let Some(id) = show_tasks_tab(
                                    ui,
                                    state,
                                    input,
                                    inner_w,
                                    body_h - 12.0,
                                    &mut rendered_input_ids,
                                    out,
                                ) {
                                    focused_id = Some(id);
                                }
                            }
                            FleetTab::Decisions => {
                                if let Some(id) = show_decisions_tab(
                                    ui,
                                    state,
                                    input,
                                    inner_w,
                                    body_h - 12.0,
                                    &mut rendered_input_ids,
                                    out,
                                ) {
                                    focused_id = Some(id);
                                }
                            }
                            FleetTab::Sessions => {
                                show_sessions_tab(ui, state, input, inner_w, body_h - 12.0, out);
                            }
                            FleetTab::Friction => {
                                if let Some(id) = show_friction_tab(
                                    ui,
                                    state,
                                    input,
                                    inner_w,
                                    body_h - 12.0,
                                    &mut rendered_input_ids,
                                    out,
                                ) {
                                    focused_id = Some(id);
                                }
                            }
                            FleetTab::History => {
                                show_history_tab(ui, state, input, inner_w, body_h - 12.0);
                            }
                            FleetTab::Data => {
                                egui::ScrollArea::vertical()
                                    .id_salt("wall_fleet_data_scroll")
                                    .max_height((body_h - 12.0).max(60.0))
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        if let Some(id) = show_data_tab(
                                            ui,
                                            state,
                                            input,
                                            (inner_w - 8.0).max(100.0),
                                            &mut rendered_input_ids,
                                            out,
                                        ) {
                                            focused_id = Some(id);
                                        }
                                    });
                            }
                            FleetTab::Usage => {
                                egui::ScrollArea::vertical()
                                    .id_salt("wall_fleet_usage_scroll")
                                    .max_height((body_h - 12.0).max(60.0))
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        show_usage_tab(
                                            ui,
                                            state,
                                            input,
                                            (inner_w - 8.0).max(100.0),
                                        );
                                    });
                            }
                        }
                    });
            });

            let r = frame_resp.response.rect;
            state.last_rect = Some(r);
            match side {
                PanelSide::Left => {
                    ui.painter().line_segment(
                        [
                            egui::pos2(r.right(), r.top()),
                            egui::pos2(r.right(), r.bottom()),
                        ],
                        egui::Stroke::new(1.0, BORDER),
                    );
                }
                PanelSide::Right => {
                    ui.painter().line_segment(
                        [
                            egui::pos2(r.left(), r.top()),
                            egui::pos2(r.left(), r.bottom()),
                        ],
                        egui::Stroke::new(1.0, BORDER),
                    );
                }
                PanelSide::Float => {}
            }
            resize::grips(
                ui,
                &mut state.resize,
                &ResizeSpec {
                    verb: "wall.fleet",
                    side,
                    rect: r,
                    limits,
                    viewport,
                    centered: false,
                },
                out,
            );
        });
    let _ = area_resp;

    if focused_id.is_some() {
        state.keyboard_capture_hold = false;
    } else if !do_blur && prev_focused_id.is_some_and(|pid| !rendered_input_ids.contains(&pid)) {
        // E2: The focused text field disappeared mid-typing (e.g. task turned blocked or was
        // filtered out). Keep capturing keyboard events until explicit blur, Esc, or click so
        // trailing keystrokes and Enter never leak into a focused terminal.
        state.keyboard_capture_hold = true;
    }

    state.focused_input_id = focused_id;
    state.wants_keyboard = focused_id.is_some() || state.keyboard_capture_hold;
    state.wants_keyboard
}

fn draw_pill(ui: &mut egui::Ui, text: &str, fg: egui::Color32, bg: egui::Color32) {
    let clean = clean_single_line(text, 48);
    let galley = ui
        .painter()
        .layout_no_wrap(clean, egui::FontId::monospace(10.0), fg);
    let pad = egui::vec2(10.0, 2.0);
    let (rect, _) = ui.allocate_exact_size(galley.size() + pad, egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(3), bg);
        ui.painter().galley(
            egui::pos2(rect.min.x + 5.0, rect.center().y - galley.size().y * 0.5),
            galley,
            fg,
        );
    }
}

fn small_button(ui: &mut egui::Ui, label: &str, fg: egui::Color32, bg: egui::Color32) -> bool {
    let clean = clean_single_line(label, 48);
    ui.add(
        egui::Button::new(
            egui::RichText::new(clean)
                .font(egui::FontId::monospace(11.0))
                .color(fg),
        )
        .fill(bg)
        .stroke(egui::Stroke::new(1.0, BORDER))
        .corner_radius(egui::CornerRadius::same(4)),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
    .clicked()
}

fn offer_button(
    ui: &mut egui::Ui,
    label: &str,
    offer: &OfferState,
    fg: egui::Color32,
    bg: egui::Color32,
) -> bool {
    let btn = egui::Button::new(
        egui::RichText::new(label)
            .font(egui::FontId::monospace(11.0))
            .color(if offer.ready { fg } else { MUTED }),
    )
    .fill(if offer.ready { bg } else { NOTICE_BG })
    .stroke(egui::Stroke::new(
        1.0,
        if offer.ready { fg } else { BORDER },
    ))
    .corner_radius(egui::CornerRadius::same(4));
    let resp = ui.add_enabled(offer.ready, btn);
    let resp = if !offer.why_off.is_empty() {
        let tip = clean_text(&offer.why_off);
        resp.on_disabled_hover_text(tip.clone()).on_hover_text(tip)
    } else {
        resp
    };
    offer.ready && resp.clicked()
}

fn draw_banner(ui: &mut egui::Ui, width: f32, text: &str, fg: egui::Color32, bg: egui::Color32) {
    egui::Frame::NONE
        .fill(bg)
        .inner_margin(egui::Margin::symmetric(10, 5))
        .show(ui, |ui| {
            ui.set_width((width - 20.0).max(80.0));
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
            ui.label(
                egui::RichText::new(text)
                    .font(egui::FontId::monospace(11.0))
                    .color(fg),
            );
        });
}

fn draw_confirm_box(
    ui: &mut egui::Ui,
    width: f32,
    confirm: &PendingConfirm,
    slot: &mut Option<PendingConfirm>,
    out: &mut Vec<String>,
) {
    let (accent, bg) = if confirm.danger {
        (ERR_RED, RED_BG)
    } else {
        (AMBER, AMBER_BG)
    };
    egui::Frame::NONE
        .fill(bg)
        .stroke(egui::Stroke::new(1.0, accent))
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width((width - 20.0).max(80.0));
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
            ui.label(
                egui::RichText::new(&confirm.title)
                    .font(egui::FontId::monospace(11.5))
                    .strong()
                    .color(accent),
            );
            ui.label(
                egui::RichText::new(&confirm.body)
                    .font(egui::FontId::monospace(10.5))
                    .color(TEXT),
            );
            ui.horizontal(|ui| {
                if small_button(ui, &confirm.yes_label, BRIGHT, accent) {
                    out.push(confirm.verb.clone());
                    *slot = None;
                }
                if small_button(ui, "Cancel", TEXT, BTN_ON_BG) {
                    *slot = None;
                }
            });
        });
}

fn show_tasks_tab(
    ui: &mut egui::Ui,
    state: &mut FleetPanelState,
    input: &FleetPanelInput<'_>,
    inner_w: f32,
    avail_h: f32,
    rendered_input_ids: &mut Vec<egui::Id>,
    out: &mut Vec<String>,
) -> Option<egui::Id> {
    let mut focused = None;
    let start_y = ui.cursor().top();
    if !input.data.tasks_error.is_empty() {
        draw_banner(
            ui,
            inner_w,
            &clean_text(&input.data.tasks_error),
            ERR_RED,
            RED_BG,
        );
    }
    if !input.work.known && input.work.tasks.is_empty() {
        ui.label(
            egui::RichText::new("Loading tasks…")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return None;
    }

    state.ensure_tasks_cache(input);
    let total = state.cache.tasks.len();
    if total == 0 {
        ui.label(
            egui::RichText::new("No matching tasks.")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return None;
    }

    // E2: Prefer explicit selection, then pin the previously selected task across refreshes so a
    // new higher-priority task arriving never jumps selection, clears drafts, or drops focus.
    let selected_idx = input
        .selected
        .and_then(|id| {
            state
                .cache
                .tasks
                .iter()
                .copied()
                .find(|&idx| input.work.tasks[idx].id == id)
        })
        .or_else(|| {
            state.last_selected_task.as_deref().and_then(|id| {
                state
                    .cache
                    .tasks
                    .iter()
                    .copied()
                    .find(|&idx| input.work.tasks[idx].id == id)
            })
        })
        .or_else(|| state.cache.tasks.first().copied());
    let selected_id = selected_idx.map(|idx| input.work.tasks[idx].id.as_str());

    if state.last_selected_task.as_deref() != selected_id {
        state.last_selected_task = selected_id.map(str::to_string);
        state.block_reason.clear();
    }

    let used_h = (ui.cursor().top() - start_y).max(0.0);
    let rem_h = (avail_h - used_h).max(120.0);
    let list_natural = (total as f32 * (LIST_ROW_H + 4.0) + 4.0).min(rem_h * 0.44);
    let list_h = list_natural.max(LIST_ROW_H + 8.0);
    let row_w = (inner_w - 10.0).max(100.0);

    let mut clicked_id: Option<String> = None;
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(0.0, 4.0);
        egui::ScrollArea::vertical()
            .id_salt("wall_fleet_tasks_list")
            .max_height(list_h)
            .auto_shrink([false, false])
            .show_rows(ui, LIST_ROW_H, total, |ui, range| {
                for pos in range {
                    let idx = state.cache.tasks[pos];
                    let task = &input.work.tasks[idx];
                    let is_selected = selected_id == Some(task.id.as_str());
                    let row_bg = if is_selected {
                        ACTIVE_ROW_BG
                    } else {
                        NOTICE_BG
                    };
                    let stroke_col = if is_selected {
                        BLUE_ACCENT
                    } else {
                        HEAD_BORDER
                    };
                    ui.push_id(("task_row", task.id.as_str()), |ui| {
                        let (row_rect, resp) = ui.allocate_exact_size(
                            egui::vec2(row_w, LIST_ROW_H),
                            egui::Sense::click(),
                        );
                        let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                        if ui.is_rect_visible(row_rect) {
                            ui.painter().rect(
                                row_rect,
                                egui::CornerRadius::same(4),
                                row_bg,
                                egui::Stroke::new(1.0, stroke_col),
                                egui::StrokeKind::Inside,
                            );
                            let content = row_rect.shrink2(egui::vec2(6.0, 3.0));
                            let mut child = ui.new_child(
                                egui::UiBuilder::new()
                                    .max_rect(content)
                                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
                            );
                            child.set_clip_rect(content);
                            child.spacing_mut().item_spacing = egui::vec2(5.0, 0.0);
                            draw_pill(
                                &mut child,
                                &task.state,
                                task_state_color(&task.state),
                                FIELD_BG,
                            );
                            child.label(
                                egui::RichText::new(format!("p{}", task.priority))
                                    .font(egui::FontId::monospace(10.5))
                                    .color(MUTED),
                            );
                            child.label(
                                egui::RichText::new(clean_single_line(&task.id, 32))
                                    .font(egui::FontId::monospace(11.0))
                                    .strong()
                                    .color(BRIGHT),
                            );
                            if task.blocked_by_decision {
                                draw_pill(&mut child, "dec", AMBER, AMBER_BG);
                            }
                            if !task.owner.is_empty() {
                                draw_pill(&mut child, &task.owner, BLUE_ACCENT, FIELD_BG);
                            }
                            let title_budget = mono_char_budget(child.available_width(), 11.0);
                            child.label(
                                egui::RichText::new(clean_single_line(&task.title, title_budget))
                                    .font(egui::FontId::monospace(11.0))
                                    .color(TEXT),
                            );
                        }
                        if resp.clicked() {
                            clicked_id = Some(task.id.clone());
                        }
                    });
                }
            });
    });
    if let Some(id) = clicked_id {
        state.pending_confirm = None;
        out.push(format!("wall.fleet.open tasks {id}"));
    }

    if let Some(idx) = selected_idx {
        let task = &input.work.tasks[idx];
        let detail_h = (rem_h - list_h - 8.0).max(120.0);
        ui.add_space(4.0);
        egui::ScrollArea::vertical()
            .id_salt(("wall_fleet_task_detail", task.id.as_str()))
            .max_height(detail_h)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                focused = show_task_detail_card(
                    ui,
                    state,
                    task,
                    input.data.task_details.get(task.id.as_str()),
                    &input.work.decisions,
                    (inner_w - 8.0).max(100.0),
                    rendered_input_ids,
                    out,
                );
            });
    }
    focused
}

#[expect(
    clippy::too_many_arguments,
    reason = "task detail card borrows plain data slices and output buffers"
)]
fn show_task_detail_card(
    ui: &mut egui::Ui,
    state: &mut FleetPanelState,
    task: &FleetTask,
    detail: Option<&FleetTaskDetail>,
    decisions: &[FleetDecision],
    inner_w: f32,
    rendered_input_ids: &mut Vec<egui::Id>,
    out: &mut Vec<String>,
) -> Option<egui::Id> {
    let mut focused = None;
    let offers = detail
        .map(|d| d.offers.clone())
        .unwrap_or_else(|| FleetPanelData::fallback_task_offers(task, decisions));

    egui::Frame::NONE
        .fill(NOTICE_BG)
        .stroke(egui::Stroke::new(1.0, BORDER))
        .corner_radius(egui::CornerRadius::same(5))
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width((inner_w - 20.0).max(80.0));
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 5.0);

            ui.label(
                egui::RichText::new(format!(
                    "{} · {}",
                    clean_single_line(&task.id, 64),
                    clean_text(&task.title)
                ))
                .font(egui::FontId::monospace(12.0))
                .strong()
                .color(BRIGHT),
            );
            ui.horizontal_wrapped(|ui| {
                draw_pill(ui, &task.state, task_state_color(&task.state), FIELD_BG);
                draw_pill(ui, &format!("p{}", task.priority), MUTED, FIELD_BG);
                if !task.owner.is_empty() {
                    draw_pill(ui, &format!("owner: {}", task.owner), BLUE_ACCENT, FIELD_BG);
                }
                if !task.source.is_empty() {
                    draw_pill(ui, &format!("src: {}", task.source), DESC_TEXT, FIELD_BG);
                }
                if !task.updated_at.is_empty() {
                    draw_pill(ui, &task.updated_at, MUTED, FIELD_BG);
                }
            });
            if !task.blocked_reason.is_empty() {
                ui.label(
                    egui::RichText::new(format!("blocked: {}", clean_text(&task.blocked_reason)))
                        .font(egui::FontId::monospace(11.0))
                        .color(ERR_RED),
                );
            }

            // Action row
            ui.horizontal_wrapped(|ui| {
                if offer_button(ui, "Claim", &offers.claim, OK_GREEN, GREEN_BG) {
                    out.push(format!("wall.task.claim {}", task.id));
                }
                if offer_button(ui, "Release", &offers.release, TEXT, BTN_ON_BG) {
                    out.push(format!("wall.task.update {} --release", task.id));
                }
                if offer_button(ui, "Unblock", &offers.unblock, OK_GREEN, GREEN_BG) {
                    out.push(format!("wall.task.update {} --unblock", task.id));
                }
                if offer_button(ui, "Review", &offers.to_review, BLUE_ACCENT, BTN_ON_BG) {
                    out.push(format!("wall.task.update {} --state review", task.id));
                }
                if offer_button(ui, "Done", &offers.done, OK_GREEN, GREEN_BG) {
                    out.push(format!("wall.task.done {}", task.id));
                }
                if offer_button(ui, "Cancel task", &offers.cancel, ERR_RED, RED_BG) {
                    let body = if !offers.cancel_confirm.is_empty() {
                        clean_text(&offers.cancel_confirm)
                    } else {
                        format!("Cancel task {}? This closes it.", task.id)
                    };
                    state.pending_confirm = Some(PendingConfirm {
                        tab: FleetTab::Tasks,
                        item_key: ConfirmItemKey::Task(task.id.clone()),
                        title: format!("Cancel {}", clean_single_line(&task.id, 48)),
                        body,
                        yes_label: "Cancel task".to_string(),
                        verb: format!("wall.task.update {} --state cancelled", task.id),
                        danger: true,
                        expires_at_ms: None,
                    });
                }
            });

            if task.is_open() && task.state != "blocked" {
                ui.horizontal(|ui| {
                    let bid = block_reason_input_id(&task.id);
                    rendered_input_ids.push(bid);
                    let edit = egui::TextEdit::singleline(&mut state.block_reason)
                        .id(bid)
                        .hint_text("block reason…")
                        .font(egui::FontId::monospace(11.0))
                        .desired_width((inner_w - 110.0).max(80.0))
                        .background_color(FIELD_BG);
                    if ui.add(edit).has_focus() {
                        focused = Some(bid);
                    }
                    let trimmed = state.block_reason.trim();
                    let can_block = !trimmed.is_empty();
                    let resp = ui.add_enabled(
                        can_block,
                        egui::Button::new(
                            egui::RichText::new("Block")
                                .font(egui::FontId::monospace(11.0))
                                .color(if can_block { AMBER } else { MUTED }),
                        )
                        .fill(if can_block { AMBER_BG } else { NOTICE_BG })
                        .stroke(egui::Stroke::new(1.0, BORDER)),
                    );
                    if can_block && resp.clicked() {
                        let q = quote_verb_arg(trimmed);
                        out.push(format!("wall.task.update {} --block {q}", task.id));
                        state.block_reason.clear();
                    }
                });
            }

            if let Some(d) = detail {
                if !d.body.is_empty() {
                    ui.label(
                        egui::RichText::new(clean_text(&d.body))
                            .font(egui::FontId::monospace(11.0))
                            .color(TEXT),
                    );
                }
                if !d.refs.is_empty() {
                    ui.label(
                        egui::RichText::new("refs")
                            .font(egui::FontId::monospace(10.5))
                            .strong()
                            .color(DESC_TEXT),
                    );
                    for r in &d.refs {
                        let summary = [
                            r.source.as_str(),
                            r.line.as_str(),
                            r.revision.as_str(),
                            r.subject.as_str(),
                        ]
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" · ");
                        ui.label(
                            egui::RichText::new(format!("  {}", clean_text(&summary)))
                                .font(egui::FontId::monospace(10.5))
                                .color(LABEL),
                        );
                    }
                }
                if !d.deps.is_empty() {
                    ui.label(
                        egui::RichText::new(format!("deps: {}", clean_text(&d.deps.join(", "))))
                            .font(egui::FontId::monospace(10.5))
                            .color(DESC_TEXT),
                    );
                }
                if !d.notes.is_empty() {
                    ui.label(
                        egui::RichText::new("notes")
                            .font(egui::FontId::monospace(10.5))
                            .strong()
                            .color(DESC_TEXT),
                    );
                    for n in &d.notes {
                        ui.label(
                            egui::RichText::new(format!(
                                "  [{} {}] {}",
                                clean_single_line(&n.created_at, 32),
                                clean_single_line(&n.author, 32),
                                clean_text(&n.body)
                            ))
                            .font(egui::FontId::monospace(10.5))
                            .color(TEXT),
                        );
                    }
                }
                if !d.artifacts.is_empty() {
                    ui.label(
                        egui::RichText::new("artifacts")
                            .font(egui::FontId::monospace(10.5))
                            .strong()
                            .color(DESC_TEXT),
                    );
                    for a in &d.artifacts {
                        ui.label(
                            egui::RichText::new(format!(
                                "  {} · {} ({})",
                                clean_single_line(&a.kind, 24),
                                clean_single_line(&a.ref_value, 96),
                                clean_single_line(&a.host, 32)
                            ))
                            .font(egui::FontId::monospace(10.5))
                            .color(LABEL),
                        );
                    }
                }
            }
        });
    focused
}

fn show_decisions_tab(
    ui: &mut egui::Ui,
    state: &mut FleetPanelState,
    input: &FleetPanelInput<'_>,
    inner_w: f32,
    avail_h: f32,
    rendered_input_ids: &mut Vec<egui::Id>,
    out: &mut Vec<String>,
) -> Option<egui::Id> {
    let mut focused = None;
    let start_y = ui.cursor().top();
    if !input.data.decisions_error.is_empty() {
        draw_banner(
            ui,
            inner_w,
            &clean_text(&input.data.decisions_error),
            ERR_RED,
            RED_BG,
        );
    }
    if !input.work.known && input.work.decisions.is_empty() {
        ui.label(
            egui::RichText::new("Loading decisions…")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return None;
    }

    state.ensure_decisions_cache(input);
    let total = state.cache.decisions.len();
    if total == 0 {
        ui.label(
            egui::RichText::new("No matching decisions.")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return None;
    }

    // E2: Prefer explicit selection, then pin the previously selected decision across refreshes
    // so a new blocking decision arriving never jumps selection, clears drafts, or drops focus.
    let selected_idx = input
        .selected
        .and_then(|id| {
            state
                .cache
                .decisions
                .iter()
                .copied()
                .find(|&idx| input.work.decisions[idx].id == id)
        })
        .or_else(|| {
            state.last_selected_decision.as_deref().and_then(|id| {
                state
                    .cache
                    .decisions
                    .iter()
                    .copied()
                    .find(|&idx| input.work.decisions[idx].id == id)
            })
        })
        .or_else(|| state.cache.decisions.first().copied());
    let selected_id = selected_idx.map(|idx| input.work.decisions[idx].id.as_str());

    if state.last_selected_decision.as_deref() != selected_id {
        state.last_selected_decision = selected_id.map(str::to_string);
        state.decision_option.clear();
        state.decision_answer_text.clear();
    }

    let used_h = (ui.cursor().top() - start_y).max(0.0);
    let rem_h = (avail_h - used_h).max(120.0);
    let list_natural = (total as f32 * (LIST_ROW_H + 4.0) + 4.0).min(rem_h * 0.40);
    let list_h = list_natural.max(LIST_ROW_H + 8.0);
    let row_w = (inner_w - 10.0).max(100.0);

    let mut clicked_id: Option<String> = None;
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(0.0, 4.0);
        egui::ScrollArea::vertical()
            .id_salt("wall_fleet_decisions_list")
            .max_height(list_h)
            .auto_shrink([false, false])
            .show_rows(ui, LIST_ROW_H, total, |ui, range| {
                for pos in range {
                    let idx = state.cache.decisions[pos];
                    let dec = &input.work.decisions[idx];
                    let is_selected = selected_id == Some(dec.id.as_str());
                    let row_bg = if is_selected {
                        ACTIVE_ROW_BG
                    } else {
                        NOTICE_BG
                    };
                    let stroke_col = if is_selected { AMBER } else { HEAD_BORDER };
                    let status_col = if dec.is_open() { AMBER } else { OK_GREEN };
                    ui.push_id(("decision_row", dec.id.as_str()), |ui| {
                        let (row_rect, resp) = ui.allocate_exact_size(
                            egui::vec2(row_w, LIST_ROW_H),
                            egui::Sense::click(),
                        );
                        let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                        if ui.is_rect_visible(row_rect) {
                            ui.painter().rect(
                                row_rect,
                                egui::CornerRadius::same(4),
                                row_bg,
                                egui::Stroke::new(1.0, stroke_col),
                                egui::StrokeKind::Inside,
                            );
                            let content = row_rect.shrink2(egui::vec2(6.0, 3.0));
                            let mut child = ui.new_child(
                                egui::UiBuilder::new()
                                    .max_rect(content)
                                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
                            );
                            child.set_clip_rect(content);
                            child.spacing_mut().item_spacing = egui::vec2(5.0, 0.0);
                            draw_pill(&mut child, &dec.status, status_col, FIELD_BG);
                            if dec.blocking {
                                draw_pill(&mut child, "blocking", ERR_RED, RED_BG);
                            }
                            if !dec.kind.is_empty() {
                                draw_pill(&mut child, &dec.kind, DESC_TEXT, FIELD_BG);
                            }
                            child.label(
                                egui::RichText::new(clean_single_line(&dec.id, 32))
                                    .font(egui::FontId::monospace(11.0))
                                    .strong()
                                    .color(BRIGHT),
                            );
                            let q_budget = mono_char_budget(child.available_width(), 11.0);
                            child.label(
                                egui::RichText::new(clean_single_line(&dec.question, q_budget))
                                    .font(egui::FontId::monospace(11.0))
                                    .color(TEXT),
                            );
                        }
                        if resp.clicked() {
                            clicked_id = Some(dec.id.clone());
                        }
                    });
                }
            });
    });
    if let Some(id) = clicked_id {
        state.pending_confirm = None;
        out.push(format!("wall.fleet.open decisions {id}"));
    }

    if let Some(idx) = selected_idx {
        let dec = &input.work.decisions[idx];
        let detail_h = (rem_h - list_h - 8.0).max(120.0);
        ui.add_space(4.0);
        egui::ScrollArea::vertical()
            .id_salt(("wall_fleet_decision_detail", dec.id.as_str()))
            .max_height(detail_h)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                focused = show_decision_detail_card(
                    ui,
                    state,
                    dec,
                    input.data.decision_details.get(dec.id.as_str()),
                    (inner_w - 8.0).max(100.0),
                    rendered_input_ids,
                    out,
                );
            });
    }
    focused
}

fn show_decision_detail_card(
    ui: &mut egui::Ui,
    state: &mut FleetPanelState,
    dec: &FleetDecision,
    detail: Option<&FleetDecisionDetail>,
    inner_w: f32,
    rendered_input_ids: &mut Vec<egui::Id>,
    out: &mut Vec<String>,
) -> Option<egui::Id> {
    let mut focused = None;
    let needs = detail
        .map(|d| d.needs.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("—");
    let proof_kind = detail
        .map(|d| d.proof_kind.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("—");
    let answer_kind = detail
        .map(|d| d.answer_kind.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("—");

    egui::Frame::NONE
        .fill(NOTICE_BG)
        .stroke(egui::Stroke::new(1.0, BORDER))
        .corner_radius(egui::CornerRadius::same(5))
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width((inner_w - 20.0).max(80.0));
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 5.0);

            ui.label(
                egui::RichText::new(format!(
                    "{} · {}",
                    clean_single_line(&dec.id, 64),
                    clean_text(&dec.question)
                ))
                .font(egui::FontId::monospace(12.0))
                .strong()
                .color(BRIGHT),
            );

            // Provenance strip: ALWAYS visible (`TASKS.md §5`).
            ui.horizontal_wrapped(|ui| {
                let kind_val = if dec.kind.is_empty() {
                    "—"
                } else {
                    &dec.kind
                };
                draw_pill(ui, &format!("kind: {kind_val}"), DESC_TEXT, FIELD_BG);
                draw_pill(ui, &format!("needs: {needs}"), BLUE_ACCENT, FIELD_BG);
                draw_pill(ui, &format!("proof: {proof_kind}"), AMBER, FIELD_BG);
                draw_pill(ui, &format!("answer_kind: {answer_kind}"), LABEL, FIELD_BG);
                if dec.blocking {
                    draw_pill(ui, "blocking", ERR_RED, RED_BG);
                }
            });

            if !dec.item_id.is_empty() {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("task:")
                            .font(egui::FontId::monospace(10.5))
                            .color(MUTED),
                    );
                    if small_button(ui, &dec.item_id, BLUE_ACCENT, FIELD_BG) {
                        out.push(format!("wall.fleet.open tasks {}", dec.item_id));
                    }
                });
            }

            if let Some(d) = detail {
                if !d.recommendation.is_empty() {
                    ui.label(
                        egui::RichText::new(format!(
                            "recommended: {}",
                            clean_text(&d.recommendation)
                        ))
                        .font(egui::FontId::monospace(11.0))
                        .color(OK_GREEN),
                    );
                }
                if !d.options.is_empty() {
                    ui.label(
                        egui::RichText::new("options")
                            .font(egui::FontId::monospace(10.5))
                            .strong()
                            .color(DESC_TEXT),
                    );
                    for opt in &d.options {
                        let chosen = state.decision_option == opt.key;
                        ui.horizontal_wrapped(|ui| {
                            if dec.is_open() {
                                let fg = if chosen { BRIGHT } else { BLUE_ACCENT };
                                let bg = if chosen { ACTIVE_ROW_BG } else { FIELD_BG };
                                if small_button(ui, &opt.key, fg, bg) {
                                    if chosen {
                                        state.decision_option.clear();
                                    } else {
                                        state.decision_option = opt.key.clone();
                                    }
                                }
                            } else {
                                draw_pill(ui, &opt.key, DESC_TEXT, FIELD_BG);
                            }
                            let label = if opt.detail.is_empty() {
                                clean_text(&opt.label)
                            } else {
                                format!("{} — {}", clean_text(&opt.label), clean_text(&opt.detail))
                            };
                            ui.label(
                                egui::RichText::new(label)
                                    .font(egui::FontId::monospace(10.5))
                                    .color(TEXT),
                            );
                        });
                    }
                }

                // Answered / relayed provenance
                if !dec.is_open() || !d.answer_verbatim.is_empty() || !d.answered_by.is_empty() {
                    egui::Frame::NONE
                        .fill(FIELD_BG)
                        .stroke(egui::Stroke::new(1.0, HEAD_BORDER))
                        .corner_radius(egui::CornerRadius::same(4))
                        .inner_margin(egui::Margin::symmetric(8, 6))
                        .show(ui, |ui| {
                            ui.set_width((inner_w - 38.0).max(80.0));
                            if !d.chosen_option.is_empty() {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "option: {}",
                                        clean_single_line(&d.chosen_option, 48)
                                    ))
                                    .font(egui::FontId::monospace(10.5))
                                    .color(OK_GREEN),
                                );
                            }
                            if !d.answer_verbatim.is_empty() {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "answer: {}",
                                        clean_text(&d.answer_verbatim)
                                    ))
                                    .font(egui::FontId::monospace(11.0))
                                    .color(BRIGHT),
                                );
                            }
                            let mut meta_parts = Vec::new();
                            if !d.answered_by.is_empty() {
                                meta_parts
                                    .push(format!("by {}", clean_single_line(&d.answered_by, 48)));
                            }
                            if !d.answered_host.is_empty() {
                                meta_parts.push(format!(
                                    "on {}",
                                    clean_single_line(&d.answered_host, 48)
                                ));
                            }
                            if !d.answered_at.is_empty() {
                                meta_parts
                                    .push(format!("at {}", clean_single_line(&d.answered_at, 48)));
                            }
                            if !d.relayed_from_host.is_empty() {
                                meta_parts.push(format!(
                                    "relayed from {}",
                                    clean_single_line(&d.relayed_from_host, 48)
                                ));
                            }
                            if !d.relayed_msg_ref.is_empty() {
                                meta_parts.push(format!(
                                    "msg {}",
                                    clean_single_line(&d.relayed_msg_ref, 48)
                                ));
                            }
                            if !d.relayed_msg_at.is_empty() {
                                meta_parts.push(format!(
                                    "msg_at {}",
                                    clean_single_line(&d.relayed_msg_at, 48)
                                ));
                            }
                            if d.recorded_after_fact {
                                meta_parts.push("recorded_after_fact".to_string());
                            }
                            if !meta_parts.is_empty() {
                                ui.label(
                                    egui::RichText::new(meta_parts.join(" · "))
                                        .font(egui::FontId::monospace(10.0))
                                        .color(MUTED),
                                );
                            }
                        });
                }

                if !d.notes.is_empty() {
                    ui.label(
                        egui::RichText::new("notes")
                            .font(egui::FontId::monospace(10.5))
                            .strong()
                            .color(DESC_TEXT),
                    );
                    for n in &d.notes {
                        ui.label(
                            egui::RichText::new(format!(
                                "  [{} {}] {}",
                                clean_single_line(&n.created_at, 32),
                                clean_single_line(&n.author, 32),
                                clean_text(&n.body)
                            ))
                            .font(egui::FontId::monospace(10.5))
                            .color(TEXT),
                        );
                    }
                }
            }

            // Open decision: stage `agent decide answer` via explicit confirmation.
            if dec.is_open() {
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new("Stage answer (runs in a clean display terminal):")
                        .font(egui::FontId::monospace(10.5))
                        .color(DESC_TEXT),
                );
                let aid = decision_answer_input_id(&dec.id);
                rendered_input_ids.push(aid);
                let edit = egui::TextEdit::singleline(&mut state.decision_answer_text)
                    .id(aid)
                    .hint_text("verbatim answer text…")
                    .font(egui::FontId::monospace(11.0))
                    .desired_width((inner_w - 30.0).max(80.0))
                    .background_color(FIELD_BG);
                if ui.add(edit).has_focus() {
                    focused = Some(aid);
                }
                let text = state.decision_answer_text.trim();
                let can_stage = !text.is_empty();
                let btn = ui.add_enabled(
                    can_stage,
                    egui::Button::new(
                        egui::RichText::new("Stage answer")
                            .font(egui::FontId::monospace(11.0))
                            .color(if can_stage { AMBER } else { MUTED }),
                    )
                    .fill(if can_stage { AMBER_BG } else { NOTICE_BG })
                    .stroke(egui::Stroke::new(
                        1.0,
                        if can_stage { AMBER } else { BORDER },
                    )),
                );
                if can_stage && btn.clicked() {
                    let opt = state.decision_option.trim();
                    // Verbatim form: options strictly before `--`, raw operator text after `--`.
                    let verb = if opt.is_empty() {
                        format!("wall.decision.answer {} -- {}", dec.id, text)
                    } else {
                        format!(
                            "wall.decision.answer {} --option {} -- {}",
                            dec.id,
                            quote_verb_arg(opt),
                            text
                        )
                    };
                    let cli_preview = if opt.is_empty() {
                        format!("agent decide answer -- {} {}", dec.id, quote_verb_arg(text))
                    } else {
                        format!(
                            "agent decide answer --option={} -- {} {}",
                            opt,
                            dec.id,
                            quote_verb_arg(text)
                        )
                    };
                    state.pending_confirm = Some(PendingConfirm {
                        tab: FleetTab::Decisions,
                        item_key: ConfirmItemKey::Decision(dec.id.clone()),
                        title: format!("Stage answer for {}", clean_single_line(&dec.id, 48)),
                        body: format!(
                            "{DECIDE_ANSWER_PERSON_NOTE}\n\n{}",
                            clean_text(&cli_preview)
                        ),
                        yes_label: "Stage in terminal".to_string(),
                        verb,
                        danger: false,
                        expires_at_ms: None,
                    });
                }
            }
        });
    focused
}

fn show_sessions_tab(
    ui: &mut egui::Ui,
    state: &mut FleetPanelState,
    input: &FleetPanelInput<'_>,
    inner_w: f32,
    avail_h: f32,
    out: &mut Vec<String>,
) {
    if !input.data.is_tab_loaded(FleetTab::Sessions) && input.data.sessions.is_empty() {
        ui.label(
            egui::RichText::new("Loading sessions…")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return;
    }
    state.ensure_sessions_cache(input);
    let total = state.cache.sessions.len();
    if total == 0 {
        ui.label(
            egui::RichText::new("No matching sessions.")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return;
    }

    let footer_h = if input.data.sessions_omitted > 0 {
        22.0
    } else {
        0.0
    };
    let list_h = (avail_h - footer_h).max(60.0);
    let row_w = (inner_w - 10.0).max(100.0);
    let mut new_confirm: Option<PendingConfirm> = None;

    ui.scope(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(0.0, 4.0);
        egui::ScrollArea::vertical()
            .id_salt("wall_fleet_sessions_list")
            .max_height(list_h)
            .auto_shrink([false, false])
            .show_rows(ui, LIST_ROW_H, total, |ui, range| {
                for pos in range {
                let idx = state.cache.sessions[pos];
                let s = &input.data.sessions[idx];
                let key = s.key();
                ui.push_id(("session_row", s.host.as_str(), s.session_id.as_str()), |ui| {
                    let (row_rect, _) = ui.allocate_exact_size(
                        egui::vec2(row_w, LIST_ROW_H),
                        egui::Sense::hover(),
                    );
                    if !ui.is_rect_visible(row_rect) {
                        return;
                    }
                    ui.painter().rect(
                        row_rect,
                        egui::CornerRadius::same(4),
                        NOTICE_BG,
                        egui::Stroke::new(1.0, HEAD_BORDER),
                        egui::StrokeKind::Inside,
                    );
                    let content = row_rect.shrink2(egui::vec2(6.0, 3.0));
                    let mut child = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(content)
                            .layout(egui::Layout::left_to_right(egui::Align::Center)),
                    );
                    child.set_clip_rect(content);
                    child.spacing_mut().item_spacing = egui::vec2(5.0, 0.0);

                    draw_pill(&mut child, &s.harness, BLUE_ACCENT, FIELD_BG);
                    let state_col = if matches!(s.state.as_str(), "running" | "live") {
                        OK_GREEN
                    } else {
                        MUTED
                    };
                    draw_pill(
                        &mut child,
                        if s.state.is_empty() { "—" } else { &s.state },
                        state_col,
                        FIELD_BG,
                    );
                    if !s.host.is_empty() {
                        draw_pill(&mut child, &s.host, DESC_TEXT, FIELD_BG);
                    }
                    if s.local && !s.session_id.is_empty() {
                        if s.untracked {
                            if small_button(&mut child, "Track", OK_GREEN, GREEN_BG) {
                                out.push(format!("wall.fleet.track {}", quote_verb_arg(&key)));
                            }
                        } else if small_button(&mut child, "Untrack", AMBER, AMBER_BG) {
                            let running = s.state == "running";
                            let verb = if running {
                                format!("wall.fleet.untrack --force {}", quote_verb_arg(&key))
                            } else {
                                format!("wall.fleet.untrack {}", quote_verb_arg(&key))
                            };
                            let body = if running {
                                "This session is RUNNING now; untracking requires --force. Transcript files on disk are kept."
                                    .to_string()
                            } else {
                                "Remove this session from tracked agent records (the transcript file on disk is kept)."
                                    .to_string()
                            };
                            new_confirm = Some(PendingConfirm {
                                tab: FleetTab::Sessions,
                                item_key: ConfirmItemKey::Session(key.clone()),
                                title: format!("Untrack session {}", clean_single_line(&key, 48)),
                                body,
                                yes_label: "Untrack".to_string(),
                                verb,
                                danger: running,
                                expires_at_ms: None,
                            });
                        }
                    }
                    if !s.agent.is_empty() {
                        child.label(
                            egui::RichText::new(clean_single_line(&s.agent, 28))
                                .font(egui::FontId::monospace(11.0))
                                .strong()
                                .color(BRIGHT),
                        );
                    }
                    if !s.tokens_display.is_empty() {
                        draw_pill(&mut child, &s.tokens_display, MUTED, FIELD_BG);
                    }
                    if !s.age.is_empty() {
                        draw_pill(&mut child, &s.age, MUTED, FIELD_BG);
                    }
                    if s.stale {
                        draw_pill(&mut child, "stale", AMBER, AMBER_BG);
                    }
                    if s.untracked {
                        draw_pill(&mut child, "untracked", AMBER, AMBER_BG);
                    }
                    let summary = if !s.title.is_empty() {
                        &s.title
                    } else if !s.project.is_empty() {
                        &s.project
                    } else {
                        &s.session_id
                    };
                    let budget = mono_char_budget(child.available_width(), 11.0);
                    child.label(
                        egui::RichText::new(clean_single_line(summary, budget))
                            .font(egui::FontId::monospace(11.0))
                            .color(TEXT),
                    );
                });
            }
        });
    });
    if let Some(c) = new_confirm {
        state.pending_confirm = Some(c);
    }
    if input.data.sessions_omitted > 0 {
        ui.label(
            egui::RichText::new(format!(
                "… {} more sessions omitted",
                input.data.sessions_omitted
            ))
            .font(egui::FontId::monospace(10.5))
            .color(MUTED),
        );
    }
}

fn show_friction_tab(
    ui: &mut egui::Ui,
    state: &mut FleetPanelState,
    input: &FleetPanelInput<'_>,
    inner_w: f32,
    avail_h: f32,
    rendered_input_ids: &mut Vec<egui::Id>,
    out: &mut Vec<String>,
) -> Option<egui::Id> {
    let mut focused = None;
    let start_y = ui.cursor().top();
    if !input.data.is_tab_loaded(FleetTab::Friction) && input.data.friction.is_empty() {
        ui.label(
            egui::RichText::new("Loading friction…")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return None;
    }

    // Inline resolve note box for local open friction rows.
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("resolve note:")
                .font(egui::FontId::monospace(10.5))
                .color(DESC_TEXT),
        );
        let fid = friction_note_input_id();
        rendered_input_ids.push(fid);
        let edit = egui::TextEdit::singleline(&mut state.friction_note)
            .id(fid)
            .hint_text("how it was fixed…")
            .font(egui::FontId::monospace(11.0))
            .desired_width((inner_w - 110.0).max(80.0))
            .background_color(FIELD_BG);
        if ui.add(edit).has_focus() {
            focused = Some(fid);
        }
    });

    if input.data.friction.is_empty() {
        ui.label(
            egui::RichText::new("No friction records.")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return focused;
    }

    state.ensure_friction_cache(input);
    let total = state.cache.friction.len();
    let used_h = (ui.cursor().top() - start_y).max(0.0);
    let list_h = (avail_h - used_h - 4.0).max(60.0);
    let row_w = (inner_w - 10.0).max(100.0);
    let mut new_confirm: Option<PendingConfirm> = None;
    let mut clear_note = false;
    let note_trimmed = state.friction_note.trim().to_string();

    ui.scope(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(0.0, 4.0);
        egui::ScrollArea::vertical()
            .id_salt("wall_fleet_friction_list")
            .max_height(list_h)
            .auto_shrink([false, false])
            .show_rows(ui, LIST_ROW_H, total, |ui, range| {
                for pos in range {
                match state.cache.friction[pos] {
                    FrictionDisplayItem::HostHeader(hi) => {
                        let host = &input.data.friction[hi];
                        ui.push_id(("friction_host", host.host.as_str()), |ui| {
                            let (rect, _) = ui.allocate_exact_size(
                                egui::vec2(row_w, LIST_ROW_H),
                                egui::Sense::hover(),
                            );
                            if !ui.is_rect_visible(rect) {
                                return;
                            }
                            let label = if host.local {
                                format!("{} (local)", clean_single_line(&host.host, 40))
                            } else {
                                clean_single_line(&host.host, 40)
                            };
                            let mut child = ui.new_child(
                                egui::UiBuilder::new()
                                    .max_rect(rect)
                                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
                            );
                            child.label(
                                egui::RichText::new(label)
                                    .font(egui::FontId::monospace(11.5))
                                    .strong()
                                    .color(BRIGHT),
                            );
                        });
                    }
                    FrictionDisplayItem::HostError(hi) => {
                        let host = &input.data.friction[hi];
                        ui.push_id(("friction_err", host.host.as_str()), |ui| {
                            let (rect, _) = ui.allocate_exact_size(
                                egui::vec2(row_w, LIST_ROW_H),
                                egui::Sense::hover(),
                            );
                            if !ui.is_rect_visible(rect) {
                                return;
                            }
                            ui.painter().rect_filled(rect, egui::CornerRadius::same(3), RED_BG);
                            let content = rect.shrink2(egui::vec2(6.0, 3.0));
                            let mut child = ui.new_child(
                                egui::UiBuilder::new()
                                    .max_rect(content)
                                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
                            );
                            let budget = mono_char_budget(content.width(), 10.5);
                            child.label(
                                egui::RichText::new(clean_single_line(&host.error, budget))
                                    .font(egui::FontId::monospace(10.5))
                                    .color(ERR_RED),
                            );
                        });
                    }
                    FrictionDisplayItem::Entry(hi, ei) => {
                        let host = &input.data.friction[hi];
                        let r = &host.entries[ei];
                        let is_local = host.local;
                        ui.push_id(("friction_row", host.host.as_str(), r.id), |ui| {
                            let (row_rect, _) = ui.allocate_exact_size(
                                egui::vec2(row_w, LIST_ROW_H),
                                egui::Sense::hover(),
                            );
                            if !ui.is_rect_visible(row_rect) {
                                return;
                            }
                            ui.painter().rect(
                                row_rect,
                                egui::CornerRadius::same(4),
                                NOTICE_BG,
                                egui::Stroke::new(1.0, HEAD_BORDER),
                                egui::StrokeKind::Inside,
                            );
                            let content = row_rect.shrink2(egui::vec2(6.0, 3.0));
                            let mut child = ui.new_child(
                                egui::UiBuilder::new()
                                    .max_rect(content)
                                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
                            );
                            child.set_clip_rect(content);
                            child.spacing_mut().item_spacing = egui::vec2(5.0, 0.0);

                            draw_pill(
                                &mut child,
                                &format!("#{}", r.id),
                                if r.is_open() { AMBER } else { MUTED },
                                FIELD_BG,
                            );
                            draw_pill(&mut child, &r.kind, DESC_TEXT, FIELD_BG);
                            draw_pill(&mut child, &format!("+{}", r.votes), BLUE_ACCENT, FIELD_BG);
                            if is_local && r.is_open() {
                                let can_resolve = !note_trimmed.is_empty();
                                let resp = child.add_enabled(
                                    can_resolve,
                                    egui::Button::new(
                                        egui::RichText::new("Resolve")
                                            .font(egui::FontId::monospace(10.5))
                                            .color(if can_resolve { OK_GREEN } else { MUTED }),
                                    )
                                    .fill(if can_resolve { GREEN_BG } else { FIELD_BG })
                                    .stroke(egui::Stroke::new(1.0, BORDER)),
                                );
                                if can_resolve && resp.clicked() {
                                    // Preserve the note verbatim after `--` (matching decision answers).
                                    let verb = format!(
                                        "wall.friction.resolve {} -- {}",
                                        r.id, note_trimmed
                                    );
                                    if !r.links.is_empty() {
                                        new_confirm = Some(PendingConfirm {
                                            tab: FleetTab::Friction,
                                            item_key: ConfirmItemKey::Friction {
                                                host: host.host.clone(),
                                                id: r.id,
                                            },
                                            title: format!(
                                                "Resolve #{} (linked across hosts)",
                                                r.id
                                            ),
                                            body: format!(
                                                "Linked records: {}. Resolving locally with note: {}",
                                                clean_text(&r.links.join(", ")),
                                                clean_text(&note_trimmed)
                                            ),
                                            yes_label: "Resolve".to_string(),
                                            verb,
                                            danger: false,
                                            expires_at_ms: None,
                                        });
                                    } else {
                                        out.push(verb);
                                        clear_note = true;
                                    }
                                }
                            }
                            if !r.links.is_empty() {
                                draw_pill(
                                    &mut child,
                                    &format!("links:{}", r.links.len()),
                                    MUTED,
                                    FIELD_BG,
                                );
                            }
                            if !r.resolution.is_empty() {
                                draw_pill(&mut child, &r.resolution, OK_GREEN, GREEN_BG);
                            }
                            let budget = mono_char_budget(child.available_width(), 11.0);
                            child.label(
                                egui::RichText::new(clean_single_line(&r.summary, budget))
                                    .font(egui::FontId::monospace(11.0))
                                    .color(if r.is_open() { TEXT } else { MUTED }),
                            );
                        });
                    }
                }
            }
        });
    });
    if clear_note {
        state.friction_note.clear();
    }
    if let Some(c) = new_confirm {
        state.pending_confirm = Some(c);
    }
    focused
}

fn show_history_tab(
    ui: &mut egui::Ui,
    state: &mut FleetPanelState,
    input: &FleetPanelInput<'_>,
    inner_w: f32,
    avail_h: f32,
) {
    if !input.data.is_tab_loaded(FleetTab::History) && input.data.history.is_empty() {
        ui.label(
            egui::RichText::new("Loading command history…")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return;
    }
    state.ensure_history_cache(input);
    let total = state.cache.history.len();
    if total == 0 {
        ui.label(
            egui::RichText::new("No command history.")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return;
    }

    let row_w = (inner_w - 10.0).max(100.0);
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(0.0, 4.0);
        egui::ScrollArea::vertical()
            .id_salt("wall_fleet_history_list")
            .max_height(avail_h.max(60.0))
            .auto_shrink([false, false])
            .show_rows(ui, LIST_ROW_H, total, |ui, range| {
                for pos in range {
                    let idx = state.cache.history[pos];
                    let h = &input.data.history[idx];
                    let code_col = if h.exit_code == 0 { OK_GREEN } else { ERR_RED };
                    ui.push_id(("history_row", idx, h.at.as_str()), |ui| {
                        let (row_rect, _) = ui.allocate_exact_size(
                            egui::vec2(row_w, LIST_ROW_H),
                            egui::Sense::hover(),
                        );
                        if !ui.is_rect_visible(row_rect) {
                            return;
                        }
                        ui.painter().rect(
                            row_rect,
                            egui::CornerRadius::same(4),
                            NOTICE_BG,
                            egui::Stroke::new(1.0, HEAD_BORDER),
                            egui::StrokeKind::Inside,
                        );
                        let content = row_rect.shrink2(egui::vec2(6.0, 3.0));
                        let mut child = ui.new_child(
                            egui::UiBuilder::new()
                                .max_rect(content)
                                .layout(egui::Layout::left_to_right(egui::Align::Center)),
                        );
                        child.set_clip_rect(content);
                        child.spacing_mut().item_spacing = egui::vec2(5.0, 0.0);

                        if !h.age.is_empty() {
                            draw_pill(&mut child, &h.age, MUTED, FIELD_BG);
                        }
                        if !h.host.is_empty() {
                            draw_pill(&mut child, &h.host, DESC_TEXT, FIELD_BG);
                        }
                        if !h.agent.is_empty() {
                            draw_pill(&mut child, &h.agent, BLUE_ACCENT, FIELD_BG);
                        }
                        draw_pill(
                            &mut child,
                            &format!("exit {}", h.exit_code),
                            code_col,
                            FIELD_BG,
                        );
                        if !h.duration.is_empty() {
                            draw_pill(&mut child, &h.duration, MUTED, FIELD_BG);
                        }
                        let text = if h.error.is_empty() {
                            h.command_line.as_str()
                        } else {
                            h.error.as_str()
                        };
                        let budget = mono_char_budget(child.available_width(), 11.0);
                        child.label(
                            egui::RichText::new(clean_single_line(text, budget))
                                .font(egui::FontId::monospace(11.0))
                                .color(if h.error.is_empty() { TEXT } else { ERR_RED }),
                        );
                    });
                }
            });
    });
}

fn show_data_tab(
    ui: &mut egui::Ui,
    state: &mut FleetPanelState,
    input: &FleetPanelInput<'_>,
    inner_w: f32,
    rendered_input_ids: &mut Vec<egui::Id>,
    out: &mut Vec<String>,
) -> Option<egui::Id> {
    let mut focused = None;
    // Local maintenance actions bar
    ui.horizontal_wrapped(|ui| {
        if small_button(ui, "Back up", OK_GREEN, GREEN_BG) {
            out.push("wall.fleet.backup".to_string());
        }
        ui.label(
            egui::RichText::new("prune days:")
                .font(egui::FontId::monospace(10.5))
                .color(DESC_TEXT),
        );
        let pid = prune_days_input_id();
        rendered_input_ids.push(pid);
        let edit = egui::TextEdit::singleline(&mut state.prune_days)
            .id(pid)
            .font(egui::FontId::monospace(11.0))
            .desired_width(44.0)
            .background_color(FIELD_BG);
        if ui.add(edit).has_focus() {
            focused = Some(pid);
        }
        let days = state
            .prune_days
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|&d| d > 0);
        let resp = ui.add_enabled(
            days.is_some(),
            egui::Button::new(
                egui::RichText::new("Prune")
                    .font(egui::FontId::monospace(11.0))
                    .color(if days.is_some() { ERR_RED } else { MUTED }),
            )
            .fill(if days.is_some() { RED_BG } else { FIELD_BG })
            .stroke(egui::Stroke::new(1.0, BORDER)),
        );
        if let Some(d) = days {
            if resp.clicked() {
                // Run a UI-preview dry-run first so confirmation quotes what will be deleted.
                state.waiting_prune_dry_run = Some(d);
                state.prune_preview_expired = false;
                state.pending_confirm = None;
                out.push(format!("wall.fleet.prune {d} --dry-run --preview"));
            }
        }
        if let Some(d) = state.waiting_prune_dry_run {
            ui.label(
                egui::RichText::new(format!("running prune >{d}d dry-run…"))
                    .font(egui::FontId::monospace(10.5))
                    .color(AMBER),
            );
        } else if state.prune_preview_expired {
            ui.label(
                egui::RichText::new("preview expired, run again")
                    .font(egui::FontId::monospace(10.5))
                    .color(AMBER),
            );
        }
    });

    if !input.data.is_tab_loaded(FleetTab::Data) && input.data.data.is_empty() {
        ui.label(
            egui::RichText::new("Loading storage data…")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return focused;
    }
    if input.data.data.is_empty() {
        ui.label(
            egui::RichText::new("No storage data reported.")
                .font(egui::FontId::monospace(11.5))
                .color(MUTED),
        );
        return focused;
    }

    let needle = state.filter.trim().to_ascii_lowercase();
    let mut current_collapsed = false;
    for (idx, line) in input.data.data.iter().enumerate() {
        match line {
            FleetDataLine::Host {
                name,
                note,
                reachable,
                local,
            } => {
                let key = format!("data:{name}");
                let collapsed = state.collapsed_hosts.contains(&key);
                current_collapsed = collapsed;
                let arrow = if collapsed { "▸" } else { "▾" };
                let suffix = if *local { " (local)" } else { "" };
                let fg = if *reachable { BRIGHT } else { ERR_RED };
                ui.push_id(("data_host", name.as_str(), idx), |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if small_button(
                            ui,
                            &format!("{arrow} {}{suffix}", clean_single_line(name, 40)),
                            fg,
                            BTN_ON_BG,
                        ) {
                            if collapsed {
                                state.collapsed_hosts.remove(&key);
                            } else {
                                state.collapsed_hosts.insert(key);
                            }
                        }
                        if !note.is_empty() {
                            ui.label(
                                egui::RichText::new(clean_single_line(note, 80))
                                    .font(egui::FontId::monospace(10.5))
                                    .color(DESC_TEXT),
                            );
                        }
                    });
                });
            }
            FleetDataLine::Heading { title, summary } => {
                if current_collapsed {
                    continue;
                }
                ui.horizontal_wrapped(|ui| {
                    ui.add_space(10.0);
                    ui.label(
                        egui::RichText::new(clean_single_line(title, 64))
                            .font(egui::FontId::monospace(11.0))
                            .strong()
                            .color(LABEL),
                    );
                    if !summary.is_empty() {
                        draw_pill(ui, summary, MUTED, FIELD_BG);
                    }
                });
            }
            FleetDataLine::Item {
                name,
                value,
                detail,
                share,
                top,
            } => {
                if current_collapsed {
                    continue;
                }
                if !needle.is_empty()
                    && !name.to_ascii_lowercase().contains(&needle)
                    && !detail.to_ascii_lowercase().contains(&needle)
                {
                    continue;
                }
                ui.horizontal(|ui| {
                    ui.add_space(14.0);
                    ui.vertical(|ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                egui::RichText::new(clean_single_line(name, 64))
                                    .font(egui::FontId::monospace(11.0))
                                    .color(if *top { BRIGHT } else { TEXT }),
                            );
                            if !value.is_empty() {
                                draw_pill(ui, value, BLUE_ACCENT, FIELD_BG);
                            }
                            if !detail.is_empty() {
                                ui.label(
                                    egui::RichText::new(clean_single_line(detail, 96))
                                        .font(egui::FontId::monospace(10.0))
                                        .color(DESC_TEXT),
                                );
                            }
                        });
                        if let Some(frac) = share {
                            draw_progress_bar(ui, (inner_w - 36.0).max(60.0), *frac, BLUE_ACCENT);
                        }
                    });
                });
            }
            FleetDataLine::Note { text } => {
                if current_collapsed {
                    continue;
                }
                ui.label(
                    egui::RichText::new(format!("  {}", clean_text(text)))
                        .font(egui::FontId::monospace(10.5))
                        .color(AMBER),
                );
            }
        }
    }
    focused
}

/// One host's section of the Usage tab: its header line, the lines before its
/// first heading, and one source per heading.
#[derive(Debug, PartialEq)]
struct UsageHost<'a> {
    /// The header line's index in the tab's lines (its widget id).
    idx: usize,
    name: &'a str,
    note: &'a str,
    warn: bool,
    reachable: bool,
    /// Made up for lines before any host header: it has no header row.
    headless: bool,
    loose: Vec<&'a FleetUsageLine>,
    sources: Vec<UsageSource<'a>>,
}

/// One heading of a host's usage (a provider and plan), and its lines.
#[derive(Debug, PartialEq)]
struct UsageSource<'a> {
    title: &'a str,
    summary: &'a str,
    lines: Vec<&'a FleetUsageLine>,
}

/// The Usage tab's flat lines, grouped into hosts and their sources (a line
/// before any host header goes to a headless host).
fn group_usage(lines: &[FleetUsageLine]) -> Vec<UsageHost<'_>> {
    let mut hosts: Vec<UsageHost<'_>> = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if let FleetUsageLine::Host {
            name,
            note,
            warn,
            reachable,
        } = line
        {
            hosts.push(UsageHost {
                idx,
                name,
                note,
                warn: *warn,
                reachable: *reachable,
                headless: false,
                loose: Vec::new(),
                sources: Vec::new(),
            });
            continue;
        }
        if hosts.is_empty() {
            hosts.push(UsageHost {
                idx,
                name: "",
                note: "",
                warn: false,
                reachable: true,
                headless: true,
                loose: Vec::new(),
                sources: Vec::new(),
            });
        }
        let host = hosts.last_mut().expect("a host was pushed above");
        match line {
            FleetUsageLine::Heading { title, summary } => host.sources.push(UsageSource {
                title,
                summary,
                lines: Vec::new(),
            }),
            _ => match host.sources.last_mut() {
                Some(source) => source.lines.push(line),
                None => host.loose.push(line),
            },
        }
    }
    hosts
}

fn usage_level_color(level: FleetUsageLevel) -> egui::Color32 {
    match level {
        FleetUsageLevel::Ok => OK_GREEN,
        FleetUsageLevel::Warn => AMBER,
        FleetUsageLevel::Over => ERR_RED,
    }
}

/// The key a host's fold is kept under in `collapsed_hosts`: the made-up
/// headless host and a real host named "" fold apart.
fn usage_fold_key(host: &UsageHost<'_>) -> String {
    if host.headless {
        "usage-headless".to_string()
    } else {
        format!("usage:{}", host.name)
    }
}

/// The narrowest a Usage card gets before the grid drops a column.
const USAGE_CARD_MIN_W: f32 = 240.0;

/// The title of the card for a host's lines before its first heading: "notes"
/// when that is all they are, else "general".
fn loose_card_title(lines: &[&FleetUsageLine]) -> &'static str {
    if lines
        .iter()
        .all(|l| matches!(l, FleetUsageLine::Note { .. }))
    {
        "notes"
    } else {
        "general"
    }
}

/// A card of usage lines: limits as rows with bars, items as rows, notes as
/// prose. Lines the filter `needle` rejects are left out; `None` when the
/// filter left nothing and the title does not match it either (a made-up
/// title, `title_is_data` false, never matches). The status stripe is the
/// worst of all its limits, filtered out or not.
fn usage_card(
    title: &str,
    title_is_data: bool,
    summary: &str,
    lines: &[&FleetUsageLine],
    needle: &str,
) -> Option<Card> {
    let mut card = Card::new(clean_single_line(title, 96));
    if !summary.is_empty() {
        card = card.subtitle(clean_single_line(summary, 96));
    }
    let worst = lines
        .iter()
        .filter_map(|l| match l {
            FleetUsageLine::Limit { level, .. } => Some(*level),
            _ => None,
        })
        .max_by_key(|level| match level {
            FleetUsageLevel::Ok => 0,
            FleetUsageLevel::Warn => 1,
            FleetUsageLevel::Over => 2,
        });
    let mut matched =
        needle.is_empty() || (title_is_data && title.to_ascii_lowercase().contains(needle));
    for line in lines {
        match line {
            FleetUsageLine::Limit {
                label,
                value,
                share,
                level,
                resets,
                resets_in,
            } => {
                if !needle.is_empty() && !label.to_ascii_lowercase().contains(needle) {
                    continue;
                }
                matched = true;
                let color = usage_level_color(*level);
                let when = [resets.as_str(), resets_in.as_str()]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .map(|s| clean_single_line(s, 40))
                    .collect::<Vec<_>>()
                    .join(" · ");
                let mut row = CardRow::new(clean_single_line(label, 64))
                    .value(clean_single_line(value, 96))
                    .value_color(color)
                    .bar(*share, color);
                if !when.is_empty() {
                    row = row.detail(format!("resets {when}"));
                }
                card = card.row(row);
            }
            FleetUsageLine::Item {
                name,
                value,
                detail,
            } => {
                if !needle.is_empty()
                    && !name.to_ascii_lowercase().contains(needle)
                    && !detail.to_ascii_lowercase().contains(needle)
                {
                    continue;
                }
                matched = true;
                card = card.row(
                    CardRow::new(clean_single_line(name, 64))
                        .value(clean_single_line(value, 96))
                        .value_color(BLUE_ACCENT)
                        .detail(clean_single_line(detail, 96)),
                );
            }
            FleetUsageLine::Note { text, bad } => {
                // Notes show under any filter, as the tab's lines did.
                matched = true;
                card = card.note(clean_text(text), if *bad { ERR_RED } else { AMBER });
            }
            FleetUsageLine::Host { .. } | FleetUsageLine::Heading { .. } => {}
        }
    }
    if !matched {
        return None;
    }
    Some(match worst {
        Some(level) => card.status(usage_level_color(level)),
        None => card.status(MUTED),
    })
}

fn show_usage_tab(
    ui: &mut egui::Ui,
    state: &mut FleetPanelState,
    input: &FleetPanelInput<'_>,
    inner_w: f32,
) {
    if !input.data.is_tab_loaded(FleetTab::Usage) && input.data.usage.is_empty() {
        ui.label(
            egui::RichText::new("Loading usage…")
                .font(egui::FontId::proportional(12.0))
                .color(MUTED),
        );
        return;
    }
    if input.data.usage.is_empty() {
        ui.label(
            egui::RichText::new("No usage data reported.")
                .font(egui::FontId::proportional(12.0))
                .color(MUTED),
        );
        return;
    }

    let needle = state.filter.trim().to_ascii_lowercase();
    for host in group_usage(&input.data.usage) {
        let key = usage_fold_key(&host);
        let collapsed = state.collapsed_hosts.contains(&key);
        if !host.headless {
            let arrow = if collapsed { "▸" } else { "▾" };
            let fg = if !host.reachable {
                ERR_RED
            } else if host.warn {
                AMBER
            } else {
                BRIGHT
            };
            ui.push_id(("usage_host", host.name, host.idx), |ui| {
                ui.horizontal_wrapped(|ui| {
                    if small_button(
                        ui,
                        &format!("{arrow} {}", clean_single_line(host.name, 40)),
                        fg,
                        BTN_ON_BG,
                    ) {
                        if collapsed {
                            state.collapsed_hosts.remove(&key);
                        } else {
                            state.collapsed_hosts.insert(key.clone());
                        }
                    }
                    if !host.note.is_empty() {
                        ui.label(
                            egui::RichText::new(clean_single_line(host.note, 80))
                                .font(egui::FontId::proportional(11.5))
                                .color(if host.warn { AMBER } else { DESC_TEXT }),
                        );
                    }
                });
            });
        }
        if collapsed {
            continue;
        }
        let mut cards = Vec::new();
        if !host.loose.is_empty() {
            let title = loose_card_title(&host.loose);
            if let Some(c) = usage_card(title, false, "", &host.loose, &needle) {
                cards.push(c);
            }
        }
        for source in &host.sources {
            if let Some(c) = usage_card(source.title, true, source.summary, &source.lines, &needle)
            {
                cards.push(c);
            }
        }
        if cards.is_empty() {
            continue;
        }
        ui.add_space(4.0);
        ui.push_id(("usage_cards", host.name, host.idx), |ui| {
            card::grid(ui, inner_w, USAGE_CARD_MIN_W, cards);
        });
        ui.add_space(6.0);
    }
}

fn draw_progress_bar(ui: &mut egui::Ui, width: f32, fraction: f32, color: egui::Color32) {
    let clamped = fraction.clamp(0.0, 1.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 5.0), egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.rect_filled(rect, egui::CornerRadius::same(2), BAR_TRACK_BG);
        if clamped > 0.0 {
            let fill = egui::Rect::from_min_size(
                rect.min,
                egui::vec2((rect.width() * clamped).max(2.0), rect.height()),
            );
            p.rect_filled(fill, egui::CornerRadius::same(2), color);
        }
    }
}

#[cfg(test)]
pub(crate) mod test_fixtures {
    use wall_core::fleet::{
        FleetDataLine, FleetDecision, FleetDecisionDetail, FleetDecisionNote, FleetDecisionOption,
        FleetFrictionHost, FleetFrictionRow, FleetHistoryRow, FleetPanelData, FleetSessionRow,
        FleetTask, FleetTaskArtifact, FleetTaskDetail, FleetTaskNote, FleetTaskRef,
        FleetUsageLevel, FleetUsageLine, FleetWork, OfferState, TaskOffers,
    };

    use super::ALL_TABS;

    pub(crate) fn sample_work_and_data() -> (FleetWork, FleetPanelData) {
        let work = FleetWork {
            tasks_host: "monolith1".to_string(),
            tasks: vec![
                FleetTask {
                    id: "monolith1-t8".to_string(),
                    title: "Docked Fleet panel".to_string(),
                    state: "in_progress".to_string(),
                    priority: 1,
                    owner: "wall-ui-agy@IL-Air-M2".to_string(),
                    source: "glyph3d-rs".to_string(),
                    blocked_reason: String::new(),
                    blocked_by_decision: false,
                    updated_at: "2026-12-05T09:00:00Z".to_string(),
                },
                FleetTask {
                    id: "monolith1-t31".to_string(),
                    title: "Shared fleet base".to_string(),
                    state: "done".to_string(),
                    priority: 2,
                    owner: "wall-ui-agy@IL-Air-M2".to_string(),
                    source: "glyph3d-rs".to_string(),
                    blocked_reason: String::new(),
                    blocked_by_decision: false,
                    updated_at: "2026-12-05T08:00:00Z".to_string(),
                },
            ],
            decisions: vec![
                FleetDecision {
                    id: "monolith1-d17".to_string(),
                    item_id: "monolith1-t8".to_string(),
                    kind: "design".to_string(),
                    blocking: true,
                    question: "Topbar badge stale rule?".to_string(),
                    status: "open".to_string(),
                },
                FleetDecision {
                    id: "monolith1-d10".to_string(),
                    item_id: "monolith1-t31".to_string(),
                    kind: "architecture".to_string(),
                    blocking: false,
                    question: "Relay provenance rule?".to_string(),
                    status: "answered".to_string(),
                },
            ],
            known: true,
            stale: false,
        };

        let mut data = FleetPanelData {
            loaded_tabs: ALL_TABS.to_vec(),
            data_local_host: "IL-Air-M2".to_string(),
            ..FleetPanelData::default()
        };
        data.task_details.insert(
            "monolith1-t8".to_string(),
            FleetTaskDetail {
                body: "Build the docked Fleet panel with 7 tabs.".to_string(),
                refs: vec![FleetTaskRef {
                    source: "glyph3d-rs".to_string(),
                    line: "wall-agy-fleet-panel".to_string(),
                    revision: "abc1234".to_string(),
                    subject: "Fleet panel".to_string(),
                    verified_on: "IL-Air-M2".to_string(),
                    published: false,
                    is_head: true,
                }],
                deps: vec!["monolith1-t31".to_string()],
                notes: vec![FleetTaskNote {
                    kind: "note".to_string(),
                    author: "m2-lead".to_string(),
                    body: "looks good".to_string(),
                    created_at: "09:01".to_string(),
                }],
                artifacts: vec![FleetTaskArtifact {
                    id: 1,
                    kind: "png".to_string(),
                    host: "IL-Air-M2".to_string(),
                    ref_value: "target/glyph-scratch/wall-fleet-panel-proof.png".to_string(),
                    cleaned_at: String::new(),
                }],
                offers: TaskOffers {
                    claim: OfferState::off("already owned"),
                    release: OfferState::ready(),
                    unblock: OfferState::off("not blocked"),
                    to_review: OfferState::ready(),
                    done: OfferState::ready(),
                    cancel: OfferState::ready(),
                    cancel_confirm: "Cancel monolith1-t8 permanently?".to_string(),
                },
                ..FleetTaskDetail::default()
            },
        );
        data.decision_details.insert(
            "monolith1-d17".to_string(),
            FleetDecisionDetail {
                needs: "person".to_string(),
                proof_kind: "cli_unverified_person".to_string(),
                answer_kind: "verbatim".to_string(),
                recommendation: "A".to_string(),
                options: vec![
                    FleetDecisionOption {
                        key: "A".to_string(),
                        label: "Last known count, dimmed when stale".to_string(),
                        detail: String::new(),
                    },
                    FleetDecisionOption {
                        key: "B".to_string(),
                        label: "Hide when stale".to_string(),
                        detail: String::new(),
                    },
                ],
                notes: vec![FleetDecisionNote {
                    author: "m2-lead".to_string(),
                    host: "IL-Air-M2".to_string(),
                    body: "waiting on Ivan".to_string(),
                    created_at: "08:40".to_string(),
                }],
                ..FleetDecisionDetail::default()
            },
        );
        data.decision_details.insert(
            "monolith1-d10".to_string(),
            FleetDecisionDetail {
                needs: "person".to_string(),
                proof_kind: "relayed".to_string(),
                answer_kind: "verbatim".to_string(),
                answer_verbatim: "Always show provenance".to_string(),
                chosen_option: "A".to_string(),
                answered_by: "ivan".to_string(),
                answered_host: "monolith1".to_string(),
                answered_at: "2026-12-04T20:00:00Z".to_string(),
                relayed_from_host: "monolith1".to_string(),
                relayed_msg_ref: "msg-42".to_string(),
                relayed_msg_at: "2026-12-04T19:59:00Z".to_string(),
                recorded_after_fact: true,
                ..FleetDecisionDetail::default()
            },
        );
        data.sessions.push(FleetSessionRow {
            host: "IL-Air-M2".to_string(),
            local: true,
            session_id: "sess-1".to_string(),
            harness: "agy".to_string(),
            state: "running".to_string(),
            agent: "wall-ui-agy".to_string(),
            project: "glyph3d-rs".to_string(),
            title: "Fleet panel".to_string(),
            tokens_display: "42k".to_string(),
            size_display: "1.2 MB".to_string(),
            age: "3m".to_string(),
            ..FleetSessionRow::default()
        });
        data.friction.push(FleetFrictionHost {
            host: "IL-Air-M2".to_string(),
            local: true,
            reachable: true,
            error: String::new(),
            entries: vec![FleetFrictionRow {
                id: 14,
                kind: "bug".to_string(),
                status: "open".to_string(),
                summary: "Reap finished reads race".to_string(),
                votes: 3,
                links: vec!["14@monolith1".to_string()],
                ..FleetFrictionRow::default()
            }],
        });
        data.history.push(FleetHistoryRow {
            host: "IL-Air-M2".to_string(),
            at: "2026-12-05T09:00:00Z".to_string(),
            age: "1m".to_string(),
            agent: "wall-ui-agy".to_string(),
            command_line: "agent task update monolith1-t31 --state review".to_string(),
            exit_code: 0,
            duration: "48ms".to_string(),
            error: String::new(),
        });
        data.data = vec![
            FleetDataLine::Host {
                name: "IL-Air-M2".to_string(),
                note: "148 MB".to_string(),
                reachable: true,
                local: true,
            },
            FleetDataLine::Heading {
                title: "sessions".to_string(),
                summary: "12 files".to_string(),
            },
            FleetDataLine::Item {
                name: "agy".to_string(),
                value: "148 MB".to_string(),
                detail: "~/.gemini/antigravity-cli".to_string(),
                share: Some(0.62),
                top: true,
            },
        ];
        data.usage = vec![
            FleetUsageLine::Host {
                name: "IL-Air-M2".to_string(),
                note: "fresh".to_string(),
                warn: false,
                reachable: true,
            },
            FleetUsageLine::Limit {
                label: "Claude 5h".to_string(),
                value: "78%".to_string(),
                share: 0.78,
                level: FleetUsageLevel::Warn,
                resets: "11:00".to_string(),
                resets_in: "in 2h".to_string(),
            },
        ];
        (work, data)
    }
}

#[cfg(test)]
mod tests {
    use super::test_fixtures::sample_work_and_data;
    use super::*;

    fn make_ctx() -> egui::Context {
        let ctx = egui::Context::default();
        ctx.set_fonts(egui::FontDefinitions::default());
        ctx
    }

    fn raw_viewport(w: f32, h: f32) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(w, h),
            )),
            ..egui::RawInput::default()
        }
    }

    fn run_headless(
        ctx: &egui::Context,
        raw: egui::RawInput,
        mut f: impl FnMut(&egui::Context),
    ) -> egui::FullOutput {
        let mut out = ctx.run_ui(raw, |ui| f(ui.ctx()));
        out.textures_delta.clear();
        out
    }

    fn click_point(
        ctx: &egui::Context,
        pos: egui::Pos2,
        w: f32,
        h: f32,
        state: &mut FleetPanelState,
        input: &FleetPanelInput<'_>,
        verbs: &mut Vec<String>,
    ) {
        for pressed in [true, false] {
            let mut raw = raw_viewport(w, h);
            raw.events = vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            let _ = run_headless(ctx, raw, |ctx| {
                let _ = show(ctx, state, input, verbs);
            });
        }
    }

    fn usage_lines() -> Vec<FleetUsageLine> {
        let limit = |label: &str, share: f32, level| FleetUsageLine::Limit {
            label: label.to_string(),
            value: format!("{}%", (share * 100.0) as u32),
            share,
            level,
            resets: "2:13pm".to_string(),
            resets_in: "in 2h 13m".to_string(),
        };
        vec![
            FleetUsageLine::Host {
                name: "hub".to_string(),
                note: "llm-exp fetched 11:58am".to_string(),
                warn: false,
                reachable: true,
            },
            FleetUsageLine::Note {
                text: "figures from llm-exp".to_string(),
                bad: false,
            },
            FleetUsageLine::Heading {
                title: "claude · max".to_string(),
                summary: "peak 94%".to_string(),
            },
            limit("session", 0.37, FleetUsageLevel::Ok),
            limit("week · all models", 0.94, FleetUsageLevel::Warn),
            FleetUsageLine::Item {
                name: "extra-usage credits for the shared organisation pool".to_string(),
                value: "$0.00 / $200.00".to_string(),
                detail: "off".to_string(),
            },
            FleetUsageLine::Heading {
                title: "glm · pro".to_string(),
                summary: "peak 103%".to_string(),
            },
            limit("weekly", 1.03, FleetUsageLevel::Over),
            FleetUsageLine::Host {
                name: "far".to_string(),
                note: "unreachable: didn't answer".to_string(),
                warn: false,
                reachable: false,
            },
        ]
    }

    #[test]
    fn usage_lines_group_into_hosts_and_their_sources() {
        let lines = usage_lines();
        let hosts = group_usage(&lines);
        // Each host as "name loose: source=lines, ...".
        let shape: Vec<String> = hosts
            .iter()
            .map(|h| {
                let sources: Vec<String> = h
                    .sources
                    .iter()
                    .map(|s| format!("{}={}", s.title, s.lines.len()))
                    .collect();
                format!("{} {}: {}", h.name, h.loose.len(), sources.join(", "))
            })
            .collect();
        assert_eq!(shape, ["hub 1: claude · max=3, glm · pro=1", "far 0: "]);
        assert_eq!(hosts[1].idx, 8);
        assert!(!hosts[1].reachable);
    }

    #[test]
    fn a_usage_cards_stripe_counts_the_limits_the_filter_hides() {
        let lines = usage_lines();
        let hosts = group_usage(&lines);
        let claude = &hosts[0].sources[0];
        let card = |needle: &str| {
            usage_card(claude.title, true, claude.summary, &claude.lines, needle)
                .expect("a row matches")
        };
        assert_eq!(card("").status_color(), Some(AMBER));
        // Only the Ok "session" row is left, but the hidden week limit is Warn.
        assert_eq!(card("session").status_color(), Some(AMBER));
    }

    #[test]
    fn a_hosts_loose_lines_card_is_named_for_them_and_its_name_is_no_match() {
        let note = FleetUsageLine::Note {
            text: "figures from llm-exp".to_string(),
            bad: false,
        };
        let item = FleetUsageLine::Item {
            name: "tokens".to_string(),
            value: "1,204".to_string(),
            detail: String::new(),
        };
        assert_eq!(loose_card_title(&[&note]), "notes");
        let mixed = [&note, &item];
        assert_eq!(loose_card_title(&mixed), "general");
        let items = [&item];
        assert!(usage_card("general", false, "", &items, "").is_some());
        assert!(usage_card("general", false, "", &items, "tokens").is_some());
        assert!(usage_card("general", false, "", &items, "general").is_none());
        // A source's own title is data and matches.
        assert!(usage_card("general", true, "", &items, "general").is_some());
    }

    #[test]
    fn a_host_with_an_empty_name_keeps_its_header() {
        let lines = vec![
            FleetUsageLine::Note {
                text: "before any host".to_string(),
                bad: false,
            },
            FleetUsageLine::Host {
                name: String::new(),
                note: "unreachable: didn't answer".to_string(),
                warn: false,
                reachable: false,
            },
        ];
        let hosts = group_usage(&lines);
        assert_eq!(
            hosts.iter().map(|h| h.headless).collect::<Vec<_>>(),
            [true, false]
        );
        // Folding one never folds the other.
        assert_ne!(usage_fold_key(&hosts[0]), usage_fold_key(&hosts[1]));

        let ctx = make_ctx();
        let (work, mut data) = sample_work_and_data();
        data.usage = lines;
        let placement = FleetPanelPlacement {
            open: true,
            side: PanelSide::Right,
            tab: FleetTab::Usage,
            ..FleetPanelPlacement::default()
        };
        let input = FleetPanelInput {
            placement: &placement,
            work: &work,
            data: &data,
            work_gen: 1,
            data_gen: 1,
            now_ms: 0.0,
            selected: None,
            dock_rect: None,
            platform: Platform::Mac,
        };
        let mut state = FleetPanelState::default();
        let mut verbs = Vec::new();
        let out = run_headless(&ctx, raw_viewport(1280.0, 800.0), |ctx| {
            let _ = show(ctx, &mut state, &input, &mut verbs);
        });
        let shown: Vec<String> = out
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::epaint::Shape::Text(t) => Some(t.galley.text().to_owned()),
                _ => None,
            })
            .collect();
        for want in ["▾ ", "unreachable: didn't answer", "before any host"] {
            assert!(shown.iter().any(|t| t == want), "no {want:?} in {shown:?}");
        }
    }

    #[test]
    fn the_usage_tab_shows_one_card_per_source_with_every_datum() {
        let ctx = make_ctx();
        let (work, mut data) = sample_work_and_data();
        data.usage = usage_lines();
        let placement = FleetPanelPlacement {
            open: true,
            side: PanelSide::Right,
            tab: FleetTab::Usage,
            ..FleetPanelPlacement::default()
        };
        let input = FleetPanelInput {
            placement: &placement,
            work: &work,
            data: &data,
            work_gen: 1,
            data_gen: 1,
            now_ms: 0.0,
            selected: None,
            dock_rect: Some(egui::Rect::from_min_size(
                egui::pos2(380.0, 0.0),
                egui::vec2(900.0, 800.0),
            )),
            platform: Platform::Mac,
        };
        // Each text drawn: its whole text, where its ink lands, and whether it was elided.
        let texts = |state: &mut FleetPanelState| -> Vec<(String, egui::Rect, bool)> {
            let mut verbs = Vec::new();
            let out = run_headless(&ctx, raw_viewport(1280.0, 800.0), |ctx| {
                let _ = show(ctx, state, &input, &mut verbs);
            });
            out.shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::epaint::Shape::Text(t) => Some((
                        t.galley.text().to_owned(),
                        t.visual_bounding_rect(),
                        t.galley.elided,
                    )),
                    _ => None,
                })
                .collect()
        };
        let mut state = FleetPanelState::default();
        let shown = texts(&mut state);
        let has = |t: &str| shown.iter().find(|(s, _, _)| s == t).map(|(_, r, _)| *r);
        let elided = |t: &str| shown.iter().any(|(s, _, e)| s == t && *e);
        for want in [
            "▾ hub",
            "llm-exp fetched 11:58am",
            "notes",
            "figures from llm-exp",
            "claude · max",
            "peak 94%",
            "session",
            "37%",
            "resets 2:13pm · in 2h 13m",
            "week · all models",
            "extra-usage credits for the shared organisation pool",
            "$0.00 / $200.00",
            "off",
            "glm · pro",
            "peak 103%",
            "weekly",
            "103%",
            "▾ far",
            "unreachable: didn't answer",
        ] {
            assert!(has(want).is_some(), "no {want:?} in {shown:#?}");
        }
        // A 900 px panel fits three columns: the cards side by side, in order.
        let notes = has("notes").unwrap();
        let claude = has("claude · max").unwrap();
        let glm = has("glm · pro").unwrap();
        for (a, b) in [(notes, claude), (claude, glm)] {
            assert!((a.min.y - b.min.y).abs() < 3.0, "{a:?} {b:?}");
            assert!(b.min.x > a.max.x, "{a:?} {b:?}");
        }
        // Every value and subtitle is whole, right of its key or title, and
        // inside its card (left of the next card), even beside a long key.
        for (key, value) in [
            ("claude · max", "peak 94%"),
            ("session", "37%"),
            (
                "extra-usage credits for the shared organisation pool",
                "$0.00 / $200.00",
            ),
        ] {
            let (k, v) = (has(key).unwrap(), has(value).unwrap());
            assert!(!elided(value), "{value} elided beside {key}");
            assert!(v.min.x > k.max.x, "{key} {k:?} {value} {v:?}");
            assert!(v.max.x < glm.min.x, "{value} {v:?} past its card");
        }

        // The filter keeps a card with a matching row and drops the rest.
        state.filter = "weekly".to_string();
        let shown = texts(&mut state);
        let names: Vec<&str> = shown.iter().map(|(s, _, _)| s.as_str()).collect();
        assert!(names.contains(&"glm · pro"), "{names:?}");
        assert!(!names.contains(&"claude · max"), "{names:?}");
        // The notes card keeps its prose, as the tab did before cards.
        assert!(names.contains(&"figures from llm-exp"), "{names:?}");
    }

    #[test]
    fn all_seven_tabs_render_on_frame_zero_and_clicking_tab_emits_fleet_open() {
        let ctx = make_ctx();
        let (work, data) = sample_work_and_data();

        for &tab in ALL_TABS {
            let mut state = FleetPanelState::default();
            let placement = FleetPanelPlacement {
                open: true,
                side: PanelSide::Right,
                tab,
                ..FleetPanelPlacement::default()
            };
            let input = FleetPanelInput {
                placement: &placement,
                work: &work,
                data: &data,
                work_gen: 1,
                data_gen: 1,
                now_ms: 0.0,
                selected: None,
                dock_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(760.0, 0.0),
                    egui::vec2(520.0, 800.0),
                )),
                platform: Platform::Mac,
            };
            let mut verbs = Vec::new();
            let out = run_headless(&ctx, raw_viewport(1280.0, 800.0), |ctx| {
                let _ = show(ctx, &mut state, &input, &mut verbs);
            });
            assert!(
                !out.shapes.is_empty(),
                "tab {tab:?} must render visible shapes on frame 0"
            );
            assert!(state.last_rect.is_some());
            assert_eq!(state.tab_rects.len(), ALL_TABS.len());
            assert!(verbs.is_empty());
        }

        // Clicking Decisions tab emits `wall.fleet.open decisions`.
        let mut state = FleetPanelState::default();
        let placement = FleetPanelPlacement {
            open: true,
            side: PanelSide::Right,
            tab: FleetTab::Tasks,
            ..FleetPanelPlacement::default()
        };
        let input = FleetPanelInput {
            placement: &placement,
            work: &work,
            data: &data,
            work_gen: 1,
            data_gen: 1,
            now_ms: 0.0,
            selected: None,
            dock_rect: Some(egui::Rect::from_min_size(
                egui::pos2(760.0, 0.0),
                egui::vec2(520.0, 800.0),
            )),
            platform: Platform::Mac,
        };
        let mut verbs = Vec::new();
        let _ = run_headless(&ctx, raw_viewport(1280.0, 800.0), |ctx| {
            let _ = show(ctx, &mut state, &input, &mut verbs);
        });
        let dec_pos = state.tab_rects["decisions"].center();
        click_point(&ctx, dec_pos, 1280.0, 800.0, &mut state, &input, &mut verbs);
        assert!(
            verbs.iter().any(|v| v == "wall.fleet.open decisions"),
            "expected tab click to emit wall.fleet.open decisions, got {verbs:?}"
        );
    }

    #[test]
    fn closed_fleet_panel_emits_zero_shapes_and_clears_state() {
        let ctx = make_ctx();
        let (work, data) = sample_work_and_data();
        let mut state = FleetPanelState::default();
        let placement = FleetPanelPlacement::default();
        let input = FleetPanelInput {
            placement: &placement,
            work: &work,
            data: &data,
            work_gen: 1,
            data_gen: 1,
            now_ms: 0.0,
            selected: None,
            dock_rect: None,
            platform: Platform::Mac,
        };
        let mut verbs = Vec::new();
        let out = run_headless(&ctx, raw_viewport(1280.0, 800.0), |ctx| {
            assert!(!show(ctx, &mut state, &input, &mut verbs));
        });
        assert!(out.shapes.is_empty());
        assert!(state.last_rect.is_none());
        assert!(verbs.is_empty());
    }

    #[test]
    fn decision_provenance_always_rendered_and_verbatim_stage_answer_uses_double_dash() {
        let ctx = make_ctx();
        let (work, data) = sample_work_and_data();

        // 1. Render Decisions tab (answered + open) and verify provenance labels are always drawn.
        let mut state = FleetPanelState {
            show_answered_decisions: true,
            ..FleetPanelState::default()
        };
        let placement = FleetPanelPlacement {
            open: true,
            side: PanelSide::Right,
            tab: FleetTab::Decisions,
            ..FleetPanelPlacement::default()
        };
        let input = FleetPanelInput {
            placement: &placement,
            work: &work,
            data: &data,
            work_gen: 1,
            data_gen: 1,
            now_ms: 0.0,
            selected: Some("monolith1-d10"),
            dock_rect: Some(egui::Rect::from_min_size(
                egui::pos2(700.0, 0.0),
                egui::vec2(580.0, 820.0),
            )),
            platform: Platform::Mac,
        };
        let mut verbs = Vec::new();
        let out = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            let _ = show(ctx, &mut state, &input, &mut verbs);
        });
        let rendered_text: String = out
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::epaint::Shape::Text(t) => Some(t.galley.text().to_string()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        for expected in [
            "kind: architecture",
            "needs: person",
            "proof: relayed",
            "answer_kind: verbatim",
            "relayed from monolith1",
            "msg msg-42",
            "recorded_after_fact",
        ] {
            assert!(
                rendered_text.contains(expected),
                "Decisions provenance must always render `{expected}`:\n{rendered_text}"
            );
        }

        // 2. Open decision: select `monolith1-d17`, fill option + verbatim text containing quotes,
        //    backslashes, leading `-`, and `--option` -> click "Stage answer" -> PendingConfirm
        //    emits `wall.decision.answer <id> --option <key> -- <verbatim>` untouched.
        let open_input = FleetPanelInput {
            selected: Some("monolith1-d17"),
            ..input
        };
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            let _ = show(ctx, &mut state, &open_input, &mut verbs);
        });
        let tricky = "-leading \"quoted\" \\path --option B";
        state.decision_option = "A".to_string();
        state.decision_answer_text = tricky.to_string();
        let out2 = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            let _ = show(ctx, &mut state, &open_input, &mut verbs);
        });
        let mut stage_btn_rect = None;
        for s in &out2.shapes {
            if let egui::epaint::Shape::Text(t) = &s.shape {
                if t.galley.text() == "Stage answer" {
                    stage_btn_rect = Some(egui::Rect::from_min_size(t.pos, t.galley.size()));
                }
            }
        }
        let stage_pos = stage_btn_rect.expect("Stage answer button").center();
        click_point(
            &ctx,
            stage_pos,
            1280.0,
            820.0,
            &mut state,
            &open_input,
            &mut verbs,
        );
        assert!(
            verbs.is_empty(),
            "Stage answer must confirm before emitting verb: {verbs:?}"
        );
        let confirm = state
            .pending_confirm
            .as_ref()
            .expect("Stage answer must open PendingConfirm");
        assert_eq!(confirm.tab, FleetTab::Decisions);
        assert_eq!(
            confirm.item_key,
            ConfirmItemKey::Decision("monolith1-d17".to_string())
        );
        assert!(confirm.body.contains(DECIDE_ANSWER_PERSON_NOTE));
        assert_eq!(
            confirm.verb,
            format!("wall.decision.answer monolith1-d17 --option A -- {tricky}")
        );
    }

    /// P1 + P2: A focused decision answer TextEdit keeps focus across a feed refresh that prepends
    /// new rows above it (never dropping `wants_keyboard` into a terminal), and `blur()` releases
    /// focus from EVERY TextEdit in the panel (filter, block_reason, decision_answer, friction_note,
    /// prune_days).
    #[test]
    fn focused_answer_keeps_focus_when_rows_arrive_and_blur_releases_every_field() {
        let ctx = make_ctx();
        let (mut work, data) = sample_work_and_data();
        let mut state = FleetPanelState::default();
        let placement = FleetPanelPlacement {
            open: true,
            side: PanelSide::Right,
            tab: FleetTab::Decisions,
            ..FleetPanelPlacement::default()
        };
        let dock = Some(egui::Rect::from_min_size(
            egui::pos2(700.0, 0.0),
            egui::vec2(580.0, 820.0),
        ));
        let mut verbs = Vec::new();
        let input1 = FleetPanelInput {
            placement: &placement,
            work: &work,
            data: &data,
            work_gen: 1,
            data_gen: 1,
            now_ms: 0.0,
            selected: Some("monolith1-d17"),
            dock_rect: dock,
            platform: Platform::Mac,
        };
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            let _ = show(ctx, &mut state, &input1, &mut verbs);
        });

        // Focus the decision answer field explicitly by its stable ID.
        let answer_id = decision_answer_input_id("monolith1-d17");
        ctx.memory_mut(|m| m.request_focus(answer_id));
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            assert!(
                show(ctx, &mut state, &input1, &mut verbs),
                "decision answer field must claim keyboard focus"
            );
        });

        // A feed refresh prepends two brand-new blocking decisions ahead of `monolith1-d17`.
        work.decisions.insert(
            0,
            FleetDecision {
                id: "monolith1-d01".to_string(),
                item_id: "monolith1-t8".to_string(),
                kind: "design".to_string(),
                blocking: true,
                question: "Brand new urgent decision?".to_string(),
                status: "open".to_string(),
            },
        );
        work.decisions.insert(
            1,
            FleetDecision {
                id: "monolith1-d02".to_string(),
                item_id: "monolith1-t8".to_string(),
                kind: "design".to_string(),
                blocking: true,
                question: "Second urgent decision?".to_string(),
                status: "open".to_string(),
            },
        );
        let input2 = FleetPanelInput {
            placement: &placement,
            work: &work,
            data: &data,
            work_gen: 2,
            data_gen: 1,
            now_ms: 0.0,
            selected: Some("monolith1-d17"),
            dock_rect: dock,
            platform: Platform::Mac,
        };
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            assert!(
                show(ctx, &mut state, &input2, &mut verbs),
                "adding new decision rows mid-typing MUST NOT drop focus from decision answer"
            );
        });
        assert!(ctx.memory(|m| m.has_focus(answer_id)));

        // P2: `blur()` must surrender focus on EVERY text field in the Fleet panel.
        let all_fields = [
            (FleetTab::Decisions, Some("monolith1-d17"), answer_id),
            (
                FleetTab::Tasks,
                Some("monolith1-t8"),
                block_reason_input_id("monolith1-t8"),
            ),
            (FleetTab::Tasks, Some("monolith1-t8"), filter_input_id()),
            (FleetTab::Friction, None, friction_note_input_id()),
            (FleetTab::Data, None, prune_days_input_id()),
        ];
        for (tab, sel, field_id) in all_fields {
            let p = FleetPanelPlacement {
                open: true,
                side: PanelSide::Right,
                tab,
                ..FleetPanelPlacement::default()
            };
            let inp = FleetPanelInput {
                placement: &p,
                work: &work,
                data: &data,
                work_gen: 2,
                data_gen: 1,
                now_ms: 0.0,
                selected: sel,
                dock_rect: dock,
                platform: Platform::Mac,
            };
            let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
                let _ = show(ctx, &mut state, &inp, &mut verbs);
            });
            ctx.memory_mut(|m| m.request_focus(field_id));
            let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
                assert!(
                    show(ctx, &mut state, &inp, &mut verbs),
                    "field {field_id:?} on {tab:?} should have focus"
                );
            });
            state.blur();
            let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
                assert!(
                    !show(ctx, &mut state, &inp, &mut verbs),
                    "blur() must surrender focus from {field_id:?} on {tab:?}"
                );
            });
            assert!(!ctx.memory(|m| m.has_focus(field_id)));
        }
    }

    /// P4: `PendingConfirm` is tied to its item key and drops automatically when the item closes,
    /// selection moves, or the active tab changes.
    #[test]
    fn pending_confirm_drops_when_item_closes_or_selection_or_tab_changes() {
        let ctx = make_ctx();
        let (mut work, data) = sample_work_and_data();
        let mut state = FleetPanelState {
            pending_confirm: Some(PendingConfirm {
                tab: FleetTab::Decisions,
                item_key: ConfirmItemKey::Decision("monolith1-d17".to_string()),
                title: "Stage answer".to_string(),
                body: "confirm".to_string(),
                yes_label: "Stage".to_string(),
                verb: "wall.decision.answer monolith1-d17 -- yes".to_string(),
                danger: false,
                expires_at_ms: None,
            }),
            ..FleetPanelState::default()
        };
        let dock = Some(egui::Rect::from_min_size(
            egui::pos2(700.0, 0.0),
            egui::vec2(580.0, 820.0),
        ));
        let p_dec = FleetPanelPlacement {
            open: true,
            side: PanelSide::Right,
            tab: FleetTab::Decisions,
            ..FleetPanelPlacement::default()
        };
        let mut verbs = Vec::new();
        // While open & selected, confirm survives.
        let inp = FleetPanelInput {
            placement: &p_dec,
            work: &work,
            data: &data,
            work_gen: 1,
            data_gen: 1,
            now_ms: 0.0,
            selected: Some("monolith1-d17"),
            dock_rect: dock,
            platform: Platform::Mac,
        };
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            let _ = show(ctx, &mut state, &inp, &mut verbs);
        });
        assert!(state.pending_confirm.is_some());

        // Selection moves to another decision -> confirm drops.
        let inp_other = FleetPanelInput {
            selected: Some("monolith1-d10"),
            ..inp
        };
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            let _ = show(ctx, &mut state, &inp_other, &mut verbs);
        });
        assert!(state.pending_confirm.is_none());

        // Restore confirm, then close the decision on the server -> confirm drops.
        state.pending_confirm = Some(PendingConfirm {
            tab: FleetTab::Decisions,
            item_key: ConfirmItemKey::Decision("monolith1-d17".to_string()),
            title: "Stage answer".to_string(),
            body: "confirm".to_string(),
            yes_label: "Stage".to_string(),
            verb: "wall.decision.answer monolith1-d17 -- yes".to_string(),
            danger: false,
            expires_at_ms: None,
        });
        work.decisions[0].status = "answered".to_string();
        let inp_closed = FleetPanelInput {
            placement: &p_dec,
            work: &work,
            data: &data,
            work_gen: 2,
            data_gen: 1,
            now_ms: 0.0,
            selected: Some("monolith1-d17"),
            dock_rect: dock,
            platform: Platform::Mac,
        };
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            let _ = show(ctx, &mut state, &inp_closed, &mut verbs);
        });
        assert!(state.pending_confirm.is_none());
    }

    /// F2 + V3 (Data tab): clicking Prune emits `wall.fleet.prune <days> --dry-run --preview`
    /// first, promotes `data.prune_preview` to `PendingConfirm`, and expires stale previews past
    /// `PRUNE_PREVIEW_TTL_MS` (re-running the dry-run instead of executing stale delete).
    #[test]
    fn data_tab_prune_runs_dry_run_first_and_promotes_preview_to_confirm() {
        let ctx = make_ctx();
        let (work, mut data) = sample_work_and_data();
        let mut state = FleetPanelState::default();
        let p_data = FleetPanelPlacement {
            open: true,
            side: PanelSide::Right,
            tab: FleetTab::Data,
            ..FleetPanelPlacement::default()
        };
        let dock = Some(egui::Rect::from_min_size(
            egui::pos2(700.0, 0.0),
            egui::vec2(580.0, 820.0),
        ));
        let mut verbs = Vec::new();
        let inp = FleetPanelInput {
            placement: &p_data,
            work: &work,
            data: &data,
            work_gen: 1,
            data_gen: 1,
            now_ms: 1_000.0,
            selected: None,
            dock_rect: dock,
            platform: Platform::Mac,
        };
        let out = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            let _ = show(ctx, &mut state, &inp, &mut verbs);
        });
        let prune_pos = out
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::epaint::Shape::Text(t) if t.galley.text() == "Prune" => {
                    Some(egui::Rect::from_min_size(t.pos, t.galley.size()).center())
                }
                _ => None,
            })
            .expect("Prune button");
        click_point(&ctx, prune_pos, 1280.0, 820.0, &mut state, &inp, &mut verbs);
        assert_eq!(
            verbs,
            vec!["wall.fleet.prune 30 --dry-run --preview".to_string()]
        );
        assert_eq!(state.waiting_prune_dry_run, Some(30));
        assert!(state.pending_confirm.is_none());

        // Dry-run completes and populates `data.prune_preview` -> opens PendingConfirm with output.
        data.prune_preview = Some(FleetPrunePreview {
            days: 30,
            title: "Prune data older than 30 days on IL-Air-M2?".to_string(),
            body: "The dry run says this would be deleted:\n\n3 old logs (14 MB)\n".to_string(),
            created_at_ms: 1_000.0,
        });
        let inp2 = FleetPanelInput {
            placement: &p_data,
            work: &work,
            data: &data,
            work_gen: 1,
            data_gen: 2,
            now_ms: 5_000.0,
            selected: None,
            dock_rect: dock,
            platform: Platform::Mac,
        };
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            let _ = show(ctx, &mut state, &inp2, &mut verbs);
        });
        assert!(state.waiting_prune_dry_run.is_none());
        let c = state
            .pending_confirm
            .as_ref()
            .expect("prune preview must promote to PendingConfirm");
        assert_eq!(c.verb, "wall.fleet.prune 30");
        assert!(c.body.contains("3 old logs (14 MB)"));
        assert!(c.expires_at_ms.is_some());

        // V3 + A3: Advancing past `PRUNE_PREVIEW_TTL_MS` drops the confirm and shows
        // "preview expired, run again" with NO automatic re-run!
        verbs.clear();
        let inp_expired = FleetPanelInput {
            now_ms: 1_000.0 + wall_core::fleet::PRUNE_PREVIEW_TTL_MS + 1.0,
            ..inp2
        };
        let out_expired = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            let _ = show(ctx, &mut state, &inp_expired, &mut verbs);
        });
        assert!(
            state.pending_confirm.is_none(),
            "expired prune confirm must drop"
        );
        assert!(
            state.waiting_prune_dry_run.is_none(),
            "expired prune confirm must not start an automatic dry-run"
        );
        assert!(
            state.prune_preview_expired,
            "expired prune confirm must latch prune_preview_expired notice"
        );
        assert!(
            verbs.is_empty(),
            "expired prune confirm must NOT auto-re-run dry-run every 2 minutes: {verbs:?}"
        );
        let expired_text: String = out_expired
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::epaint::Shape::Text(t) => Some(t.galley.text().to_string()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            expired_text.contains("preview expired, run again"),
            "expected expiry notice in Data tab, got:\n{expired_text}"
        );
    }

    /// P6 + E1: Filtered/sorted row indices are cached across stationary frames and invalidated on
    /// work-only updates through `Wall::set_fleet_work` even when `bus_gen()` and task count stay
    /// unchanged.
    #[test]
    fn list_cache_reuses_filtered_indices_and_invalidates_through_set_fleet_work() {
        let ctx = make_ctx();
        let (mut work, data) = sample_work_and_data();
        let mut wall = wall_core::wall::Wall::in_memory(Default::default());
        wall.set_bus_snapshot(
            Some(wall_core::bus::AgentsSnapshot {
                work: work.clone(),
                ..wall_core::bus::AgentsSnapshot::default()
            }),
            String::new(),
        );
        let bus_gen_before = wall.bus_gen();
        let work_gen_before = wall.work_gen();

        let mut state = FleetPanelState::default();
        let placement = FleetPanelPlacement {
            open: true,
            side: PanelSide::Right,
            tab: FleetTab::Tasks,
            ..FleetPanelPlacement::default()
        };
        let dock = Some(egui::Rect::from_min_size(
            egui::pos2(760.0, 0.0),
            egui::vec2(520.0, 800.0),
        ));
        let mut verbs = Vec::new();
        for _ in 0..5 {
            let input = FleetPanelInput {
                placement: &placement,
                work: wall.fleet_work().unwrap(),
                data: &data,
                work_gen: wall.work_gen(),
                data_gen: 3,
                now_ms: 0.0,
                selected: None,
                dock_rect: dock,
                platform: Platform::Mac,
            };
            let _ = run_headless(&ctx, raw_viewport(1280.0, 800.0), |ctx| {
                let _ = show(ctx, &mut state, &input, &mut verbs);
            });
        }
        assert_eq!(
            state.cache_rebuilds, 1,
            "stationary frames must reuse cached filtered/sorted indices"
        );
        assert_eq!(state.cache.tasks, vec![0]);

        // E1: Mutate work keeping the exact same task count (flip t8->done, t31->in_progress)
        // through `wall.set_fleet_work`: `bus_gen()` stays constant, `work_gen()` bumps, and the
        // Fleet list cache rebuilds to show `t31` (index 1).
        work.tasks[0].state = "done".to_string();
        work.tasks[1].state = "in_progress".to_string();
        wall.set_fleet_work(work);
        assert_eq!(
            wall.bus_gen(),
            bus_gen_before,
            "set_fleet_work must not bump bus_gen"
        );
        assert!(
            wall.work_gen() > work_gen_before,
            "set_fleet_work must bump work_gen"
        );
        let input_next = FleetPanelInput {
            placement: &placement,
            work: wall.fleet_work().unwrap(),
            data: &data,
            work_gen: wall.work_gen(),
            data_gen: 3,
            now_ms: 0.0,
            selected: None,
            dock_rect: dock,
            platform: Platform::Mac,
        };
        let _ = run_headless(&ctx, raw_viewport(1280.0, 800.0), |ctx| {
            let _ = show(ctx, &mut state, &input_next, &mut verbs);
        });
        assert_eq!(state.cache_rebuilds, 2);
        assert_eq!(
            state.cache.tasks,
            vec![1],
            "cache must reflect the updated open task after set_fleet_work"
        );
    }

    /// E2: With implicit selection (`selected: None`), a higher-priority task arriving above the
    /// currently edited task must keep selection pinned, draft intact, and focus held; and if the
    /// focused field itself disappears mid-typing (task becomes blocked), `wants_keyboard` must
    /// stay `true` until explicit `blur()` or Escape so keys never leak to a terminal.
    #[test]
    fn implicit_selection_stays_pinned_mid_typing_and_vanishing_field_holds_keyboard_capture() {
        let ctx = make_ctx();
        let (mut work, data) = sample_work_and_data();
        let mut state = FleetPanelState::default();
        let placement = FleetPanelPlacement {
            open: true,
            side: PanelSide::Right,
            tab: FleetTab::Tasks,
            ..FleetPanelPlacement::default()
        };
        let dock = Some(egui::Rect::from_min_size(
            egui::pos2(700.0, 0.0),
            egui::vec2(580.0, 820.0),
        ));
        let mut verbs = Vec::new();

        // 1. Open Tasks with `selected: None`: implicitly picks `monolith1-t8`, focus its
        //    block_reason field, and type a draft.
        let inp1 = FleetPanelInput {
            placement: &placement,
            work: &work,
            data: &data,
            work_gen: 1,
            data_gen: 1,
            now_ms: 0.0,
            selected: None,
            dock_rect: dock,
            platform: Platform::Mac,
        };
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            let _ = show(ctx, &mut state, &inp1, &mut verbs);
        });
        assert_eq!(state.last_selected_task.as_deref(), Some("monolith1-t8"));
        let block_id = block_reason_input_id("monolith1-t8");
        state.block_reason = "waiting on upstream review".to_string();
        ctx.memory_mut(|m| m.request_focus(block_id));
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            assert!(show(ctx, &mut state, &inp1, &mut verbs));
        });

        // 2. A higher-priority `blocked` p0 task arrives that sorts ABOVE `monolith1-t8`.
        //    Implicit selection MUST stay pinned to `monolith1-t8`, keeping focus and draft!
        work.tasks.insert(
            0,
            FleetTask {
                id: "monolith1-t0".to_string(),
                title: "Urgent p0 blocker".to_string(),
                state: "blocked".to_string(),
                priority: 0,
                owner: String::new(),
                source: "glyph3d-rs".to_string(),
                blocked_reason: "urgent".to_string(),
                blocked_by_decision: false,
                updated_at: "2026-12-05T09:05:00Z".to_string(),
            },
        );
        let inp2 = FleetPanelInput {
            placement: &placement,
            work: &work,
            data: &data,
            work_gen: 2,
            data_gen: 1,
            now_ms: 0.0,
            selected: None,
            dock_rect: dock,
            platform: Platform::Mac,
        };
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            assert!(
                show(ctx, &mut state, &inp2, &mut verbs),
                "focus must survive a higher-priority task arriving above implicit selection"
            );
        });
        assert_eq!(state.last_selected_task.as_deref(), Some("monolith1-t8"));
        assert_eq!(state.block_reason, "waiting on upstream review");
        assert!(ctx.memory(|m| m.has_focus(block_id)));

        // 3. Now `monolith1-t8` itself turns `blocked` on the server -> its block_reason TextEdit
        //    disappears mid-typing. `show()` MUST still return `true` (keyboard capture hold) so
        //    subsequent keystrokes + Enter cannot leak into a terminal!
        work.tasks
            .iter_mut()
            .find(|t| t.id == "monolith1-t8")
            .unwrap()
            .state = "blocked".to_string();
        let inp3 = FleetPanelInput {
            placement: &placement,
            work: &work,
            data: &data,
            work_gen: 3,
            data_gen: 1,
            now_ms: 0.0,
            selected: None,
            dock_rect: dock,
            platform: Platform::Mac,
        };
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            assert!(
                show(ctx, &mut state, &inp3, &mut verbs),
                "vanishing focused field must hold keyboard capture instead of leaking to terminal"
            );
        });
        assert!(state.keyboard_capture_hold);

        // Next frame still holds until explicit Escape or blur().
        let _ = run_headless(&ctx, raw_viewport(1280.0, 820.0), |ctx| {
            assert!(show(ctx, &mut state, &inp3, &mut verbs));
        });

        // Escape releases the hold cleanly.
        let mut raw_esc = raw_viewport(1280.0, 820.0);
        raw_esc.events.push(egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: Some(egui::Key::Escape),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = run_headless(&ctx, raw_esc, |ctx| {
            assert!(
                !show(ctx, &mut state, &inp3, &mut verbs),
                "Escape must release the vanished-field keyboard capture hold"
            );
        });
        assert!(!state.keyboard_capture_hold);
    }
}
