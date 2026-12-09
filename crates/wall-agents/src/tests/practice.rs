//! The Practice tab over the bus: the `practice` slice is read only while the tab is open and
//! again on `changed{practice}`; the store host's view reaches the panel; the practice verbs
//! become the bus's typed practice ops on this host.

use agent_wire::{
    ChangedEvent, KindedEvent, PracticeItem as WirePracticeItem, PracticeProposal, PracticeView,
};

use super::*;

fn practice_view(head: &str) -> PracticeView {
    PracticeView {
        store_id: "fleet-practice".into(),
        head: head.into(),
        proposals_seq: 1,
        published_ver: 8,
        editable: true,
        items: vec![WirePracticeItem {
            path: "rules/10-how-to-work.md".into(),
            kind: "rule".into(),
            title: "How to work".into(),
            content: "# How\n".into(),
            blob: format!("blob-{head}"),
            editable: true,
            ..WirePracticeItem::default()
        }],
        proposals: vec![PracticeProposal {
            id: 7,
            status: "open".into(),
            path: "rules/10-how-to-work.md".into(),
            what: "shorter".into(),
            ..PracticeProposal::default()
        }],
        ..PracticeView::default()
    }
}

/// Two hosts; the hub serves the store.
fn practice_rig() -> Rig {
    practice_rig_on(|_| {})
}

fn practice_rig_on(setup: impl FnOnce(&crate::fake_bus::FakeBus)) -> Rig {
    let mut lead = agent_row("lead", "idle");
    lead.practice_ver = 6;
    lead.practice_stale = true;
    let mut hub = host_view("hub", vec![lead]);
    hub.practice = Some(practice_view("head-1"));
    hub.practice_ver = 8;
    hub.practice_applied_ver = 7;
    hub.practice_drift = true;
    let local = host_view("laptop-2", vec![agent_row("helper", "idle")]);
    let rig = Rig::with_bus(
        "hub",
        view_of("hub", vec![hub, local]),
        HostFilter::All,
        setup,
    );
    rig.wait_up();
    rig
}

fn practice_reads(rig: &Rig) -> usize {
    rig.bus
        .requests_of("view")
        .iter()
        .filter(|r| {
            r.payload["only"]
                .as_array()
                .is_some_and(|a| a.iter().any(|s| s == "practice"))
        })
        .count()
}

/// Waits until the worker has taken the latest demand and has no read in flight.
fn settle(rig: &mut Rig) {
    rig.pump();
    let seq = rig.agents.control.0.lock().unwrap().demand_seq;
    rig.wait_feed("demand taken, reads settled", |st| {
        st.handled_demand_seq == seq && st.in_flight_reads == 0
    });
}

/// Waits for a `view` read of `agents` past the first `views_before` reads.
fn wait_agents_read_after(rig: &Rig, views_before: usize) {
    rig.bus.wait_requests("the agents re-read", |reqs| {
        reqs.iter()
            .filter(|r| r.rpc == "view")
            .skip(views_before)
            .any(|r| {
                r.payload["only"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|s| s == "agents"))
            })
    });
}

fn shown_head(rig: &Rig) -> Option<String> {
    rig.wall
        .fleet_data()
        .practice
        .as_ref()
        .map(|p| p.head.clone())
}

#[test]
fn practice_is_read_only_while_its_tab_is_open_and_again_when_it_changes() {
    let mut rig = practice_rig();
    rig.open_sidebar();
    rig.wait_fleet();
    assert_eq!(practice_reads(&rig), 0, "nobody shows practice yet");
    assert!(shown_head(&rig).is_none());

    assert!(!rig.wall.run("wall.fleet.open practice").is_err());
    rig.pump_until("the store view", |r| {
        shown_head(r).as_deref() == Some("head-1")
    });
    let data = rig.wall.fleet_data();
    let p = data.practice.as_ref().unwrap();
    assert_eq!((p.store_host.as_str(), p.published_ver), ("hub", 8));
    assert_eq!(p.items[0].blob, "blob-head-1");
    let hub = p.hosts.iter().find(|h| h.host == "hub").unwrap();
    assert!(hub.drift && hub.active_ver == 8 && hub.applied_ver == 7);
    let lead = p.agents.iter().find(|a| a.name == "lead").unwrap();
    assert!(lead.stale && lead.ver == 6 && lead.host == "hub");
    assert!(data.is_tab_loaded(wall_core::fleet::FleetTab::Practice));

    // A commit on the store: the bus says `changed{practice}`; the wall reads it again.
    rig.bus
        .edit_view(|v| v.hosts[0].practice = Some(practice_view("head-2")));
    rig.bus.push_event(KindedEvent::Changed(ChangedEvent {
        host: "hub".into(),
        what: "practice".into(),
        ..ChangedEvent::default()
    }));
    rig.pump_until("the new head", |r| {
        shown_head(r).as_deref() == Some("head-2")
    });

    // Another tab: practice is no longer read on its events.
    assert!(!rig.wall.run("wall.fleet.open history").is_err());
    settle(&mut rig);
    let before = practice_reads(&rig);
    let views_before = rig.bus.requests_of("view").len();
    // A practice change, then an agents change: the worker handles them in order, so once the
    // agents re-read is on the bus, any practice read would already be there too.
    rig.bus.push_event(KindedEvent::Changed(ChangedEvent {
        host: "hub".into(),
        what: "practice".into(),
        ..ChangedEvent::default()
    }));
    rig.bus.push_event(KindedEvent::Changed(ChangedEvent {
        host: "hub".into(),
        what: "agents".into(),
        ..ChangedEvent::default()
    }));
    wait_agents_read_after(&rig, views_before);
    assert_eq!(practice_reads(&rig), before, "no practice read off its tab");
}

