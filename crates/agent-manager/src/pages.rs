//! What each page lists, as rows of text: the lines `agent-manager-core` already derives,
//! narrowed by the host filter and the search text. No drawing here.

use std::collections::BTreeSet;

use agent_manager_core::agents::{self, AgentLine};
use agent_manager_core::friction::{self, FrictionLine};
use agent_manager_core::sessions::{self, SessionLine};
use agent_manager_core::tasks::{self, TaskLine};
use agent_manager_core::usage::{self, Level, UsageLine};
use agent_manager_core::Model;
use chrono::{DateTime, Utc};

/// The pages in the rail, in the order the number keys pick them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Agents,
    Tasks,
    Friction,
    Usage,
    Sessions,
}

impl Tab {
    pub const ALL: [Tab; 5] = [
        Tab::Agents,
        Tab::Tasks,
        Tab::Friction,
        Tab::Usage,
        Tab::Sessions,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Tab::Agents => "Agents",
            Tab::Tasks => "Tasks",
            Tab::Friction => "Friction",
            Tab::Usage => "Usage",
            Tab::Sessions => "Sessions",
        }
    }
    /// The columns to drop, in order, when the list is too narrow for all of them.
    pub fn drop_order(self) -> &'static [usize] {
        match self {
            Tab::Agents => &[4, 3, 2],
            Tab::Tasks => &[3, 1],
            Tab::Friction => &[3, 1],
            Tab::Usage => &[3, 2],
            Tab::Sessions => &[3, 2],
        }
    }
    /// The column a row's tone colors; `None` colors every column but the first.
    pub fn status_column(self) -> Option<usize> {
        match self {
            Tab::Agents => Some(1),
            Tab::Tasks | Tab::Friction | Tab::Sessions => Some(2),
            Tab::Usage => None,
        }
    }
    pub fn index(self) -> usize {
        Tab::ALL.iter().position(|t| *t == self).unwrap_or(0)
    }
    /// The column headings and each column's width in characters; the last column takes
    /// what is left.
    pub fn columns(self) -> &'static [(&'static str, usize)] {
        match self {
            Tab::Agents => &[
                ("agent", 30),
                ("status", 14),
                ("model", 20),
                ("context", 9),
                ("tokens", 0),
            ],
            Tab::Tasks => &[
                ("id", 10),
                ("p", 4),
                ("state", 11),
                ("owner", 18),
                ("title", 0),
            ],
            Tab::Friction => &[
                ("id", 7),
                ("kind", 10),
                ("status", 10),
                ("votes", 6),
                ("summary", 0),
            ],
            Tab::Usage => &[("limit", 26), ("used", 22), ("", 24), ("resets", 0)],
            Tab::Sessions => &[
                ("when", 9),
                ("agent", 22),
                ("state", 12),
                ("tokens", 12),
                ("title", 0),
            ],
        }
    }
}

/// What a row stands for, so the detail pane and actions can find it again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Item {
    Agent { host: usize, agent: usize },
    Task(usize),
    Friction { host: usize, index: usize },
    Session(SessionLine),
    Usage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Normal,
    Muted,
    Good,
    Warn,
    Bad,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Row {
    /// A host's or group's heading: not selectable.
    Heading { text: String, note: String },
    Item {
        item: Item,
        /// What the item is across reloads; empty for rows nothing can select by name.
        id: String,
        cells: Vec<String>,
        tone: Tone,
        /// A usage limit's bar: the share used, 0 to 1.
        bar: Option<f32>,
    },
}

impl Row {
    pub fn id(&self) -> Option<&str> {
        match self {
            Row::Item { id, .. } if !id.is_empty() => Some(id),
            _ => None,
        }
    }
    pub fn item(&self) -> Option<Item> {
        match self {
            Row::Item { item, .. } => Some(*item),
            Row::Heading { .. } => None,
        }
    }
    fn text(&self) -> String {
        match self {
            Row::Heading { text, .. } => text.clone(),
            Row::Item { cells, .. } => cells.join(" "),
        }
    }
}

