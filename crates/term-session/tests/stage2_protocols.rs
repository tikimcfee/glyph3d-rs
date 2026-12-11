//! Stage 2 protocol & reliability integration test suite (`g3d-wire` 1.10, single-writer
//! `TerminalView`, `Op::Suspend` + post-unsuspend authority, sole ownership-recovery controller
//! with all 7 reset points + durable wake reclaim, bus `stream.sock` `BusStreamUnavailable` A2,
//! `Timeout` zero auto-redial, 24-handle 1-RTT pipelined reconnect A5, and exact offline exit).
//!
//! Strict hygiene: zero `thread::sleep`, short `/tmp/g3d-s2-...` socket paths (macOS 104-byte
//! `sun_path` safe), private temp directories removed on `Drop`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use term_cells::Cell;
use term_session::{
    code, HubOptions, News, OwnerInfo, PanelConnState, PanelExitInfo, ReconnectReason,
    RemoteAttachError, RemoteAttachOutcome, Role, Sessions, StateReason, TakeOptions, Target,
    Welcome,
};
use termd_client::frame::{self, ty, Frame, FrameDecoder, RepaintHead};
use termd_client::WireError;

static NEXT_TAG: AtomicUsize = AtomicUsize::new(1);

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(tag: &str) -> Self {
        let idx = NEXT_TAG.fetch_add(1, Ordering::Relaxed);
        let path = PathBuf::from(format!("/tmp/g3d-s2-{tag}-{}-{idx}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&path)
            .unwrap();
        Self(path)
    }

    fn socket(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct WakeSignal {
    seq: Mutex<u64>,
    cv: Condvar,
}

impl WakeSignal {
    fn waker(self: &Arc<Self>) -> Arc<dyn Fn() + Send + Sync> {
        let sig = Arc::clone(self);
        Arc::new(move || {
            let mut g = sig.seq.lock().expect("wake lock");
            *g += 1;
            sig.cv.notify_all();
        })
    }

    fn wait_until(&self, timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        let mut seen = *self.seq.lock().expect("wake lock");
        loop {
            if pred() {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return pred();
            }
            let step = (deadline - now).min(Duration::from_millis(20));
            let g = self.seq.lock().expect("wake lock");
            if *g == seen {
                let (ng, _) = self.cv.wait_timeout(g, step).expect("wake wait");
                seen = *ng;
            } else {
                seen = *g;
            }
        }
    }
}

fn welcome_1_10(instance: &str, generation: u64, conn: u64) -> Welcome {
    Welcome {
        proto: [1, 10],
        daemon: "g3d-termd/mock-1.10".into(),
        engine: "mock-vt".into(),
        ns: Some("mock".into()),
        pid: Some(std::process::id()),
        features: vec![
            "raw".into(),
            "view".into(),
            "status".into(),
            "status_follow".into(),
            "key".into(),
            "paste".into(),
            "mouse".into(),
            "take_if_vacant".into(),
            "release".into(),
            "transient_take".into(),
            "lease_recall".into(),
            "viewport".into(),
            "sync".into(),
            "owner_meta".into(),
            "writer_meta".into(),
            "state_table".into(),
            "suspend".into(),
            "ended".into(),
        ],
        max_frame: 16 << 20,
        instance: Some(instance.into()),
        generation: Some(generation),
        holder: None,
        conn: Some(conn),
    }
}

fn send_welcome_1_10(sock: &mut UnixStream, instance: &str, generation: u64, conn: u64) {
    let w = welcome_1_10(instance, generation, conn);
    sock.write_all(&frame::encode_json(ty::WELCOME, 0, &w))
        .unwrap();
}

fn read_frame(sock: &mut UnixStream, dec: &mut FrameDecoder) -> Option<Frame> {
    let mut buf = [0u8; 4096];
    loop {
        if let Some(f) = dec.next_frame().unwrap() {
            return Some(f);
        }
        match sock.read(&mut buf) {
            Ok(0) | Err(_) => return None,
            Ok(n) => dec.feed(&buf[..n]),
        }
    }
}

fn read_json_line(sock: &mut UnixStream) -> Option<serde_json::Value> {
    let mut line = Vec::new();
    let mut b = [0u8; 1];
    loop {
        match sock.read(&mut b) {
            Ok(0) | Err(_) => return None,
            Ok(1) => {
                line.push(b[0]);
                if b[0] == b'\n' {
                    return serde_json::from_slice(&line).ok();
                }
            }
            _ => return None,
        }
    }
}

fn send_reply(sock: &mut UnixStream, req: u64, mut body: serde_json::Value) {
    if let Some(obj) = body.as_object_mut() {
        obj.insert("req".into(), serde_json::json!(req));
        obj.insert("ok".into(), serde_json::json!(true));
    }
    let _ = sock.write_all(&frame::encode_json(ty::REPLY, 0, &body));
}

fn send_reply_err(sock: &mut UnixStream, req: u64, err: &WireError) {
    let body = serde_json::json!({
        "req": req,
        "ok": false,
        "error": err,
    });
    let _ = sock.write_all(&frame::encode_json(ty::REPLY, 0, &body));
}

fn send_event(sock: &mut UnixStream, handle: u32, body: serde_json::Value) {
    let _ = sock.write_all(&frame::encode_json(ty::EVENT, handle, &body));
}

#[expect(
    clippy::too_many_arguments,
    reason = "test helper mirrors wire Event::State fields directly"
)]
fn send_state(
    sock: &mut UnixStream,
    handle: u32,
    ver: u64,
    generation: u64,
    created_at: u64,
    cols: u16,
    rows: u16,
    title: &str,
    owner: Option<&OwnerInfo>,
    you_conn: u64,
    you_role: Role,
    you_transient: bool,
    you_lease: Option<&str>,
    you_suspended: bool,
    reason: Option<&str>,
) {
    let role_str = match you_role {
        Role::Own => "own",
        Role::Attach => "attach",
        Role::Watch => "watch",
    };
    let mut obj = serde_json::json!({
        "ev": "state",
        "ver": ver,
        "generation": generation,
        "created_at": created_at,
        "cols": cols,
        "rows": rows,
        "modes": {
            "alt": false,
            "mouse": false,
            "mouse_sgr": false,
            "bracketed_paste": false,
            "app_cursor": false,
            "focus": false
        },
        "title": title,
        "pwd": "",
        "owner": owner,
        "last_writer": null,
        "you": {
            "conn": you_conn,
            "role": role_str,
            "transient": you_transient,
            "lease": you_lease,
            "suspended": you_suspended
        }
    });
    if let Some(r) = reason {
        obj.as_object_mut()
            .unwrap()
            .insert("reason".into(), serde_json::json!(r));
    }
    send_event(sock, handle, obj);
}

fn send_repaint(sock: &mut UnixStream, handle: u32, cols: u16, rows: u16, bytes: &[u8]) {
    let _ = sock.write_all(&frame::encode_repaint(
        handle,
        RepaintHead {
            seq: 1,
            cols,
            rows,
            flags: 0,
        },
        bytes,
    ));
}

fn send_output(sock: &mut UnixStream, handle: u32, bytes: &[u8]) {
    let _ = sock.write_all(&frame::encode_output(handle, 2, bytes));
}

fn screen_text(screen: &term_cells::Screen) -> String {
    (0..screen.rows)
        .map(|r| {
            screen
                .row(r)
                .iter()
                .map(|c| {
                    if c.width == 0 {
                        String::new()
                    } else if c.content == 0 {
                        " ".into()
                    } else {
                        screen.content_str(c).into_owned()
                    }
                })
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn is_screen_completely_blank(screen: &term_cells::Screen) -> bool {
    !screen.cursor.visible
        && screen.cells.iter().all(|c| *c == Cell::BLANK)
        && screen.clusters.is_empty()
        && screen.hyperlinks.is_empty()
        && screen.link_spans.is_empty()
}

fn spawn_idle_primary(sock: PathBuf) -> (thread::JoinHandle<()>, Arc<AtomicBool>) {
    let listener = UnixListener::bind(&sock).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        listener.set_nonblocking(true).ok();
        let mut s = loop {
            if stop_bg.load(Ordering::Acquire) {
                return;
            }
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::yield_now(),
                Err(_) => return,
            }
        };
        s.set_nonblocking(false).ok();
        let mut dec = FrameDecoder::default();
        let Some(_) = read_frame(&mut s, &mut dec) else {
            return;
        };
        send_welcome_1_10(&mut s, "prim-idle", 1, 1);
        while !stop_bg.load(Ordering::Acquire) {
            let Some(f) = read_frame(&mut s, &mut dec) else {
                break;
            };
            if f.ty != ty::REQUEST {
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap_or_default();
            let req = v["req"].as_u64().unwrap_or(0);
            match v["op"].as_str() {
                Some("status_follow") => {
                    send_reply(&mut s, req, serde_json::json!({"interval_ms": 500}))
                }
                Some("list") => send_reply(&mut s, req, serde_json::json!({"terminals": []})),
                Some("sync") => send_reply(&mut s, req, serde_json::json!({"seq": 1})),
                _ => send_reply(&mut s, req, serde_json::json!({})),
            }
        }
    });
    (handle, stop)
}

/// Group 1: Single-writer monotonic `(instance, generation, state_ver)` ordering, non-dense gaps,
/// RPC replies NEVER mutating `TerminalView`, separate Reply -> Refusal channel, consecutive
/// closed `StateReason` events, `vt_errors`, and new-instance cursor reset.
#[test]
fn state_ver_monotonic_non_dense_gaps_new_instance_and_rpc_replies_never_mutate_view() {
    let scratch = ScratchDir::new("sver");
    let sock_path = scratch.socket("termd-sver.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let (stage_tx, stage_rx) = mpsc::channel::<u8>();
    let peer_owner = OwnerInfo {
        conn: 42,
        client: "phone".into(),
        transient: false,
    };
    let peer_owner_bg = peer_owner.clone();

    let server = thread::spawn(move || {
        // Instance 1 (`inst-1`).
        let (mut s1, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s1, &mut dec).unwrap();
        send_welcome_1_10(&mut s1, "inst-1", 1, 10);

        loop {
            let Some(f) = read_frame(&mut s1, &mut dec) else {
                return;
            };
            if f.ty != ty::REQUEST {
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap();
            match v["op"].as_str() {
                Some("status_follow") => {
                    send_reply(&mut s1, req, serde_json::json!({"interval_ms": 500}));
                }
                Some("subscribe") => {
                    assert_eq!(v["state_events"], serde_json::json!(true));
                    send_reply(
                        &mut s1,
                        req,
                        serde_json::json!({
                            "handle": 1, "role": "attach", "seq": 1, "cols": 80, "rows": 24,
                            "generation": 1, "created_at": 500
                        }),
                    );
                    // Initial ver 1, then non-dense ver 5, then stale ver 3 + duplicate ver 5!
                    send_state(
                        &mut s1,
                        1,
                        1,
                        1,
                        500,
                        80,
                        24,
                        "v1",
                        None,
                        10,
                        Role::Attach,
                        false,
                        None,
                        false,
                        None,
                    );
                    send_repaint(&mut s1, 1, 80, 24, b"INIT");
                    send_state(
                        &mut s1,
                        1,
                        5,
                        1,
                        500,
                        90,
                        28,
                        "v5",
                        None,
                        10,
                        Role::Attach,
                        false,
                        None,
                        false,
                        None,
                    );
                    send_state(
                        &mut s1,
                        1,
                        3,
                        1,
                        500,
                        70,
                        20,
                        "stale-3",
                        None,
                        10,
                        Role::Own,
                        false,
                        None,
                        false,
                        None,
                    );
                    send_state(
                        &mut s1,
                        1,
                        5,
                        1,
                        500,
                        72,
                        21,
                        "dup-5",
                        None,
                        10,
                        Role::Own,
                        false,
                        None,
                        false,
                        None,
                    );
                }
                Some("take") => {
                    if v["if_vacant"].as_bool() == Some(true) {
                        // Refusal on Reply -> TakeRefused channel ONLY (must NOT mutate view).
                        let mut err = WireError::new(code::OWNED, "owned by phone");
                        err.owner = Some(peer_owner_bg.clone());
                        send_reply_err(&mut s1, req, &err);
                    } else {
                        // Sync `take` returns Ok(Role::Own) WITHOUT sending `EVENT state` until
                        // stage_rx releases it: tests that RPC reply NEVER mutates TerminalView!
                        send_reply(&mut s1, req, serde_json::json!({"role": "own"}));
                        if stage_rx.recv_timeout(Duration::from_secs(5)).ok() == Some(1) {
                            send_state(
                                &mut s1,
                                1,
                                9,
                                1,
                                500,
                                90,
                                28,
                                "v9",
                                Some(&OwnerInfo {
                                    conn: 10,
                                    client: "wall".into(),
                                    transient: false,
                                }),
                                10,
                                Role::Own,
                                false,
                                None,
                                false,
                                Some("take"),
                            );
                            // Consecutive same-role + same-reason Upgrade at ver 10 and 11.
                            send_state(
                                &mut s1,
                                1,
                                10,
                                1,
                                500,
                                90,
                                28,
                                "up10",
                                Some(&OwnerInfo {
                                    conn: 10,
                                    client: "wall".into(),
                                    transient: false,
                                }),
                                10,
                                Role::Own,
                                false,
                                None,
                                false,
                                Some("upgrade"),
                            );
                            send_state(
                                &mut s1,
                                1,
                                11,
                                1,
                                500,
                                90,
                                28,
                                "up11",
                                Some(&OwnerInfo {
                                    conn: 10,
                                    client: "wall".into(),
                                    transient: false,
                                }),
                                10,
                                Role::Own,
                                false,
                                None,
                                false,
                                Some("upgrade"),
                            );
                            // Malformed UTF-8 + malformed CSI to verify `News::Filled { vt_errors }`.
                            send_output(&mut s1, 1, b"\x80\xe2\x82x\x1b[:1mOK");
                        }
                    }
                }
                Some("resize") => {
                    send_reply_err(&mut s1, req, &WireError::new("too_large", "exceeds cap"));
                    if stage_rx.recv_timeout(Duration::from_secs(5)).ok() == Some(2) {
                        // Planned restart into NEW instance `inst-2` starting back at `ver: 1`!
                        let _ = s1.write_all(&frame::encode_json(
                            ty::ERROR,
                            0,
                            &WireError::new(code::RESTART, "new instance"),
                        ));
                        drop(s1);
                        break;
                    }
                }
                _ => send_reply(&mut s1, req, serde_json::json!({})),
            }
        }

        // Generation 2 of same instance (`inst-1`, `gen: 2`), `ver` resets back to 1 (less than prior `ver: 11`!).
        let (mut s2, _) = listener.accept().unwrap();
        let mut dec2 = FrameDecoder::default();
        let _ = read_frame(&mut s2, &mut dec2).unwrap();
        send_welcome_1_10(&mut s2, "inst-1", 2, 20);
        while let Some(f) = read_frame(&mut s2, &mut dec2) {
            if f.ty != ty::REQUEST {
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap();
            match v["op"].as_str() {
                Some("subscribe") => {
                    send_reply(
                        &mut s2,
                        req,
                        serde_json::json!({
                            "handle": 1, "role": "attach", "seq": 1, "cols": 100, "rows": 32,
                            "generation": 2, "created_at": 600
                        }),
                    );
                    send_state(
                        &mut s2,
                        1,
                        1,
                        2,
                        600,
                        100,
                        32,
                        "gen2-v1",
                        None,
                        20,
                        Role::Attach,
                        false,
                        None,
                        false,
                        None,
                    );
                    send_repaint(&mut s2, 1, 100, 32, b"NEW-GEN");
                }
                Some("status_follow") => {
                    send_reply(&mut s2, req, serde_json::json!({"interval_ms": 500}))
                }
                _ => send_reply(&mut s2, req, serde_json::json!({})),
            }
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_with(
        &Target::socket(&sock_path),
        HubOptions::default(),
        wake.waker(),
    )
    .unwrap();
    sessions.adopt("t1").unwrap();

    // 1. Non-dense ver 5 accepted; stale ver 3 & dup ver 5 ignored.
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .session("t1")
            .and_then(|s| s.state_event())
            .is_some_and(|st| st.ver == 5)
    }));
    let st = sessions.session("t1").unwrap().state_event().unwrap();
    assert_eq!(
        (st.cols, st.rows, st.title.as_str(), st.you.role),
        (90, 28, "v5", Role::Attach)
    );

    // 2. Refused `take(if_vacant)` emits `News::TakeRefused` WITHOUT mutating view.
    sessions.take(
        "t1",
        TakeOptions {
            if_vacant: true,
            ..TakeOptions::default()
        },
    );
    let mut saw_owned_refusal = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            if let News::TakeRefused {
                id,
                code: c,
                owner: Some(o),
                ..
            } = n
            {
                if id == "t1" && c == code::OWNED && o == peer_owner {
                    saw_owned_refusal = true;
                }
            }
        }
        saw_owned_refusal
    }));
    assert_eq!(sessions.role("t1"), Some(Role::Attach));
    assert_eq!(sessions.owner("t1"), None);

    // 3. `take_sync` returns Ok(Role::Own) BEFORE `EVENT state`: view stays `Attach`!
    let rep = sessions.take_sync("t1", &TakeOptions::default()).unwrap();
    assert_eq!(rep.role, Role::Own);
    sessions.pump();
    assert_eq!(
        sessions.role("t1"),
        Some(Role::Attach),
        "RPC take reply must NEVER mutate TerminalView before EVENT state"
    );

    // Release ver 9 (Take), 10 (Upgrade), 11 (Upgrade), and invalid UTF-8 (`vt_errors`).
    stage_tx.send(1).unwrap();
    let mut upgrade_vers = Vec::new();
    let mut total_vt_errors = 0u64;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            match n {
                News::State { id, state } if id == "t1" => {
                    if state.reason == Some(StateReason::Upgrade) {
                        upgrade_vers.push(state.ver);
                    }
                }
                News::Filled { id, vt_errors, .. } if id == "t1" => {
                    total_vt_errors += vt_errors;
                }
                _ => {}
            }
        }
        sessions.role("t1") == Some(Role::Own)
            && sessions
                .session("t1")
                .and_then(|s| s.state_event())
                .is_some_and(|st| st.ver == 11)
            && total_vt_errors > 0
    }));
    assert!(
        upgrade_vers.contains(&11),
        "closed StateReason::Upgrade must surface on News::State: {upgrade_vers:?}"
    );

    // 4. Refused `resize` (`too_large`) emits `News::TakeRefused` WITHOUT mutating size.
    sessions.resize("t1", 999, 999);
    let mut saw_too_large = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            if matches!(n, News::TakeRefused { id, code: c, .. } if id == "t1" && c == "too_large")
            {
                saw_too_large = true;
            }
        }
        saw_too_large
    }));
    assert_eq!(
        sessions.session("t1").unwrap().state_event().unwrap().cols,
        90
    );

    // 5. Higher generation (`gen: 2`, `ver: 1` < prior `ver: 11`) advances `StateCursor` cleanly!
    stage_tx.send(2).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .session("t1")
            .and_then(|s| s.state_event())
            .is_some_and(|st| st.generation == 2 && st.ver == 1 && st.title == "gen2-v1")
            && sessions
                .screen("t1")
                .is_some_and(|s| screen_text(s).contains("NEW-GEN"))
    }));

    drop(sessions);
    let _ = server.join();
}

