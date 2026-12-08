//! Unit/mock-socket integration tests for t114 (`PanelConnState`, clear-on-drop, atomic `REPAINT`
//! restore, `EVENT link`, `News::{ConnState, Role, Reconnecting}`, `brain_failed` preservation,
//! and `kqueue`/`inotify` reconnect watching).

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
    code, Flow, HubOptions, Key, LostReason, News, PanelConnState, PanelExitInfo, ReconnectReason,
    RemoteAttachError, RemoteAttachOutcome, Role, SessionHub, Sessions, Subscribe, TakeOptions,
    Target,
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

fn send_welcome_with_features(
    sock: &mut UnixStream,
    instance: &str,
    generation: u64,
    extra_features: &[&str],
) {
    let mux = extra_features.contains(&"mux");
    let mut welcome = mock_welcome(instance, generation, mux);
    welcome.proto = [1, 9];
    for &feat in extra_features {
        if !welcome.features.iter().any(|f| f == feat) {
            welcome.features.push(feat.to_owned());
        }
    }
    sock.write_all(&frame::encode_json(ty::WELCOME, 0, &welcome))
        .unwrap();
}

fn send_reply(sock: &mut UnixStream, req: u64, mut body: serde_json::Value) {
    if let Some(obj) = body.as_object_mut() {
        obj.insert("req".into(), serde_json::json!(req));
        obj.insert("ok".into(), serde_json::json!(true));
    }
    let _ = sock.write_all(&frame::encode_json(ty::REPLY, 0, &body));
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
            flow: Some(Flow::Lossy),
            ..Subscribe::raw("peer-a/rs-wall/t1", Role::Attach)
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
            flow: Some(Flow::Lossy),
            ..Subscribe::raw("peer-a/rs-wall/t1", Role::Attach)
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
            flow: Some(Flow::Lossy),
            ..Subscribe::raw("worker@peer-b", Role::Attach)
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
                    ..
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
            flow: Some(Flow::Lossy),
            ..Subscribe::raw("peer-a/rs-wall/t1", Role::Attach)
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

struct MockMuxHandle {
    drop_tx: mpsc::Sender<()>,
    join: Option<thread::JoinHandle<()>>,
    sock: PathBuf,
}

impl MockMuxHandle {
    /// Simulates `agent bus run` restarting (drops active connection, removes `mux.sock`, joins).
    fn stop_and_unlink(mut self) {
        let _ = self.drop_tx.send(());
        let _ = fs::remove_file(&self.sock);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for MockMuxHandle {
    fn drop(&mut self) {
        let _ = self.drop_tx.send(());
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

type RecordedMuxOps = Arc<Mutex<Vec<(u64, String, Option<String>)>>>;

/// Spawns an in-process Rust mock `agent bus run` mux server on `sock` (no python3, zero sleeps).
fn spawn_mock_mux(sock: PathBuf, gen: u64, recorded_ops: RecordedMuxOps) -> MockMuxHandle {
    let _ = fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).unwrap();
    listener.set_nonblocking(true).unwrap();
    let (drop_tx, drop_rx) = mpsc::channel::<()>();
    let join = thread::spawn(move || {
        // Wait for one client connection or shutdown.
        let mut s = loop {
            if drop_rx.try_recv().is_ok() {
                return;
            }
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::yield_now();
                }
                Err(_) => return,
            }
        };
        let _ = s.set_nonblocking(false);
        let _ = s.set_read_timeout(Some(Duration::from_millis(25)));
        let mut dec = FrameDecoder::default();
        // Wait for HELLO.
        let mut buf = [0u8; 4096];
        let mut got_hello = false;
        while !got_hello {
            if drop_rx.try_recv().is_ok() {
                return;
            }
            match s.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => {
                    dec.feed(&buf[..n]);
                    if dec.next_frame().unwrap().is_some() {
                        got_hello = true;
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => return,
            }
        }
        // Agreed v1 mux WELCOME (deliberately omits `"engine"`).
        let welcome = serde_json::json!({
            "proto": [1, 8],
            "daemon": "agent-bus/mock",
            "features": ["raw", "view", "status", "mux", "link_state"],
            "max_frame": 16 << 20,
            "instance": format!("mux-gen-{gen}"),
            "generation": gen,
        });
        let _ = s.write_all(&frame::encode_json(ty::WELCOME, 0, &welcome));

        let mut next_handle: u32 = 1;
        let mut handles: std::collections::BTreeMap<u32, String> =
            std::collections::BTreeMap::new();

        loop {
            if drop_rx.try_recv().is_ok() {
                let _ = s.shutdown(std::net::Shutdown::Both);
                return;
            }
            let frame_opt = loop {
                if let Some(f) = dec.next_frame().unwrap() {
                    break Some(f);
                }
                if drop_rx.try_recv().is_ok() {
                    let _ = s.shutdown(std::net::Shutdown::Both);
                    return;
                }
                match s.read(&mut buf) {
                    Ok(0) => break None,
                    Ok(n) => dec.feed(&buf[..n]),
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(_) => break None,
                }
            };
            let Some(f) = frame_opt else {
                return;
            };
            if f.ty != ty::REQUEST {
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap_or_default();
            let req = v["req"].as_u64().unwrap_or(0);
            let op = v["op"].as_str().unwrap_or("").to_owned();
            let detail = v["id"]
                .as_str()
                .or_else(|| v["reason"].as_str())
                .map(str::to_owned);
            recorded_ops.lock().unwrap().push((gen, op.clone(), detail));

            match op.as_str() {
                "subscribe" => {
                    let tid = v["id"].as_str().unwrap_or("");
                    let parts: Vec<&str> = tid.split('/').collect();
                    let err_code = if parts.first() == Some(&"unlinked") {
                        Some(("no_host", "host unlinked is not on the bus"))
                    } else if parts.get(1) == Some(&"secret") {
                        Some(("refused", "namespace secret is not served"))
                    } else if parts.get(1) == Some(&"capped") {
                        Some(("too_many", "peer-a already serves 48 input sessions"))
                    } else if parts.get(2) == Some(&"missing") {
                        Some(("no_terminal", "no terminal missing"))
                    } else {
                        None
                    };
                    if let Some((code_str, msg)) = err_code {
                        let err = serde_json::json!({
                            "req": req,
                            "ok": false,
                            "error": { "code": code_str, "message": msg }
                        });
                        let _ = s.write_all(&frame::encode_json(ty::REPLY, 0, &err));
                        continue;
                    }
                    let h = next_handle;
                    next_handle += 1;
                    handles.insert(h, tid.to_owned());
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({
                            "handle": h,
                            "role": "attach",
                            "seq": 1,
                            "cols": 80,
                            "rows": 24,
                            "instance": format!("mux-gen-{gen}"),
                            "generation": gen
                        }),
                    );
                    send_repaint(&mut s, h, 80, 24, format!("MUX-GEN-{gen}:{tid}").as_bytes());
                    if tid.ends_with("/agent-done") {
                        send_link(
                            &mut s,
                            h,
                            serde_json::json!({
                                "ev": "link",
                                "state": "ended",
                                "exit": { "code": 0 },
                                "ended_at_ms": 1_796_662_800_000u64,
                            }),
                        );
                    }
                }
                "list" => {
                    let host = v["host"].as_str().unwrap_or("");
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({
                            "host": host,
                            "terminals": [
                                {"ns": "rs-wall", "id": "t1", "cols": 80, "rows": 24, "title": "sh"},
                                {"ns": "agents", "id": "agent-lead", "cols": 80, "rows": 24, "title": "lead"}
                            ]
                        }),
                    );
                }
                "unsubscribe" => {
                    let h = v["handle"].as_u64().unwrap_or(0) as u32;
                    handles.remove(&h);
                    send_reply(&mut s, req, serde_json::json!({}));
                    for &other_h in handles.keys() {
                        send_link(
                            &mut s,
                            other_h,
                            serde_json::json!({"ev": "title", "title": "UNSUB-SEEN"}),
                        );
                    }
                }
                "probe" => {
                    send_reply(&mut s, req, serde_json::json!({}));
                }
                _ => send_reply(&mut s, req, serde_json::json!({})),
            }
        }
    });
    MockMuxHandle {
        drop_tx,
        join: Some(join),
        sock,
    }
}

#[test]
fn remote_mux_dial_attach_errors_list_and_unsub_sentinel() {
    let scratch = ScratchDir::new("muxdial");
    let primary_sock = scratch.socket("primary.sock");
    let mux_sock = scratch.socket("mux.sock");
    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock.clone());
    let recorded_ops = Arc::new(Mutex::new(Vec::new()));
    let _mux = spawn_mock_mux(mux_sock.clone(), 1, Arc::clone(&recorded_ops));

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_with(
        &Target::socket(&primary_sock),
        HubOptions::default(),
        wake.waker(),
    )
    .unwrap();
    sessions.set_remote_mux_socket(mux_sock);

    // Non-blocking attach to two distinct remote hosts through the single `mux.sock`.
    assert_eq!(
        sessions.attach_remote("peer-a/rs-wall/t1").unwrap(),
        RemoteAttachOutcome::Pending
    );
    assert_eq!(
        sessions.attach_remote("peer-b/agents/agent-lead").unwrap(),
        RemoteAttachOutcome::Pending
    );
    let mut attached = Vec::new();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            if let News::RemoteAttached { id, .. } = n {
                attached.push(id);
            }
        }
        sessions
            .screen("peer-a/rs-wall/t1")
            .is_some_and(|s| screen_text(s).contains("MUX-GEN-1:peer-a/rs-wall/t1"))
            && sessions
                .screen("peer-b/agents/agent-lead")
                .is_some_and(|s| screen_text(s).contains("MUX-GEN-1:peer-b/agents/agent-lead"))
    }));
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

    // Error classification (all non-blocking off-thread): only `NoHost` allows SSH fallback;
    // `NoTerminal`, `Refused`, and `TooMany` are hard errors.
    for id in [
        "unlinked/rs-wall/t1",
        "peer-a/rs-wall/missing",
        "peer-a/secret/t1",
        "peer-a/capped/t1",
    ] {
        assert_eq!(
            sessions.attach_remote(id).unwrap(),
            RemoteAttachOutcome::Pending
        );
    }
    let mut errs: std::collections::BTreeMap<String, RemoteAttachError> =
        std::collections::BTreeMap::new();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            if let News::RemoteAttachFailed { id, error, .. } = n {
                errs.insert(id, error);
            }
        }
        errs.len() == 4
    }));
    assert!(matches!(
        errs["unlinked/rs-wall/t1"],
        RemoteAttachError::NoHost(_)
    ));
    assert!(errs["unlinked/rs-wall/t1"].allows_unlinked_fallback());
    assert!(matches!(
        errs["peer-a/rs-wall/missing"],
        RemoteAttachError::NoTerminal(_)
    ));
    assert!(!errs["peer-a/rs-wall/missing"].allows_unlinked_fallback());
    assert!(matches!(
        errs["peer-a/secret/t1"],
        RemoteAttachError::Refused(_)
    ));
    assert!(!errs["peer-a/secret/t1"].allows_unlinked_fallback());
    assert!(matches!(
        errs["peer-a/capped/t1"],
        RemoteAttachError::TooMany(_)
    ));
    assert!(!errs["peer-a/capped/t1"].allows_unlinked_fallback());

    // `list_remote` enumerates remote terminals over the same mux socket.
    let listed = sessions.list_remote("peer-a", "*").unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].ns, "rs-wall");
    assert_eq!(listed[1].id, "agent-lead");

    // Passive remote resize (`take = false`) is silent; explicit user resize (`take = true`)
    // emits one deduplicated notice and sends zero wire `resize`; `kill` only unsubscribes.
    sessions.resize("peer-a/rs-wall/t1", 120, 40);
    sessions.resize_with_take("peer-a/rs-wall/t1", 120, 40, true);
    sessions.resize_with_take("peer-a/rs-wall/t1", 121, 40, true);
    sessions.kill("peer-a/rs-wall/t1");
    let mut saw_notice = false;
    let mut saw_unsub_sentinel = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            match n {
                News::Notice { id, .. } if id == "peer-a/rs-wall/t1" => saw_notice = true,
                News::Title { id, title }
                    if id == "peer-b/agents/agent-lead" && title == "UNSUB-SEEN" =>
                {
                    saw_unsub_sentinel = true;
                }
                _ => {}
            }
        }
        saw_notice && saw_unsub_sentinel
    }));
    let ops = recorded_ops.lock().unwrap().clone();
    assert!(!ops.iter().any(|(_, op, _)| op == "resize"));
    assert!(ops.iter().any(|(_, op, _)| op == "unsubscribe"));

    // Stream-0 probes forward wake/network/alive reasons over `mux.sock`.
    sessions.probe_with_reason(Some("alive"));
    sessions.probe_with_reason(Some("wake"));
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let ops = recorded_ops.lock().unwrap();
        ops.iter()
            .any(|(_, op, r)| op == "probe" && r.as_deref() == Some("alive"))
            && ops
                .iter()
                .any(|(_, op, r)| op == "probe" && r.as_deref() == Some("wake"))
    }));

    drop(sessions);
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

#[test]
fn remote_mux_bus_restart_eof_clears_preserves_exited_and_redials_via_fs_watch() {
    let scratch = ScratchDir::new("muxeof");
    let primary_sock = scratch.socket("primary.sock");
    let mux_sock = scratch.socket("mux.sock");
    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock.clone());
    let recorded_ops = Arc::new(Mutex::new(Vec::new()));
    let mux1 = spawn_mock_mux(mux_sock.clone(), 1, Arc::clone(&recorded_ops));

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_with(
        &Target::socket(&primary_sock),
        HubOptions::default(),
        wake.waker(),
    )
    .unwrap();
    sessions.set_remote_mux_socket(mux_sock.clone());

    sessions.attach_remote("peer-a/rs-wall/t1").unwrap();
    sessions.attach_remote("peer-b/agents/agent-done").unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen("peer-a/rs-wall/t1")
            .is_some_and(|s| screen_text(s).contains("MUX-GEN-1:peer-a/rs-wall/t1"))
            && sessions
                .conn_state("peer-b/agents/agent-done")
                .is_some_and(PanelConnState::is_dismissible_ended)
    }));

    // Simulate `agent bus run` restart: drop connections and remove `mux.sock`.
    mux1.stop_and_unlink();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        matches!(
            sessions.conn_state("peer-a/rs-wall/t1"),
            Some(PanelConnState::Reconnecting {
                reason: ReconnectReason::BusDropped,
                host: Some(h),
            }) if h == "peer-a"
        ) && is_screen_completely_blank(sessions.screen("peer-a/rs-wall/t1").unwrap())
    }));
    // Kept `[exited]` card must remain untouched across bus restart!
    assert!(sessions
        .conn_state("peer-b/agents/agent-done")
        .is_some_and(PanelConnState::is_dismissible_ended));

    // New `agent bus run` binds `mux.sock` again -> `SocketWatcher` wakes, redials, and
    // re-subscribes ONLY the non-ended remote panel.
    let _mux2 = spawn_mock_mux(mux_sock, 2, Arc::clone(&recorded_ops));
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen("peer-a/rs-wall/t1")
            .is_some_and(|s| screen_text(s).contains("MUX-GEN-2:peer-a/rs-wall/t1"))
            && sessions
                .conn_state("peer-a/rs-wall/t1")
                .is_some_and(PanelConnState::is_live)
    }));
    assert!(sessions
        .conn_state("peer-b/agents/agent-done")
        .is_some_and(PanelConnState::is_dismissible_ended));
    let gen2_subs: Vec<String> = recorded_ops
        .lock()
        .unwrap()
        .iter()
        .filter(|(g, op, _)| *g == 2 && op == "subscribe")
        .filter_map(|(_, _, id)| id.clone())
        .collect();
    assert_eq!(gen2_subs, vec!["peer-a/rs-wall/t1".to_owned()]);

    drop(sessions);
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

#[test]
fn remote_mux_missing_socket_is_bus_down_and_recovers_when_bus_starts() {
    let scratch = ScratchDir::new("muxdown");
    let primary_sock = scratch.socket("primary.sock");
    let mux_sock = scratch.socket("mux.sock");
    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock.clone());
    let recorded_ops = Arc::new(Mutex::new(Vec::new()));

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_with(
        &Target::socket(&primary_sock),
        HubOptions::default(),
        wake.waker(),
    )
    .unwrap();
    // Point at a `mux.sock` that does NOT exist yet (bus is down).
    sessions.set_remote_mux_socket(mux_sock.clone());
    assert_eq!(
        sessions
            .attach_remote_restored("peer-a/rs-wall/t1")
            .unwrap(),
        RemoteAttachOutcome::Pending
    );

    // Missing socket reports `BridgeUnavailable` once for the restored panel while staying queued
    // on `SocketWatcher` (zero spawns!).
    let mut saw_bus_down = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        if news.iter().any(|n| {
            matches!(
                n,
                News::RemoteAttachFailed {
                    id,
                    error: RemoteAttachError::BridgeUnavailable(_),
                    restored: true,
                } if id == "peer-a/rs-wall/t1"
            )
        }) {
            saw_bus_down = true;
        }
        saw_bus_down
    }));

    // Now `agent bus run` starts and binds `mux.sock` -> `SocketWatcher` connects automatically
    // and delivers `News::RemoteAttached { restored: true }`!
    let _mux = spawn_mock_mux(mux_sock, 1, Arc::clone(&recorded_ops));
    let mut saw_attached = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        if news.iter().any(|n| {
            matches!(
                n,
                News::RemoteAttached {
                    id,
                    restored: true,
                    ..
                } if id == "peer-a/rs-wall/t1"
            )
        }) {
            saw_attached = true;
        }
        saw_attached
            && sessions
                .screen("peer-a/rs-wall/t1")
                .is_some_and(|s| screen_text(s).contains("MUX-GEN-1:peer-a/rs-wall/t1"))
    }));

    // Retry untracked boot-restored ids while mux hub is ALREADY up -> delivers both
    // `RemoteAttached` and `RemoteAttachFailed` (never silently dropped!).
    sessions.retry_terminal("peer-b/agents/agent-lead");
    sessions.retry_terminal("peer-a/rs-wall/missing");
    let mut saw_retry_ok = false;
    let mut saw_retry_err = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            match n {
                News::RemoteAttached {
                    id, restored: true, ..
                } if id == "peer-b/agents/agent-lead" => saw_retry_ok = true,
                News::RemoteAttachFailed {
                    id,
                    error: RemoteAttachError::NoTerminal(_),
                    restored: true,
                } if id == "peer-a/rs-wall/missing" => saw_retry_err = true,
                _ => {}
            }
        }
        saw_retry_ok && saw_retry_err
    }));

    drop(sessions);
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

#[test]
fn boot_list_for_boot_restores_only_saved_extra_agents_and_adopts_new_spawns() {
    use std::collections::BTreeSet;

    let scratch = ScratchDir::new("bootag");
    let primary_target = Target::namespace_in(&scratch.0, "prim");
    let extra_target = Target::namespace_in(&scratch.0, "agents");
    let primary_sock = primary_target.resolve_socket().unwrap();
    let extra_sock = extra_target.resolve_socket().unwrap();

    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock);
    let extra_listener = UnixListener::bind(&extra_sock).unwrap();
    let (push_status_tx, push_status_rx) = mpsc::channel::<()>();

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
            match v["op"].as_str() {
                Some("status_follow") => {
                    send_reply(&mut s, req, serde_json::json!({"interval_ms": 500}));
                }
                Some("list") => {
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({"terminals": [
                            {"id": "agent-saved", "handle": 1, "pid": 1001, "argv": ["sh"],
                             "cwd": "/", "cols": 80, "rows": 24, "title": "saved", "alt": false,
                             "seq": 1, "created_at": 1, "subscribers": {"own": 0, "attach": 0, "watch": 0}},
                            {"id": "agent-unsaved", "handle": 2, "pid": 1002, "argv": ["sh"],
                             "cwd": "/", "cols": 80, "rows": 24, "title": "unsaved", "alt": false,
                             "seq": 1, "created_at": 1, "subscribers": {"own": 0, "attach": 0, "watch": 0}}
                        ]}),
                    );
                }
                Some("subscribe") => {
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({"handle": 1, "role": "attach", "seq": 1, "cols": 80, "rows": 24}),
                    );
                    send_repaint(&mut s, 1, 80, 24, b"SAVED-AGENT");
                    // Wait until main thread finishes boot check, then push status_follow containing
                    // pre-existing `agent-unsaved` plus a newly spawned `agent-fresh`.
                    if push_status_rx.recv().is_ok() {
                        send_link(
                            &mut s,
                            0,
                            serde_json::json!({
                                "ev": "status",
                                "terminals": [
                                    {"id": "agent-saved"},
                                    {"id": "agent-unsaved"},
                                    {"id": "agent-fresh"}
                                ]
                            }),
                        );
                    }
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
    let saved: BTreeSet<String> = ["gx-saved".to_owned()].into_iter().collect();
    let boot_ids = sessions.list_for_boot(&saved).unwrap();
    assert_eq!(
        boot_ids,
        vec!["gx-saved".to_owned()],
        "boot must restore ONLY saved agents panels and skip pre-existing unsaved agents"
    );
    sessions.adopt("gx-saved").unwrap();
    push_status_tx.send(()).unwrap();

    // `status_follow` must NOT surface `gx-unsaved`, and MUST surface newly spawned `gx-fresh`!
    let mut appeared = Vec::new();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        appeared.extend(sessions.take_external_appeared());
        appeared.iter().any(|id| id == "gx-fresh")
    }));
    assert!(
        !appeared.iter().any(|id| id == "gx-unsaved"),
        "pre-existing unsaved agent must stay detached across status_follow: {appeared:?}"
    );

    drop(sessions);
    let _ = extra_server.join();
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

    // Passive resize (`take = false`) on an attached extra-ns panel MUST NOT send `take` or
    // `resize` even if called directly!
    sessions.resize("gx-alpha", 90, 28);
    sessions.pump();
    assert!(
        !recorded_ops
            .lock()
            .unwrap()
            .iter()
            .any(|o| o == "take" || o == "resize"),
        "passive resize on Role::Attach must never steal ownership: {:?}",
        recorded_ops.lock().unwrap()
    );

    // Explicit user resize (`take = true`) on attached extra-ns panel: must send `take` BEFORE
    // `resize`, then confirm `News::Role(Own)` and `News::Resized(110, 35)`.
    sessions.resize_with_take("gx-alpha", 110, 35, true);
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

#[test]
fn stalled_mux_subscribe_never_blocks_attach_remote_or_drop() {
    let scratch = ScratchDir::new("muxstall");
    let primary_sock = scratch.socket("primary.sock");
    let mux_sock = scratch.socket("mux.sock");
    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock.clone());

    let mux_listener = UnixListener::bind(&mux_sock).unwrap();
    let (sub_seen_tx, sub_seen_rx) = mpsc::channel::<()>();
    let mux_server = thread::spawn(move || {
        let (mut s, _) = mux_listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        send_welcome(&mut s, "mux-stall", 1, true);
        // Receive subscribe and deliberately NEVER reply (simulates a stalled bus hop),
        // waiting until client closes the socket on Drop!
        while let Some(f) = read_frame(&mut s, &mut dec) {
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap_or_default();
            if v["op"].as_str() == Some("subscribe") {
                let _ = sub_seen_tx.send(());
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
    sessions.connect_remote_socket(mux_sock).unwrap();

    // Even with a live mux hub whose subscribe handler stalls forever, `attach_remote` returns
    // `Pending` immediately without blocking the window thread!
    assert_eq!(
        sessions.attach_remote("peer-a/rs-wall/t1").unwrap(),
        RemoteAttachOutcome::Pending
    );
    sub_seen_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("mux worker should send subscribe frame off-thread");

    // Dropping `Sessions` shuts down the mux hub and wakes the stalled worker immediately.
    drop(sessions);
    let _ = mux_server.join();
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

#[test]
fn refused_take_before_resize_emits_user_notice_and_sends_no_resize() {
    let scratch = ScratchDir::new("takeref");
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
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap_or_default();
            let req = v["req"].as_u64().unwrap_or(0);
            let op = v["op"].as_str().unwrap_or("").to_owned();
            recorded_bg.lock().unwrap().push(op.clone());
            match op.as_str() {
                "status_follow" => {
                    send_reply(&mut s, req, serde_json::json!({"interval_ms": 500}));
                }
                "subscribe" => {
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({"handle": 9, "role": "attach", "seq": 1, "cols": 80, "rows": 24}),
                    );
                    send_repaint(&mut s, 9, 80, 24, b"OWNED-ELSEWHERE");
                }
                "take" => {
                    let err_reply = serde_json::json!({
                        "req": req,
                        "ok": false,
                        "error": {"code": "not_owner", "message": "owned by another viewer"}
                    });
                    let frame =
                        frame::encode(ty::REPLY, 0, &serde_json::to_vec(&err_reply).unwrap());
                    let _ = s.write_all(&frame);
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
    sessions.adopt("gx-beta").unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen("gx-beta")
            .is_some_and(|s| screen_text(s).contains("OWNED-ELSEWHERE"))
    }));

    sessions.resize_with_take("gx-beta", 120, 40, true);
    let mut saw_notice = None;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            if let News::Notice { id, message } = n {
                if id == "gx-beta" {
                    saw_notice = Some(message);
                }
            }
        }
        saw_notice.is_some()
    }));
    assert!(
        saw_notice
            .as_deref()
            .is_some_and(|m| m.contains("owned by another viewer")),
        "expected refused-take notice, got {saw_notice:?}"
    );
    let ops = recorded_ops.lock().unwrap().clone();
    assert!(ops.iter().any(|o| o == "take"), "expected take op: {ops:?}");
    assert!(
        !ops.iter().any(|o| o == "resize"),
        "refused take must not send resize: {ops:?}"
    );

    drop(sessions);
    let _ = extra_server.join();
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