/// A bus from before the practice view: the tab is marked unavailable and its slice (which
/// that bus couldn't parse) is never asked for.
#[test]
fn an_older_bus_is_never_asked_for_practice_and_the_tab_hides() {
    let mut rig = practice_rig_on(|bus| bus.offer_practice(false));
    rig.open_sidebar();
    rig.wait_fleet();
    assert!(!rig.wall.run("wall.fleet.open practice").is_err());
    rig.pump_until("the tab marked unavailable", |r| {
        r.wall
            .fleet_data()
            .unavailable_tabs
            .contains(&wall_core::fleet::FleetTab::Practice)
    });
    // An agents change is re-read; practice still never is.
    settle(&mut rig);
    let views_before = rig.bus.requests_of("view").len();
    rig.bus.push_event(KindedEvent::Changed(ChangedEvent {
        host: "hub".into(),
        what: "agents".into(),
        ..ChangedEvent::default()
    }));
    wait_agents_read_after(&rig, views_before);
    assert_eq!(practice_reads(&rig), 0);
}

fn practice_tab_unavailable(rig: &Rig) -> bool {
    rig.wall
        .fleet_data()
        .unavailable_tabs
        .contains(&wall_core::fleet::FleetTab::Practice)
}

/// The Practice tab open on a bus without `practice`, then the bus comes back with it (an
/// upgrade, or a wall that starts on its saved Practice tab before `hello`): the slice is read.
#[test]
fn practice_is_read_once_a_reconnected_bus_offers_it() {
    let mut rig = practice_rig_on(|bus| bus.offer_practice(false));
    rig.open_sidebar();
    rig.wait_fleet();
    assert!(!rig.wall.run("wall.fleet.open practice").is_err());
    rig.pump_until("the tab marked unavailable", |r| {
        practice_tab_unavailable(r)
    });
    rig.bus.go_down();
    rig.bus.offer_practice(true);
    rig.bus.come_up();
    rig.pump_until("the store view", |r| {
        shown_head(r).as_deref() == Some("head-1") && !practice_tab_unavailable(r)
    });
}

/// The Practice tab open and read, then the bus comes back without `practice` (a downgrade):
/// the reconnect's reads never name the slice that bus couldn't parse.
#[test]
fn a_reconnected_bus_without_practice_is_never_asked_for_it() {
    let mut rig = practice_rig();
    rig.open_sidebar();
    rig.wait_fleet();
    assert!(!rig.wall.run("wall.fleet.open practice").is_err());
    rig.pump_until("the store view", |r| {
        shown_head(r).as_deref() == Some("head-1")
    });
    let before = practice_reads(&rig);
    let views_before = rig.bus.requests_of("view").len();
    rig.bus.go_down();
    rig.bus.offer_practice(false);
    rig.bus.come_up();
    rig.pump_until("the tab marked unavailable", |r| {
        practice_tab_unavailable(r)
    });
    rig.bus.wait_requests("the reconnect's read", |reqs| {
        reqs.iter().filter(|r| r.rpc == "view").count() > views_before
    });
    rig.pump();
    assert_eq!(
        practice_reads(&rig),
        before,
        "no practice read from the older bus"
    );
}

/// A rig whose view (with the practice slice) is already loaded as healthy.
fn seeded_practice_rig() -> Rig {
    let rig = practice_rig();
    let mut hub = host_view("hub", vec![agent_row("lead", "idle")]);
    hub.practice = Some(practice_view("head-1"));
    seed_test_view(
        &rig.agents,
        view_of("hub", vec![hub]),
        true,
        false,
        &[
            agent_manager_core::Slice::Agents,
            agent_manager_core::Slice::Practice,
        ],
    );
    rig
}