/// Group 2 (`rmuxai-lead` post-unsuspend authority requirement + connection-wide 1-frame
/// `Op::Suspend { all: Some(true) }`):
///
/// - Part A: Wall holds durable `Own` (`80x24`), suspends `t1`, another viewer takes `Own` and
///   resizes to `120x40` while suspended (0 wire frames sent during suspend), wall shows `t1` ->
///   pre-hide state NEVER wins; post-unsuspend `EVENT state` + `REPAINT` drives `Attach`,
///   `owner: handset`, `120x40`, clears `was_durable_owner`, and emits 0 stale `resize`/`take`.
/// - Part B: 20 handles on 1 hub -> `set_window_suspended(true/false)` emits **1** connection-wide
///   `Op::Suspend { all: Some(true) }` frame each way (NOT 20!).
#[test]
fn rmuxai_lead_suspend_unsuspend_authority_and_connection_wide_all_frame() {
    let scratch = ScratchDir::new("susp");
    let sock_path = scratch.socket("termd-susp.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let (allow_unsuspend_reply_tx, allow_unsuspend_reply_rx) = mpsc::channel::<()>();
    let (suspend_true_seen_tx, suspend_true_seen_rx) = mpsc::channel::<()>();
    let (unsuspend_seen_tx, unsuspend_seen_rx) = mpsc::channel::<()>();
    let (all_unsuspend_seen_tx, all_unsuspend_seen_rx) = mpsc::channel::<()>();
    let recorded_ops: Arc<Mutex<Vec<(String, serde_json::Value)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let recorded_bg = Arc::clone(&recorded_ops);

    let server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        send_welcome_1_10(&mut s, "susp-inst", 1, 10);

        let mut next_h = 1u32;
        let mut t1_handle = 0u32;
        while let Some(f) = read_frame(&mut s, &mut dec) {
            if f.ty != ty::REQUEST {
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap();
            let op = v["op"].as_str().unwrap_or("").to_owned();
            recorded_bg.lock().unwrap().push((op.clone(), v.clone()));

            match op.as_str() {
                "status_follow" => send_reply(&mut s, req, serde_json::json!({"interval_ms": 500})),
                "subscribe" => {
                    let h = next_h;
                    next_h += 1;
                    let tid = v["id"].as_str().unwrap_or("");
                    if tid == "t1" {
                        t1_handle = h;
                    }
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({
                            "handle": h, "role": "own", "seq": 1, "cols": 80, "rows": 24,
                            "generation": 1, "created_at": 100 + u64::from(h)
                        }),
                    );
                    send_state(
                        &mut s,
                        h,
                        1,
                        1,
                        100 + u64::from(h),
                        80,
                        24,
                        tid,
                        Some(&OwnerInfo {
                            conn: 10,
                            client: "wall".into(),
                            transient: false,
                        }),
                        10,
                        Role::Own,
                        false,
                        None,
                        false,
                        None,
                    );
                    send_repaint(&mut s, h, 80, 24, format!("INIT-{tid}").as_bytes());
                }
                "suspend" => {
                    let suspended = v["suspended"].as_bool().unwrap();
                    let is_all = v["all"].as_bool() == Some(true);
                    if is_all && !suspended {
                        send_reply(&mut s, req, serde_json::json!({}));
                        let _ = all_unsuspend_seen_tx.send(());
                    } else if !is_all && v["handle"].as_u64() == Some(u64::from(t1_handle)) {
                        if suspended {
                            // While suspended, handset takes Own and resizes to 120x40; per v2,
                            // ZERO frames are sent to this suspended subscriber!
                            send_reply(&mut s, req, serde_json::json!({}));
                            let _ = suspend_true_seen_tx.send(());
                        } else {
                            let _ = unsuspend_seen_tx.send(());
                            // Hold post-unsuspend state briefly while client tests that stale
                            // pre-hide `resize`/`take` calls are blocked!
                            let _ = allow_unsuspend_reply_rx.recv_timeout(Duration::from_secs(5));
                            // Match real `g3d-termd` ordering (PROTOCOL.md §suspend): queue
                            // post-unsuspend `EVENT state` + `REPAINT` BEFORE replying `ok`!
                            send_state(
                                &mut s,
                                t1_handle,
                                7,
                                1,
                                101,
                                120,
                                40,
                                "handset-title",
                                Some(&OwnerInfo {
                                    conn: 99,
                                    client: "handset".into(),
                                    transient: false,
                                }),
                                10,
                                Role::Attach,
                                false,
                                None,
                                false,
                                Some("take"),
                            );
                            send_repaint(&mut s, t1_handle, 120, 40, b"HANDSET-120x40");
                            send_reply(&mut s, req, serde_json::json!({}));
                        }
                    } else {
                        send_reply(&mut s, req, serde_json::json!({}));
                    }
                }
                "sync" => send_reply(&mut s, req, serde_json::json!({"seq": 1})),
                _ => send_reply(&mut s, req, serde_json::json!({})),
            }
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_with(
        &Target::socket(&sock_path),
        HubOptions::default(),
        wake.waker(),
    )
    .unwrap();

    // Part A: durable Own (80x24) -> suspend -> handset takes & resizes to 120x40 -> unsuspend.
    sessions.adopt("t1").unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.role("t1") == Some(Role::Own)
            && sessions.session("t1").unwrap().was_durable_owner()
            && sessions
                .screen("t1")
                .is_some_and(|s| screen_text(s).contains("INIT-t1"))
    }));

    sessions.panel_hidden("t1");
    suspend_true_seen_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("server must receive Op::Suspend(true) for t1");

    // Show `t1`: `awaiting_unsuspend_state` arms immediately; stale pre-hide resize/take MUST be
    // suppressed before post-unsuspend `EVENT state` lands!
    sessions.panel_shown("t1");
    assert!(
        sessions
            .session("t1")
            .unwrap()
            .is_awaiting_unsuspend_state(),
        "panel_shown must arm awaiting_unsuspend_state until post-unsuspend EVENT state arrives"
    );
    sessions.resize("t1", 80, 24);
    sessions.take("t1", TakeOptions::default());
    unsuspend_seen_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("server must receive Op::Suspend(false) for t1");

    // Release authoritative post-unsuspend `EVENT state` (Attach, handset, 120x40) + `REPAINT`.
    allow_unsuspend_reply_tx.send(()).unwrap();
    let mut post_unsuspend_state = None;
    let mut refusals: Vec<String> = Vec::new();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            match n {
                News::State { id, state } if id == "t1" && state.ver == 7 => {
                    post_unsuspend_state = Some(*state);
                }
                News::TakeRefused { id, code, .. } if id == "t1" => {
                    refusals.push(code);
                }
                _ => {}
            }
        }
        post_unsuspend_state.is_some()
            && refusals.iter().any(|c| c == code::BUSY)
            && refusals.iter().any(|c| c == code::NOT_OWNER)
            && sessions.screen("t1").is_some_and(|s| {
                (s.cols, s.rows) == (120, 40) && screen_text(s).contains("HANDSET-120x40")
            })
    }));

    let st = post_unsuspend_state.unwrap();
    assert_eq!(sessions.role("t1"), Some(Role::Attach));
    assert_eq!(
        sessions.owner("t1").map(|o| o.client.as_str()),
        Some("handset")
    );
    assert!(
        !sessions.session("t1").unwrap().was_durable_owner(),
        "post-unsuspend preemption must clear was_durable_owner"
    );
    assert!(!sessions
        .session("t1")
        .unwrap()
        .is_awaiting_unsuspend_state());

    // Verify ZERO stale `resize` or `take` ops were ever sent on the wire!
    {
        let ops = recorded_ops.lock().unwrap();
        assert!(
            !ops.iter().any(|(op, _)| op == "resize" || op == "take"),
            "stale pre-hide state must NEVER send resize/take: {ops:?}"
        );
    }

    // Feed `News::State` into a real `wall_core::wall::Wall` and verify wall adopts Attach +
    // handset owner + 120x40!
    let mut wall = wall_core::wall::Wall::in_memory(wall_core::wall::WallOptions::default());
    wall.terminal_appeared(wall_core::wall::TerminalAppeared::adopted("t1", 80, 24));
    wall.terminal_state_updated(
        "t1",
        wall_core::wall::TerminalStateUpdate {
            role: st.you.role,
            owner: st.owner,
            last_writer: st.last_writer,
            cols: u32::from(st.cols),
            rows: u32::from(st.rows),
            title: Some(&st.title),
            modes: None,
        },
    );
    let entry = wall.model().terminal("t1").unwrap();
    assert_eq!(entry.role, Role::Attach);
    assert_eq!(
        entry.owner.as_ref().map(|o| o.client.as_str()),
        Some("handset")
    );
    assert_eq!((entry.cols, entry.rows), (120, 40));

    // Part B: 20 handles on 1 hub -> `set_window_suspended(true/false)` emits EXACTLY 1
    // connection-wide `Op::Suspend { all: Some(true) }` frame each way (NOT 20!).
    for i in 2..=20 {
        sessions.adopt(&format!("t{i}")).unwrap();
    }
    recorded_ops.lock().unwrap().clear();

    sessions.set_window_suspended(true);
    sessions.set_window_suspended(false);
    all_unsuspend_seen_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("server must receive connection-wide Op::Suspend(all=true, suspended=false)");

    let suspends: Vec<serde_json::Value> = recorded_ops
        .lock()
        .unwrap()
        .iter()
        .filter(|(op, _)| op == "suspend")
        .map(|(_, v)| v.clone())
        .collect();
    assert_eq!(
        suspends.len(),
        2,
        "20 handles on 1 hub must send 1 suspend(all=true) + 1 unsuspend(all=true), got {}: {suspends:?}",
        suspends.len()
    );
    assert_eq!(suspends[0]["all"], serde_json::json!(true));
    assert_eq!(suspends[0]["suspended"], serde_json::json!(true));
    assert!(suspends[0].get("handle").is_none());
    assert_eq!(suspends[1]["all"], serde_json::json!(true));
    assert_eq!(suspends[1]["suspended"], serde_json::json!(false));
    assert!(suspends[1].get("handle").is_none());

    drop(sessions);
    let _ = server.join();
}

