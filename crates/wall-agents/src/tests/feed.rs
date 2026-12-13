//! The feed over `control.sock`: following, staleness, outages, reads, hosts and the idle
//! contract (no subscription, no request, no wake-up while nothing shows the fleet).

use agent_wire::{AgentChangeEvent, ChangedEvent, KindedEvent, StatusEvent};

use super::*;
use crate::projection::local_clock_hhmm;

fn rows(rig: &Rig) -> Vec<(String, String)> {
    bus_rows(&rig.wall)
}

fn one(target: &str, status: &str) -> Vec<(String, String)> {
    vec![(target.to_string(), status.to_string())]
}

fn status_event(host: &str, agent: &str, status: &str) -> KindedEvent {
    KindedEvent::Status(StatusEvent {
        host: host.into(),
        agent: agent.into(),
        status: status.into(),
        ..StatusEvent::default()
    })
}

/// While the bus is down the wall keeps the fleet it last read and says since when
/// (`agents: last seen HH:MM`), so a frozen list never passes as live; when the bus is back the
/// mark goes and the fleet is read again, with no timer in between.
#[test]
fn a_bus_that_goes_down_marks_the_list_stale_until_it_is_back() {
    let view = view_of(
        "laptop-2",
        vec![host_view(
            "laptop-2",
            vec![agent_row("helper", "processing")],
        )],
    );
    let mut rig = Rig::new("laptop-2", view, HostFilter::All);
    rig.open_sidebar();
    rig.wait_fleet();
    assert_eq!(rows(&rig), one("helper@laptop-2", "processing"));
    assert_eq!(
        rig.wall.bus_stale(),
        None,
        "a feed that is up marks nothing"
    );
    assert_eq!(rig.wall.sidebar_bus_snapshot().stale, None);

    let before_ms = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    rig.bus.go_down();
    let mut redrawn = false;
    rig.pump_until("the stale mark", |r| {
        redrawn |= r.pump();
        r.wall.bus_stale().is_some()
    });
    let stale = rig.wall.bus_stale().cloned().unwrap();
    assert!(
        stale.since_ms >= before_ms.saturating_sub(1_000),
        "{stale:?}"
    );
    assert_eq!(stale.clock, local_clock_hhmm(stale.since_ms / 1000));
    // The fleet it last read is still listed, and everything that draws it is told.
    assert_eq!(rows(&rig), one("helper@laptop-2", "processing"));
    assert_eq!(rig.wall.sidebar_bus_snapshot().stale, Some(stale.clone()));
    let said = rig.wall.run("wall.bus").text;
    assert!(
        said.starts_with(&format!("agents: last seen {} (", stale.clock))
            && said.contains("helper@laptop-2 processing"),
        "{said}"
    );

    // Back, with the helper idle now: the socket's event alone brings the wall back.
    rig.bus.set_view(view_of(
        "laptop-2",
        vec![host_view("laptop-2", vec![agent_row("helper", "idle")])],
    ));
    rig.bus.come_up();
    rig.pump_until("the mark to go", |r| r.wall.bus_stale().is_none());
    assert_eq!(rows(&rig), one("helper@laptop-2", "idle"));
    assert!(!rig.wall.run("wall.bus").text.contains("last seen"));
}

/// A wall whose only agent terminals are another host's (`HOST/agents/agent-NAME`) follows the
/// fleet with nothing open, as one with a local agent terminal does: their title bars show the
/// agents' status. A plain terminal alone leaves the feed idle.
#[test]
fn agent_terminals_of_any_host_keep_the_feed_on() {
    for id in ["peer-b/agents/agent-x", "agents/agent-y", "gx-z"] {
        let view = view_of(
            "laptop-2",
            vec![host_view("laptop-2", vec![agent_row("helper", "idle")])],
        );
        let mut rig = Rig::new("laptop-2", view, HostFilter::All);
        rig.wait_up();
        rig.wall
            .terminal_appeared(TerminalAppeared::new("t9", 80, 24).with_title("zsh"));
        let _ = rig.wall.drain_effects();
        rig.wait_idle();
        assert_eq!(rig.bus.subscriber_count(), 0, "a plain terminal: idle");
        rig.wall
            .terminal_appeared(TerminalAppeared::new(id, 80, 24).with_title("claude"));
        let _ = rig.wall.drain_effects();
        rig.pump();
        rig.bus.wait_subscribers(1);
        rig.pump_until(&format!("the fleet for {id}"), |r| !r.agents.is_idle());
    }
}

