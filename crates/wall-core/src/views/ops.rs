//! The Sessions, Friction and History views: the agents' sessions by host, the friction they
//! filed about their tools, and the commands they ran. A session's page tracks or untracks it
//! (untracking asks first); a friction record's page resolves it with a person's note (one
//! linked across hosts asks first).

use ui_kit::{
    Action, Badge, Block, Choice, Detail, Fact, FieldBlock, Intent, ListView, Row, SearchField,
    Section, Tone, Toolbar,
};

use super::{section, verb, ShellInput};
use crate::fleet::{
    filter_history, filter_sessions, filter_sort_friction, FleetFrictionHost, FleetFrictionRow,
    FleetSessionRow, FleetTab, FrictionDisplayItem,
};

/// A list's toolbar: its filter, and Open/All when it lists the closed too.
fn toolbar(input: &ShellInput<'_>, id: &str, placeholder: &str, open_all: bool) -> Toolbar {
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
        segments: if open_all {
            vec![
                choice("open", "Open", !state.show_closed),
                choice("all", "All", state.show_closed),
            ]
        } else {
            Vec::new()
        },
        actions: Vec::new(),
    }
}

/// What a list says before its tab has been read, or when nothing is in it.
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
        format!("No {what}")
    }
}

/// Rows grouped by host, the hosts in the order read.
fn by_host(state: &super::ShellState, prefix: &str, rows: Vec<(String, Row)>) -> Vec<Section> {
    let mut hosts: Vec<(String, Vec<Row>)> = Vec::new();
    for (host, row) in rows {
        match hosts.iter_mut().find(|(h, _)| *h == host) {
            Some((_, rows)) => rows.push(row),
            None => hosts.push((host, vec![row])),
        }
    }
    hosts
        .into_iter()
        .map(|(host, rows)| {
            let title = if host.is_empty() { "this host" } else { &host };
            section(state, &format!("{prefix}:{host}"), title, rows)
        })
        .collect()
}

// ── Sessions ────────────────────────────────────────────────────────────────

/// A session's page name: `<host>/<harness>:<id>`.
fn session_item(s: &FleetSessionRow) -> String {
    format!("{}/{}", s.host, s.key())
}

/// The session a page is named for.
pub(super) fn session<'a>(input: &ShellInput<'a>, item: &str) -> Option<&'a FleetSessionRow> {
    input
        .work_data
        .sessions
        .iter()
        .find(|s| session_item(s) == item)
}

fn session_tone(s: &FleetSessionRow) -> Tone {
    if matches!(s.state.as_bytes(), b"running" | b"live") {
        Tone::Info
    } else {
        Tone::Idle
    }
}

/// What a session is called: its title, else its project, else its id.
fn session_title(s: &FleetSessionRow) -> &str {
    [&s.title, &s.project, &s.session_id]
        .into_iter()
        .find(|t| !t.is_empty())
        .map_or("", String::as_str)
}

fn joined(parts: &[&str]) -> String {
    parts
        .iter()
        .filter(|p| !p.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(" · ")
}

/// What the untrack dialog says.
pub(super) const fn untrack_note(running: bool) -> &'static str {
    if running {
        "It is running now, so it is untracked by force. Its transcript on disk is kept."
    } else {
        "It leaves the tracked agent records. Its transcript on disk is kept."
    }
}

/// Untracking a session (`<harness>:<id>`): by force while it runs.
pub(super) fn untrack_intent(key: &str, running: bool) -> Intent {
    if running {
        verb(["wall.fleet.untrack", "--force", key])
    } else {
        verb(["wall.fleet.untrack", key])
    }
}

