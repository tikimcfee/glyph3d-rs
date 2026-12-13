//! The Tasks view: the fleet's tasks by state (the work store's `open`, `active`, `blocked`,
//! `done`, `cancelled`), each row opening its detail page. A task's page acts on it as far as
//! the task store offers (claim, release, unblock, reopen, and done or cancel, which close it
//! with a resolution a person writes on the page).

use ui_kit::{
    Action, Badge, Block, Choice, Detail, Fact, FieldBlock, Intent, ListView, Row, SearchField,
    Section, Tone, Toolbar,
};

use super::{section, verb, ShellInput};
use crate::fleet::{filter_sort_tasks, FleetPanelData, FleetTask, TaskOffers};

/// The most notes a detail page shows (the latest).
const NOTES_SHOWN: usize = 20;

/// The tone a task's state is drawn in.
fn task_tone(state: &str) -> Tone {
    match state {
        "blocked" => Tone::Warn,
        "active" => Tone::Info,
        "done" => Tone::Ok,
        "open" => Tone::Idle,
        _ => Tone::Neutral,
    }
}

/// A state as a person reads it: `some_state` → `some state`.
fn state_words(state: &str) -> String {
    state.replace('_', " ")
}

/// `active` → `Active`.
fn state_title(state: &str) -> String {
    let words = state_words(state);
    let mut chars = words.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// The search field and the Open / All toggle above Tasks.
fn toolbar(input: &ShellInput<'_>, id: &str, placeholder: &str, all: &str) -> Toolbar {
    let state = input.state;
    let choice = |key: &str, label: &str, on: bool| Choice {
        id: key.to_owned(),
        label: label.to_owned(),
        on,
        intent: verb(["wall.view.list", key]),
    };
    Toolbar {
        search: Some(SearchField {
            id: id.to_owned(),
            value: state.filter.clone(),
            placeholder: placeholder.to_owned(),
            intent: verb(["wall.view.filter"]),
        }),
        segments: vec![
            choice("open", "Open", !state.show_closed),
            choice("all", all, state.show_closed),
        ],
        actions: Vec::new(),
    }
}

/// Why the task store's last read failed (a refused schema, an unreachable store), if it did.
fn tasks_error<'a>(input: &ShellInput<'a>) -> Option<&'a str> {
    Some(input.work_data.tasks_error.trim()).filter(|e| !e.is_empty())
}

/// What the read failure says over tasks still shown from an earlier read.
const TASKS_STALE: &str = "Couldn't refresh the tasks; these may be out of date";

/// What a list says before the fleet's work has been read, or when nothing matches.
fn empty_note(input: &ShellInput<'_>, what: &str) -> String {
    match input.work {
        None if !input.bus.reason.is_empty() => input.bus.reason.clone(),
        None => match tasks_error(input) {
            Some(err) => format!("Couldn't read the {what}: {err}"),
            None => format!("Reading the {what}…"),
        },
        Some(_) if !input.state.filter.trim().is_empty() => format!("No {what} match"),
        Some(_) if input.state.show_closed => format!("No {what} yet"),
        Some(_) => format!("No open {what}"),
    }
}

fn task_offers(input: &ShellInput<'_>, task: &FleetTask) -> TaskOffers {
    input.work_data.task_details.get(&task.id).map_or_else(
        || FleetPanelData::fallback_task_offers(task),
        |d| d.offers.clone(),
    )
}

/// The Tasks view: one section a state, blocked first, then active, open (and the closed,
/// when listing all).
pub(super) fn tasks_list(input: &ShellInput<'_>) -> ListView {
    let state = input.state;
    let mut sections: Vec<Section> = Vec::new();
    if let Some(work) = input.work {
        if let Some(err) = tasks_error(input) {
            sections.push(Section {
                count: None,
                rows: vec![Row {
                    id: "tasks-error".to_owned(),
                    dot: Some(Tone::Error),
                    title: TASKS_STALE.to_owned(),
                    subtitle: Some(err.to_owned()),
                    ..Row::default()
                }],
                ..section(state, "tasks-error", "Task store", Vec::new())
            });
        }
        let mut by_state: Vec<(String, Vec<Row>)> = Vec::new();
        for i in filter_sort_tasks(&work.tasks, &state.filter, state.show_closed) {
            let task = &work.tasks[i];
            let offers = task_offers(input, task);
            let mut row = Row {
                id: task.id.clone(),
                dot: Some(task_tone(&task.state)),
                title: task.title.clone(),
                subtitle: Some(if task.owner.is_empty() {
                    format!("{} · unowned", task.id)
                } else {
                    format!("{} · {}", task.id, task.owner)
                }),
                open: Some(verb(["wall.view.task", &task.id])),
                ..Row::default()
            };
            if offers.claim.ready {
                row.actions.push(Action::new(
                    "claim",
                    "Claim",
                    verb(["wall.task.claim", &task.id]),
                ));
            }
            match by_state.iter_mut().find(|(s, _)| *s == task.state) {
                Some((_, rows)) => rows.push(row),
                None => by_state.push((task.state.clone(), vec![row])),
            }
        }
        sections.extend(
            by_state
                .into_iter()
                .map(|(st, rows)| section(state, &format!("state:{st}"), &state_title(&st), rows)),
        );
    }
    ListView {
        toolbar: toolbar(input, "tasks-filter", "Filter tasks", "All"),
        sections,
        empty: Some(empty_note(input, "tasks")),
    }
}

