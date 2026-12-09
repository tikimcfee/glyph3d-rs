//! The feed: following, staleness, outages, reads, hosts and idle contracts.

use super::*;
use crate::projection::local_clock_hhmm;
use agent_feed::AgentCli;

/// While the fleet feed is down the wall keeps the fleet it last read and says since
/// when (`agents: last seen HH:MM`), so a frozen list never passes as live; when a
/// child is up again the mark goes.
#[test]
fn a_fleet_feed_that_goes_down_marks_the_list_stale_until_it_is_back() {
    let scratch = Scratch::new("feed-down");
    let (stub, view, pid, down) = (
        scratch.0.join("agent"),
        scratch.0.join("view.json"),
        scratch.0.join("events.pid"),
        scratch.0.join("down"),
    );
    fs::write(&view, fleet_view_json("helper", "processing")).unwrap();
    write_fleet_stub(&stub, &view, &pid, &down);

    let mut wall = Wall::in_memory(RulesOptions::default());
    let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));
    assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        !bus_rows(&wall).is_empty()
    }));
    assert_eq!(
        bus_rows(&wall),
        vec![("helper@laptop-2".to_string(), "processing".to_string())]
    );
    assert_eq!(wall.bus_stale(), None, "a feed that is up marks nothing");
    assert_eq!(wall.sidebar_bus_snapshot().stale, None);

    // Wait until the events stream wrote its pid so we can kill it.
    assert!(wait_until(STUB_WAIT, || pid.exists()));

    // The CLI dies, and cannot come back while `down` exists.
    let before_ms = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    fs::write(&down, "").unwrap();
    let events_pid = fs::read_to_string(&pid).unwrap().trim().to_string();
    assert!(std::process::Command::new("kill")
        .arg(&events_pid)
        .status()
        .unwrap()
        .success());
    let mut redrawn = false;
    assert!(wait_until(STUB_WAIT, || {
        redrawn |= agents.pump(&mut wall, 0.0);
        wall.bus_stale().is_some()
    }));
    assert!(redrawn, "going stale asks for a frame");
    let stale = wall.bus_stale().cloned().unwrap();
    assert!(
        stale.since_ms >= before_ms.saturating_sub(1_000),
        "{stale:?} vs {before_ms}"
    );
    let clock: Vec<&str> = stale.clock.split(':').collect();
    assert!(
        clock.len() == 2
            && clock
                .iter()
                .all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_digit())),
        "a wall-clock HH:MM: {:?}",
        stale.clock
    );
    assert_eq!(stale.clock, local_clock_hhmm(stale.since_ms / 1000));
    // The fleet it last read is still listed, and everything that draws it is told.
    assert_eq!(
        bus_rows(&wall),
        vec![("helper@laptop-2".to_string(), "processing".to_string())]
    );
    assert_eq!(wall.sidebar_bus_snapshot().stale, Some(stale.clone()));
    let said = wall.run("wall.bus").text;
    assert!(
        said.starts_with(&format!(
            "agents: last seen {} (the agents feed is down: ",
            stale.clock
        )) && said.contains("helper@laptop-2 processing"),
        "{said}"
    );
    // Still down several failed restarts later, since the same moment, and saying
    // what the restarts now die of.
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        wall.bus_reason().contains("the bus is down")
    }));
    assert_eq!(
        wall.bus_stale(),
        Some(&stale),
        "down since the first failure"
    );

    // The bus is back, with the helper idle now: the mark goes, the fleet moves.
    fs::write(&view, fleet_view_json("helper", "idle")).unwrap();
    fs::remove_file(&down).unwrap();
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        wall.bus_stale().is_none()
    }));
    assert_eq!(
        bus_rows(&wall),
        vec![("helper@laptop-2".to_string(), "idle".to_string())]
    );
    assert!(!wall.run("wall.bus").text.contains("last seen"));
    agents.shutdown();
}

/// A follower started anew counts its snapshots from 1 again. The sidebar closed (the
/// follower stops), the fleet changes, the sidebar opens: the new follower's first
/// snapshot has the generation the old one ended on. It is another fleet, and the wall
/// must take it. Until 2026-11-27 it compared generations and kept the old list.
#[test]
fn a_follower_started_anew_replaces_the_fleet_though_its_generation_repeats() {
    let scratch = Scratch::new("regen");
    let (stub, view, pid, down) = (
        scratch.0.join("agent"),
        scratch.0.join("view.json"),
        scratch.0.join("events.pid"),
        scratch.0.join("down"),
    );
    fs::write(&view, fleet_view_json("helper", "processing")).unwrap();
    write_fleet_stub(&stub, &view, &pid, &down);

    let mut wall = Wall::in_memory(RulesOptions::default());
    let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));
    assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        !bus_rows(&wall).is_empty()
    }));
    assert_eq!(
        bus_rows(&wall),
        vec![("helper@laptop-2".to_string(), "processing".to_string())]
    );
    assert_eq!(agents.last_fleet.as_ref().map(|f| f.gen), Some(1));

    // Sidebar closed: nothing wants the fleet, and the follower is stopped.
    assert!(wall.run("wall.sidebar close").text.starts_with("OK"));
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        agents.is_idle()
    }));
    // With no feed running, the fleet the wall still holds is as of when the last
    // one was up, and says so.
    let _ = agents.pump(&mut wall, 0.0);
    let closed = wall.bus_stale().cloned();
    assert!(
        closed.is_some(),
        "a fleet no feed is reading is marked stale"
    );

    // Meanwhile the helper is cleaned up and another agent is at work.
    fs::write(&view, fleet_view_json("other", "waiting")).unwrap();
    assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
    let other = vec![("other@laptop-2".to_string(), "waiting".to_string())];
    let mut shown_unmarked = None;
    assert!(
        wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            // Until the new follower's first snapshot the old list shows, and
            // never as live: marked as of the moment the last feed was up.
            if bus_rows(&wall) != other && wall.bus_stale() != closed.as_ref() {
                shown_unmarked.get_or_insert_with(|| (bus_rows(&wall), wall.bus_stale().cloned()));
            }
            bus_rows(&wall) == other
        }),
        "the reopened sidebar still lists {:?}",
        bus_rows(&wall)
    );
    assert_eq!(
        shown_unmarked, None,
        "the old list, before the first snapshot, as (rows, stale)"
    );
    assert_eq!(wall.bus_stale(), None, "the first snapshot clears the mark");
    assert_eq!(
        agents.last_fleet.as_ref().map(|f| f.gen),
        Some(1),
        "the same generation, another fleet"
    );
    agents.shutdown();
}

#[test]
fn idle_wall_spawns_zero_agent_commands() {
    let scratch = Scratch::new("idle");
    let calls_file = scratch.0.join("calls.log");
    let stub = scratch.0.join("agent");

    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
            calls_file.display()
        ),
    );

    let mut wall = Wall::in_memory(RulesOptions::default());
    wall.terminal_appeared(TerminalAppeared::new("t1", 80, 24).with_title("zsh"));
    wall.terminal_appeared(TerminalAppeared::new("t2", 80, 24).with_title("vim"));
    let _ = wall.drain_effects();

    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = Arc::clone(&wakes);
    let mut agents = WallAgents::with_options(
        WallAgentsOptions {
            cli: AgentCli::shell_script(&stub),
            // Even with a tight 25ms backoff, an idle wall must never invoke `agent`.
            initial_backoff: Duration::from_millis(25),
            max_backoff: Duration::from_millis(50),
            ..WallAgentsOptions::default()
        },
        Arc::new(move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
        }),
    );

    for _ in 0..5 {
        assert!(
            !agents.pump(&mut wall, 0.0),
            "idle wall pump must report no changes"
        );
        thread::sleep(Duration::from_millis(25));
    }
    assert!(agents.is_idle(), "idle wall must report is_idle()");
    agents.shutdown();

    let invocations = fs::read_to_string(&calls_file).unwrap_or_default();
    assert!(
        invocations.is_empty(),
        "idle wall with plain terminals and closed views must invoke `agent` 0 times, got:\n{invocations}"
    );
    assert_eq!(wakes.load(Ordering::SeqCst), 0);
}

/// Read-only live smoke check against the host's real `~/.local/bin/agent` (`agent manage
/// view` and `agent events`), never spawning, sending to, attaching, or cleaning up any
/// real agent.
#[test]
#[ignore = "live read-only host check against ~/.local/bin/agent; run explicitly with --ignored"]
fn live_host_sessions_and_fleet_pump_readonly_smoke() {
    let cli = AgentCli::discover();
    let mut wall = Wall::in_memory(RulesOptions::default());
    wall.terminal_appeared(TerminalAppeared::new("t1", 100, 30).with_title("probe"));
    let _ = wall.drain_effects();

    let mut agents = WallAgents::with_options(
        WallAgentsOptions {
            cli,
            ..WallAgentsOptions::default()
        },
        Arc::new(|| {}),
    );

    // Open Agent View on `t1` (starts `agent events` + `manage view --only agents,sessions`).
    let cwd = std::env::current_dir()
        .ok()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    agents.set_live_terminal_meta(
        "t1",
        LiveTerminalMeta {
            pwd: cwd,
            ..LiveTerminalMeta::default()
        },
    );
    let _ = agents.run_verb(&mut wall, "wall.agent t1 open");

    let ready = wait_until(Duration::from_secs(8), || {
        let _ = agents.pump(&mut wall, 0.0);
        !agents.views().sessions().is_empty() && agents.last_fleet.is_some()
    });
    let _ = agents.pump(&mut wall, 0.0);

    let session_count = agents.views().sessions().len();
    let fleet_count = agents.last_fleet.as_ref().map_or(0, |f| f.agents.len());
    let paired = agents.views().resolved_session_of("t1").map(str::to_owned);
    println!(
        "live readonly pump smoke: ready={ready}, sessions={session_count}, fleet_agents={fleet_count}, t1_paired={paired:?}, unavailable={:?}",
        agents.views().unavailable_reason()
    );
    assert!(
        agents.views().unavailable_reason().is_none(),
        "real host agent CLI should be available: {:?}",
        agents.views().unavailable_reason()
    );
    assert!(
        session_count > 0,
        "expected real host to report >= 1 session"
    );

    agents.shutdown();
}

