//! Unit/mock-socket integration tests for t114 (`PanelConnState`, clear-on-drop, atomic `REPAINT`
//! restore, `EVENT link`, `News::{ConnState, Role, Reconnecting}`, `brain_failed` preservation,
//! and `kqueue`/`inotify` reconnect watching).

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use term_cells::Cell;
use term_session::{
    code, Flow, HubOptions, Key, LostReason, Mode, News, PanelConnState, PanelExitInfo,
    ReconnectReason, RemoteAttachError, RemoteAttachOutcome, RemoteBridgeConfig, Role, SessionHub,
    Sessions, Subscribe, Target,
};
use termd_client::frame::{self, ty, Frame, FrameDecoder, RepaintHead};
use termd_client::{Welcome, WireError};

static NEXT_TAG: AtomicUsize = AtomicUsize::new(1);

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(tag: &str) -> Self {
        let idx = NEXT_TAG.fetch_add(1, Ordering::Relaxed);
        let path = PathBuf::from(format!("/tmp/g3d-cs-{tag}-{}-{idx}", std::process::id()));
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

fn mock_welcome(instance: &str, generation: u64, mux: bool) -> Welcome {
    let mut features = vec![
        "raw".into(),
        "view".into(),
        "status".into(),
        "key".into(),
        "paste".into(),
        "mouse".into(),
    ];
    if mux {
        features.push("mux".into());
        features.push("link_state".into());
    }
    Welcome {
        proto: [1, 8],
        daemon: if mux {
            "agent-screen-mux/test".into()
        } else {
            "g3d-termd/mock".into()
        },
        engine: "mock-vt".into(),
        ns: (!mux).then(|| "mock".into()),
        pid: Some(std::process::id()),
        features,
        max_frame: 16 << 20,
        instance: Some(instance.into()),
        generation: Some(generation),
        holder: None,
    }
}

fn read_frame(sock: &mut UnixStream, dec: &mut FrameDecoder) -> Option<Frame> {
    let mut buf = [0u8; 4096];
    loop {
        if let Some(f) = dec.next_frame().unwrap() {
            return Some(f);
        }
        match sock.read(&mut buf) {
            Ok(0) => return None,
            Ok(n) => dec.feed(&buf[..n]),
            Err(_) => return None,
        }
    }
}

fn send_welcome(sock: &mut UnixStream, instance: &str, generation: u64, mux: bool) {
    sock.write_all(&frame::encode_json(
        ty::WELCOME,
        0,
        &mock_welcome(instance, generation, mux),
    ))
    .unwrap();
}

fn send_reply(sock: &mut UnixStream, req: u64, mut body: serde_json::Value) {
    if let Some(obj) = body.as_object_mut() {
        obj.insert("req".into(), serde_json::json!(req));
        obj.insert("ok".into(), serde_json::json!(true));
    }
    sock.write_all(&frame::encode_json(ty::REPLY, 0, &body))
        .unwrap();
}

fn send_repaint(sock: &mut UnixStream, handle: u32, cols: u16, rows: u16, bytes: &[u8]) {
    sock.write_all(&frame::encode_repaint(
        handle,
        RepaintHead {
            seq: 1,
            cols,
            rows,
            flags: 0,
        },
        bytes,
    ))
    .unwrap();
}

fn send_link(sock: &mut UnixStream, handle: u32, body: serde_json::Value) {
    sock.write_all(&frame::encode_json(ty::EVENT, handle, &body))
        .unwrap();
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

#[test]
fn mux_link_drop_clears_front_screen_and_repaint_restores_atomically() {
    let scratch = ScratchDir::new("muxdrop");
    let sock_path = scratch.socket("remote.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();
    let (drop_tx, drop_rx) = mpsc::channel();
    let (restore_tx, restore_rx) = mpsc::channel();
    let (key_seen_tx, key_seen_rx) = mpsc::channel();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut stream, &mut dec).unwrap(); // HELLO
        stream
            .write_all(&frame::encode_json(
                ty::WELCOME,
                0,
                &mock_welcome("mux-1", 1, true),
            ))
            .unwrap();

        let sub_f = read_frame(&mut stream, &mut dec).unwrap();
        let sub_v: serde_json::Value = serde_json::from_slice(&sub_f.payload).unwrap();
        assert_eq!(sub_v["op"], "subscribe");
        assert_eq!(sub_v["id"], "peer-a/rs-wall/t1");
        stream
            .write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": sub_v["req"], "ok": true, "handle": 7, "role": "attach",
                    "seq": 1, "cols": 60, "rows": 12, "instance": "rem-1", "generation": 1
                }),
            ))
            .unwrap();
        stream
            .write_all(&frame::encode_json(
                ty::EVENT,
                7,
                &serde_json::json!({
                    "ev": "link", "state": "live", "host": "peer-a", "ns": "rs-wall",
                    "terminal": "t1", "instance": "rem-1", "generation": 1
                }),
            ))
            .unwrap();
        stream
            .write_all(&frame::encode_repaint(
                7,
                RepaintHead {
                    seq: 1,
                    cols: 60,
                    rows: 12,
                    flags: 0,
                },
                b"STALE-REMOTE-LINE",
            ))
            .unwrap();

        // Wait until client confirms initial text is on screen, then drop the remote link.
        drop_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        stream
            .write_all(&frame::encode_json(
                ty::EVENT,
                7,
                &serde_json::json!({
                    "ev": "link", "state": "reconnecting", "host": "peer-a",
                    "ns": "rs-wall", "terminal": "t1", "reason": "host_offline"
                }),
            ))
            .unwrap();

        // Wait until client confirms blank screen + ignored key, then restore with `link live` + `REPAINT`.
        restore_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        stream
            .write_all(&frame::encode_json(
                ty::EVENT,
                7,
                &serde_json::json!({
                    "ev": "link", "state": "live", "host": "peer-a", "ns": "rs-wall",
                    "terminal": "t1", "instance": "rem-1", "generation": 2
                }),
            ))
            .unwrap();
        stream
            .write_all(&frame::encode_repaint(
                7,
                RepaintHead {
                    seq: 50,
                    cols: 60,
                    rows: 12,
                    flags: 0,
                },
                b"FRESH-REMOTE-LINE",
            ))
            .unwrap();

        // Only the post-restore key should arrive (the key sent while Reconnecting must be dropped!).
        let key_f = read_frame(&mut stream, &mut dec).unwrap();
        let key_v: serde_json::Value = serde_json::from_slice(&key_f.payload).unwrap();
        assert_eq!(key_v["op"], "key");
        assert_eq!(key_v["key"], "y");
        stream
            .write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({"req": key_v["req"], "ok": true, "written": 1}),
            ))
            .unwrap();
        key_seen_tx.send(()).unwrap();
        let _ = read_frame(&mut stream, &mut dec);
    });

    let wake = Arc::new(WakeSignal::default());
    let hub = SessionHub::connect_with(
        &Target::socket(&sock_path),
        HubOptions::default(),
        wake.waker(),
    )
    .unwrap();
    let mut sess = hub
        .attach_with_options(&Subscribe {
            id: "peer-a/rs-wall/t1".into(),
            mode: Mode::Raw,
            role: Role::Attach,
            history_rows: None,
            flow: Some(Flow::Lossy),
            cols: None,
            rows: None,
        })
        .unwrap();

    assert!(wake.wait_until(Duration::from_secs(5), || {
        sess.pump();
        screen_text(sess.screen()).contains("STALE-REMOTE-LINE")
    }));
    assert_eq!(
        sess.conn_state(),
        &PanelConnState::Live {
            instance: "rem-1".into(),
            generation: 1,
        }
    );

    drop_tx.send(()).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sess.pump();
        matches!(
            sess.conn_state(),
            PanelConnState::Reconnecting {
                reason: ReconnectReason::HostOffline,
                host: Some(h),
            } if h == "peer-a"
        )
    }));
    assert!(
        is_screen_completely_blank(sess.screen()),
        "stale cells survived disconnect: {:?}",
        screen_text(sess.screen())
    );
    assert!(sess.row_text(0).is_empty(), "Vt text must also be blanked");

    // Key typed while non-live must be ignored completely.
    sess.send_key(Key {
        code: "KeyX".into(),
        key: "x".into(),
        text: "x".into(),
        ..Key::default()
    });

    restore_tx.send(()).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sess.pump();
        sess.conn_state().is_live()
    }));
    // Atomic swap: the very moment `conn_state` returns to `Live`, the fresh repaint is present!
    assert_eq!(
        sess.conn_state(),
        &PanelConnState::Live {
            instance: "rem-1".into(),
            generation: 2,
        }
    );
    assert!(
        screen_text(sess.screen()).contains("FRESH-REMOTE-LINE"),
        "expected atomic REPAINT with Live transition, got {:?}",
        screen_text(sess.screen())
    );
    assert!(!screen_text(sess.screen()).contains("STALE-REMOTE-LINE"));

    // Post-restore input flows normally.
    sess.send_key(Key {
        code: "KeyY".into(),
        key: "y".into(),
        text: "y".into(),
        ..Key::default()
    });
    key_seen_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    drop(sess);
    drop(hub);
    server.join().unwrap();
}

#[test]
fn clear_on_drop_bypasses_dec2026_sync_frame_hold() {
    let scratch = ScratchDir::new("syncdrop");
    let sock_path = scratch.socket("remote.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();
    let (drop_tx, drop_rx) = mpsc::channel();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut stream, &mut dec).unwrap();
        stream
            .write_all(&frame::encode_json(
                ty::WELCOME,
                0,
                &mock_welcome("mux-sync", 1, true),
            ))
            .unwrap();
        let sub_f = read_frame(&mut stream, &mut dec).unwrap();
        let sub_v: serde_json::Value = serde_json::from_slice(&sub_f.payload).unwrap();
        stream
            .write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({
                    "req": sub_v["req"], "ok": true, "handle": 2, "role": "attach",
                    "seq": 1, "cols": 60, "rows": 12
                }),
            ))
            .unwrap();
        stream
            .write_all(&frame::encode_repaint(
                2,
                RepaintHead {
                    seq: 1,
                    cols: 60,
                    rows: 12,
                    flags: 0,
                },
                b"BEFORE-SYNC",
            ))
            .unwrap();
        drop_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // Open a DEC 2026 synchronized-output frame without closing it, then drop the link!
        stream
            .write_all(&frame::encode_output(2, 2, b"\x1b[?2026hMID-FRAME"))
            .unwrap();
        stream
            .write_all(&frame::encode_json(
                ty::EVENT,
                2,
                &serde_json::json!({
                    "ev": "link", "state": "reconnecting", "host": "peer-a",
                    "ns": "rs-wall", "terminal": "t1", "reason": "bus_down"
                }),
            ))
            .unwrap();
        let _ = read_frame(&mut stream, &mut dec);
    });

    let wake = Arc::new(WakeSignal::default());
    let hub = SessionHub::connect_with(
        &Target::socket(&sock_path),
        HubOptions::default(),
        wake.waker(),
    )
    .unwrap();
    let mut sess = hub
        .attach_with_options(&Subscribe {
            id: "peer-a/rs-wall/t1".into(),
            mode: Mode::Raw,
            role: Role::Attach,
            history_rows: None,
            flow: Some(Flow::Lossy),
            cols: None,
            rows: None,
        })
        .unwrap();

    assert!(wake.wait_until(Duration::from_secs(5), || {
        sess.pump();
        screen_text(sess.screen()).contains("BEFORE-SYNC")
    }));

    drop_tx.send(()).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sess.pump();
        matches!(
            sess.conn_state(),
            PanelConnState::Reconnecting {
                reason: ReconnectReason::BusDropped,
                ..
            }
        ) && is_screen_completely_blank(sess.screen())
    }));

    drop(sess);
    drop(hub);
    server.join().unwrap();
}

