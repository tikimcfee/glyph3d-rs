//! The wall's shell as UI-kit views (`ui_kit`): which view the activity bar has open, the
//! Agents and Terminals lists, an agent's detail page, and the status bar, built from the
//! wall's state. Pure: a backend draws the [`Shell`] and runs the verbs its clicks report.
//!
//! The shell replaces the top bar and the sidebar while the `uiShell` setting is on
//! (the design call of 2026-12-09: an activity bar with one side panel, ranked lists with a "needs you"
//! sort, drill-down details, a status bar; the top bar's actions in the palette and the
//! status bar's click menus).

use std::collections::{BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use ui_kit::{
    Action, ActivityBar, ActivityItem, Badge, Block, Choice, Detail, Fact, Icon, Intent, ListView,
    MenuEntry, Panel, PanelBody, Row, SearchField, Section, Shell, StatusBar, StatusItem, Tone,
    Toolbar,
};

use crate::desktop_view::{DesktopView, DesktopsView};
use crate::fleet::{FleetPanelData, FleetTab, FleetWork};
use crate::sidebar::{bus_hosts, resolve_agent_on_wall, AgentStatus, BusAgent, BusSnapshot};

mod ops;
mod practice;
mod usage;
mod work;

pub use practice::{PracticeCmd, PracticeDrafts, ProposeDraft};

/// A view the activity bar opens in the side panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShellView {
    /// What is on the wall, by group: an agent's terminal as its agent, a shell as a shell.
    #[serde(alias = "terminals")]
    Wall,
    /// The fleet's agents that are not on the wall, to attach.
    Agents,
    /// The fleet's tasks, by state.
    Tasks,
    /// The decisions asked of a person.
    Decisions,
    /// The agents' sessions, by host.
    Sessions,
    /// The friction agents filed about their tools.
    Friction,
    /// The practice store: its files, proposals and changes.
    Practice,
    /// The commands agents ran.
    History,
    /// What the fleet keeps on disk.
    Data,
    /// The harnesses' quotas and spend.
    Usage,
}

impl ShellView {
    /// Every view, in the activity bar's order.
    pub const ALL: [Self; 10] = [
        Self::Wall,
        Self::Agents,
        Self::Tasks,
        Self::Decisions,
        Self::Sessions,
        Self::Friction,
        Self::Practice,
        Self::History,
        Self::Data,
        Self::Usage,
    ];

    pub fn parse(word: &str) -> Option<Self> {
        if word == "terminals" {
            return Some(Self::Wall);
        }
        Self::ALL.into_iter().find(|v| v.as_str() == word)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Wall => "wall",
            Self::Agents => "agents",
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

    /// The view's title.
    pub const fn title(self) -> &'static str {
        match self {
            Self::Wall => "Wall",
            Self::Agents => "Agents",
            Self::Tasks => "Tasks",
            Self::Decisions => "Decisions",
            Self::Sessions => "Sessions",
            Self::Friction => "Friction",
            Self::Practice => "Practice",
            Self::History => "History",
            Self::Data => "Data",
            Self::Usage => "Usage",
        }
    }

    const fn icon(self) -> Icon {
        match self {
            Self::Wall => Icon::Wall,
            Self::Agents => Icon::Agents,
            Self::Tasks => Icon::Tasks,
            Self::Decisions => Icon::Decisions,
            Self::Sessions => Icon::Sessions,
            Self::Friction => Icon::Friction,
            Self::Practice => Icon::Practice,
            Self::History => Icon::History,
            Self::Data => Icon::Data,
            Self::Usage => Icon::Usage,
        }
    }

    /// The fleet tab whose data the view shows, which the agents feed reads while it is open.
    pub const fn fleet_tab(self) -> Option<FleetTab> {
        match self {
            Self::Wall | Self::Agents => None,
            Self::Tasks => Some(FleetTab::Tasks),
            Self::Decisions => Some(FleetTab::Decisions),
            Self::Sessions => Some(FleetTab::Sessions),
            Self::Friction => Some(FleetTab::Friction),
            Self::Practice => Some(FleetTab::Practice),
            Self::History => Some(FleetTab::History),
            Self::Data => Some(FleetTab::Data),
            Self::Usage => Some(FleetTab::Usage),
        }
    }

    /// Whether its detail pages are agents' (the Wall's and the Agents' lists list agents).
    const fn lists_agents(self) -> bool {
        matches!(self, Self::Wall | Self::Agents)
    }
}

pub use ui_kit::{PANEL_MAX_WIDTH, PANEL_MIN_WIDTH};

/// What a dialog asks a person to confirm.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Confirm {
    /// Cleaning up an agent (its `name` or `name@host`).
    Cleanup(String),
    /// Cancelling a task.
    Cancel(String),
    /// Staging the drafted answer to a decision in a terminal.
    Answer(String),
    /// Untracking a session (`<host>/<harness>:<id>`, as its detail page is named).
    Untrack(String),
    /// Resolving a friction record linked across hosts (`<host>/<number>`), with the note.
    Resolve(String),
    /// Pruning this host's agent data older than so many days, as the dry run showed.
    Prune(u32),
    /// Saving the edit of a practice file (its path).
    PracticeSave(String),
    /// Accepting a practice proposal (its id), with the note written on it.
    PracticeAccept(i64),
    /// Declining a practice proposal (its id), with the note written on it.
    PracticeDecline(i64),
}

/// A note a person writes for one item (a friction record's resolution), kept by the wall
/// while they write it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NoteDraft {
    /// The item, as its detail page is named.
    pub item: String,
    /// Verbatim, as typed.
    pub text: String,
}

impl NoteDraft {
    /// The note's text when it is for `item`, else empty.
    pub fn of(&self, item: &str) -> &str {
        if self.item == item {
            &self.text
        } else {
            ""
        }
    }
}

/// A person's answer to a decision, while they write it: kept by the wall, so it survives
/// the panel closing and a redraw, and the dialog stages exactly what they wrote.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AnswerDraft {
    pub decision: String,
    /// The chosen option's key, or empty.
    pub option: String,
    /// Verbatim, as typed.
    pub text: String,
}

impl AnswerDraft {
    /// This draft when it answers `decision`, else an empty one.
    fn of(&self, decision: &str) -> Self {
        if self.decision == decision {
            self.clone()
        } else {
            Self {
                decision: decision.to_owned(),
                ..Self::default()
            }
        }
    }
}

/// How the Agents view orders its rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentSort {
    /// What needs a person (a prompt, an error) first, in a section of its own.
    #[default]
    Attention,
    /// By host, then name, whatever their state.
    Order,
}

/// What the shell shows: the open view, the item whose detail page is open, the sort, the
/// folded sections, the filter, a dialog, and a decision's answer as it is written.
///
/// The wall's store keeps it (`shell`), so the panel opens as it was left. What a person is
/// in the middle of (the filter, a dialog, a draft) is not kept: it would come back stale.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ShellState {
    pub view: Option<ShellView>,
    /// The item whose detail page is open in the view: an agent (its `name` or `name@host`)
    /// in the Wall's and the Agents', a task's or a decision's id in theirs.
    pub detail: Option<String>,
    pub sort: AgentSort,
    pub folded: BTreeSet<String>,
    #[serde(skip)]
    pub filter: String,
    /// What waits on a person's yes (a dialog).
    #[serde(skip)]
    pub confirm: Option<Confirm>,
    /// The activity bar shows each view's name beside its icon.
    pub rail_wide: bool,
    /// Tasks and Decisions list the closed and answered too.
    pub show_closed: bool,
    #[serde(skip)]
    pub answer: AnswerDraft,
    #[serde(skip)]
    pub note: NoteDraft,
    /// A practice file's edit and a proposal, as they are written.
    #[serde(skip)]
    pub practice: PracticeDrafts,
    /// The side panel's width in px, as a person dragged it; `None`: the theme's.
    pub width: Option<u32>,
}

impl ShellState {
    /// The state with what is not kept left out (the store compares it to save only a change
    /// to what it keeps).
    pub fn kept(&self) -> Self {
        Self {
            filter: String::new(),
            confirm: None,
            answer: AnswerDraft::default(),
            note: NoteDraft::default(),
            practice: PracticeDrafts::default(),
            ..self.clone()
        }
    }
}

/// A change to what the shell shows (the `wall.view*` verbs).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShellCmd {
    Open(ShellView),
    Close,
    /// Open `view`, or close the panel when it already shows it (a click on the activity bar).
    Toggle(ShellView),
    /// Open an agent's detail page (its `name` or `name@host`).
    Agent(String),
    /// Open a task's or a decision's detail page, in its view.
    Item(ShellView, String),
    /// Back from a detail page to its list.
    Back,
    Sort(AgentSort),
    /// Fold or unfold a section.
    Fold(String),
    Filter(String),
    /// List the closed tasks and answered decisions too (`true`), or only the open.
    ShowClosed(bool),
    /// Ask a person to confirm something (a dialog).
    Confirm(Confirm),
    /// Choose an option for a decision's answer, or unchoose it when it is the chosen one.
    AnswerOption {
        decision: String,
        key: String,
    },
    /// The answer's text, as typed.
    AnswerText {
        decision: String,
        text: String,
    },
    /// The note for an item, as typed.
    Note {
        item: String,
        text: String,
    },
    /// A change to the Practice view's drafts (a file's edit, a proposal).
    Practice(PracticeCmd),
    /// Close the dialog.
    Dismiss,
    /// Widen the activity bar to icons and names (`Some(true)`), narrow it to icons
    /// (`Some(false)`), or toggle it.
    Rail(Option<bool>),
    /// The side panel's width in px (within [`PANEL_MIN_WIDTH`]..=[`PANEL_MAX_WIDTH`]), or
    /// the theme's (`None`).
    Width(Option<u32>),
}

