//! Window visibility gating (t42): hide, restore, flapping, and actions while hidden.

use std::io::Write;

use agent_feed::Slice;

use super::*;
use wall_core::router::CommandReply;

/// Hiding the window (minimised or occluded) tears down pixel-only feeds (`want_fleet`,
/// `want_work`, `wanted_tab_slice`, `want_sessions`, `ReadItemDetail`) to zero processes,
/// and becoming visible again issues exactly ONE `fresh: true` read (`--fresh`) for the
/// wanted slices without re-reading on subsequent pumps or focus changes.
#[test]
fn visibility_hide_stops_feed_and_restore_does_one_fresh_read() {
    let scratch = Scratch::new("vis-fresh");
    let stub = scratch.0.join("agent");
    let view_json = scratch.0.join("view.json");
    let task_detail_json = scratch.0.join("task-detail.json");
    let events = scratch.0.join("events.jsonl");
    let argv_log = scratch.0.join("argv.log");

    fs::write(
        &view_json,
        serde_json::json!({
            "at": "2026-12-05T09:00:00Z",
            "host": "host-a",
            "tasks_host": "host-a",
            "hosts": [{
                "host": "host-a",
                "local": true,
                "reachable": true,
                "slices": ["agents"],
                "agents": [{
                    "name": "worker",
                    "backend": "claude",
                    "session": "worker",
                    "namespace": "agents",
                    "created_at": "2026-12-05T08:00:00Z",
                    "live": true,
                    "attached": true,
                    "status": "idle"
                }]
            }],
            "tasks": [{
                "id": "task-1",
                "title": "First task",
                "state": "open",
                "priority": 1,
                "source": "repo",
                "updated_at": "2026-12-05T08:55:00Z"
            }, {
                "id": "task-2",
                "title": "Second task",
                "state": "open",
                "priority": 2,
                "source": "repo",
                "updated_at": "2026-12-05T08:56:00Z"
            }],
            "decisions": []
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        &task_detail_json,
        serde_json::json!({
            "id": "task-1",
            "title": "First task",
            "state": "open",
            "priority": 1,
            "source": "repo",
            "updated_at": "2026-12-05T08:55:00Z"
        })
        .to_string(),
    )
    .unwrap();
    // Keep `events.jsonl` empty so no background `Connected` handshake races `argv_log`
    // against the visibility-restore fresh read (order- and count-robust).
    fs::write(&events, "").unwrap();
    fs::write(&argv_log, "").unwrap();

    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$*\" >> '{log}'\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}}\" in\n\
               manage) cat '{vf}' ;;\n\
               task) cat '{td}' ;;\n\
               events) exec tail -n +1 -f '{events}' ;;\n\
             esac\n",
            log = argv_log.display(),
            vf = view_json.display(),
            td = task_detail_json.display(),
            events = events.display(),
        ),
    );

    let mut wall = Wall::in_memory(RulesOptions::default());
    let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));

    // 1. Visible with Fleet panel open on Tasks tab (and task-1 selected): wait for initial
    //    load to settle cleanly.
    assert!(!wall.run("wall.fleet.open tasks task-1").is_err());
    assert!(
        wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall.fleet_work().is_some_and(|w| w.known && !w.stale)
                && agents.feed_state.lock().unwrap().in_flight_reads == 0
                && !agents.feed_state.lock().unwrap().model_reads_busy
        }),
        "initial load timed out; argv=\n{}",
        fs::read_to_string(&argv_log).unwrap_or_default()
    );
    assert!(!agents.is_idle());
    assert_eq!(
        agents.last_selected_item,
        Some((ItemKind::Task, "task-1".to_string()))
    );

    // 2. Window becomes hidden (minimised or occluded): stops all child processes and
    //    clears `last_selected_item` so `ReadItemDetail` does not fire while hidden.
    agents.set_visible(false);
    let _ = agents.pump(&mut wall, 0.0);
    assert!(
        wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            agents.is_idle()
        }),
        "hiding the window must stop all pixel-only agent child processes"
    );
    assert!(wall.fleet_work().is_some_and(|w| w.known && w.stale));
    assert_eq!(agents.last_selected_item, None);

    let log_while_hidden = fs::read_to_string(&argv_log).unwrap();
    // Selecting another task while hidden + pumping repeatedly must not spawn any read or
    // arm `ReadItemDetail`.
    assert!(!wall.run("wall.fleet.open tasks task-2").is_err());
    for _ in 0..5 {
        agents.set_visible(false);
        let _ = agents.pump(&mut wall, 0.0);
    }
    assert!(agents.is_idle());
    assert_eq!(agents.last_selected_item, None);
    assert_eq!(
        fs::read_to_string(&argv_log).unwrap(),
        log_while_hidden,
        "hidden window must not spawn manage view, events, or item detail reads"
    );

    // 3. Window becomes visible again: exactly ONE fresh `manage view --fresh` read, and
    //    `last_selected_item` re-arms for `task-2`.
    agents.set_visible(true);
    let _ = agents.pump(&mut wall, 0.0);
    assert!(
        wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            agents.feed_state.lock().unwrap().observed_visible_gen == 1
                && wall.fleet_work().is_some_and(|w| w.known && !w.stale)
                && agents.feed_state.lock().unwrap().in_flight_reads == 0
                && !agents.feed_state.lock().unwrap().model_reads_busy
        }),
        "restore timed out; argv=\n{}",
        fs::read_to_string(&argv_log).unwrap_or_default()
    );
    assert_eq!(
        agents.last_selected_item,
        Some((ItemKind::Task, "task-2".to_string()))
    );

    let log_after_restore = fs::read_to_string(&argv_log).unwrap();
    let delta = &log_after_restore[log_while_hidden.len()..];
    let view_reads: Vec<&str> = delta
        .lines()
        .filter(|l| l.contains("manage view"))
        .collect();
    let fresh_reads = view_reads
        .iter()
        .filter(|l| l.split_whitespace().any(|w| w == "--fresh"))
        .count();
    assert_eq!(
        view_reads.len(),
        1,
        "restoring visibility must perform exactly ONE manage view read; delta:\n{delta}"
    );
    assert_eq!(
        fresh_reads, 1,
        "visibility-restore read must pass --fresh; delta:\n{delta}"
    );

    // 4. Subsequent pumps and redundant `set_visible(true)` calls (e.g. focus changes or
    //    frame wakes while already visible) must NOT trigger additional reads.
    for _ in 0..10 {
        agents.set_visible(true);
        let _ = agents.pump(&mut wall, 0.0);
    }
    let log_after_wakes = fs::read_to_string(&argv_log).unwrap();
    let extra_views = log_after_wakes[log_after_restore.len()..]
        .lines()
        .filter(|l| l.contains("manage view"))
        .count();
    assert_eq!(
        extra_views, 0,
        "pumps while already visible must not issue extra manage view reads"
    );
    agents.shutdown();
}