#[test]
fn mux_offline_subscribe_starts_cleared_and_link_ended_stays_mounted_until_dismiss() {
    let scratch = ScratchDir::new("muxend");
    let sock_path = scratch.socket("remote.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();
    let (end_tx, end_rx) = mpsc::channel();
    let (unsub_tx, unsub_rx) = mpsc::channel();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut stream, &mut dec).unwrap();
        stream
            .write_all(&frame::encode_json(
                ty::WELCOME,
                0,
                &mock_welcome("mux-end", 1, true),
            ))
            .unwrap();

        let sub_f = read_frame(&mut stream, &mut dec).unwrap();
        let sub_v: serde_json::Value = serde_json::from_slice(&sub_f.payload).unwrap();
        // Offline host: REPLY omits seq/cols/rows, followed by `link reconnecting`.
        stream
            .write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({"req": sub_v["req"], "ok": true, "handle": 3, "role": "attach"}),
            ))
            .unwrap();
        stream
            .write_all(&frame::encode_json(
                ty::EVENT,
                3,
                &serde_json::json!({
                    "ev": "link", "state": "reconnecting", "host": "peer-b",
                    "ns": "agents", "terminal": "agent-worker", "reason": "host_offline"
                }),
            ))
            .unwrap();

        // Host wakes up and reports the remote agent exited while disconnected.
        end_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        stream
            .write_all(&frame::encode_json(
                ty::EVENT,
                3,
                &serde_json::json!({
                    "ev": "link",
                    "state": "ended",
                    "host": "peer-b",
                    "ns": "agents",
                    "terminal": "agent-worker",
                    "ended_at_ms": 1_796_662_800_000u64,
                    "ended_at_approx": false,
                    "exit": {"code": 0}
                }),
            ))
            .unwrap();

        // When the wall dismisses the [exited] card and drops the session, `unsubscribe` arrives!
        let unsub_f = read_frame(&mut stream, &mut dec).unwrap();
        let unsub_v: serde_json::Value = serde_json::from_slice(&unsub_f.payload).unwrap();
        assert_eq!(unsub_v["op"], "unsubscribe");
        assert_eq!(unsub_v["handle"], 3);
        stream
            .write_all(&frame::encode_json(
                ty::REPLY,
                0,
                &serde_json::json!({"req": unsub_v["req"], "ok": true}),
            ))
            .unwrap();
        unsub_tx.send(()).unwrap();
        let _ = read_frame(&mut stream, &mut dec);
    });

    let wake = Arc::new(WakeSignal::default());
    let hub = SessionHub::connect_with(
        &Target::socket(&sock_path),
        HubOptions::default(),
        wake.waker(),
    )
    .unwrap();
    let mut sess = hub
        .attach_with_options(&Subscribe {
            id: "worker@peer-b".into(),
            mode: Mode::Raw,
            role: Role::Attach,
            history_rows: None,
            flow: Some(Flow::Lossy),
            cols: None,
            rows: None,
        })
        .unwrap();

    // Starts cleared and reconnecting even before the first pump.
    assert!(is_screen_completely_blank(sess.screen()));
    assert!(!sess.conn_state().is_live());
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sess.pump();
        sess.conn_state().host() == Some("peer-b")
    }));

    end_tx.send(()).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sess.pump();
        sess.conn_state().is_dismissible_ended()
    }));
    assert_eq!(
        sess.conn_state(),
        &PanelConnState::Ended {
            exit: Some(PanelExitInfo {
                code: Some(0),
                signal: None,
            }),
            ended_at_ms: Some(1_796_662_800_000),
            ended_at_approx: false,
            dismissible: true,
        }
    );
    assert!(is_screen_completely_blank(sess.screen()));
    assert!(
        !sess.is_closed(),
        "dismissible remote [exited] card stays mounted until Dismiss"
    );

    // Dismissing drops the session and sends `unsubscribe` to free the bridge handle.
    drop(sess);
    unsub_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    drop(hub);
    server.join().unwrap();
}

#[test]
fn sessions_local_restart_clears_restores_and_emits_news_conn_state_and_role() {
    let scratch = ScratchDir::new("locrest");
    let sock_path = scratch.socket("termd-rs.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();
    let (start_restart_tx, start_restart_rx) = mpsc::channel();
    let (allow_welcome_tx, allow_welcome_rx) = mpsc::channel();

    let server = thread::spawn(move || {
        // Generation 1.
        let (mut s1, _) = listener.accept().unwrap();
        let mut dec1 = FrameDecoder::default();
        let _ = read_frame(&mut s1, &mut dec1).unwrap();
        s1.write_all(&frame::encode_json(
            ty::WELCOME,
            0,
            &mock_welcome("loc-inst", 1, false),
        ))
        .unwrap();

        loop {
            let f = read_frame(&mut s1, &mut dec1).unwrap();
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            match v["op"].as_str() {
                Some("status_follow") => {
                    s1.write_all(&frame::encode_json(
                        ty::REPLY,
                        0,
                        &serde_json::json!({"req": v["req"], "ok": true, "interval_ms": 500}),
                    ))
                    .unwrap();
                }
                Some("subscribe") => {
                    s1.write_all(&frame::encode_json(
                        ty::REPLY,
                        0,
                        &serde_json::json!({
                            "req": v["req"], "ok": true, "handle": 1, "role": "own",
                            "seq": 1, "cols": 80, "rows": 24
                        }),
                    ))
                    .unwrap();
                    s1.write_all(&frame::encode_repaint(
                        1,
                        RepaintHead {
                            seq: 1,
                            cols: 80,
                            rows: 24,
                            flags: 0,
                        },
                        b"BEFORE-RESTART",
                    ))
                    .unwrap();
                    break;
                }
                _ => {
                    s1.write_all(&frame::encode_json(
                        ty::REPLY,
                        0,
                        &serde_json::json!({"req": v["req"], "ok": true}),
                    ))
                    .unwrap();
                }
            }
        }

        start_restart_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        // Emit a role change before planned restart to test `News::Role` too.
        s1.write_all(&frame::encode_json(
            ty::EVENT,
            1,
            &serde_json::json!({"ev": "role", "role": "attach"}),
        ))
        .unwrap();
        s1.write_all(&frame::encode_json(
            ty::ERROR,
            0,
            &WireError::new(code::RESTART, "upgrading brain"),
        ))
        .unwrap();
        drop(s1);

        // Generation 2: accept direct holder connect, pause until client observes cleared
        // `Reconnecting` state, then answer `WELCOME` + re-subscribe + initial `REPAINT`.
        let (mut s2, _) = listener.accept().unwrap();
        let mut dec2 = FrameDecoder::default();
        let _ = read_frame(&mut s2, &mut dec2).unwrap(); // HELLO
        allow_welcome_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        s2.write_all(&frame::encode_json(
            ty::WELCOME,
            0,
            &mock_welcome("loc-inst", 2, false),
        ))
        .unwrap();

        let resub = read_frame(&mut s2, &mut dec2).unwrap();
        let resub_v: serde_json::Value = serde_json::from_slice(&resub.payload).unwrap();
        assert_eq!(resub_v["op"], "subscribe");
        s2.write_all(&frame::encode_json(
            ty::REPLY,
            0,
            &serde_json::json!({
                "req": resub_v["req"], "ok": true, "handle": 1, "role": "attach",
                "seq": 20, "cols": 80, "rows": 24
            }),
        ))
        .unwrap();
        s2.write_all(&frame::encode_repaint(
            1,
            RepaintHead {
                seq: 20,
                cols: 80,
                rows: 24,
                flags: 0,
            },
            b"AFTER-RESTART",
        ))
        .unwrap();
        while let Some(f) = read_frame(&mut s2, &mut dec2) {
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let reply = if v["op"] == "status_follow" {
                serde_json::json!({"req": v["req"], "ok": true, "interval_ms": 500})
            } else {
                serde_json::json!({"req": v["req"], "ok": true})
            };
            let _ = s2.write_all(&frame::encode_json(ty::REPLY, 0, &reply));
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

    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen("t1")
            .is_some_and(|s| screen_text(s).contains("BEFORE-RESTART"))
    }));

    start_restart_tx.send(()).unwrap();
    let mut saw_role = false;
    let mut saw_daemon_reconnecting = false;
    let mut saw_panel_reconnecting = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            match n {
                News::Role {
                    id,
                    role: Role::Attach,
                    owner: None,
                } if id == "t1" => saw_role = true,
                News::Reconnecting { planned: true, .. } => saw_daemon_reconnecting = true,
                News::ConnState {
                    id,
                    state:
                        PanelConnState::Reconnecting {
                            reason: ReconnectReason::TermdRestart,
                            host: None,
                        },
                } if id == "t1" => saw_panel_reconnecting = true,
                _ => {}
            }
        }
        saw_role && saw_daemon_reconnecting && saw_panel_reconnecting
    }));
    assert!(is_screen_completely_blank(sessions.screen("t1").unwrap()));

    allow_welcome_tx.send(()).unwrap();
    let mut saw_live_again = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            if matches!(
                n,
                News::ConnState {
                    id,
                    state: PanelConnState::Live {
                        instance,
                        generation: 2,
                    },
                } if id == "t1" && instance == "loc-inst"
            ) {
                saw_live_again = true;
            }
        }
        saw_live_again
            && sessions
                .screen("t1")
                .is_some_and(|s| screen_text(s).contains("AFTER-RESTART"))
    }));

    drop(sessions);
    server.join().unwrap();
}

#[test]
fn sessions_brain_failed_keeps_panel_mounted_cleared_and_recovers_via_log_fs_watch() {
    let scratch = ScratchDir::new("bfkeep");
    let target = Target::namespace_in(&scratch.0, "bf");
    let sock_path = target.resolve_socket().unwrap();
    let log_path = target.log_path();
    fs::write(&log_path, b"holder booted\n").unwrap();
    let listener = UnixListener::bind(&sock_path).unwrap();

    let (fail_tx, fail_rx) = mpsc::channel();
    let (rescue_tx, rescue_rx) = mpsc::channel();
    let log_for_server = log_path.clone();

    let server = thread::spawn(move || {
        // Connection 1: live terminal `t1`.
        let (mut s1, _) = listener.accept().unwrap();
        let mut dec1 = FrameDecoder::default();
        let _ = read_frame(&mut s1, &mut dec1).unwrap();
        s1.write_all(&frame::encode_json(
            ty::WELCOME,
            0,
            &mock_welcome("bf-inst", 1, false),
        ))
        .unwrap();
        loop {
            let f = read_frame(&mut s1, &mut dec1).unwrap();
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            match v["op"].as_str() {
                Some("status_follow") => {
                    s1.write_all(&frame::encode_json(
                        ty::REPLY,
                        0,
                        &serde_json::json!({"req": v["req"], "ok": true, "interval_ms": 500}),
                    ))
                    .unwrap();
                }
                Some("subscribe") => {
                    s1.write_all(&frame::encode_json(
                        ty::REPLY,
                        0,
                        &serde_json::json!({
                            "req": v["req"], "ok": true, "handle": 1, "role": "own",
                            "seq": 1, "cols": 80, "rows": 24
                        }),
                    ))
                    .unwrap();
                    s1.write_all(&frame::encode_repaint(
                        1,
                        RepaintHead {
                            seq: 1,
                            cols: 80,
                            rows: 24,
                            flags: 0,
                        },
                        b"FROZEN-IN-HOLDER",
                    ))
                    .unwrap();
                    break;
                }
                _ => {}
            }
        }

        // Crash brain -> holder answers `ERROR brain_failed` on direct reconnect AND on the
        // watcher's initial probe.
        fail_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        drop(s1);

        let (mut s_fail1, _) = listener.accept().unwrap();
        let _ = s_fail1.write_all(&frame::encode_json(
            ty::ERROR,
            0,
            &WireError::new(code::BRAIN_FAILED, "brain crashed 5 times; rescue needed"),
        ));
        drop(s_fail1);

        // Refuse any immediate watcher probes with `brain_failed` until rescue triggers.
        let rescued = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let rescued_bg = Arc::clone(&rescued);
        let trigger = thread::spawn(move || {
            rescue_rx.recv().unwrap();
            rescued_bg.store(true, std::sync::atomic::Ordering::Release);
            // Simulate `SIGHUP` brain start: write a positive brain-started line to `log_path`
            // so `inotify`/`kqueue` wakes the watcher immediately without any timer!
            let mut f = fs::OpenOptions::new()
                .append(true)
                .open(&log_for_server)
                .unwrap();
            f.write_all(b"brain started: pid 9999 (generation 2)\n")
                .unwrap();
        });

        let (mut s2, mut dec2) = loop {
            let (mut s, _) = listener.accept().unwrap();
            let mut dec = FrameDecoder::default();
            let _ = read_frame(&mut s, &mut dec);
            if !rescued.load(std::sync::atomic::Ordering::Acquire) {
                let _ = s.write_all(&frame::encode_json(
                    ty::ERROR,
                    0,
                    &WireError::new(code::BRAIN_FAILED, "brain crashed 5 times; rescue needed"),
                ));
                continue;
            }
            break (s, dec);
        };
        trigger.join().unwrap();

        // Connection 2: rescued brain!
        s2.write_all(&frame::encode_json(
            ty::WELCOME,
            0,
            &mock_welcome("bf-inst", 2, false),
        ))
        .unwrap();
        while let Some(f) = read_frame(&mut s2, &mut dec2) {
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            match v["op"].as_str() {
                Some("status_follow") => {
                    let _ = s2.write_all(&frame::encode_json(
                        ty::REPLY,
                        0,
                        &serde_json::json!({"req": v["req"], "ok": true, "interval_ms": 500}),
                    ));
                }
                Some("list") => {
                    let _ = s2.write_all(&frame::encode_json(
                        ty::REPLY,
                        0,
                        &serde_json::json!({
                            "req": v["req"], "ok": true,
                            "terminals": [{
                                "id": "t1", "handle": 1, "pid": 123, "argv": ["/bin/sh"],
                                "cwd": "/tmp", "cols": 80, "rows": 24, "title": "",
                                "alt": false, "seq": 5, "created_at": 1,
                                "subscribers": {"own": 0, "attach": 0, "watch": 0}
                            }]
                        }),
                    ));
                }
                Some("subscribe") => {
                    let _ = s2.write_all(&frame::encode_json(
                        ty::REPLY,
                        0,
                        &serde_json::json!({
                            "req": v["req"], "ok": true, "handle": 1, "role": "own",
                            "seq": 5, "cols": 80, "rows": 24
                        }),
                    ));
                    let _ = s2.write_all(&frame::encode_repaint(
                        1,
                        RepaintHead {
                            seq: 5,
                            cols: 80,
                            rows: 24,
                            flags: 0,
                        },
                        b"RESCUED-ALIVE",
                    ));
                }
                _ => {
                    let _ = s2.write_all(&frame::encode_json(
                        ty::REPLY,
                        0,
                        &serde_json::json!({"req": v["req"], "ok": true}),
                    ));
                }
            }
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_with(&target, HubOptions::default(), wake.waker()).unwrap();
    sessions.adopt("t1").unwrap();

    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen("t1")
            .is_some_and(|s| screen_text(s).contains("FROZEN-IN-HOLDER"))
    }));

    fail_tx.send(()).unwrap();
    let mut saw_disconnected_bf = false;
    let mut saw_lost_bf = false;
    let mut saw_ended = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            match n {
                News::Ended { .. } => saw_ended = true,
                News::Disconnected { code: Some(c), .. } if c == code::BRAIN_FAILED => {
                    saw_disconnected_bf = true
                }
                News::ConnState {
                    id,
                    state:
                        PanelConnState::Lost {
                            reason: LostReason::BrainFailed,
                            ..
                        },
                } if id == "t1" => saw_lost_bf = true,
                _ => {}
            }
        }
        saw_disconnected_bf && saw_lost_bf
    }));
    assert!(
        !saw_ended,
        "brain_failed must keep panels mounted (no News::Ended)"
    );
    assert!(sessions.screen("t1").is_some());
    assert!(is_screen_completely_blank(sessions.screen("t1").unwrap()));

    // Trigger rescue via log write -> `fs_watch` wakes immediately and reconnects!
    rescue_tx.send(()).unwrap();
    let mut live_ids = None;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        if let Some(ids) = sessions.take_reconnected() {
            live_ids = Some(ids);
            true
        } else {
            false
        }
    }));
    assert_eq!(live_ids, Some(vec!["t1".to_owned()]));
    sessions.adopt("t1").unwrap();

    let mut saw_back_live = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            if matches!(
                n,
                News::ConnState {
                    id,
                    state: PanelConnState::Live {
                        generation: 2,
                        ..
                    },
                } if id == "t1"
            ) {
                saw_back_live = true;
            }
        }
        saw_back_live
            && sessions
                .screen("t1")
                .is_some_and(|s| screen_text(s).contains("RESCUED-ALIVE"))
    }));

    drop(sessions);
    server.join().unwrap();
}