/// Group 3a: Single ownership-recovery controller — transient lease recall fires once on
/// same-generation reconnect AND clears on ALL 7 reset points.
#[test]
fn ownership_recovery_transient_recall_and_all_7_reset_points() {
    let scratch = ScratchDir::new("recall7");
    let sock_path = scratch.socket("termd-rec7.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let (step_tx, step_rx) = mpsc::channel::<u8>();
    let recall_count = Arc::new(AtomicUsize::new(0));
    let recall_count_bg = Arc::clone(&recall_count);

    let server = thread::spawn(move || {
        // Conn 1 (gen 1): grants transient lease -> planned restart -> Conn 2 (gen 1) recalls once!
        // Then tests reset points (1) durable Own & Watch, (2) live preemption, (3) release error,
        // (5) recall refusal, (6) EVENT closed, (7) hidden panel, and (4) gen bump!
        let (mut s1, _) = listener.accept().unwrap();
        let mut dec1 = FrameDecoder::default();
        let _ = read_frame(&mut s1, &mut dec1).unwrap();
        send_welcome_1_10(&mut s1, "rec-inst", 1, 10);

        let mut handles: BTreeMap<String, u32> = BTreeMap::new();
        let mut next_h = 1u32;
        while let Some(f) = read_frame(&mut s1, &mut dec1) {
            if f.ty != ty::REQUEST {
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap();
            match v["op"].as_str() {
                Some("status_follow") => {
                    send_reply(&mut s1, req, serde_json::json!({"interval_ms": 500}))
                }
                Some("subscribe") => {
                    let tid = v["id"].as_str().unwrap().to_owned();
                    let h = next_h;
                    next_h += 1;
                    handles.insert(tid.clone(), h);
                    let lease = format!("lease-{tid}");
                    send_reply(
                        &mut s1,
                        req,
                        serde_json::json!({
                            "handle": h, "role": "own", "transient": true, "lease": lease,
                            "seq": 1, "cols": 90, "rows": 26, "generation": 1, "created_at": 1
                        }),
                    );
                    send_state(
                        &mut s1,
                        h,
                        1,
                        1,
                        1,
                        90,
                        26,
                        &tid,
                        Some(&OwnerInfo {
                            conn: 10,
                            client: "wall".into(),
                            transient: true,
                        }),
                        10,
                        Role::Own,
                        true,
                        Some(&lease),
                        false,
                        None,
                    );
                    send_repaint(&mut s1, h, 90, 26, b"LEASED");
                }
                Some("release") => {
                    // Reset point (3): even a wire error reply on explicit release clears lease!
                    send_reply_err(&mut s1, req, &WireError::new("failed", "release err"));
                }
                Some("sync") => {
                    send_reply(&mut s1, req, serde_json::json!({"seq": 1}));
                    match step_rx.recv_timeout(Duration::from_secs(5)) {
                        Ok(1) => {
                            // Exercise reset points (1) durable Own on `r1_dur`, (1b) Watch on `r1_watch`,
                            // (2) live preemption on `r2_preempt`, (6) closed on `r6_closed`.
                            let h_dur = handles["r1_dur"];
                            send_state(
                                &mut s1,
                                h_dur,
                                2,
                                1,
                                1,
                                90,
                                26,
                                "r1_dur",
                                Some(&OwnerInfo {
                                    conn: 10,
                                    client: "wall".into(),
                                    transient: false,
                                }),
                                10,
                                Role::Own,
                                false,
                                None,
                                false,
                                Some("take"),
                            );
                            let h_watch = handles["r1_watch"];
                            send_state(
                                &mut s1,
                                h_watch,
                                2,
                                1,
                                1,
                                90,
                                26,
                                "r1_watch",
                                None,
                                10,
                                Role::Watch,
                                false,
                                None,
                                false,
                                None,
                            );
                            let h_pre = handles["r2_preempt"];
                            send_state(
                                &mut s1,
                                h_pre,
                                2,
                                1,
                                1,
                                90,
                                26,
                                "r2_preempt",
                                Some(&OwnerInfo {
                                    conn: 77,
                                    client: "other".into(),
                                    transient: false,
                                }),
                                10,
                                Role::Attach,
                                false,
                                None,
                                false,
                                Some("take"),
                            );
                            let h_closed = handles["r6_closed"];
                            send_event(&mut s1, h_closed, serde_json::json!({"ev": "closed"}));
                        }
                        Ok(2) => {
                            // Restart at SAME gen 1: `t_recall` (visible, leased) and `r5_refuse`
                            // recall; `r7_hidden` (hidden) MUST NOT recall!
                            let _ = s1.write_all(&frame::encode_json(
                                ty::ERROR,
                                0,
                                &WireError::new(code::RESTART, "same-gen restart"),
                            ));
                            drop(s1);
                            break;
                        }
                        _ => break,
                    }
                }
                _ => send_reply(&mut s1, req, serde_json::json!({})),
            }
        }

        // Conn 2 (SAME gen 1): answer pipelined re-subscribes as `Attach`.
        let (mut s2, _) = listener.accept().unwrap();
        let mut dec2 = FrameDecoder::default();
        let _ = read_frame(&mut s2, &mut dec2).unwrap();
        send_welcome_1_10(&mut s2, "rec-inst", 1, 20);

        let mut by_handle: BTreeMap<u32, String> = BTreeMap::new();
        while let Some(f) = read_frame(&mut s2, &mut dec2) {
            if f.ty != ty::REQUEST {
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap();
            match v["op"].as_str() {
                Some("subscribe") => {
                    let tid = v["id"].as_str().unwrap().to_owned();
                    let h = *handles.get(&tid).unwrap();
                    by_handle.insert(h, tid.clone());
                    let susp = v["suspended"].as_bool().unwrap_or(false);
                    send_reply(
                        &mut s2,
                        req,
                        serde_json::json!({
                            "handle": h, "role": "attach", "seq": 2, "cols": 80, "rows": 24,
                            "generation": 1, "created_at": 1
                        }),
                    );
                    send_state(
                        &mut s2,
                        h,
                        5,
                        1,
                        1,
                        80,
                        24,
                        &tid,
                        None,
                        20,
                        Role::Attach,
                        false,
                        None,
                        susp,
                        None,
                    );
                    if !susp {
                        send_repaint(&mut s2, h, 80, 24, b"RECONN-GEN1");
                    }
                }
                Some("take") if v["recall"].as_bool() == Some(true) => {
                    let h = v["handle"].as_u64().unwrap() as u32;
                    let tid = by_handle.get(&h).map(String::as_str).unwrap_or("");
                    recall_count_bg.fetch_add(1, Ordering::AcqRel);
                    if tid == "t_recall" {
                        send_reply(
                            &mut s2,
                            req,
                            serde_json::json!({"role": "own", "transient": true, "lease": "lease-t_recall"}),
                        );
                        send_state(
                            &mut s2,
                            h,
                            6,
                            1,
                            1,
                            90,
                            26,
                            tid,
                            Some(&OwnerInfo {
                                conn: 20,
                                client: "wall".into(),
                                transient: true,
                            }),
                            20,
                            Role::Own,
                            true,
                            Some("lease-t_recall"),
                            false,
                            Some("recall"),
                        );
                    } else if tid == "r5_refuse" {
                        // Reset point (5): `no_lease` refusal clears `cached_lease`!
                        send_reply_err(&mut s2, req, &WireError::new("no_lease", "expired"));
                    } else {
                        panic!("unexpected recall for {tid}: {v}");
                    }
                }
                Some("sync") => {
                    send_reply(&mut s2, req, serde_json::json!({"seq": 2}));
                    if step_rx.recv_timeout(Duration::from_secs(5)).ok() == Some(3) {
                        // Reset point (4): generation bump (gen 1 -> gen 2) clears `t_recall` lease!
                        let _ = s2.write_all(&frame::encode_json(
                            ty::ERROR,
                            0,
                            &WireError::new(code::RESTART, "gen bump"),
                        ));
                        drop(s2);
                        break;
                    }
                }
                Some("status_follow") => {
                    send_reply(&mut s2, req, serde_json::json!({"interval_ms": 500}))
                }
                _ => send_reply(&mut s2, req, serde_json::json!({})),
            }
        }

        // Conn 3 (gen 2): `t_recall` must clear its gen-1 lease and send ZERO recalls!
        let (mut s3, _) = listener.accept().unwrap();
        let mut dec3 = FrameDecoder::default();
        let _ = read_frame(&mut s3, &mut dec3).unwrap();
        send_welcome_1_10(&mut s3, "rec-inst", 2, 30);
        while let Some(f) = read_frame(&mut s3, &mut dec3) {
            if f.ty != ty::REQUEST {
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap();
            match v["op"].as_str() {
                Some("subscribe") => {
                    let tid = v["id"].as_str().unwrap().to_owned();
                    let h = *handles.get(&tid).unwrap();
                    let susp = v["suspended"].as_bool().unwrap_or(false);
                    send_reply(
                        &mut s3,
                        req,
                        serde_json::json!({
                            "handle": h, "role": "attach", "seq": 3, "cols": 80, "rows": 24,
                            "generation": 2, "created_at": 1
                        }),
                    );
                    send_state(
                        &mut s3,
                        h,
                        9,
                        2,
                        1,
                        80,
                        24,
                        &tid,
                        None,
                        30,
                        Role::Attach,
                        false,
                        None,
                        susp,
                        None,
                    );
                    if !susp {
                        send_repaint(&mut s3, h, 80, 24, b"RECONN-GEN2");
                    }
                }
                Some("take") if v["recall"].as_bool() == Some(true) => {
                    panic!("gen-2 reconnect must NOT fire stale gen-1 recall: {v}");
                }
                Some("status_follow") => {
                    send_reply(&mut s3, req, serde_json::json!({"interval_ms": 500}))
                }
                _ => send_reply(&mut s3, req, serde_json::json!({})),
            }
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_with(
        &Target::socket(&sock_path),
        HubOptions::default(),
        wake.waker(),
    )
    .unwrap();

    for id in [
        "t_recall",
        "r1_dur",
        "r1_watch",
        "r2_preempt",
        "r3_release",
        "r5_refuse",
        "r6_closed",
        "r7_hidden",
    ] {
        sessions.adopt(id).unwrap();
    }
    assert!(wake.wait_until(Duration::from_secs(15), || {
        sessions.pump();
        [
            "t_recall",
            "r1_dur",
            "r1_watch",
            "r2_preempt",
            "r3_release",
            "r5_refuse",
            "r6_closed",
            "r7_hidden",
        ]
        .iter()
        .all(|id| {
            sessions
                .session(id)
                .is_some_and(|s| s.state_cursor().is_some())
                && sessions.cached_lease(id).is_some()
        })
    }));

    // Reset point (3): explicit release (even with error reply) clears `r3_release`'s lease.
    let _ = sessions.release_sync("r3_release", None);
    // Reset point (7): hiding `r7_hidden` clears its lease immediately.
    sessions.panel_hidden("r7_hidden");

    // Trigger reset points (1), (2), (6) on server.
    step_tx.send(1).unwrap();
    let _ = sessions.sync_input("t_recall").unwrap();
    assert!(
        wake.wait_until(Duration::from_secs(15), || {
            sessions.pump();
            sessions.cached_lease("r1_dur").is_none()
                && sessions.cached_lease("r1_watch").is_none()
                && sessions.cached_lease("r2_preempt").is_none()
                && sessions.cached_lease("r3_release").is_none()
                && sessions.cached_lease("r7_hidden").is_none()
                && sessions.session("r6_closed").is_none()
        }),
        "reset points failed: r1_dur={:?} r1_watch={:?} r2_preempt={:?} r3_release={:?} r7_hidden={:?} r6_closed_present={}",
        sessions.cached_lease("r1_dur"),
        sessions.cached_lease("r1_watch"),
        sessions.cached_lease("r2_preempt"),
        sessions.cached_lease("r3_release"),
        sessions.cached_lease("r7_hidden"),
        sessions.session("r6_closed").is_some(),
    );

    // Same-gen restart: `t_recall` recalls & regains transient Own; `r5_refuse` hits reset point
    // (5) `no_lease` and clears `cached_lease`; `r7_hidden` does NOT recall!
    step_tx.send(2).unwrap();
    let _ = sessions.sync_input("t_recall");
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.is_transient_owner("t_recall")
            && sessions.cached_lease("r5_refuse").is_none()
            && recall_count.load(Ordering::Acquire) == 2
    }));

    // Reset point (4): generation bump (1 -> 2) clears `t_recall`'s gen-1 lease with 0 recalls!
    step_tx.send(3).unwrap();
    let _ = sessions.sync_input("t_recall");
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        matches!(
            sessions.conn_state("t_recall"),
            Some(PanelConnState::Live { generation: 2, .. })
        ) && sessions.cached_lease("t_recall").is_none()
    }));
    assert_eq!(recall_count.load(Ordering::Acquire), 2);

    drop(sessions);
    let _ = server.join();
}

/// Group 3b: Durable owner wake reclaim — after silent drop/EOF, vacant terminal sends ONE
/// `take(if_vacant: true, transient: false)`, whereas an occupied terminal stays `Attach`, clears
/// `was_durable_owner`, and NEVER steals.
#[test]
fn ownership_recovery_durable_owner_wake_reclaim_vacant_vs_occupied() {
    let scratch = ScratchDir::new("durrec");
    let sock_path = scratch.socket("termd-durrec.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let (drop_tx, drop_rx) = mpsc::channel::<()>();
    let take_targets: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let take_targets_bg = Arc::clone(&take_targets);

    let server = thread::spawn(move || {
        // Conn 1: both `vacant` and `taken` start as durable `Role::Own`.
        let (mut s1, _) = listener.accept().unwrap();
        let mut dec1 = FrameDecoder::default();
        let _ = read_frame(&mut s1, &mut dec1).unwrap();
        send_welcome_1_10(&mut s1, "dur-inst", 1, 10);

        let mut handles: BTreeMap<String, u32> = BTreeMap::new();
        let mut next_h = 1u32;
        while let Some(f) = read_frame(&mut s1, &mut dec1) {
            if f.ty != ty::REQUEST {
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap();
            match v["op"].as_str() {
                Some("status_follow") => {
                    send_reply(&mut s1, req, serde_json::json!({"interval_ms": 500}))
                }
                Some("subscribe") => {
                    let tid = v["id"].as_str().unwrap().to_owned();
                    let h = next_h;
                    next_h += 1;
                    handles.insert(tid.clone(), h);
                    send_reply(
                        &mut s1,
                        req,
                        serde_json::json!({
                            "handle": h, "role": "own", "seq": 1, "cols": 80, "rows": 24,
                            "generation": 1, "created_at": 1
                        }),
                    );
                    send_state(
                        &mut s1,
                        h,
                        1,
                        1,
                        1,
                        80,
                        24,
                        &tid,
                        Some(&OwnerInfo {
                            conn: 10,
                            client: "wall".into(),
                            transient: false,
                        }),
                        10,
                        Role::Own,
                        false,
                        None,
                        false,
                        None,
                    );
                    send_repaint(&mut s1, h, 80, 24, b"BEFORE-SLEEP");
                    if handles.len() == 2 {
                        break;
                    }
                }
                _ => send_reply(&mut s1, req, serde_json::json!({})),
            }
        }
        drop_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // Bare EOF (simulates silent drop / sleep; termd ran Detach).
        drop(s1);

        // Conn 2: `vacant` has `owner: None`; `taken` has `owner: Some(mobile)`.
        let (mut s2, _) = listener.accept().unwrap();
        let mut dec2 = FrameDecoder::default();
        let _ = read_frame(&mut s2, &mut dec2).unwrap();
        send_welcome_1_10(&mut s2, "dur-inst", 1, 20);
        let mut by_h: BTreeMap<u32, String> = BTreeMap::new();
        while let Some(f) = read_frame(&mut s2, &mut dec2) {
            if f.ty != ty::REQUEST {
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap();
            match v["op"].as_str() {
                Some("subscribe") => {
                    let tid = v["id"].as_str().unwrap().to_owned();
                    let h = handles[&tid];
                    by_h.insert(h, tid.clone());
                    // On `state_events: true` reconnect, client ALWAYS re-subscribes as Attach!
                    assert_eq!(v["role"], serde_json::json!("attach"));
                    send_reply(
                        &mut s2,
                        req,
                        serde_json::json!({
                            "handle": h, "role": "attach", "seq": 2, "cols": 80, "rows": 24,
                            "generation": 1, "created_at": 1
                        }),
                    );
                    let owner = (tid == "taken").then(|| OwnerInfo {
                        conn: 88,
                        client: "mobile".into(),
                        transient: false,
                    });
                    send_state(
                        &mut s2,
                        h,
                        3,
                        1,
                        1,
                        80,
                        24,
                        &tid,
                        owner.as_ref(),
                        20,
                        Role::Attach,
                        false,
                        None,
                        false,
                        None,
                    );
                    send_repaint(&mut s2, h, 80, 24, b"AFTER-WAKE");
                }
                Some("take") => {
                    let h = v["handle"].as_u64().unwrap() as u32;
                    let tid = by_h[&h].clone();
                    assert_eq!(v["if_vacant"], serde_json::json!(true));
                    assert!(v["transient"].as_bool() != Some(true));
                    take_targets_bg.lock().unwrap().push(tid.clone());
                    send_reply(&mut s2, req, serde_json::json!({"role": "own"}));
                    send_state(
                        &mut s2,
                        h,
                        4,
                        1,
                        1,
                        80,
                        24,
                        &tid,
                        Some(&OwnerInfo {
                            conn: 20,
                            client: "wall".into(),
                            transient: false,
                        }),
                        20,
                        Role::Own,
                        false,
                        None,
                        false,
                        Some("take"),
                    );
                }
                Some("status_follow") => {
                    send_reply(&mut s2, req, serde_json::json!({"interval_ms": 500}))
                }
                Some("sync") => send_reply(&mut s2, req, serde_json::json!({"seq": 2})),
                _ => send_reply(&mut s2, req, serde_json::json!({})),
            }
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_with(
        &Target::socket(&sock_path),
        HubOptions::default(),
        wake.waker(),
    )
    .unwrap();
    sessions.adopt("vacant").unwrap();
    sessions.adopt("taken").unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.session("vacant").unwrap().was_durable_owner()
            && sessions.session("taken").unwrap().was_durable_owner()
    }));

    drop_tx.send(()).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.role("vacant") == Some(Role::Own)
            && sessions
                .screen("vacant")
                .is_some_and(|s| screen_text(s).contains("AFTER-WAKE"))
            && sessions
                .session("vacant")
                .and_then(|s| s.state_event())
                .is_some_and(|st| st.ver == 4)
            && sessions.role("taken") == Some(Role::Attach)
            && !sessions.session("taken").unwrap().was_durable_owner()
            && sessions.owner("taken").map(|o| o.client.as_str()) == Some("mobile")
            && sessions
                .screen("taken")
                .is_some_and(|s| screen_text(s).contains("AFTER-WAKE"))
    }));
    // Sync barrier proves no queued `take` for `taken` exists!
    let _ = sessions.sync_input("taken").unwrap();
    assert_eq!(
        *take_targets.lock().unwrap(),
        vec!["vacant".to_owned()],
        "must reclaim ONLY vacant terminal and NEVER steal occupied terminal"
    );

    drop(sessions);
    let _ = server.join();
}

/// Group 5a + 5b: A2 fail-loud `BusStreamUnavailable` when `stream.sock` is absent at boot, and
/// `Timeout` enters `Lost(LostReason::Timeout)` with ZERO automatic redials until manual Retry!
#[test]
fn bus_stream_unavailable_fails_loud_and_timeout_never_auto_redials() {
    let scratch = ScratchDir::new("a2to");
    let prim_sock = scratch.socket("termd-prim.sock");
    let (prim_srv, prim_stop) = spawn_idle_primary(prim_sock.clone());
    let absent_sock = scratch.socket("absent-stream.sock");

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_with(
        &Target::socket(&prim_sock),
        HubOptions::default(),
        wake.waker(),
    )
    .unwrap();

    // Part A (A2): absent `stream.sock` fails loud with `BusStreamUnavailable` (never silent
    // endless `Reconnecting` and NEVER allows SSH fallback!).
    sessions.set_remote_stream_socket(absent_sock.clone());
    let out = sessions
        .attach_remote_restored("peer-b/agents/agent-a2")
        .unwrap();
    assert_eq!(out, RemoteAttachOutcome::Pending);
    let mut fail_err = None;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            if let News::RemoteAttachFailed {
                id,
                error,
                restored: true,
            } = n
            {
                if id == "peer-b/agents/agent-a2" {
                    fail_err = Some(error);
                }
            }
        }
        fail_err.is_some()
    }));
    let err = fail_err.unwrap();
    assert!(
        matches!(err, RemoteAttachError::BusStreamUnavailable(_)),
        "A2 must fail loud with BusStreamUnavailable, got {err:?}"
    );
    assert!(
        !err.allows_unlinked_fallback(),
        "BusStreamUnavailable must NEVER fall back to SSH"
    );

    // Part B (`Timeout` zero auto-redial): mock `stream.sock` answers 1st dial with `timeout`,
    // then 2nd dial (only after manual `retry_terminal`) succeeds!
    let to_sock = scratch.socket("timeout-stream.sock");
    let listener = UnixListener::bind(&to_sock).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let dial_count = Arc::new(AtomicUsize::new(0));
    let dial_count_bg = Arc::clone(&dial_count);

    let stream_srv = thread::spawn(move || {
        listener.set_nonblocking(true).ok();
        let mut threads = Vec::new();
        while !stop_bg.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut s, _)) => {
                    s.set_nonblocking(false).ok();
                    let dial_count_c = Arc::clone(&dial_count_bg);
                    threads.push(thread::spawn(move || {
                        let Some(req) = read_json_line(&mut s) else {
                            return;
                        };
                        match req["op"].as_str() {
                            Some("watch_links") => {
                                let _ = s.write_all(
                                    b"{\"ev\":\"bus\",\"up\":true}\n{\"ev\":\"link\",\"host\":\"peer-t\",\"up\":true,\"ver\":1}\n",
                                );
                                let mut sink = [0u8; 64];
                                while matches!(s.read(&mut sink), Ok(n) if n > 0) {}
                            }
                            Some("dial") => {
                                if req["host"].as_str() != Some("peer-t") {
                                    let _ = s.write_all(
                                        b"{\"ok\":false,\"code\":\"no_host\",\"message\":\"not peer-t\"}\n",
                                    );
                                    return;
                                }
                                let n = dial_count_c.fetch_add(1, Ordering::AcqRel) + 1;
                                if n == 1 {
                                    let _ = s.write_all(
                                        b"{\"ok\":false,\"code\":\"timeout\",\"message\":\"dial timed out\"}\n",
                                    );
                                    return;
                                }
                                let _ = s.write_all(b"{\"ok\":true}\n");
                                let mut dec = FrameDecoder::default();
                                let _ = read_frame(&mut s, &mut dec);
                                send_welcome_1_10(&mut s, "peer-t-1", 1, 1);
                                while let Some(f) = read_frame(&mut s, &mut dec) {
                                    if f.ty != ty::REQUEST {
                                        continue;
                                    }
                                    let v: serde_json::Value =
                                        serde_json::from_slice(&f.payload).unwrap();
                                    let r = v["req"].as_u64().unwrap();
                                    if v["op"].as_str() == Some("subscribe") {
                                        send_reply(
                                            &mut s,
                                            r,
                                            serde_json::json!({
                                                "handle": 1, "role": "attach", "seq": 1,
                                                "cols": 80, "rows": 24, "generation": 1, "created_at": 1
                                            }),
                                        );
                                        send_state(
                                            &mut s,
                                            1,
                                            1,
                                            1,
                                            1,
                                            80,
                                            24,
                                            "ok",
                                            None,
                                            1,
                                            Role::Attach,
                                            false,
                                            None,
                                            false,
                                            None,
                                        );
                                        send_repaint(&mut s, 1, 80, 24, b"RETRY-OK");
                                    } else {
                                        send_reply(&mut s, r, serde_json::json!({}));
                                    }
                                }
                            }
                            _ => {
                                let _ = s.write_all(b"{\"ok\":true}\n");
                            }
                        }
                    }));
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::yield_now(),
                Err(_) => break,
            }
        }
        for t in threads {
            let _ = t.join();
        }
    });

    sessions.set_remote_stream_socket(to_sock);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.is_bus_stream_serving() && sessions.bus_host_link_up("peer-t") == Some(true)
    }));

    let _ = sessions
        .attach_remote_restored("peer-t/agents/agent-to")
        .unwrap();
    let mut got_timeout = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            if matches!(
                n,
                News::RemoteAttachFailed {
                    id,
                    error: RemoteAttachError::Timeout(_),
                    restored: true
                } if id == "peer-t/agents/agent-to"
            ) {
                got_timeout = true;
            }
        }
        got_timeout
    }));
    // Wait across a bounded window on `wake` to prove ZERO background `term-bus-dial` threads
    // accept a second dial after `Timeout`!
    assert!(
        !wake.wait_until(Duration::from_millis(80), || {
            sessions.pump();
            dial_count.load(Ordering::Acquire) > 1
        }),
        "Timeout must NEVER auto-redial without manual Retry or HostLink(up)"
    );
    assert_eq!(dial_count.load(Ordering::Acquire), 1);

    // Explicit `retry_terminal` dials once and succeeds!
    sessions.retry_terminal("peer-t/agents/agent-to");
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen("peer-t/agents/agent-to")
            .is_some_and(|s| screen_text(s).contains("RETRY-OK"))
    }));
    assert_eq!(dial_count.load(Ordering::Acquire), 2);

    drop(sessions);
    stop.store(true, Ordering::Release);
    let _ = stream_srv.join();
    prim_stop.store(true, Ordering::Release);
    let _ = prim_srv.join();
}