/// Zero-subprocess idle contract (hub-t7 / Phase 4a):
/// - An idle wall spawns zero child processes.
/// - Opening the sidebar starts `agent events` + `agent manage view`.
/// - Closing the sidebar while a slow `agent manage view` read is in flight kills and reaps
///   `agent events`, joins the in-flight `manage view` read without triggering follow-ups,
///   and leaves ZERO live child processes (`kill -0` fails for every spawned pid).
#[test]
fn zero_subprocess_idle_contract_leaves_no_child_processes_after_stop() {
    let scratch = Scratch::new("zero-idle");
    let stub = scratch.0.join("agent");
    let view = scratch.0.join("view.json");
    let events_stream = scratch.0.join("events.jsonl");
    let pids_log = scratch.0.join("pids.log");
    let slow_gate = scratch.0.join("slow-manage");
    let slow_started = scratch.0.join("slow-started");

    fs::write(&view, fleet_view_json("helper", "processing")).unwrap();
    fs::write(&events_stream, "{\"kind\":\"connected\"}\n").unwrap();
    fs::write(&pids_log, "").unwrap();

    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}}\" in\n\
               manage)\n\
                 printf 'manage:%s\\n' \"$$\" >> '{pids}'\n\
                 if [ -f '{slow_gate}' ]; then\n\
                   echo \"$$\" > '{slow_started}'\n\
                   sleep 0.25\n\
                 fi\n\
                 cat '{view}'\n\
                 ;;\n\
               events)\n\
                 printf 'events:%s\\n' \"$$\" >> '{pids}'\n\
                 exec tail -n +1 -f '{events}'\n\
                 ;;\n\
             esac\n",
            pids = pids_log.display(),
            slow_gate = slow_gate.display(),
            slow_started = slow_started.display(),
            view = view.display(),
            events = events_stream.display(),
        ),
    );

    let mut wall = Wall::in_memory(RulesOptions::default());
    wall.terminal_appeared(TerminalAppeared::new("t1", 80, 24).with_title("zsh"));
    let _ = wall.drain_effects();

    let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));
    assert!(!agents.pump(&mut wall, 0.0));
    thread::sleep(Duration::from_millis(50));
    assert!(agents.is_idle(), "wall must start idle");
    assert!(
        fs::read_to_string(&pids_log).unwrap().is_empty(),
        "idle wall must spawn zero child processes"
    );

    // Open sidebar -> `events` + `manage view` run, and `events` pid is live.
    assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        !bus_rows(&wall).is_empty()
    }));
    let live_events_pid = wait_until(STUB_WAIT, || {
        fs::read_to_string(&pids_log)
            .unwrap_or_default()
            .lines()
            .any(|l| l.starts_with("events:"))
    });
    assert!(live_events_pid, "events child must have recorded its pid");
    let events_pid = fs::read_to_string(&pids_log)
        .unwrap()
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix("events:"))
        .unwrap()
        .to_string();
    assert!(
        pid_is_alive(&events_pid),
        "events child {events_pid} must be alive while sidebar is open"
    );

    // Trigger a slow in-flight `manage view --host laptop-2 --only agents` read via a
    // waiting status event (redacted `tool_input` triggers an agents-slice refresh).
    fs::write(&slow_gate, "").unwrap();
    {
        use std::io::Write as _;
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(&events_stream)
            .unwrap();
        writeln!(
            f,
            "{}",
            serde_json::json!({
                "kind": "status",
                "host": "laptop-2",
                "agent": "helper",
                "status": "waiting",
                "event": "PermissionRequest",
                "tool": "Bash",
                "detail": "cargo test",
                "at": "2026-11-27T10:01:00Z"
            })
        )
        .unwrap();
    }
    assert!(
        wait_until(STUB_WAIT, || slow_started.exists()),
        "slow in-flight manage view must have started before stop_follow"
    );
    let slow_pid = fs::read_to_string(&slow_started)
        .unwrap()
        .trim()
        .to_string();

    // Close sidebar WHILE `slow_pid` is in flight: worker must stop `events`, join `slow_pid`,
    // spawn zero follow-up reads, and report `is_idle()`.
    assert!(wall.run("wall.sidebar close").text.starts_with("OK"));
    let _ = agents.pump(&mut wall, 0.0);
    assert!(
        wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            agents.is_idle()
        }),
        "worker must reach idle after joining in-flight reads"
    );

    let all_logged = fs::read_to_string(&pids_log).unwrap();
    let pids: Vec<(&str, &str)> = all_logged
        .lines()
        .filter_map(|l| l.split_once(':'))
        .collect();
    assert!(
        pids.iter().any(|(k, p)| *k == "manage" && *p == slow_pid),
        "expected slow manage pid {slow_pid} in {pids:?}"
    );
    for (kind, pid) in &pids {
        assert!(
            !pid_is_alive(pid),
            "child process {kind}:{pid} must NOT still be alive after returning to idle"
        );
    }

    // Wait briefly and verify zero follow-up child processes spawn while idle.
    thread::sleep(Duration::from_millis(100));
    let _ = agents.pump(&mut wall, 0.0);
    assert_eq!(
        fs::read_to_string(&pids_log).unwrap(),
        all_logged,
        "returning to idle must spawn zero follow-up child processes"
    );
    agents.shutdown();
}

/// Normal bus outage lifecycle on `agent events`: a `waiting` line marks the fleet stale
/// while keeping the same `events` child alive, and `connected` triggers a fresh read that
/// clears the stale mark and updates the fleet.
#[test]
fn bus_waiting_and_connected_events_mark_and_clear_stale_without_killing_child() {
    let scratch = Scratch::new("waiting-connected");
    let stub = scratch.0.join("agent");
    let view = scratch.0.join("view.json");
    let events = scratch.0.join("events.jsonl");
    let pid_file = scratch.0.join("events.pid");

    fs::write(&view, fleet_view_json("helper", "processing")).unwrap();
    fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}}\" in\n\
               manage) cat '{view}' ;;\n\
               events)\n\
                 echo $$ > '{pid}'\n\
                 exec tail -n +1 -f '{events}' ;;\n\
             esac\n",
            view = view.display(),
            pid = pid_file.display(),
            events = events.display(),
        ),
    );

    let mut wall = Wall::in_memory(RulesOptions::default());
    let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));
    assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        bus_rows(&wall) == vec![("helper@laptop-2".to_string(), "processing".to_string())]
    }));
    assert!(wait_until(STUB_WAIT, || pid_file.exists()));
    let first_pid = fs::read_to_string(&pid_file).unwrap().trim().to_string();
    assert_eq!(wall.bus_stale(), None);

    // Emit `waiting` on the live stream -> wall marks fleet stale while keeping the child.
    {
        use std::io::Write as _;
        let mut f = fs::OpenOptions::new().append(true).open(&events).unwrap();
        writeln!(f, "{{\"kind\":\"waiting\"}}").unwrap();
    }
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        wall.bus_stale().is_some()
    }));
    assert!(wall.bus_reason().contains("waiting for the agent bus"));
    assert!(
        pid_is_alive(&first_pid),
        "waiting event must keep the events child alive"
    );

    // Bus returns: update view to `idle` and emit `connected` -> stale mark clears and
    // fresh fleet loads on the same `events` child.
    fs::write(&view, fleet_view_json("helper", "idle")).unwrap();
    {
        use std::io::Write as _;
        let mut f = fs::OpenOptions::new().append(true).open(&events).unwrap();
        writeln!(f, "{{\"kind\":\"connected\"}}").unwrap();
    }
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        wall.bus_stale().is_none()
            && bus_rows(&wall) == vec![("helper@laptop-2".to_string(), "idle".to_string())]
    }));
    assert_eq!(
        fs::read_to_string(&pid_file).unwrap().trim(),
        first_pid,
        "recovery via connected must not have spawned a second events child"
    );
    agents.shutdown();
}

/// A failed full `manage view` read while `agent events` stays up recovers automatically via
/// bounded backoff — both on initial startup failure and on a later refresh failure — and
/// stops retrying once healthy.
#[test]
fn failed_full_read_recovers_via_bounded_backoff_while_bus_stays_up() {
    let scratch = Scratch::new("retry-read");
    let stub = scratch.0.join("agent");
    let view = scratch.0.join("view.json");
    let events = scratch.0.join("events.jsonl");
    let fail_flag = scratch.0.join("fail-view");
    let pid_file = scratch.0.join("events.pid");
    let calls_file = scratch.0.join("manage.calls");

    fs::write(&view, fleet_view_json("helper", "processing")).unwrap();
    fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
    fs::write(&fail_flag, "").unwrap();
    fs::write(&calls_file, "").unwrap();

    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}}\" in\n\
               manage)\n\
                 printf 'manage\\n' >> '{calls}'\n\
                 if [ -f '{fail}' ]; then echo 'temporary view failure' >&2; exit 1; fi\n\
                 cat '{view}'\n\
                 ;;\n\
               events)\n\
                 echo $$ > '{pid}'\n\
                 exec tail -n +1 -f '{events}' ;;\n\
             esac\n",
            calls = calls_file.display(),
            fail = fail_flag.display(),
            view = view.display(),
            pid = pid_file.display(),
            events = events.display(),
        ),
    );

    let mut wall = Wall::in_memory(RulesOptions::default());
    let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));
    assert!(wall.run("wall.sidebar open").text.starts_with("OK"));

    // Phase A: first full read fails while `events` stays up.
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        wall.bus_reason().contains("temporary view failure")
    }));
    assert!(wait_until(STUB_WAIT, || pid_file.exists()));
    let events_pid = fs::read_to_string(&pid_file).unwrap().trim().to_string();
    assert!(pid_is_alive(&events_pid));

    // Clear failure flag: bounded retry recovers automatically on the SAME `events` child.
    fs::remove_file(&fail_flag).unwrap();
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        bus_rows(&wall) == vec![("helper@laptop-2".to_string(), "processing".to_string())]
            && wall.bus_stale().is_none()
    }));
    assert_eq!(fs::read_to_string(&pid_file).unwrap().trim(), events_pid);

    // Once healthy, retry timer stops completely (no further `manage` calls while quiet).
    thread::sleep(Duration::from_millis(60));
    let calls_at_healthy = fs::read_to_string(&calls_file).unwrap().lines().count();
    thread::sleep(Duration::from_millis(160));
    let _ = agents.pump(&mut wall, 0.0);
    assert_eq!(
        fs::read_to_string(&calls_file).unwrap().lines().count(),
        calls_at_healthy,
        "healthy feed must not keep polling manage view after recovery"
    );

    // Phase B: later full read (triggered by Waiting -> Connected) fails, leaving stale
    // banner, then recovers automatically when `fail_flag` clears.
    fs::write(&fail_flag, "").unwrap();
    fs::write(&view, fleet_view_json("helper", "idle")).unwrap();
    {
        use std::io::Write as _;
        let mut f = fs::OpenOptions::new().append(true).open(&events).unwrap();
        writeln!(f, "{{\"kind\":\"waiting\"}}").unwrap();
        writeln!(f, "{{\"kind\":\"connected\"}}").unwrap();
    }
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        wall.bus_stale().is_some() && wall.bus_reason().contains("temporary view failure")
    }));
    fs::remove_file(&fail_flag).unwrap();
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        wall.bus_stale().is_none()
            && bus_rows(&wall) == vec![("helper@laptop-2".to_string(), "idle".to_string())]
    }));
    assert_eq!(fs::read_to_string(&pid_file).unwrap().trim(), events_pid);
    agents.shutdown();
}

