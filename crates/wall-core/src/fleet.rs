//! Plain-data fleet work types shared across the wall's docked Fleet panel (`t8`)
//! and canvas team chips (`t9`), with zero `rmuxai` dependencies in `wall-core`.
//!
//! Projected by `crates/wall-agents/src/projection.rs` from `agent-manager-core`'s `tasks`
//! and `decisions` slices and carried on [`crate::bus::AgentsSnapshot::work`].

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Tabs of the docked Fleet panel (`wall.fleet.open <tab> [id]`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FleetTab {
    #[default]
    Tasks,
    Decisions,
    Sessions,
    Friction,
    Practice,
    History,
    Data,
    Usage,
}

impl FleetTab {
    /// Every tab in display order.
    pub const ALL: [FleetTab; 8] = [
        FleetTab::Tasks,
        FleetTab::Decisions,
        FleetTab::Sessions,
        FleetTab::Friction,
        FleetTab::Practice,
        FleetTab::History,
        FleetTab::Data,
        FleetTab::Usage,
    ];

    /// Parse a tab name accepted by `wall.fleet.open <tab> [id]`.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "tasks" => Some(Self::Tasks),
            "decisions" => Some(Self::Decisions),
            "sessions" => Some(Self::Sessions),
            "friction" => Some(Self::Friction),
            "practice" => Some(Self::Practice),
            "history" => Some(Self::History),
            "data" => Some(Self::Data),
            "usage" => Some(Self::Usage),
            _ => None,
        }
    }

    /// Canonical lowercase name of this tab.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tasks => "tasks",
            Self::Decisions => "decisions",
            Self::Sessions => "sessions",
            Self::Friction => "friction",
            Self::Practice => "practice",
            Self::History => "history",
            Self::Data => "data",
            Self::Usage => "usage",
        }
    }

    /// Whether this tab displays fleet work (`tasks` / `decisions` slices).
    pub const fn shows_work(self) -> bool {
        matches!(self, Self::Tasks | Self::Decisions)
    }
}

/// Docked Fleet panel state held in [`crate::wall::Wall`] (`wall.fleet.open <tab> [id]`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetPanelState {
    pub open: bool,
    pub tab: FleetTab,
    /// Selected task, decision, or item id when opened with `[id]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<String>,
}

/// One fleet task projected from `agent_manage::TaskRow`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetTask {
    pub id: String,
    pub title: String,
    pub state: String,
    pub priority: i32,
    /// Owner formatted as `"name@host"`, or `""` when unowned.
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub blocked_reason: String,
    #[serde(default)]
    pub blocked_by_decision: bool,
    #[serde(default)]
    pub updated_at: String,
}

impl FleetTask {
    /// Whether this task is open (`open`, `in_progress`, `review`, `green`, or `blocked`).
    pub fn is_open(&self) -> bool {
        matches!(
            self.state.as_str(),
            "open" | "in_progress" | "review" | "green" | "blocked"
        )
    }
}

/// One operator decision projected from `agent_manage::DecisionRow`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetDecision {
    pub id: String,
    /// Linked task id (e.g. `"hub-t8"`), or `""`.
    #[serde(default)]
    pub item_id: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub blocking: bool,
    pub question: String,
    #[serde(default)]
    pub status: String,
}

impl FleetDecision {
    /// Whether this decision is still open (`status == "open"`).
    pub fn is_open(&self) -> bool {
        self.status == "open"
    }
}

/// Fleet tasks and decisions carried on [`crate::bus::AgentsSnapshot::work`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetWork {
    #[serde(default)]
    pub tasks_host: String,
    #[serde(default)]
    pub tasks: Vec<FleetTask>,
    #[serde(default)]
    pub decisions: Vec<FleetDecision>,
    /// `false` until the first tasks/decisions slice read completes.
    #[serde(default)]
    pub known: bool,
    /// `true` when the last tasks/decisions read failed or the feed is down/idle.
    #[serde(default)]
    pub stale: bool,
}

impl FleetWork {
    /// Every task whose state is in `{open, in_progress, review, green, blocked}`.
    pub fn open_tasks(&self) -> Vec<&FleetTask> {
        self.tasks.iter().filter(|t| t.is_open()).collect()
    }

