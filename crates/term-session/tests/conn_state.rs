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
    ReconnectReason, Role, SessionHub, Sessions, Subscribe, Target,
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

    let dropped_at = Instant::now();
    drop_tx.send(()).unwrap();
    assert!(wake.wait_until(Duration::from_millis(500), || {
        sess.pump();
        matches!(
            sess.conn_state(),
            PanelConnState::Reconnecting {
                reason: ReconnectReason::BusDropped,
                ..
            }
        ) && is_screen_completely_blank(sess.screen())
    }));
    assert!(
        dropped_at.elapsed() < Duration::from_millis(500),
        "drop waited on DEC 2026 sync hold: {:?}",
        dropped_at.elapsed()
    );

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

        // Wait until rescue is triggered; refuse any immediate watcher probe before rescue.
        listener.set_nonblocking(true).unwrap();
        loop {
            if rescue_rx.try_recv().is_ok() {
                break;
            }
            if let Ok((mut s, _)) = listener.accept() {
                let _ = s.write_all(&frame::encode_json(
                    ty::ERROR,
                    0,
                    &WireError::new(code::BRAIN_FAILED, "brain crashed 5 times; rescue needed"),
                ));
            } else {
                thread::sleep(Duration::from_millis(5));
            }
        }
        listener.set_nonblocking(false).unwrap();

        // Simulate `SIGHUP` brain start: write a line to `log_path` so `inotify`/`kqueue` wakes
        // the watcher immediately without any timer!
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(&log_for_server)
            .unwrap();
        f.write_all(b"brain started: pid 9999 (generation 2)\n")
            .unwrap();
        drop(f);

        // Connection 2: rescued brain!
        let (mut s2, _) = listener.accept().unwrap();
        let mut dec2 = FrameDecoder::default();
        let _ = read_frame(&mut s2, &mut dec2).unwrap();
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

    // Re-bind the socket; `inotify`/`kqueue` wakes the watcher immediately!
    let t_rebind = Instant::now();
    rebind_tx.send(()).unwrap();
    assert!(wake.wait_until(Duration::from_secs(5), || {
        sessions.pump();
        sessions.take_reconnected().is_some()
    }));
    assert!(
        t_rebind.elapsed() < Duration::from_secs(2),
        "fs_watch took too long to notice returning socket: {:?}",
        t_rebind.elapsed()
    );
    assert!(!sessions.primary_gone());

    drop(sessions);
    server.join().unwrap();
}
