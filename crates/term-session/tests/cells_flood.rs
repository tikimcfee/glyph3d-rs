//! Regression tests for what a `g3d-termd` peer's frame stream can make a `SessionHub` hold or
//! wait on, against a scripted mock daemon (sockets in short private `/tmp/g3d-cf-*` dirs). A
//! counting allocator measures the heap the process holds after the hub's router has provably
//! routed everything sent (a marker frame to a live terminal arrives after the flood).
//!
//! Both tests failed before the router stopped waiting on a session's inbox and the stash for
//! unclaimed handles was bounded (2026-12-19): the first held 31 MB for a handle nobody
//! subscribed to, the second left a neighbouring terminal without its frame for the 3 s the test
//! waited while the heap grew by 31 MB.

use std::alloc::{GlobalAlloc, Layout, System};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use term_session::{
    ConnectOptions, HubOptions, Role, SessionHub, SubscribeMode, Target, TerminalSession, Welcome,
};
use termd_client::cells::{
    cells_flags, encode_cells, CellsFrame, CellsHeader, WireCell, WireCursorShape, WireRow,
    WireStyle, CELLS_FORMAT_VER,
};
use termd_client::frame::{self, ty, FrameDecoder};

struct Counting;
static LIVE: AtomicIsize = AtomicIsize::new(0);