/// The Sessions view: one section a host, its sessions in the order read.
pub(super) fn sessions_list(input: &ShellInput<'_>) -> ListView {
    let state = input.state;
    let data = input.work_data;
    let rows: Vec<(String, Row)> = filter_sessions(&data.sessions, &state.filter)
        .into_iter()
        .map(|i| {
            let s = &data.sessions[i];
            let item = session_item(s);
            let badge = if s.untracked {
                Some(Badge::new("untracked", Tone::Warn))
            } else if s.stale {
                Some(Badge::new("stale", Tone::Warn))
            } else {
                None
            };
            let row = Row {
                id: item.clone(),
                dot: Some(session_tone(s)),
                title: session_title(s).to_owned(),
                subtitle: Some(joined(&[&s.harness, &s.state, &s.agent, &s.tokens_display])),
                meta: (!s.age.is_empty()).then(|| s.age.clone()),
                badge,
                selected: state.detail.as_deref() == Some(item.as_str()),
                open: Some(verb(["wall.view.session", &item])),
                ..Row::default()
            };
            (s.host.clone(), row)
        })
        .collect();
    let mut sections = by_host(state, "sessions", rows);
    if data.sessions_omitted > 0 && !sections.is_empty() {
        sections.push(Section {
            id: "sessions:omitted".to_owned(),
            title: "Not listed".to_owned(),
            empty: Some(format!(
                "{} older sessions are not listed.",
                data.sessions_omitted
            )),
            ..Section::default()
        });
    }
    ListView {
        toolbar: toolbar(input, "sessions-filter", "Filter sessions", false),
        sections,
        empty: Some(empty_note(
            input,
            FleetTab::Sessions,
            "sessions",
            !data.sessions.is_empty(),
        )),
    }
}

/// A session's page: what it is, and Track or Untrack for one of this host's.
pub(super) fn session_detail(input: &ShellInput<'_>, item: &str) -> Option<Detail> {
    let s = session(input, item)?;
    let mut actions = Vec::new();
    if s.local && !s.session_id.is_empty() {
        actions.push(if s.untracked {
            Action::new("track", "Track", verb(["wall.fleet.track", &s.key()])).primary()
        } else {
            Action::new(
                "untrack",
                "Untrack…",
                verb(["wall.view.confirm", "untrack", item]),
            )
        });
    }
    let mut facts = Vec::new();
    if !s.agent.is_empty() {
        let target = if s.host.is_empty() || s.local {
            s.agent.clone()
        } else {
            format!("{}@{}", s.agent, s.host)
        };
        facts.push(Fact {
            link: Some(verb(["wall.view.agent", &target])),
            ..Fact::new("Agent", s.agent.clone())
        });
    }
    for (label, value, mono) in [
        ("Session", &s.session_id, true),
        ("Project", &s.project, false),
        ("Model", &s.model, false),
        ("State", &s.state, false),
        ("Status", &s.status, false),
        ("Ended", &s.end_reason, false),
        ("Parent", &s.parent_session, true),
        ("Modified", &s.mtime, false),
        ("Age", &s.age, false),
        ("Size", &s.size_display, false),
        ("Tokens", &s.tokens_display, false),
        ("Host", &s.host, false),
    ] {
        if !value.is_empty() {
            let fact = Fact::new(label, value.clone());
            facts.push(if mono { fact.mono() } else { fact });
        }
    }
    let mut blocks = Vec::new();
    if s.untracked {
        blocks.push(Block::Callout {
            tone: Tone::Warn,
            title: "Untracked".to_owned(),
            body: Some("It is not in the tracked agent records.".to_owned()),
            mono: false,
            actions: Vec::new(),
        });
    }
    blocks.push(Block::Facts(facts));
    Some(Detail {
        back: Some(verb(["wall.view.back"])),
        title: session_title(s).to_owned(),
        subtitle: Some(joined(&[&s.harness, &s.host])),
        dot: Some(session_tone(s)),
        badge: (!s.state.is_empty()).then(|| Badge::new(s.state.clone(), session_tone(s))),
        actions,
        blocks,
    })
}

// ── Friction ────────────────────────────────────────────────────────────────

