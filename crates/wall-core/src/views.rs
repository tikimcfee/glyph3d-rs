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

use crate::fleet::FleetTab;
use crate::sidebar::{bus_hosts, resolve_agent_on_wall, AgentStatus, BusAgent, BusSnapshot};

/// A view the activity bar opens in the side panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShellView {
    /// What is on the wall, by group: an agent's terminal as its agent, a shell as a shell.
    #[serde(alias = "terminals")]
    Wall,
    /// The fleet's agents that are not on the wall, to attach.
    Agents,
}

impl ShellView {
    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "wall" | "terminals" => Some(Self::Wall),
            "agents" => Some(Self::Agents),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Wall => "wall",
            Self::Agents => "agents",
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

/// What the shell shows: the open view, the agent whose detail page is open, the sort, the
/// folded sections and the filter.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShellState {
    pub view: Option<ShellView>,
    /// The agent (its `name` or `name@host`) whose detail page is open.
    pub agent: Option<String>,
    pub sort: AgentSort,
    pub folded: BTreeSet<String>,
    pub filter: String,
    /// The agent whose clean-up waits on a person's yes (a dialog).
    pub confirm_cleanup: Option<String>,
    /// The activity bar shows each view's name beside its icon.
    pub rail_wide: bool,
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
    /// Back from a detail page to its list.
    Back,
    Sort(AgentSort),
    /// Fold or unfold a section.
    Fold(String),
    Filter(String),
    /// Ask a person to confirm cleaning up an agent.
    ConfirmCleanup(String),
    /// Close the dialog.
    Dismiss,
    /// Widen the activity bar to icons and names (`Some(true)`), narrow it to icons
    /// (`Some(false)`), or toggle it.
    Rail(Option<bool>),
}

