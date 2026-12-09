//! Which slices are wanted, per Fleet tab and for work, and back to zero processes.

use super::*;

/// `tasks` and `decisions` slices are requested ONLY while the agent feed runs AND something
/// shows work (docked Tasks/Decisions tab, topbar badge, or team chip), and zero child
/// processes run while idle (preserving the last known work counts with `stale = true` per
/// `hub-d17` option A).
#[test]
fn work_slices_wanted_only_when_feed_runs_and_something_shows_work_and_idle_spawns_zero() {
    let scratch = Scratch::new("work-slice-demand");
    let stub = scratch.0.join("agent");
    let view_agents = scratch.0.join("view-agents.json");
    let view_work = scratch.0.join("view-work.json");
    let events = scratch.0.join("events.jsonl");
    let argv_log = scratch.0.join("argv.log");

    fs::write(&view_agents, fleet_view_json("coder", "idle")).unwrap();
    fs::write(
        &view_work,
        serde_json::json!({
            "at": "2026-12-05T09:00:00Z",
            "host": "laptop-2",
            "tasks_host": "hub",
            "hosts": [{
                "host": "laptop-2",
                "local": true,
                "reachable": true,
                "slices": ["agents"],
                "agents": [{
                    "name": "coder",
                    "backend": "claude",
                    "session": "coder",
                    "namespace": "agents",
                    "created_at": "2026-12-05T08:00:00Z",
                    "live": true,
                    "attached": true,
                    "status": "idle"
                }]
            }],
            "tasks": [{
                "id": "hub-t31",
                "title": "Shared fleet work base",
                "state": "in_progress",
                "priority": 2,
                "owner": "coder@laptop-2",
                "source": "glyph3d-rs",
                "updated_at": "2026-12-05T08:50:00Z"
            }],
            "decisions": [{
                "id": "hub-d17",
                "item_id": "hub-t8",
                "kind": "design",
                "blocking": true,
                "question": "Topbar badge stale rule?",
                "status": "open"
            }]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
    fs::write(&argv_log, "").unwrap();

    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             raw=\"$*\"\n\
             printf '%s\\n' \"$raw\" >> '{log}'\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}}\" in\n\
               manage)\n\
                 case \"$raw\" in\n\
                   *tasks*|*decisions*) cat '{vw}' ;;\n\
                   *) cat '{va}' ;;\n\
                 esac ;;\n\
               events) exec tail -n +1 -f '{events}' ;;\n\
             esac\n",
            log = argv_log.display(),
            vw = view_work.display(),
            va = view_agents.display(),
            events = events.display(),
        ),
    );

    let mut wall = Wall::in_memory(RulesOptions::default());
    let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));

    // 1. Idle wall with topbar badge shown: ZERO child processes may spawn!
    agents.set_topbar_badge_shown(true);
    let _ = agents.pump(&mut wall, 0.0);
    thread::sleep(Duration::from_millis(80));
    let _ = agents.pump(&mut wall, 0.0);
    assert!(
        agents.is_idle(),
        "topbar badge alone must not wake an idle feed"
    );
    assert!(
        fs::read_to_string(&argv_log).unwrap().trim().is_empty(),
        "zero agent subprocesses may run while idle"
    );

    // 2. Open sidebar with badge off and fleet panel closed: feed runs `--only agents` ONLY,
    //    never asking for `tasks` or `decisions`, and `work.known == false`.
    agents.set_topbar_badge_shown(false);
    assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        wall_core::bus::find_bus_agent(wall.bus_snapshot(), "coder@laptop-2").is_some()
            && agents.feed_state.lock().unwrap().in_flight_reads == 0
    }));
    let log_agents_only = fs::read_to_string(&argv_log).unwrap();
    assert!(
        !log_agents_only.contains("tasks") && !log_agents_only.contains("decisions"),
        "tasks/decisions slices must not be requested when nothing shows work:\n{log_agents_only}"
    );
    assert!(
        !wall.fleet_work().expect("snapshot").known,
        "work.known must be false before tasks/decisions slice is read"
    );

    // 3. Open docked Tasks tab (`wall.fleet.open tasks hub-t31`): `tasks` and
    //    `decisions` slices are requested and projected onto `wall.fleet_work()`.
    assert!(!wall.run("wall.fleet.open tasks hub-t31").is_err());
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        wall.fleet_work().is_some_and(|w| {
            w.known && !w.stale && w.open_tasks().len() == 1 && w.open_decisions().len() == 1
        })
    }));
    let log_with_work = fs::read_to_string(&argv_log).unwrap();
    assert!(
        log_with_work
            .lines()
            .any(|l| l.contains("manage view") && l.contains("tasks") && l.contains("decisions")),
        "expected manage view requesting tasks & decisions slices:\n{log_with_work}"
    );

    // 4. Switch to a non-work tab (`wall.fleet.open friction`): work slices drop and
    //    last known work marks `stale = true` while preserving last known counts.
    assert!(!wall.run("wall.fleet.open friction").is_err());
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        wall.fleet_work().is_some_and(|w| {
            w.known && w.stale && w.open_tasks().len() == 1 && w.open_decisions().len() == 1
        })
    }));

    // 5. Enable topbar badge while feed runs: work slices come back and `stale` clears.
    agents.set_topbar_badge_shown(true);
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        wall.fleet_work()
            .is_some_and(|w| w.known && !w.stale && w.open_decisions().len() == 1)
    }));

    // 6. Close sidebar & Fleet panel via `wall.fleet.close` (idle even with topbar badge
    //    shown): zero subprocesses remain alive, and last known decision count is preserved
    //    with `stale = true` (d17 A).
    assert!(wall.run("wall.sidebar close").text.starts_with("OK"));
    assert!(!wall.run("wall.fleet.close").is_err());
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        agents.is_idle()
    }));
    let work_idle = wall.fleet_work().expect("last snapshot kept while idle");
    assert!(work_idle.known, "d17 option A keeps known=true while idle");
    assert!(
        work_idle.stale,
        "d17 option A dims badge via stale=true while idle"
    );
    assert_eq!(work_idle.open_decisions().len(), 1);
    assert_eq!(work_idle.open_tasks().len(), 1);
    agents.shutdown();
}