/// Duplicate / no-op bus lines must not wake the window callback; only genuine fleet,
/// message, session, or health changes may wake it.
#[test]
fn wakes_only_on_change_not_noop_bus_lines() {
    let scratch = Scratch::new("wake-noop");
    let stub = scratch.0.join("agent");
    let view = scratch.0.join("view.json");
    let events = scratch.0.join("events.jsonl");

    fs::write(
        &view,
        serde_json::json!({
            "at": "2026-12-04T10:00:00Z",
            "host": "laptop-2",
            "hosts": [{
                "host": "laptop-2",
                "reachable": true,
                "slices": ["agents"],
                "agents": [{
                    "name": "helper",
                    "backend": "claude",
                    "session": "helper",
                    "namespace": "agents",
                    "created_at": "2026-12-04T09:00:00Z",
                    "live": true,
                    "attached": true,
                    "status": "processing",
                    "event": "PreToolUse",
                    "tool": "Read",
                    "detail": "a.rs",
                    "status_at": "2026-12-04T10:00:00Z",
                    "since": "2026-12-04T10:00:00Z",
                    "session_id": "sess-1",
                    "harness": "claude"
                }],
                "messages": [{
                    "id": 1,
                    "msg": "laptop-2:1",
                    "origin": "laptop-2",
                    "from": "lead@laptop-2",
                    "to": "helper@laptop-2",
                    "at": "2026-12-04T09:50:00Z",
                    "state": "delivered",
                    "via": "local",
                    "preview": "hi"
                }]
            }]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}}\" in\n\
               manage) cat '{view}' ;;\n\
               events) exec tail -n +1 -f '{events}' ;;\n\
             esac\n",
            view = view.display(),
            events = events.display(),
        ),
    );

    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = Arc::clone(&wakes);
    let mut wall = Wall::in_memory(RulesOptions::default());
    let mut agents = WallAgents::with_options(
        fast_fleet_options(&stub),
        Arc::new(move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
        }),
    );
    assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        bus_rows(&wall) == vec![("helper@laptop-2".to_string(), "processing".to_string())]
    }));
    // Let startup settle (initial read + `Connected`'s `full_again` follow-up).
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        agents.feed_state.lock().unwrap().in_flight_reads == 0
    }));
    thread::sleep(Duration::from_millis(80));
    let _ = agents.pump(&mut wall, 0.0);
    let wakes_before = wakes.load(Ordering::SeqCst);

    // Send 5 identical status lines and a duplicate delivered message: zero wakes!
    {
        use std::io::Write as _;
        let mut f = fs::OpenOptions::new().append(true).open(&events).unwrap();
        for _ in 0..5 {
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "kind": "status",
                    "host": "laptop-2",
                    "agent": "helper",
                    "status": "processing",
                    "event": "PreToolUse",
                    "tool": "Read",
                    "detail": "a.rs",
                    "at": "2026-12-04T10:00:00Z"
                })
            )
            .unwrap();
        }
        writeln!(
            f,
            "{}",
            serde_json::json!({
                "kind": "message",
                "id": 1,
                "msg": "laptop-2:1",
                "origin": "laptop-2",
                "from": "lead@laptop-2",
                "to": "helper@laptop-2",
                "at": "2026-12-04T09:50:00Z",
                "state": "delivered",
                "via": "local",
                "preview": "hi"
            })
        )
        .unwrap();
    }
    thread::sleep(Duration::from_millis(120));
    assert_eq!(
        wakes.load(Ordering::SeqCst),
        wakes_before,
        "identical status lines and duplicate messages must not wake the window"
    );

    // A real change (`tool: Read -> Edit`) wakes the window immediately.
    {
        use std::io::Write as _;
        let mut f = fs::OpenOptions::new().append(true).open(&events).unwrap();
        writeln!(
            f,
            "{}",
            serde_json::json!({
                "kind": "status",
                "host": "laptop-2",
                "agent": "helper",
                "status": "processing",
                "event": "PreToolUse",
                "tool": "Edit",
                "detail": "b.rs",
                "at": "2026-12-04T10:00:05Z"
            })
        )
        .unwrap();
    }
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        wakes.load(Ordering::SeqCst) > wakes_before
    }));
    agents.shutdown();
}

/// Model enriched from `Slice::Sessions` while an Agent View is open must not flip back to
/// `None` when the Agent View closes (unloading `Slice::Sessions`).
#[test]
fn model_does_not_flip_when_agent_view_opens_and_closes() {
    let scratch = Scratch::new("model-stable");
    let stub = scratch.0.join("agent");
    let events = scratch.0.join("events.jsonl");
    let transcript = scratch.0.join("coder.jsonl");
    let view_agents = scratch.0.join("view-agents.json");
    let view_all = scratch.0.join("view-all.json");

    fs::write(&transcript, "").unwrap();
    fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
    let agent_no_model = serde_json::json!({
        "name": "coder",
        "backend": "claude",
        "session": "coder",
        "namespace": "agents",
        "cwd": "/work",
        "created_at": "2026-12-04T09:00:00Z",
        "live": true,
        "attached": true,
        "status": "processing",
        "session_id": "sess-coder",
        "transcript": transcript,
        "harness": "claude"
    });
    fs::write(
        &view_agents,
        serde_json::json!({
            "at": "2026-12-04T10:00:00Z",
            "host": "laptop-2",
            "hosts": [{
                "host": "laptop-2",
                "reachable": true,
                "slices": ["agents"],
                "agents": [agent_no_model]
            }]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        &view_all,
        serde_json::json!({
            "at": "2026-12-04T10:00:00Z",
            "host": "laptop-2",
            "hosts": [{
                "host": "laptop-2",
                "reachable": true,
                "slices": ["agents", "sessions"],
                "agents": [agent_no_model],
                "sessions": [{
                    "session_id": "sess-coder",
                    "harness": "claude",
                    "path": transcript,
                    "model": "claude-opus-5-5",
                    "agent": "coder",
                    "status": "processing"
                }]
            }]
        })
        .to_string(),
    )
    .unwrap();
    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}}\" in\n\
               manage)\n\
                 case \" $* \" in\n\
                   *\"sessions\"*) cat '{view_all}' ;;\n\
                   *) cat '{view_agents}' ;;\n\
                 esac ;;\n\
               events) exec tail -n +1 -f '{events}' ;;\n\
               transcript) exit 0 ;;\n\
             esac\n",
            view_all = view_all.display(),
            view_agents = view_agents.display(),
            events = events.display(),
        ),
    );

    let mut wall = Wall::in_memory(RulesOptions::default());
    wall.terminal_appeared(TerminalAppeared::new("gx-coder", 80, 24).with_title("claude"));
    let _ = wall.drain_effects();
    let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));
    assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
    assert!(!agents
        .run_verb(&mut wall, "wall.agent gx-coder open")
        .is_err());

    // While Agent View is open, `coder` learns `claude-opus-5-5` from `Slice::Sessions`.
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        wall_core::bus::find_bus_agent(wall.bus_snapshot(), "coder@laptop-2")
            .is_some_and(|a| a.agent.model.as_deref() == Some("claude-opus-5-5"))
    }));

    // Close Agent View (unloads `Slice::Sessions`) and trigger an agents-only status change:
    // `coder`'s model must stay `Some("claude-opus-5-5")`!
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        agents.feed_state.lock().unwrap().in_flight_reads == 0
    }));
    assert!(!agents
        .run_verb(&mut wall, "wall.agent gx-coder close")
        .is_err());
    let _ = agents.pump(&mut wall, 0.0);
    let mut agent_after = agent_no_model;
    agent_after["status"] = serde_json::json!("processing");
    agent_after["event"] = serde_json::json!("PreToolUse");
    agent_after["tool"] = serde_json::json!("Edit");
    agent_after["detail"] = serde_json::json!("agents.rs");
    agent_after["status_at"] = serde_json::json!("2026-12-04T10:01:00Z");
    fs::write(
        &view_agents,
        serde_json::json!({
            "at": "2026-12-04T10:01:00Z",
            "host": "laptop-2",
            "hosts": [{
                "host": "laptop-2",
                "local": true,
                "reachable": true,
                "slices": ["agents"],
                "agents": [agent_after],
            }]
        })
        .to_string(),
    )
    .unwrap();
    {
        use std::io::Write as _;
        let mut f = fs::OpenOptions::new().append(true).open(&events).unwrap();
        writeln!(
            f,
            "{}",
            serde_json::json!({
                "kind": "status",
                "host": "laptop-2",
                "agent": "coder",
                "status": "processing",
                "event": "PreToolUse",
                "tool": "Edit",
                "detail": "agents.rs",
                "at": "2026-12-04T10:01:00Z"
            })
        )
        .unwrap();
    }
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        wall_core::bus::find_bus_agent(wall.bus_snapshot(), "coder@laptop-2")
            .is_some_and(|a| a.agent.tool.as_deref() == Some("Edit"))
    }));
    assert_eq!(
        wall_core::bus::find_bus_agent(wall.bus_snapshot(), "coder@laptop-2")
            .and_then(|a| a.agent.model),
        Some("claude-opus-5-5".to_string()),
        "closing Agent View must not flip cached agent model back to None"
    );
    agents.shutdown();
}

/// Transitioning directly from `waiting` (tool A) to `waiting` (tool B) must clear tool A's
/// stale `tool_input` immediately until the fresh `Slice::Agents` host read supplies tool B's.
#[test]
fn waiting_to_waiting_clears_stale_tool_input_until_refresh() {
    let scratch = Scratch::new("wait-wait");
    let stub = scratch.0.join("agent");
    let view = scratch.0.join("view.json");
    let events = scratch.0.join("events.jsonl");
    let gate = scratch.0.join("hold-refresh");
    let manage_log = scratch.0.join("manage.log");
    fs::write(&manage_log, "").unwrap();

    let make_view = |tool: &str, input: &str| {
        serde_json::json!({
            "at": "2026-12-04T10:00:00Z",
            "host": "laptop-2",
            "hosts": [{
                "host": "laptop-2",
                "reachable": true,
                "slices": ["agents"],
                "agents": [{
                    "name": "worker",
                    "backend": "claude",
                    "session": "worker",
                    "namespace": "agents",
                    "created_at": "2026-12-04T09:00:00Z",
                    "live": true,
                    "attached": true,
                    "status": "waiting",
                    "event": "PermissionRequest",
                    "tool": tool,
                    "tool_input": input,
                    "status_at": "2026-12-04T10:00:00Z",
                    "since": "2026-12-04T10:00:00Z",
                    "session_id": "sess-w"
                }]
            }]
        })
        .to_string()
    };
    fs::write(&view, make_view("Bash", "{\"cmd\":\"old\"}")).unwrap();
    fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}}\" in\n\
               manage)\n\
                 while [ -f '{gate}' ]; do sleep 0.02; done\n\
                 echo 1 >> '{mlog}'\n\
                 cat '{view}' ;;\n\
               events) exec tail -n +1 -f '{events}' ;;\n\
             esac\n",
            gate = gate.display(),
            mlog = manage_log.display(),
            view = view.display(),
            events = events.display(),
        ),
    );

    let mut wall = Wall::in_memory(RulesOptions::default());
    let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));
    assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
    // Wait for both startup full reads (initial + `Connected` `full_again`) to complete so
    // `gate` cleanly holds only the upcoming `waiting -> waiting` host read.
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        let reads_done = fs::read_to_string(&manage_log)
            .unwrap_or_default()
            .lines()
            .count()
            >= 2
            && agents.feed_state.lock().unwrap().in_flight_reads == 0;
        reads_done
            && wall_core::bus::find_bus_agent(wall.bus_snapshot(), "worker@laptop-2")
                .is_some_and(|a| a.agent.tool_input.as_deref() == Some("{\"cmd\":\"old\"}"))
    }));

    // Hold the next host read, then emit a second `waiting` status for `Write`:
    // `tool_input` must clear to `None` immediately (never displaying `"old"` for `Write`).
    fs::write(&gate, "").unwrap();
    fs::write(&view, make_view("Write", "{\"path\":\"new.rs\"}")).unwrap();
    {
        use std::io::Write as _;
        let mut f = fs::OpenOptions::new().append(true).open(&events).unwrap();
        writeln!(
            f,
            "{}",
            serde_json::json!({
                "kind": "status",
                "host": "laptop-2",
                "agent": "worker",
                "status": "waiting",
                "event": "PermissionRequest",
                "tool": "Write",
                "detail": "Write: new.rs",
                "at": "2026-12-04T10:01:00Z"
            })
        )
        .unwrap();
    }
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        wall_core::bus::find_bus_agent(wall.bus_snapshot(), "worker@laptop-2").is_some_and(|a| {
            a.agent.tool.as_deref() == Some("Write") && a.agent.tool_input.is_none()
        })
    }));

    // Release the host read -> fresh `tool_input` populates.
    fs::remove_file(&gate).unwrap();
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        wall_core::bus::find_bus_agent(wall.bus_snapshot(), "worker@laptop-2")
            .is_some_and(|a| a.agent.tool_input.as_deref() == Some("{\"path\":\"new.rs\"}"))
    }));
    agents.shutdown();
}