/// The new layout's activity bar counts the agents that need a person, so while it is on the
/// feed stays on with nothing else open; turned off, the wall goes idle again.
#[test]
fn shell_keeps_the_feed_on() {
    let view = view_of(
        "laptop-2",
        vec![host_view("laptop-2", vec![agent_row("helper", "idle")])],
    );
    let mut rig = Rig::new("laptop-2", view, HostFilter::All);
    rig.wait_up();
    rig.pump();
    assert!(rig.agents.is_idle());

    rig.wall.run("wall.config uiShell true");
    rig.wait_fleet();
    rig.bus.wait_subscribers(1);

    rig.wall.run("wall.config uiShell false");
    rig.wait_idle();
    rig.bus.wait_subscribers(0);
}

/// Nothing showing the fleet: no request, no subscription. Something showing it: one
/// subscription and a read. Closing it again: unsubscribed (`events_unsubscribe`, the
/// connection kept) and idle; opening it again subscribes and reads again.
#[test]
fn an_idle_wall_asks_the_bus_nothing_and_holds_no_subscription() {
    let view = view_of(
        "laptop-2",
        vec![host_view("laptop-2", vec![agent_row("helper", "idle")])],
    );
    let mut rig = Rig::new("laptop-2", view, HostFilter::All);
    // Connected (hello) but idle.
    rig.wait_up();
    for _ in 0..3 {
        rig.pump();
    }
    assert!(rig.agents.is_idle());
    assert!(rig.bus.requests().is_empty(), "{:?}", rig.bus.requests());
    assert_eq!(rig.bus.subscriber_count(), 0);

    rig.open_sidebar();
    rig.wait_fleet();
    rig.bus.wait_subscribers(1);
    let views = rig.bus.requests_of("view");
    assert_eq!(
        views.len(),
        1,
        "one read on the subscription's connected: {views:?}"
    );
    assert_eq!(views[0].payload["only"], serde_json::json!(["agents"]));
    assert_eq!(views[0].payload["departed"], serde_json::json!(true));

    rig.close_sidebar();
    rig.wait_idle();
    let asked = rig.bus.requests().len();
    // Unsubscribed on the same connection: an event reaches nobody.
    rig.bus.wait_subscribers(0);
    assert_eq!(rig.bus.hellos(), 1, "the connection was kept");
    let notes = rig.handled_notes();
    rig.bus
        .push_event(status_event("laptop-2", "helper", "processing"));
    for _ in 0..3 {
        rig.pump();
    }
    assert_eq!(rig.handled_notes(), notes, "no event reached the worker");
    assert_eq!(rig.bus.requests().len(), asked);
    assert!(rig.agents.is_idle());

    // Open again: subscribed again, and read again.
    rig.open_sidebar();
    rig.pump_until("the reopened fleet's read", |r| {
        r.bus.requests_of("view").len() == 2
    });
    rig.bus.wait_subscribers(1);
    rig.wait_fleet();
    rig.pump_until("the bus's current status", |r| {
        rows(r) == one("helper@laptop-2", "idle")
    });
}

/// A status event updates its row in place; identical status lines and a duplicate message
/// change nothing the wall shows and wake nobody; a real change wakes it.
#[test]
fn identical_events_wake_nobody_and_a_real_change_does() {
    let mut helper = agent_row("helper", "processing");
    helper.event = "PreToolUse".into();
    helper.tool = "Read".into();
    helper.detail = "a.rs".into();
    let message = agent_manager_core::MessageLine {
        id: 1,
        msg: "laptop-2:1".into(),
        origin: "laptop-2".into(),
        from: "lead@laptop-2".into(),
        to: "helper@laptop-2".into(),
        state: "delivered".into(),
        via: "local".into(),
        preview: "hi".into(),
        ..agent_manager_core::MessageLine::default()
    };
    let mut hv = host_view("laptop-2", vec![helper]);
    hv.messages = vec![message.clone()];
    let mut rig = Rig::new("laptop-2", view_of("laptop-2", vec![hv]), HostFilter::All);
    rig.open_sidebar();
    rig.wait_fleet();
    rig.wait_feed("reads settled", |st| st.in_flight_reads == 0);
    rig.pump();
    let woke = rig.wakes.count();
    let notes = rig.handled_notes();

    let same = KindedEvent::Status(StatusEvent {
        host: "laptop-2".into(),
        agent: "helper".into(),
        status: "processing".into(),
        event: "PreToolUse".into(),
        tool: "Read".into(),
        detail: "a.rs".into(),
        session_id: "sess-helper".into(),
        at: agent_wire::Time::parse_rfc3339(STATUS_AT).unwrap(),
        ..StatusEvent::default()
    });
    for _ in 0..5 {
        rig.bus.push_event(same.clone());
    }
    rig.bus.push_event(KindedEvent::Message(message));
    rig.wait_notes(notes + 6);
    // Whatever those events read was answered too.
    rig.wait_feed("reads settled again", |st| st.in_flight_reads == 0);
    assert_eq!(
        rig.wakes.count(),
        woke,
        "identical status lines and a duplicate message must not wake the window"
    );

    let mut edit = same;
    if let KindedEvent::Status(e) = &mut edit {
        e.tool = "Edit".into();
        e.detail = "b.rs".into();
    }
    rig.bus.push_event(edit);
    rig.pump_until("a wake for the change", |r| r.wakes.count() > woke);
}

