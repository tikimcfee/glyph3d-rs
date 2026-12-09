//! Window visibility: hidden walls stop pixel-only feeds; restore reads once, fresh; actions and
//! one-shot `wall.bus` still work while hidden; Agent Views defer their reads.

use agent_manager_core::SessionRow;
use agent_wire::{TranscriptResponse, TranscriptSession, TranscriptStreamFrame};

use super::*;

fn fresh_reads(rig: &Rig) -> usize {
    rig.bus
        .requests_of("view")
        .iter()
        .filter(|r| r.payload["fresh"] == serde_json::json!(true))
        .count()
}

/// Hiding stops the feed (no subscription, no read, nothing for a selection made while hidden);
/// showing again reads once, fresh, and redundant shows read nothing more.
#[test]
fn hiding_stops_the_feed_and_showing_reads_once_fresh() {
    let mut rig = Rig::new("laptop-2", rich_action_test_view(), HostFilter::All);
    assert!(!rig.wall.run("wall.fleet.open tasks hub-t8").is_err());
    rig.pump_until("work", |r| {
        r.wall.fleet_work().is_some_and(|w| w.known && !w.stale)
    });
    rig.bus.wait_subscribers(1);

    rig.agents.set_visible(false);
    rig.wait_idle();
    rig.pump_until("stale work", |r| {
        r.wall.fleet_work().is_some_and(|w| w.stale)
    });
    assert_eq!(rig.agents.last_selected_item, None);
    let asked = rig.bus.requests().len();
    assert!(!rig.wall.run("wall.fleet.open tasks hub-t-open").is_err());
    for _ in 0..3 {
        rig.agents.set_visible(false);
        rig.pump();
    }
    assert!(rig.agents.is_idle());
    assert_eq!(
        rig.bus.requests().len(),
        asked,
        "a hidden wall asks nothing"
    );

    let fresh_before = fresh_reads(&rig);
    rig.agents.set_visible(true);
    rig.pump_until("fresh work after showing", |r| {
        r.wall.fleet_work().is_some_and(|w| !w.stale)
    });
    rig.wait_feed("reads settled", |st| st.in_flight_reads == 0);
    let fresh_after = fresh_reads(&rig);
    assert!(fresh_after > fresh_before, "showing reads fresh");
    let asked = rig.bus.requests_of("view").len();
    for _ in 0..3 {
        rig.agents.set_visible(true);
        rig.pump();
    }
    rig.wait_feed("reads settled", |st| st.in_flight_reads == 0);
    assert_eq!(
        rig.bus.requests_of("view").len(),
        asked,
        "redundant shows read nothing"
    );
}

/// Rapid hide/show while a read is in flight never stacks reads or subscriptions; closing the
/// Fleet panel while hidden keeps the wall idle when shown again.
#[test]
fn visibility_flapping_never_stacks_and_a_panel_closed_while_hidden_stays_idle() {
    let mut rig = Rig::new("laptop-2", rich_action_test_view(), HostFilter::All);
    rig.bus.hold_replies(true);
    assert!(!rig.wall.run("wall.fleet.open tasks").is_err());
    rig.pump();
    rig.wait_feed("the read in flight", |st| st.in_flight_reads > 0);
    for _ in 0..3 {
        rig.agents.set_visible(false);
        rig.pump();
        rig.agents.set_visible(true);
        rig.pump();
    }
    rig.bus.hold_replies(false);
    rig.bus.release();
    rig.pump_until("work", |r| r.wall.fleet_work().is_some_and(|w| !w.stale));
    assert!(rig.bus.subscriber_count() <= 1, "never two subscriptions");

    rig.agents.set_visible(false);
    rig.wait_idle();
    assert!(!rig.wall.run("wall.fleet.close").is_err());
    let asked = rig.bus.requests().len();
    rig.agents.set_visible(true);
    for _ in 0..3 {
        rig.pump();
    }
    assert!(rig.agents.is_idle());
    assert_eq!(rig.bus.requests().len(), asked);
    assert!(rig.bus.subscriber_count() <= 1, "no new subscription");
}