    /// Open tasks grouped by non-empty owner (`"name@host"`), preserving task order within each
    /// owner. Unowned open tasks (`owner.is_empty()`) are omitted.
    pub fn open_tasks_by_owner(&self) -> BTreeMap<&str, Vec<&FleetTask>> {
        let mut by_owner: BTreeMap<&str, Vec<&FleetTask>> = BTreeMap::new();
        for task in self.tasks.iter().filter(|t| t.is_open()) {
            if !task.owner.is_empty() {
                by_owner.entry(task.owner.as_str()).or_default().push(task);
            }
        }
        by_owner
    }

    /// Every decision whose status is `"open"`.
    pub fn open_decisions(&self) -> Vec<&FleetDecision> {
        self.decisions.iter().filter(|d| d.is_open()).collect()
    }
}

// ── Ordering and filtering tasks and decisions (both layouts list them so) ──

/// Inline note shown when confirming a terminal-staged decision answer (`TASKS.md §5`).
pub const DECIDE_ANSWER_PERSON_NOTE: &str =
    "Decision answers require direct person proof in a clean terminal. Confirming stages the exact `agent decide answer` command in a display terminal for you to inspect and press Enter.";

/// Quote a single argument for fleet verb lines (`wall_core::router::tokenize_whitespace_line`) and
/// human-readable CLI previews (the Decisions views); keeps its own contract (distinct from
/// `wall_core::router::quote_verb_token`) because it lossily flattens `\n`/`\r` to spaces and
/// quotes single quotes for single-line preview display.
pub fn quote_verb_arg(raw: &str) -> String {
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

/// The `agent decide answer` command staging an answer runs, as a person reads it before
/// confirming (`option` empty: none chosen).
pub fn decide_answer_preview(id: &str, option: &str, text: &str) -> String {
    use crate::router::quote_verb_token;
    if option.is_empty() {
        format!(
            "agent decide answer -- {} {}",
            quote_verb_token(id),
            quote_verb_arg(text)
        )
    } else {
        format!(
            "agent decide answer --option={} -- {} {}",
            quote_verb_token(option),
            quote_verb_token(id),
            quote_verb_arg(text)
        )
    }
}

/// How a task's state ranks in a list: blocked first, then in progress, review, green, open.
pub fn task_state_rank(state: &str) -> u8 {
    match state {
        "blocked" => 0,
        "in_progress" => 1,
        "review" => 2,
        "green" => 3,
        "open" => 4,
        _ => 5,
    }
}

/// The tasks to list (open ones unless `show_closed`) matching `filter`, as indices into
/// `tasks`: by state rank, then priority, then id.
pub fn filter_sort_tasks(tasks: &[FleetTask], filter: &str, show_closed: bool) -> Vec<usize> {
    let needle = filter.trim().to_ascii_lowercase();
    let mut indices: Vec<usize> = tasks
        .iter()
        .enumerate()
        .filter(|(_, t)| show_closed || t.is_open())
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
        let a = &tasks[ai];
        let b = &tasks[bi];
        task_state_rank(&a.state)
            .cmp(&task_state_rank(&b.state))
            .then_with(|| a.priority.cmp(&b.priority))
            .then_with(|| a.id.cmp(&b.id))
    });
    indices
}

/// The decisions to list (open ones unless `show_answered`) matching `filter`, as indices
/// into `decisions`: open first, blocking first, then by id.
pub fn filter_sort_decisions(
    decisions: &[FleetDecision],
    filter: &str,
    show_answered: bool,
) -> Vec<usize> {
    let needle = filter.trim().to_ascii_lowercase();
    let mut indices: Vec<usize> = decisions
        .iter()
        .enumerate()
        .filter(|(_, d)| show_answered || d.is_open())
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
        let a = &decisions[ai];
        let b = &decisions[bi];
        let a_open = u8::from(!a.is_open());
        let b_open = u8::from(!b.is_open());
        a_open
            .cmp(&b_open)
            .then_with(|| b.blocking.cmp(&a.blocking))
            .then_with(|| a.id.cmp(&b.id))
    });
    indices
}

// ── Offers & rich per-tab Fleet panel data (plain data, zero rmuxai types) ──

/// Whether an action offered for an agent, task, or decision is ready to run or disabled with why.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OfferState {
    pub ready: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub why_off: String,
}

impl OfferState {
    pub fn ready() -> Self {
        Self {
            ready: true,
            why_off: String::new(),
        }
    }

