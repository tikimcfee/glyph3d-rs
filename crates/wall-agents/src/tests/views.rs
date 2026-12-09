//! Agent Views over the bus: open views, transcript pages (`rpc transcript`), live follow
//! (`stream.sock` `transcript/<agent>`), terminal titles and the sessions slice.

use agent_manager_core::SessionRow;
use agent_wire::{
    KindedEvent, SessionEvent, StatusEvent, TranscriptResponse, TranscriptSession,
    TranscriptStreamFrame,
};
use wall_core::model::WallEffect;

use super::*;

fn coder_view(with_sessions: bool) -> View {
    let mut coder = agent_row("coder", "processing");
    coder.session_id = "sess-coder-1".into();
    coder.cwd = "/home/user/work".into();
    let mut hv = host_view("mac-dev", vec![coder]);
    if with_sessions {
        hv.sessions = vec![SessionRow {
            session_id: "sess-coder-1".into(),
            harness: "claude".into(),
            size: 1200,
            mtime: "2026-11-26T18:00:00Z".into(),
            cwd: "/home/user/work".into(),
            project: "glyph3d-rs".into(),
            title: "Build native WallAgents".into(),
            status: "processing".into(),
            agent: "coder".into(),
            ..SessionRow::default()
        }];
    }
    view_of("mac-dev", vec![hv])
}

/// A page as the bus serves it: its cursors follow from its events (the earliest line it covers,
/// and the last non-provisional event a follow resumes after).
fn page(events: Vec<serde_json::Value>, size: i64) -> TranscriptResponse {
    let at = |e: &serde_json::Value| e["at"].as_i64().unwrap_or(-1);
    let first_at = events.iter().map(at).min().unwrap_or(-1);
    let last = events
        .iter()
        .filter(|e| e["say"]["provisional"] != true)
        .max_by_key(|e| (at(e), e["seq"].as_i64().unwrap_or(-1)));
    TranscriptResponse {
        first_at,
        has_earlier: first_at > 0,
        next_from: last.map_or(-1, at),
        next_seq: last.and_then(|e| e["seq"].as_i64()).unwrap_or(-1),
        session_token: "tok-1".into(),
        agent: "coder".into(),
        session: TranscriptSession {
            session_id: "sess-coder-1".into(),
            harness: "claude".into(),
            title: "Build native WallAgents".into(),
            status: "processing".into(),
            ..TranscriptSession::default()
        },
        events,
        size,
        scrubbed: true,
        ..TranscriptResponse::default()
    }
}

fn event_map(v: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
    v.as_object().cloned().unwrap()
}