/// Local `agents` extra-ns `gx-*` panels behave consistently with remote agents when their
/// process exits: `Event::Closed` clears `front_screen` and keeps the session mounted as a
/// dismissible `[exited]` card until explicit cleanup or Dismiss, and a subsequent resume/revive
/// swaps the session back to `Live` in place.
#[test]
fn local_agents_extra_ns_keeps_dismissible_exited_card_and_swaps_in_place_on_resume() {
    let scratch = ScratchDir::new("gxexited");
    let primary_target = Target::namespace_in(&scratch.0, "prim");
    let extra_target = Target::namespace_in(&scratch.0, "agents");
    let primary_sock = primary_target.resolve_socket().unwrap();
    let extra_sock = extra_target.resolve_socket().unwrap();

    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock);
    let extra_listener = UnixListener::bind(&extra_sock).unwrap();

    let (close_tx, close_rx) = mpsc::channel::<()>();
    let extra_server = thread::spawn(move || {
        let (mut s, _) = extra_listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let hello = read_frame(&mut s, &mut dec).unwrap();
        assert_eq!(hello.ty, ty::HELLO);
        send_welcome(&mut s, "extra-agents-inst", 1, false);

        let mut next_handle: u32 = 10;
        let mut sub_count: usize = 0;
        while let Some(f) = read_frame(&mut s, &mut dec) {
            if f.ty != ty::REQUEST {
                continue;
            }
            let doc: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = doc["req"].as_u64().unwrap();
            match doc["op"].as_str().unwrap_or("") {
                "list" => {
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({"terminals": [{"id": "agent-coder", "cols": 80, "rows": 24}]}),
                    );
                }
                "status_follow" => {
                    send_reply(&mut s, req, serde_json::json!({"interval_ms": 500}));
                }
                "subscribe" => {
                    sub_count += 1;
                    let h = next_handle;
                    next_handle += 1;
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({"handle": h, "role": "attach", "seq": 1, "cols": 80, "rows": 24}),
                    );
                    if sub_count == 1 {
                        send_repaint(&mut s, h, 80, 24, b"LOCAL-AGENT-BEFORE-EXIT");
                        if close_rx.recv_timeout(Duration::from_secs(5)).is_ok() {
                            let exit_f = frame::encode(
                                ty::EVENT,
                                h,
                                &serde_json::to_vec(
                                    &serde_json::json!({"ev": "exit", "code": 0, "seq": 2}),
                                )
                                .unwrap(),
                            );
                            let closed_f = frame::encode(
                                ty::EVENT,
                                h,
                                &serde_json::to_vec(&serde_json::json!({"ev": "closed"})).unwrap(),
                            );
                            let _ = s.write_all(&exit_f);
                            let _ = s.write_all(&closed_f);
                        }
                    } else {
                        send_repaint(&mut s, h, 80, 24, b"LOCAL-AGENT-RESUMED-IN-PLACE");
                    }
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
    sessions.adopt("gx-coder").unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen("gx-coder")
            .is_some_and(|s| screen_text(s).contains("LOCAL-AGENT-BEFORE-EXIT"))
    }));

    // Trigger local agent process exit (`Event::Exit` + `Event::Closed`):
    // MUST stay mounted in `sessions` as a cleared dismissible `[exited]` card (NOT removed!).
    close_tx.send(()).unwrap();
    let mut saw_ended_news = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            if matches!(n, News::Ended { ref id } if id == "gx-coder") {
                saw_ended_news = true;
            }
        }
        matches!(
            sessions.conn_state("gx-coder"),
            Some(PanelConnState::Ended {
                dismissible: true,
                exit: Some(PanelExitInfo {
                    code: Some(0),
                    signal: None,
                }),
                ..
            })
        )
    }));
    assert!(
        !saw_ended_news,
        "dismissible local gx-* [exited] card must stay mounted in Sessions"
    );
    assert!(
        is_screen_completely_blank(sessions.screen("gx-coder").unwrap()),
        "exited local gx-* panel must clear stale text completely"
    );

    // Resuming the agent (`reattach("gx-coder")`) swaps the `[exited]` card back to `Live` in place.
    sessions.reattach("gx-coder").unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .conn_state("gx-coder")
            .is_some_and(PanelConnState::is_live)
            && sessions
                .screen("gx-coder")
                .is_some_and(|s| screen_text(s).contains("LOCAL-AGENT-RESUMED-IN-PLACE"))
    }));

    drop(sessions);
    let _ = extra_server.join();
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

/// Local `gx-*` `[exited]` card resumes via `agents` termd `status_follow` even when the ended
/// session stays in `self.live` (regression for `take_external_appeared` dropping ids present in
/// `self.live`), AND a clean non-`brain_failed` stop of `agents` extra-ns termd transitions
/// mounted `gx-*` sessions into cleared dismissible `[exited]` cards (never unmounting via
/// `News::Ended`) and swaps them back to `Live` when `agents` termd returns.
#[test]
fn local_agents_status_follow_resumes_exited_card_and_extra_gone_keeps_exited_card() {
    let scratch = ScratchDir::new("gxstat");
    let primary_target = Target::namespace_in(&scratch.0, "prim");
    let extra_target = Target::namespace_in(&scratch.0, "agents");
    let primary_sock = primary_target.resolve_socket().unwrap();
    let extra_sock = extra_target.resolve_socket().unwrap();

    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock);
    let extra_listener = UnixListener::bind(&extra_sock).unwrap();

    let (phase_tx, phase_rx) = mpsc::channel::<&'static str>();
    let extra_sock_bg = extra_sock.clone();
    let extra_server = thread::spawn(move || {
        // Generation 1 of `agents` termd: mount `agent-coder`, exit it, then announce resumed
        // `agent-coder` over `status_follow`, then cleanly disconnect (non-`brain_failed`).
        {
            let (mut s, _) = extra_listener.accept().unwrap();
            let mut dec = FrameDecoder::default();
            let _ = read_frame(&mut s, &mut dec).unwrap();
            send_welcome(&mut s, "extra-gen-1", 1, false);

            let mut sub_count = 0usize;
            while let Some(f) = read_frame(&mut s, &mut dec) {
                if f.ty != ty::REQUEST {
                    continue;
                }
                let doc: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                let req = doc["req"].as_u64().unwrap();
                match doc["op"].as_str().unwrap_or("") {
                    "status_follow" => {
                        send_reply(&mut s, req, serde_json::json!({"interval_ms": 500}));
                    }
                    "list" => {
                        send_reply(
                            &mut s,
                            req,
                            serde_json::json!({"terminals": [{"id": "agent-coder", "cols": 80, "rows": 24}]}),
                        );
                    }
                    "subscribe" => {
                        sub_count += 1;
                        let h = 10 + sub_count as u32;
                        send_reply(
                            &mut s,
                            req,
                            serde_json::json!({"handle": h, "role": "attach", "seq": 1, "cols": 80, "rows": 24}),
                        );
                        if sub_count == 1 {
                            send_repaint(&mut s, h, 80, 24, b"GEN1-LIVE");
                            assert_eq!(phase_rx.recv_timeout(Duration::from_secs(5)), Ok("exit"));
                            let _ = s.write_all(&frame::encode(
                                ty::EVENT,
                                h,
                                &serde_json::to_vec(
                                    &serde_json::json!({"ev": "exit", "code": 0, "seq": 2}),
                                )
                                .unwrap(),
                            ));
                            let _ = s.write_all(&frame::encode(
                                ty::EVENT,
                                h,
                                &serde_json::to_vec(&serde_json::json!({"ev": "closed"})).unwrap(),
                            ));
                            assert_eq!(
                                phase_rx.recv_timeout(Duration::from_secs(5)),
                                Ok("status_resume")
                            );
                            send_link(
                                &mut s,
                                0,
                                serde_json::json!({
                                    "ev": "status",
                                    "terminals": [{"id": "agent-coder"}]
                                }),
                            );
                        } else {
                            send_repaint(&mut s, h, 80, 24, b"GEN1-RESUMED-VIA-STATUS");
                            assert_eq!(
                                phase_rx.recv_timeout(Duration::from_secs(5)),
                                Ok("drop_extra")
                            );
                            // Clean EOF without `brain_failed`.
                            break;
                        }
                    }
                    _ => send_reply(&mut s, req, serde_json::json!({})),
                }
            }
        }
        drop(extra_listener);
        let _ = std::fs::remove_file(&extra_sock_bg);

        // Wait until client verified the `[exited]` card on extra-ns drop, then restart `agents`
        // termd with `agent-coder` alive again.
        assert_eq!(
            phase_rx.recv_timeout(Duration::from_secs(5)),
            Ok("restart_extra")
        );
        let listener2 = UnixListener::bind(&extra_sock_bg).unwrap();
        let (mut s2, _) = listener2.accept().unwrap();
        let mut dec2 = FrameDecoder::default();
        let _ = read_frame(&mut s2, &mut dec2).unwrap();
        send_welcome(&mut s2, "extra-gen-2", 2, false);
        while let Some(f) = read_frame(&mut s2, &mut dec2) {
            if f.ty != ty::REQUEST {
                continue;
            }
            let doc: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = doc["req"].as_u64().unwrap();
            match doc["op"].as_str().unwrap_or("") {
                "status_follow" => {
                    send_reply(&mut s2, req, serde_json::json!({"interval_ms": 500}));
                }
                "list" => {
                    send_reply(
                        &mut s2,
                        req,
                        serde_json::json!({"terminals": [{
                            "id": "agent-coder", "handle": 31, "pid": 1001, "argv": ["sh"],
                            "cwd": "/", "cols": 80, "rows": 24, "title": "coder", "alt": false,
                            "seq": 1, "created_at": 1, "subscribers": {"own": 0, "attach": 0, "watch": 0}
                        }]}),
                    );
                }
                "subscribe" => {
                    send_reply(
                        &mut s2,
                        req,
                        serde_json::json!({"handle": 31, "role": "attach", "seq": 1, "cols": 80, "rows": 24}),
                    );
                    send_repaint(&mut s2, 31, 80, 24, b"GEN2-RECOVERED");
                }
                _ => send_reply(&mut s2, req, serde_json::json!({})),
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
    sessions.adopt("gx-coder").unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen("gx-coder")
            .is_some_and(|s| screen_text(s).contains("GEN1-LIVE"))
    }));

    // 1. Process exits -> stays mounted as cleared dismissible `[exited]` card.
    phase_tx.send("exit").unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .conn_state("gx-coder")
            .is_some_and(PanelConnState::is_dismissible_ended)
    }));

    // 2. `status_follow` announces live `agent-coder` while `[exited]` card is still in `self.live`:
    //    `take_external_appeared()` MUST return `gx-coder` so host can adopt & swap in place!
    phase_tx.send("status_resume").unwrap();
    let mut appeared = Vec::new();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        appeared.extend(sessions.take_external_appeared());
        appeared.iter().any(|id| id == "gx-coder")
    }));
    sessions.adopt("gx-coder").unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .conn_state("gx-coder")
            .is_some_and(PanelConnState::is_live)
            && sessions
                .screen("gx-coder")
                .is_some_and(|s| screen_text(s).contains("GEN1-RESUMED-VIA-STATUS"))
    }));

    // 3. Clean non-`brain_failed` disconnect of `agents` extra-ns termd:
    //    MUST NOT emit `News::Ended` or remove `gx-coder`; MUST clear and transition to a
    //    dismissible `[exited]` card!
    phase_tx.send("drop_extra").unwrap();
    let mut saw_ended = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            if matches!(n, News::Ended { ref id } if id == "gx-coder") {
                saw_ended = true;
            }
        }
        sessions
            .conn_state("gx-coder")
            .is_some_and(PanelConnState::is_dismissible_ended)
    }));
    assert!(
        !saw_ended,
        "agents extra-ns disconnect must keep [exited] card instead of emitting News::Ended"
    );
    assert!(is_screen_completely_blank(
        sessions.screen("gx-coder").unwrap()
    ));

    // 4. `agents` termd comes back -> automatically re-adopts `gx-coder` back to `Live` in place!
    phase_tx.send("restart_extra").unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .conn_state("gx-coder")
            .is_some_and(PanelConnState::is_live)
            && sessions
                .screen("gx-coder")
                .is_some_and(|s| screen_text(s).contains("GEN2-RECOVERED"))
    }));

    drop(sessions);
    let _ = extra_server.join();
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

/// Fix (B): if `agents` extra-ns termd is down/unreachable at wall boot when `list_for_boot` runs,
/// the saved-only filter MUST still apply the first time `agents` termd connects later — parking
/// pre-existing unsaved agents in `detached_raw_ids` while restoring saved ones and still
/// auto-opening newly spawned agents via `status_follow`.
#[test]
fn boot_list_for_boot_filters_first_connect_when_extra_agents_was_down_at_boot() {
    use std::collections::BTreeSet;

    let scratch = ScratchDir::new("bootdown");
    let primary_target = Target::namespace_in(&scratch.0, "prim");
    let extra_target = Target::namespace_in(&scratch.0, "agents");
    let primary_sock = primary_target.resolve_socket().unwrap();
    let extra_sock = extra_target.resolve_socket().unwrap();

    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock);

    // Boot while `agents` extra-ns socket does NOT exist yet!
    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_targets(
        &primary_target,
        &[("agents".to_owned(), extra_target)],
        wake.waker(),
    )
    .unwrap();
    assert!(!sessions.is_extra_connected("agents"));

    let saved: BTreeSet<String> = ["gx-saved".to_owned()].into_iter().collect();
    let boot_ids = sessions.list_for_boot(&saved).unwrap();
    assert!(
        boot_ids.is_empty(),
        "no agents should be listed while agents termd is down: {boot_ids:?}"
    );
    // An explicit spawn arriving while `agents` termd is still down allowlists that panel so
    // first-connect boot filtering does not park it detached.
    sessions.allow_extra_appear("gx-while-down");

    // Now start `agents` termd with `agent-saved`, `agent-while-down`, and pre-existing
    // `agent-unsaved`, then push `status_follow` adding newly spawned `agent-fresh`.
    let (push_fresh_tx, push_fresh_rx) = mpsc::channel::<()>();
    let extra_listener = UnixListener::bind(&extra_sock).unwrap();
    let extra_server = thread::spawn(move || {
        let (mut s, _) = extra_listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        send_welcome(&mut s, "agents-late-inst", 1, false);
        while let Some(f) = read_frame(&mut s, &mut dec) {
            if f.ty != ty::REQUEST {
                continue;
            }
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
                        serde_json::json!({"terminals": [
                            {"id": "agent-saved", "handle": 1, "pid": 1001, "argv": ["sh"],
                             "cwd": "/", "cols": 80, "rows": 24, "title": "saved", "alt": false,
                             "seq": 1, "created_at": 1, "subscribers": {"own": 0, "attach": 0, "watch": 0}},
                            {"id": "agent-while-down", "handle": 3, "pid": 1003, "argv": ["sh"],
                             "cwd": "/", "cols": 80, "rows": 24, "title": "while-down", "alt": false,
                             "seq": 1, "created_at": 1, "subscribers": {"own": 0, "attach": 0, "watch": 0}},
                            {"id": "agent-unsaved", "handle": 2, "pid": 1002, "argv": ["sh"],
                             "cwd": "/", "cols": 80, "rows": 24, "title": "unsaved", "alt": false,
                             "seq": 1, "created_at": 1, "subscribers": {"own": 0, "attach": 0, "watch": 0}}
                        ]}),
                    );
                }
                Some("subscribe") => {
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({"handle": 1, "role": "attach", "seq": 1, "cols": 80, "rows": 24}),
                    );
                    send_repaint(&mut s, 1, 80, 24, b"LATE-SAVED");
                    if push_fresh_rx.recv_timeout(Duration::from_secs(5)).is_ok() {
                        send_link(
                            &mut s,
                            0,
                            serde_json::json!({
                                "ev": "status",
                                "terminals": [
                                    {"id": "agent-saved"},
                                    {"id": "agent-while-down"},
                                    {"id": "agent-unsaved"},
                                    {"id": "agent-fresh"}
                                ]
                            }),
                        );
                    }
                }
                _ => send_reply(&mut s, req, serde_json::json!({})),
            }
        }
    });

    // First connect MUST surface ONLY `gx-saved` and `gx-while-down`, NEVER `gx-unsaved`!
    let mut first_appeared = Vec::new();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        first_appeared.extend(sessions.take_external_appeared());
        sessions.is_extra_connected("agents")
            && first_appeared.iter().any(|id| id == "gx-saved")
            && first_appeared.iter().any(|id| id == "gx-while-down")
    }));
    first_appeared.sort();
    assert_eq!(
        first_appeared,
        vec!["gx-saved".to_owned(), "gx-while-down".to_owned()],
        "first late connect of agents termd must restore ONLY saved/spawned panels and park unsaved ones detached"
    );

    sessions.adopt("gx-saved").unwrap();
    push_fresh_tx.send(()).unwrap();

    // Subsequent `status_follow` MUST still keep `gx-unsaved` detached while surfacing `gx-fresh`,
    // and `gx-saved` MUST finish adopting cleanly into `Live`.
    let mut next_appeared = Vec::new();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        next_appeared.extend(sessions.take_external_appeared());
        next_appeared.iter().any(|id| id == "gx-fresh")
            && sessions
                .conn_state("gx-saved")
                .is_some_and(PanelConnState::is_live)
            && sessions
                .screen("gx-saved")
                .is_some_and(|s| screen_text(s).contains("LATE-SAVED"))
    }));
    assert!(
        !next_appeared.iter().any(|id| id == "gx-unsaved"),
        "unsaved pre-existing agent must remain detached across status_follow: {next_appeared:?}"
    );

    drop(sessions);
    let _ = extra_server.join();
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

/// Follow-up (2): if `list()` fails on the first late connect of an extra namespace that was down
/// at boot, `boot_saved_wall_ids` remains pending and MUST filter the first `status_follow` tick
/// so pre-existing unsaved agents still stay parked detached while saved/spawned agents open and
/// later new spawns on subsequent `status_follow` ticks still surface normally.
#[test]
fn boot_list_for_boot_filters_first_status_follow_when_initial_list_fails() {
    use std::collections::BTreeSet;

    let scratch = ScratchDir::new("bootlistfail");
    let primary_target = Target::namespace_in(&scratch.0, "prim");
    let extra_target = Target::namespace_in(&scratch.0, "agents");
    let primary_sock = primary_target.resolve_socket().unwrap();
    let extra_sock = extra_target.resolve_socket().unwrap();

    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock);

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_targets(
        &primary_target,
        &[("agents".to_owned(), extra_target)],
        wake.waker(),
    )
    .unwrap();
    assert!(!sessions.is_extra_connected("agents"));

    let saved: BTreeSet<String> = ["gx-saved".to_owned()].into_iter().collect();
    assert!(sessions.list_for_boot(&saved).unwrap().is_empty());
    sessions.allow_extra_appear("gx-while-down");

    let (push_second_tx, push_second_rx) = mpsc::channel::<()>();
    let extra_listener = UnixListener::bind(&extra_sock).unwrap();
    let extra_server = thread::spawn(move || {
        let (mut s, _) = extra_listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        send_welcome(&mut s, "agents-list-fail", 1, false);
        while let Some(f) = read_frame(&mut s, &mut dec) {
            if f.ty != ty::REQUEST {
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap_or(0);
            match v["op"].as_str() {
                Some("status_follow") => {
                    send_reply(&mut s, req, serde_json::json!({"interval_ms": 500}));
                }
                Some("list") => {
                    // Fail the initial `list()` on first connect so `boot_saved_wall_ids` must be
                    // enforced on the first `status_follow` event instead.
                    s.write_all(&frame::encode_json(
                        ty::REPLY,
                        0,
                        &serde_json::json!({
                            "req": req,
                            "ok": false,
                            "code": "busy",
                            "message": "list failed"
                        }),
                    ))
                    .unwrap();
                    send_link(
                        &mut s,
                        0,
                        serde_json::json!({
                            "ev": "status",
                            "terminals": [
                                {"id": "agent-saved"},
                                {"id": "agent-while-down"},
                                {"id": "agent-unsaved"}
                            ]
                        }),
                    );
                }
                Some("subscribe") => {
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({"handle": 1, "role": "attach", "seq": 1, "cols": 80, "rows": 24}),
                    );
                    send_repaint(&mut s, 1, 80, 24, b"STATUS-FILTERED");
                    if push_second_rx.recv_timeout(Duration::from_secs(5)).is_ok() {
                        send_link(
                            &mut s,
                            0,
                            serde_json::json!({
                                "ev": "status",
                                "terminals": [
                                    {"id": "agent-saved"},
                                    {"id": "agent-while-down"},
                                    {"id": "agent-unsaved"},
                                    {"id": "agent-fresh"}
                                ]
                            }),
                        );
                    }
                }
                _ => send_reply(&mut s, req, serde_json::json!({})),
            }
        }
    });

    let mut first_appeared = Vec::new();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        first_appeared.extend(sessions.take_external_appeared());
        sessions.is_extra_connected("agents")
            && first_appeared.iter().any(|id| id == "gx-saved")
            && first_appeared.iter().any(|id| id == "gx-while-down")
    }));
    first_appeared.sort();
    assert_eq!(
        first_appeared,
        vec!["gx-saved".to_owned(), "gx-while-down".to_owned()],
        "first status_follow after failed list() must still filter out unsaved pre-existing agents"
    );

    sessions.adopt("gx-saved").unwrap();
    push_second_tx.send(()).unwrap();

    let mut next_appeared = Vec::new();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        next_appeared.extend(sessions.take_external_appeared());
        next_appeared.iter().any(|id| id == "gx-fresh")
            && sessions
                .conn_state("gx-saved")
                .is_some_and(PanelConnState::is_live)
            && sessions
                .screen("gx-saved")
                .is_some_and(|s| screen_text(s).contains("STATUS-FILTERED"))
    }));
    assert!(
        !next_appeared.iter().any(|id| id == "gx-unsaved"),
        "unsaved agent parked by first status_follow must remain detached: {next_appeared:?}"
    );

    drop(sessions);
    let _ = extra_server.join();
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

fn send_welcome_1_9(sock: &mut UnixStream, instance: &str, generation: u64, mux: bool) {
    let mut w = mock_welcome(instance, generation, mux);
    w.proto = [1, 9];
    for feat in [
        "take_if_vacant",
        "release",
        "transient_take",
        "lease_recall",
        "viewport",
        "sync",
        "owner_meta",
        "writer_meta",
    ] {
        w.features.push(feat.into());
    }
    sock.write_all(&frame::encode_json(ty::WELCOME, 0, &w))
        .unwrap();
}

/// Real scratch `g3d-termd` 1.9 end-to-end test: exercises `Sessions::{take, take_sync, release,
/// viewport, sync_input, owner, last_writer}` and `News::{Owner, Writer, Role, TakeRefused}`.
#[test]
fn protocol_1_9_live_sessions_owner_writer_take_release_viewport_and_sync() {
    let Ok(bin) = termd_client::find_termd() else {
        return;
    };
    let scratch = ScratchDir::new("p19-live");
    let target = Target::namespace_in(&scratch.0, "p19");
    let wake_a = Arc::new(WakeSignal::default());
    let mut opts_a = HubOptions {
        client_name: "wall-a".into(),
        ..HubOptions::default()
    };
    opts_a.connect.termd_bin = Some(bin.clone());
    let mut sess_a = Sessions::open_with(&target, opts_a, wake_a.waker()).unwrap();
    if !sess_a.hub().welcome().has_feature("transient_take") {
        let _ = sess_a.hub().stop();
        return;
    }

    let (tid, cols, rows) = sess_a
        .spawn(
            Some(vec!["/bin/sh".into(), "-c".into(), "cat".into()]),
            100,
            30,
        )
        .unwrap();
    assert_eq!((cols, rows), (100, 30));

    let wake_b = Arc::new(WakeSignal::default());
    let mut opts_b = HubOptions {
        client_name: "viewer-b".into(),
        ..HubOptions::default()
    };
    opts_b.connect.termd_bin = Some(bin);
    // Attach viewer B as extra namespace ("peer") so it subscribes as `Role::Attach` + `Flow::Lossy`.
    let mut sess_b = Sessions::open_targets_with(
        &Target::namespace_in(&scratch.0, "p19-side"),
        &[("peer".into(), target.clone())],
        opts_b,
        wake_b.waker(),
    )
    .unwrap();
    let wid = format!("peer/{tid}");
    sess_b.adopt(&wid).unwrap();
    assert_eq!(sess_b.role(&wid), Some(Role::Attach));

    // Viewer B observes wall-a via `News::Owner` and `Sessions::owner`.
    let mut saw_owner_a = false;
    assert!(wake_b.wait_until(Duration::from_secs(5), || {
        let (_, news) = sess_b.pump();
        for n in news {
            if let News::Owner { id, owner: Some(o) } = n {
                if id == wid && o.client == "wall-a" && !o.transient {
                    saw_owner_a = true;
                }
            }
        }
        saw_owner_a && sess_b.owner(&wid).is_some_and(|o| o.client == "wall-a")
    }));

    // Async `take { if_vacant: true }` refuses with `News::TakeRefused { code: "owned", owner: wall-a }`.
    sess_b.take(
        &wid,
        TakeOptions {
            size: Some((50, 20)),
            if_vacant: true,
            transient: true,
            ..TakeOptions::default()
        },
    );
    let mut saw_refused = false;
    assert!(wake_b.wait_until(Duration::from_secs(5), || {
        let (_, news) = sess_b.pump();
        for n in news {
            if let News::TakeRefused {
                id,
                code: c,
                owner: Some(o),
                ..
            } = n
            {
                if id == wid && c == code::OWNED && o.client == "wall-a" {
                    saw_refused = true;
                }
            }
        }
        saw_refused
    }));
    assert_eq!(sess_b.role(&wid), Some(Role::Attach));

    // Transient `take_sync` promotes viewer B, stores cached lease, and resizes PTY to 50x20.
    let taken = sess_b
        .take_sync(
            &wid,
            &TakeOptions {
                size: Some((50, 20)),
                transient: true,
                ..TakeOptions::default()
            },
        )
        .unwrap();
    assert_eq!(taken.role, Role::Own);
    assert!(sess_b.is_transient_owner(&wid));
    assert!(sess_b.cached_lease(&wid).is_some());

    // Advisory viewport + interactive input + sync barrier -> wall-a hears `News::Owner` + `News::Writer`.
    sess_b.viewport(&wid, 64, 22);
    sess_b.paste(&wid, "hello\n");
    let _ = sess_b.sync_input(&wid).unwrap();

    let mut saw_owner_b = false;
    let mut saw_writer_b = false;
    assert!(wake_a.wait_until(Duration::from_secs(5), || {
        let (_, news) = sess_a.pump();
        for n in news {
            match n {
                News::Owner { id, owner: Some(o) }
                    if id == tid && o.client == "viewer-b" && o.transient =>
                {
                    saw_owner_b = true;
                }
                News::Writer {
                    id,
                    writer: Some(w),
                } if id == tid && w.client == "viewer-b" => {
                    saw_writer_b = true;
                }
                _ => {}
            }
        }
        saw_owner_b && saw_writer_b
    }));
    assert_eq!(
        sess_a.last_writer(&tid).map(|w| w.client.as_str()),
        Some("viewer-b")
    );

    // Explicit `release` demotes viewer B, clears cached lease, and reinstates wall-a at 100x30.
    sess_b.release(&wid, None);
    assert!(wake_b.wait_until(Duration::from_secs(5), || {
        sess_b.pump();
        sess_b.role(&wid) == Some(Role::Attach) && sess_b.cached_lease(&wid).is_none()
    }));
    assert!(wake_a.wait_until(Duration::from_secs(5), || {
        sess_a.pump();
        sess_a.role(&tid) == Some(Role::Own)
            && sess_a
                .screen(&tid)
                .is_some_and(|s| (s.cols, s.rows) == (100, 30))
    }));

    let _ = sess_a.hub().stop();
    let _ = sess_b.hub().stop();
}

