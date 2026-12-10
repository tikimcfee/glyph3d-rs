//! The Usage and Data views: each host's quotas and spend by source, and what the fleet keeps
//! on disk by section, with a page to back it up and prune it (a dry run first, then a dialog).

use ui_kit::{
    Action, Block, Detail, FieldBlock, ListView, Meter, Row, SearchField, Section, Tone, Toolbar,
};

use super::{verb, ShellInput, ShellState};
use crate::fleet::{FleetDataLine, FleetTab, FleetUsageLevel, FleetUsageLine};

/// The Data view's page for backing up and pruning.
pub(super) const KEEP_PAGE: &str = "keep";
/// The note the prune page's days are drafted in.
pub(super) const PRUNE_DAYS: &str = "data/prune";

const fn level_tone(level: FleetUsageLevel) -> Tone {
    match level {
        FleetUsageLevel::Ok => Tone::Ok,
        FleetUsageLevel::Warn => Tone::Warn,
        FleetUsageLevel::Over => Tone::Error,
    }
}

fn filter_bar(state: &ShellState, id: &str, placeholder: &str) -> Toolbar {
    Toolbar {
        search: Some(SearchField {
            id: id.to_owned(),
            value: state.filter.clone(),
            placeholder: placeholder.to_owned(),
            intent: verb(["wall.view.filter"]),
        }),
        ..Toolbar::default()
    }
}

/// Whether `needle` (lower case) is in any of `fields`.
fn has(needle: &str, fields: &[&str]) -> bool {
    needle.is_empty() || fields.iter().any(|f| f.to_lowercase().contains(needle))
}

/// Sections being built from a host-and-heading stream of lines: a host's own section (its
/// note, and its lines before a heading), then one a heading. A heading's section left empty by
/// the filter is dropped, and a host's with it when nothing of the host's is left.
struct Grouper<'s> {
    state: &'s ShellState,
    prefix: &'static str,
    host: String,
    sections: Vec<Section>,
    open: Option<Section>,
    /// The open section is a host's: it shows even with no rows, heading what follows.
    open_is_host: bool,
    /// Where the current host's section is in `sections`, once closed.
    host_at: Option<usize>,
    /// The open section's heading matched the filter: all its lines show.
    keep_all: bool,
}

impl<'s> Grouper<'s> {
    const fn new(state: &'s ShellState, prefix: &'static str) -> Self {
        Self {
            state,
            prefix,
            host: String::new(),
            sections: Vec::new(),
            open: None,
            open_is_host: false,
            host_at: None,
            keep_all: false,
        }
    }

    fn close(&mut self) {
        if let Some(s) = self.open.take() {
            if self.open_is_host {
                self.host_at = Some(self.sections.len());
            }
            if !s.rows.is_empty() || self.open_is_host {
                self.sections.push(s);
            }
        }
        self.open_is_host = false;
    }

    /// The current host ends: its section goes when nothing came under it.
    fn end_host(&mut self) {
        self.close();
        if let Some(i) = self.host_at.take() {
            if i + 1 == self.sections.len() && self.sections[i].rows.is_empty() {
                self.sections.pop();
            }
        }
    }

    fn open_section(&mut self, title: String, heading: &str) {
        let id = format!("{}:{}:{heading}", self.prefix, self.host);
        self.open = Some(Section {
            title,
            collapsed: self.state.folded.contains(&id),
            toggle: Some(verb(["wall.view.fold", &id])),
            id,
            ..Section::default()
        });
    }

    fn start(&mut self, heading: &str, keep_all: bool) {
        self.close();
        self.open_section(heading.to_owned(), heading);
        self.keep_all = keep_all;
    }

    fn host(&mut self, title: &str, name: &str) {
        self.end_host();
        name.clone_into(&mut self.host);
        self.open_section(title.to_owned(), "");
        self.open_is_host = true;
        self.keep_all = false;
    }

    fn push(&mut self, row: Row) {
        if self.open.is_none() {
            self.open_section("General".to_owned(), "");
        }
        if let Some(s) = self.open.as_mut() {
            s.rows.push(row);
            s.count = Some(s.rows.len());
        }
    }

    fn finish(mut self) -> Vec<Section> {
        self.end_host();
        self.sections
    }
}