    pub fn off(why: impl Into<String>) -> Self {
        Self {
            ready: false,
            why_off: why.into(),
        }
    }
}

/// Manager-computed action offers for one agent row (projected from
/// `agent_manager_core::commands::agent_offers` and `cleanup_confirm`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentOffers {
    pub resume: OfferState,
    pub revive: OfferState,
    pub cleanup: OfferState,
    pub logs: OfferState,
    pub approve: OfferState,
    pub deny: OfferState,
    /// Exact confirmation body for `wall.agent.cleanup` (running warning, session kill, helpers).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cleanup_confirm: String,
}

/// Action offers for one task row (projected from `agent_manager_core::commands::task_offers`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskOffers {
    pub claim: OfferState,
    pub release: OfferState,
    pub unblock: OfferState,
    pub to_review: OfferState,
    pub done: OfferState,
    pub cancel: OfferState,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cancel_confirm: String,
}

/// One selectable option on a decision.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetDecisionOption {
    pub key: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

/// One non-closing note on a decision.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetDecisionNote {
    pub author: String,
    pub host: String,
    pub body: String,
    pub created_at: String,
}

/// Extended detail & provenance for one [`FleetDecision`] (carried on [`FleetPanelData`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetDecisionDetail {
    #[serde(default)]
    pub options: Vec<FleetDecisionOption>,
    #[serde(default)]
    pub recommendation: String,
    /// Required trust level (`relay`, `person`, `signed`).
    #[serde(default)]
    pub needs: String,
    #[serde(default)]
    pub asked_by: String,
    #[serde(default)]
    pub asked_at: String,
    #[serde(default)]
    pub answer_verbatim: String,
    /// `verbatim` or `summary`.
    #[serde(default)]
    pub answer_kind: String,
    #[serde(default)]
    pub chosen_option: String,
    #[serde(default)]
    pub answered_by: String,
    #[serde(default)]
    pub answered_host: String,
    #[serde(default)]
    pub answered_at: String,
    /// `cli_unverified_person`, `ui_direct`, `relayed`, `signed_presence`, or `""`.
    #[serde(default)]
    pub proof_kind: String,
    #[serde(default)]
    pub relayed_from_host: String,
    #[serde(default)]
    pub relayed_msg_ref: String,
    #[serde(default)]
    pub recorded_after_fact: bool,
    #[serde(default)]
    pub relayed_msg_at: String,
    #[serde(default)]
    pub note_count: i64,
    #[serde(default)]
    pub notes: Vec<FleetDecisionNote>,
    #[serde(default)]
    pub shared_msg_decisions: Vec<String>,
}

/// One verified revision ref on a task detail.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetTaskRef {
    pub source: String,
    pub line: String,
    pub revision: String,
    pub subject: String,
    pub verified_on: String,
    pub published: bool,
    pub is_head: bool,
}

/// One timeline note on a task detail.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetTaskNote {
    pub kind: String,
    pub author: String,
    pub body: String,
    pub created_at: String,
}

/// One tracked cleanup artifact on a task detail.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetTaskArtifact {
    pub id: i64,
    pub kind: String,
    pub host: String,
    pub ref_value: String,
    pub cleaned_at: String,
}

/// Extended metadata, offers, and optional full `task show` detail for one [`FleetTask`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetTaskDetail {
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub prev_state: String,
    #[serde(default)]
    pub parent_id: String,
    #[serde(default)]
    pub target_hosts: Vec<String>,
    #[serde(default)]
    pub installed_hosts: Vec<String>,
    #[serde(default)]
    pub green_revision: String,
    #[serde(default)]
    pub created_by: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub closed_at: String,
    #[serde(default)]
    pub offers: TaskOffers,
    #[serde(default)]
    pub refs: Vec<FleetTaskRef>,
    #[serde(default)]
    pub deps: Vec<String>,
    #[serde(default)]
    pub notes: Vec<FleetTaskNote>,
    #[serde(default)]
    pub artifacts: Vec<FleetTaskArtifact>,
}

/// One harness session row for the Fleet panel's Sessions tab.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetSessionRow {
    pub host: String,
    pub local: bool,
    pub session_id: String,
    pub harness: String,
    pub state: String,
    pub status: String,
    pub end_reason: String,
    pub agent: String,
    pub project: String,
    pub title: String,
    pub model: String,
    pub mtime: String,
    pub age: String,
    pub size_display: String,
    pub tokens_display: String,
    pub stale: bool,
    pub untracked: bool,
    pub parent_session: String,
}