/// The whole Agent View path against the bus: the fleet without sessions until a view opens;
/// opening it pairs the agent's session, reads the tail page (pruning a provisional reply) and
/// follows `transcript/coder`; live events fold in place; `earlier` pages back before the
/// oldest event and adopts an orphan update; show, collapse and jump work on what was read.
#[test]
fn an_agent_view_reads_follows_pages_back_and_jumps_over_the_bus() {
    let mut rig = Rig::new("mac-dev", coder_view(true), HostFilter::All);
    rig.wall
        .terminal_appeared(TerminalAppeared::new("gx-coder", 100, 30).with_title("claude"));
    rig.wall
        .terminal_appeared(TerminalAppeared::new("t2", 80, 24).with_title("zsh"));
    let _ = rig.wall.drain_effects();

    // The tail page starts at `at: 500` (so there is earlier), carries an orphan `update` for
    // `ev-0` (whose `add` came before 500), and a provisional reply that must be pruned.
    rig.bus.set_transcript(
        "sess-coder-1",
        Ok(page(
            vec![
                serde_json::json!({"op":"update","id":"ev-0","seq":2,"at":500,"line":5,
                    "ts":"2026-11-26T18:00:01Z","turn":{"id":"t1","index":1},"kind":"tool",
                    "tool":{"id":"c0","name":"Bash","action":"bash","detail":"cargo test",
                        "result":{"status":"ok","output":"test result: ok. 17 passed"}}}),
                serde_json::json!({"op":"add","id":"ev-1","seq":3,"at":700,"line":8,
                    "ts":"2026-11-26T18:00:02Z","turn":{"id":"t1","index":1},"kind":"prompt",
                    "prompt":{"origin":"human","text":"Wire WallAgents off the window thread"}}),
                serde_json::json!({"op":"add","id":"ev-prov","seq":4,"at":900,"line":10,
                    "ts":"2026-11-26T18:00:03Z","turn":{"id":"t1","index":1},"kind":"say",
                    "say":{"text":"provisional stop hook","final":true,"provisional":true}}),
            ],
            1200,
        )),
    );
    rig.bus.set_transcript(
        "sess-coder-1",
        Ok(page(
            vec![
                serde_json::json!({"op":"add","id":"ev-0","seq":1,"at":0,"line":1,
                "ts":"2026-11-26T18:00:00Z","turn":{"id":"t1","index":1},"kind":"tool",
                "tool":{"call_id":"c0","name":"Bash","action":"bash","status":"pending",
                    "input":"cargo test","summary":"$ cargo test"}}),
            ],
            1200,
        )),
    );

    // An agent terminal wants the fleet, but not sessions.
    rig.pump_until("the fleet", |r| {
        r.wall.run("wall.bus").text.contains("coder")
    });
    assert!(
        rig.bus
            .requests_of("view")
            .iter()
            .all(|r| !r.payload["only"].to_string().contains("sessions")),
        "no sessions slice while no Agent View is open: {:?}",
        rig.bus.requests_of("view")
    );

    let open = rig
        .agents
        .run_verb(&mut rig.wall, "wall.agent gx-coder open");
    assert!(open.text.contains("open"), "{}", open.text);
    rig.pump_until("the hydrated, following view", |r| {
        r.agents
            .describe(&r.wall, "gx-coder")
            .is_some_and(|d| d.following && d.rows.len() == 1)
    });
    let read = rig.bus.requests_of("transcript").remove(0);
    assert_eq!(read.payload["session_id"], "claude:sess-coder-1");
    assert_eq!(
        read.payload["tail"], true,
        "the first page is the transcript's tail"
    );
    assert_eq!(read.target, "mac-dev");
    rig.bus.wait_stream("sess-coder-1");
    let dial = rig.bus.dials().remove(0);
    assert_eq!(
        (dial.host.as_str(), dial.service.as_str()),
        ("mac-dev", "transcript-session/claude:sess-coder-1")
    );

    // Live events: an add, then its in-place update.
    rig.agents.set_live_terminal_meta(
        "gx-coder",
        LiveTerminalMeta {
            scrollback_rows: 120,
            view: 0,
            cursor_row: 14,
            alt_screen: false,
            pwd: "/home/user/work".to_string(),
            title: "claude".to_string(),
        },
    );
    rig.agents
        .set_stick_bottom(&rig.wall, "gx-coder", false)
        .unwrap();
    rig.bus.stream_send(
        "sess-coder-1",
        &TranscriptStreamFrame::Event(event_map(serde_json::json!({"op":"add","id":"ev-live",
            "seq":5,"at":950,"line":12,"ts":"2026-11-26T18:00:05Z","turn":{"id":"t1","index":1},
            "kind":"say","say":{"text":"WallAgents is live!","final":true}}))),
    );
    rig.bus.stream_send(
        "sess-coder-1",
        &TranscriptStreamFrame::Event(event_map(serde_json::json!({"op":"update","id":"ev-live",
            "seq":6,"at":990,"line":13,"ts":"2026-11-26T18:00:06Z","turn":{"id":"t1","index":1},
            "kind":"say","say":{"text":"WallAgents is live and updated!","final":true}}))),
    );
    rig.pump_until("the live rows", |r| {
        r.agents.describe(&r.wall, "gx-coder").is_some_and(|d| {
            d.rows.len() == 2
                && d.unread_count == 1
                && d.rows[1].summary.summary.contains("live and updated")
        })
    });

    // Earlier: the page before byte 500 (the tail page's `first_at`: its first line is `ev-0`'s
    // orphan update, not an add) adopts that `ok` update onto `ev-0`'s add.
    let earlier = rig
        .agents
        .run_verb(&mut rig.wall, "wall.agent.earlier gx-coder");
    assert!(!earlier.is_err(), "{}", earlier.text);
    rig.pump_until("the earlier page", |r| {
        r.agents.describe(&r.wall, "gx-coder").is_some_and(|d| {
            d.rows.len() == 3
                && !d.has_earlier
                && d.rows[0].summary.id == "ev-0"
                && d.rows[0].summary.status == "ok"
        })
    });
    let reads = rig.bus.requests_of("transcript");
    assert_eq!(reads.len(), 2);
    assert_eq!(
        reads[1].payload["until"], 500,
        "the bus's first_at, not the first add"
    );
    assert_eq!(reads[1].payload["session_token"], "tok-1");
    assert_eq!(
        reads[1].payload["tail"], true,
        "earlier pages scan back from `until`"
    );

    let show = rig
        .agents
        .run_verb(&mut rig.wall, "wall.agent.show gx-coder ev-0 full");
    assert!(!show.is_err(), "{}", show.text);
    let detail = rig
        .agents
        .describe(&rig.wall, "gx-coder")
        .and_then(|d| d.rows.into_iter().next()?.detail)
        .expect("ev-0 detail");
    assert!(detail.body.contains("17 passed"), "{detail:?}");
    assert!(!rig
        .agents
        .run_verb(&mut rig.wall, "wall.agent.collapse gx-coder all")
        .is_err());

    rig.agents.set_live_terminal_meta(
        "gx-coder",
        LiveTerminalMeta {
            scrollback_rows: 200,
            view: 0,
            cursor_row: 5,
            alt_screen: false,
            pwd: "/home/user/work".to_string(),
            title: "claude".to_string(),
        },
    );
    rig.pump();
    let _ = rig.wall.drain_effects();
    let jump = rig
        .agents
        .run_verb(&mut rig.wall, "wall.agent.jump gx-coder ev-live");
    assert!(jump.text.contains("jumped to ev-live"), "{}", jump.text);
    let effects = rig.wall.drain_effects();
    assert!(
        effects.iter().any(|e| matches!(
            e,
            WallEffect::ScrollTerminal { id, lines, .. } if id == "gx-coder" && *lines > 0
        )),
        "{effects:?}"
    );
    let live = rig
        .agents
        .run_verb(&mut rig.wall, "wall.agent.jump gx-coder live");
    assert!(live.text.contains("scrolled to live"));
    assert!(rig
        .wall
        .drain_effects()
        .iter()
        .any(|e| matches!(e, WallEffect::ScrollTerminalLive { id } if id == "gx-coder")));

    // The stream ends when the agent does: the view says so.
    rig.bus.stream_send(
        "sess-coder-1",
        &TranscriptStreamFrame::End(agent_wire::TranscriptStreamEnd {
            reason: "ended".into(),
        }),
    );
    rig.pump_until("the follow to end", |r| {
        r.agents
            .describe(&r.wall, "gx-coder")
            .is_some_and(|d| !d.following)
    });
}