/// Rapid visibility flapping never stacks concurrent reads or leaks `events` followers, and
/// closing the Fleet panel while hidden keeps the wall idle on restore with zero spawns.
#[test]
fn visibility_flapping_and_panel_close_while_hidden_never_stack_or_leak() {
    let scratch = Scratch::new("vis-flap");
    let stub = scratch.0.join("agent");
    let view_json = scratch.0.join("view.json");
    let events = scratch.0.join("events.jsonl");
    let argv_log = scratch.0.join("argv.log");
    let events_pids = scratch.0.join("events.pids");
    let view_gate = scratch.0.join("view.gate");
    let view_entered = scratch.0.join("view.entered");

    struct GateGuard(PathBuf);
    impl Drop for GateGuard {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }
    let _gate_guard = GateGuard(view_gate.clone());

    fs::write(
        &view_json,
        serde_json::json!({
            "at": "2026-12-05T09:00:00Z",
            "host": "host-a",
            "tasks_host": "host-a",
            "hosts": [{
                "host": "host-a",
                "local": true,
                "reachable": true,
                "slices": ["agents"],
                "agents": []
            }],
            "tasks": [],
            "decisions": []
        })
        .to_string(),
    )
    .unwrap();
    fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
    fs::write(&argv_log, "").unwrap();
    fs::write(&events_pids, "").unwrap();
    fs::write(&view_gate, "hold").unwrap();

    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$*\" >> '{log}'\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}}\" in\n\
               manage)\n\
                 printf '1\\n' >> '{entered}'\n\
                 while [ -f '{gate}' ]; do sleep 0.01; done\n\
                 cat '{vf}' ;;\n\
               events)\n\
                 printf '%s\\n' \"$$\" >> '{pids}'\n\
                 exec tail -n +1 -f '{events}' ;;\n\
             esac\n",
            log = argv_log.display(),
            entered = view_entered.display(),
            gate = view_gate.display(),
            vf = view_json.display(),
            pids = events_pids.display(),
            events = events.display(),
        ),
    );

    let mut wall = Wall::in_memory(RulesOptions::default());
    let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));

    // 1. Open Tasks tab while gated so the initial read is actively in flight.
    assert!(!wall.run("wall.fleet.open tasks").is_err());
    let _ = agents.pump(&mut wall, 0.0);
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        view_entered.exists()
    }));

    // 2. Rapidly flap visibility `false -> true -> false -> true -> false -> true` while the
    //    read is gated.
    for _ in 0..3 {
        agents.set_visible(false);
        let _ = agents.pump(&mut wall, 0.0);
        agents.set_visible(true);
        let _ = agents.pump(&mut wall, 0.0);
    }
    let expected_gen = agents.visible_gen;
    assert_eq!(expected_gen, 3);

    // Release the gate and wait for the worker to settle at the latest `visible_gen`.
    let _ = fs::remove_file(&view_gate);
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        agents.feed_state.lock().unwrap().observed_visible_gen == expected_gen
            && wall.fleet_work().is_some_and(|w| w.known && !w.stale)
            && agents.feed_state.lock().unwrap().in_flight_reads == 0
    }));

    let log_after_flap = fs::read_to_string(&argv_log).unwrap();
    let last_view = log_after_flap
        .lines()
        .rev()
        .find(|l| l.contains("manage view"))
        .expect("at least one manage view after flap");
    assert!(
        last_view.split_whitespace().any(|w| w == "--fresh"),
        "final read after visibility flap must be --fresh; got: {last_view}"
    );

    // 3. Hide, wait for idle, verify EVERY prior `events` follower PID has exited (zero leaks).
    agents.set_visible(false);
    let _ = agents.pump(&mut wall, 0.0);
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        agents.is_idle()
    }));
    #[cfg(unix)]
    {
        let pids: Vec<i32> = fs::read_to_string(&events_pids)
            .unwrap()
            .lines()
            .filter_map(|l| l.trim().parse::<i32>().ok())
            .collect();
        assert!(
            !pids.is_empty(),
            "expected at least one recorded events pid"
        );
        for pid in pids {
            assert!(
                wait_until(STUB_WAIT, || {
                    // SAFETY: `kill(pid, 0)` only probes process existence without sending a signal.
                    unsafe { libc::kill(pid, 0) != 0 }
                }),
                "events follower pid {pid} leaked after hiding"
            );
        }
    }

    // 4. Close the Fleet panel while hidden, then restore visibility: wall must stay idle
    //    with ZERO new `manage view` or `events` spawns.
    let log_before_close_restore = fs::read_to_string(&argv_log).unwrap();
    assert!(!wall.run("wall.fleet.close").is_err());
    let _ = agents.pump(&mut wall, 0.0);
    agents.set_visible(true);
    let next_gen = agents.visible_gen;
    let _ = agents.pump(&mut wall, 0.0);
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        agents.feed_state.lock().unwrap().observed_visible_gen == next_gen
    }));
    assert!(agents.is_idle());
    assert_eq!(
        fs::read_to_string(&argv_log).unwrap(),
        log_before_close_restore,
        "restoring visibility after closing the panel while hidden must spawn zero processes"
    );
    agents.shutdown();
}

