//! Deterministic, zero-sleep tests for Protocol `1.15` decoupled terminal streaming,
//! idempotent visibility (`Op::Suspend`) and per-output `pace_hz` (`Op::SetPace`) synchronization,
//! and swapchain acquire-hold / recovery / observability in `glyph-host`:
//! - Latest-wins mailbox without GPU `frame_presented()` gating + accumulating IO `FRAME_ACK`s
//!   + `stagectl tree` (`publishes`, `cells_frames`, `window_acks`, `pace_hz`).
//! - Idempotent `sync_terminal_visibility()` (`Op::Suspend`) across workspace switch, tab switch,
//!   `WindowEvent::Occluded`, `0x0` resize, and `acquire_hold` enter/leave (leaving durable
//!   ownership and PTY size untouched; zero duplicate RPCs).
//! - Per-output `pace_hz`: initial `Subscribe.pace_hz` on frame 0 and idempotent `Op::SetPace`
//!   updates when moving a terminal across outputs (60 Hz <-> 240 Hz) or when an output's cached
//!   refresh interval changes (including `CADisplayLink` `Vsync` duration updates).
//! - GPU PNG capture (`capture_output_png`) without deadlocking or starving other outputs.
//! - Failed swapchain acquire handling through the shared snapshot + `finish_failed_acquire` path:
//!   - `Timeout` uses up no bound and NEVER enters `acquire_hold` (G1): keeps output due, logs at
//!     doubling counts (`1, 2, 4, 8, ...`), and logs run end on recovery/transition (`R5`).
//!   - Non-transient failures (`Lost`/`Outdated` past `MAX_ACQUIRE_RECONFIGURE_RETRIES`,
//!     `Validation`, and `CurrentSurfaceTexture::Occluded`) enter `acquire_hold = Some(cause)`
//!     at 0 Hz, suspend hosted terminals via `Op::Suspend`, log exact cause and expose it in
//!     `stagectl tree` (`R5`), and try once on resize, scale change, un-occlude, discrete window
//!     input, or OS redraw (reconfiguring before acquire only for `Lost`/`Outdated`/`Validation`
//!     and skipping a duplicate reconfigure after `ScreenSet::resize`, `R2` + `R4`).
//!   - Live `g3d-termd` 1.15 end-to-end streaming, suspend/reveal, and `set_pace_hz`.
//!   - Smooth 2D Ortho fullscreen animation with Frame 0 reflow and decoupled IO acks.
//!
//! ### Known headless test coverage boundaries (Q4)
//! Two production `wgpu::Surface` wiring lines require a real OS window + `wgpu::Surface` and are
//! NOT covered by these headless unit tests:
//! 1. `StageApp::render_output` calling `self.apply_pre_acquire_reconfigure(output_id, reconfigure_before_acquire)`
//!    (headless helpers `present_output_for_test` and `render_output_acquire_failure_for_test`
//!    invoke `apply_pre_acquire_reconfigure` directly).
//! 2. `ScreenSet::resize` calling `self.note_output_resized(...)`
//!    (headless `on_output_resized_for_test` invokes `note_output_resized` directly).

use std::collections::HashMap;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::DirBuilderExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use glyph_compose::StageCompositor;
use glyph_wm::{SplitPlacement, SurfaceId, WindowId, WmAction, WorkspaceId};
use term_session::Target;
use termd_client::cells::{
    cells_flags, encode_cells, CellsFrame, CellsHeader, WireCell, WireCursorShape, WireRow,
    WireStyle, CELLS_FORMAT_VER,
};
use termd_client::frame::{self, ty, FrameDecoder};
use termd_client::{
    find_termd, Capture, CaptureFormat, ConnectOptions, Create, Termd, Welcome, WelcomeExt,
};

use super::control::tests::{private_dir, test_app_waking};
use super::input::AcquireRetryInput;
use super::render::{AcquireRecovery, MAX_ACQUIRE_RECONFIGURE_RETRIES};
use super::*;
use crate::launcher::AppLauncher;
use crate::screens::{AcquireHoldCause, OutputSyncMode};
use crate::StageOptions;

type AcquireFailFn = fn() -> wgpu::CurrentSurfaceTexture;

#[derive(Clone, Default)]
struct SharedLogBuf(Arc<Mutex<Vec<u8>>>);

impl SharedLogBuf {
    fn take(&self) -> String {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let out = String::from_utf8_lossy(&g).into_owned();
        g.clear();
        out
    }
}

struct SharedLogWriter(Option<Arc<Mutex<Vec<u8>>>>);

impl std::io::Write for SharedLogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Some(target) = &self.0 {
            target
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

thread_local! {
    static CAPTURED_TRACING_BUF: std::cell::RefCell<Option<SharedLogBuf>> =
        const { std::cell::RefCell::new(None) };
}

struct ThreadLocalLogMakeWriter;

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for ThreadLocalLogMakeWriter {
    type Writer = SharedLogWriter;

    fn make_writer(&'a self) -> Self::Writer {
        let target =
            CAPTURED_TRACING_BUF.with(|slot| slot.borrow().as_ref().map(|b| Arc::clone(&b.0)));
        SharedLogWriter(target)
    }
}

/// Capture `tracing` INFO+ events on the current thread into a private [`SharedLogBuf`].
///
/// Installs a single process-wide `tracing` subscriber once (routing output to a thread-local
/// buffer) rather than calling `tracing::subscriber::with_default` per test: under parallel
/// `cargo test`, concurrent thread-local `with_default` guards race on `tracing-core`'s
/// `Dispatchers::has_just_one` callsite interest cache and can cache `Interest::never()` on a
/// callsite first touched by a sibling test thread.
fn with_captured_tracing<R>(f: impl FnOnce(&SharedLogBuf) -> R) -> R {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let subscriber = tracing_subscriber::fmt::Subscriber::builder()
            .with_ansi(false)
            .without_time()
            .with_max_level(tracing::Level::INFO)
            .with_writer(ThreadLocalLogMakeWriter)
            .finish();
        let _ = tracing::subscriber::set_global_default(subscriber);
        // Rebuild after `GLOBAL_DISPATCH` is published so any callsite registered in the
        // pre-install window cannot retain `Interest::never()`.
        tracing::callsite::rebuild_interest_cache();
    });
    struct Guard(Option<SharedLogBuf>);
    impl Drop for Guard {
        fn drop(&mut self) {
            CAPTURED_TRACING_BUF.with(|slot| {
                *slot.borrow_mut() = self.0.take();
            });
        }
    }
    let buf = SharedLogBuf::default();
    let prev = CAPTURED_TRACING_BUF.with(|slot| slot.borrow_mut().replace(buf.clone()));
    let _guard = Guard(prev);
    f(&buf)
}

pub(super) const WAIT: Duration = Duration::from_secs(10);

pub(super) struct ShortScratch(PathBuf);

impl ShortScratch {
    pub(super) fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/g3d-s2-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .expect("create private /tmp scratch dir");
        Self(dir)
    }

    pub(super) fn sock(&self) -> PathBuf {
        self.0.join("termd.sock")
    }
}

impl Drop for ShortScratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
pub(super) struct WakeSignal {
    seq: Mutex<u64>,
    cv: Condvar,
}

impl WakeSignal {
    pub(super) fn waker(self: &Arc<Self>) -> Arc<dyn Fn() + Send + Sync> {
        let w = Arc::clone(self);
        Arc::new(move || {
            *w.seq.lock().unwrap_or_else(|e| e.into_inner()) += 1;
            w.cv.notify_all();
        })
    }