#[test]
fn sessions_fs_watch_detects_returning_daemon_without_polling() {
    let scratch = ScratchDir::new("fswret");
    let target = Target::namespace_in(&scratch.0, "ret");
    let sock_path = target.resolve_socket().unwrap();
    let listener1 = UnixListener::bind(&sock_path).unwrap();
    let (rebind_tx, rebind_rx) = mpsc::channel();
    let sock_for_server = sock_path.clone();

    let server = thread::spawn(move || {
        let (mut s1, _) = listener1.accept().unwrap();
        let mut dec1 = FrameDecoder::default();
        let _ = read_frame(&mut s1, &mut dec1).unwrap();
        s1.write_all(&frame::encode_json(
            ty::WELCOME,
            0,
            &mock_welcome("ret-1", 1, false),
        ))
        .unwrap();
        let f = read_frame(&mut s1, &mut dec1).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
        s1.write_all(&frame::encode_json(
            ty::REPLY,
            0,
            &serde_json::json!({"req": v["req"], "ok": true, "interval_ms": 500}),
        ))
        .unwrap();

        // Exit cleanly and unlink socket.
        s1.write_all(&frame::encode_json(
            ty::ERROR,
            0,
            &WireError::new(code::EXITING, "stopped"),
        ))
        .unwrap();
        drop(s1);
        drop(listener1);
        let _ = fs::remove_file(&sock_for_server);

        rebind_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let listener2 = UnixListener::bind(&sock_for_server).unwrap();
        let (mut s2, _) = listener2.accept().unwrap();
        let mut dec2 = FrameDecoder::default();
        let _ = read_frame(&mut s2, &mut dec2).unwrap();
        s2.write_all(&frame::encode_json(
            ty::WELCOME,
            0,
            &mock_welcome("ret-2", 1, false),
        ))
        .unwrap();
        while let Some(f) = read_frame(&mut s2, &mut dec2) {
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let reply = match v["op"].as_str() {
                Some("status_follow") => {
                    serde_json::json!({"req": v["req"], "ok": true, "interval_ms": 500})
                }
                Some("list") => serde_json::json!({"req": v["req"], "ok": true, "terminals": []}),
                _ => serde_json::json!({"req": v["req"], "ok": true}),
            };
            let _ = s2.write_all(&frame::encode_json(ty::REPLY, 0, &reply));
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_with(&target, HubOptions::default(), wake.waker()).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        news.iter()
            .any(|n| matches!(n, News::Disconnected { code: Some(c), .. } if c == code::EXITING))
    }));
    assert!(sessions.primary_gone());

    // Re-bind the socket; `inotify`/`kqueue` wakes the watcher without polling.
    rebind_tx.send(()).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.take_reconnected().is_some()
    }));
    assert!(!sessions.primary_gone());

    drop(sessions);
    server.join().unwrap();
}

#[test]
fn repaint_after_link_ended_or_lost_is_ignored_and_output_during_pending_live_waits_for_repaint() {
    let scratch = ScratchDir::new("ghost");
    let sock_path = scratch.socket("remote.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();
    let (step_tx, step_rx) = mpsc::channel::<u8>();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut stream, &mut dec).unwrap();
        send_welcome(&mut stream, "bridge-ghost", 1, true);

        let sub_req = read_frame(&mut stream, &mut dec).unwrap();
        let sub_v: serde_json::Value = serde_json::from_slice(&sub_req.payload).unwrap();
        send_reply(
            &mut stream,
            sub_v["req"].as_u64().unwrap(),
            serde_json::json!({
                "handle": 15,
                "role": "attach",
                "seq": 1,
                "cols": 80,
                "rows": 24
            }),
        );
        send_repaint(&mut stream, 15, 80, 24, b"LIVE-TEXT");

        // Step 1: link drops; send a stale in-flight REPAINT while still Reconnecting
        // (with no `link live` / `pending_live` armed) followed by a FIFO sentinel TITLE.
        assert_eq!(step_rx.recv().unwrap(), 1);
        send_link(
            &mut stream,
            15,
            serde_json::json!({
                "ev": "link",
                "state": "reconnecting",
                "reason": "host_offline",
                "host": "peer-a"
            }),
        );
        send_repaint(&mut stream, 15, 80, 24, b"STALE-RECONNECT-GHOST");
        send_link(
            &mut stream,
            15,
            serde_json::json!({ "ev": "title", "title": "SENTINEL-STALE-REPAINT" }),
        );

        // Step 2: link live + premature OUTPUT (must stay cleared until REPAINT), followed by
        // a FIFO sentinel TITLE so the test waits on exact frame order with zero sleeps.
        assert_eq!(step_rx.recv().unwrap(), 2);
        send_link(
            &mut stream,
            15,
            serde_json::json!({
                "ev": "link",
                "state": "live",
                "host": "peer-a",
                "instance": "inst-a",
                "generation": 2
            }),
        );
        let mut out_hdr = Vec::new();
        out_hdr.extend_from_slice(&2u64.to_le_bytes());
        out_hdr.extend_from_slice(b"PREMATURE-OUTPUT");
        stream
            .write_all(&frame::encode(ty::OUTPUT, 15, &out_hdr))
            .unwrap();
        send_link(
            &mut stream,
            15,
            serde_json::json!({ "ev": "title", "title": "SENTINEL-PREMATURE-OUTPUT" }),
        );

        // Step 3: authoritative REPAINT returns to Live cleanly.
        assert_eq!(step_rx.recv().unwrap(), 3);
        send_repaint(&mut stream, 15, 80, 24, b"FRESH-REPAINT");

        // Step 4: link ended, followed by a stray late REPAINT (must NOT redraw ghost text!)
        // and a FIFO sentinel TITLE.
        assert_eq!(step_rx.recv().unwrap(), 4);
        send_link(
            &mut stream,
            15,
            serde_json::json!({
                "ev": "link",
                "state": "ended",
                "host": "peer-a",
                "ended_at_ms": 1_796_662_800_000u64,
                "ended_at_approx": false,
                "exit": { "code": 0 }
            }),
        );
        send_repaint(&mut stream, 15, 80, 24, b"GHOST-AFTER-ENDED");
        send_link(
            &mut stream,
            15,
            serde_json::json!({ "ev": "title", "title": "SENTINEL-LATE-REPAINT" }),
        );

        let _ = read_frame(&mut stream, &mut dec);
    });

    let wake = Arc::new(WakeSignal::default());
    let hub = SessionHub::connect_with(
        &Target::socket(&sock_path),
        HubOptions::default(),
        wake.waker(),
    )
    .unwrap();
    let mut sess = hub
        .attach_with_options(&Subscribe {
            id: "peer-a/rs-wall/t1".into(),
            mode: Mode::Raw,
            role: Role::Attach,
            history_rows: None,
            flow: Some(Flow::Lossy),
            cols: None,
            rows: None,
        })
        .unwrap();

    assert!(wake.wait_until(Duration::from_secs(5), || {
        sess.pump();
        screen_text(sess.screen()).contains("LIVE-TEXT")
    }));

    // Stale in-flight REPAINT arriving while Reconnecting without `pending_live` must NOT paint
    // or flip to Live: wait on the FIFO sentinel title sent right after it.
    step_tx.send(1).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sess.pump();
        sess.osc_title() == "SENTINEL-STALE-REPAINT"
    }));
    assert!(
        matches!(
            sess.conn_state(),
            PanelConnState::Reconnecting {
                reason: ReconnectReason::HostOffline,
                ..
            }
        ),
        "stale REPAINT without pending_live must not flip state to Live: {:?}",
        sess.conn_state()
    );
    assert!(
        is_screen_completely_blank(sess.screen()),
        "stale REPAINT while Reconnecting redrew ghost text: {:?}",
        screen_text(sess.screen())
    );

    // Premature OUTPUT while `pending_live` is armed must NOT paint or flip state to Live.
    step_tx.send(2).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sess.pump();
        sess.osc_title() == "SENTINEL-PREMATURE-OUTPUT"
    }));
    assert!(sess.is_pending_live());
    assert!(matches!(
        sess.conn_state(),
        PanelConnState::Reconnecting { .. }
    ));
    assert!(
        is_screen_completely_blank(sess.screen()),
        "premature OUTPUT while pending_live redrew partial text: {:?}",
        screen_text(sess.screen())
    );

    // Authoritative REPAINT returns to Live with fresh pixels.
    step_tx.send(3).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sess.pump();
        matches!(
            sess.conn_state(),
            PanelConnState::Live {
                ref instance,
                generation: 2,
            } if instance == "inst-a"
        ) && screen_text(sess.screen()).contains("FRESH-REPAINT")
    }));
    assert!(!sess.is_pending_live());

    // Stray REPAINT after `link ended` must be ignored: wait on the FIFO sentinel title sent
    // right after the stray REPAINT and assert screen stays blank and state stays Ended.
    step_tx.send(4).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sess.pump();
        sess.osc_title() == "SENTINEL-LATE-REPAINT"
    }));
    assert!(sess.conn_state().is_dismissible_ended());
    assert!(
        is_screen_completely_blank(sess.screen()),
        "stray REPAINT after Ended redrew ghost text: {:?}",
        screen_text(sess.screen())
    );

    drop(sess);
    drop(hub);
    server.join().unwrap();
}

