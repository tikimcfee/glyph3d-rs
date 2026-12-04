//! End-to-end worker test replaying the live `agy` fullscreen resize trace against
//! a mock `g3d-termd`:
//!
//! 1. Terminal has a full screen (~1,600 non-space chars).
//! 2. Window requests a primary-screen grow resize (`send_resize`).
//! 3. Daemon sends `Event::Size`, immediately followed in the same write by its
//!    protocol-1.6 scrollback `Event::Repaint` and `agy`'s erase (`ESC[J`) wiping
//!    the screen down to a 34-char status line.
//! 4. ~280 ms later, `agy` sends `ESC[2J ESC[3J` + a 34-char framed spinner tick.
//! 5. ~310 ms after resize (past the old 300 ms hold), `agy` opens a DEC 2026
//!    synchronized output frame (`ESC[?2026h`) with only the first 98 chars,
//!    pauses 35 ms, then writes the full 2,000-char repainted screen + `ESC[?2026l`.
//!
//! No published snapshot may ever show a blank or mid-sync-frame screen (< 40%
//! of pre-resize text), and the final published screen must carry the full repaint.

use std::fs;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use term_cells::Screen;
use term_session::{HubOptions, SessionHub, Target};
use termd_client::frame::{self, ty, Frame, FrameDecoder, RepaintHead};

static NEXT: AtomicUsize = AtomicUsize::new(1);

struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new() -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/g3d-rr-{}-{n}", std::process::id()));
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

fn screen_text_weight(screen: &Screen) -> usize {
    screen
        .cells
        .iter()
        .filter(|c| c.width > 0 && c.content > ' ' as u32)
        .count()
}

fn full_screen_payload(rows: usize, marker: char) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"\x1b[H\x1b[2J");
    let line: String = std::iter::repeat_n(marker, 60).collect();
    for r in 0..rows {
        out.extend_from_slice(format!("row-{r:02} {line}\r\n").as_bytes());
    }
    out
}

