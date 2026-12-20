//! End-to-end worker test verifying the two coalescer guarantees against a mock
//! `g3d-termd` without any wall-clock race before the sync frame opens:
//!
//! 1. Terminal has a full screen (~1,584 non-space chars).
//! 2. Window requests a primary-screen grow resize (`send_resize`).
//! 3. Daemon sends `Event::Size`, immediately followed in the SAME burst by its
//!    protocol-1.6 scrollback `Event::Repaint` (`mark_immediate`) and an erase +
//!    open DEC 2026 synchronized output frame (`ESC[?2026h` + first chunk).
//!    Because the frame opens in the same burst with no pre-frame sleep,
//!    `sync_output` is deterministically active before either
//!    `resize_redraw_quiet` or `resize_redraw_max` can elapse.
//! 4. The mock keeps that DEC 2026 frame open past `resize_redraw_max`
//!    (`250 ms` > `200 ms`, well under `sync_timeout = 5 s`), then closes it with
//!    the full repainted screen (`ESC[?2026l`).
//!
//! Guarantees verified:
//! - Stale `immediate` from `Event::Repaint` never publishes through the hold.
//! - Neither `resize_redraw_quiet` nor `resize_redraw_max` expiry ever tears an
//!   open DEC 2026 sync frame.
//! - Closing the frame (`ESC[?2026l`) publishes the complete repainted screen.