/// A hung `agent manage view` child is killed and reaped when `view_read_timeout` expires
/// (and immediately on `shutdown`), so neither idle transitions nor window `Drop` can hang.
#[test]
fn hung_manage_view_is_killed_on_timeout_and_stop() {
    let scratch = Scratch::new("hung-view");
    let stub = scratch.0.join("agent");
    let pids_log = scratch.0.join("pids.log");
    fs::write(&pids_log, "").unwrap();

    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}}\" in\n\
               manage)\n\
                 printf 'manage:%s\\n' \"$$\" >> '{pids}'\n\
                 exec sleep 600 ;;\n\
               events)\n\
                 printf 'events:%s\\n' \"$$\" >> '{pids}'\n\
                 printf '{{\"kind\":\"connected\"}}\\n'\n\
                 exec sleep 600 ;;\n\
             esac\n",
            pids = pids_log.display(),
        ),
    );

    let mut wall = Wall::in_memory(RulesOptions::default());
    let mut opts = fast_fleet_options(&stub);
    opts.view_read_timeout = Duration::from_millis(120);
    let mut agents = WallAgents::with_options(opts, Arc::new(|| {}));
    assert!(wall.run("wall.sidebar open").text.starts_with("OK"));

    // First hung `manage view` hits `view_read_timeout` -> killed, reaped, and reported.
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        wall.bus_reason().contains("timed out")
    }));
    let first_manage_pid = fs::read_to_string(&pids_log)
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix("manage:"))
        .unwrap()
        .to_string();
    assert!(
        !pid_is_alive(&first_manage_pid),
        "timed-out manage view pid {first_manage_pid} must be killed and reaped"
    );

    // Wait for a retry manage view to start, then call `shutdown()` immediately: it must
    // kill the hung child and return well under 1s.
    let _ = wait_until(Duration::from_secs(2), || {
        fs::read_to_string(&pids_log)
            .unwrap_or_default()
            .lines()
            .filter(|l| l.starts_with("manage:"))
            .count()
            >= 2
    });
    let t0 = Instant::now();
    agents.shutdown();
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "shutdown must not block on a hung manage view: {:?}",
        t0.elapsed()
    );
    for line in fs::read_to_string(&pids_log).unwrap().lines() {
        if let Some((kind, pid)) = line.split_once(':') {
            assert!(
                !pid_is_alive(pid),
                "child {kind}:{pid} must be dead after shutdown"
            );
        }
    }
}

/// Verify `--departed` and `--hosts` CLI flags passed to `agent manage view` and
/// `agent events` (rmuxai hub-t27):
/// - Full reads always pass `--departed`; routine `waiting` per-host reads omit `--departed`;
///   `agent removed` per-host reads pass `--departed`.
/// - `HostFilter::All` uses `--all-hosts` / no `--hosts`; `HostFilter::Only(["workstation"])`
///   probes `--local --departed` first and then passes `--hosts laptop-2,workstation` to both
///   `manage view` and `events`; `HostFilter::LocalOnly` uses `--local --departed` and
///   `events --hosts laptop-2` (never `--all-hosts`).
#[test]
fn departed_and_hosts_flags_passed_to_manage_view_and_events() {
    let multi_host_view = serde_json::json!({
        "at": "2026-12-04T10:00:00Z",
        "host": "laptop-2",
        "hosts": [
            {
                "host": "laptop-2",
                "local": true,
                "reachable": true,
                "slices": ["agents"],
                "agents": [
                    {
                        "name": "worker",
                        "backend": "claude",
                        "session": "agent-worker",
                        "namespace": "agents",
                        "created_at": "2026-12-04T09:00:00Z",
                        "live": true,
                        "attached": true,
                        "status": "idle"
                    },
                    {
                        "name": "old-gone",
                        "backend": "claude",
                        "session": "agent-old",
                        "namespace": "agents",
                        "created_at": "2026-12-04T08:00:00Z",
                        "live": false,
                        "attached": false,
                        "status": "ended",
                        "end_reason": "quit"
                    }
                ]
            },
            {
                "host": "workstation",
                "reachable": true,
                "slices": ["agents"],
                "agents": [
                    {
                        "name": "remote",
                        "backend": "claude",
                        "session": "agent-remote",
                        "created_at": "2026-12-04T09:05:00Z",
                        "live": true,
                        "status": "idle"
                    }
                ]
            }
        ]
    });

    // 1. `HostFilter::All`: verify `--departed` on full read & `removed` host read,
    //    omitted on routine `waiting` host read, and `--all-hosts` on `events`.
    {
        let scratch = Scratch::new("t27-flags-all");
        let stub = scratch.0.join("agent");
        let view = scratch.0.join("view.json");
        let events = scratch.0.join("events.jsonl");
        let argv_log = scratch.0.join("argv.log");

        fs::write(&view, multi_host_view.to_string()).unwrap();
        fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
        fs::write(&argv_log, "").unwrap();
        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" >> '{log}'\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                 case \"${{1:-}}\" in\n\
                   manage) cat '{view}' ;;\n\
                   events) exec tail -n +1 -f '{events}' ;;\n\
                 esac\n",
                log = argv_log.display(),
                view = view.display(),
                events = events.display(),
            ),
        );

        let mut wall = Wall::in_memory(RulesOptions::default());
        let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));
        assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall_core::bus::find_departed_bus_agent(wall.bus_snapshot(), "old-gone@laptop-2")
                .is_some()
        }));

        // Trigger a routine `waiting` host read (should NOT pass `--departed`), then an
        // `agent removed` host read (SHOULD pass `--departed`).
        {
            use std::io::Write as _;
            let mut f = fs::OpenOptions::new().append(true).open(&events).unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "kind": "status",
                    "host": "laptop-2",
                    "agent": "worker",
                    "status": "waiting",
                    "event": "PermissionRequest",
                    "tool": "Bash",
                    "detail": "Bash: ls",
                    "at": "2026-12-04T10:01:00Z"
                })
            )
            .unwrap();
        }
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            fs::read_to_string(&argv_log)
                .unwrap_or_default()
                .lines()
                .any(|l| l.contains("--host laptop-2") && !l.contains("--departed"))
        }));

        {
            use std::io::Write as _;
            let mut f = fs::OpenOptions::new().append(true).open(&events).unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "kind": "agent",
                    "host": "laptop-2",
                    "agent": "worker",
                    "change": "removed",
                    "reason": "cleanup",
                    "at": "2026-12-04T10:02:00Z"
                })
            )
            .unwrap();
        }
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            fs::read_to_string(&argv_log)
                .unwrap_or_default()
                .lines()
                .any(|l| l.contains("--host laptop-2") && l.contains("--departed"))
        }));
        agents.shutdown();

        let log = fs::read_to_string(&argv_log).unwrap();
        assert!(
            log.lines().any(|l| l.contains("manage view")
                && l.contains("--departed")
                && !l.contains("--hosts")),
            "expected full manage view with --departed and no --hosts, got:\n{log}"
        );
        assert!(
            log.lines()
                .any(|l| l.contains("events") && l.contains("--all-hosts")),
            "expected events --all-hosts, got:\n{log}"
        );
    }

    // 2. `HostFilter::Only(["workstation"])`: probes `--local --departed`, then passes
    //    `--hosts laptop-2,workstation` to both `manage view` and `events`, never `--all-hosts`.
    {
        let scratch = Scratch::new("t27-flags-only");
        let stub = scratch.0.join("agent");
        let view = scratch.0.join("view.json");
        let events = scratch.0.join("events.jsonl");
        let argv_log = scratch.0.join("argv.log");

        fs::write(&view, multi_host_view.to_string()).unwrap();
        fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
        fs::write(&argv_log, "").unwrap();
        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" >> '{log}'\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                 case \"${{1:-}}\" in\n\
                   manage) cat '{view}' ;;\n\
                   events) exec tail -n +1 -f '{events}' ;;\n\
                 esac\n",
                log = argv_log.display(),
                view = view.display(),
                events = events.display(),
            ),
        );

        let mut wall = Wall::in_memory(RulesOptions::default());
        let mut opts = fast_fleet_options(&stub);
        opts.host_filter = HostFilter::Only(vec!["workstation".to_string()]);
        let mut agents = WallAgents::with_options(opts, Arc::new(|| {}));
        assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall_core::bus::find_bus_agent(wall.bus_snapshot(), "remote@workstation").is_some()
                && wall_core::bus::find_bus_agent(wall.bus_snapshot(), "worker@laptop-2").is_some()
        }));
        agents.shutdown();

        let log = fs::read_to_string(&argv_log).unwrap();
        assert!(
            !log.contains("--all-hosts"),
            "HostFilter::Only must never run events --all-hosts, got:\n{log}"
        );
        assert!(
            log.lines().any(|l| l.contains("manage view")
                && l.contains("--local")
                && l.contains("--departed")),
            "expected local discovery probe with --local --departed, got:\n{log}"
        );
        assert!(
            log.lines().any(|l| l.contains("manage view")
                && l.contains("--departed")
                && l.contains("--hosts laptop-2,workstation")),
            "expected manage view --departed --hosts laptop-2,workstation, got:\n{log}"
        );
        assert!(
            log.lines()
                .any(|l| l.contains("events") && l.contains("--hosts laptop-2,workstation")),
            "expected events --hosts laptop-2,workstation, got:\n{log}"
        );
    }

    // 3. `HostFilter::LocalOnly`: uses `--local --departed` and `events --hosts laptop-2`,
    //    never `--all-hosts`.
    {
        let scratch = Scratch::new("t27-flags-local");
        let stub = scratch.0.join("agent");
        let view = scratch.0.join("view.json");
        let events = scratch.0.join("events.jsonl");
        let argv_log = scratch.0.join("argv.log");

        fs::write(&view, multi_host_view.to_string()).unwrap();
        fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
        fs::write(&argv_log, "").unwrap();
        write_stub(
            &stub,
            &format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" >> '{log}'\n\
                 while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
                 case \"${{1:-}}\" in\n\
                   manage) cat '{view}' ;;\n\
                   events) exec tail -n +1 -f '{events}' ;;\n\
                 esac\n",
                log = argv_log.display(),
                view = view.display(),
                events = events.display(),
            ),
        );

        let mut wall = Wall::in_memory(RulesOptions::default());
        let mut opts = fast_fleet_options(&stub);
        opts.host_filter = HostFilter::LocalOnly;
        let mut agents = WallAgents::with_options(opts, Arc::new(|| {}));
        assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
        assert!(wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall_core::bus::find_bus_agent(wall.bus_snapshot(), "worker@laptop-2").is_some()
                && fs::read_to_string(&argv_log)
                    .unwrap_or_default()
                    .lines()
                    .any(|l| l.contains("events") && l.contains("--hosts laptop-2"))
        }));
        assert!(
            wall_core::bus::find_bus_agent(wall.bus_snapshot(), "remote@workstation").is_none(),
            "HostFilter::LocalOnly must exclude remote hosts"
        );
        agents.shutdown();

        let log = fs::read_to_string(&argv_log).unwrap();
        assert!(
            !log.contains("--all-hosts"),
            "HostFilter::LocalOnly must never run events --all-hosts, got:\n{log}"
        );
        assert!(
            log.lines().any(|l| l.contains("manage view")
                && l.contains("--local")
                && l.contains("--departed")),
            "expected manage view --local --departed, got:\n{log}"
        );
    }
}

