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

/// Before any `hello` names it, the bus's `stream.sock` is the one beside its `control.sock`.
#[test]
fn stream_socket_before_hello_is_beside_control_sock() {
    let bus = FakeBus::start("node-1");
    let control = bus.control_path().with_file_name("unbound-control.sock");
    let fleet =
        Fleet::start(control.clone(), "test", Arc::new(|| {}), &[Slice::Agents]).expect("start");
    assert_eq!(fleet.stream_socket(), control.with_file_name("stream.sock"));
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
    unsubscribes: Cell<usize>,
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

    fn unsubscribe(&self) {
        self.unsubscribes.set(self.unsubscribes.get() + 1);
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
        s.stream_socket.as_deref(),
        Some(std::path::Path::new("/tmp/bus/stream.sock")),
        "the stream socket the bus named stays while it is down"
    );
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
        assert!(queue_note(&mut inbox, event("i1", 9999, connected())));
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
        termd_namespaces: vec!["stale".to_owned()],
        ..HostView::default()
    });
    mixed.hosts.push(HostView {
        host: "peer-up".to_owned(),
        reachable: true,
        termd_namespaces: vec!["default".to_owned(), "ci".to_owned()],
        ..HostView::default()
    });
    w.handle_note(reply(id, &mixed));
    assert_eq!(
        snap(&mut w).linked_hosts(),
        vec![
            LinkedHost {
                host: "peer-dead".to_owned(),
                reachable: false,
                groups: Vec::new(),
            },
            LinkedHost {
                host: "peer-up".to_owned(),
                reachable: true,
                groups: vec!["default".to_owned(), "ci".to_owned()],
            },
        ],
        "a reachable peer carries the groups it serves; an unreachable one serves none"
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

fn connected_with(w: &mut Worker<ScriptBus>, agents: Vec<AgentRow>) {
    w.handle_note(hello("node-1"));
    w.handle_note(event("i1", 1, connected()));
    let id = w.bus.views().last().expect("a read").0;
    w.handle_note(reply(id, &view("node-1", "i1", 1, agents)));
}

/// A batch that changes nothing readers see publishes nothing (no wake); an event that names
/// an agent does, and lists it as touched.
#[test]
fn only_changes_publish_and_events_list_the_agents_they_touch() {
    let mut w = scripted();
    connected_with(&mut w, vec![row("builder", "idle")]);
    assert!(w.publish());
    let v = snap(&mut w).version;
    w.handle_note(event(
        "i1",
        2,
        KindedEvent::Waiting {
            for_: "bus".to_owned(),
            host: "node-1".to_owned(),
            at: agent_wire::Time::default(),
        },
    ));
    assert!(!w.publish(), "nothing a reader sees changed");
    w.handle_note(event(
        "i1",
        3,
        KindedEvent::Message(agent_manager_core::MessageLine {
            to: "builder@node-1".to_owned(),
            from: "person@node-1".to_owned(),
            ..agent_manager_core::MessageLine::default()
        }),
    ));
    assert!(w.publish(), "a message to an agent is news");
    let s = snap(&mut w);
    assert_eq!(s.version, v + 1);
    assert!(s
        .touched
        .contains(&("node-1".to_owned(), "builder".to_owned())));
    assert!(!w.publish(), "touched is taken by the publish");
}

/// Paused: unsubscribed, events and refreshes cost nothing; unpaused: one subscription, whose
/// `connected` reads afresh once.
#[test]
fn pause_unsubscribes_and_reads_nothing_until_unpaused() {
    let mut w = scripted();
    connected_with(&mut w, vec![row("builder", "idle")]);
    assert!(w.publish());
    let reads = w.bus.views().len();
    w.handle(Item::Pause(true));
    assert_eq!(w.bus.unsubscribes.get(), 1);
    w.handle_note(event("i1", 5, stop("node-1", "builder")));
    w.refresh();
    w.handle(Item::EventsDropped);
    assert_eq!(w.bus.views().len(), reads, "no reads while paused");
    assert!(!w.publish(), "no wake while paused");
    w.handle(Item::Pause(true));
    assert_eq!(w.bus.unsubscribes.get(), 1, "pausing twice is harmless");
    w.handle(Item::Pause(false));
    assert_eq!(w.bus.subscribed.borrow().len(), 2);
    assert_eq!(w.bus.views().len(), reads, "the read waits for `connected`");
    w.handle_note(event("i1", 6, connected()));
    assert_eq!(w.bus.views().len(), reads + 1, "one fresh read");
    // The sink drops events while paused, without waking the worker.
    let mut inbox = Inbox {
        paused: true,
        ..Inbox::default()
    };
    assert!(!queue_note(&mut inbox, event("i1", 7, connected())));
    assert!(inbox.items.is_empty());
}

fn wait_reply(wakes: &Wakes, fleet: &Fleet, ticket: u64) -> Vec<Reply> {
    let mut got = Vec::new();
    wakes.wait_for("a reply", || {
        got.extend(fleet.take_replies());
        got.iter().any(|r| r.ticket == ticket)
    });
    got
}

/// An rpc sent before any bus exists is answered (with an error) at once, never lost.
#[test]
fn an_rpc_before_the_first_connect_is_answered() {
    let dir = std::env::temp_dir().join(format!("fleet-nobus-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    let wakes = Arc::new(Wakes::default());
    let fleet =
        Fleet::start(dir.join("control.sock"), "test", wakes.callback(), &[]).expect("start");
    let t = fleet.rpc("", "respond", serde_json::json!({}));
    let got = wait_reply(&wakes, &fleet, t);
    assert_eq!(got.len(), 1);
    assert!(got[0].result.is_err(), "{got:?}");
    drop(fleet);
    let _ = std::fs::remove_dir_all(&dir);
}

/// An rpc in flight when the bus goes away gets exactly one reply, an error.
#[test]
fn an_rpc_in_flight_when_the_bus_drops_gets_one_error_reply() {
    let mut bus = FakeBus::start("node-1");
    bus.set_view(fake_view(vec![row("builder", "idle")]));
    let wakes = Arc::new(Wakes::default());
    let fleet = Fleet::start(
        bus.control_path(),
        "test",
        wakes.callback(),
        &[Slice::Agents],
    )
    .expect("start");
    wakes.wait_for("connected", || fleet.snapshot().connected);
    bus.hold_replies(true);
    let t = fleet.rpc("", "respond", serde_json::json!({}));
    bus.wait_requests("the rpc", |r| r.iter().any(|x| x.rpc == "respond"));
    bus.go_down();
    let got = wait_reply(&wakes, &fleet, t);
    assert_eq!(got.len(), 1);
    assert!(got[0].result.is_err(), "{got:?}");
    bus.hold_replies(false);
    bus.come_up();
    wakes.wait_for("reconnected", || fleet.snapshot().connected);
    bus.set_reply("respond", Ok(serde_json::json!({})));
    let t2 = fleet.rpc("", "respond", serde_json::json!({}));
    let got = wait_reply(&wakes, &fleet, t2);
    assert!(
        got.iter().all(|r| r.ticket == t2),
        "no second reply for {t}: {got:?}"
    );
}

/// A reply that frees a slot sends the oldest waiting rpc first: a read its completion starts
/// queues behind it instead of jumping ahead.
#[test]
fn a_follow_up_read_waits_behind_deferred_rpcs() {
    let mut w = scripted();
    connected_with(&mut w, vec![row("builder", "processing")]);
    w.refresh();
    let read = w.bus.views().last().expect("the whole read").0;
    for ticket in 1..=(MAX_RPC_IN_FLIGHT as u64) {
        w.handle(Item::Rpc {
            ticket,
            target: String::new(),
            op: "transcript".to_owned(),
            payload: serde_json::json!({"n": ticket}),
        });
    }
    assert_eq!(w.deferred.len(), 1, "the 12th caller rpc waits");
    // The read lands while a Stop arrived during it: its completion starts a host read.
    w.handle_note(event("i1", 3, stop("node-1", "builder")));
    w.handle_note(reply(
        read,
        &view("node-1", "i1", 2, vec![row("builder", "processing")]),
    ));
    let sent = w.bus.sent.borrow().clone();
    let ControlOp::Rpc { rpc, .. } = &sent.last().expect("sent").1 else {
        panic!("an rpc");
    };
    assert_eq!(rpc, "transcript", "the waiting rpc went first");
    assert_eq!(w.deferred.len(), 1, "the follow-up read waits its turn");
    assert!(matches!(&w.deferred[0].1, Pending::Host(_)));
}

#[test]
fn typed_fleet_rpcs_emit_canonical_wire_ops_and_payloads() {
    let bus = FakeBus::start("node-1");
    bus.set_view(fake_view(vec![row("builder", "ended")]));
    let wakes = Arc::new(Wakes::default());
    let fleet = Fleet::start(
        bus.control_path(),
        "test",
        wakes.callback(),
        &[Slice::Agents],
    )
    .expect("start");
    wakes.wait_for("connected", || fleet.snapshot().connected);

    let t_tr = fleet.request_transcript("node-2", "builder", DEFAULT_TRANSCRIPT_MAX_BYTES);
    let t_resp = fleet.respond(
        "node-2",
        "builder",
        RespondKind::ApproveAlways,
        "T-prompt-1",
    );
    let t_clean = fleet.cleanup_agent("node-2", "builder");
    let t_rev = fleet.revive_agent("node-2", "builder");
    let t_res = fleet.resume_agent("node-2", "builder");
    let t_untrack = fleet.untrack_local_sessions(vec!["claude:s1".to_owned()], true);
    let t_track = fleet.track_local_sessions(vec!["claude:s1".to_owned()]);

    let expected_tickets = [t_tr, t_resp, t_clean, t_rev, t_res, t_untrack, t_track];
    let mut got = Vec::new();
    wakes.wait_for("all typed rpc replies", || {
        got.extend(fleet.take_replies());
        expected_tickets
            .iter()
            .all(|t| got.iter().any(|r| r.ticket == *t))
    });

    let tr = &bus.requests_of(OP_TRANSCRIPT)[0];
    assert_eq!(tr.target, "node-2");
    let tr_req: TranscriptRequest = serde_json::from_value(tr.payload.clone()).expect("transcript");
    assert_eq!(tr_req.agent, "builder");
    assert!(tr_req.tail);
    assert_eq!(tr_req.max_bytes, DEFAULT_TRANSCRIPT_MAX_BYTES);

    let resp = &bus.requests_of(OP_RESPOND)[0];
    assert_eq!(resp.target, "node-2");
    let resp_req: RespondRequest = serde_json::from_value(resp.payload.clone()).expect("respond");
    assert_eq!(resp_req.agent, "builder");
    assert_eq!(resp_req.response, agent_wire::RESPONSE_APPROVE_ALWAYS);
    assert_eq!(resp_req.expect_prompt, "T-prompt-1");

    let clean = &bus.requests_of(OP_CLEANUP)[0];
    assert_eq!(clean.target, "node-2");
    let clean_req: CleanupRequest = serde_json::from_value(clean.payload.clone()).expect("cleanup");
    assert_eq!(clean_req.agent, "builder");

    let rev = &bus.requests_of(OP_REVIVE)[0];
    let rev_req: ReviveRequest = serde_json::from_value(rev.payload.clone()).expect("revive");
    assert_eq!(rev_req.agent, "builder");

    let res = &bus.requests_of(OP_RESUME)[0];
    let res_req: ResumeRequest = serde_json::from_value(res.payload.clone()).expect("resume");
    assert_eq!(res_req.agent, "builder");

    let untrack = &bus.requests_of(OP_MANAGE_UNTRACK)[0];
    assert_eq!(untrack.target, "");
    let untrack_req: ManageUntrackRequest =
        serde_json::from_value(untrack.payload.clone()).expect("untrack");
    assert_eq!(untrack_req.keys, vec!["claude:s1".to_owned()]);
    assert!(untrack_req.force);

    let track = &bus.requests_of(OP_MANAGE_TRACK)[0];
    assert_eq!(track.target, "");
    let track_req: ManageTrackRequest =
        serde_json::from_value(track.payload.clone()).expect("track");
    assert_eq!(track_req.keys, vec!["claude:s1".to_owned()]);
    assert!(!track_req.all);
}

#[test]
fn read_file_rpc_and_decode_round_trip() {
    let raw_loaded = serde_json::to_string(&agent_wire::ReadFileResponse {
        path: "/tmp/hello.rs".into(),
        size: 11,
        max_bytes: agent_wire::DEFAULT_READ_FILE_BYTES,
        ceiling_bytes: agent_wire::MAX_READ_FILE_BYTES,
        too_large: false,
        content_base64: agent_wire::ReadFileResponse::encode_content(b"fn main(){}"),
    })
    .unwrap();
    let loaded = decode_read_file_reply(&Reply {
        ticket: 1,
        result: Ok(raw_loaded),
    })
    .unwrap();
    assert_eq!(
        loaded,
        ReadFileOutcome::Loaded {
            path: "/tmp/hello.rs".into(),
            bytes: b"fn main(){}".to_vec(),
        }
    );

    let raw_big = serde_json::to_string(&agent_wire::ReadFileResponse {
        path: "/tmp/big.log".into(),
        size: 5 << 20,
        max_bytes: agent_wire::DEFAULT_READ_FILE_BYTES,
        ceiling_bytes: agent_wire::MAX_READ_FILE_BYTES,
        too_large: true,
        content_base64: String::new(),
    })
    .unwrap();
    let big = decode_read_file_reply(&Reply {
        ticket: 2,
        result: Ok(raw_big),
    })
    .unwrap();
    assert_eq!(
        big,
        ReadFileOutcome::TooLarge {
            path: "/tmp/big.log".into(),
            size: 5 << 20,
            max_bytes: agent_wire::DEFAULT_READ_FILE_BYTES,
            ceiling_bytes: agent_wire::MAX_READ_FILE_BYTES,
        }
    );

    let err = decode_read_file_reply(&Reply {
        ticket: 3,
        result: Err("not a regular file".into()),
    })
    .unwrap_err();
    assert_eq!(err, "not a regular file");
}

#[test]
fn send_message_rpc_and_decode_sent_vs_held_outcomes() {
    let bus = FakeBus::start("node-1");
    bus.set_view(fake_view(vec![row("builder", "processing")]));
    bus.set_reply(
        OP_SEND,
        Ok(serde_json::json!({
            "status": "held",
            "detail": "held while processing",
            "held": true,
            "held_count": 2,
            "held_until": "turn_end",
            "typed": 0
        })),
    );
    bus.set_reply(
        OP_SEND,
        Ok(serde_json::json!({
            "status": "typed",
            "detail": null,
            "held": false,
            "typed": 11
        })),
    );
    let wakes = Arc::new(Wakes::default());
    let fleet = Fleet::start(
        bus.control_path(),
        "test",
        wakes.callback(),
        &[Slice::Agents],
    )
    .expect("start");
    wakes.wait_for("connected", || fleet.snapshot().connected);

    let t_hold = fleet.send_message("node-2", "builder", "check build", false);
    let replies = wait_reply(&wakes, &fleet, t_hold);
    let held_reply = replies.iter().find(|r| r.ticket == t_hold).expect("reply");
    let held_outcome = decode_send_reply(held_reply).expect("decode held");
    assert_eq!(
        held_outcome,
        SendOutcome {
            status: "held".into(),
            detail: "held while processing".into(),
            held: true,
            held_count: 2,
            held_until: "turn_end".into(),
            typed: 0,
        }
    );

    let t_now = fleet.send_message("node-2", "builder", "urgent stop", true);
    let replies = wait_reply(&wakes, &fleet, t_now);
    let now_reply = replies.iter().find(|r| r.ticket == t_now).expect("reply");
    let now_outcome = decode_send_reply(now_reply).expect("decode sent");
    assert_eq!(
        now_outcome,
        SendOutcome {
            status: "typed".into(),
            detail: String::new(),
            held: false,
            held_count: 0,
            held_until: String::new(),
            typed: 11,
        }
    );

    let reqs = bus.requests_of(OP_SEND);
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].target, "node-2");
    assert_eq!(
        reqs[0].payload,
        serde_json::json!({
            "agent": "builder",
            "message": "check build",
            "from": "user",
            "now": false,
        })
    );
    assert_eq!(reqs[1].target, "node-2");
    assert_eq!(
        reqs[1].payload,
        serde_json::json!({
            "agent": "builder",
            "message": "urgent stop",
            "from": "user",
            "now": true,
        })
    );

    // Error, empty, and malformed replies surface explicit errors.
    assert_eq!(
        decode_send_reply(&Reply {
            ticket: 10,
            result: Err("agent not found".into()),
        })
        .unwrap_err(),
        "agent not found"
    );
    assert!(decode_send_reply(&Reply {
        ticket: 11,
        result: Ok(String::new()),
    })
    .is_err());
    assert!(decode_send_reply(&Reply {
        ticket: 12,
        result: Ok("[]".into()),
    })
    .is_err());
}

#[test]
fn data_socket_is_none_when_omitted_and_exposed_when_advertised_in_hello() {
    let mut bus = FakeBus::start("node-1");
    bus.set_view(fake_view(vec![row("builder", "idle")]));
    let wakes = Arc::new(Wakes::default());
    let fleet = Fleet::start(
        bus.control_path(),
        "test",
        wakes.callback(),
        &[Slice::Agents],
    )
    .expect("start");
    wakes.wait_for("initial view without data_socket", || {
        fleet.snapshot().connected && statuses(&fleet).len() == 1
    });
    // Backward compatibility: older bus hello omits `data_socket`.
    assert_eq!(fleet.snapshot().data_socket, None);
    assert_eq!(fleet.data_socket(), None);

    // Restart bus advertising `data_socket`: Fleet reconnects and exposes it.
    let expected_data = bus.data_path();
    bus.go_down();
    wakes.wait_for("down", || !fleet.snapshot().connected);
    bus.set_data_socket(Some(expected_data.clone()));
    bus.come_up();
    wakes.wait_for("reconnected with data_socket", || {
        fleet.snapshot().connected && fleet.data_socket() == Some(expected_data.clone())
    });
    assert_eq!(fleet.snapshot().data_socket, Some(expected_data.clone()));
    assert_eq!(fleet.snapshot().stream_socket, Some(bus.stream_path()));

    // Preserved across transient outage (like stream_socket).
    bus.go_down();
    wakes.wait_for("down preserves data_socket", || !fleet.snapshot().connected);
    assert_eq!(fleet.data_socket(), Some(expected_data));
}

#[test]
fn spawn_agent_validates_routes_and_decodes_replies() {
    let bus = FakeBus::start("node-1");
    bus.set_view(fake_view(Vec::new()));
    bus.set_reply(
        OP_SPAWN,
        Ok(serde_json::json!({
            "name": "worker-1",
            "host": "node-1",
            "status": "idle",
        })),
    );
    let wakes = Arc::new(Wakes::default());
    let fleet = Fleet::start(
        bus.control_path(),
        "test",
        wakes.callback(),
        &[Slice::Agents, Slice::Roster],
    )
    .expect("start");
    wakes.wait_for("connected", || fleet.snapshot().connected);

    // Invalid request rejected before reaching the bus.
    let bad = SpawnRequest {
        name: "send".into(),
        backend: "claude".into(),
        ..Default::default()
    };
    assert!(fleet.spawn_agent(&bad).is_err());
    assert!(bus.requests_of(OP_SPAWN).is_empty());

    // Local spawn preserves trust_workspace/skip_permissions and targets "".
    let local_req = SpawnRequest {
        name: "worker-1".into(),
        host: Some("node-1".into()),
        backend: "claude".into(),
        model: Some("opus".into()),
        effort: Some("high".into()),
        cwd: Some("~/dev".into()),
        trust_workspace: true,
        skip_permissions: true,
        ..Default::default()
    };
    let ticket = fleet.spawn_agent(&local_req).expect("local spawn");
    wakes.wait_for("local spawn reply", || fleet.has_replies());
    let replies = fleet.take_replies();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].ticket, ticket);
    let resp = decode_spawn_reply(&replies[0]).expect("decode spawn reply");
    assert_eq!(resp.name, "worker-1");
    assert_eq!(resp.host, "node-1");
    let sent = bus.requests_of(OP_SPAWN);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].target, "");
    assert_eq!(sent[0].payload["trust_workspace"], true);
    assert_eq!(sent[0].payload["skip_permissions"], true);

    // Error & malformed replies decode cleanly to Err.
    assert!(decode_spawn_reply(&Reply {
        ticket: 99,
        result: Err("agent already exists".into()),
    })
    .is_err());
    assert!(decode_spawn_reply(&Reply {
        ticket: 100,
        result: Ok(String::new()),
    })
    .is_err());
}
