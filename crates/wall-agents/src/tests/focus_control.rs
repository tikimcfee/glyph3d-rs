//! End-to-end test verifying `WallAgents` focus publishing over `fleet_client::ControlClient`.

use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use agent_wire::{ControlOp, ControlRequest};

use super::*;

const CEILING: Duration = Duration::from_secs(10);
static SEQ: AtomicUsize = AtomicUsize::new(0);

#[test]
fn wall_agents_publishes_focus_over_control_sock() {
    let dir = PathBuf::from(format!(
        "/tmp/waf-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();

    let path = dir.join("control.sock");
    let listener = UnixListener::bind(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

    let (wake_tx, wake_rx) = mpsc::channel::<()>();
    let wake_tx = Mutex::new(wake_tx);
    let mut agents = WallAgents::with_options(
        WallAgentsOptions {
            control_socket: Some(path.clone()),
            ..WallAgentsOptions::default()
        },
        Arc::new(move || {
            let _ = wake_tx.lock().unwrap().send(());
        }),
    );

    let (sock, _) = listener.accept().unwrap();
    sock.set_read_timeout(Some(CEILING)).unwrap();
    let mut w = sock.try_clone().unwrap();
    let mut r = BufReader::new(sock);

    let read_req = |r: &mut BufReader<UnixStream>| -> ControlRequest {
        let mut line = String::new();
        let n = r.read_line(&mut line).unwrap();
        assert!(n > 0, "client closed instead of sending a request");
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("bad request {line:?}: {e}"))
    };
    let send = |w: &mut UnixStream, v: serde_json::Value| {
        let mut line = serde_json::to_vec(&v).unwrap();
        line.push(b'\n');
        w.write_all(&line).unwrap();
    };

    let hello = read_req(&mut r);
    assert!(matches!(hello.op, ControlOp::Hello { .. }));
    send(
        &mut w,
        serde_json::json!({
            "id": hello.id,
            "ok": true,
            "data": {
                "host": "h1",
                "bus_instance": "i1",
                "host_ver": 1,
                "capabilities": ["rpc", "events", "focus", "transcript"],
                "stream_socket": "",
                "data_dir": ""
            }
        }),
    );

    let woke = |rx: &mpsc::Receiver<()>| rx.recv_timeout(CEILING).expect("no wake");
    woke(&wake_rx);

    let mut wall = Wall::in_memory(RulesOptions::default());
    wall.terminal_appeared(TerminalAppeared::new("t1", 80, 24));
    assert!(!wall.run("wall.focus t1").is_err());
    assert!(!agents.publish_focus(&mut wall, "rs-wall"));
    assert!(!wall.run("wall.focus.publish voicebot").is_err());
    assert!(!agents.publish_focus(&mut wall, "rs-wall"), "no answer yet");
    let req = read_req(&mut r);
    match &req.op {
        ControlOp::FocusSet {
            client,
            ns,
            terminal,
            for_bot,
            target_host,
            agent,
            ..
        } => {
            assert_eq!(
                (
                    client.as_str(),
                    ns.as_str(),
                    terminal.as_str(),
                    target_host.as_str()
                ),
                ("wall", "rs-wall", "t1", "")
            );
            assert_eq!(
                (for_bot.as_deref(), agent.as_deref()),
                (Some("voicebot"), None)
            );
        }
        other => panic!("expected focus_set, got {other:?}"),
    }
    send(
        &mut w,
        serde_json::json!({"id": req.id, "ok": false, "error": "nope"}),
    );
    woke(&wake_rx);
    assert!(agents.publish_focus(&mut wall, "rs-wall"));
    let report = wall.run("wall.focus.publish").text;
    assert!(
        report.ends_with("last: focus_set terminal t1 in rs-wall for voicebot · failed: nope"),
        "{report}"
    );
    assert!(agents.focus_where_line(&wall).contains("state=failed"));
    assert!(!agents.publish_focus(&mut wall, "rs-wall"));
    assert!(!wall.run("wall.focus.publish voicebot").is_err());
    agents.publish_focus(&mut wall, "rs-wall");
    let retry = read_req(&mut r);
    assert!(matches!(retry.op, ControlOp::FocusSet { ref terminal, .. } if terminal == "t1"));
    send(&mut w, serde_json::json!({"id": retry.id, "ok": true}));
    woke(&wake_rx);
    assert!(agents.publish_focus(&mut wall, "rs-wall"));
    assert!(wall
        .run("wall.focus.publish")
        .text
        .ends_with("last: focus_set terminal t1 in rs-wall for voicebot · ok"));
    assert!(agents.focus_where_line(&wall).contains("state=ok"));
    drop(agents);
    let mut eof_line = String::new();
    assert_eq!(
        r.read_line(&mut eof_line).unwrap(),
        0,
        "no focus_clear on drop"
    );
    let _ = fs::remove_dir_all(&dir);
}
