//! Plain-data fleet work types shared across the wall's docked Fleet panel (`t8`)
//! and canvas team chips (`t9`), with zero `rmuxai` dependencies in `wall-core`.
//!
//! Projected by `crates/wall-agents/src/projection.rs` from `agent-manager-core`'s `tasks`
//! slice and carried on [`crate::bus::AgentsSnapshot::work`]. Task states follow the work
//! store's schema v3: `open`, `active`, `blocked`, `done`, `cancelled`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Tabs of the docked Fleet panel (`wall.fleet.open <tab> [id]`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FleetTab {
    /// (`decisions`, a tab until the work store's schema v3 removed decisions, reads back
    /// as this one from a store saved before.)
    #[default]
    #[serde(alias = "decisions")]
    Tasks,
    Sessions,
    Friction,
    Practice,
    History,
    Data,
    Usage,
}

impl FleetTab {
    /// Every tab in display order.
    pub const ALL: [FleetTab; 7] = [
        FleetTab::Tasks,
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
            Self::Sessions => "sessions",
            Self::Friction => "friction",
            Self::Practice => "practice",
            Self::History => "history",
            Self::Data => "data",
            Self::Usage => "usage",
        }
    }

    /// Whether this tab displays fleet work (the `tasks` slice).
    pub const fn shows_work(self) -> bool {
        matches!(self, Self::Tasks)
    }
}

/// Docked Fleet panel state held in [`crate::wall::Wall`] (`wall.fleet.open <tab> [id]`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetPanelState {
    pub open: bool,
    pub tab: FleetTab,
    /// Selected task or item id when opened with `[id]`.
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
    pub updated_at: String,
}

impl FleetTask {
    /// Whether this task is still open: anything but `done` and `cancelled` (`open`,
    /// `active`, `blocked`).
    pub fn is_open(&self) -> bool {
        !matches!(self.state.as_str(), "done" | "cancelled")
    }
}

/// Fleet tasks carried on [`crate::bus::AgentsSnapshot::work`] (reports live in the
/// Friction tab, not here).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetWork {
    #[serde(default)]
    pub tasks_host: String,
    #[serde(default)]
    pub tasks: Vec<FleetTask>,
    /// `false` until the first tasks slice read completes.
    #[serde(default)]
    pub known: bool,
    /// `true` when the last tasks read failed or the feed is down/idle.
    #[serde(default)]
    pub stale: bool,
}

impl FleetWork {
    /// Every task still open (`open`, `active`, `blocked`).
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
}

// ── Ordering and filtering tasks (both layouts list them so) ──

/// Quote a single argument for fleet verb lines (`wall_core::router::tokenize_whitespace_line`) and
/// human-readable previews; keeps its own contract (distinct from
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