#[test]
fn note_terminal_scrolled_accumulates_primary_rows_only() {
    let mut wall = Wall::in_memory(RulesOptions::default());
    wall.terminal_appeared(TerminalAppeared::new("t1", 80, 24));
    let _ = wall.drain_effects();
    let mut agents = WallAgents::with_options(WallAgentsOptions::default(), Arc::new(|| {}));

    agents.note_terminal_scrolled("t1", 18, false, false, false);
    agents.note_terminal_scrolled("t1", 5, true, false, false); // resize: ignored
    agents.note_terminal_scrolled("t1", 7, false, true, false); // scroll region: ignored
    agents.note_terminal_scrolled("t1", 9, false, false, true); // alt screen: ignored
    agents.note_terminal_scrolled("t1", 12, false, false, false);

    assert_eq!(
        agents.live_meta.get("t1").map(|m| m.scrollback_rows),
        Some(30)
    );
}

#[test]
fn live_osc_title_overrides_stale_termd_status_title_and_rebinds_open_view() {
    let mut hv = host_view("laptop-2", Vec::new());
    hv.sessions = vec![SessionRow {
        session_id: "sess-coder-1".into(),
        harness: "claude".into(),
        size: 128,
        mtime: "2026-11-26T18:30:00Z".into(),
        cwd: "/work/coder".into(),
        title: "Coder session".into(),
        status: "processing".into(),
        agent: "coder".into(),
        ..SessionRow::default()
    }];
    let mut rig = Rig::new("laptop-2", view_of("laptop-2", vec![hv]), HostFilter::All);
    rig.wall
        .terminal_appeared(TerminalAppeared::new("t1", 80, 24).with_title("user@laptop-2:~"));
    let _ = rig.wall.drain_effects();
    let status = |rows: u64| {
        serde_json::json!({
            "daemon": { "ns": "probe", "pid": 1 },
            "terminals": [{
                "id": "t1", "cols": 80, "rows": 24, "title": "user@laptop-2:~",
                "cwd": "/home/user", "pwd": "/home/user", "scrollback_rows": rows
            }]
        })
    };
    let _ = rig.wall.on_termd_status(status(0), 1_000);
    // With zero Agent Views open, termd status sync must not trigger a redraw.
    assert!(!rig.pump());
    let _ = rig.wall.on_termd_status(status(5), 2_000);
    assert!(
        !rig.pump(),
        "background termd status updates with zero open Agent Views must not redraw"
    );

    // Open the view while the title is the shell's: no session pairs.
    let _ = rig.agents.run_verb(&mut rig.wall, "wall.agent t1 open");
    rig.pump_until("the session list", |r| {
        !r.agents.views().sessions().is_empty()
    });
    assert_eq!(rig.agents.views().resolved_session_of("t1"), None);

    // A live OSC title `gx-coder` overrides termd's stale title and rebinds at once.
    rig.wall.terminal_title("t1", "gx-coder");
    rig.agents.set_live_terminal_meta(
        "t1",
        LiveTerminalMeta {
            title: "gx-coder".to_string(),
            pwd: "/home/user".to_string(),
            ..LiveTerminalMeta::default()
        },
    );
    assert!(rig.pump(), "the rebind asks for one redraw");
    assert_eq!(
        rig.agents.views().resolved_session_of("t1"),
        Some("sess-coder-1")
    );
}

