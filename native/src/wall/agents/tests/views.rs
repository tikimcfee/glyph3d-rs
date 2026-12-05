//! Agent Views: open views, transcript follow, terminal titles and the sessions slice.

use super::*;
use agent_feed::AgentCli;

#[test]
fn stub_agent_drives_bus_snapshot_open_view_live_follow_load_earlier_and_jump() {
    let scratch = Scratch::new("full");
    let stub = scratch.0.join("agent");
    let calls_file = scratch.0.join("calls.log");
    let transcript_file = scratch.0.join("coder-session.jsonl");
    let follow_extra = scratch.0.join("follow-extra.jsonl");
    let view_agents_only = scratch.0.join("view-agents.json");
    let view_with_sessions = scratch.0.join("view-all.json");
    let initial_page = scratch.0.join("page-tail.jsonl");
    let earlier_page = scratch.0.join("page-earlier.jsonl");

    // Ensure `transcript_file` has >= 1024 bytes on disk so `until = 700` in `load_earlier`
    // stays below `stat_size` without clamping.
    fs::write(&transcript_file, "\n".repeat(1200)).unwrap();
    fs::write(&follow_extra, "").unwrap();
    fs::write(&calls_file, "").unwrap();

    let agent_row = serde_json::json!({
        "name": "coder",
        "backend": "claude",
        "model": "claude-opus-4-6",
        "session": "coder",
        "namespace": "agents",
        "cwd": "/Users/user/work",
        "created_at": "2026-11-26T17:55:00Z",
        "live": true,
        "attached": true,
        "status": "processing",
        "session_id": "sess-coder-1",
        "transcript": transcript_file,
        "harness": "claude"
    });
    let session_row = serde_json::json!({
        "session_id": "sess-coder-1",
        "harness": "claude",
        "path": transcript_file,
        "size": 1200,
        "mtime": "2026-11-26T18:00:00Z",
        "cwd": "/Users/user/work",
        "project": "glyph3d-rs",
        "title": "Build native WallAgents",
        "status": "processing",
        "agent": "coder"
    });
    fs::write(
        &view_agents_only,
        serde_json::json!({
            "at": "2026-11-26T18:00:00Z",
            "host": "mac-dev",
            "hosts": [{
                "host": "mac-dev",
                "reachable": true,
                "slices": ["agents"],
                "data": { "dir": "/tmp/fake-store" },
                "agents": [agent_row]
            }]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        &view_with_sessions,
        serde_json::json!({
            "at": "2026-11-26T18:00:00Z",
            "host": "mac-dev",
            "hosts": [{
                "host": "mac-dev",
                "reachable": true,
                "slices": ["agents", "sessions"],
                "data": { "dir": "/tmp/fake-store" },
                "agents": [agent_row],
                "sessions": [session_row]
            }]
        })
        .to_string(),
    )
    .unwrap();

    // Initial tail window starts at `at: 500` (so `oldest_at = 500`, `has_earlier = true`),
    // includes an orphan `update` for `ev-0` (which preceded `at: 500`), and includes a
    // provisional Stop-hook `say` that must be pruned before `--follow` starts!
    let tail_lines = [
        serde_json::json!({
            "type": "session",
            "session_id": "sess-coder-1",
            "harness": "claude",
            "cwd": "/Users/user/work",
            "title": "Build native WallAgents",
            "status": "processing"
        })
        .to_string(),
        serde_json::json!({
            "type": "event",
            "op": "update",
            "id": "ev-0",
            "seq": 2,
            "at": 500,
            "line": 5,
            "ts": "2026-11-26T18:00:01Z",
            "turn": { "id": "t1", "index": 1 },
            "kind": "tool",
            "tool": {
                "id": "c0",
                "name": "Bash",
                "action": "bash",
                "detail": "cargo test",
                "result": { "status": "ok", "output": "test result: ok. 17 passed" }
            }
        })
        .to_string(),
        serde_json::json!({
            "type": "event",
            "op": "add",
            "id": "ev-1",
            "seq": 3,
            "at": 700,
            "line": 8,
            "ts": "2026-11-26T18:00:02Z",
            "turn": { "id": "t1", "index": 1 },
            "kind": "prompt",
            "prompt": { "origin": "human", "text": "Wire WallAgents off the window thread" }
        })
        .to_string(),
        serde_json::json!({
            "type": "event",
            "op": "add",
            "id": "ev-prov",
            "seq": 4,
            "at": 900,
            "line": 10,
            "ts": "2026-11-26T18:00:03Z",
            "turn": { "id": "t1", "index": 1 },
            "kind": "say",
            "say": { "text": "provisional stop hook", "final": true, "provisional": true }
        })
        .to_string(),
    ];
    fs::write(&initial_page, format!("{}\n", tail_lines.join("\n"))).unwrap();

    let older_lines = [serde_json::json!({
        "type": "event",
        "op": "add",
        "id": "ev-0",
        "seq": 1,
        "at": 0,
        "line": 1,
        "ts": "2026-11-26T18:00:00Z",
        "turn": { "id": "t1", "index": 1 },
        "kind": "tool",
        "tool": {
            "call_id": "c0",
            "name": "Bash",
            "action": "bash",
            "status": "pending",
            "input": "cargo test",
            "summary": "$ cargo test"
        }
    })
    .to_string()];
    fs::write(&earlier_page, format!("{}\n", older_lines.join("\n"))).unwrap();

    // Stub `agent` shell script serving `manage view`, `events`, and `transcript`.
    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$*\" >> '{calls}'\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             sub=\"${{1:-}}\"\n\
             [ $# -gt 0 ] && shift\n\
             case \"$sub\" in\n\
               manage)\n\
                 case \" $* \" in\n\
                   *\"sessions\"*) cat '{view_all}' ;;\n\
                   *) cat '{view_agents}' ;;\n\
                 esac\n\
                 ;;\n\
               events)\n\
                 printf '{{\"kind\":\"connected\"}}\\n'\n\
                 exec sleep 600\n\
                 ;;\n\
               transcript)\n\
                 mode=\"window\"\n\
                 until_val=\"\"\n\
                 while [ $# -gt 0 ]; do\n\
                   case \"$1\" in\n\
                     --follow) mode=\"follow\" ;;\n\
                     --until) shift; until_val=\"$1\" ;;\n\
                   esac\n\
                   shift\n\
                 done\n\
                 if [ \"$mode\" = \"follow\" ]; then\n\
                   exec tail -n +1 -f '{follow_extra}'\n\
                 elif [ \"$until_val\" = \"700\" ]; then\n\
                   cat '{earlier}'\n\
                 else\n\
                   cat '{initial}'\n\
                 fi\n\
                 ;;\n\
               *)\n\
                 exit 1\n\
                 ;;\n\
             esac\n",
            calls = calls_file.display(),
            view_all = view_with_sessions.display(),
            view_agents = view_agents_only.display(),
            earlier = earlier_page.display(),
            initial = initial_page.display(),
            follow_extra = follow_extra.display(),
        ),
    );

    let mut wall = Wall::in_memory(RulesOptions::default());
    wall.terminal_appeared(TerminalAppeared::new("gx-coder", 100, 30).with_title("claude"));
    wall.terminal_appeared(TerminalAppeared::new("t2", 80, 24).with_title("zsh"));
    let _ = wall.drain_effects();

    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = Arc::clone(&wakes);
    let mut agents = WallAgents::with_options(
        WallAgentsOptions {
            cli: AgentCli::shell_script(&stub),
            initial_backoff: Duration::from_millis(50),
            max_backoff: Duration::from_millis(200),
            ..WallAgentsOptions::default()
        },
        Arc::new(move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
        }),
    );

    // `gx-coder` is an agent terminal, so `pump` starts following `Slice::Agents` ONLY (not
    // `Slice::Sessions`) and delivers `Wall::set_bus_snapshot`.
    let _ = agents.pump(&mut wall, 0.0);
    assert!(
        wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            wall.run("wall.bus").text.contains("coder")
        }),
        "bus snapshot should populate wall.bus, got: {}",
        wall.run("wall.bus").text
    );
    let calls_before_view = fs::read_to_string(&calls_file).unwrap_or_default();
    assert!(
        !calls_before_view.contains("sessions"),
        "sessions slice must not be requested while no Agent View is open; calls:\n{calls_before_view}"
    );

    // Open Agent View on `gx-coder`: `pump` enables `Slice::Sessions`, pairs `sess-coder-1`,
    // reads the tail window, prunes the provisional reply, and starts `--follow`!
    let open_reply = agents.run_verb(&mut wall, "wall.agent gx-coder open");
    assert!(
        open_reply.text.contains("open"),
        "reply: {}",
        open_reply.text
    );

    assert!(
        wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            let host = WallHostAdapter {
                wall: &wall,
                fleet: agents.last_fleet.as_ref(),
                live_meta: &agents.live_meta,
            };
            agents
                .views()
                .describe(&host, "gx-coder")
                .is_some_and(|d| d.following && d.rows.len() == 1)
        }),
        "Agent View should hydrate `ev-1`, prune `ev-prov`, hold `ev-0` in orphans, and enter following"
    );

    // Unpin `stick_bottom`, stamp live terminal scrollback metadata, and append a live `add` +
    // `update` to `follow_extra`.
    agents.set_live_terminal_meta(
        "gx-coder",
        LiveTerminalMeta {
            scrollback_rows: 120,
            view: 0,
            cursor_row: 14,
            alt_screen: false,
            pwd: "/Users/user/work".to_string(),
            title: "claude".to_string(),
        },
    );
    agents.set_stick_bottom(&wall, "gx-coder", false).unwrap();

    let live_events = format!(
        "{}\n{}\n",
        serde_json::json!({
            "type": "event",
            "op": "add",
            "id": "ev-live",
            "seq": 5,
            "at": 950,
            "line": 12,
            "ts": "2026-11-26T18:00:05Z",
            "turn": { "id": "t1", "index": 1 },
            "kind": "say",
            "say": { "text": "WallAgents is live!", "final": true }
        }),
        serde_json::json!({
            "type": "event",
            "op": "update",
            "id": "ev-live",
            "seq": 6,
            "at": 990,
            "line": 13,
            "ts": "2026-11-26T18:00:06Z",
            "turn": { "id": "t1", "index": 1 },
            "kind": "say",
            "say": { "text": "WallAgents is live and updated!", "final": true }
        }),
    );
    fs::write(&follow_extra, live_events).unwrap();

    assert!(
        wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            let host = WallHostAdapter {
                wall: &wall,
                fleet: agents.last_fleet.as_ref(),
                live_meta: &agents.live_meta,
            };
            agents.views().describe(&host, "gx-coder").is_some_and(|d| {
                d.rows.len() == 2
                    && d.unread_count == 1
                    && d.rows[1].summary.summary.contains("live and updated")
            })
        }),
        "live add + in-place update should fold into rows and increment unread_count"
    );

    // `wall.agent.earlier` loads `ev-0` before byte 700 (`ev-1`'s `at`) and adopts the orphan
    // `ok` update (clearing `"pending"`'s `"…"` status badge and attaching `"17 passed"`).
    let earlier_reply = agents.run_verb(&mut wall, "wall.agent.earlier gx-coder");
    assert!(
        !earlier_reply.text.starts_with("ERR:"),
        "earlier failed: {}",
        earlier_reply.text
    );

    assert!(
        wait_until(STUB_WAIT, || {
            let _ = agents.pump(&mut wall, 0.0);
            agents.describe(&wall, "gx-coder").is_some_and(|d| {
                d.rows.len() == 3
                    && !d.has_earlier
                    && d.rows[0].summary.id == "ev-0"
                    && d.rows[0].summary.status == "ok"
                    && d.rows[0].summary.stat.is_empty()
            })
        }),
        "load_earlier should prepend `ev-0` and adopt its `status: ok` orphan update"
    );

    // `wall.agent.show` + `wall.agent.expand` + `wall.agent.collapse` work end-to-end.
    let show_reply = agents.run_verb(&mut wall, "wall.agent.show gx-coder ev-0 full");
    assert!(
        !show_reply.text.starts_with("ERR:"),
        "show failed: {}",
        show_reply.text
    );
    let shown_detail = agents
        .describe(&wall, "gx-coder")
        .and_then(|d| d.rows.into_iter().next()?.detail)
        .expect("ev-0 expanded detail");
    assert!(
        shown_detail.body.contains("17 passed"),
        "adopted orphan update should carry tool result: {shown_detail:?}"
    );
    let collapse_reply = agents.run_verb(&mut wall, "wall.agent.collapse gx-coder all");
    assert!(!collapse_reply.text.starts_with("ERR:"));

    // Advance scrollback so jumping to `ev-live` (stamped at scrollback 120, cursor_row 14)
    // scrolls up into primary history via `WallEffect::ScrollTerminal`!
    agents.set_live_terminal_meta(
        "gx-coder",
        LiveTerminalMeta {
            scrollback_rows: 200,
            view: 0,
            cursor_row: 5,
            alt_screen: false,
            pwd: "/Users/user/work".to_string(),
            title: "claude".to_string(),
        },
    );
    let _ = agents.pump(&mut wall, 0.0);
    let _ = wall.drain_effects();

    let jump_reply = agents.run_verb(&mut wall, "wall.agent.jump gx-coder ev-live");
    assert!(
        jump_reply.text.contains("jumped to ev-live"),
        "jump reply: {}",
        jump_reply.text
    );
    let effects = wall.drain_effects();
    assert!(
        effects.iter().any(|e| matches!(
            e,
            WallEffect::ScrollTerminal { id, lines, .. } if id == "gx-coder" && *lines > 0
        )),
        "jumping to an older write-time anchor must emit a positive (+up into history) ScrollTerminal effect, got: {effects:?}"
    );

    let live_jump = agents.run_verb(&mut wall, "wall.agent.jump gx-coder live");
    assert!(live_jump.text.contains("scrolled to live"));
    let live_effects = wall.drain_effects();
    assert!(
        live_effects
            .iter()
            .any(|e| matches!(e, WallEffect::ScrollTerminalLive { id } if id == "gx-coder")),
        "jumping to live must emit ScrollTerminalLive, got: {live_effects:?}"
    );

    // Test egui `panel_input` & `apply_panel_outputs` (`take_clicked_focus_id` +
    // `take_stick_bottom_changes`).
    #[cfg(feature = "egui-ui")]
    {
        wall.set_viewport(800.0, 500.0, 2.0);
        let _ = wall.run("wall.fit");
        for step in 1..=30 {
            let _ = wall.tick(0.05, f64::from(step) * 50.0);
        }
        let _ = wall.run("terminal.focus t2");
        assert_eq!(wall.focused_id(), Some("t2"));
        let pose_before = wall.camera().pose();

        let input = agents.panel_input(&wall, (1600, 1000), 2.0);
        assert_eq!(input.cards.len(), 1);
        assert_eq!(input.cards[0].view.id, "gx-coder");
        assert!(input.cards[0].terminal_screen_rect.is_some());

        let mut panel_state = AgentViewPanelState::new();
        panel_state.clicked_focus_id = Some("gx-coder".to_string());
        panel_state
            .stick_bottom_changes
            .push(("gx-coder".to_string(), true));
        let changed = agents.apply_panel_outputs(&mut wall, &mut panel_state, &[]);
        assert!(changed);
        assert_eq!(
            wall.focused_id(),
            Some("gx-coder"),
            "take_clicked_focus_id must focus terminal without camera-framing"
        );
        assert_eq!(
            wall.camera().pose(),
            pose_before,
            "clicking card focuses terminal without moving the camera"
        );
        let after_input = agents.panel_input(&wall, (1600, 1000), 2.0);
        assert_eq!(
            after_input.cards[0].view.unread_count, 0,
            "pinning stick_bottom back to true must clear unread_count"
        );
    }

    agents.shutdown();
}