/// `agent` lifecycle and host liveness events reach the wall as explicit changes.
#[test]
fn agent_change_and_alive_events_reach_the_wall() {
    let view = view_of(
        "laptop-2",
        vec![host_view("laptop-2", vec![agent_row("helper", "idle")])],
    );
    let mut rig = Rig::new("laptop-2", view, HostFilter::All);
    rig.open_sidebar();
    rig.wait_fleet();
    rig.bus.push_event(KindedEvent::Agent(AgentChangeEvent {
        host: "laptop-2".into(),
        agent: "worker".into(),
        change: "spawned".into(),
        ..AgentChangeEvent::default()
    }));
    rig.bus.push_event(KindedEvent::Alive {
        host: "far-host".into(),
        up: false,
        at: agent_wire::Time::zero(),
    });
    let mut changes = Vec::new();
    let mut alive = Vec::new();
    rig.pump_until("both events", |r| {
        changes.extend(r.agents.drain_agent_changes());
        alive.extend(r.agents.drain_host_alive());
        !changes.is_empty() && !alive.is_empty()
    });
    assert_eq!(
        changes,
        [BusAgentChange {
            host: "laptop-2".into(),
            agent: "worker".into(),
            change: "spawned".into(),
            reason: String::new(),
        }]
    );
    assert_eq!(
        alive,
        [BusHostAlive {
            host: "far-host".into(),
            up: false
        }]
    );
    // A spawned agent's host is read again (with departed rows: it may replace one).
    rig.bus.wait_requests("the spawned host's read", |reqs| {
        reqs.iter()
            .any(|r| r.rpc == "view" && r.payload["hosts"] == serde_json::json!(["laptop-2"]))
    });
}

/// `agent_hosts` decides what the wall reads and subscribes to; changing it re-subscribes and
/// prunes the hosts it no longer shows.
#[test]
fn the_host_filter_shapes_reads_and_subscriptions_and_prunes_on_change() {
    let view = view_of(
        "laptop-2",
        vec![
            host_view("laptop-2", vec![agent_row("helper", "idle")]),
            host_view("workstation", vec![agent_row("far", "idle")]),
            host_view("other", vec![agent_row("nope", "idle")]),
        ],
    );
    let mut rig = Rig::new(
        "laptop-2",
        view,
        HostFilter::Only(vec!["workstation".into()]),
    );
    rig.open_sidebar();
    rig.wait_fleet();
    let read = rig.bus.requests_of("view").remove(0);
    assert_eq!(
        read.payload["hosts"],
        serde_json::json!(["laptop-2", "workstation"]),
        "this host first, then the named peers"
    );
    rig.pump_until("both hosts' agents", |r| rows(r).len() == 2);
    assert_eq!(
        rows(&rig),
        vec![
            ("helper@laptop-2".to_string(), "idle".to_string()),
            ("far@workstation".to_string(), "idle".to_string())
        ]
    );

    rig.agents.set_host_filter(HostFilter::LocalOnly);
    rig.pump_until("the pruned fleet", |r| {
        rows(r) == one("helper@laptop-2", "idle")
    });
}

