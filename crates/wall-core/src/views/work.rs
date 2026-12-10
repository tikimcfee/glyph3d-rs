//! The Tasks and Decisions views: the fleet's tasks by state and the decisions asked of a
//! person, each row opening its detail page. A task's page acts on it as far as the task store
//! offers (claim, release, unblock, review, done, cancel); a decision's page drafts a person's
//! answer (an option, their words) and stages it in a terminal for them to send.

use ui_kit::{
    Action, Badge, Block, Choice, Detail, Fact, FieldBlock, Intent, ListView, Row, SearchField,
    Section, Tone, Toolbar,
};

use super::{section, verb, AnswerDraft, ShellInput};
use crate::fleet::{
    filter_sort_decisions, filter_sort_tasks, FleetDecision, FleetPanelData, FleetTask, TaskOffers,
};

/// The most notes a detail page shows (the latest).
const NOTES_SHOWN: usize = 20;

/// The tone a task's state is drawn in.
fn task_tone(state: &str) -> Tone {
    match state {
        "blocked" => Tone::Warn,
        "in_progress" => Tone::Info,
        "review" => Tone::Accent,
        "green" | "landed" | "installed" | "done" => Tone::Ok,
        "open" => Tone::Idle,
        _ => Tone::Neutral,
    }
}

/// A state as a person reads it: `in_progress` → `in progress`.
fn state_words(state: &str) -> String {
    state.replace('_', " ")
}

/// `in_progress` → `In progress`.
fn state_title(state: &str) -> String {
    let words = state_words(state);
    let mut chars = words.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or("")
}

/// The search field and the Open / All toggle above Tasks and Decisions.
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

/// What a list says before the fleet's work has been read, or when nothing matches.
fn empty_note(input: &ShellInput<'_>, what: &str) -> String {
    match input.work {
        None if input.bus.reason.is_empty() => format!("Reading the {what}…"),
        None => input.bus.reason.clone(),
        Some(_) if !input.state.filter.trim().is_empty() => format!("No {what} match"),
        Some(_) if input.state.show_closed => format!("No {what} yet"),
        Some(_) => format!("No open {what}"),
    }
}

fn task_offers(
    input: &ShellInput<'_>,
    task: &FleetTask,
    decisions: &[FleetDecision],
) -> TaskOffers {
    input.work_data.task_details.get(&task.id).map_or_else(
        || FleetPanelData::fallback_task_offers(task, decisions),
        |d| d.offers.clone(),
    )
}

