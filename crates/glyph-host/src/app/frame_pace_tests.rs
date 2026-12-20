//! Deterministic, zero-sleep tests for Stage S2 frame-credit grant wiring:
//! - `PublishPace::Frames` for live `StageApp`, `PublishPace::Taken` for headless `test_app`.
//! - Per-prepared grant in `render_output` / `finish_presented_output` (only terminals drawn
//!   on the presented output receive `frame_presented()`).
//! - Shown-but-no-present grant (frozen `"Closing."` view consuming live `CELLS` frames without
//!   committing, scrollback `VIEW` A -> B -> A roundtrip leaving the visible screen unchanged)
//!   without prematurely granting while a prior screen awaits present, and never granting for
//!   hidden or occluded terminals.
//! - Hidden / occluded / `0x0` terminals hold at 0 Hz, then draw stale-then-fresh on reveal.
//! - Capture (`capture_output_png`) counts as a presented frame ONLY for terminals it drew.
//! - Failed swapchain acquire handling through the shared snapshot + `finish_failed_acquire` path:
//!   - `Timeout` uses up no bound and NEVER enters `acquire_hold` (G1): keeps output due, grants
//!     nothing (terminals stay parked, no R1 loop), logs at doubling counts (`1, 2, 4, 8, ...`)
//!     and logs run end on recovery/transition (`R5`).
//!   - Non-transient failures (`Lost`/`Outdated` past `MAX_ACQUIRE_RECONFIGURE_RETRIES`,
//!     `Validation`, and `CurrentSurfaceTexture::Occluded`) enter `acquire_hold = Some(cause)`
//!     at 0 Hz with zero grants, logged with exact cause and surfaced in `stagectl tree` (`R5`),
//!     and try once on resize, scale change, un-occlude, discrete window input, or OS redraw
//!     (reconfiguring before acquire only for `Lost`/`Outdated`/`Validation` and skipping a
//!     duplicate reconfigure after `ScreenSet::resize`, `R2` + `R4`).
//!   - Live `g3d-termd` 1.14 end-to-end credit pacing through `StageApp` -> `TerminalProvider`.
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
use term_session::{PublishPace, Target};
use termd_client::cells::{
    cells_flags, encode_cells, CellsFrame, CellsHeader, WireCell, WireCursorShape, WireRow,
    WireStyle, CELLS_FORMAT_VER,
};
use termd_client::frame::{self, ty, FrameDecoder};
use termd_client::{
    find_termd, Capture, CaptureFormat, ConnectOptions, Create, Termd, Welcome, WelcomeExt,
};

use super::control::tests::{private_dir, test_app_waking, test_app_with_pace};
use super::input::AcquireRetryInput;
use super::render::{AcquireRecovery, MAX_ACQUIRE_RECONFIGURE_RETRIES};
use super::*;
use crate::launcher::AppLauncher;
use crate::screens::AcquireHoldCause;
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