/// Group 5c (A5 + exact offline exit): 24 remote panels over bus `stream.sock` pipeline ALL 24
/// `subscribe` requests in **1 RTT** before waiting for replies (both initial boot attach AND
/// post-`HostLink(down -> up)` reconnect), clear all 24 screens to zero ghost text on
/// `HostLink(down)`, and resolve offline exits via `last_created_at` -> `WireError.ended`!
#[test]
fn bus_stream_24_handle_1_rtt_pipelined_attach_host_link_reconnect_and_exact_offline_exit() {
    const N: usize = 24;
    let scratch = ScratchDir::new("a5-24");
    let prim_sock = scratch.socket("termd-prim.sock");
    let (prim_srv, prim_stop) = spawn_idle_primary(prim_sock.clone());
    let stream_sock = scratch.socket("stream.sock");

    let listener = UnixListener::bind(&stream_sock).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let (link_cmd_tx, link_cmd_rx) = mpsc::channel::<String>();
    let link_cmd_rx = Arc::new(Mutex::new(Some(link_cmd_rx)));
    let dial_gen = Arc::new(AtomicUsize::new(0));
    let dial_gen_bg = Arc::clone(&dial_gen);
    let pipelined_counts: Arc<Mutex<Vec<usize>>> = Arc::new(Mutex::new(Vec::new()));
    let pipelined_bg = Arc::clone(&pipelined_counts);
    let seen_last_created: Arc<Mutex<BTreeMap<String, Option<u64>>>> =
        Arc::new(Mutex::new(BTreeMap::new()));
    let seen_lc_bg = Arc::clone(&seen_last_created);

    let stream_srv = thread::spawn(move || {
        listener.set_nonblocking(true).ok();
        let mut threads = Vec::new();
        while !stop_bg.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut s, _)) => {
                    s.set_nonblocking(false).ok();
                    let link_rx_slot = Arc::clone(&link_cmd_rx);
                    let dial_gen_c = Arc::clone(&dial_gen_bg);
                    let pipelined_c = Arc::clone(&pipelined_bg);
                    let seen_lc_c = Arc::clone(&seen_lc_bg);
                    threads.push(thread::spawn(move || {
                        let Some(req) = read_json_line(&mut s) else {
                            return;
                        };
                        match req["op"].as_str() {
                            Some("watch_links") => {
                                let _ = s.write_all(
                                    b"{\"ev\":\"bus\",\"up\":true}\n{\"ev\":\"link\",\"host\":\"peer-b\",\"up\":true,\"ver\":1}\n",
                                );
                                if let Some(rx) = link_rx_slot.lock().unwrap().take() {
                                    while let Ok(line) = rx.recv() {
                                        if s.write_all(line.as_bytes()).is_err() {
                                            break;
                                        }
                                    }
                                }
                            }
                            Some("dial") => {
                                assert_eq!(req["host"], serde_json::json!("peer-b"));
                                assert_eq!(req["service"], serde_json::json!("termd/agents"));
                                let attempt = dial_gen_c.fetch_add(1, Ordering::AcqRel) + 1;
                                let _ = s.write_all(b"{\"ok\":true}\n");

                                let mut dec = FrameDecoder::default();
                                let _ = read_frame(&mut s, &mut dec).unwrap(); // HELLO
                                send_welcome_1_10(&mut s, "peer-b-agents", 1, attempt as u64);

                                // Read ALL `N` pipelined `subscribe` frames BEFORE sending a single
                                // `REPLY`! If the client serialized `N × RTT`, this read loop would
                                // deadlock and time out — proving genuine 1-RTT pipelining (A5)!
                                s.set_read_timeout(Some(Duration::from_secs(5))).ok();
                                let mut batch = Vec::with_capacity(N);
                                while batch.len() < N {
                                    let Some(f) = read_frame(&mut s, &mut dec) else {
                                        return;
                                    };
                                    if f.ty != ty::REQUEST {
                                        continue;
                                    }
                                    let v: serde_json::Value =
                                        serde_json::from_slice(&f.payload).unwrap();
                                    assert_eq!(v["op"], serde_json::json!("subscribe"));
                                    batch.push(v);
                                }
                                s.set_read_timeout(None).ok();
                                pipelined_c.lock().unwrap().push(batch.len());

                                // Answer all `N` pipelined subscribes.
                                for (idx, v) in batch.into_iter().enumerate() {
                                    let r = v["req"].as_u64().unwrap();
                                    let tid = v["id"].as_str().unwrap().to_owned();
                                    let num: u64 = tid
                                        .strip_prefix("agent-")
                                        .unwrap()
                                        .parse()
                                        .unwrap();
                                    let created_at = 1000 + num;
                                    let h = (idx + 1) as u32;

                                    if attempt == 2 {
                                        seen_lc_c
                                            .lock()
                                            .unwrap()
                                            .insert(tid.clone(), v["last_created_at"].as_u64());
                                        if num == 24 {
                                            // Exact offline exit matching `last_created_at = 1024`.
                                            assert_eq!(v["last_created_at"], serde_json::json!(1024));
                                            let mut err =
                                                WireError::new(code::NO_TERMINAL, "exited offline");
                                            err.ended = Some(Box::new(term_session::EndedInfo {
                                                at_ms: 1_700_000_000_000,
                                                exit: Some(termd_client::msg::ExitStatus {
                                                    code: Some(42),
                                                    signal: None,
                                                }),
                                            }));
                                            send_reply_err(&mut s, r, &err);
                                            continue;
                                        }
                                        if num == 23 {
                                            // Gone without matching close-ring entry -> approx Ended.
                                            send_reply_err(
                                                &mut s,
                                                r,
                                                &WireError::new(code::NO_TERMINAL, "gone"),
                                            );
                                            continue;
                                        }
                                    }

                                    send_reply(
                                        &mut s,
                                        r,
                                        serde_json::json!({
                                            "handle": h, "role": "attach", "seq": 1,
                                            "cols": 80, "rows": 24, "generation": 1,
                                            "created_at": created_at
                                        }),
                                    );
                                    send_state(
                                        &mut s,
                                        h,
                                        attempt as u64,
                                        1,
                                        created_at,
                                        80,
                                        24,
                                        &tid,
                                        None,
                                        attempt as u64,
                                        Role::Attach,
                                        false,
                                        None,
                                        false,
                                        None,
                                    );
                                    let banner = if attempt == 1 {
                                        format!("BEFORE-{num:02}")
                                    } else {
                                        format!("AFTER-{num:02}")
                                    };
                                    send_repaint(&mut s, h, 80, 24, banner.as_bytes());
                                }

                                // Keep connection open until peer shuts it down.
                                while let Some(f) = read_frame(&mut s, &mut dec) {
                                    if f.ty == ty::REQUEST {
                                        let v: serde_json::Value =
                                            serde_json::from_slice(&f.payload).unwrap_or_default();
                                        let r = v["req"].as_u64().unwrap_or(0);
                                        send_reply(&mut s, r, serde_json::json!({}));
                                    }
                                }
                            }
                            _ => {
                                let _ = s.write_all(b"{\"ok\":true}\n");
                            }
                        }
                    }));
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::yield_now(),
                Err(_) => break,
            }
        }
        for t in threads {
            let _ = t.join();
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_with(
        &Target::socket(&prim_sock),
        HubOptions::default(),
        wake.waker(),
    )
    .unwrap();
    sessions.set_remote_stream_socket(stream_sock);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.is_bus_stream_serving() && sessions.bus_host_link_up("peer-b") == Some(true)
    }));

    // Queue all 24 boot-restored remote panels before calling `pump()` -> 1 dial + 1-RTT 24-sub burst!
    let ids: Vec<String> = (1..=N)
        .map(|i| format!("peer-b/agents/agent-{i:02}"))
        .collect();
    for id in &ids {
        assert_eq!(
            sessions.attach_remote_restored(id).unwrap(),
            RemoteAttachOutcome::Pending
        );
    }
    assert!(wake.wait_until(Duration::from_secs(10), || {
        sessions.pump();
        ids.iter().enumerate().all(|(idx, id)| {
            let expect = format!("BEFORE-{:02}", idx + 1);
            sessions
                .screen(id)
                .is_some_and(|s| screen_text(s).contains(&expect))
        })
    }));

    // `HostLink(down, ver: 2)` -> ALL 24 panels transition to `Reconnecting(HostOffline)` with
    // completely blank screens (zero ghost text!).
    link_cmd_tx
        .send("{\"ev\":\"link\",\"host\":\"peer-b\",\"up\":false,\"reason\":\"disconnected\",\"ver\":2}\n".into())
        .unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        ids.iter().all(|id| {
            matches!(
                sessions.conn_state(id),
                Some(PanelConnState::Reconnecting {
                    reason: ReconnectReason::HostOffline,
                    ..
                })
            ) && sessions.screen(id).is_some_and(is_screen_completely_blank)
        })
    }));

    // `HostLink(up, ver: 3)` -> 1-RTT pipelined 24-handle reconnect with `last_created_at`!
    link_cmd_tx
        .send("{\"ev\":\"link\",\"host\":\"peer-b\",\"up\":true,\"ver\":3}\n".into())
        .unwrap();
    assert!(wake.wait_until(Duration::from_secs(10), || {
        sessions.pump();
        let live_ok = (1..=22).all(|i| {
            let id = format!("peer-b/agents/agent-{i:02}");
            let expect = format!("AFTER-{i:02}");
            sessions.conn_state(&id).is_some_and(|c| c.is_live())
                && sessions.screen(&id).is_some_and(|s| {
                    let txt = screen_text(s);
                    txt.contains(&expect) && !txt.contains("BEFORE-")
                })
        });
        let exact_exit_ok = matches!(
            sessions.conn_state("peer-b/agents/agent-24"),
            Some(PanelConnState::Ended {
                exit: Some(PanelExitInfo {
                    code: Some(42),
                    signal: None
                }),
                ended_at_ms: Some(1_700_000_000_000),
                ended_at_approx: false,
                dismissible: true,
            })
        );
        let approx_exit_ok = matches!(
            sessions.conn_state("peer-b/agents/agent-23"),
            Some(PanelConnState::Ended {
                exit: None,
                ended_at_approx: true,
                dismissible: true,
                ..
            })
        );
        live_ok && exact_exit_ok && approx_exit_ok
    }));

    assert_eq!(*pipelined_counts.lock().unwrap(), vec![N, N]);
    assert_eq!(seen_last_created.lock().unwrap().len(), N);
    assert_eq!(
        seen_last_created.lock().unwrap().get("agent-01").copied(),
        Some(Some(1001))
    );

    drop(link_cmd_tx);
    drop(sessions);
    stop.store(true, Ordering::Release);
    let _ = stream_srv.join();
    prim_stop.store(true, Ordering::Release);
    let _ = prim_srv.join();
}