use std::fs;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use term_cells::Screen;
use term_session::{CoalescePolicy, HubOptions, Role, SessionHub, SubscribeMode, Target};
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
fn post_resize_repaint_and_open_sync_frame_never_publish_mid_frame() {
    let scratch = Scratch::new();
    let listener = UnixListener::bind(scratch.socket()).expect("bind mock socket");

    let initial_payload = full_screen_payload(24, 'A');
    let repainted_payload = full_screen_payload(30, 'B');
    let (frame_opened_tx, frame_opened_rx) = mpsc::channel::<()>();
    let (close_frame_tx, close_frame_rx) = mpsc::channel::<()>();

    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept client");
        let mut reader = stream.try_clone().expect("clone mock stream");
        let writer = Arc::new(Mutex::new(stream));
        let mut dec = FrameDecoder::default();
        let close_rx = Arc::new(Mutex::new(Some(close_frame_rx)));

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
                        // Size + protocol-1.6 primary-grow Repaint (`mark_immediate`) +
                        // erase + open DEC 2026 sync frame in one atomic write: no
                        // pre-frame sleep, so `sync_output` is guaranteed true before
                        // `resize_redraw_quiet` or `resize_redraw_max` can elapse.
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
                            b"\x1b[?2026h\x1b[H\x1b[2J\x1b[Jmid-frame-blank-header",
                        ))
                        .expect("open sync frame");
                    }
                    let _ = frame_opened_tx.send(());

                    // Wait for the test to verify nothing published mid-frame past
                    // `resize_redraw_max`, then close the DEC 2026 frame with the
                    // full repainted screen.
                    let w_bg = Arc::clone(&writer);
                    let repaint_full = repainted_payload.clone();
                    let rx_opt = close_rx.lock().expect("close_rx mutex").take();
                    let seq_end = seq + 1;
                    thread::spawn(move || {
                        if let Some(rx) = rx_opt {
                            let _ = rx.recv();
                        }
                        let mut end_chunk = repaint_full;
                        end_chunk.extend_from_slice(b"\x1b[?2026l");
                        let mut w = w_bg.lock().expect("mock sock mutex");
                        let _ = w.write_all(&frame::encode_output(1, seq_end, &end_chunk));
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

    // Short resize_redraw_max (60 ms) + generous sync_timeout (5 s) so the test
    // deterministically crosses both resize_redraw_quiet (20 ms) and
    // resize_redraw_max (60 ms) while the DEC 2026 frame is open, even under load.
    let hub = SessionHub::connect_with(
        &Target::socket(scratch.socket()),
        HubOptions {
            coalesce: CoalescePolicy {
                resize_redraw_max: Duration::from_millis(60),
                sync_timeout: Duration::from_secs(5),
                ..CoalescePolicy::default()
            },
            subscribe_mode: SubscribeMode::Raw,
            ..HubOptions::new(term_session::PublishPace::Taken)
        },
        Arc::new(|| {}),
    )
    .expect("connect hub");
    let mut sess = hub
        .attach_with_role("t1", Role::Own, None, 0)
        .expect("attach t1");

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

    // Trigger fullscreen resize and wait until the mock has written the atomic
    // Size + Repaint + open DEC 2026 frame burst.
    sess.send_resize(212, 81);
    frame_opened_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("mock daemon received resize and opened sync frame");

    // Hold the DEC 2026 frame open for 120 ms (past both 20 ms quiet and 60 ms
    // resize_redraw_max) and verify NO blank/mid-frame screen ever publishes.
    let mut observed: Vec<(u128, usize, u64)> = Vec::new();
    let mut last_gen = sess.screen().generation;
    let hold_start = Instant::now();
    while hold_start.elapsed() < Duration::from_millis(120) {
        sess.pump();
        let g = sess.screen().generation;
        if g != last_gen {
            last_gen = g;
            let w = screen_text_weight(sess.screen());
            observed.push((hold_start.elapsed().as_millis(), w, g));
            assert!(
                w * 5 >= before_weight * 2,
                "published blank/mid-frame screen while DEC 2026 was open (gen={g}, weight={w}, before={before_weight}): {observed:?}"
            );
        }
        thread::sleep(Duration::from_millis(2));
    }

    // Close the DEC 2026 frame and verify the complete repainted 'B' screen lands.
    close_frame_tx.send(()).expect("release close frame");
    let close_start = Instant::now();
    let mut saw_final_repaint = false;
    while close_start.elapsed() < Duration::from_secs(2) {
        sess.pump();
        let g = sess.screen().generation;
        if g != last_gen {
            last_gen = g;
            let w = screen_text_weight(sess.screen());
            observed.push((hold_start.elapsed().as_millis(), w, g));
            assert!(
                w * 5 >= before_weight * 2,
                "published blank/mid-frame screen (gen={g}, weight={w}, before={before_weight}): {observed:?}"
            );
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

    drop(sess);
    drop(hub);
    let _ = server.join();
}

/// Regression test: once a program has used DEC 2026 frames (`uses_sync_frames`),
/// quitting to a plain shell and running `clear` (`ESC[2J` outside a frame)
/// arms `clear_awaits_frame` with no `?2026l` ever coming. When `sync_timeout`
/// flushes the cleared screen, both `clear_awaits_frame` and `uses_sync_frames`
/// must drop so subsequent keystrokes and shell `clear`s publish immediately
/// instead of lagging by `sync_timeout` on every publish.
#[test]
fn clear_after_sync_program_exits_drops_hold_at_safety_timeout_without_lagging_later_echo() {
    let scratch = Scratch::new();
    let listener = UnixListener::bind(scratch.socket()).expect("bind mock socket");

    let (send_tx, send_rx) = mpsc::channel::<Vec<u8>>();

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
                    "instance": "mock-clear-timeout",
                    "generation": 1,
                }),
            ))
            .expect("send welcome");
        }

        let w_out = Arc::clone(&writer);
        let out_thread = thread::spawn(move || {
            let mut seq = 2u64;
            while let Ok(bytes) = send_rx.recv() {
                seq += 1;
                let mut w = w_out.lock().expect("mock sock mutex");
                if w.write_all(&frame::encode_output(1, seq, &bytes)).is_err() {
                    break;
                }
            }
        });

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
                            "cols": 80,
                            "rows": 24,
                            "role": "own",
                            "seq": 1,
                        }),
                    ))
                    .expect("sub reply");
                    let head = RepaintHead {
                        cols: 80,
                        rows: 24,
                        seq: 1,
                        flags: 0,
                    };
                    w.write_all(&frame::encode_repaint(1, head, b"$ "))
                        .expect("initial repaint");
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
        let _ = out_thread.join();
    });

    let sync_timeout = Duration::from_millis(300);
    let wake_pair = Arc::new((Mutex::new(0u64), std::sync::Condvar::new()));
    let wake_cb = {
        let wp = Arc::clone(&wake_pair);
        Arc::new(move || {
            let (lock, cv) = &*wp;
            let mut n = lock.lock().expect("wake lock");
            *n += 1;
            cv.notify_all();
        })
    };
    let hub = SessionHub::connect_with(
        &Target::socket(scratch.socket()),
        HubOptions {
            coalesce: CoalescePolicy {
                sync_timeout,
                ..CoalescePolicy::default()
            },
            subscribe_mode: SubscribeMode::Raw,
            ..HubOptions::new(term_session::PublishPace::Taken)
        },
        wake_cb,
    )
    .expect("connect hub");
    let mut sess = hub
        .attach_with_role("t1", Role::Own, None, 0)
        .expect("attach t1");

    let wait_for_char =
        |sess: &mut term_session::TerminalSession, needle: char, max: Duration| -> Duration {
            let (lock, cv) = &*wake_pair;
            let t0 = Instant::now();
            loop {
                let seen = *lock.lock().expect("wake lock");
                sess.pump();
                if sess
                    .screen()
                    .cells
                    .iter()
                    .any(|c| c.content == needle as u32)
                {
                    return t0.elapsed();
                }
                let rem = max.checked_sub(t0.elapsed()).unwrap_or_else(|| {
                    panic!("timed out waiting for '{needle}' after {max:?}");
                });
                let guard = lock.lock().expect("wake lock");
                if *guard == seen {
                    let _ = cv.wait_timeout(guard, rem.min(Duration::from_millis(20)));
                }
            }
        };

    // 1. Initial shell prompt '$'.
    wait_for_char(&mut sess, '$', Duration::from_secs(2));

    // 2. Sync-using program draws one DEC 2026 frame (arms uses_sync_frames).
    send_tx
        .send(b"\x1b[?2026h\x1b[HAGY_FRAME_X\x1b[?2026l".to_vec())
        .expect("send sync frame");
    wait_for_char(&mut sess, 'X', Duration::from_secs(2));

    // 3. Program quits to plain shell; user runs `clear` (`ESC[2J` with no `?2026l`).
    // Safety timeout (300 ms) flushes the cleared screen and must drop the hold.
    send_tx
        .send(b"\x1b[2J\x1b[H% ".to_vec())
        .expect("send clear");
    let step3_dt = wait_for_char(&mut sess, '%', Duration::from_secs(2));
    assert!(
        step3_dt >= sync_timeout / 2,
        "first clear after sync frame should have been held until safety timeout (got {step3_dt:?})"
    );

    // 4. Three subsequent shell echoes ('Q', 'R', 'S') must produce 3 distinct
    // published generations whose combined publish wait is well below a single
    // `sync_timeout` (impossible if each publish re-armed `sync_timeout`).
    let gen_before_echoes = sess.screen().generation;
    let mut per_ch = Vec::new();
    let mut sum_dt = Duration::ZERO;
    for ch in ['Q', 'R', 'S'] {
        send_tx.send(vec![ch as u8]).expect("send shell echo");
        let dt = wait_for_char(&mut sess, ch, Duration::from_secs(2));
        sum_dt += dt;
        per_ch.push((ch, dt));
    }
    assert!(
        sess.screen().generation >= gen_before_echoes + 3,
        "expected 3 separate published generations for Q/R/S"
    );
    assert!(
        sum_dt < sync_timeout,
        "3 shell echoes took {sum_dt:?} >= sync_timeout ({sync_timeout:?}) (step3={step3_dt:?}, per_ch={per_ch:?})"
    );

    // 5. A second plain `clear` in the shell followed by 'Z' must also publish
    // without re-arming `sync_timeout` (uses_sync_frames was reset).
    let gen_before_clear2 = sess.screen().generation;
    send_tx
        .send(b"\x1b[2J\x1b[HZ".to_vec())
        .expect("send second clear");
    let clear2_dt = wait_for_char(&mut sess, 'Z', Duration::from_secs(2));
    assert!(sess.screen().generation > gen_before_clear2);
    assert!(
        clear2_dt < sync_timeout,
        "second shell clear took {clear2_dt:?} >= sync_timeout ({sync_timeout:?}); uses_sync_frames stayed stuck!"
    );

    // 6. Starting a sync-frame program again re-arms uses_sync_frames: a lone
    // ESC[2J after the new DEC 2026 frame MUST be held (generation unchanged,
    // 'Y' still visible) until the next DEC 2026 frame closes with 'W'.
    send_tx
        .send(b"\x1b[?2026h\x1b[HREARM_Y\x1b[?2026l".to_vec())
        .expect("rearm sync frame");
    wait_for_char(&mut sess, 'Y', Duration::from_secs(2));
    let gen_rearmed = sess.screen().generation;

    send_tx
        .send(b"\x1b[2J".to_vec())
        .expect("send lone clear after re-arm");
    let hold_check = Instant::now();
    while hold_check.elapsed() < Duration::from_millis(80) {
        sess.pump();
        assert_eq!(
            sess.screen().generation,
            gen_rearmed,
            "lone clear after re-arming DEC 2026 published early instead of holding"
        );
        assert!(
            sess.screen().cells.iter().any(|c| c.content == 'Y' as u32),
            "re-armed screen cleared early before repaint frame ended"
        );
        thread::sleep(Duration::from_millis(2));
    }
    send_tx
        .send(b"\x1b[?2026h\x1b[HPAINTED_W\x1b[?2026l".to_vec())
        .expect("send repaint after re-armed clear");
    wait_for_char(&mut sess, 'W', Duration::from_secs(2));
    assert!(sess.screen().generation > gen_rearmed);

    drop(send_tx);
    drop(sess);
    drop(hub);
    let _ = server.join();
}

