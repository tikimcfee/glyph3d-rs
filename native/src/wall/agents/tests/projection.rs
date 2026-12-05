//! Projections: the local clock, the export fold parity, and Fleet work rows.

use super::*;
use crate::wall::agents::projection::local_clock_hhmm;
use crate::wall::agents::projection::view_to_fleet_work;
use agent_feed::DecisionRow;
use agent_feed::TaskRow;
use wall_core::bus::AgentsSnapshot;

#[test]
fn local_clock_is_an_hh_mm_of_this_machines_zone() {
    // Every zone's offset from UTC is a multiple of 15 minutes, so the minutes agree
    // with UTC's to that step whatever zone the test runs in.
    for secs in [
        0u64,
        1_795_000_000,
        1_795_000_000 + 59,
        1_795_003_540,
        4_102_444_800,
    ] {
        let got = local_clock_hhmm(secs);
        let (h, m) = got.split_once(':').expect("HH:MM");
        let (h, m): (u64, u64) = (h.parse().unwrap(), m.parse().unwrap());
        assert!(got.len() == 5 && h < 24 && m < 60, "{got}");
        assert_eq!((m + 60 - (secs / 60) % 60) % 15, 0, "{got} at {secs}");
    }
}

/// Replay parity test (monolith1-t7 / Phase 4a):
/// Derives `manage view --departed` views and `agent events` JSONL directly from the same
/// `crates/agent-feed/tests/fixtures/parity_de85497e/export_*.jsonl` stream that produced the
/// `de85497e` `FleetState` oracle JSONs, and diffs both the projected `AgentsSnapshot` and the
/// structured drained message list (plus `wall.graph`) against the oracle.
#[test]
fn replay_parity_against_de85497e_export_fold_oracle() {
    #[derive(Debug, PartialEq, Eq, serde::Deserialize)]
    struct OracleMsg {
        msg: String,
        origin: String,
        from: String,
        to: String,
        at: String,
        state: String,
        via: String,
        preview: String,
        live: bool,
    }
    #[derive(serde::Deserialize)]
    struct OracleFile {
        snapshot: AgentsSnapshot,
        messages: Vec<OracleMsg>,
    }

    fn export_agent_to_manage_row(a: &serde_json::Value) -> serde_json::Value {
        let mut obj = a.as_object().cloned().expect("agent object");
        obj.remove("host");
        obj.remove("store");
        if let Some(dialect) = obj.remove("dialect") {
            obj.insert("harness".to_string(), dialect);
        }
        serde_json::Value::Object(obj)
    }

    fn derive_views_and_events_from_export_jsonl(
        export_jsonl: &str,
    ) -> (serde_json::Value, serde_json::Value, Vec<serde_json::Value>) {
        let mut lines = export_jsonl.lines().filter(|l| !l.trim().is_empty());
        let snap: serde_json::Value = serde_json::from_str(lines.next().expect("snapshot line"))
            .expect("parse snapshot line");
        assert_eq!(snap["type"], "snapshot");
        let local_host = snap["host"].as_str().unwrap_or("").to_string();

        let mut host_order: Vec<String> = Vec::new();
        let mut host_agents: HashMap<String, Vec<serde_json::Value>> = HashMap::new();
        let mut host_msgs: HashMap<String, Vec<serde_json::Value>> = HashMap::new();
        let ensure_host = |h: &str, order: &mut Vec<String>| {
            if !order.iter().any(|x| x == h) {
                order.push(h.to_string());
            }
        };
        for a in snap["agents"].as_array().expect("snapshot agents") {
            let h = a["host"].as_str().unwrap_or(&local_host).to_string();
            ensure_host(&h, &mut host_order);
            host_agents
                .entry(h)
                .or_default()
                .push(export_agent_to_manage_row(a));
        }
        for m in snap["messages"].as_array().expect("snapshot messages") {
            let h = m["origin"].as_str().unwrap_or(&local_host).to_string();
            ensure_host(&h, &mut host_order);
            let mut m_obj = m.as_object().cloned().expect("message object");
            m_obj.remove("type");
            host_msgs
                .entry(h)
                .or_default()
                .push(serde_json::Value::Object(m_obj));
        }

        let build_view = |at: &str,
                          order: &[String],
                          agents: &HashMap<String, Vec<serde_json::Value>>,
                          msgs: &HashMap<String, Vec<serde_json::Value>>| {
            let hosts: Vec<serde_json::Value> = order
                .iter()
                .map(|h| {
                    serde_json::json!({
                        "host": h,
                        "local": h == &local_host,
                        "reachable": true,
                        "slices": ["agents"],
                        "agents": agents.get(h).cloned().unwrap_or_default(),
                        "messages": msgs.get(h).cloned().unwrap_or_default(),
                    })
                })
                .collect();
            serde_json::json!({
                "at": at,
                "host": local_host,
                "hosts": hosts,
            })
        };

        let initial_view = build_view(
            "2026-12-04T10:00:00Z",
            &host_order,
            &host_agents,
            &host_msgs,
        );
        let mut after_agents = host_agents;
        let mut events = Vec::new();
        let mut last_at = "2026-12-04T10:00:00Z".to_string();

        for raw in lines {
            let ev: serde_json::Value = serde_json::from_str(raw).expect("parse export line");
            if let Some(at) = ev["at"].as_str() {
                last_at = at.to_string();
            }
            match ev["type"].as_str().unwrap_or("") {
                "changed" => {
                    let a = &ev["agent"];
                    let h = a["host"].as_str().unwrap_or(&local_host).to_string();
                    let name = a["name"].as_str().unwrap_or("").to_string();
                    let row = export_agent_to_manage_row(a);
                    let list = after_agents.entry(h.clone()).or_default();
                    if let Some(slot) = list.iter_mut().find(|x| x["name"] == name) {
                        *slot = row;
                    } else {
                        list.push(row);
                    }
                    // Real `agent events` redacts `tool_input`; the wall fetches it via
                    // `Slice::Agents` host read when `status == "waiting"`.
                    events.push(serde_json::json!({
                        "kind": "status",
                        "host": h,
                        "agent": name,
                        "status": a["status"],
                        "event": a["event"],
                        "tool": a["tool"],
                        "detail": a["detail"],
                        "at": ev["at"],
                    }));
                }
                "message" => {
                    let mut m_obj = ev.as_object().cloned().expect("message object");
                    m_obj.remove("type");
                    m_obj.insert("kind".to_string(), serde_json::json!("message"));
                    events.push(serde_json::Value::Object(m_obj));
                }
                "removed" => {
                    let a = &ev["agent"];
                    let h = a["host"].as_str().unwrap_or(&local_host).to_string();
                    let name = a["name"].as_str().unwrap_or("").to_string();
                    let row = export_agent_to_manage_row(a);
                    let list = after_agents.entry(h.clone()).or_default();
                    if let Some(slot) = list.iter_mut().find(|x| x["name"] == name) {
                        *slot = row;
                    } else {
                        list.push(row);
                    }
                    events.push(serde_json::json!({
                        "kind": "agent",
                        "host": h,
                        "agent": name,
                        "change": "removed",
                        "reason": a["end_reason"].as_str().unwrap_or("closed"),
                        "at": ev["at"],
                    }));
                }
                other => panic!("unexpected export fixture line type: {other}"),
            }
        }

        let view_after = build_view(&last_at, &host_order, &after_agents, &host_msgs);
        (initial_view, view_after, events)
    }

    fn run_case(
        label: &str,
        filter: HostFilter,
        export_jsonl: &str,
        oracle_json: &str,
        expect_initial_live: usize,
    ) {
        let oracle: OracleFile = serde_json::from_str(oracle_json).expect("parse oracle JSON");
        let (initial_view, view_after, derived_events) =
            derive_views_and_events_from_export_jsonl(export_jsonl);

        let scratch = Scratch::new(label);
        let stub = scratch.0.join("agent");
        let view_file = scratch.0.join("view.json");
        let events_file = scratch.0.join("events.jsonl");

        fs::write(&view_file, initial_view.to_string()).unwrap();
        fs::write(&events_file, "{\"kind\":\"connected\"}\n").unwrap();
        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                 case \"${{1:-}}\" in\n\
                   manage) cat '{view}' ;;\n\
                   events) exec tail -n +1 -f '{events}' ;;\n\
                 esac\n",
                view = view_file.display(),
                events = events_file.display(),
            ),
        );

        let mut wall_new = Wall::in_memory(RulesOptions::default());
        let mut opts = fast_fleet_options(&stub);
        opts.host_filter = filter;
        let mut agents = WallAgents::with_options(opts, Arc::new(|| {}));
        assert!(wall_new.run("wall.sidebar open").text.starts_with("OK"));
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall_new, 1_000.0);
            wall_core::bus::bus_hosts(wall_new.bus_snapshot())
                .iter()
                .map(|h| h.agents.len())
                .sum::<usize>()
                == expect_initial_live
        }));

        fs::write(&view_file, view_after.to_string()).unwrap();
        {
            use std::io::Write as _;
            let mut f = fs::OpenOptions::new()
                .append(true)
                .open(&events_file)
                .unwrap();
            for line in &derived_events {
                writeln!(f, "{line}").unwrap();
            }
        }

        let expected_msg_count = oracle.messages.len();
        let parity_ready = wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall_new, 2_000.0);
            let worker_ok =
                wall_core::bus::find_bus_agent(wall_new.bus_snapshot(), "worker@laptop-2")
                    .is_some_and(|w| {
                        w.agent.status.as_deref() == Some("waiting")
                            && w.agent.tool_input.as_deref() == Some("{\"command\":\"cargo test\"}")
                    });
            let eph_departed = wall_core::bus::find_departed_bus_agent(
                wall_new.bus_snapshot(),
                "ephemeral@laptop-2",
            )
            .is_some_and(|e| {
                e.status.as_deref() == Some("ended") && e.end_reason.as_deref() == Some("cleanup")
            });
            worker_ok && eph_departed && agents.delivered_messages().len() == expected_msg_count
        });
        assert!(parity_ready, "{label}: timed out waiting for parity state");
        agents.shutdown();

        // Normalize only the intentionally different fields (`gen` counts incremental updates;
        // `dirs`/`data_dir` belong to `Slice::Data`, omitted by the wall's `Slice::Agents`
        // subscription and unread by `wall-core`). Every other field must match the real
        // `de85497e` `FleetState` oracle byte-for-byte.
        let mut expected_snap = oracle.snapshot;
        expected_snap.dirs.clear();
        for a in &mut expected_snap.agents {
            a.data_dir.clear();
        }
        let mut actual_snap = wall_new.bus_snapshot().cloned().expect("bus snapshot");
        actual_snap.gen = expected_snap.gen;
        // `offers` is projected from `agent-manager-core::commands::agent_offers` (added in
        // monolith1-t8, absent in the historical `de85497e` export-fold oracle).
        for a in &mut actual_snap.agents {
            a.offers = None;
        }
        assert_eq!(actual_snap.host, expected_snap.host, "{label}: host");
        assert_eq!(actual_snap.agents, expected_snap.agents, "{label}: agents");
        assert_eq!(
            wall_core::bus::bus_hosts(Some(&actual_snap)),
            wall_core::bus::bus_hosts(Some(&expected_snap)),
            "{label}: bus_hosts"
        );
        for dep in [
            "old-departed@laptop-2",
            "remote-old@workstation",
            "ephemeral@laptop-2",
        ] {
            assert_eq!(
                wall_core::bus::find_departed_bus_agent(Some(&actual_snap), dep),
                wall_core::bus::find_departed_bus_agent(Some(&expected_snap), dep),
                "{label}: departed {dep}"
            );
        }

        // Compare the drained message list as structured data, not only via `wall.graph`.
        let actual_msgs: Vec<OracleMsg> = agents
            .delivered_messages()
            .iter()
            .map(|(m, live)| OracleMsg {
                msg: m.msg.clone(),
                origin: m.origin.clone(),
                from: m.from.clone(),
                to: m.to.clone(),
                at: m.at.clone(),
                state: m.state.clone(),
                via: m.via.clone(),
                preview: m.preview.clone(),
                live: *live,
            })
            .collect();
        assert_eq!(
            actual_msgs, oracle.messages,
            "{label}: structured drained message list must match de85497e oracle"
        );

        let mut wall_oracle = Wall::in_memory(RulesOptions::default());
        wall_oracle.set_bus_snapshot(Some(expected_snap), String::new());
        for m in &oracle.messages {
            let arrived = m.live.then_some(2_000.0);
            let _ = wall_oracle.note_message(&m.from, &m.to, &m.preview, Some(&m.at), arrived);
        }
        assert_eq!(
            wall_new.run("wall.graph").text,
            wall_oracle.run("wall.graph").text,
            "{label}: wall.graph edges must match de85497e oracle verbatim"
        );
    }

    // Feed the exact same `export_all_hosts.jsonl` through both unfiltered (`All`) and
    // filtered (`Only(["workstation"])`) modes to prove host filtering drops `ignored-host`
    // identically to `export_filtered_workstation.jsonl`.
    let all_jsonl = include_str!(
        "../../../../../crates/agent-feed/tests/fixtures/parity_de85497e/export_all_hosts.jsonl"
    );
    run_case(
        "parity-all",
        HostFilter::All,
        all_jsonl,
        include_str!(
            "../../../../../crates/agent-feed/tests/fixtures/parity_de85497e/expected_all_hosts.json"
        ),
        6,
    );
    run_case(
        "parity-filtered",
        HostFilter::Only(vec!["workstation".to_string()]),
        all_jsonl,
        include_str!(
            "../../../../../crates/agent-feed/tests/fixtures/parity_de85497e/expected_filtered_workstation.json"
        ),
        5,
    );
}