/// Live-to-live `EVENT link { state: "live", generation: N+1 }` updates `PanelConnState::Live.generation`,
/// emits `News::ConnState`, and invalidates any cached transient lease token from generation `N`.
#[test]
fn live_to_live_generation_bump_updates_conn_state_and_invalidates_cached_lease() {
    let scratch = ScratchDir::new("gen-bump");
    let primary_sock = scratch.socket("primary.sock");
    let mux_sock = scratch.socket("mux.sock");
    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock.clone());

    let mux_listener = UnixListener::bind(&mux_sock).unwrap();
    let (upgrade_tx, upgrade_rx) = mpsc::channel::<()>();
    let mux_server = thread::spawn(move || {
        let (mut s, _) = mux_listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        send_welcome_1_9(&mut s, "mux-19", 1, true);

        while let Some(req_f) = read_frame(&mut s, &mut dec) {
            let v: serde_json::Value = serde_json::from_slice(&req_f.payload).unwrap();
            let req = v["req"].as_u64().unwrap();
            match v["op"].as_str() {
                Some("subscribe") => {
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({
                            "handle": 11, "role": "attach", "seq": 1, "cols": 100, "rows": 30,
                            "instance": "inst-remote", "generation": 2
                        }),
                    );
                    send_link(
                        &mut s,
                        11,
                        serde_json::json!({
                            "ev": "link", "state": "live", "host": "peer-a",
                            "ns": "rs-wall", "terminal": "t1",
                            "instance": "inst-remote", "generation": 2
                        }),
                    );
                    send_repaint(&mut s, 11, 100, 30, b"GEN-2");
                }
                Some("take") => {
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({
                            "role": "own", "cols": 50, "rows": 20,
                            "transient": true, "generation": 2, "lease": "lease-gen-2"
                        }),
                    );
                    send_link(
                        &mut s,
                        11,
                        serde_json::json!({
                            "ev": "owner",
                            "owner": {"conn": 9, "client": "wall-local", "transient": true}
                        }),
                    );
                    // Wait for test signal, then push live-to-live upgrade: gen 2 -> gen 3!
                    if upgrade_rx.recv_timeout(Duration::from_secs(5)).is_ok() {
                        send_link(
                            &mut s,
                            11,
                            serde_json::json!({
                                "ev": "link", "state": "live", "host": "peer-a",
                                "ns": "rs-wall", "terminal": "t1",
                                "instance": "inst-remote", "generation": 3
                            }),
                        );
                        send_link(
                            &mut s,
                            11,
                            serde_json::json!({
                                "ev": "role", "role": "attach", "reason": "upgrade"
                            }),
                        );
                        send_link(
                            &mut s,
                            11,
                            serde_json::json!({"ev": "owner", "owner": null}),
                        );
                        send_repaint(&mut s, 11, 100, 30, b"GEN-3-UPGRADED");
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
    sessions.connect_remote_socket(mux_sock).unwrap();

    let rid = "peer-a/rs-wall/t1";
    assert_eq!(
        sessions.attach_remote(rid).unwrap(),
        RemoteAttachOutcome::Pending
    );
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .conn_state(rid)
            .is_some_and(|s| matches!(s, PanelConnState::Live { generation: 2, .. }))
    }));

    // Take transient lease in generation 2.
    let taken = sessions
        .take_sync(
            rid,
            &TakeOptions {
                size: Some((50, 20)),
                transient: true,
                ..TakeOptions::default()
            },
        )
        .unwrap();
    assert_eq!(taken.lease.as_deref(), Some("lease-gen-2"));
    assert_eq!(
        sessions
            .cached_lease(rid)
            .map(|l| (l.generation, l.lease.as_str())),
        Some((2, "lease-gen-2"))
    );
    // Pump so `News::Owner(wall-local)` lands before triggering the upgrade cut.
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .owner(rid)
            .is_some_and(|o| o.client == "wall-local" && o.transient)
    }));

    // Trigger live-to-live upgrade to generation 3.
    upgrade_tx.send(()).unwrap();

    let mut saw_gen3_news = false;
    let mut saw_demote_role = false;
    let mut saw_vacant_owner = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            match n {
                News::ConnState {
                    id,
                    state: PanelConnState::Live { generation: 3, .. },
                } if id == rid => saw_gen3_news = true,
                News::Role {
                    id,
                    role: Role::Attach,
                    ..
                } if id == rid => saw_demote_role = true,
                News::Owner { id, owner: None } if id == rid => saw_vacant_owner = true,
                _ => {}
            }
        }
        saw_gen3_news
            && saw_demote_role
            && saw_vacant_owner
            && sessions
                .screen(rid)
                .is_some_and(|s| screen_text(s).contains("GEN-3-UPGRADED"))
    }));
    assert_eq!(
        sessions.cached_lease(rid),
        None,
        "live-to-live generation bump must drop cached transient lease"
    );
    assert!(!sessions.is_transient_owner(rid));

    drop(sessions);
    let _ = mux_server.join();
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

/// Across a `mux.sock` restart (new mux instance), `Sessions` recalls a cached transient lease
/// with `recall: true` when the remote terminal's `generation` is unchanged, and drops the lease
/// without recalling when `generation` incremented while down.
#[test]
fn remote_mux_bus_restart_recalls_same_gen_lease_and_drops_on_upgrade() {
    let scratch = ScratchDir::new("mux-recall");
    let primary_sock = scratch.socket("primary.sock");
    let mux_sock = scratch.socket("mux.sock");
    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock.clone());

    let mux_sock_srv = mux_sock.clone();
    let mux_listener1 = UnixListener::bind(&mux_sock).unwrap();
    let (drop1_tx, drop1_rx) = mpsc::channel::<()>();
    let (rebind2_tx, rebind2_rx) = mpsc::channel::<()>();
    let (drop2_tx, drop2_rx) = mpsc::channel::<()>();
    let (rebind3_tx, rebind3_rx) = mpsc::channel::<()>();
    let saw_recall_req = Arc::new(AtomicBool::new(false));
    let saw_gen3_take = Arc::new(AtomicBool::new(false));
    let saw_recall_srv = Arc::clone(&saw_recall_req);
    let saw_gen3_srv = Arc::clone(&saw_gen3_take);

    let mux_server = thread::spawn(move || {
        // Bus generation 1: attach + take transient lease "L-BUS" in remote gen 5, then stop bus.
        {
            let (mut s, _) = mux_listener1.accept().unwrap();
            let mut dec = FrameDecoder::default();
            let _ = read_frame(&mut s, &mut dec).unwrap();
            send_welcome_1_9(&mut s, "mux-run-1", 1, true);
            while let Some(f) = read_frame(&mut s, &mut dec) {
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                let req = v["req"].as_u64().unwrap();
                match v["op"].as_str() {
                    Some("subscribe") => {
                        send_reply(
                            &mut s,
                            req,
                            serde_json::json!({
                                "handle": 1, "role": "attach", "seq": 1, "cols": 100, "rows": 30,
                                "instance": "r-inst", "generation": 5
                            }),
                        );
                        send_repaint(&mut s, 1, 100, 30, b"RUN-1");
                    }
                    Some("take") => {
                        send_reply(
                            &mut s,
                            req,
                            serde_json::json!({
                                "role": "own", "cols": 48, "rows": 20,
                                "transient": true, "generation": 5, "lease": "L-BUS"
                            }),
                        );
                        let _ = drop1_rx.recv_timeout(Duration::from_secs(5));
                        break;
                    }
                    _ => send_reply(&mut s, req, serde_json::json!({})),
                }
            }
            drop(s);
            drop(mux_listener1);
            let _ = fs::remove_file(&mux_sock_srv);
        }

        // Wait until the wall has observed bus-down, then bind Bus #2 (same remote generation 5).
        rebind2_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        {
            let mux_listener2 = UnixListener::bind(&mux_sock_srv).unwrap();
            let (mut s, _) = mux_listener2.accept().unwrap();
            let mut dec = FrameDecoder::default();
            let _ = read_frame(&mut s, &mut dec).unwrap();
            send_welcome_1_9(&mut s, "mux-run-2", 1, true);
            while let Some(f) = read_frame(&mut s, &mut dec) {
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                let req = v["req"].as_u64().unwrap();
                match v["op"].as_str() {
                    Some("subscribe") => {
                        send_reply(
                            &mut s,
                            req,
                            serde_json::json!({
                                "handle": 2, "role": "attach", "seq": 2, "cols": 100, "rows": 30,
                                "instance": "r-inst", "generation": 5
                            }),
                        );
                        send_repaint(&mut s, 2, 100, 30, b"RUN-2");
                    }
                    Some("take") => {
                        if v["recall"] == true
                            && v["transient"] == true
                            && v["if_vacant"] == true
                            && v["lease"] == "L-BUS"
                        {
                            saw_recall_srv.store(true, Ordering::Release);
                        }
                        send_reply(
                            &mut s,
                            req,
                            serde_json::json!({
                                "role": "own", "cols": 48, "rows": 20,
                                "transient": true, "generation": 5, "lease": "L-BUS"
                            }),
                        );
                        let _ = drop2_rx.recv_timeout(Duration::from_secs(5));
                        break;
                    }
                    _ => send_reply(&mut s, req, serde_json::json!({})),
                }
            }
            drop(s);
            drop(mux_listener2);
            let _ = fs::remove_file(&mux_sock_srv);
        }

        // Wait until the wall has observed bus-down again, then bind Bus #3 (remote upgraded to gen 6).
        rebind3_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        {
            let mux_listener3 = UnixListener::bind(&mux_sock_srv).unwrap();
            let (mut s, _) = mux_listener3.accept().unwrap();
            let mut dec = FrameDecoder::default();
            let _ = read_frame(&mut s, &mut dec).unwrap();
            send_welcome_1_9(&mut s, "mux-run-3", 1, true);
            while let Some(f) = read_frame(&mut s, &mut dec) {
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                let req = v["req"].as_u64().unwrap();
                match v["op"].as_str() {
                    Some("subscribe") => {
                        send_reply(
                            &mut s,
                            req,
                            serde_json::json!({
                                "handle": 3, "role": "attach", "seq": 3, "cols": 100, "rows": 30,
                                "instance": "r-inst", "generation": 6
                            }),
                        );
                        send_repaint(&mut s, 3, 100, 30, b"RUN-3-GEN6");
                    }
                    Some("take") => {
                        saw_gen3_srv.store(true, Ordering::Release);
                        send_reply(&mut s, req, serde_json::json!({"role": "own"}));
                    }
                    _ => send_reply(&mut s, req, serde_json::json!({})),
                }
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
    sessions.connect_remote_socket(mux_sock).unwrap();

    let rid = "peer-a/rs-wall/t1";
    sessions.attach_remote(rid).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen(rid)
            .is_some_and(|s| screen_text(s).contains("RUN-1"))
    }));

    sessions
        .take_sync(
            rid,
            &TakeOptions {
                size: Some((48, 20)),
                transient: true,
                ..TakeOptions::default()
            },
        )
        .unwrap();
    assert_eq!(sessions.role(rid), Some(Role::Own));

    // Stop bus #1 -> wait for BusDropped -> start bus #2 (same remote gen 5) -> automatic recall!
    drop1_tx.send(()).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        matches!(
            sessions.conn_state(rid),
            Some(PanelConnState::Reconnecting {
                reason: ReconnectReason::BusDropped,
                ..
            })
        )
    }));
    rebind2_tx.send(()).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        saw_recall_req.load(Ordering::Acquire)
            && sessions.role(rid) == Some(Role::Own)
            && sessions.is_transient_owner(rid)
            && sessions
                .screen(rid)
                .is_some_and(|s| screen_text(s).contains("RUN-2"))
    }));

    // Stop bus #2 -> wait for BusDropped -> start bus #3 (upgraded remote gen 6) -> lease dropped!
    drop2_tx.send(()).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        matches!(
            sessions.conn_state(rid),
            Some(PanelConnState::Reconnecting {
                reason: ReconnectReason::BusDropped,
                ..
            })
        )
    }));
    rebind3_tx.send(()).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .conn_state(rid)
            .is_some_and(|s| matches!(s, PanelConnState::Live { generation: 6, .. }))
            && sessions
                .screen(rid)
                .is_some_and(|s| screen_text(s).contains("RUN-3-GEN6"))
    }));
    // Confirm a sync viewport round-trip settles with no `take` ever sent on gen 6.
    sessions.viewport_sync(rid, 80, 24).unwrap();
    assert!(!saw_gen3_take.load(Ordering::Acquire));
    assert_eq!(sessions.role(rid), Some(Role::Attach));
    assert_eq!(sessions.cached_lease(rid), None);

    drop(sessions);
    let _ = mux_server.join();
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

/// `panel_hidden` keeps durable `Role::Own` untouched while suppressing VT parsing/publishes during
/// output bursts; `panel_shown` requests a fresh `REPAINT` and renders up-to-date text; hiding a
/// transient owner releases its transient lease immediately (zero timers).
#[test]
fn panel_hidden_pauses_output_keeps_durable_own_releases_transient_and_panel_shown_repaints() {
    let scratch = ScratchDir::new("panel-vis");
    let sock = scratch.socket("primary.sock");
    let listener = UnixListener::bind(&sock).unwrap();

    let (flood_tx, flood_rx) = mpsc::channel::<()>();
    let durable_released = Arc::new(AtomicBool::new(false));
    let transient_released = Arc::new(AtomicBool::new(false));
    let repaint_count = Arc::new(AtomicUsize::new(0));
    let durable_released_srv = Arc::clone(&durable_released);
    let transient_released_srv = Arc::clone(&transient_released);
    let repaint_count_srv = Arc::clone(&repaint_count);

    let server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        send_welcome_1_9(&mut s, "inst-vis", 1, false);

        while let Some(f) = read_frame(&mut s, &mut dec) {
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap();
            match v["op"].as_str() {
                Some("status_follow") => {
                    send_reply(&mut s, req, serde_json::json!({"interval_ms": 500}));
                }
                Some("subscribe") => {
                    let id = v["id"].as_str().unwrap_or("");
                    if id == "t-dur" {
                        send_reply(
                            &mut s,
                            req,
                            serde_json::json!({
                                "handle": 1, "role": "own", "seq": 1, "cols": 80, "rows": 24
                            }),
                        );
                        send_repaint(&mut s, 1, 80, 24, b"DURABLE-INITIAL");
                    } else {
                        send_reply(
                            &mut s,
                            req,
                            serde_json::json!({
                                "handle": 2, "role": "own", "seq": 1, "cols": 50, "rows": 20,
                                "transient": true, "generation": 1, "lease": "L-TRAN"
                            }),
                        );
                        send_repaint(&mut s, 2, 50, 20, b"TRANSIENT-INITIAL");
                    }
                }
                Some("ping") => {
                    send_reply(&mut s, req, serde_json::json!({}));
                    if flood_rx.try_recv().is_ok() {
                        // Flood output on hidden durable handle 1, followed by a title marker so
                        // the test knows the worker processed the entire burst deterministically.
                        for i in 0..8u64 {
                            s.write_all(&frame::encode_output(
                                1,
                                10 + i * 16,
                                b"HIDDEN-FLOOD-ROW\r\n",
                            ))
                            .unwrap();
                        }
                        send_link(
                            &mut s,
                            1,
                            serde_json::json!({"ev": "title", "title": "FLOOD-DRAINED"}),
                        );
                    }
                }
                Some("repaint") => {
                    let h = v["handle"].as_u64().unwrap() as u32;
                    send_reply(&mut s, req, serde_json::json!({}));
                    if h == 1 {
                        repaint_count_srv.fetch_add(1, Ordering::AcqRel);
                        send_repaint(&mut s, 1, 80, 24, b"AFTER-SHOW-REPAINT");
                    }
                }
                Some("release") => {
                    let h = v["handle"].as_u64().unwrap() as u32;
                    if h == 1 {
                        durable_released_srv.store(true, Ordering::Release);
                    } else if h == 2 {
                        transient_released_srv.store(true, Ordering::Release);
                    }
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({"role": "attach", "cols": 80, "rows": 24}),
                    );
                }
                _ => send_reply(&mut s, req, serde_json::json!({})),
            }
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let mut sessions =
        Sessions::open_with(&Target::socket(&sock), HubOptions::default(), wake.waker()).unwrap();
    sessions.adopt("t-dur").unwrap();
    // Adopt a transient session via hub directly to test transient hide release cleanly.
    let mut tran_sess = sessions
        .hub()
        .attach_with_options(&Subscribe {
            transient: Some(true),
            ..Subscribe::raw("t-tran", Role::Own)
        })
        .unwrap();

    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        tran_sess.pump();
        sessions
            .screen("t-dur")
            .is_some_and(|s| screen_text(s).contains("DURABLE-INITIAL"))
            && screen_text(tran_sess.screen()).contains("TRANSIENT-INITIAL")
    }));
    assert_eq!(sessions.role("t-dur"), Some(Role::Own));
    assert!(tran_sess.is_transient_owner());

    // 1. Hide durable panel: keeps Role::Own untouched; output flood while hidden produces zero
    //    screen changes on `front_screen` (only metadata title confirms worker drained the burst).
    let screen_gen_before = sessions.screen("t-dur").unwrap().generation;
    sessions.panel_hidden("t-dur");
    assert_eq!(sessions.is_panel_visible("t-dur"), Some(false));

    flood_tx.send(()).unwrap();
    sessions.hub().client().ping().unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        news.iter().any(
            |n| matches!(n, News::Title { id, title } if id == "t-dur" && title == "FLOOD-DRAINED"),
        )
    }));
    assert!(!durable_released.load(Ordering::Acquire));
    assert_eq!(sessions.role("t-dur"), Some(Role::Own));
    assert_eq!(
        sessions.screen("t-dur").unwrap().generation,
        screen_gen_before,
        "hidden durable panel must not publish screen fills during output flood"
    );
    assert!(
        !screen_text(sessions.screen("t-dur").unwrap()).contains("HIDDEN-FLOOD-ROW"),
        "hidden durable panel must skip VT parsing while hidden"
    );

    // 2. Show durable panel: triggers fresh REPAINT and lands post-hidden screen atomically.
    sessions.panel_shown("t-dur");
    assert_eq!(sessions.is_panel_visible("t-dur"), Some(true));
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        repaint_count.load(Ordering::Acquire) >= 1
            && sessions
                .screen("t-dur")
                .is_some_and(|s| screen_text(s).contains("AFTER-SHOW-REPAINT"))
    }));

    // 3. Hide transient lessee: releases ownership immediately (zero timers) and demotes to Attach.
    tran_sess.set_visible(false);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        tran_sess.pump();
        transient_released.load(Ordering::Acquire)
            && tran_sess.role() == Role::Attach
            && !tran_sess.is_transient_owner()
    }));

    drop(tran_sess);
    drop(sessions);
    let _ = server.join();
}

/// On a 1.8 peer that rejects `viewport` with `code: "unsupported"`, `Sessions::viewport` ignores
/// the refusal cleanly with zero user notices and without disturbing the live session.
#[test]
fn viewport_unsupported_on_1_8_peer_is_ignored_silently() {
    let scratch = ScratchDir::new("vp-18");
    let sock = scratch.socket("primary.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let saw_vp = Arc::new(AtomicBool::new(false));
    let saw_vp_srv = Arc::clone(&saw_vp);

    let server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        send_welcome(&mut s, "inst-18", 1, false);
        while let Some(f) = read_frame(&mut s, &mut dec) {
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap();
            match v["op"].as_str() {
                Some("status_follow") => {
                    send_reply(&mut s, req, serde_json::json!({"interval_ms": 500}));
                }
                Some("subscribe") => {
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({"handle": 1, "role": "own", "seq": 1, "cols": 80, "rows": 24}),
                    );
                    send_repaint(&mut s, 1, 80, 24, b"PEER-1-8");
                }
                Some("viewport") => {
                    saw_vp_srv.store(true, Ordering::Release);
                    s.write_all(&frame::encode_json(
                        ty::REPLY,
                        0,
                        &serde_json::json!({
                            "req": req,
                            "ok": false,
                            "error": {"code": "unsupported", "message": "viewport unsupported on 1.8"}
                        }),
                    ))
                    .unwrap();
                }
                _ => send_reply(&mut s, req, serde_json::json!({})),
            }
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let mut sessions =
        Sessions::open_with(&Target::socket(&sock), HubOptions::default(), wake.waker()).unwrap();
    sessions.adopt("t1").unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen("t1")
            .is_some_and(|s| screen_text(s).contains("PEER-1-8"))
    }));

    sessions.viewport("t1", 60, 20);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        assert!(
            !news
                .iter()
                .any(|n| matches!(n, News::Notice { .. } | News::TakeRefused { .. })),
            "unsupported viewport on 1.8 must not emit user-facing notices: {news:?}"
        );
        saw_vp.load(Ordering::Acquire)
    }));
    // Sync viewport call still exposes the raw wire error directly to sync callers.
    let err = sessions.viewport_sync("t1", 60, 20).unwrap_err();
    assert!(err.is_code(code::UNSUPPORTED));

    drop(sessions);
    let _ = server.join();
}

/// Verifies alignment with `rmuxai` `acd2146` rounds 3–4 mux behavior:
/// 1. `release` sent while a remote handle is `Reconnecting` still reaches `mux.sock` (canceling
///    mux's stored `saved_lease`/`owed_attach` and demoting to `Attach` without `cols`/`rows`).
/// 2. A live `release` failing with a non-`not_owner` error (release-fail-close: mux emits
///    `EVENT role attach` + error reply) drops `cached_lease` and demotes to `Attach`.
/// 3. Refused `resize` (`too_large` and `not_owner`) emits `News::TakeRefused` (and demotes
///    `Role::Attach` on `not_owner`) so `wall-core` immediately clears pending resize asks.
#[test]
fn remote_mux_non_live_release_release_fail_close_and_resize_refusals() {
    let scratch = ScratchDir::new("mux-r4");
    let primary_sock = scratch.socket("primary.sock");
    let mux_sock = scratch.socket("mux.sock");
    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock.clone());

    let listener = UnixListener::bind(&mux_sock).unwrap();
    let saw_offline_release = Arc::new(AtomicBool::new(false));
    let saw_offline_release_srv = Arc::clone(&saw_offline_release);

    let mux_server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        send_welcome_1_9(&mut s, "mux-r4", 1, true);
        let mut take_count = 0u32;
        let mut release_count = 0u32;
        let mut resize_count = 0u32;
        while let Some(f) = read_frame(&mut s, &mut dec) {
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap();
            match v["op"].as_str() {
                Some("subscribe") => {
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({
                            "handle": 1, "role": "attach", "seq": 1, "cols": 100, "rows": 30,
                            "instance": "r4-inst", "generation": 1
                        }),
                    );
                    send_repaint(&mut s, 1, 100, 30, b"MUX-R4");
                }
                Some("take") => {
                    take_count += 1;
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({
                            "role": "own", "cols": 48, "rows": 20,
                            "transient": true, "generation": 1,
                            "lease": format!("L-{take_count}")
                        }),
                    );
                    if take_count == 1 {
                        // Drop handle to Reconnecting right after take #1 so the client tests
                        // non-live release against a Reconnecting handle.
                        s.write_all(&frame::encode_json(
                            ty::EVENT,
                            1,
                            &serde_json::json!({
                                "ev": "link", "state": "reconnecting",
                                "reason": "host_offline", "host": "peer-a",
                                "ns": "rs-wall", "terminal": "t1"
                            }),
                        ))
                        .unwrap();
                    }
                }
                Some("release") => {
                    release_count += 1;
                    if release_count == 1 {
                        // Non-live release reply omits cols/rows (`acd2146`).
                        saw_offline_release_srv.store(true, Ordering::Release);
                        send_reply(&mut s, req, serde_json::json!({"role": "attach"}));
                        // Bring handle back live with fresh REPAINT.
                        s.write_all(&frame::encode_json(
                            ty::EVENT,
                            1,
                            &serde_json::json!({
                                "ev": "link", "state": "live",
                                "host": "peer-a", "ns": "rs-wall", "terminal": "t1",
                                "instance": "r4-inst", "generation": 1
                            }),
                        ))
                        .unwrap();
                        send_repaint(&mut s, 1, 100, 30, b"BACK-LIVE");
                    } else {
                        // Round-4 release-fail-close: emits EVENT role attach AND error reply.
                        s.write_all(&frame::encode_json(
                            ty::EVENT,
                            1,
                            &serde_json::json!({"ev": "role", "role": "attach"}),
                        ))
                        .unwrap();
                        s.write_all(&frame::encode_json(
                            ty::REPLY,
                            0,
                            &serde_json::json!({
                                "req": req, "ok": false,
                                "error": {"code": "unavailable", "message": "release failed; reopened attach"}
                            }),
                        ))
                        .unwrap();
                    }
                }
                Some("resize") => {
                    resize_count += 1;
                    let (code_s, msg) = if resize_count == 1 {
                        ("too_large", "grid exceeds limit")
                    } else {
                        ("not_owner", "another viewer owns this terminal")
                    };
                    s.write_all(&frame::encode_json(
                        ty::REPLY,
                        0,
                        &serde_json::json!({
                            "req": req, "ok": false,
                            "error": {"code": code_s, "message": msg}
                        }),
                    ))
                    .unwrap();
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
    sessions.set_remote_mux_socket(mux_sock);
    let tid = "peer-a/rs-wall/t1";
    let _ = sessions.attach_remote(tid).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen(tid)
            .is_some_and(|s| screen_text(s).contains("MUX-R4"))
    }));

    // 1. Transient take #1 -> server immediately drops link to Reconnecting.
    sessions.take(
        tid,
        TakeOptions {
            size: Some((48, 20)),
            transient: true,
            ..TakeOptions::default()
        },
    );
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.role(tid) == Some(Role::Own)
            && sessions.cached_lease(tid).is_some()
            && matches!(
                sessions.conn_state(tid),
                Some(PanelConnState::Reconnecting { .. })
            )
    }));

    // Explicit release while Reconnecting MUST reach mux, demote to Attach, and clear cached_lease.
    sessions.release(tid, None);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        saw_offline_release.load(Ordering::Acquire)
            && sessions.role(tid) == Some(Role::Attach)
            && sessions.cached_lease(tid).is_none()
            && sessions
                .screen(tid)
                .is_some_and(|s| screen_text(s).contains("BACK-LIVE"))
    }));

    // 2. Transient take #2 while live, then release-fail-close (EVENT role attach + Err).
    sessions.take(
        tid,
        TakeOptions {
            size: Some((48, 20)),
            transient: true,
            ..TakeOptions::default()
        },
    );
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.role(tid) == Some(Role::Own) && sessions.cached_lease(tid).is_some()
    }));
    sessions.release(tid, None);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.role(tid) == Some(Role::Attach) && sessions.cached_lease(tid).is_none()
    }));

    // 3. Take #3, then refused resizes (`too_large`, then `not_owner`) emit News::TakeRefused
    //    and `not_owner` demotes role -> Attach and clears cached_lease.
    sessions.take(
        tid,
        TakeOptions {
            size: Some((48, 20)),
            transient: true,
            ..TakeOptions::default()
        },
    );
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.role(tid) == Some(Role::Own)
    }));

    sessions.resize(tid, 400, 200);
    let mut saw_too_large = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            if matches!(n, News::TakeRefused { ref code, .. } if code == termd_client::code::TOO_LARGE)
            {
                saw_too_large = true;
            }
        }
        saw_too_large
    }));
    assert_eq!(sessions.role(tid), Some(Role::Own));

    sessions.resize(tid, 90, 30);
    let mut saw_not_owner = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            if matches!(n, News::TakeRefused { ref code, .. } if code == termd_client::code::NOT_OWNER)
            {
                saw_not_owner = true;
            }
        }
        saw_not_owner
            && sessions.role(tid) == Some(Role::Attach)
            && sessions.cached_lease(tid).is_none()
    }));

    drop(sessions);
    let _ = mux_server.join();
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