/// Closing the last Agent View drops `Slice::Sessions` while keeping `Slice::Agents`: later
/// session-only events and status events read `agents` only.
#[test]
fn sessions_slice_drops_when_agent_view_closes() {
    let mut rig = Rig::new("mac-dev", coder_view(true), HostFilter::All);
    rig.wall
        .terminal_appeared(TerminalAppeared::new("gx-coder", 80, 24).with_title("claude"));
    let _ = rig.wall.drain_effects();
    rig.bus
        .set_transcript("sess-coder-1", Ok(page(Vec::new(), 0)));
    rig.open_sidebar();
    rig.wait_fleet();

    assert!(!rig
        .agents
        .run_verb(&mut rig.wall, "wall.agent gx-coder open")
        .is_err());
    rig.pump_until("the session list", |r| {
        !r.agents.views().sessions().is_empty()
    });
    assert!(rig
        .bus
        .requests_of("view")
        .iter()
        .any(|r| r.payload["only"].to_string().contains("sessions")));

    assert!(!rig
        .agents
        .run_verb(&mut rig.wall, "wall.agent gx-coder close")
        .is_err());
    // One pump hands the worker the new demand; it handles demand before any bus note, so the
    // events below meet a model that no longer wants sessions.
    rig.pump();
    // Settled only once the worker has taken that demand (before, a 0 here is the open's).
    let seq = rig.agents.control.0.lock().unwrap().demand_seq;
    rig.wait_feed("the close's demand taken, reads settled", |st| {
        st.handled_demand_seq == seq && st.in_flight_reads == 0
    });
    let before = rig.bus.requests_of("view").len();

    rig.bus.push_event(KindedEvent::Session(SessionEvent {
        host: "mac-dev".into(),
        harness: "claude".into(),
        session_id: "sess-untracked-9".into(),
        event: "SessionStart".into(),
        status: "processing".into(),
        ..SessionEvent::default()
    }));
    rig.bus.push_event(KindedEvent::Status(StatusEvent {
        host: "mac-dev".into(),
        agent: "coder".into(),
        status: "idle".into(),
        event: "Stop".into(),
        session_id: "sess-coder-1".into(),
        ..StatusEvent::default()
    }));
    let after = rig.bus.wait_requests("a read after the events", |reqs| {
        reqs.iter().filter(|r| r.rpc == "view").count() > before
    });
    for r in after.iter().filter(|r| r.rpc == "view").skip(before) {
        let only = r.payload["only"].to_string();
        assert!(
            only.contains("agents") && !only.contains("sessions"),
            "after the view closed, events read `agents` only: {only}"
        );
    }
}