impl ShellState {
    /// Apply `cmd`. A view change leaves its detail page and filter behind.
    pub fn apply(&mut self, cmd: ShellCmd) {
        match cmd {
            ShellCmd::Open(view) => {
                if self.view != Some(view) {
                    self.detail = None;
                    self.filter.clear();
                }
                self.view = Some(view);
            }
            ShellCmd::Close => {
                self.view = None;
                self.detail = None;
            }
            ShellCmd::Toggle(view) => {
                if self.view == Some(view) {
                    self.apply(ShellCmd::Close);
                } else {
                    self.apply(ShellCmd::Open(view));
                }
            }
            // The detail page opens in the view it was asked from (the Wall's agents and the
            // Agents' alike), in the Wall's from any other.
            ShellCmd::Agent(target) => {
                let view = self.view.filter(|v| v.lists_agents());
                self.apply(ShellCmd::Open(view.unwrap_or(ShellView::Wall)));
                self.detail = Some(target);
            }
            ShellCmd::Item(view, id) => {
                self.apply(ShellCmd::Open(view));
                self.detail = Some(id);
            }
            ShellCmd::Back => self.detail = None,
            ShellCmd::Sort(sort) => self.sort = sort,
            ShellCmd::Fold(section) => {
                if !self.folded.remove(&section) {
                    self.folded.insert(section);
                }
            }
            ShellCmd::Filter(text) => self.filter = text,
            ShellCmd::ShowClosed(on) => self.show_closed = on,
            ShellCmd::Confirm(what) => self.confirm = Some(what),
            ShellCmd::Dismiss => self.confirm = None,
            ShellCmd::Rail(wide) => self.rail_wide = wide.unwrap_or(!self.rail_wide),
            ShellCmd::Width(width) => {
                self.width = width.map(|w| w.clamp(PANEL_MIN_WIDTH, PANEL_MAX_WIDTH));
            }
            ShellCmd::AnswerOption { decision, key } => {
                let mut draft = self.answer.of(&decision);
                draft.option = if draft.option == key {
                    String::new()
                } else {
                    key
                };
                self.answer = draft;
            }
            ShellCmd::Note { item, text } => self.note = NoteDraft { item, text },
            ShellCmd::Practice(cmd) => self.practice.apply(cmd),
            ShellCmd::AnswerText { decision, text } => {
                let mut draft = self.answer.of(&decision);
                draft.text = text;
                self.answer = draft;
            }
        }
    }
}

/// A terminal as the shell lists it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShellTerminal {
    pub id: String,
    pub name: String,
    pub group: Option<String>,
    pub hidden: bool,
    pub attached: Option<String>,
}

/// Everything the shell is built from.
#[derive(Clone, Debug)]
pub struct ShellInput<'a> {
    pub state: &'a ShellState,
    pub bus: &'a BusSnapshot,
    pub terminals: &'a [ShellTerminal],
    pub groups: &'a HashMap<String, String>,
    /// Read-only desktop layout view (`Wall::desktops_view`) for the Wall list; when
    /// `None`, falls back to grouping terminals by `ShellTerminal::group`.
    pub desktops: Option<&'a DesktopsView>,
    pub focused: Option<&'a str>,
    /// The termd status mark, its tone and text (`status::chip_look`).
    pub termd: (Tone, String),
    /// The live/compiled switch and the restart beside it.
    pub mode: Option<crate::run_mode::ModeButton>,
    pub restart: Option<crate::run_mode::ModeButton>,
    pub open_tasks: Option<usize>,
    pub open_decisions: Option<usize>,
    /// The fleet's tasks and decisions, once read.
    pub work: Option<&'a FleetWork>,
    /// Their details (bodies, notes, offers, options), as far as read.
    pub work_data: &'a FleetPanelData,
    pub settings_open: bool,
    pub help_open: bool,
}

fn verb<const N: usize>(parts: [&str; N]) -> Intent {
    Intent::verb(parts)
}

/// The tone a status is drawn in.
pub const fn status_tone(status: AgentStatus) -> Tone {
    match status {
        AgentStatus::Waiting => Tone::Warn,
        AgentStatus::Error => Tone::Error,
        AgentStatus::Processing => Tone::Info,
        AgentStatus::Offline => Tone::Neutral,
        AgentStatus::Idle | AgentStatus::Unknown | AgentStatus::Ended => Tone::Idle,
    }
}

const fn needs_you(status: AgentStatus) -> bool {
    matches!(status, AgentStatus::Waiting | AgentStatus::Error)
}

/// A model's short name: `claude-opus-5-5` → `opus 5.5`, `gemini-4-neon` → `gemini neon`.
pub fn short_model(model: &str) -> String {
    let m = model.strip_prefix("claude-").unwrap_or(model);
    let parts: Vec<&str> = m.split('-').collect();
    let (words, nums): (Vec<&str>, Vec<&str>) = parts
        .iter()
        .partition(|p| !p.chars().all(|c| c.is_ascii_digit()));
    if words.is_empty() {
        return model.to_owned();
    }
    if m.starts_with("gemini") {
        return words.join(" ");
    }
    if nums.is_empty() {
        words.join(" ")
    } else {
        format!("{} {}", words.join(" "), nums.join("."))
    }
}

/// One host's agents, each with the terminal on the wall that shows it.
type HostAgents = (String, Vec<(BusAgent, Option<String>)>);

/// The agents the bus lists, by host.
fn agents_on_wall(bus: &BusSnapshot, terminals: &[ShellTerminal]) -> Vec<HostAgents> {
    let attached: HashMap<&str, &str> = terminals
        .iter()
        .filter_map(|t| t.attached.as_deref().map(|a| (a, t.id.as_str())))
        .collect();
    let ids: HashSet<&str> = terminals.iter().map(|t| t.id.as_str()).collect();
    bus_hosts(bus)
        .into_iter()
        .enumerate()
        .map(|(i, h)| {
            let label = if h.host.is_empty() {
                "this host".to_owned()
            } else {
                h.host.clone()
            };
            let agents = h
                .agents
                .into_iter()
                .map(|a| {
                    let on = resolve_agent_on_wall(&a, i, &attached, &ids);
                    (a, on)
                })
                .collect();
            (label, agents)
        })
        .collect()
}

fn approve_deny(agent: &BusAgent) -> Vec<Action> {
    let respond = |what: &str| {
        let mut v = vec![format!("wall.agent.{what}"), agent.target.clone()];
        if !agent.tool.is_empty() {
            v.push("--expect".to_owned());
            v.push(agent.tool.clone());
        }
        Intent(v)
    };
    // Never an unguarded answer: without the tool it waits on, there is nothing to expect.
    if agent.status != AgentStatus::Waiting || agent.tool.is_empty() {
        return Vec::new();
    }
    vec![
        Action::new("approve", "Approve", respond("approve"))
            .icon(Icon::Check)
            .tone(Tone::Ok),
        Action::new("deny", "Deny", respond("deny"))
            .icon(Icon::Cross)
            .tone(Tone::Error),
    ]
}

fn show_action(agent: &BusAgent, on_wall: Option<&str>) -> Action {
    match on_wall {
        Some(id) => {
            Action::new("reveal", "Show on wall", verb(["wall.reveal", id])).icon(Icon::Reveal)
        }
        None => {
            Action::new("attach", "Attach", verb(["wall.attach", &agent.target])).icon(Icon::Attach)
        }
    }
}

fn agent_row(agent: &BusAgent, on_wall: Option<&str>) -> Row {
    let model = short_model(if agent.model.is_empty() {
        &agent.backend
    } else {
        &agent.model
    });
    let doing = agent.detail.trim();
    let subtitle = match (doing.is_empty(), model.is_empty()) {
        (false, false) => format!("{doing} · {model}"),
        (false, true) => doing.to_owned(),
        (true, _) => model,
    };
    let mut actions = approve_deny(agent);
    actions.push(show_action(agent, on_wall));
    Row {
        id: agent.target.clone(),
        dot: Some(status_tone(agent.status)),
        title: agent.name.clone(),
        subtitle: (!subtitle.is_empty()).then_some(subtitle),
        badge: (agent.status == AgentStatus::Waiting && !agent.tool.is_empty())
            .then(|| Badge::new(agent.tool.clone(), Tone::Warn)),
        meta: (agent.status == AgentStatus::Error).then(|| "error".to_owned()),
        actions,
        open: Some(verb(["wall.view.agent", &agent.target])),
        ..Row::default()
    }
}

fn matches_filter(agent: &BusAgent, filter: &str) -> bool {
    let f = filter.trim().to_lowercase();
    f.is_empty()
        || [
            &agent.name,
            &agent.host,
            &agent.detail,
            &agent.model,
            &agent.cwd,
        ]
        .iter()
        .any(|s| s.to_lowercase().contains(&f))
}

fn section(state: &ShellState, id: &str, title: &str, rows: Vec<Row>) -> Section {
    let folded = state.folded.contains(id);
    Section {
        id: id.to_owned(),
        title: title.to_owned(),
        count: Some(rows.len()),
        collapsed: folded,
        toggle: Some(verb(["wall.view.fold", id])),
        rows,
        empty: None,
    }
}

