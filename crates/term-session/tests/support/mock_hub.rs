//! A scripted mock daemon and the helpers the hub tests share (`cells_flood.rs`,
//! `cells_stash.rs`, `frame_pace.rs`): each of those is its own test binary, because one of
//! them reads the process's heap and another holds 42 MB screens on threads it leaves running.
#![allow(
    dead_code,
    reason = "each test binary that includes this module uses part of it"
)]

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use term_session::{
    ConnectOptions, HubOptions, SessionHub, SubscribeMode, Target, TerminalSession, Welcome,
};
use termd_client::cells::{
    cells_flags, encode_cells, CellsFrame, CellsHeader, WireCell, WireCursorShape, WireRow,
    WireStyle, CELLS_FORMAT_VER,
};
use termd_client::frame::{self, ty, FrameDecoder};

pub const WAIT: Duration = Duration::from_secs(10);

pub struct Scratch(PathBuf);

impl Scratch {
    pub fn new(tag: &str) -> Self {
        let p = PathBuf::from(format!("/tmp/g3d-cf-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&p)
            .unwrap();
        Self(p)
    }
    pub fn sock(&self) -> PathBuf {
        self.0.join("termd.sock")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
pub struct Wake {
    seq: Mutex<u64>,
    cv: Condvar,
}

impl Wake {
    pub fn waker(self: &Arc<Self>) -> Arc<dyn Fn() + Send + Sync> {
        let w = Arc::clone(self);
        Arc::new(move || {
            *w.seq.lock().unwrap() += 1;
            w.cv.notify_all();
        })
    }

    pub fn wait_until(&self, limit: Duration, mut pred: impl FnMut() -> bool) -> bool {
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

pub fn welcome() -> Welcome {
    Welcome {
        proto: [1, 15],
        daemon: "g3d-termd/mock".into(),
        engine: "mock".into(),
        ns: Some("mock".into()),
        pid: Some(std::process::id()),
        features: [
            "raw",
            "view",
            "status",
            "state_table",
            "cells",
            "suspend",
            "pace",
        ]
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

/// What the client sent that is not a normal subscribe/view reply, in the order the daemon read it.
#[derive(Debug, PartialEq, Eq)]
pub enum Sent {
    /// A `FRAME_ACK` frame: the handle, and the count it carried (`None` if malformed).
    FrameAck(u32, Option<u16>),
    /// An `INPUT` frame: the handle and the bytes.
    Input(u32, Vec<u8>),
    /// An `Op::SetPace` request: `(handle, all, hz)`.
    SetPace(Option<u32>, Option<bool>, u16),
    /// An `Op::Suspend` request: `(handle, all, suspended)`.
    Suspend(Option<u32>, Option<bool>, bool),
}

/// A daemon that gives each `subscribe` the next handle (1, 2, ...) at 80x24; a subscribe for
/// id `"slow"` is answered only when the test says so, through `release_slow`.
pub struct Mock {
    writer: Arc<Mutex<UnixStream>>,
    pub release_slow: mpsc::Sender<()>,
    /// Every `FRAME_ACK` and `INPUT` frame read, in order.
    pub sent: mpsc::Receiver<Sent>,
}

pub struct MockStart {
    w_rx: mpsc::Receiver<Arc<Mutex<UnixStream>>>,
    slow_tx: mpsc::Sender<()>,
    h_rx: mpsc::Receiver<u32>,
    sent_rx: mpsc::Receiver<Sent>,
}

impl MockStart {
    pub fn connected(self) -> (Mock, mpsc::Receiver<u32>) {
        let writer = self.w_rx.recv_timeout(WAIT).expect("mock connection");
        (
            Mock {
                writer,
                release_slow: self.slow_tx,
                sent: self.sent_rx,
            },
            self.h_rx,
        )
    }
}

pub fn read_frame(s: &mut UnixStream, dec: &mut FrameDecoder) -> Option<frame::Frame> {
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
    pub fn start(sock: PathBuf) -> MockStart {
        let listener = UnixListener::bind(&sock).unwrap();
        let (w_tx, w_rx) = mpsc::channel();
        let (slow_tx, slow_rx) = mpsc::channel::<()>();
        let (h_tx, h_rx) = mpsc::channel();
        let (sent_tx, sent_rx) = mpsc::channel();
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
                if f.ty == ty::FRAME_ACK {
                    let _ =
                        sent_tx.send(Sent::FrameAck(f.stream, frame::parse_frame_ack(&f.payload)));
                    continue;
                }
                if f.ty == ty::INPUT {
                    let _ = sent_tx.send(Sent::Input(f.stream, f.payload.clone()));
                    continue;
                }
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
                    // Back to the live screen: at the bottom, ten rows of history.
                    Some("view") => serde_json::json!({"offset": 0, "max": 10}),
                    Some("set_pace") => {
                        let _ = sent_tx.send(Sent::SetPace(
                            v["handle"].as_u64().map(|h| h as u32),
                            v["all"].as_bool(),
                            v["hz"].as_u64().unwrap_or(0) as u16,
                        ));
                        serde_json::json!({})
                    }
                    Some("suspend") => {
                        let _ = sent_tx.send(Sent::Suspend(
                            v["handle"].as_u64().map(|h| h as u32),
                            v["all"].as_bool(),
                            v["suspended"].as_bool().unwrap_or(false),
                        ));
                        serde_json::json!({})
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
            sent_rx,
        }
    }

    /// An `EVENT` on `handle`.
    pub fn event(&self, handle: u32, ev: &serde_json::Value) {
        self.send(&frame::encode_json(ty::EVENT, handle, ev));
    }

    pub fn send(&self, bytes: &[u8]) {
        self.writer.lock().unwrap().write_all(bytes).unwrap();
    }

    pub fn state(&self, handle: u32) {
        self.state_titled(handle, 1, "t");
    }

    /// The terminal's state at version `ver`, with `title`.
    pub fn state_titled(&self, handle: u32, ver: u64, title: &str) {
        let ev = serde_json::json!({
            "ev": "state", "ver": ver, "generation": 1, "created_at": 5, "cols": 80, "rows": 24,
            "modes": {"alt": false, "mouse": false, "mouse_sgr": false, "bracketed_paste": false,
                      "app_cursor": false, "focus": false},
            "title": title, "pwd": "/", "owner": null, "last_writer": null,
            "you": {"conn": 7, "role": "attach", "transient": false, "lease": null,
                    "suspended": false}
        });
        self.send(&frame::encode_json(ty::EVENT, handle, &ev));
    }
}

pub fn frame_with(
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

pub fn hub(sock: PathBuf, wake: &Arc<Wake>, request_timeout: Duration) -> SessionHub {
    hub_with(sock, wake, request_timeout, SubscribeMode::Cells)
}

/// A hub on the mock whose sessions subscribe in `mode`.
pub fn hub_with(
    sock: PathBuf,
    wake: &Arc<Wake>,
    request_timeout: Duration,
    mode: SubscribeMode,
) -> SessionHub {
    SessionHub::connect_with(
        &Target::socket(sock),
        HubOptions {
            client_name: "cells-flood".into(),
            subscribe_mode: mode,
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

pub fn row0(s: &mut TerminalSession) -> String {
    s.pump();
    s.row_text(0)
}

/// Brings `session` (on `handle`) live with "ready" on row 0.
pub fn make_live(mock: &Mock, wake: &Wake, session: &mut TerminalSession, handle: u32) {
    mock.state(handle);
    mock.send(&encode_cells(handle, &frame_with(1, 1, (80, 24), &[(0, "ready".into())])).unwrap());
    assert!(wake.wait_until(WAIT, || row0(session) == "ready"));
}