/// The Tasks view: one section a state, blocked first, then in progress, review, green, open
/// (and the closed, when listing all).
pub(super) fn tasks_list(input: &ShellInput<'_>) -> ListView {
    let state = input.state;
    let mut sections: Vec<Section> = Vec::new();
    if let Some(work) = input.work {
        let mut by_state: Vec<(String, Vec<Row>)> = Vec::new();
        for i in filter_sort_tasks(&work.tasks, &state.filter, state.show_closed) {
            let task = &work.tasks[i];
            let offers = task_offers(input, task, &work.decisions);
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
            if task.blocked_by_decision {
                row.badge = Some(Badge::new("decision", Tone::Warn));
            }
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
        sections = by_state
            .into_iter()
            .map(|(st, rows)| section(state, &format!("state:{st}"), &state_title(&st), rows))
            .collect();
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
    let offers = task_offers(input, task, &work.decisions);
    let decisions: Vec<&FleetDecision> =
        work.decisions.iter().filter(|d| d.item_id == id).collect();
    let mut blocks = Vec::new();
    if task.state == "blocked" {
        let mut actions: Vec<Action> = decisions
            .iter()
            .filter(|d| d.is_open() && d.blocking)
            .map(|d| {
                Action::new(
                    format!("decision:{}", d.id),
                    format!("Answer {}", d.id),
                    verb(["wall.view.decision", &d.id]),
                )
                .primary()
            })
            .collect();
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
        if !d.green_revision.is_empty() {
            facts.push(Fact::new("Green at", d.green_revision.clone()).mono());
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
    if !decisions.is_empty() {
        blocks.push(Block::Rows {
            title: "Decisions".to_owned(),
            rows: decisions.iter().map(|d| decision_row(d)).collect(),
            empty: None,
        });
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
        offers.to_review.ready,
        "review",
        "To review",
        verb(["wall.task.update", id, "--state", "review"]),
    );
    act(
        offers.done.ready,
        "done",
        "Done",
        verb(["wall.task.done", id]),
    );
    act(
        offers.release.ready,
        "release",
        "Release",
        verb(["wall.task.update", id, "--release"]),
    );
    // Destructive: it asks first (a dialog).
    act(
        offers.cancel.ready,
        "cancel",
        "Cancel",
        verb(["wall.view.confirm", "cancel", id]),
    );
    // The step forward (claim, review, done) is the filled one; releasing and cancelling
    // never are.
    if let Some(first) = actions
        .first_mut()
        .filter(|a| matches!(a.id.as_str(), "claim" | "review" | "done"))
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

const fn decision_tone(d: &FleetDecision) -> Tone {
    match (d.status.as_bytes(), d.blocking) {
        (b"open", true) => Tone::Warn,
        (b"open", false) => Tone::Info,
        _ => Tone::Idle,
    }
}

fn decision_row(d: &FleetDecision) -> Row {
    let mut sub = vec![d.id.as_str()];
    if !d.kind.is_empty() {
        sub.push(&d.kind);
    }
    if !d.item_id.is_empty() {
        sub.push(&d.item_id);
    }
    Row {
        id: d.id.clone(),
        dot: Some(decision_tone(d)),
        title: first_line(&d.question).to_owned(),
        subtitle: Some(sub.join(" · ")),
        badge: (!d.is_open()).then(|| Badge::new(d.status.clone(), Tone::Idle)),
        open: Some(verb(["wall.view.decision", &d.id])),
        ..Row::default()
    }
}

/// The Decisions view: what blocks work first, then the rest that are open (and the answered,
/// when listing all).
pub(super) fn decisions_list(input: &ShellInput<'_>) -> ListView {
    let state = input.state;
    let mut sections = Vec::new();
    if let Some(work) = input.work {
        let (mut blocking, mut open, mut answered) = (Vec::new(), Vec::new(), Vec::new());
        for i in filter_sort_decisions(&work.decisions, &state.filter, state.show_closed) {
            let d = &work.decisions[i];
            let row = decision_row(d);
            match (d.is_open(), d.blocking) {
                (true, true) => blocking.push(row),
                (true, false) => open.push(row),
                (false, _) => answered.push(row),
            }
        }
        for (id, title, rows) in [
            ("blocking", "Blocking work", blocking),
            ("open", "Open", open),
            ("answered", "Answered", answered),
        ] {
            if !rows.is_empty() {
                sections.push(section(state, &format!("decisions:{id}"), title, rows));
            }
        }
    }
    ListView {
        toolbar: toolbar(input, "decisions-filter", "Filter decisions", "All"),
        sections,
        empty: Some(empty_note(input, "decisions")),
    }
}

/// The verb staging `draft`'s answer: `wall.decision.answer <id> [--option <key>] -- <text>`.
pub(super) fn answer_intent(draft: &AnswerDraft) -> Intent {
    let mut parts = vec!["wall.decision.answer".to_owned(), draft.decision.clone()];
    if !draft.option.is_empty() {
        parts.push("--option".to_owned());
        parts.push(draft.option.clone());
    }
    parts.push("--".to_owned());
    parts.push(draft.text.trim().to_owned());
    Intent(parts)
}

/// A decision's detail page, or `None` when the fleet no longer lists it. An open one drafts
/// the answer; an answered one shows it.
pub(super) fn decision_detail(input: &ShellInput<'_>, id: &str) -> Option<Detail> {
    let work = input.work?;
    let dec = work.decisions.iter().find(|d| d.id == id)?;
    let detail = input.work_data.decision_details.get(id);
    let draft = input.state.answer.of(id);
    let mut blocks = vec![Block::Text {
        title: Some("Question".to_owned()),
        body: dec.question.clone(),
        mono: false,
    }];
    if let Some(rec) = detail
        .map(|d| d.recommendation.trim())
        .filter(|r| !r.is_empty())
    {
        blocks.push(Block::Callout {
            tone: Tone::Info,
            title: "Recommended".to_owned(),
            body: Some(rec.to_owned()),
            mono: false,
            actions: Vec::new(),
        });
    }
    let mut facts = Vec::new();
    if !dec.item_id.is_empty() {
        facts.push(Fact {
            link: work
                .tasks
                .iter()
                .any(|t| t.id == dec.item_id)
                .then(|| verb(["wall.view.task", &dec.item_id])),
            ..Fact::new("Task", dec.item_id.clone())
        });
    }
    if let Some(d) = detail {
        if !d.asked_by.is_empty() {
            facts.push(Fact::new("Asked by", d.asked_by.clone()));
        }
        if !d.asked_at.is_empty() {
            facts.push(Fact::new("Asked", d.asked_at.clone()));
        }
        if !d.needs.is_empty() {
            facts.push(Fact::new("Needs", d.needs.clone()));
        }
    }
    if !facts.is_empty() {
        blocks.push(Block::Facts(facts));
    }
    let mut actions = Vec::new();
    if dec.is_open() {
        if let Some(d) = detail.filter(|d| !d.options.is_empty()) {
            blocks.push(Block::Rows {
                title: "Options".to_owned(),
                rows: d
                    .options
                    .iter()
                    .map(|o| Row {
                        id: o.key.clone(),
                        title: if o.label.is_empty() {
                            o.key.clone()
                        } else {
                            o.label.clone()
                        },
                        subtitle: (!o.detail.is_empty()).then(|| o.detail.clone()),
                        meta: Some(o.key.clone()),
                        selected: draft.option == o.key,
                        open: Some(verb(["wall.view.answer", "option", id, &o.key])),
                        ..Row::default()
                    })
                    .collect(),
                empty: None,
            });
        }
        blocks.push(Block::Field(FieldBlock {
            id: format!("answer:{id}"),
            title: Some("Your answer".to_owned()),
            value: draft.text.clone(),
            placeholder: "In your own words; it is recorded as you write it".to_owned(),
            multiline: true,
            intent: verb(["wall.view.answer", "text", id]),
        }));
        if !draft.text.trim().is_empty() {
            actions.push(
                Action::new(
                    "stage",
                    "Stage answer…",
                    verb(["wall.view.confirm", "answer", id]),
                )
                .primary(),
            );
        }
    } else if let Some(d) = detail {
        let mut facts = Vec::new();
        if !d.chosen_option.is_empty() {
            facts.push(Fact::new("Option", d.chosen_option.clone()));
        }
        let by = [d.answered_by.as_str(), d.answered_host.as_str()]
            .iter()
            .filter(|s| !s.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join("@");
        if !by.is_empty() {
            facts.push(Fact::new("By", by));
        }
        if !d.answered_at.is_empty() {
            facts.push(Fact::new("At", d.answered_at.clone()));
        }
        if !d.proof_kind.is_empty() {
            facts.push(Fact::new("Proof", d.proof_kind.replace('_', " ")));
        }
        blocks.push(Block::Callout {
            tone: Tone::Ok,
            title: "Answered".to_owned(),
            body: (!d.answer_verbatim.is_empty()).then(|| d.answer_verbatim.clone()),
            mono: false,
            actions: Vec::new(),
        });
        if !facts.is_empty() {
            blocks.push(Block::Facts(facts));
        }
    }
    if let Some(d) = detail {
        let skip = d.notes.len().saturating_sub(NOTES_SHOWN);
        for note in d.notes.iter().skip(skip) {
            let who = if note.host.is_empty() {
                note.author.clone()
            } else {
                format!("{}@{}", note.author, note.host)
            };
            blocks.push(note_block(
                format!("note · {who} · {}", note.created_at),
                &note.body,
            ));
        }
    }
    let mut sub = Vec::new();
    if !dec.kind.is_empty() {
        sub.push(dec.kind.clone());
    }
    if dec.blocking {
        sub.push("blocks work".to_owned());
    }
    Some(Detail {
        back: Some(verb(["wall.view.back"])),
        title: id.to_owned(),
        subtitle: (!sub.is_empty()).then(|| sub.join(" · ")),
        dot: Some(decision_tone(dec)),
        badge: Some(Badge::new(dec.status.clone(), decision_tone(dec))),
        actions,
        blocks,
    })
}