    pub(super) fn wait_until(&self, limit: Duration, mut pred: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + limit;
        let mut seen = *self.seq.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if pred() {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return pred();
            }
            let g = self.seq.lock().unwrap_or_else(|e| e.into_inner());
            if *g == seen {
                let (g, _) = self
                    .cv
                    .wait_timeout(g, deadline - now)
                    .unwrap_or_else(|e| e.into_inner());
                seen = *g;
            } else {
                seen = *g;
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ClientCmd {
    Subscribe {
        handle: u32,
        id: String,
        pace_hz: Option<u16>,
    },
    Suspend {
        handle: u32,
        suspended: bool,
    },
    SetPace {
        handle: Option<u32>,
        all: Option<bool>,
        hz: u16,
    },
    Release(u32),
    Input(u32, Vec<u8>),
}

/// Scripted Protocol `1.15` mock `g3d-termd` supporting `terminals_follow`, `cells` subscribe
/// with `pace_hz`, `suspend`, `set_pace`, `EVENT state`, `EVENT bell`, `CELLS` frames, and
/// recording wire `FRAME_ACK` counts separately from FIFO `AsyncCmdQueue` RPCs (`ClientCmd`).
pub(super) struct MockTermd115 {
    writer: Arc<Mutex<UnixStream>>,
    frame_acks: mpsc::Receiver<(u32, u16)>,
    ack_buf: HashMap<u32, u32>,
    cmds: mpsc::Receiver<ClientCmd>,
    resizes: mpsc::Receiver<(u32, u16, u16)>,
    next_frame_id: HashMap<u32, u64>,
    next_seq: HashMap<u32, u64>,
    next_state_ver: HashMap<u32, u64>,
    marker: u8,
}

pub(super) struct MockPending {
    writer_rx: mpsc::Receiver<Arc<Mutex<UnixStream>>>,
    frame_acks_rx: mpsc::Receiver<(u32, u16)>,
    cmds_rx: mpsc::Receiver<ClientCmd>,
    resize_rx: mpsc::Receiver<(u32, u16, u16)>,
}

impl MockPending {
    pub(super) fn connected(self) -> MockTermd115 {
        let writer = self
            .writer_rx
            .recv_timeout(WAIT)
            .expect("Stage connects to mock 1.15 termd");
        MockTermd115 {
            writer,
            frame_acks: self.frame_acks_rx,
            ack_buf: HashMap::new(),
            cmds: self.cmds_rx,
            resizes: self.resize_rx,
            next_frame_id: HashMap::new(),
            next_seq: HashMap::new(),
            next_state_ver: HashMap::new(),
            marker: 0,
        }
    }
}

fn read_wire_frame(s: &mut UnixStream, dec: &mut FrameDecoder) -> Option<frame::Frame> {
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

fn mock_welcome() -> Welcome {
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
            "suspend",
            "cells",
            "pace",
            "terminals_follow",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect(),
        max_frame: 16 << 20,
        instance: Some("mock-inst".into()),
        generation: Some(1),
        holder: None,
        conn: Some(7),
    }
}

impl MockTermd115 {
    fn start(sock: PathBuf, term_ids: &[&str]) -> MockPending {
        Self::start_with_opts(sock, term_ids, "attach", (80, 24))
    }

    pub(super) fn start_owned(
        sock: PathBuf,
        term_ids: &[&str],
        initial_size: (u16, u16),
    ) -> MockPending {
        Self::start_with_opts(sock, term_ids, "own", initial_size)
    }

    fn start_with_opts(
        sock: PathBuf,
        term_ids: &[&str],
        subscribe_role: &'static str,
        initial_size: (u16, u16),
    ) -> MockPending {
        let listener = UnixListener::bind(&sock).expect("bind mock 1.15 socket");
        let ids: Vec<String> = term_ids.iter().map(|s| (*s).to_owned()).collect();
        let (writer_tx, writer_rx) = mpsc::channel();
        let (frame_acks_tx, frame_acks_rx) = mpsc::channel();
        let (cmds_tx, cmds_rx) = mpsc::channel();
        let (resize_tx, resize_rx) = mpsc::channel();
        let (init_cols, init_rows) = initial_size;
        thread::spawn(move || {
            let Ok((mut s, _)) = listener.accept() else {
                return;
            };
            let mut dec = FrameDecoder::default();
            if read_wire_frame(&mut s, &mut dec).is_none() {
                return;
            }
            if s.write_all(&frame::encode_json(ty::WELCOME, 0, &mock_welcome()))
                .is_err()
            {
                return;
            }
            let writer = Arc::new(Mutex::new(s.try_clone().expect("clone unix stream")));
            let _ = writer_tx.send(Arc::clone(&writer));
            let next_handle = AtomicU32::new(1);
            while let Some(f) = read_wire_frame(&mut s, &mut dec) {
                match f.ty {
                    ty::FRAME_ACK => {
                        let add =
                            frame::parse_frame_ack(&f.payload).expect("valid FRAME_ACK payload");
                        let _ = frame_acks_tx.send((f.stream, add));
                    }
                    ty::INPUT => {
                        let _ = cmds_tx.send(ClientCmd::Input(f.stream, f.payload));
                    }
                    ty::REQUEST => {
                        let Ok(v) = serde_json::from_slice::<serde_json::Value>(&f.payload) else {
                            return;
                        };
                        let mut body = match v["op"].as_str() {
                            Some("terminals_follow") => {
                                let terms: Vec<serde_json::Value> = ids
                                    .iter()
                                    .enumerate()
                                    .map(|(idx, id)| {
                                        serde_json::json!({
                                            "id": id,
                                            "handle": idx + 1,
                                            "pid": 100 + idx,
                                            "argv": ["sh"],
                                            "cwd": "/tmp",
                                            "cols": init_cols,
                                            "rows": init_rows,
                                            "title": id,
                                            "label": "",
                                            "alt": false,
                                            "seq": 0,
                                            "created_at": 5,
                                            "subscribers": {"own": 0, "attach": 0, "watch": 0},
                                        })
                                    })
                                    .collect();
                                serde_json::json!({ "terminals": terms })
                            }
                            Some("subscribe") => {
                                let h = next_handle.fetch_add(1, Ordering::Relaxed);
                                let id = v["id"].as_str().unwrap_or("").to_owned();
                                let pace_hz = v["pace_hz"].as_u64().map(|p| p as u16);
                                let _ = cmds_tx.send(ClientCmd::Subscribe {
                                    handle: h,
                                    id,
                                    pace_hz,
                                });
                                serde_json::json!({
                                    "handle": h,
                                    "role": subscribe_role,
                                    "seq": 0,
                                    "cols": init_cols,
                                    "rows": init_rows,
                                    "generation": 1,
                                    "created_at": 5,
                                })
                            }
                            Some("suspend") => {
                                if let (Some(h), Some(suspended)) =
                                    (v["handle"].as_u64(), v["suspended"].as_bool())
                                {
                                    let _ = cmds_tx.send(ClientCmd::Suspend {
                                        handle: h as u32,
                                        suspended,
                                    });
                                }
                                serde_json::json!({})
                            }
                            Some("set_pace") => {
                                if let Some(hz) = v["hz"].as_u64() {
                                    let _ = cmds_tx.send(ClientCmd::SetPace {
                                        handle: v["handle"].as_u64().map(|h| h as u32),
                                        all: v["all"].as_bool(),
                                        hz: hz as u16,
                                    });
                                }
                                serde_json::json!({})
                            }
                            Some("release") => {
                                if let Some(h) = v["handle"].as_u64() {
                                    let _ = cmds_tx.send(ClientCmd::Release(h as u32));
                                }
                                serde_json::json!({})
                            }
                            Some("resize") => {
                                if let (Some(h), Some(c), Some(r)) =
                                    (v["handle"].as_u64(), v["cols"].as_u64(), v["rows"].as_u64())
                                {
                                    let _ = resize_tx.send((h as u32, c as u16, r as u16));
                                }
                                serde_json::json!({})
                            }
                            Some("take") => {
                                if let (Some(h), Some(c), Some(r)) =
                                    (v["handle"].as_u64(), v["cols"].as_u64(), v["rows"].as_u64())
                                {
                                    let _ = resize_tx.send((h as u32, c as u16, r as u16));
                                }
                                serde_json::json!({ "role": "own" })
                            }
                            _ => serde_json::json!({}),
                        };
                        body["req"] = v["req"].clone();
                        body["ok"] = serde_json::json!(true);
                        if writer
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .write_all(&frame::encode_json(ty::REPLY, 0, &body))
                            .is_err()
                        {
                            return;
                        }
                    }
                    _ => {}
                }
            }
        });
        MockPending {
            writer_rx,
            frame_acks_rx,
            cmds_rx,
            resize_rx,
        }
    }

    fn send_bytes(&self, bytes: &[u8]) {
        self.writer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .write_all(bytes)
            .expect("write frame to Stage");
    }

    fn send_state(&mut self, handle: u32, bracketed_paste: bool) {
        self.send_state_full(handle, 80, 24, "attach", bracketed_paste, "t", false);
    }

    pub(super) fn send_state_sized(&mut self, handle: u32, cols: u16, rows: u16, role: &str) {
        self.send_state_full(handle, cols, rows, role, false, "t", false);
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "test EVENT state helper covering size, role, title, and suspended state"
    )]
    fn send_state_full(
        &mut self,
        handle: u32,
        cols: u16,
        rows: u16,
        role: &str,
        bracketed_paste: bool,
        title: &str,
        suspended: bool,
    ) {
        let ver = self.next_state_ver.entry(handle).or_insert(0);
        *ver += 1;
        let ev = serde_json::json!({
            "ev": "state",
            "ver": *ver,
            "generation": 1,
            "created_at": 5,
            "cols": cols,
            "rows": rows,
            "modes": {
                "alt": false,
                "mouse": false,
                "mouse_sgr": false,
                "bracketed_paste": bracketed_paste,
                "app_cursor": false,
                "focus": false,
            },
            "title": title,
            "pwd": "/tmp",
            "owner": null,
            "last_writer": null,
            "you": {
                "conn": 7,
                "role": role,
                "transient": false,
                "lease": null,
                "suspended": suspended,
            }
        });
        self.send_bytes(&frame::encode_json(ty::EVENT, handle, &ev));
    }

    fn send_cells_row0(&mut self, handle: u32, text: &str) {
        let fid = self.next_frame_id.entry(handle).or_insert(0);
        *fid += 1;
        let frame_id = *fid;
        let seq = self.next_seq.entry(handle).or_insert(0);
        *seq += 1;
        let seq_val = *seq;
        let flags = if frame_id == 1 { cells_flags::FULL } else { 0 };
        self.send_cells_sized_row0_with_flags(handle, 80, 24, seq_val, frame_id, flags, text);
    }

    pub(super) fn send_cells_sized_row0(
        &mut self,
        handle: u32,
        cols: u16,
        rows: u16,
        full: bool,
        text: &str,
    ) {
        let fid = self.next_frame_id.entry(handle).or_insert(0);
        if full {
            *fid = 1;
        } else {
            *fid += 1;
        }
        let frame_id = *fid;
        let seq = self.next_seq.entry(handle).or_insert(0);
        *seq += 1;
        let seq_val = *seq;
        let flags = if full { cells_flags::FULL } else { 0 };
        self.send_cells_sized_row0_with_flags(handle, cols, rows, seq_val, frame_id, flags, text);
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "test wire-frame helper taking explicit cell grid dimensions and flags"
    )]
    fn send_cells_sized_row0_with_flags(
        &self,
        handle: u32,
        cols: u16,
        rows: u16,
        seq: u64,
        frame_id: u64,
        flags: u32,
        text: &str,
    ) {
        let frame = CellsFrame {
            header: CellsHeader {
                seq,
                frame_id,
                cols,
                rows,
                flags,
                cursor_col: 0,
                cursor_row: 0,
                cursor_flags: CellsHeader::pack_cursor_flags(
                    (flags & cells_flags::VIEW) == 0,
                    false,
                    false,
                    WireCursorShape::Block,
                    false,
                ),
                format_ver: CELLS_FORMAT_VER,
                dirty_row_count: 1,
            },
            scroll: None,
            colors: None,
            styles: vec![WireStyle::DEFAULT],
            rows: vec![WireRow {
                row_y: 0,
                flags: 0,
                cells: text
                    .chars()
                    .map(|c| WireCell {
                        content: u32::from(c),
                        style_idx: 0,
                        width: 1,
                    })
                    .collect(),
            }],
            clusters: Vec::new(),
            hyperlinks: None,
        };
        let encoded = encode_cells(handle, &frame).expect("encode CELLS frame");
        self.send_bytes(&encoded);
    }

    /// Sends a deterministic `INPUT` ordering barrier on `AsyncCmdQueue` via `sid` and returns
    /// every `ClientCmd` received prior to that barrier.
    fn cmds_before_barrier(&mut self, app: &StageApp, sid: SurfaceId) -> Vec<ClientCmd> {
        self.marker = self.marker.wrapping_add(1);
        let tag = self.marker;
        let Some(HostProvider::Terminal(term)) = app.providers.get(&sid) else {
            panic!("missing terminal provider {sid:?}");
        };
        let handle = term.live_handle_for_test().expect("live terminal handle");
        term.send_input_for_test(vec![b'#', tag]);
        let mut out = Vec::new();
        loop {
            match self
                .cmds
                .recv_timeout(WAIT)
                .expect("mock daemon receives barrier INPUT")
            {
                ClientCmd::Input(h, bytes) if h == handle && bytes == vec![b'#', tag] => {
                    return out;
                }
                ClientCmd::Input(_, _) => {}
                other => out.push(other),
            }
        }
    }

    pub(super) fn expect_frame_ack_at_least(&mut self, handle: u32, min_count: u32) -> u32 {
        let deadline = Instant::now() + WAIT;
        loop {
            let buffered = self.ack_buf.get(&handle).copied().unwrap_or(0);
            if buffered >= min_count {
                self.ack_buf.insert(handle, buffered - min_count);
                return buffered;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(
                !rem.is_zero(),
                "timed out waiting for FRAME_ACK >= {min_count} on handle {handle} (buffered {buffered})"
            );
            let (h, add) = self
                .frame_acks
                .recv_timeout(rem)
                .expect("expected IO FRAME_ACK from Stage");
            assert!(add >= 1, "FRAME_ACK add must be >= 1");
            *self.ack_buf.entry(h).or_insert(0) += u32::from(add);
        }
    }

    pub(super) fn next_resize(&self) -> (u32, u16, u16) {
        self.resizes
            .recv_timeout(WAIT)
            .expect("expected resize request from Stage")
    }

    pub(super) fn try_next_resize(&self) -> Option<(u32, u16, u16)> {
        self.resizes.try_recv().ok()
    }
}

pub(super) fn term_row0(app: &StageApp, sid: SurfaceId) -> String {
    let screen = app.providers[&sid]
        .as_provider()
        .cell_screen()
        .expect("terminal screen");
    screen
        .row(0)
        .iter()
        .filter_map(|c| char::from_u32(c.content))
        .filter(|c| *c != '\0')
        .collect::<String>()
        .trim_end()
        .to_owned()
}

fn term_all_text(app: &StageApp, sid: SurfaceId) -> String {
    let screen = app.providers[&sid]
        .as_provider()
        .cell_screen()
        .expect("terminal screen");
    let mut out = String::new();
    for r in 0..screen.rows {
        for c in screen.row(r) {
            if let Some(ch) = char::from_u32(c.content) {
                if ch != '\0' {
                    out.push(ch);
                }
            }
        }
        out.push('\n');
    }
    out
}

fn term_cells_frames(app: &StageApp, sid: SurfaceId) -> u64 {
    match app.providers.get(&sid) {
        Some(HostProvider::Terminal(t)) => t.session_stats().map_or(0, |s| s.cells_frames),
        _ => 0,
    }
}

fn term_window_acks(app: &StageApp, sid: SurfaceId) -> u64 {
    match app.providers.get(&sid) {
        Some(HostProvider::Terminal(t)) => t.session_stats().map_or(0, |s| s.window_acks),
        _ => 0,
    }
}

fn term_pace_hz(app: &StageApp, sid: SurfaceId) -> u16 {
    match app.providers.get(&sid) {
        Some(HostProvider::Terminal(t)) => t.session_stats().map_or(0, |s| s.pace_hz),
        _ => 0,
    }
}

fn term_publishes(app: &StageApp, sid: SurfaceId) -> u64 {
    match app.providers.get(&sid) {
        Some(HostProvider::Terminal(t)) => t.session_stats().map_or(0, |s| s.publishes),
        _ => 0,
    }
}

fn wait_publishes_at_least(app: &StageApp, sid: SurfaceId, target: u64, what: &str) {
    let deadline = Instant::now() + WAIT;
    while Instant::now() < deadline {
        if term_publishes(app, sid) >= target {
            return;
        }
        std::thread::yield_now();
    }
    panic!(
        "timed out waiting for {what}: publishes={} < {target}",
        term_publishes(app, sid)
    );
}

pub(super) fn term_handle(app: &StageApp, sid: SurfaceId) -> u32 {
    match app.providers.get(&sid) {
        Some(HostProvider::Terminal(t)) => t.live_handle_for_test().expect("live handle"),
        _ => panic!("not a live terminal"),
    }
}

pub(super) fn tick_until(
    app: &mut StageApp,
    wake: &WakeSignal,
    clock: &mut Instant,
    what: &str,
    mut pred: impl FnMut(&StageApp) -> bool,
) {
    assert!(
        wake.wait_until(WAIT, || {
            *clock += Duration::from_millis(1);
            let _ = app.tick_frame(*clock);
            pred(app)
        }),
        "timed out waiting for: {what}"
    );
}

pub(super) fn open_mock_terminal_on(
    app: &mut StageApp,
    group: &Target,
    ws: WorkspaceId,
    id: &str,
    split: SplitPlacement,
    focus: bool,
) -> (WindowId, SurfaceId) {
    let sid = app.alloc_surface_id();
    let mut provider = TerminalProvider::waiting(
        sid,
        group.clone(),
        id.to_owned(),
        Some(id.to_owned()),
        "attaching",
        crate::providers::terminal::DEFAULT_CELL_SIZE,
    );
    provider.set_home_namespace(true);
    let (win, sid) = app
        .register_provider_window_split(
            HostProvider::Terminal(Box::new(provider)),
            Some(ws),
            split,
            focus,
        )
        .expect("open terminal window");
    let pace_hz = Some(app.pace_hz_for_surface(sid));
    let ticket = app.terms.dir.attach_with_pace(group, id, pace_hz);
    app.terms.requests.insert(ticket, sid);
    (win, sid)
}

#[test]
fn stage_app_latest_wins_mailbox_and_tree_stats() {
    let scratch = ShortScratch::new("mailbox");
    let dir = private_dir("mailbox-tree");

    let wake = Arc::new(WakeSignal::default());
    let opts = StageOptions {
        termd_ns: "live-mailbox".to_owned(),
        state_path: Some(dir.0.join("live-state.json")),
        config_path: Some(dir.0.join("live-stage.json")),
        ..StageOptions::default()
    };
    let launcher = AppLauncher::with_dirs(dir.0.join("live-apps.json"), Vec::<PathBuf>::new());
    let mut app = StageApp::new(opts, wake.waker(), launcher);
    app.live_config.anim.enabled = false;
    let out = app.wm.add_output("live-out", (1280.0, 800.0), 1.0).0;
    let ws = app.wm.outputs[&out].active_workspace;
    app.install_output_hud_layers(out);
    app.screens.register_test_output(out, (1280, 800));

    let sock = scratch.sock();
    let pending = MockTermd115::start(sock.clone(), &["t1"]);
    let group = Target::Socket(sock);
    app.terms.local = group.clone();
    app.terms.dir.watch(&group);
    let (_win, sid) =
        open_mock_terminal_on(&mut app, &group, ws, "t1", SplitPlacement::Default, true);
    let mut mock = pending.connected();
    let mut clock = Instant::now();
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "live attach",
        |a| matches!(a.providers.get(&sid), Some(HostProvider::Terminal(t)) if t.is_live()),
    );
    let h = term_handle(&app, sid);
    mock.send_state(h, false);
    mock.send_cells_row0(h, "one");
    tick_until(&mut app, &wake, &mut clock, "frame one", |a| {
        term_row0(a, sid) == "one"
    });
    // Without calling `present()`, subsequent frames publish immediately via latest-wins mailbox
    // and IO `FRAME_ACK`s flow automatically from `term-session-ack`!
    mock.send_cells_row0(h, "two");
    mock.send_cells_row0(h, "three");
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "frame three without present",
        |a| term_row0(a, sid) == "three",
    );
    mock.expect_frame_ack_at_least(h, 3);
    assert!(term_window_acks(&app, sid) >= 3);
    assert_eq!(term_pace_hz(&app, sid), 60);