/// Regression test for B1, B2 (local subscribe, local restart, remote HostLink reconnect while
/// window-suspended), B3 (`wall.hide`/`wall.show` while window-suspended), R6 (deferred resize
/// dispatched once unsuspend settles when still Own), and N3 (EVENT state + REPAINT before ok).
///
/// The mock servers faithfully enforce `g3d-termd`'s orthogonal `handle_suspended || conn_suspended`
/// rule, so every one of B1–B3 fails on `e50e32c7`.
#[test]
fn two_flag_suspend_mixed_visibility_background_subscribe_and_reconnect() {
    use std::collections::HashMap;

    let scratch = ScratchDir::new("susp2flag");
    let prim_sock = scratch.socket("termd-prim.sock");
    let stream_sock = scratch.socket("stream.sock");

    let prim_listener = UnixListener::bind(&prim_sock).unwrap();
    let (restart_tx, restart_rx) = mpsc::channel::<()>();
    let (gen2_ready_tx, gen2_ready_rx) = mpsc::channel::<()>();
    let (release_gen2_unsuspend_tx, release_gen2_unsuspend_rx) = mpsc::channel::<()>();
    let (resize_seen_tx, resize_seen_rx) = mpsc::channel::<(u16, u16)>();
    let (t1_hide_while_min_tx, t1_hide_while_min_rx) = mpsc::channel::<()>();
    let (t2_show_while_min_tx, t2_show_while_min_rx) = mpsc::channel::<()>();
    let t2_frames_while_hidden = Arc::new(AtomicUsize::new(0));
    let t2_frames_bg = Arc::clone(&t2_frames_while_hidden);

    // Local primary mock modeling exact `g3d-termd` orthogonal `handle_suspended || conn_suspended`.
    let prim_srv = thread::spawn(move || {
        #[derive(Clone)]
        struct HandleState {
            id: String,
            handle_suspended: bool,
            ver: u64,
        }

        let mut gen = 0u64;
        for conn_idx in 0..2usize {
            gen += 1;
            let (mut s, _) = prim_listener.accept().unwrap();
            let mut dec = FrameDecoder::default();
            let _ = read_frame(&mut s, &mut dec).unwrap();
            send_welcome_1_10(&mut s, "ortho-prim", gen, 10 + gen);

            let mut conn_suspended = false;
            let mut handles: HashMap<u32, HandleState> = HashMap::new();
            let mut id_to_handle: HashMap<String, u32> = HashMap::new();
            let mut next_h = 1u32;
            let mut phase_tag = 0usize;

            while let Some(f) = read_frame(&mut s, &mut dec) {
                if f.ty != ty::REQUEST {
                    continue;
                }
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                let req = v["req"].as_u64().unwrap();
                match v["op"].as_str().unwrap_or("") {
                    "status_follow" => {
                        send_reply(&mut s, req, serde_json::json!({"interval_ms": 500}))
                    }
                    "subscribe" => {
                        let tid = v["id"].as_str().unwrap().to_owned();
                        let h = *id_to_handle.entry(tid.clone()).or_insert_with(|| {
                            let cur = next_h;
                            next_h += 1;
                            cur
                        });
                        let handle_suspended = v["suspended"].as_bool().unwrap_or(false);
                        let st = HandleState {
                            id: tid.clone(),
                            handle_suspended,
                            ver: 1,
                        };
                        let eff_susp = handle_suspended || conn_suspended;
                        handles.insert(h, st);
                        if conn_idx == 1 && handles.len() == 3 {
                            // Verify B2b reconnect burst preserved orthogonal flags on gen 2!
                            assert!(
                                conn_suspended,
                                "B2b: reconnect while window-suspended must restore conn_suspended=true BEFORE subscribes"
                            );
                            for hs in handles.values() {
                                if hs.id == "t1" {
                                    assert!(
                                        hs.handle_suspended,
                                        "B2b: hidden t1 must stay handle_suspended=true on reconnect"
                                    );
                                } else {
                                    assert!(
                                        !hs.handle_suspended,
                                        "B2b: visible {} must NOT become handle_suspended on reconnect",
                                        hs.id
                                    );
                                }
                            }
                            let _ = gen2_ready_tx.send(());
                        }
                        send_reply(
                            &mut s,
                            req,
                            serde_json::json!({
                                "handle": h, "role": "own", "seq": 1, "cols": 80, "rows": 24,
                                "generation": gen, "created_at": 200 + u64::from(h)
                            }),
                        );
                        if !eff_susp {
                            send_state(
                                &mut s,
                                h,
                                1,
                                gen,
                                200 + u64::from(h),
                                80,
                                24,
                                &tid,
                                Some(&OwnerInfo {
                                    conn: 10 + gen,
                                    client: "wall".into(),
                                    transient: false,
                                }),
                                10 + gen,
                                Role::Own,
                                false,
                                None,
                                false,
                                None,
                            );
                            send_repaint(
                                &mut s,
                                h,
                                80,
                                24,
                                format!("INIT-G{gen}-{tid}").as_bytes(),
                            );
                        }
                    }
                    "suspend" => {
                        let suspended = v["suspended"].as_bool().unwrap();
                        let is_all = v["all"].as_bool() == Some(true);
                        if is_all {
                            let prev_conn = conn_suspended;
                            conn_suspended = suspended;
                            if prev_conn && !conn_suspended {
                                if conn_idx == 1 {
                                    // Deterministic barrier so the test observes
                                    // `is_awaiting_unsuspend_state() == true` and queues R6's
                                    // deferred resize BEFORE the server delivers post-unsuspend
                                    // `EVENT state` + `REPAINT`.
                                    let _ = release_gen2_unsuspend_rx
                                        .recv_timeout(Duration::from_secs(15));
                                }
                                phase_tag += 1;
                                // Deliver post-unsuspend EVENT state + REPAINT BEFORE `ok` ONLY
                                // for handles whose `handle_suspended == false`!
                                let mut keys: Vec<u32> = handles.keys().copied().collect();
                                keys.sort();
                                for h in keys {
                                    let st = handles.get_mut(&h).unwrap();
                                    if !st.handle_suspended {
                                        st.ver += 1;
                                        send_state(
                                            &mut s,
                                            h,
                                            st.ver,
                                            gen,
                                            200 + u64::from(h),
                                            80,
                                            24,
                                            &st.id,
                                            Some(&OwnerInfo {
                                                conn: 10 + gen,
                                                client: "wall".into(),
                                                transient: false,
                                            }),
                                            10 + gen,
                                            Role::Own,
                                            false,
                                            None,
                                            false,
                                            None,
                                        );
                                        send_repaint(
                                            &mut s,
                                            h,
                                            80,
                                            24,
                                            format!("UNSUSP-G{gen}-P{phase_tag}-{}", st.id)
                                                .as_bytes(),
                                        );
                                        if st.id == "t2" && phase_tag == 1 {
                                            t2_frames_bg.fetch_add(1, Ordering::Relaxed);
                                        }
                                    }
                                }
                            }
                            send_reply(&mut s, req, serde_json::json!({}));
                        } else if let Some(h) = v["handle"].as_u64().map(|x| x as u32) {
                            if let Some(st) = handles.get_mut(&h) {
                                let was_eff = st.handle_suspended || conn_suspended;
                                st.handle_suspended = suspended;
                                let now_eff = st.handle_suspended || conn_suspended;
                                if conn_suspended && st.id == "t1" && suspended {
                                    let _ = t1_hide_while_min_tx.send(());
                                }
                                if conn_suspended && st.id == "t2" && !suspended {
                                    let _ = t2_show_while_min_tx.send(());
                                }
                                if was_eff && !now_eff {
                                    st.ver += 1;
                                    send_state(
                                        &mut s,
                                        h,
                                        st.ver,
                                        gen,
                                        200 + u64::from(h),
                                        80,
                                        24,
                                        &st.id,
                                        Some(&OwnerInfo {
                                            conn: 10 + gen,
                                            client: "wall".into(),
                                            transient: false,
                                        }),
                                        10 + gen,
                                        Role::Own,
                                        false,
                                        None,
                                        false,
                                        None,
                                    );
                                    send_repaint(
                                        &mut s,
                                        h,
                                        80,
                                        24,
                                        format!("SHOW-{}", st.id).as_bytes(),
                                    );
                                }
                            }
                            send_reply(&mut s, req, serde_json::json!({}));
                        }
                    }
                    "resize" => {
                        let cols = v["cols"].as_u64().unwrap_or(0) as u16;
                        let rows = v["rows"].as_u64().unwrap_or(0) as u16;
                        let _ = resize_seen_tx.send((cols, rows));
                        send_reply(&mut s, req, serde_json::json!({}));
                    }
                    _ => send_reply(&mut s, req, serde_json::json!({})),
                }
                if conn_idx == 0 && restart_rx.try_recv().is_ok() {
                    let _ = s.write_all(&frame::encode_json(
                        ty::ERROR,
                        0,
                        &WireError::new(code::RESTART, "upgrade while minimized"),
                    ));
                    break;
                }
            }
        }
    });

    // Remote `stream.sock` mock modeling exact `g3d-termd` orthogonal `handle || conn` suspend!
    let stream_listener = UnixListener::bind(&stream_sock).unwrap();
    stream_listener.set_nonblocking(true).unwrap();
    let stop_stream = Arc::new(AtomicBool::new(false));
    let stop_stream_bg = Arc::clone(&stop_stream);
    let (link_tx, link_rx) = mpsc::channel::<String>();
    let link_rx = Arc::new(Mutex::new(link_rx));
    let remote_dial_count = Arc::new(AtomicUsize::new(0));
    let remote_dial_bg = Arc::clone(&remote_dial_count);

    let stream_srv = thread::spawn(move || {
        let mut workers = Vec::new();
        while !stop_stream_bg.load(Ordering::Acquire) {
            match stream_listener.accept() {
                Ok((mut s, _)) => {
                    s.set_nonblocking(false).unwrap();
                    let Some(req) = read_json_line(&mut s) else {
                        continue;
                    };
                    match req["op"].as_str().unwrap_or("") {
                        "watch_links" => {
                            let rx = Arc::clone(&link_rx);
                            workers.push(thread::spawn(move || {
                                let _ = s.write_all(
                                    b"{\"ev\":\"bus\",\"up\":true}\n{\"ev\":\"link\",\"host\":\"peer-s\",\"up\":true,\"ver\":1}\n",
                                );
                                let guard = rx.lock().unwrap();
                                while let Ok(ev) = guard.recv() {
                                    if s.write_all(ev.as_bytes()).is_err() {
                                        break;
                                    }
                                }
                            }));
                        }
                        "dial" => {
                            let dial_n = remote_dial_bg.fetch_add(1, Ordering::SeqCst) + 1;
                            workers.push(thread::spawn(move || {
                                let _ = s.write_all(b"{\"ok\":true}\n");
                                let mut dec = FrameDecoder::default();
                                if read_frame(&mut s, &mut dec).is_none() {
                                    return;
                                }
                                send_welcome_1_10(&mut s, "rem-ortho", dial_n as u64, 50);
                                let mut conn_suspended = false;
                                let mut handle_suspended = false;
                                let mut subbed = false;
                                let mut ver = 1u64;
                                while let Some(f) = read_frame(&mut s, &mut dec) {
                                    if f.ty != ty::REQUEST {
                                        continue;
                                    }
                                    let v: serde_json::Value =
                                        serde_json::from_slice(&f.payload).unwrap();
                                    let r = v["req"].as_u64().unwrap();
                                    match v["op"].as_str().unwrap_or("") {
                                        "subscribe" => {
                                            subbed = true;
                                            handle_suspended =
                                                v["suspended"].as_bool().unwrap_or(false);
                                            send_reply(
                                                &mut s,
                                                r,
                                                serde_json::json!({
                                                    "handle": 1, "role": "attach", "seq": 1,
                                                    "cols": 80, "rows": 24,
                                                    "generation": dial_n as u64, "created_at": 777
                                                }),
                                            );
                                            if !(handle_suspended || conn_suspended) {
                                                send_state(
                                                    &mut s,
                                                    1,
                                                    ver,
                                                    dial_n as u64,
                                                    777,
                                                    80,
                                                    24,
                                                    "rem",
                                                    None,
                                                    50,
                                                    Role::Attach,
                                                    false,
                                                    None,
                                                    false,
                                                    None,
                                                );
                                                send_repaint(
                                                    &mut s,
                                                    1,
                                                    80,
                                                    24,
                                                    format!("REM-LIVE-D{dial_n}").as_bytes(),
                                                );
                                            }
                                        }
                                        "suspend" => {
                                            let susp = v["suspended"].as_bool().unwrap();
                                            let is_all = v["all"].as_bool() == Some(true);
                                            let was_eff = handle_suspended || conn_suspended;
                                            if is_all {
                                                conn_suspended = susp;
                                            } else {
                                                handle_suspended = susp;
                                            }
                                            let now_eff = handle_suspended || conn_suspended;
                                            if subbed && was_eff && !now_eff {
                                                ver += 1;
                                                send_state(
                                                    &mut s,
                                                    1,
                                                    ver,
                                                    dial_n as u64,
                                                    777,
                                                    80,
                                                    24,
                                                    "rem",
                                                    None,
                                                    50,
                                                    Role::Attach,
                                                    false,
                                                    None,
                                                    false,
                                                    None,
                                                );
                                                send_repaint(
                                                    &mut s,
                                                    1,
                                                    80,
                                                    24,
                                                    format!("REM-UNSUSP-D{dial_n}").as_bytes(),
                                                );
                                            }
                                            send_reply(&mut s, r, serde_json::json!({}));
                                        }
                                        _ => send_reply(&mut s, r, serde_json::json!({})),
                                    }
                                }
                            }));
                        }
                        _ => {
                            let _ = s.write_all(b"{\"ok\":true}\n");
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
        for w in workers {
            let _ = w.join();
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_with(
        &Target::socket(&prim_sock),
        HubOptions::default(),
        wake.waker(),
    )
    .unwrap();
    sessions.set_remote_stream_socket(stream_sock);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.bus_host_link_up("peer-s") == Some(true)
    }));

    // Mount t1 (visible), t2 (individually hidden), and remote `peer-s/agents/rem`.
    sessions.adopt("t1").unwrap();
    sessions.adopt("t2").unwrap();
    let rem_id = "peer-s/agents/rem";
    assert_eq!(
        sessions.attach_remote(rem_id).unwrap(),
        RemoteAttachOutcome::Pending
    );
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen("t1")
            .is_some_and(|s| screen_text(s).contains("INIT-G1-t1"))
            && sessions
                .screen("t2")
                .is_some_and(|s| screen_text(s).contains("INIT-G1-t2"))
            && sessions
                .screen(rem_id)
                .is_some_and(|s| screen_text(s).contains("REM-LIVE-D1"))
    }));

    // B1: hide t2, minimize window, restore window -> t1 MUST unfreeze (conn_suspended cleared),
    // while t2 stays handle-suspended (0 frames).
    sessions.panel_hidden("t2");
    sessions.set_window_suspended(true);
    sessions.set_window_suspended(false);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        !sessions
            .session("t1")
            .unwrap()
            .is_awaiting_unsuspend_state()
            && sessions
                .screen("t1")
                .is_some_and(|s| screen_text(s).contains("UNSUSP-G1-P1-t1"))
    }));
    assert_eq!(
        t2_frames_while_hidden.load(Ordering::Relaxed),
        0,
        "hidden t2 must stay handle-suspended across window restore"
    );

    // B3 + B2a: minimize window; while minimized, show t2, hide t1, AND open brand-new t3!
    sessions.set_window_suspended(true);
    sessions.panel_shown("t2");
    sessions.panel_hidden("t1");
    t1_hide_while_min_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("B3: wall.hide while minimized must send per-handle suspend(true)");
    t2_show_while_min_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("B3: wall.show while minimized must send per-handle suspend(false)");
    sessions.adopt("t3").unwrap();

    // B2c: while STILL minimized, drop & recover remote peer-s (`HostLink down -> up`) so the
    // remote `attach_batch` runs while window_suspended == true!
    link_tx
        .send("{\"ev\":\"link\",\"host\":\"peer-s\",\"up\":false,\"ver\":2}\n".into())
        .unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        matches!(
            sessions.conn_state(rem_id),
            Some(PanelConnState::Reconnecting { .. })
        )
    }));
    link_tx
        .send("{\"ev\":\"link\",\"host\":\"peer-s\",\"up\":true,\"ver\":3}\n".into())
        .unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        remote_dial_count.load(Ordering::SeqCst) >= 2
            && sessions.conn_state(rem_id).is_some_and(|c| c.is_live())
    }));

    // B2b: while STILL minimized, trigger local primary `ERROR restart` (trigger with a benign
    // repaint write so server loop reads a frame and sends ERROR restart). Because the connection
    // is suspended, `g3d-termd` streams 0 frames on gen 2 until restore — wait for gen 2 burst
    // completion on the server, then verify restore promotes `pending_live` -> `Live(gen=2)`.
    restart_tx.send(()).unwrap();
    sessions.repaint("t2");
    gen2_ready_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("B2b: primary reconnect burst must complete on generation 2 while minimized");
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.session("t2").unwrap().is_pending_live()
    }));

    // Now restore the window! Also test R6: queue a resize on Own `t2` during
    // `awaiting_unsuspend_state` (deterministically held by `release_gen2_unsuspend_tx`) and
    // assert it IS dispatched once post-unsuspend state lands!
    sessions.set_window_suspended(false);
    assert!(sessions
        .session("t2")
        .unwrap()
        .is_awaiting_unsuspend_state());
    sessions.resize("t2", 104, 32);
    release_gen2_unsuspend_tx.send(()).unwrap();

    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        matches!(
            sessions.conn_state("t2"),
            Some(PanelConnState::Live { generation: 2, .. })
        ) && !sessions
            .session("t2")
            .unwrap()
            .is_awaiting_unsuspend_state()
            && !sessions
                .session("t3")
                .unwrap()
                .is_awaiting_unsuspend_state()
            && !sessions
                .session(rem_id)
                .unwrap()
                .is_awaiting_unsuspend_state()
            && sessions
                .screen("t2")
                .is_some_and(|s| screen_text(s).contains("UNSUSP-G2-P1-t2"))
            && sessions
                .screen("t3")
                .is_some_and(|s| screen_text(s).contains("UNSUSP-G2-P1-t3"))
            && sessions
                .screen(rem_id)
                .is_some_and(|s| screen_text(s).contains("REM-UNSUSP-D2"))
    }));
    // Verify R6: deferred resize during `awaiting_unsuspend_state` landed cleanly!
    assert_eq!(
        resize_seen_rx.recv_timeout(Duration::from_secs(5)),
        Ok((104, 32)),
        "R6: resize queued during awaiting_unsuspend_state while Own must dispatch after unsuspend"
    );
    // Verify B3: t1 (hidden while minimized) stayed suspended and received NO restore repaint!
    assert!(
        !screen_text(sessions.screen("t1").unwrap()).contains("UNSUSP-G2"),
        "B3: t1 hidden while minimized must stay suspended on restore"
    );

    drop(link_tx);
    drop(sessions);
    stop_stream.store(true, Ordering::Release);
    let _ = stream_srv.join();
    let _ = prim_srv.join();
}

/// Regression test for K1 / S4 (`set_conn_state_and_clear` + `teardown_remote_ns_hub` closing
/// inboxes while the worker has coalesced output pending in `WaitUntil`) and R7 (single-writer
/// `ViewReply` scrollback routing through `session_worker_loop`).
#[test]
fn single_writer_teardown_never_resurrects_live_or_ghost_text() {
    let scratch = ScratchDir::new("k1s4");
    let prim_sock = scratch.socket("termd-prim.sock");
    let stream_sock = scratch.socket("stream.sock");
    let (prim_srv, prim_stop) = spawn_idle_primary(prim_sock.clone());

    let stream_listener = UnixListener::bind(&stream_sock).unwrap();
    stream_listener.set_nonblocking(true).unwrap();
    let stop_stream = Arc::new(AtomicBool::new(false));
    let stop_stream_bg = Arc::clone(&stop_stream);
    let (link_tx, link_rx) = mpsc::channel::<String>();
    let link_rx = Arc::new(Mutex::new(link_rx));
    let (burst_tx, burst_rx) = mpsc::channel::<()>();
    let burst_rx = Arc::new(Mutex::new(burst_rx));
    let (burst_sent_tx, burst_sent_rx) = mpsc::channel::<()>();

    let stream_srv = thread::spawn(move || {
        let mut workers = Vec::new();
        while !stop_stream_bg.load(Ordering::Acquire) {
            match stream_listener.accept() {
                Ok((mut s, _)) => {
                    s.set_nonblocking(false).unwrap();
                    let Some(req) = read_json_line(&mut s) else {
                        continue;
                    };
                    match req["op"].as_str().unwrap_or("") {
                        "watch_links" => {
                            let rx = Arc::clone(&link_rx);
                            workers.push(thread::spawn(move || {
                                let _ = s.write_all(
                                    b"{\"ev\":\"bus\",\"up\":true}\n{\"ev\":\"link\",\"host\":\"peer-k1\",\"up\":true,\"ver\":1}\n",
                                );
                                let guard = rx.lock().unwrap();
                                while let Ok(ev) = guard.recv() {
                                    if s.write_all(ev.as_bytes()).is_err() {
                                        break;
                                    }
                                }
                            }));
                        }
                        "dial" => {
                            let burst_rx = Arc::clone(&burst_rx);
                            let burst_sent_tx = burst_sent_tx.clone();
                            workers.push(thread::spawn(move || {
                                let _ = s.write_all(b"{\"ok\":true}\n");
                                let mut dec = FrameDecoder::default();
                                if read_frame(&mut s, &mut dec).is_none() {
                                    return;
                                }
                                send_welcome_1_10(&mut s, "rem-k1", 1, 70);
                                let mut sub_h = 0u32;
                                while let Some(f) = read_frame(&mut s, &mut dec) {
                                    if f.ty != ty::REQUEST {
                                        continue;
                                    }
                                    let v: serde_json::Value =
                                        serde_json::from_slice(&f.payload).unwrap();
                                    let r = v["req"].as_u64().unwrap();
                                    match v["op"].as_str().unwrap_or("") {
                                        "subscribe" => {
                                            sub_h = 1;
                                            send_reply(
                                                &mut s,
                                                r,
                                                serde_json::json!({
                                                    "handle": 1, "role": "attach", "seq": 1,
                                                    "cols": 80, "rows": 24, "generation": 1, "created_at": 100
                                                }),
                                            );
                                            send_state(
                                                &mut s,
                                                1,
                                                1,
                                                1,
                                                100,
                                                80,
                                                24,
                                                "k1",
                                                None,
                                                70,
                                                Role::Attach,
                                                false,
                                                None,
                                                false,
                                                None,
                                            );
                                            send_repaint(&mut s, 1, 80, 24, b"LIVE-INITIAL");
                                        }
                                        "view" => {
                                            send_reply(
                                                &mut s,
                                                r,
                                                serde_json::json!({"offset": 12, "max": 50}),
                                            );
                                            // Wait until client asks us to flood trailing output
                                            // right before teardown so worker sits in `WaitUntil`!
                                            if burst_rx
                                                .lock()
                                                .unwrap()
                                                .recv_timeout(Duration::from_secs(5))
                                                .is_ok()
                                            {
                                                // Two rapid OUTPUT frames: 1st publishes leading
                                                // edge, 2nd sits held inside the 16 ms coalescer!
                                                send_output(&mut s, sub_h, b"\r\nEDGE-1");
                                                send_output(&mut s, sub_h, b"\r\nGHOST-COALESCED");
                                                let _ = burst_sent_tx.send(());
                                            }
                                        }
                                        _ => send_reply(&mut s, r, serde_json::json!({})),
                                    }
                                }
                            }));
                        }
                        _ => {
                            let _ = s.write_all(b"{\"ok\":true}\n");
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
        for w in workers {
            let _ = w.join();
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_with(
        &Target::socket(&prim_sock),
        HubOptions::default(),
        wake.waker(),
    )
    .unwrap();
    sessions.set_remote_stream_socket(stream_sock);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.bus_host_link_up("peer-k1") == Some(true)
    }));

    let wid = "peer-k1/agents/t-flood";
    assert_eq!(
        sessions.attach_remote(wid).unwrap(),
        RemoteAttachOutcome::Pending
    );
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen(wid)
            .is_some_and(|s| screen_text(s).contains("LIVE-INITIAL"))
    }));

    // R7: verify async `ViewReply` updates `scrollback()` strictly via `session_worker_loop`.
    sessions.scroll(wid, -12, 0.0, 0.0);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .session(wid)
            .is_some_and(|s| s.scrollback().offset == 12 && s.scrollback().max == 50)
    }));

    // S4 trigger: send two rapid OUTPUT frames (holding the second inside the 16 ms coalescer's
    // `WaitUntil`) and IMMEDIATELY drop `HostLink(down)` -> `teardown_remote_ns_hub` calls
    // `prev.shutdown()` (closing inbox) + `set_conn_state_and_clear(Reconnecting)`.
    burst_tx.send(()).unwrap();
    burst_sent_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("burst sent");
    // Wait until the leading edge parsed so the worker is actively holding the 2nd chunk in
    // `WaitUntil` when `HostLink(down)` tears down the hub!
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .session(wid)
            .is_some_and(|s| s.stats().bytes_parsed >= 20)
    }));

    link_tx
        .send("{\"ev\":\"link\",\"host\":\"peer-k1\",\"up\":false,\"ver\":2}\n".into())
        .unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        matches!(
            sessions.conn_state(wid),
            Some(PanelConnState::Reconnecting {
                reason: ReconnectReason::HostOffline,
                ..
            })
        )
    }));
    // Pump repeatedly after teardown: worker MUST already be joined & suppressed, NEVER flipping
    // `conn_state` back to `Live` or painting `GHOST-COALESCED`!
    for _ in 0..8 {
        sessions.pump();
        assert!(
            matches!(
                sessions.conn_state(wid),
                Some(PanelConnState::Reconnecting {
                    reason: ReconnectReason::HostOffline,
                    ..
                })
            ),
            "S4: teardown worker must never resurrect Live: {:?}",
            sessions.conn_state(wid)
        );
        let text = screen_text(sessions.screen(wid).unwrap());
        assert!(
            text.trim().is_empty(),
            "S4: teardown worker must never paint ghost text after clear, saw: {text:?}"
        );
    }

    drop(link_tx);
    drop(sessions);
    stop_stream.store(true, Ordering::Release);
    let _ = stream_srv.join();
    prim_stop.store(true, Ordering::Release);
    let _ = prim_srv.join();
}

