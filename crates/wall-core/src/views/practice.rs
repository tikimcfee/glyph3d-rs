//! The Practice view: the practice store's files, proposals and changes, as the bus serves
//! them (`FleetPanelData::practice`), with a page for each and one for the store's status.
//!
//! What the old Practice tab does, on the kit: a file's page edits it (one edit at a time,
//! saved through a dialog; a boundary file's dialog is a danger one; a draft on a file that
//! moved can't save until it is reloaded or kept) and proposes a change to it; a proposal's
//! page accepts (through a dialog), edits to accept, declines (through a dialog) or comments.
//! A wall that may not edit offers no edit and says why.
//!
//! What a person writes is kept by the wall ([`PracticeDrafts`], not stored), and the views
//! read it: a draft the store now holds is done, as is a proposal or a comment the store now
//! lists, so a page shows no stale form after its verb went through.

use ui_kit::{
    Action, Badge, Block, Choice, Detail, EditorBlock, Fact, FieldBlock, Intent, ListView, Modal,
    Row, SearchField, Tone, Toolbar,
};

use super::{section, verb, ShellInput};
use crate::fleet::FleetTab;
use crate::practice::{
    answer_argv, draft_state, edit_argv, edit_to_accept_blocked, filter_changelog, filter_files,
    filter_proposals, kb, kind_heading, line_changes, propose_argv, short, size_text, DraftState,
    FleetPractice, PracticeChangelogEntry, PracticeDraft, PracticeItem, PracticeProposal,
    BOUNDARY_NOTE, EDIT_TAKES_STORE_HOST,
};

/// A proposal a person is writing for one file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProposeDraft {
    pub path: String,
    /// Verbatim, as typed.
    pub what: String,
    pub why: String,
}

/// What a person is writing in the Practice view, kept by the wall while they write it (lost
/// with the wall, as the old tab's were): one edit, and one proposal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PracticeDrafts {
    pub edit: Option<PracticeDraft>,
    pub propose: Option<ProposeDraft>,
}

/// A change to the Practice view's drafts (`wall.view.practice.edit` and `.propose`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PracticeCmd {
    /// Start editing `path` from `text`, its content at `base`; for an edit that accepts a
    /// proposal, its id and the why it starts with. An edit already accepting that proposal
    /// is reopened as it stands.
    Edit {
        path: String,
        base: String,
        text: String,
        proposal: i64,
        why: String,
    },
    /// The edit's text, as typed.
    Text {
        path: String,
        text: String,
    },
    /// The edit's why, as typed.
    Why {
        path: String,
        text: String,
    },
    /// Drop the edit's text for the file as it now is.
    Reload {
        path: String,
        base: String,
        text: String,
    },
    /// Keep the edit's text over the file as it now is (saving it replaces that version).
    Keep {
        path: String,
        base: String,
    },
    Discard,
    /// Start an empty proposal for `path`.
    Propose(String),
    ProposeWhat {
        path: String,
        text: String,
    },
    ProposeWhy {
        path: String,
        text: String,
    },
    ProposeClose,
}

impl PracticeDrafts {
    /// Apply `cmd`. A change to a draft for another file than the one being written is
    /// dropped.
    pub fn apply(&mut self, cmd: PracticeCmd) {
        match cmd {
            PracticeCmd::Edit {
                path,
                base,
                text,
                proposal,
                why,
            } => {
                let reopen = proposal > 0
                    && self
                        .edit
                        .as_ref()
                        .is_some_and(|d| d.path == path && d.proposal == proposal);
                if !reopen {
                    self.edit = Some(PracticeDraft {
                        path,
                        base_blob: base,
                        text,
                        why,
                        proposal,
                    });
                }
            }
            PracticeCmd::Text { path, text } => {
                if let Some(d) = self.edit.as_mut().filter(|d| d.path == path) {
                    d.text = text;
                }
            }
            PracticeCmd::Why { path, text } => {
                if let Some(d) = self.edit.as_mut().filter(|d| d.path == path) {
                    d.why = text;
                }
            }
            PracticeCmd::Reload { path, base, text } => {
                if let Some(d) = self.edit.as_mut().filter(|d| d.path == path) {
                    d.base_blob = base;
                    d.text = text;
                }
            }
            PracticeCmd::Keep { path, base } => {
                if let Some(d) = self.edit.as_mut().filter(|d| d.path == path) {
                    d.base_blob = base;
                }
            }
            PracticeCmd::Discard => self.edit = None,
            PracticeCmd::Propose(path) => {
                self.propose = Some(ProposeDraft {
                    path,
                    ..ProposeDraft::default()
                });
            }
            PracticeCmd::ProposeWhat { path, text } => {
                if let Some(d) = self.propose.as_mut().filter(|d| d.path == path) {
                    d.what = text;
                }
            }
            PracticeCmd::ProposeWhy { path, text } => {
                if let Some(d) = self.propose.as_mut().filter(|d| d.path == path) {
                    d.why = text;
                }
            }
            PracticeCmd::ProposeClose => self.propose = None,
        }
    }
}

// ── What the drafts mean against what the bus serves ────────────────────────

/// The edit in progress, unless the store now holds its text (it was saved: done).
fn live_edit<'a>(input: &ShellInput<'a>, p: &FleetPractice) -> Option<&'a PracticeDraft> {
    input
        .state
        .practice
        .edit
        .as_ref()
        .filter(|d| draft_state(p, d) != DraftState::Saved)
}

/// The proposal being written for `path`, unless the store now lists it (it was sent).
fn live_proposal<'a>(
    input: &ShellInput<'a>,
    p: &FleetPractice,
    path: &str,
) -> Option<&'a ProposeDraft> {
    input
        .state
        .practice
        .propose
        .as_ref()
        .filter(|d| d.path == path)
        .filter(|d| {
            !p.proposals.iter().any(|pr| {
                pr.is_open()
                    && pr.path == d.path
                    && pr.what == d.what.trim()
                    && pr.why == d.why.trim()
            })
        })
}

/// What a proposal that may loosen a boundary says, on its page and in its accept dialog.
const LOOSENS_NOTE: &str = "It touches a security or approval boundary: a change that loosens \
     it against the baseline needs a person's yes.";

/// A proposal's page name.
fn proposal_item(pr: &PracticeProposal) -> String {
    format!("proposal:{}", pr.id)
}

/// The note a person is writing on `pr`, unless it is the comment it last got (it was sent).
fn proposal_note<'a>(input: &ShellInput<'a>, pr: &PracticeProposal) -> &'a str {
    let note = input.state.note.of(&proposal_item(pr));
    let sent = pr
        .notes
        .last()
        .is_some_and(|n| n.kind == "comment" && n.text == note.trim());
    if sent {
        ""
    } else {
        note
    }
}

fn file_item(path: &str) -> String {
    format!("file:{path}")
}

fn open_item(item: &str) -> Intent {
    verb(["wall.view.practice", item])
}

fn edit_verb<const N: usize>(parts: [&str; N]) -> Intent {
    let mut v = vec!["wall.view.practice.edit".to_owned()];
    v.extend(parts.iter().map(|s| (*s).to_owned()));
    Intent(v)
}

fn propose_verb<const N: usize>(parts: [&str; N]) -> Intent {
    let mut v = vec!["wall.view.practice.propose".to_owned()];
    v.extend(parts.iter().map(|s| (*s).to_owned()));
    Intent(v)
}

/// Editing `item` from its content as the store has it (accepting `proposal` with `why`).
fn start_edit(item: &PracticeItem, proposal: i64, why: &str) -> Intent {
    edit_verb([
        "start",
        &item.path,
        &item.blob,
        &proposal.to_string(),
        why,
        &item.content,
    ])
}