    // `stagectl tree` exposes `window_acks` and `pace_hz` (and omits retired `room_waits`/`grants`).
    let tree = app.build_surface_tree();
    let win_json = &tree["outputs"][0]["workspaces"][0]["windows"][0]["terminal"];
    assert!(
        win_json["window_acks"].as_u64().unwrap_or(0) >= 3,
        "tree terminal JSON must expose window_acks: {win_json}"
    );
    assert_eq!(
        win_json["pace_hz"].as_u64(),
        Some(60),
        "tree terminal JSON must expose pace_hz: {win_json}"
    );
    assert!(win_json.get("room_waits").is_none());
    assert!(win_json.get("grants").is_none());
}

/// Counterfactual zero-sleep test for `sync_terminal_visibility()` (`Op::Suspend`):
/// proves idempotent `Suspend(true)` / `Suspend(false)` dispatch across initial hidden attach,
/// workspace switch, tab switch, `WindowEvent::Occluded`, `0x0` resize, and `acquire_hold`
/// enter/leave, with zero duplicate RPCs and zero impact on durable ownership or PTY size.
#[test]
fn sync_terminal_visibility_idempotently_suspends_and_resumes_across_all_transitions() {
    let scratch = ShortScratch::new("vis-sync");
    let dir = private_dir("vis-sync");
    let wake = Arc::new(WakeSignal::default());
    let mut app = test_app_waking(&dir.0, wake.waker());
    app.live_config.anim.enabled = false;

    let out_a = *app.wm.outputs.keys().next().expect("output A");
    let ws_a1 = app.wm.outputs[&out_a].active_workspace;
    let ws_a2 = app
        .wm
        .create_workspace(out_a, "ws-a2")
        .expect("hidden workspace A2");
    let (out_b, ws_b1) = app.wm.add_output("out-b", (1280.0, 800.0), 1.0);
    app.install_output_hud_layers(out_a);
    app.install_output_hud_layers(out_b);
    app.screens.register_test_output(out_a, (1280, 800));
    app.screens.register_test_output(out_b, (1280, 800));

    let sock = scratch.sock();
    // Durable `Role::Own` verifies `set_visible(false)` never releases durable ownership or resizes.
    let pending = MockTermd115::start_owned(sock.clone(), &["a1", "a2", "tab2", "b1"], (80, 24));
    let group = Target::Socket(sock);
    app.terms.local = group.clone();
    app.terms.dir.watch(&group);

    let (win_a1, sid_a1) =
        open_mock_terminal_on(&mut app, &group, ws_a1, "a1", SplitPlacement::Default, true);
    let (win_tab2, sid_tab2) = open_mock_terminal_on(
        &mut app,
        &group,
        ws_a1,
        "tab2",
        SplitPlacement::Vertical,
        false,
    );
    // Stack `tab2` into `a1`'s column and toggle tabbed so `a1` is visible and `tab2` is hidden!
    app.wm.dispatch(WmAction::FocusWindow(win_tab2));
    app.wm
        .dispatch(WmAction::ConsumeOrExpel(glyph_wm::Side::Left));
    app.wm.dispatch(WmAction::ToggleTabbed);
    app.wm.dispatch(WmAction::FocusWindow(win_a1));
    app.drain_wm_effects();
    assert!(app.wm.window_shown(win_a1));
    assert!(!app.wm.window_shown(win_tab2));

    let (win_a2, sid_a2) = open_mock_terminal_on(
        &mut app,
        &group,
        ws_a2,
        "a2",
        SplitPlacement::Default,
        false,
    );
    assert!(!app.wm.window_shown(win_a2));
    let (win_b1, sid_b1) = open_mock_terminal_on(
        &mut app,
        &group,
        ws_b1,
        "b1",
        SplitPlacement::Default,
        false,
    );
    assert!(app.wm.window_shown(win_b1));
    app.drain_wm_effects();

    let mut mock = pending.connected();
    let mut clock = Instant::now();
    let all = [sid_a1, sid_tab2, sid_a2, sid_b1];
    tick_until(&mut app, &wake, &mut clock, "all 4 attach", |a| {
        all.iter()
            .all(|&s| matches!(a.providers.get(&s), Some(HostProvider::Terminal(t)) if t.is_live()))
    });
    let h_a1 = term_handle(&app, sid_a1);
    let h_tab2 = term_handle(&app, sid_tab2);
    let h_a2 = term_handle(&app, sid_a2);
    let h_b1 = term_handle(&app, sid_b1);

    // 1. Initial attach: already-hidden `tab2` & `a2` immediately received `Suspend(true)` ONCE,
    //    while visible `a1` & `b1` received ZERO spurious `Suspend` RPCs and ZERO `Release`.
    let initial_cmds = mock.cmds_before_barrier(&app, sid_b1);
    let suspends = |cmds: &[ClientCmd]| -> Vec<(u32, bool)> {
        cmds.iter()
            .filter_map(|c| match *c {
                ClientCmd::Suspend { handle, suspended } => Some((handle, suspended)),
                _ => None,
            })
            .collect()
    };
    let init_s = suspends(&initial_cmds);
    assert!(
        init_s.contains(&(h_tab2, true)),
        "hidden tab must suspend on attach: {init_s:?}"
    );
    assert!(
        init_s.contains(&(h_a2, true)),
        "hidden ws must suspend on attach: {init_s:?}"
    );
    assert!(
        !init_s.iter().any(|(h, _)| *h == h_b1),
        "visible terminal on Output B must not suspend on attach: {init_s:?}"
    );
    assert_eq!(
        init_s.len(),
        2,
        "visible terminals must not send spurious Suspend: {init_s:?}"
    );
    assert!(
        !initial_cmds
            .iter()
            .any(|c| matches!(c, ClientCmd::Release(_))),
        "hiding durable Role::Own terminals must never send Release: {initial_cmds:?}"
    );
    // Drain any initial attach resizes before checking hide transitions send 0 resizes.
    while mock.try_next_resize().is_some() {}

    // Repeated ticks & explicit calls are strictly idempotent (zero duplicate RPCs).
    for _ in 0..3 {
        clock += Duration::from_millis(1);
        let _ = app.tick_frame(clock);
        app.sync_provider_output_state();
    }
    assert!(
        suspends(&mock.cmds_before_barrier(&app, sid_a1)).is_empty(),
        "idempotent ticks must emit 0 duplicate Suspend RPCs"
    );

    // 2. Tab switch (`win_a1` -> `win_tab2`): suspends `a1`, unsuspends `tab2`, leaves `a2` & `b1` alone.
    app.wm.dispatch(WmAction::FocusWindow(win_tab2));
    app.drain_wm_effects();
    let tab_cmds = mock.cmds_before_barrier(&app, sid_a1);
    let tab_s = suspends(&tab_cmds);
    assert!(
        tab_s.contains(&(h_a1, true)),
        "hidden tab a1 must suspend: {tab_s:?}"
    );
    assert!(
        tab_s.contains(&(h_tab2, false)),
        "active tab tab2 must unsuspend: {tab_s:?}"
    );
    assert_eq!(
        tab_s.len(),
        2,
        "only the two flipping tabs may send Suspend: {tab_s:?}"
    );
    assert!(
        !tab_cmds.iter().any(|c| matches!(c, ClientCmd::Release(_))),
        "tab hide must not release durable ownership"
    );
    assert!(
        mock.try_next_resize().is_none(),
        "tab hide must not resize PTY"
    );

    // 3. Workspace switch (`ws_a1` -> `ws_a2`): suspends `tab2`, unsuspends `a2`, leaves `a1` & `b1` alone.
    app.wm.dispatch(WmAction::SwitchWorkspace(ws_a2));
    app.drain_wm_effects();
    let ws_cmds = mock.cmds_before_barrier(&app, sid_a2);
    let ws_s = suspends(&ws_cmds);
    assert!(
        ws_s.contains(&(h_tab2, true)),
        "leaving ws_a1 must suspend tab2: {ws_s:?}"
    );
    assert!(
        ws_s.contains(&(h_a2, false)),
        "entering ws_a2 must unsuspend a2: {ws_s:?}"
    );
    assert_eq!(
        ws_s.len(),
        2,
        "Output B must be untouched on Output A workspace switch: {ws_s:?}"
    );

    // 4. `WindowEvent::Occluded(true)` on Output A -> suspends `a2` only (Output B untouched),
    //    and redundant `Occluded(true)` emits 0 duplicates; `Occluded(false)` unsuspends `a2`.
    app.on_output_occluded(out_a, true);
    app.on_output_occluded(out_a, true);
    assert_eq!(
        suspends(&mock.cmds_before_barrier(&app, sid_a2)),
        vec![(h_a2, true)]
    );
    app.on_output_occluded(out_a, false);
    app.on_output_occluded(out_a, false);
    assert_eq!(
        suspends(&mock.cmds_before_barrier(&app, sid_a2)),
        vec![(h_a2, false)]
    );

    // 5. `0x0` resize on Output A -> suspends `a2` only; restoring `(1280, 800)` unsuspends `a2`.
    app.on_output_resized_for_test(out_a, (0, 0), None);
    assert_eq!(
        suspends(&mock.cmds_before_barrier(&app, sid_a2)),
        vec![(h_a2, true)]
    );
    app.on_output_resized_for_test(out_a, (1280, 800), None);
    assert_eq!(
        suspends(&mock.cmds_before_barrier(&app, sid_a2)),
        vec![(h_a2, false)]
    );

    // 6. Entering `acquire_hold` (`Validation`) on Output A -> suspends `a2`; recovering via
    //    discrete input / present unsuspends `a2` once (idempotently).
    let _ = app
        .render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Validation)
        .expect("enter acquire_hold");
    assert_eq!(
        suspends(&mock.cmds_before_barrier(&app, sid_a2)),
        vec![(h_a2, true)]
    );
    assert!(app.on_output_input_activity(out_a, AcquireRetryInput::FocusGained));
    app.present_output_for_test(out_a);
    assert_eq!(
        suspends(&mock.cmds_before_barrier(&app, sid_a2)),
        vec![(h_a2, false)]
    );
}

/// Counterfactual zero-sleep test for per-output `pace_hz`:
/// - `Subscribe.pace_hz` starts at each output's exact refresh rate on frame 0 (60 Hz vs 240 Hz)
///   with zero redundant `Op::SetPace`.
/// - Moving a terminal from a 60 Hz output to a 240 Hz output sends `Op::SetPace(240)` once.
/// - Changing an output's cached refresh interval (including `CADisplayLink` `Vsync` duration
///   updates) sends `Op::SetPace(120)` once, with zero duplicates on jitter rounding to 120 Hz.
#[test]
fn per_output_pace_hz_subscribes_and_updates_on_move_and_refresh_change() {
    let scratch = ShortScratch::new("pace-hz");
    let dir = private_dir("pace-hz");
    let wake = Arc::new(WakeSignal::default());
    let mut app = test_app_waking(&dir.0, wake.waker());
    app.live_config.anim.enabled = false;

    let out_60 = *app.wm.outputs.keys().next().expect("output 60Hz");
    let ws_60 = app.wm.outputs[&out_60].active_workspace;
    let (out_240, ws_240) = app.wm.add_output("out-240", (1280.0, 800.0), 1.0);
    app.install_output_hud_layers(out_60);
    app.install_output_hud_layers(out_240);
    app.screens.register_test_output(out_60, (1280, 800));
    app.screens.register_test_output(out_240, (1280, 800));
    app.screens.set_test_output_sync_mode(
        out_60,
        OutputSyncMode::TimerPaced,
        Duration::from_micros(16_667), // 60 Hz
    );
    app.screens.set_test_output_sync_mode(
        out_240,
        OutputSyncMode::DisplayLink,
        Duration::from_micros(4_167), // 240 Hz
    );

    let sock = scratch.sock();
    let pending = MockTermd115::start(sock.clone(), &["t60", "t240"]);
    let group = Target::Socket(sock);
    app.terms.local = group.clone();
    app.terms.dir.watch(&group);

    let (win_60, sid_60) = open_mock_terminal_on(
        &mut app,
        &group,
        ws_60,
        "t60",
        SplitPlacement::Default,
        true,
    );
    let (_win_240, sid_240) = open_mock_terminal_on(
        &mut app,
        &group,
        ws_240,
        "t240",
        SplitPlacement::Default,
        false,
    );

    let mut mock = pending.connected();
    let mut clock = Instant::now();
    tick_until(&mut app, &wake, &mut clock, "both attach", |a| {
        [sid_60, sid_240]
            .iter()
            .all(|&s| matches!(a.providers.get(&s), Some(HostProvider::Terminal(t)) if t.is_live()))
    });
    let h60 = term_handle(&app, sid_60);
    let h240 = term_handle(&app, sid_240);

    // 1. Frame-0 Subscribe carries each output's exact `pace_hz` with ZERO redundant `Op::SetPace`.
    let init_cmds = mock.cmds_before_barrier(&app, sid_240);
    let mut sub_paces: HashMap<u32, Option<u16>> = HashMap::new();
    let mut initial_set_paces = Vec::new();
    for cmd in &init_cmds {
        match cmd {
            ClientCmd::Subscribe {
                handle, pace_hz, ..
            } => {
                sub_paces.insert(*handle, *pace_hz);
            }
            ClientCmd::SetPace { handle, hz, .. } => {
                initial_set_paces.push((*handle, *hz));
            }
            _ => {}
        }
    }
    assert_eq!(sub_paces.get(&h60), Some(&Some(60)));
    assert_eq!(sub_paces.get(&h240), Some(&Some(240)));
    assert!(
        initial_set_paces.is_empty(),
        "initial subscribe already carries output pace_hz; expected 0 SetPace RPCs, got {initial_set_paces:?}"
    );
    assert_eq!(term_pace_hz(&app, sid_60), 60);
    assert_eq!(term_pace_hz(&app, sid_240), 240);

    let set_paces = |cmds: &[ClientCmd]| -> Vec<(Option<u32>, u16)> {
        cmds.iter()
            .filter_map(|c| match *c {
                ClientCmd::SetPace { handle, hz, .. } => Some((handle, hz)),
                _ => None,
            })
            .collect()
    };

    // 2. Move `win_60` from 60 Hz Output A to 240 Hz Output B -> emits `Op::SetPace(h60, 240)` ONCE.
    app.wm.dispatch(WmAction::DropWindow {
        window: win_60,
        workspace: ws_240,
        local_x: 100.0,
        local_y: 100.0,
    });
    app.drain_wm_effects();
    for _ in 0..3 {
        clock += Duration::from_millis(1);
        let _ = app.tick_frame(clock);
    }
    assert_eq!(
        set_paces(&mock.cmds_before_barrier(&app, sid_60)),
        vec![(Some(h60), 240)],
        "moving terminal from 60 Hz to 240 Hz output must send SetPace(240) exactly once"
    );
    assert_eq!(term_pace_hz(&app, sid_60), 240);

    // 3. `CADisplayLink` VSync duration update on Output B (240 Hz -> 120 Hz) updates BOTH
    //    terminals hosted on Output B to `120 Hz` ONCE, and jitter still rounding to 120 Hz emits 0!
    clock += Duration::from_millis(8);
    let _ = app.handle_output_vsync_at(out_240, 1.0, 1.0 / 120.0, clock);
    clock += Duration::from_millis(8);
    // Tiny ProMotion jitter that still rounds to 120 Hz -> must send 0 extra RPCs.
    let _ = app.handle_output_vsync_at(out_240, 1.0 + 1.0 / 120.0, 1.0 / 120.05, clock);
    let vsync_paces = set_paces(&mock.cmds_before_barrier(&app, sid_240));
    assert_eq!(
        vsync_paces.len(),
        2,
        "both terminals on out_240 update once: {vsync_paces:?}"
    );
    assert!(vsync_paces.contains(&(Some(h60), 120)));
    assert!(vsync_paces.contains(&(Some(h240), 120)));
    assert_eq!(term_pace_hz(&app, sid_60), 120);
    assert_eq!(term_pace_hz(&app, sid_240), 120);

    // Confirm `stagectl tree` reflects the updated 120 Hz pace.
    let tree = app.build_surface_tree();
    let out_b_json = tree["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"].as_u64() == Some(out_240.0))
        .expect("out_240 in tree");
    for w in out_b_json["workspaces"][0]["windows"].as_array().unwrap() {
        assert_eq!(w["terminal"]["pace_hz"].as_u64(), Some(120));
    }
}