#[test]
fn mux_panel_hidden_then_shown_uses_repaint_op_and_ignores_unavailable() {
    use std::sync::atomic::AtomicUsize;

    let scratch = ScratchDir::new("muxrep");
    let primary_sock = scratch.socket("primary.sock");
    let mux_sock = scratch.socket("mux.sock");
    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock.clone());
    let listener = UnixListener::bind(&mux_sock).unwrap();

    let sub_count = Arc::new(AtomicUsize::new(0));
    let sub_count_srv = Arc::clone(&sub_count);
    let repaint_calls = Arc::new(AtomicUsize::new(0));
    let repaint_calls_srv = Arc::clone(&repaint_calls);
    let (step_tx, step_rx) = mpsc::channel::<&'static str>();

    let mux_server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        // Matches real rmuxai mux (t141): supports per-handle `op: "repaint"` without adding a
        // separate `"repaint"` token to WELCOME.features.
        send_welcome_with_features(&mut s, "mux-repaint-ok", 1, &["mux", "take", "release"]);
        let mut handle = 0u32;
        while let Some(f) = read_frame(&mut s, &mut dec) {
            if f.ty != ty::REQUEST {
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap_or(0);
            match v["op"].as_str() {
                Some("subscribe") => {
                    let sub_n = sub_count_srv.fetch_add(1, Ordering::AcqRel) + 1;
                    handle = 11;
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({
                            "handle": handle, "role": "attach", "seq": 1,
                            "cols": 80, "rows": 24, "generation": 1
                        }),
                    );
                    send_link(
                        &mut s,
                        handle,
                        serde_json::json!({
                            "ev": "link", "state": "live", "host": "peer-a",
                            "ns": "rs-wall", "terminal": "t1", "generation": 1
                        }),
                    );
                    send_repaint(&mut s, handle, 80, 24, b"INIT-VISIBLE");
                    if sub_n == 1 && step_rx.recv().ok() == Some("send_hidden_1") {
                        s.write_all(&frame::encode_output(
                            handle,
                            2,
                            b"\r\nDROPPED-WHILE-HIDDEN",
                        ))
                        .unwrap();
                        s.write_all(&frame::encode_json(
                            ty::EVENT,
                            handle,
                            &serde_json::json!({"ev": "title", "title": "HIDDEN-1-DONE"}),
                        ))
                        .unwrap();
                    }
                }
                Some("repaint") => {
                    let n = repaint_calls_srv.fetch_add(1, Ordering::AcqRel) + 1;
                    if n == 1 {
                        send_reply(&mut s, req, serde_json::json!({}));
                        send_repaint(&mut s, handle, 96, 30, b"FRESH-MUX-REPAINT-96x30");
                        s.write_all(&frame::encode_output(handle, 3, b"\r\nPOST-SHOW-OK"))
                            .unwrap();
                        if step_rx.recv().ok() == Some("send_hidden_2") {
                            s.write_all(&frame::encode_output(
                                handle,
                                4,
                                b"\r\nHIDDEN-2-BEFORE-DROP",
                            ))
                            .unwrap();
                            s.write_all(&frame::encode_json(
                                ty::EVENT,
                                handle,
                                &serde_json::json!({"ev": "title", "title": "HIDDEN-2-DONE"}),
                            ))
                            .unwrap();
                        }
                    } else {
                        // Second repaint races a non-live handle (`EVENT link reconnecting`
                        // precedes `REPLY unavailable` in wire order, matching `screen_mux`),
                        // followed immediately in the SAME write by `EVENT link live` + `REPAINT`:
                        // must NOT trigger a resubscribe or latch `repaint_unsupported` even if
                        // the reader thread flips `link_live` back to `true` before the IO worker
                        // wakes up.
                        let mut burst = frame::encode_json(
                            ty::EVENT,
                            handle,
                            &serde_json::json!({
                                "ev": "link", "state": "reconnecting", "reason": "host_offline",
                                "host": "peer-a", "ns": "rs-wall", "terminal": "t1"
                            }),
                        );
                        burst.extend_from_slice(&frame::encode_json(
                            ty::REPLY,
                            0,
                            &serde_json::json!({
                                "req": req, "ok": false,
                                "error": {"code": "unavailable", "message": "terminal handle is not live"}
                            }),
                        ));
                        burst.extend_from_slice(&frame::encode_json(
                            ty::EVENT,
                            handle,
                            &serde_json::json!({
                                "ev": "link", "state": "live", "host": "peer-a",
                                "ns": "rs-wall", "terminal": "t1", "generation": 1
                            }),
                        ));
                        burst.extend_from_slice(&frame::encode_repaint(
                            handle,
                            RepaintHead {
                                seq: 5,
                                cols: 96,
                                rows: 30,
                                flags: 0,
                            },
                            b"RECOVERED-AFTER-UNAVAILABLE",
                        ));
                        s.write_all(&burst).unwrap();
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
    sessions.set_remote_mux_socket(mux_sock);
    let tid = "peer-a/rs-wall/t1";
    let _ = sessions.attach_remote(tid).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen(tid)
            .is_some_and(|s| screen_text(s).contains("INIT-VISIBLE"))
    }));

    // 1. Hide -> output is skipped while hidden -> show sends `op: "repaint"` -> fresh REPAINT
    //    and live output arrive with zero resubscribe.
    sessions.set_panel_visible(tid, false);
    step_tx.send("send_hidden_1").unwrap();
    let mut saw_t1 = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        if news.iter().any(
            |n| matches!(n, News::Title { id, title } if id == tid && title == "HIDDEN-1-DONE"),
        ) {
            saw_t1 = true;
        }
        saw_t1
    }));
    sessions.set_panel_visible(tid, true);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.screen(tid).is_some_and(|s| {
            let txt = screen_text(s);
            s.cols == 96
                && s.rows == 30
                && txt.contains("FRESH-MUX-REPAINT-96x30")
                && txt.contains("POST-SHOW-OK")
        })
    }));
    assert_eq!(repaint_calls.load(Ordering::Acquire), 1);
    assert_eq!(sub_count.load(Ordering::Acquire), 1);

    // 2. Second hide/show where `op: "repaint"` returns `unavailable` (handle briefly non-live):
    //    recovers via `EVENT link live` + `REPAINT` with zero resubscribe.
    sessions.set_panel_visible(tid, false);
    step_tx.send("send_hidden_2").unwrap();
    let mut saw_t2 = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        if news.iter().any(
            |n| matches!(n, News::Title { id, title } if id == tid && title == "HIDDEN-2-DONE"),
        ) {
            saw_t2 = true;
        }
        saw_t2
    }));
    sessions.set_panel_visible(tid, true);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen(tid)
            .is_some_and(|s| screen_text(s).contains("RECOVERED-AFTER-UNAVAILABLE"))
    }));
    assert_eq!(repaint_calls.load(Ordering::Acquire), 2);
    assert_eq!(
        sub_count.load(Ordering::Acquire),
        1,
        "unavailable reply on non-live repaint must not trigger redundant resubscribe"
    );

    drop(sessions);
    drop(step_tx);
    let _ = mux_server.join();
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

#[test]
fn refused_repaint_on_panel_shown_recovers_via_resubscribe_and_unfreezes() {
    use std::sync::atomic::AtomicUsize;

    let scratch = ScratchDir::new("muxref");
    let primary_sock = scratch.socket("primary.sock");
    let mux_sock = scratch.socket("mux.sock");
    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock.clone());
    let listener = UnixListener::bind(&mux_sock).unwrap();

    let sub_count = Arc::new(AtomicUsize::new(0));
    let sub_count_srv = Arc::clone(&sub_count);
    let repaint_calls = Arc::new(AtomicUsize::new(0));
    let repaint_calls_srv = Arc::clone(&repaint_calls);
    let (step_tx, step_rx) = mpsc::channel::<&'static str>();

    let mux_server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        // Older mux or older serving host behind mux refuses `op: "repaint"` with `unsupported`.
        send_welcome_with_features(&mut s, "mux-refuse-repaint", 1, &["mux", "take", "release"]);
        while let Some(f) = read_frame(&mut s, &mut dec) {
            if f.ty != ty::REQUEST {
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap_or(0);
            match v["op"].as_str() {
                Some("subscribe") => {
                    let n = sub_count_srv.fetch_add(1, Ordering::AcqRel) + 1;
                    let active_handle = 20 + n as u32;
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({
                            "handle": active_handle, "role": "attach", "seq": n,
                            "cols": 80, "rows": 24, "generation": 1
                        }),
                    );
                    send_link(
                        &mut s,
                        active_handle,
                        serde_json::json!({
                            "ev": "link", "state": "live", "host": "peer-a",
                            "ns": "rs-wall", "terminal": "t1", "generation": 1
                        }),
                    );
                    let banner = if n == 1 {
                        b"FIRST-SUB".as_slice()
                    } else {
                        b"RESUB-FRESH-REPAINT".as_slice()
                    };
                    send_repaint(&mut s, active_handle, 80, 24, banner);
                    if n == 1 {
                        // Wait until test hides the panel, then push output + title marker.
                        if step_rx.recv().ok() == Some("send_hidden_1") {
                            s.write_all(&frame::encode_output(
                                active_handle,
                                2,
                                b"\r\nDROPPED-WHILE-HIDDEN",
                            ))
                            .unwrap();
                            s.write_all(&frame::encode_json(
                                ty::EVENT,
                                active_handle,
                                &serde_json::json!({"ev": "title", "title": "HIDDEN-1-SENT"}),
                            ))
                            .unwrap();
                        }
                    } else if n == 2 {
                        // After resubscribe recovery, send live output + test a second hide/show
                        // cycle where `repaint_unsupported` is now latched so no second `repaint`
                        // RPC is attempted.
                        s.write_all(&frame::encode_output(
                            active_handle,
                            3,
                            b"\r\nLIVE-AFTER-RESUB",
                        ))
                        .unwrap();
                        if step_rx.recv().ok() == Some("send_hidden_2") {
                            s.write_all(&frame::encode_output(
                                active_handle,
                                4,
                                b"\r\nSECOND-HIDE-KEPT-FEEDING",
                            ))
                            .unwrap();
                            s.write_all(&frame::encode_json(
                                ty::EVENT,
                                active_handle,
                                &serde_json::json!({"ev": "title", "title": "HIDDEN-2-SENT"}),
                            ))
                            .unwrap();
                        }
                    }
                }
                Some("repaint") => {
                    repaint_calls_srv.fetch_add(1, Ordering::AcqRel);
                    s.write_all(&frame::encode_json(
                        ty::REPLY,
                        0,
                        &serde_json::json!({
                            "req": req, "ok": false,
                            "error": {"code": "unsupported", "message": "unsupported op repaint"}
                        }),
                    ))
                    .unwrap();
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
    sessions.set_remote_mux_socket(mux_sock);
    let tid = "peer-a/rs-wall/t1";
    let _ = sessions.attach_remote(tid).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen(tid)
            .is_some_and(|s| screen_text(s).contains("FIRST-SUB"))
    }));

    // 1. Hide -> server sends output (skipped because peer advertised `"repaint"`) + title marker.
    sessions.set_panel_visible(tid, false);
    step_tx.send("send_hidden_1").unwrap();
    let mut saw_t1 = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        if news.iter().any(
            |n| matches!(n, News::Title { id, title } if id == tid && title == "HIDDEN-1-SENT"),
        ) {
            saw_t1 = true;
        }
        saw_t1
    }));

    // 2. Show -> `op: "repaint"` is refused -> `Sessions` resubscribes -> receives fresh REPAINT
    //    and unfreezes live output!
    sessions.set_panel_visible(tid, true);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.screen(tid).is_some_and(|s| {
            let txt = screen_text(s);
            txt.contains("RESUB-FRESH-REPAINT") && txt.contains("LIVE-AFTER-RESUB")
        })
    }));
    assert_eq!(sub_count.load(Ordering::Acquire), 2);
    assert_eq!(repaint_calls.load(Ordering::Acquire), 1);

    // 3. Second hide/show cycle: `repaint_unsupported` stayed latched across resubscribe, so the
    //    session keeps feeding `Vt` while hidden and makes zero extra `repaint` or `subscribe` RPCs.
    sessions.set_panel_visible(tid, false);
    step_tx.send("send_hidden_2").unwrap();
    let mut saw_t2 = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        if news.iter().any(
            |n| matches!(n, News::Title { id, title } if id == tid && title == "HIDDEN-2-SENT"),
        ) {
            saw_t2 = true;
        }
        saw_t2
    }));
    sessions.set_panel_visible(tid, true);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen(tid)
            .is_some_and(|s| screen_text(s).contains("SECOND-HIDE-KEPT-FEEDING"))
    }));
    assert_eq!(sub_count.load(Ordering::Acquire), 2);
    assert_eq!(repaint_calls.load(Ordering::Acquire), 1);

    drop(sessions);
    let _ = mux_server.join();
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

#[test]
fn take_reply_raced_by_role_attach_never_clobbers_session_meta() {
    let scratch = ScratchDir::new("takerace");
    let primary_sock = scratch.socket("primary.sock");
    let mux_sock = scratch.socket("mux.sock");
    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock.clone());
    let listener = UnixListener::bind(&mux_sock).unwrap();

    let mux_server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        send_welcome_with_features(&mut s, "mux-race", 1, &["mux", "take", "release"]);
        let mut handle = 0u32;
        let mut take_round = 0u64;
        while let Some(f) = read_frame(&mut s, &mut dec) {
            if f.ty != ty::REQUEST {
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap_or(0);
            match v["op"].as_str() {
                Some("subscribe") => {
                    handle = 31;
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({
                            "handle": handle, "role": "attach", "seq": 1,
                            "cols": 80, "rows": 24, "generation": 1
                        }),
                    );
                    send_link(
                        &mut s,
                        handle,
                        serde_json::json!({
                            "ev": "link", "state": "live", "host": "peer-a",
                            "ns": "rs-wall", "terminal": "t1", "generation": 1
                        }),
                    );
                    send_repaint(&mut s, handle, 80, 24, b"RACE-READY");
                }
                Some("take") => {
                    take_round += 1;
                    // Write REPLY(take ok, transient, lease) and immediately-following
                    // EVENT role attach + EVENT owner in a single write burst so the client's
                    // reader thread delivers EVENT role attach right alongside the REPLY wake.
                    let mut burst = frame::encode_json(
                        ty::REPLY,
                        0,
                        &serde_json::json!({
                            "req": req, "ok": true, "role": "own",
                            "cols": 80, "rows": 24, "transient": true,
                            "generation": 1, "lease": format!("lease-race-{take_round}")
                        }),
                    );
                    burst.extend_from_slice(&frame::encode_json(
                        ty::EVENT,
                        handle,
                        &serde_json::json!({
                            "ev": "role", "role": "attach", "reason": "taken_by_other"
                        }),
                    ));
                    burst.extend_from_slice(&frame::encode_json(
                        ty::EVENT,
                        handle,
                        &serde_json::json!({
                            "ev": "owner",
                            "owner": {"conn": 99, "client": "g3d", "transient": false}
                        }),
                    ));
                    burst.extend_from_slice(&frame::encode_json(
                        ty::EVENT,
                        handle,
                        &serde_json::json!({
                            "ev": "title", "title": format!("ROUND-{take_round}")
                        }),
                    ));
                    s.write_all(&burst).unwrap();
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
    sessions.set_remote_mux_socket(mux_sock);
    let tid = "peer-a/rs-wall/t1";
    let _ = sessions.attach_remote(tid).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen(tid)
            .is_some_and(|s| screen_text(s).contains("RACE-READY"))
    }));

    // Run 10 rapid back-to-back rounds of async `take` raced by `EVENT role attach`:
    // final authoritative state after every round MUST be `Role::Attach` with NO cached lease.
    for round in 1..=10 {
        let marker = format!("ROUND-{round}");
        sessions.take(
            tid,
            TakeOptions {
                size: Some((80, 24)),
                transient: true,
                ..TakeOptions::default()
            },
        );
        let mut saw_marker = false;
        assert!(
            wake.wait_until(Duration::from_secs(5), || {
                let (_, news) = sessions.pump();
                if news.iter().any(
                    |n| matches!(n, News::Title { id, title } if id == tid && *title == marker),
                ) {
                    saw_marker = true;
                }
                saw_marker && sessions.role(tid) == Some(Role::Attach)
            }),
            "round {round} left stale role {:?} or cached lease {:?}",
            sessions.role(tid),
            sessions.cached_lease(tid),
        );
        assert_eq!(sessions.role(tid), Some(Role::Attach));
        assert!(
            sessions.cached_lease(tid).is_none(),
            "round {round} leaked stale cached_lease after EVENT role attach"
        );
    }

    drop(sessions);
    let _ = mux_server.join();
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

#[test]
fn cross_bus_restart_recall_handles_pending_live_and_skips_hidden_panel() {
    let scratch = ScratchDir::new("muxrec2");
    let primary_sock = scratch.socket("primary.sock");
    let mux_sock = scratch.socket("mux.sock");
    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock.clone());

    let recorded_gen2_takes = Arc::new(Mutex::new(Vec::<(String, Option<String>)>::new()));

    // Gen-1 mux: serves `t-vis` and `t-hid`, grants each a transient lease at generation 5.
    let listener1 = UnixListener::bind(&mux_sock).unwrap();
    let (drop1_tx, drop1_rx) = mpsc::channel::<()>();
    let mux1 = thread::spawn(move || {
        let (mut s, _) = listener1.accept().unwrap();
        let _ = s.set_read_timeout(Some(Duration::from_millis(25)));
        let mut dec = FrameDecoder::default();
        let mut buf = [0u8; 4096];
        let mut got_hello = false;
        let mut handles: std::collections::HashMap<u32, String> = std::collections::HashMap::new();
        let mut next_h = 40u32;
        loop {
            if drop1_rx.try_recv().is_ok() {
                return;
            }
            match s.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => dec.feed(&buf[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(_) => return,
            }
            while let Some(f) = dec.next_frame().unwrap() {
                if !got_hello {
                    got_hello = true;
                    send_welcome_with_features(
                        &mut s,
                        "mux-rec-1",
                        1,
                        &["mux", "take", "release", "lease_recall"],
                    );
                    continue;
                }
                if f.ty != ty::REQUEST {
                    continue;
                }
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                let req = v["req"].as_u64().unwrap_or(0);
                match v["op"].as_str() {
                    Some("subscribe") => {
                        let id = v["id"].as_str().unwrap().to_owned();
                        next_h += 1;
                        handles.insert(next_h, id.clone());
                        send_reply(
                            &mut s,
                            req,
                            serde_json::json!({
                                "handle": next_h, "role": "attach", "seq": 1,
                                "cols": 80, "rows": 24, "generation": 5
                            }),
                        );
                        send_link(
                            &mut s,
                            next_h,
                            serde_json::json!({
                                "ev": "link", "state": "live", "host": "peer-a",
                                "ns": "rs-wall", "terminal": id.rsplit('/').next().unwrap(),
                                "generation": 5
                            }),
                        );
                        send_repaint(&mut s, next_h, 80, 24, format!("GEN1:{id}").as_bytes());
                    }
                    Some("take") => {
                        let h = v["handle"].as_u64().unwrap_or(0) as u32;
                        let id = handles.get(&h).cloned().unwrap_or_default();
                        let lease = format!("lease-{id}");
                        send_reply(
                            &mut s,
                            req,
                            serde_json::json!({
                                "role": "own", "cols": 64, "rows": 20, "transient": true,
                                "generation": 5, "lease": lease
                            }),
                        );
                    }
                    _ => send_reply(&mut s, req, serde_json::json!({})),
                }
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
    sessions.set_remote_mux_socket(mux_sock.clone());
    let tid_vis = "peer-a/rs-wall/t-vis";
    let tid_hid = "peer-a/rs-wall/t-hid";
    let _ = sessions.attach_remote(tid_vis).unwrap();
    let _ = sessions.attach_remote(tid_hid).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen(tid_vis)
            .is_some_and(|s| screen_text(s).contains("GEN1:peer-a/rs-wall/t-vis"))
            && sessions
                .screen(tid_hid)
                .is_some_and(|s| screen_text(s).contains("GEN1:peer-a/rs-wall/t-hid"))
    }));

    // Acquire transient leases on both panels, then hide `t-hid`.
    for tid in [tid_vis, tid_hid] {
        sessions.take(
            tid,
            TakeOptions {
                size: Some((64, 20)),
                transient: true,
                ..TakeOptions::default()
            },
        );
    }
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.cached_lease(tid_vis).is_some() && sessions.cached_lease(tid_hid).is_some()
    }));
    sessions.set_panel_visible(tid_hid, false);

    // Simulate bus restart: drop gen-1 mux and unlink `mux.sock`.
    let _ = drop1_tx.send(());
    let _ = fs::remove_file(&mux_sock);
    let _ = mux1.join();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        matches!(
            sessions.conn_state(tid_vis),
            Some(PanelConnState::Reconnecting {
                reason: ReconnectReason::BusDropped,
                ..
            })
        ) && matches!(
            sessions.conn_state(tid_hid),
            Some(PanelConnState::Reconnecting {
                reason: ReconnectReason::BusDropped,
                ..
            })
        )
    }));

    // Gen-2 mux: `t-vis` accepts offline (`Reconnecting`) + `EVENT link live (gen=5)` BEFORE its
    // `REPAINT` arrives (so `arm_lease_recall` runs while `t-vis` is in `pending_live`!); once
    // `REPAINT` lands and promotes `pending_live -> Live`, `t-vis` dispatches its recall `take`.
    // Meanwhile `t-hid` gets `EVENT link live` + `REPAINT` immediately and MUST NOT recall.
    let listener2 = UnixListener::bind(&mux_sock).unwrap();
    let takes_srv = Arc::clone(&recorded_gen2_takes);
    let (repaint_tx, repaint_rx) = mpsc::channel::<()>();
    let (drop2_tx, drop2_rx) = mpsc::channel::<()>();
    let mux2 = thread::spawn(move || {
        let (mut s, _) = listener2.accept().unwrap();
        let _ = s.set_read_timeout(Some(Duration::from_millis(25)));
        let mut dec = FrameDecoder::default();
        let mut buf = [0u8; 4096];
        let mut got_hello = false;
        let mut handles: std::collections::HashMap<u32, String> = std::collections::HashMap::new();
        let mut vis_h: Option<u32> = None;
        let mut next_h = 60u32;
        loop {
            if drop2_rx.try_recv().is_ok() {
                return;
            }
            if repaint_rx.try_recv().is_ok() {
                if let Some(h) = vis_h {
                    send_repaint(&mut s, h, 80, 24, b"GEN2-VIS-LIVE");
                }
            }
            match s.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => dec.feed(&buf[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(_) => return,
            }
            while let Some(f) = dec.next_frame().unwrap() {
                if !got_hello {
                    got_hello = true;
                    send_welcome_with_features(
                        &mut s,
                        "mux-rec-2",
                        1,
                        &["mux", "take", "release", "lease_recall"],
                    );
                    continue;
                }
                if f.ty != ty::REQUEST {
                    continue;
                }
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                let req = v["req"].as_u64().unwrap_or(0);
                match v["op"].as_str() {
                    Some("subscribe") => {
                        let id = v["id"].as_str().unwrap().to_owned();
                        next_h += 1;
                        handles.insert(next_h, id.clone());
                        if id == tid_vis {
                            vis_h = Some(next_h);
                            // Offline subscribe (no cols/rows) + `EVENT link live` without
                            // `REPAINT` yet so `t-vis` sits in `pending_live` when
                            // `arm_lease_recall` runs!
                            send_reply(
                                &mut s,
                                req,
                                serde_json::json!({
                                    "handle": next_h, "role": "attach", "seq": 0
                                }),
                            );
                            send_link(
                                &mut s,
                                next_h,
                                serde_json::json!({
                                    "ev": "link", "state": "live", "host": "peer-a",
                                    "ns": "rs-wall", "terminal": "t-vis", "generation": 5
                                }),
                            );
                        } else {
                            send_reply(
                                &mut s,
                                req,
                                serde_json::json!({
                                    "handle": next_h, "role": "attach", "seq": 1,
                                    "cols": 80, "rows": 24, "generation": 5
                                }),
                            );
                            send_link(
                                &mut s,
                                next_h,
                                serde_json::json!({
                                    "ev": "link", "state": "live", "host": "peer-a",
                                    "ns": "rs-wall", "terminal": "t-hid", "generation": 5
                                }),
                            );
                            // Hidden panel receives REPAINT immediately; still must never recall.
                            send_repaint(&mut s, next_h, 80, 24, b"GEN2-HIDDEN");
                            s.write_all(&frame::encode_json(
                                ty::EVENT,
                                next_h,
                                &serde_json::json!({"ev": "title", "title": "HID-GEN2-LIVE"}),
                            ))
                            .unwrap();
                        }
                    }
                    Some("take") => {
                        let h = v["handle"].as_u64().unwrap_or(0) as u32;
                        let id = handles.get(&h).cloned().unwrap_or_default();
                        let lease = v["lease"].as_str().map(str::to_owned);
                        takes_srv.lock().unwrap().push((id.clone(), lease.clone()));
                        send_reply(
                            &mut s,
                            req,
                            serde_json::json!({
                                "role": "own", "cols": 64, "rows": 20, "transient": true,
                                "generation": 5, "lease": lease.unwrap_or_else(|| "new".into())
                            }),
                        );
                        send_repaint(&mut s, h, 64, 20, b"GEN2-VIS-RECALLED");
                    }
                    _ => send_reply(&mut s, req, serde_json::json!({})),
                }
            }
        }
    });

    // Wait until `t-vis` has armed recall while still in `pending_live` (not yet `Live`) AND
    // `t-hid` is already `Live`, then release `t-vis`'s `REPAINT` to promote `pending_live -> Live`.
    let mut saw_hid_live = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        if news.iter().any(
            |n| matches!(n, News::Title { id, title } if id == tid_hid && title == "HID-GEN2-LIVE"),
        ) {
            saw_hid_live = true;
        }
        saw_hid_live
            && sessions.cached_lease(tid_vis).is_some()
            && !sessions
                .conn_state(tid_vis)
                .is_some_and(PanelConnState::is_live)
    }));
    let _ = repaint_tx.send(());

    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.role(tid_vis) == Some(Role::Own)
            && sessions
                .screen(tid_vis)
                .is_some_and(|s| screen_text(s).contains("GEN2-VIS-RECALLED"))
            && sessions
                .conn_state(tid_hid)
                .is_some_and(PanelConnState::is_live)
    }));

    // Verify ONLY `t-vis` sent a recall `take` (with its gen-1 lease) and `t-hid` skipped recall
    // and cleared its cached lease.
    let takes = recorded_gen2_takes.lock().unwrap().clone();
    assert_eq!(
        takes,
        vec![(tid_vis.to_owned(), Some(format!("lease-{tid_vis}")))],
        "expected recall ONLY for visible t-vis, never hidden t-hid"
    );
    assert_eq!(sessions.role(tid_hid), Some(Role::Attach));
    assert!(
        sessions.cached_lease(tid_hid).is_none(),
        "hidden panel must not retain a stale cached lease after bus restart"
    );

    let _ = drop2_tx.send(());
    drop(sessions);
    let _ = mux2.join();
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