/// Regression test for B4 (`HostLink(up)` racing an in-flight dial + local bus restart via
/// `watch_links` EOF & socket replacement), R1 (non-link remote `DaemonEvent::Gone` lands in
/// explicit `Lost` instead of dead-end `Reconnecting(HostOffline)`), and R9 (case-insensitive
/// host matching between panel id `Peer-R` and canonical `watch_links` host `peer-r`).
#[test]
fn b4_r1_r9_link_up_racing_in_flight_dial_bus_restart_and_case_folded_hosts() {
    let scratch = ScratchDir::new("b4r1r9");
    let prim_sock = scratch.socket("termd-prim.sock");
    let stream_sock = scratch.socket("stream.sock");
    let (prim_srv, prim_stop) = spawn_idle_primary(prim_sock.clone());

    let (dial1_accepted_tx, dial1_accepted_rx) = mpsc::channel::<()>();
    let (release_dial1_tx, release_dial1_rx) = mpsc::channel::<()>();
    let (link_tx, link_rx) = mpsc::channel::<String>();
    let (restart_bus_tx, restart_bus_rx) = mpsc::channel::<()>();
    let (kill_with_too_many_tx, kill_with_too_many_rx) = mpsc::channel::<()>();
    let dial_count = Arc::new(AtomicUsize::new(0));
    let dial_count_bg = Arc::clone(&dial_count);

    let stream_sock_bg = stream_sock.clone();
    let stop_stream = Arc::new(AtomicBool::new(false));
    let stop_stream_bg = Arc::clone(&stop_stream);

    let stream_srv = thread::spawn(move || {
        // Generation 1 of local `stream.sock`:
        // - Dial 1 holds until `HostLink(peer-r, up=true, ver=1)` is already delivered, THEN
        //   replies `host_offline` (simulating the exact B4 race!).
        // - Dial 2 (triggered automatically by B4!) succeeds and stays live until bus restart!
        let listener1 = UnixListener::bind(&stream_sock_bg).unwrap();
        listener1.set_nonblocking(true).unwrap();
        let link_rx = Arc::new(Mutex::new(link_rx));
        let release_dial1_rx = Arc::new(Mutex::new(release_dial1_rx));
        let mut workers1 = Vec::new();
        let (stop_gen1_tx, stop_gen1_rx) = mpsc::channel::<()>();
        let stop_gen1_rx = Arc::new(Mutex::new(stop_gen1_rx));

        while !stop_stream_bg.load(Ordering::Acquire) {
            if restart_bus_rx.try_recv().is_ok() {
                break;
            }
            match listener1.accept() {
                Ok((mut s, _)) => {
                    s.set_nonblocking(false).unwrap();
                    let Some(req) = read_json_line(&mut s) else {
                        continue;
                    };
                    match req["op"].as_str().unwrap_or("") {
                        "watch_links" => {
                            let rx = Arc::clone(&link_rx);
                            workers1.push(thread::spawn(move || {
                                let _ = s.write_all(b"{\"ev\":\"bus\",\"up\":true}\n");
                                let guard = rx.lock().unwrap();
                                while let Ok(ev) = guard.recv() {
                                    if ev == "__CLOSE__" || s.write_all(ev.as_bytes()).is_err() {
                                        break;
                                    }
                                }
                            }));
                        }
                        "dial" => {
                            let n = dial_count_bg.fetch_add(1, Ordering::SeqCst) + 1;
                            let dial1_accepted_tx = dial1_accepted_tx.clone();
                            let release_dial1_rx = Arc::clone(&release_dial1_rx);
                            let stop_gen1_rx = Arc::clone(&stop_gen1_rx);
                            workers1.push(thread::spawn(move || {
                                if n == 1 {
                                    let _ = dial1_accepted_tx.send(());
                                    let _ = release_dial1_rx
                                        .lock()
                                        .unwrap()
                                        .recv_timeout(Duration::from_secs(5));
                                    let _ = s.write_all(
                                        b"{\"ok\":false,\"code\":\"host_offline\",\"message\":\"stale pre-link dial\"}\n",
                                    );
                                    return;
                                }
                                let _ = s.write_all(b"{\"ok\":true}\n");
                                let mut dec = FrameDecoder::default();
                                if read_frame(&mut s, &mut dec).is_none() {
                                    return;
                                }
                                send_welcome_1_10(&mut s, "rem-b4", 1, 80);
                                let _ = s.set_read_timeout(Some(Duration::from_millis(20)));
                                loop {
                                    if stop_gen1_rx.lock().unwrap().try_recv().is_ok() {
                                        break;
                                    }
                                    match read_frame(&mut s, &mut dec) {
                                        Some(f) if f.ty == ty::REQUEST => {
                                            let v: serde_json::Value =
                                                serde_json::from_slice(&f.payload).unwrap();
                                            let r = v["req"].as_u64().unwrap();
                                            if v["op"] == "subscribe" {
                                                send_reply(
                                                    &mut s,
                                                    r,
                                                    serde_json::json!({
                                                        "handle": 1, "role": "attach", "seq": 1,
                                                        "cols": 80, "rows": 24, "generation": 1, "created_at": 100
                                                    }),
                                                );
                                                send_state(
                                                    &mut s,
                                                    1,
                                                    1,
                                                    1,
                                                    100,
                                                    80,
                                                    24,
                                                    "b4",
                                                    None,
                                                    80,
                                                    Role::Attach,
                                                    false,
                                                    None,
                                                    false,
                                                    None,
                                                );
                                                send_repaint(&mut s, 1, 80, 24, b"B4-GEN1-LIVE");
                                            } else {
                                                send_reply(&mut s, r, serde_json::json!({}));
                                            }
                                        }
                                        Some(_) => {}
                                        None => {
                                            // Timed out or closed — check stop signal.
                                            if stop_gen1_rx.lock().unwrap().try_recv().is_ok() {
                                                break;
                                            }
                                        }
                                    }
                                }
                            }));
                        }
                        _ => {
                            let _ = s.write_all(b"{\"ok\":true}\n");
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
        let _ = stop_gen1_tx.send(());
        drop(listener1);
        let _ = std::fs::remove_file(&stream_sock_bg);
        for w in workers1 {
            let _ = w.join();
        }
        if stop_stream_bg.load(Ordering::Acquire) {
            return;
        }

        // Generation 2 of local `stream.sock` (new inode after bus restart!):
        // - Emits `bus: up` + `link: peer-r up=true ver=1` (wire ver restarted at 1!).
        // - Dial 3 succeeds (`B4-GEN2-RECOVERED`), then responds to `kill_with_too_many_rx` by
        //   sending `ERROR too_many` (non-link error -> must land in `Lost(Refused)`, NOT stuck
        //   `Reconnecting(HostOffline)`!).
        let listener2 = UnixListener::bind(&stream_sock_bg).unwrap();
        listener2.set_nonblocking(true).unwrap();
        let kill_rx = Arc::new(Mutex::new(kill_with_too_many_rx));
        let return_too_many = Arc::new(AtomicBool::new(false));
        let mut workers2 = Vec::new();
        while !stop_stream_bg.load(Ordering::Acquire) {
            match listener2.accept() {
                Ok((mut s, _)) => {
                    s.set_nonblocking(false).unwrap();
                    let Some(req) = read_json_line(&mut s) else {
                        continue;
                    };
                    match req["op"].as_str().unwrap_or("") {
                        "watch_links" => {
                            let stop_bg = Arc::clone(&stop_stream_bg);
                            workers2.push(thread::spawn(move || {
                                let _ = s.write_all(
                                    b"{\"ev\":\"bus\",\"up\":true}\n{\"ev\":\"link\",\"host\":\"peer-r\",\"up\":true,\"ver\":1}\n",
                                );
                                while !stop_bg.load(Ordering::Acquire) {
                                    thread::sleep(Duration::from_millis(10));
                                }
                            }));
                        }
                        "dial" => {
                            let _ = dial_count_bg.fetch_add(1, Ordering::SeqCst);
                            let kill_rx = Arc::clone(&kill_rx);
                            let return_too_many = Arc::clone(&return_too_many);
                            let stop_bg = Arc::clone(&stop_stream_bg);
                            workers2.push(thread::spawn(move || {
                                if return_too_many.load(Ordering::Acquire) {
                                    // Redial during R1 test returns `too_many`!
                                    let _ = s.write_all(
                                        b"{\"ok\":false,\"code\":\"too_many\",\"message\":\"stream cap reached\"}\n",
                                    );
                                    return;
                                }
                                let _ = s.write_all(b"{\"ok\":true}\n");
                                let mut dec = FrameDecoder::default();
                                if read_frame(&mut s, &mut dec).is_none() {
                                    return;
                                }
                                send_welcome_1_10(&mut s, "rem-b4", 2, 81);
                                let _ = s.set_read_timeout(Some(Duration::from_millis(20)));
                                while !stop_bg.load(Ordering::Acquire) {
                                    if kill_rx.lock().unwrap().try_recv().is_ok() {
                                        // Force a drop -> termd-client's 1 redial hits
                                        // `return_too_many` (`code: "too_many"`), testing R1!
                                        return_too_many.store(true, Ordering::Release);
                                        break;
                                    }
                                    if let Some(f) = read_frame(&mut s, &mut dec) {
                                        if f.ty == ty::REQUEST {
                                            let v: serde_json::Value =
                                                serde_json::from_slice(&f.payload).unwrap();
                                            let r = v["req"].as_u64().unwrap();
                                            if v["op"] == "subscribe" {
                                                send_reply(
                                                    &mut s,
                                                    r,
                                                    serde_json::json!({
                                                        "handle": 1, "role": "attach", "seq": 2,
                                                        "cols": 80, "rows": 24, "generation": 2, "created_at": 100
                                                    }),
                                                );
                                                send_state(
                                                    &mut s,
                                                    1,
                                                    2,
                                                    2,
                                                    100,
                                                    80,
                                                    24,
                                                    "b4",
                                                    None,
                                                    81,
                                                    Role::Attach,
                                                    false,
                                                    None,
                                                    false,
                                                    None,
                                                );
                                                send_repaint(&mut s, 1, 80, 24, b"B4-GEN2-RECOVERED");
                                            } else {
                                                send_reply(&mut s, r, serde_json::json!({}));
                                            }
                                        }
                                    }
                                }
                            }));
                        }
                        _ => {
                            let _ = s.write_all(b"{\"ok\":true}\n");
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
        for w in workers2 {
            let _ = w.join();
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_with(
        &Target::socket(&prim_sock),
        HubOptions::default(),
        wake.waker(),
    )
    .unwrap();
    sessions.set_remote_stream_socket(stream_sock);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.is_bus_stream_serving()
    }));

    // Mixed-case host `Peer-R` (R9!) attaches while `watch_links` hasn't emitted `peer-r` yet:
    // Dial 1 starts immediately and blocks on the server.
    let wid = "Peer-R/agents/t1";
    assert_eq!(
        sessions.attach_remote_restored(wid).unwrap(),
        RemoteAttachOutcome::Pending
    );
    dial1_accepted_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("dial 1 must start");

    // While dial 1 is STILL in flight, canonical lowercase `peer-r` `HostLink(up)` lands and is
    // pumped by `Sessions` (B4 + R9!).
    link_tx
        .send("{\"ev\":\"link\",\"host\":\"peer-r\",\"up\":true,\"ver\":1}\n".into())
        .unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.bus_host_link_up("Peer-R") == Some(true)
    }));

    // Now release dial 1 with `host_offline`: B4 MUST detect `link_seq > dial_link_seq` and
    // automatically launch dial 2 -> `B4-GEN1-LIVE` instead of parking in Reconnecting!
    release_dial1_tx.send(()).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen(wid)
            .is_some_and(|s| screen_text(s).contains("B4-GEN1-LIVE"))
    }));
    assert_eq!(dial_count.load(Ordering::SeqCst), 2);

    // Local bus restart via `watch_links` EOF + socket replacement (new inode):
    link_tx.send("__CLOSE__".into()).unwrap();
    restart_bus_tx.send(()).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen(wid)
            .is_some_and(|s| screen_text(s).contains("B4-GEN2-RECOVERED"))
    }));

    // R1: non-link remote `DaemonEvent::Gone` (`code: "too_many"`) MUST transition to explicit
    // `Lost(Refused)` instead of dead-end `Reconnecting(HostOffline)`!
    kill_with_too_many_tx.send(()).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        matches!(
            sessions.conn_state(wid),
            Some(PanelConnState::Lost {
                reason: term_session::LostReason::Refused,
                ..
            })
        )
    }));

    drop(link_tx);
    drop(sessions);
    stop_stream.store(true, Ordering::Release);
    let _ = stream_srv.join();
    prim_stop.store(true, Ordering::Release);
    let _ = prim_srv.join();
}

/// Group 5d: `attach_remote_watch` subscribes as `Role::Watch`, rejects `Role::Own`, blocks
/// interactive PTY input while allowing `view`/`repaint`, and preserves `Role::Watch` across
/// `HostLink(down -> up)` reconnect!
#[test]
fn bus_stream_watch_role_blocks_input_and_preserves_role_across_host_link_reconnect() {
    let scratch = ScratchDir::new("remw");
    let prim_sock = scratch.socket("termd-prim.sock");
    let (prim_srv, prim_stop) = spawn_idle_primary(prim_sock.clone());
    let stream_sock = scratch.socket("stream.sock");

    let listener = UnixListener::bind(&stream_sock).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let (link_cmd_tx, link_cmd_rx) = mpsc::channel::<String>();
    let link_cmd_rx = Arc::new(Mutex::new(Some(link_cmd_rx)));
    let sub_roles: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sub_roles_bg = Arc::clone(&sub_roles);
    let seen_ops: Arc<Mutex<BTreeSet<String>>> = Arc::new(Mutex::new(BTreeSet::new()));
    let seen_ops_bg = Arc::clone(&seen_ops);
    let (repaint_seen_tx, repaint_seen_rx) = mpsc::channel::<()>();
    let repaint_seen_tx = Arc::new(Mutex::new(Some(repaint_seen_tx)));

    let stream_srv = thread::spawn(move || {
        listener.set_nonblocking(true).ok();
        let mut threads = Vec::new();
        while !stop_bg.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut s, _)) => {
                    s.set_nonblocking(false).ok();
                    let link_rx_slot = Arc::clone(&link_cmd_rx);
                    let roles_c = Arc::clone(&sub_roles_bg);
                    let ops_c = Arc::clone(&seen_ops_bg);
                    let repaint_tx_c = Arc::clone(&repaint_seen_tx);
                    threads.push(thread::spawn(move || {
                        let Some(req) = read_json_line(&mut s) else {
                            return;
                        };
                        match req["op"].as_str() {
                            Some("watch_links") => {
                                let _ = s.write_all(
                                    b"{\"ev\":\"bus\",\"up\":true}\n{\"ev\":\"link\",\"host\":\"peer-w\",\"up\":true,\"ver\":1}\n",
                                );
                                if let Some(rx) = link_rx_slot.lock().unwrap().take() {
                                    while let Ok(line) = rx.recv() {
                                        if s.write_all(line.as_bytes()).is_err() {
                                            break;
                                        }
                                    }
                                }
                            }
                            Some("dial") => {
                                let _ = s.write_all(b"{\"ok\":true}\n");
                                let mut dec = FrameDecoder::default();
                                let _ = read_frame(&mut s, &mut dec);
                                send_welcome_1_10(&mut s, "peer-w-1", 1, 1);
                                while let Some(f) = read_frame(&mut s, &mut dec) {
                                    if f.ty != ty::REQUEST {
                                        continue;
                                    }
                                    let v: serde_json::Value =
                                        serde_json::from_slice(&f.payload).unwrap();
                                    let r = v["req"].as_u64().unwrap();
                                    let op = v["op"].as_str().unwrap_or("").to_owned();
                                    ops_c.lock().unwrap().insert(op.clone());
                                    if op == "subscribe" {
                                        roles_c
                                            .lock()
                                            .unwrap()
                                            .push(v["role"].as_str().unwrap_or("").to_owned());
                                        send_reply(
                                            &mut s,
                                            r,
                                            serde_json::json!({
                                                "handle": 1, "role": "watch", "seq": 1,
                                                "cols": 80, "rows": 24, "generation": 1, "created_at": 5
                                            }),
                                        );
                                        send_state(
                                            &mut s,
                                            1,
                                            roles_c.lock().unwrap().len() as u64,
                                            1,
                                            5,
                                            80,
                                            24,
                                            "watched",
                                            None,
                                            1,
                                            Role::Watch,
                                            false,
                                            None,
                                            false,
                                            None,
                                        );
                                        send_repaint(&mut s, 1, 80, 24, b"WATCH-LIVE");
                                    } else if op == "view" {
                                        send_reply(
                                            &mut s,
                                            r,
                                            serde_json::json!({"offset": 2, "max": 10}),
                                        );
                                    } else if op == "repaint" {
                                        send_reply(&mut s, r, serde_json::json!({}));
                                        if let Some(tx) = repaint_tx_c.lock().unwrap().take() {
                                            let _ = tx.send(());
                                        }
                                    } else if op == "sync" {
                                        send_reply(&mut s, r, serde_json::json!({"seq": 1}));
                                    } else {
                                        send_reply(&mut s, r, serde_json::json!({}));
                                    }
                                }
                            }
                            _ => {
                                let _ = s.write_all(b"{\"ok\":true}\n");
                            }
                        }
                    }));
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::yield_now(),
                Err(_) => break,
            }
        }
        for t in threads {
            let _ = t.join();
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_with(
        &Target::socket(&prim_sock),
        HubOptions::default(),
        wake.waker(),
    )
    .unwrap();
    sessions.set_remote_stream_socket(stream_sock);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.is_bus_stream_serving() && sessions.bus_host_link_up("peer-w") == Some(true)
    }));

    // `Role::Own` on remote subscribe is rejected with `BadRequest`.
    assert!(matches!(
        sessions.attach_remote_with_role("peer-w/agents/agent-w", Role::Own),
        Err(RemoteAttachError::BadRequest(_))
    ));

    // Attach as `Role::Watch`.
    let wid = "peer-w/agents/agent-w";
    assert_eq!(
        sessions.attach_remote_watch(wid).unwrap(),
        RemoteAttachOutcome::Pending
    );
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.role(wid) == Some(Role::Watch)
            && sessions
                .screen(wid)
                .is_some_and(|s| screen_text(s).contains("WATCH-LIVE"))
    }));

    // Watch blocks input/resize/take while allowing view + repaint.
    sessions.paste(wid, "blocked");
    sessions.resize_with_take(wid, 100, 30, true);
    sessions.take(wid, TakeOptions::default());
    sessions.scroll(wid, -2, 0.0, 0.0);
    sessions.repaint(wid);
    repaint_seen_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("watch session must allow view + repaint on async IO worker");
    {
        let ops = seen_ops.lock().unwrap();
        assert!(!ops.contains("paste") && !ops.contains("resize") && !ops.contains("take"));
        assert!(ops.contains("view") && ops.contains("repaint"));
    }

    // Reconnect across `HostLink(down -> up)` preserves `Role::Watch`!
    link_cmd_tx
        .send("{\"ev\":\"link\",\"host\":\"peer-w\",\"up\":false,\"ver\":2}\n".into())
        .unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        matches!(
            sessions.conn_state(wid),
            Some(PanelConnState::Reconnecting { .. })
        )
    }));
    link_cmd_tx
        .send("{\"ev\":\"link\",\"host\":\"peer-w\",\"up\":true,\"ver\":3}\n".into())
        .unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.conn_state(wid).is_some_and(|c| c.is_live())
            && sessions.role(wid) == Some(Role::Watch)
            && sub_roles.lock().unwrap().len() == 2
    }));
    assert_eq!(*sub_roles.lock().unwrap(), vec!["watch", "watch"]);

    drop(link_cmd_tx);
    drop(sessions);
    stop.store(true, Ordering::Release);
    let _ = stream_srv.join();
    prim_stop.store(true, Ordering::Release);
    let _ = prim_srv.join();
}

