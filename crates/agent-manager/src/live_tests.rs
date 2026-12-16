//! The window's model follows the bus through `fleet_client::Fleet`, against `FakeBus`
//! (never the live bus). Waits are on the driver's wake channel, bounded.

use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use agent_manager_core::{AgentRow, HostView, View};
use agent_wire::{KindedEvent, StatusEvent};
use fleet_client::fake_bus::FakeBus;

use crate::nav::{respond, Key};
use crate::pages::Item;
use crate::App;

fn agent(name: &str, status: &str) -> AgentRow {
    AgentRow {
        name: name.to_owned(),
        status: status.to_owned(),
        live: true,
        tool: "Bash".to_owned(),
        detail: "permission: Bash: cargo test".to_owned(),
        ..AgentRow::default()
    }
}

/// Syncs after each wake until `pred` holds.
fn wait(app: &mut App, wakes: &mpsc::Receiver<()>, what: &str, pred: impl Fn(&App) -> bool) {
    app.sync();
    while !pred(app) {
        wakes
            .recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
        app.sync();
    }
}

fn status_of(app: &App, name: &str) -> Option<String> {
    let h = app.model.view.hosts.first()?;
    h.agents
        .iter()
        .find(|a| a.name == name)
        .map(|a| a.status.clone())
}

#[test]
fn the_window_follows_the_bus_and_sends_a_confirmed_approve() {
    let bus = FakeBus::start("node-1");
    bus.set_view(View {
        host: "node-1".to_owned(),
        hosts: vec![HostView {
            host: "node-1".to_owned(),
            reachable: true,
            agents: vec![agent("builder", "processing")],
            ..HostView::default()
        }],
        ..View::default()
    });
    let (tx, wakes) = mpsc::channel();
    let tx = std::sync::Mutex::new(tx);
    let wake: fleet_client::Wake = Arc::new(move || {
        let _ = tx.lock().expect("wake").send(());
    });
    let mut app = App::live(bus.control_path(), wake).expect("fleet starts");
    wait(&mut app, &wakes, "the first view", |a| {
        status_of(a, "builder").as_deref() == Some("processing")
    });

    // A status event on the bus reaches the page.
    bus.edit_view(|v| v.hosts[0].agents[0].status = "waiting".to_owned());
    bus.push_event(KindedEvent::Status(StatusEvent {
        host: "node-1".to_owned(),
        agent: "builder".to_owned(),
        status: "waiting".to_owned(),
        ..StatusEvent::default()
    }));
    wait(&mut app, &wakes, "waiting", |a| {
        status_of(a, "builder").as_deref() == Some("waiting")
    });

    // Approve: asks first, then sends the respond rpc.
    let rpc = respond(&app.model.view, 0, 0, agent_wire::RESPONSE_APPROVE)
        .and_then(|c| c.action().map(|a| a.to_rpc()))
        .expect("an approve command")
        .expect("it has an rpc");
    bus.set_reply(rpc.op, Ok(serde_json::json!({})));
    let rows = app.rows();
    let at = rows
        .iter()
        .position(|r| matches!(r.item(), Some(Item::Agent { .. })))
        .unwrap();
    app.nav.select_row(&rows, at);
    app.key(Key::Char('a'));
    assert!(app.nav.confirm.is_some());
    assert!(
        bus.requests_of(rpc.op).is_empty(),
        "nothing is sent before the confirmation"
    );
    app.key(Key::Char('y'));
    assert!(
        app.nav.status.starts_with("sent: agent approve builder"),
        "{}",
        app.nav.status
    );
    wait(&mut app, &wakes, "the reply", |a| a.nav.status == "done");
    let sent = bus.requests_of(rpc.op);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].payload, rpc.payload);
}