impl FleetSessionRow {
    /// Canonical `harness:session_id` key accepted by `wall.fleet.untrack` / `track`.
    pub fn key(&self) -> String {
        format!("{}:{}", self.harness, self.session_id)
    }
}

/// One friction entry for the Fleet panel's Friction tab.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetFrictionRow {
    pub id: i64,
    pub kind: String,
    pub status: String,
    pub summary: String,
    pub detail: String,
    pub filed_by: String,
    pub created_at: String,
    pub age: String,
    pub votes: i64,
    pub links: Vec<String>,
    pub resolution: String,
}

impl FleetFrictionRow {
    pub fn is_open(&self) -> bool {
        self.status != "resolved"
    }
}

/// One host's friction section for the Fleet panel's Friction tab.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetFrictionHost {
    pub host: String,
    pub local: bool,
    pub reachable: bool,
    pub error: String,
    pub entries: Vec<FleetFrictionRow>,
}

/// One recent `agent` command entry for the Fleet panel's History tab.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetHistoryRow {
    pub host: String,
    pub at: String,
    pub age: String,
    pub agent: String,
    pub command_line: String,
    pub exit_code: i64,
    pub duration: String,
    pub error: String,
}

/// One display line of the Fleet panel's Data tab (mirroring `agent_manager_core::data::DataLine`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum FleetDataLine {
    Host {
        name: String,
        note: String,
        reachable: bool,
        local: bool,
    },
    Heading {
        title: String,
        summary: String,
    },
    Item {
        name: String,
        value: String,
        detail: String,
        share: Option<f32>,
        top: bool,
    },
    Note {
        text: String,
    },
}

/// Quota fill level for a Usage bar (`Ok`, `Warn` > 90%, `Over` > 100%).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FleetUsageLevel {
    #[default]
    Ok,
    Warn,
    Over,
}

/// One display line of the Fleet panel's Usage tab (mirroring `agent_manager_core::usage::UsageLine`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum FleetUsageLine {
    Host {
        name: String,
        note: String,
        warn: bool,
        reachable: bool,
    },
    Heading {
        title: String,
        summary: String,
    },
    Limit {
        label: String,
        value: String,
        share: f32,
        level: FleetUsageLevel,
        resets: String,
        resets_in: String,
    },
    Item {
        name: String,
        value: String,
        detail: String,
    },
    Note {
        text: String,
        bad: bool,
    },
}

/// Maximum lifetime of a `wall.fleet.prune <days> --dry-run` preview before the Fleet panel
/// expires it and requires a fresh dry-run (`2 minutes`).
pub const PRUNE_PREVIEW_TTL_MS: f64 = 120_000.0;

/// Dry-run preview produced before confirming `wall.fleet.prune <days>`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetPrunePreview {
    pub days: u32,
    pub title: String,
    pub body: String,
    /// Wall clock timestamp (`wall.now_ms()`) when this dry-run preview was captured.
    #[serde(default)]
    pub created_at_ms: f64,
}

impl FleetPrunePreview {
    /// Whether this preview is older than [`PRUNE_PREVIEW_TTL_MS`] and must be re-run before
    /// confirming deletion.
    pub fn is_expired(&self, now_ms: f64) -> bool {
        now_ms - self.created_at_ms >= PRUNE_PREVIEW_TTL_MS
    }
}