fn sent(rig: &mut Rig, verb: &str) -> crate::fake_bus::Recorded {
    let before = rig.bus.requests().len();
    let reply = rig.agents.run_verb(&mut rig.wall, verb);
    assert!(!reply.is_err(), "{verb}: {reply:?}");
    rig.pump_until(&format!("{verb}'s request"), |r| {
        r.bus.requests().len() > before
    });
    rig.bus.requests()[before].clone()
}

fn call(argv: &[&str]) -> String {
    wall_core::router::encode_call_invocation(
        &argv.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
    )
}

#[test]
fn practice_verbs_send_the_typed_practice_ops_to_this_host() {
    let mut rig = seeded_practice_rig();
    let content = "# How\nwith \"quotes\", -- dashes and\ttabs\n";
    let req = sent(
        &mut rig,
        &call(&[
            "wall.practice.edit",
            "rules/10-how-to-work.md",
            "--base",
            "blob-head-1",
            "--why",
            "say it plainly",
            "--proposal",
            "7",
            "--",
            content,
        ]),
    );
    assert_eq!(
        (req.rpc.as_str(), req.target.as_str()),
        ("practice_edit", "")
    );
    let edit: agent_wire::PracticeEditRequest = serde_json::from_value(req.payload).unwrap();
    assert_eq!(
        edit,
        agent_wire::PracticeEditRequest {
            path: "rules/10-how-to-work.md".into(),
            content: content.into(),
            why: "say it plainly".into(),
            base_blob: "blob-head-1".into(),
            proposal: 7,
        }
    );

    // A why of `--` in a call bundle is a value, not the delimiter.
    let req = sent(
        &mut rig,
        &call(&[
            "wall.practice.edit",
            "rules/10-how-to-work.md",
            "--base",
            "blob-head-1",
            "--why",
            "--",
            "--",
            "a stray \" quote",
        ]),
    );
    let edit: agent_wire::PracticeEditRequest = serde_json::from_value(req.payload).unwrap();
    assert_eq!(
        (edit.why.as_str(), edit.content.as_str()),
        ("--", "a stray \" quote")
    );
    // Typed, with a stray quote in the content.
    let req = sent(
        &mut rig,
        "wall.practice.edit rules/10-how-to-work.md --base blob-head-1 --why w -- stray \" quote",
    );
    let edit: agent_wire::PracticeEditRequest = serde_json::from_value(req.payload).unwrap();
    assert_eq!(edit.content, "stray \" quote");

    let req = sent(
        &mut rig,
        "wall.practice.propose rules/10-how-to-work.md --why \"too long\" -- cut the intro",
    );
    assert_eq!(req.rpc, "practice_propose");
    let p: agent_wire::PracticeProposeRequest = serde_json::from_value(req.payload).unwrap();
    assert_eq!(
        (
            p.path.as_str(),
            p.what.as_str(),
            p.why.as_str(),
            p.patch.as_str()
        ),
        ("rules/10-how-to-work.md", "cut the intro", "too long", "")
    );

    for (verb, action, note) in [
        ("wall.practice.answer 7 accept", "accept", ""),
        (
            "wall.practice.answer 7 decline -- not \"now\"",
            "decline",
            "not \"now\"",
        ),
        (
            "wall practice answer 7 comment -- looks right",
            "comment",
            "looks right",
        ),
        // A lone quote in the text after `--` is text, not an unclosed quote.
        (
            "wall.practice.answer 7 comment -- fix the 5\" pipe",
            "comment",
            "fix the 5\" pipe",
        ),
    ] {
        let req = sent(&mut rig, verb);
        assert_eq!(req.rpc, "practice_proposal_answer", "{verb}");
        let a: agent_wire::PracticeProposalAnswerRequest =
            serde_json::from_value(req.payload).unwrap();
        assert_eq!(
            (a.id, a.action.as_str(), a.note.as_str()),
            (7, action, note),
            "{verb}"
        );
    }
}

/// A save the store refuses (`conflict:`, someone committed first without an event) still
/// reads the practice slice again, so the wall shows the file it collided with.
#[test]
fn a_refused_practice_edit_reads_the_store_again() {
    let mut rig = practice_rig();
    rig.open_sidebar();
    rig.wait_fleet();
    assert!(!rig.wall.run("wall.fleet.open practice").is_err());
    rig.pump_until("the store view", |r| {
        shown_head(r).as_deref() == Some("head-1")
    });
    // An out-of-band commit: the bus serves the new file but pushes no event.
    rig.bus
        .edit_view(|v| v.hosts[0].practice = Some(practice_view("head-2")));
    rig.bus.set_reply(
        "practice_edit",
        Err("conflict: rules/10-how-to-work.md moved (base blob-head-1)".into()),
    );
    let verb = call(&[
        "wall.practice.edit",
        "rules/10-how-to-work.md",
        "--base",
        "blob-head-1",
        "--why",
        "w",
        "--",
        "text",
    ]);
    assert!(!rig.agents.run_verb(&mut rig.wall, &verb).is_err());
    rig.pump_until("the moved file", |r| {
        shown_head(r).as_deref() == Some("head-2")
    });
    let out = rig
        .wall
        .fleet_data()
        .last_action_output
        .clone()
        .unwrap_or_default();
    assert!(out.contains("conflict:"), "the refusal is shown: {out:?}");
}