/// A friction record's page name: `<host>/<number>`.
fn friction_item(host: &FleetFrictionHost, r: &FleetFrictionRow) -> String {
    format!("{}/{}", host.host, r.id)
}

/// The friction record a page is named for, with its host.
pub(super) fn friction<'a>(
    input: &ShellInput<'a>,
    item: &str,
) -> Option<(&'a FleetFrictionHost, &'a FleetFrictionRow)> {
    input.work_data.friction.iter().find_map(|h| {
        h.entries
            .iter()
            .find(|r| friction_item(h, r) == item)
            .map(|r| (h, r))
    })
}

fn friction_tone(r: &FleetFrictionRow) -> Tone {
    if r.is_open() {
        Tone::Warn
    } else {
        Tone::Ok
    }
}

/// Resolving record `number` here with `note`, which goes as written.
pub(super) fn resolve_intent(number: &str, note: &str) -> Intent {
    verb(["wall.friction.resolve", number, "--", note])
}

/// The Friction view: one section a host (its error first), its records the open first and
/// the most voted first; the resolved only when listing all.
pub(super) fn friction_list(input: &ShellInput<'_>) -> ListView {
    let state = input.state;
    let data = input.work_data;
    let mut rows: Vec<(String, Row)> = Vec::new();
    for item in filter_sort_friction(&data.friction, &state.filter) {
        match item {
            FrictionDisplayItem::HostHeader(_) => {}
            FrictionDisplayItem::HostError(hi) => {
                let host = &data.friction[hi];
                rows.push((
                    host.host.clone(),
                    Row {
                        id: format!("{}/error", host.host),
                        dot: Some(Tone::Error),
                        title: host.error.clone(),
                        ..Row::default()
                    },
                ));
            }
            FrictionDisplayItem::Entry(hi, ei) => {
                let host = &data.friction[hi];
                let r = &host.entries[ei];
                if !r.is_open() && !state.show_closed {
                    continue;
                }
                let item = friction_item(host, r);
                let votes = format!("+{}", r.votes);
                let number = format!("#{}", r.id);
                rows.push((
                    host.host.clone(),
                    Row {
                        id: item.clone(),
                        dot: Some(friction_tone(r)),
                        title: r.summary.clone(),
                        subtitle: Some(joined(&[&number, &r.kind, &votes, &r.filed_by])),
                        meta: (!r.age.is_empty()).then(|| r.age.clone()),
                        badge: (!r.links.is_empty()).then(|| Badge::new("linked", Tone::Neutral)),
                        selected: state.detail.as_deref() == Some(item.as_str()),
                        open: Some(verb(["wall.view.friction", &item])),
                        ..Row::default()
                    },
                ));
            }
        }
    }
    let any = data.friction.iter().any(|h| !h.entries.is_empty());
    let what = if state.show_closed {
        "friction"
    } else {
        "open friction"
    };
    ListView {
        toolbar: toolbar(input, "friction-filter", "Filter friction", true),
        sections: by_host(state, "friction", rows),
        empty: Some(empty_note(input, FleetTab::Friction, what, any)),
    }
}