/// What narrows every page: one host (or all), and text the row must contain.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    pub host: Option<String>,
    pub text: String,
}

fn status_tone(status: &str) -> Tone {
    match status.split(' ').next().unwrap_or("") {
        "waiting" | "blocked" => Tone::Warn,
        "processing" | "active" | "open" => Tone::Good,
        "ended" | "done" | "cancelled" | "resolved" | "gone" | "missing" => Tone::Muted,
        "error" | "failed" => Tone::Bad,
        _ => Tone::Normal,
    }
}

/// The page's rows. Headings stay only above rows that survive the filter.
pub fn rows(model: &Model, tab: Tab, filter: &Filter, now: DateTime<Utc>) -> Vec<Row> {
    let view = &model.view;
    let host_ok = |h: usize| {
        filter
            .host
            .as_ref()
            .is_none_or(|want| view.hosts.get(h).is_some_and(|hv| &hv.host == want))
    };
    let mut out = Vec::new();
    match tab {
        Tab::Agents => {
            for line in &model.agent_lines {
                match line {
                    AgentLine::Host { host } if host_ok(*host) => {
                        let h = &view.hosts[*host];
                        let live = h.agents.iter().filter(|a| a.live).count();
                        out.push(Row::Heading {
                            text: h.host.clone(),
                            note: format!("{live} agents"),
                        });
                    }
                    AgentLine::Note { host, text } if host_ok(*host) => {
                        let name = &view.hosts[*host].host;
                        match out.last_mut() {
                            Some(Row::Heading { text: t, note }) if t == name => {
                                *note = text.clone()
                            }
                            _ => out.push(Row::Heading {
                                text: name.clone(),
                                note: text.clone(),
                            }),
                        }
                    }
                    AgentLine::Agent { host, agent, depth } if host_ok(*host) => {
                        let c = agents::cells(view, *host, *agent, *depth);
                        let live = view.hosts[*host].agents[*agent].live;
                        out.push(Row::Item {
                            item: Item::Agent {
                                host: *host,
                                agent: *agent,
                            },
                            id: format!(
                                "agent:{}/{}",
                                view.hosts[*host].host, view.hosts[*host].agents[*agent].name
                            ),
                            tone: if live {
                                status_tone(&c.status)
                            } else {
                                Tone::Muted
                            },
                            cells: vec![c.name, c.status, c.model, c.context, c.tokens],
                            bar: None,
                        });
                    }
                    _ => {}
                }
            }
        }
        Tab::Tasks => {
            for line in &model.task_lines {
                if let TaskLine::Item { index } = line {
                    let c = tasks::cells(view, *index);
                    out.push(Row::Item {
                        item: Item::Task(*index),
                        id: format!("task:{}", view.tasks[*index].id),
                        tone: status_tone(&c.state),
                        cells: vec![c.id, c.priority, c.state, c.owner, c.title],
                        bar: None,
                    });
                }
            }
        }
        Tab::Friction => {
            for line in &model.friction_lines {
                match line {
                    FrictionLine::Host { host, open } if host_ok(*host) => out.push(Row::Heading {
                        text: view.hosts[*host].host.clone(),
                        note: format!("{open} open"),
                    }),
                    FrictionLine::Entry { host, index } if host_ok(*host) => {
                        let f = &view.hosts[*host].friction[*index];
                        let c = friction::cells(f);
                        out.push(Row::Item {
                            item: Item::Friction {
                                host: *host,
                                index: *index,
                            },
                            id: format!("friction:{}#{}", view.hosts[*host].host, f.id),
                            tone: if friction::is_open(f) {
                                Tone::Normal
                            } else {
                                Tone::Muted
                            },
                            cells: vec![c.id, c.kind, c.status, c.votes, c.summary],
                            bar: None,
                        });
                    }
                    _ => {}
                }
            }
        }
        Tab::Usage => {
            let mut show = true;
            for line in usage::lines(view, now, &chrono::Local, &BTreeSet::new()) {
                match line {
                    UsageLine::Host {
                        host, name, note, ..
                    } => {
                        show = host_ok(host);
                        if show {
                            out.push(Row::Heading { text: name, note });
                        }
                    }
                    _ if !show => {}
                    UsageLine::Heading { title, summary } => out.push(Row::Item {
                        item: Item::Usage,
                        id: String::new(),
                        cells: vec![title, summary],
                        tone: Tone::Muted,
                        bar: None,
                    }),
                    UsageLine::Limit {
                        label,
                        value,
                        share,
                        level,
                        resets,
                        resets_in,
                    } => out.push(Row::Item {
                        item: Item::Usage,
                        id: String::new(),
                        cells: vec![
                            format!("  {label}"),
                            value,
                            String::new(),
                            format!("{resets}  {resets_in}").trim().to_string(),
                        ],
                        tone: match level {
                            Level::Ok => Tone::Normal,
                            Level::Warn => Tone::Warn,
                            Level::Over => Tone::Bad,
                        },
                        bar: Some(share),
                    }),
                    UsageLine::Item {
                        name,
                        value,
                        detail,
                    } => out.push(Row::Item {
                        item: Item::Usage,
                        id: String::new(),
                        cells: vec![format!("  {name}"), value, String::new(), detail],
                        tone: Tone::Normal,
                        bar: None,
                    }),
                    UsageLine::Note { text, bad } => out.push(Row::Item {
                        item: Item::Usage,
                        id: String::new(),
                        cells: vec![format!("  {text}")],
                        tone: if bad { Tone::Bad } else { Tone::Muted },
                        bar: None,
                    }),
                }
            }
        }
        Tab::Sessions => {
            for line in &model.session_lines {
                if !host_ok(line.host) {
                    continue;
                }
                let c = sessions::cells(view, line, now);
                let tone = status_tone(&c.state);
                out.push(Row::Item {
                    item: Item::Session(*line),
                    id: format!(
                        "session:{}/{}",
                        view.hosts[line.host].host,
                        line.row(view).key()
                    ),
                    cells: vec![c.when, c.agent, c.state, c.tokens, c.title],
                    tone,
                    bar: None,
                });
            }
        }
    }
    narrow(out, &filter.text)
}