/// How a task's state ranks in a list: blocked first, then active, open, done, cancelled
/// (the order `agent_manager_core::tasks::state_rank` lists them).
pub fn task_state_rank(state: &str) -> u8 {
    match state {
        "blocked" => 0,
        "active" => 1,
        "open" => 2,
        "done" => 3,
        "cancelled" => 4,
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

// ── Offers & rich per-tab Fleet panel data (plain data, zero rmuxai types) ──

/// Whether an action offered for an agent or a task is ready to run or disabled with why.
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

/// Action offers for one task row (projected from `agent_manager_core::commands::task_offers`,
/// with `done` and `cancel` from `task_update_state`).
///
/// `done` and `cancel` close the task and need a resolution (what changed, and the rev or
/// file): ready here means ready once a person writes one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskOffers {
    pub claim: OfferState,
    pub release: OfferState,
    pub unblock: OfferState,
    /// `done` / `cancelled` → `open`.
    pub reopen: OfferState,
    pub done: OfferState,
    pub cancel: OfferState,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cancel_confirm: String,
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
    /// The revision `agent run --task` last passed its check at (the `check` badge).
    #[serde(default)]
    pub check_rev: String,
    /// The revision it landed at (the `landed` badge).
    #[serde(default)]
    pub landed_rev: String,
    /// How it closed (`done` / `cancelled` carry one).
    #[serde(default)]
    pub resolution: String,
    /// `commit`, `note`, `action`, `wontfix` or `duplicate`, when it closed with one.
    #[serde(default)]
    pub outcome: String,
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
    /// The hub report backing it (`<hub>-t<n>`): what resolving closes over `OP_TASKS`.
    pub item_id: String,
    pub kind: String,
    pub status: String,
    pub summary: String,
    pub detail: String,
    pub filed_by: String,
    pub created_at: String,
    pub age: String,
    pub votes: i64,
    pub resolution: String,
}

impl FleetFrictionRow {
    /// Open unless resolved, won't-fix or a duplicate (`agent_manager_core::friction::is_open`).
    pub fn is_open(&self) -> bool {
        !matches!(self.status.as_str(), "resolved" | "wontfix" | "duplicate")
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
    pub tasks_error: String,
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
    /// manager-projected offers (used by headless panel tests without `rmuxai`), following
    /// the schema v3 state machine of `agent_manager_core::commands::task_update_state`.
    pub fn fallback_task_offers(task: &FleetTask) -> TaskOffers {
        let terminal = !task.is_open();
        let claim = if task.state == "open" {
            OfferState::ready()
        } else {
            OfferState::off(format!(
                "{} is {}: only open tasks can be claimed",
                task.id, task.state
            ))
        };
        let release = if terminal {
            OfferState::off(format!("{} is already {}", task.id, task.state))
        } else if task.owner.is_empty() {
            OfferState::off(format!("{} has no owner to release", task.id))
        } else {
            OfferState::ready()
        };
        let unblock = if task.state == "blocked" {
            OfferState::ready()
        } else {
            OfferState::off(format!("{} is {}, not blocked", task.id, task.state))
        };
        let reopen = if terminal {
            OfferState::ready()
        } else {
            OfferState::off(format!(
                "{} is {}: only closed tasks can be reopened",
                task.id, task.state
            ))
        };
        let close = || {
            if terminal {
                OfferState::off(format!("{} is already {}", task.id, task.state))
            } else {
                OfferState::ready()
            }
        };
        let (done, cancel) = (close(), close());
        let cancel_confirm = if cancel.ready {
            format!("Cancels {} ({}): {}", task.id, task.state, task.title)
        } else {
            String::new()
        };
        TaskOffers {
            claim,
            release,
            unblock,
            reopen,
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
                    || r.item_id.to_ascii_lowercase().contains(&needle)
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

    #[test]
    fn fleet_tab_parses_every_tab_and_identifies_work_tabs() {
        for tab in FleetTab::ALL {
            assert_eq!(FleetTab::parse(tab.as_str()), Some(tab));
            assert_eq!(FleetTab::parse(&tab.as_str().to_uppercase()), Some(tab));
        }
        assert_eq!(FleetTab::parse("agents"), None);
        assert_eq!(FleetTab::parse(""), None);

        assert!(FleetTab::Tasks.shows_work());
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
                task("t2", "active", "lead@host-a"),
                task("t3", "active", "wall-ui@host-a"),
                task("t4", "blocked", "wall-ui@host-a"),
                task("t5", "blocked", ""),
                task("t8", "done", "wall-ui@host-a"),
                task("t9", "cancelled", "wall-ui@host-a"),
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
    }

    #[test]
    fn fallback_offers_follow_the_v3_state_machine() {
        let offers = |state: &str| FleetPanelData::fallback_task_offers(&task("t1", state, "a@h"));
        let open = offers("open");
        assert!(open.claim.ready && open.done.ready && open.cancel.ready && !open.reopen.ready);
        let active = offers("active");
        assert!(!active.claim.ready && active.release.ready && active.done.ready);
        let blocked = offers("blocked");
        assert!(blocked.unblock.ready && blocked.done.ready && !blocked.claim.ready);
        for closed in ["done", "cancelled"] {
            let o = offers(closed);
            assert!(o.reopen.ready && !o.done.ready && !o.cancel.ready && !o.release.ready);
        }
        assert!(task_state_rank("blocked") < task_state_rank("active"));
        assert!(task_state_rank("active") < task_state_rank("open"));
    }
}