#[test]
fn release_non_not_owner_wire_errors_clear_cached_lease_and_respect_transient_flag() {
    use std::sync::atomic::AtomicUsize;

    let scratch = ScratchDir::new("relerr");
    let sock = scratch.socket("primary.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let release_calls = Arc::new(AtomicUsize::new(0));
    let release_calls_srv = Arc::clone(&release_calls);

    let server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        send_welcome_with_features(
            &mut s,
            "inst-relerr",
            1,
            &[
                "raw",
                "take_if_vacant",
                "release",
                "transient_take",
                "lease_recall",
            ],
        );
        let mut take_seq = 0usize;
        while let Some(f) = read_frame(&mut s, &mut dec) {
            if f.ty != ty::REQUEST {
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap_or(0);
            match v["op"].as_str() {
                Some("subscribe") => {
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({
                            "handle": 11, "role": "attach", "seq": 1, "cols": 80, "rows": 24
                        }),
                    );
                    send_repaint(&mut s, 11, 80, 24, b"RELERR-INIT");
                }
                Some("take") => {
                    take_seq += 1;
                    let lease = format!("L-{take_seq}");
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({
                            "role": "own", "cols": 60, "rows": 20, "transient": true,
                            "generation": 1, "lease": lease
                        }),
                    );
                }
                Some("release") => {
                    let n = release_calls_srv.fetch_add(1, Ordering::AcqRel) + 1;
                    match n {
                        1 => {
                            // `too_large`: rejected without demoting -> must clear `cached_lease`
                            // while preserving `transient_own = true`.
                            s.write_all(&frame::encode_json(
                                ty::REPLY,
                                0,
                                &serde_json::json!({
                                    "req": req, "ok": false,
                                    "error": {"code": "too_large", "message": "restore too large"}
                                }),
                            ))
                            .unwrap();
                        }
                        2 => {
                            // `unsupported`: non-`too_large`/`busy` wire error -> must clear both
                            // `cached_lease` and `transient_own`.
                            s.write_all(&frame::encode_json(
                                ty::REPLY,
                                0,
                                &serde_json::json!({
                                    "req": req, "ok": false,
                                    "error": {"code": "unsupported", "message": "release unsupported"}
                                }),
                            ))
                            .unwrap();
                        }
                        _ => {
                            // Round-4 `release-fail-close`: `EVENT role attach` precedes
                            // `REPLY(release, err=unavailable)` in one burst -> must clear
                            // `cached_lease`/`transient_own` AND still apply `EVENT role attach`.
                            let mut burst = frame::encode_json(
                                ty::EVENT,
                                11,
                                &serde_json::json!({"ev": "role", "role": "attach"}),
                            );
                            burst.extend_from_slice(&frame::encode_json(
                                ty::REPLY,
                                0,
                                &serde_json::json!({
                                    "req": req, "ok": false,
                                    "error": {"code": "unavailable", "message": "restore failed"}
                                }),
                            ));
                            s.write_all(&burst).unwrap();
                        }
                    }
                }
                _ => send_reply(&mut s, req, serde_json::json!({})),
            }
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let hub = SessionHub::connect_with(&Target::socket(&sock), HubOptions::default(), wake.waker())
        .unwrap();
    let mut sess = hub
        .attach_with_options(&Subscribe::raw("t1", Role::Attach))
        .unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sess.pump();
        screen_text(sess.screen()).contains("RELERR-INIT")
    }));

    // 1. `too_large` via async `send_release`: clears `cached_lease`, preserves `transient_own`.
    sess.send_take(TakeOptions {
        size: Some((60, 20)),
        transient: true,
        ..TakeOptions::default()
    });
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sess.pump();
        sess.role() == Role::Own
            && sess.is_transient_owner()
            && sess.cached_lease().map(|l| l.lease.as_str()) == Some("L-1")
    }));
    sess.send_release(Some((200, 80)));
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sess.pump();
        release_calls.load(Ordering::Acquire) == 1 && sess.cached_lease().is_none()
    }));
    assert_eq!(sess.role(), Role::Own);
    assert!(
        sess.is_transient_owner(),
        "too_large release refusal must preserve transient_own so owner is not escalated"
    );

    // 2. `unsupported` via sync `release`: clears both `cached_lease` and `transient_own`.
    let _ = sess
        .take(&TakeOptions {
            size: Some((60, 20)),
            transient: true,
            ..TakeOptions::default()
        })
        .unwrap();
    assert_eq!(sess.cached_lease().map(|l| l.lease.as_str()), Some("L-2"));
    assert!(sess.is_transient_owner());
    let err = sess.release(None).unwrap_err();
    assert!(err.is_code(code::UNSUPPORTED));
    assert!(
        sess.cached_lease().is_none(),
        "non-not_owner wire error on release must clear cached_lease"
    );
    assert!(
        !sess.is_transient_owner(),
        "unsupported wire error on release must clear transient_own"
    );

    // 3. `EVENT role attach` followed by `REPLY(release, err=unavailable)`: must apply demotion
    //    even if `release` error runs before the worker drains `Event::Role`.
    let _ = sess
        .take(&TakeOptions {
            size: Some((60, 20)),
            transient: true,
            ..TakeOptions::default()
        })
        .unwrap();
    assert_eq!(sess.cached_lease().map(|l| l.lease.as_str()), Some("L-3"));
    let err = sess.release(None).unwrap_err();
    assert!(err.is_code(code::UNAVAILABLE));
    assert!(sess.cached_lease().is_none());
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sess.pump();
        sess.role() == Role::Attach && !sess.is_transient_owner() && sess.cached_lease().is_none()
    }));

    drop(sess);
    drop(hub);
    let _ = server.join();
}

#[test]
fn queued_older_role_attach_never_clobbers_newer_take_reply() {
    let scratch = ScratchDir::new("revrace");
    let sock = scratch.socket("primary.sock");
    let listener = UnixListener::bind(&sock).unwrap();

    let server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        send_welcome_with_features(
            &mut s,
            "inst-revrace",
            1,
            &["raw", "take_if_vacant", "release", "transient_take"],
        );
        let mut round = 0u64;
        let heavy_chunk = vec![b'X'; 8192];
        while let Some(f) = read_frame(&mut s, &mut dec) {
            if f.ty != ty::REQUEST {
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap_or(0);
            match v["op"].as_str() {
                Some("subscribe") => {
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({
                            "handle": 12, "role": "attach", "seq": 1, "cols": 80, "rows": 24
                        }),
                    );
                    send_repaint(&mut s, 12, 80, 24, b"REVRACE-INIT");
                }
                Some("take") => {
                    round += 1;
                    // Write heavy output + older `EVENT role attach` + newer `REPLY(take ok)` +
                    // FIFO title barrier in a single burst so the worker thread is still busy
                    // feeding output when `take` writes `Role::Own`, then drains the older
                    // `EVENT role attach` afterwards.
                    let mut burst = Vec::new();
                    for chunk_idx in 0..8u64 {
                        burst.extend_from_slice(&frame::encode_output(
                            12,
                            round * 100 + chunk_idx,
                            &heavy_chunk,
                        ));
                    }
                    burst.extend_from_slice(&frame::encode_json(
                        ty::EVENT,
                        12,
                        &serde_json::json!({"ev": "role", "role": "attach", "reason": "taken"}),
                    ));
                    burst.extend_from_slice(&frame::encode_json(
                        ty::REPLY,
                        0,
                        &serde_json::json!({
                            "req": req, "ok": true, "role": "own",
                            "cols": 60, "rows": 20, "transient": true,
                            "generation": 1, "lease": format!("L-REV-{round}")
                        }),
                    ));
                    burst.extend_from_slice(&frame::encode_json(
                        ty::EVENT,
                        12,
                        &serde_json::json!({"ev": "title", "title": format!("REV-DONE-{round}")}),
                    ));
                    s.write_all(&burst).unwrap();
                }
                _ => send_reply(&mut s, req, serde_json::json!({})),
            }
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let hub = SessionHub::connect_with(&Target::socket(&sock), HubOptions::default(), wake.waker())
        .unwrap();
    let mut sess = hub
        .attach_with_options(&Subscribe::raw("t1", Role::Attach))
        .unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sess.pump();
        screen_text(sess.screen()).contains("REVRACE-INIT")
    }));

    for round in 1..=6u64 {
        let opts = TakeOptions {
            size: Some((60, 20)),
            transient: true,
            ..TakeOptions::default()
        };
        if round % 2 == 1 {
            let reply = sess.take(&opts).unwrap();
            assert_eq!(reply.role, Role::Own);
        } else {
            sess.send_take(opts);
        }
        let marker = format!("REV-DONE-{round}");
        let expected_lease = format!("L-REV-{round}");
        assert!(wake.wait_until(Duration::from_secs(5), || {
            sess.pump();
            sess.osc_title() == marker
        }));
        // After the worker drained the older `EVENT role attach` AND the FIFO title barrier,
        // the newer `REPLY(take ok)` must still be intact.
        assert_eq!(
            sess.role(),
            Role::Own,
            "older queued Event::Role(Attach) clobbered newer take reply on round {round}"
        );
        assert!(sess.is_transient_owner());
        assert_eq!(
            sess.cached_lease().map(|l| l.lease.as_str()),
            Some(expected_lease.as_str())
        );
    }

    drop(sess);
    drop(hub);
    let _ = server.join();
}

#[test]
fn local_primary_refused_repaint_unsubscribes_first_and_never_feeds_pre_gap_vt() {
    use std::sync::atomic::AtomicUsize;

    let scratch = ScratchDir::new("locref");
    let sock = scratch.socket("primary.sock");
    let listener = UnixListener::bind(&sock).unwrap();

    let (step_tx, step_rx) = mpsc::channel::<&'static str>();
    let already_sub_hits = Arc::new(AtomicUsize::new(0));
    let already_sub_srv = Arc::clone(&already_sub_hits);
    let unsub_count = Arc::new(AtomicUsize::new(0));
    let unsub_srv = Arc::clone(&unsub_count);
    let sub_roles = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let sub_roles_srv = Arc::clone(&sub_roles);
    let repaint_calls = Arc::new(AtomicUsize::new(0));
    let repaint_calls_srv = Arc::clone(&repaint_calls);

    let server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        send_welcome_with_features(
            &mut s,
            "inst-locref",
            1,
            &["raw", "take_if_vacant", "release", "transient_take"],
        );
        // Enforce `g3d-termd` PROTOCOL.md single-subscription-per-terminal-per-connection rule.
        let mut active_by_id: std::collections::HashMap<String, u32> =
            std::collections::HashMap::new();
        let mut id_by_handle: std::collections::HashMap<u32, String> =
            std::collections::HashMap::new();
        let mut next_handle = 30u32;

        while let Some(f) = read_frame(&mut s, &mut dec) {
            if f.ty != ty::REQUEST {
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap_or(0);
            match v["op"].as_str() {
                Some("subscribe") => {
                    let id = v["id"].as_str().unwrap_or("").to_owned();
                    let role = v["role"].as_str().unwrap_or("attach").to_owned();
                    sub_roles_srv
                        .lock()
                        .unwrap()
                        .push((id.clone(), role.clone()));
                    if active_by_id.contains_key(&id) {
                        already_sub_srv.fetch_add(1, Ordering::AcqRel);
                        s.write_all(&frame::encode_json(
                            ty::REPLY,
                            0,
                            &serde_json::json!({
                                "req": req, "ok": false,
                                "error": {"code": "already_subscribed", "message": "already subscribed"}
                            }),
                        ))
                        .unwrap();
                        continue;
                    }
                    next_handle += 1;
                    let h = next_handle;
                    active_by_id.insert(id.clone(), h);
                    id_by_handle.insert(h, id.clone());
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({
                            "handle": h, "role": role, "seq": 1, "cols": 80, "rows": 24
                        }),
                    );
                    if h == 31 {
                        send_repaint(&mut s, h, 80, 24, b"LOCAL-BEFORE-HIDE");
                        if step_rx.recv().ok() == Some("send_hidden_output") {
                            s.write_all(&frame::encode_output(h, 2, b"\r\nHIDDEN-SKIPPED"))
                                .unwrap();
                            s.write_all(&frame::encode_json(
                                ty::EVENT,
                                h,
                                &serde_json::json!({"ev": "title", "title": "LOC-HIDDEN-DONE"}),
                            ))
                            .unwrap();
                        }
                    } else {
                        send_repaint(&mut s, h, 80, 24, b"LOCAL-CLEAN-REPAINT");
                        s.write_all(&frame::encode_output(h, 10, b"\r\nLOCAL-LIVE-AFTER"))
                            .unwrap();
                        if step_rx.recv().ok() == Some("send_second_hidden") {
                            s.write_all(&frame::encode_output(h, 11, b"\r\nSECOND-HIDDEN-LIVE"))
                                .unwrap();
                            s.write_all(&frame::encode_json(
                                ty::EVENT,
                                h,
                                &serde_json::json!({"ev": "title", "title": "LOC-HIDDEN-2-DONE"}),
                            ))
                            .unwrap();
                        }
                    }
                }
                Some("unsubscribe") => {
                    let h = v["handle"].as_u64().unwrap_or(0) as u32;
                    if let Some(id) = id_by_handle.remove(&h) {
                        active_by_id.remove(&id);
                    }
                    unsub_srv.fetch_add(1, Ordering::AcqRel);
                    send_reply(&mut s, req, serde_json::json!({}));
                }
                Some("repaint") => {
                    let h = v["handle"].as_u64().unwrap_or(0) as u32;
                    repaint_calls_srv.fetch_add(1, Ordering::AcqRel);
                    // Refuse `repaint` AND immediately push post-gap output on the old handle
                    // before unsubscribe arrives: the old handle MUST stay paused (never feeding
                    // `POST-GAP-CORRUPT` into the pre-gap `Vt`).
                    let mut burst = frame::encode_json(
                        ty::REPLY,
                        0,
                        &serde_json::json!({
                            "req": req, "ok": false,
                            "error": {"code": "unsupported", "message": "repaint unsupported"}
                        }),
                    );
                    burst.extend_from_slice(&frame::encode_output(h, 3, b"\r\nPOST-GAP-CORRUPT"));
                    s.write_all(&burst).unwrap();
                }
                _ => send_reply(&mut s, req, serde_json::json!({})),
            }
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let mut sessions =
        Sessions::open_with(&Target::socket(&sock), HubOptions::default(), wake.waker()).unwrap();
    let _ = sessions.adopt("t1").unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen("t1")
            .is_some_and(|s| screen_text(s).contains("LOCAL-BEFORE-HIDE"))
    }));

    sessions.set_panel_visible("t1", false);
    step_tx.send("send_hidden_output").unwrap();
    let mut saw_hidden_done = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        if news.iter().any(
            |n| matches!(n, News::Title { id, title } if id == "t1" && title == "LOC-HIDDEN-DONE"),
        ) {
            saw_hidden_done = true;
        }
        saw_hidden_done
    }));

    // Show: `repaint` is refused -> old handle must NEVER feed `POST-GAP-CORRUPT` into pre-gap Vt;
    // `Sessions::pump` synchronously unsubscribes handle 31 BEFORE subscribing handle 32!
    let mut saw_corrupt = false;
    sessions.set_panel_visible("t1", true);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        if let Some(scr) = sessions.screen("t1") {
            let txt = screen_text(scr);
            if txt.contains("POST-GAP-CORRUPT") {
                saw_corrupt = true;
            }
            txt.contains("LOCAL-CLEAN-REPAINT") && txt.contains("LOCAL-LIVE-AFTER")
        } else {
            false
        }
    }));
    assert!(
        !saw_corrupt,
        "post-gap output must never be fed into the pre-gap Vt while resubscribe is pending"
    );
    assert_eq!(
        already_sub_hits.load(Ordering::Acquire),
        0,
        "local Primary resubscribe must unsubscribe old handle synchronously before re-subscribing"
    );
    assert_eq!(unsub_count.load(Ordering::Acquire), 1);
    assert_eq!(repaint_calls.load(Ordering::Acquire), 1);

    // Second hide/show inherits `repaint_unsupported`: feeds silently while hidden and flushes on
    // show with ZERO further `repaint` or resubscribe.
    sessions.set_panel_visible("t1", false);
    step_tx.send("send_second_hidden").unwrap();
    let mut saw_hidden_2 = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        if news.iter().any(|n| {
            matches!(n, News::Title { id, title } if id == "t1" && title == "LOC-HIDDEN-2-DONE")
        }) {
            saw_hidden_2 = true;
        }
        saw_hidden_2
    }));
    sessions.set_panel_visible("t1", true);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen("t1")
            .is_some_and(|s| screen_text(s).contains("SECOND-HIDDEN-LIVE"))
    }));
    assert_eq!(repaint_calls.load(Ordering::Acquire), 1);
    assert_eq!(sub_roles.lock().unwrap().len(), 2);

    drop(sessions);
    let _ = server.join();
}

#[test]
fn local_extra_transient_lessee_refused_repaint_never_escalates_to_durable_own() {
    use std::sync::atomic::AtomicUsize;

    let scratch = ScratchDir::new("loctr");
    let primary_sock = scratch.socket("primary.sock");
    let extra_sock = scratch.socket("agents.sock");
    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock.clone());

    let listener = UnixListener::bind(&extra_sock).unwrap();
    let (step_tx, step_rx) = mpsc::channel::<&'static str>();
    let already_sub_hits = Arc::new(AtomicUsize::new(0));
    let already_sub_srv = Arc::clone(&already_sub_hits);
    let sub_roles = Arc::new(Mutex::new(Vec::<String>::new()));
    let sub_roles_srv = Arc::clone(&sub_roles);

    let extra_server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        send_welcome_with_features(
            &mut s,
            "inst-extra-tr",
            1,
            &[
                "raw",
                "take_if_vacant",
                "release",
                "transient_take",
                "lease_recall",
            ],
        );
        let mut active_handle: Option<u32> = None;
        let mut next_h = 50u32;
        while let Some(f) = read_frame(&mut s, &mut dec) {
            if f.ty != ty::REQUEST {
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap_or(0);
            match v["op"].as_str() {
                Some("list") => {
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({"terminals": [{"id": "agent-a1", "cols": 80, "rows": 24}]}),
                    );
                }
                Some("subscribe") => {
                    let role = v["role"].as_str().unwrap_or("attach").to_owned();
                    sub_roles_srv.lock().unwrap().push(role.clone());
                    if active_handle.is_some() {
                        already_sub_srv.fetch_add(1, Ordering::AcqRel);
                        s.write_all(&frame::encode_json(
                            ty::REPLY,
                            0,
                            &serde_json::json!({
                                "req": req, "ok": false,
                                "error": {"code": "already_subscribed", "message": "already subscribed"}
                            }),
                        ))
                        .unwrap();
                        continue;
                    }
                    next_h += 1;
                    let h = next_h;
                    active_handle = Some(h);
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({
                            "handle": h, "role": role, "seq": 1, "cols": 80, "rows": 24
                        }),
                    );
                    let banner = if h == 51 {
                        b"EXTRA-INIT".as_slice()
                    } else {
                        b"EXTRA-RESUB-ATTACH".as_slice()
                    };
                    send_repaint(&mut s, h, 80, 24, banner);
                }
                Some("unsubscribe") => {
                    let h = v["handle"].as_u64().unwrap_or(0) as u32;
                    if active_handle == Some(h) {
                        active_handle = None;
                    }
                    send_reply(&mut s, req, serde_json::json!({}));
                }
                Some("take") => {
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({
                            "role": "own", "cols": 60, "rows": 20, "transient": true,
                            "generation": 1, "lease": "L-EX-1"
                        }),
                    );
                }
                Some("release") => {
                    // Refuse release with `too_large` so the handle stays a transient lessee while
                    // hidden (testing that resubscribe never escalates it to durable `Role::Own`).
                    s.write_all(&frame::encode_json(
                        ty::REPLY,
                        0,
                        &serde_json::json!({
                            "req": req, "ok": false,
                            "error": {"code": "too_large", "message": "restore refused"}
                        }),
                    ))
                    .unwrap();
                    if step_rx.recv().ok() == Some("send_hidden_out") {
                        let h = active_handle.unwrap();
                        s.write_all(&frame::encode_output(h, 2, b"\r\nEXTRA-SKIPPED"))
                            .unwrap();
                        s.write_all(&frame::encode_json(
                            ty::EVENT,
                            h,
                            &serde_json::json!({"ev": "title", "title": "EX-HID-DONE"}),
                        ))
                        .unwrap();
                    }
                }
                Some("repaint") => {
                    s.write_all(&frame::encode_json(
                        ty::REPLY,
                        0,
                        &serde_json::json!({
                            "req": req, "ok": false,
                            "error": {"code": "busy", "message": "repaint busy"}
                        }),
                    ))
                    .unwrap();
                }
                _ => send_reply(&mut s, req, serde_json::json!({})),
            }
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_targets(
        &Target::socket(&primary_sock),
        &[("agents".to_owned(), Target::socket(&extra_sock))],
        wake.waker(),
    )
    .unwrap();
    let wid = "gx-a1";
    let _ = sessions.adopt(wid).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen(wid)
            .is_some_and(|s| screen_text(s).contains("EXTRA-INIT"))
    }));

    // Take a transient lease on `agents/a1`, then hide (release returns `too_large`, so it stays
    // transient owner with cleared lease!).
    sessions.take(
        wid,
        TakeOptions {
            size: Some((60, 20)),
            transient: true,
            ..TakeOptions::default()
        },
    );
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.is_transient_owner(wid) && sessions.cached_lease(wid).is_some()
    }));

    sessions.set_panel_visible(wid, false);
    step_tx.send("send_hidden_out").unwrap();
    let mut saw_hid = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        if news
            .iter()
            .any(|n| matches!(n, News::Title { id, title } if id == wid && title == "EX-HID-DONE"))
        {
            saw_hid = true;
        }
        saw_hid && sessions.cached_lease(wid).is_none()
    }));
    assert!(sessions.is_transient_owner(wid));

    // Show -> `repaint` returns `busy` -> resubscribe must unsubscribe first (zero
    // `already_subscribed`) AND re-subscribe as `role: "attach"` (never escalating to durable Own!).
    sessions.set_panel_visible(wid, true);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen(wid)
            .is_some_and(|s| screen_text(s).contains("EXTRA-RESUB-ATTACH"))
    }));
    assert_eq!(already_sub_hits.load(Ordering::Acquire), 0);
    assert_eq!(
        sub_roles.lock().unwrap().as_slice(),
        &["attach".to_owned(), "attach".to_owned()],
        "transient lessee resubscribe must never escalate to durable Role::Own"
    );
    assert_eq!(sessions.role(wid), Some(Role::Attach));

    drop(sessions);
    let _ = extra_server.join();
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