/// While hidden, a `wallctl` fleet action still runs (one read of what it needs, then the
/// action) and answers its real outcome; past `wall.bus`/`wall.attach` don't keep the feed
/// alive; a `wall.bus` while hidden reads agents once, then the feed lapses.
#[test]
fn a_hidden_wall_still_runs_wallctl_actions_and_one_shot_bus_reads() {
    let mut rig = Rig::new("laptop-2", rich_action_test_view(), HostFilter::All);
    rig.bus.set_reply(
        "tasks",
        Ok(serde_json::json!({"reply":"item","data":{"id":"hub-t-open"}})),
    );
    assert!(!rig.wall.run("wall.fleet.open tasks").is_err());
    rig.pump_until("work", |r| r.wall.fleet_work().is_some_and(|w| w.known));
    rig.agents.set_visible(false);
    rig.wait_idle();

    let reply = rig
        .agents
        .run_control_verb_blocking(&mut rig.wall, "wall.task.claim hub-t-open");
    assert!(!reply.is_err(), "{}", reply.text);
    let claims = rig.bus.requests_of("tasks");
    assert_eq!(claims.len(), 1, "{claims:?}");
    assert_eq!(claims[0].target, "tasks");
    rig.wait_idle();

    // Past `wall.bus` / `wall.attach` from while visible don't pin the feed once hidden.
    rig.agents.set_visible(true);
    rig.pump();
    let _ = rig.agents.run_verb(&mut rig.wall, "wall.bus");
    let _ = rig
        .agents
        .run_verb(&mut rig.wall, "wall.attach worker@host-a");
    rig.agents.set_visible(false);
    rig.wait_idle();

    // A `wall.bus` while hidden: one agents-only read, then idle again.
    let asked = rig.bus.requests_of("view").len();
    let _ = rig
        .agents
        .run_control_verb_blocking(&mut rig.wall, "wall.bus");
    // The answer lapses the one-shot request on the pump that sees it; the feed then goes idle.
    rig.pump_until("the one-shot request to lapse", |r| {
        r.bus.requests_of("view").len() > asked && !r.agents.bus_requested
    });
    rig.wait_idle();
    for r in rig.bus.requests_of("view").iter().skip(asked) {
        let only = r.payload["only"].to_string();
        assert!(
            !only.contains("tasks") && !only.contains("decisions"),
            "a hidden wall.bus reads no pixel-only slices: {only}; asked={asked}; all: {:?}",
            rig.bus
                .requests()
                .iter()
                .map(|r| format!(
                    "{} {} fresh={}",
                    r.rpc, r.payload["only"], r.payload["fresh"]
                ))
                .collect::<Vec<_>>()
        );
    }
}

fn coder_view() -> View {
    let mut coder = agent_row("coder", "processing");
    coder.session_id = "sess-coder-1".into();
    let mut hv = host_view("mac-dev", vec![coder]);
    hv.sessions = vec![SessionRow {
        session_id: "sess-coder-1".into(),
        harness: "claude".into(),
        size: 10,
        mtime: "2026-11-26T18:00:00Z".into(),
        status: "processing".into(),
        agent: "coder".into(),
        ..SessionRow::default()
    }];
    view_of("mac-dev", vec![hv])
}

fn coder_page() -> TranscriptResponse {
    TranscriptResponse {
        agent: "coder".into(),
        session: TranscriptSession {
            session_id: "sess-coder-1".into(),
            harness: "claude".into(),
            ..TranscriptSession::default()
        },
        events: vec![
            serde_json::json!({"op":"add","id":"ev-1","seq":1,"at":0,"line":1,
            "ts":"2026-11-26T18:00:00Z","turn":{"id":"t1","index":1},"kind":"prompt",
            "prompt":{"origin":"human","text":"hello"}}),
        ],
        size: 10,
        scrubbed: true,
        ..TranscriptResponse::default()
    }
}

