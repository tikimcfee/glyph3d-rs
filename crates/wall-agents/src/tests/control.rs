//! `control.sock` client contract tests against an in-process fake bus socket (always run) and,
//! when asked, a real private scratch bus (`WALL_SCRATCH_AGENT=<agent binary>`).
//!
//! Zero sleeps: every wait is on a channel or a socket, bounded by [`CEILING`] only so a broken
//! client fails instead of hanging.

use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use agent_wire::{ControlOp, ControlRequest, KindedEvent};

use crate::control::{ControlClient, ControlNote};
use wall_core::focus_publish::FocusRecord;

use super::*;

/// Safety ceiling for a wait that should complete at once.
const CEILING: Duration = Duration::from_secs(10);

static SEQ: AtomicUsize = AtomicUsize::new(0);

/// A short private directory under `/tmp` (socket paths cap near 100 bytes on macOS).
struct TmpDir(PathBuf);

impl TmpDir {
    fn new(tag: &str) -> Self {
        let dir = PathBuf::from(format!(
            "/tmp/wct-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        Self(dir)
    }
}

impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Binds like the bus: `bind`+`listen`, then `chmod 0600` (the post-listen event).
fn bind(path: &Path) -> UnixListener {
    let _ = fs::remove_file(path);
    let l = UnixListener::bind(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    l
}

struct Peer {
    w: UnixStream,
    r: BufReader<UnixStream>,
}

impl Peer {
    fn accept(l: &UnixListener) -> Self {
        let (s, _) = l.accept().unwrap();
        s.set_read_timeout(Some(CEILING)).unwrap();
        Self {
            w: s.try_clone().unwrap(),
            r: BufReader::new(s),
        }
    }

    fn read_req(&mut self) -> ControlRequest {
        let mut line = String::new();
        let n = self.r.read_line(&mut line).unwrap();
        assert!(n > 0, "client closed instead of sending a request");
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("bad request {line:?}: {e}"))
    }

    /// `None` on EOF.
    fn read_eof(&mut self) -> bool {
        let mut line = String::new();
        self.r.read_line(&mut line).unwrap() == 0
    }

    fn send(&mut self, v: serde_json::Value) {
        let mut line = serde_json::to_vec(&v).unwrap();
        line.push(b'\n');
        self.w.write_all(&line).unwrap();
    }

    /// Sends one line exactly as written (a newline is added).
    fn send_raw(&mut self, line: &str) {
        self.w.write_all(line.as_bytes()).unwrap();
        self.w.write_all(b"\n").unwrap();
    }

    /// Reads `hello` and answers it as host `h1`, instance `inst` (a bus from before
    /// `events_unsubscribe`).
    fn hello(&mut self, inst: &str) {
        self.hello_with(inst, &["rpc", "events", "focus", "transcript"]);
    }

    fn hello_with(&mut self, inst: &str, caps: &[&str]) {
        let req = self.read_req();
        assert!(matches!(req.op, ControlOp::Hello { ref client } if client == "wall"));
        self.send(serde_json::json!({
            "id": req.id, "ok": true, "bus_instance": inst, "host_ver": 1,
            "data": {"local_host": "h1", "bus_instance": inst, "host_ver": 1,
                     "stream_socket": "/x/stream.sock", "capabilities": caps}
        }));
    }
}

fn client(path: &Path) -> (ControlClient, mpsc::Receiver<ControlNote>) {
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(tx);
    let c = ControlClient::start(
        path.to_path_buf(),
        Arc::new(move |n| {
            let _ = tx.lock().unwrap().send(n);
        }),
    )
    .unwrap();
    (c, rx)
}

fn next(rx: &mpsc::Receiver<ControlNote>) -> ControlNote {
    rx.recv_timeout(CEILING)
        .expect("no note from the control client")
}

fn expect_up(rx: &mpsc::Receiver<ControlNote>) -> agent_wire::ControlHelloData {
    loop {
        match next(rx) {
            ControlNote::Up(h) => return h,
            ControlNote::Down(_) => {}
            other => panic!("expected Up, got {other:?}"),
        }
    }
}

fn expect_down(rx: &mpsc::Receiver<ControlNote>) -> String {
    loop {
        match next(rx) {
            ControlNote::Down(r) => return r,
            ControlNote::FocusAnswered => {}
            other => panic!("expected Down, got {other:?}"),
        }
    }
}

/// Waits (without sleeping) until the client's reader thread is parked in the watcher's `poll`.
#[cfg(target_os = "linux")]
fn wait_parked_in_poll(c: &ControlClient) {
    let deadline = Instant::now() + CEILING;
    loop {
        let tid = c.reader_tid();
        if tid != 0 {
            let stat =
                fs::read_to_string(format!("/proc/self/task/{tid}/stat")).unwrap_or_default();
            let wchan =
                fs::read_to_string(format!("/proc/self/task/{tid}/wchan")).unwrap_or_default();
            let state = stat
                .rsplit(')')
                .next()
                .and_then(|s| s.split_whitespace().next());
            if state == Some("S") && wchan.contains("poll") {
                return;
            }
        }
        assert!(
            Instant::now() < deadline,
            "reader thread never parked in poll"
        );
        std::thread::yield_now();
    }
}

#[test]
fn control_hello_request_reply_and_events() {
    let dir = TmpDir::new("rpc");
    let path = dir.0.join("control.sock");
    let l = bind(&path);
    let (c, rx) = client(&path);
    let mut p = Peer::accept(&l);
    p.hello("i1");
    let h = expect_up(&rx);
    assert_eq!(
        (h.local_host.as_str(), h.bus_instance.as_str()),
        ("h1", "i1")
    );
    assert!(c.is_up());

    let id = c
        .request(ControlOp::Rpc {
            target: String::new(),
            rpc: "manage".into(),
            payload: Some(serde_json::json!({"only": ["agents"]})),
        })
        .unwrap();
    let req = p.read_req();
    assert_eq!(req.id, id);
    assert!(matches!(req.op, ControlOp::Rpc { ref rpc, .. } if rpc == "manage"));
    // An event pushed before the reply arrives first, in order.
    p.send(serde_json::json!({"ev":"bus","bus_instance":"i1","host_ver":2,"kind":"changed","host":"h1","what":"agents"}));
    // A message event's body has its own `id`: still an event, never taken for a reply.
    p.send(serde_json::json!({"ev":"bus","bus_instance":"i1","host_ver":3,"kind":"message","id":id,"msg":"h1:1","from":"a@h1","to":"b@h1"}));
    p.send(serde_json::json!({"id": id, "ok": true, "host_ver": 2, "data": {"host":"h1"}}));
    match next(&rx) {
        ControlNote::Event(e) => {
            assert_eq!(e.host_ver, 2);
            assert!(matches!(e.event, KindedEvent::Changed(ref ch) if ch.what == "agents"));
        }
        other => panic!("expected the event, got {other:?}"),
    }
    match next(&rx) {
        ControlNote::Event(e) => {
            assert!(
                matches!(e.event, KindedEvent::Message(ref m) if m.msg == "h1:1"),
                "{e:?}"
            );
        }
        other => panic!("expected the message event, got {other:?}"),
    }
    match next(&rx) {
        ControlNote::Reply(r) => {
            assert!(r.ok && r.id == id);
            assert_eq!(r.data.unwrap().get(), r#"{"host":"h1"}"#);
        }
        other => panic!("expected the reply, got {other:?}"),
    }
    drop(c);
    assert!(p.read_eof(), "dropping the client closes its connection");
}

/// A `changed` event names the record it touched in a string `id` (a task's id here, as
/// `task update --batch` publishes it): the line is an event, not a reply with a bad id. The line
/// is agent-wire's golden one, which rmuxai checks its serializer against byte for byte.
#[test]
fn control_a_changed_event_with_a_string_record_id_is_an_event() {
    let dir = TmpDir::new("chid");
    let path = dir.0.join("control.sock");
    let l = bind(&path);
    let (_c, rx) = client(&path);
    let mut p = Peer::accept(&l);
    p.hello("i1");
    expect_up(&rx);
    p.send_raw(agent_wire::golden::EVENT_CHANGED);
    // A second event behind it, so a dropped line shows as this one arriving first.
    p.send(serde_json::json!({"ev":"bus","bus_instance":"i1","host_ver":2,"kind":"changed","host":"h1","what":"agents"}));
    match next(&rx) {
        ControlNote::Event(e) => assert!(
            matches!(e.event, KindedEvent::Changed(ref ch) if ch.what == "tasks" && ch.id == "h1-t213"),
            "{e:?}"
        ),
        other => panic!("expected the tasks event, got {other:?}"),
    }
    match next(&rx) {
        ControlNote::Event(e) => {
            assert!(matches!(e.event, KindedEvent::Changed(ref ch) if ch.what == "agents"))
        }
        other => panic!("expected the agents event, got {other:?}"),
    }
}

/// Every golden event line agent-wire holds (one per event kind) reaches the wall as that
/// event, in order; a bus that adds or changes a shape fails here on the next pin.
#[test]
fn control_every_golden_event_line_arrives_as_its_event() {
    let dir = TmpDir::new("gold");
    let path = dir.0.join("control.sock");
    let l = bind(&path);
    let (_c, rx) = client(&path);
    let mut p = Peer::accept(&l);
    p.hello("i1");
    expect_up(&rx);
    let golden = agent_wire::golden::control_events();
    assert!(
        golden.len() >= 10,
        "the golden set shrank: {}",
        golden.len()
    );
    for g in golden {
        p.send_raw(g.json);
    }
    for g in golden {
        let want = match agent_wire::parse_control_line(g.json) {
            agent_wire::ControlLine::Event(e) => e,
            other => panic!("{}: agent-wire reads it as {other:?}", g.name),
        };
        match next(&rx) {
            ControlNote::Event(e) => assert_eq!(e, want, "{}", g.name),
            other => panic!("{}: expected its event, got {other:?}", g.name),
        }
    }
}

/// Each golden closing line ends the connection as a closing the wall reports.
#[test]
fn control_every_golden_closing_line_arrives_as_a_closing() {
    for g in agent_wire::golden::control_closings() {
        let dir = TmpDir::new("goldc");
        let path = dir.0.join("control.sock");
        let l = bind(&path);
        let (_c, rx) = client(&path);
        let mut p = Peer::accept(&l);
        p.hello("i1");
        expect_up(&rx);
        p.send_raw(g.json);
        match next(&rx) {
            ControlNote::Closing(c) => assert!(!c.reason.is_empty(), "{}: {c:?}", g.name),
            other => panic!("{}: expected a closing, got {other:?}", g.name),
        }
    }
}

#[test]
fn control_eof_fails_pending_then_reports_down() {
    let dir = TmpDir::new("eof");
    let path = dir.0.join("control.sock");
    let l = bind(&path);
    let (c, rx) = client(&path);
    let mut p = Peer::accept(&l);
    p.hello("i1");
    expect_up(&rx);
    let id = c
        .request(ControlOp::Rpc {
            target: "peer".into(),
            rpc: "manage".into(),
            payload: None,
        })
        .unwrap();
    p.read_req();
    // The bus goes away: listener and socket file gone, then the connection closes.
    drop(l);
    fs::remove_file(&path).unwrap();
    drop(p);
    match next(&rx) {
        ControlNote::Reply(r) => {
            assert!(!r.ok && r.id == id && r.error.contains("closed"), "{r:?}")
        }
        other => panic!("expected the failed reply, got {other:?}"),
    }
    let down = expect_down(&rx);
    assert!(down.contains("closed"), "{down}");
    // The immediate redial finds no socket and says so.
    let down = expect_down(&rx);
    assert!(down.contains("control.sock"), "{down}");
    assert!(!c.is_up());
    assert!(
        c.request(ControlOp::Hello { client: "x".into() }).is_err(),
        "requests fail fast while down"
    );
}

#[test]
fn control_reconnects_on_socket_event_and_replays_subscribe_and_focus() {
    let dir = TmpDir::new("re");
    let path = dir.0.join("control.sock");
    // Start with no bus at all.
    let (c, rx) = client(&path);
    let down = expect_down(&rx);
    assert!(down.contains("control.sock"), "{down}");
    // Wanted state set while down is sent on connect.
    c.subscribe(Vec::new());
    c.set_focus(Some(FocusRecord {
        ns: "wall".into(),
        terminal: "t1".into(),
        ..FocusRecord::default()
    }));

    for (round, inst) in ["i1", "i2"].iter().enumerate() {
        // The bus binds (create + chmod events): the client dials without any timer.
        let l = bind(&path);
        let mut p = Peer::accept(&l);
        p.hello(inst);
        let h = expect_up(&rx);
        assert_eq!(&h.bus_instance, inst);
        let sub = p.read_req();
        assert!(
            matches!(sub.op, ControlOp::EventsSubscribe { ref hosts } if hosts.is_empty()),
            "round {round}: {sub:?}"
        );
        let focus = p.read_req();
        assert!(
            matches!(focus.op, ControlOp::FocusSet { ref client, ref terminal, .. } if client == "wall" && terminal == "t1"),
            "round {round}: {focus:?}"
        );
        // Replies to the client's own replays stay internal.
        p.send(serde_json::json!({"id": sub.id, "ok": true}));
        p.send(serde_json::json!({"id": focus.id, "ok": true}));
        // A focus change while up is sent at once.
        if round == 1 {
            c.set_focus(None);
            let clear = p.read_req();
            assert!(matches!(clear.op, ControlOp::FocusClear { ref client } if client == "wall"));
        }
        // Bus restart: socket unlinked, connection closed.
        drop(l);
        fs::remove_file(&path).unwrap();
        drop(p);
        let down = expect_down(&rx);
        assert!(down.contains("closed"), "{down}");
        let down = expect_down(&rx);
        assert!(down.contains("control.sock"), "{down}");
    }
    // After the clear, a new connection replays only the subscription.
    let l = bind(&path);
    let mut p = Peer::accept(&l);
    p.hello("i3");
    expect_up(&rx);
    assert!(matches!(p.read_req().op, ControlOp::EventsSubscribe { .. }));
    drop(c);
    assert!(p.read_eof(), "no focus replay after the clear; next is EOF");
}

/// A bus that refuses before `hello` (connection cap) must not be redialed in a loop: the client
/// parks in its watcher until the socket changes.
#[cfg(target_os = "linux")]
#[test]
fn control_refusal_before_hello_parks_until_the_socket_changes() {
    let dir = TmpDir::new("cap");
    let path = dir.0.join("control.sock");
    let l = bind(&path);
    let (c, rx) = client(&path);
    let mut p = Peer::accept(&l);
    let _ = p.read_req();
    p.send(serde_json::json!({"ev":"closing","reason":"too_many_connections","message":"cap 64"}));
    drop(p);
    let down = expect_down(&rx);
    assert!(down.contains("too_many_connections"), "{down}");
    wait_parked_in_poll(&c);
    l.set_nonblocking(true).unwrap();
    assert!(
        matches!(l.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "parked client must not have redialed"
    );
    // A socket event (the bus's chmod after a restart) wakes it for exactly one dial.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    l.set_nonblocking(false).unwrap();
    let mut p = Peer::accept(&l);
    p.hello("i1");
    expect_up(&rx);
    drop(c);
}

/// Stale socket file (nothing listening): connect is refused, the client parks, and the next
/// bind wakes it.
#[cfg(target_os = "linux")]
#[test]
fn control_stale_socket_parks_then_dials_on_rebind() {
    let dir = TmpDir::new("stale");
    let path = dir.0.join("control.sock");
    drop(bind(&path)); // the file stays, nothing listens
    let (c, rx) = client(&path);
    let down = expect_down(&rx);
    assert!(down.to_lowercase().contains("refused"), "{down}");
    wait_parked_in_poll(&c);
    let l = bind(&path);
    let mut p = Peer::accept(&l);
    p.hello("i1");
    expect_up(&rx);
    drop(c);
    assert!(p.read_eof());
}

/// The same contract against a real private bus: `WALL_SCRATCH_AGENT=<path to agent>` runs
/// `agent bus run` from a copy under `/tmp` (own data dir, own termd dir and namespace), never
/// the host's bus. Skipped (and says so) without it.
#[test]
fn control_scratch_bus_focus_events_and_restart() {
    let Some(agent) = std::env::var_os("WALL_SCRATCH_AGENT").map(PathBuf::from) else {
        eprintln!(
            "skipped: set WALL_SCRATCH_AGENT to an `agent` binary to run against a scratch bus"
        );
        return;
    };
    let dir = TmpDir::new("bus");
    for bin in ["agent", "agent-busd"] {
        let src = agent.with_file_name(bin);
        fs::copy(&src, dir.0.join(bin)).unwrap_or_else(|e| panic!("{}: {e}", src.display()));
    }
    fs::create_dir_all(dir.0.join("termd")).unwrap();
    let run_agent = |args: &[&str]| {
        let mut cmd = std::process::Command::new(dir.0.join("agent"));
        cmd.args(args)
            .env("AGENT_HOST", "wct")
            .env("RMUXAI_TERMD_NS", "wct")
            .env("G3D_TERMD_DIR", dir.0.join("termd"))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        cmd
    };
    assert!(run_agent(&["bus", "init"]).status().unwrap().success());
    let path = dir.0.join(".rmuxai/bus/control.sock");

    struct Bus(std::process::Child);
    impl Drop for Bus {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let start = || Bus(run_agent(&["bus", "run"]).spawn().unwrap());

    // The client starts before the bus: it learns of it from the socket appearing.
    let (c, rx) = client(&path);
    expect_down(&rx);
    c.subscribe(Vec::new());
    c.set_focus(Some(FocusRecord {
        ns: "wct".into(),
        terminal: "t1".into(),
        ..FocusRecord::default()
    }));
    let bus = start();
    let h = expect_up(&rx);
    assert_eq!(h.local_host, "wct");
    assert!(h.capabilities.iter().any(|c| c == "focus"));
    let focus_event = |rx: &mpsc::Receiver<ControlNote>, cleared: bool| loop {
        if let ControlNote::Event(e) = next(rx) {
            if let KindedEvent::ClientFocus(f) = &e.event {
                if f.client == "wall" && f.cleared == cleared {
                    return e;
                }
            }
        }
    };
    let ev = focus_event(&rx, false);
    assert_eq!(ev.bus_instance, h.bus_instance);

    let id = c
        .request(ControlOp::Rpc {
            target: String::new(),
            rpc: "manage".into(),
            payload: Some(serde_json::json!({"only": ["agents"]})),
        })
        .unwrap();
    loop {
        match next(&rx) {
            ControlNote::Reply(r) if r.id == id => {
                assert!(r.ok, "{}", r.error);
                let hv: agent_wire::HostView = serde_json::from_str(r.data.unwrap().get()).unwrap();
                assert_eq!(hv.host, "wct");
                break;
            }
            _ => {}
        }
    }

    // Restart the bus: down, then up on a new instance with focus replayed.
    drop(bus);
    loop {
        if let ControlNote::Down(_) = next(&rx) {
            break;
        }
    }
    let _bus = start();
    let h2 = expect_up(&rx);
    assert_ne!(h2.bus_instance, h.bus_instance);
    let ev = focus_event(&rx, false);
    assert_eq!(ev.bus_instance, h2.bus_instance);
    c.set_focus(None);
    focus_event(&rx, true);
}

/// Focus bursts coalesce on the bus's answers, not a timer: one request in flight, then only the
/// newest want; a failure is reported and not retried until the want changes.
#[test]
fn control_focus_one_in_flight_newest_wins_and_failures_are_reported() {
    let dir = TmpDir::new("focus");
    let path = dir.0.join("control.sock");
    let l = bind(&path);
    let (c, rx) = client(&path);
    let mut p = Peer::accept(&l);
    p.hello("i1");
    expect_up(&rx);
    let rec = |t: &str| FocusRecord {
        ns: "wall".into(),
        terminal: t.into(),
        ..FocusRecord::default()
    };
    let terminal_of = |req: &ControlRequest| match &req.op {
        ControlOp::FocusSet { terminal, .. } => terminal.clone(),
        ControlOp::FocusClear { .. } => "<clear>".into(),
        other => panic!("not a focus op: {other:?}"),
    };
    c.set_focus(Some(rec("a")));
    let first = p.read_req();
    assert_eq!(terminal_of(&first), "a");
    // A sweep while `a` is in flight: nothing more is sent yet.
    for t in ["b", "c", "d"] {
        c.set_focus(Some(rec(t)));
    }
    p.send(serde_json::json!({"id": first.id, "ok": true}));
    assert!(matches!(next(&rx), ControlNote::FocusAnswered));
    assert_eq!(c.focus_outcome().1.unwrap().sent, Some(rec("a")));
    // The answer releases exactly the newest want.
    let second = p.read_req();
    assert_eq!(terminal_of(&second), "d");
    p.send(serde_json::json!({"id": second.id, "ok": false, "error": "bad terminal"}));
    assert!(matches!(next(&rx), ControlNote::FocusAnswered));
    let (answers, outcome) = c.focus_outcome();
    assert_eq!(answers, 2);
    assert_eq!(
        outcome.unwrap(),
        crate::control::FocusOutcome {
            sent: Some(rec("d")),
            result: Err("bad terminal".into())
        }
    );
    // Same want again: not resent. A new want: sent.
    c.set_focus(Some(rec("d")));
    c.set_focus(None);
    let third = p.read_req();
    assert_eq!(terminal_of(&third), "<clear>");
    p.send(serde_json::json!({"id": third.id, "ok": true}));
    assert!(matches!(next(&rx), ControlNote::FocusAnswered));
    drop(c);
    assert!(p.read_eof(), "nothing else was sent");
}

/// `WallAgents` publishes the wall's focus over its control.sock client: what is focused when
/// `wall.focus.publish` is on, the bus's answer in the report, no retry of a refused focus until
/// it is set again, and no clear on drop (the bus clears on EOF).
#[test]
fn wall_agents_publishes_focus_over_control_sock() {
    let dir = TmpDir::new("wa");
    let path = dir.0.join("control.sock");
    let l = bind(&path);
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
    let mut p = Peer::accept(&l);
    p.hello("i1");
    let woke = |rx: &mpsc::Receiver<()>| rx.recv_timeout(CEILING).expect("no wake");
    woke(&wake_rx); // Up

    let mut wall = Wall::in_memory(RulesOptions::default());
    wall.terminal_appeared(TerminalAppeared::new("t1", 80, 24));
    assert!(!wall.run("wall.focus t1").is_err());
    // Off: nothing is sent.
    assert!(!agents.publish_focus(&mut wall, "rs-wall"));
    assert!(!wall.run("wall.focus.publish voicebot").is_err());
    assert!(!agents.publish_focus(&mut wall, "rs-wall"), "no answer yet");
    let req = p.read_req();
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
    p.send(serde_json::json!({"id": req.id, "ok": false, "error": "nope"}));
    woke(&wake_rx);
    assert!(agents.publish_focus(&mut wall, "rs-wall"));
    let report = wall.run("wall.focus.publish").text;
    assert!(
        report.ends_with("last: focus_set terminal t1 in rs-wall for voicebot · failed: nope"),
        "{report}"
    );
    assert!(agents.focus_where_line(&wall).contains("state=failed"));
    // Unchanged and refused: not resent on later pumps. Setting it again retries.
    assert!(!agents.publish_focus(&mut wall, "rs-wall"));
    assert!(!wall.run("wall.focus.publish voicebot").is_err());
    agents.publish_focus(&mut wall, "rs-wall");
    let retry = p.read_req();
    assert!(matches!(retry.op, ControlOp::FocusSet { ref terminal, .. } if terminal == "t1"));
    p.send(serde_json::json!({"id": retry.id, "ok": true}));
    woke(&wake_rx);
    assert!(agents.publish_focus(&mut wall, "rs-wall"));
    assert!(wall
        .run("wall.focus.publish")
        .text
        .ends_with("last: focus_set terminal t1 in rs-wall for voicebot · ok"));
    assert!(agents.focus_where_line(&wall).contains("state=ok"));
    // Quitting sends nothing: the connection's EOF is the clear.
    drop(agents);
    assert!(p.read_eof(), "no focus_clear on drop");
}

/// A request made right after the bus drops the connection (before or after the client noticed:
/// its write fails, or it is already redialing) waits for the new connection and is answered
/// there.
#[test]
fn control_requests_during_a_redial_are_held_and_sent_after_hello() {
    let dir = TmpDir::new("held");
    let path = dir.0.join("control.sock");
    let l = bind(&path);
    let (c, rx) = client(&path);
    let mut p = Peer::accept(&l);
    p.hello("i1");
    expect_up(&rx);

    // The bus ends the connection (a restart that keeps its socket).
    drop(p);
    let id = c
        .request(ControlOp::Rpc {
            target: String::new(),
            rpc: "view".into(),
            payload: None,
        })
        .expect("held for the redial");
    let mut p2 = Peer::accept(&l);
    p2.hello("i2");
    let held = p2.read_req();
    assert_eq!(
        held.id, id,
        "the held request goes first on the new connection"
    );
    p2.send(serde_json::json!({"id": id, "ok": true, "data": {"host": "h1"}}));
    loop {
        match next(&rx) {
            ControlNote::Down(_) => {}
            ControlNote::Up(h) => assert_eq!(h.bus_instance, "i2"),
            ControlNote::Reply(r) => {
                assert!(r.ok && r.id == id, "{r:?}");
                break;
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    drop(c);
}

/// On a bus without `events_unsubscribe`, `unsubscribe` keeps the connection (and what is in
/// flight on it, and the focus) and sends nothing.
#[test]
fn control_unsubscribe_keeps_the_connection_and_requests_in_flight() {
    let dir = TmpDir::new("unsub");
    let path = dir.0.join("control.sock");
    let l = bind(&path);
    let (c, rx) = client(&path);
    let mut p = Peer::accept(&l);
    p.hello("i1");
    expect_up(&rx);
    assert!(c.subscribe(Vec::new()), "a new subscription is sent");
    let sub = p.read_req();
    p.send(serde_json::json!({"id": sub.id, "ok": true}));
    assert!(
        !c.subscribe(Vec::new()),
        "the same subscription is not sent twice"
    );
    let id = c
        .request(ControlOp::Rpc {
            target: String::new(),
            rpc: "view".into(),
            payload: None,
        })
        .unwrap();
    assert_eq!(p.read_req().id, id);
    c.unsubscribe();
    p.send(serde_json::json!({"id": id, "ok": true}));
    match next(&rx) {
        ControlNote::Reply(r) => assert!(r.ok && r.id == id, "{r:?}"),
        other => panic!("the request in flight is answered, got {other:?}"),
    }
    assert!(c.is_up());
    // Wanting events again on the same connection sends nothing new.
    assert!(!c.subscribe(Vec::new()));
    drop(c);
    assert!(p.read_eof(), "nothing else was sent");
}

/// On a bus that offers it, `unsubscribe` sends `events_unsubscribe` on the same connection: what
/// is in flight is answered, and wanting events again subscribes again.
#[test]
fn control_unsubscribe_ends_the_subscription_on_the_same_connection() {
    let dir = TmpDir::new("unsub2");
    let path = dir.0.join("control.sock");
    let l = bind(&path);
    let (c, rx) = client(&path);
    let mut p = Peer::accept(&l);
    p.hello_with(
        "i1",
        &["rpc", "events", "focus", "transcript", "events_unsubscribe"],
    );
    expect_up(&rx);
    assert!(c.subscribe(Vec::new()));
    let sub = p.read_req();
    p.send(serde_json::json!({"id": sub.id, "ok": true}));
    let id = c
        .request(ControlOp::Rpc {
            target: String::new(),
            rpc: "view".into(),
            payload: None,
        })
        .unwrap();
    assert_eq!(p.read_req().id, id);
    c.unsubscribe();
    let unsub = p.read_req();
    assert!(
        matches!(unsub.op, ControlOp::EventsUnsubscribe),
        "{unsub:?}"
    );
    p.send(serde_json::json!({"id": unsub.id, "ok": true}));
    p.send(serde_json::json!({"id": id, "ok": true}));
    match next(&rx) {
        ControlNote::Reply(r) => assert!(r.ok && r.id == id, "{r:?}"),
        other => panic!("the request in flight is answered, got {other:?}"),
    }
    assert!(
        c.subscribe(Vec::new()),
        "subscribing again sends a subscription"
    );
    assert!(matches!(p.read_req().op, ControlOp::EventsSubscribe { .. }));
    drop(c);
}

/// The window thread's reads (`is_up`, `focus_outcome`) never take the connection lock, which a
/// write blocked on a wedged bus holds for up to [`crate::control::WRITE_TIMEOUT`].
#[test]
fn control_window_reads_never_wait_on_the_connection_lock() {
    let dir = TmpDir::new("nolock");
    let path = dir.0.join("control.sock");
    let l = bind(&path);
    let (c, rx) = client(&path);
    let mut p = Peer::accept(&l);
    p.hello("i1");
    expect_up(&rx);
    // A detached reader, so a regression fails at the ceiling rather than deadlocking.
    let c = std::sync::Arc::new(c);
    let (tx, done) = mpsc::channel();
    let got = c.with_conn_held(|| {
        let reader = std::sync::Arc::clone(&c);
        std::thread::spawn(move || {
            let _ = tx.send((reader.is_up(), reader.focus_outcome().0));
        });
        done.recv_timeout(CEILING)
            .expect("is_up and focus_outcome return while the connection is held")
    });
    assert_eq!(got, (true, 0));
    drop(c);
}

/// A `closing` after `hello` (`slow_subscriber`) ends that connection, and the client dials
/// again at once: the bus is there.
#[test]
fn control_closing_after_hello_redials_at_once() {
    let dir = TmpDir::new("slow");
    let path = dir.0.join("control.sock");
    let l = bind(&path);
    let (c, rx) = client(&path);
    let mut p = Peer::accept(&l);
    p.hello("i1");
    expect_up(&rx);
    p.send(serde_json::json!({"ev":"closing","reason":"slow_subscriber","message":"behind"}));
    drop(p);
    match next(&rx) {
        ControlNote::Closing(c) => assert_eq!(c.reason, "slow_subscriber"),
        other => panic!("expected Closing, got {other:?}"),
    }
    expect_down(&rx);
    let mut p = Peer::accept(&l);
    p.hello("i1");
    expect_up(&rx);
    drop(c);
}

/// `close` ends the connection at once: a write blocked on a bus that stopped reading fails now
/// (not after the write timeout), and later requests fail.
#[test]
fn control_close_fails_a_blocked_write_at_once() {
    let dir = TmpDir::new("close");
    let path = dir.0.join("control.sock");
    let l = bind(&path);
    let (c, rx) = client(&path);
    let mut p = Peer::accept(&l);
    p.hello("i1");
    expect_up(&rx);
    std::thread::scope(|s| {
        let (tx, done) = mpsc::channel();
        let c = &c;
        s.spawn(move || {
            // Far more than a socket buffer, to a peer that reads one byte: the write blocks.
            let big = serde_json::Value::String("x".repeat(8 << 20));
            let r = c.request(ControlOp::Rpc {
                target: String::new(),
                rpc: "view".into(),
                payload: Some(big),
            });
            let _ = tx.send(r);
        });
        let mut one = [0u8; 1];
        std::io::Read::read_exact(&mut p.r, &mut one).unwrap();
        let start = std::time::Instant::now();
        c.close();
        // Its outcome (an error, or held for a redial that won't come) doesn't matter here:
        // only that it returned.
        let _ = done
            .recv_timeout(CEILING)
            .expect("the blocked write returns");
        assert!(
            start.elapsed() < crate::control::WRITE_TIMEOUT,
            "close unblocked the write ({:?})",
            start.elapsed()
        );
    });
    assert!(c
        .request(ControlOp::Rpc {
            target: String::new(),
            rpc: "view".into(),
            payload: None,
        })
        .is_err());
    drop(c);
}