/// Runtime `WallAgents::set_host_filter` calls `Model::set_hosts`, pruning dropped hosts from
/// the wall's bus snapshot, restarting `agent events` with the new `--hosts`, and refreshing
/// `manage view` with the new `--hosts`.
#[test]
fn set_host_filter_prunes_hosts_and_restarts_follow() {
    let scratch = Scratch::new("set-host-filter");
    let stub = scratch.0.join("agent");
    let view = scratch.0.join("view.json");
    let events = scratch.0.join("events.jsonl");
    let argv_log = scratch.0.join("argv.log");

    let full_view = serde_json::json!({
        "at": "2026-12-04T10:00:00Z",
        "host": "laptop-2",
        "hosts": [
            {
                "host": "laptop-2",
                "local": true,
                "reachable": true,
                "slices": ["agents"],
                "agents": [{
                    "name": "local-a",
                    "backend": "claude",
                    "session": "agent-local-a",
                    "namespace": "agents",
                    "created_at": "2026-12-04T09:00:00Z",
                    "live": true,
                    "attached": true,
                    "status": "idle"
                }]
            },
            {
                "host": "workstation",
                "reachable": true,
                "slices": ["agents"],
                "agents": [{
                    "name": "ws-a",
                    "backend": "claude",
                    "session": "agent-ws-a",
                    "created_at": "2026-12-04T09:01:00Z",
                    "live": true,
                    "status": "idle"
                }]
            },
            {
                "host": "far-host",
                "reachable": true,
                "slices": ["agents"],
                "agents": [{
                    "name": "far-a",
                    "backend": "claude",
                    "session": "agent-far-a",
                    "created_at": "2026-12-04T09:02:00Z",
                    "live": true,
                    "status": "idle"
                }]
            }
        ]
    });

    fs::write(&view, full_view.to_string()).unwrap();
    fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
    fs::write(&argv_log, "").unwrap();
    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$*\" >> '{log}'\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}}\" in\n\
               manage) cat '{view}' ;;\n\
               events) exec tail -n +1 -f '{events}' ;;\n\
             esac\n",
            log = argv_log.display(),
            view = view.display(),
            events = events.display(),
        ),
    );

    let mut wall = Wall::in_memory(RulesOptions::default());
    let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));
    assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        wall_core::bus::find_bus_agent(wall.bus_snapshot(), "local-a@laptop-2").is_some()
            && wall_core::bus::find_bus_agent(wall.bus_snapshot(), "ws-a@workstation").is_some()
            && wall_core::bus::find_bus_agent(wall.bus_snapshot(), "far-a@far-host").is_some()
    }));

    // Restrict to workstation (+ local): `far-host` pruned, events & view switch to `--hosts laptop-2,workstation`.
    agents.set_host_filter(HostFilter::Only(vec!["workstation".to_string()]));
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        let snap_ok = wall_core::bus::find_bus_agent(wall.bus_snapshot(), "local-a@laptop-2")
            .is_some()
            && wall_core::bus::find_bus_agent(wall.bus_snapshot(), "ws-a@workstation").is_some()
            && wall_core::bus::find_bus_agent(wall.bus_snapshot(), "far-a@far-host").is_none();
        let log = fs::read_to_string(&argv_log).unwrap_or_default();
        snap_ok
            && log
                .lines()
                .any(|l| l.contains("events") && l.contains("--hosts laptop-2,workstation"))
            && log
                .lines()
                .any(|l| l.contains("manage view") && l.contains("--hosts laptop-2,workstation"))
    }));

    // Restrict to local only: `workstation` pruned, events switches to `--hosts laptop-2`.
    agents.set_host_filter(HostFilter::LocalOnly);
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        let snap_ok = wall_core::bus::find_bus_agent(wall.bus_snapshot(), "local-a@laptop-2")
            .is_some()
            && wall_core::bus::find_bus_agent(wall.bus_snapshot(), "ws-a@workstation").is_none();
        let log = fs::read_to_string(&argv_log).unwrap_or_default();
        snap_ok
            && log
                .lines()
                .any(|l| l.contains("events") && l.contains("--hosts laptop-2 "))
    }));

    // Widen back to all hosts: `far-host` and `workstation` return.
    agents.set_host_filter(HostFilter::All);
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        wall_core::bus::find_bus_agent(wall.bus_snapshot(), "far-a@far-host").is_some()
            && wall_core::bus::find_bus_agent(wall.bus_snapshot(), "ws-a@workstation").is_some()
    }));
    agents.shutdown();
}

/// A stub `agent manage view` that exits 0 while leaving a background child holding stdout
/// open must hit `view_read_timeout`, kill the child's process group (including the leaked
/// descendant), clear `model.reads.full`, and recover on the next healthy retry.
#[test]
fn stub_exiting_with_leaked_child_holding_stdout_does_not_hang_or_freeze_feed() {
    let scratch = Scratch::new("leaked-stdout-child");
    let stub = scratch.0.join("agent");
    let view = scratch.0.join("view.json");
    let events = scratch.0.join("events.jsonl");
    let leak_flag = scratch.0.join("leak-once");
    let leaked_pid_file = scratch.0.join("leaked.pid");

    fs::write(&view, fleet_view_json("recovered", "idle")).unwrap();
    fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
    fs::write(&leak_flag, "").unwrap();

    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}}\" in\n\
               manage)\n\
                 if [ -f '{leak}' ]; then\n\
                   rm -f '{leak}'\n\
                   sleep 600 &\n\
                   echo $! > '{lpid}'\n\
                   printf '{{\"partial\":true}}'\n\
                   exit 0\n\
                 fi\n\
                 cat '{view}' ;;\n\
               events) exec tail -n +1 -f '{events}' ;;\n\
             esac\n",
            leak = leak_flag.display(),
            lpid = leaked_pid_file.display(),
            view = view.display(),
            events = events.display(),
        ),
    );

    let mut wall = Wall::in_memory(RulesOptions::default());
    let mut opts = fast_fleet_options(&stub);
    opts.view_read_timeout = Duration::from_millis(150);
    opts.initial_backoff = Duration::from_millis(40);
    opts.max_backoff = Duration::from_millis(100);
    let mut agents = WallAgents::with_options(opts, Arc::new(|| {}));
    assert!(wall.run("wall.sidebar open").text.starts_with("OK"));

    // After the leaked-stdout read times out, the retry must succeed and populate `recovered`.
    assert!(
        wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall_core::bus::find_bus_agent(wall.bus_snapshot(), "recovered@laptop-2").is_some()
                && wall.bus_stale().is_none()
        }),
        "feed must time out the leaked-stdout read, clear its marker, and recover"
    );
    let leaked_pid = fs::read_to_string(&leaked_pid_file)
        .expect("leaked child pid recorded")
        .trim()
        .to_string();
    assert!(
        !leaked_pid.is_empty() && !pid_is_alive(&leaked_pid),
        "leaked descendant pid {leaked_pid} holding stdout must be killed with process group"
    );
    agents.shutdown();
}

/// When `BusLine::Agent { change: "removed", reason }` arrives while the follow-up
/// `HostRead { departed: true }` is still in flight, the wall immediately backfills
/// `status = "ended"` and `end_reason = reason` on the in-place flipped row before the
/// departed host read returns.
#[test]
fn removed_event_backfills_status_and_reason_before_departed_host_read_returns() {
    let scratch = Scratch::new("removed-backfill");
    let stub = scratch.0.join("agent");
    let view = scratch.0.join("view.json");
    let events = scratch.0.join("events.jsonl");
    let gate = scratch.0.join("hold-manage");
    let manage_log = scratch.0.join("manage.log");
    fs::write(&manage_log, "").unwrap();

    fs::write(&view, fleet_view_json("ephemeral", "processing")).unwrap();
    fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}}\" in\n\
               manage)\n\
                 while [ -f '{gate}' ]; do sleep 0.02; done\n\
                 echo 1 >> '{mlog}'\n\
                 cat '{view}' ;;\n\
               events) exec tail -n +1 -f '{events}' ;;\n\
             esac\n",
            gate = gate.display(),
            mlog = manage_log.display(),
            view = view.display(),
            events = events.display(),
        ),
    );

    let mut wall = Wall::in_memory(RulesOptions::default());
    let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));
    assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        let reads_done = fs::read_to_string(&manage_log)
            .unwrap_or_default()
            .lines()
            .count()
            >= 2
            && agents.feed_state.lock().unwrap().in_flight_reads == 0;
        reads_done
            && wall_core::bus::find_bus_agent(wall.bus_snapshot(), "ephemeral@laptop-2").is_some()
    }));

    // Hold `manage view` so `HostRead { departed: true }` cannot return yet, then send
    // `agent removed` with `reason: "cleanup"`.
    fs::write(&gate, "").unwrap();
    {
        use std::io::Write as _;
        let mut f = fs::OpenOptions::new().append(true).open(&events).unwrap();
        writeln!(
            f,
            "{}",
            serde_json::json!({
                "kind": "agent",
                "host": "laptop-2",
                "agent": "ephemeral",
                "change": "removed",
                "reason": "cleanup",
                "at": "2026-12-04T10:01:10Z"
            })
        )
        .unwrap();
    }
    assert!(
        wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall_core::bus::find_bus_agent(wall.bus_snapshot(), "ephemeral@laptop-2").is_none()
                && wall_core::bus::find_departed_bus_agent(
                    wall.bus_snapshot(),
                    "ephemeral@laptop-2",
                )
                .is_some_and(|e| {
                    e.status.as_deref() == Some("ended")
                        && e.end_reason.as_deref() == Some("cleanup")
                })
        }),
        "in-place removed backfill must populate ended/cleanup before HostRead returns"
    );
    let _ = fs::remove_file(&gate);
    agents.shutdown();
}

