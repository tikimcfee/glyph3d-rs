//! Deterministic, zero-sleep tests for Stage S2 frame-credit grant wiring:
//! - `PublishPace::Frames` for live `StageApp`, `PublishPace::Taken` for headless `test_app`.
//! - Per-prepared grant in `render_output` / `finish_presented_output` (only terminals drawn
//!   on the presented output receive `frame_presented()`).
//! - Shown-but-no-present grant (mode-only `EVENT state`, frozen `"Closing."` view) without
//!   prematurely granting while a prior screen awaits present, and never granting for hidden or
//!   occluded terminals.
//! - Hidden / occluded / `0x0` terminals hold at 0 Hz, then draw stale-then-fresh on reveal.
//! - Capture (`capture_output_png`) counts as a presented frame ONLY for terminals it drew.
//! - Bounded acquire `Timeout` retry (1 retry when renderable, stops on persistent timeout,
//!   never retries when occluded or `0x0`).
//! - Live `g3d-termd` 1.14 end-to-end credit pacing through `StageApp` -> `TerminalProvider`.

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
use super::render::{AcquireOutcome, AcquireRecovery};
use super::*;
use crate::launcher::AppLauncher;
use crate::StageOptions;

const WAIT: Duration = Duration::from_secs(10);

struct ShortScratch(PathBuf);

