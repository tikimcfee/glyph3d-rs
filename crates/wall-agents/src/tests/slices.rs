//! Which slices the wall reads, per Fleet tab and for work, and back to idle.

use agent_wire::{KindedEvent, StatusEvent};

use super::*;

fn view_reads(rig: &Rig) -> Vec<serde_json::Value> {
    rig.bus
        .requests_of("view")
        .into_iter()
        .map(|r| r.payload["only"].clone())
        .collect()
}

fn asks_for(only: &serde_json::Value, slice: &str) -> bool {
    only.as_array()
        .is_some_and(|a| a.iter().any(|s| s == slice))
}

/// The open tasks in `rich_action_test_view` (its report left out).
const OPEN_TASKS: usize = 3;

fn work(rig: &Rig) -> wall_core::fleet::FleetWork {
    rig.wall.fleet_work().cloned().unwrap_or_default()
}

/// `tasks` is read only while the feed runs and something shows work (the Tasks tab, a team
/// chip); idle reads nothing, and the last known work stays, marked stale (hub-d17 option A).
#[test]
fn work_slices_are_read_only_while_something_shows_work() {
    let mut rig = Rig::new("laptop-2", rich_action_test_view(), HostFilter::All);
    rig.wait_up();

    // 1. Idle: nothing is asked.
    rig.pump();
    rig.pump();
    assert!(rig.agents.is_idle());
    assert!(rig.bus.requests().is_empty());

    // 2. Sidebar, no Fleet panel: agents only.
    rig.open_sidebar();
    rig.wait_fleet();
    assert!(view_reads(&rig).iter().all(|o| !asks_for(o, "tasks")));
    assert!(!work(&rig).known);

    // 3. The Tasks tab: work is read and shown.
    assert!(!rig.wall.run("wall.fleet.open tasks hub-t8").is_err());
    rig.pump_until("fresh work", |r| {
        let w = work(r);
        w.known && !w.stale && w.open_tasks().len() == OPEN_TASKS
    });
    assert!(view_reads(&rig).iter().any(|o| asks_for(o, "tasks")));
    assert!(
        view_reads(&rig).iter().all(|o| !asks_for(o, "decisions")),
        "decisions left with schema v3"
    );
    // The view speaks the work store's schema v3, so the hub serves it task rows (a viewer
    // that predates v3 gets a refusal in `tasks_error` instead).
    assert!(rig
        .bus
        .requests_of("view")
        .iter()
        .all(|r| r.payload["schema"] == serde_json::json!(3)));

    // 4. A non-work tab: work is no longer wanted; what was known stays, stale.
    assert!(!rig.wall.run("wall.fleet.open friction").is_err());
    rig.pump_until("stale work", |r| work(r).stale);
    assert_eq!(work(&rig).open_tasks().len(), OPEN_TASKS);
    // The worker sent the friction read before publishing; the bus records it on its own thread.
    rig.bus.wait_requests("the friction read", |reqs| {
        reqs.iter()
            .any(|r| r.rpc == "view" && asks_for(&r.payload["only"], "friction"))
    });

    // 5. The Tasks tab again while the feed runs: work comes back fresh.
    assert!(!rig.wall.run("wall.fleet.open tasks").is_err());
    rig.pump_until("fresh work again", |r| !work(r).stale);

    // 6. Close everything: idle; known work kept, stale.
    rig.close_sidebar();
    assert!(!rig.wall.run("wall.fleet.close").is_err());
    rig.wait_idle();
    rig.pump_until("idle work marked stale", |r| work(r).stale);
    let w = work(&rig);
    assert!(w.known, "d17 option A keeps known while idle");
    assert_eq!(w.open_tasks().len(), OPEN_TASKS);
}

/// Re-wanting work keeps it stale through unrelated agents-only publishes until the fresh work
/// read lands (t31 MEDIUM #3).
#[test]
fn rewanting_work_keeps_it_stale_until_the_fresh_work_read_lands() {
    let mut rig = Rig::new("laptop-2", rich_action_test_view(), HostFilter::All);
    rig.open_sidebar();
    assert!(!rig.wall.run("wall.fleet.open tasks").is_err());
    rig.pump_until("fresh work", |r| {
        let w = work(r);
        w.known && !w.stale
    });
    assert!(!rig.wall.run("wall.fleet.open friction").is_err());
    rig.pump_until("stale work", |r| work(r).stale);
    rig.wait_feed("reads settled", |st| st.in_flight_reads == 0);

    // Hold the bus's answers, change the task, and want work again.
    rig.bus.hold_replies(true);
    rig.bus.edit_view(|v| v.tasks[1].state = "blocked".into());
    assert!(!rig.wall.run("wall.fleet.open tasks").is_err());
    rig.pump();
    rig.wait_feed("the work read in flight", |st| st.in_flight_reads > 0);

    // An agents-only status publishes the agent, but work stays stale.
    rig.bus.push_event(KindedEvent::Status(StatusEvent {
        host: "laptop-2".into(),
        agent: "coder".into(),
        status: "processing".into(),
        ..StatusEvent::default()
    }));
    rig.pump_until("the status", |r| {
        bus_rows(&r.wall)
            .iter()
            .any(|(t, s)| t == "coder@laptop-2" && s == "processing")
    });
    let mid = work(&rig);
    assert!(mid.stale, "work stays stale until its own read lands");
    assert_eq!(mid.tasks[1].state, "active");

    rig.bus.hold_replies(false);
    rig.bus.release();
    rig.pump_until("fresh work landed", |r| {
        let w = work(r);
        !w.stale && w.tasks[1].state == "blocked"
    });
}