#[test]
fn gpu_capture_output_png_renders_without_deadlocking_other_outputs() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let scratch = ShortScratch::new("capture");
    let dir = private_dir("capture-shot");
    let wake = Arc::new(WakeSignal::default());
    let mut app = test_app_waking(&dir.0, wake.waker());
    app.live_config.anim.enabled = false;
    let compositor = StageCompositor::new(&gpu, wgpu::TextureFormat::Bgra8UnormSrgb);
    app.shared_pipelines = Some(Arc::clone(compositor.shared_pipelines()));
    app.shared_atlas = Some(Arc::clone(compositor.shared_atlas()));
    app.compositor = Some(compositor);

    let out_a = *app.wm.outputs.keys().next().expect("output A");
    let ws_a1 = app.wm.outputs[&out_a].active_workspace;
    let ws_a2 = app
        .wm
        .create_workspace(out_a, "ws-a2")
        .expect("hidden workspace A2");
    let (out_b, ws_b1) = app.wm.add_output("out-b", (640.0, 480.0), 1.0);
    app.install_output_hud_layers(out_a);
    app.install_output_hud_layers(out_b);
    app.screens.register_test_output(out_a, (640, 480));
    app.screens.register_test_output(out_b, (640, 480));

    let sock = scratch.sock();
    let pending = MockTermd115::start(sock.clone(), &["cap-a", "cap-b", "cap-hidden"]);
    let group = Target::Socket(sock);
    app.terms.local = group.clone();
    app.terms.dir.watch(&group);

    let (_, sid_a) = open_mock_terminal_on(
        &mut app,
        &group,
        ws_a1,
        "cap-a",
        SplitPlacement::Default,
        true,
    );
    let (_, sid_b) = open_mock_terminal_on(
        &mut app,
        &group,
        ws_b1,
        "cap-b",
        SplitPlacement::Default,
        false,
    );
    let (_, sid_h) = open_mock_terminal_on(
        &mut app,
        &group,
        ws_a2,
        "cap-hidden",
        SplitPlacement::Default,
        false,
    );

    let mut mock = pending.connected();
    let mut clock = Instant::now();
    let all = [sid_a, sid_b, sid_h];
    tick_until(&mut app, &wake, &mut clock, "capture 3 attach", |a| {
        all.iter()
            .all(|&s| matches!(a.providers.get(&s), Some(HostProvider::Terminal(t)) if t.is_live()))
    });
    let ha = term_handle(&app, sid_a);
    let hb = term_handle(&app, sid_b);
    let hh = term_handle(&app, sid_h);
    for h in [ha, hb, hh] {
        mock.send_state(h, false);
        mock.send_cells_row0(h, "c1");
    }
    tick_until(&mut app, &wake, &mut clock, "visible show c1", |a| {
        term_row0(a, sid_a) == "c1" && term_row0(a, sid_b) == "c1"
    });

    // Capture Output A: PNG writes cleanly, and both Output A and Output B continue receiving
    // frames without GPU-ack coupling or starvation.
    let shot_path = dir.0.join("out-a.png");
    let info = app
        .capture_output_png_with_gpu(&gpu, Some(out_a), shot_path.to_str().unwrap())
        .expect("capture_output_png succeeds");
    assert!(info["bytes"].as_u64().unwrap_or(0) > 8);
    assert!(shot_path.is_file());

    mock.send_cells_row0(ha, "c2-a");
    mock.send_cells_row0(hb, "c2-b");
    tick_until(&mut app, &wake, &mut clock, "c2 on both outputs", |a| {
        term_row0(a, sid_a) == "c2-a" && term_row0(a, sid_b) == "c2-b"
    });
    mock.expect_frame_ack_at_least(ha, 2);
    mock.expect_frame_ack_at_least(hb, 2);
}

#[test]
fn acquire_failure_give_up_holds_output_at_zero_hz_without_looping_and_suspends_terminals() {
    let scratch = ShortScratch::new("acq-hold");
    let dir = private_dir("acq-hold");
    let wake = Arc::new(WakeSignal::default());
    let mut app = test_app_waking(&dir.0, wake.waker());
    app.live_config.anim.enabled = false;

    let out_a = *app.wm.outputs.keys().next().expect("output A");
    let ws_a1 = app.wm.outputs[&out_a].active_workspace;
    app.install_output_hud_layers(out_a);
    app.screens.register_test_output(out_a, (1280, 800));

    let sock = scratch.sock();
    let pending = MockTermd115::start(sock.clone(), &["t1", "t2"]);
    let group = Target::Socket(sock);
    app.terms.local = group.clone();
    app.terms.dir.watch(&group);
    let (_, sid1) =
        open_mock_terminal_on(&mut app, &group, ws_a1, "t1", SplitPlacement::Default, true);
    let (_, sid2) = open_mock_terminal_on(
        &mut app,
        &group,
        ws_a1,
        "t2",
        SplitPlacement::Vertical,
        false,
    );

    let mut mock = pending.connected();
    let mut clock = Instant::now();
    tick_until(&mut app, &wake, &mut clock, "both attach", |a| {
        [sid1, sid2]
            .iter()
            .all(|&s| matches!(a.providers.get(&s), Some(HostProvider::Terminal(t)) if t.is_live()))
    });
    let h1 = term_handle(&app, sid1);
    let h2 = term_handle(&app, sid2);
    for (h, text) in [(h1, "s1"), (h2, "b1")] {
        mock.send_state(h, false);
        mock.send_cells_row0(h, text);
    }
    tick_until(&mut app, &wake, &mut clock, "initial s1 + b1", |a| {
        term_row0(a, sid1) == "s1" && term_row0(a, sid2) == "b1"
    });
    let _ = mock.cmds_before_barrier(&app, sid1);

    let suspends = |cmds: &[ClientCmd]| -> Vec<(u32, bool)> {
        cmds.iter()
            .filter_map(|c| match *c {
                ClientCmd::Suspend { handle, suspended } => Some((handle, suspended)),
                _ => None,
            })
            .collect()
    };

    // 1. Transient 1st `Timeout` schedules ONE retry redraw without entering hold or suspending.
    let req0 = app.screens.redraw_requests(out_a);
    let first = app
        .render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Timeout)
        .expect("renderable output runs forward pass");
    assert_eq!(
        first,
        AcquireRecovery {
            reconfigure: false,
            request_redraw: true,
        }
    );
    assert!(app.screens.needs_redraw(out_a));
    assert!(!app.screens.is_acquire_held(out_a));
    assert_eq!(app.screens.redraw_requests(out_a), req0 + 1);
    assert!(suspends(&mock.cmds_before_barrier(&app, sid1)).is_empty());

    // 2. Retry present succeeds -> resets timeout counter.
    app.present_output_for_test(out_a);
    assert_eq!(
        app.screens
            .draw_state_mut(out_a)
            .unwrap()
            .consecutive_acquire_timeouts,
        0
    );

    // Helper: once `out_a` is in `acquire_held`, both terminals are suspended via `Op::Suspend(true)`
    // and held output issues 0 redraws across ticks.
    let assert_held_at_zero_hz =
        |mock: &mut MockTermd115, app: &mut StageApp, clock: &mut Instant, tag: &str| {
            assert!(
                app.screens.is_acquire_held(out_a),
                "{tag}: output must be acquire_held"
            );
            assert!(
                !app.screens.is_output_renderable(out_a),
                "{tag}: acquire_held output must report is_output_renderable == false"
            );
            assert!(
                !app.screens.needs_redraw(out_a),
                "{tag}: acquire_held output must clear needs_redraw"
            );
            let s = suspends(&mock.cmds_before_barrier(app, sid1));
            assert!(
                s.contains(&(h1, true)) && s.contains(&(h2, true)),
                "{tag}: entering acquire_hold must suspend all hosted terminals: {s:?}"
            );
            let req_held = app.screens.redraw_requests(out_a);
            for idx in 1..=3 {
                mock.send_cells_row0(h1, &format!("{tag}-t1-{idx}"));
                *clock += Duration::from_millis(1);
                let _ = app.tick_frame(*clock);
                assert!(
                    !app.screens.needs_redraw(out_a),
                    "{tag} frame {idx}: held output must stay clean"
                );
                assert_eq!(
                    app.screens.redraw_requests(out_a),
                    req_held,
                    "{tag} frame {idx}: held output must issue zero redraw requests"
                );
            }
        };

    // 3. G1: 10 consecutive `Timeout`s on a renderable output NEVER enter `acquire_hold`, keep
    //    `needs_redraw == true`, request a redraw on every timeout, log warnings ONLY at doubling
    //    counts (1, 2, 4, 8), and recover automatically on attempt 11's `present()` with ZERO
    //    clicks or external events!
    with_captured_tracing(|logs| {
        let req_before_timeouts = app.screens.redraw_requests(out_a);
        for attempt in 1..=10u32 {
            let rec = app
                .render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Timeout)
                .expect("renderable output runs forward pass on Timeout");
            assert_eq!(
                rec,
                AcquireRecovery {
                    reconfigure: false,
                    request_redraw: true,
                },
                "G1 timeout {attempt}: must retry next frame without reconfiguring"
            );
            assert!(
                !app.screens.is_acquire_held(out_a),
                "G1 timeout {attempt}: Timeout must NEVER enter acquire_hold"
            );
            assert_eq!(app.screens.acquire_hold_cause(out_a), None);
            assert!(app.screens.is_output_renderable(out_a));
            assert!(app.screens.needs_redraw(out_a));
            assert_eq!(
                app.screens.redraw_requests(out_a),
                req_before_timeouts + u64::from(attempt)
            );
            assert_eq!(
                app.screens
                    .draw_state_mut(out_a)
                    .unwrap()
                    .consecutive_acquire_timeouts,
                attempt
            );
        }
        // `stagectl tree` must report healthy (`acquire_held: false`, no cause) during timeouts.
        let tree_during_timeouts = app.build_surface_tree();
        assert_eq!(tree_during_timeouts["outputs"][0]["acquire_held"], false);
        assert!(tree_during_timeouts["outputs"][0]
            .get("acquire_hold_cause")
            .is_none());

        let warn_log = logs.take();
        let timeout_warn_lines: Vec<&str> = warn_log
            .lines()
            .filter(|l| l.contains("stage surface acquire timed out; retrying next frame"))
            .collect();
        assert_eq!(
            timeout_warn_lines.len(),
            4,
            "R5: 10 Timeouts must log warnings only at counts 1, 2, 4, 8; got:\n{warn_log}"
        );
        for (line, want) in timeout_warn_lines.iter().zip([1, 2, 4, 8]) {
            assert!(
                line.contains(&format!("consecutive_timeouts={want}")),
                "expected consecutive_timeouts={want} in {line:?}"
            );
        }
        assert!(!warn_log.contains("stage output entered acquire hold"));

        // Attempt 11 presents cleanly with ZERO clicks or external events -> resets timeouts and
        // logs `ended_by="presented"`.
        app.present_output_for_test(out_a);
        assert_eq!(
            app.screens
                .draw_state_mut(out_a)
                .unwrap()
                .consecutive_acquire_timeouts,
            0
        );
        let end_log = logs.take();
        assert!(
            end_log.contains("stage surface acquire timeout run ended")
                && end_log.contains("consecutive_timeouts=10")
                && end_log.contains("ended_by=\"presented\""),
            "R5: expected timeout run ended log for 10 timeouts presented; got:\n{end_log}"
        );
    });

    // 4. `Validation`: immediate `acquire_held`, suspends terminals, NO loop across 3 busy frames.
    let req_before_val = app.screens.redraw_requests(out_a);
    let val = app
        .render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Validation)
        .expect("renderable output runs forward pass");
    assert_eq!(
        val,
        AcquireRecovery {
            reconfigure: false,
            request_redraw: false,
        }
    );
    assert_eq!(app.screens.redraw_requests(out_a), req_before_val);
    assert_held_at_zero_hz(&mut mock, &mut app, &mut clock, "validation");

    // Recover via present -> unsuspends both terminals.
    app.present_output_for_test(out_a);
    let rec_s = suspends(&mock.cmds_before_barrier(&app, sid1));
    assert!(rec_s.contains(&(h1, false)) && rec_s.contains(&(h2, false)));

    // 5. Exhausted `Lost` AND exhausted `Outdated`: bounded to `MAX_ACQUIRE_RECONFIGURE_RETRIES`
    //    retries, then enters `acquire_held`, suspends terminals, NO loop across 3 busy frames.
    let reconf_cases: [(&str, AcquireFailFn); 2] = [
        ("lost", || wgpu::CurrentSurfaceTexture::Lost),
        ("outdated", || wgpu::CurrentSurfaceTexture::Outdated),
    ];
    for (tag, mk_outcome) in reconf_cases {
        for attempt in 0..MAX_ACQUIRE_RECONFIGURE_RETRIES {
            let rec = app
                .render_output_acquire_failure_for_test(out_a, mk_outcome())
                .expect("renderable output runs forward pass");
            assert_eq!(
                rec,
                AcquireRecovery {
                    reconfigure: true,
                    request_redraw: true,
                },
                "{tag} retry {attempt} must reconfigure and retry"
            );
            assert!(app.screens.needs_redraw(out_a));
            assert!(!app.screens.is_acquire_held(out_a));
        }
        let req_before_stop = app.screens.redraw_requests(out_a);
        let stopped = app
            .render_output_acquire_failure_for_test(out_a, mk_outcome())
            .expect("renderable output runs forward pass");
        assert_eq!(
            stopped,
            AcquireRecovery {
                reconfigure: false,
                request_redraw: false,
            }
        );
        assert_eq!(app.screens.redraw_requests(out_a), req_before_stop);
        assert_held_at_zero_hz(&mut mock, &mut app, &mut clock, tag);

        app.present_output_for_test(out_a);
        let rs = suspends(&mock.cmds_before_barrier(&app, sid1));
        assert!(rs.contains(&(h1, false)) && rs.contains(&(h2, false)));
        let st = app.screens.draw_state_mut(out_a).unwrap();
        assert!(!st.is_acquire_held() && !st.acquire_retry_once && !st.reconfigure_before_retry);
        assert_eq!(st.consecutive_acquire_timeouts, 0);
        assert_eq!(st.consecutive_acquire_reconfigures, 0);
    }

    // 6. `wgpu::CurrentSurfaceTexture::Occluded` enters `acquire_held`, suspends terminals, and
    //    stays at 0 Hz (even if `WindowEvent::Occluded(true)` arrives after it) until
    //    `WindowEvent::Occluded(false)` + present.
    let req_before_occ = app.screens.redraw_requests(out_a);
    let occ = app
        .render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Occluded)
        .expect("renderable output runs forward pass before wgpu reports Occluded");
    assert_eq!(
        occ,
        AcquireRecovery {
            reconfigure: false,
            request_redraw: false,
        }
    );
    assert!(!app.screens.needs_redraw(out_a));
    assert!(app.screens.is_acquire_held(out_a));
    assert_eq!(app.screens.redraw_requests(out_a), req_before_occ);
    let occ_s = suspends(&mock.cmds_before_barrier(&app, sid1));
    assert!(occ_s.contains(&(h1, true)) && occ_s.contains(&(h2, true)));

    // Subsequent `WindowEvent::Occluded(true)` emits 0 duplicate suspends.
    app.on_output_occluded(out_a, true);
    assert!(suspends(&mock.cmds_before_barrier(&app, sid1)).is_empty());

    // Un-occlude -> marks redraw and unsuspends both terminals cleanly.
    app.on_output_occluded(out_a, false);
    assert!(app.screens.needs_redraw(out_a));
    let unocc_s = suspends(&mock.cmds_before_barrier(&app, sid1));
    assert!(unocc_s.contains(&(h1, false)) && unocc_s.contains(&(h2, false)));
    app.present_output_for_test(out_a);

    // 7. Preflight while occluded or 0x0 short-circuits before snapshot/acquire (returns None,
    //    never retries).
    app.on_output_occluded(out_a, true);
    assert_eq!(
        app.render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Timeout),
        None
    );
    app.on_output_occluded(out_a, false);
    app.screens.set_test_inner_size(out_a, (0, 0));
    assert_eq!(
        app.render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Timeout),
        None
    );
}