/// A friction record's page: what was filed, and for an open one of this host's, a note and
/// Resolve.
pub(super) fn friction_detail(input: &ShellInput<'_>, item: &str) -> Option<Detail> {
    let (host, r) = friction(input, item)?;
    let mut facts = vec![
        Fact {
            tone: Some(friction_tone(r)),
            ..Fact::new("Status", r.status.clone())
        },
        Fact::new("Votes", r.votes.to_string()),
    ];
    for (label, value) in [
        ("Kind", &r.kind),
        ("Filed by", &r.filed_by),
        ("Filed", &r.created_at),
        ("Age", &r.age),
    ] {
        if !value.is_empty() {
            facts.push(Fact::new(label, value.clone()));
        }
    }
    if !r.links.is_empty() {
        facts.push(Fact::new("Linked", r.links.join(", ")).mono());
    }
    let mut blocks = vec![Block::Facts(facts)];
    for (title, body) in [("Detail", &r.detail), ("Resolution", &r.resolution)] {
        if !body.trim().is_empty() {
            blocks.push(Block::Text {
                title: Some(title.to_owned()),
                body: body.clone(),
                mono: false,
            });
        }
    }
    let mut actions = Vec::new();
    if host.local && r.is_open() {
        let note = input.state.note.of(item);
        blocks.push(Block::Field(FieldBlock {
            id: format!("friction-note:{item}"),
            title: Some("Resolution".to_owned()),
            value: note.to_owned(),
            placeholder: "How it was fixed…".to_owned(),
            multiline: true,
            intent: verb(["wall.view.note", item]),
        }));
        if !note.trim().is_empty() {
            let resolve = if r.links.is_empty() {
                resolve_intent(&r.id.to_string(), note.trim())
            } else {
                verb(["wall.view.confirm", "resolve", item])
            };
            let label = if r.links.is_empty() {
                "Resolve"
            } else {
                "Resolve…"
            };
            actions.push(Action::new("resolve", label, resolve).primary());
        }
    }
    Some(Detail {
        back: Some(verb(["wall.view.back"])),
        title: r.summary.clone(),
        subtitle: Some(joined(&[&format!("#{}", r.id), &host.host])),
        dot: Some(friction_tone(r)),
        badge: Some(Badge::new(r.status.clone(), friction_tone(r))),
        actions,
        blocks,
    })
}

// ── History ─────────────────────────────────────────────────────────────────