/// Each non-work tab's slice is read only while that tab is open; leaving it stops reading it;
/// closing the panel returns to idle.
#[test]
fn per_tab_slices_are_read_only_while_their_tab_is_open() {
    let mut rig = Rig::new("laptop-2", rich_action_test_view(), HostFilter::All);
    rig.pump();
    assert!(rig.agents.is_idle());

    assert!(!rig.wall.run("wall.fleet.open tasks").is_err());
    rig.pump_until("work", |r| work(r).known);
    for tab in ["sessions", "friction", "history", "data", "usage"] {
        assert!(
            view_reads(&rig).iter().all(|o| !asks_for(o, tab)),
            "{tab} read before its tab opened"
        );
    }
    // The waiting agent's offers ride on the snapshot.
    let offers = rig
        .wall
        .bus_snapshot()
        .and_then(|s| s.agents.iter().find(|a| a.name == "coder"))
        .and_then(|a| a.offers.clone())
        .expect("coder's offers");
    assert!(offers.approve.ready && offers.deny.ready);

    for tab in ["friction", "history", "data", "usage"] {
        assert!(!rig.wall.run(format!("wall.fleet.open {tab}")).is_err());
        rig.pump_until(&format!("the {tab} read"), |r| {
            view_reads(r).iter().any(|o| asks_for(o, tab))
        });
    }
    assert!(!rig.wall.run("wall.fleet.open tasks").is_err());
    rig.pump();
    rig.wait_feed("reads settled", |st| st.in_flight_reads == 0);
    let seen = rig.bus.requests_of("view").len();
    assert!(!rig.wall.run("wall.fleet.open sessions").is_err());
    rig.pump_until("the sessions read", |r| {
        r.bus
            .requests_of("view")
            .iter()
            .skip(seen)
            .any(|q| asks_for(&q.payload["only"], "sessions"))
    });
    for r in rig.bus.requests_of("view").iter().skip(seen) {
        for gone in ["usage", "data", "history", "friction"] {
            assert!(
                !asks_for(&r.payload["only"], gone),
                "{gone} still read: {r:?}"
            );
        }
    }

    assert!(!rig.wall.run("wall.fleet.close").is_err());
    rig.wait_idle();
    rig.pump_until("stale work", |r| work(r).stale);
    assert_eq!(work(&rig).open_tasks().len(), OPEN_TASKS);
}

/// Friction #135: work demand bouncing `true -> false -> true` while a fresh read covering the
/// work slices is in flight reuses that read; when it lands, work is fresh (never stuck stale
/// with nothing left to read).
#[test]
fn a_work_bounce_during_an_in_flight_fresh_read_ends_fresh() {
    let mut rig = Rig::new("laptop-2", rich_action_test_view(), HostFilter::All);
    rig.open_sidebar();
    assert!(!rig.wall.run("wall.fleet.open tasks").is_err());
    rig.pump_until("fresh work", |r| {
        let w = work(r);
        w.known && !w.stale
    });
    rig.wait_feed("reads settled", |st| st.in_flight_reads == 0);

    // A reconnect's `connected` starts a fresh read of everything wanted; hold its answer.
    rig.bus.hold_replies(true);
    rig.bus.go_down();
    rig.pump_until("down", |r| r.wall.bus_stale().is_some());
    rig.bus.come_up();
    rig.bus.wait_requests("the reconnect read", |reqs| {
        reqs.iter()
            .rev()
            .take(1)
            .any(|r| r.rpc == "view" && asks_for(&r.payload["only"], "tasks"))
    });
    // Bounce work demand while that read is held.
    assert!(!rig.wall.run("wall.fleet.open friction").is_err());
    rig.pump();
    assert!(!rig.wall.run("wall.fleet.open tasks").is_err());
    rig.pump();
    rig.bus.hold_replies(false);
    rig.bus.release();
    rig.pump_until("fresh work after the bounce", |r| {
        let w = work(r);
        w.known && !w.stale && r.wall.bus_stale().is_none()
    });
    rig.wait_feed("nothing left to read", |st| st.in_flight_reads == 0);
    rig.pump();
    assert!(!work(&rig).stale);
}