impl ShortScratch {
    fn new(tag: &str) -> Self {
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

    fn sock(&self) -> PathBuf {
        self.0.join("termd.sock")
    }
}

impl Drop for ShortScratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct WakeSignal {
    seq: Mutex<u64>,
    cv: Condvar,
}

impl WakeSignal {
    fn seq(&self) -> u64 {
        *self.seq.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn waker(self: &Arc<Self>) -> Arc<dyn Fn() + Send + Sync> {
        let w = Arc::clone(self);
        Arc::new(move || {
            *w.seq.lock().unwrap_or_else(|e| e.into_inner()) += 1;
            w.cv.notify_all();
        })
    }

    fn wait_until(&self, limit: Duration, mut pred: impl FnMut() -> bool) -> bool {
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
/// `EVENT state`, `EVENT bell`, `CELLS` frames, and recording every `CREDIT` / `INPUT` frame.
struct MockTermd114 {
    writer: Arc<Mutex<UnixStream>>,
    sent: mpsc::Receiver<ClientFrame>,
    next_frame_id: HashMap<u32, u64>,
    next_state_ver: HashMap<u32, u64>,
    marker: u8,
}

struct MockPending {
    writer_rx: mpsc::Receiver<Arc<Mutex<UnixStream>>>,
    sent_rx: mpsc::Receiver<ClientFrame>,
}

impl MockPending {
    fn connected(self) -> MockTermd114 {
        let writer = self
            .writer_rx
            .recv_timeout(WAIT)
            .expect("Stage connects to mock 1.14 termd");
        MockTermd114 {
            writer,
            sent: self.sent_rx,
            next_frame_id: HashMap::new(),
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
        let listener = UnixListener::bind(&sock).expect("bind mock 1.14 socket");
        let ids: Vec<String> = term_ids.iter().map(|s| (*s).to_owned()).collect();
        let (writer_tx, writer_rx) = mpsc::channel();
        let (sent_tx, sent_rx) = mpsc::channel();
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
                                            "cols": 80,
                                            "rows": 24,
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
                                    "role": "attach",
                                    "seq": 0,
                                    "cols": 80,
                                    "rows": 24,
                                    "generation": 1,
                                    "created_at": 5,
                                })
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
        MockPending { writer_rx, sent_rx }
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
        let ver = self.next_state_ver.entry(handle).or_insert(0);
        *ver += 1;
        let ev = serde_json::json!({
            "ev": "state",
            "ver": *ver,
            "generation": 1,
            "created_at": 5,
            "cols": 80,
            "rows": 24,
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
                "role": "attach",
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
        let frame = CellsFrame {
            header: CellsHeader {
                seq: frame_id,
                frame_id,
                cols: 80,
                rows: 24,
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

    fn expect_credit_for(&self, handle: u32) {
        let got = self
            .sent
            .recv_timeout(WAIT)
            .expect("expected CREDIT from Stage");
        assert_eq!(got, ClientFrame::Credit(handle, Some(1)));
    }
}

fn term_row0(app: &StageApp, sid: SurfaceId) -> String {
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

fn term_handle(app: &StageApp, sid: SurfaceId) -> u32 {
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

fn tick_until(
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

fn open_mock_terminal_on(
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
    assert_eq!(mock.credits_before_marker(&app, sid_a), Vec::<u32>::new());

    // Present ONLY Output A -> ONLY `term_a` unlocks "s2" and later receives CREDIT!
    let drawn_a = app.present_output_for_test(out_a).expect("Output A drawn");
    assert_eq!(drawn_a, vec![win_a]);
    tick_until(&mut app, &wake, &mut clock, "term_a shows s2", |a| {
        term_row0(a, sid_a) == "s2"
    });
    // Output B, inactive tab, and inactive workspace remain untouched and parked.
    assert_eq!(term_row0(&app, sid_b), "s1");
    assert_eq!(term_row0(&app, sid_tab), "s1");
    assert_eq!(term_row0(&app, sid_ws2), "s1");
    assert!(term_waiting(&app, sid_b));
    assert!(term_waiting(&app, sid_tab));
    assert!(term_waiting(&app, sid_ws2));

    // Present Output A again to show "s2" -> wire CREDIT goes ONLY to `ha`!
    app.present_output_for_test(out_a);
    mock.expect_credit_for(ha);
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
    assert_eq!(term_row0(&app, sid_tab), "s1");
    assert_eq!(term_row0(&app, sid_ws2), "s1");
    assert!(term_waiting(&app, sid_tab));
    assert!(term_waiting(&app, sid_ws2));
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

    // Case A: Mode-only `EVENT state` (bracketed_paste: true) while `room == FREE` on shown
    // terminal: `term-session`'s `finish_cells_screen` spends `room`, while `ping_pong_sync_screen`
    // keeps `screen.generation` unchanged so `TerminalProvider::poll` emits NO Commit and NO redraw.
    // `grant_shown_terminals_without_present` must grant `frame_presented()` immediately so the
    // very next screen ("s2") is NOT stalled!
    mock.send_state(hs, true);
    tick_until(&mut app, &wake, &mut clock, "mode flip taken", |a| {
        matches!(a.providers.get(&sid_s), Some(HostProvider::Terminal(t)) if t
            .live_modes_for_test()
            .is_some_and(|m| m.bracketed_paste))
    });
    assert!(
        !app.screens.needs_redraw(out_a),
        "mode-only EVENT state must not mark Output A dirty"
    );
    assert!(
        !term_waiting(&app, sid_s),
        "shown-but-no-present grant must return room immediately after mode-only EVENT state"
    );
    // Run one more wake-driven tick after mode flip settles, then send "s2": WITHOUT the
    // shown-no-present grant, "s2" would park at `waiting_for_frame() == true` forever!
    mock.send_cells_row0(hs, "s2");
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "s2 must not stall after mode-only EVENT state",
        |a| term_row0(a, sid_s) == "s2",
    );
    assert!(app.screens.needs_redraw(out_a));

    // Case C: While "s2" is pending present (`needs_redraw(out_a) == true`), "s3" arrives and
    // parks. A bell + mode flip arrives BEFORE Output A presents "s2": Stage MUST NOT prematurely
    // grant `frame_presented()` while Output A still owes a present for "s2"!
    // Drain any `WaitUntil` credit from "s2" (arriving with room == FREE inside the post-attach
    // resize hold) so we verify zero credits are emitted once room is SPENT.
    let _ = mock.credits_before_marker(&app, sid_s);
    send_frame_that_waits(&mut mock, &app, sid_s, "s3");
    mock.send_bell(hs);
    mock.send_state(hs, false);
    clock += Duration::from_millis(1);
    let _ = app.tick_frame(clock);
    assert!(
        app.screens.needs_redraw(out_a),
        "Output A still awaits present for s2"
    );
    assert_eq!(
        term_row0(&app, sid_s),
        "s2",
        "bell/mode while present is pending must NOT prematurely release s3"
    );
    assert!(term_waiting(&app, sid_s));
    assert_eq!(
        mock.credits_before_marker(&app, sid_s),
        Vec::<u32>::new(),
        "bell/mode while present is pending must not grant wire CREDIT"
    );

    // Presenting Output A now draws "s2" and unlocks "s3".
    app.present_output_for_test(out_a);
    tick_until(&mut app, &wake, &mut clock, "s3 after present", |a| {
        term_row0(a, sid_s) == "s3"
    });
    app.present_output_for_test(out_a);
    let credits_after_s3 = mock.credits_before_marker(&app, sid_s);
    assert!(
        credits_after_s3.contains(&hs) && !credits_after_s3.contains(&hh),
        "present of Output A must grant CREDIT only to shown terminal {hs}, got {credits_after_s3:?}"
    );

    // Case B: Frozen `"Closing."` view on a shown terminal takes a screen update without
    // committing (`kept == true`): `grant_shown_terminals_without_present` grants immediately so
    // the session never stalls (and refusing the kill restores the live screen cleanly).
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_s) {
        t.set_closing(true);
    }
    tick_until(&mut app, &wake, &mut clock, "Closing. overlay", |a| {
        term_all_text(a, sid_s).contains("Closing.")
    });
    app.present_output_for_test(out_a);
    assert!(!app.screens.needs_redraw(out_a));
    mock.send_cells_row0(hs, "while-closing");
    // Session took "while-closing" while `kept == true`; no redraw was scheduled, yet wire
    // CREDIT must arrive immediately via the shown-no-present grant!
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "while-closing drained by worker",
        |a| term_cells_frames(a, sid_s) >= 4,
    );
    assert!(
        !app.screens.needs_redraw(out_a),
        "kept Closing. view emits no new Commit"
    );
    let credits_closing = mock.credits_before_marker(&app, sid_s);
    assert!(
        credits_closing.contains(&hs) && !credits_closing.contains(&hh),
        "shown frozen Closing. view must grant CREDIT to {hs} (never {hh}), got {credits_closing:?}"
    );
    assert!(!term_waiting(&app, sid_s));

    // Case D: Hidden terminal receiving a mode-only `EVENT state` must NOT receive a grant!
    send_frame_that_waits(&mut mock, &app, sid_h, "h2");
    mock.send_state(hh, true);
    clock += Duration::from_millis(1);
    let _ = app.tick_frame(clock);
    assert_eq!(term_row0(&app, sid_h), "h1");
    assert!(term_waiting(&app, sid_h));
    assert_eq!(mock.credits_before_marker(&app, sid_h), Vec::<u32>::new());
}

#[test]
fn shown_terminal_aba_state_roundtrip_grants_and_does_not_deadlock() {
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
    // Clear label so program title drives `meta.title` (matching normal interactive shells).
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_s) {
        let _ = t.set_label("");
    }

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

    // Initial state A: `bracketed_paste: true`, `title: "zsh"`, screen "s1".
    mock.send_state_with_title(hs, true, "zsh");
    mock.send_cells_row0(hs, "s1");
    tick_until(&mut app, &wake, &mut clock, "initial s1 + state A", |a| {
        term_row0(a, sid_s) == "s1"
            && a.providers[&sid_s]
                .as_provider()
                .cell_screen()
                .is_some_and(|s| s.title == "zsh")
            && matches!(
                a.providers.get(&sid_s),
                Some(HostProvider::Terminal(t))
                    if t.live_modes_for_test().is_some_and(|m| m.bracketed_paste)
            )
    });
    // Present once so `room == FREE` and `needs_redraw(out_a) == false`.
    app.present_output_for_test(out_a);
    let _ = mock.credits_before_marker(&app, sid_s);
    clock += Duration::from_millis(1);
    let _ = app.tick_frame(clock);
    assert!(!app.screens.needs_redraw(out_a));
    assert!(!term_waiting(&app, sid_s));

    let run_aba_roundtrip = |mock: &mut MockTermd114,
                             app: &StageApp,
                             b_paste: bool,
                             b_title: &str,
                             a_paste: bool,
                             a_title: &str,
                             tag: &str| {
        let pubs0 = term_publishes(app, sid_s);
        let wake0 = wake.seq();
        // Event 1 (A -> B): `finish_cells_screen` sees change, stores `room = SPENT`, publishes,
        // sets `has_news = true`, and invokes wake.
        mock.send_state_with_title(hs, b_paste, b_title);
        assert!(
            wake.wait_until(WAIT, || wake.seq() > wake0
                && term_publishes(app, sid_s) > pubs0),
            "timed out waiting for {tag} Event 1 (A -> B) publish"
        );
        // Event 2 (B -> A) before `tick_frame()`: `!dirty_screen` returns `PublishNow`, reverts
        // `slot.screen` & `slot.meta` back to A while keeping `room == SPENT` and bumping
        // `meta_gen` + `publishes`.
        let pubs1 = term_publishes(app, sid_s);
        mock.send_state_with_title(hs, a_paste, a_title);
        wait_publishes_at_least(app, sid_s, pubs1 + 1, &format!("{tag} Event 2 (B -> A)"));
    };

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
                "{tag}: A -> B -> A state roundtrip must not leave room SPENT and stall next CELLS frame (waiting={}, row0={:?})",
                term_waiting(app, sid_s),
                term_row0(app, sid_s),
            );
        assert!(
            !term_waiting(app, sid_s),
            "{tag}: terminal must not park waiting_for_frame after A -> B -> A roundtrip"
        );
        tick_until(app, &wake, clock, &format!("{tag} delivers {text}"), |a| {
            term_row0(a, sid_s) == text
        });
        assert!(app.screens.needs_redraw(out_a));
    };

    // Case 1: Mode A -> B -> A roundtrip (`bracketed_paste: true -> false -> true`) before
    // `tick_frame()` leaves gen/screen_id/modes/fill_delta unchanged; `poll()` sees `pumped ==
    // true`, grants `frame_presented()`, and the next real CELLS frame delivers without stalling.
    let (gen0, id0, modes0, frames0, waits0) = {
        let scr = app.providers[&sid_s]
            .as_provider()
            .cell_screen()
            .expect("screen");
        let modes = match app.providers.get(&sid_s) {
            Some(HostProvider::Terminal(t)) => t.live_modes_for_test(),
            _ => None,
        };
        (
            scr.generation,
            scr.screen_id,
            modes,
            term_cells_frames(&app, sid_s),
            term_room_waits(&app, sid_s),
        )
    };
    run_aba_roundtrip(&mut mock, &app, false, "zsh", true, "zsh", "mode-aba");
    clock += Duration::from_millis(1);
    let _ = app.tick_frame(clock);
    {
        let scr = app.providers[&sid_s]
            .as_provider()
            .cell_screen()
            .expect("screen");
        assert_eq!(scr.generation, gen0, "mode A->B->A keeps screen generation");
        assert_eq!(scr.screen_id, id0, "mode A->B->A keeps screen_id");
        let modes = match app.providers.get(&sid_s) {
            Some(HostProvider::Terminal(t)) => t.live_modes_for_test(),
            _ => None,
        };
        assert_eq!(modes, modes0, "mode A->B->A keeps modes unchanged");
        assert_eq!(
            term_cells_frames(&app, sid_s),
            frames0,
            "mode A->B->A involves no CELLS frame (fill_delta == None)"
        );
        assert!(
            !app.screens.needs_redraw(out_a),
            "mode A->B->A must not mark Output A dirty"
        );
    }
    assert_cells_not_stalled(
        &mut mock,
        &mut app,
        &mut clock,
        waits0,
        "after-mode-aba",
        "mode-aba",
    );

    // Present to return to `room == FREE`, `needs_redraw == false`.
    app.present_output_for_test(out_a);
    let _ = mock.credits_before_marker(&app, sid_s);
    clock += Duration::from_millis(1);
    let _ = app.tick_frame(clock);
    assert!(!app.screens.needs_redraw(out_a));
    assert!(!term_waiting(&app, sid_s));

    // Case 2: Title A -> B -> A roundtrip (`"zsh" -> "ls" -> "zsh"`) before `tick_frame()`.
    let (gen1, id1, modes1, frames1, waits1) = {
        let scr = app.providers[&sid_s]
            .as_provider()
            .cell_screen()
            .expect("screen");
        let modes = match app.providers.get(&sid_s) {
            Some(HostProvider::Terminal(t)) => t.live_modes_for_test(),
            _ => None,
        };
        (
            scr.generation,
            scr.screen_id,
            modes,
            term_cells_frames(&app, sid_s),
            term_room_waits(&app, sid_s),
        )
    };
    run_aba_roundtrip(&mut mock, &app, true, "ls", true, "zsh", "title-aba");
    clock += Duration::from_millis(1);
    let _ = app.tick_frame(clock);
    {
        let scr = app.providers[&sid_s]
            .as_provider()
            .cell_screen()
            .expect("screen");
        assert_eq!(
            scr.generation, gen1,
            "title A->B->A keeps screen generation"
        );
        assert_eq!(scr.screen_id, id1, "title A->B->A keeps screen_id");
        assert_eq!(scr.title, "zsh", "title A->B->A returns to zsh");
        let modes = match app.providers.get(&sid_s) {
            Some(HostProvider::Terminal(t)) => t.live_modes_for_test(),
            _ => None,
        };
        assert_eq!(modes, modes1, "title A->B->A keeps modes unchanged");
        assert_eq!(
            term_cells_frames(&app, sid_s),
            frames1,
            "title A->B->A involves no CELLS frame (fill_delta == None)"
        );
        assert!(
            !app.screens.needs_redraw(out_a),
            "title A->B->A must not mark Output A dirty"
        );
    }
    assert_cells_not_stalled(
        &mut mock,
        &mut app,
        &mut clock,
        waits1,
        "after-title-aba",
        "title-aba",
    );

    // Case 3: Direct `poll_providers_with_news` check confirming `poll()` reports
    // `took_session_news == true` (from `pumped == true`) despite unchanged gen/screen_id/modes/
    // fill_delta and zero damage.
    app.present_output_for_test(out_a);
    let _ = mock.credits_before_marker(&app, sid_s);
    clock += Duration::from_millis(1);
    let _ = app.tick_frame(clock);
    assert!(!app.screens.needs_redraw(out_a));
    let (gen2, id2, modes2, frames2, waits2) = {
        let scr = app.providers[&sid_s]
            .as_provider()
            .cell_screen()
            .expect("screen");
        let modes = match app.providers.get(&sid_s) {
            Some(HostProvider::Terminal(t)) => t.live_modes_for_test(),
            _ => None,
        };
        (
            scr.generation,
            scr.screen_id,
            modes,
            term_cells_frames(&app, sid_s),
            term_room_waits(&app, sid_s),
        )
    };
    run_aba_roundtrip(
        &mut mock,
        &app,
        false,
        "zsh",
        true,
        "zsh",
        "direct-poll-aba",
    );
    let (damaged, polled_news) = app.poll_providers_with_news(0.0);
    assert!(!damaged, "A->B->A roundtrip must emit no damage");
    {
        let scr = app.providers[&sid_s]
            .as_provider()
            .cell_screen()
            .expect("screen");
        assert_eq!(scr.generation, gen2);
        assert_eq!(scr.screen_id, id2);
        let modes = match app.providers.get(&sid_s) {
            Some(HostProvider::Terminal(t)) => t.live_modes_for_test(),
            _ => None,
        };
        assert_eq!(modes, modes2);
        assert_eq!(term_cells_frames(&app, sid_s), frames2);
    }
    assert_eq!(
        polled_news,
        vec![sid_s],
        "poll() must report took_session_news = true whenever session.pump() returns true"
    );
    app.grant_shown_terminals_without_present(&polled_news);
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
    assert_eq!(term_row0(&app, sid_b), "c1");
    assert_eq!(term_row0(&app, sid_h), "c1");
    assert!(term_waiting(&app, sid_b));
    assert!(term_waiting(&app, sid_h));

    // A second capture of Output A shows "c2" and grants wire CREDIT ONLY to `ha`.
    let shot2 = dir.0.join("out-a-2.png");
    app.capture_output_png_with_gpu(&gpu, Some(out_a), shot2.to_str().unwrap())
        .expect("second capture succeeds");
    mock.expect_credit_for(ha);
    assert_eq!(
        mock.credits_before_marker(&app, sid_b),
        Vec::<u32>::new(),
        "capturing Output A must never grant CREDIT to Output B or hidden workspaces"
    );
}

#[test]
fn acquire_timeout_retries_once_without_stalling_shown_terminal_and_stops_on_persistent_timeout() {
    let scratch = ShortScratch::new("timeout");
    let dir = private_dir("timeout");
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
    mock.send_cells_row0(h, "s1");
    tick_until(&mut app, &wake, &mut clock, "s1", |a| {
        term_row0(a, sid) == "s1"
    });
    send_frame_that_waits(&mut mock, &app, sid, "s2");

    // 1. Transient 1st `Timeout` on renderable output schedules ONE bounded retry redraw without
    //    prematurely granting `frame_presented()`.
    let req0 = app.screens.redraw_requests(out_a);
    let first = app.handle_surface_acquire_failure(out_a, AcquireOutcome::Timeout);
    assert_eq!(
        first,
        AcquireRecovery {
            reconfigure: false,
            request_redraw: true,
        }
    );
    assert!(app.screens.needs_redraw(out_a));
    assert_eq!(app.screens.redraw_requests(out_a), req0 + 1);
    assert!(
        term_waiting(&app, sid),
        "transient Timeout retry must wait for the retry present before granting"
    );

    // 2. Retry present succeeds -> delivers s1, resets consecutive timeout counter, unlocks s2!
    app.present_output_for_test(out_a);
    assert_eq!(
        app.screens
            .draw_state_mut(out_a)
            .unwrap()
            .consecutive_acquire_timeouts,
        0
    );
    tick_until(&mut app, &wake, &mut clock, "s2 after retry present", |a| {
        term_row0(a, sid) == "s2"
    });

    // 3. Persistent consecutive Timeouts: 1st retries once, 2nd clears needs_redraw and stops
    //    spinning so `defer_paced_anim` is never poisoned.
    let retry1 = app.handle_surface_acquire_failure(out_a, AcquireOutcome::Timeout);
    assert_eq!(
        retry1,
        AcquireRecovery {
            reconfigure: false,
            request_redraw: true,
        }
    );
    let req_after_1 = app.screens.redraw_requests(out_a);
    let retry2 = app.handle_surface_acquire_failure(out_a, AcquireOutcome::Timeout);
    assert_eq!(
        retry2,
        AcquireRecovery {
            reconfigure: false,
            request_redraw: false,
        }
    );
    assert!(!app.screens.needs_redraw(out_a));
    assert_eq!(app.screens.redraw_requests(out_a), req_after_1);

    // 4. Timeout while occluded or 0x0 never retries.
    app.on_output_occluded(out_a, false);
    app.on_output_occluded(out_a, true);
    assert_eq!(
        app.handle_surface_acquire_failure(out_a, AcquireOutcome::Timeout),
        AcquireRecovery {
            reconfigure: false,
            request_redraw: false,
        }
    );
    app.on_output_occluded(out_a, false);
    app.screens.set_test_inner_size(out_a, (0, 0));
    assert_eq!(
        app.handle_surface_acquire_failure(out_a, AcquireOutcome::Timeout),
        AcquireRecovery {
            reconfigure: false,
            request_redraw: false,
        }
    );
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
