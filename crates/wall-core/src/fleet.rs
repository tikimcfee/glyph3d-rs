//! Plain-data fleet work types shared across the wall's docked Fleet panel (`t8`)
//! and canvas team chips (`t9`), with zero `rmuxai` dependencies in `wall-core`.
//!
//! Projected by `native/src/wall/agents.rs` from `agent-manager-core`'s `tasks`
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
    History,
    Data,
    Usage,
}

impl FleetTab {
    /// Every tab in display order.
    pub const ALL: [FleetTab; 7] = [
        FleetTab::Tasks,
        FleetTab::Decisions,
        FleetTab::Sessions,
        FleetTab::Friction,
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
    /// Linked task id (e.g. `"monolith1-t8"`), or `""`.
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
            tasks_host: "monolith1".to_string(),
            tasks: vec![
                task("t1", "open", "m2-lead@IL-Air-M2"),
                task("t2", "in_progress", "m2-lead@IL-Air-M2"),
                task("t3", "review", "wall-ui@IL-Air-M2"),
                task("t4", "green", "wall-ui@IL-Air-M2"),
                task("t5", "blocked", ""),
                task("t6", "landed", "m2-lead@IL-Air-M2"),
                task("t7", "installed", "m2-lead@IL-Air-M2"),
                task("t8", "done", "wall-ui@IL-Air-M2"),
                task("t9", "cancelled", "wall-ui@IL-Air-M2"),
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
                ("m2-lead@IL-Air-M2", vec!["t1", "t2"]),
                ("wall-ui@IL-Air-M2", vec!["t3", "t4"]),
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