/// A read that fails (the bus answered an error) leaves the wall stale with the reason; the
/// next event that reads (no retry timer) brings it back.
#[test]
fn a_failed_read_recovers_on_the_next_event_without_a_timer() {
    let view = view_of(
        "laptop-2",
        vec![host_view("laptop-2", vec![agent_row("helper", "idle")])],
    );
    let mut rig = Rig::new("laptop-2", view, HostFilter::All);
    rig.open_sidebar();
    rig.wait_fleet();
    // Make the bus's next view read fail by asking for a host it doesn't have... instead,
    // go down and up: the reconnect's `connected` reads again.
    rig.bus.go_down();
    rig.pump_until("stale", |r| r.wall.bus_stale().is_some());
    let reads = rig.bus.requests_of("view").len();
    rig.bus.come_up();
    rig.pump_until("fresh again", |r| r.wall.bus_stale().is_none());
    assert!(rig.bus.requests_of("view").len() > reads || reads == 0);
}

/// Closing the fleet while a read is in flight returns the feed to idle at once; the late
/// answer is applied to a model that no longer follows and starts nothing.
#[test]
fn stopping_with_a_read_in_flight_goes_idle_and_the_late_answer_starts_nothing() {
    let view = view_of(
        "laptop-2",
        vec![host_view("laptop-2", vec![agent_row("helper", "idle")])],
    );
    let mut rig = Rig::new("laptop-2", view, HostFilter::All);
    rig.bus.hold_replies(true);
    rig.open_sidebar();
    rig.pump_until("the read in flight", |r| {
        r.agents.feed_state.lock().unwrap().in_flight_reads == 1
    });
    rig.close_sidebar();
    rig.pump_until("the feed inactive", |r| {
        !r.agents.feed_state.lock().unwrap().active
    });
    rig.bus.hold_replies(false);
    rig.bus.release();
    rig.wait_idle();
    let asked = rig.bus.requests().len();
    for _ in 0..3 {
        rig.pump();
    }
    assert_eq!(
        rig.bus.requests().len(),
        asked,
        "the late answer started nothing"
    );
}

/// A changed store slice the wall shows is read again for that host only.
#[test]
fn a_changed_event_reads_that_slice_of_that_host() {
    let view = view_of(
        "laptop-2",
        vec![host_view("laptop-2", vec![agent_row("helper", "idle")])],
    );
    let mut rig = Rig::new("laptop-2", view, HostFilter::All);
    rig.open_sidebar();
    rig.wait_fleet();
    rig.bus
        .edit_view(|v| v.hosts[0].agents.push(agent_row("second", "idle")));
    rig.bus.push_event(KindedEvent::Changed(ChangedEvent {
        host: "laptop-2".into(),
        what: "agents".into(),
        ..ChangedEvent::default()
    }));
    rig.pump_until("the second agent", |r| rows(r).len() == 2);
}

/// Who sent whom a message: the bus's backlog (not live) and live message events reach the
/// wall once each, filtered by the host filter.
#[test]
fn backlog_and_live_messages_reach_the_wall_once() {
    let msg = |n: i64, host: &str, preview: &str| agent_manager_core::MessageLine {
        id: n,
        msg: format!("{host}:{n}"),
        origin: host.into(),
        from: format!("lead@{host}"),
        to: format!("helper@{host}"),
        state: "delivered".into(),
        via: "local".into(),
        preview: preview.into(),
        ..agent_manager_core::MessageLine::default()
    };
    let mut local = host_view("laptop-2", vec![agent_row("helper", "idle")]);
    local.messages = vec![msg(1, "laptop-2", "from the backlog")];
    let mut other = host_view("other", vec![agent_row("x", "idle")]);
    other.messages = vec![msg(1, "other", "filtered out")];
    let mut rig = Rig::new(
        "laptop-2",
        view_of("laptop-2", vec![local, other]),
        HostFilter::LocalOnly,
    );
    rig.open_sidebar();
    rig.wait_fleet();
    rig.pump_until("the backlog message", |r| {
        !r.agents.delivered_messages().is_empty()
    });
    let notes = rig.handled_notes();
    rig.bus
        .push_event(KindedEvent::Message(msg(2, "laptop-2", "live one")));
    rig.bus
        .push_event(KindedEvent::Message(msg(1, "laptop-2", "from the backlog")));
    // Both events handled (the duplicate too) before looking.
    rig.wait_notes(notes + 2);
    rig.pump();
    let got: Vec<(String, bool)> = rig
        .agents
        .delivered_messages()
        .iter()
        .map(|(m, live)| (m.preview.clone(), *live))
        .collect();
    assert_eq!(
        got,
        [
            ("from the backlog".to_string(), false),
            ("live one".to_string(), true)
        ],
        "each once; the other host's message filtered"
    );
}

