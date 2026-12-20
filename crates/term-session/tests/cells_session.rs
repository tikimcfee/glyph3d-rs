//! `CELLS` sessions (the frames of protocol 1.11, streamed by credit since 1.14) against a
//! scripted mock `g3d-termd`: `cells` negotiation and refusal of daemons older than 1.14 (while
//! explicit `SubscribeMode::Raw` stays raw), `FULL` / delta / `HAS_SCROLL` / `VIEW` unpacking
//! into the published `Screen`, 1.11 `EVENT state` modes, 0-RTT theme switches, `frame_id` gap
//! and malformed-frame resync (exactly one `Op::Repaint`), `bytes_parsed` from `seq`, and fatal
//! disconnect when a `cells` reconnect lands on a daemon older than 1.14.
//!
//! No sleeps: every wait is on the hub's wake signal or a channel. Sockets live in short
//! private `/tmp/g3d-cs-*` directories removed on drop.

use std::fs;
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use term_cells::{rgb, MouseFormat, MouseTracking};
use term_session::{
    code, CoalescePolicy, DaemonState, HubOptions, OwnerInfo, PanelConnState, PublishPace, Role,
    SessionHub, SpawnOptions, SubscribeMode, TakeOptions, Target, TerminalSession, Theme, View,
    Welcome,
};
use termd_client::cells::{
    cells_flags, encode_cells, CellsFrame, CellsHeader, ColorSpec, ScrollShift, WireCell,
    WireCursorShape, WireRow, WireStyle, CELLS_FORMAT_VER,
};
use termd_client::frame::{self, ty, FrameDecoder, RepaintHead};

const WAIT: Duration = Duration::from_secs(10);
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

    fn socket(&self) -> PathBuf {
        self.0.join("termd.sock")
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
            *sig.seq.lock().unwrap() += 1;
            sig.cv.notify_all();
        })
    }

    /// Waits on wake notifications (no polling sleeps) until `pred` holds.
    fn wait_until(&self, mut pred: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + WAIT;
        let mut seen = *self.seq.lock().unwrap();
        loop {
            if pred() {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return pred();
            }
            let g = self.seq.lock().unwrap();
            if *g == seen {
                let (g, _) = self.cv.wait_timeout(g, deadline - now).unwrap();
                seen = *g;
            } else {
                seen = *g;
            }
        }
    }
}

