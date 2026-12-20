//! Per-terminal paste isolation and FIFO ordering against a mock daemon.
//!
//! `g3d-termd` never fails a paste with `input_full`: if a terminal's program is not reading,
//! `termd.paste` blocks waiting for the PTY to drain. A blocked paste on terminal A must keep A's
//! own subsequent keys strictly behind the paste, while never blocking keys on terminal B or
//! `send_kill` (including killing A itself).

use std::fs;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

use term_session::{HubOptions, Role, SessionHub, SubscribeMode, Target};
use termd_client::frame::{self, ty, Frame, FrameDecoder, RepaintHead};
use termd_client::{Key, KeyAction};

static NEXT: AtomicUsize = AtomicUsize::new(1);

struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new() -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/g3d-pi-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create scratch dir");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
        Self { dir }
    }

    fn socket(&self) -> PathBuf {
        self.dir.join("termd.sock")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn read_frame(sock: &mut UnixStream, dec: &mut FrameDecoder) -> Option<Frame> {
    let mut buf = [0u8; 4096];
    loop {
        if let Some(f) = dec.next_frame().expect("well-formed frame") {
            return Some(f);
        }
        match sock.read(&mut buf) {
            Ok(0) | Err(_) => return None,
            Ok(n) => dec.feed(&buf[..n]),
        }
    }
}

fn send_reply(sock: &Arc<Mutex<UnixStream>>, body: &serde_json::Value) {
    let mut s = sock.lock().expect("mock sock mutex");
    let _ = s.write_all(&frame::encode_json(ty::REPLY, 0, body));
}

#[test]
fn blocked_paste_on_one_terminal_does_not_block_other_terminals_or_kill() {
    let scratch = Scratch::new();
    let listener = UnixListener::bind(scratch.socket()).expect("bind mock socket");

    let (events_tx, events_rx) = mpsc::channel::<String>();
    let (release_paste_tx, release_paste_rx) = mpsc::channel::<()>();

    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept client");
        let mut reader = stream.try_clone().expect("clone mock stream");
        let writer = Arc::new(Mutex::new(stream));
        let mut dec = FrameDecoder::default();

        // Handshake
        let _hello = read_frame(&mut reader, &mut dec).expect("hello");
        {
            let mut w = writer.lock().expect("mock sock mutex");
            w.write_all(&frame::encode_json(
                ty::WELCOME,
                0,
                &serde_json::json!({
                    "proto": [1, 6],
                    "daemon": "g3d-termd/mock",
                    "engine": "mock-vt",
                    "ns": "mock",
                    "features": ["raw", "view", "status", "key", "paste", "paste_stream", "mouse"],
                    "max_frame": 16 << 20,
                    "instance": "mock-paste",
                    "generation": 1,
                }),
            ))
            .expect("send welcome");
        }

        let release_rx = Arc::new(Mutex::new(Some(release_paste_rx)));

        while let Some(frame) = read_frame(&mut reader, &mut dec) {
            if frame.ty != ty::REQUEST {
                continue;
            }
            let val: serde_json::Value =
                serde_json::from_slice(&frame.payload).expect("request json");
            let req = val["req"].as_u64().expect("req id");
            let op = val["op"].as_str().unwrap_or("");

            match op {
                "subscribe" => {
                    let id = val["id"].as_str().unwrap_or("");
                    let handle: u32 = if id == "term-a" { 1 } else { 2 };
                    send_reply(
                        &writer,
                        &serde_json::json!({
                            "req": req,
                            "ok": true,
                            "handle": handle,
                            "role": "own",
                            "seq": 0,
                            "cols": 80,
                            "rows": 24,
                        }),
                    );
                    let mut w = writer.lock().expect("mock sock mutex");
                    let _ = w.write_all(&frame::encode_repaint(
                        handle,
                        RepaintHead {
                            seq: 1,
                            cols: 80,
                            rows: 24,
                            flags: 0,
                        },
                        b"",
                    ));
                }
                "paste" => {
                    let handle = val["handle"].as_u64().unwrap_or(0);
                    let text_len = val["text"].as_str().map_or(0, str::len);
                    let _ = events_tx.send(format!("paste-start:{handle}"));
                    if handle == 1 {
                        // Hold handle 1's paste reply until the test releases it, simulating a
                        // blocked PTY write on term-a.
                        let writer_bg = Arc::clone(&writer);
                        let events_bg = events_tx.clone();
                        let rx = release_rx.lock().expect("rx mutex").take();
                        thread::spawn(move || {
                            if let Some(rx) = rx {
                                let _ = rx.recv();
                            }
                            let _ = events_bg.send(format!("paste-reply:{handle}"));
                            send_reply(
                                &writer_bg,
                                &serde_json::json!({
                                    "req": req,
                                    "ok": true,
                                    "written": text_len,
                                }),
                            );
                        });
                    } else {
                        send_reply(
                            &writer,
                            &serde_json::json!({"req": req, "ok": true, "written": text_len}),
                        );
                    }
                }
                "key" => {
                    let handle = val["handle"].as_u64().unwrap_or(0);
                    let key_text = val["text"].as_str().unwrap_or("");
                    let _ = events_tx.send(format!("key:{handle}:{key_text}"));
                    send_reply(
                        &writer,
                        &serde_json::json!({"req": req, "ok": true, "written": key_text.len()}),
                    );
                }
                "kill" => {
                    let id = val["id"].as_str().unwrap_or("");
                    let _ = events_tx.send(format!("kill:{id}"));
                    send_reply(&writer, &serde_json::json!({"req": req, "ok": true}));
                }
                _ => {
                    send_reply(&writer, &serde_json::json!({"req": req, "ok": true}));
                }
            }
        }
    });

    let hub = SessionHub::connect_with(
        &Target::socket(scratch.socket()),
        HubOptions {
            subscribe_mode: SubscribeMode::Raw,
            ..HubOptions::new(term_session::PublishPace::Taken)
        },
        Arc::new(|| {}),
    )
    .expect("connect mock hub");

    let sess_a = hub
        .attach_with_role("term-a", Role::Own, Some((80, 24)), 0)
        .expect("attach term-a");
    let sess_b = hub
        .attach_with_role("term-b", Role::Own, Some((80, 24)), 0)
        .expect("attach term-b");

    // 1. Start a paste on term-a (the mock holds its reply) and queue a follow-up key on term-a.
    sess_a.send_paste("BIG-PASTE-PAYLOAD".repeat(1024));
    sess_a.send_key(Key {
        code: "KeyA".into(),
        key: "a".into(),
        text: "a".into(),
        action: Some(KeyAction::Press),
        ..Key::default()
    });

    // 2. While term-a's paste is blocked, send a key to term-b AND send_kill for term-a.
    sess_b.send_key(Key {
        code: "KeyB".into(),
        key: "b".into(),
        text: "b".into(),
        action: Some(KeyAction::Press),
        ..Key::default()
    });
    hub.send_kill("term-a");

    // Wait for paste-start:1, key:2:b, and kill:term-a BEFORE releasing term-a's paste!
    let mut while_blocked = Vec::new();
    while while_blocked.len() < 3 {
        let ev = events_rx
            .recv_timeout(Duration::from_secs(3))
            .unwrap_or_else(|e| {
                panic!(
                    "blocked paste on term-a stalled term-b key or send_kill ({e}); seen so far: {while_blocked:?}"
                )
            });
        assert_ne!(
            ev, "key:1:a",
            "term-a's follow-up key overtook its own blocked paste! seen: {while_blocked:?}"
        );
        while_blocked.push(ev);
    }
    assert!(
        while_blocked.contains(&"paste-start:1".to_string()),
        "{while_blocked:?}"
    );
    assert!(
        while_blocked.contains(&"key:2:b".to_string()),
        "{while_blocked:?}"
    );
    assert!(
        while_blocked.contains(&"kill:term-a".to_string()),
        "{while_blocked:?}"
    );

    // 3. Now release term-a's blocked paste and verify term-a's follow-up key arrives strictly
    // after the paste reply completes.
    release_paste_tx.send(()).expect("release paste");
    let mut after_release = Vec::new();
    while after_release.len() < 2 {
        let ev = events_rx
            .recv_timeout(Duration::from_secs(3))
            .unwrap_or_else(|e| {
                panic!("term-a's held follow-up key never arrived after paste finished ({e}); got {after_release:?}")
            });
        after_release.push(ev);
    }
    assert_eq!(after_release, ["paste-reply:1", "key:1:a"]);

    drop(sess_a);
    drop(sess_b);
    drop(hub);
    server.join().expect("mock server thread");
}