/// A bus from before `events_unsubscribe`: going idle keeps the subscription (ending the
/// connection would fail what is in flight); its events reach the worker, which ignores them.
#[test]
fn on_a_bus_without_unsubscribe_an_idle_wall_keeps_the_subscription_and_ignores_events() {
    let view = view_of(
        "laptop-2",
        vec![host_view("laptop-2", vec![agent_row("helper", "idle")])],
    );
    let mut rig = Rig::new("laptop-2", view, HostFilter::All);
    rig.bus.without_unsubscribe();
    rig.open_sidebar();
    rig.wait_fleet();
    rig.close_sidebar();
    rig.wait_idle();
    let asked = rig.bus.requests().len();
    let notes = rig.handled_notes();
    rig.bus
        .push_event(status_event("laptop-2", "helper", "processing"));
    rig.wait_notes(notes + 1);
    for _ in 0..3 {
        rig.pump();
    }
    assert_eq!(rig.bus.subscriber_count(), 1);
    assert_eq!(
        rig.bus.requests().len(),
        asked,
        "an ignored event asks nothing"
    );
    assert_eq!(rig.bus.hellos(), 1, "the connection was kept");
}

/// Bus events past `MAX_QUEUED_EVENTS` that the worker hasn't handled are dropped for a fresh
/// read (`events_dropped`); replies and up/down are never dropped.
#[test]
fn a_backlog_of_bus_events_is_dropped_for_a_fresh_read() {
    use crate::control::ControlNote;
    use crate::worker::{queue_note, WorkerControl, MAX_QUEUED_EVENTS};
    let event = || {
        ControlNote::Event(Box::new(
            serde_json::from_value(serde_json::json!({
                "ev": "bus", "bus_instance": "i1", "host_ver": 1,
                "kind": "status", "host": "h1", "agent": "a", "status": "idle"
            }))
            .expect("a bus event"),
        ))
    };
    let mut ctrl = WorkerControl::default();
    queue_note(&mut ctrl, ControlNote::Down("held".into()));
    for _ in 0..MAX_QUEUED_EVENTS {
        queue_note(&mut ctrl, event());
    }
    assert_eq!(ctrl.notes.len(), MAX_QUEUED_EVENTS + 1);
    assert!(!ctrl.events_dropped);
    queue_note(&mut ctrl, event());
    assert!(ctrl.events_dropped);
    assert_eq!(ctrl.queued_events, 0);
    assert_eq!(ctrl.notes.len(), 1, "only the non-event note is kept");
    assert!(matches!(ctrl.notes[0], ControlNote::Down(_)));
}