/// While the window is hidden:
/// - `wallctl` fleet action verbs still run on demand and return their real outcome, leaving
///   zero background processes behind.
/// - A mutation already running when the window hides finishes undisturbed.
/// - Prior `wall.attach` / `wall.bus` calls from while visible do NOT keep `agent events`
///   running after hiding; and a `wall.bus` invoked while hidden fetches one agents-only
///   snapshot and then lapses back to zero processes.
/// - Becoming visible while a hidden `wall.bus` is in flight issues a `--fresh` read of all
///   wanted slices.
#[test]
fn hidden_window_keeps_wallctl_actions_and_bus_requested_alive() {
    let scratch = Scratch::new("vis-nonpixel");
    let stub = scratch.0.join("agent");
    let view_json = scratch.0.join("view.json");
    let events = scratch.0.join("events.jsonl");
    let argv_log = scratch.0.join("argv.log");
    let claim_gate = scratch.0.join("claim.gate");
    let claim_entered = scratch.0.join("claim.entered");
    let view_gate = scratch.0.join("view.gate");
    let view_entered = scratch.0.join("view.entered");

    struct GateGuard(PathBuf);
    impl Drop for GateGuard {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }
    let _claim_guard = GateGuard(claim_gate.clone());
    let _view_guard = GateGuard(view_gate.clone());

    fs::write(
        &view_json,
        serde_json::json!({
            "at": "2026-12-05T09:00:00Z",
            "host": "host-a",
            "tasks_host": "host-a",
            "hosts": [{
                "host": "host-a",
                "local": true,
                "reachable": true,
                "slices": ["agents"],
                "agents": [{
                    "name": "worker",
                    "backend": "claude",
                    "session": "worker",
                    "namespace": "agents",
                    "created_at": "2026-12-05T08:00:00Z",
                    "live": true,
                    "attached": false,
                    "status": "idle"
                }]
            }],
            "tasks": [{
                "id": "task-open",
                "title": "Claimable task",
                "state": "open",
                "priority": 1,
                "source": "repo",
                "updated_at": "2026-12-05T08:55:00Z"
            }],
            "decisions": []
        })
        .to_string(),
    )
    .unwrap();
    fs::write(&events, "").unwrap();
    fs::write(&argv_log, "").unwrap();

    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$*\" >> '{log}'\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}}\" in\n\
               manage)\n\
                 if [ -f '{vgate}' ]; then\n\
                   printf '1\\n' > '{ventered}'\n\
                   while [ -f '{vgate}' ]; do sleep 0.01; done\n\
                 fi\n\
                 cat '{vf}' ;;\n\
               events) exec tail -n +1 -f '{events}' ;;\n\
               task)\n\
                 if [ -f '{gate}' ]; then\n\
                   printf '1\\n' > '{entered}'\n\
                   while [ -f '{gate}' ]; do sleep 0.01; done\n\
                 fi\n\
                 printf 'claimed task-open\\n' ;;\n\
             esac\n",
            log = argv_log.display(),
            vgate = view_gate.display(),
            ventered = view_entered.display(),
            vf = view_json.display(),
            events = events.display(),
            gate = claim_gate.display(),
            entered = claim_entered.display(),
        ),
    );

    let mut wall = Wall::in_memory(RulesOptions::default());
    let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));

    // 1. Open Tasks tab, hide, wait for idle, then run a `wallctl` action while hidden.
    assert!(!wall.run("wall.fleet.open tasks").is_err());
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        wall.fleet_work().is_some_and(|w| w.known && !w.stale)
            && agents.feed_state.lock().unwrap().in_flight_reads == 0
    }));
    agents.set_visible(false);
    let _ = agents.pump(&mut wall, 0.0);
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        agents.is_idle()
    }));

    let reply = agents.run_control_verb_blocking(&mut wall, "wall.task.claim task-open");
    assert!(
        !reply.is_err(),
        "wallctl action while hidden must succeed; got: {reply:?}"
    );
    assert!(
        agents.is_idle(),
        "on-demand wallctl action while hidden must leave zero background processes"
    );

    // 2. Start a gated mutation while visible, hide while it is running, verify feed stops
    //    and the mutation finishes cleanly once unblocked.
    agents.set_visible(true);
    let _ = agents.pump(&mut wall, 0.0);
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        wall.fleet_work().is_some_and(|w| w.known && !w.stale)
            && agents.feed_state.lock().unwrap().in_flight_reads == 0
    }));
    fs::write(&claim_gate, "hold").unwrap();
    let (tx, rx) = std::sync::mpsc::sync_channel::<CommandReply>(1);
    let lookup = wall_core::wall::screen_lookup(|_| None);
    agents.run_control_verb_with_screens(
        &mut wall,
        "wall.task.claim task-open",
        &lookup,
        move |r| {
            let _ = tx.send(r);
        },
    );
    assert!(wait_until(STUB_WAIT, || claim_entered.exists()));
    agents.set_visible(false);
    let _ = agents.pump(&mut wall, 0.0);
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        agents.is_idle()
    }));
    let _ = fs::remove_file(&claim_gate);
    let inflight_reply = rx
        .recv_timeout(STUB_WAIT)
        .expect("in-flight mutation must deliver reply after hiding");
    assert!(
        !inflight_reply.is_err(),
        "in-flight mutation must succeed across hide; got: {inflight_reply:?}"
    );

    // 3. MED 4: A prior `wall.attach` / `wall.bus` from while visible must NOT pin `agent
    //    events` alive after hiding.
    agents.set_visible(true);
    let _ = agents.run_verb(&mut wall, "wall.bus");
    let _ = agents.run_verb(&mut wall, "wall.attach worker@host-a");
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        wall.fleet_work().is_some_and(|w| w.known && !w.stale)
            && agents.feed_state.lock().unwrap().in_flight_reads == 0
    }));
    agents.set_visible(false);
    let _ = agents.pump(&mut wall, 0.0);
    assert!(
        wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            agents.is_idle()
        }),
        "past wall.bus/wall.attach from while visible must not keep the feed alive when hidden"
    );

    // 4. A `wall.bus` invoked while hidden fetches one agents-only snapshot (no pixel slices)
    //    and then lapses back to zero processes once answered.
    let log_before_hidden_bus = fs::read_to_string(&argv_log).unwrap();
    let _ = agents.run_control_verb_blocking(&mut wall, "wall.bus");
    assert!(
        wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            let cur = fs::read_to_string(&argv_log).unwrap_or_default();
            cur[log_before_hidden_bus.len()..].contains("manage view") && agents.is_idle()
        }),
        "hidden wall.bus must fetch one agents-only snapshot and lapse back to idle; argv=\n{}",
        fs::read_to_string(&argv_log).unwrap_or_default()
    );
    let hidden_bus_delta = &fs::read_to_string(&argv_log).unwrap()[log_before_hidden_bus.len()..];
    assert!(
        !hidden_bus_delta.contains("tasks") && !hidden_bus_delta.contains("decisions"),
        "hidden wall.bus must not request pixel-only work slices:\n{hidden_bus_delta}"
    );

    // 5. Restoring visibility while a hidden `wall.bus` read is still in flight upgrades the
    //    restored pixel slices to `--fresh`.
    fs::write(&view_gate, "hold").unwrap();
    let _ = fs::remove_file(&view_entered);
    agents.request_bus();
    let _ = agents.pump(&mut wall, 0.0);
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        view_entered.exists()
    }));
    let log_before_bus_restore = fs::read_to_string(&argv_log).unwrap();
    agents.set_visible(true);
    let restore_gen = agents.visible_gen;
    let _ = agents.pump(&mut wall, 0.0);
    let _ = fs::remove_file(&view_gate);
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        agents.feed_state.lock().unwrap().observed_visible_gen == restore_gen
            && wall.fleet_work().is_some_and(|w| w.known && !w.stale)
            && agents.feed_state.lock().unwrap().in_flight_reads == 0
            && !agents.feed_state.lock().unwrap().model_reads_busy
    }));
    let log_after_bus_restore = fs::read_to_string(&argv_log).unwrap();
    let delta = &log_after_bus_restore[log_before_bus_restore.len()..];
    let view_reads: Vec<&str> = delta
        .lines()
        .filter(|l| l.contains("manage view"))
        .collect();
    assert_eq!(
        view_reads.len(),
        1,
        "restoring visibility during an in-flight hidden bus read must issue ONE follow-up view read; delta:\n{delta}"
    );
    assert!(
        view_reads[0].split_whitespace().any(|w| w == "--fresh"),
        "visibility-restore read must pass --fresh; got: {}",
        view_reads[0]
    );
    agents.shutdown();
}

