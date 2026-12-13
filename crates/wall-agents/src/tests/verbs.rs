//! Fleet action verbs over the bus: each validated verb becomes one typed `rpc` (op, target,
//! payload from `agent-manager-core`'s `Action::to_rpc`); refusals ask the bus nothing; the
//! bus's answer is what the wall says.

use super::*;

/// A rig with the rich view loaded as healthy (every slice), its bus up and its feed idle.
fn seeded_rig() -> Rig {
    let rig = Rig::new("laptop-2", rich_action_test_view(), HostFilter::All);
    rig.wait_up();
    seed_test_view(
        &rig.agents,
        rich_action_test_view(),
        true,
        false,
        &agent_manager_core::Slice::ALL,
    );
    rig
}

/// Runs `verb` and waits for the one `rpc` it sends.
fn sent(rig: &mut Rig, verb: &str) -> crate::fake_bus::Recorded {
    let before = rig.bus.requests().len();
    let reply = rig.agents.run_verb(&mut rig.wall, verb);
    assert!(!reply.is_err(), "{verb}: {reply:?}");
    rig.pump_until(&format!("{verb}'s request"), |r| {
        r.bus.requests().len() > before
    });
    let reqs = rig.bus.requests();
    assert_eq!(reqs.len(), before + 1, "{verb} sent one request: {reqs:?}");
    reqs[before].clone()
}

