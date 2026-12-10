//! Pure logic, text sanitization, filtering/sorting, and usage grouping for the Fleet panel (no `egui`).

use wall_core::fleet::{
    FleetDecision, FleetPanelData, FleetTab, FleetTask, FleetUsageLine, FleetWork,
};

/// The height of a one-line Fleet list row; a row whose text wraps is taller.
pub(super) const LIST_ROW_H: f32 = 28.0;

pub(super) use crate::panels::text::{clean_line, clean_text};

/// The narrowest a Usage card gets before the grid drops a column.
pub(super) const USAGE_CARD_MIN_W: f32 = 240.0;

pub(super) const ALL_TABS: &[FleetTab] = &[
    FleetTab::Tasks,
    FleetTab::Decisions,
    FleetTab::Sessions,
    FleetTab::Friction,
    FleetTab::Practice,
    FleetTab::History,
    FleetTab::Data,
    FleetTab::Usage,
];

pub use wall_core::fleet::DECIDE_ANSWER_PERSON_NOTE;

/// Item identity that a [`PendingConfirm`] belongs to; when that item leaves the open set or
/// selection/tab changes, the confirmation is dropped automatically.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfirmItemKey {
    Task(String),
    Decision(String),
    Session(String),
    Friction {
        host: String,
        id: i64,
    },
    /// `edit:<path>` (the open draft) or `proposal:<id>`.
    Practice(String),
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

/// The open folds of the record whose fold keys start with `prefix` (part of the record's
/// row key: an opened fold changes its card's height).
pub(super) fn folds_of<'a>(
    open: &'a std::collections::BTreeSet<String>,
    prefix: &str,
) -> Vec<&'a String> {
    open.range(prefix.to_string()..)
        .take_while(|k| k.starts_with(prefix))
        .collect()
}

pub(super) use wall_core::fleet::quote_verb_arg;

pub(super) fn tab_label(tab: FleetTab) -> &'static str {
    match tab {
        FleetTab::Tasks => "Tasks",
        FleetTab::Decisions => "Decisions",
        FleetTab::Sessions => "Sessions",
        FleetTab::Friction => "Friction",
        FleetTab::Practice => "Practice",
        FleetTab::History => "History",
        FleetTab::Data => "Data",
        FleetTab::Usage => "Usage",
    }
}

pub(super) use wall_core::fleet::{
    filter_history, filter_sessions, filter_sort_decisions, filter_sort_friction,
    filter_sort_tasks, FrictionDisplayItem,
};

pub(super) fn confirm_still_valid(
    confirm: &PendingConfirm,
    active_tab: FleetTab,
    selected: Option<&str>,
    work: &FleetWork,
    data: &FleetPanelData,
    practice_ui: &super::practice::PracticeUiState,
    now_ms: f64,
) -> bool {
    if confirm.tab != active_tab {
        return false;
    }
    match &confirm.item_key {
        ConfirmItemKey::Task(id) => {
            if let Some(sel) = selected {
                if sel != id {
                    return false;
                }
            }
            work.tasks
                .iter()
                .find(|t| t.id == *id)
                .is_some_and(FleetTask::is_open)
        }
        ConfirmItemKey::Decision(id) => {
            if let Some(sel) = selected {
                if sel != id {
                    return false;
                }
            }
            work.decisions
                .iter()
                .find(|d| d.id == *id)
                .is_some_and(FleetDecision::is_open)
        }
        ConfirmItemKey::Session(key) => data
            .sessions
            .iter()
            .any(|s| s.local && !s.untracked && s.key() == *key),
        ConfirmItemKey::Friction { host, id } => data.friction.iter().any(|h| {
            h.local && h.host == *host && h.entries.iter().any(|e| e.id == *id && e.is_open())
        }),
        ConfirmItemKey::Practice(key) => {
            super::practice::practice_confirm_valid(data.practice.as_ref(), practice_ui, key)
        }
        ConfirmItemKey::Prune(_) => !confirm.expires_at_ms.is_some_and(|exp| now_ms >= exp),
    }
}

/// One host's section of the Usage tab: its header line, the lines before its
/// first heading, and one source per heading.
#[derive(Debug, PartialEq)]
pub(super) struct UsageHost<'a> {
    /// The header line's index in the tab's lines (its widget id).
    pub(super) idx: usize,
    pub(super) name: &'a str,
    pub(super) note: &'a str,
    pub(super) warn: bool,
    pub(super) reachable: bool,
    /// Made up for lines before any host header: it has no header row.
    pub(super) headless: bool,
    pub(super) loose: Vec<&'a FleetUsageLine>,
    pub(super) sources: Vec<UsageSource<'a>>,
}

/// One heading of a host's usage (a provider and plan), and its lines.
#[derive(Debug, PartialEq)]
pub(super) struct UsageSource<'a> {
    pub(super) title: &'a str,
    pub(super) summary: &'a str,
    pub(super) lines: Vec<&'a FleetUsageLine>,
}

/// The Usage tab's flat lines, grouped into hosts and their sources (a line
/// before any host header goes to a headless host).
pub(super) fn group_usage(lines: &[FleetUsageLine]) -> Vec<UsageHost<'_>> {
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

/// The key a host's fold is kept under in `collapsed_hosts`: the made-up
/// headless host and a real host named "" fold apart.
pub(super) fn usage_fold_key(host: &UsageHost<'_>) -> String {
    if host.headless {
        "usage-headless".to_string()
    } else {
        format!("usage:{}", host.name)
    }
}

/// The title of the card for a host's lines before its first heading: "notes"
/// when that is all they are, else "general".
pub(super) fn loose_card_title(lines: &[&FleetUsageLine]) -> &'static str {
    if lines
        .iter()
        .all(|l| matches!(l, FleetUsageLine::Note { .. }))
    {
        "notes"
    } else {
        "general"
    }
}