struct SharedLogWriter(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for SharedLogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedLogBuf {
    type Writer = SharedLogWriter;

    fn make_writer(&'a self) -> Self::Writer {
        SharedLogWriter(Arc::clone(&self.0))
    }
}

fn with_captured_tracing<R>(f: impl FnOnce(&SharedLogBuf) -> R) -> R {
    let buf = SharedLogBuf::default();
    let subscriber = tracing_subscriber::fmt::Subscriber::builder()
        .with_ansi(false)
        .without_time()
        .with_max_level(tracing::Level::INFO)
        .with_writer(buf.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, || f(&buf))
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
    fn seq(&self) -> u64 {
        *self.seq.lock().unwrap_or_else(|e| e.into_inner())
    }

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

#[derive(Debug, PartialEq, Eq)]
enum ClientFrame {
    Credit(u32, Option<u16>),
    Input(u32, Vec<u8>),
}

/// Scripted protocol 1.14 mock `g3d-termd` supporting `terminals_follow`, `cells` subscribe,
/// `EVENT state`, `EVENT bell`, `CELLS` frames, and recording every `CREDIT` / `INPUT` / `resize`.
pub(super) struct MockTermd114 {
    writer: Arc<Mutex<UnixStream>>,
    sent: mpsc::Receiver<ClientFrame>,
    resizes: mpsc::Receiver<(u32, u16, u16)>,
    next_frame_id: HashMap<u32, u64>,
    next_seq: HashMap<u32, u64>,
    next_state_ver: HashMap<u32, u64>,
    marker: u8,
}

pub(super) struct MockPending {
    writer_rx: mpsc::Receiver<Arc<Mutex<UnixStream>>>,
    sent_rx: mpsc::Receiver<ClientFrame>,
    resize_rx: mpsc::Receiver<(u32, u16, u16)>,
}

impl MockPending {
    pub(super) fn connected(self) -> MockTermd114 {
        let writer = self
            .writer_rx
            .recv_timeout(WAIT)
            .expect("Stage connects to mock 1.14 termd");
        MockTermd114 {
            writer,
            sent: self.sent_rx,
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
        proto: [1, 14],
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

impl MockTermd114 {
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
        let listener = UnixListener::bind(&sock).expect("bind mock 1.14 socket");
        let ids: Vec<String> = term_ids.iter().map(|s| (*s).to_owned()).collect();
        let (writer_tx, writer_rx) = mpsc::channel();
        let (sent_tx, sent_rx) = mpsc::channel();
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
                    ty::CREDIT => {
                        let _ = sent_tx.send(ClientFrame::Credit(
                            f.stream,
                            frame::parse_credit(&f.payload),
                        ));
                    }
                    ty::INPUT => {
                        let _ = sent_tx.send(ClientFrame::Input(f.stream, f.payload));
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
            sent_rx,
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
        self.send_state_with_title(handle, bracketed_paste, "t");
    }

    fn send_state_with_title(&mut self, handle: u32, bracketed_paste: bool, title: &str) {
        self.send_state_full(handle, 80, 24, "attach", bracketed_paste, title);
    }

    pub(super) fn send_state_sized(&mut self, handle: u32, cols: u16, rows: u16, role: &str) {
        self.send_state_full(handle, cols, rows, role, false, "t");
    }

    fn send_state_full(
        &mut self,
        handle: u32,
        cols: u16,
        rows: u16,
        role: &str,
        bracketed_paste: bool,
        title: &str,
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
                "suspended": false,
            }
        });
        self.send_bytes(&frame::encode_json(ty::EVENT, handle, &ev));
    }

    fn send_bell(&self, handle: u32) {
        self.send_bytes(&frame::encode_json(
            ty::EVENT,
            handle,
            &serde_json::json!({"ev": "bell"}),
        ));
    }

    fn send_cells_row0(&mut self, handle: u32, text: &str) {
        let fid = self.next_frame_id.entry(handle).or_insert(0);
        *fid += 1;
        let frame_id = *fid;
        let seq = self.next_seq.entry(handle).or_insert(0);
        *seq += 1;
        let seq_val = *seq;
        let flags = if frame_id == 1 { cells_flags::FULL } else { 0 };
        self.send_cells_row0_with_flags(handle, seq_val, frame_id, flags, text);
    }

    fn send_cells_full_row0(&mut self, handle: u32, text: &str, view: bool) {
        let fid = self.next_frame_id.entry(handle).or_insert(0);
        *fid = 1;
        let seq = self.next_seq.entry(handle).or_insert(0);
        *seq += 1;
        let seq_val = *seq;
        let flags = if view {
            cells_flags::FULL | cells_flags::VIEW
        } else {
            cells_flags::FULL
        };
        self.send_cells_row0_with_flags(handle, seq_val, 1, flags, text);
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

    fn send_cells_row0_with_flags(
        &self,
        handle: u32,
        seq: u64,
        frame_id: u64,
        flags: u32,
        text: &str,
    ) {
        self.send_cells_sized_row0_with_flags(handle, 80, 24, seq, frame_id, flags, text);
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

    /// Sends a deterministic `INPUT` ordering marker through `sid`'s live session (grants go out
    /// ahead of queued commands in `AsyncCmdQueue`) and returns every `CREDIT` handle received
    /// before that marker.
    fn credits_before_marker(&mut self, app: &StageApp, sid: SurfaceId) -> Vec<u32> {
        self.marker = self.marker.wrapping_add(1);
        let tag = self.marker;
        let Some(HostProvider::Terminal(term)) = app.providers.get(&sid) else {
            panic!("missing terminal provider {sid:?}");
        };
        let handle = term.live_handle_for_test().expect("live terminal handle");
        term.send_input_for_test(vec![b'#', tag]);
        let mut credits = Vec::new();
        loop {
            match self
                .sent
                .recv_timeout(WAIT)
                .expect("mock daemon receives marker INPUT")
            {
                ClientFrame::Credit(h, add) => {
                    assert_eq!(add, Some(1), "each CREDIT frame grants 1");
                    credits.push(h);
                }
                ClientFrame::Input(h, bytes) if h == handle && bytes == vec![b'#', tag] => {
                    return credits;
                }
                ClientFrame::Input(_, _) => {}
            }
        }
    }

    pub(super) fn expect_credit_for(&self, handle: u32) {
        let got = self
            .sent
            .recv_timeout(WAIT)
            .expect("expected CREDIT from Stage");
        assert_eq!(got, ClientFrame::Credit(handle, Some(1)));
    }

    pub(super) fn try_recv_credit(&self) -> Option<u32> {
        match self.sent.try_recv().ok()? {
            ClientFrame::Credit(h, add) => {
                assert_eq!(add, Some(1), "each CREDIT frame grants 1");
                Some(h)
            }
            ClientFrame::Input(_, _) => None,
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

fn term_waiting(app: &StageApp, sid: SurfaceId) -> bool {
    match app.providers.get(&sid) {
        Some(HostProvider::Terminal(t)) => t.waiting_for_frame(),
        _ => false,
    }
}

fn term_cells_frames(app: &StageApp, sid: SurfaceId) -> u64 {
    match app.providers.get(&sid) {
        Some(HostProvider::Terminal(t)) => t.session_stats().map_or(0, |s| s.cells_frames),
        _ => 0,
    }
}

fn term_room_waits(app: &StageApp, sid: SurfaceId) -> u64 {
    match app.providers.get(&sid) {
        Some(HostProvider::Terminal(t)) => t.session_stats().map_or(0, |s| s.room_waits),
        _ => 0,
    }
}

fn term_grants(app: &StageApp, sid: SurfaceId) -> u64 {
    match app.providers.get(&sid) {
        Some(HostProvider::Terminal(t)) => t.session_stats().map_or(0, |s| s.grants),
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

/// Sends a screen frame while the previous screen is unpresented and waits deterministically
/// until `SessionStats::room_waits` advances (proving the worker actually inspected this frame,
/// decided `WaitRoom`, and parked without granting wire credit).
fn send_frame_that_waits(mock: &mut MockTermd114, app: &StageApp, sid: SurfaceId, text: &str) {
    let h = term_handle(app, sid);
    let waits0 = term_room_waits(app, sid);
    let frames0 = term_cells_frames(app, sid);
    mock.send_cells_row0(h, text);
    let deadline = Instant::now() + WAIT;
    while Instant::now() < deadline {
        if term_cells_frames(app, sid) > frames0
            && term_room_waits(app, sid) > waits0
            && term_waiting(app, sid)
        {
            return;
        }
        std::thread::yield_now();
    }
    panic!(
        "terminal {sid:?} never recorded room_wait for {text:?} (cells_frames={}->{}, room_waits={}->{}, waiting={})",
        frames0,
        term_cells_frames(app, sid),
        waits0,
        term_room_waits(app, sid),
        term_waiting(app, sid),
    );
}

/// Synchronize with `sid`'s worker via a metadata-only bell barrier, tick `StageApp`, and prove
/// that `sid` is STILL parked on `expected_row0` with its queued next screen never released.
///
/// The `term_row0 == expected_row0` check after the barrier tick is what catches any premature
/// `frame_presented()` (including one that unlocked the parked screen and re-spent room without
/// emitting a wire `CREDIT`), while `expected_grants` checks that no wire grant was emitted.
fn assert_still_parked(
    mock: &mut MockTermd114,
    app: &mut StageApp,
    clock: &mut Instant,
    sid: SurfaceId,
    expected_row0: &str,
    expected_grants: u64,
    tag: &str,
) {
    assert!(
        term_waiting(app, sid),
        "{tag}: terminal must remain waiting_for_frame before barrier"
    );
    let h = term_handle(app, sid);
    let pubs0 = term_publishes(app, sid);
    let waits0 = term_room_waits(app, sid);
    mock.send_bell(h);
    wait_publishes_at_least(app, sid, pubs0 + 1, &format!("{tag} bell barrier"));
    *clock += Duration::from_millis(1);
    let _ = app.tick_frame(*clock);
    assert_eq!(
        term_row0(app, sid),
        expected_row0,
        "{tag}: parked screen must NOT have been released"
    );
    assert!(
        term_waiting(app, sid),
        "{tag}: terminal must remain waiting_for_frame after barrier + tick"
    );
    assert_eq!(
        term_grants(app, sid),
        expected_grants,
        "{tag}: terminal must receive zero grants while parked"
    );
    assert!(
        term_room_waits(app, sid) >= waits0,
        "{tag}: room_waits must not regress"
    );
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
    let ticket = app.terms.dir.attach(group, id);
    app.terms.requests.insert(ticket, sid);
    (win, sid)
}

#[test]
fn live_stage_app_uses_frames_pace_while_test_app_uses_taken() {
    let scratch = ShortScratch::new("pace");
    let dir = private_dir("pace-check");

    // 1. Live `StageApp::new` builds its directory with `PublishPace::Frames`.
    let wake_live = Arc::new(WakeSignal::default());
    let opts = StageOptions {
        termd_ns: "live-pace".to_owned(),
        state_path: Some(dir.0.join("live-state.json")),
        config_path: Some(dir.0.join("live-stage.json")),
        ..StageOptions::default()
    };
    let launcher = AppLauncher::with_dirs(dir.0.join("live-apps.json"), Vec::<PathBuf>::new());
    let mut live_app = StageApp::new(opts, wake_live.waker(), launcher);
    assert_eq!(live_app.terms.pace(), PublishPace::Frames);
    live_app.live_config.anim.enabled = false;
    let out_live = live_app.wm.add_output("live-out", (1280.0, 800.0), 1.0).0;
    let ws_live = live_app.wm.outputs[&out_live].active_workspace;
    live_app.install_output_hud_layers(out_live);
    live_app.screens.register_test_output(out_live, (1280, 800));

    let sock_live = scratch.0.join("live.sock");
    let pending_live = MockTermd114::start(sock_live.clone(), &["t1"]);
    let group_live = Target::Socket(sock_live);
    live_app.terms.local = group_live.clone();
    live_app.terms.dir.watch(&group_live);
    let (_win_live, sid_live) = open_mock_terminal_on(
        &mut live_app,
        &group_live,
        ws_live,
        "t1",
        SplitPlacement::Default,
        true,
    );
    let mut mock_live = pending_live.connected();
    let mut clock = Instant::now();
    tick_until(
        &mut live_app,
        &wake_live,
        &mut clock,
        "live attach",
        |a| matches!(a.providers.get(&sid_live), Some(HostProvider::Terminal(t)) if t.is_live()),
    );
    let h_live = term_handle(&live_app, sid_live);
    mock_live.send_state(h_live, false);
    mock_live.send_cells_row0(h_live, "ready");
    tick_until(&mut live_app, &wake_live, &mut clock, "live ready", |a| {
        term_row0(a, sid_live) == "ready"
    });
    // Without presenting, a second screen parks behind `PublishPace::Frames`.
    send_frame_that_waits(&mut mock_live, &live_app, sid_live, "two");
    clock += Duration::from_millis(1);
    let _ = live_app.tick_frame(clock);
    assert_eq!(
        term_row0(&live_app, sid_live),
        "ready",
        "live StageApp (PublishPace::Frames) must hold screen 2 until presented"
    );
    assert_eq!(term_grants(&live_app, sid_live), 0);
    assert_eq!(
        mock_live.credits_before_marker(&live_app, sid_live),
        Vec::<u32>::new(),
        "live StageApp must not grant wire CREDIT before present()"
    );
    live_app.present_output_for_test(out_live);
    tick_until(&mut live_app, &wake_live, &mut clock, "live two", |a| {
        term_row0(a, sid_live) == "two"
    });
    // Also confirm `build_surface_tree` projects `room_waits` and `grants` cleanly.
    live_app.present_output_for_test(out_live);
    mock_live.expect_credit_for(h_live);
    let tree = live_app.build_surface_tree();
    let win_json = &tree["outputs"][0]["workspaces"][0]["windows"][0]["terminal"];
    assert!(
        win_json["room_waits"].as_u64().unwrap_or(0) >= 1,
        "tree terminal JSON must expose room_waits: {win_json}"
    );
    assert!(
        win_json["grants"].as_u64().unwrap_or(0) >= 1,
        "tree terminal JSON must expose grants: {win_json}"
    );

    // 2. Headless `test_app_waking` defaults to `PublishPace::Taken`.
    let wake_taken = Arc::new(WakeSignal::default());
    let mut taken_app = test_app_waking(&dir.0, wake_taken.waker());
    assert_eq!(taken_app.terms.pace(), PublishPace::Taken);
    let out_taken = *taken_app.wm.outputs.keys().next().expect("test output");
    let ws_taken = taken_app.wm.outputs[&out_taken].active_workspace;
    let sock_taken = scratch.0.join("taken.sock");
    let pending_taken = MockTermd114::start(sock_taken.clone(), &["t1"]);
    let group_taken = Target::Socket(sock_taken);
    taken_app.terms.local = group_taken.clone();
    taken_app.terms.dir.watch(&group_taken);
    let (_win_taken, sid_taken) = open_mock_terminal_on(
        &mut taken_app,
        &group_taken,
        ws_taken,
        "t1",
        SplitPlacement::Default,
        true,
    );
    let mut mock_taken = pending_taken.connected();
    tick_until(
        &mut taken_app,
        &wake_taken,
        &mut clock,
        "taken attach",
        |a| matches!(a.providers.get(&sid_taken), Some(HostProvider::Terminal(t)) if t.is_live()),
    );
    let h_taken = term_handle(&taken_app, sid_taken);
    mock_taken.send_state(h_taken, false);
    mock_taken.send_cells_row0(h_taken, "ready");
    tick_until(
        &mut taken_app,
        &wake_taken,
        &mut clock,
        "taken ready",
        |a| term_row0(a, sid_taken) == "ready",
    );
    mock_taken.expect_credit_for(h_taken);
    mock_taken.send_cells_row0(h_taken, "two");
    tick_until(&mut taken_app, &wake_taken, &mut clock, "taken two", |a| {
        term_row0(a, sid_taken) == "two"
    });
    assert!(
        !term_waiting(&taken_app, sid_taken),
        "headless test_app (PublishPace::Taken) must advance without present()"
    );
}

#[test]
fn per_prepared_present_grants_only_terminals_drawn_on_that_output() {
    let scratch = ShortScratch::new("per-prep");
    let dir = private_dir("per-prep");
    let wake = Arc::new(WakeSignal::default());
    let mut app = test_app_with_pace(&dir.0, wake.waker(), PublishPace::Frames);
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
    let pending = MockTermd114::start(sock.clone(), &["ta", "ttab", "tws2", "tb"]);
    let group = Target::Socket(sock);
    app.terms.local = group.clone();
    app.terms.dir.watch(&group);

    let (win_a, sid_a) =
        open_mock_terminal_on(&mut app, &group, ws_a1, "ta", SplitPlacement::Default, true);
    let (win_tab, sid_tab) = open_mock_terminal_on(
        &mut app,
        &group,
        ws_a1,
        "ttab",
        SplitPlacement::Horizontal,
        false,
    );
    app.wm.dispatch(WmAction::FocusWindow(win_a));
    app.wm.dispatch(WmAction::ToggleTabbed);
    assert!(app.wm.window_shown(win_a) && !app.wm.window_shown(win_tab));

    let (win_ws2, sid_ws2) = open_mock_terminal_on(
        &mut app,
        &group,
        ws_a2,
        "tws2",
        SplitPlacement::Default,
        false,
    );
    assert!(!app.wm.window_shown(win_ws2));

    let (win_b, sid_b) = open_mock_terminal_on(
        &mut app,
        &group,
        ws_b1,
        "tb",
        SplitPlacement::Default,
        false,
    );
    assert!(app.wm.window_shown(win_b));

    let mut mock = pending.connected();
    let mut clock = Instant::now();
    let all_sids = [sid_a, sid_tab, sid_ws2, sid_b];
    tick_until(&mut app, &wake, &mut clock, "all 4 attach", |a| {
        all_sids
            .iter()
            .all(|&s| matches!(a.providers.get(&s), Some(HostProvider::Terminal(t)) if t.is_live()))
    });
    let handles: Vec<u32> = all_sids.iter().map(|&s| term_handle(&app, s)).collect();
    let [ha, htab, hws2, hb] = [handles[0], handles[1], handles[2], handles[3]];

    // Push frame 1 ("s1") to all 4 terminals and let Stage take them without presenting.
    for &h in &handles {
        mock.send_state(h, false);
        mock.send_cells_row0(h, "s1");
    }
    tick_until(&mut app, &wake, &mut clock, "all 4 show s1", |a| {
        all_sids.iter().all(|&s| term_row0(a, s) == "s1")
    });

    // Push frame 2 ("s2") to all 4 -> all 4 record a room_wait waiting for their output to present.
    for &s in &all_sids {
        send_frame_that_waits(&mut mock, &app, s, "s2");
    }
    let grants_b0 = term_grants(&app, sid_b);
    let grants_tab0 = term_grants(&app, sid_tab);
    let grants_ws2_0 = term_grants(&app, sid_ws2);
    assert_eq!(mock.credits_before_marker(&app, sid_a), Vec::<u32>::new());

    // Present ONLY Output A -> ONLY `term_a` unlocks "s2" and later receives CREDIT!
    let drawn_a = app.present_output_for_test(out_a).expect("Output A drawn");
    assert_eq!(drawn_a, vec![win_a]);
    tick_until(&mut app, &wake, &mut clock, "term_a shows s2", |a| {
        term_row0(a, sid_a) == "s2"
    });
    // Output B, inactive tab, and inactive workspace remain untouched and parked (verified across
    // a worker barrier so a premature grant that unlocked "s2" without emitting wire CREDIT would
    // be caught deterministically).
    assert_still_parked(
        &mut mock,
        &mut app,
        &mut clock,
        sid_b,
        "s1",
        grants_b0,
        "after Output A present #1 (Output B)",
    );
    assert_still_parked(
        &mut mock,
        &mut app,
        &mut clock,
        sid_tab,
        "s1",
        grants_tab0,
        "after Output A present #1 (inactive tab)",
    );
    assert_still_parked(
        &mut mock,
        &mut app,
        &mut clock,
        sid_ws2,
        "s1",
        grants_ws2_0,
        "after Output A present #1 (inactive workspace)",
    );

    // Present Output A again to show "s2" -> wire CREDIT goes ONLY to `ha`!
    app.present_output_for_test(out_a);
    mock.expect_credit_for(ha);
    assert_still_parked(
        &mut mock,
        &mut app,
        &mut clock,
        sid_b,
        "s1",
        grants_b0,
        "after Output A present #2 (Output B)",
    );
    assert_still_parked(
        &mut mock,
        &mut app,
        &mut clock,
        sid_tab,
        "s1",
        grants_tab0,
        "after Output A present #2 (inactive tab)",
    );
    assert_still_parked(
        &mut mock,
        &mut app,
        &mut clock,
        sid_ws2,
        "s1",
        grants_ws2_0,
        "after Output A present #2 (inactive workspace)",
    );
    assert_eq!(
        mock.credits_before_marker(&app, sid_b),
        Vec::<u32>::new(),
        "presenting Output A must never grant CREDIT to Output B or hidden terminals"
    );

    // Now present Output B -> `term_b` unlocks "s2", hidden terminals STILL wait!
    let drawn_b = app.present_output_for_test(out_b).expect("Output B drawn");
    assert_eq!(drawn_b, vec![win_b]);
    tick_until(&mut app, &wake, &mut clock, "term_b shows s2", |a| {
        term_row0(a, sid_b) == "s2"
    });
    app.present_output_for_test(out_b);
    mock.expect_credit_for(hb);
    assert_still_parked(
        &mut mock,
        &mut app,
        &mut clock,
        sid_tab,
        "s1",
        grants_tab0,
        "after Output B present (inactive tab)",
    );
    assert_still_parked(
        &mut mock,
        &mut app,
        &mut clock,
        sid_ws2,
        "s1",
        grants_ws2_0,
        "after Output B present (inactive workspace)",
    );
    assert_eq!(
        mock.credits_before_marker(&app, sid_ws2),
        Vec::<u32>::new(),
        "inactive tab ({htab}) and inactive workspace ({hws2}) must stay at 0 Hz"
    );
}

#[test]
fn shown_terminal_no_damage_grants_immediately_and_metadata_does_not_prematurely_grant() {
    let scratch = ShortScratch::new("no-dmg");
    let dir = private_dir("no-dmg");
    let wake = Arc::new(WakeSignal::default());
    let mut app = test_app_with_pace(&dir.0, wake.waker(), PublishPace::Frames);
    app.live_config.anim.enabled = false;

    let out_a = *app.wm.outputs.keys().next().expect("output A");
    let ws_a1 = app.wm.outputs[&out_a].active_workspace;
    let ws_a2 = app
        .wm
        .create_workspace(out_a, "ws-a2")
        .expect("hidden workspace A2");
    app.install_output_hud_layers(out_a);
    app.screens.register_test_output(out_a, (1280, 800));

    let sock = scratch.sock();
    let pending = MockTermd114::start(sock.clone(), &["shown", "hidden"]);
    let group = Target::Socket(sock);
    app.terms.local = group.clone();
    app.terms.dir.watch(&group);

    let (_win_s, sid_s) = open_mock_terminal_on(
        &mut app,
        &group,
        ws_a1,
        "shown",
        SplitPlacement::Default,
        true,
    );
    let (_win_h, sid_h) = open_mock_terminal_on(
        &mut app,
        &group,
        ws_a2,
        "hidden",
        SplitPlacement::Default,
        false,
    );

    let mut mock = pending.connected();
    let mut clock = Instant::now();
    tick_until(&mut app, &wake, &mut clock, "both attach", |a| {
        [sid_s, sid_h]
            .iter()
            .all(|&s| matches!(a.providers.get(&s), Some(HostProvider::Terminal(t)) if t.is_live()))
    });
    let hs = term_handle(&app, sid_s);
    let hh = term_handle(&app, sid_h);

    mock.send_state(hs, false);
    mock.send_cells_row0(hs, "s1");
    mock.send_state(hh, false);
    mock.send_cells_row0(hh, "h1");
    tick_until(&mut app, &wake, &mut clock, "initial s1 + h1", |a| {
        term_row0(a, sid_s) == "s1" && term_row0(a, sid_h) == "h1"
    });
    // Present Output A once -> `shown` has room == FREE and needs_redraw == false; `hidden` stays parked.
    app.present_output_for_test(out_a);
    mock.expect_credit_for(hs);
    assert!(!app.screens.needs_redraw(out_a));

    // Case A: Frozen `"Closing."` view (`kept == true`) on a shown terminal receives real `CELLS`
    // frames that genuinely take `room` (`screen_needs_sync == true` on cell content) while
    // `TerminalProvider::poll` keeps showing `"Closing."` and emits NO Commit and NO redraw.
    // `grant_shown_terminals_without_present` must grant immediately so the stream does not stall
    // and canceling the close restores the latest live screen cleanly.
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_s) {
        t.set_closing(true);
    }
    tick_until(&mut app, &wake, &mut clock, "Closing. overlay", |a| {
        term_all_text(a, sid_s).contains("Closing.")
    });
    app.present_output_for_test(out_a);
    assert!(!app.screens.needs_redraw(out_a));

    let waits_a0 = term_room_waits(&app, sid_s);
    let pubs_a0 = term_publishes(&app, sid_s);
    mock.send_cells_row0(hs, "while-closing-1");
    wait_publishes_at_least(&app, sid_s, pubs_a0 + 1, "while-closing-1 published");
    clock += Duration::from_millis(1);
    let _ = app.tick_frame(clock);
    assert!(
        !app.screens.needs_redraw(out_a),
        "kept Closing. view must emit no Commit on live CELLS"
    );
    assert!(term_all_text(&app, sid_s).contains("Closing."));
    mock.expect_credit_for(hs);
    assert_eq!(
        term_grants(&app, sid_h),
        0,
        "hidden terminal must receive zero grants"
    );

    // Send a SECOND live `CELLS` frame while still `kept`: WITHOUT
    // `grant_shown_terminals_without_present`, "while-closing-1" left `room == SPENT` and this
    // second frame would park at `WaitRoom` forever!
    let pubs_a1 = term_publishes(&app, sid_s);
    mock.send_cells_row0(hs, "while-closing-2");
    let deadline_a2 = Instant::now() + WAIT;
    while Instant::now() < deadline_a2
        && term_publishes(&app, sid_s) == pubs_a1
        && term_room_waits(&app, sid_s) == waits_a0
    {
        std::thread::yield_now();
    }
    assert_eq!(
        term_room_waits(&app, sid_s),
        waits_a0,
        "second CELLS frame under frozen Closing. view must not park at WaitRoom"
    );
    assert!(term_publishes(&app, sid_s) > pubs_a1);
    clock += Duration::from_millis(1);
    let _ = app.tick_frame(clock);
    assert!(!app.screens.needs_redraw(out_a));
    mock.expect_credit_for(hs);
    assert_eq!(
        term_grants(&app, sid_h),
        0,
        "hidden terminal must still receive zero grants"
    );

    // Cancel close: window immediately adopts the live screen ("while-closing-2").
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_s) {
        t.set_closing(false);
    }
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "cancel close restores while-closing-2",
        |a| term_row0(a, sid_s) == "while-closing-2",
    );
    app.present_output_for_test(out_a);
    assert!(!app.screens.needs_redraw(out_a));

    // Case B: Scrollback `VIEW` A -> B -> A roundtrip (enter scrollback `FULL | VIEW` hiding the
    // cursor, then exit scrollback `FULL` restoring visible cursor with identical cells before
    // `tick_frame()`): genuinely spends `room` via visual cursor visibility change while leaving
    // the visible `front_screen` unchanged (`fresh == false`, zero Commit, `!needs_redraw(out_a)`).
    // `grant_shown_terminals_without_present` must return room so "s2" delivers without stalling!
    let waits_b0 = term_room_waits(&app, sid_s);
    let pubs_b0 = term_publishes(&app, sid_s);
    mock.send_cells_full_row0(hs, "while-closing-2", true);
    wait_publishes_at_least(&app, sid_s, pubs_b0 + 1, "scrollback FULL|VIEW published");
    let pubs_b1 = term_publishes(&app, sid_s);
    mock.send_cells_full_row0(hs, "while-closing-2", false);
    wait_publishes_at_least(&app, sid_s, pubs_b1 + 1, "live FULL return published");
    clock += Duration::from_millis(1);
    let _ = app.tick_frame(clock);
    assert!(
        !app.screens.needs_redraw(out_a),
        "unchanged scrollback VIEW A->B->A roundtrip must not mark Output A dirty"
    );
    mock.expect_credit_for(hs);
    assert_eq!(
        term_grants(&app, sid_h),
        0,
        "hidden terminal must receive zero grants during shown terminal's VIEW roundtrip"
    );
    let grants_before_s2 = term_grants(&app, sid_s);
    let pubs_s2 = term_publishes(&app, sid_s);
    mock.send_cells_row0(hs, "s2");
    let deadline_s2 = Instant::now() + WAIT;
    while Instant::now() < deadline_s2
        && term_publishes(&app, sid_s) == pubs_s2
        && term_room_waits(&app, sid_s) == waits_b0
    {
        std::thread::yield_now();
    }
    assert_eq!(
        term_room_waits(&app, sid_s),
        waits_b0,
        "s2 must not park at WaitRoom after shown no-damage scrollback VIEW roundtrip"
    );
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "s2 arrives after scrollback VIEW roundtrip",
        |a| term_row0(a, sid_s) == "s2",
    );
    assert!(app.screens.needs_redraw(out_a));

    // Case C: While "s2" is pending present (`needs_redraw(out_a) == true`), "s3" arrives and
    // parks. A bell + state event land BEFORE Output A presents "s2": wait until both publications
    // actually arrive, then tick twice (with a worker barrier between ticks) and prove Stage MUST
    // NOT prematurely release "s3" or grant while Output A still owes a present!
    send_frame_that_waits(&mut mock, &app, sid_s, "s3");
    for _ in grants_before_s2..term_grants(&app, sid_s) {
        mock.expect_credit_for(hs);
    }
    let grants_c0 = term_grants(&app, sid_s);
    let pubs_c0 = term_publishes(&app, sid_s);
    mock.send_bell(hs);
    wait_publishes_at_least(&app, sid_s, pubs_c0 + 1, "Case C bell published");
    let pubs_c1 = term_publishes(&app, sid_s);
    mock.send_state(hs, true);
    wait_publishes_at_least(&app, sid_s, pubs_c1 + 1, "Case C state published");
    clock += Duration::from_millis(1);
    let _ = app.tick_frame(clock);
    assert!(
        app.screens.needs_redraw(out_a),
        "Output A still awaits present for s2"
    );
    assert_eq!(
        term_row0(&app, sid_s),
        "s2",
        "bell/state while present is pending must NOT prematurely release s3"
    );
    assert_still_parked(
        &mut mock,
        &mut app,
        &mut clock,
        sid_s,
        "s2",
        grants_c0,
        "Case C (present pending on Output A)",
    );

    // Presenting Output A now draws "s2" and unlocks "s3".
    let grants_before_s3_present = term_grants(&app, sid_s);
    app.present_output_for_test(out_a);
    tick_until(&mut app, &wake, &mut clock, "s3 after present", |a| {
        term_row0(a, sid_s) == "s3"
    });
    app.present_output_for_test(out_a);
    mock.expect_credit_for(hs);
    assert!(term_grants(&app, sid_s) > grants_before_s3_present);
    assert_eq!(
        term_grants(&app, sid_h),
        0,
        "present of Output A must never grant to hidden terminal {hh}"
    );

    // Case D: Hidden terminal on an inactive workspace receiving a state event (wait until the
    // state publication lands BEFORE ticking, then tick twice across a worker barrier) must NOT
    // release "h2" or receive any grant!
    send_frame_that_waits(&mut mock, &app, sid_h, "h2");
    let grants_d0 = term_grants(&app, sid_h);
    let pubs_d0 = term_publishes(&app, sid_h);
    mock.send_state(hh, true);
    wait_publishes_at_least(&app, sid_h, pubs_d0 + 1, "Case D hidden state published");
    clock += Duration::from_millis(1);
    let _ = app.tick_frame(clock);
    assert_eq!(term_row0(&app, sid_h), "h1");
    assert_still_parked(
        &mut mock,
        &mut app,
        &mut clock,
        sid_h,
        "h1",
        grants_d0,
        "Case D (hidden terminal on inactive workspace)",
    );
    assert_eq!(mock.credits_before_marker(&app, sid_h), Vec::<u32>::new());
}

#[test]
fn shown_terminal_no_damage_screen_roundtrip_grants_and_does_not_deadlock() {
    let scratch = ShortScratch::new("aba");
    let dir = private_dir("aba");
    let wake = Arc::new(WakeSignal::default());
    let mut app = test_app_with_pace(&dir.0, wake.waker(), PublishPace::Frames);
    app.live_config.anim.enabled = false;

    let out_a = *app.wm.outputs.keys().next().expect("output A");
    let ws_a1 = app.wm.outputs[&out_a].active_workspace;
    app.install_output_hud_layers(out_a);
    app.screens.register_test_output(out_a, (1280, 800));

    let sock = scratch.sock();
    let pending = MockTermd114::start(sock.clone(), &["shown"]);
    let group = Target::Socket(sock);
    app.terms.local = group.clone();
    app.terms.dir.watch(&group);

    let (_win_s, sid_s) = open_mock_terminal_on(
        &mut app,
        &group,
        ws_a1,
        "shown",
        SplitPlacement::Default,
        true,
    );

    let mut mock = pending.connected();
    let mut clock = Instant::now();
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "attach shown",
        |a| matches!(a.providers.get(&sid_s), Some(HostProvider::Terminal(t)) if t.is_live()),
    );
    let hs = term_handle(&app, sid_s);

    mock.send_state(hs, false);
    mock.send_cells_row0(hs, "s1");
    tick_until(&mut app, &wake, &mut clock, "initial s1", |a| {
        term_row0(a, sid_s) == "s1"
    });
    // Present once so `room == FREE` and `needs_redraw(out_a) == false`.
    app.present_output_for_test(out_a);
    mock.expect_credit_for(hs);
    clock += Duration::from_millis(1);
    let _ = app.tick_frame(clock);
    assert!(!app.screens.needs_redraw(out_a));
    assert!(!term_waiting(&app, sid_s));

    // Runs a real scrollback `VIEW` A -> B -> A roundtrip (`FULL | VIEW` hides cursor -> spends
    // `room` on real visual screen content; `FULL` returns to live view -> `mark_immediate`
    // restores cursor visible with identical cells while keeping `room == SPENT` and setting
    // `credit_owed == true`) BEFORE `tick_frame()` runs. Zero reliance on mode or title!
    let run_scrollback_view_aba =
        |mock: &mut MockTermd114, app: &StageApp, text: &str, tag: &str| {
            let pubs0 = term_publishes(app, sid_s);
            let wake0 = wake.seq();
            mock.send_cells_full_row0(hs, text, true);
            assert!(
                wake.wait_until(WAIT, || wake.seq() > wake0
                    && term_publishes(app, sid_s) > pubs0),
                "timed out waiting for {tag} Event 1 (FULL|VIEW) publish"
            );
            let pubs1 = term_publishes(app, sid_s);
            mock.send_cells_full_row0(hs, text, false);
            wait_publishes_at_least(app, sid_s, pubs1 + 1, &format!("{tag} Event 2 (live FULL)"));
        };

    // Note (T3): Do NOT assert `!term_waiting()` immediately after `publishes` bumps — once the
    // new CELLS frame publishes, `room` is `SPENT` and the worker transitions `SPENT -> WAITING`
    // microseconds later inside `settle_credit() -> park_for_room()`. `room_waits == waits0` plus
    // `publishes > pubs_before` and `tick_until(..., term_row0 == text)` deterministically prove
    // the frame published immediately without stalling at `WaitRoom`.
    let assert_cells_not_stalled = |mock: &mut MockTermd114,
                                    app: &mut StageApp,
                                    clock: &mut Instant,
                                    waits0: u64,
                                    text: &str,
                                    tag: &str| {
        let pubs_before = term_publishes(app, sid_s);
        mock.send_cells_row0(hs, text);
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline
            && term_publishes(app, sid_s) == pubs_before
            && term_room_waits(app, sid_s) == waits0
        {
            std::thread::yield_now();
        }
        assert_eq!(
            term_room_waits(app, sid_s),
            waits0,
            "{tag}: no-damage screen roundtrip must not leave room SPENT and stall next CELLS frame (waiting={}, row0={:?})",
            term_waiting(app, sid_s),
            term_row0(app, sid_s),
        );
        assert!(
            term_publishes(app, sid_s) > pubs_before,
            "{tag}: next CELLS frame must publish immediately without waiting for room"
        );
        tick_until(app, &wake, clock, &format!("{tag} delivers {text}"), |a| {
            term_row0(a, sid_s) == text
        });
        assert!(app.screens.needs_redraw(out_a));
    };

    // Case 1: Scrollback `VIEW` A -> B -> A roundtrip (`cursor.visible: true -> false -> true`,
    // identical cells) before `tick_frame()` leaves gen/screen_id/cursor unchanged and emits no
    // Commit; `grant_shown_terminals_without_present` grants immediately so the next live CELLS
    // frame delivers with zero `room_waits`.
    let (gen0, id0, cursor0, waits0) = {
        let scr = app.providers[&sid_s]
            .as_provider()
            .cell_screen()
            .expect("screen");
        (
            scr.generation,
            scr.screen_id,
            scr.cursor,
            term_room_waits(&app, sid_s),
        )
    };
    run_scrollback_view_aba(&mut mock, &app, "s1", "scrollback-aba");
    clock += Duration::from_millis(1);
    let _ = app.tick_frame(clock);
    {
        let scr = app.providers[&sid_s]
            .as_provider()
            .cell_screen()
            .expect("screen");
        assert_eq!(
            scr.generation, gen0,
            "scrollback VIEW A->B->A keeps screen generation"
        );
        assert_eq!(
            scr.screen_id, id0,
            "scrollback VIEW A->B->A keeps screen_id"
        );
        assert_eq!(
            scr.cursor, cursor0,
            "scrollback VIEW A->B->A restores cursor"
        );
        assert!(
            !app.screens.needs_redraw(out_a),
            "scrollback VIEW A->B->A must not mark Output A dirty"
        );
    }
    mock.expect_credit_for(hs);
    assert_cells_not_stalled(
        &mut mock,
        &mut app,
        &mut clock,
        waits0,
        "after-scrollback-aba",
        "scrollback-aba",
    );

    // Present to return to `room == FREE`, `needs_redraw == false`.
    app.present_output_for_test(out_a);
    mock.expect_credit_for(hs);
    clock += Duration::from_millis(1);
    let _ = app.tick_frame(clock);
    assert!(!app.screens.needs_redraw(out_a));

    // Case 2: Frozen `"Closing."` (`kept == true`) multi-frame CELLS stream: two back-to-back
    // cell updates arrive while `kept == true` (zero Commit / `!needs_redraw(out_a)`). Without
    // `grant_shown_terminals_without_present`, the second frame stalls at `WaitRoom`!
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_s) {
        t.set_closing(true);
    }
    tick_until(&mut app, &wake, &mut clock, "Closing. overlay", |a| {
        term_all_text(a, sid_s).contains("Closing.")
    });
    app.present_output_for_test(out_a);
    assert!(!app.screens.needs_redraw(out_a));

    let waits1 = term_room_waits(&app, sid_s);
    for (idx, text) in ["closing-mid", "closing-final"].iter().enumerate() {
        let pubs_before = term_publishes(&app, sid_s);
        mock.send_cells_row0(hs, text);
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline
            && term_publishes(&app, sid_s) == pubs_before
            && term_room_waits(&app, sid_s) == waits1
        {
            std::thread::yield_now();
        }
        assert_eq!(
            term_room_waits(&app, sid_s),
            waits1,
            "closing-stream frame {idx} ({text}) must not park at WaitRoom"
        );
        assert!(term_publishes(&app, sid_s) > pubs_before);
        clock += Duration::from_millis(1);
        let _ = app.tick_frame(clock);
        assert!(
            !app.screens.needs_redraw(out_a),
            "kept Closing. view must not mark Output A dirty"
        );
        mock.expect_credit_for(hs);
    }
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_s) {
        t.set_closing(false);
    }
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "cancel close shows closing-final",
        |a| term_row0(a, sid_s) == "closing-final",
    );
    app.present_output_for_test(out_a);
    assert!(!app.screens.needs_redraw(out_a));
    assert_cells_not_stalled(
        &mut mock,
        &mut app,
        &mut clock,
        waits1,
        "after-closing-stream",
        "closing-stream",
    );

    // Case 3: Direct `poll_providers_with_news` + `grant_shown_terminals_without_present` check
    // on the scrollback `VIEW` A -> B -> A roundtrip confirming `poll()` reports
    // `polled_news == vec![sid_s]` despite unchanged gen/screen_id/cursor and zero damage.
    app.present_output_for_test(out_a);
    mock.expect_credit_for(hs);
    clock += Duration::from_millis(1);
    let _ = app.tick_frame(clock);
    assert!(!app.screens.needs_redraw(out_a));
    let (gen2, id2, cursor2, waits2) = {
        let scr = app.providers[&sid_s]
            .as_provider()
            .cell_screen()
            .expect("screen");
        (
            scr.generation,
            scr.screen_id,
            scr.cursor,
            term_room_waits(&app, sid_s),
        )
    };
    run_scrollback_view_aba(&mut mock, &app, "after-closing-stream", "direct-poll-aba");
    let (damaged, polled_news) = app.poll_providers_with_news(0.0);
    assert!(
        !damaged,
        "scrollback VIEW A->B->A roundtrip must emit no damage"
    );
    {
        let scr = app.providers[&sid_s]
            .as_provider()
            .cell_screen()
            .expect("screen");
        assert_eq!(scr.generation, gen2);
        assert_eq!(scr.screen_id, id2);
        assert_eq!(scr.cursor, cursor2);
    }
    assert_eq!(
        polled_news,
        vec![sid_s],
        "poll() must report session news for sid_s so grant_shown_terminals_without_present can settle credit"
    );
    app.grant_shown_terminals_without_present(&polled_news);
    mock.expect_credit_for(hs);
    assert_cells_not_stalled(
        &mut mock,
        &mut app,
        &mut clock,
        waits2,
        "after-direct-poll-aba",
        "direct-poll-aba",
    );
}

#[test]
fn hidden_and_occluded_terminals_hold_at_zero_hz_then_reveal_stale_then_fresh() {
    let scratch = ShortScratch::new("reveal");
    let dir = private_dir("reveal");
    let wake = Arc::new(WakeSignal::default());
    let mut app = test_app_with_pace(&dir.0, wake.waker(), PublishPace::Frames);
    app.live_config.anim.enabled = false;

    let out_a = *app.wm.outputs.keys().next().expect("output A");
    let ws_a1 = app.wm.outputs[&out_a].active_workspace;
    let ws_a2 = app
        .wm
        .create_workspace(out_a, "ws-a2")
        .expect("hidden workspace A2");
    app.install_output_hud_layers(out_a);
    app.screens.register_test_output(out_a, (1280, 800));

    let sock = scratch.sock();
    let pending = MockTermd114::start(sock.clone(), &["t-ws2"]);
    let group = Target::Socket(sock);
    app.terms.local = group.clone();
    app.terms.dir.watch(&group);

    let (win, sid) = open_mock_terminal_on(
        &mut app,
        &group,
        ws_a2,
        "t-ws2",
        SplitPlacement::Default,
        false,
    );
    assert!(!app.wm.window_shown(win));

    let mut mock = pending.connected();
    let mut clock = Instant::now();
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "attach hidden",
        |a| matches!(a.providers.get(&sid), Some(HostProvider::Terminal(t)) if t.is_live()),
    );
    let h = term_handle(&app, sid);
    app.screens.clear_redraw(out_a);

    // Path 1: Hidden on inactive workspace WS A2 -> holds at 0 Hz (0 redraws, 0 CREDIT).
    let req_before = app.screens.redraw_requests(out_a);
    mock.send_state(h, false);
    mock.send_cells_row0(h, "ws-stale");
    tick_until(&mut app, &wake, &mut clock, "ws-stale cached", |a| {
        term_row0(a, sid) == "ws-stale"
    });
    send_frame_that_waits(&mut mock, &app, sid, "ws-fresh");
    assert_eq!(app.screens.redraw_requests(out_a), req_before);
    assert_eq!(mock.credits_before_marker(&app, sid), Vec::<u32>::new());

    // Reveal via SwitchWorkspace: 1st present draws stale ("ws-stale") with zero waits and grants
    // `frame_presented()`, immediately unlocking "ws-fresh".
    app.wm.dispatch(WmAction::SwitchWorkspace(ws_a2));
    app.drain_wm_effects();
    assert!(app.wm.window_shown(win));
    assert!(app.screens.needs_redraw(out_a));
    assert_eq!(
        term_row0(&app, sid),
        "ws-stale",
        "first reveal frame shows the stale screen with zero wait"
    );
    app.present_output_for_test(out_a);
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "ws-fresh unlocks immediately",
        |a| term_row0(a, sid) == "ws-fresh",
    );
    app.present_output_for_test(out_a);
    mock.expect_credit_for(h);

    // Path 2: Occluded output -> holds at 0 Hz, un-occlude draws stale then unlocks fresh.
    app.on_output_occluded(out_a, true);
    let req_occ = app.screens.redraw_requests(out_a);
    mock.send_cells_row0(h, "occ-stale");
    tick_until(&mut app, &wake, &mut clock, "occ-stale cached", |a| {
        term_row0(a, sid) == "occ-stale"
    });
    // Drain any `WaitUntil` credit from "occ-stale" if still inside the post-attach resize hold
    // (when room was FREE); once room is SPENT on an occluded output, zero grants may go out.
    let _ = mock.credits_before_marker(&app, sid);
    send_frame_that_waits(&mut mock, &app, sid, "occ-fresh");
    assert!(!app.screens.needs_redraw(out_a));
    assert_eq!(app.screens.redraw_requests(out_a), req_occ);
    assert_eq!(mock.credits_before_marker(&app, sid), Vec::<u32>::new());

    app.on_output_occluded(out_a, false);
    assert!(app.screens.needs_redraw(out_a));
    assert_eq!(term_row0(&app, sid), "occ-stale");
    app.present_output_for_test(out_a);
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "occ-fresh unlocks on un-occlude",
        |a| term_row0(a, sid) == "occ-fresh",
    );
    app.present_output_for_test(out_a);
    mock.expect_credit_for(h);

    // Path 3: 0x0 minimized output -> holds at 0 Hz, resize out of 0x0 draws stale then fresh.
    app.screens.set_test_inner_size(out_a, (0, 0));
    app.screens.clear_redraw(out_a);
    let req_zero = app.screens.redraw_requests(out_a);
    mock.send_cells_row0(h, "zero-stale");
    tick_until(&mut app, &wake, &mut clock, "zero-stale cached", |a| {
        term_row0(a, sid) == "zero-stale"
    });
    let _ = mock.credits_before_marker(&app, sid);
    send_frame_that_waits(&mut mock, &app, sid, "zero-fresh");
    assert!(!app.screens.needs_redraw(out_a));
    assert_eq!(app.screens.redraw_requests(out_a), req_zero);
    assert_eq!(mock.credits_before_marker(&app, sid), Vec::<u32>::new());

    app.screens.set_test_inner_size(out_a, (1280, 800));
    app.screens.mark_redraw(out_a);
    assert_eq!(term_row0(&app, sid), "zero-stale");
    app.present_output_for_test(out_a);
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "zero-fresh unlocks after resize from 0x0",
        |a| term_row0(a, sid) == "zero-fresh",
    );
    app.present_output_for_test(out_a);
    mock.expect_credit_for(h);

    // Keep ws_a1 referenced for clarity.
    let _ = ws_a1;
}