/// HIGH 1 + LOW 5:
/// - Opening an Agent View while hidden (when `AgentViews` already has cached sessions)
///   defers `ReadSession` rather than dropping it; while hidden zero transcript reads run and
///   the view stays `loading`, and on restore the deferred read executes, `loading` clears,
///   events populate, and live follow starts.
/// - A `WorkerCmd::FollowSession` already queued in `WorkerControl` when hiding is dropped
///   by the worker (`!active_want_sessions`) so no follower starts while hidden.
/// - Opening and closing an Agent View while hidden drops its deferred read so restore runs
///   zero transcript reads for the closed view.
#[test]
fn agent_view_opened_while_hidden_defers_read_and_clears_loading_on_restore() {
    let scratch = Scratch::new("vis-agent-view");
    let stub = scratch.0.join("agent");
    let view_json = scratch.0.join("view.json");
    let transcript_page = scratch.0.join("page.jsonl");
    let follow_extra = scratch.0.join("follow.jsonl");
    let events = scratch.0.join("events.jsonl");
    let argv_log = scratch.0.join("argv.log");

    let transcript_file = scratch.0.join("sess-1.jsonl");
    fs::write(&transcript_file, "").unwrap();
    let transcript_path = transcript_file.to_string_lossy().into_owned();

    fs::write(
        &view_json,
        serde_json::json!({
            "at": "2026-12-05T09:00:00Z",
            "host": "host-a",
            "tasks_host": "host-a",
            "hosts": [{
                "host": "host-a",
                "local": true,
                "reachable": true,
                "slices": ["agents", "sessions"],
                "agents": [{
                    "name": "coder",
                    "backend": "claude",
                    "harness": "claude",
                    "session": "coder",
                    "namespace": "agents",
                    "created_at": "2026-12-05T08:00:00Z",
                    "live": true,
                    "attached": true,
                    "status": "idle",
                    "session_id": "sess-1",
                    "transcript": transcript_path,
                    "cwd": "/tmp/proj"
                }],
                "sessions": [{
                    "session_id": "sess-1",
                    "harness": "claude",
                    "path": transcript_path,
                    "size": 128,
                    "mtime": "2026-12-05T08:59:00Z",
                    "cwd": "/tmp/proj",
                    "project": "repo",
                    "title": "Deferred read test",
                    "status": "idle",
                    "agent": "coder"
                }]
            }],
            "tasks": [],
            "decisions": []
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        &transcript_page,
        format!(
            "{}\n{}\n",
            serde_json::json!({
                "type": "session",
                "session_id": "sess-1",
                "harness": "claude",
                "cwd": "/tmp/proj",
                "title": "Deferred read test",
                "status": "idle"
            }),
            serde_json::json!({
                "type": "event",
                "op": "add",
                "id": "ev-1",
                "seq": 1,
                "at": 100,
                "line": 1,
                "ts": "2026-12-05T08:59:00Z",
                "turn": { "id": "t1", "index": 1 },
                "kind": "prompt",
                "prompt": { "origin": "human", "text": "hello from deferred read" }
            })
        ),
    )
    .unwrap();
    fs::write(&follow_extra, "").unwrap();
    fs::write(&events, "").unwrap();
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
               transcript)\n\
                 mode=\"window\"\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --follow) mode=\"follow\" ;; esac; shift; done\n\
                 if [ \"$mode\" = \"follow\" ]; then\n\
                   exec tail -n +1 -f '{follow}'\n\
                 else\n\
                   cat '{page}'\n\
                 fi ;;\n\
             esac\n",
            log = argv_log.display(),
            vf = view_json.display(),
            events = events.display(),
            follow = follow_extra.display(),
            page = transcript_page.display(),
        ),
    );

    let mut wall = Wall::in_memory(RulesOptions::default());
    wall.terminal_appeared(TerminalAppeared::new("gx-coder", 100, 30).with_title("claude"));
    let _ = wall.drain_effects();
    let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));

    // 1. Open and close once while visible so `AgentViews` has `feed_ready == true` and
    //    cached `sess-1` (matching a real running wall whose Agent View was opened earlier).
    assert!(!agents
        .run_verb(&mut wall, "wall.agent gx-coder open")
        .is_err());
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        agents
            .describe(&wall, "gx-coder")
            .is_some_and(|d| !d.loading && !d.rows.is_empty())
    }));
    assert!(!agents
        .run_verb(&mut wall, "wall.agent gx-coder close")
        .is_err());
    let _ = agents.pump(&mut wall, 0.0);

    // 2. Hide the wall and wait for zero processes.
    agents.set_visible(false);
    let _ = agents.pump(&mut wall, 0.0);
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        agents.is_idle()
    }));

    // 3. LOW 5: Even if a `FollowSession` was queued just as the hide happened, the worker
    //    must drop it while `!active_want_sessions` instead of spawning a follower.
    let log_before_hidden_open = fs::read_to_string(&argv_log).unwrap();
    let handled_before = agents.feed_state.lock().unwrap().handled_commands;
    {
        let (lock, cvar) = &*agents.control;
        let mut ctrl = lock.lock().unwrap();
        ctrl.commands.push_back(WorkerCmd::FollowSession {
            session_id: "sess-1".to_string(),
            from_byte: None,
        });
        cvar.notify_one();
    }
    assert!(wait_until(STUB_WAIT, || {
        agents.feed_state.lock().unwrap().handled_commands > handled_before
    }));
    assert!(
        agents.is_idle(),
        "queued FollowSession while hidden must not start a transcript follower"
    );
    assert_eq!(
        fs::read_to_string(&argv_log).unwrap(),
        log_before_hidden_open,
        "dropped FollowSession must not spawn `agent transcript --follow` while hidden"
    );

    // 4. HIGH 1: Open the Agent View while hidden (`ensure_stream` sets `loading = true` and
    //    emits `ReadSession`). Must stay idle with zero transcript calls while hidden, then
    //    flush the deferred read on restore so `loading` clears and live follow starts.
    assert!(!agents
        .run_verb(&mut wall, "wall.agent gx-coder open")
        .is_err());
    let _ = agents.pump(&mut wall, 0.0);
    assert!(agents.is_idle());
    assert_eq!(
        fs::read_to_string(&argv_log).unwrap(),
        log_before_hidden_open,
        "opening an Agent View while hidden must defer ReadSession, not spawn while hidden"
    );
    let hidden_desc = agents
        .describe(&wall, "gx-coder")
        .expect("open view descriptor while hidden");
    assert!(
        hidden_desc.loading,
        "stream should remain loading while hidden"
    );

    agents.set_visible(true);
    let _ = agents.pump(&mut wall, 0.0);
    assert!(
        wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            let ready = agents
                .describe(&wall, "gx-coder")
                .is_some_and(|d| !d.loading && !d.rows.is_empty());
            let following = agents.followers.lock().unwrap().contains_key("sess-1");
            ready && following
        }),
        "restoring visibility must flush the deferred ReadSession, clear loading, and start follow; desc={:?}",
        agents.describe(&wall, "gx-coder")
    );

    // 5. Closing a view that was opened while hidden must drop its deferred read so restore
    //    spawns zero transcript reads for the closed view.
    assert!(!agents
        .run_verb(&mut wall, "wall.agent gx-coder close")
        .is_err());
    agents.set_visible(false);
    let _ = agents.pump(&mut wall, 0.0);
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        agents.is_idle()
    }));
    assert!(!agents
        .run_verb(&mut wall, "wall.agent gx-coder open")
        .is_err());
    let _ = agents.pump(&mut wall, 0.0);
    assert!(!agents
        .run_verb(&mut wall, "wall.agent gx-coder close")
        .is_err());
    let _ = agents.pump(&mut wall, 0.0);
    let log_before_closed_restore = fs::read_to_string(&argv_log).unwrap();
    agents.set_visible(true);
    let next_gen = agents.visible_gen;
    let _ = agents.pump(&mut wall, 0.0);
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        agents.feed_state.lock().unwrap().observed_visible_gen == next_gen
            && agents.feed_state.lock().unwrap().in_flight_reads == 0
    }));
    let closed_delta = &fs::read_to_string(&argv_log).unwrap()[log_before_closed_restore.len()..];
    assert!(
        !closed_delta.contains("transcript"),
        "closing a view while hidden must drop its deferred ReadSession:\n{closed_delta}"
    );
    agents.shutdown();
}