fn welcome(proto: [u32; 2], cells: bool, instance: &str, generation: u64) -> Welcome {
    let mut features: Vec<String> = [
        "raw",
        "view",
        "status",
        "key",
        "paste",
        "mouse",
        "take_if_vacant",
        "release",
        "transient_take",
        "lease_recall",
        "viewport",
        "sync",
        "owner_meta",
        "writer_meta",
        "state_table",
        "suspend",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    if cells {
        features.push("cells".into());
    }
    Welcome {
        proto,
        daemon: "g3d-termd/mock".into(),
        engine: "mock".into(),
        ns: Some("mock".into()),
        pid: Some(std::process::id()),
        features,
        max_frame: 16 << 20,
        instance: Some(instance.into()),
        generation: Some(generation),
        holder: None,
        conn: Some(7),
    }
}

/// One scripted daemon: accepts one connection per entry of `welcomes`, replies to every
/// request (subscribe → handle 1 at `cols`×`rows`), and forwards each request to the test.
struct Mock {
    writers: mpsc::Receiver<Arc<Mutex<UnixStream>>>,
    reqs: mpsc::Receiver<serde_json::Value>,
    credits: mpsc::Receiver<u32>,
    credits_on_old: Arc<AtomicUsize>,
    server: Option<thread::JoinHandle<()>>,
}

impl Mock {
    fn start(sock: PathBuf, welcomes: Vec<Welcome>, cols: u16, rows: u16) -> Self {
        Self::start_with_take_reply(sock, welcomes, cols, rows, None)
    }

    fn start_with_take_reply(
        sock: PathBuf,
        welcomes: Vec<Welcome>,
        cols: u16,
        rows: u16,
        take_reply: Option<serde_json::Value>,
    ) -> Self {
        let listener = UnixListener::bind(&sock).unwrap();
        let (w_tx, writers) = mpsc::channel();
        let (r_tx, reqs) = mpsc::channel();
        let (c_tx, credits) = mpsc::channel();
        let credits_on_old = Arc::new(AtomicUsize::new(0));
        let credits_on_old_bg = Arc::clone(&credits_on_old);
        let server = thread::spawn(move || {
            for w in welcomes {
                let Ok((mut s, _)) = listener.accept() else {
                    return;
                };
                let mut dec = FrameDecoder::default();
                if read_frame(&mut s, &mut dec).is_none() {
                    return;
                }
                s.write_all(&frame::encode_json(ty::WELCOME, 0, &w))
                    .unwrap();
                let writer = Arc::new(Mutex::new(s.try_clone().unwrap()));
                let _ = w_tx.send(Arc::clone(&writer));
                while let Some(f) = read_frame(&mut s, &mut dec) {
                    if f.ty == ty::CREDIT {
                        if w.proto < [1, 14] {
                            credits_on_old_bg.fetch_add(1, Ordering::Relaxed);
                            // What a daemon older than 1.14 does with a frame type it does not
                            // know: an error, and the connection is over.
                            let err = serde_json::json!({
                                "code": "bad_frame", "message": "unknown frame type 0x04"
                            });
                            let _ = writer.lock().unwrap().write_all(&frame::encode_json(
                                ty::ERROR,
                                0,
                                &err,
                            ));
                            let _ = s.shutdown(Shutdown::Both);
                            break;
                        }
                        let _ = c_tx.send(f.stream);
                        continue;
                    }
                    if f.ty != ty::REQUEST {
                        continue;
                    }
                    let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                    let req = v["req"].clone();
                    let mut body = if v["op"].as_str() == Some("take") {
                        if let Some(ref custom) = take_reply {
                            let mut custom_body = custom.clone();
                            custom_body["req"] = req;
                            let _ = writer.lock().unwrap().write_all(&frame::encode_json(
                                ty::REPLY,
                                0,
                                &custom_body,
                            ));
                            let _ = r_tx.send(v);
                            continue;
                        }
                        serde_json::json!({ "role": "own" })
                    } else {
                        match v["op"].as_str() {
                            Some("subscribe") => serde_json::json!({
                                "handle": 1, "role": "attach", "seq": 0, "cols": cols, "rows": rows,
                                "generation": 1, "created_at": 5
                            }),
                            Some("create") => serde_json::json!({
                                "id": v["id"], "handle": 1, "pid": 1, "created": true, "cols": cols,
                                "rows": rows, "argv": ["sh"], "login": false, "cwd": "/"
                            }),
                            Some("status_follow") => serde_json::json!({"interval_ms": 500}),
                            Some("sync") => serde_json::json!({"seq": 0}),
                            Some("view") => serde_json::json!({"offset": 0, "max": 10}),
                            _ => serde_json::json!({}),
                        }
                    };
                    body["req"] = req;
                    body["ok"] = serde_json::json!(true);
                    let _ =
                        writer
                            .lock()
                            .unwrap()
                            .write_all(&frame::encode_json(ty::REPLY, 0, &body));
                    let _ = r_tx.send(v);
                }
            }
        });
        Self {
            writers,
            reqs,
            credits,
            credits_on_old,
            server: Some(server),
        }
    }

    fn writer(&self) -> Arc<Mutex<UnixStream>> {
        self.writers.recv_timeout(WAIT).expect("mock connection")
    }

    /// The next forwarded request with op `op`, returning the ops seen before it.
    fn next_op(&self, op: &str) -> (serde_json::Value, Vec<String>) {
        let mut before = Vec::new();
        loop {
            let v = self.reqs.recv_timeout(WAIT).unwrap_or_else(|_| {
                panic!("no `{op}` request (saw {before:?})");
            });
            if v["op"] == op {
                return (v, before);
            }
            before.push(v["op"].as_str().unwrap_or("?").to_owned());
        }
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        if let Some(s) = self.server.take() {
            let _ = s.join();
        }
    }
}

fn read_frame(sock: &mut UnixStream, dec: &mut FrameDecoder) -> Option<frame::Frame> {
    let mut buf = [0u8; 4096];
    loop {
        if let Some(f) = dec.next_frame().ok()? {
            return Some(f);
        }
        match sock.read(&mut buf) {
            Ok(0) | Err(_) => return None,
            Ok(n) => dec.feed(&buf[..n]),
        }
    }
}

fn send(w: &Arc<Mutex<UnixStream>>, bytes: &[u8]) {
    w.lock().unwrap().write_all(bytes).unwrap();
}

fn send_state(
    w: &Arc<Mutex<UnixStream>>,
    ver: u64,
    cols: u16,
    rows: u16,
    modes: serde_json::Value,
) {
    let ev = serde_json::json!({
        "ev": "state", "ver": ver, "generation": 1, "created_at": 5, "cols": cols, "rows": rows,
        "modes": modes, "title": "cells-title", "pwd": "/tmp", "owner": null,
        "last_writer": null,
        "you": {"conn": 7, "role": "attach", "transient": false, "lease": null,
                "suspended": false}
    });
    send(w, &frame::encode_json(ty::EVENT, 1, &ev));
}

fn plain_modes() -> serde_json::Value {
    serde_json::json!({"alt": false, "mouse": false, "mouse_sgr": false,
                       "bracketed_paste": false, "app_cursor": false, "focus": false})
}

/// A `CELLS` frame whose rows are plain text in `style`.
fn cells_frame(
    seq: u64,
    frame_id: u64,
    flags: u32,
    (cols, rows): (u16, u16),
    text_rows: &[(u16, &str)],
    style: WireStyle,
) -> CellsFrame {
    let view = flags & cells_flags::VIEW != 0;
    CellsFrame {
        header: CellsHeader {
            seq,
            frame_id,
            cols,
            rows,
            flags,
            cursor_col: 0,
            cursor_row: 0,
            cursor_flags: CellsHeader::pack_cursor_flags(
                !view,
                false,
                false,
                WireCursorShape::Bar,
                false,
            ),
            format_ver: CELLS_FORMAT_VER,
            dirty_row_count: text_rows.len() as u16,
        },
        scroll: None,
        colors: None,
        styles: vec![style],
        rows: text_rows
            .iter()
            .map(|&(row_y, text)| WireRow {
                row_y,
                flags: 0,
                cells: text
                    .chars()
                    .map(|c| WireCell {
                        content: u32::from(c),
                        style_idx: 0,
                        width: 1,
                    })
                    .collect(),
            })
            .collect(),
        clusters: Vec::new(),
        hyperlinks: None,
    }
}

fn send_cells(w: &Arc<Mutex<UnixStream>>, frame: &CellsFrame) -> usize {
    let bytes = encode_cells(1, frame).unwrap();
    send(w, &bytes);
    bytes.len() - frame::HEADER_LEN
}

fn open_hub(sock: &Path, mode: SubscribeMode, wake: &Arc<WakeSignal>) -> SessionHub {
    SessionHub::connect_with(
        &Target::socket(sock.to_path_buf()),
        HubOptions {
            client_name: "cells-test".into(),
            subscribe_mode: mode,
            ..HubOptions::new(term_session::PublishPace::Taken)
        },
        wake.waker(),
    )
    .expect("connect to mock")
}

fn rows_text(s: &TerminalSession) -> Vec<String> {
    (0..s.screen().rows).map(|r| s.row_text(r)).collect()
}

/// Asks the hub's async worker for a viewport (a FIFO marker behind any repaint it already
/// queued) and returns how many `repaint` requests the daemon saw before it.
fn repaints_before_marker(mock: &Mock, session: &TerminalSession, cols: u16, rows: u16) -> usize {
    session.send_viewport(cols, rows);
    let (_, before) = mock.next_op("viewport");
    before.iter().filter(|op| *op == "repaint").count()
}

#[test]
fn cells_session_unpacks_frames_resolves_themes_locally_and_resyncs_once() {
    let scratch = ScratchDir::new("main");
    let mock = Mock::start(
        scratch.socket(),
        vec![welcome([1, 14], true, "i", 1)],
        10,
        3,
    );
    let wake = Arc::new(WakeSignal::default());
    let hub = open_hub(&scratch.socket(), SubscribeMode::Auto, &wake);
    let w = mock.writer();
    let mut session = hub
        .attach_with_role("t1", Role::Attach, None, 50)
        .expect("attach");
    let (sub, _) = mock.next_op("subscribe");
    assert_eq!(sub["mode"], "cells", "{sub}");
    assert!(
        sub.get("history_rows").is_none(),
        "cells drops history_rows: {sub}"
    );
    assert_eq!(sub["state_events"], true);

    // EVENT state (1.11 modes) strictly ahead of CELLS (FULL).
    send_state(
        &w,
        1,
        10,
        3,
        serde_json::json!({"alt": true, "mouse": true, "mouse_sgr": true,
            "bracketed_paste": true, "app_cursor": false, "focus": false,
            "mouse_tracking": "button", "mouse_format": "sgr", "kitty_keyboard": 5}),
    );
    let red = WireStyle {
        fg: ColorSpec::Palette(1),
        ..WireStyle::DEFAULT
    };
    let full_len = send_cells(
        &w,
        &cells_frame(
            100,
            1,
            cells_flags::FULL,
            (10, 3),
            &[(0, "hello"), (1, "world")],
            red,
        ),
    );
    assert!(wake.wait_until(|| {
        session.pump();
        rows_text(&session) == ["hello", "world", ""]
    }));
    let screen = session.screen();
    assert_eq!(screen.modes.mouse, MouseTracking::Button);
    assert_eq!(screen.modes.mouse_format, MouseFormat::Sgr);
    assert_eq!(screen.modes.kitty_keyboard, 5);
    assert!(screen.modes.alt_screen && screen.modes.bracketed_paste);
    assert_eq!(session.modes().mouse, MouseTracking::Button);
    assert_eq!(session.modes().kitty_keyboard, 5);
    assert_eq!(screen.title, "cells-title");
    assert_eq!(session.title(), "cells-title");
    assert_eq!(screen.row(0)[0].fg, Theme::default().palette[1]);
    assert!(screen.cursor.visible);
    assert_eq!(screen.cursor.shape, term_cells::CursorShape::Bar);
    assert!(session.is_live());
    let stats = session.stats();
    assert_eq!(stats.cells_frames, 1);
    assert_eq!(stats.cells_wire_bytes, full_len as u64);
    assert_eq!(stats.bytes_parsed, full_len as u64);
    assert!(session.take_fill_delta().is_some());

    // Delta: scroll the whole screen up one row, then write the new bottom row.
    let mut delta = cells_frame(
        130,
        2,
        cells_flags::HAS_SCROLL,
        (10, 3),
        &[(2, "again")],
        red,
    );
    delta.scroll = Some(ScrollShift {
        top: 0,
        bottom: 3,
        delta: -1,
    });
    send_cells(&w, &delta);
    assert!(wake.wait_until(|| {
        session.pump();
        rows_text(&session) == ["world", "", "again"]
    }));
    assert_eq!(session.text(0, 0, 10, 2), "world\n\nagain");
    assert_eq!(session.block_text(1, 0, 3, 2), "or\n\nga");
    assert_eq!(session.stats().bytes_parsed, full_len as u64 + 30);
    let fill = session
        .take_fill_delta()
        .expect("a fill delta for the scroll");
    assert_eq!(fill.scrolled_top, 1);
    assert!(!fill.within_margins && !fill.resized);

    // A local theme switch re-resolves at 0 RTT: no repaint, no frame.
    let mut theme = Theme::default();
    theme.palette[1] = rgb(1, 2, 3);
    theme.fg = rgb(9, 8, 7);
    session.set_theme(theme);
    assert!(wake.wait_until(|| {
        session.pump();
        session.screen().row(0)[0].fg == rgb(1, 2, 3) && session.screen().default_fg == rgb(9, 8, 7)
    }));
    assert_eq!(repaints_before_marker(&mock, &session, 10, 3), 0);

    // A frame_id gap: one repaint, later deltas dropped (also no second repaint), FULL resyncs.
    send_cells(&w, &cells_frame(140, 5, 0, (10, 3), &[(0, "gap")], red));
    let (repaint, _) = mock.next_op("repaint");
    assert_eq!(repaint["handle"], 1);
    send_cells(&w, &cells_frame(150, 6, 0, (10, 3), &[(0, "gap2")], red));
    send_cells(
        &w,
        &cells_frame(160, 1, cells_flags::FULL, (10, 3), &[(0, "fresh")], red),
    );
    assert!(wake.wait_until(|| {
        session.pump();
        rows_text(&session) == ["fresh", "", ""]
    }));
    assert_eq!(repaints_before_marker(&mock, &session, 10, 3), 0);
    send_cells(&w, &cells_frame(165, 2, 0, (10, 3), &[(1, "next")], red));
    assert!(wake.wait_until(|| {
        session.pump();
        rows_text(&session) == ["fresh", "next", ""]
    }));

    // A malformed CELLS payload never crashes the worker: one repaint, the screen stays.
    send(&w, &frame::encode(ty::CELLS, 1, b"not a cells frame"));
    let _ = mock.next_op("repaint");
    send(&w, &frame::encode(ty::CELLS, 1, b"still not"));
    assert_eq!(repaints_before_marker(&mock, &session, 10, 3), 0);
    session.pump();
    assert_eq!(rows_text(&session), ["fresh", "next", ""]);

    // Lagged on a cells handle: the daemon resyncs with EVENT state + FULL; nobody repaints.
    let lagged = serde_json::json!({"ev": "lagged", "dropped": 100, "seq": 170});
    send(&w, &frame::encode_json(ty::EVENT, 1, &lagged));
    send_state(&w, 2, 10, 3, plain_modes());
    send_cells(
        &w,
        &cells_frame(180, 1, cells_flags::FULL, (10, 3), &[(0, "resynced")], red),
    );
    assert!(wake.wait_until(|| {
        session.pump();
        rows_text(&session) == ["resynced", "", ""]
            && session.screen().modes.mouse == MouseTracking::Off
    }));
    assert_eq!(repaints_before_marker(&mock, &session, 10, 3), 0);

    // Scrollback VIEW: hidden cursor, `viewing`, and no seq progress.
    let parsed = session.stats().bytes_parsed;
    send_cells(
        &w,
        &cells_frame(
            180,
            1,
            cells_flags::FULL | cells_flags::VIEW,
            (10, 3),
            &[(0, "history")],
            WireStyle::DEFAULT,
        ),
    );
    assert!(wake.wait_until(|| {
        session.pump();
        session.row_text(0) == "history" && session.scrollback().viewing
    }));
    assert!(!session.screen().cursor.visible);
    assert_eq!(session.stats().bytes_parsed, parsed);
    send_cells(
        &w,
        &cells_frame(190, 1, cells_flags::FULL, (10, 3), &[(0, "live")], red),
    );
    assert!(wake.wait_until(|| {
        session.pump();
        session.row_text(0) == "live" && !session.scrollback().viewing
    }));
    assert_eq!(session.stats().bytes_parsed, parsed + 10);

    // A resize arrives as EVENT state, then a FULL at the new size.
    send_state(&w, 3, 12, 4, plain_modes());
    send_cells(
        &w,
        &cells_frame(195, 1, cells_flags::FULL, (12, 4), &[(3, "grown")], red),
    );
    assert!(wake.wait_until(|| {
        session.pump();
        (session.screen().cols, session.screen().rows) == (12, 4) && session.row_text(3) == "grown"
    }));
    assert_eq!(session.stats().repaints_sent, 2);

    drop(session);
    let _ = hub.stop();
    w.lock().unwrap().shutdown(Shutdown::Both).ok();
}

#[test]
fn sync_active_holds_display_and_single_burst_redraw_releases_clear_hold() {
    let scratch = ScratchDir::new("sync");
    let mock = Mock::start(scratch.socket(), vec![welcome([1, 14], true, "i", 1)], 8, 2);
    let wake = Arc::new(WakeSignal::default());
    let hub = open_hub(&scratch.socket(), SubscribeMode::Auto, &wake);
    let w = mock.writer();
    let mut session = hub.attach_with_role("t1", Role::Attach, None, 0).unwrap();
    send_state(&w, 1, 8, 2, plain_modes());
    let st = WireStyle::DEFAULT;
    send_cells(
        &w,
        &cells_frame(10, 1, cells_flags::FULL, (8, 2), &[(0, "a")], st),
    );
    assert!(wake.wait_until(|| {
        session.pump();
        session.row_text(0) == "a"
    }));

    // 1. SYNC_ACTIVE frame holds publication (must NOT show "mid", though there is room for it).
    send_cells(
        &w,
        &cells_frame(20, 2, cells_flags::SYNC_ACTIVE, (8, 2), &[(0, "mid")], st),
    );
    let deadline = Instant::now() + WAIT;
    while session.stats().cells_frames < 2 {
        assert!(
            Instant::now() < deadline,
            "worker never processed SYNC_ACTIVE frame"
        );
        std::thread::yield_now();
    }
    // Wait 60 ms (<< 1000 ms sync timeout) on the wake condvar: if SYNC_ACTIVE were ignored,
    // "mid" would be published at once and wake this.
    let g = wake.seq.lock().unwrap();
    let _ = wake.cv.wait_timeout(g, Duration::from_millis(60)).unwrap();
    session.pump();
    assert_eq!(
        session.row_text(0),
        "a",
        "SYNC_ACTIVE frame must hold display instead of publishing mid-frame"
    );

    // 2. Closing frame (SYNC_ACTIVE = 0) publishes immediately and clears synchronized_output.
    send_cells(&w, &cells_frame(30, 3, 0, (8, 2), &[(0, "done")], st));
    assert!(wake.wait_until(|| {
        session.pump();
        session.row_text(0) == "done" && !session.screen().modes.synchronized_output
    }));

    // 3. After `uses_sync_frames` is latched, a non-sync blank clear opens `clear_awaits_frame`
    //    and holds the blank screen; a subsequent single-burst non-sync redraw releases the hold
    //    immediately (well under the 1.0 s safety timeout).
    send_cells(&w, &cells_frame(40, 4, 0, (8, 2), &[(0, "")], st));
    let deadline = Instant::now() + WAIT;
    while session.stats().cells_frames < 4 {
        assert!(
            Instant::now() < deadline,
            "worker never processed blank clear frame"
        );
        std::thread::yield_now();
    }
    let g = wake.seq.lock().unwrap();
    let _ = wake.cv.wait_timeout(g, Duration::from_millis(60)).unwrap();
    session.pump();
    assert_eq!(
        session.row_text(0),
        "done",
        "blank frame after SYNC_ACTIVE TUI must be held by clear_awaits_frame"
    );

    let t0 = Instant::now();
    send_cells(&w, &cells_frame(50, 5, 0, (8, 2), &[(0, "redrawn")], st));
    assert!(wake.wait_until(|| {
        session.pump();
        session.row_text(0) == "redrawn"
    }));
    assert!(
        t0.elapsed() < Duration::from_millis(350),
        "single-burst redraw must release clear_awaits_frame immediately, took {:?}",
        t0.elapsed()
    );

    drop(session);
    let _ = hub.stop();
    w.lock().unwrap().shutdown(Shutdown::Both).ok();
}

#[test]
fn hidden_cursor_position_hidden_panel_kitty_clear_and_lag_resync_work_end_to_end() {
    let scratch = ScratchDir::new("hidden-kitty-lag");
    let mock = Mock::start(
        scratch.socket(),
        vec![welcome([1, 14], true, "i", 1)],
        12,
        4,
    );
    let wake = Arc::new(WakeSignal::default());
    let hub = open_hub(&scratch.socket(), SubscribeMode::Auto, &wake);
    let w = mock.writer();
    let mut session = hub.attach_with_role("t1", Role::Attach, None, 0).unwrap();
    let _ = mock.next_op("subscribe");

    let mut kitty_on = plain_modes();
    kitty_on["kitty_keyboard"] = serde_json::json!(5);
    send_state(&w, 1, 12, 4, kitty_on);

    // 1. Hidden cursor on live CELLS frame preserves viewport (col, row).
    let st = WireStyle::DEFAULT;
    let mut frame = cells_frame(10, 1, cells_flags::FULL, (12, 4), &[(0, "hello")], st);
    frame.header.cursor_col = 7;
    frame.header.cursor_row = 2;
    frame.header.cursor_flags =
        CellsHeader::pack_cursor_flags(false, false, false, WireCursorShape::Block, false);
    send_cells(&w, &frame);
    assert!(wake.wait_until(|| {
        session.pump();
        session.row_text(0) == "hello" && session.modes().kitty_keyboard == 5
    }));
    assert!(!session.screen().cursor.visible);
    assert_eq!(
        (session.screen().cursor.col, session.screen().cursor.row),
        (7, 2)
    );

    // 2. While hidden (`publish_screen == false`), 1.11 `EVENT state` omitting `kitty_keyboard`
    //    must clear `kitty_keyboard` from 5 back to 0 on both `session.modes()` and `screen().modes`.
    session.set_visible(false);
    let _ = mock.next_op("suspend");
    send_state(&w, 2, 12, 4, plain_modes());
    assert!(wake.wait_until(|| {
        session.pump();
        session.modes().kitty_keyboard == 0
    }));
    assert_eq!(session.screen().modes.kitty_keyboard, 0);

    // Restore visibility and feed unsuspend state + FULL.
    session.set_visible(true);
    let _ = mock.next_op("suspend");
    send_state(&w, 3, 12, 4, plain_modes());
    send_cells(
        &w,
        &cells_frame(20, 1, cells_flags::FULL, (12, 4), &[(0, "visible")], st),
    );
    assert!(wake.wait_until(|| {
        session.pump();
        session.row_text(0) == "visible"
    }));

    // 3. `Event::Lagged` drops any stray delta without sending `Op::Repaint` and marks the
    //    daemon's post-lag `CELLS (FULL)` as a lifecycle resync boundary.
    send(
        &w,
        &frame::encode_json(
            ty::EVENT,
            1,
            &serde_json::json!({"ev": "lagged", "dropped": 100, "seq": 50}),
        ),
    );
    send_cells(&w, &cells_frame(40, 2, 0, (12, 4), &[(0, "stray")], st));
    send_state(&w, 4, 12, 4, plain_modes());
    send_cells(
        &w,
        &cells_frame(50, 1, cells_flags::FULL, (12, 4), &[(0, "after-lag")], st),
    );
    assert!(wake.wait_until(|| {
        session.pump();
        session.row_text(0) == "after-lag"
    }));
    assert_eq!(
        repaints_before_marker(&mock, &session, 12, 4),
        0,
        "Event::Lagged + stray delta must NOT issue a duplicate Op::Repaint"
    );

    drop(session);
    let _ = hub.stop();
    w.lock().unwrap().shutdown(Shutdown::Both).ok();
}

#[test]
fn auto_and_cells_refuse_a_daemon_older_than_1_14_without_subscribing() {
    let wake = Arc::new(WakeSignal::default());
    // Neither `SubscribeMode::Auto` nor `SubscribeMode::Cells` falls back to raw against a
    // daemon older than 1.14 (with no cells at 1.10, or unpaced cells at 1.13). Both fail
    // locally naming 1.14 and the upgrade before sending `subscribe` or `create`.
    for mode in [SubscribeMode::Auto, SubscribeMode::Cells] {
        for (proto, has_cells) in [([1, 10], false), ([1, 13], true)] {
            let scratch = ScratchDir::new("refuse");
            let mock = Mock::start(
                scratch.socket(),
                vec![welcome(proto, has_cells, "i", 1)],
                8,
                2,
            );
            let hub = open_hub(&scratch.socket(), mode, &wake);
            let w = mock.writer();

            let attach_err = hub
                .attach_with_role("t1", Role::Attach, None, 50)
                .err()
                .expect("attach to < 1.14 must fail")
                .to_string();
            assert!(
                attach_err.contains("1.14") && attach_err.contains("upgrade"),
                "{mode:?} {proto:?} attach: {attach_err}"
            );

            let spawn_err = hub
                .spawn(&SpawnOptions::shell("t2", 8, 2))
                .err()
                .expect("spawn on < 1.14 must fail")
                .to_string();
            assert!(
                spawn_err.contains("1.14") && spawn_err.contains("upgrade"),
                "{mode:?} {proto:?} spawn: {spawn_err}"
            );

            // Ping orders behind any request that would have been written: proves zero
            // `subscribe` or `create` requests reached the older daemon.
            hub.client().ping().expect("ping marker");
            let (_, before) = mock.next_op("ping");
            assert!(
                before.is_empty(),
                "{mode:?} {proto:?}: expected no requests before ping, saw {before:?}"
            );
            assert_eq!(mock.credits_on_old.load(Ordering::Relaxed), 0);

            let _ = hub.stop();
            w.lock().unwrap().shutdown(Shutdown::Both).ok();
            drop(mock);
        }
    }
}

#[test]
fn explicit_raw_mode_subscribes_raw_on_both_older_and_1_14_daemons() {
    let wake = Arc::new(WakeSignal::default());
    // Explicit `SubscribeMode::Raw` works on both older (`1.10`, `1.13`) and `1.14` daemons,
    // keeping `history_rows` and parsing VT locally.
    for (proto, has_cells) in [([1, 10], false), ([1, 13], true), ([1, 14], true)] {
        let scratch = ScratchDir::new("explicit-raw");
        let mock = Mock::start(
            scratch.socket(),
            vec![welcome(proto, has_cells, "i", 1)],
            8,
            2,
        );
        let hub = open_hub(&scratch.socket(), SubscribeMode::Raw, &wake);
        let w = mock.writer();
        let mut session = hub.attach_with_role("t1", Role::Attach, None, 50).unwrap();
        let (sub, _) = mock.next_op("subscribe");
        assert_eq!(sub["mode"], "raw", "{proto:?}: {sub}");
        assert_eq!(sub["history_rows"], 50);
        send_state(&w, 1, 8, 2, plain_modes());
        send(
            &w,
            &frame::encode_repaint(
                1,
                RepaintHead {
                    seq: 4,
                    cols: 8,
                    rows: 2,
                    flags: 0,
                },
                b"rawtext",
            ),
        );
        assert!(wake.wait_until(|| {
            session.pump();
            session.row_text(0) == "rawtext"
        }));
        assert_eq!(session.stats().cells_frames, 0);
        drop(session);
        let _ = hub.stop();
        w.lock().unwrap().shutdown(Shutdown::Both).ok();
        drop(mock);
    }

    // Spawn on 1.14 honors both `SubscribeMode::Raw` and `SubscribeMode::Cells`.
    for (mode, want) in [(SubscribeMode::Raw, "raw"), (SubscribeMode::Cells, "cells")] {
        let scratch = ScratchDir::new("modes");
        let mock = Mock::start(scratch.socket(), vec![welcome([1, 14], true, "i", 1)], 8, 2);
        let hub = open_hub(&scratch.socket(), mode, &wake);
        let w = mock.writer();
        let session = hub.spawn(&SpawnOptions::shell("t9", 8, 2)).expect("spawn");
        let (sub, before) = mock.next_op("subscribe");
        assert!(before.contains(&"create".to_owned()), "{before:?}");
        assert_eq!(sub["mode"], want, "{mode:?}: {sub}");
        drop(session);
        let _ = hub.stop();
        w.lock().unwrap().shutdown(Shutdown::Both).ok();
    }
}

#[test]
fn a_cells_reconnect_to_a_daemon_older_than_1_14_loses_the_session_with_upgrade_error() {
    let scratch = ScratchDir::new("down-err");
    // The older daemon has cells, and sends them without being granted them: reconnect must
    // fail fatally naming 1.14 and the upgrade rather than downgrading to raw.
    let mock = Mock::start(
        scratch.socket(),
        vec![
            welcome([1, 14], true, "inst", 1),
            welcome([1, 13], true, "inst", 2),
        ],
        8,
        2,
    );
    let wake = Arc::new(WakeSignal::default());
    let hub = open_hub(&scratch.socket(), SubscribeMode::Auto, &wake);
    let w1 = mock.writer();
    let mut session = hub.attach_with_role("t1", Role::Attach, None, 0).unwrap();
    let (sub, _) = mock.next_op("subscribe");
    assert_eq!(sub["mode"], "cells");
    send_state(&w1, 1, 8, 2, plain_modes());
    send_cells(
        &w1,
        &cells_frame(
            10,
            1,
            cells_flags::FULL,
            (8, 2),
            &[(0, "before")],
            WireStyle::DEFAULT,
        ),
    );
    assert!(wake.wait_until(|| {
        session.pump();
        session.row_text(0) == "before"
    }));

    // The 1.14 daemon goes away; the reconnect lands on a 1.13 daemon.
    w1.lock().unwrap().shutdown(Shutdown::Both).unwrap();
    let _w2 = mock.writer();
    assert!(wake.wait_until(|| {
        session.pump();
        matches!(session.conn_state(), PanelConnState::Lost { .. })
    }));
    match session.conn_state() {
        PanelConnState::Lost { detail } => {
            assert!(
                detail.contains("1.14") && detail.contains("upgrade"),
                "expected 1.14 upgrade error in PanelConnState::Lost, got: {detail}"
            );
        }
        other => panic!("expected PanelConnState::Lost, got {other:?}"),
    }
    match hub.daemon_state() {
        DaemonState::Gone { message, .. } => {
            assert!(
                message.contains("1.14") && message.contains("upgrade"),
                "expected 1.14 upgrade error in DaemonState::Gone, got: {message}"
            );
        }
        other => panic!("expected DaemonState::Gone, got {other:?}"),
    }

    drop(session);
    drop(hub);
    drop(_w2);
    // Server joins on drop once conn 2 sees EOF; prove zero subscribe/CREDIT reached conn 2.
    let credits_on_old = Arc::clone(&mock.credits_on_old);
    let leftover_reqs: Vec<_> = mock.reqs.try_iter().collect();
    drop(mock);
    assert!(
        leftover_reqs.is_empty(),
        "no subscribe or other request may reach the < 1.14 daemon: {leftover_reqs:?}"
    );
    assert_eq!(
        credits_on_old.load(Ordering::Relaxed),
        0,
        "no CREDIT frame may reach the < 1.14 daemon"
    );
}

#[test]
fn a_raw_reconnect_to_a_daemon_older_than_1_14_stays_live_in_raw_mode() {
    let scratch = ScratchDir::new("raw-down-ok");
    let mock = Mock::start(
        scratch.socket(),
        vec![
            welcome([1, 14], true, "inst", 1),
            welcome([1, 13], true, "inst", 2),
        ],
        8,
        2,
    );
    let wake = Arc::new(WakeSignal::default());
    let hub = open_hub(&scratch.socket(), SubscribeMode::Raw, &wake);
    let w1 = mock.writer();
    let mut session = hub.attach_with_role("t1", Role::Attach, None, 0).unwrap();
    let (sub, _) = mock.next_op("subscribe");
    assert_eq!(sub["mode"], "raw");
    send_state(&w1, 1, 8, 2, plain_modes());
    send(
        &w1,
        &frame::encode_repaint(
            1,
            RepaintHead {
                seq: 10,
                cols: 8,
                rows: 2,
                flags: 0,
            },
            b"before",
        ),
    );
    assert!(wake.wait_until(|| {
        session.pump();
        session.row_text(0) == "before"
    }));

    // Drop conn 1; explicit raw reconnects cleanly onto 1.13 and stays live.
    w1.lock().unwrap().shutdown(Shutdown::Both).unwrap();
    let w2 = mock.writer();
    let (resub, _) = mock.next_op("subscribe");
    assert_eq!(resub["mode"], "raw", "{resub}");
    send_state(&w2, 1, 8, 2, plain_modes());
    send(
        &w2,
        &frame::encode_repaint(
            1,
            RepaintHead {
                seq: 20,
                cols: 8,
                rows: 2,
                flags: 0,
            },
            b"after",
        ),
    );
    assert!(wake.wait_until(|| {
        session.pump();
        session.row_text(0) == "after"
            && matches!(session.conn_state(), PanelConnState::Live { .. })
    }));
    assert_eq!(mock.credits_on_old.load(Ordering::Relaxed), 0);
    drop(session);
    let _ = hub.stop();
    w2.lock().unwrap().shutdown(Shutdown::Both).ok();
}

#[test]
fn cells_mode_delivers_event_clipboard_writes_and_clears() {
    let scratch = ScratchDir::new("cells-clip");
    let mock = Mock::start(
        scratch.socket(),
        vec![welcome([1, 14], true, "inst", 1)],
        12,
        2,
    );
    let wake = Arc::new(WakeSignal::default());
    let hub = open_hub(&scratch.socket(), SubscribeMode::Cells, &wake);
    let w = mock.writer();
    let mut session = hub.attach_with_role("t1", Role::Attach, None, 0).unwrap();
    let (sub, _) = mock.next_op("subscribe");
    assert_eq!(sub["mode"], "cells");
    send_state(&w, 1, 12, 2, plain_modes());
    send_cells(
        &w,
        &cells_frame(
            1,
            1,
            cells_flags::FULL,
            (12, 2),
            &[(0, "cells-ready")],
            WireStyle::DEFAULT,
        ),
    );
    assert!(wake.wait_until(|| {
        session.pump();
        session.row_text(0) == "cells-ready"
    }));

    // Send 1.12 EVENT clipboard writes: standard "c", primary clear "p", and an oversized payload.
    for ev in [
        serde_json::json!({"ev": "clipboard", "selection": "c", "text": "hello-cells"}),
        serde_json::json!({"ev": "clipboard", "selection": "p", "text": ""}),
        serde_json::json!({
            "ev": "clipboard",
            "selection": "c",
            "text": "z".repeat(term_session::MAX_CLIPBOARD_WRITE_BYTES + 1),
        }),
    ] {
        send(&w, &frame::encode_json(ty::EVENT, 1, &ev));
    }

    let mut received = Vec::new();
    let mut pumped_for_clipboard = false;
    assert!(wake.wait_until(|| {
        let pumped = session.pump();
        while let Some(cw) = session.take_clipboard_write() {
            if pumped {
                pumped_for_clipboard = true;
            }
            received.push(cw);
        }
        received.len() >= 2
    }));
    assert!(
        pumped_for_clipboard,
        "TerminalSession::pump() must return true on bare OSC 52 Event::Clipboard writes"
    );
    assert_eq!(
        received,
        vec![
            term_session::ClipboardWrite {
                selection: "c".to_owned(),
                text: "hello-cells".to_owned(),
            },
            term_session::ClipboardWrite {
                selection: "p".to_owned(),
                text: String::new(),
            },
        ]
    );
    assert_eq!(session.take_clipboard_write(), None);

    drop(session);
    let _ = hub.stop();
    w.lock().unwrap().shutdown(Shutdown::Both).ok();
}

fn open_frames_hub(sock: &Path, coalesce: CoalescePolicy, wake: &Arc<WakeSignal>) -> SessionHub {
    SessionHub::connect_with(
        &Target::socket(sock.to_path_buf()),
        HubOptions {
            client_name: "cells-resize-test".into(),
            subscribe_mode: SubscribeMode::Cells,
            coalesce,
            ..HubOptions::new(PublishPace::Frames)
        },
        wake.waker(),
    )
    .expect("connect frames hub")
}

/// End-to-end live-drag test under `PublishPace::Frames`: 8 consecutive resizes publish
/// resized `CELLS (FULL)` screens immediately with ZERO quiet-window stall (even with a long
/// `resize_redraw_quiet = 1 s`), while staying strictly paced 1-screen-per-presented-frame
/// (zero wire `CREDIT` until `frame_presented()`, exactly 1 wire `CREDIT` after).
#[test]
fn continuous_live_drag_reflows_every_step_immediately_paced_one_per_presented_frame() {
    let scratch = ScratchDir::new("rsz-live-drag");
    let mock = Mock::start(
        scratch.socket(),
        vec![welcome([1, 14], true, "inst", 1)],
        10,
        3,
    );
    let wake = Arc::new(WakeSignal::default());
    // Deliberately huge `resize_redraw_quiet` / `resize_redraw_max`: if resized `CELLS (FULL)`
    // were ever held behind the quiet window again, 8 consecutive steps would take >= 8 s
    // (or freeze completely) instead of completing instantaneously!
    let hub = open_frames_hub(
        &scratch.socket(),
        CoalescePolicy {
            resize_redraw_quiet: Duration::from_secs(2),
            resize_redraw_max: Duration::from_secs(10),
            ..CoalescePolicy::default()
        },
        &wake,
    );
    let w = mock.writer();
    let mut session = hub.attach_with_role("t1", Role::Own, None, 0).unwrap();
    let _ = mock.next_op("subscribe");
    let st = WireStyle::DEFAULT;

    send_state(&w, 1, 10, 3, plain_modes());
    send_cells(
        &w,
        &cells_frame(10, 1, cells_flags::FULL, (10, 3), &[(0, "init")], st),
    );
    assert!(wake.wait_until(|| {
        session.pump();
        session.row_text(0) == "init"
    }));
    session.frame_presented();
    assert_eq!(mock.credits.recv_timeout(WAIT).expect("initial CREDIT"), 1);

    let drag_start = Instant::now();
    for step in 1u16..=8 {
        let cols = 10 + step;
        let label = format!("drag-{step}");
        let grants_before = session.stats().grants;

        session.send_resize(cols, 3);
        let (rsz_req, _) = mock.next_op("resize");
        assert_eq!(rsz_req["cols"], cols);
        assert_eq!(rsz_req["rows"], 3);
        send_state(&w, u64::from(step) + 1, cols, 3, plain_modes());
        send_cells(
            &w,
            &cells_frame(
                u64::from(step + 1) * 10,
                1,
                cells_flags::FULL,
                (cols, 3),
                &[(0, label.as_str())],
                st,
            ),
        );

        assert!(wake.wait_until(|| {
            session.pump();
            (session.screen().cols, session.screen().rows) == (cols, 3)
                && session.row_text(0) == label
        }));
        let delta = session
            .take_fill_delta()
            .expect("resized drag step must emit fill delta");
        assert!(delta.resized, "drag step {step} must report resized = true");

        // Strictly paced 1-screen-per-presented-frame: parks with ZERO wire CREDIT until
        // `frame_presented()` returns room.
        let deadline = Instant::now() + WAIT;
        while !session.waiting_for_frame() {
            assert!(
                Instant::now() < deadline,
                "step {step}: worker never parked waiting for frame_presented()"
            );
            std::thread::yield_now();
        }
        assert_eq!(session.stats().grants, grants_before);
        assert!(
            mock.credits.try_recv().is_err(),
            "step {step}: ZERO wire CREDIT may be sent before frame_presented()"
        );

        session.frame_presented();
        assert_eq!(
            mock.credits
                .recv_timeout(WAIT)
                .expect("CREDIT after present"),
            1
        );
    }
    assert!(
        drag_start.elapsed() < Duration::from_secs(1),
        "8 live-drag steps must publish immediately without waiting on 2 s quiet hold (took {:?})",
        drag_start.elapsed()
    );

    drop(session);
    let _ = hub.stop();
    w.lock().unwrap().shutdown(Shutdown::Both).ok();
}

/// Preserves the `ec807ff6` invariant end-to-end: after a resized `CELLS (FULL)` publishes
/// immediately and spends room (`!has_room`), subsequent non-lifecycle output (a post-resize
/// delta) neither publishes nor grants wire `CREDIT` until `frame_presented()` returns room.
#[test]
fn post_resize_non_lifecycle_delta_without_room_waits_for_frame_with_zero_credit() {
    let scratch = ScratchDir::new("rsz-no-room");
    let mock = Mock::start(
        scratch.socket(),
        vec![welcome([1, 14], true, "inst", 1)],
        10,
        3,
    );
    let wake = Arc::new(WakeSignal::default());
    let hub = open_frames_hub(
        &scratch.socket(),
        CoalescePolicy {
            resize_redraw_quiet: Duration::from_millis(5),
            resize_redraw_max: Duration::from_millis(50),
            ..CoalescePolicy::default()
        },
        &wake,
    );
    let w = mock.writer();
    let mut session = hub.attach_with_role("t1", Role::Own, None, 0).unwrap();
    let _ = mock.next_op("subscribe");
    let st = WireStyle::DEFAULT;

    send_state(&w, 1, 10, 3, plain_modes());
    send_cells(
        &w,
        &cells_frame(10, 1, cells_flags::FULL, (10, 3), &[(0, "v1")], st),
    );
    assert!(wake.wait_until(|| {
        session.pump();
        session.row_text(0) == "v1"
    }));
    session.frame_presented();
    assert_eq!(mock.credits.recv_timeout(WAIT).expect("initial CREDIT"), 1);

    // Resized FULL publishes immediately and SPENDS room (`!has_room`).
    session.send_resize(16, 5);
    let _ = mock.next_op("resize");
    send_state(&w, 2, 16, 5, plain_modes());
    send_cells(
        &w,
        &cells_frame(20, 1, cells_flags::FULL, (16, 5), &[(0, "resized")], st),
    );
    assert!(wake.wait_until(|| {
        session.pump();
        (session.screen().cols, session.screen().rows) == (16, 5)
            && session.row_text(0) == "resized"
    }));
    let gen_resized = session.screen().generation;
    let deadline = Instant::now() + WAIT;
    while !session.waiting_for_frame() {
        assert!(Instant::now() < deadline, "never parked after resized FULL");
        std::thread::yield_now();
    }
    let grants_after_resize = session.stats().grants;

    // Do NOT call `frame_presented()`: room stays SPENT (`!has_room`).
    // A post-resize non-lifecycle delta arrives alongside a bell barrier -> must park in
    // `WaitRoom`, NOT publish, and grant ZERO wire CREDIT.
    let waits0 = session.stats().room_waits;
    send_cells(
        &w,
        &cells_frame(30, 2, 0, (16, 5), &[(0, "delta-held")], st),
    );
    send(
        &w,
        &frame::encode_json(ty::EVENT, 1, &serde_json::json!({"ev": "bell"})),
    );
    assert!(wake.wait_until(|| {
        session.pump();
        assert_ne!(
            session.row_text(0),
            "delta-held",
            "non-lifecycle delta must NOT publish while !has_room"
        );
        session.stats().cells_frames >= 3
            && session.stats().room_waits > waits0
            && session.take_bell() >= 1
    }));
    assert_eq!(session.row_text(0), "resized");
    assert_eq!(session.screen().generation, gen_resized);
    assert!(session.waiting_for_frame());
    assert_eq!(session.stats().grants, grants_after_resize);
    assert!(
        mock.credits.try_recv().is_err(),
        "ZERO wire CREDIT may be sent while !has_room"
    );

    // Presenting the resized screen returns room -> delta publishes and wire CREDIT flows.
    session.frame_presented();
    assert!(wake.wait_until(|| {
        session.pump();
        session.row_text(0) == "delta-held"
    }));
    assert!(session.screen().generation > gen_resized);
    session.frame_presented();
    assert_eq!(
        mock.credits
            .recv_timeout(WAIT)
            .expect("CREDIT after present"),
        1
    );

    drop(session);
    let _ = hub.stop();
    w.lock().unwrap().shutdown(Shutdown::Both).ok();
}

/// Unrequested external resize, initial subscribe `FULL`, unsuspend `FULL`, and scrollback
/// exit `FULL` all remain immediate lifecycle boundaries — verified deterministically with
/// `PublishPace::Frames` and `!has_room` (zero `frame_presented()` calls, so any non-lifecycle
/// frame would park in `WaitRoom` forever).
#[test]
fn unrequested_external_resize_subscribe_unsuspend_and_scrollback_exit_stay_immediate() {
    let scratch = ScratchDir::new("rsz-boundaries");
    let mock = Mock::start(
        scratch.socket(),
        vec![welcome([1, 14], true, "inst", 1)],
        10,
        3,
    );
    let wake = Arc::new(WakeSignal::default());
    let hub = open_frames_hub(&scratch.socket(), CoalescePolicy::default(), &wake);
    let w = mock.writer();
    let mut session = hub.attach_with_role("t1", Role::Attach, None, 0).unwrap();
    let _ = mock.next_op("subscribe");
    let st = WireStyle::DEFAULT;

    // 1. Initial subscribe FULL publishes immediately even after a same-size attach take.
    session.send_take_and_resize(10, 3);
    send_state(&w, 1, 10, 3, plain_modes());
    send_cells(
        &w,
        &cells_frame(10, 1, cells_flags::FULL, (10, 3), &[(0, "init")], st),
    );
    assert!(wake.wait_until(|| {
        session.pump();
        session.row_text(0) == "init"
    }));
    // Deliberately do NOT call `frame_presented()` -> `!has_room` for every step below!

    // 2. Unrequested external resize (EVENT state + FULL at 14x5): publishes immediately.
    send_state(&w, 2, 14, 5, plain_modes());
    send_cells(
        &w,
        &cells_frame(20, 1, cells_flags::FULL, (14, 5), &[(0, "external")], st),
    );
    assert!(wake.wait_until(|| {
        session.pump();
        (session.screen().cols, session.screen().rows) == (14, 5)
            && session.row_text(0) == "external"
    }));

    // 3. Unsuspend FULL: publishes immediately even while `!has_room`.
    session.set_visible(false);
    let _ = mock.next_op("suspend");
    session.set_visible(true);
    let _ = mock.next_op("suspend");
    send_state(&w, 3, 14, 5, plain_modes());
    send_cells(
        &w,
        &cells_frame(30, 1, cells_flags::FULL, (14, 5), &[(0, "unsuspended")], st),
    );
    assert!(wake.wait_until(|| {
        session.pump();
        session.row_text(0) == "unsuspended"
    }));

    // 4. Scrollback enter (`FULL | VIEW`) and scrollback exit (`FULL` live): both immediate!
    send_cells(
        &w,
        &cells_frame(
            30,
            1,
            cells_flags::FULL | cells_flags::VIEW,
            (14, 5),
            &[(0, "history")],
            st,
        ),
    );
    assert!(wake.wait_until(|| {
        session.pump();
        session.scrollback().viewing && session.row_text(0) == "history"
    }));
    let _ = session.view(View::Live).expect("view live");
    send_cells(
        &w,
        &cells_frame(40, 1, cells_flags::FULL, (14, 5), &[(0, "back-live")], st),
    );
    assert!(wake.wait_until(|| {
        session.pump();
        !session.scrollback().viewing && session.row_text(0) == "back-live"
    }));

    drop(session);
    let _ = hub.stop();
    w.lock().unwrap().shutdown(Shutdown::Both).ok();
}

/// End-to-end test for `AsyncCmd::Resize` when `take_with` replies `Ok` with `role != Role::Own`:
/// `TerminalSession::take_refusals()` must surface a structured `TakeRefusal` (with the known
/// owner) alongside `take_notices()`, and no `resize` op may be sent.
#[test]
fn async_resize_take_non_own_role_surfaces_take_refusal_and_skips_resize() {
    let scratch = ScratchDir::new("rsz-refusal-role");
    let mock = Mock::start_with_take_reply(
        scratch.socket(),
        vec![welcome([1, 14], true, "inst", 1)],
        10,
        3,
        Some(serde_json::json!({ "ok": true, "role": "attach" })),
    );
    let wake = Arc::new(WakeSignal::default());
    let hub = open_frames_hub(&scratch.socket(), CoalescePolicy::default(), &wake);
    let w = mock.writer();
    let mut session = hub.attach_with_role("t1", Role::Attach, None, 0).unwrap();
    let _ = mock.next_op("subscribe");

    send(
        &w,
        &frame::encode_json(
            ty::EVENT,
            1,
            &serde_json::json!({
                "ev": "state", "ver": 1, "generation": 1, "created_at": 5,
                "cols": 10, "rows": 3, "modes": plain_modes(), "title": "", "pwd": "",
                "owner": { "conn": 9, "client": "home-stage", "transient": false },
                "last_writer": null,
                "you": { "conn": 7, "role": "attach", "transient": false, "suspended": false }
            }),
        ),
    );
    assert!(wake.wait_until(|| {
        session.pump();
        session.owner().is_some()
    }));

    session.send_take_and_resize_with(
        18,
        6,
        TakeOptions {
            size: Some((18, 6)),
            if_vacant: true,
            transient: true,
            ..TakeOptions::default()
        },
    );
    let _ = mock.next_op("take");
    let mut refusals = Vec::new();
    let mut notices = Vec::new();
    assert!(wake.wait_until(|| {
        session.pump();
        refusals.extend(session.take_refusals());
        notices.extend(session.take_notices());
        !refusals.is_empty() && !notices.is_empty()
    }));
    assert_eq!(refusals.len(), 1);
    assert_eq!(refusals[0].code, code::OWNED);
    assert_eq!(
        refusals[0].owner,
        Some(OwnerInfo {
            conn: 9,
            client: "home-stage".to_owned(),
            transient: false,
        })
    );
    assert_eq!(notices, vec!["owned by another viewer"]);
    assert_eq!(session.stats().resizes_sent, 0);

    drop(session);
    let _ = hub.stop();
    w.lock().unwrap().shutdown(Shutdown::Both).ok();
}

/// End-to-end test for `AsyncCmd::Resize` when `take_with` returns `Err` (`code::OWNED`):
/// `TerminalSession::take_refusals()` must surface the structured `TakeRefusal` (including
/// `code::OWNED` and `owner`) alongside `take_notices()`, and no `resize` op may be sent.
#[test]
fn async_resize_take_owned_error_surfaces_take_refusal_and_skips_resize() {
    let scratch = ScratchDir::new("rsz-refusal-err");
    let mock = Mock::start_with_take_reply(
        scratch.socket(),
        vec![welcome([1, 14], true, "inst", 1)],
        10,
        3,
        Some(serde_json::json!({
            "ok": false,
            "error": {
                "code": "owned",
                "message": "owned by remote-stage",
                "owner": { "conn": 11, "client": "remote-stage", "transient": false }
            }
        })),
    );
    let wake = Arc::new(WakeSignal::default());
    let hub = open_frames_hub(&scratch.socket(), CoalescePolicy::default(), &wake);
    let w = mock.writer();
    let mut session = hub.attach_with_role("t1", Role::Attach, None, 0).unwrap();
    let _ = mock.next_op("subscribe");

    send_state(&w, 1, 10, 3, plain_modes());
    assert!(wake.wait_until(|| {
        session.pump();
        session.role() == Role::Attach
    }));

    session.send_take_and_resize_with(
        20,
        7,
        TakeOptions {
            size: Some((20, 7)),
            if_vacant: true,
            transient: true,
            ..TakeOptions::default()
        },
    );
    let _ = mock.next_op("take");
    let mut refusals = Vec::new();
    let mut notices = Vec::new();
    assert!(wake.wait_until(|| {
        session.pump();
        refusals.extend(session.take_refusals());
        notices.extend(session.take_notices());
        !refusals.is_empty() && !notices.is_empty()
    }));
    assert_eq!(refusals.len(), 1);
    assert_eq!(refusals[0].code, code::OWNED);
    assert_eq!(
        refusals[0].owner,
        Some(OwnerInfo {
            conn: 11,
            client: "remote-stage".to_owned(),
            transient: false,
        })
    );
    assert_eq!(notices, vec!["owned by remote-stage"]);
    assert_eq!(session.stats().resizes_sent, 0);

    drop(session);
    let _ = hub.stop();
    w.lock().unwrap().shutdown(Shutdown::Both).ok();
}