/// The History view: the commands agents ran, one section a host; a failed one in red with
/// its error.
pub(super) fn history_list(input: &ShellInput<'_>) -> ListView {
    let state = input.state;
    let data = input.work_data;
    let rows: Vec<(String, Row)> = filter_history(&data.history, &state.filter)
        .into_iter()
        .map(|i| {
            let h = &data.history[i];
            let exit = format!("exit {}", h.exit_code);
            let mut subtitle = joined(&[&exit, &h.duration, &h.agent]);
            if !h.error.trim().is_empty() {
                subtitle.push('\n');
                subtitle.push_str(h.error.trim());
            }
            let row = Row {
                id: format!("{}/{i}", h.host),
                dot: Some(if h.exit_code == 0 {
                    Tone::Ok
                } else {
                    Tone::Error
                }),
                title: h.command_line.clone(),
                mono_title: true,
                subtitle: Some(subtitle),
                meta: (!h.age.is_empty()).then(|| h.age.clone()),
                ..Row::default()
            };
            (h.host.clone(), row)
        })
        .collect();
    ListView {
        toolbar: toolbar(input, "history-filter", "Filter commands", false),
        sections: by_host(state, "history", rows),
        empty: Some(empty_note(
            input,
            FleetTab::History,
            "commands",
            !data.history.is_empty(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use ui_kit::{Block, PanelBody, Tone};

    use super::super::{shell, Confirm, ShellCmd, ShellInput, ShellState, ShellView};
    use super::{friction_detail, friction_list, session_detail, sessions_list};
    use crate::fleet::{FleetFrictionHost, FleetFrictionRow, FleetPanelData, FleetSessionRow};
    use crate::sidebar::BusSnapshot;

    fn input<'a>(
        state: &'a ShellState,
        bus: &'a BusSnapshot,
        data: &'a FleetPanelData,
        groups: &'a HashMap<String, String>,
    ) -> ShellInput<'a> {
        ShellInput {
            state,
            bus,
            terminals: &[],
            groups,
            desktops: None,
            focused: None,
            termd: (Tone::Ok, "termd".into()),
            mode: None,
            restart: None,
            open_tasks: None,
            open_decisions: None,
            work: None,
            work_data: data,
            settings_open: false,
            help_open: false,
        }
    }

    fn session(host: &str, local: bool, id: &str, state: &str, untracked: bool) -> FleetSessionRow {
        FleetSessionRow {
            host: host.into(),
            local,
            session_id: id.into(),
            harness: "claude".into(),
            state: state.into(),
            title: format!("session {id}"),
            untracked,
            ..FleetSessionRow::default()
        }
    }

    fn record(id: i64, status: &str, votes: i64, links: &[&str]) -> FleetFrictionRow {
        FleetFrictionRow {
            id,
            kind: "bug".into(),
            status: status.into(),
            summary: format!("record {id}"),
            votes,
            links: links.iter().map(|l| (*l).to_owned()).collect(),
            ..FleetFrictionRow::default()
        }
    }

    fn sections(list: &ui_kit::ListView) -> Vec<(String, Vec<String>)> {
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

    fn action_intents(d: &ui_kit::Detail) -> Vec<Vec<String>> {
        d.actions.iter().map(|a| a.intent.0.clone()).collect()
    }

    #[test]
    fn sessions_list_by_host_and_a_page_tracks_or_asks_before_untracking() {
        let data = FleetPanelData {
            sessions: vec![
                session("hub", true, "s1", "ended", true),
                session("laptop", false, "s3", "ended", false),
                session("hub", true, "s2", "running", false),
            ],
            ..FleetPanelData::default()
        };
        let (bus, groups) = (BusSnapshot::default(), HashMap::new());
        let mut state = ShellState::default();
        let inp = input(&state, &bus, &data, &groups);
        let list = sessions_list(&inp);
        assert_eq!(
            sections(&list),
            [
                ("hub".into(), vec!["session s1".into(), "session s2".into()]),
                ("laptop".into(), vec!["session s3".into()]),
            ]
        );
        assert_eq!(
            list.sections[0].rows[0]
                .badge
                .as_ref()
                .map(|b| b.text.as_str()),
            Some("untracked")
        );

        // This host's untracked session tracks; its tracked one asks first; another host's
        // offers nothing.
        let s1 = session_detail(&inp, "hub/claude:s1").expect("s1's page");
        assert_eq!(action_intents(&s1), [vec!["wall.fleet.track", "claude:s1"]]);
        assert!(s1.actions[0].primary);
        let s2 = session_detail(&inp, "hub/claude:s2").expect("s2's page");
        assert_eq!(
            action_intents(&s2),
            [vec!["wall.view.confirm", "untrack", "hub/claude:s2"]]
        );
        let s3 = session_detail(&inp, "laptop/claude:s3").expect("s3's page");
        assert!(s3.actions.is_empty());

        // The dialog untracks a running session by force, in the error tone.
        state.apply(ShellCmd::Confirm(Confirm::Untrack("hub/claude:s2".into())));
        let modal = shell(&input(&state, &bus, &data, &groups))
            .modal
            .expect("a dialog");
        let yes = modal.actions.last().expect("its yes");
        assert_eq!(yes.intent.0, ["wall.fleet.untrack", "--force", "claude:s2"]);
        assert_eq!(yes.tone, Tone::Error);
    }

    #[test]
    fn friction_lists_the_open_first_and_resolves_with_the_note_as_written() {
        let data = FleetPanelData {
            friction: vec![
                FleetFrictionHost {
                    host: "hub".into(),
                    local: true,
                    reachable: true,
                    entries: vec![
                        record(9, "resolved", 5, &[]),
                        record(15, "open", 1, &[]),
                        record(14, "open", 4, &["laptop#3"]),
                    ],
                    ..FleetFrictionHost::default()
                },
                FleetFrictionHost {
                    host: "laptop".into(),
                    error: "laptop is unreachable".into(),
                    entries: vec![record(3, "open", 2, &[])],
                    ..FleetFrictionHost::default()
                },
            ],
            ..FleetPanelData::default()
        };
        let (bus, groups) = (BusSnapshot::default(), HashMap::new());
        let mut state = ShellState::default();
        let list = friction_list(&input(&state, &bus, &data, &groups));
        assert_eq!(
            sections(&list),
            [
                ("hub".into(), vec!["record 14".into(), "record 15".into()]),
                (
                    "laptop".into(),
                    vec!["laptop is unreachable".into(), "record 3".into()]
                ),
            ]
        );
        state.apply(ShellCmd::ShowClosed(true));
        let all = friction_list(&input(&state, &bus, &data, &groups));
        assert_eq!(all.sections[0].rows.len(), 3, "the resolved show under All");

        // No note, no Resolve; another host's record has no note field at all.
        let page = |state: &ShellState, item: &str| {
            friction_detail(&input(state, &bus, &data, &groups), item).expect("its page")
        };
        let p15 = page(&state, "hub/15");
        assert!(p15.actions.is_empty());
        assert!(p15.blocks.iter().any(|b| matches!(b, Block::Field(_))));
        assert!(!page(&state, "laptop/3")
            .blocks
            .iter()
            .any(|b| matches!(b, Block::Field(_))));

        // With a note, Resolve sends it after `--`, as written.
        state.apply(ShellCmd::Note {
            item: "hub/15".into(),
            text: "fixed: \"quoted\" -- and all".into(),
        });
        let p15 = page(&state, "hub/15");
        let resolve = &p15.actions[0].intent.0;
        assert_eq!(
            resolve,
            &[
                "wall.friction.resolve",
                "15",
                "--",
                "fixed: \"quoted\" -- and all"
            ]
        );
        assert_eq!(
            crate::router::format_palette_verb_line(resolve),
            "wall.friction.resolve 15 -- fixed: \"quoted\" -- and all"
        );
        // A note for one record is not another's.
        assert!(page(&state, "hub/14").actions.is_empty());

        // A linked record asks first, and the dialog resolves with the note.
        state.apply(ShellCmd::Note {
            item: "hub/14".into(),
            text: "done".into(),
        });
        assert_eq!(
            action_intents(&page(&state, "hub/14")),
            [vec!["wall.view.confirm", "resolve", "hub/14"]]
        );
        state.apply(ShellCmd::Item(ShellView::Friction, "hub/14".into()));
        state.apply(ShellCmd::Confirm(Confirm::Resolve("hub/14".into())));
        let shell = shell(&input(&state, &bus, &data, &groups));
        assert!(matches!(
            shell.panel.as_ref().map(|p| &p.body),
            Some(PanelBody::Detail(_))
        ));
        let yes = shell
            .modal
            .expect("a dialog")
            .actions
            .pop()
            .expect("its yes");
        assert_eq!(yes.intent.0, ["wall.friction.resolve", "14", "--", "done"]);
    }

    /// A dialog asked for by a typed verb gets its page's checks: another host's session, a
    /// record with no note, a gone record and an answer with no text offer Cancel alone.
    #[test]
    fn a_typed_confirm_with_nothing_to_send_offers_only_cancel() {
        let data = FleetPanelData {
            sessions: vec![session("laptop", false, "s3", "ended", false)],
            friction: vec![FleetFrictionHost {
                host: "hub".into(),
                local: true,
                reachable: true,
                entries: vec![record(15, "open", 1, &[])],
                ..FleetFrictionHost::default()
            }],
            ..FleetPanelData::default()
        };
        let (bus, groups) = (BusSnapshot::default(), HashMap::new());
        for what in [
            Confirm::Untrack("laptop/claude:s3".into()),
            Confirm::Resolve("hub/15".into()),
            Confirm::Resolve("hub/99".into()),
            Confirm::Answer("hub-d1".into()),
        ] {
            let mut state = ShellState::default();
            state.apply(ShellCmd::Confirm(what.clone()));
            let modal = shell(&input(&state, &bus, &data, &groups))
                .modal
                .expect("a dialog");
            let ids: Vec<&str> = modal.actions.iter().map(|a| a.id.as_str()).collect();
            assert_eq!(ids, ["cancel"], "{what:?}");
        }
    }
}