/// t65 follow-ups:
/// 1. Closing one of two Agent Views opened while hidden prunes its deferred `ReadSession`
///    immediately (even while hidden and even when the other view stays open).
/// 2. Live transcript followers that stop while the window stays visible (`want_sessions`
///    dropping and returning without any `hidden -> visible` transition, both with and without
///    the Fleet Sessions tab holding `Slice::Sessions` loaded) must restart and deliver new
///    live events even though `AgentViews` still considered the stream `following`.
#[test]
fn visibility_followups_prune_deferred_reads_and_restart_live_follows_while_visible() {
    let scratch = Scratch::new("vis-t65-followups");
    let stub = scratch.0.join("agent");
    let view_json = scratch.0.join("view.json");
    let page_1 = scratch.0.join("page1.jsonl");
    let page_2 = scratch.0.join("page2.jsonl");
    let follow_2 = scratch.0.join("follow2.jsonl");
    let events = scratch.0.join("events.jsonl");

    let transcript_1 = scratch.0.join("sess-1.jsonl");
    let transcript_2 = scratch.0.join("sess-2.jsonl");
    fs::write(&transcript_1, "").unwrap();
    fs::write(&transcript_2, "").unwrap();
    let path_1 = transcript_1.to_string_lossy().into_owned();
    let path_2 = transcript_2.to_string_lossy().into_owned();

    fs::write(
        &view_json,
        serde_json::json!({
            "at": "2026-12-05T09:00:00Z",
            "host": "host-a",
            "tasks_host": "host-a",
            "hosts": [{
                "host": "host-a",
                "local": true,
                "reachable": true,
                "slices": ["agents", "sessions"],
                "agents": [
                    {
                        "name": "coder-a",
                        "backend": "claude",
                        "harness": "claude",
                        "session": "coder-a",
                        "namespace": "agents",
                        "created_at": "2026-12-05T08:00:00Z",
                        "live": true,
                        "attached": true,
                        "status": "idle",
                        "session_id": "sess-1",
                        "transcript": path_1,
                        "cwd": "/tmp/proj-a"
                    },
                    {
                        "name": "coder-b",
                        "backend": "claude",
                        "harness": "claude",
                        "session": "coder-b",
                        "namespace": "agents",
                        "created_at": "2026-12-05T08:00:00Z",
                        "live": true,
                        "attached": true,
                        "status": "idle",
                        "session_id": "sess-2",
                        "transcript": path_2,
                        "cwd": "/tmp/proj-b"
                    }
                ],
                "sessions": [
                    {
                        "session_id": "sess-1",
                        "harness": "claude",
                        "path": path_1,
                        "size": 128,
                        "mtime": "2026-12-05T08:59:00Z",
                        "cwd": "/tmp/proj-a",
                        "project": "repo-a",
                        "title": "Session A",
                        "status": "idle",
                        "agent": "coder-a"
                    },
                    {
                        "session_id": "sess-2",
                        "harness": "claude",
                        "path": path_2,
                        "size": 128,
                        "mtime": "2026-12-05T08:59:00Z",
                        "cwd": "/tmp/proj-b",
                        "project": "repo-b",
                        "title": "Session B",
                        "status": "idle",
                        "agent": "coder-b"
                    }
                ]
            }],
            "tasks": [],
            "decisions": []
        })
        .to_string(),
    )
    .unwrap();
    for (page, sid, text) in [
        (&page_1, "sess-1", "initial a"),
        (&page_2, "sess-2", "initial b"),
    ] {
        fs::write(
            page,
            format!(
                "{}\n{}\n",
                serde_json::json!({
                    "type": "session",
                    "session_id": sid,
                    "harness": "claude",
                    "cwd": "/tmp/proj",
                    "title": sid,
                    "status": "idle"
                }),
                serde_json::json!({
                    "type": "event",
                    "op": "add",
                    "id": format!("ev-{sid}-1"),
                    "seq": 1,
                    "at": 100,
                    "line": 1,
                    "ts": "2026-12-05T08:59:00Z",
                    "turn": { "id": "t1", "index": 1 },
                    "kind": "prompt",
                    "prompt": { "origin": "human", "text": text }
                })
            ),
        )
        .unwrap();
    }
    fs::write(&follow_2, "").unwrap();
    fs::write(&events, "").unwrap();

    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}}\" in\n\
               manage) cat '{vf}' ;;\n\
               events) exec tail -n +1 -f '{events}' ;;\n\
               transcript)\n\
                 target=\"${{2:-}}\"\n\
                 mode=\"window\"\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --follow) mode=\"follow\" ;; esac; shift; done\n\
                 if [ \"$mode\" = \"follow\" ]; then\n\
                   exec tail -n +1 -f '{follow2}'\n\
                 else\n\
                   case \"$target\" in\n\
                     *sess-1*) cat '{page1}' ;;\n\
                     *) cat '{page2}' ;;\n\
                   esac\n\
                 fi ;;\n\
             esac\n",
            vf = view_json.display(),
            events = events.display(),
            follow2 = follow_2.display(),
            page1 = page_1.display(),
            page2 = page_2.display(),
        ),
    );

    let mut wall = Wall::in_memory(RulesOptions::default());
    wall.terminal_appeared(TerminalAppeared::new("gx-coder-a", 100, 30).with_title("claude"));
    wall.terminal_appeared(TerminalAppeared::new("gx-coder-b", 100, 30).with_title("claude"));
    let _ = wall.drain_effects();
    let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));

    // Seed AgentViews' session cache while visible, then close both views and hide.
    assert!(!agents
        .run_verb(&mut wall, "wall.agent gx-coder-a open")
        .is_err());
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        agents
            .describe(&wall, "gx-coder-a")
            .is_some_and(|d| !d.loading && !d.rows.is_empty())
    }));
    assert!(!agents
        .run_verb(&mut wall, "wall.agent gx-coder-a close")
        .is_err());
    let _ = agents.pump(&mut wall, 0.0);
    agents.set_visible(false);
    let _ = agents.pump(&mut wall, 0.0);
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        agents.is_idle()
    }));

    // 1. Open both views while hidden -> both reads are deferred. Closing `gx-coder-a` while
    //    `gx-coder-b` stays open must prune `sess-1` immediately without waiting for restore.
    assert!(!agents
        .run_verb(&mut wall, "wall.agent gx-coder-a open")
        .is_err());
    assert!(!agents
        .run_verb(&mut wall, "wall.agent gx-coder-b open")
        .is_err());
    let _ = agents.pump(&mut wall, 0.0);
    assert_eq!(
        agents.deferred_session_reads.len(),
        2,
        "both hidden opens should defer a ReadSession: {:?}",
        agents.deferred_session_reads
    );
    assert!(!agents
        .run_verb(&mut wall, "wall.agent gx-coder-a close")
        .is_err());
    let _ = agents.pump(&mut wall, 0.0);
    assert_eq!(
        agents
            .deferred_session_reads
            .iter()
            .map(|(sid, _, _)| sid.as_str())
            .collect::<Vec<_>>(),
        vec!["sess-2"],
        "closing gx-coder-a while hidden must immediately prune sess-1's deferred read"
    );

    // 2. Restore visibility so `gx-coder-b` finishes loading and starts following `sess-2`.
    //    Keep the sidebar open so `want_fleet` stays true while `want_sessions` cycles.
    assert!(!wall.run("wall.sidebar open").is_err());
    agents.set_visible(true);
    let _ = agents.pump(&mut wall, 0.0);
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        agents
            .describe(&wall, "gx-coder-b")
            .is_some_and(|d| !d.loading && !d.rows.is_empty())
            && agents.followers.lock().unwrap().contains_key("sess-2")
    }));

    // 3. Drop `want_sessions` and bring it back while STILL VISIBLE (`visible_gen` unchanged)
    //    — first without the Fleet Sessions tab, then with the Fleet Sessions tab holding
    //    `Slice::Sessions` already loaded. Both paths must restart the live follower and
    //    deliver newly appended transcript lines.
    for (idx, open_sessions_tab) in [(2usize, false), (3usize, true)] {
        if open_sessions_tab {
            assert!(!wall.run("wall.fleet.open sessions").is_err());
            let _ = agents.pump(&mut wall, 0.0);
            assert!(wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                agents
                    .feed_state
                    .lock()
                    .unwrap()
                    .loaded_slices
                    .contains(&Slice::Sessions)
            }));
        }

        let vis_gen_before = agents.visible_gen;
        {
            let (lock, cvar) = &*agents.control;
            let mut ctrl = lock.lock().unwrap();
            ctrl.want_sessions = false;
            cvar.notify_one();
        }
        assert!(
            wait_until(STUB_WAIT, || agents.followers.lock().unwrap().is_empty()),
            "dropping want_sessions while visible must stop transcript followers"
        );

        // Next pump restores `want_sessions = true` while still visible (`visible_gen` unchanged).
        let _ = agents.pump(&mut wall, 0.0);
        assert_eq!(agents.visible_gen, vis_gen_before);
        assert!(
            wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                agents.followers.lock().unwrap().contains_key("sess-2")
            }),
            "live follower must restart when want_sessions returns while visible (tab={open_sessions_tab})"
        );

        let ev_id = format!("ev-sess-2-{idx}");
        let live_line = format!(
            "{}\n",
            serde_json::json!({
                "type": "event",
                "op": "add",
                "id": ev_id,
                "seq": idx,
                "at": 100 + (idx as u64) * 50,
                "line": idx,
                "ts": "2026-12-05T09:01:00Z",
                "turn": { "id": format!("t{idx}"), "index": idx },
                "kind": "prompt",
                "prompt": { "origin": "human", "text": format!("after restart {idx}") }
            })
        );
        fs::OpenOptions::new()
            .append(true)
            .open(&follow_2)
            .unwrap()
            .write_all(live_line.as_bytes())
            .unwrap();
        assert!(
            wait_until(STUB_WAIT, || {
                let _ = agents.pump(&mut wall, 0.0);
                agents
                    .describe(&wall, "gx-coder-b")
                    .is_some_and(|d| d.rows.len() >= idx)
            }),
            "restarted live follower must deliver new events (tab={open_sessions_tab})"
        );
    }

    agents.shutdown();
}