#[test]
fn held_output_recovery_retries_once_with_reconfigure_on_each_trigger() {
    let dir = private_dir("acq-recov");
    let wake = Arc::new(WakeSignal::default());
    let mut app = test_app_waking(&dir.0, wake.waker());
    app.live_config.anim.enabled = false;

    let out_a = *app.wm.outputs.keys().next().expect("output A");
    let (out_b, _ws_b1) = app.wm.add_output("out-b", (1280.0, 800.0), 1.0);
    app.install_output_hud_layers(out_a);
    app.install_output_hud_layers(out_b);
    app.screens.register_test_output(out_a, (1280, 800));
    app.screens.register_test_output(out_b, (1280, 800));

    enum Trigger {
        Resized,
        ScaleFactorChanged,
        UnOccluded,
        WindowInput(AcquireRetryInput),
        OsRedrawRequested,
    }

    let triggers: [(&str, Trigger, bool, AcquireFailFn); 5] = [
        // `ScreenSet::resize` (modeled by `on_output_resized_for_test`) already reconfigures the
        // swapchain at the new size, so R4 skips a redundant second pre-acquire reconfigure.
        ("resized", Trigger::Resized, false, || {
            wgpu::CurrentSurfaceTexture::Lost
        }),
        ("scale-factor", Trigger::ScaleFactorChanged, false, || {
            wgpu::CurrentSurfaceTexture::Outdated
        }),
        ("un-occlude", Trigger::UnOccluded, true, || {
            wgpu::CurrentSurfaceTexture::Lost
        }),
        (
            "window-input-key",
            Trigger::WindowInput(AcquireRetryInput::Key {
                pressed: true,
                repeat: false,
            }),
            true,
            || wgpu::CurrentSurfaceTexture::Validation,
        ),
        ("os-redraw", Trigger::OsRedrawRequested, true, || {
            wgpu::CurrentSurfaceTexture::Outdated
        }),
    ];

    for (name, trigger, expect_pre_reconf, fail_tex) in triggers {
        // Put `out_a` into `acquire_held` via exhausted `Outdated` (also covers the R2 scenario
        // where retries were exhausted on `Outdated` and recovery must reconfigure first).
        for _ in 0..MAX_ACQUIRE_RECONFIGURE_RETRIES {
            let rec = app
                .render_output_acquire_failure_for_test(
                    out_a,
                    wgpu::CurrentSurfaceTexture::Outdated,
                )
                .expect("renderable retry");
            assert_eq!(
                rec,
                AcquireRecovery {
                    reconfigure: true,
                    request_redraw: true,
                }
            );
        }
        let give_up = app
            .render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Outdated)
            .expect("renderable give-up");
        assert_eq!(
            give_up,
            AcquireRecovery {
                reconfigure: false,
                request_redraw: false,
            }
        );
        assert!(app.screens.is_acquire_held(out_a));
        assert!(!app.screens.needs_redraw(out_a));

        // Unrelated output input and passive/non-discrete input on `out_a` MUST NOT release hold!
        let req_held = app.screens.redraw_requests(out_a);
        assert!(!app.on_output_input_activity(
            out_b,
            AcquireRetryInput::Key {
                pressed: true,
                repeat: false,
            }
        ));
        for non_trigger in [
            AcquireRetryInput::CursorMoved,
            AcquireRetryInput::CursorLeft,
            AcquireRetryInput::FocusLost,
            AcquireRetryInput::ModifiersChanged,
            AcquireRetryInput::Key {
                pressed: true,
                repeat: true,
            },
            AcquireRetryInput::Key {
                pressed: false,
                repeat: false,
            },
            AcquireRetryInput::MouseButton { pressed: false },
            AcquireRetryInput::ImeCommit { empty: true },
            AcquireRetryInput::Touch { started: false },
        ] {
            assert!(
                !app.on_output_input_activity(out_a, non_trigger),
                "{name}: non-trigger {non_trigger:?} must NOT release acquire_held"
            );
        }
        assert!(app.screens.is_acquire_held(out_a));
        assert!(!app.screens.needs_redraw(out_a));
        assert_eq!(app.screens.redraw_requests(out_a), req_held);

        let fire_trigger = |app: &mut StageApp, trig: &Trigger| {
            let req_before = app.screens.redraw_requests(out_a);
            match *trig {
                Trigger::Resized => {
                    app.on_output_resized_for_test(out_a, (1440, 900), None);
                    assert!(!app.screens.is_acquire_held(out_a));
                    assert!(app.screens.needs_redraw(out_a));
                    assert!(app.screens.redraw_requests(out_a) > req_before);
                }
                Trigger::ScaleFactorChanged => {
                    app.on_output_resized_for_test(out_a, (1440, 900), Some(2.0));
                    assert!(!app.screens.is_acquire_held(out_a));
                    assert!(app.screens.needs_redraw(out_a));
                    assert!(app.screens.redraw_requests(out_a) > req_before);
                }
                Trigger::UnOccluded => {
                    app.on_output_occluded(out_a, false);
                    assert!(!app.screens.is_acquire_held(out_a));
                    assert!(app.screens.needs_redraw(out_a));
                    assert_eq!(app.screens.redraw_requests(out_a), req_before + 1);
                }
                Trigger::WindowInput(input) => {
                    assert!(app.on_output_input_activity(out_a, input));
                    assert!(!app.screens.is_acquire_held(out_a));
                    assert!(app.screens.needs_redraw(out_a));
                    assert_eq!(app.screens.redraw_requests(out_a), req_before + 1);
                }
                Trigger::OsRedrawRequested => {
                    // OS-requested RedrawRequested arrives directly while still `acquire_held`.
                    assert!(app.screens.is_acquire_held(out_a));
                    assert_eq!(app.screens.redraw_requests(out_a), req_before);
                }
            }
        };

        // Subcase (i): Recovery retry STILL FAILS -> reconfigures BEFORE acquire for non-resize
        // triggers (R2) and avoids double-reconfigure after `ScreenSet::resize` (R4), tries
        // strictly ONCE (no second retry!), and immediately re-enters `acquire_hold`.
        fire_trigger(&mut app, &trigger);
        let pre_reconf_fail = app.screens.pre_acquire_reconfigures(out_a);
        let expected_delta = u64::from(expect_pre_reconf);
        let req_before_fail = app.screens.redraw_requests(out_a);
        let failed_retry = app
            .render_output_acquire_failure_for_test(out_a, fail_tex())
            .expect("recovery retry runs forward pass");
        assert_eq!(
            app.screens.pre_acquire_reconfigures(out_a),
            pre_reconf_fail + expected_delta,
            "{name} (failing retry): R2/R4 pre-acquire reconfigure count mismatch"
        );
        assert_eq!(
            failed_retry,
            AcquireRecovery {
                reconfigure: false,
                request_redraw: false,
            },
            "{name} (failing retry): must immediately re-enter hold without a second retry"
        );
        assert!(app.screens.is_acquire_held(out_a));
        assert!(!app.screens.needs_redraw(out_a));
        assert_eq!(app.screens.redraw_requests(out_a), req_before_fail);

        // Subcase (ii): Recovery retry SUCCEEDS -> `present()` resets all retry/hold state.
        fire_trigger(&mut app, &trigger);
        let pre_reconf_ok = app.screens.pre_acquire_reconfigures(out_a);
        app.present_output_for_test(out_a)
            .expect("recovery retry presents");
        assert_eq!(
            app.screens.pre_acquire_reconfigures(out_a),
            pre_reconf_ok + expected_delta,
            "{name} (succeeding retry): R2/R4 pre-acquire reconfigure count mismatch"
        );
        {
            let st = app.screens.draw_state_mut(out_a).unwrap();
            assert!(!st.is_acquire_held());
            assert!(!st.acquire_retry_once);
            assert!(!st.reconfigure_before_retry);
            assert_eq!(st.consecutive_acquire_timeouts, 0);
            assert_eq!(st.consecutive_acquire_reconfigures, 0);
        }
    }

    // Remaining discrete window input triggers each release hold for a single reconfiguring retry.
    for input in [
        AcquireRetryInput::FocusGained,
        AcquireRetryInput::MouseButton { pressed: true },
        AcquireRetryInput::MouseWheel,
        AcquireRetryInput::ImeCommit { empty: false },
        AcquireRetryInput::Touch { started: true },
    ] {
        let _ = app
            .render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Validation)
            .expect("enter hold");
        assert!(app.screens.is_acquire_held(out_a));
        let pre0 = app.screens.pre_acquire_reconfigures(out_a);
        assert!(
            app.on_output_input_activity(out_a, input),
            "{input:?} must arm recovery retry on held output"
        );
        let req_armed = app.screens.redraw_requests(out_a);
        assert!(!app.on_output_input_activity(out_a, input));
        assert_eq!(app.screens.redraw_requests(out_a), req_armed);
        app.present_output_for_test(out_a)
            .expect("recovery present succeeds");
        assert_eq!(app.screens.pre_acquire_reconfigures(out_a), pre0 + 1);
        assert!(!app.screens.is_acquire_held(out_a));
    }
}