/// Plain-data per-tab contents for the docked Fleet panel (`Wall::fleet_data`).
///
/// Kept separate from [`FleetWork`] on [`crate::bus::AgentsSnapshot`] so routine status
/// ticks never clone sessions, friction, history, data, or usage rows.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetPanelData {
    #[serde(default)]
    pub task_details: BTreeMap<String, FleetTaskDetail>,
    #[serde(default)]
    pub decision_details: BTreeMap<String, FleetDecisionDetail>,
    #[serde(default)]
    pub tasks_error: String,
    #[serde(default)]
    pub decisions_error: String,
    #[serde(default)]
    pub stage_display: Option<bool>,
    #[serde(default)]
    pub sessions: Vec<FleetSessionRow>,
    #[serde(default)]
    pub sessions_omitted: i64,
    #[serde(default)]
    pub friction: Vec<FleetFrictionHost>,
    /// The practice store, once the `practice` slice has been read (`None` when this bus
    /// serves no store view).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub practice: Option<crate::practice::FleetPractice>,
    /// Every host's roster, once the `roster` slice has been read (`None` when this bus
    /// serves none: the wall then offers no new-agent form).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roster: Option<Vec<crate::new_agent::RosterHost>>,
    #[serde(default)]
    pub history: Vec<FleetHistoryRow>,
    #[serde(default)]
    pub data: Vec<FleetDataLine>,
    #[serde(default)]
    pub data_local_host: String,
    #[serde(default)]
    pub usage: Vec<FleetUsageLine>,
    /// Tabs the connected bus doesn't serve (its `hello` lacks the capability): hidden.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unavailable_tabs: Vec<FleetTab>,
    /// Tabs whose backing slice has finished at least one read in the current session.
    #[serde(default)]
    pub loaded_tabs: Vec<FleetTab>,
    #[serde(default)]
    pub read_at: String,
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub last_action_output: Option<String>,
    /// Latest `wall.fleet.prune <days> --dry-run` preview awaiting user confirmation in the UI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prune_preview: Option<FleetPrunePreview>,
}

impl FleetPanelData {
    /// Whether `tab`'s backing slice has completed at least one read.
    pub fn is_tab_loaded(&self, tab: FleetTab) -> bool {
        self.loaded_tabs.contains(&tab)
    }

    /// Fallback pure-data [`TaskOffers`] computation when `task_details` does not carry
    /// manager-projected offers (used by headless panel tests without `rmuxai`).
    pub fn fallback_task_offers(task: &FleetTask, decisions: &[FleetDecision]) -> TaskOffers {
        let blocking: Vec<&str> = decisions
            .iter()
            .filter(|d| d.item_id == task.id && d.blocking && d.is_open())
            .map(|d| d.id.as_str())
            .collect();
        let terminal = matches!(task.state.as_str(), "done" | "cancelled");
        let claim = if task.state != "open" {
            OfferState::off(format!(
                "{} is {}: only open tasks can be claimed",
                task.id, task.state
            ))
        } else if !blocking.is_empty() {
            OfferState::off(format!(
                "blocked by open decision(s): {}",
                blocking.join(", ")
            ))
        } else {
            OfferState::ready()
        };
        let release = if terminal {
            OfferState::off(format!("{} is already {}", task.id, task.state))
        } else if task.owner.is_empty() {
            OfferState::off(format!("{} has no owner to release", task.id))
        } else {
            OfferState::ready()
        };
        let unblock = if task.state != "blocked" {
            OfferState::off(format!("{} is {}, not blocked", task.id, task.state))
        } else if !blocking.is_empty() {
            OfferState::off(format!(
                "still blocked by open decision(s): {}",
                blocking.join(", ")
            ))
        } else {
            OfferState::ready()
        };
        let to_review = if task.state == "in_progress" || task.state == "green" {
            OfferState::ready()
        } else {
            OfferState::off(format!(
                "cannot move {} from {} to review",
                task.id, task.state
            ))
        };
        let done = if matches!(
            task.state.as_str(),
            "in_progress" | "review" | "green" | "landed" | "installed"
        ) {
            OfferState::ready()
        } else {
            OfferState::off(format!(
                "cannot move {} from {} to done",
                task.id, task.state
            ))
        };
        let cancel = if matches!(
            task.state.as_str(),
            "open" | "in_progress" | "review" | "green" | "blocked"
        ) {
            OfferState::ready()
        } else {
            OfferState::off(format!(
                "{} cannot be cancelled from {}",
                task.id, task.state
            ))
        };
        let cancel_confirm = if cancel.ready {
            format!("Cancels {} ({}): {}", task.id, task.state, task.title)
        } else {
            String::new()
        };
        TaskOffers {
            claim,
            release,
            unblock,
            to_review,
            done,
            cancel,
            cancel_confirm,
        }
    }
}

/// One line of the Friction list: a host's header, its error, or one of its records
/// (indices into [`FleetPanelData::friction`] and the host's entries).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrictionDisplayItem {
    HostHeader(usize),
    HostError(usize),
    Entry(usize, usize),
}