fn joined(parts: &[&str]) -> String {
    parts
        .iter()
        .filter(|p| !p.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(" · ")
}

// ── Tones ───────────────────────────────────────────────────────────────────

fn file_tone(p: &FleetPractice, item: &PracticeItem) -> Tone {
    if p.rubbing_count(&item.path) > 0 || item.changed_since_baseline {
        Tone::Warn
    } else {
        Tone::Idle
    }
}

/// A file's one badge: friction citing it, else a change since the baseline, else that it is
/// a boundary.
fn file_badge(p: &FleetPractice, item: &PracticeItem) -> Option<Badge> {
    let rub = p.rubbing_count(&item.path);
    if rub > 0 {
        Some(Badge::new(format!("{rub} friction"), Tone::Warn))
    } else if item.changed_since_baseline {
        Some(Badge::new("changed since baseline", Tone::Warn))
    } else if item.boundary {
        Some(Badge::new("boundary", Tone::Error))
    } else {
        None
    }
}

fn proposal_tone(pr: &PracticeProposal) -> Tone {
    match pr.status.as_str() {
        "open" if pr.loosens_boundary_candidate => Tone::Error,
        "open" => Tone::Warn,
        "accepted" => Tone::Ok,
        _ => Tone::Idle,
    }
}

fn change_tone(e: &PracticeChangelogEntry) -> Tone {
    if e.measure_open {
        Tone::Warn
    } else if !e.result.trim().is_empty() {
        Tone::Ok
    } else {
        Tone::Idle
    }
}

fn change_badge(e: &PracticeChangelogEntry) -> Option<Badge> {
    if e.measure_open {
        Some(Badge::new("measure open", Tone::Warn))
    } else if !e.result.trim().is_empty() {
        Some(Badge::new("measured", Tone::Ok))
    } else {
        None
    }
}

fn store_tone(p: &FleetPractice) -> Tone {
    let behind = !p.unpublished.is_empty()
        || p.agents.iter().any(|a| a.stale)
        || p.hosts.iter().any(|h| h.reachable && h.drift);
    if !p.read_error.is_empty() || !p.baseline.changed_boundary_paths.is_empty() {
        Tone::Error
    } else if behind {
        Tone::Warn
    } else {
        Tone::Ok
    }
}

// ── The list ────────────────────────────────────────────────────────────────

fn toolbar(input: &ShellInput<'_>) -> Toolbar {
    let state = input.state;
    let choice = |key: &str, label: &str, on: bool| Choice {
        id: key.to_owned(),
        label: label.to_owned(),
        on,
        intent: verb(["wall.view.list", key]),
    };
    Toolbar {
        search: Some(SearchField {
            id: "practice-filter".to_owned(),
            value: state.filter.clone(),
            placeholder: "Filter files, proposals and changes".to_owned(),
            intent: verb(["wall.view.filter"]),
        }),
        segments: vec![
            choice("open", "Open", !state.show_closed),
            choice("all", "All", state.show_closed),
        ],
        actions: Vec::new(),
    }
}

/// The store's row, a failed read's, and the edit in progress's.
fn store_rows(input: &ShellInput<'_>, p: &FleetPractice) -> Vec<Row> {
    let stale = p.agents.iter().filter(|a| a.stale).count();
    let unpublished = format!("{} unpublished", p.unpublished.len());
    let stale_text = format!("{stale} stale");
    let head = format!("head {}", short(&p.head));
    let published = format!("published v{}", p.published_ver);
    let mut rows = vec![Row {
        id: "status".to_owned(),
        dot: Some(store_tone(p)),
        title: format!("{} on {}", p.store_id, p.store_host),
        subtitle: Some(joined(&[
            &head,
            &published,
            if stale > 0 { &stale_text } else { "" },
            if p.editable { "" } else { "read-only here" },
        ])),
        badge: (!p.unpublished.is_empty()).then(|| Badge::new(unpublished, Tone::Warn)),
        selected: input.state.detail.as_deref() == Some("status"),
        open: Some(open_item("status")),
        ..Row::default()
    }];
    if !p.read_error.is_empty() {
        rows.push(Row {
            id: "read-error".to_owned(),
            dot: Some(Tone::Error),
            title: "Couldn't refresh the practice store; this may be out of date".to_owned(),
            subtitle: Some(p.read_error.clone()),
            ..Row::default()
        });
    }
    if let Some(d) = live_edit(input, p) {
        let discard = Action::new("discard", "Discard", edit_verb(["discard"]));
        rows.push(match draft_state(p, d) {
            DraftState::Gone => Row {
                id: "edit".to_owned(),
                dot: Some(Tone::Warn),
                title: format!(
                    "Your edit of {} has no file to save to: it is gone from the store.",
                    d.path
                ),
                actions: vec![discard],
                ..Row::default()
            },
            state => Row {
                id: "edit".to_owned(),
                dot: Some(Tone::Warn),
                title: format!("Editing {}", d.path),
                subtitle: Some(
                    if state == DraftState::Moved {
                        "The file changed on the store since you started."
                    } else {
                        "One edit at a time."
                    }
                    .to_owned(),
                ),
                actions: vec![discard],
                open: Some(open_item(&file_item(&d.path))),
                ..Row::default()
            },
        });
    }
    rows
}

/// The Practice view: the store (with a failed read and the edit in progress), its proposals
/// (the open first; the closed only when listing all), its files by kind, and its changes,
/// newest first.
pub(super) fn practice_list(input: &ShellInput<'_>) -> ListView {
    let state = input.state;
    let Some(p) = input.work_data.practice.as_ref() else {
        let empty = if input.work_data.is_tab_loaded(FleetTab::Practice) {
            "This bus serves no practice store view.".to_owned()
        } else if input.bus.reason.is_empty() {
            "Reading the practice store…".to_owned()
        } else {
            input.bus.reason.clone()
        };
        return ListView {
            toolbar: toolbar(input),
            sections: Vec::new(),
            empty: Some(empty),
        };
    };
    let selected = |item: &str| state.detail.as_deref() == Some(item);
    let mut sections = vec![section(
        state,
        "practice:store",
        "Store",
        store_rows(input, p),
    )];

    let proposals: Vec<Row> = filter_proposals(p, &state.filter)
        .into_iter()
        .map(|i| &p.proposals[i])
        .filter(|pr| pr.is_open() || state.show_closed)
        .map(|pr| {
            let item = proposal_item(pr);
            let id = format!("#{}", pr.id);
            Row {
                id: item.clone(),
                dot: Some(proposal_tone(pr)),
                title: pr.what.clone(),
                subtitle: Some(joined(&[&id, &pr.path, &pr.proposed_by])),
                badge: if pr.loosens_boundary_candidate && pr.is_open() {
                    Some(Badge::new("loosens a boundary?", Tone::Error))
                } else if pr.is_open() {
                    None
                } else {
                    Some(Badge::new(pr.status.clone(), proposal_tone(pr)))
                },
                selected: selected(&item),
                open: Some(open_item(&item)),
                ..Row::default()
            }
        })
        .collect();
    let mut proposals_section = section(state, "practice:proposals", "Proposals", proposals);
    proposals_section.empty = Some(if state.show_closed {
        "No proposals".to_owned()
    } else {
        "No open proposals".to_owned()
    });
    sections.push(proposals_section);

    let mut kinds: Vec<(String, Vec<Row>)> = Vec::new();
    for item in filter_files(p, &state.filter) {
        let key = file_item(&item.path);
        let size = size_text(item);
        let row = Row {
            id: key.clone(),
            dot: Some(file_tone(p, item)),
            title: if item.title.is_empty() {
                item.path.clone()
            } else {
                item.title.clone()
            },
            mono_title: item.title.is_empty(),
            subtitle: Some(joined(&[
                if item.title.is_empty() {
                    ""
                } else {
                    &item.path
                },
                &size,
            ])),
            badge: file_badge(p, item),
            selected: selected(&key),
            open: Some(open_item(&key)),
            ..Row::default()
        };
        match kinds.last_mut() {
            Some((kind, rows)) if *kind == item.kind => rows.push(row),
            _ => kinds.push((item.kind.clone(), vec![row])),
        }
    }
    sections.extend(kinds.into_iter().map(|(kind, rows)| {
        section(
            state,
            &format!("practice:kind:{kind}"),
            kind_heading(&kind),
            rows,
        )
    }));

    let changes: Vec<Row> = filter_changelog(p, &state.filter)
        .into_iter()
        .map(|i| {
            let e = &p.changelog[i];
            let item = format!("change:{i}");
            Row {
                id: item.clone(),
                dot: Some(change_tone(e)),
                title: e.heading.clone(),
                subtitle: (!e.what.trim().is_empty()).then(|| e.what.trim().to_owned()),
                badge: change_badge(e),
                selected: selected(&item),
                open: Some(open_item(&item)),
                ..Row::default()
            }
        })
        .collect();
    let mut changes_section = section(state, "practice:changes", "Changes", changes);
    changes_section.empty = Some(if p.changelog.is_empty() {
        "The changelog is empty.".to_owned()
    } else {
        "No changes match".to_owned()
    });
    sections.push(changes_section);

    ListView {
        toolbar: toolbar(input),
        sections,
        empty: None,
    }
}

// ── Pages ───────────────────────────────────────────────────────────────────

/// A practice item's page: `status`, `file:<path>`, `proposal:<id>` or `change:<index>`.
pub(super) fn practice_detail(input: &ShellInput<'_>, item: &str) -> Option<Detail> {
    let p = input.work_data.practice.as_ref()?;
    if item == "status" {
        return Some(status_page(p));
    }
    if let Some(path) = item.strip_prefix("file:") {
        return file_page(input, p, p.item(path)?);
    }
    if let Some(id) = item.strip_prefix("proposal:") {
        let id: i64 = id.parse().ok()?;
        return proposal_page(input, p, p.proposals.iter().find(|pr| pr.id == id)?);
    }
    if let Some(i) = item.strip_prefix("change:") {
        return Some(change_page(p.changelog.get(i.parse::<usize>().ok()?)?));
    }
    None
}

fn text(title: Option<&str>, body: impl Into<String>, mono: bool) -> Block {
    Block::Text {
        title: title.map(str::to_owned),
        body: body.into(),
        mono,
    }
}

fn file_page(input: &ShellInput<'_>, p: &FleetPractice, item: &PracticeItem) -> Option<Detail> {
    let mut facts = vec![
        Fact::new("Path", item.path.clone()).mono(),
        Fact::new("Kind", item.kind.clone()),
    ];
    for (label, list) in [("Scopes", &item.scopes), ("Harnesses", &item.harnesses)] {
        if !list.is_empty() {
            facts.push(Fact::new(label, list.join(", ")));
        }
    }
    facts.push(Fact::new("Size", size_text(item)));
    if item.boundary {
        facts.push(Fact {
            tone: Some(Tone::Error),
            ..Fact::new("Boundary", "a security or approval boundary")
        });
    }
    if item.changed_since_baseline {
        facts.push(Fact {
            tone: Some(Tone::Warn),
            ..Fact::new("Baseline", format!("changed since {}", p.baseline.tag))
        });
    }
    let mut blocks = Vec::new();
    let mut actions = Vec::new();
    let edit = live_edit(input, p);
    let editing_here = edit.is_some_and(|d| d.path == item.path);

    if let Some(d) = edit.filter(|_| editing_here) {
        let state = draft_state(p, d);
        if state == DraftState::Moved {
            blocks.push(Block::Callout {
                tone: Tone::Warn,
                title: "This file changed on the store since you started editing".to_owned(),
                body: Some(
                    "Reload drops your text; Keep mine saves your text over the new version."
                        .to_owned(),
                ),
                mono: false,
                actions: vec![
                    Action::new(
                        "reload",
                        "Reload",
                        edit_verb(["reload", &item.path, &item.blob, &item.content]),
                    ),
                    Action::new(
                        "keep",
                        "Keep mine",
                        edit_verb(["keep", &item.path, &item.blob]),
                    )
                    .tone(Tone::Warn),
                ],
            });
        }
        if d.proposal > 0 {
            let pr = format!("proposal:{}", d.proposal);
            blocks.push(Block::Callout {
                tone: Tone::Info,
                title: format!("Accepting proposal #{}", d.proposal),
                body: None,
                mono: false,
                actions: vec![Action::new("proposal", "Open it", open_item(&pr))],
            });
        }
        blocks.push(Block::Field(FieldBlock {
            id: format!("practice-why:{}", item.path),
            title: Some("Why".to_owned()),
            value: d.why.clone(),
            placeholder: "One line: why this change (it goes in the CHANGELOG)".to_owned(),
            multiline: false,
            intent: edit_verb(["why", &item.path]),
        }));
        blocks.push(Block::Editor(EditorBlock {
            id: format!("practice-edit:{}", item.path),
            title: Some("Content".to_owned()),
            value: d.text.clone(),
            intent: edit_verb(["text", &item.path]),
        }));
        let changed = d.text != item.content;
        let has_why = !d.why.trim().is_empty();
        if state == DraftState::Current && changed && has_why {
            actions.push(
                Action::new(
                    "save",
                    "Save…",
                    verb(["wall.view.confirm", "save", &item.path]),
                )
                .tone(if item.boundary { Tone::Error } else { Tone::Ok })
                .primary(),
            );
        } else if state == DraftState::Current {
            blocks.insert(
                0,
                text(
                    None,
                    if changed {
                        "Say why to save."
                    } else {
                        "No changes yet."
                    },
                    false,
                ),
            );
        }
        actions.push(Action::new("discard", "Discard", edit_verb(["discard"])));
    } else {
        if let Some(d) = edit {
            let gone = draft_state(p, d) == DraftState::Gone;
            let mut buttons = Vec::new();
            if !gone {
                buttons.push(Action::new(
                    "open-edit",
                    "Open",
                    open_item(&file_item(&d.path)),
                ));
            }
            buttons.push(Action::new("discard", "Discard", edit_verb(["discard"])));
            blocks.push(Block::Callout {
                tone: Tone::Warn,
                title: if gone {
                    format!(
                        "Your edit of {} has no file to save to: it is gone from the store.",
                        d.path
                    )
                } else {
                    format!("You're editing {} (one edit at a time).", d.path)
                },
                body: None,
                mono: false,
                actions: buttons,
            });
        } else if p.editable && item.editable {
            actions.push(Action::new("edit", "Edit", start_edit(item, 0, "")).primary());
        } else if !p.editable {
            blocks.push(text(
                None,
                format!("Read-only here: {EDIT_TAKES_STORE_HOST}."),
                false,
            ));
        }
        match live_proposal(input, p, &item.path) {
            Some(d) => {
                blocks.push(Block::Field(FieldBlock {
                    id: format!("practice-propose-what:{}", item.path),
                    title: Some("Proposed change".to_owned()),
                    value: d.what.clone(),
                    placeholder: "One line: the change".to_owned(),
                    multiline: false,
                    intent: propose_verb(["what", &item.path]),
                }));
                blocks.push(Block::Field(FieldBlock {
                    id: format!("practice-propose-why:{}", item.path),
                    title: Some("Why it helps".to_owned()),
                    value: d.why.clone(),
                    placeholder: "Why it helps".to_owned(),
                    multiline: true,
                    intent: propose_verb(["why", &item.path]),
                }));
                if !d.what.trim().is_empty() && !d.why.trim().is_empty() {
                    actions.push(Action::new(
                        "propose",
                        "Propose",
                        Intent(propose_argv(&item.path, &item.blob, &d.what, &d.why)),
                    ));
                }
                actions.push(Action::new("cancel", "Cancel", propose_verb(["close"])));
            }
            None => actions.push(Action::new(
                "propose-open",
                "Propose a change",
                propose_verb(["open", &item.path]),
            )),
        }
    }

    // Facts, the summary and the friction citing it come before the content.
    let mut head = vec![Block::Facts(facts)];
    if !item.summary.trim().is_empty() {
        head.push(text(Some("Summary"), item.summary.clone(), false));
    }
    if let Some(r) = p
        .rubbing
        .iter()
        .find(|r| r.path == item.path && !r.items.is_empty())
    {
        head.push(Block::Rows {
            title: format!("Friction citing it ({} open)", r.open),
            rows: r
                .items
                .iter()
                .map(|f| {
                    let page = format!("{}/{}", f.host, f.id);
                    let id = format!("#{}@{}", f.id, f.host);
                    let votes = format!("+{}", f.votes);
                    Row {
                        id: page.clone(),
                        dot: Some(if f.status == "open" {
                            Tone::Warn
                        } else {
                            Tone::Ok
                        }),
                        title: f.summary.clone(),
                        subtitle: Some(joined(&[&id, &votes, &f.status])),
                        open: Some(verb(["wall.view.friction", &page])),
                        ..Row::default()
                    }
                })
                .collect(),
            empty: None,
        });
    }
    blocks.splice(0..0, head);
    if !editing_here {
        blocks.push(text(Some("Content"), item.content.clone(), true));
    }

    Some(Detail {
        back: Some(verb(["wall.view.back"])),
        title: if item.title.is_empty() {
            item.path.clone()
        } else {
            item.title.clone()
        },
        subtitle: Some(joined(&[&item.path, &item.kind])),
        dot: Some(file_tone(p, item)),
        badge: file_badge(p, item),
        actions,
        blocks,
    })
}

fn proposal_page(
    input: &ShellInput<'_>,
    p: &FleetPractice,
    pr: &PracticeProposal,
) -> Option<Detail> {
    let mut facts = vec![Fact {
        tone: Some(proposal_tone(pr)),
        ..Fact::new("Status", pr.status.clone())
    }];
    facts.push(Fact {
        link: p
            .item(&pr.path)
            .is_some()
            .then(|| open_item(&file_item(&pr.path))),
        ..Fact::new("File", pr.path.clone()).mono()
    });
    for (label, value) in [
        ("Proposed by", &pr.proposed_by),
        ("Proposed", &pr.created_at),
    ] {
        if !value.is_empty() {
            facts.push(Fact::new(label, value.clone()));
        }
    }
    if !pr.commit.is_empty() {
        facts.push(Fact::new("Accepted in", short(&pr.commit).to_owned()).mono());
    }
    let mut blocks = Vec::new();
    if pr.loosens_boundary_candidate && pr.is_open() {
        blocks.push(Block::Callout {
            tone: Tone::Error,
            title: "It may loosen a boundary".to_owned(),
            body: Some(LOOSENS_NOTE.to_owned()),
            mono: false,
            actions: Vec::new(),
        });
    }
    blocks.push(Block::Facts(facts));
    if !pr.why.trim().is_empty() {
        blocks.push(text(Some("Why"), pr.why.clone(), false));
    }
    if !pr.patch.trim().is_empty() {
        let lines = pr.patch.lines().count();
        blocks.push(text(
            Some(&format!("Patch ({lines} lines)")),
            pr.patch.clone(),
            true,
        ));
    }
    if !pr.notes.is_empty() {
        blocks.push(Block::Rows {
            title: "Notes".to_owned(),
            rows: pr
                .notes
                .iter()
                .enumerate()
                .map(|(i, n)| Row {
                    id: format!("note:{i}"),
                    title: n.text.clone(),
                    subtitle: Some(joined(&[&n.by, &n.kind, &n.at])),
                    ..Row::default()
                })
                .collect(),
            empty: None,
        });
    }
    let mut actions = Vec::new();
    if pr.is_open() {
        let item = proposal_item(pr);
        let note = proposal_note(input, pr);
        if pr.patch.trim().is_empty() {
            match (
                edit_to_accept_blocked(p, live_edit(input, p), pr),
                p.item(&pr.path),
            ) {
                (None, Some(file)) => actions.push(
                    Action::new(
                        "edit-accept",
                        "Edit to accept",
                        start_edit(file, pr.id, &pr.what),
                    )
                    .primary(),
                ),
                (blocked, _) => blocks.push(text(
                    None,
                    format!(
                        "Edit to accept is off: {}.",
                        blocked.unwrap_or_else(|| format!("{} is not in the store", pr.path))
                    ),
                    false,
                )),
            }
        } else if p.editable {
            actions.push(
                Action::new(
                    "accept",
                    "Accept…",
                    verb(["wall.view.confirm", "accept", &pr.id.to_string()]),
                )
                .tone(if pr.loosens_boundary_candidate {
                    Tone::Error
                } else {
                    Tone::Ok
                })
                .primary(),
            );
        } else {
            blocks.push(text(
                None,
                format!("Accept is off: {EDIT_TAKES_STORE_HOST}."),
                false,
            ));
        }
        actions.push(Action::new(
            "decline",
            "Decline…",
            verb(["wall.view.confirm", "decline", &pr.id.to_string()]),
        ));
        blocks.push(Block::Field(FieldBlock {
            id: format!("practice-note:{item}"),
            title: Some("Note".to_owned()),
            value: note.to_owned(),
            placeholder: "A comment, or why you decline…".to_owned(),
            multiline: true,
            intent: verb(["wall.view.note", &item]),
        }));
        if !note.trim().is_empty() {
            actions.push(Action::new(
                "comment",
                "Comment",
                Intent(answer_argv(pr.id, "comment", note)),
            ));
        }
    }
    let id = format!("#{}", pr.id);
    Some(Detail {
        back: Some(verb(["wall.view.back"])),
        title: pr.what.clone(),
        subtitle: Some(joined(&[&id, &pr.path])),
        dot: Some(proposal_tone(pr)),
        badge: Some(Badge::new(pr.status.clone(), proposal_tone(pr))),
        actions,
        blocks,
    })
}

fn change_page(e: &PracticeChangelogEntry) -> Detail {
    let mut blocks = Vec::new();
    for (title, body) in [
        ("What", &e.what),
        ("Why", &e.why),
        ("Hypothesis", &e.hypothesis),
        ("Measure", &e.measure),
        ("Result", &e.result),
    ] {
        if !body.trim().is_empty() {
            blocks.push(text(Some(title), body.clone(), false));
        }
    }
    if blocks.is_empty() && !e.body.trim().is_empty() {
        blocks.push(text(None, e.body.clone(), false));
    }
    Detail {
        back: Some(verb(["wall.view.back"])),
        title: e.heading.clone(),
        subtitle: Some(joined(&[&e.version, &e.date])),
        dot: Some(change_tone(e)),
        badge: change_badge(e),
        actions: Vec::new(),
        blocks,
    }
}

fn status_page(p: &FleetPractice) -> Detail {
    let mut blocks = Vec::new();
    if !p.read_error.is_empty() {
        blocks.push(Block::Callout {
            tone: Tone::Error,
            title: "Couldn't refresh the practice store; this may be out of date".to_owned(),
            body: Some(p.read_error.clone()),
            mono: true,
            actions: Vec::new(),
        });
    }
    blocks.push(Block::Facts(vec![
        Fact::new("Store", p.store_id.clone()).mono(),
        Fact::new("Host", p.store_host.clone()),
        Fact::new("Head", short(&p.head).to_owned()).mono(),
        Fact::new(
            "Published",
            format!("v{} from {}", p.published_ver, short(&p.published_rev)),
        ),
        Fact::new(
            "Baseline",
            format!("{} at {}", p.baseline.tag, short(&p.baseline.rev)),
        ),
        Fact::new(
            "Edits",
            if p.editable {
                "taken here"
            } else {
                "read-only here"
            },
        ),
    ]));
    blocks.push(Block::Rows {
        title: "Unpublished".to_owned(),
        rows: p
            .unpublished
            .iter()
            .map(|c| Row {
                id: c.sha.clone(),
                dot: Some(Tone::Warn),
                title: c.subject.clone(),
                subtitle: Some(joined(&[short(&c.sha), &c.by, &c.at])),
                ..Row::default()
            })
            .collect(),
        empty: Some("Everything is published.".to_owned()),
    });
    blocks.push(Block::Rows {
        title: format!("Boundary files changed since {}", p.baseline.tag),
        rows: p
            .baseline
            .changed_boundary_paths
            .iter()
            .map(|path| Row {
                id: path.clone(),
                dot: Some(Tone::Error),
                title: path.clone(),
                mono_title: true,
                open: p.item(path).is_some().then(|| open_item(&file_item(path))),
                ..Row::default()
            })
            .collect(),
        empty: Some("No boundary file differs from the baseline.".to_owned()),
    });
    blocks.push(Block::Rows {
        title: "Hosts".to_owned(),
        rows: p
            .hosts
            .iter()
            .map(|h| {
                let (word, tone) = if !h.reachable {
                    ("unreachable", Tone::Idle)
                } else if h.drift {
                    ("not applied", Tone::Warn)
                } else {
                    ("current", Tone::Ok)
                };
                Row {
                    id: h.host.clone(),
                    dot: Some(tone),
                    title: h.host.clone(),
                    subtitle: Some(format!("v{} applied v{}", h.active_ver, h.applied_ver)),
                    badge: Some(Badge::new(word, tone)),
                    ..Row::default()
                }
            })
            .collect(),
        empty: None,
    });
    let stale: Vec<_> = p.agents.iter().filter(|a| a.stale).collect();
    blocks.push(Block::Rows {
        title: format!(
            "Agents: {} current, {} stale",
            p.agents.len() - stale.len(),
            stale.len()
        ),
        rows: stale
            .iter()
            .map(|a| Row {
                id: format!("{}@{}", a.name, a.host),
                dot: Some(Tone::Warn),
                title: format!("{}@{}", a.name, a.host),
                subtitle: Some(format!("v{}", a.ver)),
                ..Row::default()
            })
            .collect(),
        empty: None,
    });
    if !p.rendered.is_empty() {
        blocks.push(Block::Rows {
            title: format!("Always-on sizes (budget {})", kb(p.budget_bytes)),
            rows: p
                .rendered
                .iter()
                .map(|r| {
                    let over = p.budget_bytes > 0 && r.bytes > p.budget_bytes;
                    Row {
                        id: format!("{}/{}", r.set, r.harness),
                        dot: Some(if over { Tone::Error } else { Tone::Idle }),
                        title: format!("{} ({})", r.set, r.harness),
                        meta: Some(kb(r.bytes)),
                        ..Row::default()
                    }
                })
                .collect(),
            empty: None,
        });
    }
    Detail {
        back: Some(verb(["wall.view.back"])),
        title: "Practice store".to_owned(),
        subtitle: Some(format!("{} on {}", p.store_id, p.store_host)),
        dot: Some(store_tone(p)),
        badge: (!p.editable).then(|| Badge::new("read-only here", Tone::Neutral)),
        actions: Vec::new(),
        blocks,
    }
}

// ── Dialogs ─────────────────────────────────────────────────────────────────

fn dialog(id: String, title: String, blocks: Vec<Block>, yes: Option<Action>) -> Modal {
    let cancel = Action::new("cancel", "Cancel", verb(["wall.view.confirm", "close"]));
    Modal {
        id,
        title,
        blocks,
        actions: [Some(cancel), yes.map(Action::primary)]
            .into_iter()
            .flatten()
            .collect(),
        dismiss: verb(["wall.view.confirm", "close"]),
    }
}

/// Saving the edit of `path`: one commit, as a danger on a boundary file. It offers no Save
/// once the edit no longer applies (gone, moved, nothing to save, or a read-only wall).
pub(super) fn save_dialog(input: &ShellInput<'_>, path: &str) -> Modal {
    let id = format!("save:{path}");
    let title = format!("Save {path}?");
    let no = |why: String| {
        dialog(
            id.clone(),
            title.clone(),
            vec![text(None, why, false)],
            None,
        )
    };
    let Some(p) = input.work_data.practice.as_ref() else {
        return no("The practice store isn't read yet.".to_owned());
    };
    if !p.editable {
        return no(format!("Read-only here: {EDIT_TAKES_STORE_HOST}."));
    }
    let (Some(d), Some(item)) = (live_edit(input, p).filter(|d| d.path == path), p.item(path))
    else {
        return no(format!("There is no edit of {path} to save."));
    };
    if draft_state(p, d) != DraftState::Current {
        return no(
            "The file changed on the store since you started editing: reload, or keep yours, \
             first."
                .to_owned(),
        );
    }
    if d.text == item.content || d.why.trim().is_empty() {
        return no("Nothing to save yet: change the text and say why.".to_owned());
    }
    let (added, removed) = line_changes(&item.content, &d.text);
    let mut body = format!(
        "One commit on {} (+{added} −{removed} lines), with a CHANGELOG line: {}",
        p.store_host,
        d.why.trim(),
    );
    if item.boundary {
        body.push_str(". ");
        body.push_str(BOUNDARY_NOTE);
    }
    dialog(
        id,
        title,
        vec![text(None, body, false)],
        Some(
            Action::new("save", "Save", Intent(edit_argv(d))).tone(if item.boundary {
                Tone::Error
            } else {
                Tone::Ok
            }),
        ),
    )
}

/// Accepting (`accept`) or declining proposal `id`, with the note written on it. It offers
/// neither once the proposal is no longer open, nor Accept on a wall that may not edit.
pub(super) fn answer_dialog(input: &ShellInput<'_>, id: i64, accept: bool) -> Modal {
    let word = if accept { "accept" } else { "decline" };
    let key = format!("{word}:{id}");
    let title = format!(
        "{} proposal #{id}?",
        if accept { "Accept" } else { "Decline" }
    );
    let no = |why: String| {
        dialog(
            key.clone(),
            title.clone(),
            vec![text(None, why, false)],
            None,
        )
    };
    let Some(p) = input.work_data.practice.as_ref() else {
        return no("The practice store isn't read yet.".to_owned());
    };
    let Some(pr) = p.proposals.iter().find(|pr| pr.id == id && pr.is_open()) else {
        return no(format!("Proposal #{id} is no longer open."));
    };
    let note = proposal_note(input, pr).trim();
    if !accept {
        let body = if note.is_empty() {
            "Closes it as declined, with no note.".to_owned()
        } else {
            format!("Closes it as declined, with the note: {note}")
        };
        return dialog(
            key,
            title,
            vec![text(None, body, false)],
            Some(
                Action::new(
                    "decline",
                    "Decline",
                    Intent(answer_argv(id, "decline", note)),
                )
                .tone(Tone::Warn),
            ),
        );
    }
    if !p.editable {
        return no(format!("Accept is off: {EDIT_TAKES_STORE_HOST}."));
    }
    if pr.patch.trim().is_empty() {
        return no("It has no patch: edit the file to accept it.".to_owned());
    }
    let mut blocks = vec![text(
        None,
        format!(
            "Applies its patch to {} in one commit on {}{}",
            pr.path,
            p.store_host,
            if pr.loosens_boundary_candidate {
                format!(". {LOOSENS_NOTE}")
            } else {
                ".".to_owned()
            }
        ),
        false,
    )];
    if !note.is_empty() {
        blocks.push(text(Some("Note"), note, false));
    }
    dialog(
        key,
        title,
        blocks,
        Some(
            Action::new("accept", "Accept", Intent(answer_argv(id, "accept", note))).tone(
                if pr.loosens_boundary_candidate {
                    Tone::Error
                } else {
                    Tone::Ok
                },
            ),
        ),
    )
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use ui_kit::{Block, Detail, ListView, Modal, Tone};

    use super::super::{Confirm, ShellInput, ShellState, ShellView};
    use crate::fleet::{FleetPanelData, FleetTab};
    use crate::model::MemoryStorage;
    use crate::practice::{
        answer_argv, edit_argv, propose_argv, FleetPractice, PracticeAgentStatus, PracticeBaseline,
        PracticeChangelogEntry, PracticeDraft, PracticeFrictionCite, PracticeHostStatus,
        PracticeItem, PracticeProposal, PracticeProposalNote, PracticeRubbing,
    };
    use crate::sidebar::BusSnapshot;
    use crate::store::WallStore;
    use crate::wall::{Wall, WallOptions};
    use ui_kit::Intent;

    const RULE: &str = "rules/10-how-to-work.md";
    const GATE: &str = "rules/30-fleet-git-and-security.md";

    /// A small store: a plain rule, a boundary rule, a skill; one open measure; a patch
    /// proposal on the boundary rule, a prose proposal on the plain rule, a declined one;
    /// friction on the plain rule; a stale agent.
    fn store() -> FleetPractice {
        let item =
            |path: &str, kind: &str, title: &str, content: &str, boundary: bool| PracticeItem {
                path: path.into(),
                kind: kind.into(),
                title: title.into(),
                scopes: vec!["global".into()],
                summary: format!("{title} summary"),
                bytes: content.len() as u64,
                content: content.into(),
                blob: format!("blob-{path}"),
                boundary,
                editable: true,
                ..PracticeItem::default()
            };
        let proposal =
            |id: i64, status: &str, path: &str, what: &str, patch: &str| PracticeProposal {
                id,
                status: status.into(),
                path: path.into(),
                what: what.into(),
                why: "less friction".into(),
                patch: patch.into(),
                proposed_by: "builder".into(),
                loosens_boundary_candidate: path == GATE,
                ..PracticeProposal::default()
            };
        FleetPractice {
            store_host: "hub".into(),
            store_id: "fleet-practice".into(),
            head: "0123456789abcdef".into(),
            published_ver: 8,
            editable: true,
            items: vec![
                item(
                    "skills/fan-out/SKILL.md",
                    "skill",
                    "Fan out",
                    "# Fan out\n",
                    false,
                ),
                item(RULE, "rule", "How to work", "# How\nBATCH_LINE\n", false),
                item(GATE, "rule", "Fleet git", "# Git\nGATE_LINE\n", true),
            ],
            changelog: vec![
                PracticeChangelogEntry {
                    heading: "v7".into(),
                    result: "it worked".into(),
                    ..PracticeChangelogEntry::default()
                },
                PracticeChangelogEntry {
                    heading: "v8".into(),
                    what: "Batch details".into(),
                    measure: "messages per batch".into(),
                    measure_open: true,
                    ..PracticeChangelogEntry::default()
                },
            ],
            baseline: PracticeBaseline {
                tag: "boundary-baseline".into(),
                ..PracticeBaseline::default()
            },
            proposals: vec![
                proposal(6, "declined", RULE, "OLD_PROPOSAL", ""),
                proposal(7, "open", GATE, "PATCH_PROPOSAL", "-GATE_LINE\n+NEW_GATE\n"),
                proposal(8, "open", RULE, "PROSE_PROPOSAL", ""),
            ],
            rubbing: vec![PracticeRubbing {
                path: RULE.into(),
                open: 2,
                items: vec![PracticeFrictionCite {
                    id: 14,
                    host: "laptop".into(),
                    summary: "RUB_SUMMARY".into(),
                    status: "open".into(),
                    votes: 3,
                }],
            }],
            hosts: vec![PracticeHostStatus {
                host: "hub".into(),
                reachable: true,
                active_ver: 8,
                applied_ver: 8,
                drift: false,
            }],
            agents: vec![PracticeAgentStatus {
                host: "hub".into(),
                name: "STALE_AGENT".into(),
                ver: 6,
                stale: true,
            }],
            ..FleetPractice::default()
        }
    }

    fn data(p: Option<FleetPractice>) -> FleetPanelData {
        FleetPanelData {
            practice: p,
            loaded_tabs: vec![FleetTab::Practice],
            ..FleetPanelData::default()
        }
    }

    /// What the shell shows for `state` over `data`.
    fn shell(state: &ShellState, data: &FleetPanelData) -> ui_kit::Shell {
        let (bus, groups) = (BusSnapshot::default(), HashMap::new());
        super::super::shell(&ShellInput {
            state,
            bus: &bus,
            terminals: &[],
            groups: &groups,
            desktops: None,
            focused: None,
            termd: (Tone::Ok, String::new()),
            mode: None,
            restart: None,
            open_tasks: None,
            open_decisions: None,
            work: None,
            work_data: data,
            settings_open: false,
            help_open: false,
        })
    }

    fn list(state: &ShellState, data: &FleetPanelData) -> ListView {
        match shell(state, data).panel.map(|p| p.body) {
            Some(ui_kit::PanelBody::List(l)) => l,
            other => panic!("a list, not {other:?}"),
        }
    }

    fn page(state: &ShellState, data: &FleetPanelData) -> Detail {
        match shell(state, data).panel.map(|p| p.body) {
            Some(ui_kit::PanelBody::Detail(d)) => d,
            other => panic!("a page, not {other:?}"),
        }
    }

    fn modal(state: &ShellState, data: &FleetPanelData) -> Modal {
        shell(state, data).modal.expect("a dialog")
    }

    fn yes(m: &Modal) -> Option<&ui_kit::Action> {
        m.actions.iter().find(|a| a.primary)
    }

    fn action<'a>(d: &'a Detail, id: &str) -> Option<&'a ui_kit::Action> {
        d.actions.iter().find(|a| a.id == id)
    }

    fn callout<'a>(d: &'a Detail, prefix: &str) -> Option<&'a Vec<ui_kit::Action>> {
        d.blocks.iter().find_map(|b| match b {
            Block::Callout { title, actions, .. } if title.starts_with(prefix) => Some(actions),
            _ => None,
        })
    }

    fn says(d: &Detail, needle: &str) -> bool {
        d.blocks
            .iter()
            .any(|b| matches!(b, Block::Text { body, .. } if body.contains(needle)))
    }

    fn editor(d: &Detail) -> Option<&ui_kit::EditorBlock> {
        d.blocks.iter().find_map(|b| match b {
            Block::Editor(e) => Some(e),
            _ => None,
        })
    }

    fn field<'a>(d: &'a Detail, id: &str) -> Option<&'a ui_kit::FieldBlock> {
        d.blocks.iter().find_map(|b| match b {
            Block::Field(f) if f.id.starts_with(id) => Some(f),
            _ => None,
        })
    }

    /// A wall whose verbs the intents run through, as a click's do: the line the kit sends.
    struct Driver(Wall);

    impl Driver {
        fn new() -> Self {
            let mut wall = Wall::new(
                WallStore::with_storage(Box::new(MemoryStorage::new()), "practice-test"),
                WallOptions::default(),
            );
            let reply = wall.run("wall.view open practice");
            assert!(!reply.is_err(), "{reply:?}");
            Self(wall)
        }

        fn click(&mut self, intent: &Intent) {
            let line = crate::router::format_palette_verb_line(&intent.0);
            let reply = self.0.run(line.as_str());
            assert!(!reply.is_err(), "{line}: {reply:?}");
        }

        fn state(&self) -> ShellState {
            self.0.shell_state().clone()
        }
    }

    #[test]
    fn the_list_shows_the_store_its_open_proposals_its_files_by_kind_and_its_changes() {
        let data = data(Some(store()));
        let mut state = ShellState {
            view: Some(ShellView::Practice),
            ..ShellState::default()
        };
        let shown = |state: &ShellState| -> Vec<(String, Vec<String>)> {
            list(state, &data)
                .sections
                .iter()
                .map(|s| {
                    (
                        s.title.clone(),
                        s.rows.iter().map(|r| r.id.clone()).collect(),
                    )
                })
                .collect()
        };
        let file = |p: &str| format!("file:{p}");
        assert_eq!(
            shown(&state),
            [
                ("Store".to_owned(), vec!["status".to_owned()]),
                (
                    "Proposals".to_owned(),
                    vec!["proposal:7".to_owned(), "proposal:8".to_owned()]
                ),
                ("Rules".to_owned(), vec![file(RULE), file(GATE)]),
                ("Skills".to_owned(), vec![file("skills/fan-out/SKILL.md")]),
                (
                    "Changes".to_owned(),
                    vec!["change:1".to_owned(), "change:0".to_owned()]
                ),
            ],
            "rules before skills whatever the store's order; the newest change first"
        );
        let l = list(&state, &data);
        let rule = &l.sections[2].rows[0];
        assert_eq!(
            rule.badge.as_ref().map(|b| b.text.as_str()),
            Some("2 friction")
        );
        assert_eq!(rule.dot, Some(Tone::Warn));
        let gate = &l.sections[2].rows[1];
        assert_eq!(
            gate.badge.as_ref().map(|b| (b.text.as_str(), b.tone)),
            Some(("boundary", Tone::Error))
        );
        assert_eq!(
            l.sections[1].rows[0]
                .badge
                .as_ref()
                .map(|b| b.text.as_str()),
            Some("loosens a boundary?")
        );
        assert_eq!(
            l.sections[4].rows[0]
                .badge
                .as_ref()
                .map(|b| b.text.as_str()),
            Some("measure open")
        );
        assert_eq!(
            rule.open,
            Some(Intent::verb(["wall.view.practice", &file(RULE)]))
        );

        state.show_closed = true;
        assert_eq!(
            shown(&state)[1].1,
            ["proposal:7", "proposal:8", "proposal:6"]
        );
        state.filter = "fan".into();
        assert_eq!(
            shown(&state),
            [
                ("Store".to_owned(), vec!["status".to_owned()]),
                ("Proposals".to_owned(), Vec::new()),
                ("Skills".to_owned(), vec![file("skills/fan-out/SKILL.md")]),
                ("Changes".to_owned(), Vec::new()),
            ]
        );

        // Before the slice is read, and on a bus that serves none.
        let unread = FleetPanelData::default();
        assert_eq!(
            list(&state, &unread).empty.as_deref(),
            Some("Reading the practice store…")
        );
        assert_eq!(
            list(&state, &self::data(None)).empty.as_deref(),
            Some("This bus serves no practice store view.")
        );
    }

    #[test]
    fn an_edit_saves_exactly_what_was_written_through_a_dialog_and_ends_when_the_store_has_it() {
        let mut p = store();
        let mut w = Driver::new();
        w.click(&Intent::verb([
            "wall.view.practice",
            &format!("file:{RULE}"),
        ]));
        let d = data(Some(p.clone()));
        let view = page(&w.state(), &d);
        assert!(says(&view, "BATCH_LINE"), "the content shows");
        assert!(callout(&view, "").is_none());
        w.click(&action(&view, "edit").expect("Edit").intent.clone());

        let view = page(&w.state(), &d);
        let ed = editor(&view).expect("the editor");
        assert_eq!(ed.value, "# How\nBATCH_LINE\n", "it starts from the file");
        assert!(action(&view, "save").is_none() && says(&view, "No changes yet."));
        let text = "# How\nBATCH_LINE\n\t\"quoted\" line  \nend";
        w.click(&ed.intent.with(text));
        let why = field(&view, "practice-why:").unwrap().intent.clone();
        let view = page(&w.state(), &d);
        assert!(action(&view, "save").is_none() && says(&view, "Say why to save."));
        w.click(&why.with("say it shorter"));

        let view = page(&w.state(), &d);
        let save = action(&view, "save").expect("Save, once it has changes and a why");
        assert_eq!(save.tone, Tone::Ok);
        w.click(&save.intent.clone());
        assert_eq!(w.state().confirm, Some(Confirm::PracticeSave(RULE.into())));
        let m = modal(&w.state(), &d);
        let draft = PracticeDraft {
            path: RULE.into(),
            base_blob: format!("blob-{RULE}"),
            text: text.into(),
            why: "say it shorter".into(),
            proposal: 0,
        };
        assert_eq!(
            yes(&m).unwrap().intent,
            Intent(edit_argv(&draft)),
            "every byte as typed"
        );
        assert!(says_modal(&m, "(+2 −0 lines)"), "{m:?}");
        assert_eq!(
            w.state().kept().practice,
            super::PracticeDrafts::default(),
            "not stored"
        );

        // The store holds it now: the edit is done, and the file can be edited again.
        p.items[1].content = text.into();
        p.items[1].blob = "blob-next".into();
        let d = data(Some(p));
        let view = page(&w.state(), &d);
        assert!(editor(&view).is_none() && action(&view, "edit").is_some());
        assert!(!list_ids(&w.state(), &d).contains(&"edit".to_owned()));
    }

    fn says_modal(m: &Modal, needle: &str) -> bool {
        m.blocks
            .iter()
            .any(|b| matches!(b, Block::Text { body, .. } if body.contains(needle)))
    }

    fn list_ids(state: &ShellState, data: &FleetPanelData) -> Vec<String> {
        let mut state = state.clone();
        state.detail = None;
        list(&state, data)
            .sections
            .iter()
            .flat_map(|s| s.rows.iter().map(|r| r.id.clone()))
            .collect()
    }

    #[test]
    fn a_draft_on_a_file_that_moved_cannot_save_until_reloaded_or_kept() {
        let mut p = store();
        let mut w = Driver::new();
        w.click(&Intent::verb([
            "wall.view.practice",
            &format!("file:{RULE}"),
        ]));
        let view = page(&w.state(), &data(Some(p.clone())));
        w.click(&action(&view, "edit").unwrap().intent.clone());
        w.click(&editor(&view_of(&w, &p)).unwrap().intent.with("MINE\n"));
        w.click(
            &field(&view_of(&w, &p), "practice-why:")
                .unwrap()
                .intent
                .with("w"),
        );
        assert!(action(&view_of(&w, &p), "save").is_some());

        // Someone else's commit moves the file.
        p.items[1].content = "THEIRS\n".into();
        p.items[1].blob = "blob-theirs".into();
        let view = view_of(&w, &p);
        assert!(action(&view, "save").is_none(), "no save onto a moved file");
        let fixes = callout(&view, "This file changed").expect("the moved callout");
        assert!(list(&list_state(&w), &data(Some(p.clone()))).sections[0]
            .rows
            .iter()
            .any(|r| r.id == "edit"));
        w.click(&Intent::verb(["wall.view.confirm", "save", RULE]));
        assert!(
            yes(&modal(&w.state(), &data(Some(p.clone())))).is_none(),
            "the dialog won't save it either"
        );
        w.click(&Intent::verb(["wall.view.confirm", "close"]));

        // Keep mine: my text over their version.
        let keep = fixes
            .iter()
            .find(|a| a.id == "keep")
            .unwrap()
            .intent
            .clone();
        let reload = fixes
            .iter()
            .find(|a| a.id == "reload")
            .unwrap()
            .intent
            .clone();
        w.click(&keep);
        let view = view_of(&w, &p);
        assert_eq!(editor(&view).unwrap().value, "MINE\n");
        w.click(
            &action(&view, "save")
                .expect("saves once kept")
                .intent
                .clone(),
        );
        let save = yes(&modal(&w.state(), &data(Some(p.clone()))))
            .unwrap()
            .intent
            .clone();
        assert_eq!(
            save.0[3], "blob-theirs",
            "over the version it was kept against"
        );

        // Reload: their text, nothing to save.
        w.click(&Intent::verb(["wall.view.confirm", "close"]));
        w.click(&reload);
        let view = view_of(&w, &p);
        assert_eq!(editor(&view).unwrap().value, "THEIRS\n");
        assert!(action(&view, "save").is_none() && says(&view, "No changes yet."));
    }

    fn view_of(w: &Driver, p: &FleetPractice) -> Detail {
        page(&w.state(), &data(Some(p.clone())))
    }

    fn list_state(w: &Driver) -> ShellState {
        let mut s = w.state();
        s.detail = None;
        s
    }

    #[test]
    fn a_boundary_file_saves_through_a_danger_dialog() {
        let p = store();
        let mut state = ShellState::default();
        state.practice.edit = Some(PracticeDraft {
            path: GATE.into(),
            base_blob: format!("blob-{GATE}"),
            text: "# Git\nLOOSER\n".into(),
            why: "w".into(),
            proposal: 0,
        });
        state.confirm = Some(Confirm::PracticeSave(GATE.into()));
        let m = modal(&state, &data(Some(p)));
        assert_eq!(yes(&m).unwrap().tone, Tone::Error);
        assert!(says_modal(&m, "security or approval boundary"));
    }

    #[test]
    fn proposals_accept_and_decline_through_dialogs_comment_and_edit_to_accept() {
        let mut p = store();
        let mut w = Driver::new();
        w.click(&Intent::verb(["wall.view.practice", "proposal:7"]));
        let view = view_of(&w, &p);
        assert!(callout(&view, "It may loosen a boundary").is_some());
        assert!(says(&view, "+NEW_GATE"), "the patch shows");
        assert!(
            action(&view, "comment").is_none(),
            "no comment before a note"
        );
        let note = field(&view, "practice-note:").unwrap().intent.clone();
        w.click(&note.with("looks right"));

        let view = view_of(&w, &p);
        w.click(&action(&view, "accept").unwrap().intent.clone());
        let m = modal(&w.state(), &data(Some(p.clone())));
        let accept = yes(&m).unwrap();
        assert_eq!(
            accept.intent,
            Intent(answer_argv(7, "accept", "looks right"))
        );
        assert_eq!(accept.tone, Tone::Error, "it may loosen a boundary");
        w.click(&action(&view, "decline").unwrap().intent.clone());
        assert_eq!(
            yes(&modal(&w.state(), &data(Some(p.clone()))))
                .unwrap()
                .intent,
            Intent(answer_argv(7, "decline", "looks right"))
        );
        w.click(&Intent::verb(["wall.view.confirm", "close"]));
        let comment = action(&view, "comment")
            .expect("Comment, with a note")
            .intent
            .clone();
        assert_eq!(comment, Intent(answer_argv(7, "comment", "looks right")));

        // The store lists the comment: the note is sent, so it is no answer's note now.
        p.proposals[1].notes.push(PracticeProposalNote {
            by: "person".into(),
            kind: "comment".into(),
            text: "looks right".into(),
            ..PracticeProposalNote::default()
        });
        let view = view_of(&w, &p);
        assert_eq!(field(&view, "practice-note:").unwrap().value, "");
        assert!(action(&view, "comment").is_none());

        // Closed now: the dialog accepts nothing.
        p.proposals[1].status = "accepted".into();
        w.click(&Intent::verb(["wall.view.confirm", "accept", "7"]));
        let m = modal(&w.state(), &data(Some(p.clone())));
        assert!(yes(&m).is_none() && says_modal(&m, "no longer open"));
        w.click(&Intent::verb(["wall.view.confirm", "close"]));

        // A prose proposal is accepted by the edit that carries it out.
        w.click(&Intent::verb(["wall.view.practice", "proposal:8"]));
        let view = view_of(&w, &p);
        assert!(action(&view, "accept").is_none());
        w.click(
            &action(&view, "edit-accept")
                .expect("Edit to accept")
                .intent
                .clone(),
        );
        let d = w.state().practice.edit.clone().unwrap();
        assert_eq!(
            (d.path.as_str(), d.proposal, d.why.as_str()),
            (RULE, 8, "PROSE_PROPOSAL")
        );
        w.click(&Intent::verb([
            "wall.view.practice",
            &format!("file:{RULE}"),
        ]));
        assert!(callout(&view_of(&w, &p), "Accepting proposal #8").is_some());

        // An edit with changes elsewhere blocks it, and says why.
        w.click(&Intent::verb(["wall.view.practice.edit", "discard"]));
        w.click(&Intent::verb([
            "wall.view.practice",
            &format!("file:{GATE}"),
        ]));
        w.click(&action(&view_of(&w, &p), "edit").unwrap().intent.clone());
        w.click(&Intent::verb([
            "wall.view.practice.edit",
            "text",
            GATE,
            "CHANGED",
        ]));
        w.click(&Intent::verb(["wall.view.practice", "proposal:8"]));
        let view = view_of(&w, &p);
        assert!(action(&view, "edit-accept").is_none());
        assert!(says(
            &view,
            &format!("finish or discard your edit of {GATE} first")
        ));
    }

    #[test]
    fn a_proposal_is_written_on_its_file_and_its_form_goes_once_the_store_lists_it() {
        let mut p = store();
        let mut w = Driver::new();
        w.click(&Intent::verb([
            "wall.view.practice",
            "file:skills/fan-out/SKILL.md",
        ]));
        w.click(
            &action(&view_of(&w, &p), "propose-open")
                .unwrap()
                .intent
                .clone(),
        );
        let view = view_of(&w, &p);
        assert!(action(&view, "propose").is_none(), "nothing to propose yet");
        w.click(
            &field(&view, "practice-propose-what:")
                .unwrap()
                .intent
                .with("Say when"),
        );
        w.click(
            &field(&view, "practice-propose-why:")
                .unwrap()
                .intent
                .with("fewer\nrounds"),
        );
        let view = view_of(&w, &p);
        assert_eq!(
            action(&view, "propose").unwrap().intent,
            Intent(propose_argv(
                "skills/fan-out/SKILL.md",
                "blob-skills/fan-out/SKILL.md",
                "Say when",
                "fewer\nrounds"
            ))
        );
        // Another file's page has none of it.
        w.click(&Intent::verb([
            "wall.view.practice",
            &format!("file:{RULE}"),
        ]));
        assert!(field(&view_of(&w, &p), "practice-propose-what:").is_none());

        p.proposals.push(PracticeProposal {
            id: 9,
            status: "open".into(),
            path: "skills/fan-out/SKILL.md".into(),
            what: "Say when".into(),
            why: "fewer\nrounds".into(),
            ..PracticeProposal::default()
        });
        w.click(&Intent::verb([
            "wall.view.practice",
            "file:skills/fan-out/SKILL.md",
        ]));
        let view = view_of(&w, &p);
        assert!(field(&view, "practice-propose-what:").is_none());
        assert!(action(&view, "propose-open").is_some());
    }

    #[test]
    fn a_read_only_wall_offers_no_edit_or_accept_and_says_why() {
        let mut p = store();
        p.editable = false;
        let d = data(Some(p));
        let mut state = ShellState {
            view: Some(ShellView::Practice),
            detail: Some(format!("file:{RULE}")),
            ..ShellState::default()
        };
        let view = page(&state, &d);
        assert!(action(&view, "edit").is_none());
        assert!(says(&view, "Read-only here"));
        assert!(
            action(&view, "propose-open").is_some(),
            "proposing takes no edit"
        );
        state.detail = Some("proposal:7".into());
        let view = page(&state, &d);
        assert!(action(&view, "accept").is_none() && says(&view, "Accept is off"));
        state.detail = Some("proposal:8".into());
        assert!(action(&page(&state, &d), "edit-accept").is_none());
        state.confirm = Some(Confirm::PracticeAccept(7));
        assert!(yes(&modal(&state, &d)).is_none());
    }

    #[test]
    fn a_failed_read_and_a_gone_edit_show_in_the_store_section() {
        let mut p = store();
        p.read_error = "store unreachable".into();
        let mut state = ShellState {
            view: Some(ShellView::Practice),
            ..ShellState::default()
        };
        state.practice.edit = Some(PracticeDraft {
            path: "rules/99-gone.md".into(),
            base_blob: "b".into(),
            text: "t".into(),
            ..PracticeDraft::default()
        });
        let d = data(Some(p));
        let l = list(&state, &d);
        let store_rows = &l.sections[0].rows;
        assert_eq!(store_rows[0].dot, Some(Tone::Error));
        let err = store_rows.iter().find(|r| r.id == "read-error").unwrap();
        assert_eq!(err.subtitle.as_deref(), Some("store unreachable"));
        let gone = store_rows.iter().find(|r| r.id == "edit").unwrap();
        assert!(gone.title.contains("has no file to save to"));
        assert!(gone.open.is_none(), "nothing to open");
        assert_eq!(
            gone.actions[0].intent,
            Intent::verb(["wall.view.practice.edit", "discard"])
        );
        state.detail = Some("status".into());
        let view = page(&state, &d);
        assert!(callout(&view, "Couldn't refresh").is_some());
        assert!(view.blocks.iter().any(|b| matches!(b,
            Block::Rows { title, rows, .. } if title == "Agents: 0 current, 1 stale"
                && rows[0].title == "STALE_AGENT@hub")));
    }
}