#[test]
fn extra_namespace_brain_failed_keeps_panels_mounted_and_recovers() {
    let scratch = ScratchDir::new("exbf");
    let primary_target = Target::namespace_in(&scratch.0, "prim");
    let extra_target = Target::namespace_in(&scratch.0, "agents");
    let primary_sock = primary_target.resolve_socket().unwrap();
    let extra_sock = extra_target.resolve_socket().unwrap();
    let extra_log = extra_target.log_path();
    fs::write(&extra_log, b"boot\n").unwrap();

    let primary_listener = UnixListener::bind(&primary_sock).unwrap();
    let extra_listener = UnixListener::bind(&extra_sock).unwrap();
    let (crash_tx, crash_rx) = mpsc::channel();
    let (recover_tx, recover_rx) = mpsc::channel();

    let primary_server = thread::spawn(move || {
        let (mut s, _) = primary_listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        send_welcome(&mut s, "prim-inst", 1, false);
        while let Some(f) = read_frame(&mut s, &mut dec) {
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let reply = match v["op"].as_str() {
                Some("status_follow") => {
                    serde_json::json!({"req": v["req"], "ok": true, "interval_ms": 500})
                }
                Some("list") => serde_json::json!({"req": v["req"], "ok": true, "terminals": []}),
                _ => serde_json::json!({"req": v["req"], "ok": true}),
            };
            let _ = s.write_all(&frame::encode_json(ty::REPLY, 0, &reply));
        }
    });

    let extra_server = thread::spawn(move || {
        // Conn 1: live extra daemon serving `agent-alpha` (wall id `gx-alpha`).
        let (mut s1, _) = extra_listener.accept().unwrap();
        let mut dec1 = FrameDecoder::default();
        let _ = read_frame(&mut s1, &mut dec1).unwrap();
        send_welcome(&mut s1, "agents-inst", 1, false);
        loop {
            let Some(f) = read_frame(&mut s1, &mut dec1) else {
                return;
            };
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            match v["op"].as_str() {
                Some("status_follow") => send_reply(
                    &mut s1,
                    v["req"].as_u64().unwrap(),
                    serde_json::json!({"interval_ms": 500}),
                ),
                Some("list") => send_reply(
                    &mut s1,
                    v["req"].as_u64().unwrap(),
                    serde_json::json!({"terminals": [{
                        "id": "agent-alpha",
                        "handle": 1,
                        "pid": 1001,
                        "argv": ["sh"],
                        "cwd": "/",
                        "cols": 80,
                        "rows": 24,
                        "title": "alpha",
                        "alt": false,
                        "seq": 1,
                        "created_at": 1,
                        "subscribers": {"own": 0, "attach": 0, "watch": 0}
                    }]}),
                ),
                Some("subscribe") => {
                    send_reply(
                        &mut s1,
                        v["req"].as_u64().unwrap(),
                        serde_json::json!({"handle": 1, "role": "own", "seq": 1, "cols": 80, "rows": 24}),
                    );
                    send_repaint(&mut s1, 1, 80, 24, b"EXTRA-LIVE");
                    break;
                }
                _ => send_reply(&mut s1, v["req"].as_u64().unwrap(), serde_json::json!({})),
            }
        }
        crash_rx.recv().unwrap();
        let _ = s1.write_all(&frame::encode_json(
            ty::ERROR,
            0,
            &serde_json::json!({"code": "restart", "message": "brain crashed"}),
        ));
        drop(s1);

        // Conn 2: holder answers `brain_failed` on direct reconnect.
        let (mut s2, _) = extra_listener.accept().unwrap();
        let mut dec2 = FrameDecoder::default();
        let _ = read_frame(&mut s2, &mut dec2).unwrap();
        let _ = s2.write_all(&frame::encode_json(
            ty::ERROR,
            0,
            &serde_json::json!({"code": "brain_failed", "message": "extra brain down"}),
        ));
        drop(s2);

        // Serve `brain_failed` on initial watcher dial until recovery fires.
        let recovered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let recovered_bg = Arc::clone(&recovered);
        let trigger = thread::spawn(move || {
            recover_rx.recv().unwrap();
            recovered_bg.store(true, std::sync::atomic::Ordering::Release);
            use std::io::Write as _;
            let mut f = fs::OpenOptions::new()
                .append(true)
                .open(&extra_log)
                .unwrap();
            f.write_all(b"brain started: pid 7777\n").unwrap();
        });

        loop {
            let (mut s, _) = extra_listener.accept().unwrap();
            let mut dec = FrameDecoder::default();
            let _ = read_frame(&mut s, &mut dec).unwrap();
            if !recovered.load(std::sync::atomic::Ordering::Acquire) {
                let _ = s.write_all(&frame::encode_json(
                    ty::ERROR,
                    0,
                    &serde_json::json!({"code": "brain_failed", "message": "extra brain down"}),
                ));
                continue;
            }
            send_welcome(&mut s, "agents-inst", 2, false);
            while let Some(f) = read_frame(&mut s, &mut dec) {
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                match v["op"].as_str() {
                    Some("status_follow") => send_reply(
                        &mut s,
                        v["req"].as_u64().unwrap(),
                        serde_json::json!({"interval_ms": 500}),
                    ),
                    Some("list") => send_reply(
                        &mut s,
                        v["req"].as_u64().unwrap(),
                        serde_json::json!({"terminals": [{
                            "id": "agent-alpha",
                            "handle": 2,
                            "pid": 1001,
                            "argv": ["sh"],
                            "cwd": "/",
                            "cols": 80,
                            "rows": 24,
                            "title": "alpha",
                            "alt": false,
                            "seq": 5,
                            "created_at": 1,
                            "subscribers": {"own": 0, "attach": 0, "watch": 0}
                        }]}),
                    ),
                    Some("subscribe") => {
                        send_reply(
                            &mut s,
                            v["req"].as_u64().unwrap(),
                            serde_json::json!({"handle": 2, "role": "own", "seq": 5, "cols": 80, "rows": 24}),
                        );
                        send_repaint(&mut s, 2, 80, 24, b"EXTRA-RECOVERED");
                    }
                    _ => send_reply(&mut s, v["req"].as_u64().unwrap(), serde_json::json!({})),
                }
            }
            break;
        }
        trigger.join().unwrap();
    });

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_targets(
        &primary_target,
        &[("agents".into(), extra_target)],
        wake.waker(),
    )
    .unwrap();
    sessions.adopt("gx-alpha").unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen("gx-alpha")
            .is_some_and(|s| screen_text(s).contains("EXTRA-LIVE"))
    }));

    // Trigger `brain_failed` on the extra namespace: `gx-alpha` stays mounted & cleared in Lost(BrainFailed).
    crash_tx.send(()).unwrap();
    let mut saw_ended = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        if news
            .iter()
            .any(|n| matches!(n, News::Ended { id } if id == "gx-alpha"))
        {
            saw_ended = true;
        }
        matches!(
            sessions.conn_state("gx-alpha"),
            Some(PanelConnState::Lost {
                reason: LostReason::BrainFailed,
                ..
            })
        ) && sessions
            .screen("gx-alpha")
            .is_some_and(is_screen_completely_blank)
    }));
    assert!(
        !saw_ended,
        "extra-ns brain_failed must not unmount gx-alpha"
    );

    // Rescue writes `"brain started"` to extra log: extra reconnects and re-adopts `gx-alpha`.
    recover_tx.send(()).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .conn_state("gx-alpha")
            .is_some_and(PanelConnState::is_live)
            && sessions
                .screen("gx-alpha")
                .is_some_and(|s| screen_text(s).contains("EXTRA-RECOVERED"))
    }));

    drop(sessions);
    primary_server.join().unwrap();
    extra_server.join().unwrap();
}

#[test]
fn retry_terminal_requests_repaint_when_pending_live_missed_repaint() {
    let scratch = ScratchDir::new("retry-repaint");
    let target = Target::namespace_in(&scratch.0, "mux");
    let sock_path = target.resolve_socket().unwrap();
    let listener = UnixListener::bind(&sock_path).unwrap();
    let (drop_tx, drop_rx) = mpsc::channel();
    let (repaint_req_tx, repaint_req_rx) = mpsc::channel();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut stream, &mut dec).unwrap();
        send_welcome(&mut stream, "mux-inst", 1, true);

        loop {
            let Some(f) = read_frame(&mut stream, &mut dec) else {
                return;
            };
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            match v["op"].as_str() {
                Some("status_follow") => send_reply(
                    &mut stream,
                    v["req"].as_u64().unwrap(),
                    serde_json::json!({"interval_ms": 500}),
                ),
                Some("subscribe") => {
                    send_reply(
                        &mut stream,
                        v["req"].as_u64().unwrap(),
                        serde_json::json!({
                            "handle": 21,
                            "role": "own",
                            "seq": 1,
                            "cols": 80,
                            "rows": 24
                        }),
                    );
                    send_repaint(&mut stream, 21, 80, 24, b"BEFORE-DROP");
                    break;
                }
                _ => send_reply(
                    &mut stream,
                    v["req"].as_u64().unwrap(),
                    serde_json::json!({}),
                ),
            }
        }

        // Transition Reconnecting -> link live WITHOUT sending REPAINT, then a FIFO sentinel title.
        drop_rx.recv().unwrap();
        send_link(
            &mut stream,
            21,
            serde_json::json!({
                "ev": "link",
                "state": "reconnecting",
                "reason": "host_offline",
                "host": "peer-a"
            }),
        );
        send_link(
            &mut stream,
            21,
            serde_json::json!({
                "ev": "link",
                "state": "live",
                "host": "peer-a",
                "instance": "mux-inst",
                "generation": 3
            }),
        );
        send_link(
            &mut stream,
            21,
            serde_json::json!({ "ev": "title", "title": "PENDING-LIVE-STUCK" }),
        );

        // Now serve requests from `retry_terminal`: when `repaint` arrives, answer with REPAINT.
        while let Some(f) = read_frame(&mut stream, &mut dec) {
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap_or(0);
            match v["op"].as_str() {
                Some("repaint") => {
                    let _ = repaint_req_tx.send(v["handle"].as_u64().unwrap_or(0));
                    send_reply(&mut stream, req, serde_json::json!({}));
                    send_repaint(&mut stream, 21, 80, 24, b"RECOVERED-BY-RETRY");
                }
                _ => send_reply(&mut stream, req, serde_json::json!({})),
            }
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_with(&target, HubOptions::default(), wake.waker()).unwrap();
    sessions.adopt("t1").unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen("t1")
            .is_some_and(|s| screen_text(s).contains("BEFORE-DROP"))
    }));

    // Arm `pending_live` with a missed REPAINT and wait for the FIFO sentinel title.
    drop_tx.send(()).unwrap();
    let mut saw_sentinel = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        if news
            .iter()
            .any(|n| matches!(n, News::Title { id, title } if id == "t1" && title == "PENDING-LIVE-STUCK"))
        {
            saw_sentinel = true;
        }
        saw_sentinel
    }));
    assert!(matches!(
        sessions.conn_state("t1"),
        Some(PanelConnState::Reconnecting { .. })
    ));
    assert!(is_screen_completely_blank(sessions.screen("t1").unwrap()));

    // Explicit Retry must send `repaint` for the stuck `pending_live` session and recover to Live.
    sessions.retry_terminal("t1");
    assert_eq!(
        repaint_req_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        21
    );
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        matches!(
            sessions.conn_state("t1"),
            Some(PanelConnState::Live { generation: 3, .. })
        ) && sessions
            .screen("t1")
            .is_some_and(|s| screen_text(s).contains("RECOVERED-BY-RETRY"))
    }));

    drop(sessions);
    server.join().unwrap();
}

fn locate_python3() -> PathBuf {
    for candidate in [
        "/usr/bin/python3",
        "/usr/local/bin/python3",
        "/opt/homebrew/bin/python3",
    ] {
        let p = PathBuf::from(candidate);
        if p.exists() {
            return p;
        }
    }
    PathBuf::from("python3")
}