#[test]
fn mid_acquire_non_renderable_transition_never_retries_or_reconfigures() {
    let dir = private_dir("mid-acq");
    let wake = Arc::new(WakeSignal::default());
    let mut app = test_app_waking(&dir.0, wake.waker());
    app.live_config.anim.enabled = false;

    let out_a = *app.wm.outputs.keys().next().expect("output A");
    app.install_output_hud_layers(out_a);
    app.screens.register_test_output(out_a, (1280, 800));

    // 1. Mid-acquire minimize (`0x0`) between preflight and `finish_failed_acquire`.
    let zero_cases: [(&str, AcquireFailFn); 4] = [
        ("timeout-0x0", || wgpu::CurrentSurfaceTexture::Timeout),
        ("lost-0x0", || wgpu::CurrentSurfaceTexture::Lost),
        ("outdated-0x0", || wgpu::CurrentSurfaceTexture::Outdated),
        ("validation-0x0", || wgpu::CurrentSurfaceTexture::Validation),
    ];
    for (tag, mk_tex) in zero_cases {
        app.screens.set_test_inner_size(out_a, (1280, 800));
        app.screens.mark_redraw(out_a);
        let req0 = app.screens.redraw_requests(out_a);
        let rec = app
            .render_output_acquire_failure_with_mid_transition_for_test(out_a, mk_tex(), |a| {
                a.screens.set_test_inner_size(out_a, (0, 0));
            })
            .expect("preflight passed while non-zero");
        assert_eq!(
            rec,
            AcquireRecovery {
                reconfigure: false,
                request_redraw: false,
            },
            "{tag}: mid-acquire 0x0 must not reconfigure or request redraw"
        );
        assert!(!app.screens.needs_redraw(out_a));
        assert_eq!(app.screens.redraw_requests(out_a), req0);
    }

    // 2. Mid-acquire occlusion (`Occluded(true)`) between preflight and `finish_failed_acquire`.
    let occ_cases: [(&str, AcquireFailFn); 4] = [
        ("timeout-occ", || wgpu::CurrentSurfaceTexture::Timeout),
        ("lost-occ", || wgpu::CurrentSurfaceTexture::Lost),
        ("outdated-occ", || wgpu::CurrentSurfaceTexture::Outdated),
        ("validation-occ", || wgpu::CurrentSurfaceTexture::Validation),
    ];
    for (tag, mk_tex) in occ_cases {
        app.screens.set_test_inner_size(out_a, (1280, 800));
        app.on_output_occluded(out_a, false);
        let req0 = app.screens.redraw_requests(out_a);
        let rec = app
            .render_output_acquire_failure_with_mid_transition_for_test(out_a, mk_tex(), |a| {
                a.on_output_occluded(out_a, true);
            })
            .expect("preflight passed while visible");
        assert_eq!(
            rec,
            AcquireRecovery {
                reconfigure: false,
                request_redraw: false,
            },
            "{tag}: mid-acquire occlusion must not reconfigure or request redraw"
        );
        assert!(!app.screens.needs_redraw(out_a));
        assert_eq!(app.screens.redraw_requests(out_a), req0);
    }

    // 3. Mid-acquire occlusion during a single-shot recovery retry preserves `acquire_held` and
    //    `reconfigure_before_retry = true` so later un-occlude still reconfigures before trying once.
    app.on_output_occluded(out_a, false);
    let _ = app
        .render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Validation)
        .expect("enter hold");
    assert!(app.screens.is_acquire_held(out_a));
    assert!(app.on_output_input_activity(out_a, AcquireRetryInput::FocusGained));
    let rec_mid_retry = app
        .render_output_acquire_failure_with_mid_transition_for_test(
            out_a,
            wgpu::CurrentSurfaceTexture::Timeout,
            |a| {
                a.on_output_occluded(out_a, true);
            },
        )
        .expect("recovery retry preflight passed");
    assert_eq!(
        rec_mid_retry,
        AcquireRecovery {
            reconfigure: false,
            request_redraw: false,
        }
    );
    assert!(
        app.screens.is_acquire_held(out_a),
        "mid-retry occlusion must preserve acquire_held so un-occlude still reconfigures"
    );
    let pre_before_unocc = app.screens.pre_acquire_reconfigures(out_a);
    app.on_output_occluded(out_a, false);
    app.present_output_for_test(out_a)
        .expect("un-occlude recovery retry presents");
    assert_eq!(
        app.screens.pre_acquire_reconfigures(out_a),
        pre_before_unocc + 1
    );
}

#[test]
fn timeout_during_recovery_retry_retries_without_hold_and_preserves_retry_once() {
    let dir = private_dir("to-retry");
    let wake = Arc::new(WakeSignal::default());
    let mut app = test_app_waking(&dir.0, wake.waker());
    app.live_config.anim.enabled = false;

    let out_a = *app.wm.outputs.keys().next().expect("output A");
    app.install_output_hud_layers(out_a);
    app.screens.register_test_output(out_a, (1280, 800));

    // Exhaust `Outdated` retries to enter `acquire_hold = Some(AcquireHoldCause::Outdated)`.
    for _ in 0..MAX_ACQUIRE_RECONFIGURE_RETRIES {
        let rec = app
            .render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Outdated)
            .expect("retry");
        assert!(rec.reconfigure && rec.request_redraw);
    }
    let _ = app
        .render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Outdated)
        .expect("enter hold");
    assert_eq!(
        app.screens.acquire_hold_cause(out_a),
        Some(AcquireHoldCause::Outdated)
    );

    // 1. Trigger recovery retry -> hit transient `Timeout` twice -> retries without entering hold
    //    and preserves `acquire_retry_once == true` -> then `Outdated` still sends it STRAIGHT
    //    back into `acquire_hold = Some(AcquireHoldCause::Outdated)`!
    with_captured_tracing(|logs| {
        let pre0 = app.screens.pre_acquire_reconfigures(out_a);
        assert!(app.on_output_input_activity(out_a, AcquireRetryInput::FocusGained));
        assert!(!app.screens.is_acquire_held(out_a));
        assert!(
            app.screens
                .draw_state_mut(out_a)
                .unwrap()
                .acquire_retry_once
        );

        for attempt in 1..=2u32 {
            let rec = app
                .render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Timeout)
                .expect("recovery retry runs");
            assert_eq!(
                rec,
                AcquireRecovery {
                    reconfigure: false,
                    request_redraw: true,
                },
                "Timeout {attempt} during recovery retry must keep retrying without hold"
            );
            assert!(!app.screens.is_acquire_held(out_a));
            assert!(app.screens.needs_redraw(out_a));
            let st = app.screens.draw_state_mut(out_a).unwrap();
            assert!(
                st.acquire_retry_once,
                "Timeout must NOT consume acquire_retry_once"
            );
            assert_eq!(st.consecutive_acquire_timeouts, attempt);
        }
        // Only the 1st recovery attempt ran the pre-acquire reconfigure; Timeout #2 did not.
        assert_eq!(app.screens.pre_acquire_reconfigures(out_a), pre0 + 1);

        let req_before_outdated = app.screens.redraw_requests(out_a);
        let rec_outdated = app
            .render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Outdated)
            .expect("subsequent Outdated runs");
        assert_eq!(
            rec_outdated,
            AcquireRecovery {
                reconfigure: false,
                request_redraw: false,
            },
            "Outdated after Timeout during recovery retry must go straight back to hold"
        );
        assert_eq!(
            app.screens.acquire_hold_cause(out_a),
            Some(AcquireHoldCause::Outdated)
        );
        assert!(!app.screens.needs_redraw(out_a));
        assert_eq!(app.screens.redraw_requests(out_a), req_before_outdated);
        let log_text = logs.take();
        assert!(
            log_text.contains("stage surface acquire timeout run ended")
                && log_text.contains("consecutive_timeouts=2")
                && log_text.contains("ended_by=\"outdated\""),
            "expected TimeoutRunEnded(outdated) log:\n{log_text}"
        );
        assert!(
            log_text.contains("stage output entered acquire hold")
                && log_text.contains("cause=\"outdated\""),
            "expected HoldEntered(outdated) log:\n{log_text}"
        );

        // 2. Trigger recovery retry again -> hit `Timeout` twice -> then `present()` succeeds.
        assert!(app.on_output_input_activity(out_a, AcquireRetryInput::MouseWheel));
        for _ in 0..2 {
            let rec = app
                .render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Timeout)
                .expect("retry on Timeout");
            assert_eq!(
                rec,
                AcquireRecovery {
                    reconfigure: false,
                    request_redraw: true,
                }
            );
        }
        app.present_output_for_test(out_a)
            .expect("recovery succeeds after transient Timeouts");
        let st = app.screens.draw_state_mut(out_a).unwrap();
        assert!(!st.is_acquire_held());
        assert!(!st.acquire_retry_once);
        assert_eq!(st.consecutive_acquire_timeouts, 0);
        assert_eq!(st.consecutive_acquire_reconfigures, 0);
        let ok_log = logs.take();
        assert!(
            ok_log.contains("stage surface acquire timeout run ended")
                && ok_log.contains("consecutive_timeouts=2")
                && ok_log.contains("ended_by=\"presented\""),
            "expected TimeoutRunEnded(presented) log:\n{ok_log}"
        );
    });
}

/// Q4 Gap 4 counterfactual test: entering hold via `Validation` leaves
/// `consecutive_acquire_reconfigures == 0`. Deleting `!state.acquire_retry_once &&` from the
/// `Lost | Outdated` branch of `handle_acquire_failure` would allow 2 spurious retries instead
/// of immediately re-entering `acquire_hold`, making this test fail immediately.
#[test]
fn validation_hold_recovery_retry_failing_with_outdated_or_lost_reenters_hold_immediately() {
    let dir = private_dir("q4-gap4");
    let wake = Arc::new(WakeSignal::default());
    let mut app = test_app_waking(&dir.0, wake.waker());
    app.live_config.anim.enabled = false;

    let out_a = *app.wm.outputs.keys().next().expect("output A");
    app.install_output_hud_layers(out_a);
    app.screens.register_test_output(out_a, (1280, 800));

    let cases: [(&str, AcquireFailFn, AcquireHoldCause); 2] = [
        (
            "outdated",
            || wgpu::CurrentSurfaceTexture::Outdated,
            AcquireHoldCause::Outdated,
        ),
        (
            "lost",
            || wgpu::CurrentSurfaceTexture::Lost,
            AcquireHoldCause::Lost,
        ),
    ];

    for (tag, mk_fail, expected_cause) in cases {
        app.screens.draw_state_mut(out_a).unwrap().note_presented();
        assert_eq!(
            app.screens
                .draw_state_mut(out_a)
                .unwrap()
                .consecutive_acquire_reconfigures,
            0
        );

        let enter = app
            .render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Validation)
            .expect("Validation enters hold");
        assert_eq!(
            enter,
            AcquireRecovery {
                reconfigure: false,
                request_redraw: false,
            }
        );
        assert_eq!(
            app.screens.acquire_hold_cause(out_a),
            Some(AcquireHoldCause::Validation)
        );
        assert_eq!(
            app.screens
                .draw_state_mut(out_a)
                .unwrap()
                .consecutive_acquire_reconfigures,
            0,
            "{tag}: Validation hold must leave consecutive_acquire_reconfigures == 0"
        );

        assert!(app.on_output_input_activity(out_a, AcquireRetryInput::FocusGained));
        assert!(
            app.screens
                .draw_state_mut(out_a)
                .unwrap()
                .acquire_retry_once
        );
        let req_before_fail = app.screens.redraw_requests(out_a);

        let rec = app
            .render_output_acquire_failure_for_test(out_a, mk_fail())
            .expect("recovery retry runs forward pass");
        assert_eq!(
            rec,
            AcquireRecovery {
                reconfigure: false,
                request_redraw: false,
            },
            "{tag}: recovery retry from Validation failing with {tag} must NOT retry 2 more times"
        );
        assert_eq!(
            app.screens.acquire_hold_cause(out_a),
            Some(expected_cause),
            "{tag}: must enter hold with exact cause {expected_cause:?}"
        );
        assert!(!app.screens.needs_redraw(out_a));
        assert_eq!(app.screens.redraw_requests(out_a), req_before_fail);
    }
}