/// A new live agent reusing the name of a departed agent must NOT inherit the departed
/// agent's cached model from `last_known_model`.
#[test]
fn reused_departed_agent_name_does_not_inherit_old_model() {
    let scratch = Scratch::new("reused-name-model");
    let stub = scratch.0.join("agent");
    let view = scratch.0.join("view.json");
    let events = scratch.0.join("events.jsonl");

    let v1 = serde_json::json!({
        "at": "2026-12-04T10:00:00Z",
        "host": "laptop-2",
        "hosts": [{
            "host": "laptop-2",
            "local": true,
            "reachable": true,
            "slices": ["agents"],
            "agents": [{
                "name": "worker",
                "backend": "claude",
                "model": "claude-opus-5-5",
                "session": "agent-worker-1",
                "namespace": "agents",
                "created_at": "2026-12-04T09:00:00Z",
                "live": true,
                "attached": true,
                "status": "idle"
            }]
        }]
    });
    let v2 = serde_json::json!({
        "at": "2026-12-04T10:05:00Z",
        "host": "laptop-2",
        "hosts": [{
            "host": "laptop-2",
            "local": true,
            "reachable": true,
            "slices": ["agents"],
            "agents": [{
                "name": "worker",
                "backend": "claude",
                "session": "agent-worker-2",
                "namespace": "agents",
                "created_at": "2026-12-04T10:04:00Z",
                "live": true,
                "attached": true,
                "status": "processing"
            }]
        }]
    });

    fs::write(&view, v1.to_string()).unwrap();
    fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}}\" in\n\
               manage) cat '{view}' ;;\n\
               events) exec tail -n +1 -f '{events}' ;;\n\
             esac\n",
            view = view.display(),
            events = events.display(),
        ),
    );

    let mut wall = Wall::in_memory(RulesOptions::default());
    let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));
    assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        wall_core::bus::find_bus_agent(wall.bus_snapshot(), "worker@laptop-2")
            .is_some_and(|a| a.agent.model.as_deref() == Some("claude-opus-5-5"))
    }));

    // Depart the first `worker`, then spawn a new `worker` with a newer `created_at` and no model.
    fs::write(&view, v2.to_string()).unwrap();
    {
        use std::io::Write as _;
        let mut f = fs::OpenOptions::new().append(true).open(&events).unwrap();
        writeln!(
            f,
            "{}",
            serde_json::json!({
                "kind": "agent",
                "host": "laptop-2",
                "agent": "worker",
                "change": "removed",
                "reason": "cleanup",
                "at": "2026-12-04T10:03:00Z"
            })
        )
        .unwrap();
    }
    assert!(
        wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall_core::bus::find_bus_agent(wall.bus_snapshot(), "worker@laptop-2")
                .is_some_and(|a| a.agent.session == "agent-worker-2" && a.agent.model.is_none())
        }),
        "new worker reusing a departed name must not inherit the old model"
    );
    agents.shutdown();
}

/// Switching `set_host_filter(HostFilter::All)` while a non-`All` local-host probe is failing
/// or in flight must cleanly restart following (`events --all-hosts` + full read) instead of
/// stalling with `model.follow == false`.
#[test]
fn switching_to_all_mid_local_probe_restarts_feed_without_stalling() {
    let scratch = Scratch::new("switch-all-mid-probe");
    let stub = scratch.0.join("agent");
    let view = scratch.0.join("view.json");
    let events = scratch.0.join("events.jsonl");
    let fail_local = scratch.0.join("fail-local");

    fs::write(&view, fleet_view_json("alive", "idle")).unwrap();
    fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
    fs::write(&fail_local, "").unwrap();

    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             raw=\"$*\"\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}}\" in\n\
               manage)\n\
                 case \"$raw\" in\n\
                   *--local*) if [ -f '{fail}' ]; then echo 'local probe failed' >&2; exit 1; fi ;;\n\
                 esac\n\
                 cat '{view}' ;;\n\
               events) exec tail -n +1 -f '{events}' ;;\n\
             esac\n",
            fail = fail_local.display(),
            view = view.display(),
            events = events.display(),
        ),
    );

    let mut wall = Wall::in_memory(RulesOptions::default());
    let mut opts = fast_fleet_options(&stub);
    opts.host_filter = HostFilter::Only(vec!["workstation".to_string()]);
    opts.initial_backoff = Duration::from_millis(50);
    let mut agents = WallAgents::with_options(opts, Arc::new(|| {}));
    assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        wall.bus_reason().contains("local probe failed")
    }));

    // Switch to `HostFilter::All` while the local probe is failing: feed must start following
    // and load `alive@laptop-2` without stalling.
    agents.set_host_filter(HostFilter::All);
    assert!(
        wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall_core::bus::find_bus_agent(wall.bus_snapshot(), "alive@laptop-2").is_some()
                && wall.bus_stale().is_none()
        }),
        "switching to HostFilter::All after/during a failed probe must start following"
    );
    agents.shutdown();
}

/// `changed { what: "tasks" | "decisions", id }` triggers `ModelEffect::ReadItems`: each
/// item read must complete via `Model::item_read_done` so updates land on repeated events
/// for the SAME id and `model.reads.busy()` returns to `false` (regression for t31 HIGH #1).
#[test]
fn changed_task_and_decision_events_update_twice_and_clear_item_reads() {
    let scratch = Scratch::new("changed-item-reads");
    let stub = scratch.0.join("agent");
    let view_work = scratch.0.join("view-work.json");
    let task_file = scratch.0.join("task.json");
    let dec_file = scratch.0.join("decision.json");
    let events = scratch.0.join("events.jsonl");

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
                "title": "Shared base",
                "state": "in_progress",
                "priority": 2,
                "owner": "coder@laptop-2",
                "source": "glyph3d-rs"
            }],
            "decisions": [{
                "id": "hub-d17",
                "item_id": "hub-t8",
                "kind": "design",
                "blocking": true,
                "question": "Initial question?",
                "status": "open"
            }]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();

    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}}\" in\n\
               manage) cat '{vw}' ;;\n\
               task) cat '{tf}' ;;\n\
               decide) cat '{df}' ;;\n\
               events) exec tail -n +1 -f '{events}' ;;\n\
             esac\n",
            vw = view_work.display(),
            tf = task_file.display(),
            df = dec_file.display(),
            events = events.display(),
        ),
    );

    let mut wall = Wall::in_memory(RulesOptions::default());
    let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));
    assert!(!wall.run("wall.fleet.open tasks").is_err());
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        wall.fleet_work().is_some_and(|w| {
            w.known
                && !w.stale
                && w.tasks
                    .iter()
                    .any(|t| t.id == "hub-t31" && t.state == "in_progress")
        }) && !agents.feed_state.lock().unwrap().model_reads_busy
    }));

    // First changed event for both task and decision.
    fs::write(
        &task_file,
        serde_json::json!({
            "id": "hub-t31",
            "title": "Shared base",
            "state": "review",
            "priority": 2,
            "owner": "coder@laptop-2",
            "source": "glyph3d-rs"
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        &dec_file,
        serde_json::json!({
            "id": "hub-d17",
            "item_id": "hub-t8",
            "kind": "design",
            "blocking": true,
            "question": "Answered once?",
            "status": "answered"
        })
        .to_string(),
    )
    .unwrap();
    {
        use std::io::Write as _;
        let mut f = fs::OpenOptions::new().append(true).open(&events).unwrap();
        writeln!(
            f,
            "{{\"kind\":\"changed\",\"host\":\"hub\",\"what\":\"tasks\",\"id\":\"hub-t31\"}}"
        )
        .unwrap();
        writeln!(
            f,
            "{{\"kind\":\"changed\",\"host\":\"hub\",\"what\":\"decisions\",\"id\":\"hub-d17\"}}"
        )
        .unwrap();
    }
    assert!(
        wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall.fleet_work().is_some_and(|w| {
                w.tasks
                    .iter()
                    .any(|t| t.id == "hub-t31" && t.state == "review")
                    && w.decisions
                        .iter()
                        .any(|d| d.id == "hub-d17" && d.status == "answered")
            }) && !agents.feed_state.lock().unwrap().model_reads_busy
        }),
        "first changed events must update task/decision and clear model.reads.busy()"
    );

    // Second changed event for the SAME task and decision ids!
    fs::write(
        &task_file,
        serde_json::json!({
            "id": "hub-t31",
            "title": "Shared base",
            "state": "green",
            "priority": 2,
            "owner": "coder@laptop-2",
            "source": "glyph3d-rs"
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        &dec_file,
        serde_json::json!({
            "id": "hub-d17",
            "item_id": "hub-t8",
            "kind": "design",
            "blocking": true,
            "question": "Updated second time?",
            "status": "open"
        })
        .to_string(),
    )
    .unwrap();
    {
        use std::io::Write as _;
        let mut f = fs::OpenOptions::new().append(true).open(&events).unwrap();
        writeln!(
            f,
            "{{\"kind\":\"changed\",\"host\":\"hub\",\"what\":\"tasks\",\"id\":\"hub-t31\"}}"
        )
        .unwrap();
        writeln!(
            f,
            "{{\"kind\":\"changed\",\"host\":\"hub\",\"what\":\"decisions\",\"id\":\"hub-d17\"}}"
        )
        .unwrap();
    }
    assert!(
        wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall.fleet_work().is_some_and(|w| {
                w.tasks
                    .iter()
                    .any(|t| t.id == "hub-t31" && t.state == "green")
                    && w.decisions.iter().any(|d| {
                        d.id == "hub-d17"
                            && d.question == "Updated second time?"
                            && d.status == "open"
                    })
            }) && !agents.feed_state.lock().unwrap().model_reads_busy
        }),
        "second changed events for the same ids must also land and clear model.reads.busy()"
    );
    agents.shutdown();
}

/// Deterministic regression test for the `in_flight_reads` thread-teardown race: holding the
/// read thread alive for 80ms AFTER it calls `cvar.notify_one()` forces `handle.is_finished()`
/// to be `false` when the worker wakes. `finish_in_flight_read(read_id)` must still join that
/// thread and clear `in_flight_reads` to 0 before the worker sleeps on `cvar.wait()`.
#[test]
fn completing_read_joins_thread_deterministically_even_when_teardown_lags_notify() {
    let scratch = Scratch::new("read-join-race");
    let stub = scratch.0.join("agent");
    let view_agents = scratch.0.join("view-agents.json");
    let events = scratch.0.join("events.jsonl");

    fs::write(&view_agents, fleet_view_json("coder", "idle")).unwrap();
    fs::write(&events, "{\"kind\":\"connected\"}\n").unwrap();
    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}}\" in\n\
               manage) cat '{}' ;;\n\
               events) exec tail -n +1 -f '{}' ;;\n\
             esac\n",
            view_agents.display(),
            events.display(),
        ),
    );

    let mut opts = fast_fleet_options(&stub);
    opts.post_read_notify_delay = Duration::from_millis(80);
    let mut wall = Wall::in_memory(RulesOptions::default());
    let mut agents = WallAgents::with_options(opts, Arc::new(|| {}));

    assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
    assert!(
        wait_until(Duration::from_secs(5), || {
            let _ = agents.pump(&mut wall, 0.0);
            wall_core::bus::find_bus_agent(wall.bus_snapshot(), "coder@laptop-2").is_some()
                && agents.feed_state.lock().unwrap().in_flight_reads == 0
        }),
        "in_flight_reads must deterministically return to 0 even when thread exit lags notify_one"
    );
    agents.shutdown();
}