#[test]
fn gpu_capture_output_png_grants_only_captured_output_terminals() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let scratch = ShortScratch::new("capture");
    let dir = private_dir("capture-grant");
    let wake = Arc::new(WakeSignal::default());
    let mut app = test_app_with_pace(&dir.0, wake.waker(), PublishPace::Frames);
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
    let pending = MockTermd114::start(sock.clone(), &["cap-a", "cap-b", "cap-hidden"]);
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
    tick_until(&mut app, &wake, &mut clock, "all show c1", |a| {
        all.iter().all(|&s| term_row0(a, s) == "c1")
    });
    for s in all {
        send_frame_that_waits(&mut mock, &app, s, "c2");
    }
    let grants_b0 = term_grants(&app, sid_b);
    let grants_h0 = term_grants(&app, sid_h);

    // Capture ONLY Output A: PNG is written, ONLY `cap-a` unlocks "c2", while `cap-b` and
    // `cap-hidden` remain parked at "c1"!
    let shot_path = dir.0.join("out-a.png");
    let info = app
        .capture_output_png_with_gpu(&gpu, Some(out_a), shot_path.to_str().unwrap())
        .expect("capture_output_png succeeds");
    assert!(info["bytes"].as_u64().unwrap_or(0) > 8);
    assert!(shot_path.is_file());

    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "cap-a unlocks after capture",
        |a| term_row0(a, sid_a) == "c2",
    );
    assert_still_parked(
        &mut mock,
        &mut app,
        &mut clock,
        sid_b,
        "c1",
        grants_b0,
        "after Output A capture #1 (Output B)",
    );
    assert_still_parked(
        &mut mock,
        &mut app,
        &mut clock,
        sid_h,
        "c1",
        grants_h0,
        "after Output A capture #1 (hidden workspace)",
    );

    // A second capture of Output A shows "c2" and grants wire CREDIT ONLY to `ha`.
    let shot2 = dir.0.join("out-a-2.png");
    app.capture_output_png_with_gpu(&gpu, Some(out_a), shot2.to_str().unwrap())
        .expect("second capture succeeds");
    mock.expect_credit_for(ha);
    assert_still_parked(
        &mut mock,
        &mut app,
        &mut clock,
        sid_b,
        "c1",
        grants_b0,
        "after Output A capture #2 (Output B)",
    );
    assert_still_parked(
        &mut mock,
        &mut app,
        &mut clock,
        sid_h,
        "c1",
        grants_h0,
        "after Output A capture #2 (hidden workspace)",
    );
    assert_eq!(
        mock.credits_before_marker(&app, sid_b),
        Vec::<u32>::new(),
        "capturing Output A must never grant CREDIT to Output B or hidden workspaces"
    );
}