/// Regression test for H2 (`Dialed` must not reset `transient_retry_budget` before `BatchAttached`
/// succeeds) and H4 (`subscribe_batch_with_conn_suspend` must return outer `Err(Disconnected)` on
/// mid-batch connection drop even when `conn_suspended == false`, and restored panels encountering
/// mid-batch `host_offline` must re-queue instead of wedging in `Reconnecting`).
#[test]
fn h2_h4_mid_batch_disconnect_retries_strictly_once_and_never_wedges_restored() {
    let scratch = ScratchDir::new("h2h4");
    let prim_sock = scratch.socket("termd-prim.sock");
    let stream_sock = scratch.socket("stream.sock");
    let (prim_srv, prim_stop) = spawn_idle_primary(prim_sock.clone());

    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let dial_count = Arc::new(AtomicUsize::new(0));
    let dial_count_bg = Arc::clone(&dial_count);
    // Phase 0: drop mid-subscribe with `ERROR restart` (tests H4 + H2 bounded 1-shot retry).
    // Phase 1: drop mid-subscribe with `ERROR host_offline` on restored panel (tests H4 requeue).
    // Phase 2: succeed normally.
    let mode = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mode_bg = Arc::clone(&mode);
    let (link_tx, link_rx) = mpsc::channel::<String>();

    let listener = UnixListener::bind(&stream_sock).unwrap();
    listener.set_nonblocking(true).unwrap();
    let stream_srv = thread::spawn(move || {
        let mut link_rx = Some(link_rx);
        let mut threads = Vec::new();
        while !stop_bg.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let v = read_json_line(&mut s).unwrap_or(serde_json::Value::Null);
                    if v["op"].as_str() == Some("watch_links") {
                        let _ = s.write_all(
                            b"{\"ev\":\"bus\",\"up\":true}\n{\"ev\":\"link\",\"host\":\"peer-h2\",\"up\":true,\"ver\":1}\n",
                        );
                        let rx = link_rx.take();
                        let stop_w = Arc::clone(&stop_bg);
                        threads.push(thread::spawn(move || {
                            if let Some(rx) = rx {
                                while !stop_w.load(Ordering::Acquire) {
                                    match rx.recv_timeout(Duration::from_millis(20)) {
                                        Ok(line) => {
                                            if s.write_all(line.as_bytes()).is_err() {
                                                break;
                                            }
                                        }
                                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                                    }
                                }
                            }
                        }));
                        continue;
                    }
                    if v["op"].as_str() == Some("dial") {
                        let cur_mode = mode_bg.load(Ordering::Acquire);
                        let n = dial_count_bg.fetch_add(1, Ordering::AcqRel) + 1;
                        let _ = s.write_all(b"{\"ok\":true}\n");
                        let stop_d = Arc::clone(&stop_bg);
                        threads.push(thread::spawn(move || {
                            let mut dec = FrameDecoder::default();
                            while !stop_d.load(Ordering::Acquire) {
                                let Some(f) = read_frame(&mut s, &mut dec) else {
                                    break;
                                };
                                if f.ty == ty::HELLO {
                                    send_welcome_1_10(&mut s, &format!("h2-{n}"), 1, n as u64);
                                    continue;
                                }
                                if f.ty != ty::REQUEST {
                                    continue;
                                }
                                let req: serde_json::Value =
                                    serde_json::from_slice(&f.payload).unwrap();
                                let r = req["req"].as_u64().unwrap();
                                if req["op"].as_str() == Some("subscribe") {
                                    match cur_mode {
                                        0 => {
                                            // Drop mid-batch BEFORE replying to subscribe!
                                            let _ = s.write_all(&frame::encode_json(
                                                ty::ERROR,
                                                0,
                                                &WireError::new(
                                                    code::RESTART,
                                                    "mid-batch restart drop",
                                                ),
                                            ));
                                            break;
                                        }
                                        1 => {
                                            let _ = s.write_all(&frame::encode_json(
                                                ty::ERROR,
                                                0,
                                                &WireError::new(
                                                    code::HOST_OFFLINE,
                                                    "mid-batch host offline",
                                                ),
                                            ));
                                            break;
                                        }
                                        _ => {
                                            let tid = req["id"].as_str().unwrap_or("t1");
                                            send_reply(
                                                &mut s,
                                                r,
                                                serde_json::json!({
                                                    "handle": 1, "role": "attach",
                                                    "seq": 1, "cols": 80, "rows": 24,
                                                }),
                                            );
                                            send_state(
                                                &mut s,
                                                1,
                                                1,
                                                1,
                                                100,
                                                80,
                                                24,
                                                "",
                                                None,
                                                n as u64,
                                                Role::Attach,
                                                false,
                                                None,
                                                false,
                                                None,
                                            );
                                            send_repaint(
                                                &mut s,
                                                1,
                                                80,
                                                24,
                                                format!("RECOVERED:{tid}").as_bytes(),
                                            );
                                        }
                                    }
                                } else {
                                    send_reply(&mut s, r, serde_json::json!({}));
                                }
                            }
                        }));
                    } else {
                        let _ = s.write_all(b"{\"ok\":true}\n");
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::yield_now(),
                Err(_) => break,
            }
        }
        for t in threads {
            let _ = t.join();
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_with(
        &Target::socket(&prim_sock),
        HubOptions::default(),
        wake.waker(),
    )
    .unwrap();
    sessions.set_remote_stream_socket(stream_sock);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.is_bus_stream_serving() && sessions.bus_host_link_up("peer-h2") == Some(true)
    }));

    // Part 1 (H4 + H2): `window_suspended == false` (so `suspend_chan == None`), direct attach
    // hits `ERROR restart` mid-batch. Must route to `BatchTransportFailed`, retry STRICTLY ONCE
    // (total dials == 2, NEVER 1 and NEVER spinning!), then emit `RemoteAttachFailed`.
    let wid1 = "peer-h2/agents/t1";
    assert_eq!(
        sessions.attach_remote(wid1).unwrap(),
        RemoteAttachOutcome::Pending
    );
    let mut saw_failed = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            if let News::RemoteAttachFailed {
                id,
                error: RemoteAttachError::TransientTransport(_),
                restored: false,
            } = n
            {
                if id == wid1 {
                    saw_failed = true;
                }
            }
        }
        saw_failed
    }));
    assert_eq!(
        dial_count.load(Ordering::Acquire),
        2,
        "H4+H2: mid-batch restart drop must perform strictly 1 retry (2 dials total)"
    );
    // Confirm zero background spin after the 2nd dial failed.
    thread::sleep(Duration::from_millis(80));
    sessions.pump();
    assert_eq!(
        dial_count.load(Ordering::Acquire),
        2,
        "H2: exhausted transient retry budget must stop dialing"
    );

    // Part 2 (H4 restored panel): boot-restored attach hits `ERROR host_offline` mid-batch ->
    // must report `RemoteAttachFailed { HostOffline, restored: true }` AND remain queued so a
    // subsequent `HostLink(up)` mounts it cleanly without manual intervention.
    mode.store(1, Ordering::Release);
    let wid2 = "peer-h2/agents/t2";
    assert_eq!(
        sessions.attach_remote_restored(wid2).unwrap(),
        RemoteAttachOutcome::Pending
    );
    let mut saw_offline = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            if let News::RemoteAttachFailed {
                id,
                error: RemoteAttachError::HostOffline(_),
                restored: true,
            } = n
            {
                if id == wid2 {
                    saw_offline = true;
                }
            }
        }
        saw_offline
    }));

    mode.store(2, Ordering::Release);
    link_tx
        .send("{\"ev\":\"link\",\"host\":\"peer-h2\",\"up\":true,\"ver\":2}\n".into())
        .unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen(wid2)
            .is_some_and(|s| screen_text(s).contains("RECOVERED:t2"))
    }));

    drop(link_tx);
    drop(sessions);
    stop.store(true, Ordering::Release);
    let _ = stream_srv.join();
    prim_stop.store(true, Ordering::Release);
    let _ = prim_srv.join();
}

/// Regression test for H3: when `P1` is already `Live` on `(host, ns)` and a second panel `P2`'s
/// `attach_batch` drops mid-batch (`BatchTransportFailed`), `P1` MUST also be torn down (cleared
/// out of `Live`) and re-queued so both recover cleanly on retry — and on exhausted budget `P1`
/// lands in `Lost(BridgeFailed)` rather than remaining stuck `Live` with frozen ghost cells.
#[test]
fn h3_batch_transport_failed_tears_down_live_sibling_and_recovers_both() {
    let scratch = ScratchDir::new("h3live");
    let prim_sock = scratch.socket("termd-prim.sock");
    let stream_sock = scratch.socket("stream.sock");
    let (prim_srv, prim_stop) = spawn_idle_primary(prim_sock.clone());

    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let dial_num = Arc::new(AtomicUsize::new(0));
    let dial_num_bg = Arc::clone(&dial_num);
    let (allow_dial2_tx, allow_dial2_rx) = mpsc::channel::<()>();
    let (dial1_dropped_tx, dial1_dropped_rx) = mpsc::channel::<()>();
    let (link_tx, link_rx) = mpsc::channel::<String>();

    let listener = UnixListener::bind(&stream_sock).unwrap();
    listener.set_nonblocking(true).unwrap();
    let stream_srv = thread::spawn(move || {
        let mut link_rx = Some(link_rx);
        let mut allow_dial2_rx = Some(allow_dial2_rx);
        let mut dial1_dropped_tx = Some(dial1_dropped_tx);
        let mut threads = Vec::new();
        while !stop_bg.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let v = read_json_line(&mut s).unwrap_or(serde_json::Value::Null);
                    if v["op"].as_str() == Some("watch_links") {
                        let _ = s.write_all(
                            b"{\"ev\":\"bus\",\"up\":true}\n{\"ev\":\"link\",\"host\":\"peer-h3\",\"up\":true,\"ver\":1}\n",
                        );
                        let rx = link_rx.take();
                        let stop_w = Arc::clone(&stop_bg);
                        threads.push(thread::spawn(move || {
                            if let Some(rx) = rx {
                                while !stop_w.load(Ordering::Acquire) {
                                    match rx.recv_timeout(Duration::from_millis(20)) {
                                        Ok(line) => {
                                            if s.write_all(line.as_bytes()).is_err() {
                                                break;
                                            }
                                        }
                                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                                    }
                                }
                            }
                        }));
                        continue;
                    }
                    if v["op"].as_str() == Some("dial") {
                        let n = dial_num_bg.fetch_add(1, Ordering::AcqRel) + 1;
                        let gate = if n == 2 { allow_dial2_rx.take() } else { None };
                        let dropped_notify = if n == 1 {
                            dial1_dropped_tx.take()
                        } else {
                            None
                        };
                        let stop_d = Arc::clone(&stop_bg);
                        threads.push(thread::spawn(move || {
                            if let Some(rx) = gate {
                                let _ = rx.recv_timeout(Duration::from_secs(10));
                            }
                            let _ = s.write_all(b"{\"ok\":true}\n");
                            let mut dec = FrameDecoder::default();
                            let mut next_handle = 1u32;
                            while !stop_d.load(Ordering::Acquire) {
                                let Some(f) = read_frame(&mut s, &mut dec) else {
                                    break;
                                };
                                if f.ty == ty::HELLO {
                                    send_welcome_1_10(&mut s, &format!("h3-{n}"), 1, n as u64);
                                    continue;
                                }
                                if f.ty != ty::REQUEST {
                                    continue;
                                }
                                let req: serde_json::Value =
                                    serde_json::from_slice(&f.payload).unwrap();
                                let r = req["req"].as_u64().unwrap();
                                if req["op"].as_str() == Some("subscribe") {
                                    let tid = req["id"].as_str().unwrap_or("?");
                                    if n == 1 && tid == "p2" {
                                        // Drop dial 1 mid-batch when p2 subscribes while p1 is live!
                                        let _ = s.write_all(&frame::encode_json(
                                            ty::ERROR,
                                            0,
                                            &WireError::new(code::RESTART, "drop mid-p2-subscribe"),
                                        ));
                                        if let Some(tx) = dropped_notify {
                                            let _ = tx.send(());
                                        }
                                        break;
                                    }
                                    let h = next_handle;
                                    next_handle += 1;
                                    send_reply(
                                        &mut s,
                                        r,
                                        serde_json::json!({
                                            "handle": h, "role": "attach",
                                            "seq": 1, "cols": 80, "rows": 24,
                                        }),
                                    );
                                    send_state(
                                        &mut s,
                                        h,
                                        1,
                                        1,
                                        100,
                                        80,
                                        24,
                                        "",
                                        None,
                                        n as u64,
                                        Role::Attach,
                                        false,
                                        None,
                                        false,
                                        None,
                                    );
                                    let banner = if n == 1 {
                                        format!("DIAL1:{tid}")
                                    } else {
                                        format!("DIAL2:{tid}")
                                    };
                                    send_repaint(&mut s, h, 80, 24, banner.as_bytes());
                                } else {
                                    send_reply(&mut s, r, serde_json::json!({}));
                                }
                            }
                        }));
                    } else {
                        let _ = s.write_all(b"{\"ok\":true}\n");
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::yield_now(),
                Err(_) => break,
            }
        }
        for t in threads {
            let _ = t.join();
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_with(
        &Target::socket(&prim_sock),
        HubOptions::default(),
        wake.waker(),
    )
    .unwrap();
    sessions.set_remote_stream_socket(stream_sock);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.is_bus_stream_serving() && sessions.bus_host_link_up("peer-h3") == Some(true)
    }));

    // 1. Mount P1 live on dial 1.
    let p1 = "peer-h3/agents/p1";
    let p2 = "peer-h3/agents/p2";
    assert_eq!(
        sessions.attach_remote(p1).unwrap(),
        RemoteAttachOutcome::Pending
    );
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen(p1)
            .is_some_and(|s| screen_text(s).contains("DIAL1:p1"))
    }));

    // 2. Attach P2 on the same `(peer-h3, agents)` hub; dial 1 drops mid-batch while dial 2 is
    //    gated so we observe P1's intermediate teardown state!
    assert_eq!(
        sessions.attach_remote(p2).unwrap(),
        RemoteAttachOutcome::Pending
    );
    dial1_dropped_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("dial 1 must drop on p2 subscribe");
    assert!(
        wake.wait_until(Duration::from_secs(5), || {
            sessions.pump();
            matches!(
                sessions.conn_state(p1),
                Some(PanelConnState::Reconnecting { .. })
            )
        }),
        "H3: P1 must leave Live and enter Reconnecting when P2's BatchTransportFailed tears down the hub (state={:?})",
        sessions.conn_state(p1)
    );
    assert!(
        screen_text(sessions.screen(p1).unwrap()).trim().is_empty(),
        "H3: P1's cells must be cleared on hub teardown (no ghost text)"
    );

    // 3. Release dial 2 -> BOTH P1 and P2 resubscribe/attach and come back Live!
    allow_dial2_tx.send(()).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen(p1)
            .is_some_and(|s| screen_text(s).contains("DIAL2:p1"))
            && sessions
                .screen(p2)
                .is_some_and(|s| screen_text(s).contains("DIAL2:p2"))
    }));

    drop(link_tx);
    drop(sessions);
    stop.store(true, Ordering::Release);
    let _ = stream_srv.join();
    prim_stop.store(true, Ordering::Release);
    let _ = prim_srv.join();
}