#[test]
fn mux_live_repaint_failed_and_unavailable_resubscribe_without_latching_unsupported() {
    use std::sync::atomic::AtomicUsize;

    let scratch = ScratchDir::new("muxfl");
    let primary_sock = scratch.socket("primary.sock");
    let mux_sock = scratch.socket("mux.sock");
    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock.clone());

    let listener = UnixListener::bind(&mux_sock).unwrap();
    let (step_tx, step_rx) = mpsc::channel::<&'static str>();
    let sub_count = Arc::new(AtomicUsize::new(0));
    let sub_count_srv = Arc::clone(&sub_count);
    let repaint_calls = Arc::new(AtomicUsize::new(0));
    let repaint_calls_srv = Arc::clone(&repaint_calls);

    let mux_server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        send_welcome_with_features(&mut s, "mux-fl", 1, &["mux", "release", "repaint"]);
        let mut next_h = 80u32;
        while let Some(f) = read_frame(&mut s, &mut dec) {
            if f.ty != ty::REQUEST {
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap_or(0);
            match v["op"].as_str() {
                Some("subscribe") => {
                    let n = sub_count_srv.fetch_add(1, Ordering::AcqRel) + 1;
                    next_h += 1;
                    let h = next_h;
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({
                            "handle": h, "role": "attach", "seq": 1, "cols": 80, "rows": 24,
                            "generation": 1
                        }),
                    );
                    send_link(
                        &mut s,
                        h,
                        serde_json::json!({
                            "ev": "link", "state": "live", "host": "peer-a",
                            "ns": "rs-wall", "terminal": "t1", "generation": 1
                        }),
                    );
                    let banner = match n {
                        1 => "INIT-SUB-1",
                        2 => "RECOVERED-LIVE-UNAVAIL",
                        _ => "RECOVERED-LIVE-FAILED",
                    };
                    send_repaint(&mut s, h, 80, 24, banner.as_bytes());
                    let expected = match n {
                        1 => "hide_1",
                        2 => "hide_2",
                        _ => "hide_3",
                    };
                    if step_rx.recv().ok() == Some(expected) {
                        s.write_all(&frame::encode_output(h, 2, b"\r\nSKIPPED-OUTPUT"))
                            .unwrap();
                        s.write_all(&frame::encode_json(
                            ty::EVENT,
                            h,
                            &serde_json::json!({"ev": "title", "title": format!("HID-DONE-{n}")}),
                        ))
                        .unwrap();
                    }
                }
                Some("repaint") => {
                    let h = v["handle"].as_u64().unwrap_or(0) as u32;
                    let n = repaint_calls_srv.fetch_add(1, Ordering::AcqRel) + 1;
                    match n {
                        1 => {
                            // Transient `unavailable` on a STILL-LIVE handle (no `EVENT link`
                            // transition): must resubscribe without unfreezing pre-gap `Vt` and
                            // WITHOUT latching `repaint_unsupported`.
                            let mut burst = frame::encode_json(
                                ty::REPLY,
                                0,
                                &serde_json::json!({
                                    "req": req, "ok": false,
                                    "error": {"code": "unavailable", "message": "transient bus timeout"}
                                }),
                            );
                            burst.extend_from_slice(&frame::encode_output(
                                h,
                                3,
                                b"\r\nPRE-GAP-LEAK-1",
                            ));
                            s.write_all(&burst).unwrap();
                        }
                        2 => {
                            // Transient `failed` on a live handle: must resubscribe without
                            // unfreezing pre-gap `Vt` and WITHOUT latching `repaint_unsupported`.
                            let mut burst = frame::encode_json(
                                ty::REPLY,
                                0,
                                &serde_json::json!({
                                    "req": req, "ok": false,
                                    "error": {"code": "failed", "message": "serving host busy"}
                                }),
                            );
                            burst.extend_from_slice(&frame::encode_output(
                                h,
                                3,
                                b"\r\nPRE-GAP-LEAK-2",
                            ));
                            s.write_all(&burst).unwrap();
                        }
                        _ => {
                            // Third hide/show still tries `op: "repaint"` and succeeds directly!
                            send_reply(&mut s, req, serde_json::json!({}));
                            send_repaint(&mut s, h, 80, 24, b"THIRD-REPAINT-OK");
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
    sessions.set_remote_mux_socket(mux_sock);
    let tid = "peer-a/rs-wall/t1";
    let _ = sessions.attach_remote(tid).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen(tid)
            .is_some_and(|s| screen_text(s).contains("INIT-SUB-1"))
    }));

    // Round 1: `unavailable` while still `Live` -> resubscribes cleanly, never leaks pre-gap Vt.
    sessions.set_panel_visible(tid, false);
    step_tx.send("hide_1").unwrap();
    let mut saw_h1 = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        if news
            .iter()
            .any(|n| matches!(n, News::Title { id, title } if id == tid && title == "HID-DONE-1"))
        {
            saw_h1 = true;
        }
        saw_h1
    }));
    let mut saw_leak = false;
    sessions.set_panel_visible(tid, true);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        if let Some(scr) = sessions.screen(tid) {
            let txt = screen_text(scr);
            if txt.contains("PRE-GAP-LEAK-1") {
                saw_leak = true;
            }
            txt.contains("RECOVERED-LIVE-UNAVAIL")
        } else {
            false
        }
    }));
    assert!(
        !saw_leak,
        "post-gap output leaked into pre-gap Vt on round 1"
    );
    assert_eq!(sub_count.load(Ordering::Acquire), 2);
    assert_eq!(repaint_calls.load(Ordering::Acquire), 1);

    // Round 2: `failed` while `Live` -> still sends `op: "repaint"`, resubscribes cleanly, never
    // leaks pre-gap Vt.
    sessions.set_panel_visible(tid, false);
    step_tx.send("hide_2").unwrap();
    let mut saw_h2 = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        if news
            .iter()
            .any(|n| matches!(n, News::Title { id, title } if id == tid && title == "HID-DONE-2"))
        {
            saw_h2 = true;
        }
        saw_h2
    }));
    sessions.set_panel_visible(tid, true);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        if let Some(scr) = sessions.screen(tid) {
            let txt = screen_text(scr);
            if txt.contains("PRE-GAP-LEAK-2") {
                saw_leak = true;
            }
            txt.contains("RECOVERED-LIVE-FAILED")
        } else {
            false
        }
    }));
    assert!(
        !saw_leak,
        "post-gap output leaked into pre-gap Vt on round 2"
    );
    assert_eq!(sub_count.load(Ordering::Acquire), 3);
    assert_eq!(repaint_calls.load(Ordering::Acquire), 2);

    // Round 3: `repaint_unsupported` was NEVER latched, so third hide/show uses `op: "repaint"`
    // directly with zero further resubscribe.
    sessions.set_panel_visible(tid, false);
    step_tx.send("hide_3").unwrap();
    let mut saw_h3 = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        if news
            .iter()
            .any(|n| matches!(n, News::Title { id, title } if id == tid && title == "HID-DONE-3"))
        {
            saw_h3 = true;
        }
        saw_h3
    }));
    sessions.set_panel_visible(tid, true);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen(tid)
            .is_some_and(|s| screen_text(s).contains("THIRD-REPAINT-OK"))
    }));
    assert_eq!(repaint_calls.load(Ordering::Acquire), 3);
    assert_eq!(sub_count.load(Ordering::Acquire), 3);

    drop(sessions);
    let _ = mux_server.join();
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

#[test]
fn hiding_panel_with_armed_pending_recall_immediately_clears_cached_lease() {
    let scratch = ScratchDir::new("hidrec");
    let primary_sock = scratch.socket("primary.sock");
    let mux_sock = scratch.socket("mux.sock");
    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock.clone());

    let listener1 = UnixListener::bind(&mux_sock).unwrap();
    let (drop1_tx, drop1_rx) = mpsc::channel::<()>();
    let mux1 = thread::spawn(move || {
        let (mut s, _) = listener1.accept().unwrap();
        let _ = s.set_read_timeout(Some(Duration::from_millis(25)));
        let mut dec = FrameDecoder::default();
        let mut buf = [0u8; 4096];
        let mut got_hello = false;
        loop {
            if drop1_rx.try_recv().is_ok() {
                return;
            }
            match s.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => dec.feed(&buf[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(_) => return,
            }
            while let Some(f) = dec.next_frame().unwrap() {
                if !got_hello {
                    got_hello = true;
                    send_welcome_with_features(
                        &mut s,
                        "mux-hr-1",
                        1,
                        &["mux", "take", "release", "lease_recall"],
                    );
                    continue;
                }
                if f.ty != ty::REQUEST {
                    continue;
                }
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                let req = v["req"].as_u64().unwrap_or(0);
                match v["op"].as_str() {
                    Some("subscribe") => {
                        send_reply(
                            &mut s,
                            req,
                            serde_json::json!({
                                "handle": 91, "role": "attach", "seq": 1,
                                "cols": 80, "rows": 24, "generation": 5
                            }),
                        );
                        send_link(
                            &mut s,
                            91,
                            serde_json::json!({
                                "ev": "link", "state": "live", "host": "peer-a",
                                "ns": "rs-wall", "terminal": "t1", "generation": 5
                            }),
                        );
                        send_repaint(&mut s, 91, 80, 24, b"HR-GEN1");
                    }
                    Some("take") => {
                        send_reply(
                            &mut s,
                            req,
                            serde_json::json!({
                                "role": "own", "cols": 64, "rows": 20, "transient": true,
                                "generation": 5, "lease": "L-ARMED"
                            }),
                        );
                    }
                    _ => send_reply(&mut s, req, serde_json::json!({})),
                }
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
    sessions.set_remote_mux_socket(mux_sock.clone());
    let tid = "peer-a/rs-wall/t1";
    let _ = sessions.attach_remote(tid).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen(tid)
            .is_some_and(|s| screen_text(s).contains("HR-GEN1"))
    }));

    sessions.take(
        tid,
        TakeOptions {
            size: Some((64, 20)),
            transient: true,
            ..TakeOptions::default()
        },
    );
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.cached_lease(tid).is_some()
    }));

    // Drop gen-1 mux and bring up gen-2 mux that answers offline (`Reconnecting(HostOffline)`,
    // no `EVENT link live` yet), so `MuxSubKind::Resubscribe` arms `pending_recall` on the worker.
    let _ = drop1_tx.send(());
    let _ = fs::remove_file(&mux_sock);
    let _ = mux1.join();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        matches!(
            sessions.conn_state(tid),
            Some(PanelConnState::Reconnecting {
                reason: ReconnectReason::BusDropped,
                ..
            })
        )
    }));

    let listener2 = UnixListener::bind(&mux_sock).unwrap();
    let (drop2_tx, drop2_rx) = mpsc::channel::<()>();
    let mux2 = thread::spawn(move || {
        let (mut s, _) = listener2.accept().unwrap();
        let _ = s.set_read_timeout(Some(Duration::from_millis(25)));
        let mut dec = FrameDecoder::default();
        let mut buf = [0u8; 4096];
        let mut got_hello = false;
        loop {
            if drop2_rx.try_recv().is_ok() {
                return;
            }
            match s.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => dec.feed(&buf[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(_) => return,
            }
            while let Some(f) = dec.next_frame().unwrap() {
                if !got_hello {
                    got_hello = true;
                    send_welcome_with_features(
                        &mut s,
                        "mux-hr-2",
                        1,
                        &["mux", "take", "release", "lease_recall"],
                    );
                    continue;
                }
                if f.ty != ty::REQUEST {
                    continue;
                }
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                let req = v["req"].as_u64().unwrap_or(0);
                match v["op"].as_str() {
                    Some("subscribe") => {
                        // Offline subscribe (no cols/rows, no `EVENT link live` yet): stays in
                        // `Reconnecting(HostOffline)` with `pending_recall` armed and NO further
                        // wire frames arriving.
                        send_reply(
                            &mut s,
                            req,
                            serde_json::json!({
                                "handle": 92, "role": "attach", "seq": 0
                            }),
                        );
                    }
                    _ => send_reply(&mut s, req, serde_json::json!({})),
                }
            }
        }
    });

    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        matches!(
            sessions.conn_state(tid),
            Some(PanelConnState::Reconnecting {
                reason: ReconnectReason::HostOffline,
                ..
            })
        ) && sessions.cached_lease(tid).is_some()
    }));

    // Hide while `pending_recall` is armed with ZERO further wire events: worker must immediately
    // publish the cleared `cached_lease` without waiting for any other frame.
    sessions.set_panel_visible(tid, false);
    assert!(
        wake.wait_until(Duration::from_secs(5), || {
            sessions.pump();
            sessions.cached_lease(tid).is_none()
        }),
        "hiding a panel with armed pending_recall must immediately publish cleared cached_lease"
    );

    let _ = drop2_tx.send(());
    drop(sessions);
    let _ = mux2.join();
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

#[test]
fn watch_release_and_resize_not_owner_never_promote_or_drop_queued_watch() {
    use std::sync::atomic::AtomicUsize;

    let scratch = ScratchDir::new("wrelno");
    let sock = scratch.socket("primary.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let release_calls = Arc::new(AtomicUsize::new(0));
    let release_calls_srv = Arc::clone(&release_calls);

    let server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        send_welcome_with_features(
            &mut s,
            "inst-wrelno",
            1,
            &["raw", "take_if_vacant", "release", "transient_take"],
        );
        let heavy = vec![b'W'; 8192];
        while let Some(f) = read_frame(&mut s, &mut dec) {
            if f.ty != ty::REQUEST {
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap_or(0);
            match v["op"].as_str() {
                Some("subscribe") => {
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({
                            "handle": 21, "role": "attach", "seq": 1, "cols": 80, "rows": 24
                        }),
                    );
                    send_repaint(&mut s, 21, 80, 24, b"WREL-INIT");
                }
                Some("take") => {
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({
                            "role": "own", "cols": 60, "rows": 20, "transient": true,
                            "generation": 1, "lease": "L-WREL"
                        }),
                    );
                }
                Some("release") => {
                    let n = release_calls_srv.fetch_add(1, Ordering::AcqRel) + 1;
                    if n == 1 {
                        // Burst: heavy output + EVENT role watch + REPLY(release, err=not_owner) +
                        // FIFO title marker so `apply_release_error` runs while `Event::Role(Watch)`
                        // is still queued on the worker thread.
                        let mut burst = Vec::new();
                        for idx in 0..6u64 {
                            burst.extend_from_slice(&frame::encode_output(21, 10 + idx, &heavy));
                        }
                        burst.extend_from_slice(&frame::encode_json(
                            ty::EVENT,
                            21,
                            &serde_json::json!({"ev": "role", "role": "watch"}),
                        ));
                        burst.extend_from_slice(&frame::encode_json(
                            ty::REPLY,
                            0,
                            &serde_json::json!({
                                "req": req, "ok": false,
                                "error": {"code": "not_owner", "message": "downgraded to watch"}
                            }),
                        ));
                        burst.extend_from_slice(&frame::encode_json(
                            ty::EVENT,
                            21,
                            &serde_json::json!({"ev": "title", "title": "WREL-1-DONE"}),
                        ));
                        s.write_all(&burst).unwrap();
                    } else {
                        // Second release while already Watch also answers `not_owner`: must keep
                        // `Role::Watch` and never loop.
                        let mut burst = frame::encode_json(
                            ty::REPLY,
                            0,
                            &serde_json::json!({
                                "req": req, "ok": false,
                                "error": {"code": "not_owner", "message": "watch handle"}
                            }),
                        );
                        burst.extend_from_slice(&frame::encode_json(
                            ty::EVENT,
                            21,
                            &serde_json::json!({"ev": "title", "title": "WREL-2-DONE"}),
                        ));
                        s.write_all(&burst).unwrap();
                    }
                }
                _ => send_reply(&mut s, req, serde_json::json!({})),
            }
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let hub = SessionHub::connect_with(&Target::socket(&sock), HubOptions::default(), wake.waker())
        .unwrap();
    let mut sess = hub
        .attach_with_options(&Subscribe::raw("t1", Role::Attach))
        .unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sess.pump();
        screen_text(sess.screen()).contains("WREL-INIT")
    }));

    let _ = sess
        .take(&TakeOptions {
            size: Some((60, 20)),
            transient: true,
            ..TakeOptions::default()
        })
        .unwrap();
    assert_eq!(sess.role(), Role::Own);
    assert!(sess.cached_lease().is_some());

    // 1. Release raced by `EVENT role watch` + `REPLY(not_owner)`: must settle at `Role::Watch`,
    //    NOT `Role::Attach`, with cleared lease and zero retry loop.
    let err = sess.release(None).unwrap_err();
    assert!(err.is_code(code::NOT_OWNER));
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sess.pump();
        sess.osc_title() == "WREL-1-DONE"
    }));
    assert_eq!(
        sess.role(),
        Role::Watch,
        "release(not_owner) after EVENT role watch must not clobber Watch to Attach"
    );
    assert!(sess.cached_lease().is_none());
    assert!(!sess.is_transient_owner());
    assert_eq!(release_calls.load(Ordering::Acquire), 1);

    // 2. Another release while already Watch gets `not_owner`: stays Watch, no loop.
    sess.send_release(None);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sess.pump();
        sess.osc_title() == "WREL-2-DONE"
    }));
    assert_eq!(sess.role(), Role::Watch);
    assert_eq!(release_calls.load(Ordering::Acquire), 2);

    drop(sess);
    drop(hub);
    let _ = server.join();
}

#[test]
fn watch_session_blocks_pty_input_and_alt_wheel_while_allowing_view_and_repaint() {
    use std::sync::atomic::AtomicUsize;

    let scratch = ScratchDir::new("winblk");
    let primary_sock = scratch.socket("primary.sock");
    let mux_sock = scratch.socket("mux.sock");
    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock.clone());

    let listener = UnixListener::bind(&mux_sock).unwrap();
    let (step_tx, step_rx) = mpsc::channel::<&'static str>();
    let input_ops = Arc::new(Mutex::new(Vec::<String>::new()));
    let input_ops_srv = Arc::clone(&input_ops);
    let view_calls = Arc::new(AtomicUsize::new(0));
    let view_calls_srv = Arc::clone(&view_calls);
    let repaint_calls = Arc::new(AtomicUsize::new(0));
    let repaint_calls_srv = Arc::clone(&repaint_calls);

    let mux_server = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        send_welcome_with_features(&mut s, "mux-wblk", 1, &["mux", "release", "repaint"]);
        while let Some(f) = read_frame(&mut s, &mut dec) {
            if f.ty == ty::INPUT {
                input_ops_srv.lock().unwrap().push("INPUT".to_owned());
                continue;
            }
            if f.ty != ty::REQUEST {
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap_or(0);
            match v["op"].as_str() {
                Some("subscribe") => {
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({
                            "handle": 22, "role": "attach", "seq": 1, "cols": 80, "rows": 24,
                            "generation": 1
                        }),
                    );
                    send_link(
                        &mut s,
                        22,
                        serde_json::json!({
                            "ev": "link", "state": "live", "host": "peer-a",
                            "ns": "rs-wall", "terminal": "t1", "generation": 1
                        }),
                    );
                    send_repaint(&mut s, 22, 80, 24, b"WBLK-INIT");
                    if step_rx.recv().ok() == Some("downgrade_watch") {
                        // Downgrade live Attach -> Watch.
                        s.write_all(&frame::encode_json(
                            ty::EVENT,
                            22,
                            &serde_json::json!({"ev": "role", "role": "watch"}),
                        ))
                        .unwrap();
                    }
                }
                Some("view") => {
                    view_calls_srv.fetch_add(1, Ordering::AcqRel);
                    send_reply(&mut s, req, serde_json::json!({"offset": 5, "max": 20}));
                }
                Some("repaint") => {
                    let n = repaint_calls_srv.fetch_add(1, Ordering::AcqRel) + 1;
                    send_reply(&mut s, req, serde_json::json!({}));
                    send_repaint(&mut s, 22, 80, 24, format!("WBLK-REPAINT-{n}").as_bytes());
                    if n == 1 {
                        // Put terminal into alt-screen to prove alt-screen wheel mouse is blocked.
                        s.write_all(&frame::encode_output(22, 2, b"\x1b[?1049hALT-SCREEN"))
                            .unwrap();
                    } else if n == 2 && step_rx.recv().ok() == Some("restore_attach") {
                        s.write_all(&frame::encode_json(
                            ty::EVENT,
                            22,
                            &serde_json::json!({"ev": "role", "role": "attach"}),
                        ))
                        .unwrap();
                    }
                }
                Some(op @ ("key" | "paste" | "mouse" | "take" | "resize")) => {
                    input_ops_srv.lock().unwrap().push(op.to_owned());
                    if op == "key" || op == "paste" || op == "mouse" {
                        send_reply(&mut s, req, serde_json::json!({"written": 1}));
                    } else {
                        send_reply(&mut s, req, serde_json::json!({}));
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
    sessions.set_remote_mux_socket(mux_sock);
    let tid = "peer-a/rs-wall/t1";
    let _ = sessions.attach_remote(tid).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen(tid)
            .is_some_and(|s| screen_text(s).contains("WBLK-INIT"))
    }));

    // Downgrade Attach -> Watch on a live handle.
    step_tx.send("downgrade_watch").unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.role(tid) == Some(Role::Watch)
    }));

    // Try every PTY input path while Watch: key, paste, mouse, take, resize_with_take.
    let key = wall_core::keymap::TerminalKey {
        code: "KeyA".into(),
        key: "a".into(),
        mods: Vec::new(),
        text: "a".into(),
        action: wall_core::keymap::TerminalKeyAction::Press,
        option_as_alt: wall_core::keymap::OptionAsAlt::Auto,
    };
    let mouse = wall_core::pointer::TerminalMouseEvent {
        action: wall_core::pointer::MouseAction::Press,
        button: wall_core::pointer::ProgramMouseButton::Left,
        col: 1.0,
        row: 1.0,
        mods: wall_core::input::Mods::default(),
    };
    sessions.key(tid, &key);
    sessions.paste(tid, "blocked");
    sessions.mouse(tid, &mouse);
    sessions.take(tid, TakeOptions::default());
    sessions.resize_with_take(tid, 90, 30, true);

    // Primary-screen scroll (`view`) and `repaint` MUST still flow while Watch!
    sessions.scroll(tid, -5, 1.0, 1.0);
    sessions.repaint(tid);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        view_calls.load(Ordering::Acquire) == 1
            && repaint_calls.load(Ordering::Acquire) == 1
            && sessions
                .screen(tid)
                .is_some_and(|s| s.modes.alt_screen && screen_text(s).contains("ALT-SCREEN"))
    }));

    // Alt-screen wheel emits `send_mouse`, which MUST also be blocked while Watch!
    // Flush the async command queue with a second `repaint` barrier before checking `input_ops`.
    sessions.scroll(tid, -3, 1.0, 1.0);
    sessions.repaint(tid);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        repaint_calls.load(Ordering::Acquire) == 2
    }));
    assert!(
        input_ops.lock().unwrap().is_empty(),
        "live Watch session must send ZERO key/paste/mouse/take/resize ops: {:?}",
        *input_ops.lock().unwrap()
    );
    // Restore Attach and confirm key/paste flow again.
    step_tx.send("restore_attach").unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.role(tid) == Some(Role::Attach)
    }));

    // Once restored to Attach, key and paste flow immediately!
    sessions.key(tid, &key);
    sessions.paste(tid, "ok");
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        let ops = input_ops.lock().unwrap();
        ops.iter().any(|o| o == "key") && ops.iter().any(|o| o == "paste")
    }));

    drop(sessions);
    drop(step_tx);
    let _ = mux_server.join();
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

#[test]
fn same_write_link_live_and_role_watch_cancels_pending_recall_without_take() {
    let scratch = ScratchDir::new("wrec");
    let primary_sock = scratch.socket("primary.sock");
    let mux_sock = scratch.socket("mux.sock");
    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock.clone());

    let recorded_gen2_takes = Arc::new(Mutex::new(Vec::<String>::new()));

    // Gen-1 mux: both panels acquire transient leases on generation 5.
    let listener1 = UnixListener::bind(&mux_sock).unwrap();
    let (drop1_tx, drop1_rx) = mpsc::channel::<()>();
    let mux1 = thread::spawn(move || {
        let (mut s, _) = listener1.accept().unwrap();
        let _ = s.set_read_timeout(Some(Duration::from_millis(25)));
        let mut dec = FrameDecoder::default();
        let mut buf = [0u8; 4096];
        let mut got_hello = false;
        let mut handles: std::collections::HashMap<u32, String> = std::collections::HashMap::new();
        let mut next_h = 30u32;
        loop {
            if drop1_rx.try_recv().is_ok() {
                return;
            }
            match s.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => dec.feed(&buf[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(_) => return,
            }
            while let Some(f) = dec.next_frame().unwrap() {
                if !got_hello {
                    got_hello = true;
                    send_welcome_with_features(
                        &mut s,
                        "mux-wrec-1",
                        1,
                        &["mux", "take", "release", "lease_recall"],
                    );
                    continue;
                }
                if f.ty != ty::REQUEST {
                    continue;
                }
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                let req = v["req"].as_u64().unwrap_or(0);
                match v["op"].as_str() {
                    Some("subscribe") => {
                        let id = v["id"].as_str().unwrap().to_owned();
                        next_h += 1;
                        handles.insert(next_h, id.clone());
                        send_reply(
                            &mut s,
                            req,
                            serde_json::json!({
                                "handle": next_h, "role": "attach", "seq": 1,
                                "cols": 80, "rows": 24, "generation": 5
                            }),
                        );
                        send_link(
                            &mut s,
                            next_h,
                            serde_json::json!({
                                "ev": "link", "state": "live", "host": "peer-a",
                                "ns": "rs-wall", "terminal": id.rsplit('/').next().unwrap(),
                                "generation": 5
                            }),
                        );
                        send_repaint(&mut s, next_h, 80, 24, format!("G1:{id}").as_bytes());
                    }
                    Some("take") => {
                        let h = v["handle"].as_u64().unwrap_or(0) as u32;
                        let id = handles.get(&h).cloned().unwrap_or_default();
                        send_reply(
                            &mut s,
                            req,
                            serde_json::json!({
                                "role": "own", "cols": 64, "rows": 20, "transient": true,
                                "generation": 5, "lease": format!("lease-{id}")
                            }),
                        );
                    }
                    _ => send_reply(&mut s, req, serde_json::json!({})),
                }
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
    sessions.set_remote_mux_socket(mux_sock.clone());
    let tid_burst = "peer-a/rs-wall/t-burst";
    let tid_direct = "peer-a/rs-wall/t-direct";
    let _ = sessions.attach_remote(tid_burst).unwrap();
    let _ = sessions.attach_remote(tid_direct).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen(tid_burst)
            .is_some_and(|s| screen_text(s).contains("G1:peer-a/rs-wall/t-burst"))
            && sessions
                .screen(tid_direct)
                .is_some_and(|s| screen_text(s).contains("G1:peer-a/rs-wall/t-direct"))
    }));

    for tid in [tid_burst, tid_direct] {
        sessions.take(
            tid,
            TakeOptions {
                size: Some((64, 20)),
                transient: true,
                ..TakeOptions::default()
            },
        );
    }
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.cached_lease(tid_burst).is_some() && sessions.cached_lease(tid_direct).is_some()
    }));

    // Drop gen-1 mux so both panels carry their gen-5 cached lease across bus restart.
    let _ = drop1_tx.send(());
    let _ = fs::remove_file(&mux_sock);
    let _ = mux1.join();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        matches!(
            sessions.conn_state(tid_burst),
            Some(PanelConnState::Reconnecting {
                reason: ReconnectReason::BusDropped,
                ..
            })
        ) && matches!(
            sessions.conn_state(tid_direct),
            Some(PanelConnState::Reconnecting {
                reason: ReconnectReason::BusDropped,
                ..
            })
        )
    }));

    // Gen-2 mux:
    // - `t-burst` accepts offline as `attach` (arming `pending_recall`!), then receives
    //   `EVENT link live (gen=5)` + `EVENT role watch` + `REPAINT` in ONE write burst (t145).
    // - `t-direct` subscribes live directly as `watch` (so `arm_lease_recall` runs on a Live Watch
    //   handle and must refuse recall at dispatch time).
    // After both settle at Watch, `t-burst` receives `EVENT role attach` (input comes back later):
    // still ZERO recall takes!
    let listener2 = UnixListener::bind(&mux_sock).unwrap();
    let takes_srv = Arc::clone(&recorded_gen2_takes);
    let (step_tx, step_rx) = mpsc::channel::<&'static str>();
    let (drop2_tx, drop2_rx) = mpsc::channel::<()>();
    let mux2 = thread::spawn(move || {
        let (mut s, _) = listener2.accept().unwrap();
        let _ = s.set_read_timeout(Some(Duration::from_millis(25)));
        let mut dec = FrameDecoder::default();
        let mut buf = [0u8; 4096];
        let mut got_hello = false;
        let mut handles: std::collections::HashMap<u32, String> = std::collections::HashMap::new();
        let mut burst_h: Option<u32> = None;
        let mut next_h = 50u32;
        loop {
            if drop2_rx.try_recv().is_ok() {
                return;
            }
            if let Ok(cmd) = step_rx.try_recv() {
                if let Some(h) = burst_h {
                    if cmd == "reopen_watch_burst" {
                        let mut burst = frame::encode_json(
                            ty::EVENT,
                            h,
                            &serde_json::json!({
                                "ev": "link", "state": "live", "host": "peer-a",
                                "ns": "rs-wall", "terminal": "t-burst", "generation": 5
                            }),
                        );
                        burst.extend_from_slice(&frame::encode_json(
                            ty::EVENT,
                            h,
                            &serde_json::json!({"ev": "role", "role": "watch"}),
                        ));
                        burst.extend_from_slice(&frame::encode_repaint(
                            h,
                            frame::RepaintHead {
                                cols: 80,
                                rows: 24,
                                flags: 0,
                                seq: 1,
                            },
                            b"G2-BURST-WATCH",
                        ));
                        burst.extend_from_slice(&frame::encode_json(
                            ty::EVENT,
                            h,
                            &serde_json::json!({"ev": "title", "title": "BURST-WATCH-DONE"}),
                        ));
                        s.write_all(&burst).unwrap();
                    } else if cmd == "restore_attach_later" {
                        let mut burst = frame::encode_json(
                            ty::EVENT,
                            h,
                            &serde_json::json!({"ev": "role", "role": "attach"}),
                        );
                        burst.extend_from_slice(&frame::encode_json(
                            ty::EVENT,
                            h,
                            &serde_json::json!({"ev": "title", "title": "BURST-ATTACH-LATER"}),
                        ));
                        s.write_all(&burst).unwrap();
                    }
                }
            }
            match s.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => dec.feed(&buf[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(_) => return,
            }
            while let Some(f) = dec.next_frame().unwrap() {
                if !got_hello {
                    got_hello = true;
                    send_welcome_with_features(
                        &mut s,
                        "mux-wrec-2",
                        1,
                        &["mux", "take", "release", "lease_recall"],
                    );
                    continue;
                }
                if f.ty != ty::REQUEST {
                    continue;
                }
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                let req = v["req"].as_u64().unwrap_or(0);
                match v["op"].as_str() {
                    Some("subscribe") => {
                        let id = v["id"].as_str().unwrap().to_owned();
                        next_h += 1;
                        let h = next_h;
                        handles.insert(h, id.clone());
                        if id == tid_burst {
                            burst_h = Some(h);
                            // Offline subscribe (`attach` + Reconnecting) so `arm_lease_recall`
                            // arms `pending_recall` BEFORE the same-write live+watch burst arrives.
                            send_reply(
                                &mut s,
                                req,
                                serde_json::json!({
                                    "handle": h, "role": "attach", "seq": 0
                                }),
                            );
                        } else {
                            // Direct live `watch` subscribe: `arm_lease_recall` must check role at
                            // dispatch time and never recall.
                            send_reply(
                                &mut s,
                                req,
                                serde_json::json!({
                                    "handle": h, "role": "watch", "seq": 1,
                                    "cols": 80, "rows": 24, "generation": 5
                                }),
                            );
                            send_link(
                                &mut s,
                                h,
                                serde_json::json!({
                                    "ev": "link", "state": "live", "host": "peer-a",
                                    "ns": "rs-wall", "terminal": "t-direct", "generation": 5
                                }),
                            );
                            send_repaint(&mut s, h, 80, 24, b"G2-DIRECT-WATCH");
                        }
                    }
                    Some("take") => {
                        let h = v["handle"].as_u64().unwrap_or(0) as u32;
                        let id = handles.get(&h).cloned().unwrap_or_default();
                        takes_srv.lock().unwrap().push(id);
                        s.write_all(&frame::encode_json(
                            ty::REPLY,
                            0,
                            &serde_json::json!({
                                "req": req, "ok": false,
                                "error": {"code": "read_only", "message": "watch handle"}
                            }),
                        ))
                        .unwrap();
                    }
                    _ => send_reply(&mut s, req, serde_json::json!({})),
                }
            }
        }
    });

    // Wait until `t-burst` has armed `pending_recall` in `HostOffline` AND `t-direct` is Live Watch.
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        matches!(
            sessions.conn_state(tid_burst),
            Some(PanelConnState::Reconnecting {
                reason: ReconnectReason::HostOffline,
                ..
            })
        ) && sessions.cached_lease(tid_burst).is_some()
            && sessions.role(tid_direct) == Some(Role::Watch)
            && sessions.cached_lease(tid_direct).is_none()
            && sessions
                .screen(tid_direct)
                .is_some_and(|s| screen_text(s).contains("G2-DIRECT-WATCH"))
    }));

    // Deliver same-write `EVENT link live (gen=5)` + `EVENT role watch` + `REPAINT` to `t-burst`.
    step_tx.send("reopen_watch_burst").unwrap();
    let mut saw_burst_watch = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        if news.iter().any(|n| {
            matches!(n, News::Title { id, title } if id == tid_burst && title == "BURST-WATCH-DONE")
        }) {
            saw_burst_watch = true;
        }
        saw_burst_watch
            && sessions.role(tid_burst) == Some(Role::Watch)
            && sessions.cached_lease(tid_burst).is_none()
            && sessions
                .screen(tid_burst)
                .is_some_and(|s| screen_text(s).contains("G2-BURST-WATCH"))
    }));

    // Later input comes back (`EVENT role attach`): old lease stays cleared, ZERO recall takes!
    step_tx.send("restore_attach_later").unwrap();
    let mut saw_attach_later = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        if news.iter().any(|n| {
            matches!(n, News::Title { id, title } if id == tid_burst && title == "BURST-ATTACH-LATER")
        }) {
            saw_attach_later = true;
        }
        saw_attach_later && sessions.role(tid_burst) == Some(Role::Attach)
    }));

    assert!(
        recorded_gen2_takes.lock().unwrap().is_empty(),
        "Watch handles must never dispatch cached lease recall takes: {:?}",
        *recorded_gen2_takes.lock().unwrap()
    );
    assert!(sessions.cached_lease(tid_burst).is_none());
    assert!(sessions.cached_lease(tid_direct).is_none());

    let _ = drop2_tx.send(());
    drop(sessions);
    drop(step_tx);
    let _ = mux2.join();
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