/// Re-wanting work after unwanting must keep `work.stale == true` across unrelated
/// agents-only publishes until the fresh work-slice read actually succeeds (regression
/// for t31 MEDIUM #3).
#[test]
fn rewanting_work_keeps_stale_until_fresh_work_read_lands() {
    let scratch = Scratch::new("rewant-work-stale");
    let stub = scratch.0.join("agent");
    let view_agents = scratch.0.join("view-agents.json");
    let view_work = scratch.0.join("view-work.json");
    let gate = scratch.0.join("work.gate");
    let events = scratch.0.join("events.jsonl");

    fs::write(&view_agents, fleet_view_json("coder", "idle")).unwrap();
    let make_work = |state: &str| {
        serde_json::json!({
            "at": "2026-12-05T09:00:00Z",
            "host": "laptop-2",
            "tasks_host": "hub",
            "hosts": [{
                "host": "laptop-2",
                "local": true,
                "reachable": true,
                "slices": ["agents"],
                "agents": [{
                    "name": "coder",
                    "backend": "claude",
                    "session": "coder",
                    "namespace": "agents",
                    "created_at": "2026-12-05T08:00:00Z",
                    "live": true,
                    "attached": true,
                    "status": "idle"
                }]
            }],
            "tasks": [{
                "id": "hub-t31",
                "title": "Shared base",
                "state": state,
                "priority": 2,
                "owner": "coder@laptop-2",
                "source": "glyph3d-rs"
            }],
            "decisions": []
        })
        .to_string()
    };
    fs::write(&view_work, make_work("in_progress")).unwrap();
    fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();

    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             raw=\"$*\"\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}}\" in\n\
               manage)\n\
                 case \"$raw\" in\n\
                   *tasks*|*decisions*)\n\
                     while [ -f '{gate}' ]; do sleep 0.02; done\n\
                     cat '{vw}' ;;\n\
                   *) cat '{va}' ;;\n\
                 esac ;;\n\
               events) exec tail -n +1 -f '{events}' ;;\n\
             esac\n",
            gate = gate.display(),
            vw = view_work.display(),
            va = view_agents.display(),
            events = events.display(),
        ),
    );

    let mut wall = Wall::in_memory(RulesOptions::default());
    let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));

    // 1. Load initial work via Tasks tab.
    assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
    assert!(!wall.run("wall.fleet.open tasks").is_err());
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        wall.fleet_work().is_some_and(|w| {
            w.known
                && !w.stale
                && w.tasks
                    .iter()
                    .any(|t| t.id == "hub-t31" && t.state == "in_progress")
        }) && agents.feed_state.lock().unwrap().in_flight_reads == 0
    }));

    // 2. Unwant work -> stale = true, counts survive; wait for the friction-tab slice read to
    //    settle before gating the re-want work read in step 3.
    assert!(!wall.run("wall.fleet.open friction").is_err());
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        wall.fleet_work()
            .is_some_and(|w| w.known && w.stale && w.open_tasks().len() == 1)
            && agents.feed_state.lock().unwrap().in_flight_reads == 0
    }));

    // 3. Gate the next work read, update view_work to `review`, and re-want work.
    fs::write(&gate, "").unwrap();
    fs::write(&view_work, make_work("review")).unwrap();
    assert!(!wall.run("wall.fleet.open tasks").is_err());
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        agents.feed_state.lock().unwrap().in_flight_reads > 0
    }));

    // 4. Emit an agents-only status line while the work read is still blocked on `gate`:
    //    the agent status publishes, and `work.stale` MUST remain `true` until the gated
    //    work read actually lands!
    {
        use std::io::Write as _;
        let mut f = fs::OpenOptions::new().append(true).open(&events).unwrap();
        writeln!(
            f,
            "{{\"kind\":\"status\",\"host\":\"laptop-2\",\"agent\":\"coder\",\"status\":\"processing\",\"event\":\"UserPromptSubmit\",\"at\":\"2026-12-05T09:01:00Z\"}}"
        )
        .unwrap();
    }
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        wall_core::bus::find_bus_agent(wall.bus_snapshot(), "coder@laptop-2")
            .is_some_and(|a| a.status.as_deref() == Some("processing"))
    }));
    let mid_work = wall.fleet_work().expect("work present");
    assert!(
        mid_work.stale,
        "work.stale must stay true across unrelated publishes until the re-wanted work read finishes"
    );
    assert_eq!(mid_work.tasks[0].state, "in_progress");

    // 5. Release the gate: fresh work lands and `stale` clears to `false`.
    let _ = fs::remove_file(&gate);
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        wall.fleet_work().is_some_and(|w| {
            w.known
                && !w.stale
                && w.tasks
                    .iter()
                    .any(|t| t.id == "hub-t31" && t.state == "review")
        })
    }));

    // 6. Close sidebar + fleet via `wall.fleet.close` -> zero subprocesses.
    assert!(wall.run("wall.sidebar close").text.starts_with("OK"));
    assert!(!wall.run("wall.fleet.close").is_err());
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        agents.is_idle()
    }));
    agents.shutdown();
}