/// The sessions whose id, host, agent, project, title or harness has `filter` in it (any
/// case), in the order read.
pub fn filter_sessions(sessions: &[FleetSessionRow], filter: &str) -> Vec<usize> {
    let needle = filter.trim().to_ascii_lowercase();
    sessions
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
        .collect()
}

/// The friction list: each host's header, its error, then its records with `filter` in their
/// summary, kind or number: the open first, the most voted first, then by number.
pub fn filter_sort_friction(
    friction: &[FleetFrictionHost],
    filter: &str,
) -> Vec<FrictionDisplayItem> {
    let needle = filter.trim().to_ascii_lowercase();
    let mut items = Vec::new();
    for (hi, host) in friction.iter().enumerate() {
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
    items
}

/// The commands whose command line, host, agent or error has `filter` in it (any case).
pub fn filter_history(history: &[FleetHistoryRow], filter: &str) -> Vec<usize> {
    let needle = filter.trim().to_ascii_lowercase();
    history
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
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(id: &str, state: &str, owner: &str) -> FleetTask {
        FleetTask {
            id: id.to_string(),
            title: format!("Task {id}"),
            state: state.to_string(),
            priority: 2,
            owner: owner.to_string(),
            source: "glyph3d-rs".to_string(),
            ..FleetTask::default()
        }
    }

    fn decision(id: &str, item_id: &str, status: &str, blocking: bool) -> FleetDecision {
        FleetDecision {
            id: id.to_string(),
            item_id: item_id.to_string(),
            kind: "design".to_string(),
            blocking,
            question: format!("Question {id}?"),
            status: status.to_string(),
        }
    }

    #[test]
    fn fleet_tab_parses_all_seven_tabs_and_identifies_work_tabs() {
        for tab in FleetTab::ALL {
            assert_eq!(FleetTab::parse(tab.as_str()), Some(tab));
            assert_eq!(FleetTab::parse(&tab.as_str().to_uppercase()), Some(tab));
        }
        assert_eq!(FleetTab::parse("agents"), None);
        assert_eq!(FleetTab::parse(""), None);

        assert!(FleetTab::Tasks.shows_work());
        assert!(FleetTab::Decisions.shows_work());
        assert!(!FleetTab::Sessions.shows_work());
        assert!(!FleetTab::Friction.shows_work());
        assert!(!FleetTab::History.shows_work());
        assert!(!FleetTab::Data.shows_work());
        assert!(!FleetTab::Usage.shows_work());
    }

    #[test]
    fn open_tasks_and_open_tasks_by_owner_filter_exact_open_states_and_group_by_owner() {
        let work = FleetWork {
            tasks_host: "hub".to_string(),
            tasks: vec![
                task("t1", "open", "lead@host-a"),
                task("t2", "in_progress", "lead@host-a"),
                task("t3", "review", "wall-ui@host-a"),
                task("t4", "green", "wall-ui@host-a"),
                task("t5", "blocked", ""),
                task("t6", "landed", "lead@host-a"),
                task("t7", "installed", "lead@host-a"),
                task("t8", "done", "wall-ui@host-a"),
                task("t9", "cancelled", "wall-ui@host-a"),
            ],
            decisions: vec![
                decision("d1", "t5", "open", true),
                decision("d2", "", "answered", false),
                decision("d3", "t3", "open", false),
            ],
            known: true,
            stale: false,
        };

        let open_ids: Vec<&str> = work
            .open_tasks()
            .into_iter()
            .map(|t| t.id.as_str())
            .collect();
        assert_eq!(open_ids, vec!["t1", "t2", "t3", "t4", "t5"]);

        let by_owner = work.open_tasks_by_owner();
        let owner_ids: BTreeMap<&str, Vec<&str>> = by_owner
            .into_iter()
            .map(|(k, v)| (k, v.into_iter().map(|t| t.id.as_str()).collect()))
            .collect();
        assert_eq!(
            owner_ids,
            BTreeMap::from([
                ("lead@host-a", vec!["t1", "t2"]),
                ("wall-ui@host-a", vec!["t3", "t4"]),
            ])
        );

        let dec_ids: Vec<&str> = work
            .open_decisions()
            .into_iter()
            .map(|d| d.id.as_str())
            .collect();
        assert_eq!(dec_ids, vec!["d1", "d3"]);
    }
}