#[test]
fn note_terminal_scrolled_accumulates_primary_rows_only() {
    let mut wall = Wall::in_memory(RulesOptions::default());
    wall.terminal_appeared(TerminalAppeared::new("t1", 80, 24));
    let _ = wall.drain_effects();

    let mut agents = WallAgents::with_options(
        WallAgentsOptions {
            cli: AgentCli::new(PathBuf::from("/nonexistent/agent")),
            ..WallAgentsOptions::default()
        },
        Arc::new(|| {}),
    );

    agents.note_terminal_scrolled("t1", 18, false, false, false);
    agents.note_terminal_scrolled("t1", 5, true, false, false); // resize: ignored
    agents.note_terminal_scrolled("t1", 7, false, true, false); // scroll region: ignored
    agents.note_terminal_scrolled("t1", 9, false, false, true); // alt screen: ignored
    agents.note_terminal_scrolled("t1", 12, false, false, false);

    assert_eq!(
        agents.live_meta.get("t1").map(|m| m.scrollback_rows),
        Some(30)
    );
    agents.shutdown();
}

#[test]
fn live_osc_title_overrides_stale_termd_status_title_and_rebinds_open_view() {
    let scratch = Scratch::new("osc-title-rebind");
    let stub = scratch.0.join("agent");
    let view_json = serde_json::json!({
        "at": "2026-11-26T18:30:00Z",
        "host": "laptop-2",
        "hosts": [{
            "host": "laptop-2",
            "reachable": true,
            "slices": ["agents", "sessions"],
            "agents": [],
            "sessions": [{
                "session_id": "sess-coder-1",
                "harness": "claude",
                "path": scratch.0.join("coder.jsonl"),
                "size": 128,
                "mtime": "2026-11-26T18:30:00Z",
                "cwd": scratch.0,
                "title": "Coder session",
                "status": "processing",
                "agent": "coder"
            }]
        }]
    });
    let view_file = scratch.0.join("view.json");
    fs::write(&view_file, view_json.to_string()).unwrap();
    write_stub(
        &stub,
        &format!(
            "#!/bin/sh\nwhile [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\ncase \"${{1:-}}\" in\n  manage) cat '{}' ;;\n  events) printf '{{\"kind\":\"connected\"}}\\n'; exec sleep 30 ;;\n  transcript) printf '' ;;\nesac\n",
            view_file.display()
        ),
    );

    let mut wall = Wall::in_memory(RulesOptions::default());
    wall.terminal_appeared(TerminalAppeared::new("t1", 80, 24).with_title("user@laptop-2:~"));
    let _ = wall.drain_effects();
    // Simulate a live News::Status push populating wall.termd() with zsh's initial shell title.
    let _ = wall.on_termd_status(
        serde_json::json!({
            "daemon": { "ns": "probe", "pid": 1 },
            "terminals": [{
                "id": "t1",
                "cols": 80,
                "rows": 24,
                "title": "user@laptop-2:~",
                "cwd": "/Users/user",
                "pwd": "/Users/user",
                "scrollback_rows": 0
            }]
        }),
        1_000,
    );

    let mut agents = WallAgents::with_options(
        WallAgentsOptions {
            cli: AgentCli::shell_script(&stub),
            ..WallAgentsOptions::default()
        },
        Arc::new(|| {}),
    );

    // With zero Agent Views open, termd status sync must NOT trigger a redraw.
    assert!(!agents.pump(&mut wall, 0.0));
    let _ = wall.on_termd_status(
        serde_json::json!({
            "daemon": { "ns": "probe", "pid": 1 },
            "terminals": [{
                "id": "t1",
                "cols": 80,
                "rows": 24,
                "title": "user@laptop-2:~",
                "cwd": "/Users/user",
                "pwd": "/Users/user",
                "scrollback_rows": 5
            }]
        }),
        2_000,
    );
    assert!(
        !agents.pump(&mut wall, 0.0),
        "background termd status updates with zero open Agent Views must not trigger redraws"
    );

    // Open Agent View on t1 while title is still shell default -> falls through to /Users/user.
    let _ = agents.run_verb(&mut wall, "wall.agent t1 open");
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        !agents.views().sessions().is_empty()
    }));
    assert_eq!(agents.views().resolved_session_of("t1"), None);

    // Now live glyph-vt OSC 0 title updates to `gx-coder` while wall.termd() STILL holds the
    // stale shell title `user@laptop-2:~`: live.title must override and rebind immediately!
    wall.terminal_title("t1", "gx-coder");
    agents.set_live_terminal_meta(
        "t1",
        LiveTerminalMeta {
            title: "gx-coder".to_string(),
            pwd: "/Users/user".to_string(),
            ..LiveTerminalMeta::default()
        },
    );
    assert!(
        agents.pump(&mut wall, 0.0),
        "live OSC title change to gx-coder must rebind and request one redraw"
    );
    assert_eq!(
        agents.views().resolved_session_of("t1"),
        Some("sess-coder-1"),
        "live OSC title gx-coder must override stale termd status title and pair sess-coder-1"
    );

    agents.shutdown();
}