/// The Agents view: the fleet's agents that no terminal on the wall shows, to attach. The
/// "needs you" section first (when sorted so), then one section a host.
pub fn agents_list(input: &ShellInput<'_>) -> ListView {
    let state = input.state;
    let hosts: Vec<HostAgents> = agents_on_wall(input.bus, input.terminals)
        .into_iter()
        .map(|(host, agents)| {
            (
                host,
                agents.into_iter().filter(|(_, on)| on.is_none()).collect(),
            )
        })
        .collect();
    let mut sections = Vec::new();
    if state.sort == AgentSort::Attention {
        let rows: Vec<Row> = hosts
            .iter()
            .flat_map(|(_, agents)| agents.iter())
            .filter(|(a, _)| needs_you(a.status) && matches_filter(a, &state.filter))
            .map(|(a, on)| agent_row(a, on.as_deref()))
            .collect();
        if !rows.is_empty() {
            sections.push(section(state, "needs-you", "Needs you", rows));
        }
    }
    for (host, agents) in &hosts {
        let mut list: Vec<&(BusAgent, Option<String>)> = agents
            .iter()
            .filter(|(a, _)| matches_filter(a, &state.filter))
            .filter(|(a, _)| state.sort == AgentSort::Order || !needs_you(a.status))
            .collect();
        if state.sort == AgentSort::Order {
            list.sort_by(|x, y| x.0.name.cmp(&y.0.name));
        }
        let rows: Vec<Row> = list
            .into_iter()
            .map(|(a, on)| agent_row(a, on.as_deref()))
            .collect();
        if !rows.is_empty() {
            sections.push(section(state, &format!("host:{host}"), host, rows));
        }
    }
    let empty = if input.bus.agents.is_empty() {
        Some(if input.bus.reason.is_empty() {
            "No agents yet".to_owned()
        } else {
            input.bus.reason.clone()
        })
    } else if state.filter.trim().is_empty() {
        Some("Every agent is on the wall".to_owned())
    } else {
        Some("No agents match".to_owned())
    };
    ListView {
        toolbar: Toolbar {
            search: Some(SearchField {
                id: "agents-filter".to_owned(),
                value: state.filter.clone(),
                placeholder: "Filter agents".to_owned(),
                intent: verb(["wall.view.filter"]),
            }),
            segments: sort_choices(state),
            actions: Vec::new(),
        },
        sections,
        empty,
    }
}

fn sort_choices(state: &ShellState) -> Vec<Choice> {
    vec![
        Choice {
            id: "attention".to_owned(),
            label: "Needs you first".to_owned(),
            on: state.sort == AgentSort::Attention,
            intent: verb(["wall.view.sort", "attention"]),
        },
        Choice {
            id: "order".to_owned(),
            label: "In order".to_owned(),
            on: state.sort == AgentSort::Order,
            intent: verb(["wall.view.sort", "order"]),
        },
    ]
}

/// An agent's detail page, or `None` when the bus no longer lists it.
pub fn agent_detail(input: &ShellInput<'_>, target: &str) -> Option<Detail> {
    let hosts = agents_on_wall(input.bus, input.terminals);
    let (agent, on_wall) = hosts
        .iter()
        .flat_map(|(_, agents)| agents.iter())
        .find(|(a, _)| a.target == target)?;
    let model = if agent.model.is_empty() {
        agent.backend.clone()
    } else {
        agent.model.clone()
    };
    let host = if agent.host.is_empty() {
        "this host"
    } else {
        &agent.host
    };
    let mut blocks = Vec::new();
    if agent.status == AgentStatus::Waiting {
        blocks.push(Block::Callout {
            tone: Tone::Warn,
            title: if agent.tool.is_empty() {
                "Waiting on a prompt".to_owned()
            } else {
                format!("Wants to run {}", agent.tool)
            },
            body: (!agent.detail.is_empty()).then(|| agent.detail.clone()),
            mono: true,
            actions: approve_deny(agent)
                .into_iter()
                .map(|a| if a.id == "approve" { a.primary() } else { a })
                .collect(),
        });
    } else if agent.status == AgentStatus::Error || agent.status == AgentStatus::Ended {
        let mut actions = Vec::new();
        if let Some(offers) = &agent.offers {
            if offers.revive.ready {
                actions.push(
                    Action::new(
                        "revive",
                        "Revive",
                        verb(["wall.agent.revive", &agent.target]),
                    )
                    .primary(),
                );
            }
            if offers.resume.ready {
                actions.push(Action::new(
                    "resume",
                    "Resume",
                    verb(["wall.agent.resume", &agent.target]),
                ));
            }
        }
        blocks.push(Block::Callout {
            tone: status_tone(agent.status),
            title: if agent.status == AgentStatus::Error {
                "Errored".to_owned()
            } else {
                "Ended".to_owned()
            },
            body: (!agent.end_reason.is_empty()).then(|| agent.end_reason.clone()),
            mono: false,
            actions,
        });
    }
    let mut facts = Vec::new();
    if !agent.detail.is_empty() && agent.status != AgentStatus::Waiting {
        facts.push(Fact::new("Doing", agent.detail.clone()));
    }
    if !agent.cwd.is_empty() {
        facts.push(Fact::new("Folder", agent.cwd.clone()).mono());
    }
    facts.push(Fact::new("Host", host));
    if !model.is_empty() {
        facts.push(Fact::new("Model", model.clone()));
    }
    facts.push(Fact {
        link: on_wall.as_ref().map(|id| verb(["wall.reveal", id])),
        ..Fact::new(
            "On the wall",
            on_wall.clone().unwrap_or_else(|| "no".to_owned()),
        )
    });
    blocks.push(Block::Facts(facts));
    let mut actions = vec![show_action(agent, on_wall.as_deref()).primary()];
    if let Some(id) = on_wall {
        actions.push(
            Action::new("view", "Agent View", verb(["wall.agent", id, "toggle"]))
                .icon(Icon::Sessions),
        );
    }
    if agent.offers.as_ref().is_none_or(|o| o.cleanup.ready) {
        // Destructive: it asks first (a dialog), as the menu's hold-to-clean-up does.
        actions.push(
            Action::new(
                "cleanup",
                "Clean up",
                verb(["wall.view.confirm", "cleanup", &agent.target]),
            )
            .icon(Icon::Close)
            .tone(Tone::Error),
        );
    }
    Some(Detail {
        back: Some(verb(["wall.view.back"])),
        title: agent.name.clone(),
        subtitle: Some(
            [agent.backend.as_str(), &short_model(&model), host]
                .iter()
                .filter(|s| !s.is_empty())
                .copied()
                .collect::<Vec<_>>()
                .join(" · "),
        ),
        dot: Some(status_tone(agent.status)),
        badge: Some(Badge::new(
            if agent.status_raw.is_empty() {
                "unknown"
            } else {
                &agent.status_raw
            },
            status_tone(agent.status),
        )),
        actions,
        blocks,
    })
}

fn terminal_pane_row(
    t: &ShellTerminal,
    agent: Option<&BusAgent>,
    focused: Option<&str>,
    inactive_tab: bool,
) -> Row {
    let mut row = match agent {
        Some(a) => agent_row(a, Some(&t.id)),
        None => Row {
            id: t.id.clone(),
            icon: Some(Icon::Terminals),
            title: t.name.clone(),
            subtitle: t.attached.clone(),
            actions: vec![if t.hidden {
                Action::new("show", "Show", verb(["wall.show", &t.id])).icon(Icon::Reveal)
            } else {
                Action::new("hide", "Hide", verb(["wall.hide", &t.id])).icon(Icon::Close)
            }],
            open: Some(verb(["wall.reveal", &t.id])),
            ..Row::default()
        },
    };
    row.selected = focused == Some(t.id.as_str());
    if t.hidden {
        row.meta = Some("hidden".to_owned());
    } else if inactive_tab && row.meta.is_none() {
        row.meta = Some("tab".to_owned());
    }
    row
}

fn desktop_summary_meta(d: &DesktopView) -> Option<String> {
    let cols = d.columns.len();
    let panes = d.pane_count;
    if cols > 1 {
        if panes == cols {
            Some(format!("{cols} cols"))
        } else {
            Some(format!("{cols} cols · {panes}"))
        }
    } else if panes > 1 {
        if d.columns.first().is_some_and(|c| c.tabbed) {
            Some(format!("{panes} tabs"))
        } else {
            Some(format!("{panes} panes"))
        }
    } else {
        None
    }
}

fn desktop_header_row(d: &DesktopView) -> Row {
    Row {
        id: format!("desktop:{}", d.id),
        dot: if d.attention {
            Some(Tone::Warn)
        } else if d.entered {
            Some(Tone::Accent)
        } else {
            None
        },
        icon: Some(Icon::Wall),
        title: d.label.clone(),
        badge: d.entered.then(|| Badge::new("entered", Tone::Accent)),
        meta: desktop_summary_meta(d),
        open: Some(verb(["wall.go", &d.id])),
        selected: d.entered,
        depth: 0,
        ..Row::default()
    }
}