/// A host's own row: unreachable, or its note.
fn host_row(name: &str, note: &str, reachable: bool, warn: bool) -> Option<Row> {
    let (dot, title) = if !reachable {
        (Tone::Error, format!("{name} is unreachable"))
    } else if !note.is_empty() {
        (if warn { Tone::Warn } else { Tone::Idle }, note.to_owned())
    } else {
        return None;
    };
    Some(Row {
        id: format!("host:{name}"),
        dot: Some(dot),
        title,
        subtitle: (!reachable && !note.is_empty()).then(|| note.to_owned()),
        ..Row::default()
    })
}

fn empty_note(input: &ShellInput<'_>, tab: FleetTab, what: &str, any: bool) -> String {
    if !input.work_data.is_tab_loaded(tab) && !any {
        if input.bus.reason.is_empty() {
            format!("Reading {what}…")
        } else {
            input.bus.reason.clone()
        }
    } else if !input.state.filter.trim().is_empty() {
        format!("No {what} match")
    } else {
        format!("No {what} reported")
    }
}

/// The Usage view: a section a source (a provider and plan), its limits as meters in the
/// tone of how full they are, its items and notes. Under a filter, the limits and items that
/// match (a matching source keeps all of its), and every note.
pub(super) fn usage_list(input: &ShellInput<'_>) -> ListView {
    let state = input.state;
    let lines = &input.work_data.usage;
    let needle = state.filter.trim().to_lowercase();
    let mut g = Grouper::new(state, "usage");
    for (i, line) in lines.iter().enumerate() {
        match line {
            FleetUsageLine::Host {
                name,
                note,
                warn,
                reachable,
            } => {
                g.host(name, name);
                if let Some(row) = host_row(name, note, *reachable, *warn) {
                    g.push(row);
                }
            }
            FleetUsageLine::Heading { title, summary } => {
                let heading = if summary.is_empty() {
                    title.clone()
                } else {
                    format!("{title} · {summary}")
                };
                g.start(&heading, !needle.is_empty() && has(&needle, &[title]));
            }
            FleetUsageLine::Limit {
                label,
                value,
                share,
                level,
                resets,
                resets_in,
            } => {
                if !g.keep_all && !has(&needle, &[label]) {
                    continue;
                }
                let when: Vec<&str> = [resets.as_str(), resets_in.as_str()]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect();
                g.push(Row {
                    id: format!("usage:{i}"),
                    dot: Some(level_tone(*level)),
                    title: label.clone(),
                    subtitle: (!when.is_empty()).then(|| format!("resets {}", when.join(" · "))),
                    meta: Some(value.clone()),
                    meter: Some(Meter::of(*share, level_tone(*level))),
                    ..Row::default()
                });
            }
            FleetUsageLine::Item {
                name,
                value,
                detail,
            } => {
                if !g.keep_all && !has(&needle, &[name, detail]) {
                    continue;
                }
                g.push(Row {
                    id: format!("usage:{i}"),
                    title: name.clone(),
                    subtitle: (!detail.is_empty()).then(|| detail.clone()),
                    meta: Some(value.clone()),
                    ..Row::default()
                });
            }
            FleetUsageLine::Note { text, bad } => g.push(Row {
                id: format!("usage:{i}"),
                dot: Some(if *bad { Tone::Error } else { Tone::Warn }),
                title: text.clone(),
                ..Row::default()
            }),
        }
    }
    ListView {
        toolbar: filter_bar(state, "usage-filter", "Filter limits"),
        sections: g.finish(),
        empty: Some(empty_note(
            input,
            FleetTab::Usage,
            "usage",
            !lines.is_empty(),
        )),
    }
}