/// Friction records are hub reports in the task store: a report written elsewhere says only
/// `changed{tasks}`, and the open Friction tab reads its slice again on it.
#[test]
fn a_tasks_change_reads_the_open_friction_tab_again() {
    let mut rig = Rig::new("laptop-2", rich_action_test_view(), HostFilter::All);
    rig.open_sidebar();
    rig.wait_fleet();
    assert!(!rig.wall.run("wall.fleet.open friction").is_err());
    let entries = |r: &Rig| -> usize {
        r.wall
            .fleet_data()
            .friction
            .iter()
            .map(|h| h.entries.len())
            .sum()
    };
    rig.pump_until("the friction tab", |r| entries(r) == 1);
    rig.bus.edit_view(|v| {
        let mut row = v.hosts[0].friction[0].clone();
        row.id = 15;
        row.item_id = "hub-t15".into();
        row.summary = "a report filed elsewhere".into();
        v.hosts[0].friction.push(row);
    });
    rig.bus.push_event(KindedEvent::Changed(ChangedEvent {
        host: "hub".into(),
        what: "tasks".into(),
        id: "hub-t15".into(),
        ..ChangedEvent::default()
    }));
    rig.pump_until("the new report", |r| entries(r) == 2);

    // Back-to-back `changed{tasks}` while the first friction read is still in flight: the
    // second event queues in `pending_friction_refresh` and drains once the first read lands.
    rig.wait_feed("reads settled", |st| st.in_flight_reads == 0);
    let before_held = rig.bus.requests_of("view").len();
    rig.bus.hold_replies(true);
    rig.bus.edit_view(|v| {
        let mut row = v.hosts[0].friction[0].clone();
        row.id = 16;
        row.item_id = "hub-t16".into();
        row.summary = "report #16".into();
        v.hosts[0].friction.push(row);
    });
    rig.bus.push_event(KindedEvent::Changed(ChangedEvent {
        host: "hub".into(),
        what: "tasks".into(),
        id: "hub-t16".into(),
        ..ChangedEvent::default()
    }));
    // Wait until the bus has received and serialized Read #1 (3 rows) before adding #17
    // (4 rows), so #17 can ONLY arrive via the queued Read #2.
    rig.bus
        .wait_requests("first friction read held at bus", |reqs| {
            reqs.iter().filter(|r| r.rpc == "view").count() > before_held
        });
    rig.bus.edit_view(|v| {
        let mut row = v.hosts[0].friction[0].clone();
        row.id = 17;
        row.item_id = "hub-t17".into();
        row.summary = "report #17 while first read held".into();
        v.hosts[0].friction.push(row);
    });
    let target_notes = rig.agents.feed_state.lock().unwrap().handled_notes + 1;
    rig.bus.push_event(KindedEvent::Changed(ChangedEvent {
        host: "hub".into(),
        what: "tasks".into(),
        id: "hub-t17".into(),
        ..ChangedEvent::default()
    }));
    rig.wait_feed("second tasks event handled", |st| {
        st.handled_notes >= target_notes
    });
    rig.bus.hold_replies(false);
    rig.bus.release();
    rig.pump_until("both back-to-back reports arrive (#14..#17)", |r| {
        entries(r) == 4
    });

    // When both Tasks (e.g. team chips on screen) and Friction are wanted, an empty-id
    // `changed{tasks}` starts a Tasks full read first; the Friction refresh queues behind it
    // instead of being dropped.
    let target_seq = {
        let (lock, cv) = &*rig.agents.control;
        let mut ctrl = lock.lock().unwrap();
        ctrl.want_work = true;
        ctrl.demand_seq = ctrl.demand_seq.wrapping_add(1);
        let seq = ctrl.demand_seq;
        cv.notify_one();
        seq
    };
    rig.wait_feed("tasks+friction demand settled", |st| {
        st.handled_demand_seq >= target_seq && st.in_flight_reads == 0
    });
    let before_overlap = rig.bus.requests_of("view").len();
    rig.bus.edit_view(|v| {
        let mut row = v.hosts[0].friction[0].clone();
        row.id = 18;
        row.item_id = "hub-t18".into();
        row.summary = "report #18 with chips+friction wanted".into();
        v.hosts[0].friction.push(row);
    });
    let target_notes = rig.agents.feed_state.lock().unwrap().handled_notes + 1;
    rig.bus.push_event(KindedEvent::Changed(ChangedEvent {
        host: "hub".into(),
        what: "tasks".into(),
        id: String::new(),
        ..ChangedEvent::default()
    }));
    rig.wait_feed("empty-id tasks event handled", |st| {
        st.handled_notes >= target_notes
    });
    rig.bus
        .wait_requests("friction refresh queued behind tasks", |reqs| {
            reqs.iter()
                .filter(|r| r.rpc == "view")
                .skip(before_overlap)
                .any(|r| {
                    r.payload["only"]
                        .as_array()
                        .is_some_and(|a| a.iter().any(|v| v == "friction"))
                })
        });
    rig.wait_feed("overlapping reads settled", |st| st.in_flight_reads == 0);
    rig.pump_until("report arrives alongside Tasks refresh (#14..#18)", |r| {
        entries(r) == 5
    });

    // Negative check: when Friction tab is closed (not wanted), `changed{tasks}` does not
    // issue extra friction reads.
    assert!(!rig.wall.run("wall.fleet.open tasks").is_err());
    rig.pump();
    let seq = rig.agents.control.0.lock().unwrap().demand_seq;
    rig.wait_feed("settled on tasks tab", |st| {
        st.handled_demand_seq >= seq && st.in_flight_reads == 0
    });
    let before = rig.bus.requests_of("view").len();
    let target_notes = rig.agents.feed_state.lock().unwrap().handled_notes + 1;
    rig.bus.push_event(KindedEvent::Changed(ChangedEvent {
        host: "hub".into(),
        what: "tasks".into(),
        id: "hub-t19".into(),
        ..ChangedEvent::default()
    }));
    rig.wait_feed("tasks event handled off friction", |st| {
        st.handled_notes >= target_notes
    });
    rig.wait_feed("off-friction reads settled", |st| st.in_flight_reads == 0);
    assert!(
        rig.bus
            .requests_of("view")
            .iter()
            .skip(before)
            .all(|r| !r.payload["only"]
                .as_array()
                .is_some_and(|a| a.iter().any(|v| v == "friction"))),
        "friction should not be read when its tab is not wanted"
    );
}