/// Starts a minimal local primary `g3d-termd` mock socket that accepts connections and serves an
/// empty terminal list (so `Sessions::open_with` succeeds while tests exercise the remote mux).
fn spawn_idle_primary(
    sock: PathBuf,
) -> (thread::JoinHandle<()>, Arc<std::sync::atomic::AtomicBool>) {
    let listener = UnixListener::bind(&sock).unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        let Ok((mut s, _)) = listener.accept() else {
            return;
        };
        let mut dec = FrameDecoder::default();
        let Some(_) = read_frame(&mut s, &mut dec) else {
            return;
        };
        send_welcome(&mut s, "prim-idle", 1, false);
        while !stop_bg.load(Ordering::Acquire) {
            let Some(f) = read_frame(&mut s, &mut dec) else {
                break;
            };
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap_or(0);
            match v["op"].as_str() {
                Some("status_follow") => {
                    send_reply(&mut s, req, serde_json::json!({"interval_ms": 500}));
                }
                Some("list") => {
                    send_reply(&mut s, req, serde_json::json!({"terminals": []}));
                }
                _ => send_reply(&mut s, req, serde_json::json!({})),
            }
        }
    });
    (handle, stop)
}

const MOCK_MUX_PY: &str = r#"
import json, os, select, socket, struct, subprocess, sys

TY_HELLO = 0x01
TY_REQUEST = 0x02
TY_WELCOME = 0x81
TY_REPLY = 0x82
TY_EVENT = 0x84
TY_REPAINT = 0x85

def encode_frame(ty, stream, payload):
    return struct.pack('<IBBHI', 8 + len(payload), ty, 0, 0, stream) + payload

def send_json(conn, ty, stream, obj):
    conn.sendall(encode_frame(ty, stream, json.dumps(obj).encode('utf-8')))

def send_repaint(conn, handle, cols, rows, text):
    head = struct.pack('<QHHI', 1, cols, rows, 0)
    conn.sendall(encode_frame(TY_REPAINT, handle, head + text.encode('utf-8')))

def recv_exact(conn, n):
    buf = bytearray()
    while len(buf) < n:
        chunk = conn.recv(n - len(buf))
        if not chunk:
            return None
        buf.extend(chunk)
    return bytes(buf)

def read_frame(conn):
    hdr = recv_exact(conn, 12)
    if hdr is None:
        return None
    length, ty, flags, _res, stream = struct.unpack('<IBBHI', hdr)
    payload = recv_exact(conn, length - 8)
    if payload is None:
        return None
    return ty, stream, payload

args = sys.argv[1:]
state_dir = os.environ['MOCK_MUX_STATE_DIR']
sock_path = args[args.index('--socket') + 1]

gen_file = os.path.join(state_dir, 'gen.txt')
gen = 1
if os.path.exists(gen_file):
    with open(gen_file, 'r') as f:
        gen = int(f.read().strip() or '0') + 1
with open(gen_file, 'w') as f:
    f.write(str(gen))

with open(os.path.join(state_dir, f'argv-{gen}.json'), 'w') as f:
    json.dump(args, f)
with open(os.path.join(state_dir, f'pid-{gen}.txt'), 'w') as f:
    f.write(str(os.getpid()))

gc_file = os.environ.get('MOCK_MUX_GRANDCHILD_PID_FILE', '')
if gc_file:
    # Spawn a grandchild that explicitly inherits stderr (simulating macOS spawn_disclaimed).
    gc = subprocess.Popen(['/bin/sleep', '60'], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, close_fds=False)
    with open(gc_file, 'w') as f:
        f.write(str(gc.pid))

if os.environ.get('MOCK_MUX_EXIT_IMMEDIATELY') == '1':
    sys.stderr.write('early exit with grandchild\n')
    sys.stderr.flush()
    sys.exit(3)

ops_log = os.path.join(state_dir, 'ops.jsonl')
def log_op(entry):
    with open(ops_log, 'a') as f:
        f.write(json.dumps(entry) + '\n')

if os.path.exists(sock_path):
    os.unlink(sock_path)
srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
srv.bind(sock_path)
os.chmod(sock_path, 0o600)
srv.listen(8)

try:
    conn, _ = srv.accept()
    if os.environ.get('MOCK_MUX_BROKEN_HANDSHAKE') == '1':
        conn.close()
        # Stay alive holding stdin open to prove the client does NOT loop back to watcher.wait().
        while True:
            data = os.read(sys.stdin.fileno(), 64)
            if not data:
                break
        sys.exit(0)
    frame = read_frame(conn)
    if frame is None:
        sys.exit(0)
    send_json(conn, TY_WELCOME, 0, {
        'proto': [1, 8],
        'daemon': 'mock-agent-screen-mux/1',
        'instance': f'mux-gen-{gen}',
        'generation': gen,
        'features': ['raw', 'key', 'paste', 'mouse', 'view', 'link_state', 'mux'],
        'max_frame': 16777216,
    })
    if os.environ.get('MOCK_MUX_CRASH_AFTER_WELCOME_GEN') == str(gen):
        conn.close()
        sys.exit(1)
    next_handle = 100 * gen
    active_handles = []
    while True:
        r, _, _ = select.select([conn, sys.stdin], [], [])
        if sys.stdin in r:
            data = os.read(sys.stdin.fileno(), 64)
            if not data:
                break
        if conn not in r:
            continue
        frame = read_frame(conn)
        if frame is None:
            break
        ty, stream, payload = frame
        if ty != TY_REQUEST:
            continue
        req_obj = json.loads(payload.decode('utf-8'))
        req = req_obj.get('req', 0)
        op = req_obj.get('op', '')
        log_op({'gen': gen, 'op': op, 'id': req_obj.get('id'), 'role': req_obj.get('role'), 'flow': req_obj.get('flow'), 'handle': req_obj.get('handle')})
        if op == 'subscribe':
            tid = req_obj.get('id', '')
            if tid.startswith('unlinked/'):
                send_json(conn, TY_REPLY, 0, {'req': req, 'ok': False, 'error': {'code': 'no_host', 'message': 'host not linked'}})
            elif tid.endswith('/missing'):
                send_json(conn, TY_REPLY, 0, {'req': req, 'ok': False, 'error': {'code': 'no_terminal', 'message': 'no such terminal'}})
            elif '/secret/' in tid:
                send_json(conn, TY_REPLY, 0, {'req': req, 'ok': False, 'error': {'code': 'refused', 'message': 'namespace refused'}})
            else:
                next_handle += 1
                h = next_handle
                active_handles.append(h)
                host, ns, term = tid.split('/', 2)
                send_json(conn, TY_REPLY, 0, {
                    'req': req, 'ok': True, 'handle': h, 'role': 'attach',
                    'seq': 1, 'cols': 80, 'rows': 24,
                    'instance': f'{host}-inst', 'generation': gen,
                })
                if term == 'agent-done':
                    send_json(conn, TY_EVENT, h, {
                        'ev': 'link', 'state': 'ended', 'host': host, 'ns': ns, 'terminal': term,
                        'ended_at_ms': 1796662800000, 'ended_at_approx': False, 'exit': {'code': 0},
                    })
                else:
                    send_json(conn, TY_EVENT, h, {
                        'ev': 'link', 'state': 'live', 'host': host, 'ns': ns, 'terminal': term,
                        'instance': f'{host}-inst', 'generation': gen,
                    })
                    send_repaint(conn, h, 80, 24, f'BRIDGE-GEN-{gen}:{tid}')
        elif op == 'list':
            send_json(conn, TY_REPLY, 0, {
                'req': req, 'ok': True,
                'terminals': [
                    {'ns': 'rs-wall', 'id': 't1', 'title': 'shell-one', 'cols': 80, 'rows': 24, 'exited': False},
                    {'ns': 'agents', 'id': 'agent-lead', 'title': 'lead', 'cols': 100, 'rows': 30, 'exited': False},
                ],
            })
        elif op == 'probe':
            send_json(conn, TY_REPLY, 0, {'req': req, 'ok': True})
        elif op == 'unsubscribe':
            unsub_h = req_obj.get('handle')
            if unsub_h in active_handles:
                active_handles.remove(unsub_h)
            send_json(conn, TY_REPLY, 0, {'req': req, 'ok': True})
            for other_h in active_handles:
                send_json(conn, TY_EVENT, other_h, {'ev': 'title', 'title': 'UNSUB-SEEN'})
        else:
            send_json(conn, TY_REPLY, 0, {'req': req, 'ok': True})
finally:
    try:
        srv.close()
    except Exception:
        pass
    if os.path.exists(sock_path):
        try:
            os.unlink(sock_path)
        except Exception:
            pass
"#;

#[test]
fn remote_mux_subprocess_early_exit_and_multi_host_lifecycle() {
    let scratch = ScratchDir::new("muxsub");
    let primary_sock = scratch.socket("primary.sock");
    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock.clone());

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_with(
        &Target::socket(&primary_sock),
        HubOptions::default(),
        wake.waker(),
    )
    .unwrap();

    // Part A: early-exiting stub CLI returns `Pending` immediately (never blocking caller), then
    // delivers `News::RemoteAttachFailed(BridgeUnavailable)` with `allows_unlinked_fallback() == true`.
    sessions.set_remote_bridge(RemoteBridgeConfig {
        agent_program: PathBuf::from("/bin/sh"),
        prefix_args: vec![
            "-c".into(),
            "echo 'unknown flag --mux' >&2; exit 2".into(),
            "stub-agent".into(),
        ],
        socket_path: scratch.socket("early.sock"),
    });
    assert_eq!(
        sessions.attach_remote("peer-a/rs-wall/t1").unwrap(),
        RemoteAttachOutcome::Pending
    );
    let mut early_err: Option<RemoteAttachError> = None;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            if let News::RemoteAttachFailed { id, error, .. } = n {
                if id == "peer-a/rs-wall/t1" {
                    early_err = Some(error);
                }
            }
        }
        early_err.is_some()
    }));
    let err = early_err.unwrap();
    assert!(
        matches!(&err, RemoteAttachError::BridgeUnavailable(msg) if msg.contains("exited")),
        "expected BridgeUnavailable, got {err:?}"
    );
    assert!(err.allows_unlinked_fallback());

    // Part B: real mock `agent screen --mux` subprocess spawned lazily off-thread on first attach.
    let script_path = scratch.0.join("mock_mux.py");
    fs::write(&script_path, MOCK_MUX_PY).unwrap();
    let mux_sock = scratch.socket("mux.sock");
    let py = locate_python3();
    let state_dir = scratch.0.clone();
    sessions.set_remote_bridge(RemoteBridgeConfig {
        agent_program: PathBuf::from("/usr/bin/env"),
        prefix_args: vec![
            format!("MOCK_MUX_STATE_DIR={}", state_dir.display()).into(),
            py.into_os_string(),
            script_path.into_os_string(),
        ],
        socket_path: mux_sock.clone(),
    });

    // Queue BOTH a plain remote shell and a remote agent while the single bridge spawns off-thread.
    assert_eq!(
        sessions.attach_remote("peer-a/rs-wall/t1").unwrap(),
        RemoteAttachOutcome::Pending
    );
    assert_eq!(
        sessions.attach_remote("peer-b/agents/agent-lead").unwrap(),
        RemoteAttachOutcome::Pending
    );

    let mut attached_ids = Vec::new();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            if let News::RemoteAttached { id, role, .. } = n {
                assert_eq!(role, Role::Attach);
                attached_ids.push(id);
            }
        }
        sessions
            .screen("peer-a/rs-wall/t1")
            .is_some_and(|s| screen_text(s).contains("BRIDGE-GEN-1:peer-a/rs-wall/t1"))
            && sessions
                .screen("peer-b/agents/agent-lead")
                .is_some_and(|s| screen_text(s).contains("BRIDGE-GEN-1:peer-b/agents/agent-lead"))
    }));
    assert!(attached_ids.iter().any(|id| id == "peer-a/rs-wall/t1"));
    assert!(attached_ids
        .iter()
        .any(|id| id == "peer-b/agents/agent-lead"));

    assert_eq!(
        sessions.default_title_for("peer-a/rs-wall/t1").as_deref(),
        Some("t1@peer-a")
    );
    assert_eq!(
        sessions
            .default_title_for("peer-b/agents/agent-lead")
            .as_deref(),
        Some("lead@peer-b")
    );

    // Verify exact subprocess argv and single-child spawn count.
    assert_eq!(fs::read_to_string(state_dir.join("gen.txt")).unwrap(), "1");
    let argv: Vec<String> =
        serde_json::from_str(&fs::read_to_string(state_dir.join("argv-1.json")).unwrap()).unwrap();
    assert_eq!(argv[0], "screen");
    assert_eq!(argv[1], "--mux");
    assert_eq!(argv[2], "--socket");
    assert_eq!(argv[3], mux_sock.to_string_lossy());
    assert_eq!(argv[4], "--parent-pid");
    assert_eq!(argv[5], std::process::id().to_string());

    // Error classification (immediate once bridge hub is live): only `NoHost` permits fallback.
    let no_host = sessions.attach_remote("unlinked/rs-wall/t1").unwrap_err();
    assert!(matches!(no_host, RemoteAttachError::NoHost(_)));
    assert!(no_host.allows_unlinked_fallback());
    let no_term = sessions
        .attach_remote("peer-a/rs-wall/missing")
        .unwrap_err();
    assert!(matches!(no_term, RemoteAttachError::NoTerminal(_)));
    assert!(!no_term.allows_unlinked_fallback());
    let refused = sessions.attach_remote("peer-a/secret/t1").unwrap_err();
    assert!(matches!(refused, RemoteAttachError::Refused(_)));
    assert!(!refused.allows_unlinked_fallback());

    // `list_remote` enumerates remote terminals through the same mux child.
    let listed = sessions.list_remote("peer-a", "*").unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].ns, "rs-wall");
    assert_eq!(listed[0].id, "t1");
    assert_eq!(listed[1].ns, "agents");
    assert_eq!(listed[1].id, "agent-lead");

    // Non-owning `Role::Attach` remote panels never send `resize`, and `kill` only unsubscribes.
    // Wait on the mock's FIFO `"UNSUB-SEEN"` title sentinel on the sibling handle (zero spin!).
    sessions.resize("peer-a/rs-wall/t1", 120, 40);
    sessions.kill("peer-a/rs-wall/t1");
    let mut saw_unsub_sentinel = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        if news.iter().any(|n| {
            matches!(n, News::Title { id, title } if id == "peer-b/agents/agent-lead" && title == "UNSUB-SEEN")
        }) {
            saw_unsub_sentinel = true;
        }
        saw_unsub_sentinel
    }));
    let ops: Vec<serde_json::Value> = fs::read_to_string(state_dir.join("ops.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        ops.iter().any(|o| {
            o["op"] == "subscribe"
                && o["id"] == "peer-a/rs-wall/t1"
                && o["role"] == "attach"
                && o["flow"] == "lossy"
        }),
        "expected Role::Attach + Flow::Lossy subscribe in {ops:?}"
    );
    assert!(
        !ops.iter().any(|o| o["op"] == "resize"),
        "remote Role::Attach panel must never send resize: {ops:?}"
    );
    assert!(
        !ops.iter().any(|o| o["op"] == "kill"),
        "closing a remote panel must never kill the remote terminal: {ops:?}"
    );
    assert!(
        ops.iter().any(|o| o["op"] == "unsubscribe"),
        "closing a remote panel must unsubscribe its handle: {ops:?}"
    );

    // Dropping `Sessions` terminates and reaps the bridge child and removes its socket file.
    drop(sessions);
    assert!(
        !mux_sock.exists(),
        "mux socket should be removed on Sessions drop"
    );
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