/// Explicit `BusEvent::Agent` (`spawned`, `removed` with `cleanup`/`failed_spawn`/`replaced`) and
/// `BusEvent::Alive` (`up: false`/`up: true`) lines from `agent events` are plumbed verbatim out
/// of `WallAgents::drain_agent_changes` / `drain_host_alive` (and respect `host_filter`).
#[test]
fn explicit_agent_change_and_alive_events_are_plumbed_through_wall_agents() {
    let scratch = Scratch::new("explicit-bus-events");
    let stub = scratch.0.join("agent");
    let view_agents = scratch.0.join("view-agents.json");
    let events = scratch.0.join("events.jsonl");

    fs::write(&view_agents, fleet_view_json("coder", "idle")).unwrap();
    fs::write(
        &events,
        concat!(
            "{\"kind\":\"connected\"}\n",
            "{\"kind\":\"agent\",\"host\":\"peer-b\",\"agent\":\"worker\",\"change\":\"spawned\"}\n",
            "{\"kind\":\"agent\",\"host\":\"peer-b\",\"agent\":\"worker\",\"change\":\"removed\",\"reason\":\"replaced\"}\n",
            "{\"kind\":\"agent\",\"host\":\"peer-b\",\"agent\":\"worker\",\"change\":\"spawned\"}\n",
            "{\"kind\":\"agent\",\"host\":\"peer-b\",\"agent\":\"boom\",\"change\":\"removed\",\"reason\":\"failed_spawn\"}\n",
            "{\"kind\":\"agent\",\"host\":\"laptop-2\",\"agent\":\"coder\",\"change\":\"removed\",\"reason\":\"cleanup\"}\n",
            "{\"kind\":\"alive\",\"host\":\"peer-b\",\"up\":false}\n",
            "{\"kind\":\"alive\",\"host\":\"peer-b\",\"up\":true}\n",
        ),
    )
    .unwrap();
    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}}\" in\n\
               manage) cat '{}' ;;\n\
               events) exec tail -n +1 -f '{}' ;;\n\
             esac\n",
            view_agents.display(),
            events.display(),
        ),
    );

    let mut wall = Wall::in_memory(RulesOptions::default());
    let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));
    assert!(wall.run("wall.sidebar open").text.starts_with("OK"));

    let mut seen_changes = Vec::new();
    let mut seen_alive = Vec::new();
    let mut saw_connected = false;
    let mut saw_departed = crate::DepartedReads::default();
    assert!(
        wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            seen_changes.extend(agents.drain_agent_changes());
            seen_alive.extend(agents.drain_host_alive());
            saw_connected |= agents.take_bus_connected();
            saw_departed.merge(agents.take_departed_reads());
            seen_changes.len() >= 5
                && seen_alive.len() >= 2
                && saw_connected
                && saw_departed.full
                && {
                    let st = agents.feed_state.lock().unwrap();
                    st.in_flight_reads == 0 && !st.model_reads_busy
                }
        }),
        "expected 5 agent change events, 2 alive events, connected & full departed read; got changes={seen_changes:?} alive={seen_alive:?} connected={saw_connected} dep={saw_departed:?}"
    );
    let _ = agents.take_departed_reads();

    // After the initial full read has landed, a live `removed` event on `laptop-2` triggers a
    // host-scoped `--departed` read that sets `hosts = {"laptop-2"}` and leaves `full == false`.
    {
        use std::io::Write as _;
        let mut f = fs::OpenOptions::new().append(true).open(&events).unwrap();
        writeln!(
            f,
            "{{\"kind\":\"agent\",\"host\":\"laptop-2\",\"agent\":\"coder\",\"change\":\"removed\",\"reason\":\"cleanup\"}}"
        )
        .unwrap();
    }
    let mut host_only_dep = crate::DepartedReads::default();
    assert!(
        wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            host_only_dep.merge(agents.take_departed_reads());
            host_only_dep.hosts.contains("laptop-2")
        }),
        "live removed event after initial view must emit host-scoped departed read for laptop-2; got {host_only_dep:?}"
    );
    assert!(
        !host_only_dep.full,
        "per-host departed read must NOT set full=true: {host_only_dep:?}"
    );
    assert_eq!(
        seen_changes,
        vec![
            crate::BusAgentChange {
                host: "peer-b".into(),
                agent: "worker".into(),
                change: "spawned".into(),
                reason: String::new(),
            },
            crate::BusAgentChange {
                host: "peer-b".into(),
                agent: "worker".into(),
                change: "removed".into(),
                reason: "replaced".into(),
            },
            crate::BusAgentChange {
                host: "peer-b".into(),
                agent: "worker".into(),
                change: "spawned".into(),
                reason: String::new(),
            },
            crate::BusAgentChange {
                host: "peer-b".into(),
                agent: "boom".into(),
                change: "removed".into(),
                reason: "failed_spawn".into(),
            },
            crate::BusAgentChange {
                host: "laptop-2".into(),
                agent: "coder".into(),
                change: "removed".into(),
                reason: "cleanup".into(),
            },
        ]
    );
    assert_eq!(
        seen_alive,
        vec![
            crate::BusHostAlive {
                host: "peer-b".into(),
                up: false,
            },
            crate::BusHostAlive {
                host: "peer-b".into(),
                up: true,
            },
        ]
    );
    agents.shutdown();
}

/// Deterministic regression test for friction #129: `feed_state.in_flight_reads` must never drop
/// to 0 while (1) a finished read's `FullReadDone` is still queued behind an earlier `BusLine` in
/// `ctrl.internal`, (2) `FullReadDone` triggers a queued `full_again` refresh, or (3)
/// `BusLine::Connected` spawns a follow-up refresh before waking waiters.
#[test]
fn in_flight_reads_stays_nonzero_across_queued_read_done_and_follow_up_effect_dispatch() {
    use crate::worker::{FeedState, WorkerControl, WorkerInbox, WorkerMsg, WorkerState};
    use agent_feed::BusLine;
    use std::collections::HashMap;
    use std::sync::{Condvar, Mutex};

    let scratch = Scratch::new("in-flight-ordering");
    let stub = scratch.0.join("agent");
    let view_agents = scratch.0.join("view-agents.json");
    let events = scratch.0.join("events.jsonl");
    fs::write(&view_agents, fleet_view_json("coder", "idle")).unwrap();
    fs::write(&events, "").unwrap();
    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}}\" in\n\
               manage) cat '{}' ;;\n\
               events) exec tail -n +1 -f '{}' ;;\n\
             esac\n",
            view_agents.display(),
            events.display(),
        ),
    );

    let control = Arc::new((Mutex::new(WorkerControl::default()), Condvar::new()));
    let inbox = Arc::new(Mutex::new(WorkerInbox::default()));
    let feed_state = Arc::new(Mutex::new(FeedState::default()));
    let followers = Arc::new(Mutex::new(HashMap::new()));
    let shutdown_cancel = Arc::new(AtomicBool::new(false));
    let wake_observations = Arc::new(Mutex::new(Vec::<(usize, bool, bool)>::new()));
    let wake_obs_cb = Arc::clone(&wake_observations);
    let wake_state_cb = Arc::clone(&feed_state);
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let st = wake_state_cb.lock().unwrap();
        wake_obs_cb.lock().unwrap().push((
            st.in_flight_reads,
            st.pending_bus_connected,
            st.pending_departed_reads.full,
        ));
    });

    let mut worker = WorkerState::new(
        fast_fleet_options(&stub),
        Arc::clone(&control),
        inbox,
        Arc::clone(&feed_state),
        followers,
        shutdown_cancel,
        wake,
    );

    // Helper: wait on `control`'s condvar (zero sleeps) until a `FullReadDone` lands in `internal`.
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

    // Start fleet demand -> spawns Full Read #1 (`in_flight_reads == 1`).
    worker.handle_demand(true, false, false, None, 1);
    let stream_gen = worker.follower.generation();
    assert_eq!(feed_state.lock().unwrap().in_flight_reads, 1);

    // Wait for Full Read #1 to enqueue its `FullReadDone` AND let its OS thread exit, while
    // holding `FullReadDone #1` unprocessed (simulating it sitting behind a `BusLine` in
    // `ctrl.internal`).
    let full_done_1 = wait_full_read_done(&control);
    let exit_deadline = Instant::now() + Duration::from_secs(5);
    while !worker.in_flight_reads[0].is_finished() && Instant::now() < exit_deadline {
        std::thread::yield_now();
    }
    assert!(
        worker.in_flight_reads[0].is_finished(),
        "Full Read #1 thread should exit right after notifying control"
    );

    // 1. Handling `BusLine::Connected` while Full Read #1's `FullReadDone` is still queued must
    //    NOT reap Full Read #1 prematurely and drop `in_flight_reads` to 0 (`Connected` only
    //    records `full_again` while `model.reads.full` is still occupied).
    worker.handle_internal(WorkerMsg::BusLine(stream_gen, BusLine::Connected));
    assert_eq!(
        feed_state.lock().unwrap().in_flight_reads,
        1,
        "handle_internal(BusLine) must not prematurely reap a finished read before its FullReadDone is processed"
    );

    // 2. Now process `FullReadDone #1`: `model.full_read_done` drains `full_again` and returns
    //    `ModelEffect::Refresh` (Full Read #2). `dispatch_effect` must spawn Full Read #2 BEFORE
    //    lowering `in_flight_reads` or waking callers, so inside `wake()` `in_flight_reads` is 1.
    wake_observations.lock().unwrap().clear();
    worker.handle_internal(full_done_1);
    let obs_after_full_1 = wake_observations.lock().unwrap().clone();
    assert!(
        !obs_after_full_1.is_empty() && obs_after_full_1.iter().all(|(in_flight, _, _)| *in_flight >= 1),
        "FullReadDone with queued full_again refresh must never wake with in_flight_reads == 0: {obs_after_full_1:?}"
    );
    assert_eq!(feed_state.lock().unwrap().in_flight_reads, 1);

    // Drain Full Read #2 cleanly to quiescence (`in_flight_reads == 0`).
    let full_done_2 = wait_full_read_done(&control);
    worker.handle_internal(full_done_2);
    assert_eq!(feed_state.lock().unwrap().in_flight_reads, 0);

    // 3. When `in_flight_reads == 0`, a fresh `BusLine::Connected` triggers a `Refresh` read.
    //    `dispatch_effect` must spawn that read BEFORE publishing `pending_bus_connected` and
    //    waking callers, so inside `wake()` `in_flight_reads` is already 1.
    feed_state.lock().unwrap().pending_bus_connected = false;
    wake_observations.lock().unwrap().clear();
    worker.handle_internal(WorkerMsg::BusLine(stream_gen, BusLine::Connected));
    let obs_after_conn = wake_observations.lock().unwrap().clone();
    assert!(
        !obs_after_conn.is_empty()
            && obs_after_conn
                .iter()
                .all(|(in_flight, conn, _)| *in_flight >= 1 && *conn),
        "BusLine::Connected must spawn its refresh read before waking with pending_bus_connected=true: {obs_after_conn:?}"
    );
    assert_eq!(feed_state.lock().unwrap().in_flight_reads, 1);

    let full_done_3 = wait_full_read_done(&control);
    worker.handle_internal(full_done_3);
    assert_eq!(feed_state.lock().unwrap().in_flight_reads, 0);

    worker.stop_all_feeds(false, true);
}

