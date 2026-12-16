use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use agent_manager_core::{AgentRow, HostView, Slice, View};
use agent_wire::{KindedEvent, StatusEvent, OP_VIEW};

use super::*;
use crate::fake_bus::FakeBus;

#[derive(Default)]
struct Wakes {
    n: Mutex<usize>,
    cv: Condvar,
}

impl Wakes {
    fn callback(self: &Arc<Self>) -> Wake {
        let me = Arc::clone(self);
        Arc::new(move || {
            *me.n.lock().expect("wakes") += 1;
            me.cv.notify_all();
        })
    }

    /// Waits on wakes (bounded) until `pred` holds.
    fn wait_for(&self, what: &str, mut pred: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut n = self.n.lock().expect("wakes");
        while !pred() {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "timed out waiting for {what}");
            n = self.cv.wait_timeout(n, left).expect("wakes").0;
        }
    }
}

fn row(name: &str, status: &str) -> AgentRow {
    AgentRow {
        name: name.to_owned(),
        status: status.to_owned(),
        live: true,
        ..AgentRow::default()
    }
}

fn fake_view(agents: Vec<AgentRow>) -> View {
    View {
        host: "node-1".to_owned(),
        hosts: vec![HostView {
            host: "node-1".to_owned(),
            reachable: true,
            agents,
            ..HostView::default()
        }],
        ..View::default()
    }
}

fn status_event(host: &str, agent: &str, status: &str) -> KindedEvent {
    KindedEvent::Status(StatusEvent {
        host: host.to_owned(),
        agent: agent.to_owned(),
        status: status.to_owned(),
        ..StatusEvent::default()
    })
}

fn statuses(fleet: &Fleet) -> Vec<(String, String)> {
    fleet
        .snapshot()
        .model
        .view
        .hosts
        .iter()
        .flat_map(|h| h.agents.iter().map(|a| (a.name.clone(), a.status.clone())))
        .collect()
}

#[test]
fn fleet_reads_the_wanted_slices_follows_events_and_answers_rpcs() {
    let bus = FakeBus::start("node-1");
    bus.set_view(fake_view(vec![row("builder", "processing")]));
    let wakes = Arc::new(Wakes::default());
    let fleet = Fleet::start(
        bus.control_path(),
        "test",
        wakes.callback(),
        &[Slice::Agents],
    )
    .expect("start");
    wakes.wait_for("the first view", || statuses(&fleet).len() == 1);
    let snap = fleet.snapshot();
    assert!(snap.connected);
    assert_eq!(snap.local_host.as_deref(), Some("node-1"));
    assert_eq!(snap.stream_socket, Some(bus.stream_path()));
    assert!(
        snap.linked_hosts().is_empty(),
        "the local host is not a linked host"
    );
    assert_eq!(
        bus.requests_of(OP_VIEW)[0].payload["only"],
        serde_json::json!(["agents"])
    );

    bus.edit_view(|v| v.hosts[0].agents[0].status = "waiting".to_owned());
    bus.push_event(status_event("node-1", "builder", "waiting"));
    wakes.wait_for("waiting", || {
        statuses(&fleet) == vec![("builder".to_owned(), "waiting".to_owned())]
    });

    // A caller's rpc to the local host by name goes out with the local target.
    bus.set_reply("respond", Ok(serde_json::json!({"ok": true})));
    let ticket = fleet.rpc("node-1", "respond", serde_json::json!({"agent": "builder"}));
    let mut replies = Vec::new();
    wakes.wait_for("the reply", || {
        replies.extend(fleet.take_replies());
        !replies.is_empty()
    });
    assert_eq!(replies[0].ticket, ticket);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(replies[0].result.as_ref().expect("ok"))
            .expect("json"),
        serde_json::json!({"ok": true})
    );
    assert_eq!(bus.requests_of("respond")[0].target, "");
}