#[test]
fn remote_mux_bridge_crash_respawns_and_preserves_exited_cards() {
    let scratch = ScratchDir::new("muxrsp");
    let primary_sock = scratch.socket("primary.sock");
    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock.clone());

    let script_path = scratch.0.join("mock_mux.py");
    fs::write(&script_path, MOCK_MUX_PY).unwrap();
    let mux_sock = scratch.socket("mux.sock");
    let py = locate_python3();
    let state_dir = scratch.0.clone();

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_with(
        &Target::socket(&primary_sock),
        HubOptions::default(),
        wake.waker(),
    )
    .unwrap();
    sessions.set_remote_bridge(RemoteBridgeConfig {
        agent_program: PathBuf::from("/usr/bin/env"),
        prefix_args: vec![
            format!("MOCK_MUX_STATE_DIR={}", state_dir.display()).into(),
            py.into_os_string(),
            script_path.into_os_string(),
        ],
        socket_path: mux_sock,
    });

    sessions.attach_remote("peer-a/rs-wall/t1").unwrap();
    sessions.attach_remote("peer-b/agents/agent-done").unwrap();

    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen("peer-a/rs-wall/t1")
            .is_some_and(|s| screen_text(s).contains("BRIDGE-GEN-1:peer-a/rs-wall/t1"))
            && sessions
                .conn_state("peer-b/agents/agent-done")
                .is_some_and(PanelConnState::is_dismissible_ended)
    }));

    // Kill generation 1 of the mux child abruptly (`SIGKILL`).
    let pid1: i32 = fs::read_to_string(state_dir.join("pid-1.txt"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // SAFETY: `pid1` is the child spawned by this test and still held unreaped by `Sessions`.
    unsafe {
        libc::kill(pid1, libc::SIGKILL);
    }

    // Live panel clears to `Reconnecting { BusDropped }`, kept `[exited]` card stays untouched,
    // and `Sessions` automatically respawns generation 2 and repaints `peer-a/rs-wall/t1`.
    let mut saw_cleared_bus_dropped = false;
    assert!(wake.wait_until(Duration::from_secs(10), || {
        let (_, news) = sessions.pump();
        if news.iter().any(|n| {
            matches!(
                n,
                News::ConnState {
                    id,
                    state: PanelConnState::Reconnecting {
                        reason: ReconnectReason::BusDropped,
                        host: Some(h),
                    }
                } if id == "peer-a/rs-wall/t1" && h == "peer-a"
            )
        }) {
            saw_cleared_bus_dropped = true;
        }
        // Kept `[exited]` card must NEVER transition out of dismissible `Ended`.
        assert!(
            sessions
                .conn_state("peer-b/agents/agent-done")
                .is_some_and(|s| matches!(
                    s,
                    PanelConnState::Ended {
                        ended_at_ms: Some(1796662800000),
                        dismissible: true,
                        ..
                    }
                )),
            "bridge crash must not disturb kept [exited] card: {:?}",
            sessions.conn_state("peer-b/agents/agent-done")
        );
        sessions
            .screen("peer-a/rs-wall/t1")
            .is_some_and(|s| screen_text(s).contains("BRIDGE-GEN-2:peer-a/rs-wall/t1"))
            && sessions
                .conn_state("peer-a/rs-wall/t1")
                .is_some_and(PanelConnState::is_live)
    }));
    assert!(
        saw_cleared_bus_dropped,
        "expected Reconnecting(BusDropped) transition when mux bridge crashed"
    );
    assert_eq!(fs::read_to_string(state_dir.join("gen.txt")).unwrap(), "2");

    // Verify generation 2 only re-subscribed the live panel and NOT the kept `[exited]` card.
    let ops_text = fs::read_to_string(state_dir.join("ops.jsonl")).unwrap();
    let gen2_subs: Vec<String> = ops_text
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|o| o["gen"] == 2 && o["op"] == "subscribe")
        .filter_map(|o| o["id"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(gen2_subs, vec!["peer-a/rs-wall/t1".to_owned()]);

    drop(sessions);
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

#[test]
fn remote_mux_userspace_blackhole_proxy_drop_clears_and_recovers() {
    use std::sync::atomic::AtomicBool;

    let scratch = ScratchDir::new("muxbh");
    let primary_sock = scratch.socket("primary.sock");
    let upstream_sock = scratch.socket("upstream.sock");
    let proxy_sock = scratch.socket("proxy.sock");

    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock.clone());
    let upstream_listener = UnixListener::bind(&upstream_sock).unwrap();
    let proxy_listener = UnixListener::bind(&proxy_sock).unwrap();

    let blackhole_peer_a = Arc::new(AtomicBool::new(false));
    let blackhole_peer_a_srv = Arc::clone(&blackhole_peer_a);
    let (lift_tx, lift_rx) = mpsc::channel::<()>();

    // Userspace bidirectional Unix-socket proxy (sits between client and mock mux bridge).
    let upstream_path = upstream_sock.clone();
    let proxy_thread = thread::spawn(move || {
        let Ok((c_read, _)) = proxy_listener.accept() else {
            return;
        };
        let Ok(u_read) = UnixStream::connect(&upstream_path) else {
            return;
        };
        let mut c_write = c_read.try_clone().unwrap();
        let mut u_write = u_read.try_clone().unwrap();
        let mut c_r = c_read;
        let mut u_r = u_read;
        let fwd_c2u = thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = c_r.read(&mut buf) {
                if n == 0 || u_write.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
            let _ = u_write.shutdown(std::net::Shutdown::Both);
        });
        let mut buf = [0u8; 4096];
        while let Ok(n) = u_r.read(&mut buf) {
            if n == 0 || c_write.write_all(&buf[..n]).is_err() {
                break;
            }
        }
        let _ = c_write.shutdown(std::net::Shutdown::Both);
        let _ = fwd_c2u.join();
    });

    // Upstream mock mux server simulating `peer-a` (which gets blackholed) and `peer-b` (healthy).
    let upstream_server = thread::spawn(move || {
        let (mut s, _) = upstream_listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        send_welcome(&mut s, "mux-bh", 1, true);

        let mut next_h = 10u32;
        let mut handles: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
        while let Some(f) = read_frame(&mut s, &mut dec) {
            if f.ty != ty::REQUEST {
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap_or(0);
            match v["op"].as_str() {
                Some("subscribe") => {
                    let tid = v["id"].as_str().unwrap().to_owned();
                    next_h += 1;
                    let h = next_h;
                    handles.insert(tid.clone(), h);
                    let mut parts = tid.splitn(3, '/');
                    let host = parts.next().unwrap();
                    let ns = parts.next().unwrap();
                    let term = parts.next().unwrap();
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({
                            "handle": h, "role": "attach", "seq": 1,
                            "cols": 80, "rows": 24,
                            "instance": format!("{host}-inst"), "generation": 1
                        }),
                    );
                    send_link(
                        &mut s,
                        h,
                        serde_json::json!({
                            "ev": "link", "state": "live",
                            "host": host, "ns": ns, "terminal": term,
                            "instance": format!("{host}-inst"), "generation": 1
                        }),
                    );
                    send_repaint(&mut s, h, 80, 24, format!("BEFORE-DROP:{tid}").as_bytes());
                }
                Some("probe") => {
                    let reason = v["reason"].as_str().unwrap_or("waking");
                    send_reply(&mut s, req, serde_json::json!({}));
                    if blackhole_peer_a_srv.load(Ordering::Acquire) {
                        let link_reason = if reason == "network" {
                            "network_changed"
                        } else {
                            "waking"
                        };
                        for term in ["t1", "t2"] {
                            let tid = format!("peer-a/rs-wall/{term}");
                            if let Some(&h) = handles.get(&tid) {
                                send_link(
                                    &mut s,
                                    h,
                                    serde_json::json!({
                                        "ev": "link", "state": "reconnecting",
                                        "host": "peer-a", "ns": "rs-wall", "terminal": term,
                                        "reason": link_reason
                                    }),
                                );
                            }
                        }
                        // Wait until the test lifts the blackhole, then recover `t1` and end `t2`.
                        lift_rx.recv().unwrap();
                        if let Some(&h1) = handles.get("peer-a/rs-wall/t1") {
                            send_link(
                                &mut s,
                                h1,
                                serde_json::json!({
                                    "ev": "link", "state": "live",
                                    "host": "peer-a", "ns": "rs-wall", "terminal": "t1",
                                    "instance": "peer-a-inst", "generation": 2
                                }),
                            );
                            send_repaint(&mut s, h1, 80, 24, b"AFTER-BLACKHOLE-RECOVERED");
                        }
                        if let Some(&h2) = handles.get("peer-a/rs-wall/t2") {
                            send_link(
                                &mut s,
                                h2,
                                serde_json::json!({
                                    "ev": "link", "state": "ended",
                                    "host": "peer-a", "ns": "rs-wall", "terminal": "t2",
                                    "ended_at_ms": 1796662801234u64,
                                    "ended_at_approx": false,
                                    "exit": { "code": 0 }
                                }),
                            );
                        }
                    }
                }
                _ => send_reply(&mut s, req, serde_json::json!({})),
            }
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_with(
        &Target::socket(&primary_sock),
        HubOptions::default(),
        wake.waker(),
    )
    .unwrap();
    sessions.connect_remote_socket(proxy_sock.clone()).unwrap();

    sessions.attach_remote("peer-a/rs-wall/t1").unwrap();
    sessions.attach_remote("peer-a/rs-wall/t2").unwrap();
    sessions.attach_remote("peer-b/agents/agent-b").unwrap();

    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen("peer-a/rs-wall/t1")
            .is_some_and(|s| screen_text(s).contains("BEFORE-DROP:peer-a/rs-wall/t1"))
            && sessions
                .screen("peer-a/rs-wall/t2")
                .is_some_and(|s| screen_text(s).contains("BEFORE-DROP:peer-a/rs-wall/t2"))
            && sessions
                .screen("peer-b/agents/agent-b")
                .is_some_and(|s| screen_text(s).contains("BEFORE-DROP:peer-b/agents/agent-b"))
    }));

    // Blackhole `peer-a` and fire a wake probe: both `peer-a` panels must clear completely while
    // `peer-b` stays Live and painted.
    blackhole_peer_a.store(true, Ordering::Release);
    sessions.probe_with_reason(Some("wake"));

    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        matches!(
            sessions.conn_state("peer-a/rs-wall/t1"),
            Some(PanelConnState::Reconnecting {
                reason: ReconnectReason::Waking,
                host: Some(h),
            }) if h == "peer-a"
        ) && matches!(
            sessions.conn_state("peer-a/rs-wall/t2"),
            Some(PanelConnState::Reconnecting {
                reason: ReconnectReason::Waking,
                host: Some(h),
            }) if h == "peer-a"
        )
    }));
    assert!(is_screen_completely_blank(
        sessions.screen("peer-a/rs-wall/t1").unwrap()
    ));
    assert!(is_screen_completely_blank(
        sessions.screen("peer-a/rs-wall/t2").unwrap()
    ));
    assert!(sessions
        .conn_state("peer-b/agents/agent-b")
        .is_some_and(PanelConnState::is_live));
    assert!(
        screen_text(sessions.screen("peer-b/agents/agent-b").unwrap())
            .contains("BEFORE-DROP:peer-b/agents/agent-b")
    );

    // Lift blackhole: `t1` auto-repaints atomically with zero Enter; `t2` becomes a cleared
    // dismissible `[exited]` card until explicitly dismissed.
    blackhole_peer_a.store(false, Ordering::Release);
    lift_tx.send(()).unwrap();

    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen("peer-a/rs-wall/t1")
            .is_some_and(|s| screen_text(s).contains("AFTER-BLACKHOLE-RECOVERED"))
            && sessions
                .conn_state("peer-a/rs-wall/t1")
                .is_some_and(PanelConnState::is_live)
            && matches!(
                sessions.conn_state("peer-a/rs-wall/t2"),
                Some(PanelConnState::Ended {
                    ended_at_ms: Some(1796662801234),
                    dismissible: true,
                    exit: Some(PanelExitInfo {
                        code: Some(0),
                        signal: None,
                    }),
                    ..
                })
            )
    }));
    assert!(is_screen_completely_blank(
        sessions.screen("peer-a/rs-wall/t2").unwrap()
    ));

    sessions.dismiss("peer-a/rs-wall/t2");
    assert!(sessions.screen("peer-a/rs-wall/t2").is_none());

    drop(sessions);
    let _ = proxy_thread.join();
    let _ = upstream_server.join();
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