/// An Agent View opened while hidden defers its read (no transcript request while hidden) and
/// reads and follows on restore; one opened and closed while hidden reads nothing on restore.
#[test]
fn an_agent_view_opened_while_hidden_reads_on_restore() {
    let mut rig = Rig::new("mac-dev", coder_view(), HostFilter::All);
    rig.bus.set_transcript("sess-coder-1", Ok(coder_page()));
    rig.wall
        .terminal_appeared(TerminalAppeared::new("gx-coder", 80, 24).with_title("claude"));
    let _ = rig.wall.drain_effects();
    // Open and close once while visible so the views have their session list.
    assert!(!rig
        .agents
        .run_verb(&mut rig.wall, "wall.agent gx-coder open")
        .is_err());
    rig.pump_until("the view", |r| {
        r.agents
            .describe(&r.wall, "gx-coder")
            .is_some_and(|d| d.rows.len() == 1)
    });
    assert!(!rig
        .agents
        .run_verb(&mut rig.wall, "wall.agent gx-coder close")
        .is_err());
    rig.pump();

    rig.agents.set_visible(false);
    rig.wait_idle();
    let reads = rig.bus.requests_of("transcript").len();
    assert!(!rig
        .agents
        .run_verb(&mut rig.wall, "wall.agent gx-coder open")
        .is_err());
    for _ in 0..3 {
        rig.pump();
    }
    assert!(rig.agents.is_idle());
    assert_eq!(
        rig.bus.requests_of("transcript").len(),
        reads,
        "no read while hidden"
    );

    rig.agents.set_visible(true);
    rig.pump_until("the deferred read and follow", |r| {
        r.bus.requests_of("transcript").len() > reads
            && r.agents
                .describe(&r.wall, "gx-coder")
                .is_some_and(|d| d.following && d.rows.len() == 1)
    });

    // Opened and closed while hidden: nothing to read on restore.
    rig.agents.set_visible(false);
    rig.wait_idle();
    assert!(!rig
        .agents
        .run_verb(&mut rig.wall, "wall.agent gx-coder close")
        .is_err());
    assert!(!rig
        .agents
        .run_verb(&mut rig.wall, "wall.agent gx-coder open")
        .is_err());
    assert!(!rig
        .agents
        .run_verb(&mut rig.wall, "wall.agent gx-coder close")
        .is_err());
    let reads = rig.bus.requests_of("transcript").len();
    rig.agents.set_visible(true);
    for _ in 0..3 {
        rig.pump();
    }
    rig.wait_feed("reads settled", |st| st.in_flight_reads == 0);
    assert_eq!(rig.bus.requests_of("transcript").len(), reads);
}

/// A live follow stopped while the window stays visible (`want_sessions` dropping and coming
/// back without a hide, with and without the Sessions tab holding the slice) restarts and
/// delivers new events, though the view still counts itself following.
#[test]
fn a_live_follow_restarts_when_sessions_are_wanted_again_while_visible() {
    let mut rig = Rig::new("mac-dev", coder_view(), HostFilter::All);
    rig.bus.set_transcript("sess-coder-1", Ok(coder_page()));
    rig.wall
        .terminal_appeared(TerminalAppeared::new("gx-coder", 80, 24).with_title("claude"));
    let _ = rig.wall.drain_effects();
    rig.open_sidebar();
    assert!(!rig
        .agents
        .run_verb(&mut rig.wall, "wall.agent gx-coder open")
        .is_err());
    rig.pump_until("following", |r| {
        r.agents
            .describe(&r.wall, "gx-coder")
            .is_some_and(|d| d.following)
    });
    rig.bus.wait_dials(1);

    for (round, sessions_tab) in [(2usize, false), (3usize, true)] {
        if sessions_tab {
            assert!(!rig.wall.run("wall.fleet.open sessions").is_err());
            rig.pump();
            rig.wait_feed("the sessions slice", |st| {
                st.loaded_slices
                    .contains(&agent_manager_core::Slice::Sessions)
            });
        }
        let dials = rig.bus.dials().len();
        let vis_gen = rig.agents.visible_gen;
        {
            let (lock, cvar) = &*rig.agents.control;
            lock.lock().unwrap().want_sessions = false;
            cvar.notify_one();
        }
        let deadline = std::time::Instant::now() + crate::fake_bus::CEILING;
        while !rig.agents.followers.lock().unwrap().is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "followers never stopped"
            );
            std::thread::yield_now();
        }
        // The next pump wants sessions again, still visible.
        rig.pump();
        assert_eq!(rig.agents.visible_gen, vis_gen);
        // The view re-follows on the window thread when the fresh session list arrives.
        rig.pump_until("a new dial", |r| r.bus.dials().len() > dials);
        let id = format!("ev-{round}");
        rig.bus.stream_send(
            "sess-coder-1",
            &TranscriptStreamFrame::Event(
                serde_json::json!({"op":"add","id":id,"seq":round,"at":100 * round,
                    "line":round,"ts":"2026-11-26T18:00:01Z",
                    "turn":{"id":format!("t{round}"),"index":round},"kind":"prompt",
                    "prompt":{"origin":"human","text":format!("after restart {round}")}})
                .as_object()
                .cloned()
                .unwrap(),
            ),
        );
        rig.pump_until(&format!("event {id}"), |r| {
            r.agents
                .describe(&r.wall, "gx-coder")
                .is_some_and(|d| d.rows.iter().any(|row| row.summary.id == id))
        });
    }
}
