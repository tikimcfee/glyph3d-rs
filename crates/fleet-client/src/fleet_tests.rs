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

// ── The worker over a scripted bus: the model's ordering, without a socket ──────────────────

use std::cell::{Cell, RefCell};

use agent_wire::{ControlClosingEvent, CONTROL_EV_BUS};

/// Records what the worker sends; ids count from 1.
#[derive(Default)]
struct ScriptBus {
    sent: RefCell<Vec<(u64, ControlOp)>>,
    subscribed: RefCell<Vec<Vec<String>>>,
    next: Cell<u64>,
    down: Cell<bool>,
}

impl BusPort for ScriptBus {
    fn request(&self, op: ControlOp) -> Result<u64, String> {
        if self.down.get() {
            return Err("the local bus (control.sock) is not connected".to_owned());
        }
        let id = self.next.get() + 1;
        self.next.set(id);
        self.sent.borrow_mut().push((id, op));
        Ok(id)
    }

    fn subscribe(&self, hosts: Vec<String>) {
        self.subscribed.borrow_mut().push(hosts);
    }
}

impl ScriptBus {
    /// The `view` payloads sent so far, with their ids.
    fn views(&self) -> Vec<(u64, serde_json::Value)> {
        self.sent
            .borrow()
            .iter()
            .filter_map(|(id, op)| match op {
                ControlOp::Rpc { rpc, payload, .. } if rpc == OP_VIEW => {
                    Some((*id, payload.clone().unwrap_or_default()))
                }
                _ => None,
            })
            .collect()
    }
}

fn view(host: &str, inst: &str, host_ver: u64, agents: Vec<AgentRow>) -> View {
    View {
        host: host.to_owned(),
        hosts: vec![HostView {
            host: host.to_owned(),
            reachable: true,
            bus_instance: inst.to_owned(),
            host_ver,
            agents,
            ..HostView::default()
        }],
        ..View::default()
    }
}

fn event(inst: &str, host_ver: u64, event: KindedEvent) -> ControlNote {
    ControlNote::Event(Box::new(ControlEvent {
        ev: CONTROL_EV_BUS.to_owned(),
        bus_instance: inst.to_owned(),
        host_ver,
        event,
    }))
}

fn connected() -> KindedEvent {
    KindedEvent::Connected {
        at: agent_wire::Time::default(),
        reason: agent_wire::CONNECTED_START.to_owned(),
    }
}

fn stop(host: &str, agent: &str) -> KindedEvent {
    KindedEvent::Status(StatusEvent {
        host: host.to_owned(),
        agent: agent.to_owned(),
        status: "idle".to_owned(),
        event: "Stop".to_owned(),
        ..StatusEvent::default()
    })
}

fn reply(id: u64, answer: &View) -> ControlNote {
    let data = serde_json::value::to_raw_value(answer).expect("view json");
    ControlNote::Reply(ControlResponse {
        id,
        ok: true,
        data: Some(data),
        ..ControlResponse::default()
    })
}

fn hello(local_host: &str) -> ControlNote {
    ControlNote::Up(ControlHelloData {
        local_host: local_host.to_owned(),
        stream_socket: "/tmp/bus/stream.sock".to_owned(),
        ..ControlHelloData::default()
    })
}

fn scripted() -> Worker<ScriptBus> {
    Worker::new(
        ScriptBus::default(),
        &[Slice::Agents],
        Arc::new(Shared::new()),
    )
}

/// Publishes and returns the snapshot.
fn snap(w: &mut Worker<ScriptBus>) -> Arc<Snapshot> {
    w.publish();
    Arc::clone(&lock(&w.shared.snapshot))
}

fn agent_statuses(w: &Worker<ScriptBus>) -> Vec<(String, String)> {
    w.model
        .view
        .hosts
        .iter()
        .flat_map(|h| h.agents.iter().filter(|a| a.live))
        .map(|a| (a.name.clone(), a.status.clone()))
        .collect()
}

fn one(name: &str, status: &str) -> Vec<(String, String)> {
    vec![(name.to_owned(), status.to_owned())]
}

/// `hello` subscribes; the bus's `connected` reads the wanted slices of every host.
#[test]
fn connected_reads_the_wanted_slices() {
    let mut w = scripted();
    w.handle_note(hello("node-1"));
    assert_eq!(*w.bus.subscribed.borrow(), vec![Vec::<String>::new()]);
    assert!(w.bus.views().is_empty(), "the read waits for `connected`");
    w.handle_note(event("i1", 1, connected()));
    let views = w.bus.views();
    assert_eq!(views.len(), 1);
    let payload = &views[0].1;
    assert_eq!(payload["only"], serde_json::json!(["agents"]));
    assert!(payload.get("hosts").is_none(), "{payload}");
    assert!(payload.get("local").is_none(), "{payload}");
    w.handle_note(reply(
        views[0].0,
        &view("node-1", "i1", 1, vec![row("builder", "processing")]),
    ));
    let s = snap(&mut w);
    assert!(s.connected);
    assert_eq!(s.local_host.as_deref(), Some("node-1"));
    assert_eq!(
        s.stream_socket.as_deref(),
        Some(std::path::Path::new("/tmp/bus/stream.sock"))
    );
    assert_eq!(agent_statuses(&w), one("builder", "processing"));
}