fn open_following(rig: &mut Rig) {
    rig.wall
        .terminal_appeared(TerminalAppeared::new("gx-coder", 80, 24).with_title("claude"));
    let _ = rig.wall.drain_effects();
    rig.bus
        .set_transcript("sess-coder-1", Ok(page(Vec::new(), 0)));
    assert!(!rig
        .agents
        .run_verb(&mut rig.wall, "wall.agent gx-coder open")
        .is_err());
    rig.pump_until("following", |r| {
        r.agents
            .describe(&r.wall, "gx-coder")
            .is_some_and(|d| d.following)
    });
}

fn session_frame(token: &str) -> TranscriptStreamFrame {
    TranscriptStreamFrame::Session(agent_wire::TranscriptStreamSession {
        session: TranscriptSession {
            session_id: "sess-coder-1".into(),
            harness: "claude".into(),
            ..TranscriptSession::default()
        },
        session_token: token.into(),
        scrubbed: true,
        ..agent_wire::TranscriptStreamSession::default()
    })
}

/// A bare EOF resumes exactly after the last event seen, with the session's token; a resumed
/// stream that drops again having delivered no event (only its session frame) ends the follow
/// instead of redialing forever.
#[test]
fn a_dropped_stream_resumes_at_the_last_event_once_per_progress() {
    let mut rig = Rig::new("mac-dev", coder_view(true), HostFilter::All);
    open_following(&mut rig);
    rig.bus.wait_stream("sess-coder-1");
    rig.bus.stream_send("sess-coder-1", &session_frame("tok-1"));
    rig.bus.stream_send(
        "sess-coder-1",
        &TranscriptStreamFrame::Event(event_map(serde_json::json!({"op":"add","id":"ev-a",
            "seq":5,"at":950,"line":12,"ts":"2026-11-26T18:00:05Z","turn":{"id":"t1","index":1},
            "kind":"say","say":{"text":"before the drop","final":true}}))),
    );
    rig.pump_until("the event", |r| {
        r.agents
            .describe(&r.wall, "gx-coder")
            .is_some_and(|d| d.rows.iter().any(|row| row.summary.id == "ev-a"))
    });
    // Neither a provisional reply (sent again after a resume) nor an update carrying an earlier
    // line's position moves the resume cursor.
    rig.bus.stream_send(
        "sess-coder-1",
        &TranscriptStreamFrame::Event(event_map(serde_json::json!({"op":"add","id":"ev-prov",
            "seq":0,"at":990,"line":13,"ts":"2026-11-26T18:00:06Z","turn":{"id":"t1","index":1},
            "kind":"say","say":{"text":"done (provisional)","final":true,"provisional":true}}))),
    );
    rig.bus.stream_send(
        "sess-coder-1",
        &TranscriptStreamFrame::Event(event_map(serde_json::json!({"op":"update","id":"ev-a",
            "seq":1,"at":900,"line":11,"ts":"2026-11-26T18:00:04Z","turn":{"id":"t1","index":1},
            "kind":"say","say":{"text":"before the drop, edited","final":true}}))),
    );
    rig.pump_until("the provisional reply", |r| {
        r.agents
            .describe(&r.wall, "gx-coder")
            .is_some_and(|d| d.rows.iter().any(|row| row.summary.id == "ev-prov"))
    });
    let first = rig.bus.dials()[0].start.clone();
    assert_eq!(
        first["session_token"].as_str(),
        Some("tok-1"),
        "the follow carries the page's token: {first}"
    );

    // Bare EOF: one resume at (950, 5) with the token.
    rig.bus.stream_close("sess-coder-1");
    rig.bus.wait_dials(2);
    let resume = rig.bus.dials()[1].start.clone();
    assert_eq!(
        (
            resume["from"].as_i64(),
            resume["from_seq"].as_i64(),
            resume["session_token"].as_str()
        ),
        (Some(950), Some(5), Some("tok-1")),
        "{resume}"
    );

    // The resumed stream says only who it is, then drops: no third dial; the follow ends.
    rig.bus.wait_stream("sess-coder-1");
    rig.bus.stream_send("sess-coder-1", &session_frame("tok-1"));
    rig.bus.stream_close("sess-coder-1");
    rig.pump_until("the follow to end", |r| {
        r.agents
            .describe(&r.wall, "gx-coder")
            .is_some_and(|d| !d.following)
    });
    assert_eq!(
        rig.bus.dials().len(),
        2,
        "no redial after a drop with no events"
    );
}