/// Q4 Gap 1 counterfactual test: exercises the exact production `handle_window_event_for_output`
/// entry point (called directly by `handle_window_event`) with real `winit::event::WindowEvent`s.
/// Deleting `self.on_output_input_activity(output_id, retry_input)` makes this test fail.
#[test]
fn window_event_entry_wires_discrete_input_to_acquire_hold_recovery() {
    use winit::dpi::PhysicalPosition;
    use winit::event::{
        DeviceId, ElementState, Ime, MouseButton as WinitMouseButton, MouseScrollDelta, Touch,
        TouchPhase, WindowEvent,
    };

    let dir = private_dir("q4-gap1");
    let wake = Arc::new(WakeSignal::default());
    let mut app = test_app_waking(&dir.0, wake.waker());
    app.live_config.anim.enabled = false;

    let out_a = *app.wm.outputs.keys().next().expect("output A");
    let (out_b, _) = app.wm.add_output("out-b", (1280.0, 800.0), 1.0);
    app.install_output_hud_layers(out_a);
    app.install_output_hud_layers(out_b);
    app.screens.register_test_output(out_a, (1280, 800));
    app.screens.register_test_output(out_b, (1280, 800));

    let enter_validation_hold = |app: &mut StageApp| {
        let _ = app
            .render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Validation)
            .expect("Validation enters hold");
        assert_eq!(
            app.screens.acquire_hold_cause(out_a),
            Some(AcquireHoldCause::Validation)
        );
        assert!(!app.screens.needs_redraw(out_a));
    };

    enter_validation_hold(&mut app);
    let req_held = app.screens.redraw_requests(out_a);

    // Passive motion, leave, blur, releases, empty IME, non-started touch/pinch, and input on
    // another output MUST NOT release `out_a`'s hold when routed through `handle_window_event_for_output`.
    app.handle_window_event_for_output(None, None, out_b, WindowEvent::Focused(true));
    for ev in [
        WindowEvent::CursorMoved {
            device_id: DeviceId::dummy(),
            position: PhysicalPosition::new(50.0, 50.0),
        },
        WindowEvent::CursorLeft {
            device_id: DeviceId::dummy(),
        },
        WindowEvent::Focused(false),
        WindowEvent::ModifiersChanged(winit::event::Modifiers::default()),
        WindowEvent::MouseInput {
            device_id: DeviceId::dummy(),
            state: ElementState::Released,
            button: WinitMouseButton::Left,
        },
        WindowEvent::Ime(Ime::Commit(String::new())),
        WindowEvent::Touch(Touch {
            device_id: DeviceId::dummy(),
            phase: TouchPhase::Moved,
            location: PhysicalPosition::new(12.0, 12.0),
            force: None,
            id: 1,
        }),
        WindowEvent::PinchGesture {
            device_id: DeviceId::dummy(),
            delta: 0.1,
            phase: TouchPhase::Moved,
        },
    ] {
        app.handle_window_event_for_output(None, None, out_a, ev);
        assert!(
            app.screens.is_acquire_held(out_a),
            "non-discrete WindowEvent must NOT release acquire_hold"
        );
        assert!(!app.screens.needs_redraw(out_a));
        assert_eq!(app.screens.redraw_requests(out_a), req_held);
    }

    type WindowEventFn = fn() -> WindowEvent;
    let discrete_events: [(&str, WindowEventFn); 6] = [
        ("focused-true", || WindowEvent::Focused(true)),
        ("mouse-press", || WindowEvent::MouseInput {
            device_id: DeviceId::dummy(),
            state: ElementState::Pressed,
            button: WinitMouseButton::Left,
        }),
        ("mouse-wheel", || WindowEvent::MouseWheel {
            device_id: DeviceId::dummy(),
            delta: MouseScrollDelta::LineDelta(0.0, 1.0),
            phase: TouchPhase::Moved,
        }),
        ("ime-commit", || {
            WindowEvent::Ime(Ime::Commit("a".to_owned()))
        }),
        ("touch-started", || {
            WindowEvent::Touch(Touch {
                device_id: DeviceId::dummy(),
                phase: TouchPhase::Started,
                location: PhysicalPosition::new(10.0, 10.0),
                force: None,
                id: 2,
            })
        }),
        ("pinch-started", || WindowEvent::PinchGesture {
            device_id: DeviceId::dummy(),
            delta: 0.2,
            phase: TouchPhase::Started,
        }),
    ];

    with_captured_tracing(|logs| {
        for (name, mk_event) in discrete_events {
            if !app.screens.is_acquire_held(out_a) {
                enter_validation_hold(&mut app);
            }
            let _ = logs.take();
            let req0 = app.screens.redraw_requests(out_a);
            let pre0 = app.screens.pre_acquire_reconfigures(out_a);

            app.handle_window_event_for_output(None, None, out_a, mk_event());
            assert!(
                !app.screens.is_acquire_held(out_a),
                "Q4 Gap 1 ({name}): handle_window_event_for_output must release acquire_hold"
            );
            assert!(app.screens.needs_redraw(out_a));
            assert_eq!(app.screens.redraw_requests(out_a), req0 + 1);
            let left_log = logs.take();
            assert!(
                left_log.contains("stage output left acquire hold")
                    && left_log.contains("cause=\"validation\"")
                    && left_log.contains("trigger=\"input\""),
                "Q4 Gap 1 ({name}): expected HoldLeft(validation, input) log:\n{left_log}"
            );

            app.present_output_for_test(out_a)
                .expect("recovery retry presents");
            assert_eq!(app.screens.pre_acquire_reconfigures(out_a), pre0 + 1);
        }
    });
}

/// R5 + R4 observability test: verifies real `tracing` output for all 4 hold causes, all 5
/// recovery exit triggers, doubling timeout warnings (`1, 2, 4, 8, 16`), every timeout-run end
/// reason, `stagectl tree` (`build_surface_tree`) `acquire_held` / `acquire_hold_cause` JSON,
/// and R4's no-reconfigure rule for `AcquireHoldCause::Occluded`.
#[test]
fn acquire_hold_and_timeout_observability_logs_and_surface_tree() {
    let dir = private_dir("r5-obs");
    let wake = Arc::new(WakeSignal::default());
    let mut app = test_app_waking(&dir.0, wake.waker());
    app.live_config.anim.enabled = false;

    let out_a = *app.wm.outputs.keys().next().expect("output A");
    let (out_b, _) = app.wm.add_output("out-b", (1280.0, 800.0), 1.0);
    app.install_output_hud_layers(out_a);
    app.install_output_hud_layers(out_b);
    app.screens.register_test_output(out_a, (1280, 800));
    app.screens.register_test_output(out_b, (1280, 800));

    let find_output_json = |tree: &serde_json::Value, id: OutputId| -> serde_json::Value {
        tree["outputs"]
            .as_array()
            .expect("outputs array")
            .iter()
            .find(|o| o["id"].as_u64() == Some(id.0))
            .cloned()
            .expect("output entry in tree")
    };

    let tree0 = app.build_surface_tree();
    for id in [out_a, out_b] {
        let oj = find_output_json(&tree0, id);
        assert_eq!(oj["acquire_held"], false);
        assert!(
            oj.get("acquire_hold_cause").is_none(),
            "healthy output must omit acquire_hold_cause: {oj}"
        );
    }

    with_captured_tracing(|logs| {
        let cause_cases: [(&str, u8, AcquireFailFn, bool); 4] = [
            (
                "lost",
                MAX_ACQUIRE_RECONFIGURE_RETRIES + 1,
                || wgpu::CurrentSurfaceTexture::Lost,
                true,
            ),
            (
                "outdated",
                MAX_ACQUIRE_RECONFIGURE_RETRIES + 1,
                || wgpu::CurrentSurfaceTexture::Outdated,
                true,
            ),
            (
                "validation",
                1,
                || wgpu::CurrentSurfaceTexture::Validation,
                true,
            ),
            (
                "occluded",
                1,
                || wgpu::CurrentSurfaceTexture::Occluded,
                false,
            ),
        ];

        for (cause_str, attempts, mk_tex, expect_reconf) in cause_cases {
            let _ = logs.take();
            for _ in 0..attempts {
                let _ = app
                    .render_output_acquire_failure_for_test(out_a, mk_tex())
                    .expect("acquire failure runs");
            }
            let enter_log = logs.take();
            assert!(
                enter_log.contains("WARN")
                    && enter_log.contains("stage output entered acquire hold")
                    && enter_log.contains(&format!("output={}", out_a.0))
                    && enter_log.contains(&format!("cause=\"{cause_str}\"")),
                "R5: missing HoldEntered warn for {cause_str}:\n{enter_log}"
            );

            let tree_held = app.build_surface_tree();
            let oa = find_output_json(&tree_held, out_a);
            let ob = find_output_json(&tree_held, out_b);
            assert_eq!(
                oa["acquire_held"], true,
                "tree must show held for {cause_str}"
            );
            assert_eq!(
                oa["acquire_hold_cause"], cause_str,
                "tree must show exact cause {cause_str}: {oa}"
            );
            assert_eq!(ob["acquire_held"], false);
            assert!(ob.get("acquire_hold_cause").is_none());

            let pre0 = app.screens.pre_acquire_reconfigures(out_a);
            app.on_output_occluded(out_a, false);
            let leave_log = logs.take();
            assert!(
                leave_log.contains("INFO")
                    && leave_log.contains("stage output left acquire hold")
                    && leave_log.contains(&format!("output={}", out_a.0))
                    && leave_log.contains(&format!("cause=\"{cause_str}\""))
                    && leave_log.contains("trigger=\"unoccluded\""),
                "R5: missing HoldLeft info for {cause_str}:\n{leave_log}"
            );
            app.present_output_for_test(out_a)
                .expect("recovery present succeeds");
            assert_eq!(
                app.screens.pre_acquire_reconfigures(out_a),
                pre0 + u64::from(expect_reconf),
                "R4 pre-acquire reconfigure expectation failed for cause={cause_str}"
            );
            let tree_recovered = app.build_surface_tree();
            let oa_ok = find_output_json(&tree_recovered, out_a);
            assert_eq!(oa_ok["acquire_held"], false);
            assert!(oa_ok.get("acquire_hold_cause").is_none());
        }

        let trigger_names = ["resize", "scale_factor", "unoccluded", "input", "os_redraw"];
        for trigger in trigger_names {
            let _ = app
                .render_output_acquire_failure_for_test(
                    out_a,
                    wgpu::CurrentSurfaceTexture::Validation,
                )
                .expect("enter Validation hold");
            let _ = logs.take();
            match trigger {
                "resize" => app.on_output_resized_for_test(out_a, (1400, 900), None),
                "scale_factor" => app.on_output_resized_for_test(out_a, (1400, 900), Some(2.0)),
                "unoccluded" => app.on_output_occluded(out_a, false),
                "input" => {
                    assert!(app.on_output_input_activity(out_a, AcquireRetryInput::MouseWheel));
                }
                "os_redraw" => {
                    let _ = app.render_output_preflight(out_a).expect("os_redraw retry");
                }
                _ => unreachable!(),
            }
            let trig_log = logs.take();
            assert!(
                trig_log.contains("stage output left acquire hold")
                    && trig_log.contains("cause=\"validation\"")
                    && trig_log.contains(&format!("trigger=\"{trigger}\"")),
                "R5: missing HoldLeft for trigger={trigger}:\n{trig_log}"
            );
            app.present_output_for_test(out_a);
        }

        let _ = logs.take();
        for _ in 0..16 {
            let rec = app
                .render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Timeout)
                .expect("Timeout runs");
            assert_eq!(
                rec,
                AcquireRecovery {
                    reconfigure: false,
                    request_redraw: true,
                }
            );
        }
        let warn_log = logs.take();
        let warn_lines: Vec<&str> = warn_log
            .lines()
            .filter(|l| l.contains("stage surface acquire timed out; retrying next frame"))
            .collect();
        assert_eq!(
            warn_lines.len(),
            5,
            "R5: 16 timeouts must emit exactly 5 warnings (1, 2, 4, 8, 16); got:\n{warn_log}"
        );
        for (line, count) in warn_lines.iter().zip([1, 2, 4, 8, 16]) {
            assert!(
                line.contains(&format!("output={}", out_a.0))
                    && line.contains(&format!("consecutive_timeouts={count}")),
                "expected output={} consecutive_timeouts={count} in {line:?}",
                out_a.0
            );
        }
        app.present_output_for_test(out_a);
        let pres_log = logs.take();
        assert!(
            pres_log.contains("stage surface acquire timeout run ended")
                && pres_log.contains("consecutive_timeouts=16")
                && pres_log.contains("ended_by=\"presented\""),
            "expected ended_by=\"presented\" log:\n{pres_log}"
        );

        type EndTimeoutFn = fn(&mut StageApp, OutputId);
        let end_cases: [(&str, EndTimeoutFn); 6] = [
            ("lost", |a, o| {
                let _ =
                    a.render_output_acquire_failure_for_test(o, wgpu::CurrentSurfaceTexture::Lost);
            }),
            ("outdated", |a, o| {
                let _ = a.render_output_acquire_failure_for_test(
                    o,
                    wgpu::CurrentSurfaceTexture::Outdated,
                );
            }),
            ("validation", |a, o| {
                let _ = a.render_output_acquire_failure_for_test(
                    o,
                    wgpu::CurrentSurfaceTexture::Validation,
                );
            }),
            ("occluded", |a, o| {
                let _ = a.render_output_acquire_failure_for_test(
                    o,
                    wgpu::CurrentSurfaceTexture::Occluded,
                );
            }),
            ("zero_size", |a, o| {
                a.on_output_resized_for_test(o, (0, 0), None);
            }),
            ("window_occluded", |a, o| {
                a.on_output_occluded(o, true);
            }),
        ];
        for (ended_by, end_fn) in end_cases {
            app.on_output_occluded(out_a, false);
            app.screens.set_test_inner_size(out_a, (1280, 800));
            app.present_output_for_test(out_a);
            for _ in 0..3 {
                let _ = app.render_output_acquire_failure_for_test(
                    out_a,
                    wgpu::CurrentSurfaceTexture::Timeout,
                );
            }
            let _ = logs.take();
            end_fn(&mut app, out_a);
            let end_log = logs.take();
            assert!(
                end_log.contains("stage surface acquire timeout run ended")
                    && end_log.contains("consecutive_timeouts=3")
                    && end_log.contains(&format!("ended_by=\"{ended_by}\"")),
                "R5: expected TimeoutRunEnded(3, {ended_by}); got:\n{end_log}"
            );
            assert_eq!(
                app.screens
                    .draw_state_mut(out_a)
                    .unwrap()
                    .consecutive_acquire_timeouts,
                0
            );
        }
    });
}

/// Private scratch `g3d-termd` daemon under `/tmp` that stops the exact daemon PID it started
/// on drop (even on test panic).
struct LiveScratchDaemon {
    dir: PathBuf,
    ns: String,
}

impl LiveScratchDaemon {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/g3d-s2l-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .expect("create private daemon scratch dir");
        let ns = "s2".to_owned();
        assert!(
            dir.to_string_lossy().len() + ns.len() + 16 < 100,
            "socket path must stay under 100 bytes: {}",
            dir.display()
        );
        Self { dir, ns }
    }

    fn target(&self) -> Target {
        Target::namespace_in(&self.dir, &self.ns)
    }

    fn sock(&self) -> PathBuf {
        self.dir.join(format!("termd-{}.sock", self.ns))
    }
}