#[test]
fn offline_watch_resubscribe_and_read_only_recall_refusal_clear_cached_lease() {
    let scratch = ScratchDir::new("wrec2");
    let primary_sock = scratch.socket("primary.sock");
    let mux_sock = scratch.socket("mux.sock");
    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock.clone());

    let recorded_gen2_takes = Arc::new(Mutex::new(Vec::<String>::new()));
    let (drop1_tx, drop1_rx) = mpsc::channel::<()>();
    let (drop2_tx, drop2_rx) = mpsc::channel::<()>();
    let (step_tx, step_rx) = mpsc::channel::<&'static str>();

    // Gen 1: both `t-off-watch` and `t-race-ro` acquire transient leases at generation 7.
    let listener1 = UnixListener::bind(&mux_sock).unwrap();
    let mux1 = thread::spawn(move || {
        let (mut s, _) = listener1.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        send_welcome_with_features(
            &mut s,
            "mux-ro-rec-1",
            1,
            &["mux", "take", "release", "transient_take", "lease_recall"],
        );
        let mut next_h = 30u32;
        let mut handles: std::collections::HashMap<u32, String> = std::collections::HashMap::new();
        while let Some(f) = read_frame(&mut s, &mut dec) {
            if f.ty != ty::REQUEST {
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
            let req = v["req"].as_u64().unwrap_or(0);
            match v["op"].as_str() {
                Some("subscribe") => {
                    let h = next_h;
                    next_h += 1;
                    let id = v["id"].as_str().unwrap_or("").to_owned();
                    let term_name = id.rsplit('/').next().unwrap_or("").to_owned();
                    handles.insert(h, id);
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({
                            "handle": h, "role": "attach", "seq": 1,
                            "cols": 80, "rows": 24, "generation": 7
                        }),
                    );
                    send_link(
                        &mut s,
                        h,
                        serde_json::json!({
                            "ev": "link", "state": "live", "host": "peer-a",
                            "ns": "rs-wall", "terminal": term_name, "generation": 7
                        }),
                    );
                    send_repaint(&mut s, h, 80, 24, b"G1-LIVE");
                }
                Some("take") => {
                    let h = v["handle"].as_u64().unwrap_or(0) as u32;
                    let id = handles.get(&h).cloned().unwrap_or_default();
                    let lease = if id.ends_with("t-off-watch") {
                        "lease-off-watch"
                    } else {
                        "lease-race-ro"
                    };
                    send_reply(
                        &mut s,
                        req,
                        serde_json::json!({
                            "role": "own", "cols": 60, "rows": 20,
                            "transient": true, "lease": lease
                        }),
                    );
                    if id.ends_with("t-race-ro") {
                        let _ = drop1_rx.recv();
                        return;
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
    sessions.set_remote_mux_socket(mux_sock.clone());
    let tid_off = "peer-a/rs-wall/t-off-watch";
    let tid_race = "peer-a/rs-wall/t-race-ro";
    let _ = sessions.attach_remote(tid_off).unwrap();
    let _ = sessions.attach_remote(tid_race).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .conn_state(tid_off)
            .is_some_and(PanelConnState::is_live)
            && sessions
                .conn_state(tid_race)
                .is_some_and(PanelConnState::is_live)
    }));

    for tid in [tid_off, tid_race] {
        sessions.take(
            tid,
            TakeOptions {
                size: Some((60, 20)),
                transient: true,
                ..TakeOptions::default()
            },
        );
    }
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .cached_lease(tid_off)
            .is_some_and(|l| l.lease == "lease-off-watch")
            && sessions
                .cached_lease(tid_race)
                .is_some_and(|l| l.lease == "lease-race-ro")
    }));

    // Drop gen-1 mux and unlink `mux.sock` BEFORE waiting for `BusDropped`, so `SocketWatcher` is
    // already watching the empty path when gen-2 binds `mux.sock`.
    let _ = drop1_tx.send(());
    let _ = std::fs::remove_file(&mux_sock);
    let _ = mux1.join();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        matches!(
            sessions.conn_state(tid_off),
            Some(PanelConnState::Reconnecting {
                reason: ReconnectReason::BusDropped,
                ..
            })
        ) && matches!(
            sessions.conn_state(tid_race),
            Some(PanelConnState::Reconnecting {
                reason: ReconnectReason::BusDropped,
                ..
            })
        )
    }));

    // Gen 2:
    // - `t-off-watch` subscribes offline (`cols: 0, rows: 0`) with `role: "watch"`:
    //   `arm_lease_recall` must drop `cached_lease` immediately (`already_stale`), so a later
    //   reopen as `Attach` dispatches ZERO recall `take`.
    // - `t-race-ro` subscribes as live `Attach`, dispatches recall `take`, and receives
    //   `code: "read_only"` with NO separate `EVENT role watch`: `AsyncCmd::Take` must still
    //   clear `cached_lease`.
    let listener2 = UnixListener::bind(&mux_sock).unwrap();
    let takes_srv = Arc::clone(&recorded_gen2_takes);
    let mux2 = thread::spawn(move || {
        let (mut s, _) = listener2.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        send_welcome_with_features(
            &mut s,
            "mux-ro-rec-2",
            2,
            &["mux", "take", "release", "transient_take", "lease_recall"],
        );
        let mut next_h = 40u32;
        let mut handles: std::collections::HashMap<u32, String> = std::collections::HashMap::new();
        let mut off_handle = 0u32;
        s.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        loop {
            if drop2_rx.try_recv().is_ok() {
                return;
            }
            if off_handle != 0 && step_rx.try_recv().ok() == Some("reopen_off_as_attach") {
                let mut burst = frame::encode_json(
                    ty::EVENT,
                    off_handle,
                    &serde_json::json!({
                        "ev": "link", "state": "live", "host": "peer-a",
                        "ns": "rs-wall", "terminal": "t-off-watch", "generation": 7
                    }),
                );
                burst.extend_from_slice(&frame::encode_json(
                    ty::EVENT,
                    off_handle,
                    &serde_json::json!({ "ev": "role", "role": "attach" }),
                ));
                burst.extend_from_slice(&frame::encode_repaint(
                    off_handle,
                    RepaintHead {
                        seq: 2,
                        cols: 80,
                        rows: 24,
                        flags: 0,
                    },
                    b"G2-OFF-REOPEN-ATTACH",
                ));
                burst.extend_from_slice(&frame::encode_json(
                    ty::EVENT,
                    off_handle,
                    &serde_json::json!({ "ev": "title", "title": "OFF-ATTACH-DONE" }),
                ));
                s.write_all(&burst).unwrap();
            }
            let mut buf = [0u8; 4096];
            match s.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => dec.feed(&buf[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(_) => return,
            }
            while let Ok(Some(f)) = dec.next_frame() {
                if f.ty != ty::REQUEST {
                    continue;
                }
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                let req = v["req"].as_u64().unwrap_or(0);
                match v["op"].as_str() {
                    Some("subscribe") => {
                        let h = next_h;
                        next_h += 1;
                        let id = v["id"].as_str().unwrap_or("").to_owned();
                        handles.insert(h, id.clone());
                        if id.ends_with("t-off-watch") {
                            off_handle = h;
                            // Offline subscribe returning `role: "watch"`.
                            send_reply(
                                &mut s,
                                req,
                                serde_json::json!({
                                    "handle": h, "role": "watch", "seq": 0
                                }),
                            );
                        } else {
                            send_reply(
                                &mut s,
                                req,
                                serde_json::json!({
                                    "handle": h, "role": "attach", "seq": 1,
                                    "cols": 80, "rows": 24, "generation": 7
                                }),
                            );
                            send_link(
                                &mut s,
                                h,
                                serde_json::json!({
                                    "ev": "link", "state": "live", "host": "peer-a",
                                    "ns": "rs-wall", "terminal": "t-race-ro", "generation": 7
                                }),
                            );
                            send_repaint(&mut s, h, 80, 24, b"G2-RACE-RO");
                        }
                    }
                    Some("take") => {
                        let h = v["handle"].as_u64().unwrap_or(0) as u32;
                        let id = handles.get(&h).cloned().unwrap_or_default();
                        takes_srv.lock().unwrap().push(id);
                        s.write_all(&frame::encode_json(
                            ty::REPLY,
                            0,
                            &serde_json::json!({
                                "req": req, "ok": false,
                                "error": {"code": "read_only", "message": "host no longer serves input"}
                            }),
                        ))
                        .unwrap();
                    }
                    _ => send_reply(&mut s, req, serde_json::json!({})),
                }
            }
        }
    });

    // 1. `t-off-watch` must already have `cached_lease == None` while still Reconnecting/Watch,
    //    AND `t-race-ro` must clear `cached_lease` upon `code::READ_ONLY` refusal with no
    //    separate `EVENT role watch`.
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        matches!(
            sessions.conn_state(tid_off),
            Some(PanelConnState::Reconnecting {
                reason: ReconnectReason::HostOffline,
                ..
            })
        ) && sessions.role(tid_off) == Some(Role::Watch)
            && sessions.cached_lease(tid_off).is_none()
            && sessions
                .conn_state(tid_race)
                .is_some_and(PanelConnState::is_live)
            && recorded_gen2_takes
                .lock()
                .unwrap()
                .iter()
                .any(|id| id == tid_race)
            && sessions.cached_lease(tid_race).is_none()
    }));

    // 2. Now reopen `t-off-watch` as live `Attach` at the same generation (7): ZERO recall `take`
    //    may be dispatched because `arm_lease_recall` already discarded the stale Watch lease.
    step_tx.send("reopen_off_as_attach").unwrap();
    let mut saw_off_attach = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        if news.iter().any(|n| {
            matches!(n, News::Title { id, title } if id == tid_off && title == "OFF-ATTACH-DONE")
        }) {
            saw_off_attach = true;
        }
        saw_off_attach
            && sessions
                .conn_state(tid_off)
                .is_some_and(PanelConnState::is_live)
            && sessions.role(tid_off) == Some(Role::Attach)
            && sessions.cached_lease(tid_off).is_none()
    }));

    assert!(
        !recorded_gen2_takes
            .lock()
            .unwrap()
            .iter()
            .any(|id| id == tid_off),
        "offline Watch resubscribe must never carry or recall cached_lease when later reopened as Attach: {:?}",
        *recorded_gen2_takes.lock().unwrap()
    );

    let _ = drop2_tx.send(());
    drop(sessions);
    drop(step_tx);
    let _ = mux2.join();
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

/// Live extra-namespace attach, detach (without killing PTYs), index shift across multiple extra
/// namespaces, saved-only filter on `"agents"`, and clean re-attach (`t120`).
#[test]
fn live_attach_detach_and_reattach_extra_namespaces_preserves_ptys_and_indices() {
    use std::collections::BTreeSet;
    use std::sync::atomic::AtomicBool;

    let scratch = ScratchDir::new("liveextra");
    let primary_target = Target::namespace_in(&scratch.0, "prim");
    let work_target = Target::namespace_in(&scratch.0, "work");
    let agents_target = Target::namespace_in(&scratch.0, "agents");
    let primary_sock = primary_target.resolve_socket().unwrap();
    let work_sock = work_target.resolve_socket().unwrap();
    let agents_sock = agents_target.resolve_socket().unwrap();

    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock);

    let spawn_mock_extra = |sock: PathBuf,
                            instance: &'static str,
                            terms: Vec<&'static str>,
                            killed: Arc<AtomicBool>| {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let listener = UnixListener::bind(&sock).unwrap();
        listener.set_nonblocking(true).unwrap();
        let handle = thread::spawn(move || {
            let mut clients = Vec::new();
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut s, _)) => {
                        let _ = s.set_nonblocking(false);
                        let terms_c = terms.clone();
                        let killed_c = Arc::clone(&killed);
                        let stop_c = Arc::clone(&stop_bg);
                        clients.push(thread::spawn(move || {
                            let mut dec = FrameDecoder::default();
                            while let Some(f) = read_frame(&mut s, &mut dec) {
                                if stop_c.load(Ordering::Acquire) {
                                    break;
                                }
                                if f.ty == ty::HELLO {
                                    send_welcome(&mut s, instance, 1, false);
                                    continue;
                                }
                                if f.ty != ty::REQUEST {
                                    continue;
                                }
                                let v: serde_json::Value =
                                    serde_json::from_slice(&f.payload).unwrap();
                                let req = v["req"].as_u64().unwrap_or(0);
                                match v["op"].as_str() {
                                    Some("status_follow") => {
                                        send_reply(
                                            &mut s,
                                            req,
                                            serde_json::json!({"interval_ms": 500}),
                                        );
                                    }
                                    Some("list") => {
                                        let list: Vec<_> = terms_c
                                            .iter()
                                            .enumerate()
                                            .map(|(i, id)| {
                                                serde_json::json!({
                                                    "id": id,
                                                    "handle": (i + 1) as u32,
                                                    "pid": 1000 + i as u32,
                                                    "argv": ["/bin/sh"],
                                                    "cwd": "/tmp",
                                                    "cols": 80,
                                                    "rows": 24,
                                                    "title": "",
                                                    "alt": false,
                                                    "seq": 1,
                                                    "created_at": 1,
                                                    "subscribers": {"own": 0, "attach": 0, "watch": 0}
                                                })
                                            })
                                            .collect();
                                        send_reply(
                                            &mut s,
                                            req,
                                            serde_json::json!({"terminals": list}),
                                        );
                                    }
                                    Some("subscribe") => {
                                        let tid = v["id"].as_str().unwrap_or("?");
                                        let h = 10 + (req as u32 % 100);
                                        send_reply(
                                            &mut s,
                                            req,
                                            serde_json::json!({"handle": h, "role": "attach", "seq": 1, "cols": 80, "rows": 24}),
                                        );
                                        send_repaint(
                                            &mut s,
                                            h,
                                            80,
                                            24,
                                            format!("LIVE:{instance}:{tid}").as_bytes(),
                                        );
                                    }
                                    Some("kill") => {
                                        killed_c.store(true, Ordering::Release);
                                        send_reply(&mut s, req, serde_json::json!({}));
                                    }
                                    _ => send_reply(&mut s, req, serde_json::json!({})),
                                }
                            }
                        }));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::yield_now();
                    }
                    Err(_) => break,
                }
            }
            for c in clients {
                let _ = c.join();
            }
        });
        (handle, stop)
    };

    let work_killed = Arc::new(AtomicBool::new(false));
    let agents_killed = Arc::new(AtomicBool::new(false));
    let (work_srv, work_stop) = spawn_mock_extra(
        work_sock,
        "work-1",
        vec!["t-work"],
        Arc::clone(&work_killed),
    );
    let (agents_srv, agents_stop) = spawn_mock_extra(
        agents_sock,
        "agents-1",
        vec!["agent-saved", "agent-unsaved"],
        Arc::clone(&agents_killed),
    );

    let wake = Arc::new(WakeSignal::default());
    // Boot with ZERO extra namespaces attached.
    let mut sessions = Sessions::open_targets(&primary_target, &[], wake.waker()).unwrap();
    assert!(sessions.extra_namespaces().is_empty());

    // 1. Live-attach `work` (unfiltered) and `agents` (saved-only filter).
    assert!(sessions.attach_extra_namespace("work", None));
    assert!(
        !sessions.attach_extra_namespace("work", None),
        "duplicate attach must be a no-op"
    );
    assert!(
        !sessions.attach_extra_namespace("prim", None),
        "primary ns must not attach as extra"
    );
    let saved: BTreeSet<String> = ["gx-saved".to_owned()].into_iter().collect();
    assert!(sessions.attach_extra_namespace("agents", Some(saved)));
    assert_eq!(sessions.extra_namespaces(), vec!["work", "agents"]);

    let mut appeared = Vec::new();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        appeared.extend(sessions.take_external_appeared());
        sessions.is_extra_connected("work")
            && sessions.is_extra_connected("agents")
            && appeared.iter().any(|id| id == "work/t-work")
            && appeared.iter().any(|id| id == "gx-saved")
    }));
    assert!(
        !appeared.iter().any(|id| id == "gx-unsaved"),
        "saved-only filter must hold unsaved agents detached on live attach: {appeared:?}"
    );

    sessions.adopt("work/t-work").unwrap();
    sessions.adopt("gx-saved").unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen("work/t-work")
            .is_some_and(|s| screen_text(s).contains("LIVE:work-1:t-work"))
            && sessions
                .screen("gx-saved")
                .is_some_and(|s| screen_text(s).contains("LIVE:agents-1:agent-saved"))
    }));

    // 2. Live-detach `work` (index 0): must return `["work/t-work"]`, never kill its PTY, and
    //    keep `agents` (shifted from index 1 -> index 0) healthy and connected.
    let detached = sessions.detach_extra_namespace("work");
    assert_eq!(detached, vec!["work/t-work".to_owned()]);
    assert!(sessions.screen("work/t-work").is_none());
    assert!(
        !work_killed.load(Ordering::Acquire),
        "detach must never kill PTYs"
    );
    assert_eq!(sessions.extra_namespaces(), vec!["agents"]);
    assert!(sessions.is_extra_connected("agents"));
    // Verify `gx-saved` still maps cleanly after index shift.
    assert!(sessions.screen("gx-saved").is_some());

    // 3. Re-attach `work` live: reconnects and surfaces `work/t-work` again.
    assert!(sessions.attach_extra_namespace("work", None));
    let mut reappeared = Vec::new();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        reappeared.extend(sessions.take_external_appeared());
        sessions.is_extra_connected("work") && reappeared.iter().any(|id| id == "work/t-work")
    }));
    sessions.adopt("work/t-work").unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen("work/t-work")
            .is_some_and(|s| screen_text(s).contains("LIVE:work-1:t-work"))
    }));

    // Clean teardown.
    let _ = sessions.detach_extra_namespace("agents");
    assert!(!agents_killed.load(Ordering::Acquire));
    drop(sessions);
    work_stop.store(true, Ordering::Release);
    agents_stop.store(true, Ordering::Release);
    primary_stop.store(true, Ordering::Release);
    let _ = work_srv.join();
    let _ = agents_srv.join();
    let _ = primary_server.join();
}