#[test]
fn acquire_failure_give_up_holds_output_at_zero_hz_without_looping_or_granting() {
    let scratch = ShortScratch::new("acq-hold");
    let dir = private_dir("acq-hold");
    let wake = Arc::new(WakeSignal::default());
    let mut app = test_app_with_pace(&dir.0, wake.waker(), PublishPace::Frames);
    app.live_config.anim.enabled = false;

    let out_a = *app.wm.outputs.keys().next().expect("output A");
    let ws_a1 = app.wm.outputs[&out_a].active_workspace;
    app.install_output_hud_layers(out_a);
    app.screens.register_test_output(out_a, (1280, 800));

    let sock = scratch.sock();
    let pending = MockTermd114::start(sock.clone(), &["t1", "t2"]);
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
    send_frame_that_waits(&mut mock, &app, sid1, "s2");

    // 1. Transient 1st `Timeout` schedules ONE bounded retry redraw without granting.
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
    assert!(
        term_waiting(&app, sid1),
        "transient Timeout retry must wait for the retry present before granting"
    );

    // 2. Retry present succeeds -> delivers s1, resets timeout counter, unlocks s2 (and grants b1).
    app.present_output_for_test(out_a);
    assert_eq!(
        app.screens
            .draw_state_mut(out_a)
            .unwrap()
            .consecutive_acquire_timeouts,
        0
    );
    tick_until(&mut app, &wake, &mut clock, "s2 after retry present", |a| {
        term_row0(a, sid1) == "s2"
    });
    let _ = mock.credits_before_marker(&app, sid1);

    // Helper: once `out_a` is in `acquire_held`, push 3 `CELLS` frames on `sid1` (already parked
    // on `expected_t1`) AND commit + park 3 `CELLS` frames on `sid2` (which starts with
    // `room == FREE`, so frame 1 commits while held and frames 2..3 park), proving 0 redraw
    // requests, `needs_redraw == false`, and 0 grants from Stage (no R1 loop!).
    let assert_held_at_zero_hz = |mock: &mut MockTermd114,
                                  app: &mut StageApp,
                                  clock: &mut Instant,
                                  expected_t1: &str,
                                  tag: &str| {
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
        let req_held = app.screens.redraw_requests(out_a);
        let grants1_0 = term_grants(app, sid1);

        // 3 frames on `sid1` (already parked on `expected_t1`): ZERO redraws, ZERO grants!
        for idx in 1..=3 {
            mock.send_cells_row0(h1, &format!("{tag}-t1-{idx}"));
            *clock += Duration::from_millis(1);
            let _ = app.tick_frame(*clock);
            assert!(
                !app.screens.needs_redraw(out_a),
                "{tag} t1 frame {idx}: held output must ignore terminal commits"
            );
            assert_eq!(
                app.screens.redraw_requests(out_a),
                req_held,
                "{tag} t1 frame {idx}: held output must issue zero redraw requests"
            );
        }
        assert_still_parked(
            mock,
            app,
            clock,
            sid1,
            expected_t1,
            grants1_0,
            &format!("{tag} (t1 stayed parked on held output across 3 frames)"),
        );
        assert_eq!(
            term_grants(app, sid1),
            grants1_0,
            "{tag}: t1 must receive 0 grants while held"
        );

        // Now send 1 live commit on `sid2` (whose `room` was FREE) -> its Commit MUST NOT mark
        // the held output dirty (`needs_redraw == false`, 0 redraw requests) and Stage MUST NOT
        // grant it (`room` stays SPENT, so the next frames park at WaitRoom with 0 grants!).
        let t2_commit = format!("{tag}-t2-1");
        mock.send_cells_row0(h2, &t2_commit);
        tick_until(app, &wake, clock, &format!("{tag} t2 commit"), |a| {
            term_row0(a, sid2) == t2_commit
        });
        assert!(
            !app.screens.needs_redraw(out_a),
            "{tag}: live commit on t2 must NOT mark held output dirty"
        );
        assert_eq!(
            app.screens.redraw_requests(out_a),
            req_held,
            "{tag}: live commit on t2 must issue 0 redraw requests on held output"
        );
        // Drain any WaitUntil credit from the initial attach resize hold before asserting 0 grants
        // once `t2`'s room is SPENT on the held output.
        let _ = mock.credits_before_marker(app, sid2);
        let grants2_parked = term_grants(app, sid2);
        send_frame_that_waits(mock, app, sid2, &format!("{tag}-t2-2"));
        mock.send_cells_row0(h2, &format!("{tag}-t2-3"));
        *clock += Duration::from_millis(1);
        let _ = app.tick_frame(*clock);
        assert_still_parked(
            mock,
            app,
            clock,
            sid2,
            &t2_commit,
            grants2_parked,
            &format!("{tag} (t2 stayed parked after commit on held output)"),
        );
        assert_eq!(
            term_grants(app, sid1),
            grants1_0,
            "{tag}: t1 must still have 0 grants while held"
        );
        assert_eq!(
            term_grants(app, sid2),
            grants2_parked,
            "{tag}: t2 must receive 0 grants while held"
        );
        assert!(
            !app.screens.needs_redraw(out_a),
            "{tag}: held output must keep needs_redraw == false"
        );
        assert_eq!(
            app.screens.redraw_requests(out_a),
            req_held,
            "{tag}: held output must issue 0 redraw requests across all frames"
        );
        assert_eq!(
            mock.credits_before_marker(app, sid1),
            Vec::<u32>::new(),
            "{tag}: zero wire CREDIT on held output"
        );
    };

    // 3. G1: 10 consecutive `Timeout`s on a renderable output NEVER enter `acquire_hold`, keep
    //    `needs_redraw == true`, request a redraw on every timeout, grant 0 terminals (terminals
    //    stay parked, so NOT the R1 loop), log warnings ONLY at doubling counts (1, 2, 4, 8), and
    //    recover automatically on attempt 11's `present()` with ZERO clicks or external events!
    send_frame_that_waits(&mut mock, &app, sid1, "s3-timeout");
    with_captured_tracing(|logs| {
        let grants1_0 = term_grants(&app, sid1);
        let grants2_0 = term_grants(&app, sid2);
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
        // Terminals stay parked across all 10 timeouts (0 grants -> NOT the R1 spin loop).
        assert_still_parked(
            &mut mock,
            &mut app,
            &mut clock,
            sid1,
            "s2",
            grants1_0,
            "G1: t1 stayed parked across 10 consecutive Timeouts",
        );
        assert_eq!(term_grants(&app, sid2), grants2_0);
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

        // Attempt 11 presents cleanly with ZERO clicks or external events -> resets timeouts,
        // logs `ended_by="presented"`, grants `prepared`, and unlocks `"s3-timeout"`!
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
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "s3-timeout unlocks after attempt 11 present with zero clicks",
        |a| term_row0(a, sid1) == "s3-timeout",
    );
    app.present_output_for_test(out_a);
    let _ = mock.credits_before_marker(&app, sid1);
    let _ = mock.credits_before_marker(&app, sid2);

    // 4. `Validation`: immediate `acquire_held`, NO grant, NO loop across 3 busy frames.
    mock.send_cells_row0(h1, "s4-val");
    tick_until(&mut app, &wake, &mut clock, "s4-val", |a| {
        term_row0(a, sid1) == "s4-val"
    });
    let _ = mock.credits_before_marker(&app, sid1);
    send_frame_that_waits(&mut mock, &app, sid1, "s4-parked");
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
    assert_held_at_zero_hz(&mut mock, &mut app, &mut clock, "s4-val", "validation");

    // Recover via present -> unlocks t1 & t2.
    app.present_output_for_test(out_a);
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "t1 + t2 unlock after validation recovery",
        |a| term_row0(a, sid1) == "validation-t1-3" && term_row0(a, sid2) == "validation-t2-3",
    );
    app.present_output_for_test(out_a);
    let _ = mock.credits_before_marker(&app, sid1);
    let _ = mock.credits_before_marker(&app, sid2);

    // 5. Exhausted `Lost` AND exhausted `Outdated` (explicitly hitting `classify_surface_acquire`
    //    on a renderable output!): bounded to `MAX_ACQUIRE_RECONFIGURE_RETRIES` retries, then enters
    //    `acquire_held` with NO grant and NO loop across 3 busy frames.
    let reconf_cases: [(&str, AcquireFailFn); 2] = [
        ("lost", || wgpu::CurrentSurfaceTexture::Lost),
        ("outdated", || wgpu::CurrentSurfaceTexture::Outdated),
    ];
    for (tag, mk_outcome) in reconf_cases {
        let shown_text = format!("s5-{tag}-shown");
        mock.send_cells_row0(h1, &shown_text);
        tick_until(&mut app, &wake, &mut clock, &shown_text, |a| {
            term_row0(a, sid1) == shown_text
        });
        let _ = mock.credits_before_marker(&app, sid1);
        send_frame_that_waits(&mut mock, &app, sid1, &format!("s5-{tag}-parked"));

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
                "{tag} retry {attempt} must reconfigure and retry without granting"
            );
            assert!(app.screens.needs_redraw(out_a));
            assert!(!app.screens.is_acquire_held(out_a));
            assert!(term_waiting(&app, sid1));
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
        assert_held_at_zero_hz(&mut mock, &mut app, &mut clock, &shown_text, tag);

        // Recover via present -> unlocks t1 & t2 and resets retry counters.
        app.present_output_for_test(out_a);
        let expected_after_t1 = format!("{tag}-t1-3");
        let expected_after_t2 = format!("{tag}-t2-3");
        tick_until(&mut app, &wake, &mut clock, &expected_after_t1, |a| {
            term_row0(a, sid1) == expected_after_t1 && term_row0(a, sid2) == expected_after_t2
        });
        app.present_output_for_test(out_a);
        let _ = mock.credits_before_marker(&app, sid1);
        let _ = mock.credits_before_marker(&app, sid2);
        let st = app.screens.draw_state_mut(out_a).unwrap();
        assert!(!st.is_acquire_held() && !st.acquire_retry_once && !st.reconfigure_before_retry);
        assert_eq!(st.consecutive_acquire_timeouts, 0);
        assert_eq!(st.consecutive_acquire_reconfigures, 0);
    }

    // 6. `wgpu::CurrentSurfaceTexture::Occluded` enters `acquire_held` with NO grant and stays at
    //    0 Hz (even if `WindowEvent::Occluded(true)` arrives after it, and also under kept
    //    `"Closing."` no-damage frames!) until `WindowEvent::Occluded(false)` + present.
    mock.send_cells_row0(h1, "s6-shown");
    tick_until(&mut app, &wake, &mut clock, "s6-shown", |a| {
        term_row0(a, sid1) == "s6-shown"
    });
    let _ = mock.credits_before_marker(&app, sid1);
    send_frame_that_waits(&mut mock, &app, sid1, "s6-parked");
    let grants_occ = term_grants(&app, sid1);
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
    assert_eq!(term_grants(&app, sid1), grants_occ);

    // Even a kept `"Closing."` terminal with `room == FREE` on the held output receives 0 grants
    // from `grant_shown_terminals_without_present`: after its first live frame publishes
    // (`room: FREE -> SPENT`) and `tick_frame` runs with no damage, `room` MUST stay `SPENT`
    // (proving Stage did not grant it), so a second frame parks at `WaitRoom` with 0 grants.
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid2) {
        t.set_closing(true);
    }
    let pubs2_closing = term_publishes(&app, sid2);
    mock.send_cells_row0(h2, "s6-closing-1");
    wait_publishes_at_least(&app, sid2, pubs2_closing + 1, "s6-closing-1 published");
    clock += Duration::from_millis(1);
    let _ = app.tick_frame(clock);
    assert_eq!(app.screens.redraw_requests(out_a), req_before_occ);
    let _ = mock.credits_before_marker(&app, sid2);
    let grants2_after_1 = term_grants(&app, sid2);
    let pubs2_after_1 = term_publishes(&app, sid2);
    let waits2_before_2 = term_room_waits(&app, sid2);
    mock.send_cells_row0(h2, "s6-closing-2");
    let deadline_c2 = Instant::now() + WAIT;
    while Instant::now() < deadline_c2
        && term_publishes(&app, sid2) == pubs2_after_1
        && term_room_waits(&app, sid2) == waits2_before_2
    {
        std::thread::yield_now();
    }
    assert!(
        term_room_waits(&app, sid2) > waits2_before_2,
        "grant_shown_terminals_without_present must NOT free room on acquire_held output"
    );
    assert_eq!(
        term_publishes(&app, sid2),
        pubs2_after_1,
        "second frame under kept Closing. view on acquire_held output must stay parked"
    );
    assert_eq!(
        term_grants(&app, sid2),
        grants2_after_1,
        "grant_shown_terminals_without_present must grant 0 on acquire_held output"
    );
    assert_eq!(app.screens.redraw_requests(out_a), req_before_occ);
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid2) {
        t.set_closing(false);
    }

    app.on_output_occluded(out_a, true);
    assert_still_parked(
        &mut mock,
        &mut app,
        &mut clock,
        sid1,
        "s6-shown",
        grants_occ,
        "wgpu Occluded holds at 0 Hz until Occluded(false)",
    );
    app.on_output_occluded(out_a, false);
    assert!(app.screens.needs_redraw(out_a));
    app.present_output_for_test(out_a);
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "s6-parked unlocks after Occluded(false) + present",
        |a| term_row0(a, sid1) == "s6-parked",
    );

    // 7. Preflight while occluded or 0x0 short-circuits before snapshot/acquire (returns None,
    //    never retries, never grants).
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
    let scratch = ShortScratch::new("acq-recov");
    let dir = private_dir("acq-recov");
    let wake = Arc::new(WakeSignal::default());
    let mut app = test_app_with_pace(&dir.0, wake.waker(), PublishPace::Frames);
    app.live_config.anim.enabled = false;

    let out_a = *app.wm.outputs.keys().next().expect("output A");
    let ws_a1 = app.wm.outputs[&out_a].active_workspace;
    let (out_b, _ws_b1) = app.wm.add_output("out-b", (1280.0, 800.0), 1.0);
    app.install_output_hud_layers(out_a);
    app.install_output_hud_layers(out_b);
    app.screens.register_test_output(out_a, (1280, 800));
    app.screens.register_test_output(out_b, (1280, 800));

    let sock = scratch.sock();
    let pending = MockTermd114::start(sock.clone(), &["t1"]);
    let group = Target::Socket(sock);
    app.terms.local = group.clone();
    app.terms.dir.watch(&group);
    let (_, sid) =
        open_mock_terminal_on(&mut app, &group, ws_a1, "t1", SplitPlacement::Default, true);

    let mut mock = pending.connected();
    let mut clock = Instant::now();
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "attach",
        |a| matches!(a.providers.get(&sid), Some(HostProvider::Terminal(t)) if t.is_live()),
    );
    let h = term_handle(&app, sid);
    mock.send_state(h, false);
    mock.send_cells_row0(h, "init");
    tick_until(&mut app, &wake, &mut clock, "init", |a| {
        term_row0(a, sid) == "init"
    });
    app.present_output_for_test(out_a);
    mock.expect_credit_for(h);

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

    for (idx, (name, trigger, expect_pre_reconf, fail_tex)) in triggers.into_iter().enumerate() {
        let shown = format!("shown-{idx}");
        let parked = format!("parked-{idx}");
        mock.send_cells_row0(h, &shown);
        tick_until(&mut app, &wake, &mut clock, &shown, |a| {
            term_row0(a, sid) == shown
        });
        let _ = mock.credits_before_marker(&app, sid);
        send_frame_that_waits(&mut mock, &app, sid, &parked);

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
        // strictly ONCE (no second retry!), immediately re-enters `acquire_hold`, and grants 0!
        fire_trigger(&mut app, &trigger);
        let pre_reconf_fail = app.screens.pre_acquire_reconfigures(out_a);
        let expected_delta = u64::from(expect_pre_reconf);
        let grants_before_fail = term_grants(&app, sid);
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
        assert_still_parked(
            &mut mock,
            &mut app,
            &mut clock,
            sid,
            &shown,
            grants_before_fail,
            &format!("{name}: failed recovery retry grants 0"),
        );

        // Subcase (ii): Recovery retry SUCCEEDS -> `present()` resets all retry/hold state,
        // grants `prepared`, and unlocks `parked` without stranding!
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
        tick_until(
            &mut app,
            &wake,
            &mut clock,
            &format!("{name}: {parked} unlocks after recovery present"),
            |a| term_row0(a, sid) == parked,
        );
        app.present_output_for_test(out_a);
        mock.expect_credit_for(h);
    }

    // Also verify the remaining discrete window input triggers (MouseButton press, MouseWheel,
    // FocusGained, non-empty ImeCommit, Touch Started) each release hold for a single
    // reconfiguring retry on `out_a` alone.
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
        // Second input before RedrawRequested is a no-op (single-shot retry already armed).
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
fn mid_acquire_non_renderable_transition_never_retries_reconfigures_or_grants() {
    let scratch = ShortScratch::new("mid-acq");
    let dir = private_dir("mid-acq");
    let wake = Arc::new(WakeSignal::default());
    let mut app = test_app_with_pace(&dir.0, wake.waker(), PublishPace::Frames);
    app.live_config.anim.enabled = false;

    let out_a = *app.wm.outputs.keys().next().expect("output A");
    let ws_a1 = app.wm.outputs[&out_a].active_workspace;
    app.install_output_hud_layers(out_a);
    app.screens.register_test_output(out_a, (1280, 800));

    let sock = scratch.sock();
    let pending = MockTermd114::start(sock.clone(), &["t1"]);
    let group = Target::Socket(sock);
    app.terms.local = group.clone();
    app.terms.dir.watch(&group);
    let (_, sid) =
        open_mock_terminal_on(&mut app, &group, ws_a1, "t1", SplitPlacement::Default, true);

    let mut mock = pending.connected();
    let mut clock = Instant::now();
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "attach",
        |a| matches!(a.providers.get(&sid), Some(HostProvider::Terminal(t)) if t.is_live()),
    );
    let h = term_handle(&app, sid);
    mock.send_state(h, false);
    mock.send_cells_row0(h, "m1");
    tick_until(&mut app, &wake, &mut clock, "m1", |a| {
        term_row0(a, sid) == "m1"
    });
    send_frame_that_waits(&mut mock, &app, sid, "m2");

    // 1. Mid-acquire minimize (`0x0`) between preflight and `finish_failed_acquire` while retry
    //    counters are 0: even on 1st `Timeout`, 1st `Lost`, 1st `Outdated`, or `Validation`,
    //    Stage MUST NOT reconfigure, MUST NOT request redraw, and MUST NOT grant!
    let zero_cases: [(&str, AcquireFailFn); 4] = [
        ("timeout-0x0", || wgpu::CurrentSurfaceTexture::Timeout),
        ("lost-0x0", || wgpu::CurrentSurfaceTexture::Lost),
        ("outdated-0x0", || wgpu::CurrentSurfaceTexture::Outdated),
        ("validation-0x0", || wgpu::CurrentSurfaceTexture::Validation),
    ];
    for (tag, mk_tex) in zero_cases {
        app.screens.set_test_inner_size(out_a, (1280, 800));
        app.screens.mark_redraw(out_a);
        let grants0 = term_grants(&app, sid);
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
        assert_still_parked(&mut mock, &mut app, &mut clock, sid, "m1", grants0, tag);
    }

    // 2. Mid-acquire occlusion (`Occluded(true)`) between preflight and `finish_failed_acquire`:
    //    same guarantee across `Timeout`, `Lost`, `Outdated`, and `Validation`.
    let occ_cases: [(&str, AcquireFailFn); 4] = [
        ("timeout-occ", || wgpu::CurrentSurfaceTexture::Timeout),
        ("lost-occ", || wgpu::CurrentSurfaceTexture::Lost),
        ("outdated-occ", || wgpu::CurrentSurfaceTexture::Outdated),
        ("validation-occ", || wgpu::CurrentSurfaceTexture::Validation),
    ];
    for (tag, mk_tex) in occ_cases {
        app.screens.set_test_inner_size(out_a, (1280, 800));
        app.on_output_occluded(out_a, false);
        let grants0 = term_grants(&app, sid);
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
        assert_still_parked(&mut mock, &mut app, &mut clock, sid, "m1", grants0, tag);
    }

    // 3. Mid-acquire occlusion during a single-shot recovery retry from `acquire_held`:
    //    preserves `acquire_held = true` + `reconfigure_before_retry = true` so later un-occlude
    //    still reconfigures before trying once.
    app.on_output_occluded(out_a, false);
    let _ = app
        .render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Validation)
        .expect("enter hold");
    assert!(app.screens.is_acquire_held(out_a));
    assert!(app.on_output_input_activity(out_a, AcquireRetryInput::FocusGained));
    let grants_retry = term_grants(&app, sid);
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
    assert_still_parked(
        &mut mock,
        &mut app,
        &mut clock,
        sid,
        "m1",
        grants_retry,
        "mid-retry occlusion grants 0",
    );
    let pre_before_unocc = app.screens.pre_acquire_reconfigures(out_a);
    app.on_output_occluded(out_a, false);
    app.present_output_for_test(out_a)
        .expect("un-occlude recovery retry presents");
    assert_eq!(
        app.screens.pre_acquire_reconfigures(out_a),
        pre_before_unocc + 1
    );
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "m2 unlocks after un-occlude present",
        |a| term_row0(a, sid) == "m2",
    );
}