/// Answers can land out of order: a host read started after a whole read answers first, and
/// the older whole read landing after it does not replace the newer agents slice.
#[test]
fn an_older_view_answer_landing_after_a_newer_one_does_not_clobber_it() {
    let mut w = scripted();
    w.handle_note(hello("node-1"));
    w.handle_note(event("i1", 1, connected()));
    let first = w.bus.views()[0].0;
    w.handle_note(reply(
        first,
        &view("node-1", "i1", 1, vec![row("builder", "processing")]),
    ));

    // A turn ends (`Stop` reads that host again) ...
    w.handle_note(event("i1", 3, stop("node-1", "builder")));
    let host_read = w.bus.views()[1].clone();
    assert_eq!(host_read.1["hosts"], serde_json::json!(["node-1"]));
    assert_eq!(
        agent_statuses(&w),
        one("builder", "idle"),
        "applied in place"
    );
    // ... then a person's refresh reads every host.
    w.refresh();
    let whole = w.bus.views()[2].0;
    // The whole read (newer) answers first: builder went on to work.
    w.handle_note(reply(
        whole,
        &view("node-1", "i1", 5, vec![row("builder", "processing")]),
    ));
    assert_eq!(agent_statuses(&w), one("builder", "processing"));
    // The host read (older, stamped before it) lands last and changes nothing.
    w.handle_note(reply(
        host_read.0,
        &view("node-1", "i1", 3, vec![row("builder", "idle")]),
    ));
    assert_eq!(
        agent_statuses(&w),
        one("builder", "processing"),
        "the older answer must not replace the newer one"
    );
}

/// A slice that changed while a whole read ran is read again once that read lands.
#[test]
fn an_event_during_a_whole_read_reads_that_host_again_after_it() {
    let mut w = scripted();
    w.handle_note(hello("node-1"));
    w.handle_note(event("i1", 1, connected()));
    let first = w.bus.views()[0].0;
    w.handle_note(reply(
        first,
        &view("node-1", "i1", 1, vec![row("builder", "processing")]),
    ));
    w.refresh();
    let whole = w.bus.views()[1].0;
    w.handle_note(event("i1", 3, stop("node-1", "builder")));
    assert_eq!(
        w.bus.views().len(),
        2,
        "the host read waits for the whole one"
    );
    w.handle_note(reply(
        whole,
        &view("node-1", "i1", 2, vec![row("builder", "processing")]),
    ));
    let views = w.bus.views();
    assert_eq!(views.len(), 3, "the changed host is read again");
    assert_eq!(views[2].1["hosts"], serde_json::json!(["node-1"]));
    w.handle_note(reply(
        views[2].0,
        &view("node-1", "i1", 3, vec![row("builder", "idle")]),
    ));
    assert_eq!(agent_statuses(&w), one("builder", "idle"));
}

/// Down keeps the last view, reports why, and a failed read leaves nothing waiting; the next
/// `hello` subscribes again.
#[test]
fn down_reports_why_and_a_failed_read_leaves_nothing_in_flight() {
    let mut w = scripted();
    w.handle_note(hello("node-1"));
    w.handle_note(event("i1", 1, connected()));
    let first = w.bus.views()[0].0;
    w.handle_note(reply(
        first,
        &view("node-1", "i1", 1, vec![row("builder", "idle")]),
    ));
    w.bus.down.set(true);
    w.handle_note(ControlNote::Down("control.sock closed".to_owned()));
    let s = snap(&mut w);
    assert!(!s.connected);
    assert_eq!(s.last_error.as_deref(), Some("control.sock closed"));
    assert_eq!(
        agent_statuses(&w).len(),
        1,
        "the last view stays while down"
    );
    w.refresh();
    assert!(w.pending.is_empty() && w.deferred.is_empty());
    w.bus.down.set(false);
    w.handle_note(hello("node-1"));
    assert_eq!(w.bus.subscribed.borrow().len(), 2);
    let s = snap(&mut w);
    assert!(s.connected);
    // The failed read's error shows until the reconnect's own read lands.
    assert!(s.last_error.is_some());
    w.handle_note(event("i2", 1, connected()));
    let again = w.bus.views().last().expect("the reconnect's read").0;
    w.handle_note(reply(
        again,
        &view("node-1", "i2", 1, vec![row("builder", "idle")]),
    ));
    assert_eq!(snap(&mut w).last_error, None);
}

