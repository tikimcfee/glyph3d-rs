//! Where a person is and what a key does there: the page, each page's cursor, the host
//! filter, the search field and the approve/deny confirmation. Pure: keys in, state and
//! an [`Outcome`] out.

use agent_manager_core::commands::{Action, Command};
use agent_manager_core::{is_local, View};
use agent_wire::{RESPONSE_APPROVE, RESPONSE_DENY};

use crate::pages::{Filter, Item, Row, Tab};

/// A key, already decoded from the window system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Key {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    Enter,
    Escape,
    Backspace,
    Tab,
    Char(char),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing changed.
    Same,
    /// The screen should be drawn again.
    Redraw,
    /// A person confirmed this command.
    Run(Command),
    Quit,
}

/// An approve or deny waiting for its confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Confirm {
    pub question: String,
    pub command: Command,
}

#[derive(Debug, Clone, Default)]
pub struct Nav {
    pub tab_index: usize,
    /// Each page's selected row, as an index into its rows.
    pub cursor: [usize; 5],
    pub filter: Filter,
    /// The search field has the keyboard.
    pub searching: bool,
    pub confirm: Option<Confirm>,
    /// The last thing that happened, for the footer.
    pub status: String,
}

const PAGE: usize = 10;

impl Nav {
    pub fn tab(&self) -> Tab {
        Tab::ALL[self.tab_index]
    }

    pub fn select_tab(&mut self, tab: Tab) {
        self.tab_index = tab.index();
    }

    /// The selected row, moved onto the nearest selectable one when the rows changed.
    pub fn selected(&self, rows: &[Row]) -> Option<usize> {
        let at = self.cursor[self.tab_index].min(rows.len().checked_sub(1)?);
        (at..rows.len())
            .chain((0..at).rev())
            .find(|&i| rows[i].item().is_some())
    }

    pub fn select_row(&mut self, row: usize) {
        self.cursor[self.tab_index] = row;
    }

    /// Moves the cursor `by` selectable rows, stopping at the ends.
    fn step(&mut self, rows: &[Row], by: isize) {
        let selectable: Vec<usize> = (0..rows.len())
            .filter(|&i| rows[i].item().is_some())
            .collect();
        let Some(here) = self.selected(rows) else {
            return;
        };
        let pos = selectable.iter().position(|&i| i == here).unwrap_or(0);
        let next = pos
            .saturating_add_signed(by)
            .min(selectable.len().saturating_sub(1));
        self.cursor[self.tab_index] = selectable[next];
    }

    /// Cycles the host filter: all, then each host in turn.
    pub fn next_host(&mut self, hosts: &[String]) {
        self.filter.host = match &self.filter.host {
            None => hosts.first().cloned(),
            Some(h) => hosts
                .iter()
                .position(|x| x == h)
                .and_then(|i| hosts.get(i + 1))
                .cloned(),
        };
        self.status = format!(
            "host: {}",
            self.filter.host.as_deref().unwrap_or("all hosts")
        );
    }

    /// What `key` does, given the page's `rows` and the `view` they came from.
    pub fn key(&mut self, key: Key, rows: &[Row], view: &View) -> Outcome {
        if let Some(c) = &self.confirm {
            return match key {
                Key::Enter | Key::Char('y') => {
                    let command = c.command.clone();
                    self.confirm = None;
                    Outcome::Run(command)
                }
                Key::Escape | Key::Char('n') => {
                    self.confirm = None;
                    self.status = "cancelled".into();
                    Outcome::Redraw
                }
                _ => Outcome::Same,
            };
        }
        if self.searching {
            match key {
                Key::Enter | Key::Escape | Key::Up | Key::Down => self.searching = false,
                Key::Backspace => {
                    self.filter.text.pop();
                }
                Key::Char(c) => self.filter.text.push(c),
                _ => return Outcome::Same,
            }
            if key == Key::Escape {
                self.filter.text.clear();
            }
            return Outcome::Redraw;
        }
        match key {
            Key::Up => self.step(rows, -1),
            Key::Down => self.step(rows, 1),
            Key::PageUp => self.step(rows, -(PAGE as isize)),
            Key::PageDown => self.step(rows, PAGE as isize),
            Key::Home => self.step(rows, isize::MIN / 2),
            Key::End => self.step(rows, isize::MAX / 2),
            Key::Tab => self.tab_index = (self.tab_index + 1) % Tab::ALL.len(),
            Key::Char(c @ '1'..='5') => self.tab_index = c as usize - '1' as usize,
            Key::Char('/') => self.searching = true,
            Key::Char('q') => return Outcome::Quit,
            Key::Escape if !self.filter.text.is_empty() => self.filter.text.clear(),
            Key::Escape => return Outcome::Same,
            Key::Char('h') => {
                let hosts: Vec<String> = view.hosts.iter().map(|h| h.host.clone()).collect();
                self.next_host(&hosts);
            }
            Key::Enter | Key::Char('a') => return self.ask(rows, view, RESPONSE_APPROVE),
            Key::Char('d') => return self.ask(rows, view, RESPONSE_DENY),
            _ => return Outcome::Same,
        }
        Outcome::Redraw
    }

    /// Opens the confirmation for answering the selected agent, when it waits for a person.
    fn ask(&mut self, rows: &[Row], view: &View, response: &str) -> Outcome {
        let item = self.selected(rows).and_then(|i| rows[i].item());
        let Some(Item::Agent { host, agent }) = item else {
            return Outcome::Same;
        };
        let Some(command) = respond(view, host, agent, response) else {
            self.status = "only an agent waiting for a person can be answered".into();
            return Outcome::Redraw;
        };
        let a = &view.hosts[host].agents[agent];
        self.confirm = Some(Confirm {
            question: format!(
                "{} {}@{}?\n{}",
                if response == RESPONSE_DENY {
                    "Deny"
                } else {
                    "Approve"
                },
                a.name,
                view.hosts[host].host,
                a.detail
            ),
            command,
        });
        Outcome::Redraw
    }
}

/// Whether the agent waits for a person's answer.
pub fn is_waiting(view: &View, host: usize, agent: usize) -> bool {
    let a = &view.hosts[host].agents[agent];
    a.live && a.status == "waiting"
}

/// The `agent approve|deny` command for an agent waiting for a person, else `None`.
pub fn respond(view: &View, host: usize, agent: usize, response: &str) -> Option<Command> {
    if !is_waiting(view, host, agent) {
        return None;
    }
    let a = &view.hosts[host].agents[agent];
    Some(Command::from_action(Action::Respond {
        host: (!is_local(view, host)).then(|| view.hosts[host].host.clone()),
        agent: a.name.clone(),
        response: response.to_string(),
        expect_tool: (!a.tool.is_empty()).then(|| a.tool.clone()),
    }))
}