/// Closing an Agent View while its stream's dial hangs (the bus never answers) stops the
/// follower at once: the worker, which drops it, keeps working.
#[test]
fn closing_a_view_during_a_hung_dial_does_not_stall_the_worker() {
    let mut rig = Rig::new("mac-dev", coder_view(true), HostFilter::All);
    rig.bus.mute_dials(true);
    open_following(&mut rig);
    rig.bus.wait_dials(1);
    let handled = rig.agents.feed_state.lock().unwrap().handled_commands;
    assert!(!rig
        .agents
        .run_verb(&mut rig.wall, "wall.agent gx-coder close")
        .is_err());
    rig.pump();
    rig.wait_feed("the unfollow handled", |st| st.handled_commands > handled);
    // And the worker still answers: a later command goes through.
    let handled = rig.agents.feed_state.lock().unwrap().handled_commands;
    rig.agents.set_host_filter(HostFilter::LocalOnly);
    rig.wait_feed("the next command handled", |st| {
        st.handled_commands > handled
    });
    assert!(rig.agents.followers.lock().unwrap().is_empty());
}

/// The bus replacing the transcript under a live follow (`session_changed`): the view drops the
/// old one and reads the new one's tail, then follows that.
#[test]
fn a_session_changed_stream_reads_the_new_transcript_from_its_tail() {
    let mut rig = Rig::new("mac-dev", coder_view(true), HostFilter::All);
    rig.wall
        .terminal_appeared(TerminalAppeared::new("gx-coder", 80, 24).with_title("claude"));
    let _ = rig.wall.drain_effects();
    let say = |id: &str, at: i64, text: &str| {
        serde_json::json!({"op":"add","id":id,"seq":0,"at":at,"line":1,
            "ts":"2026-11-26T18:00:00Z","turn":{"id":"t1","index":1},
            "kind":"say","say":{"text":text,"final":true}})
    };
    rig.bus.set_transcript(
        "sess-coder-1",
        Ok(page(vec![say("ev-old", 100, "old file")], 200)),
    );
    rig.bus.set_transcript(
        "sess-coder-1",
        Ok(page(vec![say("ev-new", 40, "new file")], 80)),
    );
    assert!(!rig
        .agents
        .run_verb(&mut rig.wall, "wall.agent gx-coder open")
        .is_err());
    rig.pump_until("the old transcript", |r| {
        r.agents
            .describe(&r.wall, "gx-coder")
            .is_some_and(|d| d.following && d.rows.iter().any(|row| row.summary.id == "ev-old"))
    });
    rig.bus.wait_stream("sess-coder-1");
    rig.bus.stream_send(
        "sess-coder-1",
        &TranscriptStreamFrame::SessionChanged(agent_wire::TranscriptStreamSessionChanged {
            session_token: "tok-2".into(),
            ..agent_wire::TranscriptStreamSessionChanged::default()
        }),
    );
    rig.pump_until("the new transcript", |r| {
        r.agents
            .describe(&r.wall, "gx-coder")
            .is_some_and(|d| d.rows.len() == 1 && d.rows[0].summary.id == "ev-new" && d.following)
    });
    let reads = rig.bus.requests_of("transcript");
    assert_eq!(reads.len(), 2);
    assert_eq!(reads[1].payload["tail"], true);
    assert!(
        reads[1]
            .payload
            .get("session_token")
            .is_none_or(|t| t == ""),
        "a fresh tail read: {}",
        reads[1].payload
    );
    rig.bus.wait_dials(2);
}