/// A landed commit reads as such, with a non-fatal warning beside it (here: the proposal it
/// accepts couldn't be linked), never as raw JSON.
#[test]
fn a_practice_commit_with_a_warning_reads_as_words() {
    let mut rig = seeded_practice_rig();
    rig.bus.set_reply(
        "practice_edit",
        Ok(serde_json::json!({
            "commit": "0123456789abcdef",
            "head": "0123456789abcdef",
            "warning": "proposal #7 link failed after commit 01234567 landed"
        })),
    );
    let verb = call(&[
        "wall.practice.edit",
        "rules/10-how-to-work.md",
        "--base",
        "blob-head-1",
        "--why",
        "w",
        "--proposal",
        "7",
        "--",
        "text",
    ]);
    assert!(!rig.agents.run_verb(&mut rig.wall, &verb).is_err());
    rig.pump_until("the outcome", |r| {
        r.wall.fleet_data().last_action_output.is_some()
    });
    let out = rig.wall.fleet_data().last_action_output.clone().unwrap();
    assert!(
        out.contains("committed 01234567") && out.contains("warning: proposal #7 link failed"),
        "{out:?}"
    );
    assert!(!out.contains('{'), "no raw JSON: {out:?}");
}

/// A practice read the bus refuses (the live smoke met `busy: ...`) keeps the last view, which
/// the panel marks as possibly out of date with the reason, until a read succeeds again.
#[test]
fn a_failed_practice_read_is_shown_until_one_succeeds() {
    let mut rig = practice_rig();
    rig.open_sidebar();
    rig.wait_fleet();
    assert!(!rig.wall.run("wall.fleet.open practice").is_err());
    rig.pump_until("the store view", |r| {
        shown_head(r).as_deref() == Some("head-1")
    });
    let read_error = |r: &Rig| {
        r.wall
            .fleet_data()
            .practice
            .as_ref()
            .map(|p| p.read_error.clone())
            .unwrap_or_default()
    };
    assert!(read_error(&rig).is_empty());
    rig.bus
        .refuse_practice_reads(Some("busy: 32 local requests already in flight"));
    rig.bus
        .edit_view(|v| v.hosts[0].practice = Some(practice_view("head-2")));
    let changed = || {
        KindedEvent::Changed(ChangedEvent {
            host: "hub".into(),
            what: "practice".into(),
            ..ChangedEvent::default()
        })
    };
    rig.bus.push_event(changed());
    rig.pump_until("the refusal shown", |r| read_error(r).starts_with("busy:"));
    assert_eq!(
        shown_head(&rig).as_deref(),
        Some("head-1"),
        "the last view stays"
    );
    rig.bus.refuse_practice_reads(None);
    rig.bus.push_event(changed());
    rig.pump_until("the new view, no error", |r| {
        shown_head(r).as_deref() == Some("head-2") && read_error(r).is_empty()
    });
}

#[test]
fn practice_verbs_refuse_bad_lines_without_asking_the_bus() {
    let mut rig = seeded_practice_rig();
    let before = rig.bus.requests().len();
    for verb in [
        "wall.practice.edit rules/10-how-to-work.md --why w -- text",
        "wall.practice.edit rules/10-how-to-work.md --base b --why \"two\nlines\" -- text",
        "wall.practice.edit ../escape.md --base b --why w -- text",
        "wall.practice.edit rules/10-how-to-work.md --base b --why w --bogus x -- text",
        "wall.practice.edit rules/10-how-to-work.md --base b --why w",
        "wall.practice.propose rules/10-how-to-work.md -- what but no why",
        "wall.practice.answer 7 approve",
        "wall.practice.answer 0 accept",
        "wall.practice.answer 7 comment",
        "wall.practice.answer 7 decline stray_word -- the note",
        // An option the verb doesn't take is not stepped over as if it took a value.
        &call(&["wall.practice.answer", "7", "comment", "--foo", "--", "bar"]),
    ] {
        let reply = rig.agents.run_verb(&mut rig.wall, verb);
        assert!(reply.is_err(), "{verb} should be refused: {reply:?}");
    }
    rig.pump();
    assert_eq!(
        rig.bus.requests().len(),
        before,
        "refusals ask the bus nothing"
    );
}