#[test]
fn post_resize_repaint_and_delayed_sync_frame_never_publish_blank_screen() {
    let scratch = Scratch::new();
    let listener = UnixListener::bind(scratch.socket()).expect("bind mock socket");

    let initial_payload = full_screen_payload(24, 'A');
    let repainted_payload = full_screen_payload(30, 'B');

    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept client");
        let mut reader = stream.try_clone().expect("clone mock stream");
        let writer = Arc::new(Mutex::new(stream));
        let mut dec = FrameDecoder::default();

        let _hello = read_frame(&mut reader, &mut dec).expect("hello");
        {
            let mut w = writer.lock().expect("mock sock mutex");
            w.write_all(&frame::encode_json(
                ty::WELCOME,
                0,
                &serde_json::json!({
                    "proto": [1, 8],
                    "daemon": "g3d-termd/mock",
                    "engine": "mock-vt",
                    "ns": "mock",
                    "features": ["raw", "view", "status", "key", "paste", "paste_stream", "mouse"],
                    "max_frame": 16 << 20,
                    "instance": "mock-rr",
                    "generation": 1,
                }),
            ))
            .expect("send welcome");
        }

        let mut seq: u64 = 1;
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
                    let mut w = writer.lock().expect("mock sock mutex");
                    w.write_all(&frame::encode_json(
                        ty::REPLY,
                        0,
                        &serde_json::json!({
                            "req": req,
                            "ok": true,
                            "handle": 1,
                            "cols": 100,
                            "rows": 36,
                            "role": "own",
                            "seq": seq,
                        }),
                    ))
                    .expect("sub reply");
                    let head = RepaintHead {
                        cols: 100,
                        rows: 36,
                        seq,
                        flags: 0,
                    };
                    w.write_all(&frame::encode_repaint(1, head, &initial_payload))
                        .expect("initial repaint");
                }
                "resize" => {
                    let cols = val["cols"].as_u64().unwrap_or(212) as u16;
                    let rows = val["rows"].as_u64().unwrap_or(81) as u16;
                    {
                        let mut w = writer.lock().expect("mock sock mutex");
                        w.write_all(&frame::encode_json(
                            ty::REPLY,
                            0,
                            &serde_json::json!({ "req": req, "ok": true }),
                        ))
                        .expect("resize reply");
                        // Size + protocol-1.6 primary-grow Repaint + agy's immediate erase
                        // arriving back-to-back in the same burst (mirrors live t1.trace).
                        w.write_all(&frame::encode_json(
                            ty::EVENT,
                            1,
                            &serde_json::json!({ "ev": "size", "cols": cols, "rows": rows }),
                        ))
                        .expect("size event");
                        let head = RepaintHead {
                            cols,
                            rows,
                            seq,
                            flags: 0,
                        };
                        w.write_all(&frame::encode_repaint(1, head, &initial_payload))
                            .expect("post-grow repaint");
                        seq += 1;
                        w.write_all(&frame::encode_output(
                            1,
                            seq,
                            b"\x1b[?2026h\x1b[H\x1b[Jspinner status line here\x1b[?2026l",
                        ))
                        .expect("erase output");
                    }

                    // Spawn timed continuation mirroring agy on a large conversation:
                    // +280 ms: clear2J+clear3J + tiny 34-char spinner frame
                    // +310 ms: open DEC 2026 frame with only first 98 chars
                    // +345 ms: rest of full repainted screen + end DEC 2026 frame
                    let w_bg = Arc::clone(&writer);
                    let repaint_full = repainted_payload.clone();
                    let mut seq_bg = seq;
                    thread::spawn(move || {
                        thread::sleep(Duration::from_millis(280));
                        seq_bg += 1;
                        {
                            let mut w = w_bg.lock().expect("mock sock mutex");
                            let _ = w.write_all(&frame::encode_output(
                                1,
                                seq_bg,
                                b"\x1b[2J\x1b[3J\x1b[?2026h\x1b[H\x1b[Jspinner status line 280ms\x1b[?2026l",
                            ));
                        }
                        thread::sleep(Duration::from_millis(30));
                        seq_bg += 1;
                        {
                            let mut w = w_bg.lock().expect("mock sock mutex");
                            let _ = w.write_all(&frame::encode_output(
                                1,
                                seq_bg,
                                b"\x1b[?2026h\x1b[Hheader-chunk-first-98-bytes-of-open-sync-frame",
                            ));
                        }
                        thread::sleep(Duration::from_millis(35));
                        seq_bg += 1;
                        let mut end_chunk = repaint_full;
                        end_chunk.extend_from_slice(b"\x1b[?2026l");
                        {
                            let mut w = w_bg.lock().expect("mock sock mutex");
                            let _ = w.write_all(&frame::encode_output(1, seq_bg, &end_chunk));
                        }
                    });
                }
                "unsubscribe" => {
                    let mut w = writer.lock().expect("mock sock mutex");
                    let _ = w.write_all(&frame::encode_json(
                        ty::REPLY,
                        0,
                        &serde_json::json!({ "req": req, "ok": true }),
                    ));
                    break;
                }
                _ => {
                    let mut w = writer.lock().expect("mock sock mutex");
                    let _ = w.write_all(&frame::encode_json(
                        ty::REPLY,
                        0,
                        &serde_json::json!({ "req": req, "ok": true }),
                    ));
                }
            }
        }
    });

    let hub = SessionHub::connect_with(
        &Target::socket(scratch.socket()),
        HubOptions::default(),
        Arc::new(|| {}),
    )
    .expect("connect hub");
    let mut sess = hub.attach_owner("t1", None).expect("attach t1");

    // Wait for initial screen (~1,584 visible non-space chars) to publish.
    let start = Instant::now();
    while screen_text_weight(sess.screen()) < 1000 {
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "timed out waiting for initial screen"
        );
        sess.pump();
        thread::sleep(Duration::from_millis(2));
    }
    let before_weight = screen_text_weight(sess.screen());
    assert!(before_weight >= 1000, "initial weight={before_weight}");

    // Trigger fullscreen resize and observe every published screen until the
    // repainted 'B' screen lands.
    sess.send_resize(212, 81);
    let mut observed: Vec<(u128, usize, u64)> = Vec::new();
    let mut last_gen = sess.screen().generation;
    let t_req = Instant::now();
    let mut saw_final_repaint = false;
    while t_req.elapsed() < Duration::from_secs(2) {
        sess.pump();
        let g = sess.screen().generation;
        if g != last_gen {
            last_gen = g;
            let w = screen_text_weight(sess.screen());
            observed.push((t_req.elapsed().as_millis(), w, g));
            let has_b = sess.screen().cells.iter().any(|c| c.content == 'B' as u32);
            if has_b && w >= 1500 {
                saw_final_repaint = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(2));
    }

    assert!(
        saw_final_repaint,
        "did not observe final repainted screen; observed={observed:?}"
    );
    for &(ms, weight, gen) in &observed {
        assert!(
            weight * 5 >= before_weight * 2,
            "published blank/mid-frame flash at {ms} ms (gen={gen}): weight={weight} vs before={before_weight}; all={observed:?}"
        );
    }

    drop(sess);
    drop(hub);
    let _ = server.join();
}