impl ShellState {
    /// Apply `cmd`. A view change leaves its detail page and filter behind.
    pub fn apply(&mut self, cmd: ShellCmd) {
        match cmd {
            ShellCmd::Open(view) => {
                if self.view != Some(view) {
                    self.agent = None;
                    self.filter.clear();
                }
                self.view = Some(view);
            }
            ShellCmd::Close => {
                self.view = None;
                self.agent = None;
            }
            ShellCmd::Toggle(view) => {
                if self.view == Some(view) {
                    self.apply(ShellCmd::Close);
                } else {
                    self.apply(ShellCmd::Open(view));
                }
            }
            // The detail page opens in the view it was asked from (the Wall's agents and the
            // Agents' alike), in the Wall's when no view is open.
            ShellCmd::Agent(target) => {
                self.view = Some(self.view.unwrap_or(ShellView::Wall));
                self.agent = Some(target);
            }
            ShellCmd::Back => self.agent = None,
            ShellCmd::Sort(sort) => self.sort = sort,
            ShellCmd::Fold(section) => {
                if !self.folded.remove(&section) {
                    self.folded.insert(section);
                }
            }
            ShellCmd::Filter(text) => self.filter = text,
            ShellCmd::ConfirmCleanup(target) => self.confirm_cleanup = Some(target),
            ShellCmd::Dismiss => self.confirm_cleanup = None,
            ShellCmd::Rail(wide) => self.rail_wide = wide.unwrap_or(!self.rail_wide),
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
    pub focused: Option<&'a str>,
    /// The termd status mark, its tone and text (`status::chip_look`).
    pub termd: (Tone, String),
    /// The live/compiled switch and the restart beside it.
    pub mode: Option<crate::run_mode::ModeButton>,
    pub restart: Option<crate::run_mode::ModeButton>,
    pub open_tasks: Option<usize>,
    pub open_decisions: Option<usize>,
    /// The Fleet panel's tab while it is open.
    pub fleet_tab: Option<FleetTab>,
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

/// The Wall view: what is on the wall, one section a group (then what's in none). A terminal
/// that shows an agent is the agent's row (its state, what it's doing, approve and deny); a
/// shell is a shell. Sorted by attention, what needs a person comes first in its own section.
pub fn wall_list(input: &ShellInput<'_>) -> ListView {
    let state = input.state;
    let f = state.filter.trim().to_lowercase();
    let agent_of: HashMap<String, BusAgent> = agents_on_wall(input.bus, input.terminals)
        .into_iter()
        .flat_map(|(_, agents)| agents)
        .filter_map(|(a, on)| on.map(|id| (id, a)))
        .collect();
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
        row.selected = input.focused == Some(t.id.as_str());
        if t.hidden {
            row.meta = Some("hidden".to_owned());
        }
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
    let fleet_item = |tab: FleetTab, icon: Icon, label: &str, badge: Option<Badge>| ActivityItem {
        id: tab.as_str().to_owned(),
        icon,
        label: label.to_owned(),
        badge,
        active: input.fleet_tab == Some(tab),
        intent: if input.fleet_tab == Some(tab) {
            verb(["wall.fleet", "close"])
        } else {
            verb(["wall.fleet.open", tab.as_str()])
        },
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
        top: vec![
            view_item(
                ShellView::Wall,
                Icon::Wall,
                "Wall",
                count_badge(Some(on_needs), Tone::Warn),
            ),
            view_item(ShellView::Agents, Icon::Agents, "Agents", agents_badge),
            fleet_item(
                FleetTab::Tasks,
                Icon::Tasks,
                "Tasks",
                count_badge(input.open_tasks, Tone::Neutral),
            ),
            fleet_item(
                FleetTab::Decisions,
                Icon::Decisions,
                "Decisions",
                count_badge(input.open_decisions, Tone::Warn),
            ),
            fleet_item(FleetTab::Sessions, Icon::Sessions, "Sessions", None),
            fleet_item(FleetTab::Friction, Icon::Friction, "Friction", None),
            fleet_item(FleetTab::Practice, Icon::Practice, "Practice", None),
            fleet_item(FleetTab::Usage, Icon::Usage, "Usage", None),
        ],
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

/// The whole shell: the activity bar, the open view's panel, and the status bar.
pub fn shell(input: &ShellInput<'_>) -> Shell {
    let state = input.state;
    let close = Action::new("close", "Close", verb(["wall.view", "close"])).icon(Icon::Close);
    let panel = state.view.map(|view| {
        let detail = state.agent.as_deref().and_then(|t| agent_detail(input, t));
        let title = match view {
            ShellView::Wall => "Wall",
            ShellView::Agents => "Agents",
        };
        let (body, wide) = match (view, detail) {
            (_, Some(d)) => (PanelBody::Detail(d), true),
            (ShellView::Wall, None) => (PanelBody::List(wall_list(input)), false),
            (ShellView::Agents, None) => (PanelBody::List(agents_list(input)), false),
        };
        Panel {
            id: view.as_str().to_owned(),
            title: title.to_owned(),
            actions: vec![close.clone()],
            body,
            wide,
        }
    });
    let modal = state.confirm_cleanup.as_ref().map(|target| ui_kit::Modal {
        id: format!("cleanup:{target}"),
        title: format!("Clean up {target}?"),
        blocks: vec![Block::Text {
            title: None,
            body: "It stops, its terminal closes, and its record is deleted. Its transcript stays."
                .to_owned(),
            mono: false,
        }],
        actions: vec![
            Action::new("cancel", "Cancel", verb(["wall.view.confirm", "close"])),
            Action::new("cleanup", "Clean up", verb(["wall.agent.cleanup", target]))
                .tone(Tone::Error)
                .primary(),
        ],
        dismiss: verb(["wall.view.confirm", "close"]),
    });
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
            focused: None,
            termd: (Tone::Ok, "termd 3".into()),
            mode: None,
            restart: None,
            open_tasks: None,
            open_decisions: None,
            fleet_tab: None,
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

        state.agent = Some("ui@hub".into());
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

        state.apply(ShellCmd::ConfirmCleanup("lead@hub".into()));
        let modal = shell(&input(&state, &bus, &[], &groups))
            .modal
            .expect("the dialog");
        let yes = modal.actions.iter().find(|a| a.id == "cleanup").unwrap();
        assert_eq!(yes.intent, Intent::verb(["wall.agent.cleanup", "lead@hub"]));
        assert_eq!(modal.dismiss, Intent::verb(["wall.view.confirm", "close"]));
        state.apply(ShellCmd::Dismiss);
        assert!(state.confirm_cleanup.is_none());
    }

    #[test]
    fn model_names_read_short() {
        assert_eq!(short_model("claude-opus-5-5"), "opus 5.5");
        assert_eq!(short_model("claude-fable-5-2"), "fable 5.2");
        assert_eq!(short_model("gemini-4-neon"), "gemini neon");
        assert_eq!(short_model("agy"), "agy");
    }
}