fn wall_list_desktops(
    input: &ShellInput<'_>,
    desktops: &DesktopsView,
    agent_of: &HashMap<String, BusAgent>,
    f: &str,
) -> Vec<Section> {
    let state = input.state;
    let term_by_id: HashMap<&str, &ShellTerminal> =
        input.terminals.iter().map(|t| (t.id.as_str(), t)).collect();
    let mut needs = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut sections = Vec::new();

    let mut emit_row = |sec_id: String, sec_title: String, list: &[DesktopView]| {
        let mut rows = Vec::new();
        let mut desktop_count = 0usize;
        for d in list {
            let desktop_matches = !f.is_empty()
                && (d.label.to_lowercase().contains(f) || d.id.to_lowercase().contains(f));
            let mut kept_panes: Vec<Row> = Vec::new();
            for col in &d.columns {
                for (pane_idx, pid) in col.panes.iter().enumerate() {
                    let Some(&t) = term_by_id.get(pid.as_str()) else {
                        continue;
                    };
                    seen.insert(t.id.as_str());
                    let agent = agent_of.get(&t.id);
                    let shown = f.is_empty()
                        || desktop_matches
                        || t.name.to_lowercase().contains(f)
                        || t.id.to_lowercase().contains(f)
                        || agent.is_some_and(|a| matches_filter(a, f));
                    if !shown {
                        continue;
                    }
                    let row = terminal_pane_row(
                        t,
                        agent,
                        input.focused,
                        col.tabbed && pane_idx != col.active_pane,
                    );
                    if state.sort == AgentSort::Attention
                        && agent.is_some_and(|a| needs_you(a.status))
                    {
                        needs.push(row);
                        continue;
                    }
                    kept_panes.push(row);
                }
            }
            if kept_panes.is_empty() {
                continue;
            }
            desktop_count += 1;
            let flat_single = d.pane_count == 1
                && d.columns.len() <= 1
                && kept_panes.len() == 1
                && (!d.group || d.label == kept_panes[0].title);
            if flat_single {
                let mut row = kept_panes.pop().expect("single kept pane");
                if d.entered {
                    if row.badge.is_none() {
                        row.badge = Some(Badge::new("entered", Tone::Accent));
                    } else if row.meta.is_none() {
                        row.meta = Some("entered".to_owned());
                    }
                }
                rows.push(row);
            } else {
                rows.push(desktop_header_row(d));
                for mut p in kept_panes {
                    p.depth = 1;
                    rows.push(p);
                }
            }
        }
        if !rows.is_empty() {
            let mut sec = section(state, &sec_id, &sec_title, rows);
            sec.count = Some(desktop_count);
            sections.push(sec);
        }
    };

    for r in &desktops.rows {
        emit_row(format!("row:{}", r.id), r.label.clone(), &r.desktops);
    }
    if !desktops.floating.is_empty() {
        let (sec_id, sec_title) = if desktops.rows.is_empty() {
            ("desktops".to_owned(), "Desktops".to_owned())
        } else {
            ("row:floating".to_owned(), "Floating".to_owned())
        };
        emit_row(sec_id, sec_title, &desktops.floating);
    }

    let mut hidden_rows = Vec::new();
    for t in input.terminals {
        if seen.contains(t.id.as_str()) {
            continue;
        }
        let agent = agent_of.get(&t.id);
        let shown = f.is_empty()
            || t.name.to_lowercase().contains(f)
            || t.id.to_lowercase().contains(f)
            || agent.is_some_and(|a| matches_filter(a, f));
        if !shown {
            continue;
        }
        let row = terminal_pane_row(t, agent, input.focused, false);
        if state.sort == AgentSort::Attention && agent.is_some_and(|a| needs_you(a.status)) {
            needs.push(row);
        } else {
            hidden_rows.push(row);
        }
    }
    if !hidden_rows.is_empty() {
        sections.push(section(state, "hidden", "Hidden", hidden_rows));
    }

    if !needs.is_empty() {
        sections.insert(0, section(state, "needs-you", "Needs you", needs));
    }
    sections
}

/// The Wall view: what is on the wall, showing desktops and their panes by row (or
/// grouped by `ShellTerminal::group` when no [`DesktopsView`] is supplied). A terminal
/// that shows an agent is the agent's row (its state, what it's doing, approve and deny);
/// a shell is a shell. Sorted by attention, what needs a person comes first in its own section.
pub fn wall_list(input: &ShellInput<'_>) -> ListView {
    let state = input.state;
    let f = state.filter.trim().to_lowercase();
    let agent_of: HashMap<String, BusAgent> = agents_on_wall(input.bus, input.terminals)
        .into_iter()
        .flat_map(|(_, agents)| agents)
        .filter_map(|(a, on)| on.map(|id| (id, a)))
        .collect();
    let sections = if let Some(desktops) = input.desktops {
        wall_list_desktops(input, desktops, &agent_of, &f)
    } else {
        let mut needs = Vec::new();
        let mut by_group: Vec<(String, Vec<Row>)> = Vec::new();
        for t in input.terminals {
            let agent = agent_of.get(&t.id);
            let shown = f.is_empty()
                || t.name.to_lowercase().contains(&f)
                || t.id.to_lowercase().contains(&f)
                || agent.is_some_and(|a| matches_filter(a, &f));
            if !shown {
                continue;
            }
            let row = terminal_pane_row(t, agent, input.focused, false);
            if state.sort == AgentSort::Attention && agent.is_some_and(|a| needs_you(a.status)) {
                needs.push(row);
                continue;
            }
            let key = t.group.clone().unwrap_or_default();
            match by_group.iter_mut().find(|(k, _)| *k == key) {
                Some((_, rows)) => rows.push(row),
                None => by_group.push((key, vec![row])),
            }
        }
        by_group.sort_by_key(|(k, _)| k.is_empty());
        let mut sections = Vec::new();
        if !needs.is_empty() {
            sections.push(section(state, "needs-you", "Needs you", needs));
        }
        sections.extend(by_group.into_iter().map(|(key, rows)| {
            let title = if key.is_empty() {
                "No group".to_owned()
            } else {
                input
                    .groups
                    .get(&key)
                    .cloned()
                    .unwrap_or_else(|| key.clone())
            };
            section(state, &format!("group:{key}"), &title, rows)
        }));
        sections
    };
    ListView {
        toolbar: Toolbar {
            search: Some(SearchField {
                id: "wall-filter".to_owned(),
                value: state.filter.clone(),
                placeholder: "Filter the wall".to_owned(),
                intent: verb(["wall.view.filter"]),
            }),
            segments: sort_choices(state),
            actions: vec![Action::new("new", "New terminal", verb(["wall.spawn"])).icon(Icon::Add)],
        },
        sections,
        empty: Some(
            if f.is_empty() {
                "Nothing on the wall yet"
            } else {
                "Nothing matches"
            }
            .to_owned(),
        ),
    }
}

fn needs_you_count(bus: &BusSnapshot) -> usize {
    bus_hosts(bus)
        .iter()
        .flat_map(|h| h.agents.iter())
        .filter(|a| needs_you(a.status))
        .count()
}

/// The agents that need a person, on the wall and off it; and how many are off it.
fn wall_and_fleet_counts(input: &ShellInput<'_>) -> (usize, usize, usize) {
    let mut on_needs = 0;
    let mut off_needs = 0;
    let mut off = 0;
    for (a, on) in agents_on_wall(input.bus, input.terminals)
        .into_iter()
        .flat_map(|(_, agents)| agents)
    {
        match (on.is_some(), needs_you(a.status)) {
            (true, true) => on_needs += 1,
            (false, true) => {
                off_needs += 1;
                off += 1;
            }
            (false, false) => off += 1,
            (true, false) => {}
        }
    }
    (on_needs, off_needs, off)
}

fn activity_bar(input: &ShellInput<'_>) -> ActivityBar {
    let state = input.state;
    let count_badge = |n: Option<usize>, tone: Tone| {
        n.filter(|n| *n > 0)
            .map(|n| Badge::new(n.to_string(), tone))
    };
    let view_item = |view: ShellView, icon: Icon, label: &str, badge: Option<Badge>| ActivityItem {
        id: view.as_str().to_owned(),
        icon,
        label: label.to_owned(),
        badge,
        active: state.view == Some(view),
        intent: verb(["wall.view", "toggle", view.as_str()]),
    };
    let (on_needs, off_needs, off) = wall_and_fleet_counts(input);
    // Off the wall: how many there are, amber when one of them needs a person.
    let agents_badge = if off_needs > 0 {
        count_badge(Some(off_needs), Tone::Warn)
    } else {
        count_badge(Some(off), Tone::Neutral)
    };
    ActivityBar {
        wide: state.rail_wide,
        toggle: Some(verb(["wall.view.rail", "toggle"])),
        top: [
            view_item(
                ShellView::Wall,
                Icon::Wall,
                "Wall",
                count_badge(Some(on_needs), Tone::Warn),
            ),
            view_item(ShellView::Agents, Icon::Agents, "Agents", agents_badge),
            view_item(
                ShellView::Tasks,
                Icon::Tasks,
                "Tasks",
                count_badge(input.open_tasks, Tone::Neutral),
            ),
            view_item(
                ShellView::Decisions,
                Icon::Decisions,
                "Decisions",
                count_badge(input.open_decisions, Tone::Warn),
            ),
        ]
        .into_iter()
        .chain(
            [
                ShellView::Sessions,
                ShellView::Friction,
                ShellView::Practice,
                ShellView::History,
                ShellView::Data,
                ShellView::Usage,
            ]
            .into_iter()
            // Practice shows only where the bus serves the store.
            .filter(|v| {
                v.fleet_tab()
                    .is_none_or(|t| !input.work_data.unavailable_tabs.contains(&t))
            })
            .map(|v| view_item(v, v.icon(), v.title(), None)),
        )
        .collect(),
        bottom: vec![
            ActivityItem {
                id: "settings".to_owned(),
                icon: Icon::Settings,
                label: "Settings".to_owned(),
                badge: None,
                active: input.settings_open,
                intent: verb(["wall.settings", "toggle"]),
            },
            ActivityItem {
                id: "help".to_owned(),
                icon: Icon::Help,
                label: "Help".to_owned(),
                badge: None,
                active: input.help_open,
                intent: verb(["wall.help", "toggle"]),
            },
        ],
    }
}