#[test]
fn each_fleet_verb_sends_its_typed_bus_request() {
    let mut rig = seeded_rig();
    let cases: &[(&str, &str, &str, &[&str])] = &[
        (
            "wall.agent.approve coder@laptop-2 --expect Bash",
            "respond",
            "",
            &[
                r#""agent":"coder""#,
                r#""response":"approve""#,
                r#""expect_tool":"Bash""#,
            ],
        ),
        (
            "wall.agent.deny remote-coder@hub --expect Edit",
            "respond",
            "hub",
            &[
                r#""agent":"remote-coder""#,
                r#""response":"deny""#,
                r#""expect_tool":"Edit""#,
            ],
        ),
        (
            "wall.agent.resume remote-old@hub",
            "resume",
            "hub",
            &[r#""agent":"remote-old""#],
        ),
        (
            "wall.agent.revive old-coder@laptop-2",
            "revive",
            "",
            &[r#""agent":"old-coder""#],
        ),
        (
            "wall.agent.cleanup coder@laptop-2",
            "cleanup",
            "",
            &[r#""agent":"coder""#],
        ),
        (
            "wall.task.claim hub-t-open",
            "tasks",
            "tasks",
            &["hub-t-open", "claim"],
        ),
        (
            "wall.task.update hub-t8 --state cancelled --resolution \"superseded by hub-t9\"",
            "tasks",
            "tasks",
            &["hub-t8", "cancelled", "superseded by hub-t9"],
        ),
        (
            "wall.task.update hub-t8 --note \"just a note\"",
            "tasks",
            "tasks",
            &["hub-t8", "just a note"],
        ),
        (
            "wall.task.done hub-t8 --resolution \"landed in abc1234\"",
            "tasks",
            "tasks",
            &[
                "hub-t8",
                r#""action":"done""#,
                r#""resolution":"landed in abc1234""#,
            ],
        ),
        // A friction record resolves the hub report behind it in the task store.
        (
            "wall.friction.resolve 14 \"-leading dash note\"",
            "tasks",
            "tasks",
            &[
                r#""id":"hub-t14""#,
                r#""action":"done""#,
                "-leading dash note",
            ],
        ),
    ];
    for (verb, op, target, wants) in cases {
        let req = sent(&mut rig, verb);
        assert_eq!(
            (req.rpc.as_str(), req.target.as_str()),
            (*op, *target),
            "{verb}"
        );
        let payload = req.payload.to_string();
        for want in *wants {
            assert!(payload.contains(want), "{verb}: {want} not in {payload}");
        }
        if req.rpc == "tasks" {
            assert_eq!(
                req.payload["schema"],
                serde_json::json!(3),
                "{verb}: a task request speaks the work store's schema v3"
            );
        }
    }
    rig.pump_until("the last action's words", |r| {
        r.wall.fleet_data().last_action_output.is_some()
    });
}

/// The local-only manage ops go to this host's bus (target local), with the dry-run flag always
/// on the wire; the prune preview quotes what the bus says it would do.
#[test]
fn local_manage_ops_go_to_this_hosts_bus() {
    let mut rig = seeded_rig();
    let cases: &[(&str, &str, &[&str])] = &[
        ("wall.fleet.backup", "manage_backup", &[]),
        (
            "wall.fleet.prune 14",
            "manage_prune",
            &["14d", r#""dry_run":false"#],
        ),
        (
            "wall.fleet.untrack agy:sess-stopped",
            "manage_untrack",
            &["agy:sess-stopped", r#""dry_run":false"#],
        ),
        (
            "wall.fleet.untrack --force agy:sess-running",
            "manage_untrack",
            &["agy:sess-running", r#""force":true"#],
        ),
        (
            "wall.fleet.track agy:sess-untracked",
            "manage_track",
            &["agy:sess-untracked"],
        ),
    ];
    for (verb, op, wants) in cases {
        let req = sent(&mut rig, verb);
        assert_eq!((req.rpc.as_str(), req.target.as_str()), (*op, ""), "{verb}");
        let payload = req.payload.to_string();
        for want in *wants {
            assert!(payload.contains(want), "{verb}: {want} not in {payload}");
        }
    }

    // The UI's prune preview: a dry run whose output the confirmation quotes.
    rig.bus.set_reply(
        "manage_prune",
        Ok(serde_json::json!({"dry_run": true, "total_rows": 3, "output": "would delete 3 rows"})),
    );
    let req = sent(&mut rig, "wall.fleet.prune 30 --dry-run --preview");
    assert_eq!(req.payload["dry_run"], serde_json::json!(true));
    rig.pump_until("the preview", |r| {
        r.wall.fleet_data().prune_preview.is_some()
    });
    let preview = rig.wall.fleet_data().prune_preview.clone().unwrap();
    assert_eq!(preview.days, 30);
    assert!(
        preview.body.contains("would delete 3 rows"),
        "{}",
        preview.body
    );
}

/// Retired aliases, malformed verbs and what the live model refuses fail at once and ask the
/// bus nothing.
#[test]
fn refused_verbs_ask_the_bus_nothing() {
    let mut rig = seeded_rig();
    for bad in [
        "wall.agent.manage approve coder@laptop-2",
        "wall.agent.approve",
        "wall.agent.deny --all",
        "wall.task.claim",
        "wall.task.update hub-t8",
        "wall.task.update hub-t8 --resolution no-state",
        "wall.task.done hub-t8",
        "wall.task.done hub-t8 --note old-flag",
        "wall.decision.answer hub-d17 -- decisions are gone",
        "wall.friction.resolve 14",
        "wall.friction.resolve 0 zero-id",
        "wall.fleet.prune 0",
        "wall.fleet.untrack",
        "wall.fleet.track",
    ] {
        assert!(
            rig.agents.run_verb(&mut rig.wall, bad).is_err(),
            "should fail: {bad}"
        );
    }
    for (verb, why) in [
        (
            "wall.agent.approve coder@laptop-2 --expect Edit",
            "now waiting on 'Bash'",
        ),
        ("wall.task.update hub-t8 --unblock", "not blocked"),
        (
            "wall.task.update hub-t8 --state review",
            "states are open, active",
        ),
        ("wall.task.update hub-t8 --state in_progress", "use active"),
        (
            "wall.task.update hub-t8 --state cancelled",
            "cancel needs a resolution",
        ),
        ("wall.agent.approve nobody@laptop-2", "unknown agent"),
    ] {
        let reply = rig.agents.run_verb(&mut rig.wall, verb);
        assert!(reply.is_err(), "{verb}: {reply:?}");
        assert!(
            reply.text.to_lowercase().contains(&why.to_lowercase()),
            "{verb}: {}",
            reply.text
        );
    }
    // A nested `call` is refused.
    let inner = wall_core::router::encode_call_invocation(&[
        "wall.task.claim".to_string(),
        "hub-t-open".to_string(),
    ]);
    let inner_parts: Vec<String> = inner.split_whitespace().map(ToString::to_string).collect();
    let nested = wall_core::router::encode_call_invocation(&inner_parts);
    let reply = rig.agents.run_verb(&mut rig.wall, &nested);
    assert!(
        reply.is_err() && reply.text.contains("call cannot wrap call"),
        "{}",
        reply.text
    );
    for _ in 0..3 {
        rig.pump();
    }
    assert!(rig.bus.requests().is_empty(), "{:?}", rig.bus.requests());
}

/// A rig like [`seeded_rig`] over `view`.
fn rig_over(view: View) -> Rig {
    let rig = Rig::new("laptop-2", view.clone(), HostFilter::All);
    rig.wait_up();
    seed_test_view(
        &rig.agents,
        view,
        true,
        false,
        &agent_manager_core::Slice::ALL,
    );
    rig
}

/// The rich view with this host's friction records `local` and the hub's `hub`, each
/// `(number, hub item id)`, all open.
fn friction_view(local: &[(i64, &str)], hub: &[(i64, &str)]) -> View {
    let mut view = rich_action_test_view();
    let template = view.hosts[0].friction[0].clone();
    let rows = |rows: &[(i64, &str)]| {
        rows.iter()
            .map(|&(id, item)| agent_manager_core::FrictionRow {
                id,
                item_id: item.to_string(),
                ..template.clone()
            })
            .collect::<Vec<_>>()
    };
    view.hosts[0].friction = rows(local);
    view.hosts[1].friction = rows(hub);
    view
}

/// Record numbers repeat across task stores; hub item ids don't. Resolving by item id closes
/// exactly that report wherever it is listed; a bare number prefers an open record that names
/// a hub report over an older (pre-v3) record with none, and one with none is refused.
#[test]
fn friction_resolves_the_report_it_names_when_numbers_collide() {
    // (a) Both hosts have #14: each item id resolves its own report, the remote one too.
    let mut rig = rig_over(friction_view(&[(14, "peer-t14")], &[(14, "hub-t14")]));
    for target in ["hub-t14", "peer-t14"] {
        let req = sent(
            &mut rig,
            &format!("wall.friction.resolve {target} -- fixed"),
        );
        assert_eq!(
            (req.rpc.as_str(), req.payload["id"].as_str()),
            ("tasks", Some(target)),
            "{target}: {}",
            req.payload
        );
    }

    // (b) This host's #14 is a pre-v3 record (no hub item); the hub's #14 is a report: the
    // number resolves the report.
    let mut rig = rig_over(friction_view(&[(14, "")], &[(14, "hub-t14")]));
    let req = sent(&mut rig, "wall.friction.resolve 14 -- fixed");
    assert_eq!(req.payload["id"], "hub-t14", "{}", req.payload);

    // (c) A record with no hub item is refused, asking the bus nothing; so is an item id no
    // host lists.
    let mut rig = rig_over(friction_view(&[(14, "")], &[]));
    for (verb, why) in [
        ("wall.friction.resolve 14 -- fixed", "has no hub item id"),
        (
            "wall.friction.resolve hub-t99 -- fixed",
            "unknown friction item hub-t99",
        ),
    ] {
        let reply = rig.agents.run_verb(&mut rig.wall, verb);
        assert!(
            reply.is_err() && reply.text.contains(why),
            "{verb}: {}",
            reply.text
        );
    }
    for _ in 0..3 {
        rig.pump();
    }
    assert!(rig.bus.requests().is_empty(), "{:?}", rig.bus.requests());
}

/// A blank resolution is refused as the verb is parsed: with every panel closed, not even the
/// on-demand view read goes out.
#[test]
fn a_blank_resolution_is_refused_before_any_bus_read() {
    let mut rig = Rig::new("laptop-2", rich_action_test_view(), HostFilter::All);
    rig.wait_up();
    for verb in [
        r#"wall.task.done hub-t8 --resolution "   ""#,
        r#"wall.task.done hub-t8 "--resolution=  ""#,
        r#"wall.task.update hub-t8 --state cancelled --resolution "   ""#,
        r#"wall.task.update hub-t8 --state cancelled "--resolution= ""#,
    ] {
        let reply = rig.agents.run_control_verb_blocking(&mut rig.wall, verb);
        assert!(
            reply.is_err() && reply.text.contains("--resolution requires text"),
            "{verb}: {}",
            reply.text
        );
    }
    assert!(rig.bus.requests().is_empty(), "{:?}", rig.bus.requests());
}

/// A resolution reaches the task request verbatim, from a raw line (quotes, a leading `-`) and
/// from a `call` bundle.
#[test]
fn resolutions_go_verbatim() {
    let mut rig = seeded_rig();
    let req = sent(
        &mut rig,
        r#"wall.task.done hub-t8 --resolution "-said \"hi\" twice""#,
    );
    assert_eq!(req.payload["resolution"], r#"-said "hi" twice"#);
    let call = wall_core::router::encode_call_invocation(&[
        "wall.task.done".to_string(),
        "hub-t-blocked".to_string(),
        "--resolution".to_string(),
        r#"-keep "spaces" and \slash"#.to_string(),
    ]);
    let req = sent(&mut rig, &call);
    assert_eq!(req.payload["id"], "hub-t-blocked");
    assert_eq!(req.payload["resolution"], r#"-keep "spaces" and \slash"#);
}

/// What the bus answers is what the wall says: the reply's output, or its error.
#[test]
fn the_bus_answer_is_what_the_wall_says() {
    let mut rig = seeded_rig();
    rig.bus.set_reply(
        "cleanup",
        Ok(serde_json::json!({"output": "cleaned coder\nmore", "cleaned": true})),
    );
    let _ = sent(&mut rig, "wall.agent.cleanup coder@laptop-2");
    rig.pump_until("the answer", |r| {
        r.wall.fleet_data().last_action_output.as_deref()
            == Some("agent cleanup coder@laptop-2: cleaned coder")
    });
    rig.bus
        .set_reply("revive", Err("no agent named \"old-coder\"".into()));
    let _ = sent(&mut rig, "wall.agent.revive old-coder@laptop-2");
    rig.pump_until("the error", |r| {
        r.wall
            .fleet_data()
            .last_action_output
            .as_deref()
            .is_some_and(|o| {
                o.starts_with("agent revive old-coder@laptop-2 failed: no agent named")
            })
    });
}

/// With every panel closed (feed idle), a `wallctl` verb reads just what it needs from the bus,
/// validates against that, runs, answers its real outcome, and the feed stays idle.
#[test]
fn a_wallctl_verb_with_panels_closed_reads_once_then_runs() {
    let mut rig = Rig::new("laptop-2", rich_action_test_view(), HostFilter::All);
    rig.wait_up();
    rig.bus.set_reply(
        "tasks",
        Ok(serde_json::json!({"reply":"item","data":{"id":"hub-t-open"}})),
    );
    let reply = rig
        .agents
        .run_control_verb_blocking(&mut rig.wall, "wall.task.claim hub-t-open");
    assert!(!reply.is_err(), "{}", reply.text);
    let reqs = rig.bus.requests();
    assert_eq!(reqs.len(), 2, "{reqs:?}");
    assert_eq!(reqs[0].rpc, "view");
    assert_eq!(reqs[0].payload["fresh"], serde_json::json!(true));
    assert_eq!(
        (reqs[1].rpc.as_str(), reqs[1].target.as_str()),
        ("tasks", "tasks")
    );
    assert!(rig.agents.is_idle());
    assert_eq!(rig.bus.subscriber_count(), 0);

    // Refused by what the bus says now: the answer says why, and nothing runs.
    let reply = rig
        .agents
        .run_control_verb_blocking(&mut rig.wall, "wall.task.claim hub-t-nope");
    assert!(
        reply.is_err() && reply.text.contains("unknown task"),
        "{}",
        reply.text
    );
    assert_eq!(rig.bus.requests_of("tasks").len(), 1);
}

/// Closing what shows the fleet while an action is in flight neither fails the action nor drops
/// the connection: its answer arrives and is what the wall says.
#[test]
fn hiding_the_fleet_with_an_action_in_flight_keeps_its_answer() {
    let mut rig = Rig::new("laptop-2", rich_action_test_view(), HostFilter::All);
    rig.open_sidebar();
    rig.wait_fleet();
    seed_test_view(
        &rig.agents,
        rich_action_test_view(),
        true,
        false,
        &agent_manager_core::Slice::ALL,
    );
    rig.bus.set_reply(
        "cleanup",
        Ok(serde_json::json!({"output": "cleaned coder", "cleaned": true})),
    );
    rig.bus.hold_replies(true);
    let before = rig.bus.requests_of("cleanup").len();
    assert!(!rig
        .agents
        .run_verb(&mut rig.wall, "wall.agent.cleanup coder@laptop-2")
        .is_err());
    rig.pump_until("the cleanup sent", |r| {
        r.bus.requests_of("cleanup").len() > before
    });
    rig.close_sidebar();
    rig.wait_idle();
    rig.bus.hold_replies(false);
    rig.bus.release();
    rig.pump_until("the cleanup's answer", |r| {
        r.wall.fleet_data().last_action_output.as_deref()
            == Some("agent cleanup coder@laptop-2: cleaned coder")
    });
    assert_eq!(rig.bus.hellos(), 1, "the connection was never redialed");
}