/// Closing the last Agent View drops `Slice::Sessions` while keeping `Slice::Agents` alive:
/// subsequent session-only bus events must not trigger `manage view --only ...sessions...`.
#[test]
fn sessions_slice_drops_when_agent_view_closes() {
    let scratch = Scratch::new("sessions-drop");
    let stub = scratch.0.join("agent");
    let calls_file = scratch.0.join("calls.log");
    let events_file = scratch.0.join("events.jsonl");
    let transcript_file = scratch.0.join("coder.jsonl");
    let view_agents = scratch.0.join("view-agents.json");
    let view_all = scratch.0.join("view-all.json");

    fs::write(&transcript_file, "").unwrap();
    fs::write(&calls_file, "").unwrap();
    fs::write(&events_file, "{\"kind\":\"connected\"}\n").unwrap();
    let agent_row = serde_json::json!({
        "name": "coder",
        "backend": "claude",
        "session": "coder",
        "namespace": "agents",
        "cwd": "/work",
        "created_at": "2026-12-04T09:00:00Z",
        "live": true,
        "attached": true,
        "status": "idle",
        "session_id": "sess-1",
        "transcript": transcript_file,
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
                "agents": [agent_row]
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
                "agents": [agent_row],
                "sessions": [{
                    "session_id": "sess-1",
                    "harness": "claude",
                    "path": transcript_file,
                    "size": 0,
                    "mtime": "2026-12-04T10:00:00Z",
                    "cwd": "/work",
                    "status": "idle",
                    "agent": "coder"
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
             printf '%s\\n' \"$*\" >> '{calls}'\n\
             while [ $# -gt 0 ]; do case \"$1\" in --backend-config) shift; shift ;; -q|--quiet) shift ;; --*) shift ;; *) break ;; esac; done\n\
             case \"${{1:-}}\" in\n\
               manage)\n\
                 case \" $* \" in\n\
                   *\"sessions\"*) cat '{view_all}' ;;\n\
                   *) cat '{view_agents}' ;;\n\
                 esac\n\
                 ;;\n\
               events) exec tail -n +1 -f '{events}' ;;\n\
               transcript) exit 0 ;;\n\
             esac\n",
            calls = calls_file.display(),
            view_all = view_all.display(),
            view_agents = view_agents.display(),
            events = events_file.display(),
        ),
    );

    let mut wall = Wall::in_memory(RulesOptions::default());
    wall.terminal_appeared(TerminalAppeared::new("gx-coder", 80, 24).with_title("claude"));
    let _ = wall.drain_effects();
    let mut agents = WallAgents::with_options(fast_fleet_options(&stub), Arc::new(|| {}));
    assert!(wall.run("wall.sidebar open").text.starts_with("OK"));
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        !bus_rows(&wall).is_empty()
    }));

    // Open Agent View -> `sessions` slice is requested and delivered.
    assert!(!agents
        .run_verb(&mut wall, "wall.agent gx-coder open")
        .is_err());
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        !agents.views().sessions().is_empty()
    }));
    assert!(
        fs::read_to_string(&calls_file)
            .unwrap()
            .contains("sessions"),
        "opening Agent View must request Slice::Sessions"
    );

    // Close Agent View while sidebar remains open -> `Slice::Sessions` is dropped.
    assert!(!agents
        .run_verb(&mut wall, "wall.agent gx-coder close")
        .is_err());
    let _ = agents.pump(&mut wall, 0.0);
    thread::sleep(Duration::from_millis(60));
    let calls_after_close = fs::read_to_string(&calls_file).unwrap();

    // Emit a standalone session event AND an agent status Stop event (which refreshes wanted
    // slices): the resulting host refresh must ask ONLY for `agents`, never `sessions`!
    {
        use std::io::Write as _;
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(&events_file)
            .unwrap();
        writeln!(
            f,
            "{}",
            serde_json::json!({
                "kind": "session",
                "host": "laptop-2",
                "harness": "claude",
                "session_id": "sess-untracked-9",
                "event": "SessionStart",
                "status": "processing",
                "at": "2026-12-04T10:01:00Z"
            })
        )
        .unwrap();
        writeln!(
            f,
            "{}",
            serde_json::json!({
                "kind": "status",
                "host": "laptop-2",
                "agent": "coder",
                "status": "idle",
                "event": "Stop",
                "at": "2026-12-04T10:01:05Z"
            })
        )
        .unwrap();
    }
    assert!(wait_until(STUB_WAIT, || {
        let _ = agents.pump(&mut wall, 0.0);
        let now = fs::read_to_string(&calls_file).unwrap();
        now.len() > calls_after_close.len()
    }));
    thread::sleep(Duration::from_millis(60));
    let final_calls = fs::read_to_string(&calls_file).unwrap();
    let added = &final_calls[calls_after_close.len()..];
    assert!(
        added.contains("--only agents") && !added.contains("sessions"),
        "after Agent View closes, bus events must refresh only `agents`, never `sessions`; added calls:\n{added}"
    );
    agents.shutdown();
}