fn status_bar(input: &ShellInput<'_>) -> StatusBar {
    let mut left = Vec::new();
    if let Some(mode) = &input.mode {
        let mut menu = Vec::new();
        if let Some(v) = &mode.verb {
            menu.push(MenuEntry {
                label: mode.label.clone(),
                detail: Some(mode.tooltip.clone()),
                tone: Tone::Neutral,
                intent: Intent(crate::router::tokenize_whitespace_line(v).unwrap_or_default()),
            });
        }
        if let Some(restart) = &input.restart {
            if let Some(v) = &restart.verb {
                menu.push(MenuEntry {
                    label: restart.label.clone(),
                    detail: Some(restart.tooltip.clone()),
                    tone: Tone::Neutral,
                    intent: Intent(crate::router::tokenize_whitespace_line(v).unwrap_or_default()),
                });
            }
        }
        left.push(StatusItem {
            id: "mode".to_owned(),
            icon: Some(Icon::Mode),
            dot: Some(if mode.live { Tone::Warn } else { Tone::Idle }),
            text: if mode.live {
                "live".to_owned()
            } else {
                "compiled".to_owned()
            },
            tooltip: Some(mode.tooltip.clone()),
            intent: None,
            menu,
        });
    }
    left.push(StatusItem {
        id: "termd".to_owned(),
        dot: Some(input.termd.0),
        text: input.termd.1.clone(),
        tooltip: Some("The terminal daemon: click for its status".to_owned()),
        intent: Some(verb(["wall.status", "toggle"])),
        ..StatusItem::default()
    });
    let hosts = bus_hosts(input.bus).len();
    let (bus_tone, bus_text) = if let Some(stale) = &input.bus.stale {
        (Tone::Warn, stale.label())
    } else if input.bus.agents.is_empty() && !input.bus.reason.is_empty() {
        (Tone::Idle, "bus: no agents".to_owned())
    } else {
        let down = input.bus.unreachable_hosts.len();
        let tone = if down > 0 { Tone::Warn } else { Tone::Ok };
        let live = input.bus.agents.iter().filter(|a| a.live).count();
        let plural =
            |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
        let mut text = format!(
            "{} · {}",
            plural(live, "agent", "agents"),
            plural(hosts, "host", "hosts")
        );
        if down > 0 {
            text.push_str(&format!(" · {down} unreachable"));
        }
        (tone, text)
    };
    left.push(StatusItem {
        id: "bus".to_owned(),
        icon: Some(Icon::Bus),
        dot: Some(bus_tone),
        text: bus_text,
        intent: Some(verb(["wall.view", "open", "agents"])),
        ..StatusItem::default()
    });
    let mut right = Vec::new();
    // Most that need a person are on the wall: the Wall view, what needs you first.
    let waiting = needs_you_count(input.bus);
    if waiting > 0 {
        right.push(StatusItem {
            id: "attention".to_owned(),
            icon: Some(Icon::Bell),
            dot: Some(Tone::Warn),
            text: format!("{waiting} needs you"),
            intent: Some(verb(["wall.view", "open", "wall"])),
            ..StatusItem::default()
        });
    }
    right.push(StatusItem {
        id: "new-terminal".to_owned(),
        icon: Some(Icon::Add),
        text: "terminal".to_owned(),
        tooltip: Some("A new terminal (Super+T)".to_owned()),
        intent: Some(verb(["wall.spawn"])),
        ..StatusItem::default()
    });
    right.push(StatusItem {
        id: "palette".to_owned(),
        icon: Some(Icon::Search),
        text: "Super+K".to_owned(),
        tooltip: Some("Every command and every terminal".to_owned()),
        intent: Some(verb(["wall.palette", "toggle"])),
        ..StatusItem::default()
    });
    StatusBar { left, right }
}

/// The dialog asking a person to confirm `what`.
fn confirm_dialog(input: &ShellInput<'_>, what: &Confirm) -> ui_kit::Modal {
    let cancel = Action::new("cancel", "Cancel", verb(["wall.view.confirm", "close"]));
    let text = |body: String, mono: bool| Block::Text {
        title: None,
        body,
        mono,
    };
    let (id, title, blocks, yes) = match what {
        Confirm::Cleanup(target) => (
            format!("cleanup:{target}"),
            format!("Clean up {target}?"),
            vec![text(
                "It stops, its terminal closes, and its record is deleted. Its transcript stays."
                    .to_owned(),
                false,
            )],
            Action::new("cleanup", "Clean up", verb(["wall.agent.cleanup", target]))
                .tone(Tone::Error),
        ),
        Confirm::Cancel(task) => (
            format!("cancel:{task}"),
            format!("Cancel {task}?"),
            vec![text(work::cancel_confirm(input, task), false)],
            Action::new(
                "cancel-task",
                "Cancel task",
                verb(["wall.task.update", task, "--state", "cancelled"]),
            )
            .tone(Tone::Error),
        ),
        Confirm::Answer(decision) => {
            let draft = input.state.answer.of(decision);
            (
                format!("answer:{decision}"),
                format!("Stage the answer to {decision}?"),
                vec![
                    text(crate::fleet::DECIDE_ANSWER_PERSON_NOTE.to_owned(), false),
                    text(
                        crate::fleet::decide_answer_preview(
                            decision,
                            &draft.option,
                            draft.text.trim(),
                        ),
                        true,
                    ),
                ],
                Action::new("stage", "Stage in terminal", work::answer_intent(&draft))
                    .tone(Tone::Warn),
            )
        }
        Confirm::Untrack(id) => {
            let running = ops::session(input, id).is_some_and(|s| s.state == "running");
            let key = id.split_once('/').map_or(id.as_str(), |(_, k)| k);
            (
                format!("untrack:{id}"),
                format!("Untrack {key}?"),
                vec![text(ops::untrack_note(running).to_owned(), false)],
                Action::new("untrack", "Untrack", ops::untrack_intent(key, running))
                    .tone(if running { Tone::Error } else { Tone::Warn }),
            )
        }
        Confirm::Prune(days) => {
            let preview = input
                .work_data
                .prune_preview
                .as_ref()
                .filter(|p| p.days == *days);
            let dialog = |body: String, yes: Option<Action>| ui_kit::Modal {
                id: format!("prune:{days}"),
                title: format!("Prune data older than {days} days?"),
                blocks: vec![text(body, true)],
                actions: [Some(cancel.clone()), yes.map(Action::primary)]
                    .into_iter()
                    .flatten()
                    .collect(),
                dismiss: verb(["wall.view.confirm", "close"]),
            };
            // The feed drops a dry run too old to trust: with none, there is nothing to confirm.
            return match preview {
                Some(p) => dialog(
                    p.body.clone(),
                    Some(
                        Action::new(
                            "prune",
                            "Prune",
                            verb(["wall.fleet.prune", &days.to_string()]),
                        )
                        .tone(Tone::Error),
                    ),
                ),
                None => dialog(
                    "The dry run is gone (they last two minutes): run it again.".to_owned(),
                    None,
                ),
            };
        }
        Confirm::PracticeSave(path) => return practice::save_dialog(input, path),
        Confirm::PracticeAccept(id) => return practice::answer_dialog(input, *id, true),
        Confirm::PracticeDecline(id) => return practice::answer_dialog(input, *id, false),
        Confirm::Resolve(id) => {
            let note = input.state.note.of(id).trim().to_owned();
            let (links, number) = ops::friction(input, id).map_or_else(
                || (String::new(), id.clone()),
                |(_, r)| (r.links.join(", "), r.id.to_string()),
            );
            (
                format!("resolve:{id}"),
                format!("Resolve #{number}?"),
                vec![
                    text(
                        format!("It is linked across hosts ({links}); this resolves it here only."),
                        false,
                    ),
                    text(note.clone(), false),
                ],
                Action::new("resolve", "Resolve", ops::resolve_intent(&number, &note))
                    .tone(Tone::Ok),
            )
        }
    };
    // A dialog asked for by a typed verb gets the checks its page's button has: with nothing
    // to send, it says why and offers Cancel alone.
    let refusal = match what {
        Confirm::Answer(decision) => input
            .state
            .answer
            .of(decision)
            .text
            .trim()
            .is_empty()
            .then_some("There is no answer written for it."),
        Confirm::Untrack(item) => (!ops::session(input, item)
            .is_some_and(|s| s.local && !s.untracked && !s.session_id.is_empty()))
        .then_some("This host has no tracked session by that name."),
        Confirm::Resolve(item) => (!ops::friction(input, item).is_some_and(|(h, r)| {
            h.local && r.is_open() && !input.state.note.of(item).trim().is_empty()
        }))
        .then_some("There is no open record here by that name with a note written for it."),
        _ => None,
    };
    let (blocks, actions) = match refusal {
        Some(why) => (vec![text(why.to_owned(), false)], vec![cancel]),
        None => (blocks, vec![cancel, yes.primary()]),
    };
    ui_kit::Modal {
        id,
        title,
        blocks,
        actions,
        dismiss: verb(["wall.view.confirm", "close"]),
    }
}