impl Drop for LiveScratchDaemon {
    fn drop(&mut self) {
        let sock = self.sock();
        let pid = std::fs::read_to_string(format!("{}.lock", sock.display()))
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok())
            .filter(|&p| p > 1);
        let opts = ConnectOptions {
            request_timeout: Duration::from_secs(2),
            ..ConnectOptions::default()
        };
        if let Ok(c) = Termd::connect_with(&self.target(), "s2-cleanup", opts, Box::new(|| {})) {
            let _ = c.stop();
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && sock.exists() {
            std::thread::yield_now();
        }
        if let Some(pid) = pid {
            // SAFETY: send SIGTERM only to the exact scratch daemon PID read from its lock file.
            unsafe {
                if libc::kill(pid, 0) == 0 {
                    libc::kill(pid, libc::SIGTERM);
                }
            }
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn wait_daemon_capture_contains(client: &Termd, id: &str, needle: &str) {
    let deadline = Instant::now() + WAIT;
    let mut last = String::new();
    while Instant::now() < deadline {
        if let Ok(cap) = client.capture(&Capture {
            id: id.into(),
            format: Some(CaptureFormat::Plain),
            history_rows: None,
            unwrap: None,
        }) {
            if cap.text.contains(needle) {
                return;
            }
            last = cap.text;
        }
        std::thread::yield_now();
    }
    panic!("daemon capture for {id:?} never contained {needle:?}; last:\n{last}");
}

#[test]
fn live_1_15_daemon_end_to_end_suspend_reveal_and_pace_hz() {
    let explicit_bin = std::env::var_os("G3D_TERMD_BIN").is_some_and(|v| !v.is_empty());
    if let Err(err) = find_termd() {
        assert!(
            !explicit_bin,
            "G3D_TERMD_BIN was set but find_termd failed: {err}"
        );
        eprintln!("SKIP live 1.15 pacing test: no g3d-termd ({err})");
        return;
    }

    let daemon = LiveScratchDaemon::new("pace15");
    let group = daemon.target();
    let client = Termd::connect_or_start_with(
        &group,
        "s2-live-pace15-driver",
        ConnectOptions::default(),
        Box::new(|| {}),
    )
    .expect("start scratch g3d-termd");
    if !client.welcome().paces_cells() {
        assert!(
            !explicit_bin,
            "G3D_TERMD_BIN daemon {:?} does not announce protocol 1.15 paced cells",
            client.welcome().proto
        );
        eprintln!(
            "SKIP live 1.15 pacing test: installed g3d-termd {:?} is older than protocol 1.15",
            client.welcome().proto
        );
        return;
    }

    client
        .create(&Create {
            id: "t1".into(),
            argv: Some(vec![
                "/bin/sh".into(),
                "-c".into(),
                "stty raw -echo 2>/dev/null || true; exec cat".into(),
            ]),
            cols: 80,
            rows: 24,
            cwd: None,
            env: None,
            env_base: None,
            if_exists: None,
            scrollback_bytes: None,
            colors: None,
            cell_px: None,
            label: None,
        })
        .expect("create live terminal t1");
    let driver_sub = client
        .subscribe("t1", termd_client::Role::Attach, None, 0)
        .expect("driver attach to write PTY input");

    let scratch_cfg = private_dir("live-1-15");
    let wake = Arc::new(WakeSignal::default());
    let mut app = test_app_waking(&scratch_cfg.0, wake.waker());
    app.live_config.anim.enabled = false;
    let out_a = *app.wm.outputs.keys().next().expect("output A");
    let ws_a1 = app.wm.outputs[&out_a].active_workspace;
    let ws_a2 = app
        .wm
        .create_workspace(out_a, "ws-a2")
        .expect("hidden workspace A2");
    app.install_output_hud_layers(out_a);
    app.screens.register_test_output(out_a, (1280, 800));
    app.screens.set_test_output_sync_mode(
        out_a,
        OutputSyncMode::DisplayLink,
        Duration::from_micros(16_667), // 60 Hz
    );

    app.terms.local = group.clone();
    app.terms.dir.watch(&group);
    let (_, sid) =
        open_mock_terminal_on(&mut app, &group, ws_a1, "t1", SplitPlacement::Default, true);
    let mut clock = Instant::now();
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "live 1.15 attach",
        |a| matches!(a.providers.get(&sid), Some(HostProvider::Terminal(t)) if t.is_live()),
    );

    let desired = match app.providers.get(&sid) {
        Some(HostProvider::Terminal(t)) => t.desired_cells(),
        _ => panic!("expected terminal"),
    };
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "attach resize FULL settled",
        |a| {
            let scr = a.providers[&sid]
                .as_provider()
                .cell_screen()
                .expect("screen");
            term_cells_frames(a, sid) >= 1 && (scr.cols, scr.rows) == desired
        },
    );
    assert_eq!(term_pace_hz(&app, sid), 60);

    // 1. Decoupled streaming: multiple bursts arrive and render WITHOUT calling `present()`,
    //    with `window_acks` advancing automatically and zero starvation!
    for marker in ["DECOUPLED_1", "DECOUPLED_2", "DECOUPLED_3"] {
        client
            .input(driver_sub.handle, format!("{marker}\r\n").as_bytes())
            .expect("write decoupled marker");
        tick_until(&mut app, &wake, &mut clock, marker, |a| {
            term_all_text(a, sid).contains(marker)
        });
    }
    assert!(
        term_window_acks(&app, sid) >= 2,
        "IO window_acks must advance without GPU present()"
    );

    // 2. Occlusion suspends at 0 Hz via `Op::Suspend(true)` -> bursts written while occluded
    //    do NOT disturb the cached screen, and un-occluding immediately delivers fresh FULL!
    app.on_output_occluded(out_a, true);
    for marker in ["OCC_BURST_1", "OCC_BURST_2", "OCC_BURST_3"] {
        client
            .input(driver_sub.handle, format!("{marker}\r\n").as_bytes())
            .expect("write occluded burst");
        wait_daemon_capture_contains(&client, "t1", marker);
    }
    clock += Duration::from_millis(1);
    let _ = app.tick_frame(clock);
    assert!(
        !term_all_text(&app, sid).contains("OCC_BURST_3"),
        "occluded terminal must keep stale cached screen until revealed"
    );

    app.on_output_occluded(out_a, false);
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "OCC_BURST_3 delivered after unsuspend FULL",
        |a| term_all_text(a, sid).contains("OCC_BURST_3"),
    );

    // 3. Workspace switch hides via `Op::Suspend(true)`, then returning delivers fresh FULL!
    app.wm.dispatch(WmAction::SwitchWorkspace(ws_a2));
    app.drain_wm_effects();
    for marker in ["WS_HIDDEN_1", "WS_HIDDEN_2"] {
        client
            .input(driver_sub.handle, format!("{marker}\r\n").as_bytes())
            .expect("write hidden workspace burst");
        wait_daemon_capture_contains(&client, "t1", marker);
    }
    clock += Duration::from_millis(1);
    let _ = app.tick_frame(clock);
    assert!(
        !term_all_text(&app, sid).contains("WS_HIDDEN_2"),
        "inactive-workspace terminal must stay suspended until revealed"
    );
    app.wm.dispatch(WmAction::SwitchWorkspace(ws_a1));
    app.drain_wm_effects();
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "WS_HIDDEN_2 delivered on workspace reveal",
        |a| term_all_text(a, sid).contains("WS_HIDDEN_2"),
    );

    // 4. Refresh rate change (`CADisplayLink` VSync 60 Hz -> 240 Hz) sends `Op::SetPace(240)`
    //    and subsequent live output flows smoothly at 240 Hz!
    clock += Duration::from_millis(4);
    let _ = app.handle_output_vsync_at(out_a, 1.0, 1.0 / 240.0, clock);
    assert_eq!(term_pace_hz(&app, sid), 240);
    client
        .input(driver_sub.handle, b"AFTER_240HZ\r\n")
        .expect("write AFTER_240HZ");
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "AFTER_240HZ delivered at 240 Hz",
        |a| term_all_text(a, sid).contains("AFTER_240HZ"),
    );

    drop(app);
    drop(client);
    drop(daemon);
}

#[test]
fn fullscreen_smooth_animation_displays_frame0_reflow_and_streams_cleanly() {
    let scratch = ShortScratch::new("fs-pace");
    let dir = private_dir("fs-pace");
    let wake = Arc::new(WakeSignal::default());
    let mut app = test_app_waking(&dir.0, wake.waker());
    // Animations ON: 2D Ortho fullscreen eases bounds smoothly while sending the final target
    // PTY resize on Frame 0 and displaying the resized screen immediately with zero staging!
    app.live_config.anim.enabled = true;
    app.animator.set_config(app.live_config.anim.clone());
    let out_a = *app.wm.outputs.keys().next().expect("output A");
    let ws_a = app.wm.outputs[&out_a].active_workspace;
    app.install_output_hud_layers(out_a);
    app.screens.register_test_output(out_a, (1600, 1000));
    app.wm.dispatch(WmAction::ResizeOutput {
        output: out_a,
        logical_size: (1600.0, 1000.0),
        scale_factor: 1.0,
    });
    app.sync_dock_layers_all();
    app.drain_wm_effects();

    let sock = scratch.sock();
    let pending = MockTermd115::start(sock.clone(), &["t1", "t2"]);
    let group = Target::Socket(sock);
    app.terms.local = group.clone();
    app.terms.dir.watch(&group);

    let (win_a, sid_a) =
        open_mock_terminal_on(&mut app, &group, ws_a, "t1", SplitPlacement::Default, true);
    let (_win_b, _sid_b) = open_mock_terminal_on(
        &mut app,
        &group,
        ws_a,
        "t2",
        SplitPlacement::Vertical,
        false,
    );
    app.wm.dispatch(WmAction::FocusWindow(win_a));
    app.drain_wm_effects();
    app.animator.snap_all(&app.wm);

    let mut mock = pending.connected();
    let mut clock = Instant::now();
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "attach t1",
        |a| matches!(a.providers.get(&sid_a), Some(HostProvider::Terminal(t)) if t.is_live()),
    );
    let h = term_handle(&app, sid_a);
    mock.send_state(h, false);
    mock.send_cells_sized_row0(h, 80, 24, true, "tiled-old");
    tick_until(&mut app, &wake, &mut clock, "initial tiled screen", |a| {
        term_row0(a, sid_a) == "tiled-old"
    });
    app.present_output_for_test(out_a);

    // Toggle fullscreen at t = 0: final target `(fs_cols, fs_rows)` is requested on Frame 0,
    // `fullscreen` flips immediately, and 2D Ortho slab bounds ease smoothly (not snapped!).
    let tiled_w = app.wm.windows[&win_a].bounds.width;
    app.wm.dispatch(WmAction::ToggleFullscreen);
    app.drain_wm_effects();
    let target_w = app.wm.windows[&win_a].bounds.width;
    assert!(target_w > tiled_w + 10.0);
    let (fs_cols, fs_rows) = match app.providers.get(&sid_a) {
        Some(HostProvider::Terminal(t)) => t.desired_cells(),
        _ => panic!("missing terminal"),
    };
    assert_ne!((fs_cols, fs_rows), (80, 24));
    let fs_prep = app.prepare_base_windows(out_a);
    let fs_win = fs_prep.iter().find(|p| p.id == win_a).unwrap();
    assert!(
        fs_win.fullscreen,
        "fullscreen flag must flip immediately on Frame 0"
    );
    assert_eq!(
        fs_win.bounds.width, tiled_w,
        "Frame 0 prepare_base_windows must not prematurely snap animated 2D Ortho bounds"
    );

    // First render frame eases bounds strictly between tiled width and fullscreen target width.
    clock += Duration::from_millis(16);
    let _ = app.tick_frame(clock);
    assert!(app.present_output_at_for_test(out_a, clock).is_some());
    let mid_w = app
        .animator
        .visual_window(&app.wm.windows[&win_a])
        .bounds
        .width;
    assert!(
        mid_w > tiled_w && mid_w < target_w,
        "2D Ortho fullscreen bounds must ease smoothly (mid={mid_w}, tiled={tiled_w}, target={target_w})"
    );

    // Daemon delivers resized FULL(fs_cols, fs_rows) -> displays IMMEDIATELY with zero staging
    // even while the 2D Ortho slab is still smoothly easing!
    let acks_before = term_window_acks(&app, sid_a);
    mock.send_cells_sized_row0(h, fs_cols, fs_rows, true, "sigwinch-1");
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "display sigwinch-1 immediately",
        |a| term_row0(a, sid_a) == "sigwinch-1",
    );
    let scr1 = app.providers[&sid_a].as_provider().cell_screen().unwrap();
    assert_eq!((scr1.cols, scr1.rows), (fs_cols, fs_rows));

    // Follow-up TUI redraw streams immediately via IO window acks without blocking on present.
    let pubs_before = term_publishes(&app, sid_a);
    mock.send_cells_sized_row0(h, fs_cols, fs_rows, false, "sigwinch-final");
    wait_publishes_at_least(&app, sid_a, pubs_before + 1, "sigwinch-final published");
    clock += Duration::from_millis(16);
    let _ = app.tick_frame(clock);
    assert!(
        term_window_acks(&app, sid_a) >= acks_before + 2,
        "IO window_acks must count both sigwinch-1 and sigwinch-final"
    );
    assert_eq!(
        term_row0(&app, sid_a),
        "sigwinch-final",
        "follow-up TUI redraw must display immediately on the next tick"
    );

    // Converges cleanly to final fullscreen bounds across render-time animation frames.
    for _ in 0..180 {
        clock += Duration::from_millis(17);
        let (flow, _) = app.tick_frame(clock);
        if app.screens.needs_redraw(out_a) && !app.screens.is_redraw_deferred(out_a) {
            let _ = app.present_output_at_for_test(out_a, clock);
        } else if flow == ControlFlow::Wait {
            break;
        }
    }
    assert_eq!(
        app.animator.visual_window(&app.wm.windows[&win_a]).bounds,
        app.wm.windows[&win_a].bounds
    );
}