#[test]
fn timeout_during_recovery_retry_retries_without_hold_and_preserves_retry_once() {
    let scratch = ShortScratch::new("to-retry");
    let dir = private_dir("to-retry");
    let wake = Arc::new(WakeSignal::default());
    let mut app = test_app_with_pace(&dir.0, wake.waker(), PublishPace::Frames);
    app.live_config.anim.enabled = false;

    let out_a = *app.wm.outputs.keys().next().expect("output A");
    let ws_a1 = app.wm.outputs[&out_a].active_workspace;
    app.install_output_hud_layers(out_a);
    app.screens.register_test_output(out_a, (1280, 800));

    let sock = scratch.sock();
    let pending = MockTermd114::start(sock.clone(), &["t1"]);
    let group = Target::Socket(sock);
    app.terms.local = group.clone();
    app.terms.dir.watch(&group);
    let (_, sid) =
        open_mock_terminal_on(&mut app, &group, ws_a1, "t1", SplitPlacement::Default, true);

    let mut mock = pending.connected();
    let mut clock = Instant::now();
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "attach",
        |a| matches!(a.providers.get(&sid), Some(HostProvider::Terminal(t)) if t.is_live()),
    );
    let h = term_handle(&app, sid);
    mock.send_state(h, false);
    mock.send_cells_row0(h, "g1-shown");
    tick_until(&mut app, &wake, &mut clock, "g1-shown", |a| {
        term_row0(a, sid) == "g1-shown"
    });
    let _ = mock.credits_before_marker(&app, sid);
    send_frame_that_waits(&mut mock, &app, sid, "g1-parked");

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
    //    back into `acquire_hold = Some(AcquireHoldCause::Outdated)` with 0 grants!
    with_captured_tracing(|logs| {
        let grants0 = term_grants(&app, sid);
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
        assert_still_parked(
            &mut mock,
            &mut app,
            &mut clock,
            sid,
            "g1-shown",
            grants0,
            "Timeout during recovery retry grants 0",
        );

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

        // 2. Trigger recovery retry again -> hit `Timeout` twice -> then `present()` succeeds:
        //    clears hold/retry/timeouts, logs `ended_by="presented"`, unlocks `"g1-parked"`!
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

    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "g1-parked unlocks after recovery present",
        |a| term_row0(a, sid) == "g1-parked",
    );
    app.present_output_for_test(out_a);
    mock.expect_credit_for(h);
}