/// The whole shell: the activity bar, the open view's panel, and the status bar.
pub fn shell(input: &ShellInput<'_>) -> Shell {
    let state = input.state;
    let close = Action::new("close", "Close", verb(["wall.view", "close"])).icon(Icon::Close);
    let panel = state.view.map(|view| {
        let detail = state.detail.as_deref().and_then(|id| match view {
            ShellView::Wall | ShellView::Agents => agent_detail(input, id),
            ShellView::Tasks => work::task_detail(input, id),
            ShellView::Decisions => work::decision_detail(input, id),
            ShellView::Sessions => ops::session_detail(input, id),
            ShellView::Friction => ops::friction_detail(input, id),
            ShellView::Practice => practice::practice_detail(input, id),
            ShellView::Data => usage::data_detail(input, id),
            ShellView::History | ShellView::Usage => None,
        });
        let (body, wide) = match detail {
            Some(d) => (PanelBody::Detail(d), true),
            None => (
                PanelBody::List(match view {
                    ShellView::Wall => wall_list(input),
                    ShellView::Agents => agents_list(input),
                    ShellView::Tasks => work::tasks_list(input),
                    ShellView::Decisions => work::decisions_list(input),
                    ShellView::Sessions => ops::sessions_list(input),
                    ShellView::Friction => ops::friction_list(input),
                    ShellView::Practice => practice::practice_list(input),
                    ShellView::History => ops::history_list(input),
                    ShellView::Data => usage::data_list(input),
                    ShellView::Usage => usage::usage_list(input),
                }),
                false,
            ),
        };
        Panel {
            id: view.as_str().to_owned(),
            title: view.title().to_owned(),
            actions: vec![close.clone()],
            body,
            wide,
            width: state.width,
            resize: Some(verb(["wall.view", "width"])),
        }
    });
    let modal = state
        .confirm
        .as_ref()
        .map(|what| confirm_dialog(input, what));
    Shell {
        activity: activity_bar(input),
        panel,
        status: status_bar(input),
        toasts: Vec::new(),
        modal,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sidebar::BusAgentInput;

    static NO_WORK_DATA: std::sync::LazyLock<FleetPanelData> =
        std::sync::LazyLock::new(FleetPanelData::default);

    fn bus() -> BusSnapshot {
        let agent =
            |name: &str, host: &str, status: &str, detail: &str, tool: &str| BusAgentInput {
                name: name.into(),
                host: host.into(),
                live: true,
                status: status.into(),
                detail: detail.into(),
                tool: tool.into(),
                model: "claude-opus-5-5".into(),
                backend: "claude".into(),
                ..BusAgentInput::default()
            };
        BusSnapshot {
            host: "hub".into(),
            agents: vec![
                agent("lead", "hub", "processing", "reviewing", ""),
                agent("ui", "hub", "waiting", "cargo test", "Bash"),
                agent("dream", "hub", "idle", "", ""),
                agent("m2", "laptop", "idle", "", ""),
            ],
            ..BusSnapshot::default()
        }
    }

    fn input<'a>(
        state: &'a ShellState,
        bus: &'a BusSnapshot,
        terminals: &'a [ShellTerminal],
        groups: &'a HashMap<String, String>,
    ) -> ShellInput<'a> {
        ShellInput {
            state,
            bus,
            terminals,
            groups,
            desktops: None,
            focused: None,
            termd: (Tone::Ok, "termd 3".into()),
            mode: None,
            restart: None,
            open_tasks: None,
            open_decisions: None,
            work: None,
            work_data: &NO_WORK_DATA,
            settings_open: false,
            help_open: false,
        }
    }

    fn titles(list: &ListView) -> Vec<(String, Vec<String>)> {
        list.sections
            .iter()
            .map(|s| {
                (
                    s.title.clone(),
                    s.rows.iter().map(|r| r.title.clone()).collect(),
                )
            })
            .collect()
    }

    #[test]
    fn needs_you_first_lifts_waiting_agents_into_their_own_section_and_in_order_does_not() {
        let bus = bus();
        let groups = HashMap::new();
        let mut state = ShellState::default();
        let list = agents_list(&input(&state, &bus, &[], &groups));
        assert_eq!(
            titles(&list),
            [
                ("Needs you".to_owned(), vec!["ui".to_owned()]),
                (
                    "hub".to_owned(),
                    vec!["lead".to_owned(), "dream".to_owned()]
                ),
                ("laptop".to_owned(), vec!["m2".to_owned()]),
            ]
        );
        let ui = &list.sections[0].rows[0];
        assert_eq!(ui.dot, Some(Tone::Warn));
        assert_eq!(ui.badge.as_ref().map(|b| b.text.as_str()), Some("Bash"));
        assert_eq!(ui.subtitle.as_deref(), Some("cargo test · opus 5.5"));
        assert_eq!(
            ui.actions[0].intent,
            Intent::verb(["wall.agent.approve", "ui@hub", "--expect", "Bash"]),
            "an answer always names the tool it expects"
        );

        state.sort = AgentSort::Order;
        let list = agents_list(&input(&state, &bus, &[], &groups));
        assert_eq!(list.sections[0].title, "hub");
        assert_eq!(
            list.sections[0]
                .rows
                .iter()
                .map(|r| r.title.as_str())
                .collect::<Vec<_>>(),
            ["dream", "lead", "ui"]
        );

        state.filter = "review".into();
        let list = agents_list(&input(&state, &bus, &[], &groups));
        assert_eq!(titles(&list), [("hub".to_owned(), vec!["lead".to_owned()])]);
    }

    #[test]
    fn a_folded_section_says_so_and_a_detail_page_offers_what_the_agent_needs() {
        let bus = bus();
        let groups = HashMap::new();
        let terminals = [ShellTerminal {
            id: "gx-lead".into(),
            name: "lead".into(),
            ..ShellTerminal::default()
        }];
        let mut state = ShellState {
            view: Some(ShellView::Agents),
            ..ShellState::default()
        };
        state.folded.insert("host:hub".into());
        let list = agents_list(&input(&state, &bus, &terminals, &groups));
        let hub = list.sections.iter().find(|s| s.title == "hub").unwrap();
        assert!(hub.collapsed);
        assert_eq!(
            hub.toggle,
            Some(Intent::verb(["wall.view.fold", "host:hub"]))
        );

        let waiting = agent_detail(&input(&state, &bus, &terminals, &groups), "ui@hub").unwrap();
        assert!(
            matches!(&waiting.blocks[0], Block::Callout { tone: Tone::Warn, title, actions, .. }
            if title == "Wants to run Bash" && actions.len() == 2 && actions[0].primary)
        );
        assert_eq!(
            waiting.actions[0].id, "attach",
            "not on the wall: attach it"
        );

        let lead = agent_detail(&input(&state, &bus, &terminals, &groups), "lead@hub").unwrap();
        assert_eq!(
            lead.actions[0].intent,
            Intent::verb(["wall.reveal", "gx-lead"]),
            "on the wall: show it"
        );
        assert!(agent_detail(&input(&state, &bus, &terminals, &groups), "gone").is_none());

        state.detail = Some("ui@hub".into());
        let shell = shell(&input(&state, &bus, &terminals, &groups));
        let panel = shell.panel.unwrap();
        assert!(panel.wide && matches!(panel.body, PanelBody::Detail(_)));
        // ui waits and is off the wall: the Agents view's badge says so, amber.
        let agents = &shell.activity.top[1];
        assert_eq!(agents.id, "agents");
        assert_eq!(
            agents.badge.as_ref().map(|b| (b.text.as_str(), b.tone)),
            Some(("1", Tone::Warn))
        );
        assert!(
            shell.activity.top[0].badge.is_none(),
            "nothing on the wall needs you"
        );
        assert!(shell.status.right.iter().any(|i| i.text == "1 needs you"));
    }

    #[test]
    fn the_wall_lists_its_terminals_by_group_with_agents_as_agents_and_agents_lists_the_rest() {
        let bus = bus();
        let groups = HashMap::from([("g-1".to_owned(), "leads".to_owned())]);
        let terminals = [
            ShellTerminal {
                id: "gx-lead".into(),
                name: "lead".into(),
                group: Some("g-1".into()),
                ..ShellTerminal::default()
            },
            ShellTerminal {
                id: "gx-ui".into(),
                name: "ui".into(),
                group: Some("g-1".into()),
                ..ShellTerminal::default()
            },
            ShellTerminal {
                id: "t1".into(),
                name: "zsh".into(),
                ..ShellTerminal::default()
            },
        ];
        let mut state = ShellState::default();
        let wall = wall_list(&input(&state, &bus, &terminals, &groups));
        assert_eq!(
            titles(&wall),
            [
                ("Needs you".to_owned(), vec!["ui".to_owned()]),
                ("leads".to_owned(), vec!["lead".to_owned()]),
                ("No group".to_owned(), vec!["zsh".to_owned()]),
            ]
        );
        let lead = &wall.sections[1].rows[0];
        assert_eq!(
            lead.dot,
            Some(Tone::Info),
            "an agent's terminal is its agent's row"
        );
        assert_eq!(
            lead.open,
            Some(Intent::verb(["wall.view.agent", "lead@hub"]))
        );
        let zsh = &wall.sections[2].rows[0];
        assert_eq!(
            (zsh.dot, zsh.icon),
            (None, Some(Icon::Terminals)),
            "a shell is a shell"
        );
        assert_eq!(zsh.open, Some(Intent::verb(["wall.reveal", "t1"])));

        state.sort = AgentSort::Order;
        let wall = wall_list(&input(&state, &bus, &terminals, &groups));
        assert_eq!(
            wall.sections[0].title, "leads",
            "in order: ui stays in its group"
        );

        // The Agents view: only the fleet's agents no terminal shows.
        let agents = agents_list(&input(&state, &bus, &terminals, &groups));
        let listed: Vec<String> = agents
            .sections
            .iter()
            .flat_map(|s| s.rows.iter().map(|r| r.title.clone()))
            .collect();
        assert_eq!(listed, ["dream", "m2"]);
        assert_eq!(
            agents.sections[0].rows[0].actions.last().unwrap().id,
            "attach"
        );
    }

    #[test]
    fn the_rail_widens_and_narrows_and_a_detail_opens_in_the_view_it_was_asked_from() {
        let mut state = ShellState::default();
        assert!(!state.rail_wide);
        state.apply(ShellCmd::Rail(None));
        assert!(state.rail_wide);
        state.apply(ShellCmd::Rail(Some(false)));
        assert!(!state.rail_wide);

        state.apply(ShellCmd::Agent("lead@hub".into()));
        assert_eq!(
            state.view,
            Some(ShellView::Wall),
            "no view open: the Wall's"
        );
        state.apply(ShellCmd::Open(ShellView::Agents));
        state.apply(ShellCmd::Agent("m2@laptop".into()));
        assert_eq!(state.view, Some(ShellView::Agents));
        assert_eq!(
            ShellView::parse("terminals"),
            Some(ShellView::Wall),
            "the old name still works"
        );
    }

    #[test]
    fn cleaning_up_asks_first_in_a_dialog() {
        let bus = bus();
        let groups = HashMap::new();
        let mut state = ShellState::default();
        let lead = agent_detail(&input(&state, &bus, &[], &groups), "lead@hub").unwrap();
        let cleanup = lead.actions.iter().find(|a| a.id == "cleanup").unwrap();
        assert_eq!(
            cleanup.intent,
            Intent::verb(["wall.view.confirm", "cleanup", "lead@hub"]),
            "a click only asks"
        );
        assert!(shell(&input(&state, &bus, &[], &groups)).modal.is_none());

        state.apply(ShellCmd::Confirm(Confirm::Cleanup("lead@hub".into())));
        let modal = shell(&input(&state, &bus, &[], &groups))
            .modal
            .expect("the dialog");
        let yes = modal.actions.iter().find(|a| a.id == "cleanup").unwrap();
        assert_eq!(yes.intent, Intent::verb(["wall.agent.cleanup", "lead@hub"]));
        assert_eq!(modal.dismiss, Intent::verb(["wall.view.confirm", "close"]));
        state.apply(ShellCmd::Dismiss);
        assert!(state.confirm.is_none());
    }

    fn work() -> FleetWork {
        let task = |id: &str, title: &str, state: &str, owner: &str| crate::fleet::FleetTask {
            id: id.into(),
            title: title.into(),
            state: state.into(),
            owner: owner.into(),
            ..crate::fleet::FleetTask::default()
        };
        let decision =
            |id: &str, item: &str, blocking: bool, status: &str| crate::fleet::FleetDecision {
                id: id.into(),
                item_id: item.into(),
                blocking,
                question: format!("Ship {id}?\nMore context."),
                status: status.into(),
                ..crate::fleet::FleetDecision::default()
            };
        FleetWork {
            tasks_host: "hub".into(),
            tasks: vec![
                task("hub-t1", "Fresh work", "open", ""),
                task("hub-t2", "Being built", "in_progress", "lead@hub"),
                task("hub-t3", "Waits on a call", "blocked", "ui@hub"),
                task("hub-t4", "Long gone", "done", "lead@hub"),
            ],
            decisions: vec![
                decision("hub-d1", "hub-t3", true, "open"),
                decision("hub-d2", "", false, "open"),
                decision("hub-d3", "hub-t4", false, "answered"),
            ],
            known: true,
            stale: false,
        }
    }

    fn work_data() -> FleetPanelData {
        let mut data = FleetPanelData::default();
        data.decision_details.insert(
            "hub-d1".into(),
            crate::fleet::FleetDecisionDetail {
                options: vec![
                    crate::fleet::FleetDecisionOption {
                        key: "A".into(),
                        label: "Ship it".into(),
                        detail: String::new(),
                    },
                    crate::fleet::FleetDecisionOption {
                        key: "B".into(),
                        label: "Hold".into(),
                        detail: "until review".into(),
                    },
                ],
                recommendation: "A: it is green".into(),
                ..crate::fleet::FleetDecisionDetail::default()
            },
        );
        data.decision_details.insert(
            "hub-d3".into(),
            crate::fleet::FleetDecisionDetail {
                answer_verbatim: "yes, ship".into(),
                chosen_option: "A".into(),
                answered_by: "a person".into(),
                ..crate::fleet::FleetDecisionDetail::default()
            },
        );
        data
    }

    fn panel_list(shell: &Shell) -> &ListView {
        match &shell.panel.as_ref().expect("a panel").body {
            PanelBody::List(list) => list,
            PanelBody::Detail(d) => panic!("a list, not {}", d.title),
        }
    }

    fn panel_detail(shell: &Shell) -> &Detail {
        match &shell.panel.as_ref().expect("a panel").body {
            PanelBody::Detail(d) => d,
            PanelBody::List(_) => panic!("a detail page, not a list"),
        }
    }

    #[test]
    fn tasks_list_by_state_blocked_first_and_the_closed_only_when_listing_all() {
        let (bus, groups, work, data) = (bus(), HashMap::new(), work(), work_data());
        let mut state = ShellState::default();
        state.apply(ShellCmd::Open(ShellView::Tasks));
        let build = |state: &ShellState| {
            let mut i = input(state, &bus, &[], &groups);
            i.work = Some(&work);
            i.work_data = &data;
            shell(&i)
        };
        let s = build(&state);
        assert_eq!(
            titles(panel_list(&s)),
            vec![
                ("Blocked".into(), vec!["Waits on a call".into()]),
                ("In progress".into(), vec!["Being built".into()]),
                ("Open".into(), vec!["Fresh work".into()]),
            ]
        );
        let open = &panel_list(&s).sections[2].rows[0];
        assert_eq!(open.open, Some(Intent::verb(["wall.view.task", "hub-t1"])));
        assert_eq!(
            open.actions
                .iter()
                .map(|a| a.intent.clone())
                .collect::<Vec<_>>(),
            vec![Intent::verb(["wall.task.claim", "hub-t1"])],
            "an open task is claimed from its row"
        );
        assert!(panel_list(&s).sections[0].rows[0].actions.is_empty());

        state.apply(ShellCmd::ShowClosed(true));
        let s = build(&state);
        assert_eq!(panel_list(&s).sections.last().unwrap().title, "Done");
        state.apply(ShellCmd::Filter("built".into()));
        assert_eq!(
            titles(panel_list(&build(&state))),
            vec![("In progress".into(), vec!["Being built".into()])]
        );

        // Before the work is read the list says so.
        let unread = shell(&input(&state, &bus, &[], &groups));
        assert_eq!(
            panel_list(&unread).empty.as_deref(),
            Some("Reading the tasks…")
        );
    }

    #[test]
    fn a_blocked_task_offers_its_decision_and_cancelling_asks_first() {
        let (bus, groups, work, data) = (bus(), HashMap::new(), work(), work_data());
        let mut state = ShellState::default();
        state.apply(ShellCmd::Item(ShellView::Tasks, "hub-t3".into()));
        let build = |state: &ShellState| {
            let mut i = input(state, &bus, &[], &groups);
            i.work = Some(&work);
            i.work_data = &data;
            shell(&i)
        };
        let s = build(&state);
        let page = panel_detail(&s);
        assert_eq!(page.title, "Waits on a call");
        let Block::Callout { title, actions, .. } = &page.blocks[0] else {
            panic!("a blocked callout first: {:?}", page.blocks[0]);
        };
        assert_eq!(title, "Blocked");
        assert_eq!(
            actions[0].intent,
            Intent::verb(["wall.view.decision", "hub-d1"])
        );
        let ids: Vec<&str> = page.actions.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["release", "cancel"], "what the fallback offers allow");
        assert!(
            page.actions.iter().all(|a| !a.primary),
            "no step forward to fill"
        );
        let cancel = page.actions.iter().find(|a| a.id == "cancel").unwrap();
        assert_eq!(
            cancel.intent,
            Intent::verb(["wall.view.confirm", "cancel", "hub-t3"]),
            "a click only asks"
        );
        assert_eq!(cancel.tone, Tone::Error);

        state.apply(ShellCmd::Confirm(Confirm::Cancel("hub-t3".into())));
        let modal = build(&state).modal.expect("the dialog");
        let yes = modal.actions.iter().find(|a| a.primary).unwrap();
        assert_eq!(
            yes.intent,
            Intent::verb(["wall.task.update", "hub-t3", "--state", "cancelled"])
        );

        // A decision's link to its task opens the task's page in the Tasks view; an agent's
        // page opens in the Wall's from it.
        state.apply(ShellCmd::Dismiss);
        state.apply(ShellCmd::Item(ShellView::Decisions, "hub-d1".into()));
        assert_eq!(state.view, Some(ShellView::Decisions));
        state.apply(ShellCmd::Agent("ui@hub".into()));
        assert_eq!(
            (state.view, state.detail.as_deref()),
            (Some(ShellView::Wall), Some("ui@hub"))
        );
    }

    #[test]
    fn a_decision_drafts_an_answer_and_stages_exactly_what_was_written() {
        let (bus, groups, work, data) = (bus(), HashMap::new(), work(), work_data());
        let mut state = ShellState::default();
        state.apply(ShellCmd::Open(ShellView::Decisions));
        let build = |state: &ShellState| {
            let mut i = input(state, &bus, &[], &groups);
            i.work = Some(&work);
            i.work_data = &data;
            shell(&i)
        };
        assert_eq!(
            titles(panel_list(&build(&state))),
            vec![
                ("Blocking work".into(), vec!["Ship hub-d1?".into()]),
                ("Open".into(), vec!["Ship hub-d2?".into()]),
            ]
        );

        state.apply(ShellCmd::Item(ShellView::Decisions, "hub-d1".into()));
        let s = build(&state);
        let page = panel_detail(&s);
        assert!(page.actions.is_empty(), "nothing to stage before words");
        let options = page
            .blocks
            .iter()
            .find_map(|b| match b {
                Block::Rows { title, rows, .. } if title == "Options" => Some(rows),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            options[1].open,
            Some(Intent::verb(["wall.view.answer", "option", "hub-d1", "B"]))
        );
        let field = page
            .blocks
            .iter()
            .find_map(|b| match b {
                Block::Field(f) => Some(f),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            field.intent,
            Intent::verb(["wall.view.answer", "text", "hub-d1"])
        );

        state.apply(ShellCmd::AnswerOption {
            decision: "hub-d1".into(),
            key: "B".into(),
        });
        let text = "hold: \"review\" first  ";
        state.apply(ShellCmd::AnswerText {
            decision: "hub-d1".into(),
            text: text.into(),
        });
        let s = build(&state);
        let page = panel_detail(&s);
        assert_eq!(
            page.actions[0].intent,
            Intent::verb(["wall.view.confirm", "answer", "hub-d1"])
        );
        state.apply(ShellCmd::Confirm(Confirm::Answer("hub-d1".into())));
        let modal = build(&state).modal.expect("the dialog");
        let stage = modal.actions.iter().find(|a| a.primary).unwrap();
        assert_eq!(
            stage.intent,
            Intent::verb([
                "wall.decision.answer",
                "hub-d1",
                "--option",
                "B",
                "--",
                "hold: \"review\" first"
            ])
        );
        assert_eq!(
            crate::router::format_palette_verb_line(&stage.intent.0),
            "wall.decision.answer hub-d1 --option B -- hold: \"review\" first",
            "the words go unquoted after `--`"
        );

        // Choosing the chosen option again unchooses it; another decision's draft starts
        // empty and replaces this one.
        state.apply(ShellCmd::AnswerOption {
            decision: "hub-d1".into(),
            key: "B".into(),
        });
        assert_eq!(state.answer.option, "");
        state.apply(ShellCmd::AnswerText {
            decision: "hub-d2".into(),
            text: "no".into(),
        });
        assert_eq!(
            state.answer.of("hub-d1"),
            AnswerDraft {
                decision: "hub-d1".into(),
                ..AnswerDraft::default()
            }
        );

        // An answered decision shows its answer, and drafts nothing.
        state.apply(ShellCmd::Item(ShellView::Decisions, "hub-d3".into()));
        let s = build(&state);
        let page = panel_detail(&s);
        assert!(page.blocks.iter().any(|b| matches!(
            b,
            Block::Callout { title, body: Some(body), .. } if title == "Answered" && body == "yes, ship"
        )));
        assert!(!page.blocks.iter().any(|b| matches!(b, Block::Field(_))));
    }

    /// `wall.view width` takes px within the panel's limits, or `default`; the reply says
    /// the width, and the shell's panel carries it with what its edge sends.
    #[test]
    fn the_panel_width_verb_keeps_to_its_limits() {
        use crate::model::MemoryStorage;
        use crate::store::WallStore;
        use crate::wall::{Wall, WallOptions};

        let mut wall = Wall::new(
            WallStore::with_storage(Box::new(MemoryStorage::new()), "views-width"),
            WallOptions::default(),
        );
        let ok = |wall: &mut Wall, line: &str| wall.run(line).text.starts_with("OK");
        assert!(ok(&mut wall, "wall.view open tasks"));
        assert!(ok(&mut wall, "wall.view width 512"));
        assert_eq!(wall.shell_state().width, Some(512));
        let panel = wall.shell().and_then(|s| s.panel).expect("the panel");
        assert_eq!(panel.width, Some(512));
        assert_eq!(
            panel.resize.map(|i| i.0),
            Some(vec!["wall.view".to_owned(), "width".to_owned()])
        );
        for bad in ["100", "99999", "wide", "NaN", ""] {
            assert!(
                !ok(&mut wall, &format!("wall.view width {bad}")),
                "width {bad:?} is refused"
            );
        }
        assert_eq!(
            wall.shell_state().width,
            Some(512),
            "a refusal changes nothing"
        );
        assert!(ok(&mut wall, "wall.view width default"));
        assert_eq!(wall.shell_state().width, None);
    }

    #[test]
    fn model_names_read_short() {
        assert_eq!(short_model("claude-opus-5-5"), "opus 5.5");
        assert_eq!(short_model("claude-fable-5-2"), "fable 5.2");
        assert_eq!(short_model("gemini-4-neon"), "gemini neon");
        assert_eq!(short_model("agy"), "agy");
    }

    #[test]
    fn wall_list_shows_desktops_with_nested_panes_entered_badge_filter_and_hidden() {
        use crate::desktop_view::{DesktopColumnView, DesktopRowView, DesktopView, DesktopsView};
        use crate::geom::Rect;

        let bus = bus();
        let groups = HashMap::from([("g-1".to_owned(), "leads".to_owned())]);
        let terminals = [
            ShellTerminal {
                id: "gx-lead".into(),
                name: "lead".into(),
                group: Some("g-1".into()),
                ..ShellTerminal::default()
            },
            ShellTerminal {
                id: "gx-ui".into(),
                name: "ui".into(),
                group: Some("g-1".into()),
                ..ShellTerminal::default()
            },
            ShellTerminal {
                id: "t1".into(),
                name: "zsh".into(),
                ..ShellTerminal::default()
            },
            ShellTerminal {
                id: "t2".into(),
                name: "hidden-log".into(),
                hidden: true,
                ..ShellTerminal::default()
            },
        ];
        let r = Rect {
            min_x: 0.0,
            min_y: 0.0,
            max_x: 100.0,
            max_y: 60.0,
        };
        let desktops = DesktopsView {
            rows: vec![
                DesktopRowView {
                    id: "host:".into(),
                    label: "here".into(),
                    desktops: vec![DesktopView {
                        id: "g-1".into(),
                        group: true,
                        label: "leads".into(),
                        rect: r,
                        columns: vec![
                            DesktopColumnView {
                                rect: r,
                                panes: vec!["gx-lead".into()],
                                active_pane: 0,
                                active: true,
                                tabbed: false,
                                full_width: false,
                                attention: false,
                            },
                            DesktopColumnView {
                                rect: r,
                                panes: vec!["gx-ui".into()],
                                active_pane: 0,
                                active: false,
                                tabbed: true,
                                full_width: false,
                                attention: true,
                            },
                        ],
                        active_column: 0,
                        pane_count: 2,
                        entered: true,
                        focused: true,
                        attention: true,
                    }],
                },
                DesktopRowView {
                    id: "shells".into(),
                    label: "shells".into(),
                    desktops: vec![DesktopView {
                        id: "t1".into(),
                        group: false,
                        label: "zsh".into(),
                        rect: r,
                        columns: vec![DesktopColumnView {
                            rect: r,
                            panes: vec!["t1".into()],
                            active_pane: 0,
                            active: true,
                            tabbed: false,
                            full_width: false,
                            attention: false,
                        }],
                        active_column: 0,
                        pane_count: 1,
                        entered: false,
                        focused: false,
                        attention: false,
                    }],
                },
            ],
            floating: Vec::new(),
            entered: Some("g-1".into()),
            viewport: r,
            bounds: r,
        };

        // Attention sort: `ui` bubbles to Needs you; `leads` desktop stays at depth 0
        // with `lead` nested at depth 1; 1-pane `zsh` stays flat at depth 0; hidden
        // terminal stays reachable in Hidden.
        let mut state = ShellState::default();
        let mut inp = input(&state, &bus, &terminals, &groups);
        inp.desktops = Some(&desktops);
        let list = wall_list(&inp);
        let sec_titles: Vec<&str> = list.sections.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(sec_titles, ["Needs you", "here", "shells", "Hidden"]);
        assert_eq!(list.sections[0].rows[0].title, "ui");

        let here = &list.sections[1];
        assert_eq!(here.count, Some(1), "1 desktop in `here` row");
        assert_eq!(here.rows.len(), 2, "desktop header + 1 remaining pane");
        assert_eq!(here.rows[0].id, "desktop:g-1");
        assert_eq!(here.rows[0].title, "leads");
        assert_eq!(here.rows[0].depth, 0);
        assert_eq!(here.rows[0].open, Some(Intent::verb(["wall.go", "g-1"])));
        assert_eq!(
            here.rows[0].badge,
            Some(Badge::new("entered", Tone::Accent))
        );
        assert_eq!(here.rows[0].meta.as_deref(), Some("2 cols"));
        assert_eq!(here.rows[0].dot, Some(Tone::Warn));
        assert_eq!(here.rows[1].title, "lead");
        assert_eq!(here.rows[1].depth, 1);

        let shells = &list.sections[2];
        assert_eq!(shells.rows.len(), 1, "1-pane unnamed desktop renders flat");
        assert_eq!(shells.rows[0].title, "zsh");
        assert_eq!(shells.rows[0].depth, 0);

        let hidden = &list.sections[3];
        assert_eq!(hidden.rows[0].title, "hidden-log");
        assert_eq!(hidden.rows[0].meta.as_deref(), Some("hidden"));

        // Order sort: both panes sit nested under `leads` in column order.
        state.sort = AgentSort::Order;
        let mut inp = input(&state, &bus, &terminals, &groups);
        inp.desktops = Some(&desktops);
        let ordered = wall_list(&inp);
        let here_rows: Vec<(&str, u8)> = ordered.sections[0]
            .rows
            .iter()
            .map(|r| (r.title.as_str(), r.depth))
            .collect();
        assert_eq!(here_rows, [("leads", 0), ("lead", 1), ("ui", 1)]);

        // Filter matching desktop title shows the desktop and all of its panes.
        state.filter = "leads".into();
        let mut inp = input(&state, &bus, &terminals, &groups);
        inp.desktops = Some(&desktops);
        let filtered = wall_list(&inp);
        assert_eq!(filtered.sections.len(), 1);
        assert_eq!(filtered.sections[0].rows.len(), 3);
    }
}