#[test]
fn primary_dismissed_terminal_is_not_re_added_by_status_follow() {
    let scratch = ScratchDir::new("pdet");
    let sock_path = scratch.socket("primary.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();
    let (push_status_tx, push_status_rx) = mpsc::channel::<()>();

    let server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        send_welcome(&mut s, "prim-det", 1, false);
        loop {
            let Some(f) = read_frame(&mut s, &mut dec) else {
                return;
            };
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap_or(0);
            match v["op"].as_str() {
                Some("status_follow") => {
                    send_reply(&mut s, req, serde_json::json!({"interval_ms": 500}));
                }
                Some("list") => {
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({"terminals": [{
                            "id": "t1", "handle": 1, "pid": 1001, "argv": ["sh"], "cwd": "/",
                            "cols": 80, "rows": 24, "title": "t1", "alt": false, "seq": 1,
                            "created_at": 1, "subscribers": {"own": 0, "attach": 0, "watch": 0}
                        }]}),
                    );
                }
                Some("subscribe") => {
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({"handle": 1, "role": "own", "seq": 1, "cols": 80, "rows": 24}),
                    );
                    send_repaint(&mut s, 1, 80, 24, b"PRIM-T1");
                    break;
                }
                _ => send_reply(&mut s, req, serde_json::json!({})),
            }
        }

        // Wait until client dismisses `t1`, then emit a status doc containing both `t1` and `t2`.
        push_status_rx.recv().unwrap();
        let status_ev = serde_json::json!({
            "ev": "status",
            "at": 100,
            "proto": [1, 8],
            "daemon": "mock-termd",
            "instance": "prim-det",
            "generation": 1,
            "ns": "rs-wall",
            "pid": 1,
            "uptime_ms": 100,
            "socket": "/tmp/mock.sock",
            "clients": [],
            "terminals": [
                {
                    "id": "t1", "handle": 1, "pid": 1001, "argv": ["sh"], "cwd": "/",
                    "cols": 80, "rows": 24, "title": "t1", "alt": false, "seq": 1,
                    "created_at": 1, "subscribers": {"own": 0, "attach": 0, "watch": 0}
                },
                {
                    "id": "t2", "handle": 2, "pid": 1002, "argv": ["sh"], "cwd": "/",
                    "cols": 80, "rows": 24, "title": "t2", "alt": false, "seq": 1,
                    "created_at": 2, "subscribers": {"own": 0, "attach": 0, "watch": 0}
                }
            ],
            "errors": []
        });
        let _ = s.write_all(&frame::encode_json(ty::EVENT, 0, &status_ev));
        while let Some(f) = read_frame(&mut s, &mut dec) {
            if f.ty == ty::REQUEST {
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                send_reply(
                    &mut s,
                    v["req"].as_u64().unwrap_or(0),
                    serde_json::json!({}),
                );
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
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen("t1")
            .is_some_and(|s| screen_text(s).contains("PRIM-T1"))
    }));

    sessions.dismiss("t1");
    assert!(sessions.screen("t1").is_none());

    push_status_tx.send(()).unwrap();
    let mut appeared = Vec::new();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        appeared.extend(sessions.take_external_appeared());
        appeared.iter().any(|id| id == "t2")
    }));
    assert_eq!(
        appeared,
        vec!["t2".to_owned()],
        "dismissed primary terminal `t1` must not be re-added by status_follow"
    );

    drop(sessions);
    let _ = server.join();
}

#[test]
fn event_closed_preserves_dismissible_ended_card() {
    let scratch = ScratchDir::new("keepend");
    let primary_sock = scratch.socket("primary.sock");
    let mux_sock = scratch.socket("mux.sock");
    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock.clone());
    let mux_listener = UnixListener::bind(&mux_sock).unwrap();
    let (end_tx, end_rx) = mpsc::channel::<()>();

    let mux_server = thread::spawn(move || {
        let (mut s, _) = mux_listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        send_welcome(&mut s, "mux-end", 1, true);

        let mut subscribed = 0usize;
        while subscribed < 2 {
            let Some(f) = read_frame(&mut s, &mut dec) else {
                return;
            };
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap_or(0);
            if v["op"].as_str() == Some("subscribe") {
                subscribed += 1;
                let h = subscribed as u32 + 10;
                let tid = v["id"].as_str().unwrap();
                let mut parts = tid.splitn(3, '/');
                let host = parts.next().unwrap();
                let ns = parts.next().unwrap();
                let term = parts.next().unwrap();
                send_reply(
                    &mut s,
                    req,
                    serde_json::json!({
                        "handle": h, "role": "attach", "seq": 1,
                        "cols": 80, "rows": 24,
                        "instance": "inst", "generation": 1
                    }),
                );
                send_link(
                    &mut s,
                    h,
                    serde_json::json!({
                        "ev": "link", "state": "live",
                        "host": host, "ns": ns, "terminal": term,
                        "instance": "inst", "generation": 1
                    }),
                );
                send_repaint(&mut s, h, 80, 24, format!("LIVE:{term}").as_bytes());
            } else {
                send_reply(&mut s, req, serde_json::json!({}));
            }
        }

        end_rx.recv().unwrap();
        // Send dismissible `link ended` on handle 11, then a trailing `EVENT closed` on handle 11,
        // then a FIFO sentinel title on handle 12 so the test knows both frames were processed.
        send_link(
            &mut s,
            11,
            serde_json::json!({
                "ev": "link", "state": "ended",
                "host": "peer-a", "ns": "rs-wall", "terminal": "t1",
                "ended_at_ms": 1796662800000u64,
                "ended_at_approx": false,
                "exit": { "code": 0 }
            }),
        );
        send_link(&mut s, 11, serde_json::json!({ "ev": "closed" }));
        send_link(
            &mut s,
            12,
            serde_json::json!({ "ev": "title", "title": "CLOSED-PROCESSED" }),
        );

        while let Some(f) = read_frame(&mut s, &mut dec) {
            if f.ty == ty::REQUEST {
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                send_reply(
                    &mut s,
                    v["req"].as_u64().unwrap_or(0),
                    serde_json::json!({}),
                );
            }
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_with(
        &Target::socket(&primary_sock),
        HubOptions::default(),
        wake.waker(),
    )
    .unwrap();
    sessions.connect_remote_socket(mux_sock.clone()).unwrap();
    sessions.attach_remote("peer-a/rs-wall/t1").unwrap();
    sessions.attach_remote("peer-b/rs-wall/t2").unwrap();

    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen("peer-a/rs-wall/t1")
            .is_some_and(|s| screen_text(s).contains("LIVE:t1"))
            && sessions
                .screen("peer-b/rs-wall/t2")
                .is_some_and(|s| screen_text(s).contains("LIVE:t2"))
    }));

    end_tx.send(()).unwrap();
    let mut saw_sentinel = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        if news
            .iter()
            .any(|n| matches!(n, News::Title { id, title } if id == "peer-b/rs-wall/t2" && title == "CLOSED-PROCESSED"))
        {
            saw_sentinel = true;
        }
        saw_sentinel
    }));

    // Trailing `Event::Closed` must preserve the dismissible `[exited]` card AND keep `t1` in `live`.
    assert!(
        matches!(
            sessions.conn_state("peer-a/rs-wall/t1"),
            Some(PanelConnState::Ended {
                ended_at_ms: Some(1796662800000),
                ended_at_approx: false,
                exit: Some(PanelExitInfo {
                    code: Some(0),
                    signal: None,
                }),
                dismissible: true,
            })
        ),
        "Event::Closed overwrote dismissible Ended state: {:?}",
        sessions.conn_state("peer-a/rs-wall/t1")
    );
    assert!(
        sessions.screen("peer-a/rs-wall/t1").is_some(),
        "kept [exited] card must stay mounted in Sessions until explicit dismiss"
    );
    assert!(is_screen_completely_blank(
        sessions.screen("peer-a/rs-wall/t1").unwrap()
    ));

    sessions.dismiss("peer-a/rs-wall/t1");
    assert!(sessions.screen("peer-a/rs-wall/t1").is_none());

    drop(sessions);
    let _ = mux_server.join();
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

#[test]
fn remote_mux_broken_existing_socket_fails_fast_and_attach_during_respawn_is_single_flight() {
    let scratch = ScratchDir::new("muxsf");
    let primary_sock = scratch.socket("primary.sock");
    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock.clone());
    let script_path = scratch.0.join("mock_mux.py");
    fs::write(&script_path, MOCK_MUX_PY).unwrap();
    let py = locate_python3();

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_with(
        &Target::socket(&primary_sock),
        HubOptions::default(),
        wake.waker(),
    )
    .unwrap();

    // Part A (Fix #3): bridge binds socket, accepts, and closes without WELCOME while staying
    // alive. Must fail fast as `BridgeUnavailable` instead of looping back to `watcher.wait()`.
    let bad_dir = scratch.0.join("bad");
    fs::create_dir_all(&bad_dir).unwrap();
    sessions.set_remote_bridge(RemoteBridgeConfig {
        agent_program: PathBuf::from("/usr/bin/env"),
        prefix_args: vec![
            format!("MOCK_MUX_STATE_DIR={}", bad_dir.display()).into(),
            "MOCK_MUX_BROKEN_HANDSHAKE=1".into(),
            py.clone().into_os_string(),
            script_path.clone().into_os_string(),
        ],
        socket_path: scratch.socket("bad.sock"),
    });
    assert_eq!(
        sessions.attach_remote("peer-a/rs-wall/t1").unwrap(),
        RemoteAttachOutcome::Pending
    );
    let mut saw_failed = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        if news.iter().any(|n| {
            matches!(
                n,
                News::RemoteAttachFailed {
                    id,
                    error: RemoteAttachError::BridgeUnavailable(_),
                    ..
                } if id == "peer-a/rs-wall/t1"
            )
        }) {
            saw_failed = true;
        }
        saw_failed
    }));

    // Part B (Fix #2): attaching a second remote terminal WHILE a crash respawn is in flight
    // shares the single respawn child (`gen.txt == 2`), never spawning a second colliding bridge.
    let good_dir = scratch.0.join("good");
    fs::create_dir_all(&good_dir).unwrap();
    sessions.set_remote_bridge(RemoteBridgeConfig {
        agent_program: PathBuf::from("/usr/bin/env"),
        prefix_args: vec![
            format!("MOCK_MUX_STATE_DIR={}", good_dir.display()).into(),
            py.into_os_string(),
            script_path.into_os_string(),
        ],
        socket_path: scratch.socket("good.sock"),
    });
    assert_eq!(
        sessions.attach_remote("peer-a/rs-wall/t1").unwrap(),
        RemoteAttachOutcome::Pending
    );
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen("peer-a/rs-wall/t1")
            .is_some_and(|s| screen_text(s).contains("BRIDGE-GEN-1:peer-a/rs-wall/t1"))
    }));

    let pid1: i32 = fs::read_to_string(good_dir.join("pid-1.txt"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // SAFETY: `pid1` is the mock bridge child spawned by this test and still unreaped by `Sessions`.
    unsafe {
        libc::kill(pid1, libc::SIGKILL);
    }

    // Pump until the bridge drop starts the respawn, then attach `peer-c/rs-wall/t3` mid-respawn.
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        news.iter().any(|n| {
            matches!(
                n,
                News::ConnState {
                    id,
                    state: PanelConnState::Reconnecting {
                        reason: ReconnectReason::BusDropped,
                        ..
                    }
                } if id == "peer-a/rs-wall/t1"
            )
        })
    }));
    let second_outcome = sessions.attach_remote("peer-c/rs-wall/t3").unwrap();
    assert!(matches!(
        second_outcome,
        RemoteAttachOutcome::Pending | RemoteAttachOutcome::Attached { .. }
    ));

    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen("peer-a/rs-wall/t1")
            .is_some_and(|s| screen_text(s).contains("BRIDGE-GEN-2:peer-a/rs-wall/t1"))
            && sessions
                .screen("peer-c/rs-wall/t3")
                .is_some_and(|s| screen_text(s).contains("BRIDGE-GEN-2:peer-c/rs-wall/t3"))
    }));
    assert_eq!(
        fs::read_to_string(good_dir.join("gen.txt")).unwrap(),
        "2",
        "attaching during respawn must share the single respawn child (never spawn gen 3)"
    );

    drop(sessions);
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