/// Per-tab slices (`sessions`, `friction`, `history`, `data`, `usage`) are requested ONLY
/// while that tab is open in the docked Fleet panel, and closing the panel (`wall.fleet.close`)
/// returns the wall to zero child processes even while the topbar badge is visible.
#[test]
fn fleet_panel_per_tab_slices_gating_and_close_returns_to_zero_processes() {
    let scratch = Scratch::new("fleet-tab-slices");
    let stub = scratch.0.join("agent");
    let view_full = scratch.0.join("view-full.json");
    let events = scratch.0.join("events.jsonl");
    let argv_log = scratch.0.join("argv.log");

    fs::write(
        &view_full,
        serde_json::json!({
            "at": "2026-12-05T09:00:00Z",
            "host": "laptop-2",
            "tasks_host": "hub",
            "hosts": [{
                "host": "laptop-2",
                "local": true,
                "reachable": true,
                "slices": ["agents", "sessions", "friction", "history", "data", "usage"],
                "agents": [{
                    "name": "coder",
                    "backend": "claude",
                    "session": "coder",
                    "namespace": "agents",
                    "created_at": "2026-12-05T08:00:00Z",
                    "live": true,
                    "attached": true,
                    "status": "waiting",
                    "tool": "Bash"
                }],
                "sessions": [{
                    "session_id": "sess-99",
                    "harness": "agy",
                    "state": "running",
                    "agent": "coder",
                    "project": "glyph3d-rs",
                    "title": "Fleet test",
                    "mtime": "2026-12-05T08:59:00Z",
                    "size": 2048
                }],
                "friction": [{
                    "id": 7,
                    "kind": "bug",
                    "status": "open",
                    "summary": "Tab slice test",
                    "votes": 2,
                    "created_at": "2026-12-05T08:50:00Z"
                }],
                "history": [{
                    "at": "2026-12-05T08:55:00Z",
                    "agent": "coder",
                    "command": ["agent", "list"],
                    "exit_code": 0,
                    "duration_ms": 12
                }],
                "data": {
                    "total_bytes": 1024,
                    "sessions_bytes": 1024
                },
                "usage": {
                    "fresh": true
                }
            }],
            "tasks": [{
                "id": "hub-t8",
                "title": "Docked Fleet panel",
                "state": "in_progress",
                "priority": 1,
                "owner": "coder@laptop-2",
                "source": "glyph3d-rs",
                "updated_at": "2026-12-05T08:55:00Z"
            }],
            "decisions": [{
                "id": "hub-d17",
                "item_id": "hub-t8",
                "kind": "design",
                "blocking": true,
                "question": "Badge rule?",
                "status": "open"
            }]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
    fs::write(&argv_log, "").unwrap();

    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$*\" >> '{log}'\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}}\" in\n\
               manage) cat '{vf}' ;;\n\
               events) exec tail -n +1 -f '{events}' ;;\n\
             esac\n",
            log = argv_log.display(),
            vf = view_full.display(),
            events = events.display(),
        ),
    );

    let mut wall = Wall::in_memory(RulesOptions::default());
    let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));

    // Topbar badge visible while idle: ZERO child processes.
    agents.set_topbar_badge_shown(true);
    let _ = agents.pump(&mut wall, 0.0);
    thread::sleep(Duration::from_millis(60));
    let _ = agents.pump(&mut wall, 0.0);
    assert!(agents.is_idle());
    assert!(fs::read_to_string(&argv_log).unwrap().trim().is_empty());

    // Open Tasks tab: requests tasks+decisions+agents, NOT sessions/friction/history/data/usage.
    assert!(!wall.run("wall.fleet.open tasks").is_err());
    assert!(
        wait_until(Duration::from_secs(5), || {
            let _ = agents.pump(&mut wall, 0.0);
            wall.fleet_work()
                .is_some_and(|w| w.known && !w.stale && w.open_decisions().len() == 1)
                && agents.feed_state.lock().unwrap().in_flight_reads == 0
        }),
        "work={:?} feed_err={:?} argv={:?}",
        wall.fleet_work(),
        agents.feed_state.lock().unwrap().error,
        fs::read_to_string(&argv_log).unwrap_or_default()
    );
    let log_has_only_slice = |log: &str, name: &str| -> bool {
        log.lines().any(|line| {
            let mut words = line.split_whitespace();
            while let Some(w) = words.next() {
                if w == "--only" {
                    if let Some(csv) = words.next() {
                        if csv.split(',').any(|s| s == name) {
                            return true;
                        }
                    }
                }
            }
            false
        })
    };

    let log_tasks = fs::read_to_string(&argv_log).unwrap();
    for excluded in ["sessions", "friction", "history", "data", "usage"] {
        assert!(
            !log_has_only_slice(&log_tasks, excluded),
            "slice `{excluded}` must not be requested while only Tasks tab is open:\n{log_tasks}"
        );
    }
    // Projected AgentOffers should be present on the waiting agent in `wall.bus_snapshot()`.
    let waiting_agent = wall_core::bus::find_bus_agent(wall.bus_snapshot(), "coder@laptop-2")
        .expect("waiting agent present");
    let offers = waiting_agent
        .offers
        .as_ref()
        .expect("AgentOffers projected onto AgentRecord");
    assert!(offers.approve.ready);
    assert!(offers.deny.ready);

    // Open each non-work tab in turn and verify its slice is requested ONLY once opened.
    for (tab, slice_name) in [
        ("sessions", "sessions"),
        ("friction", "friction"),
        ("history", "history"),
        ("data", "data"),
        ("usage", "usage"),
    ] {
        let before = fs::read_to_string(&argv_log).unwrap();
        assert!(
            !log_has_only_slice(&before, slice_name),
            "slice `{slice_name}` requested before opening tab `{tab}`:\n{before}"
        );
        assert!(!wall.run(format!("wall.fleet.open {tab}")).is_err());
        assert!(
            wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                let cur = fs::read_to_string(&argv_log).unwrap_or_default();
                log_has_only_slice(&cur, slice_name)
                    && agents.feed_state.lock().unwrap().in_flight_reads == 0
            }),
            "tab `{tab}` should request slice `{slice_name}`"
        );
    }

    // L1: Switching away from `usage` back to `tasks` unwants `usage` (and every other
    // non-work tab slice) so a subsequent refresh does NOT request `usage` again.
    assert!(!wall.run("wall.fleet.open tasks").is_err());
    let _ = agents.pump(&mut wall, 0.0);
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        agents.feed_state.lock().unwrap().in_flight_reads == 0
    }));
    let log_before_reopen = fs::read_to_string(&argv_log).unwrap();
    // Switch to `sessions` to force a fresh view read and verify `usage`/`data`/`history`/
    // `friction` are no longer requested.
    assert!(!wall.run("wall.fleet.open sessions").is_err());
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        let cur = fs::read_to_string(&argv_log).unwrap_or_default();
        cur.len() > log_before_reopen.len()
            && agents.feed_state.lock().unwrap().in_flight_reads == 0
    }));
    let log_after_reopen = fs::read_to_string(&argv_log).unwrap();
    let delta = &log_after_reopen[log_before_reopen.len()..];
    assert!(
        log_has_only_slice(delta, "sessions"),
        "expected sessions slice in refresh delta:\n{delta}"
    );
    for unwanted in ["usage", "data", "history", "friction"] {
        assert!(
            !log_has_only_slice(delta, unwanted),
            "unwanted tab slice `{unwanted}` must not be requested after switching away:\n{delta}"
        );
    }

    // Close Fleet panel while topbar badge stays visible: zero child processes, last known
    // decision count preserved with `stale = true` (hub-d17 option A).
    assert!(!wall.run("wall.fleet.close").is_err());
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        agents.is_idle()
    }));
    let work_after = wall.fleet_work().expect("last work preserved");
    assert!(work_after.known);
    assert!(work_after.stale);
    assert_eq!(work_after.open_decisions().len(), 1);
    agents.shutdown();
}

