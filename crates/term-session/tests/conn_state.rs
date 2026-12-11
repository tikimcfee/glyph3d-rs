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
    code, HubOptions, LostReason, News, PanelConnState, PanelExitInfo, ReconnectReason, Role,
    Sessions, TakeOptions, Target, WelcomeExt,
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
        conn: None,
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
                News::State { id, state }
                    if id == "t1" && state.you.role == Role::Attach && state.owner.is_none() =>
                {
                    saw_role = true;
                }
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

        rebind_rx.recv_timeout(Duration::from_secs(15)).unwrap();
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
    assert!(wake.wait_until(Duration::from_secs(15), || {
        let (_, news) = sessions.pump();
        news.iter()
            .any(|n| matches!(n, News::Disconnected { code: Some(c), .. } if c == code::EXITING))
    }));
    assert!(sessions.primary_gone());

    // Re-bind the socket; `inotify`/`kqueue` wakes the watcher without polling.
    rebind_tx.send(()).unwrap();
    assert!(wake.wait_until(Duration::from_secs(15), || {
        sessions.pump();
        sessions.take_reconnected().is_some()
    }));
    assert!(!sessions.primary_gone());

    drop(sessions);
    server.join().unwrap();
}

/// Deterministic repro of the macOS/Unix load race where a returning daemon executes `bind(2)`
/// (creating the socket inode and emitting the sole directory event) and is preempted before
/// calling `listen(2)` (which emits no filesystem event). Without bounded interruptible retry
/// over the `bind()`-to-`listen()` window, `SocketWatcher` exhausts bare `yield_now()` in
/// microseconds and parks forever in `kevent()`/`poll()`.
#[test]
fn sessions_fs_watch_recovers_when_socket_bound_before_listen() {
    use std::os::fd::FromRawFd as _;
    use std::os::unix::ffi::OsStrExt as _;

    fn bind_unlistening_unix_socket(path: &std::path::Path) -> libc::c_int {
        // SAFETY: creating an AF_UNIX stream socket via libc is standard and checked below.
        let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
        assert!(
            fd >= 0,
            "socket failed: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: zero-initializing `sockaddr_un` is valid; path length is checked before copy.
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let bytes = path.as_os_str().as_bytes();
        assert!(bytes.len() < addr.sun_path.len(), "socket path too long");
        for (dst, &b) in addr.sun_path.iter_mut().zip(bytes.iter()) {
            *dst = b as libc::c_char;
        }
        let len = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1)
            as libc::socklen_t;
        // SAFETY: `fd` is a valid AF_UNIX socket and `addr` has `len` initialized bytes.
        let rc = unsafe {
            libc::bind(
                fd,
                (&addr as *const libc::sockaddr_un).cast::<libc::sockaddr>(),
                len,
            )
        };
        assert_eq!(rc, 0, "bind failed: {}", std::io::Error::last_os_error());
        fd
    }

    let scratch = ScratchDir::new("fswbl");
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
            &mock_welcome("ret-bl-1", 1, false),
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

        drop(listener1);
        let _ = fs::remove_file(&sock_for_server);
        s1.write_all(&frame::encode_json(
            ty::ERROR,
            0,
            &WireError::new(code::EXITING, "stopped"),
        ))
        .unwrap();
        drop(s1);

        rebind_rx.recv_timeout(Duration::from_secs(15)).unwrap();
        // Split `bind(2)` from `listen(2)` to deterministically reproduce scheduler preemption
        // between socket inode creation (which fires the sole directory watch event) and `listen`.
        let raw_fd = bind_unlistening_unix_socket(&sock_for_server);
        thread::sleep(Duration::from_millis(40));
        // SAFETY: `raw_fd` is a bound AF_UNIX stream socket owned exclusively by this thread.
        let rc = unsafe { libc::listen(raw_fd, 16) };
        assert_eq!(rc, 0, "listen failed: {}", std::io::Error::last_os_error());
        // SAFETY: `raw_fd` is now a listening AF_UNIX socket with unique ownership.
        let listener2 = unsafe { UnixListener::from_raw_fd(raw_fd) };
        let (mut s2, _) = listener2.accept().unwrap();
        let mut dec2 = FrameDecoder::default();
        let _ = read_frame(&mut s2, &mut dec2).unwrap();
        s2.write_all(&frame::encode_json(
            ty::WELCOME,
            0,
            &mock_welcome("ret-bl-2", 1, false),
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
    assert!(wake.wait_until(Duration::from_secs(15), || {
        let (_, news) = sessions.pump();
        news.iter()
            .any(|n| matches!(n, News::Disconnected { code: Some(c), .. } if c == code::EXITING))
    }));
    assert!(sessions.primary_gone());

    rebind_tx.send(()).unwrap();
    assert!(
        wake.wait_until(Duration::from_secs(15), || {
            sessions.pump();
            sessions.take_reconnected().is_some()
        }),
        "watcher must recover even when bind(2) precedes listen(2) across a scheduler slice"
    );
    assert!(!sessions.primary_gone());

    drop(sessions);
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

/// Starts a minimal local primary `g3d-termd` mock socket that accepts connections and serves an
/// empty terminal list.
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
            if let News::State { id, state } = n {
                if id == "gx-alpha" {
                    if state.you.role == Role::Own {
                        saw_own = true;
                    }
                    if state.cols == 110 && state.rows == 35 {
                        saw_resized = true;
                    }
                }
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
        let mut extra_listener = Some(extra_listener);
        {
            let (mut s, _) = extra_listener.as_ref().unwrap().accept().unwrap();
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
                            assert_eq!(phase_rx.recv_timeout(Duration::from_secs(15)), Ok("exit"));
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
                                phase_rx.recv_timeout(Duration::from_secs(15)),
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
                                phase_rx.recv_timeout(Duration::from_secs(15)),
                                Ok("drop_extra")
                            );
                            // Drop listener and unlink socket BEFORE closing `s` so the client's
                            // reconnect immediately sees `ENOENT` instead of racing into the
                            // listener's unaccepted backlog.
                            drop(extra_listener.take());
                            let _ = std::fs::remove_file(&extra_sock_bg);
                            // Clean EOF without `brain_failed`.
                            break;
                        }
                    }
                    _ => send_reply(&mut s, req, serde_json::json!({})),
                }
            }
        }
        drop(extra_listener.take());
        let _ = std::fs::remove_file(&extra_sock_bg);

        // Wait until client verified the `[exited]` card on extra-ns drop, then restart `agents`
        // termd with `agent-coder` alive again.
        assert_eq!(
            phase_rx.recv_timeout(Duration::from_secs(15)),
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
    assert!(wake.wait_until(Duration::from_secs(15), || {
        sessions.pump();
        sessions
            .screen("gx-coder")
            .is_some_and(|s| screen_text(s).contains("GEN1-LIVE"))
    }));

    // 1. Process exits -> stays mounted as cleared dismissible `[exited]` card.
    phase_tx.send("exit").unwrap();
    assert!(wake.wait_until(Duration::from_secs(15), || {
        sessions.pump();
        sessions
            .conn_state("gx-coder")
            .is_some_and(PanelConnState::is_dismissible_ended)
    }));

    // 2. `status_follow` announces live `agent-coder` while `[exited]` card is still in `self.live`:
    //    `take_external_appeared()` MUST return `gx-coder` so host can adopt & swap in place!
    phase_tx.send("status_resume").unwrap();
    let mut appeared = Vec::new();
    assert!(wake.wait_until(Duration::from_secs(15), || {
        sessions.pump();
        appeared.extend(sessions.take_external_appeared());
        appeared.iter().any(|id| id == "gx-coder")
    }));
    sessions.adopt("gx-coder").unwrap();
    assert!(wake.wait_until(Duration::from_secs(15), || {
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
    assert!(wake.wait_until(Duration::from_secs(15), || {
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
    assert!(wake.wait_until(Duration::from_secs(15), || {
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

    // Viewer B observes wall-a via `News::State` and `Sessions::owner`.
    let mut saw_owner_a = false;
    assert!(wake_b.wait_until(Duration::from_secs(5), || {
        let (_, news) = sess_b.pump();
        for n in news {
            if let News::State { id, state } = n {
                if id == wid
                    && state
                        .owner
                        .as_ref()
                        .is_some_and(|o| o.client == "wall-a" && !o.transient)
                {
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

    // Transient `take_sync` returns `TakeReply`; authoritative `EVENT state` updates
    // `is_transient_owner` on `pump()` (single-writer rule). A lease the caller asked for
    // itself is the caller's to keep or let go: never cached for a recall.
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
    assert!(wake_b.wait_until(Duration::from_secs(5), || {
        sess_b.pump();
        sess_b.is_transient_owner(&wid)
    }));
    assert!(
        sess_b.cached_lease(&wid).is_none(),
        "the caller's lease is not cached"
    );

    // Advisory viewport + interactive input + sync barrier -> wall-a hears `News::State` with owner + writer.
    sess_b.viewport(&wid, 64, 22);
    sess_b.paste(&wid, "hello\n");
    let _ = sess_b.sync_input(&wid).unwrap();

    let mut saw_owner_b = false;
    let mut saw_writer_b = false;
    assert!(wake_a.wait_until(Duration::from_secs(5), || {
        let (_, news) = sess_a.pump();
        for n in news {
            if let News::State { id, state } = n {
                if id == tid {
                    if state
                        .owner
                        .as_ref()
                        .is_some_and(|o| o.client == "viewer-b" && o.transient)
                    {
                        saw_owner_b = true;
                    }
                    if state
                        .last_writer
                        .as_ref()
                        .is_some_and(|w| w.client == "viewer-b")
                    {
                        saw_writer_b = true;
                    }
                }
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

/// Live attach/detach/reattach of extra namespaces (`t120`).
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