/// Regression test for H5: when the window restores (`set_window_suspended(false)`) while a remote
/// `attach_batch` started under `window_suspended == true` has already subscribed and `g3d-termd`
/// already unsuspended the connection (so a second `Op::Suspend { all: true, suspended: false }`
/// from `BatchAttached` is a server no-op emitting zero `EVENT state`), `awaiting_unsuspend_state`
/// must NOT wedge `true` — screen paints and `send_take` succeeds without synthetic `code::BUSY`.
#[test]
fn h5_window_restore_racing_in_flight_batch_attach_never_wedges_awaiting_unsuspend() {
    let scratch = ScratchDir::new("h5susp");
    let prim_sock = scratch.socket("termd-prim.sock");
    let stream_sock = scratch.socket("stream.sock");
    let (prim_srv, prim_stop) = spawn_idle_primary(prim_sock.clone());

    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let (sub_replied_tx, sub_replied_rx) = mpsc::channel::<()>();
    let (unsusp_sent_tx, unsusp_sent_rx) = mpsc::channel::<()>();
    let (take_seen_tx, take_seen_rx) = mpsc::channel::<()>();
    let (link_tx, link_rx) = mpsc::channel::<String>();

    let listener = UnixListener::bind(&stream_sock).unwrap();
    listener.set_nonblocking(true).unwrap();
    let stream_srv = thread::spawn(move || {
        let mut link_rx = Some(link_rx);
        let mut sub_replied_tx = Some(sub_replied_tx);
        let mut unsusp_sent_tx = Some(unsusp_sent_tx);
        let mut take_seen_tx = Some(take_seen_tx);
        let mut threads = Vec::new();
        while !stop_bg.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let v = read_json_line(&mut s).unwrap_or(serde_json::Value::Null);
                    if v["op"].as_str() == Some("watch_links") {
                        let _ = s.write_all(
                            b"{\"ev\":\"bus\",\"up\":true}\n{\"ev\":\"link\",\"host\":\"peer-h5\",\"up\":true,\"ver\":1}\n",
                        );
                        let rx = link_rx.take();
                        let stop_w = Arc::clone(&stop_bg);
                        threads.push(thread::spawn(move || {
                            if let Some(rx) = rx {
                                while !stop_w.load(Ordering::Acquire) {
                                    match rx.recv_timeout(Duration::from_millis(20)) {
                                        Ok(line) => {
                                            if s.write_all(line.as_bytes()).is_err() {
                                                break;
                                            }
                                        }
                                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                                    }
                                }
                            }
                        }));
                        continue;
                    }
                    if v["op"].as_str() == Some("dial") {
                        let _ = s.write_all(b"{\"ok\":true}\n");
                        let sub_tx = sub_replied_tx.take();
                        let unsusp_tx = unsusp_sent_tx.take();
                        let take_tx = take_seen_tx.take();
                        let stop_d = Arc::clone(&stop_bg);
                        threads.push(thread::spawn(move || {
                            let mut dec = FrameDecoder::default();
                            let mut conn_suspended = false;
                            let mut sub_handle: Option<u32> = None;
                            let mut ver = 0u64;
                            let mut sub_tx = sub_tx;
                            let mut unsusp_tx = unsusp_tx;
                            let mut take_tx = take_tx;
                            while !stop_d.load(Ordering::Acquire) {
                                let Some(f) = read_frame(&mut s, &mut dec) else {
                                    break;
                                };
                                if f.ty == ty::HELLO {
                                    send_welcome_1_10(&mut s, "h5-inst", 1, 1);
                                    continue;
                                }
                                if f.ty != ty::REQUEST {
                                    continue;
                                }
                                let req: serde_json::Value =
                                    serde_json::from_slice(&f.payload).unwrap();
                                let r = req["req"].as_u64().unwrap();
                                match req["op"].as_str() {
                                    Some("suspend") => {
                                        let next = req["suspended"].as_bool().unwrap_or(false);
                                        let was = conn_suspended;
                                        conn_suspended = next;
                                        send_reply(&mut s, r, serde_json::json!({}));
                                        // Exact `g3d-termd` semantics: NO-OP when `now == was`!
                                        if was != next && !next {
                                            if let Some(h) = sub_handle {
                                                ver += 1;
                                                send_state(
                                                    &mut s,
                                                    h,
                                                    ver,
                                                    1,
                                                    100,
                                                    80,
                                                    24,
                                                    "",
                                                    None,
                                                    1,
                                                    Role::Attach,
                                                    false,
                                                    None,
                                                    false,
                                                    None,
                                                );
                                                send_repaint(&mut s, h, 80, 24, b"H5-RESTORED-OK");
                                                if let Some(tx) = unsusp_tx.take() {
                                                    let _ = tx.send(());
                                                }
                                            }
                                        }
                                    }
                                    Some("subscribe") => {
                                        sub_handle = Some(1);
                                        send_reply(
                                            &mut s,
                                            r,
                                            serde_json::json!({
                                                "handle": 1, "role": "attach",
                                                "seq": 1, "cols": 80, "rows": 24,
                                            }),
                                        );
                                        ver += 1;
                                        send_state(
                                            &mut s,
                                            1,
                                            ver,
                                            1,
                                            100,
                                            80,
                                            24,
                                            "",
                                            None,
                                            1,
                                            Role::Attach,
                                            false,
                                            None,
                                            conn_suspended,
                                            None,
                                        );
                                        if !conn_suspended {
                                            send_repaint(&mut s, 1, 80, 24, b"H5-INITIAL");
                                        }
                                        if let Some(tx) = sub_tx.take() {
                                            let _ = tx.send(());
                                        }
                                    }
                                    Some("take") => {
                                        send_reply(
                                            &mut s,
                                            r,
                                            serde_json::json!({"role": "own", "cols": 80, "rows": 24}),
                                        );
                                        ver += 1;
                                        send_state(
                                            &mut s,
                                            1,
                                            ver,
                                            1,
                                            100,
                                            80,
                                            24,
                                            "",
                                            None,
                                            1,
                                            Role::Own,
                                            false,
                                            None,
                                            conn_suspended,
                                            None,
                                        );
                                        if let Some(tx) = take_tx.take() {
                                            let _ = tx.send(());
                                        }
                                    }
                                    _ => send_reply(&mut s, r, serde_json::json!({})),
                                }
                            }
                        }));
                    } else {
                        let _ = s.write_all(b"{\"ok\":true}\n");
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::yield_now(),
                Err(_) => break,
            }
        }
        for t in threads {
            let _ = t.join();
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_with(
        &Target::socket(&prim_sock),
        HubOptions::default(),
        wake.waker(),
    )
    .unwrap();
    sessions.set_remote_stream_socket(stream_sock);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.is_bus_stream_serving() && sessions.bus_host_link_up("peer-h5") == Some(true)
    }));

    // 1. Minimize window, start remote attach (dial + subscribe run while window_suspended=true).
    sessions.set_window_suspended(true);
    let wid = "peer-h5/agents/t1";
    assert_eq!(
        sessions.attach_remote(wid).unwrap(),
        RemoteAttachOutcome::Pending
    );
    // Pump until `Dialed` completes and `flush_remote_pending` starts `attach_batch`!
    // Wait until server has replied to `subscribe` (so `attach_batch` finishes and queues
    // `BatchAttached` in `self.remote.outcomes`), WITHOUT calling `pump()` yet!
    assert!(wake.wait_until(Duration::from_secs(5), || {
        if sub_replied_rx.try_recv().is_ok() {
            return true;
        }
        sessions.pump();
        false
    }));
    // Give `BatchAttached` a brief moment to enqueue (without pumping it) while we restore the
    // window: `set_window_suspended(false)` sends `Op::Suspend { all: true, suspended: false }`
    // to `rhub` BEFORE `BatchAttached` is pumped!
    sessions.set_window_suspended(false);
    unsusp_sent_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("server must receive first unsuspend and emit EVENT state(suspended=false)");

    // Wait briefly so the new session's worker processes `EVENT state(suspended=false)` while
    // `BatchAttached` is still sitting in `outcomes`, then pump `BatchAttached`!
    thread::sleep(Duration::from_millis(30));

    // 2. Now pump `BatchAttached`: reconciles `window_suspended (false) != batch_conn_suspended
    //    (true)`, calls `note_window_suspended(false)` then sends redundant `send_suspend_all(false)`
    //    (server NO-OP!). Worker MUST immediately clear `awaiting_unsuspend_state` and render!
    assert!(
        wake.wait_until(Duration::from_secs(5), || {
            sessions.pump();
            sessions.session(wid).is_some_and(|s| {
                !s.is_awaiting_unsuspend_state()
                    && screen_text(s.screen()).contains("H5-RESTORED-OK")
            })
        }),
        "H5: awaiting_unsuspend_state must not wedge when window restore races BatchAttached"
    );

    // 3. Prove `take` is NOT rejected with synthetic `code::BUSY` and actually reaches the server!
    sessions.take(wid, TakeOptions::default());
    take_seen_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("H5: take must succeed cleanly after restore without synthetic BUSY");
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        assert!(
            !news.iter().any(|n| matches!(n, News::TakeRefused { .. })),
            "H5: unexpected TakeRefused: {news:?}"
        );
        sessions.role(wid) == Some(Role::Own)
    }));

    drop(link_tx);
    drop(sessions);
    stop.store(true, Ordering::Release);
    let _ = stream_srv.join();
    prim_stop.store(true, Ordering::Release);
    let _ = prim_srv.join();
}

/// Regression test for M2 (`RemotePool.hubs` keys case-folded so mixed-case saved ids share one
/// stream hub) and M3b (`Sessions::has_remote_pending_or_live` tracks both pending and live).
#[test]
fn m2_m3b_mixed_case_hosts_share_single_ns_hub_and_track_pending_or_live() {
    let scratch = ScratchDir::new("m2m3b");
    let prim_sock = scratch.socket("termd-prim.sock");
    let stream_sock = scratch.socket("stream.sock");
    let (prim_srv, prim_stop) = spawn_idle_primary(prim_sock.clone());

    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let dial_count = Arc::new(AtomicUsize::new(0));
    let dial_count_bg = Arc::clone(&dial_count);
    let (link_tx, link_rx) = mpsc::channel::<String>();

    let listener = UnixListener::bind(&stream_sock).unwrap();
    listener.set_nonblocking(true).unwrap();
    let stream_srv = thread::spawn(move || {
        let mut link_rx = Some(link_rx);
        let mut threads = Vec::new();
        while !stop_bg.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let v = read_json_line(&mut s).unwrap_or(serde_json::Value::Null);
                    if v["op"].as_str() == Some("watch_links") {
                        let _ = s.write_all(
                            b"{\"ev\":\"bus\",\"up\":true}\n{\"ev\":\"link\",\"host\":\"peer-mix\",\"up\":true,\"ver\":1}\n",
                        );
                        let rx = link_rx.take();
                        let stop_w = Arc::clone(&stop_bg);
                        threads.push(thread::spawn(move || {
                            if let Some(rx) = rx {
                                while !stop_w.load(Ordering::Acquire) {
                                    match rx.recv_timeout(Duration::from_millis(20)) {
                                        Ok(line) => {
                                            if s.write_all(line.as_bytes()).is_err() {
                                                break;
                                            }
                                        }
                                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                                    }
                                }
                            }
                        }));
                        continue;
                    }
                    if v["op"].as_str() == Some("dial") {
                        let n = dial_count_bg.fetch_add(1, Ordering::AcqRel) + 1;
                        let _ = s.write_all(b"{\"ok\":true}\n");
                        let stop_d = Arc::clone(&stop_bg);
                        threads.push(thread::spawn(move || {
                            let mut dec = FrameDecoder::default();
                            let mut next_h = 1u32;
                            while !stop_d.load(Ordering::Acquire) {
                                let Some(f) = read_frame(&mut s, &mut dec) else {
                                    break;
                                };
                                if f.ty == ty::HELLO {
                                    send_welcome_1_10(&mut s, &format!("m2-{n}"), 1, n as u64);
                                    continue;
                                }
                                if f.ty != ty::REQUEST {
                                    continue;
                                }
                                let req: serde_json::Value =
                                    serde_json::from_slice(&f.payload).unwrap();
                                let r = req["req"].as_u64().unwrap();
                                if req["op"].as_str() == Some("subscribe") {
                                    let tid = req["id"].as_str().unwrap_or("?");
                                    let h = next_h;
                                    next_h += 1;
                                    send_reply(
                                        &mut s,
                                        r,
                                        serde_json::json!({
                                            "handle": h, "role": "attach",
                                            "seq": 1, "cols": 80, "rows": 24,
                                        }),
                                    );
                                    send_state(
                                        &mut s,
                                        h,
                                        1,
                                        1,
                                        100,
                                        80,
                                        24,
                                        "",
                                        None,
                                        n as u64,
                                        Role::Attach,
                                        false,
                                        None,
                                        false,
                                        None,
                                    );
                                    send_repaint(&mut s, h, 80, 24, format!("OK:{tid}").as_bytes());
                                } else {
                                    send_reply(&mut s, r, serde_json::json!({}));
                                }
                            }
                        }));
                    } else {
                        let _ = s.write_all(b"{\"ok\":true}\n");
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::yield_now(),
                Err(_) => break,
            }
        }
        for t in threads {
            let _ = t.join();
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_with(
        &Target::socket(&prim_sock),
        HubOptions::default(),
        wake.waker(),
    )
    .unwrap();
    sessions.set_remote_stream_socket(stream_sock);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.is_bus_stream_serving() && sessions.bus_host_link_up("Peer-Mix") == Some(true)
    }));

    let upper = "Peer-Mix/agents/agent-one";
    let lower = "peer-mix/agents/agent-two";
    assert!(!sessions.has_remote_pending_or_live(upper));
    assert_eq!(
        sessions.attach_remote(upper).unwrap(),
        RemoteAttachOutcome::Pending
    );
    assert_eq!(
        sessions.attach_remote(lower).unwrap(),
        RemoteAttachOutcome::Pending
    );
    // M3b: both must report `has_remote_pending_or_live == true` BEFORE becoming live!
    assert!(sessions.has_remote_pending_or_live(upper));
    assert!(sessions.has_remote_pending_or_live(lower));

    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen(upper)
            .is_some_and(|s| screen_text(s).contains("OK:agent-one"))
            && sessions
                .screen(lower)
                .is_some_and(|s| screen_text(s).contains("OK:agent-two"))
    }));
    assert!(sessions.has_remote_pending_or_live(upper));
    assert_eq!(
        dial_count.load(Ordering::Acquire),
        1,
        "M2: mixed-case Peer-Mix and peer-mix must share ONE stream hub (1 dial total)"
    );

    drop(link_tx);
    drop(sessions);
    stop.store(true, Ordering::Release);
    let _ = stream_srv.join();
    prim_stop.store(true, Ordering::Release);
    let _ = prim_srv.join();
}

/// A transient lease the caller asked for itself (the wall's fullscreen hold) is the
/// caller's alone to let go: hiding the panel suspends it but sends no `release`; the
/// caller's own `release` is the only one termd sees.
#[test]
fn a_caller_asked_lease_is_released_by_the_caller_alone() {
    let scratch = ScratchDir::new("callerlease");
    let sock_path = scratch.socket("termd-cl.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();
    let (ops_tx, ops_rx) = mpsc::channel::<String>();

    let server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        send_welcome_1_10(&mut s, "cl-inst", 1, 10);
        let mut state_ver = 1u64;
        while let Some(f) = read_frame(&mut s, &mut dec) {
            if f.ty != ty::REQUEST {
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap();
            let op = v["op"].as_str().unwrap_or("").to_owned();
            match op.as_str() {
                "subscribe" => {
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({
                            "handle": 1, "role": "attach", "seq": 1, "cols": 80, "rows": 24,
                            "generation": 1, "created_at": 1
                        }),
                    );
                    send_state(
                        &mut s,
                        1,
                        state_ver,
                        1,
                        1,
                        80,
                        24,
                        "ag",
                        None,
                        10,
                        Role::Attach,
                        false,
                        None,
                        false,
                        None,
                    );
                    send_repaint(&mut s, 1, 80, 24, b"VACANT");
                }
                "take" => {
                    ops_tx
                        .send(format!("take transient={}", v["transient"]))
                        .unwrap();
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({
                            "role": "own", "cols": 120, "rows": 40, "transient": true,
                            "generation": 1, "lease": "lease-ag", "owner_seq": 2
                        }),
                    );
                    state_ver += 1;
                    send_state(
                        &mut s,
                        1,
                        state_ver,
                        1,
                        1,
                        120,
                        40,
                        "ag",
                        Some(&OwnerInfo {
                            conn: 10,
                            client: "wall".into(),
                            transient: true,
                        }),
                        10,
                        Role::Own,
                        true,
                        Some("lease-ag"),
                        false,
                        Some("take"),
                    );
                }
                "release" | "suspend" => {
                    ops_tx.send(op.clone()).unwrap();
                    send_reply(&mut s, req, serde_json::json!({}));
                }
                "status_follow" => send_reply(&mut s, req, serde_json::json!({"interval_ms": 500})),
                _ => send_reply(&mut s, req, serde_json::json!({})),
            }
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_with(
        &Target::socket(&sock_path),
        HubOptions::default(),
        wake.waker(),
    )
    .unwrap();
    sessions.adopt("ag").unwrap();
    assert!(wake.wait_until(Duration::from_secs(10), || {
        let _ = sessions.pump();
        sessions.role("ag") == Some(Role::Attach)
    }));
    sessions.take(
        "ag",
        TakeOptions {
            size: Some((120, 40)),
            if_vacant: false,
            transient: true,
            lease: None,
            recall: false,
        },
    );
    assert!(wake.wait_until(Duration::from_secs(10), || {
        let _ = sessions.pump();
        sessions.is_transient_owner("ag")
    }));
    let next = || ops_rx.recv_timeout(Duration::from_secs(10)).expect("an op");
    assert_eq!(next(), "take transient=true");

    // Hidden: suspended, not released.
    sessions.panel_hidden("ag");
    // The caller lets it go.
    sessions.release("ag", None);
    assert_eq!(
        [next(), next()],
        ["suspend".to_string(), "release".to_string()],
        "one release, the caller's"
    );
    drop(sessions);
    let _ = server.join();
}

/// A refused caller's take leaves no lease of the caller's: a lease termd grants the
/// session afterwards some other way is cached for a recall as before.
#[test]
fn a_refused_caller_take_leaves_the_session_recalling_other_leases() {
    let scratch = ScratchDir::new("callerref");
    let sock_path = scratch.socket("termd-cr.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        send_welcome_1_10(&mut s, "cr-inst", 1, 10);
        while let Some(f) = read_frame(&mut s, &mut dec) {
            if f.ty != ty::REQUEST {
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap();
            match v["op"].as_str().unwrap_or("") {
                "subscribe" => {
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({
                            "handle": 1, "role": "attach", "seq": 1, "cols": 80, "rows": 24,
                            "generation": 1, "created_at": 1
                        }),
                    );
                    send_state(
                        &mut s,
                        1,
                        1,
                        1,
                        1,
                        80,
                        24,
                        "ag",
                        None,
                        10,
                        Role::Attach,
                        false,
                        None,
                        false,
                        None,
                    );
                    send_repaint(&mut s, 1, 80, 24, b"VACANT");
                }
                "take" => {
                    send_reply_err(&mut s, req, &WireError::new("busy", "handing over"));
                    // A lease reaching the session some other way (granted at subscribe
                    // elsewhere, say): the session's to recall.
                    send_state(
                        &mut s,
                        1,
                        2,
                        1,
                        1,
                        120,
                        40,
                        "ag",
                        Some(&OwnerInfo {
                            conn: 10,
                            client: "wall".into(),
                            transient: true,
                        }),
                        10,
                        Role::Own,
                        true,
                        Some("lease-other"),
                        false,
                        Some("take"),
                    );
                }
                "status_follow" => send_reply(&mut s, req, serde_json::json!({"interval_ms": 500})),
                _ => send_reply(&mut s, req, serde_json::json!({})),
            }
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_with(
        &Target::socket(&sock_path),
        HubOptions::default(),
        wake.waker(),
    )
    .unwrap();
    sessions.adopt("ag").unwrap();
    assert!(wake.wait_until(Duration::from_secs(10), || {
        let _ = sessions.pump();
        sessions.role("ag") == Some(Role::Attach)
    }));
    sessions.take(
        "ag",
        TakeOptions {
            size: Some((120, 40)),
            if_vacant: false,
            transient: true,
            lease: None,
            recall: false,
        },
    );
    assert!(wake.wait_until(Duration::from_secs(10), || {
        let _ = sessions.pump();
        sessions.is_transient_owner("ag") && sessions.cached_lease("ag").is_some()
    }));
    drop(sessions);
    let _ = server.join();
}