/// `Sessions::attach_remote_watch` / `attach_remote_with_role` subscribes with `Role::Watch`,
/// rejects `Role::Own` as `BadRequest`, blocks interactive input while allowing `view`/`repaint`,
/// and preserves `Role::Watch` across both bus reconnect and refused-repaint resubscribes (`t152`).
#[test]
fn attach_remote_watch_subscribes_as_watch_and_preserves_role_across_reconnect() {
    use std::sync::mpsc;
    use term_session::RemoteAttachError;

    let scratch = ScratchDir::new("remwatch");
    let primary_sock = scratch.0.join("termd-prim.sock");
    let mux_sock = scratch.0.join("mux.sock");
    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock.clone());

    let seen_subs: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let saw_input = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let saw_view = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (drop1_tx, drop1_rx) = mpsc::channel::<()>();
    let (emit_out_tx, emit_out_rx) = mpsc::channel::<()>();

    let listener1 = UnixListener::bind(&mux_sock).unwrap();
    let subs1 = Arc::clone(&seen_subs);
    let input1 = Arc::clone(&saw_input);
    let view1 = Arc::clone(&saw_view);
    let mux1 = thread::spawn(move || {
        let (mut s, _) = listener1.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        send_welcome_with_features(&mut s, "mux-watch-1", 1, &["mux"]);
        let mut next_h = 10u32;
        let mut watch_h = 0u32;
        s.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        loop {
            if drop1_rx.try_recv().is_ok() {
                return;
            }
            if watch_h != 0 && emit_out_rx.try_recv().is_ok() {
                let mut burst = frame::encode_output(watch_h, 2, b"HIDDEN-GAP");
                burst.extend_from_slice(&frame::encode_json(
                    ty::EVENT,
                    watch_h,
                    &serde_json::json!({ "ev": "title", "title": "HIDDEN-GAP-SEEN" }),
                ));
                let _ = s.write_all(&burst);
            }
            let mut buf = [0u8; 4096];
            match s.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => dec.feed(&buf[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(_) => return,
            }
            while let Ok(Some(f)) = dec.next_frame() {
                if f.ty != ty::REQUEST {
                    continue;
                }
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                let req = v["req"].as_u64().unwrap_or(0);
                match v["op"].as_str() {
                    Some("subscribe") => {
                        let id = v["id"].as_str().unwrap_or("").to_owned();
                        let role = v["role"].as_str().unwrap_or("").to_owned();
                        subs1.lock().unwrap().push((id.clone(), role.clone()));
                        let h = next_h;
                        next_h += 1;
                        if id.ends_with("t-watch") {
                            watch_h = h;
                        }
                        send_reply(
                            &mut s,
                            req,
                            serde_json::json!({
                                "handle": h, "role": role, "seq": 1,
                                "cols": 80, "rows": 24, "generation": 1
                            }),
                        );
                        send_link(
                            &mut s,
                            h,
                            serde_json::json!({
                                "ev": "link", "state": "live", "host": "peer-a",
                                "ns": "rs-wall", "terminal": id, "generation": 1
                            }),
                        );
                        send_repaint(&mut s, h, 80, 24, format!("GEN1-{role}").as_bytes());
                    }
                    Some("key" | "paste" | "input") => {
                        input1.store(true, Ordering::Release);
                        send_reply(&mut s, req, serde_json::json!({}));
                    }
                    Some("view") => {
                        view1.store(true, Ordering::Release);
                        send_reply(&mut s, req, serde_json::json!({ "offset": 3, "max": 50 }));
                    }
                    Some("repaint") => {
                        // Refuse once to exercise `resubscribe_after_repaint_refusal` preserving Watch.
                        let _ = s.write_all(&frame::encode_json(
                            ty::REPLY,
                            0,
                            &serde_json::json!({
                                "req": req, "ok": false,
                                "error": { "code": "failed", "message": "transient repaint refusal" }
                            }),
                        ));
                    }
                    _ => send_reply(&mut s, req, serde_json::json!({})),
                }
            }
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_target(&Target::socket(&primary_sock), wake.waker()).unwrap();
    sessions.connect_remote_socket(mux_sock.clone()).unwrap();

    // `Role::Own` is rejected on remote mux subscribe.
    assert!(matches!(
        sessions.attach_remote_with_role("peer-a/rs-wall/t-watch", Role::Own),
        Err(RemoteAttachError::BadRequest(_))
    ));

    let tid_watch = "peer-a/rs-wall/t-watch";
    let tid_attach = "peer-a/rs-wall/t-attach";
    assert_eq!(
        sessions.attach_remote_watch(tid_watch).unwrap(),
        RemoteAttachOutcome::Pending
    );
    assert_eq!(
        sessions.attach_remote(tid_attach).unwrap(),
        RemoteAttachOutcome::Pending
    );

    let mut attached_watch_role = None;
    let mut attached_attach_role = None;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            if let News::RemoteAttached { id, role, .. } = n {
                if id == tid_watch {
                    attached_watch_role = Some(role);
                } else if id == tid_attach {
                    attached_attach_role = Some(role);
                }
            }
        }
        attached_watch_role.is_some()
            && attached_attach_role.is_some()
            && sessions
                .screen(tid_watch)
                .is_some_and(|s| screen_text(s).contains("GEN1-watch"))
            && sessions
                .screen(tid_attach)
                .is_some_and(|s| screen_text(s).contains("GEN1-attach"))
    }));
    assert_eq!(attached_watch_role, Some(Role::Watch));
    assert_eq!(attached_attach_role, Some(Role::Attach));
    assert_eq!(sessions.role(tid_watch), Some(Role::Watch));
    assert_eq!(sessions.role(tid_attach), Some(Role::Attach));

    // Rejected `replace_remote_with_role(..., Role::Own, ...)` must be side-effect-free and leave
    // the live Watch session and its screen completely intact.
    assert!(matches!(
        sessions.replace_remote_with_role(tid_watch, Role::Own, false),
        Err(RemoteAttachError::BadRequest(_))
    ));
    assert_eq!(sessions.role(tid_watch), Some(Role::Watch));
    assert!(sessions
        .screen(tid_watch)
        .is_some_and(|s| screen_text(s).contains("GEN1-watch")));

    // Interactive input on Watch is dropped client-side; scrollback `view` still goes through.
    sessions.paste(tid_watch, "blocked-on-watch");
    sessions.scroll(tid_watch, -3, 0.0, 0.0);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        saw_view.load(Ordering::Acquire)
    }));
    assert!(
        !saw_input.load(Ordering::Acquire),
        "Watch handle must never send paste/key input over the wire"
    );

    // Hide `t-watch`, send output while hidden so VT pauses, then show `t-watch`: the refused
    // `repaint` triggers `resubscribe_after_repaint_refusal`, which MUST keep `role: "watch"`.
    let subs_before_repaint = seen_subs.lock().unwrap().len();
    sessions.panel_hidden(tid_watch);
    emit_out_tx.send(()).unwrap();
    let mut saw_hidden_gap = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        if news.iter().any(|n| {
            matches!(n, News::Title { id, title } if id == tid_watch && title == "HIDDEN-GAP-SEEN")
        }) {
            saw_hidden_gap = true;
        }
        saw_hidden_gap
    }));
    sessions.panel_shown(tid_watch);
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        seen_subs.lock().unwrap().len() > subs_before_repaint
    }));
    {
        let subs = seen_subs.lock().unwrap();
        assert_eq!(
            subs.last().cloned(),
            Some((tid_watch.to_owned(), "watch".to_owned())),
            "resubscribe after refused repaint must preserve Watch: {subs:?}"
        );
    }

    // Drop mux #1 and bring up mux #2: reconnect MUST resubscribe `t-watch` as `watch` and
    // `t-attach` as `attach`.
    drop1_tx.send(()).unwrap();
    let _ = mux1.join();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        matches!(
            sessions.conn_state(tid_watch),
            Some(PanelConnState::Reconnecting {
                reason: ReconnectReason::BusDropped,
                ..
            })
        )
    }));

    let _ = std::fs::remove_file(&mux_sock);
    let listener2 = UnixListener::bind(&mux_sock).unwrap();
    let (drop2_tx, drop2_rx) = mpsc::channel::<()>();
    let subs2 = Arc::clone(&seen_subs);
    let subs_before_recon = seen_subs.lock().unwrap().len();
    let mux2 = thread::spawn(move || {
        let (mut s, _) = listener2.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        send_welcome_with_features(&mut s, "mux-watch-2", 2, &["mux"]);
        let mut next_h = 30u32;
        s.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        loop {
            if drop2_rx.try_recv().is_ok() {
                return;
            }
            let mut buf = [0u8; 4096];
            match s.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => dec.feed(&buf[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(_) => return,
            }
            while let Ok(Some(f)) = dec.next_frame() {
                if f.ty != ty::REQUEST {
                    continue;
                }
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                let req = v["req"].as_u64().unwrap_or(0);
                match v["op"].as_str() {
                    Some("subscribe") => {
                        let id = v["id"].as_str().unwrap_or("").to_owned();
                        let role = v["role"].as_str().unwrap_or("").to_owned();
                        subs2.lock().unwrap().push((id.clone(), role.clone()));
                        let h = next_h;
                        next_h += 1;
                        send_reply(
                            &mut s,
                            req,
                            serde_json::json!({
                                "handle": h, "role": role, "seq": 1,
                                "cols": 80, "rows": 24, "generation": 2
                            }),
                        );
                        send_link(
                            &mut s,
                            h,
                            serde_json::json!({
                                "ev": "link", "state": "live", "host": "peer-a",
                                "ns": "rs-wall", "terminal": id, "generation": 2
                            }),
                        );
                        send_repaint(&mut s, h, 80, 24, format!("GEN2-{role}").as_bytes());
                    }
                    _ => send_reply(&mut s, req, serde_json::json!({})),
                }
            }
        }
    });

    sessions.probe_with_reason(Some("retry"));
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen(tid_watch)
            .is_some_and(|s| screen_text(s).contains("GEN2-watch"))
            && sessions
                .screen(tid_attach)
                .is_some_and(|s| screen_text(s).contains("GEN2-attach"))
    }));
    assert_eq!(sessions.role(tid_watch), Some(Role::Watch));
    assert_eq!(sessions.role(tid_attach), Some(Role::Attach));
    {
        let recon_subs: Vec<_> = seen_subs.lock().unwrap()[subs_before_recon..].to_vec();
        assert!(
            recon_subs.contains(&(tid_watch.to_owned(), "watch".to_owned())),
            "reconnect must resubscribe watch panel with role=watch: {recon_subs:?}"
        );
        assert!(
            recon_subs.contains(&(tid_attach.to_owned(), "attach".to_owned())),
            "reconnect must resubscribe attach panel with role=attach: {recon_subs:?}"
        );
    }

    let _ = drop2_tx.send(());
    drop(sessions);
    let _ = mux2.join();
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

/// `Sessions::attach_remote*` accepts `<name>@<host>` shorthand IDs alongside `<host>/<ns>/<terminal>`,
/// sends `<name>@<host>` verbatim on the wire to `mux.sock`, populates `host` on offline/reconnecting
/// states, preserves verbatim ID + role across bus reconnect, and rejects malformed `@` IDs (`t152`).
#[test]
fn attach_remote_accepts_agent_shorthand_verbatim_and_recovers_host_across_reconnect() {
    use std::sync::mpsc;
    use term_session::RemoteAttachError;

    let scratch = ScratchDir::new("remagent");
    let primary_sock = scratch.0.join("termd-prim.sock");
    let mux_sock = scratch.0.join("mux.sock");
    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock.clone());

    let seen_subs: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let (drop1_tx, drop1_rx) = mpsc::channel::<()>();

    let listener1 = UnixListener::bind(&mux_sock).unwrap();
    let subs1 = Arc::clone(&seen_subs);
    let mux1 = thread::spawn(move || {
        let (mut s, _) = listener1.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        send_welcome_with_features(&mut s, "mux-agent-1", 1, &["mux"]);
        let mut next_h = 10u32;
        s.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        loop {
            if drop1_rx.try_recv().is_ok() {
                return;
            }
            let mut buf = [0u8; 4096];
            match s.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => dec.feed(&buf[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(_) => return,
            }
            while let Ok(Some(f)) = dec.next_frame() {
                if f.ty != ty::REQUEST {
                    continue;
                }
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                let req = v["req"].as_u64().unwrap_or(0);
                match v["op"].as_str() {
                    Some("subscribe") => {
                        let id = v["id"].as_str().unwrap_or("").to_owned();
                        let role = v["role"].as_str().unwrap_or("").to_owned();
                        subs1.lock().unwrap().push((id.clone(), role.clone()));
                        let h = next_h;
                        next_h += 1;
                        if id == "observer@peer-b" {
                            // Offline subscribe: zero cols/rows -> Reconnecting(HostOffline, Some("peer-b")).
                            send_reply(
                                &mut s,
                                req,
                                serde_json::json!({
                                    "handle": h, "role": role, "seq": 0
                                }),
                            );
                        } else {
                            send_reply(
                                &mut s,
                                req,
                                serde_json::json!({
                                    "handle": h, "role": role, "seq": 1,
                                    "cols": 80, "rows": 24, "generation": 1
                                }),
                            );
                            send_link(
                                &mut s,
                                h,
                                serde_json::json!({
                                    "ev": "link", "state": "live", "host": "peer-a",
                                    "ns": "custom-ns", "terminal": "agent-coder", "generation": 1
                                }),
                            );
                            send_repaint(&mut s, h, 80, 24, format!("LIVE1-{id}").as_bytes());
                        }
                    }
                    _ => send_reply(&mut s, req, serde_json::json!({})),
                }
            }
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_target(&Target::socket(&primary_sock), wake.waker()).unwrap();
    sessions.connect_remote_socket(mux_sock.clone()).unwrap();

    let over_name = format!("{}@peer-a", "a".repeat(59));
    for bad in [
        "bad@@peer-a",
        "@peer-a",
        "coder@",
        "coder@-bad",
        "a/b@c",
        "--clear@peer-a",
        "-x@peer-a",
        "_foo@peer-a",
        ".foo@peer-a",
        "lead.dev@peer-a",
        "coder@box.1",
        over_name.as_str(),
    ] {
        assert!(
            matches!(
                sessions.attach_remote(bad),
                Err(RemoteAttachError::BadRequest(_))
            ),
            "expected BadRequest for malformed shorthand id {bad:?}"
        );
    }

    let id_live = "coder@peer-a";
    let id_off = "observer@peer-b";
    assert_eq!(
        sessions.attach_remote(id_live).unwrap(),
        RemoteAttachOutcome::Pending
    );
    assert_eq!(
        sessions.attach_remote_watch(id_off).unwrap(),
        RemoteAttachOutcome::Pending
    );

    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen(id_live)
            .is_some_and(|s| screen_text(s).contains("LIVE1-coder@peer-a"))
            && matches!(
                sessions.conn_state(id_off),
                Some(PanelConnState::Reconnecting {
                    reason: ReconnectReason::HostOffline,
                    host: Some(ref h),
                }) if h == "peer-b"
            )
    }));
    assert_eq!(
        sessions.default_title_for(id_live).as_deref(),
        Some("coder@peer-a")
    );
    assert_eq!(sessions.role(id_live), Some(Role::Attach));
    assert_eq!(sessions.role(id_off), Some(Role::Watch));
    {
        let subs = seen_subs.lock().unwrap();
        assert!(
            subs.contains(&(id_live.to_owned(), "attach".to_owned())),
            "must send verbatim <name>@<host> on the wire: {subs:?}"
        );
        assert!(
            subs.contains(&(id_off.to_owned(), "watch".to_owned())),
            "must send verbatim <name>@<host> watch on the wire: {subs:?}"
        );
    }

    // Drop mux #1: `coder@peer-a` transitions to `Reconnecting(BusDropped, Some("peer-a"))`.
    drop1_tx.send(()).unwrap();
    let _ = mux1.join();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        matches!(
            sessions.conn_state(id_live),
            Some(PanelConnState::Reconnecting {
                reason: ReconnectReason::BusDropped,
                host: Some(ref h),
            }) if h == "peer-a"
        )
    }));

    let _ = std::fs::remove_file(&mux_sock);
    let listener2 = UnixListener::bind(&mux_sock).unwrap();
    let (drop2_tx, drop2_rx) = mpsc::channel::<()>();
    let subs2 = Arc::clone(&seen_subs);
    let subs_before_recon = seen_subs.lock().unwrap().len();
    let mux2 = thread::spawn(move || {
        let (mut s, _) = listener2.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        send_welcome_with_features(&mut s, "mux-agent-2", 2, &["mux"]);
        let mut next_h = 30u32;
        s.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        loop {
            if drop2_rx.try_recv().is_ok() {
                return;
            }
            let mut buf = [0u8; 4096];
            match s.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => dec.feed(&buf[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(_) => return,
            }
            while let Ok(Some(f)) = dec.next_frame() {
                if f.ty != ty::REQUEST {
                    continue;
                }
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                let req = v["req"].as_u64().unwrap_or(0);
                match v["op"].as_str() {
                    Some("subscribe") => {
                        let id = v["id"].as_str().unwrap_or("").to_owned();
                        let role = v["role"].as_str().unwrap_or("").to_owned();
                        subs2.lock().unwrap().push((id.clone(), role.clone()));
                        let h = next_h;
                        next_h += 1;
                        send_reply(
                            &mut s,
                            req,
                            serde_json::json!({
                                "handle": h, "role": role, "seq": 1,
                                "cols": 80, "rows": 24, "generation": 2
                            }),
                        );
                        send_link(
                            &mut s,
                            h,
                            serde_json::json!({
                                "ev": "link", "state": "live", "host": "peer-a",
                                "ns": "custom-ns", "terminal": id, "generation": 2
                            }),
                        );
                        send_repaint(&mut s, h, 80, 24, format!("LIVE2-{id}-{role}").as_bytes());
                    }
                    _ => send_reply(&mut s, req, serde_json::json!({})),
                }
            }
        }
    });

    sessions.probe_with_reason(Some("retry"));
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions
            .screen(id_live)
            .is_some_and(|s| screen_text(s).contains("LIVE2-coder@peer-a-attach"))
            && sessions
                .screen(id_off)
                .is_some_and(|s| screen_text(s).contains("LIVE2-observer@peer-b-watch"))
    }));
    {
        let recon_subs: Vec<_> = seen_subs.lock().unwrap()[subs_before_recon..].to_vec();
        assert!(
            recon_subs.contains(&(id_live.to_owned(), "attach".to_owned())),
            "reconnect must preserve verbatim id + attach: {recon_subs:?}"
        );
        assert!(
            recon_subs.contains(&(id_off.to_owned(), "watch".to_owned())),
            "reconnect must preserve verbatim id + watch: {recon_subs:?}"
        );
    }

    sessions.kill(id_live);
    sessions.dismiss(id_off);
    assert!(sessions.screen(id_live).is_none());
    assert!(sessions.screen(id_off).is_none());

    let _ = drop2_tx.send(());
    drop(sessions);
    let _ = mux2.join();
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}

/// `News::Filled` reports per-drain `vt_errors` (while `SessionStats::vt_errors` tracks the
/// cumulative total, including pure malformed CSI sequences that change no cells), and
/// `News::Role` carries the wire `reason` (e.g. `Some("upgrade")`) without leaking it onto
/// subsequent RPC role transitions (`t152`).
#[test]
fn news_filled_reports_vt_errors_and_news_role_carries_wire_reason() {
    use std::sync::mpsc;
    use termd_client::TakeOptions;

    let scratch = ScratchDir::new("vtrole");
    let primary_sock = scratch.0.join("termd-prim.sock");
    let mux_sock = scratch.0.join("mux.sock");
    let (primary_server, primary_stop) = spawn_idle_primary(primary_sock.clone());

    let (step_tx, step_rx) = mpsc::channel::<&'static str>();
    let listener = UnixListener::bind(&mux_sock).unwrap();
    let mux = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut dec = FrameDecoder::default();
        let _ = read_frame(&mut s, &mut dec).unwrap();
        send_welcome_with_features(&mut s, "mux-vtrole", 1, &["mux", "take", "release"]);
        let mut h_term = 0u32;
        let mut seq = 2u64;
        s.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        loop {
            if h_term != 0 {
                while let Ok(step) = step_rx.try_recv() {
                    match step {
                        "bad_utf8" => {
                            seq += 1;
                            let _ = s.write_all(&frame::encode_output(
                                h_term,
                                seq,
                                &[0x80, 0xe2, 0x82, b'X'],
                            ));
                        }
                        "clean_after" => {
                            seq += 1;
                            let _ = s.write_all(&frame::encode_output(h_term, seq, b"-AFTER"));
                        }
                        "bad_csi_only" => {
                            seq += 1;
                            let _ = s.write_all(&frame::encode_output(h_term, seq, b"\x1b[:1m"));
                        }
                        "role_upgrade" => {
                            let _ = s.write_all(&frame::encode_json(
                                ty::EVENT,
                                h_term,
                                &serde_json::json!({
                                    "ev": "role", "role": "attach", "reason": "upgrade"
                                }),
                            ));
                        }
                        "role_plain_attach" => {
                            let _ = s.write_all(&frame::encode_json(
                                ty::EVENT,
                                h_term,
                                &serde_json::json!({
                                    "ev": "role", "role": "attach"
                                }),
                            ));
                        }
                        "role_same_upgrade" => {
                            let _ = s.write_all(&frame::encode_json(
                                ty::EVENT,
                                h_term,
                                &serde_json::json!({
                                    "ev": "role", "role": "attach", "reason": "upgrade"
                                }),
                            ));
                        }
                        "bad_utf8_then_drop" => {
                            seq += 1;
                            let mut burst =
                                frame::encode_output(h_term, seq, &[0x80, 0xe2, 0x82, b'Y']);
                            burst.extend_from_slice(&frame::encode_json(
                                ty::EVENT,
                                h_term,
                                &serde_json::json!({
                                    "ev": "link", "state": "reconnecting",
                                    "reason": "host_offline", "host": "peer-a"
                                }),
                            ));
                            let _ = s.write_all(&burst);
                        }
                        "reopen_clean" => {
                            let mut burst = frame::encode_json(
                                ty::EVENT,
                                h_term,
                                &serde_json::json!({
                                    "ev": "link", "state": "live", "host": "peer-a",
                                    "ns": "rs-wall", "terminal": "t-vt", "generation": 2
                                }),
                            );
                            burst.extend_from_slice(&frame::encode_repaint(
                                h_term,
                                RepaintHead {
                                    seq: seq + 1,
                                    cols: 80,
                                    rows: 24,
                                    flags: 0,
                                },
                                b"POST-RECON-CLEAN",
                            ));
                            let _ = s.write_all(&burst);
                        }
                        "stop" => return,
                        _ => {}
                    }
                }
            }
            let mut buf = [0u8; 4096];
            match s.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => dec.feed(&buf[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(_) => return,
            }
            while let Ok(Some(f)) = dec.next_frame() {
                if f.ty != ty::REQUEST {
                    continue;
                }
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                let req = v["req"].as_u64().unwrap_or(0);
                match v["op"].as_str() {
                    Some("subscribe") => {
                        h_term = 11;
                        send_reply(
                            &mut s,
                            req,
                            serde_json::json!({
                                "handle": h_term, "role": "attach", "seq": 1,
                                "cols": 80, "rows": 24, "generation": 1
                            }),
                        );
                        send_link(
                            &mut s,
                            h_term,
                            serde_json::json!({
                                "ev": "link", "state": "live", "host": "peer-a",
                                "ns": "rs-wall", "terminal": "t-vt", "generation": 1
                            }),
                        );
                        send_repaint(&mut s, h_term, 80, 24, b"CLEAN-OK");
                    }
                    Some("take") => {
                        send_reply(
                            &mut s,
                            req,
                            serde_json::json!({ "role": "own", "cols": 80, "rows": 24 }),
                        );
                    }
                    _ => send_reply(&mut s, req, serde_json::json!({})),
                }
            }
        }
    });

    let wake = Arc::new(WakeSignal::default());
    let mut sessions = Sessions::open_target(&Target::socket(&primary_sock), wake.waker()).unwrap();
    sessions.connect_remote_socket(mux_sock).unwrap();

    let rid = "peer-a/rs-wall/t-vt";
    assert_eq!(
        sessions.attach_remote(rid).unwrap(),
        RemoteAttachOutcome::Pending
    );

    // 1. Clean initial repaint -> vt_errors == 0.
    let mut initial_filled = None;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            if let News::Filled { id, vt_errors, .. } = n {
                if id == rid {
                    initial_filled = Some(vt_errors);
                }
            }
        }
        initial_filled.is_some()
            && sessions
                .screen(rid)
                .is_some_and(|s| screen_text(s).contains("CLEAN-OK"))
    }));
    assert_eq!(initial_filled, Some(0));
    assert_eq!(sessions.session(rid).unwrap().stats().vt_errors, 0);

    // 2. Malformed UTF-8 output -> News::Filled reports vt_errors == 2.
    step_tx.send("bad_utf8").unwrap();
    let mut bad_utf8_errs = 0u64;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            if let News::Filled { id, vt_errors, .. } = n {
                if id == rid {
                    bad_utf8_errs += vt_errors;
                }
            }
        }
        bad_utf8_errs == 2
    }));
    assert_eq!(sessions.session(rid).unwrap().stats().vt_errors, 2);

    // 3. Subsequent clean output -> per-drain vt_errors resets to 0; cumulative stats stays 2.
    step_tx.send("clean_after").unwrap();
    let mut clean_after_errs = None;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            if let News::Filled { id, vt_errors, .. } = n {
                if id == rid {
                    clean_after_errs = Some(vt_errors);
                }
            }
        }
        clean_after_errs.is_some()
            && sessions
                .screen(rid)
                .is_some_and(|s| screen_text(s).contains("-AFTER"))
    }));
    assert_eq!(clean_after_errs, Some(0));
    assert_eq!(sessions.session(rid).unwrap().stats().vt_errors, 2);

    // 4. Pure malformed CSI that draws no cells still emits News::Filled with vt_errors == 1.
    step_tx.send("bad_csi_only").unwrap();
    let mut csi_errs = 0u64;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            if let News::Filled { id, vt_errors, .. } = n {
                if id == rid {
                    csi_errs += vt_errors;
                }
            }
        }
        csi_errs == 1
    }));
    assert_eq!(sessions.session(rid).unwrap().stats().vt_errors, 3);

    // 5. `take_sync` -> Own with reason: None.
    sessions.take_sync(rid, &TakeOptions::default()).unwrap();
    let mut saw_own_none = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            if let News::Role {
                id,
                role: Role::Own,
                reason: None,
                ..
            } = n
            {
                if id == rid {
                    saw_own_none = true;
                }
            }
        }
        saw_own_none
    }));
    assert_eq!(sessions.session(rid).unwrap().role_reason(), None);

    // 6. Wire `EVENT role { role: "attach", reason: "upgrade" }` -> News::Role carries Some("upgrade").
    step_tx.send("role_upgrade").unwrap();
    let mut saw_upgrade = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            if let News::Role {
                id,
                role: Role::Attach,
                reason,
                ..
            } = n
            {
                if id == rid && reason.as_deref() == Some("upgrade") {
                    saw_upgrade = true;
                }
            }
        }
        saw_upgrade
    }));
    assert_eq!(
        sessions.session(rid).unwrap().role_reason(),
        Some("upgrade")
    );

    // 7. Subsequent `take_sync` clears `role_reason` so `"upgrade"` never leaks onto `Own`.
    sessions.take_sync(rid, &TakeOptions::default()).unwrap();
    let mut saw_own_cleared = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            if let News::Role {
                id,
                role: Role::Own,
                reason: None,
                ..
            } = n
            {
                if id == rid {
                    saw_own_cleared = true;
                }
            }
        }
        saw_own_cleared
    }));
    assert_eq!(sessions.session(rid).unwrap().role_reason(), None);

    // 8. Wire `EVENT role { role: "attach" }` without reason -> reason: None.
    step_tx.send("role_plain_attach").unwrap();
    let mut saw_plain_attach = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            if let News::Role {
                id,
                role: Role::Attach,
                reason: None,
                ..
            } = n
            {
                if id == rid {
                    saw_plain_attach = true;
                }
            }
        }
        saw_plain_attach
    }));

    // 9. Same-role `EVENT role { role: "attach", reason: "upgrade" }` still delivers reason: Some("upgrade").
    step_tx.send("role_same_upgrade").unwrap();
    let mut saw_same_role_upgrade = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            if let News::Role {
                id,
                role: Role::Attach,
                reason,
                ..
            } = n
            {
                if id == rid && reason.as_deref() == Some("upgrade") {
                    saw_same_role_upgrade = true;
                }
            }
        }
        saw_same_role_upgrade
    }));

    // 10. A second consecutive `EVENT role { role: "attach", reason: "upgrade" }` with no
    //     intervening `take` or plain `EVENT role` must also wake and emit `News::Role` immediately.
    step_tx.send("role_same_upgrade").unwrap();
    let mut saw_repeat_upgrade = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            if let News::Role {
                id,
                role: Role::Attach,
                reason,
                ..
            } = n
            {
                if id == rid && reason.as_deref() == Some("upgrade") {
                    saw_repeat_upgrade = true;
                }
            }
        }
        saw_repeat_upgrade
    }));

    // 11. Malformed UTF-8 followed immediately by `EVENT link reconnecting` in the same burst must
    //     drain `vt_errors == 2` on the leave-live `News::Filled` (never lost or misattributed to
    //     the clean post-reconnect `REPAINT`).
    step_tx.send("bad_utf8_then_drop").unwrap();
    let mut drop_vt_errs = 0u64;
    let mut saw_reconnecting = false;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            match n {
                News::Filled { id, vt_errors, .. } if id == rid => {
                    drop_vt_errs += vt_errors;
                }
                News::ConnState {
                    id,
                    state: PanelConnState::Reconnecting { .. },
                } if id == rid => {
                    saw_reconnecting = true;
                }
                _ => {}
            }
        }
        saw_reconnecting && drop_vt_errs == 2
    }));
    assert_eq!(sessions.session(rid).unwrap().stats().vt_errors, 5);

    step_tx.send("reopen_clean").unwrap();
    let mut post_recon_errs = None;
    assert!(wake.wait_until(Duration::from_secs(5), || {
        let (_, news) = sessions.pump();
        for n in news {
            if let News::Filled { id, vt_errors, .. } = n {
                if id == rid {
                    post_recon_errs = Some(vt_errors);
                }
            }
        }
        post_recon_errs.is_some()
            && sessions
                .screen(rid)
                .is_some_and(|s| screen_text(s).contains("POST-RECON-CLEAN"))
    }));
    assert_eq!(
        post_recon_errs,
        Some(0),
        "pre-disconnect vt_errors must not leak into clean post-reconnect REPAINT"
    );
    assert_eq!(sessions.session(rid).unwrap().stats().vt_errors, 5);

    let _ = step_tx.send("stop");
    drop(sessions);
    let _ = mux.join();
    primary_stop.store(true, Ordering::Release);
    let _ = primary_server.join();
}