/// Keeps the items whose text contains `text` (any case), and the headings above them.
fn narrow(rows: Vec<Row>, text: &str) -> Vec<Row> {
    let mut out: Vec<Row> = Vec::new();
    let mut heading: Option<Row> = None;
    let want = text.trim().to_lowercase();
    if want.is_empty() {
        return rows;
    }
    for row in rows {
        match row {
            Row::Heading { .. } => heading = Some(row),
            Row::Item { .. } if row.text().to_lowercase().contains(&want) => {
                out.extend(heading.take());
                out.push(row);
            }
            Row::Item { .. } => {}
        }
    }
    out
}

/// The detail pane's text for `item`, as the model writes it.
pub fn detail(model: &Model, item: Item, now: DateTime<Utc>) -> String {
    let view = &model.view;
    match item {
        Item::Agent { host, agent } => agents::detail(view, host, agent),
        Item::Task(i) => {
            let id = &view.tasks[i].id;
            tasks::detail(
                view,
                i,
                model.task_details.get(id),
                model.task_detail_errors.get(id).map(String::as_str),
                now,
            )
        }
        Item::Friction { host, index } => friction::detail(view, host, index, now),
        Item::Session(line) => sessions::detail(view, &line),
        Item::Usage => String::new(),
    }
}

/// The count the rail shows beside each page.
pub fn count(model: &Model, tab: Tab) -> String {
    let view = &model.view;
    match tab {
        Tab::Agents => model.running_agents_count().to_string(),
        Tab::Tasks => tasks::open_count(view).to_string(),
        Tab::Friction => view
            .hosts
            .iter()
            .flat_map(|h| &h.friction)
            .filter(|f| friction::is_open(f))
            .count()
            .to_string(),
        Tab::Usage => String::new(),
        Tab::Sessions => model.session_lines.len().to_string(),
    }
}