/// Regression test for review item #1:
/// If a sync-frame program sends an outside-frame clear (`ESC[2J`) and then
/// DOES open its repaint frame (`ESC[?2026h`), and that frame is slow enough to
/// hit `sync_timeout` while still open (`sync_active == true`), the safety
/// flush must release `clear_awaits_frame` WITHOUT clearing `uses_sync_frames`,
/// so a subsequent lone `ESC[2J` is still held until the next frame ends.
#[test]
fn slow_open_sync_frame_past_safety_timeout_preserves_uses_sync_frames() {
    let scratch = Scratch::new();
    let listener = UnixListener::bind(scratch.socket()).expect("bind mock socket");

    let (send_tx, send_rx) = mpsc::channel::<Vec<u8>>();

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
                    "instance": "mock-slow-sync",
                    "generation": 1,
                }),
            ))
            .expect("send welcome");
        }

        let w_out = Arc::clone(&writer);
        let out_thread = thread::spawn(move || {
            let mut seq = 2u64;
            while let Ok(bytes) = send_rx.recv() {
                seq += 1;
                let mut w = w_out.lock().expect("mock sock mutex");
                if w.write_all(&frame::encode_output(1, seq, &bytes)).is_err() {
                    break;
                }
            }
        });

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
                            "cols": 80,
                            "rows": 24,
                            "role": "own",
                            "seq": 1,
                        }),
                    ))
                    .expect("sub reply");
                    let head = RepaintHead {
                        cols: 80,
                        rows: 24,
                        seq: 1,
                        flags: 0,
                    };
                    w.write_all(&frame::encode_repaint(1, head, b"$ "))
                        .expect("initial repaint");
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
        let _ = out_thread.join();
    });

    let sync_timeout = Duration::from_millis(200);
    let hub = SessionHub::connect_with(
        &Target::socket(scratch.socket()),
        HubOptions {
            coalesce: CoalescePolicy {
                sync_timeout,
                ..CoalescePolicy::default()
            },
            subscribe_mode: SubscribeMode::Raw,
            ..HubOptions::new(term_session::PublishPace::Taken)
        },
        Arc::new(|| {}),
    )
    .expect("connect hub");
    let mut sess = hub
        .attach_with_role("t1", Role::Own, None, 0)
        .expect("attach t1");

    let wait_for_char = |sess: &mut term_session::TerminalSession, needle: char, max: Duration| {
        let t0 = Instant::now();
        while t0.elapsed() < max {
            sess.pump();
            if sess
                .screen()
                .cells
                .iter()
                .any(|c| c.content == needle as u32)
            {
                return;
            }
            thread::sleep(Duration::from_millis(2));
        }
        panic!("timed out waiting for '{needle}' after {max:?}");
    };

    wait_for_char(&mut sess, '$', Duration::from_secs(2));

    // 1. Program uses DEC 2026 frames.
    send_tx
        .send(b"\x1b[?2026h\x1b[HINIT_A\x1b[?2026l".to_vec())
        .expect("send init frame");
    wait_for_char(&mut sess, 'A', Duration::from_secs(2));

    // 2. Program sends a lone clear AND opens a slow repaint frame (?2026h)
    // that stays open past sync_timeout (200 ms) so the safety valve flushes
    // 'P' while `sync_active == true`.
    thread::sleep(Duration::from_millis(25));
    send_tx
        .send(b"\x1b[2J\x1b[?2026h\x1b[HSLOW_P".to_vec())
        .expect("send clear + slow open frame");
    wait_for_char(&mut sess, 'P', Duration::from_secs(2));

    // 3. Slow frame eventually closes with '?2026l' (note: no new '?2026h'!).
    send_tx
        .send(b"_DONE_D\x1b[?2026l".to_vec())
        .expect("close slow frame");
    wait_for_char(&mut sess, 'D', Duration::from_secs(2));
    let gen_after_slow = sess.screen().generation;

    // 4. Next resize's lone ESC[2J MUST STILL BE HELD because `uses_sync_frames`
    // must not have been reset while the slow frame was open!
    thread::sleep(Duration::from_millis(25));
    send_tx
        .send(b"\x1b[2J".to_vec())
        .expect("send next lone clear");
    let hold_check = Instant::now();
    while hold_check.elapsed() < Duration::from_millis(80) {
        sess.pump();
        assert_eq!(
            sess.screen().generation,
            gen_after_slow,
            "lone clear after slow open sync frame published immediately (uses_sync_frames was falsely reset!)"
        );
        assert!(
            sess.screen().cells.iter().any(|c| c.content == 'D' as u32),
            "previous content cleared prematurely before repaint frame closed"
        );
        thread::sleep(Duration::from_millis(2));
    }

    // 5. Repaint frame closes and publishes 'F' cleanly.
    send_tx
        .send(b"\x1b[?2026h\x1b[HFINAL_F\x1b[?2026l".to_vec())
        .expect("send final frame");
    wait_for_char(&mut sess, 'F', Duration::from_secs(2));
    assert!(sess.screen().generation > gen_after_slow);

    drop(send_tx);
    drop(sess);
    drop(hub);
    let _ = server.join();
}