/// Q4 Gap 4 counterfactual test: entering hold via `Validation` leaves
/// `consecutive_acquire_reconfigures == 0`. Deleting `!state.acquire_retry_once &&` from the
/// `Lost | Outdated` branch of `handle_acquire_failure` would allow 2 spurious retries instead
/// of immediately re-entering `acquire_hold`, making this test fail immediately.
#[test]
fn validation_hold_recovery_retry_failing_with_outdated_or_lost_reenters_hold_immediately() {
    let scratch = ShortScratch::new("q4-gap4");
    let dir = private_dir("q4-gap4");
    let wake = Arc::new(WakeSignal::default());
    let mut app = test_app_with_pace(&dir.0, wake.waker(), PublishPace::Frames);
    app.live_config.anim.enabled = false;

    let out_a = *app.wm.outputs.keys().next().expect("output A");
    let ws_a1 = app.wm.outputs[&out_a].active_workspace;
    app.install_output_hud_layers(out_a);
    app.screens.register_test_output(out_a, (1280, 800));

    let sock = scratch.sock();
    let pending = MockTermd114::start(sock.clone(), &["t1"]);
    let group = Target::Socket(sock);
    app.terms.local = group.clone();
    app.terms.dir.watch(&group);
    let (_, sid) =
        open_mock_terminal_on(&mut app, &group, ws_a1, "t1", SplitPlacement::Default, true);

    let mut mock = pending.connected();
    let mut clock = Instant::now();
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "attach",
        |a| matches!(a.providers.get(&sid), Some(HostProvider::Terminal(t)) if t.is_live()),
    );
    let h = term_handle(&app, sid);
    mock.send_state(h, false);
    mock.send_cells_row0(h, "v1");
    tick_until(&mut app, &wake, &mut clock, "v1", |a| {
        term_row0(a, sid) == "v1"
    });
    let _ = mock.credits_before_marker(&app, sid);
    send_frame_that_waits(&mut mock, &app, sid, "v2");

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
        // Start clean with `consecutive_acquire_reconfigures == 0`.
        app.screens.draw_state_mut(out_a).unwrap().note_presented();
        assert_eq!(
            app.screens
                .draw_state_mut(out_a)
                .unwrap()
                .consecutive_acquire_reconfigures,
            0
        );

        // Enter hold via `Validation` -> `consecutive_acquire_reconfigures` stays 0!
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

        // Trigger a single recovery retry (`acquire_retry_once == true`).
        assert!(app.on_output_input_activity(out_a, AcquireRetryInput::FocusGained));
        assert!(
            app.screens
                .draw_state_mut(out_a)
                .unwrap()
                .acquire_retry_once
        );
        let req_before_fail = app.screens.redraw_requests(out_a);
        let grants0 = term_grants(&app, sid);

        // Fail that recovery retry with `Outdated` (or `Lost`) while
        // `consecutive_acquire_reconfigures == 0` -> MUST go straight back to hold!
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
        assert_still_parked(
            &mut mock,
            &mut app,
            &mut clock,
            sid,
            "v1",
            grants0,
            &format!("Q4 Gap 4 ({tag}): 0 grants"),
        );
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
    let mut app = test_app_with_pace(&dir.0, wake.waker(), PublishPace::Frames);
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

    // Discrete `WindowEvent`s routed through `handle_window_event_for_output` MUST call
    // `on_output_input_activity`, release hold, schedule one redraw, and log `trigger="input"`.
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
    let mut app = test_app_with_pace(&dir.0, wake.waker(), PublishPace::Frames);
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

    // Healthy outputs start with `acquire_held: false` and no `acquire_hold_cause`.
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
        // 1. All 4 hold causes report exact `cause` in logs AND `stagectl tree`, leaving `out_b`
        //    healthy, and recover cleanly (with R4 skipping reconfigure for `Occluded`).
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

            // Recover via `unoccluded` -> check R4 (`Occluded` skips reconfigure) + R5 log + tree.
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

        // 2. All 5 recovery triggers log their exact `trigger` name on leaving hold.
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

        // 3. 16 consecutive `Timeout`s log WARN strictly at 1, 2, 4, 8, 16 (5 lines), then
        //    present ends the run with `consecutive_timeouts=16 ended_by="presented"`.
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

        // 4. Timeout run ended by `Lost`, `Outdated`, `Validation`, `Occluded`, `0x0`, and
        //    `WindowEvent::Occluded(true)`.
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
            // Reset output to clean visible non-zero state.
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
            id: id.to_owned(),
            format: Some(CaptureFormat::Plain),
            history_rows: Some(0),
            unwrap: Some(false),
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
fn live_1_14_daemon_end_to_end_frame_credit_pacing() {
    let explicit_bin = std::env::var_os("G3D_TERMD_BIN").is_some_and(|v| !v.is_empty());
    if let Err(err) = find_termd() {
        assert!(
            !explicit_bin,
            "G3D_TERMD_BIN was set but find_termd failed: {err}"
        );
        eprintln!("SKIP live 1.14 pacing test: no g3d-termd ({err})");
        return;
    }

    let daemon = LiveScratchDaemon::new("pace");
    let group = daemon.target();
    let client = Termd::connect_or_start_with(
        &group,
        "s2-live-pace-driver",
        ConnectOptions::default(),
        Box::new(|| {}),
    )
    .expect("start scratch g3d-termd");
    if !client.welcome().paces_cells() {
        assert!(
            !explicit_bin,
            "G3D_TERMD_BIN daemon {:?} does not announce protocol 1.14 credit-paced cells",
            client.welcome().proto
        );
        eprintln!(
            "SKIP live 1.14 pacing test: installed g3d-termd {:?} is older than protocol 1.14",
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

    let scratch_cfg = private_dir("live-1-14");
    let wake = Arc::new(WakeSignal::default());
    let mut app = test_app_with_pace(&scratch_cfg.0, wake.waker(), PublishPace::Frames);
    app.live_config.anim.enabled = false;
    let out_a = *app.wm.outputs.keys().next().expect("output A");
    let ws_a1 = app.wm.outputs[&out_a].active_workspace;
    app.install_output_hud_layers(out_a);
    app.screens.register_test_output(out_a, (1280, 800));

    app.terms.local = group.clone();
    app.terms.dir.watch(&group);
    let (_, sid) =
        open_mock_terminal_on(&mut app, &group, ws_a1, "t1", SplitPlacement::Default, true);
    let mut clock = Instant::now();
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "live 1.14 attach",
        |a| matches!(a.providers.get(&sid), Some(HostProvider::Terminal(t)) if t.is_live()),
    );

    // Settle the initial subscribe + attach resize FULL so the terminal grid matches
    // `desired_cells`, then present once so both session room and daemon credit are clean.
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
    // Present the settled initial/resized screen so `room == FREE` and daemon has `credit == 1`.
    app.present_output_for_test(out_a);

    // Cycle 1: Send FRAME_ONE -> delivered to Stage (spending room).
    client
        .input(driver_sub.handle, b"FRAME_ONE\r\n")
        .expect("write FRAME_ONE");
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "FRAME_ONE delivered by 1.14 daemon",
        |a| term_all_text(a, sid).contains("FRAME_ONE"),
    );
    let frames_after_one = term_cells_frames(&app, sid);
    assert!(
        frames_after_one >= 2,
        "must be running in real protocol 1.14 CELLS mode (cells_frames={frames_after_one})"
    );

    // WITHOUT presenting FRAME_ONE, send FRAME_TWO so `term-session` parks at `waiting_for_frame`
    // (if `FRAME_ONE` fell inside the 300 ms attach resize hold with room == FREE, `FRAME_TWO` may
    // cross the wire once and park in `term-session`, spending daemon credit -> 0). Then send
    // FRAME_THREE..FRAME_SIX and prove ZERO extra wire CELLS frames arrive and NOTHING advances
    // in Stage while `!has_room`!
    client
        .input(driver_sub.handle, b"FRAME_TWO\r\n")
        .expect("write FRAME_TWO");
    wait_daemon_capture_contains(&client, "t1", "FRAME_TWO");
    // Wait until the worker is parked waiting for `frame_presented()` (zero sleep).
    let park_deadline = Instant::now() + WAIT;
    while Instant::now() < park_deadline && !term_waiting(&app, sid) {
        std::thread::yield_now();
    }
    assert!(
        term_waiting(&app, sid),
        "session must park at waiting_for_frame() once FRAME_ONE is unpresented"
    );
    let frames_while_parked = term_cells_frames(&app, sid);
    assert!(
        !term_all_text(&app, sid).contains("FRAME_TWO"),
        "Stage must keep showing FRAME_ONE until Output A presents it"
    );

    let grants_before_burst_1 = term_grants(&app, sid);
    for marker in ["FRAME_THREE", "FRAME_FOUR", "FRAME_FIVE", "FRAME_SIX"] {
        client
            .input(driver_sub.handle, format!("{marker}\r\n").as_bytes())
            .expect("write burst marker");
        wait_daemon_capture_contains(&client, "t1", marker);
    }
    clock += Duration::from_millis(1);
    let _ = app.tick_frame(clock);
    assert!(
        !term_all_text(&app, sid).contains("FRAME_SIX"),
        "real 1.14 daemon must hold FRAME_THREE..FRAME_SIX while Output A has not presented"
    );
    assert_eq!(
        term_grants(&app, sid),
        grants_before_burst_1,
        "ZERO wire grants while waiting_for_frame()"
    );
    assert_eq!(
        term_cells_frames(&app, sid),
        frames_while_parked,
        "ZERO extra CELLS frames may cross the wire across 4 bursts while waiting_for_frame()"
    );

    // Present Output A: grants `frame_presented()`, unlocking any parked frame and then sending
    // wire `CREDIT` so real 1.14 `g3d-termd` flushes FRAME_THREE..FRAME_SIX coalesced into ONE
    // CELLS frame!
    let mut presents = 0u32;
    while !term_all_text(&app, sid).contains("FRAME_SIX") {
        assert!(
            presents < 2,
            "at most 2 presents (1 for parked frame if inside attach hold, 1 for wire CREDIT) must unlock FRAME_SIX"
        );
        app.present_output_for_test(out_a);
        presents += 1;
        let prev_text = term_all_text(&app, sid);
        tick_until(
            &mut app,
            &wake,
            &mut clock,
            "present unlocks next screen from 1.14 daemon",
            |a| term_all_text(a, sid) != prev_text,
        );
    }
    let frames_after_six = term_cells_frames(&app, sid);
    assert_eq!(
        frames_after_six,
        frames_while_parked + 1,
        "FRAME_THREE..FRAME_SIX must arrive as exactly ONE coalesced CELLS frame from 1.14 daemon"
    );

    // Cycle 2: Repeat without presenting FRAME_SIX -> park on BURST_B1, then 4 more bursts
    // stay held with ZERO extra wire CELLS frames, and present unlocks all 4 in ONE coalesced
    // CELLS frame!
    client
        .input(driver_sub.handle, b"BURST_B1\r\n")
        .expect("write BURST_B1");
    wait_daemon_capture_contains(&client, "t1", "BURST_B1");
    let park2_deadline = Instant::now() + WAIT;
    while Instant::now() < park2_deadline && !term_waiting(&app, sid) {
        std::thread::yield_now();
    }
    assert!(
        term_waiting(&app, sid),
        "session must stay parked while FRAME_SIX is unpresented"
    );
    let frames_parked_2 = term_cells_frames(&app, sid);
    assert!(
        !term_all_text(&app, sid).contains("BURST_B1"),
        "Stage must keep showing FRAME_SIX until presented"
    );

    let grants_before_burst_2 = term_grants(&app, sid);
    for marker in ["BURST_B2", "BURST_B3", "BURST_B4", "BURST_B5"] {
        client
            .input(driver_sub.handle, format!("{marker}\r\n").as_bytes())
            .expect("write cycle-2 marker");
        wait_daemon_capture_contains(&client, "t1", marker);
    }
    clock += Duration::from_millis(1);
    let _ = app.tick_frame(clock);
    assert!(!term_all_text(&app, sid).contains("BURST_B5"));
    assert_eq!(
        term_grants(&app, sid),
        grants_before_burst_2,
        "ZERO wire grants in cycle 2 while waiting_for_frame()"
    );
    assert_eq!(
        term_cells_frames(&app, sid),
        frames_parked_2,
        "ZERO wire CELLS frames in cycle 2 across 4 bursts while waiting_for_frame()"
    );

    let mut presents_2 = 0u32;
    while !term_all_text(&app, sid).contains("BURST_B5") {
        assert!(
            presents_2 < 2,
            "at most 2 presents must unlock BURST_B5 from 1.14 daemon"
        );
        app.present_output_for_test(out_a);
        presents_2 += 1;
        let prev_text = term_all_text(&app, sid);
        tick_until(
            &mut app,
            &wake,
            &mut clock,
            "present unlocks cycle-2 screen from 1.14 daemon",
            |a| term_all_text(a, sid) != prev_text,
        );
    }
    assert_eq!(
        term_cells_frames(&app, sid),
        frames_parked_2 + 1,
        "BURST_B2..BURST_B5 must coalesce into exactly ONE CELLS frame from 1.14 daemon"
    );

    drop(app);
    drop(client);
    drop(daemon);
}