#[test]
fn remote_mux_grandchild_inheriting_stderr_does_not_hang_exit_or_drop() {
    let scratch = ScratchDir::new("muxgc");
    let primary_sock = scratch.socket("primary.sock");
    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock.clone());
    let script_path = scratch.0.join("mock_mux.py");
    fs::write(&script_path, MOCK_MUX_PY).unwrap();
    let py = locate_python3();

    let kill_pid_file = |path: &PathBuf| {
        if let Ok(text) = fs::read_to_string(path) {
            if let Ok(pid) = text.trim().parse::<i32>() {
                // SAFETY: `pid` is the `sleep 60` grandchild spawned by this test.
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    };

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_with(
        &Target::socket(&primary_sock),
        HubOptions::default(),
        wake.waker(),
    )
    .unwrap();

    // Part A: bridge spawns a grandchild inheriting stderr, then exits early -> must NOT hang!
    let gc_early = scratch.0.join("gc-early.pid");
    let early_dir = scratch.0.join("early");
    fs::create_dir_all(&early_dir).unwrap();
    sessions.set_remote_bridge(RemoteBridgeConfig {
        agent_program: PathBuf::from("/usr/bin/env"),
        prefix_args: vec![
            format!("MOCK_MUX_STATE_DIR={}", early_dir.display()).into(),
            format!("MOCK_MUX_GRANDCHILD_PID_FILE={}", gc_early.display()).into(),
            "MOCK_MUX_EXIT_IMMEDIATELY=1".into(),
            py.clone().into_os_string(),
            script_path.clone().into_os_string(),
        ],
        socket_path: scratch.socket("gc-early.sock"),
    });
    assert_eq!(
        sessions.attach_remote("peer-a/rs-wall/t1").unwrap(),
        RemoteAttachOutcome::Pending
    );
    let mut saw_early_fail = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        if news.iter().any(|n| {
            matches!(
                n,
                News::RemoteAttachFailed {
                    id,
                    error: RemoteAttachError::BridgeUnavailable(_),
                    ..
                } if id == "peer-a/rs-wall/t1"
            )
        }) {
            saw_early_fail = true;
        }
        saw_early_fail
    }));
    kill_pid_file(&gc_early);

    // Part B: live bridge spawns a grandchild inheriting stderr, then `Sessions` drops -> Drop
    // must NOT hang waiting on stderr EOF!
    let gc_live = scratch.0.join("gc-live.pid");
    let live_dir = scratch.0.join("live");
    fs::create_dir_all(&live_dir).unwrap();
    sessions.set_remote_bridge(RemoteBridgeConfig {
        agent_program: PathBuf::from("/usr/bin/env"),
        prefix_args: vec![
            format!("MOCK_MUX_STATE_DIR={}", live_dir.display()).into(),
            format!("MOCK_MUX_GRANDCHILD_PID_FILE={}", gc_live.display()).into(),
            py.into_os_string(),
            script_path.into_os_string(),
        ],
        socket_path: scratch.socket("gc-live.sock"),
    });
    assert_eq!(
        sessions.attach_remote("peer-a/rs-wall/t1").unwrap(),
        RemoteAttachOutcome::Pending
    );
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen("peer-a/rs-wall/t1")
            .is_some_and(|s| screen_text(s).contains("BRIDGE-GEN-1:peer-a/rs-wall/t1"))
    }));

    // Drop while the grandchild is still alive holding the stderr pipe open: completes at once.
    drop(sessions);
    kill_pid_file(&gc_live);
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

#[test]
fn remote_mux_crash_loop_marks_lost_bridge_failed_until_retry() {
    let scratch = ScratchDir::new("muxcl");
    let primary_sock = scratch.socket("primary.sock");
    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock.clone());
    let script_path = scratch.0.join("mock_mux.py");
    fs::write(&script_path, MOCK_MUX_PY).unwrap();
    let py = locate_python3();
    let state_dir = scratch.0.clone();

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_with(
        &Target::socket(&primary_sock),
        HubOptions::default(),
        wake.waker(),
    )
    .unwrap();
    sessions.set_remote_bridge(RemoteBridgeConfig {
        agent_program: PathBuf::from("/usr/bin/env"),
        prefix_args: vec![
            format!("MOCK_MUX_STATE_DIR={}", state_dir.display()).into(),
            "MOCK_MUX_CRASH_AFTER_WELCOME_GEN=2".into(),
            py.into_os_string(),
            script_path.into_os_string(),
        ],
        socket_path: scratch.socket("mux.sock"),
    });

    // Gen 1 becomes Live.
    assert_eq!(
        sessions.attach_remote("peer-a/rs-wall/t1").unwrap(),
        RemoteAttachOutcome::Pending
    );
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen("peer-a/rs-wall/t1")
            .is_some_and(|s| screen_text(s).contains("BRIDGE-GEN-1:peer-a/rs-wall/t1"))
    }));

    // Kill Gen 1 -> Gen 2 respawns, sends WELCOME, and crashes BEFORE any panel paints Live.
    // Must break the crash loop: mark `Lost(BridgeFailed)` and stay at gen 2!
    let pid1: i32 = fs::read_to_string(state_dir.join("pid-1.txt"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // SAFETY: `pid1` is generation 1 of the mock bridge spawned by this test.
    unsafe {
        libc::kill(pid1, libc::SIGKILL);
    }

    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        matches!(
            sessions.conn_state("peer-a/rs-wall/t1"),
            Some(PanelConnState::Lost {
                reason: LostReason::BridgeFailed,
                host: Some(h),
                ..
            }) if h == "peer-a"
        )
    }));
    assert!(is_screen_completely_blank(
        sessions.screen("peer-a/rs-wall/t1").unwrap()
    ));
    assert_eq!(
        fs::read_to_string(state_dir.join("gen.txt")).unwrap(),
        "2",
        "crash-loop breaker must stop respawning after gen 2 died before Live"
    );

    // Passive `probe()` must respect the crash-loop halt and NOT respawn on its own.
    sessions.probe();
    sessions.pump();
    assert_eq!(fs::read_to_string(state_dir.join("gen.txt")).unwrap(), "2");

    // Explicit `retry_terminal` clears the halt, spawns Gen 3, and restores Live pixels!
    sessions.retry_terminal("peer-a/rs-wall/t1");
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen("peer-a/rs-wall/t1")
            .is_some_and(|s| screen_text(s).contains("BRIDGE-GEN-3:peer-a/rs-wall/t1"))
            && sessions
                .conn_state("peer-a/rs-wall/t1")
                .is_some_and(PanelConnState::is_live)
    }));
    assert_eq!(fs::read_to_string(state_dir.join("gen.txt")).unwrap(), "3");

    drop(sessions);
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

#[test]
fn local_attach_resize_sends_take_then_resize_and_confirms_role_and_size() {
    let scratch = ScratchDir::new("takerez");
    let primary_target = Target::namespace_in(&scratch.0, "prim");
    let extra_target = Target::namespace_in(&scratch.0, "agents");
    let primary_sock = primary_target.resolve_socket().unwrap();
    let extra_sock = extra_target.resolve_socket().unwrap();

    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock);
    let extra_listener = UnixListener::bind(&extra_sock).unwrap();
    let recorded_ops: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded_bg = Arc::clone(&recorded_ops);

    let extra_server = thread::spawn(move || {
        let (mut s, _) = extra_listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        send_welcome(&mut s, "agents-inst", 1, false);
        while let Some(f) = read_frame(&mut s, &mut dec) {
            if f.ty != ty::REQUEST {
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap_or(0);
            let op = v["op"].as_str().unwrap_or("").to_owned();
            recorded_bg.lock().unwrap().push(op.clone());
            match op.as_str() {
                "status_follow" => {
                    send_reply(&mut s, req, serde_json::json!({"interval_ms": 500}));
                }
                "list" => {
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({"terminals": [{
                            "id": "agent-alpha", "handle": 7, "pid": 1001, "argv": ["sh"],
                            "cwd": "/", "cols": 80, "rows": 24, "title": "alpha", "alt": false,
                            "seq": 1, "created_at": 1,
                            "subscribers": {"own": 0, "attach": 0, "watch": 0}
                        }]}),
                    );
                }
                "subscribe" => {
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({"handle": 7, "role": "attach", "seq": 1, "cols": 80, "rows": 24}),
                    );
                    send_repaint(&mut s, 7, 80, 24, b"ATTACH-EXTRA");
                }
                "take" => {
                    send_reply(&mut s, req, serde_json::json!({"role": "own"}));
                    send_link(&mut s, 7, serde_json::json!({"ev": "role", "role": "own"}));
                }
                "resize" => {
                    let cols = v["cols"].as_u64().unwrap() as u16;
                    let rows = v["rows"].as_u64().unwrap() as u16;
                    send_reply(&mut s, req, serde_json::json!({"cols": cols, "rows": rows}));
                    send_link(
                        &mut s,
                        7,
                        serde_json::json!({"ev": "size", "cols": cols, "rows": rows}),
                    );
                    send_repaint(&mut s, 7, cols, rows, b"RESIZED-OWNER");
                }
                _ => send_reply(&mut s, req, serde_json::json!({})),
            }
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_targets(
        &primary_target,
        &[("agents".to_owned(), extra_target)],
        wake.waker(),
    )
    .unwrap();
    sessions.adopt("gx-alpha").unwrap();
    assert_eq!(sessions.role("gx-alpha"), Some(Role::Attach));
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen("gx-alpha")
            .is_some_and(|s| screen_text(s).contains("ATTACH-EXTRA"))
    }));

    // User resizes attached extra-ns panel: must send `take` BEFORE `resize`, then confirm
    // `News::Role(Own)` and `News::Resized(110, 35)`.
    sessions.resize("gx-alpha", 110, 35);
    let mut saw_own = false;
    let mut saw_resized = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            match n {
                News::Role {
                    id,
                    role: Role::Own,
                    ..
                } if id == "gx-alpha" => saw_own = true,
                News::Resized {
                    id,
                    cols: 110,
                    rows: 35,
                } if id == "gx-alpha" => saw_resized = true,
                _ => {}
            }
        }
        saw_own && saw_resized
    }));
    assert_eq!(sessions.role("gx-alpha"), Some(Role::Own));

    let ops = recorded_ops.lock().unwrap().clone();
    let take_idx = ops
        .iter()
        .position(|o| o == "take")
        .expect("expected `take` op");
    let resize_idx = ops
        .iter()
        .position(|o| o == "resize")
        .expect("expected `resize` op");
    assert!(
        take_idx < resize_idx,
        "take must precede resize on the wire: {ops:?}"
    );

    drop(sessions);
    let _ = extra_server.join();
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}