/// Deterministic regression test: `WorkerCmd::SetHostFilter` (when already following) must
/// dispatch its follow-up `Refresh` read and sync `feed_state.in_flight_reads` /
/// `model_reads_busy` BEFORE publishing the pruned snapshot and waking waiters.
#[test]
fn set_host_filter_dispatches_refresh_before_waking_with_pruned_snapshot() {
    use crate::worker::{FeedState, WorkerCmd, WorkerControl, WorkerInbox, WorkerMsg, WorkerState};
    use std::collections::HashMap;
    use std::sync::{Condvar, Mutex};

    let scratch = Scratch::new("set-host-filter-order");
    let stub = scratch.0.join("agent");
    let view_agents = scratch.0.join("view-agents.json");
    let events = scratch.0.join("events.jsonl");
    fs::write(
        &view_agents,
        serde_json::json!({
            "at": "2026-12-08T10:00:00Z",
            "host": "laptop-2",
            "hosts": [
                {
                    "host": "laptop-2",
                    "local": true,
                    "reachable": true,
                    "slices": ["agents"],
                    "agents": [{
                        "name": "coder",
                        "host": "laptop-2",
                        "backend": "claude",
                        "status": "idle",
                        "live": true
                    }]
                },
                {
                    "host": "peer-b",
                    "local": false,
                    "reachable": true,
                    "slices": ["agents"],
                    "agents": [{
                        "name": "helper",
                        "host": "peer-b",
                        "backend": "claude",
                        "status": "idle",
                        "live": true
                    }]
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(&events, "").unwrap();
    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}}\" in\n\
               manage) cat '{}' ;;\n\
               events) exec tail -n +1 -f '{}' ;;\n\
             esac\n",
            view_agents.display(),
            events.display(),
        ),
    );

    let control = Arc::new((Mutex::new(WorkerControl::default()), Condvar::new()));
    let inbox = Arc::new(Mutex::new(WorkerInbox::default()));
    let feed_state = Arc::new(Mutex::new(FeedState::default()));
    let followers = Arc::new(Mutex::new(HashMap::new()));
    let shutdown_cancel = Arc::new(AtomicBool::new(false));
    let wake_observations = Arc::new(Mutex::new(Vec::<(usize, bool)>::new()));
    let wake_obs_cb = Arc::clone(&wake_observations);
    let wake_state_cb = Arc::clone(&feed_state);
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let st = wake_state_cb.lock().unwrap();
        wake_obs_cb
            .lock()
            .unwrap()
            .push((st.in_flight_reads, st.model_reads_busy));
    });

    let mut worker = WorkerState::new(
        fast_fleet_options(&stub),
        Arc::clone(&control),
        inbox,
        Arc::clone(&feed_state),
        followers,
        shutdown_cancel,
        wake,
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

    // Initial full read loads `laptop-2` + `peer-b` and settles to `in_flight_reads == 0`.
    worker.handle_demand(true, false, false, None, 1);
    let full_done_1 = wait_full_read_done(&control);
    worker.handle_internal(full_done_1);
    assert_eq!(feed_state.lock().unwrap().in_flight_reads, 0);

    // Switching from `All` to `Only(["peer-c"])` prunes `peer-b` (triggering `publish_snapshot`
    // + `wake()`) AND requests a refresh read for the newly added `peer-c`. Every `wake()` fired
    // during `SetHostFilter` must already observe `in_flight_reads >= 1 && model_reads_busy`.
    wake_observations.lock().unwrap().clear();
    worker.handle_cmd(WorkerCmd::SetHostFilter(agent_feed::HostFilter::Only(
        vec!["peer-c".to_string()],
    )));
    let obs = wake_observations.lock().unwrap().clone();
    assert!(
        !obs.is_empty() && obs.iter().all(|(in_flight, busy)| *in_flight >= 1 && *busy),
        "SetHostFilter must dispatch its follow-up refresh before waking waiters: {obs:?}"
    );
    assert_eq!(feed_state.lock().unwrap().in_flight_reads, 1);

    let full_done_2 = wait_full_read_done(&control);
    worker.handle_internal(full_done_2);
    assert_eq!(feed_state.lock().unwrap().in_flight_reads, 0);

    worker.stop_all_feeds(false, true);
}

/// Deterministic regression test: after a bus outage (`BusEnded` -> reconnect or `Waiting` ->
/// `Connected`), neither a post-connect bus line nor a late pre-outage `FullReadDone` (still
/// carrying pre-outage `"processing"` state) may clear `down_since` / mark `view_healthy = true`
/// before a post-reconnect full `manage view` refresh succeeds.
#[test]
fn pre_outage_read_and_bus_line_after_reconnect_cannot_clear_stale_before_fresh_refresh() {
    use crate::worker::{FeedState, WorkerControl, WorkerInbox, WorkerMsg, WorkerState};
    use agent_feed::{BusLine, Ended};
    use std::collections::HashMap;
    use std::sync::{Condvar, Mutex};

    let scratch = Scratch::new("outage-fresh-gen");
    let stub = scratch.0.join("agent");
    let view_agents = scratch.0.join("view-agents.json");
    let events = scratch.0.join("events.jsonl");
    fs::write(&view_agents, fleet_view_json("helper", "processing")).unwrap();
    fs::write(&events, "").unwrap();
    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}}\" in\n\
               manage) cat '{}' ;;\n\
               events) exec tail -n +1 -f '{}' ;;\n\
             esac\n",
            view_agents.display(),
            events.display(),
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

    // 1. Initial boot: Full Read #1 loads `"processing"` cleanly.
    worker.handle_demand(true, false, false, None, 1);
    let gen_1 = worker.follower.generation();
    let full_done_1 = wait_full_read_done(&control);
    worker.handle_internal(full_done_1);
    {
        let st = feed_state.lock().unwrap();
        assert!(st.view_healthy);
        assert!(st.down_since.is_none());
        assert_eq!(
            st.snapshot.as_ref().unwrap().agents[0].status.as_deref(),
            Some("processing")
        );
    }

    // 2. Initial `Connected` spawns Full Read #2 (which reads `"processing"` BEFORE the outage).
    //    Hold `full_done_2` unprocessed to simulate it finishing after reconnect.
    worker.handle_internal(WorkerMsg::BusLine(gen_1, BusLine::Connected));
    let full_done_2 = wait_full_read_done(&control);

    // 3. Outage (`BusEnded`): marks fleet stale (`down_since.is_some()`, `!view_healthy`).
    worker.handle_internal(WorkerMsg::BusEnded(
        gen_1,
        Ended {
            why: "the bus is down".to_string(),
            connected: false,
        },
    ));
    {
        let st = feed_state.lock().unwrap();
        assert!(st.down_since.is_some());
        assert!(!st.view_healthy);
    }

    // 4. Bus returns with updated `"idle"` view: reconnect and receive `Connected`.
    fs::write(&view_agents, fleet_view_json("helper", "idle")).unwrap();
    worker.handle_reconnect();
    let gen_2 = worker.follower.generation();
    worker.handle_internal(WorkerMsg::BusLine(gen_2, BusLine::Connected));

    // A bus line arriving after `Connected` before the post-reconnect refresh finishes must NOT
    // clear `down_since`.
    worker.handle_internal(WorkerMsg::BusLine(
        gen_2,
        BusLine::Alive {
            host: "laptop-2".to_string(),
            up: true,
        },
    ));
    {
        let st = feed_state.lock().unwrap();
        assert!(
            st.down_since.is_some() && !st.view_healthy,
            "bus line after reconnect must not clear outage before post-reconnect refresh lands"
        );
    }

    // 5. Now the stale pre-outage Full Read #2 (`"processing"`) lands: it must dispatch
    //    `full_again` (Full Read #3) while KEEPING `down_since.is_some()` and `!view_healthy`!
    worker.handle_internal(full_done_2);
    {
        let st = feed_state.lock().unwrap();
        assert_eq!(
            st.snapshot.as_ref().unwrap().agents[0].status.as_deref(),
            Some("processing")
        );
        assert!(
            st.down_since.is_some() && !st.view_healthy,
            "late pre-outage FullReadDone ('processing') must NOT clear down_since before post-reconnect refresh lands"
        );
    }

    // 6. Now the post-reconnect Full Read #3 (`"idle"`) lands: clears `down_since` and publishes
    //    `"idle"` atomically.
    let full_done_3 = wait_full_read_done(&control);
    worker.handle_internal(full_done_3);
    {
        let st = feed_state.lock().unwrap();
        assert!(st.down_since.is_none());
        assert!(st.view_healthy);
        assert_eq!(
            st.snapshot.as_ref().unwrap().agents[0].status.as_deref(),
            Some("idle")
        );
    }

    worker.stop_all_feeds(false, true);
}

/// Under `HostFilter::LocalOnly` / `HostFilter::Only`, events that arrive before `local_host` is
/// populated in `model.view` must be buffered (never dropped) and flushed once the view read
/// supplies `local_host`, while projecting real departed `ended_at` timestamps onto `AgentRecord`.
#[test]
fn bus_events_before_local_host_known_are_buffered_and_ended_at_is_projected() {
    let scratch = Scratch::new("buf-early-events");
    let stub = scratch.0.join("agent");
    let view_agents = scratch.0.join("view-agents.json");
    let events = scratch.0.join("events.jsonl");

    fs::write(
        &view_agents,
        serde_json::json!({
            "at": "2026-12-07T10:00:00Z",
            "host": "laptop-2",
            "hosts": [{
                "host": "laptop-2",
                "local": true,
                "reachable": true,
                "slices": ["agents"],
                "agents": [{
                    "name": "cleaned",
                    "backend": "claude",
                    "session": "cleaned",
                    "namespace": "agents",
                    "created_at": "2026-12-07T08:00:00Z",
                    "ended_at": "2026-12-07T09:30:00Z",
                    "live": false,
                    "attached": false,
                    "status": "ended",
                    "end_reason": "cleanup"
                }]
            }]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        &events,
        concat!(
            "{\"kind\":\"connected\"}\n",
            "{\"kind\":\"agent\",\"host\":\"laptop-2\",\"agent\":\"fresh\",\"change\":\"spawned\"}\n",
            "{\"kind\":\"agent\",\"host\":\"unlisted-host\",\"agent\":\"ignored\",\"change\":\"spawned\"}\n",
        ),
    )
    .unwrap();
    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}}\" in\n\
               manage) cat '{}' ;;\n\
               events) exec tail -n +1 -f '{}' ;;\n\
             esac\n",
            view_agents.display(),
            events.display(),
        ),
    );

    let mut wall = Wall::in_memory(RulesOptions::default());
    let mut opts = fast_fleet_options(&stub);
    opts.host_filter = HostFilter::LocalOnly;
    let mut agents = WallAgents::with_options(opts, Arc::new(|| {}));
    assert!(wall.run("wall.sidebar open").text.starts_with("OK"));

    let mut seen_changes = Vec::new();
    assert!(
        wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            seen_changes.extend(agents.drain_agent_changes());
            !seen_changes.is_empty() && wall.bus_snapshot().is_some()
        }),
        "expected buffered local spawned event and departed snapshot, got {seen_changes:?}"
    );
    assert_eq!(
        seen_changes,
        vec![crate::BusAgentChange {
            host: "laptop-2".into(),
            agent: "fresh".into(),
            change: "spawned".into(),
            reason: String::new(),
        }],
        "local event must be delivered after local_host discovery while unlisted host stays filtered"
    );
    let snap = wall.bus_snapshot().expect("bus snapshot");
    let cleaned = snap
        .agents
        .iter()
        .find(|a| a.name == "cleaned")
        .expect("departed agent row");
    assert!(!cleaned.live);
    assert_eq!(cleaned.ended_at, "2026-12-07T09:30:00Z");
    agents.shutdown();
}