/// Deterministic regression test for friction #135: when `want_work` bounces `true -> false ->
/// true` while a `fresh = true` full read covering `Tasks + Decisions` is already in flight
/// (e.g. triggered by `BusLine::Connected`), `agent-manager-core::Model::set_wanted_slices`
/// reuses that in-flight fresh read instead of queueing a duplicate work read in `full_again`.
/// `WorkerState` must clear `work.stale` when that authoritative fresh read lands instead of
/// leaving `work.stale == true` permanently stuck with `in_flight_reads == 0`.
#[test]
fn rewanting_work_during_in_flight_fresh_work_read_clears_stale_without_deadlock() {
    use crate::worker::{FeedState, WorkerControl, WorkerInbox, WorkerMsg, WorkerState};
    use agent_feed::{BusLine, Slice};
    use std::collections::HashMap;
    use std::sync::{Condvar, Mutex};

    let scratch = Scratch::new("work-fresh-bounce");
    let stub = scratch.0.join("agent");
    let view_agents = scratch.0.join("view-agents.json");
    let view_work = scratch.0.join("view-work.json");
    let events = scratch.0.join("events.jsonl");

    fs::write(&view_agents, fleet_view_json("coder", "idle")).unwrap();
    fs::write(
        &view_work,
        serde_json::json!({
            "at": "2026-12-08T10:00:00Z",
            "host": "laptop-2",
            "tasks_host": "hub",
            "hosts": [{
                "host": "laptop-2",
                "local": true,
                "reachable": true,
                "slices": ["agents"],
                "agents": [{
                    "name": "coder",
                    "backend": "claude",
                    "status": "idle",
                    "live": true
                }]
            }],
            "tasks": [{
                "id": "hub-t31",
                "title": "Shared fleet work base",
                "state": "in_progress",
                "priority": 2,
                "owner": "coder@laptop-2",
                "source": "glyph3d-rs",
                "updated_at": "2026-12-08T09:50:00Z"
            }],
            "decisions": [{
                "id": "hub-d17",
                "item_id": "hub-t8",
                "kind": "design",
                "blocking": true,
                "question": "Topbar badge stale rule?",
                "status": "open"
            }]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(&events, "").unwrap();
    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             raw=\"$*\"\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}}\" in\n\
               manage)\n\
                 case \"$raw\" in\n\
                   *tasks*|*decisions*) cat '{vw}' ;;\n\
                   *) cat '{va}' ;;\n\
                 esac ;;\n\
               events) exec tail -n +1 -f '{events}' ;;\n\
             esac\n",
            vw = view_work.display(),
            va = view_agents.display(),
            events = events.display(),
        ),
    );

    let control = Arc::new((Mutex::new(WorkerControl::default()), Condvar::new()));
    let inbox = Arc::new(Mutex::new(WorkerInbox::default()));
    let feed_state = Arc::new(Mutex::new(FeedState::default()));
    let followers = Arc::new(Mutex::new(HashMap::new()));
    let shutdown_cancel = Arc::new(AtomicBool::new(false));
    let mut worker = WorkerState::new(
        fast_fleet_options(&stub),
        Arc::clone(&control),
        inbox,
        Arc::clone(&feed_state),
        followers,
        shutdown_cancel,
        Arc::new(|| {}),
    );

    let wait_full_read_done = |control: &Arc<(Mutex<WorkerControl>, Condvar)>| -> WorkerMsg {
        let (lock, cvar) = &**control;
        let mut ctrl = lock.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(pos) = ctrl
                .internal
                .iter()
                .position(|m| matches!(m, WorkerMsg::FullReadDone { .. }))
            {
                return ctrl.internal.remove(pos).unwrap();
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for FullReadDone");
            let (next, _) = cvar.wait_timeout(ctrl, remaining).unwrap();
            ctrl = next;
        }
    };

    // 1. Start feed with work wanted (`Tasks` tab open) and let initial read settle.
    worker.handle_demand(true, false, true, None, 1);
    let gen = worker.follower.generation();
    let initial_done = wait_full_read_done(&control);
    worker.handle_internal(initial_done);
    {
        let st = feed_state.lock().unwrap();
        assert!(st.work.known && !st.work.stale);
        assert_eq!(st.in_flight_reads, 0);
    }

    // 2. `BusLine::Connected` starts a `fresh = true` full read covering `[Agents, Tasks,
    //    Decisions]`. Hold its completion unprocessed to keep `model.reads.full` occupied.
    worker.handle_internal(WorkerMsg::BusLine(gen, BusLine::Connected));
    let connected_read_done = wait_full_read_done(&control);

    // 3. Bounce `want_work`: `true -> false` (switch to Friction tab), then `false -> true`
    //    (enable topbar badge) WHILE the `fresh = true` work read is still in flight.
    worker.handle_demand(true, false, false, Some(Slice::Friction), 1);
    assert!(
        feed_state.lock().unwrap().work.stale,
        "unwanting work marks work.stale = true"
    );
    worker.handle_demand(true, false, true, Some(Slice::Friction), 1);

    // 4. Now the in-flight `fresh = true` read covering `[Agents, Tasks, Decisions]` finishes,
    //    followed by any queued `[Friction]` refresh. Once `in_flight_reads == 0`, `work.stale`
    //    MUST be `false` (not stuck `true` forever).
    worker.handle_internal(connected_read_done);
    while feed_state.lock().unwrap().in_flight_reads > 0 {
        let follow_up = wait_full_read_done(&control);
        worker.handle_internal(follow_up);
    }
    {
        let st = feed_state.lock().unwrap();
        assert_eq!(st.in_flight_reads, 0);
        assert!(st.work.known);
        assert!(
            !st.work.stale,
            "work.stale must clear once the in-flight fresh work read reused by Model completes (friction #135)"
        );
        assert_eq!(st.work.open_decisions().len(), 1);
    }

    worker.stop_all_feeds(false, true);
}