/// Events past the bound are stripped and replaced with one `EventsDropped` marker appended
/// after existing non-event notes, keeping FIFO order with `Up`/`Down`/`Reply`.
#[test]
fn queued_events_are_bounded_and_preserve_fifo_behind_up_down() {
    let shared = Shared::new();
    {
        let mut inbox = lock(&shared.inbox);
        queue_note(&mut inbox, ControlNote::Down("x".to_owned()));
        for v in 0..MAX_QUEUED_EVENTS as u64 {
            queue_note(&mut inbox, event("i1", v + 1, connected()));
        }
        assert_eq!(inbox.queued_events, MAX_QUEUED_EVENTS);
        queue_note(&mut inbox, event("i1", 9999, connected()));
        assert_eq!(inbox.queued_events, 0);
        assert_eq!(inbox.items.len(), 2, "Down kept ahead of EventsDropped");
    }
    assert!(matches!(
        next_work(&shared, true),
        Work::Item(Item::Note(ControlNote::Down(_)))
    ));
    assert!(matches!(
        next_work(&shared, true),
        Work::Item(Item::EventsDropped)
    ));
    assert!(matches!(next_work(&shared, false), Work::Idle));
}

#[test]
fn closing_reason_surfaces_in_last_error_and_peers_are_linked_hosts() {
    let mut w = scripted();
    w.handle_note(hello("node-1"));
    w.handle_note(event("i1", 1, connected()));
    let id = w.bus.views()[0].0;
    let mut mixed = view("node-1", "i1", 1, vec![row("local-a", "idle")]);
    mixed.hosts.push(HostView {
        host: "peer-dead".to_owned(),
        reachable: false,
        ..HostView::default()
    });
    w.handle_note(reply(id, &mixed));
    assert_eq!(
        snap(&mut w).linked_hosts(),
        vec![LinkedHost {
            host: "peer-dead".to_owned(),
            reachable: false,
            groups: Vec::new(),
        }]
    );
    w.handle_note(ControlNote::Closing(ControlClosingEvent {
        ev: "closing".to_owned(),
        reason: "too_many_connections".to_owned(),
        message: "cap 64 reached".to_owned(),
        limit_bytes: 0,
    }));
    w.handle_note(ControlNote::Down("control.sock closed".to_owned()));
    assert_eq!(
        snap(&mut w).last_error.as_deref(),
        Some("control.sock closing (too_many_connections): cap 64 reached")
    );
}

/// Callers' rpcs share the in-flight cap with the model's reads and go out in order as
/// replies free room; each reply comes back under its ticket.
#[test]
fn rpcs_past_the_cap_wait_in_order_and_replies_carry_their_ticket() {
    let mut w = scripted();
    w.handle_note(hello("node-1"));
    for ticket in 1..=(MAX_RPC_IN_FLIGHT as u64 + 2) {
        w.handle(Item::Rpc {
            ticket,
            target: "peer".to_owned(),
            op: "transcript".to_owned(),
            payload: serde_json::json!({"n": ticket}),
        });
    }
    assert_eq!(w.bus.sent.borrow().len(), MAX_RPC_IN_FLIGHT);
    assert_eq!(w.deferred.len(), 2);
    w.handle_note(ControlNote::Reply(ControlResponse {
        id: 1,
        ok: false,
        error: "nope".to_owned(),
        ..ControlResponse::default()
    }));
    let sent = w.bus.sent.borrow().clone();
    assert_eq!(sent.len(), MAX_RPC_IN_FLIGHT + 1);
    let ControlOp::Rpc {
        target, payload, ..
    } = &sent[MAX_RPC_IN_FLIGHT].1
    else {
        panic!("an rpc");
    };
    assert_eq!(target, "peer");
    assert_eq!(payload.as_ref().expect("payload")["n"], 13);
    assert_eq!(
        std::mem::take(&mut *lock(&w.shared.replies)),
        vec![Reply {
            ticket: 1,
            result: Err("nope".to_owned()),
        }]
    );
}

/// A model action becomes its bus rpc, and the answer goes back through `Model::finished`.
#[test]
fn an_action_runs_as_its_rpc_and_its_answer_reaches_the_model() {
    use agent_manager_core::commands::Action;
    use agent_manager_core::state::Purpose;
    let mut w = scripted();
    w.handle_note(hello("node-1"));
    w.handle(Item::Act(Box::new(|_: &mut Model| {
        Effect::Run(Job {
            purpose: Purpose::Action,
            command: Action::Resume {
                host: Some("node-1".to_owned()),
                agent: "builder".to_owned(),
            }
            .to_command(),
        })
    })));
    let sent = w.bus.sent.borrow().clone();
    let [(rid, ControlOp::Rpc { rpc, .. })] = sent.as_slice() else {
        panic!("one rpc: {sent:?}");
    };
    assert_ne!(rpc, OP_VIEW, "the action went out as its own rpc");
    assert_eq!(w.model.last_action, None);
    w.handle_note(ControlNote::Reply(ControlResponse {
        id: *rid,
        ok: false,
        error: "no such agent".to_owned(),
        ..ControlResponse::default()
    }));
    let done = w.model.last_action.clone().expect("finished");
    assert!(done.contains("no such agent"), "{done}");
}