/// What the task store says cancelling `task` does, for its dialog.
pub(super) fn cancel_confirm(input: &ShellInput<'_>, task: &str) -> String {
    input
        .work_data
        .task_details
        .get(task)
        .map(|d| d.offers.cancel_confirm.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("{task} closes as cancelled. Its notes stay."))
}

/// Closing `task` as done with `resolution`, which goes as written.
pub(super) fn done_intent(task: &str, resolution: &str) -> Intent {
    verb(["wall.task.done", task, "--resolution", resolution])
}

/// Cancelling `task` with `resolution`, which goes as written.
pub(super) fn cancel_intent(task: &str, resolution: &str) -> Intent {
    verb([
        "wall.task.update",
        task,
        "--state",
        "cancelled",
        "--resolution",
        resolution,
    ])
}

fn note_block(title: String, body: &str) -> Block {
    Block::Text {
        title: Some(title),
        body: body.to_owned(),
        mono: false,
    }
}

/// A task's detail page, or `None` when the fleet no longer lists it.
pub(super) fn task_detail(input: &ShellInput<'_>, id: &str) -> Option<Detail> {
    let work = input.work?;
    let task = work.tasks.iter().find(|t| t.id == id)?;
    let detail = input.work_data.task_details.get(id);
    let offers = task_offers(input, task);
    let mut blocks = Vec::new();
    if let Some(err) = tasks_error(input) {
        blocks.push(Block::Callout {
            tone: Tone::Error,
            title: TASKS_STALE.to_owned(),
            body: Some(err.to_owned()),
            mono: true,
            actions: Vec::new(),
        });
    }
    if task.state == "blocked" {
        let mut actions = Vec::new();
        if offers.unblock.ready {
            actions.push(Action::new(
                "unblock",
                "Unblock",
                verb(["wall.task.update", id, "--unblock"]),
            ));
        }
        blocks.push(Block::Callout {
            tone: Tone::Warn,
            title: "Blocked".to_owned(),
            body: (!task.blocked_reason.is_empty()).then(|| task.blocked_reason.clone()),
            mono: false,
            actions,
        });
    }
    let mut facts = vec![
        Fact {
            tone: Some(task_tone(&task.state)),
            ..Fact::new("State", state_words(&task.state))
        },
        Fact::new(
            "Owner",
            if task.owner.is_empty() {
                "unowned"
            } else {
                &task.owner
            },
        ),
        Fact::new("Priority", task.priority.to_string()),
    ];
    if !work.tasks_host.is_empty() {
        facts.push(Fact::new("Host", work.tasks_host.clone()));
    }
    if !task.source.is_empty() {
        facts.push(Fact::new("Source", task.source.clone()));
    }
    if let Some(d) = detail {
        if !d.parent_id.is_empty() {
            facts.push(Fact {
                link: Some(verb(["wall.view.task", &d.parent_id])),
                ..Fact::new("Part of", d.parent_id.clone())
            });
        }
        if !d.created_by.is_empty() || !d.created_at.is_empty() {
            let by = [d.created_by.as_str(), d.created_at.as_str()]
                .iter()
                .filter(|s| !s.is_empty())
                .copied()
                .collect::<Vec<_>>()
                .join(" · ");
            facts.push(Fact::new("Created", by));
        }
        if !d.check_rev.is_empty() {
            facts.push(Fact::new("Check passed at", d.check_rev.clone()).mono());
        }
        if !d.landed_rev.is_empty() {
            facts.push(Fact::new("Landed at", d.landed_rev.clone()).mono());
        }
        if !d.target_hosts.is_empty() {
            facts.push(Fact::new("Install on", d.target_hosts.join(", ")));
        }
        if !d.installed_hosts.is_empty() {
            facts.push(Fact::new("Installed on", d.installed_hosts.join(", ")));
        }
    }
    if !task.updated_at.is_empty() {
        facts.push(Fact::new("Updated", task.updated_at.clone()));
    }
    blocks.push(Block::Facts(facts));
    if let Some(body) = detail.map(|d| d.body.trim()).filter(|b| !b.is_empty()) {
        blocks.push(Block::Text {
            title: Some("Description".to_owned()),
            body: body.to_owned(),
            mono: false,
        });
    }
    if let Some(d) = detail.filter(|d| !d.resolution.trim().is_empty()) {
        let title = if d.outcome.is_empty() {
            "Resolution".to_owned()
        } else {
            format!("Resolution · {}", d.outcome.replace('_', " "))
        };
        blocks.push(note_block(title, &d.resolution));
    }
    if let Some(d) = detail {
        if !d.deps.is_empty() {
            blocks.push(Block::Rows {
                title: "Depends on".to_owned(),
                rows: d
                    .deps
                    .iter()
                    .map(|dep| {
                        let known = work.tasks.iter().find(|t| &t.id == dep);
                        Row {
                            id: dep.clone(),
                            dot: known.map(|t| task_tone(&t.state)),
                            title: known.map_or_else(|| dep.clone(), |t| t.title.clone()),
                            subtitle: known
                                .map(|t| format!("{} · {}", t.id, state_words(&t.state))),
                            open: Some(verb(["wall.view.task", dep])),
                            ..Row::default()
                        }
                    })
                    .collect(),
                empty: None,
            });
        }
        if !d.refs.is_empty() {
            blocks.push(Block::Rows {
                title: "Revisions".to_owned(),
                rows: d
                    .refs
                    .iter()
                    .map(|r| Row {
                        id: r.revision.clone(),
                        title: if r.subject.is_empty() {
                            r.revision.clone()
                        } else {
                            r.subject.clone()
                        },
                        subtitle: Some(
                            [r.revision.as_str(), r.source.as_str(), r.line.as_str()]
                                .iter()
                                .filter(|s| !s.is_empty())
                                .copied()
                                .collect::<Vec<_>>()
                                .join(" · "),
                        ),
                        meta: r.is_head.then(|| "head".to_owned()),
                        ..Row::default()
                    })
                    .collect(),
                empty: None,
            });
        }
        let skip = d.notes.len().saturating_sub(NOTES_SHOWN);
        for note in d.notes.iter().skip(skip) {
            let title = [note.kind.as_str(), &note.author, &note.created_at]
                .iter()
                .filter(|s| !s.is_empty())
                .copied()
                .collect::<Vec<_>>()
                .join(" · ");
            blocks.push(note_block(title, &note.body));
        }
    }
    // Closing (done or cancelled) takes a resolution: what changed, and the rev or file.
    let resolution = input.state.note.of(id).trim().to_owned();
    if offers.done.ready || offers.cancel.ready {
        blocks.push(Block::Field(FieldBlock {
            id: format!("task-resolution:{id}"),
            title: Some("Resolution".to_owned()),
            value: input.state.note.of(id).to_owned(),
            placeholder: "What changed, and the rev or file…".to_owned(),
            multiline: true,
            intent: verb(["wall.view.note", id]),
        }));
    }
    let written = !resolution.is_empty();
    let mut actions = Vec::new();
    let mut act = |ready: bool, id: &str, label: &str, intent: Intent| {
        if ready {
            actions.push(Action::new(id, label, intent));
        }
    };
    act(
        offers.claim.ready,
        "claim",
        "Claim",
        verb(["wall.task.claim", id]),
    );
    act(
        offers.done.ready && written,
        "done",
        "Done",
        done_intent(id, &resolution),
    );
    act(
        offers.reopen.ready,
        "reopen",
        "Reopen",
        verb(["wall.task.update", id, "--state", "open"]),
    );
    act(
        offers.release.ready,
        "release",
        "Release",
        verb(["wall.task.update", id, "--release"]),
    );
    // Destructive: it asks first (a dialog).
    act(
        offers.cancel.ready && written,
        "cancel",
        "Cancel…",
        verb(["wall.view.confirm", "cancel", id]),
    );
    // The step forward (claim, done, reopen) is the filled one; releasing and cancelling
    // never are.
    if let Some(first) = actions
        .first_mut()
        .filter(|a| matches!(a.id.as_str(), "claim" | "done" | "reopen"))
    {
        first.primary = true;
    }
    if let Some(cancel) = actions.iter_mut().find(|a| a.id == "cancel") {
        cancel.tone = Tone::Error;
    }
    Some(Detail {
        back: Some(verb(["wall.view.back"])),
        title: task.title.clone(),
        subtitle: Some(if task.owner.is_empty() {
            task.id.clone()
        } else {
            format!("{} · {}", task.id, task.owner)
        }),
        dot: Some(task_tone(&task.state)),
        badge: Some(Badge::new(state_words(&task.state), task_tone(&task.state))),
        actions,
        blocks,
    })
}