/// The Data view: Back up and prune first, then a section a heading of what each host keeps,
/// its items with their share of the whole as a meter. Under a filter, the items that match
/// (a matching heading keeps all of its), and every note.
pub(super) fn data_list(input: &ShellInput<'_>) -> ListView {
    let state = input.state;
    let lines = &input.work_data.data;
    let needle = state.filter.trim().to_lowercase();
    let mut g = Grouper::new(state, "data");
    for (i, line) in lines.iter().enumerate() {
        match line {
            FleetDataLine::Host {
                name,
                note,
                reachable,
                local,
            } => {
                let shown = if *local {
                    format!("{name} (this host)")
                } else {
                    name.clone()
                };
                g.host(&shown, name);
                if let Some(row) = host_row(name, note, *reachable, false) {
                    g.push(row);
                }
            }
            FleetDataLine::Heading { title, summary } => {
                let heading = if summary.is_empty() {
                    title.clone()
                } else {
                    format!("{title} · {summary}")
                };
                g.start(&heading, !needle.is_empty() && has(&needle, &[title]));
            }
            FleetDataLine::Item {
                name,
                value,
                detail,
                share,
                top,
            } => {
                if !g.keep_all && !has(&needle, &[name, detail]) {
                    continue;
                }
                g.push(Row {
                    id: format!("data:{i}"),
                    title: name.clone(),
                    subtitle: (!detail.is_empty()).then(|| detail.clone()),
                    meta: Some(value.clone()),
                    meter: share
                        .map(|s| Meter::of(s, if *top { Tone::Accent } else { Tone::Info })),
                    ..Row::default()
                });
            }
            FleetDataLine::Note { text } => g.push(Row {
                id: format!("data:{i}"),
                dot: Some(Tone::Warn),
                title: text.clone(),
                ..Row::default()
            }),
        }
    }
    let mut sections = vec![Section {
        id: "data:keep".to_owned(),
        title: "Keep".to_owned(),
        rows: vec![Row {
            id: KEEP_PAGE.to_owned(),
            title: "Back up and prune".to_owned(),
            subtitle: Some("This host's agent data".to_owned()),
            open: Some(verb(["wall.view.data", KEEP_PAGE])),
            selected: state.detail.as_deref() == Some(KEEP_PAGE),
            ..Row::default()
        }],
        ..Section::default()
    }];
    sections.extend(g.finish());
    if sections.len() == 1 {
        sections.push(Section {
            id: "data:none".to_owned(),
            title: "Data".to_owned(),
            empty: Some(empty_note(input, FleetTab::Data, "data", !lines.is_empty())),
            ..Section::default()
        });
    }
    ListView {
        toolbar: filter_bar(state, "data-filter", "Filter data"),
        sections,
        empty: None,
    }
}

/// The days the prune page's field holds, when they are a whole number above zero.
pub(super) fn prune_days(state: &ShellState) -> Option<u32> {
    state
        .note
        .of(PRUNE_DAYS)
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|d| *d > 0)
}

/// The Back up and prune page: a back-up; the days to keep and a dry run of the prune; then
/// the dry run's preview with Prune, which asks first. The feed drops a preview that is too
/// old to trust, so one shown is current.
pub(super) fn data_detail(input: &ShellInput<'_>, page: &str) -> Option<Detail> {
    if page != KEEP_PAGE {
        return None;
    }
    let state = input.state;
    let days = prune_days(state);
    let mut actions = vec![Action::new(
        "backup",
        "Back up",
        verb(["wall.fleet.backup"]),
    )];
    if let Some(d) = days {
        actions.push(Action::new(
            "dry-run",
            "Dry run",
            verb(["wall.fleet.prune", &d.to_string(), "--dry-run", "--preview"]),
        ));
    }
    let mut blocks = vec![Block::Field(FieldBlock {
        id: "data-prune-days".to_owned(),
        title: Some("Prune data older than (days)".to_owned()),
        value: state.note.of(PRUNE_DAYS).to_owned(),
        placeholder: "30".to_owned(),
        multiline: false,
        intent: verb(["wall.view.note", PRUNE_DAYS]),
    })];
    if let Some(p) = &input.work_data.prune_preview {
        blocks.push(Block::Callout {
            tone: Tone::Warn,
            title: p.title.clone(),
            body: (!p.body.is_empty()).then(|| p.body.clone()),
            mono: true,
            actions: vec![Action::new(
                "prune",
                "Prune…",
                verb(["wall.view.confirm", "prune", &p.days.to_string()]),
            )
            .tone(Tone::Error)],
        });
    }
    if let Some(said) = input.work_data.last_action_output.as_ref() {
        blocks.push(Block::Text {
            title: Some("Last".to_owned()),
            body: said.clone(),
            mono: true,
        });
    }
    Some(Detail {
        back: Some(verb(["wall.view.back"])),
        title: "Back up and prune".to_owned(),
        subtitle: Some("This host's agent data".to_owned()),
        actions,
        blocks,
        ..Detail::default()
    })
}