/// Direct projection test from `agent_manage::TaskRow` / `DecisionRow` fixtures onto
/// `wall_core::fleet::FleetWork` (`open_tasks`, `open_tasks_by_owner`, `open_decisions`,
/// explicit `owner` vs `claim_agent@claim_host` fallback, and `known`/`stale` flags).
#[test]
fn fleet_work_projection_maps_task_and_decision_rows_and_owner_fallback() {
    let view = View {
        at: "2026-12-05T09:00:00Z".to_string(),
        host: "IL-Air-M2".to_string(),
        tasks_host: "monolith1".to_string(),
        tasks: vec![
            TaskRow {
                id: "monolith1-t31".to_string(),
                title: "Shared fleet base".to_string(),
                state: "in_progress".to_string(),
                priority: 2,
                owner: "m2-lead@IL-Air-M2".to_string(),
                source: "glyph3d-rs".to_string(),
                updated_at: "2026-12-05T08:50:00Z".to_string(),
                ..TaskRow::default()
            },
            TaskRow {
                id: "monolith1-t9".to_string(),
                title: "GPU team chips".to_string(),
                state: "review".to_string(),
                priority: 1,
                owner: String::new(),
                claim_agent: "wall-ui".to_string(),
                claim_host: "IL-Air-M2".to_string(),
                source: "glyph3d-rs".to_string(),
                blocked_reason: "needs t31".to_string(),
                blocked_by_decision: true,
                updated_at: "2026-12-05T08:55:00Z".to_string(),
                ..TaskRow::default()
            },
            TaskRow {
                id: "monolith1-t7".to_string(),
                title: "Feed swap".to_string(),
                state: "landed".to_string(),
                priority: 2,
                owner: "m2-lead@IL-Air-M2".to_string(),
                source: "glyph3d-rs".to_string(),
                ..TaskRow::default()
            },
            TaskRow {
                id: "monolith1-t99".to_string(),
                title: "Unclaimed open task".to_string(),
                state: "open".to_string(),
                priority: 3,
                claim_agent: "orphan-without-host".to_string(),
                claim_host: String::new(),
                ..TaskRow::default()
            },
        ],
        decisions: vec![
            DecisionRow {
                id: "monolith1-d17".to_string(),
                item_id: "monolith1-t8".to_string(),
                kind: "design".to_string(),
                blocking: true,
                question: "Topbar badge stale rule?".to_string(),
                status: "open".to_string(),
                ..DecisionRow::default()
            },
            DecisionRow {
                id: "monolith1-d10".to_string(),
                item_id: String::new(),
                kind: "install".to_string(),
                blocking: false,
                question: "Install now?".to_string(),
                status: "answered".to_string(),
                ..DecisionRow::default()
            },
        ],
        ..View::default()
    };

    let work = view_to_fleet_work(&view, true, false);
    assert_eq!(work.tasks_host, "monolith1");
    assert!(work.known);
    assert!(!work.stale);
    assert_eq!(work.tasks.len(), 4);
    assert_eq!(work.tasks[1].owner, "wall-ui@IL-Air-M2");
    assert!(work.tasks[1].blocked_by_decision);
    assert_eq!(work.tasks[1].blocked_reason, "needs t31");
    assert_eq!(
        work.tasks[3].owner, "",
        "claim_agent without claim_host must yield \"\", never a bare name"
    );

    let open_ids: Vec<&str> = work
        .open_tasks()
        .into_iter()
        .map(|t| t.id.as_str())
        .collect();
    assert_eq!(
        open_ids,
        vec!["monolith1-t31", "monolith1-t9", "monolith1-t99"]
    );

    let by_owner = work.open_tasks_by_owner();
    assert_eq!(by_owner.len(), 2);
    assert_eq!(
        by_owner["m2-lead@IL-Air-M2"]
            .iter()
            .map(|t| t.id.as_str())
            .collect::<Vec<_>>(),
        vec!["monolith1-t31"]
    );
    assert_eq!(
        by_owner["wall-ui@IL-Air-M2"]
            .iter()
            .map(|t| t.id.as_str())
            .collect::<Vec<_>>(),
        vec!["monolith1-t9"]
    );

    let open_dec = work.open_decisions();
    assert_eq!(open_dec.len(), 1);
    assert_eq!(open_dec[0].id, "monolith1-d17");
    assert_eq!(open_dec[0].item_id, "monolith1-t8");
    assert!(open_dec[0].blocking);
}