#[test]
fn animated_pane_staging_keeps_frame_credit_pacing_flowing_and_flushes_on_settle() {
    let scratch = ShortScratch::new("a2-pace");
    let dir = private_dir("a2-pace");
    let wake = Arc::new(WakeSignal::default());
    let mut app = test_app_with_pace(&dir.0, wake.waker(), PublishPace::Frames);
    // Animations ON so fullscreen toggle eases slab size via WindowAnimator!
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
    let pending = MockTermd114::start(sock.clone(), &["t1"]);
    let group = Target::Socket(sock);
    app.terms.local = group.clone();
    app.terms.dir.watch(&group);

    let (win_a, sid_a) =
        open_mock_terminal_on(&mut app, &group, ws_a, "t1", SplitPlacement::Default, true);
    // Open a second sibling so win_a is half-width tiled before fullscreening.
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
    // Present initial frame so session starts with full room/credit.
    app.present_output_for_test(out_a);

    // Toggle fullscreen at t = 0: slab target jumps to full 1600x1000 while animator eases.
    app.wm.dispatch(WmAction::ToggleFullscreen);
    app.drain_wm_effects();
    let (fs_cols, fs_rows) = match app.providers.get(&sid_a) {
        Some(HostProvider::Terminal(t)) => t.desired_cells(),
        _ => panic!("missing terminal"),
    };
    assert_ne!((fs_cols, fs_rows), (80, 24));
    assert!(app.animator.is_window_size_easing(&app.wm.windows[&win_a]));

    // Mid-animation frame 1: daemon delivers pre-resized FULL(fs_cols, fs_rows) -> MUST stage
    // (displayed screen keeps "tiled-old" 80x24!) while presenting the animation frame grants
    // `frame_presented()` so `term-session` receives credit for the follow-up SIGWINCH redraw!
    mock.send_cells_sized_row0(h, fs_cols, fs_rows, true, "sigwinch-1");
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "stage sigwinch-1",
        |a| matches!(a.providers.get(&sid_a), Some(HostProvider::Terminal(t)) if t.has_staged_screen()),
    );
    assert_eq!(
        term_row0(&app, sid_a),
        "tiled-old",
        "pre-resized screen must stay staged while slab is size-easing"
    );
    let pre_fs = app.prepare_base_windows(out_a);
    assert!(
        !pre_fs.iter().find(|p| p.id == win_a).unwrap().fullscreen,
        "fullscreen titlebar must stay synced until settle"
    );

    // Presenting the easing frame grants frame_presented() -> wire CREDIT unblocks sigwinch-2!
    let grants_before = term_grants(&app, sid_a);
    app.present_output_for_test(out_a);
    let pubs_before = term_publishes(&app, sid_a);
    mock.send_cells_sized_row0(h, fs_cols, fs_rows, false, "sigwinch-final");
    wait_publishes_at_least(&app, sid_a, pubs_before + 1, "sigwinch-final published");
    clock += Duration::from_millis(16);
    let _ = app.tick_frame(clock);
    assert!(
        term_grants(&app, sid_a) > grants_before,
        "animation frame presents must keep granting frame_presented() while staging"
    );
    assert_eq!(
        term_row0(&app, sid_a),
        "tiled-old",
        "still easing: displayed grid stays steady on old screen"
    );

    // Step animation frames until is_size_easing flips false -> on THAT EXACT tick,
    // "sigwinch-final" swaps onto display with ZERO post-settle delay and fullscreen flips true!
    let mut settled_at = None;
    for step in 0..120 {
        clock += Duration::from_millis(16);
        let _ = app.tick_frame(clock);
        if !app.animator.is_size_easing(win_a) {
            settled_at = Some(step);
            assert_eq!(
                term_row0(&app, sid_a),
                "sigwinch-final",
                "final staged TUI redraw must display on the exact settle tick with 0ms post-settle lag"
            );
            let scr = app.providers[&sid_a].as_provider().cell_screen().unwrap();
            assert_eq!((scr.cols, scr.rows), (fs_cols, fs_rows));
            let post_fs = app.prepare_base_windows(out_a);
            assert!(post_fs.iter().find(|p| p.id == win_a).unwrap().fullscreen);
            assert!(app.screens.needs_redraw(out_a));
            break;
        }
        assert_eq!(term_row0(&app, sid_a), "tiled-old");
        app.present_output_for_test(out_a);
    }
    assert!(settled_at.is_some(), "fullscreen animation must settle");
}