// SAFETY: every method forwards to `System` with the caller's arguments unchanged and only
// adds bookkeeping, so `System`'s guarantees carry over.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        // SAFETY: forwarded verbatim from our caller, who upholds `GlobalAlloc`'s contract.
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            LIVE.fetch_add(l.size() as isize, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        // SAFETY: forwarded verbatim from our caller, who upholds `GlobalAlloc`'s contract.
        unsafe { System.dealloc(p, l) };
        LIVE.fetch_sub(l.size() as isize, Ordering::Relaxed);
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        // SAFETY: forwarded verbatim from our caller, who upholds `GlobalAlloc`'s contract.
        let q = unsafe { System.realloc(p, l, n) };
        if !q.is_null() {
            LIVE.fetch_add(n as isize - l.size() as isize, Ordering::Relaxed);
        }
        q
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

const WAIT: Duration = Duration::from_secs(10);

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let p = PathBuf::from(format!("/tmp/g3d-cf-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&p)
            .unwrap();
        Self(p)
    }
    fn sock(&self) -> PathBuf {
        self.0.join("termd.sock")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct Wake {
    seq: Mutex<u64>,
    cv: Condvar,
}

impl Wake {
    fn waker(self: &Arc<Self>) -> Arc<dyn Fn() + Send + Sync> {
        let w = Arc::clone(self);
        Arc::new(move || {
            *w.seq.lock().unwrap() += 1;
            w.cv.notify_all();
        })
    }

    fn wait_until(&self, limit: Duration, mut pred: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + limit;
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

fn welcome() -> Welcome {
    Welcome {
        proto: [1, 11],
        daemon: "g3d-termd/mock".into(),
        engine: "mock".into(),
        ns: Some("mock".into()),
        pid: Some(std::process::id()),
        features: ["raw", "view", "status", "state_table", "cells"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
        max_frame: 16 << 20,
        instance: Some("i".into()),
        generation: Some(1),
        holder: None,
        conn: Some(7),
    }
}

/// A daemon that gives each `subscribe` the next handle (1, 2, ...) at 80x24; a subscribe for
/// id `"slow"` is answered only when the test says so, through `release_slow`.
struct Mock {
    writer: Arc<Mutex<UnixStream>>,
    release_slow: mpsc::Sender<()>,
}

struct MockStart {
    w_rx: mpsc::Receiver<Arc<Mutex<UnixStream>>>,
    slow_tx: mpsc::Sender<()>,
    h_rx: mpsc::Receiver<u32>,
}

impl MockStart {
    fn connected(self) -> (Mock, mpsc::Receiver<u32>) {
        let writer = self.w_rx.recv_timeout(WAIT).expect("mock connection");
        (
            Mock {
                writer,
                release_slow: self.slow_tx,
            },
            self.h_rx,
        )
    }
}

fn read_frame(s: &mut UnixStream, dec: &mut FrameDecoder) -> Option<frame::Frame> {
    let mut buf = [0u8; 4096];
    loop {
        if let Some(f) = dec.next_frame().ok()? {
            return Some(f);
        }
        match s.read(&mut buf) {
            Ok(0) | Err(_) => return None,
            Ok(n) => dec.feed(&buf[..n]),
        }
    }
}

impl Mock {
    /// Listens on `sock`; call [`MockStart::connected`] once the hub has connected.
    fn start(sock: PathBuf) -> MockStart {
        let listener = UnixListener::bind(&sock).unwrap();
        let (w_tx, w_rx) = mpsc::channel();
        let (slow_tx, slow_rx) = mpsc::channel::<()>();
        let (h_tx, h_rx) = mpsc::channel();
        thread::spawn(move || {
            let Ok((mut s, _)) = listener.accept() else {
                return;
            };
            let mut dec = FrameDecoder::default();
            if read_frame(&mut s, &mut dec).is_none() {
                return;
            }
            s.write_all(&frame::encode_json(ty::WELCOME, 0, &welcome()))
                .unwrap();
            let writer = Arc::new(Mutex::new(s.try_clone().unwrap()));
            let _ = w_tx.send(Arc::clone(&writer));
            let next = AtomicU32::new(1);
            let slow_rx = Mutex::new(slow_rx);
            while let Some(f) = read_frame(&mut s, &mut dec) {
                if f.ty != ty::REQUEST {
                    continue;
                }
                let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
                let mut body = match v["op"].as_str() {
                    Some("subscribe") => {
                        let h = next.fetch_add(1, Ordering::Relaxed);
                        if v["id"] == "slow" {
                            let _ = slow_rx.lock().unwrap().recv();
                        }
                        let _ = h_tx.send(h);
                        serde_json::json!({"handle": h, "role": "attach", "seq": 0,
                            "cols": 80, "rows": 24, "generation": 1, "created_at": 5})
                    }
                    _ => serde_json::json!({}),
                };
                body["req"] = v["req"].clone();
                body["ok"] = serde_json::json!(true);
                let _ = writer
                    .lock()
                    .unwrap()
                    .write_all(&frame::encode_json(ty::REPLY, 0, &body));
            }
        });
        MockStart {
            w_rx,
            slow_tx,
            h_rx,
        }
    }

    fn send(&self, bytes: &[u8]) {
        self.writer.lock().unwrap().write_all(bytes).unwrap();
    }

    fn state(&self, handle: u32) {
        let ev = serde_json::json!({
            "ev": "state", "ver": 1, "generation": 1, "created_at": 5, "cols": 80, "rows": 24,
            "modes": {"alt": false, "mouse": false, "mouse_sgr": false, "bracketed_paste": false,
                      "app_cursor": false, "focus": false},
            "title": "t", "pwd": "/", "owner": null, "last_writer": null,
            "you": {"conn": 7, "role": "attach", "transient": false, "lease": null,
                    "suspended": false}
        });
        self.send(&frame::encode_json(ty::EVENT, handle, &ev));
    }
}

fn frame_with(
    frame_id: u64,
    seq: u64,
    (cols, rows): (u16, u16),
    text_rows: &[(u16, String)],
) -> CellsFrame {
    CellsFrame {
        header: CellsHeader {
            seq,
            frame_id,
            cols,
            rows,
            flags: if frame_id == 1 { cells_flags::FULL } else { 0 },
            cursor_col: 0,
            cursor_row: 0,
            cursor_flags: CellsHeader::pack_cursor_flags(
                true,
                false,
                false,
                WireCursorShape::Block,
                false,
            ),
            format_ver: CELLS_FORMAT_VER,
            dirty_row_count: text_rows.len() as u16,
        },
        scroll: None,
        colors: None,
        styles: vec![WireStyle::DEFAULT],
        rows: text_rows
            .iter()
            .map(|(y, t)| WireRow {
                row_y: *y,
                flags: 0,
                cells: t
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

fn hub(sock: PathBuf, wake: &Arc<Wake>, request_timeout: Duration) -> SessionHub {
    SessionHub::connect_with(
        &Target::socket(sock),
        HubOptions {
            client_name: "cells-flood".into(),
            subscribe_mode: SubscribeMode::Cells,
            connect: ConnectOptions {
                request_timeout,
                ..ConnectOptions::default()
            },
            ..HubOptions::default()
        },
        wake.waker(),
    )
    .expect("connect to mock")
}

fn row0(s: &mut TerminalSession) -> String {
    s.pump();
    s.row_text(0)
}

/// Brings `session` (on `handle`) live with "ready" on row 0.
fn make_live(mock: &Mock, wake: &Wake, session: &mut TerminalSession, handle: u32) {
    mock.state(handle);
    mock.send(&encode_cells(handle, &frame_with(1, 1, (80, 24), &[(0, "ready".into())])).unwrap());
    assert!(wake.wait_until(WAIT, || row0(session) == "ready"));
}

/// A subscribe the client gave up on (request timeout) is still live on the daemon, which goes on
/// sending that terminal's frames. The hub stashes every one of them in `RoutingTable::early`
/// (for a handle that is neither installed nor in `closed_handles`), which nothing ever prunes:
/// the heap grows by everything that terminal draws, for the life of the hub.
#[test]
fn frames_for_a_timed_out_subscribe_do_not_pile_up_in_the_hub() {
    let scratch = Scratch::new("early");
    let pending = Mock::start(scratch.sock());
    let wake = Arc::new(Wake::default());
    let hub = hub(scratch.sock(), &wake, Duration::from_millis(300));
    let (mock, handles) = pending.connected();
    let mut live = hub
        .attach_with_role("live", Role::Attach, None, 0)
        .expect("attach live");
    let live_h = handles.recv_timeout(WAIT).unwrap();
    make_live(&mock, &wake, &mut live, live_h);

    let slow = hub.attach_with_role("slow", Role::Attach, None, 0);
    assert!(slow.is_err(), "the slow subscribe should time out");
    mock.release_slow.send(()).unwrap();
    let slow_h = handles.recv_timeout(WAIT).unwrap();

    let baseline = LIVE.load(Ordering::Relaxed);
    let row = "x".repeat(80);
    let rows: Vec<(u16, String)> = (0..24).map(|y| (y, row.clone())).collect();
    let mut sent = 0usize;
    for i in 0..2000u64 {
        let bytes = encode_cells(slow_h, &frame_with(i + 1, i + 1, (80, 24), &rows)).unwrap();
        sent += bytes.len();
        mock.send(&bytes);
    }
    // Marker: once the live terminal shows it, the router has routed everything before it.
    mock.send(&encode_cells(live_h, &frame_with(2, 2, (80, 24), &[(0, "after".into())])).unwrap());
    assert!(wake.wait_until(WAIT, || row0(&mut live) == "after"));
    let growth = LIVE.load(Ordering::Relaxed) - baseline;
    eprintln!(
        "sent {sent} B of CELLS for the timed-out handle {slow_h}; the process holds {growth} B more"
    );
    assert!(
        growth < 4 << 20,
        "the hub holds {growth} B for a handle no session owns ({sent} B sent)"
    );
}

/// One terminal whose frames cost more to apply than they take to arrive (here a 136-byte FULL
/// that resizes the grid to 2 Mi cells, ~15 ms each in release) fills its 2 MiB inbox; the router
/// then blocks in `SessionInbox::push`, so every other terminal on the hub stops updating, while
/// the reader thread keeps reading the socket into the unbounded `mpsc` channel between it and
/// the router (so the daemon never sees backpressure and the heap grows by whatever it sends).
#[test]
fn a_slow_terminal_does_not_freeze_the_others_on_its_hub() {
    let scratch = Scratch::new("hol");
    let pending = Mock::start(scratch.sock());
    let wake = Arc::new(Wake::default());
    let hub = hub(scratch.sock(), &wake, Duration::from_secs(10));
    let (mock, handles) = pending.connected();
    let mut heavy = hub
        .attach_with_role("heavy", Role::Attach, None, 0)
        .expect("attach heavy");
    let heavy_h = handles.recv_timeout(WAIT).unwrap();
    make_live(&mock, &wake, &mut heavy, heavy_h);
    let mut other = hub
        .attach_with_role("other", Role::Attach, None, 0)
        .expect("attach other");
    let other_h = handles.recv_timeout(WAIT).unwrap();
    make_live(&mock, &wake, &mut other, other_h);

    // ~2.2 MB of tiny FULL frames alternating between two 2 Mi-cell shapes.
    for i in 0..16_000u64 {
        let dims = if i % 2 == 0 { (4096, 512) } else { (512, 4096) };
        mock.send(&encode_cells(heavy_h, &frame_with(1, i + 10, dims, &[])).unwrap());
    }
    let baseline = LIVE.load(Ordering::Relaxed);
    // 32 MiB more for the heavy terminal: with the router blocked these sit in the reader queue.
    let row = "y".repeat(80);
    let rows: Vec<(u16, String)> = (0..24).map(|y| (y, row.clone())).collect();
    for i in 0..2000u64 {
        mock.send(&encode_cells(heavy_h, &frame_with(1, 20_000 + i, (80, 24), &rows)).unwrap());
    }
    let queued = LIVE.load(Ordering::Relaxed) - baseline;
    let t0 = Instant::now();
    mock.send(&encode_cells(other_h, &frame_with(2, 2, (80, 24), &[(0, "moved".into())])).unwrap());
    let shown = wake.wait_until(Duration::from_secs(3), || row0(&mut other) == "moved");
    eprintln!(
        "other terminal updated: {shown} after {:?}; heap grew {queued} B while the router was \
         blocked",
        t0.elapsed()
    );
    // Leave the backlog behind: joining the heavy worker would take minutes.
    std::mem::forget(heavy);
    std::mem::forget(other);
    std::mem::forget(hub);
    std::mem::forget(mock);
    assert!(
        shown,
        "another terminal on the hub stayed frozen behind the slow one"
    );
    // The heap figure is printed, not asserted: the slow terminal's own screens are 42 MB each
    // (2 Mi cells) and are allocated whenever its thread gets to them, so the process's heap at
    // one instant says nothing sure about what the router holds. The bound on a terminal's
    // unread inbox is asserted where it can be read directly (`hub::tests`,
    // `a_terminal_that_falls_behind_delays_no_neighbour_and_is_caught_up_with_a_repaint`).
}
