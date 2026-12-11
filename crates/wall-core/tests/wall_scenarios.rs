//! End-to-end scenario tests driving `wall_core::wall::Wall` through its plain-data
//! input methods against a fake daemon/window backend that applies `WallEffect`s.
//!
//! Follows the non-pixel scenarios of the JS gate (`tools/wall-e2e.mjs`) plus the
//! full interaction contract for groups, splits, fullscreen, text selection, program
//! mouse reporting, and restart persistence through `WallStore`.

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};

use term_cells::{Modes, MouseTracking as TermMouseTracking, Screen};
use wall_core::bus::{AgentRecord, AgentsSnapshot};
use wall_core::config::GroupLayout;
use wall_core::dock::DockSide;
use wall_core::fullscreen::BACKDROP_OPACITY;
use wall_core::geom::{Point, Rect};
use wall_core::input::{Button, KeyEvent, Mods, Platform};
use wall_core::keymap::{KeyDecision, TerminalKey};
use wall_core::layout::{union_rect, ResizeCursor, FULLSCREEN_Z};
use wall_core::links::{HoveredLink, LinkKind, ScreenView};
use wall_core::menu::Verdict;
use wall_core::model::{CellGeometry, WallEffect};
use wall_core::names::MAP_LABEL_PAD_X_PX;
use wall_core::pointer::{
    Buttons, CursorIcon, GestureKind, MouseAction, PointerEvent, ProgramMouseButton,
    TerminalMouseEvent, WheelEvent,
};
use wall_core::scroll::DeltaMode;
use wall_core::selection::screen_from_lines;
use wall_core::sidebar::AgentStatus;
use wall_core::snap::{snap_step, snap_to, GridSpec};
use wall_core::status::{NoticeKind, StatusTone};
use wall_core::store::{FullscreenMode, Storage, WallStore};
use wall_core::wall::{
    CharWidths, ScreenFillDelta, ScreenLookup, TerminalAppeared, Wall, WallFrame, WallOptions,
};

const MODS_NONE: Mods = Mods {
    shift: false,
    ctrl: false,
    alt: false,
    meta: false,
};
const MODS_SHIFT: Mods = Mods {
    shift: true,
    ..MODS_NONE
};
const MODS_CTRL: Mods = Mods {
    ctrl: true,
    ..MODS_NONE
};
/// The combo that, held as a group's header is let go, nests it (`⌃⌥`).
const MODS_NEST: Mods = Mods {
    ctrl: true,
    alt: true,
    ..MODS_NONE
};
const MODS_META: Mods = Mods {
    meta: true,
    ..MODS_NONE
};
const MODS_META_SHIFT: Mods = Mods {
    meta: true,
    shift: true,
    ..MODS_NONE
};

/// Shared in-memory [`Storage`] so restart tests can drop a [`Wall`] and build a
/// fresh one over the exact JSON persisted by the first instance.
#[derive(Clone, Default)]
struct SharedStorage(Arc<Mutex<HashMap<String, Vec<u8>>>>);

impl Storage for SharedStorage {
    fn load(&self, scope: &str) -> io::Result<Option<Vec<u8>>> {
        Ok(self.0.lock().expect("storage lock").get(scope).cloned())
    }

    fn save(&self, scope: &str, bytes: &[u8]) -> io::Result<()> {
        self.0
            .lock()
            .expect("storage lock")
            .insert(scope.to_owned(), bytes.to_vec());
        Ok(())
    }
}

/// Fake daemon + window + OS clipboard harness applying every `WallEffect` back
/// into `Wall`.
struct Harness {
    wall: Wall,
    screens: HashMap<String, Screen>,
    next_id: usize,
    now_ms: f64,
    clipboard: String,
    keys_sent: Vec<(String, TerminalKey)>,
    pasted: Vec<(String, String)>,
    mouse_events: Vec<(String, TerminalMouseEvent)>,
    scrolls: Vec<(String, i32)>,
    scroll_lives: Vec<String>,
    resizes: Vec<(String, u32, u32)>,
    kills: Vec<String>,
    cursors: Vec<CursorIcon>,
    knobs_changed: Vec<String>,
    opened_urls: Vec<String>,
    mode_switches: Vec<(wall_core::run_mode::ModeSwitch, String)>,
}

impl Harness {
    fn new() -> Self {
        Self::with_platform(Platform::Mac)
    }

    fn with_platform(platform: Platform) -> Self {
        let opts = WallOptions {
            platform,
            geometry: CellGeometry {
                stride: Point::new(0.6, 1.2),
                padding: Point::new(0.4, 0.4),
                scale_z: 1.0,
            },
            ..Default::default()
        };
        let mut h = Self::with_storage(SharedStorage::default(), "test", opts);
        // The scenarios here are the free canvas's: a terminal lands where it was
        // asked for and stays where it is dragged. The strips' own scenarios
        // (`strips_*`) turn the rows back on.
        h.run_ok("wall.config strips false");
        h
    }

    fn with_storage(storage: SharedStorage, scope: &str, opts: WallOptions) -> Self {
        let store = WallStore::with_storage(Box::new(storage), scope);
        Self {
            wall: Wall::new(store, opts),
            screens: HashMap::new(),
            next_id: 1,
            now_ms: 1_000.0,
            clipboard: String::new(),
            keys_sent: Vec::new(),
            pasted: Vec::new(),
            mouse_events: Vec::new(),
            scrolls: Vec::new(),
            scroll_lives: Vec::new(),
            resizes: Vec::new(),
            kills: Vec::new(),
            cursors: Vec::new(),
            knobs_changed: Vec::new(),
            opened_urls: Vec::new(),
            mode_switches: Vec::new(),
        }
    }

    /// Apply every pending `WallEffect` to the fake backend until the outbox settles.
    fn pump(&mut self) {
        for _ in 0..16 {
            let effects = self.wall.drain_effects();
            if effects.is_empty() {
                break;
            }
            for eff in effects {
                match eff {
                    WallEffect::SpawnTerminal {
                        request,
                        cols,
                        rows,
                        ..
                    } => {
                        let id = format!("t{}", self.next_id);
                        self.next_id += 1;
                        self.screens
                            .insert(id.clone(), Screen::new(cols as u16, rows as u16));
                        self.wall.terminal_appeared(
                            TerminalAppeared::new(id, cols, rows).answering(request),
                        );
                    }
                    WallEffect::ReattachTerminal {
                        request,
                        id,
                        cols,
                        rows,
                        ..
                    } => {
                        self.screens
                            .insert(id.clone(), Screen::new(cols as u16, rows as u16));
                        self.wall.terminal_appeared(
                            TerminalAppeared::new(id, cols, rows).answering(request),
                        );
                    }
                    WallEffect::AttachTerminal { id, cols, rows, .. } => {
                        self.screens
                            .insert(id.clone(), Screen::new(cols as u16, rows as u16));
                        self.wall
                            .terminal_appeared(TerminalAppeared::new(id, cols, rows));
                    }
                    WallEffect::ResizeTerminal { id, cols, rows, .. } => {
                        self.resizes.push((id.clone(), cols, rows));
                        if let Some(screen) = self.screens.get_mut(&id) {
                            screen.resize(cols as u16, rows as u16);
                        }
                        self.wall.terminal_resized(&id, cols, rows);
                    }
                    WallEffect::KillTerminal { id } => {
                        self.kills.push(id.clone());
                        self.screens.remove(&id);
                        self.wall.terminal_ended(&id);
                    }
                    WallEffect::SendKey { id, key } => {
                        self.keys_sent.push((id, key));
                    }
                    WallEffect::PasteTerminal { id, text } => {
                        self.pasted.push((id, text));
                    }
                    WallEffect::SendMouse { id, event } => {
                        self.mouse_events.push((id, event));
                    }
                    WallEffect::ScrollTerminal { id, lines, .. } => {
                        self.scrolls.push((id, lines));
                    }
                    WallEffect::ScrollTerminalLive { id } => {
                        self.scroll_lives.push(id);
                    }
                    WallEffect::WriteClipboard { text } => {
                        self.clipboard = text;
                    }
                    WallEffect::ReadClipboard { target } => {
                        let text = self.clipboard.clone();
                        self.wall.deliver_clipboard(&target, &text);
                    }
                    WallEffect::OpenUrl { url } => {
                        self.opened_urls.push(url);
                    }
                    WallEffect::SetCursor { cursor } => {
                        self.cursors.push(cursor);
                    }
                    WallEffect::ConfigKnobChanged { key, .. } => {
                        self.knobs_changed.push(key);
                    }
                    WallEffect::SwitchMode { to, tree } => {
                        self.mode_switches.push((to, tree));
                    }
                    WallEffect::DismissTerminal { id } => {
                        self.screens.remove(&id);
                    }
                    WallEffect::RetryTerminal { .. }
                    | WallEffect::TakeTerminal { .. }
                    | WallEffect::ReleaseTerminal { .. }
                    | WallEffect::SetViewport { .. }
                    | WallEffect::RefreshTerminal { .. }
                    | WallEffect::SpawnAgent { .. }
                    | WallEffect::Redraw => {}
                }
            }
        }
    }

    fn run_ok(&mut self, cmd: &str) {
        let reply = self.wall.run(cmd);
        assert!(!reply.is_err(), "{cmd:?} failed: {}", reply.text);
        self.pump();
    }

    /// [`Self::run_ok`] as the person at the wall (its menus and palette).
    fn person_ok(&mut self, cmd: &str) {
        let reply = self.wall.as_person().run(cmd);
        assert!(!reply.is_err(), "{cmd:?} failed: {}", reply.text);
        self.pump();
    }

    /// Spawn one terminal via `wall.spawn`, settle its camera animation, and return its id.
    fn spawn(&mut self) -> String {
        let before = self.next_id;
        self.run_ok("wall.spawn");
        self.settle();
        format!("t{before}")
    }

    /// Step the clock in 16 ms increments until all camera/scroll/fullscreen animations finish.
    fn settle(&mut self) {
        for _ in 0..240 {
            self.now_ms += 16.0;
            let animating = self.wall.tick(0.016, self.now_ms);
            self.pump();
            if !animating {
                break;
            }
        }
    }

    fn frame(&mut self) -> WallFrame {
        self.wall.frame()
    }

    fn screen_pt(&self, world: Point) -> Point {
        self.wall.camera().to_screen(world)
    }

    fn ptr(
        &mut self,
        screen: Point,
        button: Option<Button>,
        buttons: Buttons,
        mods: Mods,
    ) -> PointerEvent {
        self.now_ms += 10.0;
        PointerEvent {
            x: screen.x,
            y: screen.y,
            button,
            buttons,
            mods,
            pointer_id: 1,
            time_ms: self.now_ms,
        }
    }

    fn click_world(&mut self, world: Point, mods: Mods) {
        let s = self.screen_pt(world);
        let down = self.ptr(s, Some(Button::Left), Buttons::LEFT, mods);
        self.wall.pointer_down(&down, &self.screens);
        let up = self.ptr(s, Some(Button::Left), Buttons::NONE, mods);
        self.wall.pointer_up(&up, &self.screens);
        self.pump();
    }

    fn drag_world_with_move_mods(
        &mut self,
        from: Point,
        to: Point,
        down_mods: Mods,
        move_mods: Mods,
    ) {
        let s0 = self.screen_pt(from);
        let s1 = self.screen_pt(to);
        let mid = Point::new((s0.x + s1.x) * 0.5, (s0.y + s1.y) * 0.5);
        let down = self.ptr(s0, Some(Button::Left), Buttons::LEFT, down_mods);
        self.wall.pointer_down(&down, &self.screens);
        let mv1 = self.ptr(mid, None, Buttons::LEFT, move_mods);
        self.wall.pointer_move(&mv1, &self.screens);
        let mv2 = self.ptr(s1, None, Buttons::LEFT, move_mods);
        self.wall.pointer_move(&mv2, &self.screens);
        let up = self.ptr(s1, Some(Button::Left), Buttons::NONE, move_mods);
        self.wall.pointer_up(&up, &self.screens);
        self.pump();
    }

    fn drag_world(&mut self, from: Point, to: Point, mods: Mods) {
        self.drag_world_with_move_mods(from, to, mods, mods);
    }

    fn key_press(&mut self, key: &str, code: &str, mods: Mods) -> KeyDecision {
        let text = if key.chars().count() == 1 && !mods.ctrl && !mods.meta && !mods.alt {
            Some(key.to_owned())
        } else {
            None
        };
        let ev = KeyEvent {
            code: code.to_owned(),
            key: key.to_owned(),
            text,
            mods,
            repeat: false,
            pressed: true,
        };
        let dec = self.wall.key(&ev, &self.screens);
        self.pump();
        dec
    }

    fn key_release(&mut self, key: &str, code: &str, mods: Mods) -> KeyDecision {
        let ev = KeyEvent {
            code: code.to_owned(),
            key: key.to_owned(),
            text: None,
            mods,
            repeat: false,
            pressed: false,
        };
        let dec = self.wall.key(&ev, &self.screens);
        self.pump();
        dec
    }

    fn set_screen_lines(&mut self, id: &str, lines: &[&str]) {
        let (cols, rows) = {
            let entry = self.wall.terminal(id).expect("terminal exists");
            (entry.cols as u16, entry.rows as usize)
        };
        let mut padded: Vec<&str> = lines.to_vec();
        padded.resize(rows, "");
        let screen = screen_from_lines(&padded, cols, &[], |_| false);
        self.screens.insert(id.to_owned(), screen);
    }

    /// World point at fractional cell coordinates `(col_f, row_f)` inside terminal `id`.
    fn cell_point(&self, id: &str, col_f: f64, row_f: f64) -> Point {
        let entry = self.wall.terminal(id).expect("terminal exists");
        let geom = self.wall.model().geometry();
        let origin = entry.cell_origin(geom);
        let sx = geom.stride.x * entry.scale;
        let sy = geom.stride.y * entry.scale;
        Point::new(origin.x + col_f * sx, origin.y - row_f * sy)
    }

    /// World center of cell `(col, row)` inside terminal `id`.
    fn cell_world(&self, id: &str, col: usize, row: usize) -> Point {
        self.cell_point(id, col as f64 + 0.5, row as f64 + 0.5)
    }

    fn grid_spec(&self) -> GridSpec {
        let cfg = self.wall.config();
        GridSpec::new(
            cfg.grid_minor,
            cfg.grid_major_every.max(1.0) as u32,
            cfg.grid_min_px,
        )
    }
}

fn rects_overlap(a: Rect, b: Rect) -> bool {
    a.min_x < b.max_x - 1e-6
        && a.max_x > b.min_x + 1e-6
        && a.min_y < b.max_y - 1e-6
        && a.max_y > b.min_y + 1e-6
}

fn rect_center(r: Rect) -> Point {
    Point::new((r.min_x + r.max_x) * 0.5, (r.min_y + r.max_y) * 0.5)
}

// ── Spine scenarios ──────────────────────────────────────────────────────────

#[test]
fn spawn_three_terminals_flow_into_place() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    let t2 = h.spawn();
    let t3 = h.spawn();

    assert_eq!(h.wall.focused_id(), Some(t3.as_str()));

    let frame = h.frame();
    assert_eq!(frame.terminals.len(), 3);
    assert_eq!(frame.title_bars.len(), 3);
    assert!(frame.paper.grid_show);
    assert!(frame.paper.levels.minor || frame.paper.levels.major);

    // Every pair of spawned terminals flows into non-overlapping rectangles.
    let rects: Vec<Rect> = [t1, t2, t3]
        .iter()
        .map(|id| h.wall.terminal_rect(id).expect("rect"))
        .collect();
    for i in 0..rects.len() {
        for j in (i + 1)..rects.len() {
            assert!(
                !rects_overlap(rects[i], rects[j]),
                "terminals {i} and {j} overlapped: {:?} vs {:?}",
                rects[i],
                rects[j]
            );
        }
    }
    // Second terminal flows to the right of the first.
    assert!(rects[1].min_x > rects[0].max_x);
}

#[test]
fn click_focuses_and_raises() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    let t2 = h.spawn();
    let t3 = h.spawn();
    assert_eq!(h.wall.focused_id(), Some(t3.as_str()));

    // Fit all so t1, t2, t3 are comfortably inside the viewport.
    h.run_ok("wall.fit");
    h.settle();

    let r1 = h.wall.terminal_rect(&t1).expect("t1 rect");
    h.click_world(rect_center(r1), MODS_NONE);

    assert_eq!(h.wall.focused_id(), Some(t1.as_str()));
    let frame = h.frame();
    let f1 = frame.terminals.iter().find(|t| t.id == t1).expect("f1");
    let f2 = frame.terminals.iter().find(|t| t.id == t2).expect("f2");
    let f3 = frame.terminals.iter().find(|t| t.id == t3).expect("f3");
    assert!(f1.focused && f1.border.focused);
    assert!(!f2.focused && !f2.border.focused);
    assert!(!f3.focused && !f3.border.focused);
    assert!(
        f1.z > f2.z && f1.z > f3.z,
        "clicked terminal should rise above siblings: z1={} z2={} z3={}",
        f1.z,
        f2.z,
        f3.z
    );
    // Terminals are returned sorted back-to-front by Z, so t1 is drawn last (on top).
    assert_eq!(
        frame.terminals.last().map(|t| t.id.as_str()),
        Some(t1.as_str())
    );
}

#[test]
fn title_bar_drag_moves_with_snapping_and_ctrl_inverts() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    h.run_ok("wall.fit");
    h.settle();

    // Ensure snap is on and inspect the snap step at current zoom.
    assert!(h.wall.config().snap);
    let zoom = h.wall.camera().zoom();
    let step = snap_step(h.grid_spec(), zoom);
    assert!(step > 0.0);

    // Drag the title bar by an intentionally off-grid vector.
    let frame0 = h.frame();
    let bar0 = frame0
        .title_bars
        .iter()
        .find(|b| b.terminal_id == t1)
        .expect("title bar");
    let drag_from = rect_center(bar0.rect);
    let raw_delta = Point::new(step * 1.37, -step * 0.63);
    h.drag_world(
        drag_from,
        Point::new(drag_from.x + raw_delta.x, drag_from.y + raw_delta.y),
        MODS_NONE,
    );

    let after_snap = h.wall.terminal(&t1).expect("t1").position;
    assert!(
        (after_snap.x - snap_to(after_snap.x, step)).abs() < 1e-6,
        "snapped x={} should lie on grid step={step}",
        after_snap.x
    );
    assert!(
        (after_snap.y - snap_to(after_snap.y, step)).abs() < 1e-6,
        "snapped y={} should lie on grid step={step}",
        after_snap.y
    );

    // Drag with Ctrl held during the drag: inverts snap, moving by exact travel off-grid
    // (on macOS Ctrl at pointer-down is secondary click, so Ctrl is held once dragging).
    let frame1 = h.frame();
    let bar1 = frame1
        .title_bars
        .iter()
        .find(|b| b.terminal_id == t1)
        .expect("title bar");
    let drag_from2 = rect_center(bar1.rect);
    let free_delta = Point::new(step * 0.37, -step * 0.29);
    h.drag_world_with_move_mods(
        drag_from2,
        Point::new(drag_from2.x + free_delta.x, drag_from2.y + free_delta.y),
        MODS_NONE,
        MODS_CTRL,
    );
    let after_ctrl = h.wall.terminal(&t1).expect("t1").position;
    assert!((after_ctrl.x - (after_snap.x + free_delta.x)).abs() < 1e-4);
    assert!((after_ctrl.y - (after_snap.y + free_delta.y)).abs() < 1e-4);
    assert!((after_ctrl.x - snap_to(after_ctrl.x, step)).abs() > 0.05 * step);

    // `wall.snap off` makes a plain drag free; `wall.snap on` snaps again.
    h.run_ok("wall.snap off");
    assert!(!h.wall.config().snap);
    let frame2 = h.frame();
    let bar2 = frame2
        .title_bars
        .iter()
        .find(|b| b.terminal_id == t1)
        .expect("title bar");
    let drag_from3 = rect_center(bar2.rect);
    h.drag_world(
        drag_from3,
        Point::new(drag_from3.x + step * 0.23, drag_from3.y),
        MODS_NONE,
    );
    let after_free = h.wall.terminal(&t1).expect("t1").position;
    assert!((after_free.x - (after_ctrl.x + step * 0.23)).abs() < 1e-4);

    h.run_ok("wall.snap on");
    assert!(h.wall.config().snap);
}

#[test]
fn border_drag_resizes_in_whole_cells_and_requests_resize() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    h.run_ok("wall.snap off");
    h.run_ok("wall.fit");
    h.settle();

    let before = h.wall.terminal_rect(&t1).expect("rect before");
    let before_cols = h.wall.terminal(&t1).expect("entry").cols;
    let before_rows = h.wall.terminal(&t1).expect("entry").rows;
    let stride = h.wall.model().geometry().stride;

    h.resizes.clear();
    // Drag right border outward by +10 cells.
    let right_mid = Point::new(before.max_x, (before.min_y + before.max_y) * 0.5);
    h.drag_world(
        right_mid,
        Point::new(right_mid.x + stride.x * 10.0, right_mid.y),
        MODS_NONE,
    );

    assert!(
        !h.resizes.is_empty(),
        "border drag must emit WallEffect::ResizeTerminal"
    );
    let after_right = h.wall.terminal(&t1).expect("entry after right drag");
    assert_eq!(after_right.cols, before_cols + 10);
    assert_eq!(after_right.rows, before_rows);
    let rect_after_right = h.wall.terminal_rect(&t1).expect("rect after right");
    // Opposite (left) edge stayed anchored.
    assert!((rect_after_right.min_x - before.min_x).abs() < 1e-6);

    // Drag bottom border downward (-Y in world) by 6 rows.
    let bottom_mid = Point::new(
        (rect_after_right.min_x + rect_after_right.max_x) * 0.5,
        rect_after_right.min_y,
    );
    h.drag_world(
        bottom_mid,
        Point::new(bottom_mid.x, bottom_mid.y - stride.y * 6.0),
        MODS_NONE,
    );
    let after_bottom = h.wall.terminal(&t1).expect("entry after bottom drag");
    assert_eq!(after_bottom.rows, before_rows + 6);
    let rect_after_bottom = h.wall.terminal_rect(&t1).expect("rect after bottom");
    // Opposite (top) edge stayed anchored.
    assert!((rect_after_bottom.max_y - rect_after_right.max_y).abs() < 1e-6);
}

#[test]
fn an_open_context_menu_holds_wheel_and_pinch_and_stays_open() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    h.run_ok("wall.fit");
    h.settle();
    let r1 = h.wall.terminal_rect(&t1).expect("t1 rect");
    let empty = h.screen_pt(Point::new(r1.min_x - 30.0, r1.max_y + 20.0));
    let scroll = |h: &mut Harness| {
        h.now_ms += 200.0;
        let time_ms = h.now_ms;
        h.wall.wheel(&WheelEvent {
            x: empty.x,
            y: empty.y,
            delta_x: 120.0,
            delta_y: 80.0,
            delta_mode: DeltaMode::Pixel,
            mods: MODS_NONE,
            time_ms,
        });
        h.pump();
    };

    // A two-finger right-click on a trackpad comes with scroll and magnify events: the
    // menu it opens keeps them, and the view stays where it was.
    assert_eq!(
        h.wall.context_menu(empty.x, empty.y, MODS_NONE).verdict,
        Verdict::Ours
    );
    let pose = h.wall.camera().pose();
    scroll(&mut h);
    h.wall.pinch(empty.x, empty.y, 1.5);
    h.pump();
    assert!(
        h.wall.menu().is_some(),
        "the menu stays open through wheel and pinch"
    );
    assert_eq!(
        h.wall.camera().pose(),
        pose,
        "an open menu keeps the view still"
    );

    // Closed, the same wheel pans again.
    h.run_ok("wall.menu close");
    h.now_ms += 400.0;
    scroll(&mut h);
    assert_ne!(
        h.wall.camera().pose(),
        pose,
        "with the menu closed the wheel pans"
    );
}

#[test]
fn wheel_pans_zooms_with_zoom_key_and_scrolls_focused_terminal() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    h.run_ok("wall.fit");
    h.settle();

    // Pick a screen point on empty canvas outside t1.
    let r1 = h.wall.terminal_rect(&t1).expect("t1 rect");
    let empty_world = Point::new(r1.min_x - 30.0, r1.max_y + 20.0);
    let empty_screen = h.screen_pt(empty_world);

    // 1. Plain wheel on canvas pans camera (zoom unchanged).
    let pose0 = h.wall.camera().pose();
    h.now_ms += 200.0;
    h.wall.wheel(&WheelEvent {
        x: empty_screen.x,
        y: empty_screen.y,
        delta_x: 120.0,
        delta_y: 80.0,
        delta_mode: DeltaMode::Pixel,
        mods: MODS_NONE,
        time_ms: h.now_ms,
    });
    h.pump();
    let pose_pan = h.wall.camera().pose();
    assert!((pose_pan.zoom - pose0.zoom).abs() < 1e-9);
    assert!(
        (pose_pan.x - pose0.x).abs() > 1.0 && (pose_pan.y - pose0.y).abs() > 1.0,
        "canvas wheel should pan camera: before={pose0:?} after={pose_pan:?}"
    );

    // 2. Wheel with zoom key (Ctrl) zooms about pointer holding anchor world point fixed.
    let anchor_screen = Point::new(420.0, 310.0);
    let anchor_world_before = h.wall.camera().to_world(anchor_screen);
    let zoom_before = h.wall.camera().zoom();
    h.now_ms += 400.0;
    h.wall.wheel(&WheelEvent {
        x: anchor_screen.x,
        y: anchor_screen.y,
        delta_x: 0.0,
        delta_y: -180.0,
        delta_mode: DeltaMode::Pixel,
        mods: MODS_CTRL,
        time_ms: h.now_ms,
    });
    h.settle();
    let zoom_after = h.wall.camera().zoom();
    assert!(
        zoom_after > zoom_before * 1.1,
        "Ctrl+wheel up should zoom in: {zoom_before} -> {zoom_after}"
    );
    let anchor_world_after = h.wall.camera().to_world(anchor_screen);
    assert!(
        (anchor_world_after.x - anchor_world_before.x).abs() < 0.05
            && (anchor_world_after.y - anchor_world_before.y).abs() < 0.05,
        "zoom must hold world anchor fixed: before={anchor_world_before:?} after={anchor_world_after:?}"
    );

    // 3. Pinch zooms about pointer holding anchor fixed.
    let pinch_screen = Point::new(600.0, 400.0);
    let pinch_world_before = h.wall.camera().to_world(pinch_screen);
    let pinch_zoom_before = h.wall.camera().zoom();
    h.wall.pinch(pinch_screen.x, pinch_screen.y, 1.25);
    h.pump();
    assert!((h.wall.camera().zoom() - pinch_zoom_before * 1.25).abs() < 1e-6);
    let pinch_world_after = h.wall.camera().to_world(pinch_screen);
    assert!((pinch_world_after.x - pinch_world_before.x).abs() < 1e-6);
    assert!((pinch_world_after.y - pinch_world_before.y).abs() < 1e-6);

    // 4. Plain wheel over the focused terminal scrolls the terminal while camera holds still.
    h.run_ok("wall.fit");
    h.settle();
    let term_screen = h.screen_pt(rect_center(h.wall.terminal_rect(&t1).expect("t1")));
    let cam_before_scroll = h.wall.camera().pose();
    h.scrolls.clear();
    h.now_ms += 400.0;
    h.wall.wheel(&WheelEvent {
        x: term_screen.x,
        y: term_screen.y,
        delta_x: 0.0,
        delta_y: -120.0,
        delta_mode: DeltaMode::Pixel,
        mods: MODS_NONE,
        time_ms: h.now_ms,
    });
    h.settle();
    assert_eq!(h.wall.camera().pose(), cam_before_scroll);
    assert!(
        !h.scrolls.is_empty() && h.scrolls.iter().all(|(id, _)| id == &t1),
        "wheel over focused terminal must emit ScrollTerminal for {t1}, got {:?}",
        h.scrolls
    );
}

#[test]
fn keys_and_verbs_drive_wall_and_forward_to_focused_terminal() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    let t2 = h.spawn();
    assert_eq!(h.wall.focused_id(), Some(t2.as_str()));

    // Plain typing reaches focused terminal through SendKey.
    h.keys_sent.clear();
    let dec = h.key_press("a", "KeyA", MODS_NONE);
    assert!(matches!(dec, KeyDecision::TerminalKey { .. }));
    assert_eq!(h.keys_sent.len(), 1);
    assert_eq!(h.keys_sent[0].0, t2);
    assert_eq!(h.keys_sent[0].1.key, "a");

    // Cmd+K toggles command palette; Escape closes it.
    assert!(!h.frame().palette_open);
    h.key_press("k", "KeyK", MODS_META);
    assert!(h.frame().palette_open);
    h.key_press("Escape", "Escape", MODS_NONE);
    assert!(!h.frame().palette_open);

    // Cmd+B toggles sidebar panel in WallFrame.
    let open_before = h.frame().panels.sidebar.open;
    h.key_press("b", "KeyB", MODS_META);
    assert_eq!(h.frame().panels.sidebar.open, !open_before);

    // Cmd+] cycles focus between t2 and t1 without sending keys to any terminal.
    let keys_before = h.keys_sent.len();
    h.key_press("]", "BracketRight", MODS_META);
    assert_eq!(h.wall.focused_id(), Some(t1.as_str()));
    assert_eq!(h.keys_sent.len(), keys_before);

    // Verbs: rename, move, config knob, grid toggle, docked panels.
    h.run_ok(&format!("wall.rename {t1} build-shell"));
    assert_eq!(h.wall.name_of(&t1), "build-shell");

    h.run_ok(&format!("terminal.move {t1} 12.5 -7.5"));
    assert_eq!(
        h.wall.terminal(&t1).expect("t1").position,
        Point::new(12.5, -7.5)
    );

    h.knobs_changed.clear();
    h.run_ok("wall.grid off");
    assert!(!h.frame().paper.grid_show);
    assert!(h.knobs_changed.iter().any(|k| k == "gridShow"));

    h.run_ok("wall.sidebar left");
    h.run_ok("wall.status left");
    let frame = h.frame();
    assert!(frame.panels.sidebar.open && frame.panels.sidebar.side == DockSide::Left);
    assert!(frame.panels.status_window.open && frame.panels.status_window.side == DockSide::Left);
    assert!(frame.panels.dock.inset.left > 0.0);
    assert!(
        frame
            .title_bars
            .iter()
            .any(|b| b.terminal_id == t1 && b.text == "build-shell"),
        "renamed title bar must appear in WallFrame"
    );
}

#[test]
fn zoom_out_hands_off_to_map_labels_and_press_label_frames() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    let t2 = h.spawn();
    assert_eq!(h.wall.focused_id(), Some(t2.as_str()));

    // Zoom way out so title-bar text drops below the handoff threshold.
    h.run_ok("wall.fit");
    h.settle();
    h.wall.pinch(700.0, 450.0, 0.05);
    h.pump();

    let frame = h.frame();
    assert_eq!(
        frame.map_labels.len(),
        2,
        "zoomed-out terminals should hand off to screen-space map labels"
    );
    assert!(
        frame.title_bars.iter().all(|b| !b.text_visible),
        "title bar text should be hidden once handed off to map labels"
    );

    // Pressing t1's map label focuses t1 and eases the camera to frame it.
    let lbl = frame
        .map_labels
        .iter()
        .find(|m| m.terminal_id == t1)
        .expect("t1 map label");
    let click_pt = Point::new(
        (lbl.label_box.left + lbl.label_box.right) * 0.5,
        (lbl.label_box.top + lbl.label_box.bottom) * 0.5,
    );
    let down = h.ptr(click_pt, Some(Button::Left), Buttons::LEFT, MODS_NONE);
    h.wall.press_label(&t1, &down);
    let up = h.ptr(click_pt, Some(Button::Left), Buttons::NONE, MODS_NONE);
    h.wall.pointer_up(&up, &h.screens);
    h.settle();

    assert_eq!(h.wall.focused_id(), Some(t1.as_str()));
    assert!(
        h.wall.camera().zoom() > 5.0,
        "clicking map label should zoom back in to frame {t1}, zoom={}",
        h.wall.camera().zoom()
    );
}

// ── Structure: lasso, groups, splits, dividers, pane rearrange ───────────────

#[test]
fn lasso_selects_and_shift_click_toggles() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    let t2 = h.spawn();
    let t3 = h.spawn();
    h.run_ok("wall.fit");
    h.settle();

    let r1 = h.wall.window_rect(&t1).expect("r1");
    let r2 = h.wall.window_rect(&t2).expect("r2");
    let r3 = h.wall.window_rect(&t3).expect("r3");

    // Shift+drag around t1 and t2, leaving t3 outside.
    let pad = 4.0;
    let corners = [
        Point::new(r1.min_x - pad, r1.max_y + pad),
        Point::new(r2.max_x + pad, r2.max_y + pad),
        Point::new(r2.max_x + pad, r2.min_y.min(r1.min_y) - pad),
        Point::new(r1.min_x - pad, r2.min_y.min(r1.min_y) - pad),
    ];
    let s0 = h.screen_pt(corners[0]);
    let down = h.ptr(s0, Some(Button::Left), Buttons::LEFT, MODS_SHIFT);
    h.wall.pointer_down(&down, &h.screens);
    for c in &corners[1..] {
        let sc = h.screen_pt(*c);
        let mv = h.ptr(sc, None, Buttons::LEFT, MODS_SHIFT);
        h.wall.pointer_move(&mv, &h.screens);
    }

    // While Shift-dragging, the lasso polygon is live in world units on WallFrame.
    let mid_frame = h.frame();
    assert!(
        mid_frame.lasso.as_ref().is_some_and(|pts| pts.len() >= 3),
        "WallFrame.lasso must expose the live polygon while Shift-dragging"
    );

    let s_end = h.screen_pt(corners[3]);
    let up = h.ptr(s_end, Some(Button::Left), Buttons::NONE, MODS_SHIFT);
    h.wall.pointer_up(&up, &h.screens);
    h.pump();

    let after = h.frame();
    assert!(after.lasso.is_none());
    let mut selected: Vec<String> = after
        .selection_outlines
        .iter()
        .map(|o| o.terminal_id.clone())
        .collect();
    selected.sort();
    assert_eq!(selected, vec![t1.clone(), t2.clone()]);

    // Shift+click toggles t1 out, then t3 in.
    h.click_world(rect_center(r1), MODS_SHIFT);
    assert_eq!(h.wall.selection(), std::slice::from_ref(&t2));

    h.click_world(rect_center(r3), MODS_SHIFT);
    let mut sel2 = h.wall.selection().to_vec();
    sel2.sort();
    assert_eq!(sel2, vec![t2.clone(), t3.clone()]);

    // Plain click on empty canvas clears selection.
    h.click_world(Point::new(r1.min_x - 30.0, r1.max_y + 30.0), MODS_NONE);
    assert!(h.wall.selection().is_empty());
    assert!(h.frame().selection_outlines.is_empty());
}

#[test]
fn chord_g_groups_tiled_and_header_drag_moves_group() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    let t2 = h.spawn();
    let t3 = h.spawn();
    h.run_ok("wall.snap off");
    h.run_ok("wall.fit");
    h.settle();

    // Select all three terminals and group them via Cmd+G.
    h.run_ok(&format!("wall.select {t1} {t2} {t3}"));
    h.key_press("g", "KeyG", MODS_META);
    h.settle();

    let frame0 = h.frame();
    assert_eq!(frame0.groups.len(), 1, "Cmd+G must create one group");
    let grp = &frame0.groups[0];
    assert_eq!(grp.layout, GroupLayout::Tile);
    let gid = grp.id.clone();

    // Tiled members sit without overlap inside the group's frame.
    let rects: Vec<Rect> = [&t1, &t2, &t3]
        .iter()
        .map(|id| h.wall.terminal_rect(id).expect("rect"))
        .collect();
    for i in 0..rects.len() {
        for j in (i + 1)..rects.len() {
            assert!(!rects_overlap(rects[i], rects[j]));
        }
    }

    // Drag the group header: every member shifts by the same delta.
    let before_pos: Vec<Point> = [&t1, &t2, &t3]
        .iter()
        .map(|id| h.wall.terminal(id).expect("t").position)
        .collect();
    let header_mid = rect_center(grp.header_rect);
    let shift = Point::new(18.0, -11.0);
    h.drag_world(
        header_mid,
        Point::new(header_mid.x + shift.x, header_mid.y + shift.y),
        MODS_NONE,
    );

    for (i, id) in [&t1, &t2, &t3].iter().enumerate() {
        let after = h.wall.terminal(id).expect("t").position;
        assert!(
            (after.x - (before_pos[i].x + shift.x)).abs() < 1e-4
                && (after.y - (before_pos[i].y + shift.y)).abs() < 1e-4,
            "member {id} did not move with group header: before={:?} after={:?}",
            before_pos[i],
            after
        );
    }

    // Switch layout to freeform via verb: dragging one member's title bar moves only that member.
    h.run_ok(&format!("wall.group.layout {gid} freeform"));
    let frame1 = h.frame();
    assert_eq!(frame1.groups[0].layout, GroupLayout::Freeform);
    let bar1 = frame1
        .title_bars
        .iter()
        .find(|b| b.terminal_id == t1)
        .expect("t1 bar");
    let t1_before = h.wall.terminal(&t1).expect("t1").position;
    let t2_before = h.wall.terminal(&t2).expect("t2").position;
    let from = rect_center(bar1.rect);
    h.drag_world(from, Point::new(from.x + 12.0, from.y - 6.0), MODS_NONE);
    let t1_after = h.wall.terminal(&t1).expect("t1").position;
    let t2_after = h.wall.terminal(&t2).expect("t2").position;
    assert!((t1_after.x - (t1_before.x + 12.0)).abs() < 1e-4);
    assert!((t2_after.x - t2_before.x).abs() < 1e-6);
}

#[test]
fn chord_d_splits_and_new_terminal_lands_as_pane() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    let orig_cols = h.wall.terminal(&t1).expect("t1").cols;
    let orig_rows = h.wall.terminal(&t1).expect("t1").rows;

    // Chord+D splits right: emits SpawnTerminal, fake backend spawns t2, t2 lands as pane.
    h.resizes.clear();
    h.key_press("d", "KeyD", MODS_META);
    h.settle();

    let t2 = "t2".to_owned();
    assert!(h.wall.terminal(&t2).is_some(), "Cmd+D must spawn t2");
    assert_eq!(h.wall.focused_id(), Some(t2.as_str()));

    let frame = h.frame();
    assert_eq!(frame.groups.len(), 1);
    assert_eq!(frame.groups[0].layout, GroupLayout::Split);
    assert!(
        !h.resizes.is_empty(),
        "splitting must emit ResizeTerminal for the split panes"
    );

    let r1 = h.wall.terminal_rect(&t1).expect("r1");
    let r2 = h.wall.terminal_rect(&t2).expect("r2");
    assert!(
        r2.min_x > r1.max_x,
        "right split should place t2 to the right of t1: r1={r1:?} r2={r2:?}"
    );
    assert!(
        h.wall.terminal(&t1).expect("t1").cols < orig_cols
            && h.wall.terminal(&t2).expect("t2").cols < orig_cols,
        "each horizontal pane should shrink below original width {orig_cols}"
    );

    // Split t2 downward via verb: t3 lands below t2 inside the same split group.
    h.run_ok("wall.split down");
    h.settle();
    let t3 = "t3".to_owned();
    assert!(h.wall.terminal(&t3).is_some());
    assert_eq!(h.frame().groups.len(), 1);
    let r2_after = h.wall.terminal_rect(&t2).expect("r2_after");
    let r3_after = h.wall.terminal_rect(&t3).expect("r3_after");
    assert!(
        r3_after.max_y < r2_after.min_y,
        "down split should place t3 below t2: r2={r2_after:?} r3={r3_after:?}"
    );
    assert!(h.wall.terminal(&t3).expect("t3").rows < orig_rows);
}

/// The native window's shortcuts are a terminal app's: ⌘T opens a new
/// terminal and ⌘W closes the focused one at once, as a tab closes.
#[test]
fn cmd_t_opens_a_terminal_and_cmd_w_closes_the_focused_one() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    h.key_press("t", "KeyT", MODS_META);
    h.settle();
    let t2 = "t2".to_owned();
    assert!(h.wall.terminal(&t2).is_some(), "Cmd+T must open t2");
    assert_eq!(h.wall.focused_id(), Some(t2.as_str()));

    h.key_press("w", "KeyW", MODS_META);
    h.settle();
    assert!(
        h.wall.terminal(&t2).is_none(),
        "Cmd+W must close the focused t2"
    );
    assert!(
        h.wall.terminal(&t1).is_some(),
        "t1 was not focused and stays"
    );
}

/// A spawn's answer is matched by its request number, never by the order terminals arrive:
/// an unasked terminal landing while a spawn is in flight takes neither its place nor its
/// focus, the asked one gets both, and a request the host never answered (dropped while
/// terminals were still connecting) never hands its place to a later one.
#[test]
fn spawn_answers_match_their_request_not_the_order_terminals_arrive() {
    let mut h = Harness::new();
    let t1 = h.spawn();

    // Ask for a terminal at a point; before termd answers, an unasked one lands.
    let reply = h.wall.run("wall.spawn 300 400");
    assert!(!reply.is_err(), "{}", reply.text);
    let asked = spawn_request(&h.wall.drain_effects());
    h.screens
        .insert("gx-helper".to_owned(), Screen::new(80, 24));
    h.wall
        .terminal_appeared(TerminalAppeared::new("gx-helper", 80, 24));
    let helper_at = h
        .wall
        .model()
        .terminal("gx-helper")
        .expect("helper")
        .position;
    assert!(
        (helper_at.x - 300.0).abs() > 1.0,
        "the unasked terminal doesn't take the spawn's place: {helper_at:?}"
    );
    assert_eq!(h.wall.focused_id(), Some(t1.as_str()), "nor its focus");

    // The asked terminal arrives and gets both.
    h.screens.insert("t-asked".to_owned(), Screen::new(80, 24));
    h.wall
        .terminal_appeared(TerminalAppeared::new("t-asked", 80, 24).answering(asked));
    h.settle();
    let asked_at = h.wall.model().terminal("t-asked").expect("asked").position;
    assert!((asked_at.x - 300.0).abs() < 1e-3, "{asked_at:?}");
    assert_eq!(h.wall.focused_id(), Some("t-asked"));

    // A request never answered doesn't give its place to the next one's answer.
    let _ = h.wall.run("wall.spawn 900 900");
    let _never_answered = spawn_request(&h.wall.drain_effects());
    let _ = h.wall.run("wall.spawn -500 400");
    let later = spawn_request(&h.wall.drain_effects());
    h.screens.insert("t-later".to_owned(), Screen::new(80, 24));
    h.wall
        .terminal_appeared(TerminalAppeared::new("t-later", 80, 24).answering(later));
    let later_at = h.wall.model().terminal("t-later").expect("later").position;
    assert!(
        (later_at.x + 500.0).abs() < 1e-3,
        "the later spawn lands at its own point, not the unanswered one's: {later_at:?}"
    );
    assert_eq!(h.wall.focused_id(), Some("t-later"));

    // A request is answered once: a second answer with its number takes nothing.
    h.screens.insert("t-twice".to_owned(), Screen::new(80, 24));
    h.wall
        .terminal_appeared(TerminalAppeared::new("t-twice", 80, 24).answering(later));
    let twice_at = h.wall.model().terminal("t-twice").expect("twice").position;
    assert!((twice_at.x + 500.0).abs() > 1.0, "{twice_at:?}");
    assert_eq!(h.wall.focused_id(), Some("t-later"));

    // Cancelling one request leaves another in flight intact, and a late answer to the
    // cancelled one takes nothing.
    let _ = h.wall.run("wall.spawn 1200 400");
    let cancelled = spawn_request(&h.wall.drain_effects());
    let _ = h.wall.run("wall.spawn -900 400");
    let kept = spawn_request(&h.wall.drain_effects());
    assert!(
        h.wall.cancel_pending_spawn(cancelled),
        "a person asked for it"
    );
    assert!(!h.wall.cancel_pending_spawn(cancelled), "and it's gone now");
    h.screens.insert("t-late".to_owned(), Screen::new(80, 24));
    h.wall
        .terminal_appeared(TerminalAppeared::new("t-late", 80, 24).answering(cancelled));
    let late_at = h.wall.model().terminal("t-late").expect("late").position;
    assert!((late_at.x - 1200.0).abs() > 1.0, "{late_at:?}");
    assert_eq!(h.wall.focused_id(), Some("t-later"));
    h.screens.insert("t-kept".to_owned(), Screen::new(80, 24));
    h.wall
        .terminal_appeared(TerminalAppeared::new("t-kept", 80, 24).answering(kept));
    let kept_at = h.wall.model().terminal("t-kept").expect("kept").position;
    assert!((kept_at.x + 900.0).abs() < 1e-3, "{kept_at:?}");

    // A cancelled attach says whether a person asked for it: a fleet attach, no.
    let fleet = "peer-b/agents/agent-fleet";
    h.wall.auto_attach_terminal(fleet);
    assert!(!h.wall.cancel_pending_spawn_for(fleet));
    let _ = h.wall.run("terminal.attach peer-b/agents/agent-mine");
    assert!(h.wall.cancel_pending_spawn_for("peer-b/agents/agent-mine"));
}

/// A terminal nobody at the wall asked for (another client's, a remote agent the fleet
/// attaches) joins the wall where it lands: focus and the camera stay where they were. One a
/// person asked for (an attach, Cmd+T) still takes focus.
#[test]
fn a_terminal_that_arrives_unasked_leaves_focus_and_camera_alone() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    assert_eq!(h.wall.focused_id(), Some(t1.as_str()));
    let pose = h.wall.camera().pose();

    let arrived = "gx-helper";
    h.screens.insert(arrived.to_owned(), Screen::new(80, 24));
    h.wall
        .terminal_appeared(TerminalAppeared::new(arrived, 80, 24).with_title("helper"));
    h.settle();
    assert!(
        h.wall.terminal(arrived).is_some(),
        "the arrival is on the wall"
    );
    assert_eq!(h.wall.focused_id(), Some(t1.as_str()), "focus stays on t1");
    assert_eq!(h.wall.camera().pose(), pose, "the camera stays put");

    // A remote agent the fleet attaches on its own joins the same way...
    let fleet_attached = "peer-b/agents/agent-helper";
    h.wall.auto_attach_terminal(fleet_attached);
    h.screens
        .insert(fleet_attached.to_owned(), Screen::new(80, 24));
    h.wall
        .terminal_appeared(TerminalAppeared::new(fleet_attached, 80, 24));
    h.settle();
    assert!(h.wall.terminal(fleet_attached).is_some());
    assert_eq!(
        h.wall.focused_id(),
        Some(t1.as_str()),
        "a fleet attach leaves focus on t1"
    );
    assert_eq!(h.wall.camera().pose(), pose, "and the camera put");

    // ...while one a person attaches takes focus.
    let asked = "peer-b/agents/agent-asked";
    h.run_ok(&format!("terminal.attach {asked}"));
    h.screens.insert(asked.to_owned(), Screen::new(80, 24));
    h.wall
        .terminal_appeared(TerminalAppeared::new(asked, 80, 24));
    h.settle();
    assert_eq!(
        h.wall.focused_id(),
        Some(asked),
        "an asked attach is focused"
    );

    h.key_press("t", "KeyT", MODS_META);
    h.settle();
    assert_eq!(
        h.wall.focused_id(),
        Some("t2"),
        "Cmd+T's terminal is focused"
    );
}

/// A split made in fullscreen stays in fullscreen: solo fullscreen becomes the
/// new split group's, a group's takes the new pane in, and leaving restores
/// the panes' canvas sizes (halves of the canvas size, not of the fullscreen one).
#[test]
fn a_split_in_fullscreen_stays_in_fullscreen() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    h.run_ok("wall.fit");
    h.settle();
    let orig_cols = h.wall.terminal(&t1).expect("t1").cols;

    h.key_press("Enter", "Enter", MODS_META);
    h.settle();
    assert!(h.wall.fullscreen().active());

    // Solo fullscreen, split right: fullscreen is now the group's, both panes in it.
    h.key_press("d", "KeyD", MODS_META);
    h.settle();
    let t2 = "t2".to_owned();
    let gid = h.wall.groups().group_of(&t2).expect("split group");
    let f = h.frame();
    assert_eq!(
        f.fullscreen_backdrop.as_ref().map(|b| b.mode),
        Some(FullscreenMode::Group)
    );
    assert_eq!(
        f.fullscreen_backdrop.as_ref().map(|b| b.target.as_str()),
        Some(gid.as_str())
    );
    assert!(
        f.terminals.iter().all(|t| t.fullscreen),
        "both panes are in fullscreen"
    );
    assert_eq!(h.wall.focused_id(), Some(t2.as_str()));

    // Group fullscreen, split down: still the same group's fullscreen, three panes.
    h.run_ok("wall.split down");
    h.settle();
    let f = h.frame();
    assert_eq!(
        f.fullscreen_backdrop.as_ref().map(|b| b.target.as_str()),
        Some(gid.as_str())
    );
    assert_eq!(f.terminals.iter().filter(|t| t.fullscreen).count(), 3);

    // Leaving restores canvas sizes: the right half of t1's canvas width, not of its fullscreen one.
    h.key_press("Enter", "Enter", MODS_META);
    h.settle();
    assert!(!h.wall.fullscreen().active());
    let cols1 = h.wall.terminal(&t1).expect("t1").cols;
    assert!(
        cols1 < orig_cols,
        "t1 is a split half on the canvas: {cols1} of {orig_cols}"
    );
}

#[test]
fn divider_drag_resizes_split_panes() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    h.run_ok("wall.snap off");
    h.key_press("d", "KeyD", MODS_META);
    let t2 = "t2".to_owned();
    h.run_ok("wall.fit");
    h.settle();

    let r1_before = h.wall.terminal_rect(&t1).expect("r1");
    let r2_before = h.wall.terminal_rect(&t2).expect("r2");
    let cols1_before = h.wall.terminal(&t1).expect("t1").cols;
    let cols2_before = h.wall.terminal(&t2).expect("t2").cols;

    // Drag the vertical divider band between t1 and t2 to the right.
    let divider_pt = Point::new(
        (r1_before.max_x + r2_before.min_x) * 0.5,
        (r1_before.min_y + r1_before.max_y) * 0.5,
    );
    let delta_x = (r1_before.max_x - r1_before.min_x) * 0.25;
    h.resizes.clear();
    h.drag_world(
        divider_pt,
        Point::new(divider_pt.x + delta_x, divider_pt.y),
        MODS_NONE,
    );

    assert!(
        !h.resizes.is_empty(),
        "divider drag must emit ResizeTerminal"
    );
    let cols1_after = h.wall.terminal(&t1).expect("t1").cols;
    let cols2_after = h.wall.terminal(&t2).expect("t2").cols;
    assert!(
        cols1_after > cols1_before && cols2_after < cols2_before,
        "dragging divider right must widen t1 ({cols1_before}->{cols1_after}) and narrow t2 ({cols2_before}->{cols2_after})"
    );
}

/// A split group's frame, the padding around its panes, resizes the whole
/// split: its edges and corners show a resize cursor, and dragging the
/// bottom-right corner grows every pane that touches it.
#[test]
fn a_split_resizes_from_its_frame_edges_and_corners() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    h.run_ok("wall.snap off");
    h.key_press("d", "KeyD", MODS_META);
    let t2 = "t2".to_owned();
    h.run_ok("wall.fit");
    h.settle();
    let gid = h.wall.groups().group_of(&t2).expect("split group");
    let frame = h
        .frame()
        .groups
        .iter()
        .find(|g| g.id == gid)
        .expect("group frame")
        .frame_rect;
    let r1 = h.wall.terminal_rect(&t1).expect("r1");
    let r2 = h.wall.terminal_rect(&t2).expect("r2");
    let (rows1, cols2) = (
        h.wall.terminal(&t1).unwrap().rows,
        h.wall.terminal(&t2).unwrap().cols,
    );

    let hover = |h: &mut Harness, world: Point| {
        let s = h.screen_pt(world);
        h.now_ms += 16.0;
        h.wall.pointer_move(
            &PointerEvent {
                x: s.x,
                y: s.y,
                buttons: Buttons::NONE,
                time_ms: h.now_ms,
                ..Default::default()
            },
            &h.screens,
        );
        h.wall.cursor()
    };
    let pad = (frame.max_x - r2.max_x).max(0.5);
    let corner = Point::new(frame.max_x - pad * 0.5, frame.min_y + pad * 0.5);
    let bottom = Point::new((r1.min_x + r1.max_x) * 0.5, frame.min_y + pad * 0.5);
    assert_eq!(
        hover(&mut h, corner),
        CursorIcon::Resize(ResizeCursor::NwseResize)
    );
    assert_eq!(
        hover(&mut h, bottom),
        CursorIcon::Resize(ResizeCursor::NsResize)
    );

    let grow = (r2.max_x - r2.min_x) * 0.5;
    h.resizes.clear();
    h.drag_world(
        corner,
        Point::new(corner.x + grow, corner.y - grow),
        MODS_NONE,
    );
    assert!(!h.resizes.is_empty(), "a frame drag must resize the panes");
    let (r1b, r2b) = (
        h.wall.terminal_rect(&t1).unwrap(),
        h.wall.terminal_rect(&t2).unwrap(),
    );
    assert!(
        r2b.max_x > r2.max_x + grow * 0.5,
        "the right edge followed: {r2:?} -> {r2b:?}"
    );
    assert!(
        r1b.min_y < r1.min_y - grow * 0.5,
        "the bottom edge followed: {r1:?} -> {r1b:?}"
    );
    assert!(
        (r1b.min_x - r1.min_x).abs() < 1e-6 && (r1b.max_y - r1.max_y).abs() < 1e-6,
        "the top-left stays"
    );
    assert!(h.wall.terminal(&t1).unwrap().rows > rows1);
    assert!(h.wall.terminal(&t2).unwrap().cols > cols2);
}

/// A tile group fills its rect like a split: members of different sizes come
/// out the same size, an inner edge between cells grabs nothing, and the
/// frame's corner resizes every cell.
#[test]
fn a_tile_fills_its_group_and_resizes_from_its_frame() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    let t2 = h.spawn();
    h.run_ok("wall.snap off");
    h.run_ok(&format!("terminal.resize {t2} 60 12"));
    h.settle();
    h.run_ok(&format!("wall.group {t1} {t2}"));
    h.run_ok("wall.fit");
    h.settle();
    let gid = h.wall.groups().group_of(&t1).expect("tile group");
    let size = |h: &Harness, id: &str| {
        let t = h.wall.terminal(id).unwrap();
        (t.cols, t.rows)
    };
    assert_eq!(size(&h, &t1), size(&h, &t2), "both fill an even cell");
    let (r1, r2) = (
        h.wall.terminal_rect(&t1).unwrap(),
        h.wall.terminal_rect(&t2).unwrap(),
    );
    assert!(
        r2.min_x > r1.max_x && (r1.max_y - r2.max_y).abs() < 1e-6,
        "one row: {r1:?} {r2:?}"
    );

    let hover = |h: &mut Harness, world: Point| {
        let s = h.screen_pt(world);
        h.now_ms += 16.0;
        h.wall.pointer_move(
            &PointerEvent {
                x: s.x,
                y: s.y,
                buttons: Buttons::NONE,
                time_ms: h.now_ms,
                ..Default::default()
            },
            &h.screens,
        );
        h.wall.cursor()
    };
    let inner = Point::new(r1.max_x, (r1.min_y + r1.max_y) * 0.5);
    assert_eq!(
        hover(&mut h, inner),
        CursorIcon::Text,
        "no divider between a tile's cells"
    );

    let frame = h
        .frame()
        .groups
        .iter()
        .find(|g| g.id == gid)
        .expect("group frame")
        .frame_rect;
    let pad = (frame.max_x - r2.max_x).max(0.5);
    let corner = Point::new(frame.max_x - pad * 0.5, frame.min_y + pad * 0.5);
    assert_eq!(
        hover(&mut h, corner),
        CursorIcon::Resize(ResizeCursor::NwseResize)
    );
    let before = size(&h, &t1);
    let grow = r1.width() * 0.5;
    h.drag_world(
        corner,
        Point::new(corner.x + grow, corner.y - grow),
        MODS_NONE,
    );
    let after = size(&h, &t1);
    assert!(
        after.0 > before.0 && after.1 > before.1,
        "{before:?} -> {after:?}"
    );
    assert_eq!(size(&h, &t1), size(&h, &t2), "still even");
}

/// A terminal moves from one group to another only when the grouping key
/// (`⌃⌥` / `Ctrl+Alt`) is held at release (the target's header lights only
/// while held; a plain drop over another group never changes membership), or
/// by `wall.group.add`; the drag is the person's one step.
#[test]
fn a_terminal_moves_between_groups_by_its_title_bar_or_the_verb() {
    let mut h = Harness::new();
    let ids: Vec<String> = (0..4).map(|_| h.spawn()).collect();
    let (t1, t2, t3, t4) = (&ids[0], &ids[1], &ids[2], &ids[3]);
    h.run_ok(&format!("wall.group {t1} {t2}"));
    h.run_ok(&format!("wall.group {t3} {t4}"));
    let g1 = h.wall.groups().group_of(t1).expect("g1");
    let g2 = h.wall.groups().group_of(t3).expect("g2");
    assert_ne!(g1, g2);
    h.run_ok(&format!("wall.group.layout {g2} split"));
    h.run_ok(&format!("wall.group.move {g2} 300 0"));
    // Close enough that a title bar is taller than the edge-grab band.
    h.run_ok(&format!("wall.group.frame {g1}"));
    h.settle();
    let log = with_history_log(&mut h);

    let f = h.frame();
    let bar1 = f
        .title_bars
        .iter()
        .find(|b| &b.terminal_id == t1)
        .expect("t1 bar")
        .rect;
    let g2_frame = f
        .groups
        .iter()
        .find(|g| g.id == g2)
        .expect("g2 frame")
        .frame_rect;
    let from = h.screen_pt(rect_center(bar1));
    let to = h.screen_pt(rect_center(g2_frame));

    // Plain drag over g2: header stays unlit, key pressed & released while
    // stationary lights then unlights it, and a plain release keeps t1 in g1.
    let down = h.ptr(from, Some(Button::Left), Buttons::LEFT, MODS_NONE);
    h.wall.pointer_down(&down, &h.screens);
    let over = h.ptr(to, None, Buttons::LEFT, MODS_NONE);
    h.wall.pointer_move(&over, &h.screens);
    assert_eq!(h.wall.pointer().active_gesture(), Some(GestureKind::Press));
    assert_eq!(
        h.wall.hovered_group_id(),
        None,
        "no target header lit without the grouping key"
    );
    h.key_press("Control", "ControlLeft", MODS_CTRL);
    h.key_press("Alt", "AltLeft", MODS_NEST);
    assert_eq!(
        h.wall.hovered_group_id(),
        Some(g2.as_str()),
        "target header lights once key is held"
    );
    h.key_release("Alt", "AltLeft", MODS_CTRL);
    assert_eq!(
        h.wall.hovered_group_id(),
        None,
        "target header unlights when key is released"
    );
    h.key_release("Control", "ControlLeft", MODS_NONE);
    let up = h.ptr(to, Some(Button::Left), Buttons::NONE, MODS_NONE);
    h.wall.pointer_up(&up, &h.screens);
    h.pump();
    assert_eq!(
        h.wall.groups().group_of(t1).as_deref(),
        Some(g1.as_str()),
        "plain drop over g2 keeps t1 in g1"
    );

    // Drag t1's title bar onto g2's frame with the grouping key held at release.
    let f = h.frame();
    let bar1 = f
        .title_bars
        .iter()
        .find(|b| &b.terminal_id == t1)
        .expect("t1 bar")
        .rect;
    let from = h.screen_pt(rect_center(bar1));
    let down = h.ptr(from, Some(Button::Left), Buttons::LEFT, MODS_NONE);
    h.wall.pointer_down(&down, &h.screens);
    let mid = h.ptr(
        Point::new((from.x + to.x) * 0.5, (from.y + to.y) * 0.5),
        None,
        Buttons::LEFT,
        MODS_NEST,
    );
    h.wall.pointer_move(&mid, &h.screens);
    let over = h.ptr(to, None, Buttons::LEFT, MODS_NEST);
    h.wall.pointer_move(&over, &h.screens);
    assert_eq!(h.wall.pointer().active_gesture(), Some(GestureKind::Press));
    assert_eq!(
        h.wall.hovered_group_id(),
        Some(g2.as_str()),
        "the target group's header is lit"
    );
    let up = h.ptr(to, Some(Button::Left), Buttons::NONE, MODS_NEST);
    h.wall.pointer_up(&up, &h.screens);
    h.pump();
    assert_eq!(h.wall.hovered_group_id(), None);
    assert_eq!(h.wall.groups().group_of(t1).as_deref(), Some(g2.as_str()));
    let g2_members = &h.wall.store().group(&g2).unwrap().members;
    assert!(
        g2_members.contains(t1) && g2_members.len() == 3,
        "{g2_members:?}"
    );
    assert_eq!(h.wall.store().group(&g1).unwrap().members, vec![t2.clone()]);
    assert!(
        log.lines()
            .iter()
            .any(|l| l.starts_with("person | pointer")),
        "{:?}",
        log.lines()
    );

    // The verb: t3 out of the split into the tile (its undo is in
    // wall-history's tests/wall_undo.rs, over the real history).
    h.run_ok(&format!("wall.group.add {g1} {t3}"));
    assert_eq!(h.wall.groups().group_of(t3).as_deref(), Some(g1.as_str()));
    let split = h.wall.store().group(&g2).unwrap().split.clone().unwrap();
    assert!(
        !wall_core::split::leaves(&split.tree).contains(t3),
        "t3 left g2's tree"
    );
}

/// Drag `id`'s title bar to `to` (world), pressing at the bar's centre plainly
/// and holding `move_mods` during the drag and release.
fn drag_title_bar_mods(h: &mut Harness, id: &str, to: Point, move_mods: Mods) {
    let bar = h
        .frame()
        .title_bars
        .iter()
        .find(|b| b.terminal_id == id)
        .expect("title bar")
        .rect;
    let from = h.screen_pt(rect_center(bar));
    let to = h.screen_pt(to);
    let down = h.ptr(from, Some(Button::Left), Buttons::LEFT, MODS_NONE);
    h.wall.pointer_down(&down, &h.screens);
    for k in 1..=3 {
        let f = f64::from(k) / 3.0;
        let mv = h.ptr(
            Point::new(from.x + (to.x - from.x) * f, from.y + (to.y - from.y) * f),
            None,
            Buttons::LEFT,
            move_mods,
        );
        h.wall.pointer_move(&mv, &h.screens);
    }
    let up = h.ptr(to, Some(Button::Left), Buttons::NONE, move_mods);
    h.wall.pointer_up(&up, &h.screens);
    h.pump();
    h.settle();
}

/// Drag `id`'s title bar to `to` (world) plainly, with no modifiers.
fn drag_title_bar(h: &mut Harness, id: &str, to: Point) {
    drag_title_bar_mods(h, id, to, MODS_NONE);
}

/// Two groups of two, side by side: a tile (t1, t2) and g2 in `g2_layout`
/// (t3, t4), framed close enough that a title bar is taller than the edge
/// grip. Returns the ids and the two gids.
fn two_groups(
    h: &mut Harness,
    g2_layout: &str,
    g2_sizes: Option<(u32, u32)>,
) -> (Vec<String>, String, String) {
    let ids: Vec<String> = (0..4).map(|_| h.spawn()).collect();
    if let Some((c, r)) = g2_sizes {
        h.run_ok(&format!("terminal.resize {} {c} {r}", ids[2]));
        h.run_ok(&format!("terminal.resize {} {c} {r}", ids[3]));
        h.settle();
    }
    h.run_ok(&format!("wall.group {} {}", ids[0], ids[1]));
    h.run_ok(&format!("wall.group {} {}", ids[2], ids[3]));
    let g1 = h.wall.groups().group_of(&ids[0]).unwrap();
    let g2 = h.wall.groups().group_of(&ids[2]).unwrap();
    h.run_ok(&format!("wall.group.layout {g2} {g2_layout}"));
    h.run_ok(&format!("wall.group.move {g2} 300 0"));
    h.run_ok(&format!("wall.group.frame {g1}"));
    h.settle();
    (ids, g1, g2)
}

/// A group nests in another by verb: it takes the cell after the outer
/// group's terminals, its frame a level in and stacked above the outer one.
/// The outer header drags the whole; the nested header drags it out, and
/// onto the outer frame with the nest combo held (lit) back in. The outer frame's corner resizes
/// both; `wall.group.unnest` sets it beside, and `wall.group.add` nests it.
#[test]
fn a_group_nests_in_another_by_verb_and_comes_back_out() {
    let mut h = Harness::new();
    let (ids, g1, g2) = two_groups(&mut h, "tile", None);
    h.run_ok("wall.snap off");
    let reply = h.wall.run(format!("wall.group.nest {g2} {g1}"));
    assert_eq!(reply.text, format!("OK: {g2} is in {g1}"));
    h.pump();
    h.run_ok(&format!("wall.group.frame {g1}"));
    h.settle();

    let frames = h.frame().groups;
    let outer = frames.iter().find(|g| g.id == g1).unwrap().clone();
    let inner = frames.iter().find(|g| g.id == g2).unwrap().clone();
    assert_eq!((outer.level, inner.level), (0, 1));
    assert!(inner.z > outer.z, "the nested frame is drawn above");
    let inside = |r: Rect| {
        outer.frame_rect.contains(Point::new(r.min_x, r.max_y))
            && outer.frame_rect.contains(Point::new(r.max_x, r.min_y))
    };
    assert!(
        inside(inner.frame_rect) && inside(inner.header_rect),
        "{inner:?} in {outer:?}"
    );
    for id in &ids[2..] {
        let r = h.wall.terminal_rect(id).unwrap();
        assert!(
            inner.frame_rect.contains(Point::new(r.min_x, r.max_y)),
            "{id} in {g2}"
        );
    }
    let listed = h.wall.run("wall.list");
    let parent = listed.data.as_ref().unwrap()["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["id"] == g2.as_str())
        .unwrap()["parent"]
        .clone();
    assert_eq!(parent, g1.as_str());

    // The outer header drags all it holds.
    let (t1_at, t3_at) = (
        h.wall.terminal_rect(&ids[0]).unwrap(),
        h.wall.terminal_rect(&ids[2]).unwrap(),
    );
    let grab = Point::new(
        outer.header_rect.min_x + 2.0,
        (outer.header_rect.min_y + outer.header_rect.max_y) * 0.5,
    );
    h.drag_world(grab, Point::new(grab.x + 40.0, grab.y), MODS_NONE);
    for (id, was) in [(&ids[0], t1_at), (&ids[2], t3_at)] {
        let now = h.wall.terminal_rect(id).unwrap();
        assert!(
            (now.min_x - was.min_x - 40.0).abs() < 1e-6,
            "{id}: {was:?} -> {now:?}"
        );
    }
    assert_eq!(h.wall.groups().parent_of(&g2), Some(g1.as_str()));

    // The nested header drags its group: dropped plainly anywhere it goes
    // back to its cell (beside the outer frame, or over the outer frame
    // outside its cell); with the grouping key let go of before the drop
    // too; held at release, out where it lands...
    let header_of = |h: &mut Harness, gid: &str| {
        h.frame()
            .groups
            .iter()
            .find(|g| g.id == gid)
            .unwrap()
            .header_rect
    };
    let outer_frame = |h: &mut Harness| {
        h.frame()
            .groups
            .iter()
            .find(|g| g.id == g1)
            .unwrap()
            .frame_rect
    };
    let cell = h
        .frame()
        .groups
        .iter()
        .find(|g| g.id == g2)
        .unwrap()
        .frame_rect;
    let grab = rect_center(header_of(&mut h, &g2));
    let away = Point::new(outer_frame(&mut h).max_x + 150.0, grab.y);
    let corner = Point::new(
        outer_frame(&mut h).min_x + 1.0,
        outer_frame(&mut h).min_y + 1.0,
    );
    for (to, down, held, up) in [
        (away, MODS_NONE, MODS_NONE, MODS_NONE),
        (corner, MODS_NONE, MODS_NONE, MODS_NONE),
        (away, MODS_NONE, MODS_NEST, MODS_NONE),
    ] {
        let (s0, s1) = (h.screen_pt(grab), h.screen_pt(to));
        let d = h.ptr(s0, Some(Button::Left), Buttons::LEFT, down);
        h.wall.pointer_down(&d, &h.screens);
        let m = h.ptr(s1, None, Buttons::LEFT, held);
        h.wall.pointer_move(&m, &h.screens);
        let u = h.ptr(s1, Some(Button::Left), Buttons::NONE, up);
        h.wall.pointer_up(&u, &h.screens);
        h.pump();
        assert_eq!(
            h.wall.groups().parent_of(&g2),
            Some(g1.as_str()),
            "to {to:?} held {held:?}: snaps back"
        );
        let now = h
            .frame()
            .groups
            .iter()
            .find(|g| g.id == g2)
            .unwrap()
            .frame_rect;
        assert!(
            (now.min_x - cell.min_x).abs() < 1e-6 && (now.max_y - cell.max_y).abs() < 1e-6,
            "{cell:?} -> {now:?}"
        );
    }
    h.drag_world_with_move_mods(grab, away, MODS_NONE, MODS_NEST);
    assert_eq!(
        h.wall.groups().parent_of(&g2),
        None,
        "dragged out with the grouping key"
    );
    assert!(!rects_overlap(
        outer_frame(&mut h),
        h.frame()
            .groups
            .iter()
            .find(|g| g.id == g2)
            .unwrap()
            .frame_rect
    ));
    // ...and dropped on the outer frame with the combo held, that frame's
    // header lit on the way, it nests again.
    let grab = rect_center(header_of(&mut h, &g2));
    let onto = rect_center(outer_frame(&mut h));
    let (s0, s1) = (h.screen_pt(grab), h.screen_pt(onto));
    let down = h.ptr(s0, Some(Button::Left), Buttons::LEFT, MODS_NONE);
    h.wall.pointer_down(&down, &h.screens);
    let mid = h.ptr(
        Point::new((s0.x + s1.x) * 0.5, (s0.y + s1.y) * 0.5),
        None,
        Buttons::LEFT,
        MODS_NEST,
    );
    h.wall.pointer_move(&mid, &h.screens);
    let over = h.ptr(s1, None, Buttons::LEFT, MODS_NEST);
    h.wall.pointer_move(&over, &h.screens);
    assert!(
        h.frame()
            .groups
            .iter()
            .find(|g| g.id == g1)
            .unwrap()
            .hovered,
        "the target's header is lit"
    );
    let up = h.ptr(s1, Some(Button::Left), Buttons::NONE, MODS_NEST);
    h.wall.pointer_up(&up, &h.screens);
    h.pump();
    assert_eq!(
        h.wall.groups().parent_of(&g2),
        Some(g1.as_str()),
        "dropped in"
    );
    assert!(
        !h.frame().groups.iter().any(|g| g.hovered),
        "unlit after the drop"
    );

    // The outer corner resizes both.
    let frames = h.frame().groups;
    let outer = frames.iter().find(|g| g.id == g1).unwrap().clone();
    let inner_w = frames
        .iter()
        .find(|g| g.id == g2)
        .unwrap()
        .frame_rect
        .width();
    let pad = 0.5;
    let corner = Point::new(outer.frame_rect.max_x - pad, outer.frame_rect.min_y + pad);
    h.drag_world(
        corner,
        Point::new(corner.x + 60.0, corner.y - 30.0),
        MODS_NONE,
    );
    let frames = h.frame().groups;
    assert!(
        frames
            .iter()
            .find(|g| g.id == g1)
            .unwrap()
            .frame_rect
            .width()
            > outer.frame_rect.width()
    );
    assert!(
        frames
            .iter()
            .find(|g| g.id == g2)
            .unwrap()
            .frame_rect
            .width()
            > inner_w,
        "the nested group grew with its cell"
    );

    let reply = h.wall.run(format!("wall.group.unnest {g2}"));
    assert_eq!(reply.text, format!("OK: {g2} left {g1}"));
    h.pump();
    let frames = h.frame().groups;
    let (a, b) = (
        frames.iter().find(|g| g.id == g1).unwrap().frame_rect,
        frames.iter().find(|g| g.id == g2).unwrap().frame_rect,
    );
    assert!(!rects_overlap(a, b), "out beside: {a:?} {b:?}");

    let reply = h.wall.run(format!("wall.group.add {g1} {g2}"));
    assert!(
        reply.text.contains(&format!("holds {g2}")),
        "{}",
        reply.text
    );
    assert_eq!(h.wall.groups().parent_of(&g2), Some(g1.as_str()));
}

/// A group dragged by its header onto a group that refuses it (a split)
/// goes back where it was, and the wall says why.
#[test]
fn a_header_drop_a_split_refuses_puts_the_group_back() {
    let mut h = Harness::new();
    let (ids, g1, g2) = two_groups(&mut h, "split", None);
    h.run_ok("wall.snap off");
    let frames = h.frame().groups;
    let header = frames.iter().find(|g| g.id == g1).unwrap().header_rect;
    let target = frames.iter().find(|g| g.id == g2).unwrap().frame_rect;
    let before = h.wall.terminal_rect(&ids[0]).unwrap();
    let grab = Point::new(header.min_x + 2.0, (header.min_y + header.max_y) * 0.5);
    h.drag_world_with_move_mods(grab, rect_center(target), MODS_NONE, MODS_NEST);
    assert!(
        h.wall.notice().is_some_and(|n| n.contains("couldn't nest")),
        "{:?}",
        h.wall.notice()
    );
    assert_eq!(h.wall.groups().parent_of(&g1), None);
    let after = h.wall.terminal_rect(&ids[0]).unwrap();
    assert!(
        (after.min_x - before.min_x).abs() < 1e-6 && (after.max_y - before.max_y).abs() < 1e-6,
        "{before:?} -> {after:?}"
    );
}

/// Only the nest combo held at release nests a dropped group (2026-12-04):
/// a plain drop over another group's frame moves the group there
/// with no header lit; the combo held over the frame lights its header and,
/// still held at release, nests; let go of before the release, it does not.
#[test]
fn only_the_nest_combo_held_at_release_nests_a_dropped_group() {
    let mut h = Harness::new();
    let (ids, g1, g2) = two_groups(&mut h, "tile", None);
    h.run_ok("wall.snap off");
    let frame_of = |h: &mut Harness, gid: &str| {
        h.frame()
            .groups
            .iter()
            .find(|g| g.id == gid)
            .unwrap()
            .clone()
    };
    let header_grab = |h: &mut Harness| {
        let r = frame_of(h, &g2).header_rect;
        Point::new(r.min_x + 2.0, (r.min_y + r.max_y) * 0.5)
    };
    // Plain: moved over g1, nothing lit, not nested.
    let before = h.wall.terminal_rect(&ids[2]).unwrap();
    let (grab, onto) = (
        header_grab(&mut h),
        rect_center(frame_of(&mut h, &g1).frame_rect),
    );
    let (s0, s1) = (h.screen_pt(grab), h.screen_pt(onto));
    let down = h.ptr(s0, Some(Button::Left), Buttons::LEFT, MODS_NONE);
    h.wall.pointer_down(&down, &h.screens);
    let over = h.ptr(s1, None, Buttons::LEFT, MODS_NONE);
    h.wall.pointer_move(&over, &h.screens);
    assert!(
        !frame_of(&mut h, &g1).hovered,
        "no header lit without the combo"
    );
    let up = h.ptr(s1, Some(Button::Left), Buttons::NONE, MODS_NONE);
    h.wall.pointer_up(&up, &h.screens);
    h.pump();
    assert_eq!(
        h.wall.groups().parent_of(&g2),
        None,
        "a plain drop does not nest"
    );
    let after = h.wall.terminal_rect(&ids[2]).unwrap();
    assert!(
        (after.min_x - before.min_x - (onto.x - grab.x)).abs() < 1e-6,
        "moved: {before:?} -> {after:?}"
    );
    h.run_ok(&format!("wall.group.move {g2} 300 0"));

    // The combo pressed over g1 with the pointer still, then let go of
    // before the release: lit while held, not nested.
    let (grab, onto) = (
        header_grab(&mut h),
        rect_center(frame_of(&mut h, &g1).frame_rect),
    );
    let (s0, s1) = (h.screen_pt(grab), h.screen_pt(onto));
    let down = h.ptr(s0, Some(Button::Left), Buttons::LEFT, MODS_NONE);
    h.wall.pointer_down(&down, &h.screens);
    let over = h.ptr(s1, None, Buttons::LEFT, MODS_NONE);
    h.wall.pointer_move(&over, &h.screens);
    assert!(!frame_of(&mut h, &g1).hovered);
    h.key_press("Control", "ControlLeft", MODS_CTRL);
    h.key_press("Alt", "AltLeft", MODS_NEST);
    assert!(
        frame_of(&mut h, &g1).hovered,
        "lit once the combo is pressed"
    );
    // ⌘ as well is not the combo (a drop would not nest): unlit.
    h.key_press(
        "Meta",
        "MetaLeft",
        Mods {
            meta: true,
            ..MODS_NEST
        },
    );
    assert!(!frame_of(&mut h, &g1).hovered, "⌘⌃⌥ is not the combo");
    h.key_release("Meta", "MetaLeft", MODS_NEST);
    assert!(frame_of(&mut h, &g1).hovered, "lit again without ⌘");
    h.key_release("Alt", "AltLeft", MODS_CTRL);
    assert!(!frame_of(&mut h, &g1).hovered, "unlit once it is let go of");
    h.key_release("Control", "ControlLeft", MODS_NONE);
    let up = h.ptr(s1, Some(Button::Left), Buttons::NONE, MODS_NONE);
    h.wall.pointer_up(&up, &h.screens);
    h.pump();
    assert_eq!(
        h.wall.groups().parent_of(&g2),
        None,
        "the combo let go of before the drop"
    );
    h.run_ok(&format!("wall.group.move {g2} 300 0"));

    // Held at release: nests.
    let (grab, onto) = (
        header_grab(&mut h),
        rect_center(frame_of(&mut h, &g1).frame_rect),
    );
    h.drag_world_with_move_mods(grab, onto, MODS_NONE, MODS_NEST);
    assert_eq!(
        h.wall.groups().parent_of(&g2),
        Some(g1.as_str()),
        "a combo drop nests"
    );
    assert!(
        !h.frame().groups.iter().any(|g| g.hovered),
        "unlit after the drop"
    );
}

/// A nested group's header drag cut short (the window loses focus) puts it
/// back in its cell, still nested.
#[test]
fn a_nested_groups_drag_cut_short_goes_back_to_its_cell() {
    let mut h = Harness::new();
    let (_ids, g1, g2) = two_groups(&mut h, "tile", None);
    h.run_ok("wall.snap off");
    h.run_ok(&format!("wall.group.nest {g2} {g1}"));
    h.pump();
    let frame_of = |h: &mut Harness, gid: &str| {
        h.frame()
            .groups
            .iter()
            .find(|g| g.id == gid)
            .unwrap()
            .clone()
    };
    let before = frame_of(&mut h, &g2).frame_rect;
    let outer = frame_of(&mut h, &g1).frame_rect;
    let r = frame_of(&mut h, &g2).header_rect;
    let grab = Point::new(r.min_x + 2.0, (r.min_y + r.max_y) * 0.5);
    let away = Point::new(outer.max_x + 150.0, grab.y);
    let (s0, s1) = (h.screen_pt(grab), h.screen_pt(away));
    let down = h.ptr(s0, Some(Button::Left), Buttons::LEFT, MODS_NONE);
    h.wall.pointer_down(&down, &h.screens);
    let out = h.ptr(s1, None, Buttons::LEFT, MODS_NONE);
    h.wall.pointer_move(&out, &h.screens);
    assert!(
        frame_of(&mut h, &g2).frame_rect.min_x > outer.max_x,
        "dragged out"
    );
    h.wall.blur();
    h.pump();
    assert_eq!(h.wall.groups().parent_of(&g2), Some(g1.as_str()));
    let after = frame_of(&mut h, &g2).frame_rect;
    assert!(
        (after.min_x - before.min_x).abs() < 1e-6 && (after.max_y - before.max_y).abs() < 1e-6,
        "{before:?} -> {after:?}"
    );
}

/// Closing a nested group's last terminals gives its cell back to the group
/// that held it at once.
#[test]
fn closing_a_nested_groups_terminals_gives_its_cell_back() {
    let mut h = Harness::new();
    let (ids, g1, g2) = two_groups(&mut h, "tile", None);
    h.run_ok(&format!("wall.group.nest {g2} {g1}"));
    h.run_ok(&format!("wall.close {}", ids[2]));
    h.run_ok(&format!("wall.close {}", ids[3]));
    assert!(h.wall.groups().group(&g2).is_none());
    let g = h.wall.groups().group(&g1).unwrap();
    assert_eq!(
        wall_core::split::leaves(&g.split.as_ref().unwrap().tree),
        [ids[0].clone(), ids[1].clone()]
    );
}

/// A move a target refuses (a split with no room) puts the terminal back in
/// its own group's cells, and says why.
#[test]
fn a_refused_move_into_a_full_split_settles_the_terminal_back_in_its_tile() {
    let mut h = Harness::new();
    let (ids, g1, g2) = two_groups(&mut h, "split", Some((20, 5)));
    let t1 = &ids[0];
    let g2_frame = h
        .frame()
        .groups
        .iter()
        .find(|g| g.id == g2)
        .unwrap()
        .frame_rect;
    drag_title_bar_mods(&mut h, t1, rect_center(g2_frame), MODS_NEST);
    assert_eq!(
        h.wall.groups().group_of(t1).as_deref(),
        Some(g1.as_str()),
        "refused: still in its tile"
    );
    assert!(
        h.wall.notice().is_some_and(|n| n.contains("couldn't move")),
        "{:?}",
        h.wall.notice()
    );
    let r1 = h.wall.terminal_rect(t1).unwrap();
    let frame = h
        .frame()
        .groups
        .iter()
        .find(|g| g.id == g1)
        .unwrap()
        .frame_rect;
    assert!(
        frame.contains(Point::new(r1.min_x, r1.max_y))
            && frame.contains(Point::new(r1.max_x, r1.min_y)),
        "back inside its tile: {r1:?} in {frame:?}"
    );
}

/// An ungrouped terminal dropped plainly over a group stays ungrouped where
/// dropped; a terminal dropped into a freeform group with the grouping key
/// held joins it and keeps its drop spot across a store reload.
#[test]
fn a_drop_into_a_freeform_group_keeps_the_spot() {
    let mut h = Harness::new();
    let (ids, _g1, g2) = two_groups(&mut h, "freeform", None);
    let loose = h.spawn();
    h.run_ok("wall.snap off");
    h.run_ok(&format!("wall.group.frame {g2}"));
    h.settle();
    let g2_frame = h
        .frame()
        .groups
        .iter()
        .find(|g| g.id == g2)
        .unwrap()
        .frame_rect;
    drag_title_bar(&mut h, &loose, rect_center(g2_frame));
    assert_eq!(
        h.wall.groups().group_of(&loose),
        None,
        "plain drop over g2 keeps loose terminal ungrouped"
    );

    let t1 = &ids[0];
    let g2_frame = h
        .frame()
        .groups
        .iter()
        .find(|g| g.id == g2)
        .unwrap()
        .frame_rect;
    drag_title_bar_mods(&mut h, t1, rect_center(g2_frame), MODS_NEST);
    assert_eq!(h.wall.groups().group_of(t1).as_deref(), Some(g2.as_str()));
    let at = h.wall.model().terminal(t1).unwrap().position;
    assert_eq!(
        h.wall.store().position(t1),
        Some(at),
        "the drop spot is remembered"
    );
}

/// A short drag inside its own group's frame moves a terminal into no group
/// behind that frame, even with the grouping key held.
#[test]
fn a_short_drag_inside_its_own_frame_never_reaches_a_group_behind() {
    let mut h = Harness::new();
    let (ids, g1, g2) = two_groups(&mut h, "freeform", None);
    let t1 = &ids[0];
    // Put g2 under the lower right of g1's frame, clear of g1's header and
    // t1, then raise g1 over it by its header.
    let f = h.frame();
    let (f1, f2) = (
        f.groups.iter().find(|g| g.id == g1).unwrap().frame_rect,
        f.groups.iter().find(|g| g.id == g2).unwrap().frame_rect,
    );
    let to = Point::new((f1.min_x + f1.max_x) * 0.5, (f1.min_y + f1.max_y) * 0.5);
    h.run_ok(&format!(
        "wall.group.move {g2} {} {}",
        to.x - f2.min_x,
        to.y - f2.max_y
    ));
    let f = h.frame();
    let header = f.groups.iter().find(|g| g.id == g1).unwrap().header_rect;
    h.click_world(rect_center(header), MODS_NONE);
    h.settle();
    let f = h.frame();
    let (z1, z2) = (
        f.groups.iter().find(|g| g.id == g1).unwrap().z,
        f.groups.iter().find(|g| g.id == g2).unwrap().z,
    );
    assert!(z1 > z2, "g1 is in front: {z1} over {z2}");
    let f2 = f.groups.iter().find(|g| g.id == g2).unwrap().frame_rect;
    let drop = Point::new(f1.max_x - 4.0, f1.min_y + 4.0);
    assert!(
        f1.contains(drop) && f2.contains(drop),
        "the drop is where g2 lies behind g1"
    );
    drag_title_bar_mods(&mut h, t1, drop, MODS_NEST);
    assert_eq!(
        h.wall.groups().group_of(t1).as_deref(),
        Some(g1.as_str()),
        "still g1's"
    );
}

/// Ungroup P1: a plain drag of a tiled terminal outside its frame never
/// removes it (it snaps back into its tile); holding the grouping key at
/// release (by title bar or Alt+body) clears the in-group drop preview,
/// removes it where it lands, relays out the group, and records one step.
#[test]
fn dragging_a_tiled_member_outside_every_frame_removes_it_in_one_step() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    let t2 = h.spawn();
    h.run_ok(&format!("wall.group {t1} {t2}"));
    let g1 = h.wall.groups().group_of(&t1).unwrap();
    h.run_ok("wall.snap off");
    h.run_ok(&format!("wall.group.frame {g1}"));
    h.settle();

    let g1_frame = h
        .frame()
        .groups
        .iter()
        .find(|g| g.id == g1)
        .unwrap()
        .frame_rect;
    let bar1 = h
        .frame()
        .title_bars
        .iter()
        .find(|b| b.terminal_id == t1)
        .unwrap()
        .rect;
    let outside = Point::new(g1_frame.max_x + 120.0, rect_center(g1_frame).y);

    // Plain drag outside own frame keeps drop preview and snaps back into g1.
    let (s0, s1) = (h.screen_pt(rect_center(bar1)), h.screen_pt(outside));
    let down = h.ptr(s0, Some(Button::Left), Buttons::LEFT, MODS_NONE);
    h.wall.pointer_down(&down, &h.screens);
    let mv_plain = h.ptr(s1, None, Buttons::LEFT, MODS_NONE);
    h.wall.pointer_move(&mv_plain, &h.screens);
    assert!(
        h.frame().drop_preview.is_some(),
        "plain drag outside own tile frame keeps the in-group drop preview"
    );
    let up_plain = h.ptr(s1, Some(Button::Left), Buttons::NONE, MODS_NONE);
    h.wall.pointer_up(&up_plain, &h.screens);
    h.pump();
    h.settle();
    assert_eq!(
        h.wall.groups().group_of(&t1).as_deref(),
        Some(g1.as_str()),
        "plain drag never leaves g1"
    );

    // Drag with the grouping key held clears the drop preview and removes t1 in one step.
    let log = with_history_log(&mut h);
    let g1_frame = h
        .frame()
        .groups
        .iter()
        .find(|g| g.id == g1)
        .unwrap()
        .frame_rect;
    let bar1 = h
        .frame()
        .title_bars
        .iter()
        .find(|b| b.terminal_id == t1)
        .unwrap()
        .rect;
    let outside = Point::new(g1_frame.max_x + 120.0, rect_center(g1_frame).y);
    let (s0, s1) = (h.screen_pt(rect_center(bar1)), h.screen_pt(outside));
    let down = h.ptr(s0, Some(Button::Left), Buttons::LEFT, MODS_NONE);
    h.wall.pointer_down(&down, &h.screens);
    let mv = h.ptr(s1, None, Buttons::LEFT, MODS_NEST);
    h.wall.pointer_move(&mv, &h.screens);
    assert!(
        h.frame().drop_preview.is_none(),
        "dragging outside own tile frame with grouping key must clear the in-group drop preview"
    );
    let up = h.ptr(s1, Some(Button::Left), Buttons::NONE, MODS_NEST);
    h.wall.pointer_up(&up, &h.screens);
    h.pump();
    h.settle();

    assert_eq!(
        h.wall.groups().group_of(&t1),
        None,
        "t1 left g1 on bare canvas"
    );
    assert_eq!(h.wall.groups().group_of(&t2).as_deref(), Some(g1.as_str()));
    let r1 = h.wall.terminal_rect(&t1).unwrap();
    assert!(
        r1.min_x > g1_frame.max_x,
        "t1 stayed where dropped: {r1:?} vs {g1_frame:?}"
    );
    let pos1 = h.wall.model().terminal(&t1).unwrap().position;
    assert_eq!(
        h.wall.store().position(&t1),
        Some(pos1),
        "drop spot remembered"
    );
    let g1_now = h.wall.groups().group(&g1).unwrap();
    assert_eq!(g1_now.members, vec![t2.clone()]);
    assert_eq!(
        wall_core::split::leaves(&g1_now.split.as_ref().unwrap().tree),
        vec![t2.clone()],
        "g1 relayed out around t2"
    );
    assert_eq!(
        log.steps_by("person").len(),
        1,
        "one undo step: {:?}",
        log.lines()
    );

    // Put t1 back: Alt+body alone never leaves; adding Ctrl (⌃⌥) at release removes it.
    h.run_ok(&format!("wall.group.add {g1} {t1}"));
    h.run_ok(&format!("wall.group.frame {g1}"));
    h.settle();
    let g1_frame2 = h
        .frame()
        .groups
        .iter()
        .find(|g| g.id == g1)
        .unwrap()
        .frame_rect;
    let body1 = h.wall.terminal_rect(&t1).unwrap();
    let outside2 = Point::new(g1_frame2.max_x + 120.0, rect_center(body1).y);
    let mods_alt = Mods {
        alt: true,
        ..MODS_NONE
    };
    h.drag_world(rect_center(body1), outside2, mods_alt);
    assert_eq!(
        h.wall.groups().group_of(&t1).as_deref(),
        Some(g1.as_str()),
        "plain Alt+body never leaves g1"
    );

    let body1 = h.wall.terminal_rect(&t1).unwrap();
    h.drag_world_with_move_mods(rect_center(body1), outside2, mods_alt, MODS_NEST);
    assert_eq!(
        h.wall.groups().group_of(&t1),
        None,
        "Alt+body drag with ⌃⌥ at release removes t1"
    );
    assert_eq!(h.wall.groups().group_of(&t2).as_deref(), Some(g1.as_str()));
    assert!(h.wall.terminal_rect(&t1).unwrap().min_x > g1_frame2.max_x);
}

/// Ungroup P1: a plain drag of a split pane outside its frame snaps back into
/// the split; holding the grouping key at release takes it out where dropped
/// while the split relays out its remaining pane.
#[test]
fn dragging_a_split_pane_outside_every_frame_removes_it() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    let t2 = h.spawn();
    h.run_ok(&format!("wall.group {t1} {t2}"));
    let g1 = h.wall.groups().group_of(&t1).unwrap();
    h.run_ok(&format!("wall.group.layout {g1} split"));
    h.run_ok("wall.snap off");
    h.run_ok(&format!("wall.group.frame {g1}"));
    h.settle();

    let g1_frame = h
        .frame()
        .groups
        .iter()
        .find(|g| g.id == g1)
        .unwrap()
        .frame_rect;
    let r1_before = h.wall.terminal_rect(&t1).unwrap();
    let outside = Point::new(g1_frame.max_x + 120.0, rect_center(g1_frame).y);
    drag_title_bar(&mut h, &t1, outside);
    assert_eq!(
        h.wall.groups().group_of(&t1).as_deref(),
        Some(g1.as_str()),
        "plain drag never leaves split"
    );
    let r1_snapped = h.wall.terminal_rect(&t1).unwrap();
    assert!(
        (r1_snapped.min_x - r1_before.min_x).abs() < 1e-6,
        "pane snapped back: {r1_before:?} -> {r1_snapped:?}"
    );

    let log = with_history_log(&mut h);
    let r2_before = h.wall.terminal_rect(&t2).unwrap();
    drag_title_bar_mods(&mut h, &t1, outside, MODS_NEST);

    assert_eq!(
        h.wall.groups().group_of(&t1),
        None,
        "split pane left its group with ⌃⌥"
    );
    assert_eq!(h.wall.groups().group_of(&t2).as_deref(), Some(g1.as_str()));
    let r1 = h.wall.terminal_rect(&t1).unwrap();
    let r2_after = h.wall.terminal_rect(&t2).unwrap();
    assert!(r1.min_x > g1_frame.max_x, "t1 stayed where dropped: {r1:?}");
    assert!(
        r2_after.width() > r2_before.width(),
        "remaining split pane expanded to fill the split: {r2_before:?} -> {r2_after:?}"
    );
    assert_eq!(
        log.steps_by("person").len(),
        1,
        "one undo step: {:?}",
        log.lines()
    );
}

/// Ungroup P1: a plain drag of a freeform member past the edge widens the
/// group and keeps it a member; holding the grouping key inside keeps it,
/// while holding the grouping key outside takes it out.
#[test]
fn dragging_a_freeform_member_outside_its_frame_removes_it_while_inside_keeps_it() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    let t2 = h.spawn();
    h.run_ok(&format!("wall.group {t1} {t2}"));
    let g1 = h.wall.groups().group_of(&t1).unwrap();
    h.run_ok(&format!("wall.group.layout {g1} freeform"));
    h.run_ok("wall.snap off");
    h.run_ok(&format!("wall.group.frame {g1}"));
    h.settle();

    // Plain drag past the edge widens the freeform group and keeps t1 a member.
    let f1_before = h
        .frame()
        .groups
        .iter()
        .find(|g| g.id == g1)
        .unwrap()
        .frame_rect;
    let past_edge = Point::new(f1_before.max_x + 120.0, rect_center(f1_before).y);
    drag_title_bar(&mut h, &t1, past_edge);
    assert_eq!(
        h.wall.groups().group_of(&t1).as_deref(),
        Some(g1.as_str()),
        "plain drag past edge keeps freeform member"
    );
    let f1_widened = h
        .frame()
        .groups
        .iter()
        .find(|g| g.id == g1)
        .unwrap()
        .frame_rect;
    assert!(
        f1_widened.max_x > f1_before.max_x + 50.0,
        "freeform frame widened around the moved member: {f1_before:?} -> {f1_widened:?}"
    );

    // Drag inside g1's frame with the grouping key held still keeps t1 in g1.
    let inside = Point::new(
        (f1_widened.min_x + f1_widened.max_x) * 0.5,
        rect_center(f1_widened).y,
    );
    assert!(f1_widened.contains(inside));
    drag_title_bar_mods(&mut h, &t1, inside, MODS_NEST);
    assert_eq!(
        h.wall.groups().group_of(&t1).as_deref(),
        Some(g1.as_str()),
        "⌃⌥ drag inside frame keeps member"
    );

    // Drag outside g1's frame with the grouping key held leaves g1.
    let f1_now = h
        .frame()
        .groups
        .iter()
        .find(|g| g.id == g1)
        .unwrap()
        .frame_rect;
    let outside = Point::new(f1_now.max_x + 140.0, rect_center(f1_now).y);
    drag_title_bar_mods(&mut h, &t1, outside, MODS_NEST);
    assert_eq!(
        h.wall.groups().group_of(&t1),
        None,
        "⌃⌥ drag outside freeform frame removes member"
    );
    assert_eq!(h.wall.groups().group_of(&t2).as_deref(), Some(g1.as_str()));
    assert!(h.wall.terminal_rect(&t1).unwrap().min_x > f1_now.max_x);
}

/// Ungroup P1 with nested groups: plain drags never leave a nested group;
/// with the grouping key held, dropping in the outer frame moves the terminal
/// one level up and dropping outside every frame leaves all groups, pruning
/// the emptied nested group and relaying out the outer group via
/// `relayout_stale`.
#[test]
fn dragging_the_last_member_out_of_a_nested_group_prunes_it_and_relays_out_outer() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    let t2 = h.spawn();
    let t3 = h.spawn();
    h.run_ok(&format!("wall.group {t1} {t2}"));
    h.run_ok(&format!("wall.group {t3}"));
    let g1 = h.wall.groups().group_of(&t1).unwrap();
    let g2 = h.wall.groups().group_of(&t3).unwrap();
    h.run_ok(&format!("wall.group.nest {g2} {g1}"));
    h.run_ok("wall.snap off");
    h.run_ok(&format!("wall.group.frame {g1}"));
    h.settle();
    // Zoom in slightly so the 2-row group's title bars stay taller than the edge-grab band.
    h.wall.pinch(640.0, 400.0, 1.4);
    h.settle();

    // Plain drags into the outer frame and outside every frame keep t3 in g2.
    let t1_center = rect_center(h.wall.terminal_rect(&t1).unwrap());
    let outer_frame = h
        .frame()
        .groups
        .iter()
        .find(|g| g.id == g1)
        .unwrap()
        .frame_rect;
    let outside = Point::new(outer_frame.max_x + 140.0, rect_center(outer_frame).y);
    drag_title_bar(&mut h, &t3, t1_center);
    assert_eq!(
        h.wall.groups().group_of(&t3).as_deref(),
        Some(g2.as_str()),
        "plain drag into outer stays in g2"
    );
    drag_title_bar(&mut h, &t3, outside);
    assert_eq!(
        h.wall.groups().group_of(&t3).as_deref(),
        Some(g2.as_str()),
        "plain drag outside stays in g2"
    );

    // ⌃⌥ drop inside the outer frame (outside g2) moves t3 one level up into g1 and prunes g2.
    drag_title_bar_mods(&mut h, &t3, t1_center, MODS_NEST);
    assert_eq!(
        h.wall.groups().group_of(&t3).as_deref(),
        Some(g1.as_str()),
        "⌃⌥ drop in outer moves one level up"
    );
    assert!(
        h.wall.groups().group(&g2).is_none(),
        "emptied nested group g2 was pruned"
    );

    // Re-nest t3 in a new child group, then ⌃⌥ drop outside every frame leaves all groups.
    h.run_ok(&format!("wall.group.remove {t3}"));
    h.run_ok(&format!("wall.group {t3}"));
    let g3 = h.wall.groups().group_of(&t3).unwrap();
    h.run_ok(&format!("wall.group.nest {g3} {g1}"));
    h.run_ok(&format!("wall.group.frame {g1}"));
    h.settle();
    h.wall.pinch(640.0, 400.0, 1.4);
    h.settle();

    let outer_frame = h
        .frame()
        .groups
        .iter()
        .find(|g| g.id == g1)
        .unwrap()
        .frame_rect;
    let outside = Point::new(outer_frame.max_x + 140.0, rect_center(outer_frame).y);
    drag_title_bar_mods(&mut h, &t3, outside, MODS_NEST);

    assert_eq!(h.wall.groups().group_of(&t3), None, "t3 is now ungrouped");
    assert!(
        h.wall.groups().group(&g3).is_none(),
        "emptied nested group g3 was pruned"
    );
    let outer = h.wall.groups().group(&g1).unwrap();
    assert_eq!(
        wall_core::split::leaves(&outer.split.as_ref().unwrap().tree),
        vec![t1.clone(), t2.clone()],
        "outer group relayed out to reclaim g3's cell"
    );
    assert!(h.wall.terminal_rect(&t3).unwrap().min_x > outer_frame.max_x);
}

/// Ungroup P3: `wall.ungroup` keeps the dissolved group's shown old members
/// selected (flat, with hidden members filtered, nested inner, and outer
/// holding a nested group).
#[test]
fn ungroup_keeps_the_dissolved_groups_shown_members_selected() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    let t2 = h.spawn();
    let t3 = h.spawn();
    let t4 = h.spawn();

    // 1. Flat group: ungrouping selects all its shown old members, replacing any prior selection.
    h.run_ok(&format!("wall.group {t1} {t2} {t3}"));
    let g1 = h.wall.groups().group_of(&t1).unwrap();
    h.run_ok(&format!("wall.select {t4}"));
    h.run_ok(&format!("wall.ungroup {g1}"));
    assert!(h.wall.groups().group(&g1).is_none());
    assert_eq!(
        h.wall.model().selection(),
        &[t1.clone(), t2.clone(), t3.clone()],
        "old members stay selected after wall.ungroup"
    );

    // 2. Hidden member is excluded from selection.
    h.run_ok(&format!("wall.group {t1} {t2} {t3}"));
    let g2 = h.wall.groups().group_of(&t1).unwrap();
    h.run_ok(&format!("wall.hide {t2}"));
    h.run_ok("wall.select none");
    h.run_ok(&format!("wall.ungroup {g2}"));
    assert_eq!(h.wall.model().selection(), &[t1.clone(), t3.clone()]);
    h.run_ok(&format!("wall.show {t2}"));

    // 3. Nested groups: ungrouping outer selects its own direct old members (not the lifted child's),
    //    and ungrouping inner selects inner's old members.
    h.run_ok(&format!("wall.group {t1} {t2}"));
    h.run_ok(&format!("wall.group {t3} {t4}"));
    let outer = h.wall.groups().group_of(&t1).unwrap();
    let inner = h.wall.groups().group_of(&t3).unwrap();
    h.run_ok(&format!("wall.group.nest {inner} {outer}"));
    h.run_ok("wall.select none");
    h.run_ok(&format!("wall.ungroup {outer}"));
    assert_eq!(
        h.wall.model().selection(),
        &[t1.clone(), t2.clone()],
        "outer's direct old members stay selected while nested child stays its own group"
    );
    assert_eq!(
        h.wall.groups().group_of(&t3).as_deref(),
        Some(inner.as_str())
    );

    h.run_ok(&format!("wall.ungroup {inner}"));
    assert_eq!(h.wall.model().selection(), &[t3, t4]);
}

#[test]
fn pane_swap_and_dock_by_title_bar_drag() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    h.key_press("d", "KeyD", MODS_META);
    let t2 = "t2".to_owned();
    h.run_ok("wall.fit");
    h.settle();

    let r1_init = h.wall.terminal_rect(&t1).expect("r1");
    let r2_init = h.wall.terminal_rect(&t2).expect("r2");
    assert!(r1_init.min_x < r2_init.min_x);

    // Drag t1's title bar over t2's center: shows drop preview, and releasing swaps panes.
    let frame0 = h.frame();
    let bar1 = frame0
        .title_bars
        .iter()
        .find(|b| b.terminal_id == t1)
        .expect("t1 bar");
    let s_from = h.screen_pt(rect_center(bar1.rect));
    let s_center2 = h.screen_pt(rect_center(r2_init));
    let down = h.ptr(s_from, Some(Button::Left), Buttons::LEFT, MODS_NONE);
    h.wall.pointer_down(&down, &h.screens);
    let mv = h.ptr(s_center2, None, Buttons::LEFT, MODS_NONE);
    h.wall.pointer_move(&mv, &h.screens);

    let mid_frame = h.frame();
    assert!(
        mid_frame.drop_preview.is_some_and(|p| p.ok),
        "dragging pane over sibling center must produce an ok drop_preview"
    );

    let up = h.ptr(s_center2, Some(Button::Left), Buttons::NONE, MODS_NONE);
    h.wall.pointer_up(&up, &h.screens);
    h.pump();

    let r1_swapped = h.wall.terminal_rect(&t1).expect("r1 swapped");
    let r2_swapped = h.wall.terminal_rect(&t2).expect("r2 swapped");
    assert!(
        r2_swapped.min_x < r1_swapped.min_x,
        "drop onto sibling center must swap panes: r2={r2_swapped:?} r1={r1_swapped:?}"
    );
    assert!(h.frame().drop_preview.is_none());

    // Drag t1's title bar onto t2's bottom edge: docks t1 below t2.
    let frame1 = h.frame();
    let bar1_b = frame1
        .title_bars
        .iter()
        .find(|b| b.terminal_id == t1)
        .expect("t1 bar");
    let bottom_zone = Point::new(
        (r2_swapped.min_x + r2_swapped.max_x) * 0.5,
        r2_swapped.min_y + (r2_swapped.max_y - r2_swapped.min_y) * 0.1,
    );
    h.drag_world(rect_center(bar1_b.rect), bottom_zone, MODS_NONE);

    let r1_docked = h.wall.terminal_rect(&t1).expect("r1 docked");
    let r2_docked = h.wall.terminal_rect(&t2).expect("r2 docked");
    assert!(
        r1_docked.max_y < r2_docked.min_y,
        "drop onto bottom edge must dock t1 below t2: r1={r1_docked:?} r2={r2_docked:?}"
    );

    // `wall.pane.move` verb swaps them vertically too.
    h.run_ok(&format!("wall.pane.move up {t1}"));
    let r1_up = h.wall.terminal_rect(&t1).expect("r1 up");
    let r2_up = h.wall.terminal_rect(&t2).expect("r2 up");
    assert!(r1_up.min_y > r2_up.max_y);
}

// ── Fullscreen (solo, group, pane zoom, text scale, refit, exit) ─────────────

#[test]
fn fullscreen_single_group_pane_zoom_text_scale_and_exit() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    h.run_ok("wall.fit");
    h.settle();

    let orig_cols = h.wall.terminal(&t1).expect("t1").cols;
    let orig_rows = h.wall.terminal(&t1).expect("t1").rows;
    let orig_pos = h.wall.terminal(&t1).expect("t1").position;
    let orig_cam = h.wall.camera().pose();

    // 1. Solo fullscreen via Cmd+Enter: elevates to FULLSCREEN_Z, shows backdrop, resizes to fill.
    h.key_press("Enter", "Enter", MODS_META);
    h.settle();

    assert!(h.wall.fullscreen().active());
    let fs_frame = h.frame();
    let backdrop = fs_frame
        .fullscreen_backdrop
        .as_ref()
        .expect("fullscreen backdrop");
    assert_eq!(backdrop.mode, FullscreenMode::Single);
    assert_eq!(backdrop.target, t1);
    let tf1 = fs_frame.terminals.iter().find(|t| t.id == t1).expect("tf1");
    assert!(tf1.fullscreen);
    assert!((tf1.z - FULLSCREEN_Z).abs() < 1e-6);
    assert!(
        fs_frame.title_bars.iter().all(|b| b.terminal_id != t1),
        "solo fullscreen hides its own title bar"
    );
    let fs_cols = tf1.cols;
    assert_ne!(fs_cols, orig_cols);

    // Text scale bigger/smaller/reset steps fullscreen cols & rows.
    h.run_ok("wall.fullscreen.text bigger");
    h.settle();
    let bigger_cols = h.wall.terminal(&t1).expect("t1").cols;
    assert!(
        bigger_cols < fs_cols,
        "bigger text should yield fewer columns: {fs_cols} -> {bigger_cols}"
    );
    h.run_ok("wall.fullscreen.text reset");
    h.settle();
    assert_eq!(h.wall.terminal(&t1).expect("t1").cols, fs_cols);

    // Docking a sidebar while in fullscreen refits the fullscreen area narrower.
    h.run_ok("wall.sidebar left");
    h.settle();
    let docked_cols = h.wall.terminal(&t1).expect("t1").cols;
    assert!(
        docked_cols < fs_cols,
        "docking sidebar during fullscreen should narrow terminal: {fs_cols} -> {docked_cols}"
    );
    h.run_ok("wall.sidebar close");
    h.settle();

    // Exit solo fullscreen via Cmd+Enter: restores original cols, rows, position, and camera.
    h.key_press("Enter", "Enter", MODS_META);
    h.settle();
    assert!(!h.wall.fullscreen().active());
    assert!(h.frame().fullscreen_backdrop.is_none());
    let restored = h.wall.terminal(&t1).expect("t1");
    assert_eq!(restored.cols, orig_cols);
    assert_eq!(restored.rows, orig_rows);
    assert!((restored.position.x - orig_pos.x).abs() < 1e-5);
    assert!((restored.position.y - orig_pos.y).abs() < 1e-5);
    assert!((h.wall.camera().pose().zoom - orig_cam.zoom).abs() < 1e-3);

    // 2. Group fullscreen on a 2-pane split, then Cmd+Shift+Enter zooms into one pane and back.
    h.key_press("d", "KeyD", MODS_META);
    let t2 = "t2".to_owned();
    h.settle();
    let gid = h.wall.groups().group_of(&t2).expect("split group");

    h.key_press("Enter", "Enter", MODS_META);
    h.settle();
    let gfs = h.frame();
    assert_eq!(
        gfs.fullscreen_backdrop.as_ref().map(|b| b.mode),
        Some(FullscreenMode::Group)
    );
    assert_eq!(
        gfs.fullscreen_backdrop.as_ref().map(|b| b.target.as_str()),
        Some(gid.as_str())
    );
    assert!(gfs.terminals.iter().all(|t| t.fullscreen));

    // Zoom into focused pane (t2) alone with Cmd+Shift+Enter.
    h.key_press("Enter", "Enter", MODS_META_SHIFT);
    h.settle();
    let pfs = h.frame();
    assert_eq!(
        pfs.fullscreen_backdrop.as_ref().map(|b| b.mode),
        Some(FullscreenMode::Single)
    );
    assert_eq!(
        pfs.fullscreen_backdrop.as_ref().map(|b| b.target.as_str()),
        Some(t2.as_str())
    );

    // Cmd+Shift+Enter again returns to the group fullscreen.
    h.key_press("Enter", "Enter", MODS_META_SHIFT);
    h.settle();
    assert_eq!(
        h.frame().fullscreen_backdrop.as_ref().map(|b| b.mode),
        Some(FullscreenMode::Group)
    );

    // Cmd+Enter exits fullscreen completely back to the canvas.
    h.key_press("Enter", "Enter", MODS_META);
    h.settle();
    assert!(!h.wall.fullscreen().active());
}

// ── Hide, show, close, and hold-to-close chord ───────────────────────────────

#[test]
fn hide_show_close_and_hold_close_chord() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    let t2 = h.spawn();
    assert_eq!(h.wall.focused_id(), Some(t2.as_str()));

    // Hide t2: leaves WallFrame.terminals, focus falls back to t1.
    h.run_ok(&format!("wall.hide {t2}"));
    assert_eq!(h.wall.focused_id(), Some(t1.as_str()));
    assert_eq!(h.frame().terminals.len(), 1);
    assert_eq!(h.frame().terminals[0].id, t1);

    // Show t2: returns to WallFrame.terminals.
    h.run_ok(&format!("wall.show {t2}"));
    assert_eq!(h.frame().terminals.len(), 2);

    // Short Cmd+X press cancelled before closeHoldMs keeps t1 alive.
    let hold_ms = h.wall.config().close_hold_ms;
    assert!(hold_ms > 50.0);
    h.kills.clear();
    h.key_press("x", "KeyX", MODS_META);
    h.now_ms += hold_ms * 0.4;
    let animating = h.wall.tick(0.016, h.now_ms);
    assert!(animating);
    let mid = h.frame();
    let progress = mid
        .terminals
        .iter()
        .find(|t| t.id == t1)
        .and_then(|t| t.close_hold_progress)
        .expect("close_hold_progress must be present while holding Cmd+X");
    assert!(progress > 0.1 && progress < 0.9);
    h.key_release("x", "KeyX", MODS_META);
    assert!(h.kills.is_empty());
    assert!(h.wall.terminal(&t1).is_some());
    assert!(h
        .frame()
        .terminals
        .iter()
        .find(|t| t.id == t1)
        .expect("t1")
        .close_hold_progress
        .is_none());

    // Holding Cmd+X past closeHoldMs emits KillTerminal and removes t1.
    h.key_press("x", "KeyX", MODS_META);
    h.now_ms += hold_ms + 50.0;
    h.wall.tick(0.016, h.now_ms);
    h.pump();
    assert_eq!(h.kills, vec![t1.clone()]);
    assert!(h.wall.terminal(&t1).is_none());
    assert_eq!(h.wall.focused_id(), Some(t2.as_str()));

    // `wall.close` closes t2 directly.
    h.run_ok(&format!("wall.close {t2}"));
    assert!(h.wall.terminal(&t2).is_none());
    assert!(h.frame().terminals.is_empty());
}

// ── Text selection, double/triple-click, copy & paste ────────────────────────

#[test]
fn text_selection_drag_double_triple_click_and_copy_paste() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    h.set_screen_lines(&t1, &["hello world foo bar", "second line here"]);
    h.run_ok("wall.fit");
    h.settle();

    // 1. Drag across "world" (row 0, cols 6..11).
    let start_w = h.cell_point(&t1, 6.1, 0.5);
    let end_w = h.cell_point(&t1, 10.9, 0.5);
    h.drag_world(start_w, end_w, MODS_NONE);

    assert_eq!(h.wall.selection_text(&t1, &h.screens), "world");
    let frame = h.frame();
    let tf = frame.terminals.iter().find(|t| t.id == t1).expect("tf");
    let sel = tf.text_selection.as_ref().expect("text_selection in frame");
    assert_eq!((sel.r0, sel.c0, sel.r1), (0, 6, 0));

    // copyOnSelect filled the selection clipboard: middle-click pastes it.
    h.pasted.clear();
    let mid_screen = h.screen_pt(h.cell_world(&t1, 2, 0));
    let mdown = h.ptr(mid_screen, Some(Button::Middle), Buttons::MIDDLE, MODS_NONE);
    h.wall.pointer_down(&mdown, &h.screens);
    let mup = h.ptr(mid_screen, Some(Button::Middle), Buttons::NONE, MODS_NONE);
    h.wall.pointer_up(&mup, &h.screens);
    h.pump();
    assert_eq!(h.pasted, vec![(t1.clone(), "world".to_owned())]);

    // 2. Double-click on "foo" (col 13, row 0) selects the word "foo".
    h.now_ms += 1_000.0; // reset click counter beyond clickRepeatMs
    let foo_pt = h.cell_world(&t1, 13, 0);
    h.click_world(foo_pt, MODS_NONE);
    h.click_world(foo_pt, MODS_NONE);
    assert_eq!(h.wall.selection_text(&t1, &h.screens), "foo");

    // 3. Triple-click on row 1 selects the full line "second line here".
    h.now_ms += 1_000.0;
    let line1_pt = h.cell_world(&t1, 3, 1);
    h.click_world(line1_pt, MODS_NONE);
    h.click_world(line1_pt, MODS_NONE);
    h.click_world(line1_pt, MODS_NONE);
    assert_eq!(h.wall.selection_text(&t1, &h.screens), "second line here");

    // 4. Copy chord (Cmd+C on Mac) emits WriteClipboard with exact selected text.
    h.clipboard.clear();
    h.key_press("c", "KeyC", MODS_META);
    assert_eq!(h.clipboard, "second line here");

    // 4b. `run_with_screens("wall.copy")` reads live updated screen text without caching Screen.
    h.set_screen_lines(&t1, &["hello world foo bar", "updated line now"]);
    h.clipboard.clear();
    let copy_reply = h.wall.run_with_screens("wall.copy", &h.screens);
    assert!(
        !copy_reply.is_err(),
        "wall.copy failed: {}",
        copy_reply.text
    );
    h.pump();
    assert_eq!(h.clipboard, "updated line now");

    // 5. `wall.paste` emits ReadClipboard -> fake backend delivers clipboard -> PasteTerminal.
    h.pasted.clear();
    h.run_ok("wall.paste");
    assert_eq!(h.pasted, vec![(t1.clone(), "updated line now".to_owned())]);

    // 6. Typing clears the text selection (selectionClearOnTyping default is true) and sends key.
    h.keys_sent.clear();
    h.key_press("z", "KeyZ", MODS_NONE);
    assert!(h.wall.selection_text(&t1, &h.screens).is_empty());
    assert!(h
        .frame()
        .terminals
        .iter()
        .find(|t| t.id == t1)
        .expect("t1")
        .text_selection
        .is_none());
    assert_eq!(h.keys_sent.len(), 1);
    assert_eq!(h.keys_sent[0].1.key, "z");

    // 7. Ctrl+C with empty selection reaches the terminal (never hijacked by copy).
    h.keys_sent.clear();
    let dec = h.key_press("c", "KeyC", MODS_CTRL);
    assert!(matches!(dec, KeyDecision::TerminalKey { .. }));
    assert_eq!(h.keys_sent.len(), 1);
    assert!(h.keys_sent[0].1.mods.contains(&"Control"));
}

// ── Program mouse reporting & Shift bypass ───────────────────────────────────

#[test]
fn mouse_reporting_program_receives_press_drag_release_while_shift_selects() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    let t2 = h.spawn();
    h.set_screen_lines(&t1, &["alpha beta gamma"]);
    h.run_ok("wall.fit");
    h.settle();

    // Enable button-event mouse tracking on t1 while t2 is focused.
    let modes = Modes {
        mouse: TermMouseTracking::Button,
        ..Default::default()
    };
    h.wall.terminal_modes(&t1, modes);
    assert_eq!(h.wall.focused_id(), Some(t2.as_str()));

    // 1. Right-click on unfocused mouse-reporting t1 opens the wall's own menu.
    let s_t1 = h.screen_pt(h.cell_world(&t1, 2, 0));
    let dec_unfocused = h.wall.context_menu(s_t1.x, s_t1.y, MODS_NONE);
    assert_eq!(dec_unfocused.verdict, Verdict::Ours);
    assert!(h.frame().menu.is_some());

    // 2. Clicking unfocused t1 focuses it WITHOUT sending a mouse press to the program.
    h.mouse_events.clear();
    h.click_world(h.cell_world(&t1, 2, 0), MODS_NONE);
    assert_eq!(h.wall.focused_id(), Some(t1.as_str()));
    assert!(
        h.mouse_events.is_empty(),
        "focusing click on unfocused mouse-reporting terminal must not forward mouse"
    );

    // 3. Right-click on now-focused mouse-reporting t1 body belongs to the program;
    //    Shift+right-click bypasses program capture and opens native/wall menu.
    let dec_focused = h.wall.context_menu(s_t1.x, s_t1.y, MODS_NONE);
    assert_eq!(dec_focused.verdict, Verdict::Program);

    // 4. Plain press + drag + release on focused t1 forwards Press, Move, Release to program.
    h.mouse_events.clear();
    let c0 = h.cell_world(&t1, 1, 0);
    let c1 = h.cell_world(&t1, 5, 0);
    h.drag_world(c0, c1, MODS_NONE);
    assert!(
        h.mouse_events.len() >= 3,
        "expected press + drag moves + release, got {:?}",
        h.mouse_events
    );
    assert_eq!(h.mouse_events[0].0, t1);
    assert_eq!(h.mouse_events[0].1.action, MouseAction::Press);
    assert_eq!(h.mouse_events[0].1.button, ProgramMouseButton::Left);
    assert!(
        h.mouse_events
            .iter()
            .any(|(_, ev)| ev.action == MouseAction::Move),
        "expected drag motion event in {:?}",
        h.mouse_events
    );
    assert_eq!(
        h.mouse_events.last().map(|(_, ev)| ev.action),
        Some(MouseAction::Release)
    );
    assert!(
        h.wall.selection_text(&t1, &h.screens).is_empty(),
        "program mouse drag must not select text"
    );

    // 5. Shift+drag bypasses program mouse and selects "beta" (cols 6..10).
    h.mouse_events.clear();
    h.drag_world(
        h.cell_point(&t1, 6.1, 0.5),
        h.cell_point(&t1, 9.9, 0.5),
        MODS_SHIFT,
    );
    assert!(
        h.mouse_events.is_empty(),
        "Shift+drag must bypass program mouse, got {:?}",
        h.mouse_events
    );
    assert_eq!(h.wall.selection_text(&t1, &h.screens), "beta");
}

// ── Restart persistence through WallStore ────────────────────────────────────

#[test]
fn state_survives_restart_through_store() {
    let storage = SharedStorage::default();
    let opts = WallOptions {
        platform: Platform::Mac,
        geometry: CellGeometry {
            stride: Point::new(0.6, 1.2),
            padding: Point::new(0.4, 0.4),
            scale_z: 1.0,
        },
        ..Default::default()
    };

    let (t3_pos, gid, t1_size, t2_size, t3_size) = {
        let mut h = Harness::with_storage(storage.clone(), "restart-scope", opts.clone());
        let t1 = h.spawn();
        let t2 = h.spawn();
        let t3 = h.spawn();
        let t_dead = h.spawn();

        // Rename t1, move & hide t3, dial config knobs, dock sidebar left, split-group t1+t2.
        h.run_ok(&format!("wall.rename {t1} editor"));
        h.run_ok(&format!("terminal.move {t3} 250.0 -120.0"));
        h.run_ok(&format!("wall.hide {t3}"));
        h.run_ok("wall.grid off");
        h.run_ok("wall.snap off");
        h.run_ok("wall.sidebar left");
        h.run_ok(&format!("wall.group {t1} {t2}"));
        let gid = h.wall.groups().group_of(&t1).expect("group for t1");
        h.run_ok(&format!("wall.group.layout {gid} split"));
        h.run_ok(&format!("wall.group.rename {gid} work"));
        h.settle();

        // Focus t1 and enter group fullscreen so fullscreen persists across restart too.
        h.run_ok(&format!("terminal.focus {t1}"));
        h.key_press("Enter", "Enter", MODS_META);
        h.settle();
        assert!(h.wall.fullscreen().active());

        // Rename t_dead so it is definitely persisted in the store before disappearing.
        h.run_ok(&format!("wall.rename {t_dead} ephemeral"));

        let t3_pos = h.wall.terminal(&t3).expect("t3").position;
        let s1 = (
            h.wall.terminal(&t1).expect("t1").cols,
            h.wall.terminal(&t1).expect("t1").rows,
        );
        let s2 = (
            h.wall.terminal(&t2).expect("t2").cols,
            h.wall.terminal(&t2).expect("t2").rows,
        );
        let s3 = (
            h.wall.terminal(&t3).expect("t3").cols,
            h.wall.terminal(&t3).expect("t3").rows,
        );
        (t3_pos, gid, s1, s2, s3)
    };

    // Fresh Wall constructed over the SAME persisted storage.
    let mut h2 = Harness::with_storage(storage, "restart-scope", opts);

    // Reconcile daemon's live list: t4 (t_dead) is gone and must be pruned.
    let pruned = h2.wall.set_live_terminals(&["t1", "t2", "t3"]);
    assert!(
        pruned.iter().any(|id| id == "t4"),
        "stale terminal t4 should be pruned on connect, pruned={pruned:?}"
    );

    // Adopt each live terminal from the daemon.
    for (id, (cols, rows)) in [("t1", t1_size), ("t2", t2_size), ("t3", t3_size)] {
        h2.screens
            .insert(id.to_owned(), Screen::new(cols as u16, rows as u16));
        h2.wall
            .terminal_appeared(TerminalAppeared::adopted(id, cols, rows));
        h2.pump();
    }
    h2.settle();

    // Every persisted attribute came back intact.
    assert_eq!(h2.wall.name_of("t1"), "editor");
    assert!(!h2.wall.config().grid_show);
    assert!(!h2.wall.config().snap);
    assert!(h2.wall.store().hidden("t3"));
    assert!((h2.wall.terminal("t3").expect("t3").position.x - t3_pos.x).abs() < 1e-5);
    assert!((h2.wall.terminal("t3").expect("t3").position.y - t3_pos.y).abs() < 1e-5);

    let frame = h2.frame();
    assert!(frame.panels.sidebar.open && frame.panels.sidebar.side == DockSide::Left);
    assert_eq!(
        h2.wall.groups().group_of("t1").as_deref(),
        Some(gid.as_str())
    );
    assert_eq!(
        h2.wall.groups().group_of("t2").as_deref(),
        Some(gid.as_str())
    );
    assert_eq!(
        h2.wall.groups().group(&gid).map(|g| g.layout),
        Some(GroupLayout::Split)
    );
    assert_eq!(
        h2.wall
            .groups()
            .name_of(&gid, &|id| Some(h2.wall.name_of(id)))
            .ok()
            .as_deref(),
        Some("work")
    );
    assert_eq!(
        frame.fullscreen_backdrop.as_ref().map(|b| b.mode),
        Some(FullscreenMode::Group),
        "saved group fullscreen must be adopted on restart"
    );
    assert_eq!(
        frame
            .fullscreen_backdrop
            .as_ref()
            .map(|b| b.target.as_str()),
        Some(gid.as_str())
    );
    assert!(
        frame.terminals.iter().all(|t| t.id != "t3"),
        "hidden terminal t3 must remain hidden after restart"
    );

    // Exiting adopted group fullscreen returns cleanly to the canvas.
    h2.key_press("Enter", "Enter", MODS_META);
    h2.settle();
    assert!(!h2.wall.fullscreen().active());
    assert!(h2.frame().fullscreen_backdrop.is_none());
}

#[test]
fn double_click_frames_pane_focus_and_other_platform_chords() {
    // 1. Double-clicking a title bar frames that terminal; double-clicking empty canvas fits all;
    //    `wall.pane.focus` walks split neighbors.
    let mut h = Harness::new();
    let t1 = h.spawn();
    h.key_press("d", "KeyD", MODS_META);
    let t2 = "t2".to_owned();
    h.run_ok("wall.fit");
    h.settle();
    let fit_zoom = h.wall.camera().zoom();

    let frame0 = h.frame();
    let bar1 = frame0
        .title_bars
        .iter()
        .find(|b| b.terminal_id == t1)
        .expect("t1 bar");
    let bar_s = h.screen_pt(rect_center(bar1.rect));
    let dbl = h.ptr(bar_s, Some(Button::Left), Buttons::NONE, MODS_NONE);
    h.wall.pointer_double_click(&dbl);
    h.settle();
    assert!(
        h.wall.camera().zoom() > fit_zoom,
        "double-clicking title bar should zoom in to frame {t1}"
    );

    // `wall.pane right` moves focus from t1 to t2.
    h.run_ok(&format!("terminal.focus {t1}"));
    assert_eq!(h.wall.focused_id(), Some(t1.as_str()));
    h.run_ok("wall.pane right");
    assert_eq!(h.wall.focused_id(), Some(t2.as_str()));

    // Double-clicking empty canvas fits all again.
    let r1 = h.wall.terminal_rect(&t1).expect("r1");
    let empty_s = h.screen_pt(Point::new(r1.min_x - 40.0, r1.max_y + 40.0));
    let dbl_empty = h.ptr(empty_s, Some(Button::Left), Buttons::NONE, MODS_NONE);
    h.wall.pointer_double_click(&dbl_empty);
    h.settle();
    assert!((h.wall.camera().zoom() - fit_zoom).abs() < 0.2);

    // 2. Non-macOS platform: the same keys, Super for ⌘ (wall chord, Super+C/V copy & paste).
    let mut linux = Harness::with_platform(Platform::Other);
    let l1 = linux.spawn();
    linux.run_ok("wall.fit");
    linux.settle();

    let mods_super = Mods {
        meta: true,
        ..MODS_NONE
    };

    // Super+D splits on non-Mac.
    linux.key_press("d", "KeyD", mods_super);
    linux.settle();
    assert!(linux.wall.terminal("t2").is_some());
    assert_eq!(linux.frame().groups.len(), 1);

    // Repaint l1's resized screen, double-click "linux", Super+C copies, Super+V pastes.
    linux.set_screen_lines(&l1, &["linux clipboard test"]);
    linux.run_ok(&format!("terminal.focus {l1}"));
    linux.now_ms += 1_000.0;
    let word_pt = linux.cell_world(&l1, 2, 0);
    linux.click_world(word_pt, MODS_NONE);
    linux.click_world(word_pt, MODS_NONE);
    linux.clipboard.clear();
    linux.key_press("c", "KeyC", mods_super);
    assert_eq!(linux.clipboard, "linux");

    linux.pasted.clear();
    linux.key_press("v", "KeyV", mods_super);
    assert_eq!(linux.pasted, vec![(l1, "linux".to_owned())]);
}

#[test]
fn disk_backed_wall_open_persists_across_instances() {
    let dir = std::env::temp_dir().join(format!("wall-scenarios-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let opts = WallOptions {
        platform: Platform::Mac,
        ..Default::default()
    };

    {
        let mut wall = Wall::open(&dir, "disk-test", opts.clone());
        wall.terminal_appeared(TerminalAppeared::new("t1", 80, 24));
        let reply = wall.run("wall.rename t1 saved-on-disk");
        assert!(!reply.is_err());
        let reply2 = wall.run("wall.grid off");
        assert!(!reply2.is_err());
    }

    {
        let mut wall2 = Wall::open(&dir, "disk-test", opts);
        wall2.set_live_terminals(&["t1"]);
        wall2.terminal_appeared(TerminalAppeared::adopted("t1", 80, 24));
        assert_eq!(wall2.name_of("t1"), "saved-on-disk");
        assert!(!wall2.config().grid_show);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

// ── Selection lifetime, preview & title from Vt::fill deltas ─────────────────

#[test]
fn selection_lifetime_across_vt_fill_scroll_rewrite_and_resize() {
    use glyph_vt::{Theme, Vt};

    let mut h = Harness::new();
    let opts_cols: u16 = 30;
    let opts_rows: u16 = 6;
    let theme = Theme::default();
    let mut vt = Vt::new(opts_cols, opts_rows, &theme);
    let mut screen = Screen::new(opts_cols, opts_rows);

    let t1 = "t1".to_owned();
    h.wall.terminal_appeared(TerminalAppeared::new(
        &t1,
        u32::from(opts_cols),
        u32::from(opts_rows),
    ));
    h.screens
        .insert(t1.clone(), Screen::new(opts_cols, opts_rows));
    h.run_ok("wall.fit");
    h.settle();

    let pump_vt = |h: &mut Harness, vt: &mut Vt, screen: &mut Screen| -> bool {
        if !vt.fill(screen) {
            return false;
        }
        let d = vt.last_fill_delta();
        let rw = d.rewritten_cols();
        let rw_len = rw
            .iter()
            .rposition(|&(lo, hi)| lo < hi)
            .map_or(0, |i| i + 1);
        let changed = h.wall.terminal_screen_filled(
            &t1,
            screen,
            ScreenFillDelta {
                resized: d.resized,
                scrolled_top: d.scrolled_top,
                within_margins: d.within_margins(),
                rewritten_cols: &rw[..rw_len],
            },
        );
        h.screens.insert(t1.clone(), screen.clone());
        h.pump();
        changed
    };

    // Populate 6 rows; row 3 holds "alpha target omega".
    vt.feed(b"line 0\r\nline 1\r\nline 2\r\nalpha target omega\r\nline 4\r\nline 5");
    pump_vt(&mut h, &mut vt, &mut screen);

    // Double-click "target" on row 3 (cols 6..12) via Wall pointer input.
    h.now_ms += 1_000.0;
    let target_pt = h.cell_world(&t1, 8, 3);
    h.click_world(target_pt, MODS_NONE);
    h.click_world(target_pt, MODS_NONE);
    assert_eq!(h.wall.selection_text(&t1, &h.screens), "target");
    let sel0 = h
        .frame()
        .terminals
        .iter()
        .find(|t| t.id == t1)
        .and_then(|t| t.text_selection.clone())
        .expect("selection active");
    assert_eq!((sel0.r0, sel0.c0, sel0.r1, sel0.c1), (3, 6, 3, 12));

    // 1. Unrelated output on the same row (cols 0..5, outside 6..12): selection survives.
    vt.feed(b"\x1b[4;1HALPHA");
    let changed_unrelated = pump_vt(&mut h, &mut vt, &mut screen);
    assert!(
        !changed_unrelated,
        "unrelated edit with unchanged preview/title should report no wall state change"
    );
    assert_eq!(h.wall.selection_text(&t1, &h.screens), "target");
    assert_eq!(
        h.frame()
            .terminals
            .iter()
            .find(|t| t.id == t1)
            .and_then(|t| t.text_selection.as_ref())
            .map(|s| (s.r0, s.c0, s.r1, s.c1)),
        Some((3, 6, 3, 12))
    );

    // 2. Whole-screen scroll by 2 lines: selection shifts row 3 -> row 1 and Cmd+C copies "target".
    vt.feed(b"\x1b[6;1H\r\nline 6\r\nline 7");
    assert!(pump_vt(&mut h, &mut vt, &mut screen));
    assert_eq!(h.wall.selection_text(&t1, &h.screens), "target");
    assert_eq!(
        h.frame()
            .terminals
            .iter()
            .find(|t| t.id == t1)
            .and_then(|t| t.text_selection.as_ref())
            .map(|s| (s.r0, s.c0, s.r1, s.c1)),
        Some((1, 6, 1, 12))
    );
    h.clipboard.clear();
    h.key_press("c", "KeyC", MODS_META);
    assert_eq!(h.clipboard, "target");

    // 3. Rewriting a cell inside the selection (row 1, col 8: 'r' -> 'R') clears it.
    vt.feed(b"\x1b[2;9HR");
    assert!(pump_vt(&mut h, &mut vt, &mut screen));
    assert!(h.wall.selection_text(&t1, &h.screens).is_empty());
    assert!(h
        .frame()
        .terminals
        .iter()
        .find(|t| t.id == t1)
        .expect("t1")
        .text_selection
        .is_none());

    // 4. Scrolling a selection past row 0 off the top clears it.
    h.now_ms += 1_000.0;
    let omega_pt = h.cell_world(&t1, 15, 1);
    h.click_world(omega_pt, MODS_NONE);
    h.click_world(omega_pt, MODS_NONE);
    assert_eq!(h.wall.selection_text(&t1, &h.screens), "omega");
    vt.feed(b"\x1b[6;1H\r\nline 8\r\nline 9");
    assert!(pump_vt(&mut h, &mut vt, &mut screen));
    assert!(h.wall.selection_text(&t1, &h.screens).is_empty());

    // 5. Margin scroll (`DECSTBM` rows 4..6): row 0 survives, row 4 clears.
    vt.feed(b"\x1b[1;1Hpinned header\x1b[5;1Hinside margin");
    pump_vt(&mut h, &mut vt, &mut screen);
    h.now_ms += 1_000.0;
    let header_pt = h.cell_world(&t1, 2, 0);
    h.click_world(header_pt, MODS_NONE);
    h.click_world(header_pt, MODS_NONE);
    assert_eq!(h.wall.selection_text(&t1, &h.screens), "pinned");
    vt.feed(b"\x1b[4;6r\x1b[6;1H\n\x1b[r");
    pump_vt(&mut h, &mut vt, &mut screen);
    assert_eq!(h.wall.selection_text(&t1, &h.screens), "pinned");

    // 6. Terminal resize via Vt::resize + fill delta clears active selection.
    vt.resize(40, 8);
    assert!(pump_vt(&mut h, &mut vt, &mut screen));
    assert!(h.wall.selection_text(&t1, &h.screens).is_empty());
    assert!(h
        .frame()
        .terminals
        .iter()
        .find(|t| t.id == t1)
        .expect("t1")
        .text_selection
        .is_none());
}

#[test]
fn screen_fill_updates_preview_and_adopted_title_only_when_changed() {
    use glyph_vt::{Theme, Vt};

    let mut h = Harness::new();
    let theme = Theme::default();
    let mut vt = Vt::new(40, 6, &theme);
    let mut screen = Screen::new(40, 6);

    // Connect order as app.rs uses it: set_live_terminals -> adopted -> set_connected(true).
    h.wall.set_live_terminals(&["t1"]);
    h.wall
        .terminal_appeared(TerminalAppeared::adopted("t1", 40, 6));
    assert!(!h.wall.snapshot().connected);
    h.wall.set_connected(true);
    assert!(h.wall.snapshot().connected);
    assert_eq!(h.wall.name_of("t1"), "t1");
    assert_eq!(h.wall.terminal("t1").expect("t1").preview, "");

    // Adopted terminal's initial Repaint carries an OSC title and visible lines with trailing blanks.
    vt.feed(b"\x1b]2;user@host: /srv/api\x07booting...\r\n  Listening on :8080   \r\n\r\n");
    assert!(vt.fill(&mut screen));
    let d = vt.last_fill_delta();
    assert!(h.wall.terminal_screen_filled(
        "t1",
        &screen,
        ScreenFillDelta {
            resized: d.resized,
            scrolled_top: d.scrolled_top,
            within_margins: d.within_margins(),
            rewritten_cols: d.rewritten_cols(),
        },
    ));

    // Title bar shortened the OSC title; preview captured the last non-blank line trimmed.
    assert_eq!(h.wall.name_of("t1"), "/srv/api");
    assert_eq!(
        h.wall.terminal("t1").expect("t1").preview,
        "Listening on :8080"
    );
    assert_eq!(h.wall.snapshot().terminals[0].preview, "Listening on :8080");
    assert_eq!(
        h.frame()
            .title_bars
            .iter()
            .find(|b| b.terminal_id == "t1")
            .map(|b| b.text.as_str()),
        Some("/srv/api")
    );

    // Drain effects and record model generation: a cursor-only move must NOT mark wall state changed.
    let _ = h.wall.drain_effects();
    let gen_before = h.wall.model().generation();
    vt.feed(b"\x1b[1;1H");
    assert!(vt.fill(&mut screen));
    let d2 = vt.last_fill_delta();
    let rw2 = d2.rewritten_cols();
    let rw2_len = rw2
        .iter()
        .rposition(|&(lo, hi)| lo < hi)
        .map_or(0, |i| i + 1);
    assert!(!h.wall.terminal_screen_filled(
        "t1",
        &screen,
        ScreenFillDelta {
            resized: d2.resized,
            scrolled_top: d2.scrolled_top,
            within_margins: d2.within_margins(),
            rewritten_cols: &rw2[..rw2_len],
        },
    ));
    assert_eq!(h.wall.model().generation(), gen_before);
    assert!(h.wall.drain_effects().is_empty());

    // A new bottom non-blank line updates preview; clearing OSC title reverts bar name to id.
    vt.feed(b"\x1b[4;1Hready for traffic\x1b]2;\x07");
    assert!(vt.fill(&mut screen));
    let d3 = vt.last_fill_delta();
    assert!(h.wall.terminal_screen_filled(
        "t1",
        &screen,
        ScreenFillDelta {
            resized: d3.resized,
            scrolled_top: d3.scrolled_top,
            within_margins: d3.within_margins(),
            rewritten_cols: d3.rewritten_cols(),
        },
    ));
    assert_eq!(
        h.wall.terminal("t1").expect("t1").preview,
        "ready for traffic"
    );
    assert_eq!(h.wall.name_of("t1"), "t1");

    // An out-of-band Event::Title is not clobbered by subsequent fills whose Screen.title stays "".
    h.wall.terminal_title("t1", "daemon-title");
    assert_eq!(h.wall.name_of("t1"), "daemon-title");
    vt.feed(b"\x1b[5;1Hnext line");
    assert!(vt.fill(&mut screen));
    let d4 = vt.last_fill_delta();
    assert!(h.wall.terminal_screen_filled(
        "t1",
        &screen,
        ScreenFillDelta {
            resized: d4.resized,
            scrolled_top: d4.scrolled_top,
            within_margins: d4.within_margins(),
            rewritten_cols: d4.rewritten_cols(),
        },
    ));
    assert_eq!(h.wall.terminal("t1").expect("t1").preview, "next line");
    assert_eq!(h.wall.name_of("t1"), "daemon-title");
}

// ── Panel/smoke findings (a)-(e) ─────────────────────────────────────────────

#[test]
fn verbs_palette_focus_without_framing_and_agent_follow() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    let t2 = h.spawn();
    h.run_ok("wall.fit");
    h.settle();

    // (a1) wall.palette toggle|open|close
    assert!(!h.wall.palette_open());
    assert!(!h.frame().palette_open);
    h.run_ok("wall.palette toggle");
    assert!(h.wall.palette_open());
    assert!(h.frame().palette_open);
    h.run_ok("wall.palette open");
    assert!(h.wall.palette_open());
    h.run_ok("wall.palette close");
    assert!(!h.wall.palette_open());
    assert!(h.wall.run("wall.palette sideways").is_err());

    // (a2) wall.focus <id> focuses & raises without moving or easing the camera.
    assert_eq!(h.wall.focused_id(), Some(t2.as_str()));
    let cam_before = h.wall.camera().pose();
    h.run_ok(&format!("wall.focus {t1}"));
    assert_eq!(h.wall.focused_id(), Some(t1.as_str()));
    assert_eq!(
        h.wall.camera().pose(),
        cam_before,
        "wall.focus must not move the camera"
    );
    assert!(
        h.wall.camera().target().is_none(),
        "wall.focus must not start a camera ease (unlike wall.reveal)"
    );
    assert!(
        h.wall.terminal(&t1).expect("t1").z > h.wall.terminal(&t2).expect("t2").z,
        "wall.focus must still raise the focused terminal"
    );

    // (a3) wall.agent.follow <id> [tail|on|off|toggle]
    assert!(h.wall.agent_stick_bottom(&t1));
    h.run_ok(&format!("wall.agent.follow {t1} off"));
    assert!(!h.wall.agent_stick_bottom(&t1));
    h.run_ok(&format!("wall.agent.follow {t1}"));
    assert!(h.wall.agent_stick_bottom(&t1));
    h.run_ok(&format!("wall.agent.follow {t1} toggle"));
    assert!(!h.wall.agent_stick_bottom(&t1));
    h.run_ok(&format!("wall.agent.follow {t1} on"));
    assert!(h.wall.agent_stick_bottom(&t1));
    assert!(h.wall.run(format!("wall.agent.follow {t1} bogus")).is_err());
}

#[test]
fn accessors_expose_bus_snapshot_and_platform() {
    use wall_core::bus::{AgentRecord, AgentsSnapshot};

    let mut mac = Harness::with_platform(Platform::Mac);
    assert_eq!(mac.wall.platform(), Platform::Mac);
    assert!(mac.wall.bus_snapshot().is_none());

    let linux = Harness::with_platform(Platform::Other);
    assert_eq!(linux.wall.platform(), Platform::Other);

    let snap = AgentsSnapshot {
        gen: 7,
        host: Some("laptop-2".to_owned()),
        dirs: vec!["/tmp/agents".to_owned()],
        agents: vec![AgentRecord {
            name: "wall-lead".to_owned(),
            host: Some("laptop-2".to_owned()),
            live: true,
            status: Some("processing".to_owned()),
            attached: Some(true),
            detail: Some("integrating".to_owned()),
            cwd: Some("/home/user/localdev/glyph3d-rs".to_owned()),
            ..AgentRecord::default()
        }],
        ..AgentsSnapshot::default()
    };
    mac.wall.set_bus_snapshot(Some(snap.clone()), "");
    assert_eq!(mac.wall.bus_snapshot(), Some(&snap));
    assert_eq!(mac.wall.bus_reason(), "");

    let projected = mac.wall.sidebar_bus_snapshot();
    assert_eq!(projected.host, "laptop-2");
    assert_eq!(projected.agents.len(), 1);
    assert_eq!(projected.agents[0].name, "wall-lead");
    assert_eq!(projected.agents[0].status, "processing");
    assert!(projected.agents[0].live);
}

#[test]
fn wheel_over_unfocused_terminal_covering_focused_pans_and_scroll_sign_matches_js() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    let t2 = h.spawn();
    h.run_ok("wall.snap off");
    h.run_ok("wall.fit");
    h.settle();

    // Focus t1 so it is active, then verify scroll sign:
    // negative DOM delta_y (scroll up) emits POSITIVE lines (+ = up into scrollback history),
    // positive DOM delta_y (scroll down) emits NEGATIVE lines (- = down toward live).
    h.run_ok(&format!("wall.focus {t1}"));
    let t1_center = rect_center(h.wall.terminal_rect(&t1).expect("t1 rect"));
    let t1_screen = h.screen_pt(t1_center);

    h.scrolls.clear();
    h.now_ms += 400.0;
    h.wall.wheel(&WheelEvent {
        x: t1_screen.x,
        y: t1_screen.y,
        delta_x: 0.0,
        delta_y: -120.0,
        delta_mode: DeltaMode::Pixel,
        mods: MODS_NONE,
        time_ms: h.now_ms,
    });
    h.settle();
    assert!(
        !h.scrolls.is_empty() && h.scrolls.iter().all(|(id, lines)| id == &t1 && *lines > 0),
        "wheel up (delta_y < 0) must emit positive lines (+ = up into history), got {:?}",
        h.scrolls
    );

    h.scrolls.clear();
    h.now_ms += 400.0;
    h.wall.wheel(&WheelEvent {
        x: t1_screen.x,
        y: t1_screen.y,
        delta_x: 0.0,
        delta_y: 120.0,
        delta_mode: DeltaMode::Pixel,
        mods: MODS_NONE,
        time_ms: h.now_ms,
    });
    h.settle();
    assert!(
        !h.scrolls.is_empty() && h.scrolls.iter().all(|(id, lines)| id == &t1 && *lines < 0),
        "wheel down (delta_y > 0) must emit negative lines (- = down toward live), got {:?}",
        h.scrolls
    );

    // Exact occlusion repro: drag unfocused t2's title bar directly over focused t1 so t2 rises
    // above t1 while t1 remains focused.
    let bar2 = h
        .frame()
        .title_bars
        .into_iter()
        .find(|b| b.terminal_id == t2)
        .expect("t2 title bar");
    let r1 = h.wall.terminal_rect(&t1).expect("t1 rect");
    let r2 = h.wall.terminal_rect(&t2).expect("t2 rect");
    let drag_from = rect_center(bar2.rect);
    let drag_to = Point::new(
        drag_from.x + (r1.min_x - r2.min_x),
        drag_from.y + (r1.max_y - r2.max_y),
    );
    h.drag_world(drag_from, drag_to, MODS_NONE);

    assert_eq!(
        h.wall.focused_id(),
        Some(t1.as_str()),
        "dragging t2's title bar must keep t1 focused"
    );
    assert!(
        h.wall.terminal(&t2).expect("t2").z > h.wall.terminal(&t1).expect("t1").z,
        "dragged t2 must sit above focused t1"
    );

    // Wheel over t1's center (now covered by unfocused t2): must pan canvas, NOT scroll t1.
    let covered_screen = h.screen_pt(rect_center(h.wall.terminal_rect(&t1).expect("t1")));
    let cam_before = h.wall.camera().pose();
    h.scrolls.clear();
    h.now_ms += 400.0;
    h.wall.wheel(&WheelEvent {
        x: covered_screen.x,
        y: covered_screen.y,
        delta_x: 0.0,
        delta_y: -120.0,
        delta_mode: DeltaMode::Pixel,
        mods: MODS_NONE,
        time_ms: h.now_ms,
    });
    h.settle();
    assert!(
        h.scrolls.is_empty(),
        "wheel over unfocused t2 covering focused t1 must NOT scroll hidden t1, got {:?}",
        h.scrolls
    );
    assert_ne!(
        h.wall.camera().pose(),
        cam_before,
        "wheel over unfocused covering terminal must pan the canvas"
    );
}

#[test]
fn agent_jump_live_and_terminal_scroll_live_emit_scroll_live_effect() {
    let mut h = Harness::new();
    let t1 = h.spawn();

    // `wall.agent.jump <id> live` emits ScrollTerminalLive (not a no-op 0-line delta).
    h.scrolls.clear();
    h.scroll_lives.clear();
    h.run_ok(&format!("wall.agent.jump {t1} live"));
    assert!(
        h.scrolls.is_empty(),
        "jump live must not emit zero-line delta"
    );
    assert_eq!(h.scroll_lives, vec![t1.clone()]);

    // `terminal.scroll <id> live` also emits ScrollTerminalLive.
    h.scroll_lives.clear();
    h.run_ok(&format!("terminal.scroll {t1} live"));
    assert_eq!(h.scroll_lives, vec![t1.clone()]);

    // While on alternate screen, `wall.agent.jump <id> live` refuses cleanly.
    h.scroll_lives.clear();
    h.wall.terminal_modes(
        &t1,
        Modes {
            alt_screen: true,
            ..Default::default()
        },
    );
    let reply = h.wall.run(format!("wall.agent.jump {t1} live"));
    assert!(
        reply.is_err(),
        "jump live should refuse on alternate screen"
    );
    assert!(reply.text.contains("alternate screen"));
    h.pump();
    assert!(h.scroll_lives.is_empty());
}

// ── Round 3: WallFrame chrome enrichments (describe.rs) ──────────────────────

#[test]
fn frame_title_bar_and_map_label_expose_structured_agent_status() {
    let mut h = Harness::new();
    let plain = h.spawn();

    // Unattached terminal has no attached_agent / agent_status and `name == text`.
    let f0 = h.frame();
    let plain_bar = f0
        .title_bars
        .iter()
        .find(|b| b.terminal_id == plain)
        .expect("plain title bar");
    assert_eq!(plain_bar.name, plain);
    assert_eq!(plain_bar.text, plain);
    assert_eq!(plain_bar.attached_agent, None);
    assert_eq!(plain_bar.agent_status, None);

    // Populate a live rmuxai bus agent and attach a terminal to it.
    let make_snap = |status: &str| AgentsSnapshot {
        gen: 1,
        host: Some("local".to_owned()),
        agents: vec![AgentRecord {
            name: "build-bot".to_owned(),
            host: Some("local".to_owned()),
            live: true,
            status: Some(status.to_owned()),
            ..Default::default()
        }],
        ..Default::default()
    };
    h.wall.set_bus_snapshot(Some(make_snap("waiting")), "");
    h.run_ok("wall.attach build-bot");
    let attached_id = h
        .wall
        .model()
        .order()
        .iter()
        .find(|id| id.as_str() != plain.as_str())
        .expect("attached terminal spawned")
        .clone();

    let f1 = h.frame();
    let bar = f1
        .title_bars
        .iter()
        .find(|b| b.terminal_id == attached_id)
        .expect("attached title bar");
    assert_eq!(bar.name, "build-bot@local");
    assert_eq!(bar.text, "build-bot@local · waiting");
    assert_eq!(bar.attached_agent.as_deref(), Some("build-bot@local"));
    assert_eq!(bar.agent_status, Some(AgentStatus::Waiting));
    // The terminal frame carries the same status for its border; the plain one has none.
    let term_status = |f: &wall_core::wall::WallFrame, id: &str| {
        f.terminals
            .iter()
            .find(|t| t.id == id)
            .expect("terminal frame")
            .agent_status
    };
    assert_eq!(term_status(&f1, &attached_id), Some(AgentStatus::Waiting));
    assert_eq!(term_status(&f1, &plain), None);

    // Even when a custom name itself contains ` · `, `name` stays distinct from `agent_status`.
    h.run_ok(&format!("wall.rename {attached_id} \"job · waiting\""));
    let f2 = h.frame();
    let renamed_bar = f2
        .title_bars
        .iter()
        .find(|b| b.terminal_id == attached_id)
        .expect("renamed title bar");
    assert_eq!(renamed_bar.name, "job · waiting");
    assert_eq!(renamed_bar.text, "job · waiting · waiting");
    assert_eq!(renamed_bar.agent_status, Some(AgentStatus::Waiting));

    // Zoom far out so terminals hand off to map labels: MapLabelFrame carries the same structured fields.
    h.wall.pinch(700.0, 450.0, 0.05);
    let f_far = h.frame();
    let ml = f_far
        .map_labels
        .iter()
        .find(|m| m.terminal_id == attached_id)
        .expect("attached map label");
    assert_eq!(ml.name, "job · waiting");
    assert_eq!(ml.text, "job · waiting · waiting");
    assert_eq!(ml.attached_agent.as_deref(), Some("build-bot@local"));
    assert_eq!(ml.agent_status, Some(AgentStatus::Waiting));

    // Updating the bus status flips agent_status cleanly on both title bars and map labels.
    h.wall.set_bus_snapshot(Some(make_snap("processing")), "");
    let f_proc = h.frame();
    let ml_proc = f_proc
        .map_labels
        .iter()
        .find(|m| m.terminal_id == attached_id)
        .expect("processing map label");
    assert_eq!(ml_proc.name, "job · waiting");
    assert_eq!(ml_proc.text, "job · waiting · processing");
    assert_eq!(ml_proc.agent_status, Some(AgentStatus::Processing));
    // Zoomed out, the window still carries its status for the border.
    assert_eq!(
        term_status(&f_proc, &attached_id),
        Some(AgentStatus::Processing)
    );

    // A panel that isn't live wears its own card, not the status border.
    h.wall.terminal_conn_state(
        &attached_id,
        wall_core::conn::PanelConnState::Reconnecting {
            reason: wall_core::conn::ReconnectReason::Waking,
            host: None,
        },
    );
    assert_eq!(term_status(&h.frame(), &attached_id), None);
    h.wall.terminal_conn_state(
        &attached_id,
        wall_core::conn::PanelConnState::Live {
            instance: String::new(),
            generation: 0,
        },
    );
    assert_eq!(
        term_status(&h.frame(), &attached_id),
        Some(AgentStatus::Processing)
    );
    // A stale feed's "processing" may be long over: no border until it is fresh again.
    h.wall.set_bus_stale(Some(wall_core::sidebar::BusStale {
        since_ms: 1,
        clock: "00:00".to_owned(),
    }));
    assert_eq!(term_status(&h.frame(), &attached_id), None);
    h.wall.set_bus_stale(None);
    assert_eq!(
        term_status(&h.frame(), &attached_id),
        Some(AgentStatus::Processing)
    );
}

#[test]
fn frame_group_hovered_tracks_pointer_over_group_header() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    let t2 = h.spawn();
    h.run_ok(&format!("wall.group {t1} {t2}"));
    let gid = h
        .wall
        .groups()
        .ids()
        .into_iter()
        .next()
        .expect("created group");
    h.run_ok("wall.fit");
    h.settle();

    // Initially neither hovered.
    let f0 = h.frame();
    let g0 = f0.groups.iter().find(|g| g.id == gid).expect("group frame");
    assert!(!g0.hovered);
    assert_eq!(h.wall.hovered_group_id(), None);

    // Move pointer over the group's header strip -> GroupFrame::hovered becomes true.
    let header_screen = h.screen_pt(rect_center(g0.header_rect));
    h.now_ms += 16.0;
    h.wall.pointer_move(
        &PointerEvent {
            x: header_screen.x,
            y: header_screen.y,
            button: None,
            buttons: Buttons::NONE,
            mods: MODS_NONE,
            time_ms: h.now_ms,
            ..Default::default()
        },
        &h.screens,
    );
    let f1 = h.frame();
    let g1 = f1.groups.iter().find(|g| g.id == gid).expect("group frame");
    assert!(
        g1.hovered,
        "hovering group header must set GroupFrame::hovered"
    );
    assert_eq!(h.wall.hovered_group_id(), Some(gid.as_str()));
    assert_eq!(h.wall.cursor(), CursorIcon::Move);

    // Moving onto a member terminal body clears group hover and sets terminal hover.
    let body_screen = h.screen_pt(rect_center(h.wall.terminal_rect(&t1).expect("t1 rect")));
    h.now_ms += 16.0;
    h.wall.pointer_move(
        &PointerEvent {
            x: body_screen.x,
            y: body_screen.y,
            button: None,
            buttons: Buttons::NONE,
            mods: MODS_NONE,
            time_ms: h.now_ms,
            ..Default::default()
        },
        &h.screens,
    );
    let f2 = h.frame();
    let g2 = f2.groups.iter().find(|g| g.id == gid).expect("group frame");
    assert!(
        !g2.hovered,
        "moving off header onto terminal must clear group hover"
    );
    assert_eq!(h.wall.hovered_group_id(), None);
    assert_eq!(h.wall.hovered_id(), Some(t1.as_str()));

    // Entering fullscreen also suppresses group hover.
    h.now_ms += 16.0;
    h.wall.pointer_move(
        &PointerEvent {
            x: header_screen.x,
            y: header_screen.y,
            button: None,
            buttons: Buttons::NONE,
            mods: MODS_NONE,
            time_ms: h.now_ms,
            ..Default::default()
        },
        &h.screens,
    );
    assert_eq!(h.wall.hovered_group_id(), Some(gid.as_str()));
    h.run_ok(&format!("wall.fullscreen on {gid}"));
    h.settle();
    let f_fs = h.frame();
    assert!(
        f_fs.groups.iter().all(|g| !g.hovered),
        "fullscreen must not report any group header as hovered"
    );
}

#[test]
fn frame_fullscreen_backdrop_exposes_opacity_and_cutouts_for_single_split_and_tile() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    let t2 = h.spawn();
    h.run_ok(&format!("wall.group {t1} {t2}"));
    let gid = h
        .wall
        .groups()
        .ids()
        .into_iter()
        .next()
        .expect("created group");

    // 1. Single-pane fullscreen: opacity = BACKDROP_OPACITY (0.9), single cutout = body_rect.
    h.run_ok(&format!("wall.fullscreen.pane on {t1}"));
    h.settle();
    let f_single = h.frame();
    let veil_single = f_single
        .fullscreen_backdrop
        .as_ref()
        .expect("single fullscreen backdrop");
    assert_eq!(veil_single.mode, FullscreenMode::Single);
    assert!((veil_single.opacity - BACKDROP_OPACITY).abs() < 1e-12);
    let t1_body = f_single
        .terminals
        .iter()
        .find(|t| t.id == t1)
        .expect("t1")
        .body_rect;
    assert_eq!(veil_single.cutouts, vec![t1_body]);
    h.run_ok("wall.fullscreen off");
    h.settle();

    // 2. Group Tile fullscreen: one cutout per elevated member (body + visible title bar).
    h.run_ok(&format!("wall.fullscreen on {gid}"));
    h.settle();
    let f_tile = h.frame();
    let veil_tile = f_tile
        .fullscreen_backdrop
        .as_ref()
        .expect("tile fullscreen backdrop");
    assert_eq!(veil_tile.mode, FullscreenMode::Group);
    assert!((veil_tile.opacity - BACKDROP_OPACITY).abs() < 1e-12);
    assert_eq!(
        veil_tile.cutouts.len(),
        2,
        "tile group fullscreen must emit one cutout per elevated member"
    );
    for id in [&t1, &t2] {
        let body = f_tile
            .terminals
            .iter()
            .find(|t| t.id == *id)
            .expect("term")
            .body_rect;
        let bar = f_tile
            .title_bars
            .iter()
            .find(|b| b.terminal_id == *id)
            .expect("bar")
            .rect;
        let expected = union_rect(&[body, bar]).expect("window rect");
        assert!(
            veil_tile.cutouts.contains(&expected),
            "tile cutout for {id} should equal body+bar union {expected:?}, got {:?}",
            veil_tile.cutouts
        );
    }
    h.run_ok("wall.fullscreen off");
    h.settle();

    // 3. Group Split fullscreen (bars ON): single union cutout spanning both panes + bars.
    h.run_ok(&format!("wall.group.layout {gid} split"));
    h.run_ok(&format!("wall.group.bars {gid} on"));
    h.run_ok(&format!("wall.fullscreen on {gid}"));
    h.settle();
    let f_split_bars = h.frame();
    let veil_split_bars = f_split_bars
        .fullscreen_backdrop
        .as_ref()
        .expect("split fullscreen backdrop");
    assert_eq!(
        veil_split_bars.cutouts.len(),
        1,
        "split group fullscreen must merge elevated panes into one cutout rect"
    );
    let split_win_rects: Vec<Rect> = [&t1, &t2]
        .iter()
        .map(|id| {
            let body = f_split_bars
                .terminals
                .iter()
                .find(|t| t.id == **id)
                .expect("term")
                .body_rect;
            let bar = f_split_bars
                .title_bars
                .iter()
                .find(|b| b.terminal_id == **id)
                .expect("bar")
                .rect;
            union_rect(&[body, bar]).expect("win")
        })
        .collect();
    let expected_union_bars = union_rect(&split_win_rects).expect("split union");
    assert_eq!(veil_split_bars.cutouts, vec![expected_union_bars]);

    // 4. Group Split fullscreen (bars OFF): single union cutout spanning body rects only.
    h.run_ok(&format!("wall.group.bars {gid} off"));
    h.settle();
    let f_split_nobars = h.frame();
    let veil_split_nobars = f_split_nobars
        .fullscreen_backdrop
        .as_ref()
        .expect("split no-bars backdrop");
    let body_union = union_rect(&[
        f_split_nobars
            .terminals
            .iter()
            .find(|t| t.id == t1)
            .expect("t1")
            .body_rect,
        f_split_nobars
            .terminals
            .iter()
            .find(|t| t.id == t2)
            .expect("t2")
            .body_rect,
    ])
    .expect("body union");
    assert_eq!(veil_split_nobars.cutouts, vec![body_union]);
}

#[test]
fn frame_status_notice_tracks_termd_lifecycle_independently_of_transient_notice() {
    let mut h = Harness::new();
    let t1 = h.spawn();

    // Initially no daemon notice.
    assert_eq!(h.frame().status_notice, None);

    let ok_doc = serde_json::json!({
        "daemon": { "version": "g3d-termd/0.2.0", "engine": "glyph-vt/0.1", "ns": "test", "started_at": 100 },
        "terminals": [{ "id": t1, "cols": 100, "rows": 30, "flow": "ok", "subscribers": [] }]
    });

    // Missing `paste` feature -> Red `Lacks` notice.
    h.wall.on_termd_welcome("inst-1", &["key"], 100);
    h.wall
        .on_termd_status(ok_doc.clone(), 100)
        .expect("status ok");
    let lacks = h
        .frame()
        .status_notice
        .expect("missing paste op must produce Lacks notice");
    assert_eq!(lacks.kind, NoticeKind::Lacks);
    assert_eq!(lacks.tone, StatusTone::Red);
    assert!(!lacks.dismiss);
    assert!(lacks.text.contains("paste"));

    // Full protocol 1.2 handshake clears Lacks.
    h.wall.on_termd_welcome("inst-1", &["key", "paste"], 200);
    h.wall.on_termd_status(ok_doc, 200).expect("status ok");
    assert_eq!(h.frame().status_notice, None);

    // Disconnect -> Restarting: Amber notice appears immediately (zero 400 ms delay) and stays
    // Restarting with zero 5 s escalation timer; only an explicit unsafe-socket event enters Unreachable.
    h.wall.on_termd_disconnected(false, 1_000);
    let restarting = h
        .frame()
        .status_notice
        .expect("restarting notice should appear immediately on disconnect");
    assert_eq!(restarting.kind, NoticeKind::Restarting);
    assert_eq!(restarting.tone, StatusTone::Amber);
    assert!(!restarting.dismiss);

    h.wall.tick(5.0, 6_500.0);
    h.wall.tick(5.0, 11_500.0);
    let still_restarting = h
        .frame()
        .status_notice
        .expect("restarting must not timer-escalate to Unreachable");
    assert_eq!(still_restarting.kind, NoticeKind::Restarting);
    assert_eq!(still_restarting.tone, StatusTone::Amber);

    h.wall.on_termd_socket_unreachable(12_000);
    let unreachable = h
        .frame()
        .status_notice
        .expect("explicit socket_unreachable enters Unreachable");
    assert_eq!(unreachable.kind, NoticeKind::Unreachable);
    assert_eq!(unreachable.tone, StatusTone::Red);
    assert!(!unreachable.dismiss);

    // Brain failed -> Red Failed notice.
    h.wall.on_termd_brain_failed(7_000);
    let failed = h.frame().status_notice.expect("Failed notice");
    assert_eq!(failed.kind, NoticeKind::Failed);
    assert_eq!(failed.tone, StatusTone::Red);
    assert!(!failed.dismiss);

    // Socket absent after live shells -> sticky dismissible Red Lost notice, coexisting with transient notice.
    h.wall.on_termd_socket_absent(8_000);
    h.wall.deliver_clipboard(&t1, "");
    let f_both = h.frame();
    assert!(
        f_both
            .notice
            .as_deref()
            .is_some_and(|s| s.contains("clipboard")),
        "transient wall notice must remain intact alongside status_notice"
    );
    let lost = f_both.status_notice.expect("Lost status notice");
    assert_eq!(lost.kind, NoticeKind::Lost);
    assert_eq!(lost.tone, StatusTone::Red);
    assert!(lost.dismiss, "Lost status notice must be dismissible");

    // Dismissing clears status_notice without clearing the transient notice.
    assert!(h.wall.dismiss_termd_lost());
    assert_eq!(h.frame().status_notice, None);
    assert!(h.frame().notice.is_some());

    // A namespace that leaves on purpose with a shell in it (`g3d stop`): its last document
    // says `exiting` and which way, the connection ends for good, and the Lost notice is in
    // the very next frame saying so, no clock tick between.
    let live_doc = serde_json::json!({
        "daemon": { "ns": "test", "exiting": false },
        "terminals": [{ "id": t1, "cols": 100, "rows": 30, "flow": "ok", "subscribers": [] }]
    });
    h.wall.on_termd_status(live_doc, 9_000).expect("status ok");
    assert_eq!(h.frame().status_notice, None);
    h.wall
        .on_termd_status(
            serde_json::json!({
                "daemon": { "ns": "test", "exiting": true, "exit_reason": "stop" },
                "terminals": []
            }),
            9_400,
        )
        .expect("status ok");
    h.wall.on_termd_gone(9_401);
    let left = h.frame().status_notice.expect("Lost notice at once");
    assert_eq!(left.kind, NoticeKind::Lost);
    assert!(left.dismiss);
    assert_eq!(
        left.text,
        "termd stopped: the shells in namespace \"rs-wall\" ended with it · a new terminal starts a fresh termd"
    );
    assert!(h.wall.dismiss_termd_lost());
    assert_eq!(h.frame().status_notice, None);

    // Epoch-ms timestamps combined with clamped dt (1/30 s) must advance by real wall-clock delta
    // for explicit `Unreachable` spans, while `Restarting` stays Amber with zero timer escalation.
    let epoch_base: u64 = 1_795_000_000_000;
    let ok_doc2 = serde_json::json!({
        "daemon": { "version": "g3d-termd/0.2.0", "engine": "glyph-vt/0.1", "ns": "test", "started_at": epoch_base },
        "terminals": [{ "id": t1, "cols": 100, "rows": 30, "flow": "ok", "subscribers": [] }]
    });
    h.wall
        .on_termd_status(ok_doc2, epoch_base)
        .expect("status ok");
    h.wall.on_termd_disconnected(false, epoch_base);
    h.wall.tick(1.0 / 60.0, 10_000.0);
    let amber = h
        .frame()
        .status_notice
        .expect("disconnect must show Amber immediately");
    assert_eq!(amber.kind, NoticeKind::Restarting);
    assert_eq!(amber.tone, StatusTone::Amber);
    h.wall.tick(1.0 / 30.0, 15_500.0);
    let still_amber = h
        .frame()
        .status_notice
        .expect("restarting must never timer-escalate to Unreachable");
    assert_eq!(still_amber.kind, NoticeKind::Restarting);

    // Explicit `Unreachable` tracks elapsed wall-clock delta across clamped and sub-ms ticks.
    let epoch_unreach = epoch_base + 100_000;
    h.wall.on_termd_socket_unreachable(epoch_unreach);
    let mut t_ms = 20_000.0_f64;
    h.wall.tick(1.0 / 60.0, t_ms);
    for _ in 0..20_000 {
        t_ms += 0.3; // 0.3 ms per tick -> 6_000 ms total
        h.wall.tick(0.0003, t_ms);
    }
    let red_subms = h
        .frame()
        .status_notice
        .expect("Unreachable notice stays active across sub-ms ticks");
    assert_eq!(red_subms.kind, NoticeKind::Unreachable);
    assert_eq!(red_subms.tone, StatusTone::Red);
    assert!(
        red_subms.text.contains("6s"),
        "expected 6s elapsed span, got {:?}",
        red_subms.text
    );
}

#[test]
fn frame_measured_char_widths_shrink_map_label_pills_and_scale_title_bars() {
    // 1. Default widths (`0.6` unit width, `7.2` map-label CSS px) vs setter (`0.53`, `6.36`).
    let mut h = Harness::new();
    let t1 = h.spawn();
    let label_20 = "measured-width-check";
    assert_eq!(label_20.chars().count(), 20);
    h.run_ok(&format!("wall.rename {t1} {label_20}"));

    // Zoom far out so `t1` uses a map label.
    h.wall.pinch(700.0, 450.0, 0.05);
    let f_default = h.frame();
    let ml_default = f_default
        .map_labels
        .iter()
        .find(|m| m.terminal_id == t1)
        .expect("default map label");
    let default_w = ml_default.label_box.right - ml_default.label_box.left;
    let expected_default_w = (20.0 * 7.2_f64).ceil() + 2.0 * MAP_LABEL_PAD_X_PX + 2.0;
    assert!(
        (default_w - expected_default_w).abs() < 1e-6,
        "default pill width should be {expected_default_w}, got {default_w}"
    );

    // Supply the real font's measured advances (`0.53` unit width, `6.36` CSS px at 12 px).
    let measured = CharWidths::new(0.53, 6.36);
    h.wall.set_char_widths(measured);
    assert_eq!(h.wall.char_widths(), measured);
    let f_narrow = h.frame();
    let ml_narrow = f_narrow
        .map_labels
        .iter()
        .find(|m| m.terminal_id == t1)
        .expect("measured map label");
    let narrow_w = ml_narrow.label_box.right - ml_narrow.label_box.left;
    let expected_narrow_w = (20.0 * 6.36_f64).ceil() + 2.0 * MAP_LABEL_PAD_X_PX + 2.0;
    assert!(
        (narrow_w - expected_narrow_w).abs() < 1e-6,
        "measured pill width should be {expected_narrow_w}, got {narrow_w}"
    );
    assert!(
        narrow_w < default_w,
        "6.36 px/char pill ({narrow_w}) must be narrower than 7.2 px/char fallback ({default_w})"
    );

    // 2. Passing CharWidths via WallOptions applies immediately on construction and scales title bars.
    let long_title = "a-very-long-terminal-title-that-must-shrink-to-fit-inside-its-bar";
    let mut wall_default = Wall::in_memory(WallOptions::default());
    wall_default.terminal_appeared(TerminalAppeared::new("t1", 30, 10).with_title(long_title));
    let bar_default = wall_default.frame().title_bars.pop().expect("default bar");

    let mut wall_measured = Wall::in_memory(WallOptions {
        char_widths: CharWidths::from_unit_width(0.53),
        ..WallOptions::default()
    });
    wall_measured.terminal_appeared(TerminalAppeared::new("t1", 30, 10).with_title(long_title));
    let bar_measured = wall_measured
        .frame()
        .title_bars
        .pop()
        .expect("measured bar");

    assert!(
        bar_measured.text_height > bar_default.text_height,
        "narrower char unit width (0.53) must fit the same long title taller ({}) than 0.6 ({})",
        bar_measured.text_height,
        bar_default.text_height
    );
}

#[test]
fn frame_map_label_hovered_tracks_terminal_and_label_pill_hover() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    let t2 = h.spawn();
    h.run_ok("wall.fit");
    h.settle();

    // Zoom far out so both terminals hand off to placed map labels.
    h.wall.pinch(700.0, 450.0, 0.05);
    let f0 = h.frame();
    assert_eq!(
        f0.map_labels.len(),
        2,
        "both zoomed-out terminals must have placed map labels"
    );
    assert!(f0.map_labels.iter().all(|m| !m.hovered));

    // 1. Hovering terminal t1's body sets MapLabelFrame::hovered for t1 only.
    let t1_screen = h.screen_pt(rect_center(h.wall.terminal_rect(&t1).expect("t1 rect")));
    h.now_ms += 16.0;
    h.wall.pointer_move(
        &PointerEvent {
            x: t1_screen.x,
            y: t1_screen.y,
            button: None,
            buttons: Buttons::NONE,
            mods: MODS_NONE,
            time_ms: h.now_ms,
            ..Default::default()
        },
        &h.screens,
    );
    let f1 = h.frame();
    let ml1 = f1
        .map_labels
        .iter()
        .find(|m| m.terminal_id == t1)
        .expect("ml1");
    let ml2 = f1
        .map_labels
        .iter()
        .find(|m| m.terminal_id == t2)
        .expect("ml2");
    assert!(
        ml1.hovered,
        "hovering t1 must set its MapLabelFrame::hovered"
    );
    assert!(!ml2.hovered);

    // 2. Hovering t2's placed map-label pill (outside t2's body) sets t2's MapLabelFrame::hovered.
    let pill2 = ml2.label_box;
    let pill2_x = 0.5 * (pill2.left + pill2.right);
    let pill2_y = 0.5 * (pill2.top + pill2.bottom);
    h.now_ms += 16.0;
    h.wall.pointer_move(
        &PointerEvent {
            x: pill2_x,
            y: pill2_y,
            button: None,
            buttons: Buttons::NONE,
            mods: MODS_NONE,
            time_ms: h.now_ms,
            ..Default::default()
        },
        &h.screens,
    );
    let f2 = h.frame();
    let ml1_after = f2
        .map_labels
        .iter()
        .find(|m| m.terminal_id == t1)
        .expect("ml1");
    let ml2_after = f2
        .map_labels
        .iter()
        .find(|m| m.terminal_id == t2)
        .expect("ml2");
    assert!(!ml1_after.hovered);
    assert!(
        ml2_after.hovered,
        "hovering t2's map-label pill must set its MapLabelFrame::hovered"
    );

    // 3. Moving to empty canvas clears all map-label hover states.
    h.now_ms += 16.0;
    h.wall.pointer_move(
        &PointerEvent {
            x: 5.0,
            y: 5.0,
            button: None,
            buttons: Buttons::NONE,
            mods: MODS_NONE,
            time_ms: h.now_ms,
            ..Default::default()
        },
        &h.screens,
    );
    let f3 = h.frame();
    assert!(
        f3.map_labels.iter().all(|m| !m.hovered),
        "moving to empty canvas must clear MapLabelFrame::hovered"
    );
}

#[test]
fn fit_and_frame_shrink_and_shift_clear_of_docked_panels() {
    use wall_core::dock::DOCK_WIDTHS;

    let mut h = Harness::new();
    let t1 = h.spawn();
    let t2 = h.spawn();
    h.run_ok(&format!("wall.group {t1} {t2}"));
    let gid = h.wall.groups().ids().into_iter().next().expect("group id");

    // Baseline fit with no panels docked.
    h.run_ok("wall.fit");
    h.settle();
    let f_none = h.frame();
    let vw = f_none.viewport.w;
    assert_eq!(f_none.panels.dock.edges.left, 0.0);
    assert_eq!(f_none.panels.dock.edges.right, 0.0);
    let zoom_none = f_none.camera.zoom;

    // 1. Dock sidebar left (248 px): `wall.fit` shrinks zoom and shifts terminals right of `edges.left`.
    h.run_ok("wall.sidebar left");
    h.run_ok("wall.fit");
    h.settle();
    let f_left = h.frame();
    assert_eq!(f_left.panels.dock.edges.left, DOCK_WIDTHS.sidebar);
    assert!(
        f_left.camera.zoom < zoom_none,
        "left-docked sidebar must shrink fit_all zoom ({} < {})",
        f_left.camera.zoom,
        zoom_none
    );
    let all_left_boxes: Vec<_> = f_left
        .terminals
        .iter()
        .map(|t| {
            f_left
                .camera
                .to_screen_box(t.body_rect, vw, f_left.viewport.h)
        })
        .collect();
    let min_left = all_left_boxes
        .iter()
        .map(|b| b.left)
        .fold(f64::INFINITY, f64::min);
    let max_right = all_left_boxes
        .iter()
        .map(|b| b.right)
        .fold(f64::NEG_INFINITY, f64::max);
    assert!(
        min_left >= DOCK_WIDTHS.sidebar - 0.5,
        "fitted terminals must stay clear of left sidebar (left={min_left}, dock={})",
        DOCK_WIDTHS.sidebar
    );
    assert!(
        max_right <= vw + 0.5,
        "fitted terminals must stay inside right viewport edge (right={max_right}, vw={vw})"
    );
    let expected_cx = DOCK_WIDTHS.sidebar + 0.5 * (vw - DOCK_WIDTHS.sidebar);
    let actual_cx = 0.5 * (min_left + max_right);
    assert!(
        (actual_cx - expected_cx).abs() < 2.0,
        "fit_all should centre in remaining clear width (actual_cx={actual_cx}, expected={expected_cx})"
    );

    // 2. Dock status window right (440 px) as well: `wall.reveal t1` (`frame_target`) stays clear of both edges.
    h.run_ok("wall.status right");
    h.run_ok(&format!("wall.reveal {t1}"));
    h.settle();
    let f_both = h.frame();
    let left_edge = DOCK_WIDTHS.sidebar;
    let right_edge = vw - DOCK_WIDTHS.status;
    let t1_box = f_both.camera.to_screen_box(
        f_both
            .terminals
            .iter()
            .find(|t| t.id == t1)
            .expect("t1")
            .body_rect,
        vw,
        f_both.viewport.h,
    );
    assert!(
        t1_box.left >= left_edge - 0.5 && t1_box.right <= right_edge + 0.5,
        "frame_target must keep {t1} inside [{left_edge}, {right_edge}], got [{}, {}]",
        t1_box.left,
        t1_box.right
    );
    let clear_cx = 0.5 * (left_edge + right_edge);
    assert!(
        (0.5 * (t1_box.left + t1_box.right) - clear_cx).abs() < 2.0,
        "frame_target should centre in [{left_edge}, {right_edge}]"
    );

    // 3. `wall.group.frame` also fits and centres the group box inside `[left_edge, right_edge]`.
    h.run_ok(&format!("wall.group.frame {gid}"));
    h.settle();
    let f_grp = h.frame();
    let grp = f_grp.groups.iter().find(|g| g.id == gid).expect("group");
    let g_box = f_grp
        .camera
        .to_screen_box(grp.frame_rect, vw, f_grp.viewport.h);
    assert!(
        g_box.left >= left_edge - 0.5 && g_box.right <= right_edge + 0.5,
        "frame_group must keep group inside [{left_edge}, {right_edge}], got [{}, {}]",
        g_box.left,
        g_box.right
    );
}

#[test]
fn wall_blur_clears_pressed_keys_cancels_close_hold_and_cancels_active_drag() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    h.run_ok("wall.fit");
    h.settle();
    assert_eq!(h.wall.focused_id(), Some(t1.as_str()));

    // 1. Repro from keyboard agent: press Cmd+X (starts close hold), do NOT deliver keyup,
    //    call Wall::blur(), then tick past closeHoldMs -> terminal must survive!
    h.key_press("x", "KeyX", MODS_META);
    let f_holding = h.frame();
    assert!(
        f_holding
            .terminals
            .iter()
            .find(|t| t.id == t1)
            .expect("t1")
            .close_hold_progress
            .is_some(),
        "Cmd+X must start close_hold on focused terminal"
    );

    // Also press a normal terminal key without releasing it, and start a Shift-lasso drag.
    h.key_press("a", "KeyA", MODS_NONE);
    h.keys_sent.clear();
    h.now_ms += 16.0;
    h.wall.pointer_down(
        &PointerEvent {
            pointer_id: 7,
            x: 10.0,
            y: 10.0,
            button: Some(Button::Left),
            buttons: Buttons::LEFT,
            mods: MODS_SHIFT,
            time_ms: h.now_ms,
        },
        &h.screens,
    );
    h.now_ms += 16.0;
    h.wall.pointer_move(
        &PointerEvent {
            pointer_id: 7,
            x: 60.0,
            y: 60.0,
            button: None,
            buttons: Buttons::LEFT,
            mods: MODS_SHIFT,
            time_ms: h.now_ms,
        },
        &h.screens,
    );
    assert!(h.wall.pointer().busy(), "lasso drag should be active");
    assert!(h.frame().lasso.is_some(), "lasso overlay should be visible");

    // Window loses focus -> Wall::blur().
    h.wall.blur();
    h.pump();

    assert!(
        !h.wall.pointer().busy(),
        "Wall::blur must cancel any active pointer drag regardless of pointer_id"
    );
    let f_blurred = h.frame();
    assert!(
        f_blurred.lasso.is_none(),
        "Wall::blur must clear active lasso"
    );
    assert!(
        f_blurred
            .terminals
            .iter()
            .find(|t| t.id == t1)
            .expect("t1")
            .close_hold_progress
            .is_none(),
        "Wall::blur must cancel active close hold"
    );
    assert_eq!(
        h.wall.focused_id(),
        Some(t1.as_str()),
        "Wall::blur must preserve terminal keyboard focus for when window regains focus"
    );
    assert_eq!(h.wall.hovered_id(), None);
    assert_eq!(h.wall.hovered_group_id(), None);

    // Tick well past closeHoldMs (default 600 ms): terminal must NOT be killed.
    h.now_ms += 1_500.0;
    let _ = h.wall.tick(0.016, h.now_ms);
    h.pump();
    assert!(
        h.wall.terminal(&t1).is_some(),
        "terminal must survive ticking past closeHoldMs after Wall::blur"
    );

    // A stray KeyA release after blur must NOT be forwarded to the terminal (pressed keys cleared).
    h.keys_sent.clear();
    h.wall.key(
        &KeyEvent {
            code: "KeyA".to_owned(),
            key: "a".to_owned(),
            pressed: false,
            mods: MODS_NONE,
            ..Default::default()
        },
        &h.screens,
    );
    h.pump();
    assert!(
        h.keys_sent.is_empty(),
        "releasing a key that was down before Wall::blur must not send a stray release"
    );
}

#[test]
fn notify_refreshes_clock_after_idle_window_so_notice_survives_first_tick() {
    let mut h = Harness::new();
    let _t1 = h.spawn();
    let notice_ms = h.wall.config().notice_ms;

    // Window drew at t = 100 ms, then sat idle for 20 seconds (well past notice_ms).
    let _ = h.wall.tick(0.016, 100.0);
    let idle_now = 100.0 + notice_ms + 20_000.0;

    // Refreshing clock before notify (`notify_at` / `set_now_ms`) stamps notice expiry at `idle_now + notice_ms`.
    h.wall.notify_at(
        "font 'Bogus' is not installed — keeping monaspace-neon",
        idle_now,
    );
    let _ = h.wall.tick(0.016, idle_now + 16.0);
    assert_eq!(
        h.frame().notice.as_deref(),
        Some("font 'Bogus' is not installed — keeping monaspace-neon"),
        "notice posted after idle gap must survive the first draw tick"
    );

    // Still visible just before expiry, cleared at expiry.
    let _ = h.wall.tick(0.016, idle_now + notice_ms - 50.0);
    assert!(h.frame().notice.is_some());
    let _ = h.wall.tick(0.016, idle_now + notice_ms + 1.0);
    assert_eq!(h.frame().notice, None);

    // Same for `set_now_ms` before a verb that emits a notice (`wall.attach` with bad target).
    let later = idle_now + notice_ms + 30_000.0;
    h.wall.set_now_ms(later);
    let _ = h.wall.run("wall.attach @bad");
    let _ = h.wall.tick(0.016, later + 16.0);
    assert!(
        h.frame()
            .notice
            .as_deref()
            .is_some_and(|s| s.starts_with("attach:")),
        "verb notice after set_now_ms on idle window must not expire on first tick"
    );
}

#[test]
fn fullscreen_saved_canvas_grid_rescales_on_font_geometry_change() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    let t2 = h.spawn();
    h.settle();

    let old_geom = h.wall.model().geometry();
    let orig_rect = h.wall.model().terminal_rect(&t1).expect("t1 rect");
    assert_eq!(
        (
            h.wall.terminal(&t1).expect("t1").cols,
            h.wall.terminal(&t1).expect("t1").rows,
        ),
        (100, 30)
    );

    // 1. Solo fullscreen: double cell stride while fullscreen, then exit.
    h.run_ok(&format!("wall.fullscreen on {t1}"));
    h.settle();
    let doubled = CellGeometry {
        stride: Point::new(old_geom.stride.x * 2.0, old_geom.stride.y * 2.0),
        padding: old_geom.padding,
        scale_z: old_geom.scale_z,
    };
    h.wall.set_geometry_preserving_panels(doubled);
    h.pump();
    h.settle();

    h.run_ok("wall.fullscreen off");
    h.settle();
    let after_solo = h.wall.terminal(&t1).expect("t1 after solo exit");
    assert_eq!(
        (after_solo.cols, after_solo.rows),
        (50, 15),
        "leaving solo fullscreen after font size doubling must restore rescaled canvas grid"
    );
    let restored_rect = h.wall.model().terminal_rect(&t1).expect("restored rect");
    assert!((restored_rect.width() - orig_rect.width()).abs() < 1e-6);
    assert!((restored_rect.height() - orig_rect.height()).abs() < 1e-6);

    // 2. Tile-group fullscreen: restore original geometry while in group fullscreen, then exit.
    h.run_ok(&format!("wall.group {t1} {t2}"));
    let gid = h.wall.store().group_of(&t1).expect("gid").to_owned();
    h.settle();
    let pre_group_cols = h.wall.terminal(&t1).expect("t1").cols;
    let pre_group_rows = h.wall.terminal(&t1).expect("t1").rows;
    assert_eq!((pre_group_cols, pre_group_rows), (50, 15));

    h.run_ok(&format!("wall.fullscreen on {gid}"));
    h.settle();
    h.wall.set_geometry_preserving_panels(old_geom);
    h.pump();
    h.settle();

    h.resizes.clear();
    h.run_ok("wall.fullscreen off");
    h.settle();
    // Leaving asks termd for the refilled cell straight away: the saved
    // canvas grid of a tile's member is not rescaled and put back first.
    assert!(
        h.resizes
            .iter()
            .all(|(id, cols, rows)| id != &t1 || (*cols, *rows) == (100, 31)),
        "t1 went through another size on the way: {:?}",
        h.resizes
    );
    // A tile keeps its world rect across the font change and its members fill
    // it again: the same width in the old font's cells, and the row the
    // halved title-bar room gives back (2.5 rows of the old font, 1.25 now).
    let t1_back = h.wall.terminal(&t1).expect("t1 after group exit");
    let t2_back = h.wall.terminal(&t2).expect("t2 after group exit");
    assert_eq!(
        (t1_back.cols, t1_back.rows),
        (100, 31),
        "leaving group fullscreen after a font change refills t1's cell of the tile"
    );
    assert_eq!(
        (t2_back.cols, t2_back.rows),
        (100, 31),
        "leaving group fullscreen after a font change refills t2's cell of the tile"
    );
}

#[test]
fn link_hover_underline_cursor_and_open_url_on_mac_and_linux() {
    fn cell_center_screen(h: &mut Harness, id: &str, row: usize, col: usize) -> Point {
        let f = h.frame();
        let tf = f
            .terminals
            .iter()
            .find(|t| t.id == id)
            .expect("terminal frame");
        let geom = h.wall.model().geometry();
        let world = Point::new(
            tf.cell_origin.x + (col as f64 + 0.5) * geom.stride.x * tf.scale,
            tf.cell_origin.y - (row as f64 + 0.5) * geom.stride.y * tf.scale,
        );
        f.camera.to_screen(world, f.viewport.w, f.viewport.h)
    }

    // 1. macOS (`⌘`): wrapped plain URL + disallowed `file://`.
    let mut h = Harness::with_platform(Platform::Mac);
    let t1 = h.spawn();
    h.run_ok(&format!("terminal.resize {t1} 20 6"));
    h.settle();
    let mut s = screen_from_lines(
        &[
            "go: https://glyph3d.",
            "dev/docs/guide) tail",
            "bad file:///etc/pass",
            "mail mailto:a@b.dev.",
            "",
            "",
        ],
        20,
        &[],
        |_| false,
    );
    s.wrapped[0] = true;
    h.screens.insert(t1.clone(), s);

    let pt_wrap = cell_center_screen(&mut h, &t1, 1, 5);

    // Plain hover without Cmd: no hovered_link, I-beam cursor.
    h.wall.pointer_move(
        &PointerEvent {
            pointer_id: 1,
            x: pt_wrap.x,
            y: pt_wrap.y,
            button: None,
            buttons: Buttons(0),
            mods: MODS_NONE,
            time_ms: h.now_ms,
        },
        &h.screens,
    );
    h.pump();
    let tf0 = h
        .frame()
        .terminals
        .into_iter()
        .find(|t| t.id == t1)
        .expect("t1");
    assert_eq!(tf0.hovered_link, None);
    assert_eq!(h.cursors.last().copied(), Some(CursorIcon::Text));

    // Pressing Cmd without moving the pointer underlines the wrapped URL and sets Pointer cursor.
    h.cursors.clear();
    h.wall.modifiers_changed(MODS_META, &h.screens);
    h.pump();
    let expected = HoveredLink {
        start_row: 0,
        start_col: 4,
        end_row: 1,
        end_col: 14,
        url: "https://glyph3d.dev/docs/guide".to_owned(),
        kind: LinkKind::PlainUrl,
    };
    let tf1 = h
        .frame()
        .terminals
        .into_iter()
        .find(|t| t.id == t1)
        .expect("t1");
    assert_eq!(tf1.hovered_link, Some(expected));
    assert_eq!(h.cursors.last().copied(), Some(CursorIcon::Pointer));

    // Releasing Cmd clears underline and restores Text cursor.
    h.cursors.clear();
    h.wall.modifiers_changed(MODS_NONE, &h.screens);
    h.pump();
    assert_eq!(
        h.frame()
            .terminals
            .into_iter()
            .find(|t| t.id == t1)
            .expect("t1")
            .hovered_link,
        None
    );
    assert_eq!(h.cursors.last().copied(), Some(CursorIcon::Text));

    // Cmd+click opens the wrapped URL without creating a text selection.
    h.wall.pointer_down(
        &PointerEvent {
            pointer_id: 1,
            x: pt_wrap.x,
            y: pt_wrap.y,
            button: Some(Button::Left),
            buttons: Buttons::from_button(Button::Left),
            mods: MODS_META,
            time_ms: h.now_ms,
        },
        &h.screens,
    );
    h.wall.pointer_up(
        &PointerEvent {
            pointer_id: 1,
            x: pt_wrap.x,
            y: pt_wrap.y,
            button: Some(Button::Left),
            buttons: Buttons(0),
            mods: MODS_META,
            time_ms: h.now_ms + 20.0,
        },
        &h.screens,
    );
    h.pump();
    assert_eq!(h.opened_urls, vec!["https://glyph3d.dev/docs/guide"]);
    assert_eq!(
        h.frame()
            .terminals
            .into_iter()
            .find(|t| t.id == t1)
            .expect("t1")
            .text_selection,
        None
    );

    // Cmd+drag beyond drag slop cancels opening the URL.
    h.opened_urls.clear();
    h.wall.pointer_down(
        &PointerEvent {
            pointer_id: 1,
            x: pt_wrap.x,
            y: pt_wrap.y,
            button: Some(Button::Left),
            buttons: Buttons::from_button(Button::Left),
            mods: MODS_META,
            time_ms: h.now_ms + 40.0,
        },
        &h.screens,
    );
    h.wall.pointer_move(
        &PointerEvent {
            pointer_id: 1,
            x: pt_wrap.x + 20.0,
            y: pt_wrap.y,
            button: None,
            buttons: Buttons::from_button(Button::Left),
            mods: MODS_META,
            time_ms: h.now_ms + 50.0,
        },
        &h.screens,
    );
    h.wall.pointer_up(
        &PointerEvent {
            pointer_id: 1,
            x: pt_wrap.x + 20.0,
            y: pt_wrap.y,
            button: Some(Button::Left),
            buttons: Buttons(0),
            mods: MODS_META,
            time_ms: h.now_ms + 60.0,
        },
        &h.screens,
    );
    h.pump();
    assert!(
        h.opened_urls.is_empty(),
        "dragging past slop must cancel pending link open"
    );

    // Disallowed `file://` scheme never underlines or opens.
    let pt_file = cell_center_screen(&mut h, &t1, 2, 10);
    h.wall.pointer_move(
        &PointerEvent {
            pointer_id: 1,
            x: pt_file.x,
            y: pt_file.y,
            button: None,
            buttons: Buttons(0),
            mods: MODS_META,
            time_ms: h.now_ms + 70.0,
        },
        &h.screens,
    );
    h.wall.pointer_down(
        &PointerEvent {
            pointer_id: 1,
            x: pt_file.x,
            y: pt_file.y,
            button: Some(Button::Left),
            buttons: Buttons::from_button(Button::Left),
            mods: MODS_META,
            time_ms: h.now_ms + 80.0,
        },
        &h.screens,
    );
    h.wall.pointer_up(
        &PointerEvent {
            pointer_id: 1,
            x: pt_file.x,
            y: pt_file.y,
            button: Some(Button::Left),
            buttons: Buttons(0),
            mods: MODS_META,
            time_ms: h.now_ms + 90.0,
        },
        &h.screens,
    );
    h.pump();
    assert!(h.opened_urls.is_empty(), "file:// URL must never open");

    // `mailto:` opens cleanly with trailing period trimmed.
    let pt_mail = cell_center_screen(&mut h, &t1, 3, 12);
    h.wall.pointer_down(
        &PointerEvent {
            pointer_id: 1,
            x: pt_mail.x,
            y: pt_mail.y,
            button: Some(Button::Left),
            buttons: Buttons::from_button(Button::Left),
            mods: MODS_META,
            time_ms: h.now_ms + 100.0,
        },
        &h.screens,
    );
    h.wall.pointer_up(
        &PointerEvent {
            pointer_id: 1,
            x: pt_mail.x,
            y: pt_mail.y,
            button: Some(Button::Left),
            buttons: Buttons(0),
            mods: MODS_META,
            time_ms: h.now_ms + 110.0,
        },
        &h.screens,
    );
    h.pump();
    assert_eq!(h.opened_urls, vec!["mailto:a@b.dev"]);

    // 2. Linux (`Platform::Other`): Super opens links as `⌘` does, `Ctrl` does not.
    let mut hl = Harness::with_platform(Platform::Other);
    let lt1 = hl.spawn();
    hl.run_ok(&format!("terminal.resize {lt1} 40 4"));
    hl.settle();
    hl.screens.insert(
        lt1.clone(),
        screen_from_lines(
            &["visit http://localhost:3000/status ok", "", "", ""],
            40,
            &[],
            |_| false,
        ),
    );
    let lpt = cell_center_screen(&mut hl, &lt1, 0, 12);
    hl.wall.pointer_move(
        &PointerEvent {
            pointer_id: 1,
            x: lpt.x,
            y: lpt.y,
            button: None,
            buttons: Buttons(0),
            mods: MODS_CTRL,
            time_ms: hl.now_ms,
        },
        &hl.screens,
    );
    hl.pump();
    assert_eq!(
        hl.frame()
            .terminals
            .into_iter()
            .find(|t| t.id == lt1)
            .expect("lt1")
            .hovered_link,
        None,
        "Ctrl must not activate links on Linux"
    );
    hl.wall.modifiers_changed(MODS_META, &hl.screens);
    hl.pump();
    assert_eq!(
        hl.frame()
            .terminals
            .into_iter()
            .find(|t| t.id == lt1)
            .expect("lt1")
            .hovered_link
            .as_ref()
            .map(|l| l.url.as_str()),
        Some("http://localhost:3000/status")
    );
    hl.wall.pointer_down(
        &PointerEvent {
            pointer_id: 1,
            x: lpt.x,
            y: lpt.y,
            button: Some(Button::Left),
            buttons: Buttons::from_button(Button::Left),
            mods: MODS_META,
            time_ms: hl.now_ms + 10.0,
        },
        &hl.screens,
    );
    hl.wall.pointer_up(
        &PointerEvent {
            pointer_id: 1,
            x: lpt.x,
            y: lpt.y,
            button: Some(Button::Left),
            buttons: Buttons(0),
            mods: MODS_META,
            time_ms: hl.now_ms + 20.0,
        },
        &hl.screens,
    );
    hl.pump();
    assert_eq!(hl.opened_urls, vec!["http://localhost:3000/status"]);
}

#[test]
fn osc8_screen_view_link_takes_precedence_and_clears_on_blur_and_scroll() {
    struct Osc8Screen {
        screen: Screen,
        uris: HashMap<(usize, usize), String>,
    }

    impl ScreenView for Osc8Screen {
        fn cells_screen(&self) -> &Screen {
            &self.screen
        }

        fn hyperlink_at(&self, row: usize, col: usize) -> Option<&str> {
            self.uris.get(&(row, col)).map(String::as_str)
        }
    }

    struct Osc8Lookup {
        id: String,
        view: Osc8Screen,
    }

    impl ScreenLookup for Osc8Lookup {
        fn screen(&self, id: &str) -> Option<&Screen> {
            (id == self.id).then_some(&self.view.screen)
        }

        fn screen_view(&self, id: &str) -> Option<&dyn ScreenView> {
            (id == self.id).then_some(&self.view as &dyn ScreenView)
        }
    }

    let mut h = Harness::with_platform(Platform::Mac);
    let t1 = h.spawn();
    h.run_ok(&format!("terminal.resize {t1} 30 4"));
    h.settle();

    // Enable DECSET mouse tracking to verify Cmd+click on a link still opens without leaking to mouse_events.
    h.wall.terminal_modes(
        &t1,
        Modes {
            mouse: TermMouseTracking::Normal,
            ..Modes::default()
        },
    );

    let screen = screen_from_lines(
        &[
            "open [Release Notes] now",
            "bad  https://hidden.example",
            "",
            "",
        ],
        30,
        &[],
        |_| false,
    );
    let mut uris = HashMap::new();
    for c in 6..19 {
        uris.insert((0, c), "https://glyph3d.dev/releases".to_owned());
    }
    for c in 5..27 {
        uris.insert((1, c), "javascript:alert(1)".to_owned());
    }
    let lookup = Osc8Lookup {
        id: t1.clone(),
        view: Osc8Screen { screen, uris },
    };

    let cell_pt = |h: &mut Harness, row: usize, col: usize| -> Point {
        let f = h.frame();
        let tf = f.terminals.iter().find(|t| t.id == t1).expect("t1");
        let geom = h.wall.model().geometry();
        let world = Point::new(
            tf.cell_origin.x + (col as f64 + 0.5) * geom.stride.x * tf.scale,
            tf.cell_origin.y - (row as f64 + 0.5) * geom.stride.y * tf.scale,
        );
        f.camera.to_screen(world, f.viewport.w, f.viewport.h)
    };

    // OSC 8 hover with Cmd underlines cols 6..19 and opens on click without leaking mouse events.
    let pt_osc8 = cell_pt(&mut h, 0, 10);
    h.wall.pointer_move(
        &PointerEvent {
            pointer_id: 1,
            x: pt_osc8.x,
            y: pt_osc8.y,
            button: None,
            buttons: Buttons(0),
            mods: MODS_META,
            time_ms: h.now_ms,
        },
        &lookup,
    );
    h.pump();
    let hovered = h
        .frame()
        .terminals
        .into_iter()
        .find(|t| t.id == t1)
        .expect("t1")
        .hovered_link
        .expect("OSC 8 hovered link");
    assert_eq!(hovered.kind, LinkKind::Osc8);
    assert_eq!(hovered.url, "https://glyph3d.dev/releases");
    assert_eq!(
        (
            hovered.start_row,
            hovered.start_col,
            hovered.end_row,
            hovered.end_col
        ),
        (0, 6, 0, 19)
    );

    h.mouse_events.clear();
    h.wall.pointer_down(
        &PointerEvent {
            pointer_id: 1,
            x: pt_osc8.x,
            y: pt_osc8.y,
            button: Some(Button::Left),
            buttons: Buttons::from_button(Button::Left),
            mods: MODS_META,
            time_ms: h.now_ms + 10.0,
        },
        &lookup,
    );
    h.wall.pointer_up(
        &PointerEvent {
            pointer_id: 1,
            x: pt_osc8.x,
            y: pt_osc8.y,
            button: Some(Button::Left),
            buttons: Buttons(0),
            mods: MODS_META,
            time_ms: h.now_ms + 20.0,
        },
        &lookup,
    );
    h.pump();
    assert_eq!(h.opened_urls, vec!["https://glyph3d.dev/releases"]);
    assert!(
        h.mouse_events.is_empty(),
        "Cmd+click on a link must not leak mouse events to the program"
    );

    // Blur clears hovered_link.
    h.wall.blur();
    h.pump();
    assert_eq!(
        h.frame()
            .terminals
            .into_iter()
            .find(|t| t.id == t1)
            .expect("t1")
            .hovered_link,
        None
    );

    // Re-hover then scroll output -> stale hovered_link clears on fill delta.
    h.wall.pointer_move(
        &PointerEvent {
            pointer_id: 1,
            x: pt_osc8.x,
            y: pt_osc8.y,
            button: None,
            buttons: Buttons(0),
            mods: MODS_META,
            time_ms: h.now_ms + 30.0,
        },
        &lookup,
    );
    h.pump();
    assert!(h
        .frame()
        .terminals
        .into_iter()
        .find(|t| t.id == t1)
        .expect("t1")
        .hovered_link
        .is_some());
    h.wall.terminal_screen_filled(
        &t1,
        &lookup.view.screen,
        ScreenFillDelta {
            resized: false,
            scrolled_top: 1,
            within_margins: false,
            rewritten_cols: &[],
        },
    );
    h.pump();
    assert_eq!(
        h.frame()
            .terminals
            .into_iter()
            .find(|t| t.id == t1)
            .expect("t1")
            .hovered_link,
        None,
        "scrolling output must clear stale hovered_link"
    );

    // Disallowed `javascript:` OSC 8 on row 1 never underlines or opens.
    let pt_js = cell_pt(&mut h, 1, 10);
    h.wall.pointer_move(
        &PointerEvent {
            pointer_id: 1,
            x: pt_js.x,
            y: pt_js.y,
            button: None,
            buttons: Buttons(0),
            mods: MODS_META,
            time_ms: h.now_ms + 40.0,
        },
        &lookup,
    );
    h.pump();
    assert_eq!(
        h.frame()
            .terminals
            .into_iter()
            .find(|t| t.id == t1)
            .expect("t1")
            .hovered_link,
        None
    );
}

#[test]
fn context_menu_hits_map_labels_and_fullscreen_padding_and_pinch_respects_fullscreen() {
    use wall_core::menu::{MenuTarget, TerminalPart};

    let mut h = Harness::new();
    let t1 = h.spawn();
    let t2 = h.spawn();
    h.run_ok("wall.fit");
    h.settle();

    // 1. Zoom far out so map labels appear above each terminal over empty canvas.
    h.wall.pinch(700.0, 450.0, 0.08);
    h.settle();
    let far = h.frame();
    let ml = far
        .map_labels
        .iter()
        .find(|m| m.terminal_id == t1)
        .expect("t1 map label at far zoom");
    let ml_cx = 0.5 * (ml.label_box.left + ml.label_box.right);
    let ml_cy = 0.5 * (ml.label_box.top + ml.label_box.bottom);
    // Confirm the map label centre sits over empty canvas (world hit is None),
    // yet right-click opens t1's terminal title menu!
    let ml_world = h.wall.camera().to_world(Point::new(ml_cx, ml_cy));
    assert!(
        h.wall.hit(ml_world).is_none(),
        "test setup expects map label pill above empty canvas"
    );
    let dec_ml = h.wall.context_menu(ml_cx, ml_cy, MODS_NONE);
    assert_eq!(dec_ml.verdict, Verdict::Ours);
    assert_eq!(
        h.wall.menu().map(|m| m.target.clone()),
        Some(MenuTarget::Terminal {
            id: t1.clone(),
            part: TerminalPart::Title,
        })
    );
    h.run_ok("wall.menu close");

    // 2. Solo fullscreen: right-clicking corner padding targets the solo terminal,
    //    and pinch zoom is ignored while fullscreen is active.
    h.run_ok(&format!("wall.fullscreen on {t1}"));
    h.pump();
    h.settle();
    let zoom_solo_before = h.wall.camera().zoom();
    h.wall.pinch(700.0, 450.0, 0.5);
    assert!(
        (h.wall.camera().zoom() - zoom_solo_before).abs() < 1e-9,
        "pinch must not zoom during solo fullscreen"
    );
    let dec_solo = h.wall.context_menu(1.0, 1.0, MODS_NONE);
    assert_eq!(dec_solo.verdict, Verdict::Ours);
    assert_eq!(
        h.wall.menu().map(|m| m.target.clone()),
        Some(MenuTarget::Terminal {
            id: t1.clone(),
            part: TerminalPart::Body,
        })
    );
    // An open menu holds the pinch: it stays open (a trackpad right-click brings gestures).
    h.wall.pinch(700.0, 450.0, 2.0);
    assert!(
        h.wall.menu().is_some(),
        "a pinch leaves the open menu alone"
    );
    h.run_ok("wall.menu close");
    h.run_ok("wall.fullscreen off");
    h.pump();
    h.settle();

    // 3. Group fullscreen: right-clicking empty padding targets the group,
    //    right-clicking a pane targets that terminal, and pinch zoom is ignored.
    h.run_ok(&format!("wall.group {t1} {t2}"));
    let gid = h.wall.groups().ids().into_iter().next().expect("group id");
    h.run_ok(&format!("wall.fullscreen on {gid}"));
    h.pump();
    h.settle();
    let zoom_grp_before = h.wall.camera().zoom();
    h.wall.pinch(700.0, 450.0, 0.5);
    assert!(
        (h.wall.camera().zoom() - zoom_grp_before).abs() < 1e-9,
        "pinch must not zoom during group fullscreen"
    );
    let dec_pad = h.wall.context_menu(1.0, 1.0, MODS_NONE);
    assert_eq!(dec_pad.verdict, Verdict::Ours);
    assert_eq!(
        h.wall.menu().map(|m| m.target.clone()),
        Some(MenuTarget::Group { id: gid.clone() })
    );
    h.run_ok("wall.menu close");
    let t2_rect = h.wall.terminal_rect(&t2).expect("t2 rect");
    let t2_center = h.wall.camera().to_screen(Point::new(
        0.5 * (t2_rect.min_x + t2_rect.max_x),
        0.5 * (t2_rect.min_y + t2_rect.max_y),
    ));
    let dec_pane = h.wall.context_menu(t2_center.x, t2_center.y, MODS_NONE);
    assert_eq!(dec_pane.verdict, Verdict::Ours);
    assert!(matches!(
        h.wall.menu().map(|m| &m.target),
        Some(MenuTarget::Terminal { id, .. }) if id == &t2
    ));
}

#[test]
fn pointer_leave_clears_hover_and_link_without_canceling_active_drag() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    h.set_screen_lines(&t1, &["open https://example.com/docs now"]);
    h.run_ok("wall.fit");
    h.settle();

    // Hover over the URL with Cmd held: sets hovered terminal, hovered link, and Pointer cursor.
    let url_pt = h.cell_world(&t1, 10, 0);
    let url_screen = h.wall.camera().to_screen(url_pt);
    h.wall.pointer_move(
        &PointerEvent {
            pointer_id: 1,
            x: url_screen.x,
            y: url_screen.y,
            button: None,
            buttons: Buttons(0),
            mods: MODS_META,
            time_ms: h.now_ms,
        },
        &h.screens,
    );
    h.pump();
    let f_hovered = h.frame();
    assert!(f_hovered.terminals.iter().any(|t| t.id == t1 && t.hovered));
    assert!(f_hovered
        .terminals
        .iter()
        .any(|t| t.id == t1 && t.hovered_link.is_some()));

    // Leaving the window clears hover, link underline, and restores Default cursor.
    assert!(h.wall.pointer_leave());
    h.pump();
    let f_left = h.frame();
    assert!(f_left
        .terminals
        .iter()
        .all(|t| !t.hovered && t.hovered_link.is_none()));
    assert_eq!(h.cursors.last().copied(), Some(CursorIcon::Default));
    // Repeated leave while already idle is a no-op (avoids spurious redraws).
    assert!(!h.wall.pointer_leave());

    // Starting a title-bar drag and crossing the window edge must NOT cancel the drag.
    let bar = h.frame().title_bars[0].rect;
    let bar_center = h.wall.camera().to_screen(Point::new(
        0.5 * (bar.min_x + bar.max_x),
        0.5 * (bar.min_y + bar.max_y),
    ));
    h.wall.pointer_down(
        &PointerEvent {
            pointer_id: 1,
            x: bar_center.x,
            y: bar_center.y,
            button: Some(Button::Left),
            buttons: Buttons::from_button(Button::Left),
            mods: MODS_NONE,
            time_ms: h.now_ms + 10.0,
        },
        &h.screens,
    );
    assert!(
        !h.wall.pointer_leave(),
        "pointer_leave must not interfere with an active drag"
    );
    assert!(h.wall.pointer().busy());
}

/// A target the fleet holds as cleaned up opens no terminal: the verb says it is gone. One
/// the fleet does not know at all still gets its terminal (the fleet may simply not have
/// arrived), where the attach program finds out and says so.
#[test]
fn attach_refuses_an_agent_the_fleet_holds_as_cleaned_up() {
    use wall_core::bus::{AgentRecord, AgentsSnapshot};

    let mut h = Harness::new();
    let agent = |name: &str, host: &str, live: bool| AgentRecord {
        name: name.into(),
        host: Some(host.into()),
        live,
        attached: Some(live),
        status: Some(if live { "idle" } else { "ended" }.into()),
        end_reason: (!live).then(|| "quit".to_owned()),
        ..AgentRecord::default()
    };
    h.wall.set_bus_snapshot(
        Some(AgentsSnapshot {
            gen: 1,
            host: Some("laptop-2".into()),
            dirs: Vec::new(),
            agents: vec![
                agent("helper", "laptop-2", false),
                agent("lead", "laptop-2", true),
                agent("bench", "far-host", false),
            ],
            ..AgentsSnapshot::default()
        }),
        "",
    );

    for target in ["helper@laptop-2", "helper", "bench@far-host"] {
        let reply = h.wall.run(format!("wall.attach {target}"));
        assert!(reply.is_err(), "{target}: {}", reply.text);
        assert!(
            reply.text.contains(&format!(
                "{target} is not an agent any more: it ended (quit) and was cleaned up"
            )),
            "{target}: {}",
            reply.text
        );
        let effects = h.wall.drain_effects();
        assert!(
            !effects.iter().any(|e| matches!(
                e,
                WallEffect::SpawnTerminal { .. } | WallEffect::ReattachTerminal { .. }
            )),
            "{target} must open no terminal: {effects:?}"
        );
    }
    assert!(h.wall.model().order().is_empty(), "no terminal was made");

    // A bare name on another host is not this host's `bench`: unknown, so it is tried.
    let unknown = h.wall.run("wall.attach bench");
    assert!(!unknown.is_err(), "{}", unknown.text);
    // And a live agent attaches as before.
    let live = h.wall.run("wall.attach lead@laptop-2");
    assert!(!live.is_err(), "{}", live.text);
    let spawned = h
        .wall
        .drain_effects()
        .iter()
        .filter(|e| matches!(e, WallEffect::SpawnTerminal { argv: Some(_), .. }))
        .count();
    assert_eq!(spawned, 2);
}

#[test]
fn attach_agent_prefers_local_reattach_when_agents_extra_ns_connected() {
    use wall_core::bus::{AgentRecord, AgentsSnapshot};

    let mut h = Harness::new();
    h.wall.set_bus_snapshot(
        Some(AgentsSnapshot {
            gen: 1,
            host: Some("laptop-2".into()),
            dirs: Vec::new(),
            agents: vec![
                AgentRecord {
                    name: "coder".into(),
                    host: Some("laptop-2".into()),
                    live: true,
                    attached: Some(true),
                    status: Some("processing".into()),
                    ..AgentRecord::default()
                },
                AgentRecord {
                    name: "linux-gate".into(),
                    host: Some("workstation".into()),
                    live: true,
                    attached: Some(false).map(|_| true),
                    status: Some("idle".into()),
                    ..AgentRecord::default()
                },
            ],
            ..AgentsSnapshot::default()
        }),
        "",
    );

    // 1. With extra `agents` namespace disconnected (default), local attach spawns a shell wrapper.
    assert!(!h.wall.agents_extra_connected());
    let r_wrap = h.wall.run("wall.attach coder@laptop-2");
    assert!(!r_wrap.is_err(), "{}", r_wrap.text);
    let effs_wrap = h.wall.drain_effects();
    assert!(
        effs_wrap
            .iter()
            .any(|e| matches!(e, WallEffect::SpawnTerminal { argv: Some(_), .. })),
        "expected SpawnTerminal when extra agents namespace is disconnected: {effs_wrap:?}"
    );

    // 2. With extra `agents` namespace connected, local attach emits `ReattachTerminal` for `gx-coder`,
    //    while remote `linux-gate@workstation` still uses the `SpawnTerminal` shell-wrapper path.
    let mut h2 = Harness::new();
    h2.wall.set_bus_snapshot(
        Some(AgentsSnapshot {
            gen: 1,
            host: Some("laptop-2".into()),
            dirs: Vec::new(),
            agents: vec![
                AgentRecord {
                    name: "coder".into(),
                    host: Some("laptop-2".into()),
                    live: true,
                    attached: Some(true),
                    status: Some("processing".into()),
                    ..AgentRecord::default()
                },
                AgentRecord {
                    name: "linux-gate".into(),
                    host: Some("workstation".into()),
                    live: true,
                    attached: Some(true),
                    status: Some("idle".into()),
                    ..AgentRecord::default()
                },
            ],
            ..AgentsSnapshot::default()
        }),
        "",
    );
    h2.wall.set_agents_extra_connected(true);

    let r_local = h2.wall.run("wall.attach coder@laptop-2");
    assert!(!r_local.is_err(), "{}", r_local.text);
    let effs_local = h2.wall.drain_effects();
    assert!(
        effs_local
            .iter()
            .any(|e| matches!(e, WallEffect::ReattachTerminal { id, .. } if id == "gx-coder")),
        "expected ReattachTerminal(gx-coder) when extra agents ns is connected: {effs_local:?}"
    );
    assert!(
        !effs_local
            .iter()
            .any(|e| matches!(e, WallEffect::SpawnTerminal { .. })),
        "must not emit SpawnTerminal before ReattachTerminal runs: {effs_local:?}"
    );

    // Simulate `Sessions::reattach("gx-coder")` succeeding with default title `coder`.
    h2.screens.insert("gx-coder".into(), Screen::new(80, 24));
    h2.wall.terminal_appeared(
        TerminalAppeared::new("gx-coder", 80, 24)
            .with_title("coder")
            .answering(spawn_request(&effs_local)),
    );
    h2.pump();
    assert_eq!(h2.wall.focused_id(), Some("gx-coder"));
    let frame = h2.frame();
    let bar = frame
        .title_bars
        .iter()
        .find(|b| b.terminal_id == "gx-coder")
        .expect("gx-coder title bar");
    assert!(
        bar.text.contains("coder") && bar.text.contains("processing"),
        "expected gx-coder title bar to carry live bus status: {:?}",
        bar.text
    );

    let r_remote = h2.wall.run("wall.attach linux-gate@workstation");
    assert!(!r_remote.is_err(), "{}", r_remote.text);
    let effs_remote = h2.wall.drain_effects();
    assert!(
        effs_remote.iter().any(|e| matches!(
            e,
            WallEffect::AttachTerminal {
                id,
                unlinked_fallback_argv: Some(_),
                ..
            } if id == "workstation/agents/agent-linux-gate"
        )),
        "remote host attach must emit AttachTerminal with canonical bus id + unlinked fallback: {effs_remote:?}"
    );
}

#[test]
fn loose_agent_view_shoves_restores_side_switches_resizes_and_spawn_steps_past_card() {
    use wall_core::agent_view::{agent_view_rect, AgentViewDims};
    use wall_core::config::AgentSide;
    use wall_core::layout::overlaps;

    let card_rect_of = |h: &mut Harness, id: &str, side: AgentSide| -> Rect {
        let f = h.frame();
        let body = h.wall.terminal_rect(id).expect("terminal body");
        let bar_h = f
            .title_bars
            .iter()
            .find(|b| b.terminal_id == id)
            .map_or(0.0, |b| b.rect.height());
        let cfg = h.wall.config();
        let dims = AgentViewDims::new(
            cfg.agent_view_width,
            cfg.agent_view_height,
            cfg.agent_view_gap,
        );
        agent_view_rect(body, bar_h, side, dims)
    };

    // ── Part A: Loose neighbours shove aside on open, side-switch, card resize & restore on close ──
    let mut h = Harness::new();
    let t1 = h.spawn();
    let t2 = h.spawn();
    h.run_ok("wall.fit");
    h.settle();

    let t1_start = h.wall.terminal_rect(&t1).expect("t1 start");
    let t2_start = h.wall.terminal_rect(&t2).expect("t2 start");
    assert!(
        t2_start.min_x > t1_start.max_x,
        "t2 should start to the right of t1: {t1_start:?} vs {t2_start:?}"
    );

    // 1. Open t1's Agent View on `right` (`⌘A` / `wall.agent t1 open`): `t2` shoves right clear of card.
    h.run_ok(&format!("wall.agent {t1} open"));
    let card_r = card_rect_of(&mut h, &t1, AgentSide::Right);
    let t2_shoved = h.wall.terminal_rect(&t2).expect("t2 shoved");
    assert!(
        !overlaps(card_r, t2_shoved) && t2_shoved.min_x >= card_r.max_x + h.wall.config().group_gap - 1e-6,
        "t2 must shove clear past t1's right Agent View + groupGap: card={card_r:?}, t2={t2_shoved:?}"
    );
    assert_eq!(h.wall.terminal_rect(&t1).unwrap(), t1_start);

    // 2. Switch side to `left`: right-hand room is given back (`t2` returns to `t2_start`).
    h.run_ok(&format!("wall.agent.side {t1} left"));
    assert_eq!(
        h.wall.terminal_rect(&t2).unwrap(),
        t2_start,
        "switching Agent View from right to left must give right-hand room back to t2"
    );

    // 3. Switch back to `right`, then widen the card (`wall.config agentViewWidth 130`): `t2` shoves further right.
    h.run_ok(&format!("wall.agent.side {t1} right"));
    let t2_shoved_76 = h.wall.terminal_rect(&t2).unwrap();
    assert_eq!(t2_shoved_76, t2_shoved);
    h.run_ok("wall.config agentViewWidth 130");
    let wide_card = card_rect_of(&mut h, &t1, AgentSide::Right);
    let t2_shoved_130 = h.wall.terminal_rect(&t2).unwrap();
    assert!(
        t2_shoved_130.min_x > t2_shoved_76.min_x && !overlaps(wide_card, t2_shoved_130),
        "growing agentViewWidth must shove t2 clear of wider card: card={wide_card:?}, t2={t2_shoved_130:?}"
    );

    // Reset width, close, re- verify exact restore from single open -> close.
    h.run_ok(&format!("wall.agent {t1} close"));
    h.run_ok("wall.config agentViewWidth default");
    let t2_base = h.wall.terminal_rect(&t2).unwrap();
    // Place `t2` back at `t2_start` cleanly and test open -> close exact return + manual-move preservation.
    h.run_ok(&format!(
        "terminal.move {t2} {} {}",
        t2_start.min_x, t2_start.max_y
    ));
    let _ = t2_base;
    assert_eq!(h.wall.terminal_rect(&t2).unwrap(), t2_start);

    h.run_ok(&format!("wall.agent {t1} open"));
    assert_eq!(h.wall.terminal_rect(&t2).unwrap(), t2_shoved);
    h.run_ok(&format!("wall.agent {t1} close"));
    assert_eq!(
        h.wall.terminal_rect(&t2).unwrap(),
        t2_start,
        "closing t1's Agent View must restore t2 to its exact pre-shove spot"
    );

    // 4. If the user manually moves `t2` while shoved, closing `t1`'s Agent View leaves `t2` put.
    h.run_ok(&format!("wall.agent {t1} open"));
    let manual_x = h.wall.terminal_rect(&t2).unwrap().min_x + 12.0;
    let manual_y = h.wall.terminal_rect(&t2).unwrap().max_y;
    h.run_ok(&format!("terminal.move {t2} {manual_x} {manual_y}"));
    let t2_manual = h.wall.terminal_rect(&t2).unwrap();
    h.run_ok(&format!("wall.agent {t1} close"));
    assert_eq!(
        h.wall.terminal_rect(&t2).unwrap(),
        t2_manual,
        "manually moved neighbour must stay where placed when Agent View closes"
    );

    // ── Part B: Spawning a new loose terminal steps past `terminal + open card` ──
    for reframe_first in [false, true] {
        let mut hs = Harness::new();
        let a1 = hs.spawn();
        hs.settle();
        hs.run_ok(&format!("wall.agent {a1} open"));
        if reframe_first {
            hs.run_ok(&format!("wall.reveal {a1}"));
            hs.settle();
        }
        let a2 = hs.spawn();
        hs.settle();
        let a1_card = card_rect_of(&mut hs, &a1, AgentSide::Right);
        let a1_body = hs.wall.terminal_rect(&a1).unwrap();
        let a2_body = hs.wall.terminal_rect(&a2).unwrap();
        assert!(
            !overlaps(a1_body, a2_body) && !overlaps(a1_card, a2_body) && a2_body.min_x > a1_card.max_x,
            "reframe_first={reframe_first}: newly spawned {a2} must step past {a1} + open card: a1_card={a1_card:?}, a2={a2_body:?}"
        );
    }
}

// ── The size a new terminal gets (`newTerminalSize`) ─────────────────────────

/// Run `cmd` and return the `(cols, rows)` of each terminal it asked for,
/// without starting them (the asks are dropped, not applied).
fn sizes_asked_by(h: &mut Harness, cmd: &str) -> Vec<(u32, u32)> {
    let reply = h.wall.run(cmd);
    assert!(!reply.is_err(), "{cmd:?} failed: {}", reply.text);
    h.wall
        .drain_effects()
        .into_iter()
        .filter_map(|e| match e {
            WallEffect::SpawnTerminal { cols, rows, .. } => Some((cols, rows)),
            _ => None,
        })
        .collect()
}

fn cells_of(h: &Harness, id: &str) -> (u32, u32) {
    let snap = h.wall.snapshot();
    let t = snap
        .terminals
        .iter()
        .find(|t| t.id == id)
        .expect("terminal in snapshot");
    (t.cols, t.rows)
}

#[test]
fn new_terminal_size_is_what_spawn_and_split_ask_for_and_survives_a_restart() {
    let storage = SharedStorage::default();
    let opts = WallOptions {
        platform: Platform::Mac,
        geometry: CellGeometry {
            stride: Point::new(0.6, 1.2),
            padding: Point::new(0.4, 0.4),
            scale_z: 1.0,
        },
        ..Default::default()
    };

    {
        let mut h = Harness::with_storage(storage.clone(), "size-scope", opts.clone());

        // Undialled, a new terminal is 100 by 30.
        assert_eq!(h.wall.config().new_terminal_cells(), (100, 30));
        let first = h.spawn();
        assert_eq!(cells_of(&h, &first), (100, 30));

        // Dialled, the next one opens at the new size, and the one already
        // open keeps its own.
        h.run_ok("wall.config newTerminalSize 132x43");
        let second = h.spawn();
        assert_eq!(cells_of(&h, &second), (132, 43));
        assert_eq!(cells_of(&h, &first), (100, 30));
        h.run_ok("wall.config newTerminalSize 90x20");
        assert_eq!(cells_of(&h, &second), (132, 43));

        // Every way of making a terminal asks for it.
        assert_eq!(sizes_asked_by(&mut h, "wall.spawn"), vec![(90, 20)]);
        assert_eq!(sizes_asked_by(&mut h, "terminal.spawn"), vec![(90, 20)]);
        assert_eq!(
            sizes_asked_by(&mut h, &format!("wall.split right {second}")),
            vec![(90, 20)]
        );

        // A size that is not one is refused naming the knob, and changes nothing.
        let refused = h.wall.run("wall.config newTerminalSize 90");
        assert!(
            refused.is_err() && refused.text.contains("newTerminalSize"),
            "{}",
            refused.text
        );
        assert_eq!(h.wall.config().new_terminal_cells(), (90, 20));
    }

    // The size is in the store with the other dialled knobs.
    let mut again = Harness::with_storage(storage, "size-scope", opts);
    assert_eq!(again.wall.config().new_terminal_cells(), (90, 20));
    assert_eq!(sizes_asked_by(&mut again, "wall.spawn"), vec![(90, 20)]);
    again.run_ok("wall.config newTerminalSize default");
    assert_eq!(sizes_asked_by(&mut again, "wall.spawn"), vec![(100, 30)]);
}

// ── Panel sizes (`wall.<panel> width|size`) ──────────────────────────────────

#[test]
fn a_resized_panel_moves_the_dock_layout_and_keeps_its_size_through_a_restart() {
    use wall_core::dock::{PanelKind, DOCK_WIDTHS};

    let storage = SharedStorage::default();
    let opts = WallOptions {
        platform: Platform::Mac,
        geometry: CellGeometry {
            stride: Point::new(0.6, 1.2),
            padding: Point::new(0.4, 0.4),
            scale_z: 1.0,
        },
        ..Default::default()
    };

    {
        let mut h = Harness::with_storage(storage.clone(), "resize-scope", opts.clone());
        h.run_ok("wall.sidebar right");
        h.run_ok("wall.settings right");
        let before = h.frame().panels.dock;
        assert_eq!(before.widths, DOCK_WIDTHS);
        assert_eq!(before.offset(PanelKind::Settings), DOCK_WIDTHS.sidebar);

        // The sidebar wider: settings, stacked inside it, moves over, and
        // the topbar's inset and the edge taken from the canvas follow.
        h.run_ok("wall.sidebar width 400");
        let after = h.frame().panels.dock;
        assert_eq!(after.widths.sidebar, 400.0);
        assert_eq!(after.offset(PanelKind::Settings), 400.0);
        assert_eq!(after.edges.right, 400.0 + DOCK_WIDTHS.settings);
        assert_eq!(
            after.inset.right - before.inset.right,
            400.0 - DOCK_WIDTHS.sidebar
        );
        assert_eq!(h.frame().panels.sidebar.size.dock_width, Some(400.0));

        // A floating size and the palette's are in the frame for the panels to read.
        h.run_ok("wall.help float");
        h.run_ok("wall.help size 520 360");
        h.run_ok("wall.palette size 700");
        let frame = h.frame();
        assert_eq!(frame.panels.help_panel.size.float_width, Some(520.0));
        assert_eq!(frame.panels.help_panel.size.float_height, Some(360.0));
        assert_eq!(frame.panels.palette.float_width, Some(700.0));
        // A floating panel takes no edge, whatever its size.
        assert_eq!(frame.panels.dock.edges.right, 400.0 + DOCK_WIDTHS.settings);
    }

    let mut again = Harness::with_storage(storage, "resize-scope", opts);
    let frame = again.frame();
    assert_eq!(frame.panels.dock.widths.sidebar, 400.0);
    assert_eq!(frame.panels.dock.offset(PanelKind::Settings), 400.0);
    assert_eq!(frame.panels.help_panel.size.float_height, Some(360.0));
    assert_eq!(frame.panels.palette.float_width, Some(700.0));

    // The default again, and the layout is the standard one.
    again.run_ok("wall.sidebar width default");
    assert_eq!(again.frame().panels.dock.widths, DOCK_WIDTHS);
}

// ── The settings window's section (`wall.settings section`) ──────────────────

#[test]
fn the_settings_section_shown_is_kept_through_a_restart() {
    let storage = SharedStorage::default();
    let opts = WallOptions {
        platform: Platform::Mac,
        geometry: CellGeometry {
            stride: Point::new(0.6, 1.2),
            padding: Point::new(0.4, 0.4),
            scale_z: 1.0,
        },
        ..Default::default()
    };
    {
        let mut h = Harness::with_storage(storage.clone(), "section-scope", opts.clone());
        assert_eq!(h.frame().panels.settings_panel.section, None);
        h.run_ok("wall.settings section groups");
        assert_eq!(
            h.frame().panels.settings_panel.section.as_deref(),
            Some("groups")
        );
        // Placing or sizing the window leaves the section alone.
        h.run_ok("wall.settings float 40 60");
        h.run_ok("wall.settings size 900 600");
        assert_eq!(
            h.frame().panels.settings_panel.section.as_deref(),
            Some("groups")
        );
        // A section that is not one is refused, and nothing changes.
        assert!(h.wall.run("wall.settings section menu").is_err());
    }
    let mut again = Harness::with_storage(storage, "section-scope", opts);
    let panel = again.frame().panels.settings_panel;
    assert_eq!(panel.section.as_deref(), Some("groups"));
    assert_eq!(panel.size.float_width, Some(900.0));
    assert_eq!(
        again.wall.run("wall.settings section").text,
        "OK: settings shows groups"
    );
}

// ── The sidebar's right-click menus (`wall.menu row|agent`) ──────────────────

#[test]
fn a_rows_menu_opens_for_a_hidden_terminal_and_an_agents_attach_can_bring_its_view() {
    use wall_core::menu::{MenuTarget, TerminalPart};

    let mut h = Harness::new();
    let t1 = h.spawn();
    let t2 = h.spawn();
    h.run_ok(&format!("wall.hide {t2}"));

    // A hidden terminal has no window, so no menu on the canvas; its row
    // in the sidebar has one.
    assert!(h.wall.run(format!("wall.menu terminal {t2}")).is_err());
    h.run_ok(&format!("wall.menu row {t2} 30 200"));
    let menu = h.frame().menu.expect("the row's menu is open");
    assert_eq!(
        menu.target,
        MenuTarget::Terminal {
            id: t2.clone(),
            part: TerminalPart::Row,
        }
    );
    assert_eq!((menu.at.x, menu.at.y), (30.0, 200.0));
    // It stays open as the terminal is shown and hidden under it (its rows
    // change), and goes when the terminal does.
    h.run_ok(&format!("wall.show {t2}"));
    assert!(h.frame().menu.is_some());
    h.run_ok(&format!("wall.hide {t2}"));
    assert!(h.frame().menu.is_some());
    h.run_ok(&format!("terminal.kill {t2}"));
    assert!(h.frame().menu.is_none());
    // A window's menu still closes when its terminal is hidden.
    h.run_ok(&format!("wall.menu terminal {t1}"));
    h.run_ok(&format!("wall.hide {t1}"));
    assert!(h.frame().menu.is_none());
    assert!(h.wall.run("wall.menu row nope").is_err());

    // An agent's row: the agent must be one the wall knows of.
    h.wall.set_bus_snapshot(
        Some(AgentsSnapshot {
            gen: 1,
            host: Some("laptop-2".into()),
            dirs: Vec::new(),
            agents: vec![AgentRecord {
                name: "coder".into(),
                host: Some("laptop-2".into()),
                live: true,
                attached: Some(true),
                status: Some("idle".into()),
                ..AgentRecord::default()
            }],
            ..AgentsSnapshot::default()
        }),
        "",
    );
    h.run_ok("wall.menu agent coder@laptop-2 12 340");
    assert!(matches!(
        h.frame().menu.map(|m| m.target),
        Some(MenuTarget::Agent { target }) if target.starts_with("coder")
    ));
    let nobody = h.wall.run("wall.menu agent nobody@nowhere");
    assert!(
        nobody.is_err() && nobody.text.contains("no agent 'nobody@nowhere'"),
        "{}",
        nobody.text
    );
    h.run_ok("wall.menu close");

    // `attach … view`: the terminal the attach asks for lands with its
    // Agent View open; a plain attach of another leaves the view shut.
    let before = h.wall.snapshot().terminals.len();
    h.run_ok("wall.attach coder@laptop-2 view");
    h.settle();
    let snap = h.wall.snapshot();
    assert_eq!(snap.terminals.len(), before + 1);
    let landed = snap
        .terminals
        .iter()
        .find(|t| t.attached.is_some())
        .expect("a terminal attached to the agent");
    assert!(
        h.wall
            .store()
            .agent_view(&landed.id)
            .is_some_and(|v| v.open),
        "the attached terminal's Agent View is open"
    );
    // Asked again, it reveals that terminal and leaves its view open.
    let again = h.wall.run("wall.attach coder@laptop-2 view");
    assert!(
        again.text.contains("revealed") && again.text.contains("with its agent view"),
        "{}",
        again.text
    );
    assert_eq!(h.wall.snapshot().terminals.len(), before + 1);
}

#[test]
fn wall_mode_asks_the_host_for_a_switch_and_carries_on_when_it_fails() {
    use wall_core::run_mode::{ModeSwitch, RunMode, RunModeInfo};
    let mut h = Harness::new();
    // Not told how it was started: no button, and no switch.
    assert_eq!(h.wall.run_mode().button(), None);
    let refused = h.wall.run("wall.mode live");
    assert!(
        refused.is_err() && refused.text.contains("cannot switch"),
        "{}",
        refused.text
    );

    h.wall.set_run_mode(RunModeInfo {
        mode: RunMode::Compiled,
        tree: Some("/src/wall-live".to_string()),
        build: Some("e9c7f55 wall-live 2026-11-27 15:33".to_string()),
        log: None,
    });
    let said = h.wall.run("wall.mode");
    assert_eq!(
        said.text,
        "OK: mode compiled\ntree /src/wall-live\nbuild e9c7f55 wall-live 2026-11-27 15:33"
    );
    assert_eq!(said.data.unwrap()["mode"], "compiled");
    assert_eq!(
        h.wall.run_mode().button().unwrap().verb.as_deref(),
        Some("wall.mode live")
    );

    let started = h.wall.run("wall.mode live");
    assert!(
        started
            .text
            .contains("booting the tree under relax from /src/wall-live"),
        "{}",
        started.text
    );
    h.pump();
    assert_eq!(
        h.mode_switches,
        vec![(ModeSwitch::Live, "/src/wall-live".to_string())]
    );
    assert!(
        h.wall.notice().unwrap().starts_with("switching to live"),
        "{:?}",
        h.wall.notice()
    );
    // One at a time: a second click asks the host for nothing.
    assert!(h.wall.run("wall.mode finish").is_err());
    h.pump();
    assert_eq!(h.mode_switches.len(), 1);

    h.run_ok("wall.mode report relax is compiling");
    assert_eq!(
        h.wall.notice(),
        Some("switching to live: relax is compiling")
    );
    assert!(h
        .wall
        .run_mode()
        .button()
        .unwrap()
        .tooltip
        .contains("relax is compiling"));

    h.run_ok("wall.mode failed relax exited with status 101");
    assert_eq!(
        h.wall.notice(),
        Some("the switch to live failed: relax exited with status 101")
    );
    assert_eq!(h.wall.run_mode().switching, None);
    assert!(
        h.wall.run("wall.mode failed again").is_err(),
        "nothing left to fail"
    );
    assert!(
        h.wall.run("wall.mode compiled /src/x").is_err(),
        "compiled takes no tree"
    );
    assert!(h
        .wall
        .run("wall.mode jit")
        .text
        .contains("live|compiled|finish"));

    // Another tree, named: the switch runs from it.
    h.run_ok("wall.mode finish /src/other tree");
    h.pump();
    assert_eq!(
        h.mode_switches[1],
        (ModeSwitch::Finish, "/src/other tree".to_string())
    );
}

#[test]
fn the_graph_draws_spawns_and_messages_between_the_terminals_agents_are_in() {
    use wall_core::graph::{EdgeKind, FADE_MS, TRAVEL_MS};
    let mut h = Harness::new();
    let agent = |name: &str, host: &str, parent: &str| AgentRecord {
        name: name.to_owned(),
        host: Some(host.to_owned()),
        parent: parent.to_owned(),
        live: true,
        status: Some("idle".to_owned()),
        ..Default::default()
    };
    h.wall.set_bus_snapshot(
        Some(AgentsSnapshot {
            gen: 1,
            host: Some("m2".to_owned()),
            agents: vec![
                agent("lead", "m2", ""),
                agent("ui", "m2", "lead"),
                agent("far", "hub", ""),
            ],
            ..Default::default()
        }),
        "",
    );
    h.run_ok("wall.attach lead");
    h.pump();
    h.run_ok("wall.attach ui");
    h.pump();
    h.settle();

    // The spawn edge is read off the fleet and drawn between the two terminals.
    let listed = h.wall.run("wall.graph");
    assert!(
        listed.text.contains("edge spawn lead@m2 -> ui@m2"),
        "{}",
        listed.text
    );
    assert!(
        listed.text.contains("node far@hub agent (no terminal)"),
        "{}",
        listed.text
    );
    let f = h.frame();
    assert_eq!(f.graph_edges.len(), 1, "{:?}", f.graph_edges);
    let spawn = &f.graph_edges[0];
    assert_eq!(
        (spawn.kind, spawn.from.as_str(), spawn.to.as_str()),
        (EdgeKind::Spawn, "lead@m2", "ui@m2")
    );
    assert_ne!(spawn.from_terminal, spawn.to_terminal);
    assert!(spawn.from_rect.width() > 0.0 && spawn.to_rect.width() > 0.0);
    assert!(!f.animating, "a spawn edge does not animate");
    assert!(f.message_flights.is_empty());
    // Its curve runs from one window to the other.
    let (first, last) = (spawn.points[0], *spawn.points.last().unwrap());
    let inside = |r: &wall_core::geom::Rect, p: wall_core::geom::Point| {
        p.x >= r.min_x - 1e-9
            && p.x <= r.max_x + 1e-9
            && p.y >= r.min_y - 1e-9
            && p.y <= r.max_y + 1e-9
    };
    assert!(inside(&spawn.from_rect, first) && inside(&spawn.to_rect, last));
    assert!(!spawn.faint);

    // A message, named the way an agent names its peer (bare: this host's), is
    // an event: it travels from the sender's terminal to the receiver's and goes,
    // and leaves no line behind while the history is off.
    let sent = h.wall.run("wall.graph.message lead ui review the menu fix");
    assert_eq!(sent.text, "OK: lead@m2 -> ui@m2: 1 message");
    let f = h.frame();
    assert!(
        f.graph_edges.iter().all(|e| e.kind != EdgeKind::Message),
        "no standing message line: {:?}",
        f.graph_edges
    );
    assert_eq!(f.message_flights.len(), 1);
    let flight = &f.message_flights[0];
    assert_eq!(
        (
            flight.from.as_str(),
            flight.to.as_str(),
            flight.preview.as_str()
        ),
        ("lead@m2", "ui@m2", "review the menu fix")
    );
    assert_eq!((flight.progress, flight.alpha), (0.0, 1.0));
    assert_eq!(flight.head, flight.points[0], "it leaves from the sender");
    assert!(f.animating, "a message in flight is drawn every frame");
    h.now_ms += TRAVEL_MS / 2.0;
    h.wall.tick(TRAVEL_MS / 2000.0, h.now_ms);
    let f = h.frame();
    let flight = &f.message_flights[0];
    assert!((flight.progress - 0.5).abs() < 1e-9, "{}", flight.progress);
    assert!(flight.trail.len() >= 2 && *flight.trail.last().unwrap() == flight.head);
    h.now_ms += TRAVEL_MS / 2.0;
    h.wall.tick(TRAVEL_MS / 2000.0, h.now_ms);
    let f = h.frame();
    let flight = &f.message_flights[0];
    assert_eq!(flight.progress, 1.0);
    assert_eq!(flight.head, *flight.points.last().unwrap(), "it arrives");
    // Arrived and faded, it is gone, and the wall goes idle.
    h.now_ms += FADE_MS;
    h.wall.tick(FADE_MS / 1000.0, h.now_ms);
    let f = h.frame();
    assert!(f.message_flights.is_empty() && !f.animating);
    // With the history on, the messages sent are a faint line, bundled like the rest.
    h.run_ok("wall.config messageHistory true");
    let f = h.frame();
    let msg = f
        .graph_edges
        .iter()
        .find(|e| e.kind == EdgeKind::Message)
        .expect("drawn as history");
    assert_eq!(
        (msg.count, msg.label.as_deref(), msg.faint),
        (1, Some("review the menu fix"), true)
    );
    assert!(!f.animating, "history does not animate");
    h.run_ok("wall.config messageHistory false");
    // One to an agent with no terminal is listed, not drawn; one read from a
    // backlog never flies.
    assert_eq!(
        h.wall
            .note_message("ui", "far@hub", "ping", Some("2026-11-28T17:00:00Z"), None),
        1
    );
    assert!(h.wall.run("wall.graph").text.contains("edge message ui@m2 -> far@hub x1 last 2026-11-28T17:00:00Z \"ping\" (not drawn: an end has no terminal)"));
    assert!(!h.frame().animating);

    // A link of one's own, labelled, between terminals by id.
    let (a, b) = (spawn.from_terminal.clone(), spawn.to_terminal.clone());
    // A terminal an agent is in names that agent: the link is between the agents.
    let linked = h.wall.run(format!("wall.graph.link {b} {a} waits on"));
    assert_eq!(linked.text, "OK: linked ui@m2 -> lead@m2 \"waits on\"");
    assert!(h
        .frame()
        .graph_edges
        .iter()
        .any(|e| e.kind == EdgeKind::Link && e.label.as_deref() == Some("waits on")));
    assert!(
        h.wall.run("wall.graph.link lead lead x").is_err(),
        "two ends"
    );
    h.run_ok(&format!("wall.graph.unlink {a} {b}"));
    assert!(h.wall.run(format!("wall.graph.unlink {a} {b}")).is_err());

    // Hidden, nothing is drawn; the graph is still listed.
    h.run_ok("wall.graph hide");
    assert!(h.frame().graph_edges.is_empty());
    assert!(h
        .wall
        .run("wall.graph")
        .text
        .starts_with("OK: graph hidden"));
    h.run_ok("wall.graph show");
    assert_eq!(
        h.wall.run("wall.graph.clear messages").text,
        "OK: cleared 2 edges"
    );
    assert_eq!(h.frame().graph_edges.len(), 1, "the spawn edge stays");
    let data = h.wall.run("wall.graph").data.unwrap();
    assert_eq!(data["edges"][0]["kind"], "spawn");
}

#[test]
fn a_live_message_after_a_long_idle_starts_its_flight_at_the_sender() {
    use wall_core::graph::TRAVEL_MS;
    let mut h = Harness::new();
    let a = h.spawn();
    let b = h.spawn();
    h.settle();
    assert!(!h.frame().animating, "settled and idle");
    // The wall goes idle: nothing ticks it for half a minute. The host's clock
    // goes on, and a message arriving now is stamped with it.
    let arrived = h.now_ms + 30_000.0;
    assert_eq!(h.wall.note_message(&a, &b, "hi", None, Some(arrived)), 1);
    let f = h.frame();
    assert_eq!(f.message_flights.len(), 1);
    assert_eq!(
        f.message_flights[0].progress, 0.0,
        "it leaves from the sender"
    );
    assert!(f.animating, "it is drawn every frame");
    // The next tick, a frame later, finds it just leaving, not long gone.
    h.now_ms = arrived + 16.0;
    h.wall.tick(0.016, h.now_ms);
    let f = h.frame();
    assert_eq!(f.message_flights.len(), 1, "still in flight");
    let p = f.message_flights[0].progress;
    assert!(p > 0.0 && p < 16.0 / TRAVEL_MS, "{p}");
    assert!(f.animating);
}

#[test]
fn a_clip_routes_its_wires_through_it_and_keeps_them_across_a_restart_until_unlinked() {
    let storage = SharedStorage::default();
    let opts = WallOptions {
        platform: Platform::Mac,
        geometry: CellGeometry {
            stride: Point::new(0.6, 1.2),
            padding: Point::new(0.4, 0.4),
            scale_z: 1.0,
        },
        ..Default::default()
    };
    let (a, b, c) = {
        let mut h = Harness::with_storage(storage.clone(), "clip-scope", opts.clone());
        let (a, b, c) = (h.spawn(), h.spawn(), h.spawn());
        h.run_ok(&format!("terminal.move {b} 300 0"));
        h.run_ok(&format!("terminal.move {c} 300 -80"));
        h.run_ok(&format!("wall.graph.link {a} {b}"));
        h.run_ok(&format!("wall.graph.link {a} {c}"));
        h.settle();
        assert!(h.frame().clips.is_empty());
        // A tie line down across both wires, half way: one clip holding both.
        let f = h.frame();
        let mid = |e: &wall_core::wall::GraphEdgeFrame| e.points[e.points.len() / 2];
        let (m1, m2) = (mid(&f.graph_edges[0]), mid(&f.graph_edges[1]));
        let x = (m1.x + m2.x) * 0.5;
        let (top, bottom) = (m1.y.max(m2.y) + 20.0, m1.y.min(m2.y) - 20.0);
        let said = h.wall.run(format!("wall.clip.cut {x} {top} {x} {bottom}"));
        assert_eq!(said.text, "OK: placed c-1 holding 2 wires");
        let f = h.frame();
        assert_eq!(f.clips.len(), 1);
        assert!(!f.clips[0].bar.ghosted);
        // Both wires now pass through the clip, in their slots across it.
        let clip = &h.wall.store().clips()["c-1"];
        let near_clip = |e: &wall_core::wall::GraphEdgeFrame| {
            e.points
                .iter()
                .map(|p| (p.x - clip.x).hypot(p.y - clip.y))
                .fold(f64::MAX, f64::min)
        };
        let spacing = h.wall.config().clip_spacing / h.wall.camera().zoom();
        for e in &f.graph_edges {
            // Its entry and exit points: a slot across, a clip's half depth along.
            assert!(
                near_clip(e) <= 2.0 * spacing,
                "{} passes the clip: {} vs {spacing}",
                e.to_terminal,
                near_clip(e)
            );
        }
        assert!(h.wall.run("wall.clips").text.contains("clip c-1 at"));
        (a, b, c)
    };

    // A restart: the graph starts empty (links are not kept, the fleet not yet
    // read), and the clip keeps its strands.
    let mut h = Harness::with_storage(storage, "clip-scope", opts);
    for id in [&a, &b, &c] {
        h.wall
            .terminal_appeared(TerminalAppeared::adopted(id, 80, 24));
    }
    assert!(h.wall.graph_view().edges.is_empty());
    assert_eq!(h.wall.store().clips()["c-1"].strands.len(), 2);
    let f = h.frame();
    assert!(f.clips[0].bar.ghosted, "no wire runs through it yet");
    // Clearing the graph (here one unrelated link) takes nothing from the
    // clip: its pairs have no edge to remove.
    h.run_ok(&format!("wall.graph.link {b} {c}"));
    assert_eq!(h.wall.run("wall.graph.clear").text, "OK: cleared 1 edge");
    assert_eq!(h.wall.store().clips()["c-1"].strands.len(), 2);
    // One edge comes back, and is taken out again on purpose while the other
    // pair is still missing from the graph: only its own strand leaves.
    h.run_ok(&format!("wall.graph.link {a} {c}"));
    assert!(!h.frame().clips[0].bar.ghosted, "a wire runs through it");
    h.run_ok(&format!("wall.graph.unlink {a} {c}"));
    assert_eq!(
        h.wall.store().clips()["c-1"].strands,
        vec![wall_core::clips::Pair::new(&a, &b)],
        "the pair not yet back keeps its strand"
    );
    // That one comes back through the clip, and unlinking its last edge, on
    // purpose, takes its strand out: the clip, unpinned and empty, goes.
    h.run_ok(&format!("wall.graph.link {a} {b}"));
    assert!(!h.frame().clips[0].bar.ghosted);
    h.run_ok(&format!("wall.graph.unlink {a} {b}"));
    assert!(
        h.wall.store().clips().is_empty(),
        "unpinned and empty: gone"
    );
}

#[test]
fn a_clip_moves_with_a_group_only_when_every_wire_it_holds_is_inside() {
    let mut h = Harness::new();
    let (a, b, c) = (h.spawn(), h.spawn(), h.spawn());
    h.run_ok(&format!("terminal.move {c} 400 0"));
    h.run_ok(&format!("wall.graph.link {a} {b}"));
    h.run_ok(&format!("wall.graph.link {a} {c}"));
    h.run_ok(&format!("wall.group {a} {b}"));
    h.run_ok(&format!("wall.clip.add 10 10 0 {a} {b}"));
    h.run_ok(&format!("wall.clip.add 20 20 0 {a} {b} {a} {c}"));
    h.run_ok("wall.group.move g-1 5 -3");
    let clips = h.wall.store().clips();
    assert_eq!(
        (clips["c-1"].x, clips["c-1"].y),
        (15.0, 7.0),
        "both ends inside: it rides"
    );
    assert_eq!(
        (clips["c-2"].x, clips["c-2"].y),
        (20.0, 20.0),
        "a wire leaves: it stays"
    );
}

#[test]
fn stored_clips_that_cannot_be_read_are_left_out_one_by_one_and_said() {
    let storage = SharedStorage::default();
    let doc = serde_json::json!({
        "clips": {
            "c-1": { "x": 1.0, "y": 2.0, "angle": 90.0, "strands": [{ "a": "t1", "b": "t2" }] },
            "c-2": { "x": 1.0, "y": 2.0, "angle": null },
            "c-3": "junk",
        }
    });
    storage
        .save("bad-clips", &serde_json::to_vec(&doc).unwrap())
        .unwrap();
    let mut h = Harness::with_storage(storage, "bad-clips", WallOptions::default());
    let clips = h.wall.store().clips();
    assert_eq!(
        clips.keys().collect::<Vec<_>>(),
        ["c-1"],
        "the readable one stays"
    );
    assert_eq!(clips["c-1"].angle, 90.0);
    // Said at the first tick, on the host's clock.
    h.now_ms += 16.0;
    h.wall.tick(0.016, h.now_ms);
    let notice = h.frame().notice.unwrap_or_default();
    assert!(notice.contains("c-2") && notice.contains("c-3"), "{notice}");
    // A non-finite angle is refused by every clip verb.
    assert!(h.wall.run("wall.clip.add 0 0 NaN").is_err());
    assert!(h.wall.run("wall.clip.add 0 0 inf").is_err());
    assert!(h.wall.run("wall.clip.rotate c-1 NaN").is_err());
    assert!(h.wall.run("wall.clip.move c-1 inf 0").is_err());
    assert_eq!(h.wall.store().clips()["c-1"].angle, 90.0);
    // Before the agent bus is read, an agent named without its host would be
    // stored bare and never match its edges: refused.
    let bare = h.wall.run("wall.clip.add 0 0 0 lead ui");
    assert!(
        bare.is_err() && bare.text.contains("name@host"),
        "{}",
        bare.text
    );
}

#[test]
fn a_clips_field_that_is_no_map_is_said_too() {
    let storage = SharedStorage::default();
    storage.save("odd-clips", br#"{"clips": 5}"#).unwrap();
    let mut h = Harness::with_storage(storage, "odd-clips", WallOptions::default());
    assert!(h.wall.store().clips().is_empty());
    h.now_ms += 16.0;
    h.wall.tick(0.016, h.now_ms);
    let notice = h.frame().notice.unwrap_or_default();
    assert!(notice.contains("not a map of clips"), "{notice}");
}

#[test]
fn a_refused_header_drop_puts_riding_clips_back_and_a_drag_saves_them_once() {
    let storage = SharedStorage::default();
    let mut h = Harness::with_storage(
        storage.clone(),
        "ride-scope",
        WallOptions {
            platform: Platform::Mac,
            ..Default::default()
        },
    );
    let (ids, g1, g2) = two_groups(&mut h, "split", None);
    h.run_ok("wall.snap off");
    h.run_ok(&format!("wall.graph.link {} {}", ids[0], ids[1]));
    h.run_ok(&format!("wall.clip.add 5 5 0 {} {}", ids[0], ids[1]));
    let stored_x = || -> f64 {
        let bytes = storage.load("ride-scope").unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        v["clips"]["c-1"]["x"].as_f64().unwrap()
    };
    assert_eq!(stored_x(), 5.0);
    let frames = h.frame().groups;
    let header = frames.iter().find(|g| g.id == g1).unwrap().header_rect;
    let target = frames.iter().find(|g| g.id == g2).unwrap().frame_rect;
    let grab = Point::new(header.min_x + 2.0, (header.min_y + header.max_y) * 0.5);
    let (s0, s1) = (h.screen_pt(grab), h.screen_pt(rect_center(target)));
    let down = h.ptr(s0, Some(Button::Left), Buttons::LEFT, MODS_NONE);
    h.wall.pointer_down(&down, &h.screens);
    let over = h.ptr(s1, None, Buttons::LEFT, MODS_NEST);
    h.wall.pointer_move(&over, &h.screens);
    // Mid-drag the clip rides along, and nothing is written yet.
    assert!(h.wall.store().clips()["c-1"].x > 5.0 + 1.0);
    assert_eq!(stored_x(), 5.0, "a drag saves at its end, not each step");
    let up = h.ptr(s1, Some(Button::Left), Buttons::NONE, MODS_NEST);
    h.wall.pointer_up(&up, &h.screens);
    h.pump();
    // The split refuses it: the group goes back, and its clip with it.
    assert!(h.wall.notice().is_some_and(|n| n.contains("couldn't nest")));
    let c = &h.wall.store().clips()["c-1"];
    assert!(
        (c.x - 5.0).abs() < 1e-9 && (c.y - 5.0).abs() < 1e-9,
        "{c:?}"
    );
    assert!((stored_x() - 5.0).abs() < 1e-9);
}

/// Three terminals, `a` linked to `b` and to `c`, the two wires crossing
/// empty canvas: where each wire's middle is.
fn two_wires(h: &mut Harness) -> (String, String, String, Point, Point) {
    let (a, b, c) = (h.spawn(), h.spawn(), h.spawn());
    h.run_ok("wall.snap off");
    h.run_ok(&format!("terminal.move {b} 300 0"));
    h.run_ok(&format!("terminal.move {c} 300 -80"));
    h.run_ok(&format!("wall.graph.link {a} {b}"));
    h.run_ok(&format!("wall.graph.link {a} {c}"));
    h.settle();
    let f = h.frame();
    let mid = |to: &str| {
        let e = f.graph_edges.iter().find(|e| e.to_terminal == to).unwrap();
        e.points[e.points.len() / 2]
    };
    let (mb, mc) = (mid(&b), mid(&c));
    (a, b, c, mb, mc)
}

const MODS_TIE: Mods = Mods {
    shift: true,
    alt: true,
    ..MODS_NONE
};

#[test]
fn an_option_shift_drag_across_wires_previews_then_ties_them_with_a_clip() {
    let mut h = Harness::new();
    let (_, _, _, mb, mc) = two_wires(&mut h);
    let x = (mb.x + mc.x) * 0.5;
    let (top, bottom) = (
        Point::new(x, mb.y.max(mc.y) + 15.0),
        Point::new(x, mb.y.min(mc.y) - 15.0),
    );
    assert!(
        h.wall.hit(top).is_none() && h.wall.hit(bottom).is_none(),
        "empty canvas"
    );
    let (s0, s1) = (h.screen_pt(top), h.screen_pt(bottom));
    let down = h.ptr(s0, Some(Button::Left), Buttons::LEFT, MODS_TIE);
    h.wall.pointer_down(&down, &h.screens);
    let over = h.ptr(s1, None, Buttons::LEFT, MODS_TIE);
    h.wall.pointer_move(&over, &h.screens);
    // While drawn: the line, what letting go would do, and the wires it crosses lit.
    let f = h.frame();
    let line = f.tie_line.as_ref().expect("a tie line is drawn");
    assert!(
        matches!(&line.would, wall_core::clips::CutPreview::Place { wires, .. } if wires.len() == 2),
        "{:?}",
        line.would
    );
    assert_eq!(f.graph_edges.iter().filter(|e| e.lit).count(), 2);
    assert!(f.lasso.is_none(), "not a lasso");
    let up = h.ptr(s1, Some(Button::Left), Buttons::NONE, MODS_TIE);
    h.wall.pointer_up(&up, &h.screens);
    h.pump();
    let f = h.frame();
    assert!(f.tie_line.is_none());
    assert!(f.graph_edges.iter().all(|e| !e.lit));
    let clips = h.wall.store().clips();
    assert_eq!(clips.len(), 1);
    assert_eq!(clips["c-1"].strands.len(), 2);
    // The same line again, across the clip now: it goes.
    h.drag_world(top, bottom, MODS_TIE);
    assert!(
        h.wall.store().clips().is_empty(),
        "a line across a clip removes it"
    );
}

#[test]
fn a_clip_drags_turns_with_shift_and_dropped_across_a_wire_gathers_it() {
    let mut h = Harness::new();
    let (a, b, _, mb, mc) = two_wires(&mut h);
    // Holding a-b only, placed on its wire.
    h.run_ok(&format!("wall.clip.add {} {} 90 {a} {b}", mb.x, mb.y));
    let at = |h: &Harness| {
        let c = &h.wall.store().clips()["c-1"];
        (Point::new(c.x, c.y), c.angle)
    };
    let start = at(&h).0;
    // Dragged: it follows the pointer.
    h.drag_world(start, Point::new(start.x + 10.0, start.y + 5.0), MODS_NONE);
    let (moved, _) = at(&h);
    assert!((moved.x - start.x - 10.0).abs() < 1e-6 && (moved.y - start.y - 5.0).abs() < 1e-6);
    // Shift-dragged from off its centre (out along its bar): it turns by
    // how far the pointer goes round it, in 15 degree steps, with no jump.
    let spacing = h.wall.config().clip_spacing / h.wall.camera().zoom();
    let r = spacing * 2.2;
    let (_, a0) = at(&h);
    let across = (a0 + 90.0).to_radians();
    let grab = Point::new(moved.x + r * across.cos(), moved.y + r * across.sin());
    let swept = (a0 + 90.0 - 35.0).to_radians();
    let to = Point::new(moved.x + r * swept.cos(), moved.y + r * swept.sin());
    h.drag_world(grab, to, MODS_SHIFT);
    let (still, angle) = at(&h);
    assert_eq!(still, moved, "turning does not move it");
    assert_eq!(
        angle, 60.0,
        "90 turned by -35 degrees, to the 15 degree step"
    );
    h.run_ok("wall.clip.rotate c-1 90");
    // Dropped across the a-c wire: it gathers it.
    h.drag_world(moved, mc, MODS_NONE);
    assert_eq!(
        h.wall.store().clips()["c-1"].strands.len(),
        2,
        "{:?}",
        h.wall.store().clips()
    );
}

#[test]
fn a_cancelled_tie_line_or_clip_drag_leaves_nothing_behind() {
    let mut h = Harness::new();
    let (a, b, _, mb, mc) = two_wires(&mut h);
    let x = (mb.x + mc.x) * 0.5;
    let (top, bottom) = (
        Point::new(x, mb.y.max(mc.y) + 15.0),
        Point::new(x, mb.y.min(mc.y) - 15.0),
    );
    // A tie line, then the window loses focus mid-drag.
    let (s0, s1) = (h.screen_pt(top), h.screen_pt(bottom));
    let down = h.ptr(s0, Some(Button::Left), Buttons::LEFT, MODS_TIE);
    h.wall.pointer_down(&down, &h.screens);
    let over = h.ptr(s1, None, Buttons::LEFT, MODS_TIE);
    h.wall.pointer_move(&over, &h.screens);
    assert!(h.frame().tie_line.is_some());
    h.wall.blur();
    let f = h.frame();
    assert!(f.tie_line.is_none() && f.graph_edges.iter().all(|e| !e.lit));
    assert!(h.wall.store().clips().is_empty());
    // A clip dragged, then the same: it goes back where it was grabbed.
    h.run_ok(&format!("wall.clip.add {} {} 90 {a} {b}", mb.x, mb.y));
    let start = h.wall.store().clips()["c-1"].clone();
    let (g0, g1) = (h.screen_pt(mb), h.screen_pt(Point::new(mb.x + 20.0, mb.y)));
    let down = h.ptr(g0, Some(Button::Left), Buttons::LEFT, MODS_NONE);
    h.wall.pointer_down(&down, &h.screens);
    let over = h.ptr(g1, None, Buttons::LEFT, MODS_NONE);
    h.wall.pointer_move(&over, &h.screens);
    assert_ne!(h.wall.store().clips()["c-1"].x, start.x, "it followed");
    h.wall.blur();
    assert_eq!(h.wall.store().clips()["c-1"], start, "put back");
}

#[test]
fn a_pure_turn_gathers_nothing_and_hidden_clips_cannot_be_grabbed() {
    let mut h = Harness::new();
    let (a, b, c, _, _) = two_wires(&mut h);
    let spacing = h.wall.config().clip_spacing / h.wall.camera().zoom();
    // Near `a`, where its two wires still run close: a clip on the a-b wire
    // lying along it (angle 90), whose bar would cross the a-c wire once
    // turned upright.
    let f = h.frame();
    let wire = |to: &str| {
        f.graph_edges
            .iter()
            .find(|e| e.to_terminal == to)
            .unwrap()
            .points
            .clone()
    };
    let (wb, wc) = (wire(&b), wire(&c));
    let k = (1..wb.len())
        .find(|&k| (wb[k].y - wc[k].y).abs() > spacing * 0.8)
        .unwrap();
    let mb = wb[k];
    assert!(
        (mb.y - wc[k].y).abs() < spacing * 2.0,
        "close enough to gather"
    );
    h.run_ok(&format!("wall.clip.add {} {} 90 {a} {b}", mb.x, mb.y));
    let grab = Point::new(mb.x - spacing * 2.2, mb.y);
    // Shift held to turn, let go before the release: still a pure turn.
    let (s0, s1) = (
        h.screen_pt(grab),
        h.screen_pt(Point::new(mb.x, mb.y + spacing * 2.2)),
    );
    let down = h.ptr(s0, Some(Button::Left), Buttons::LEFT, MODS_SHIFT);
    h.wall.pointer_down(&down, &h.screens);
    let over = h.ptr(s1, None, Buttons::LEFT, MODS_SHIFT);
    h.wall.pointer_move(&over, &h.screens);
    let up = h.ptr(s1, Some(Button::Left), Buttons::NONE, MODS_NONE);
    h.wall.pointer_up(&up, &h.screens);
    h.pump();
    assert_ne!(h.wall.store().clips()["c-1"].angle, 90.0, "it turned");
    assert_eq!(
        h.wall.store().clips()["c-1"].strands.len(),
        1,
        "and gathered nothing"
    );
    // Hidden graph: the clip is not drawn, so a press there pans.
    h.run_ok("wall.graph hide");
    let before = h.wall.store().clips()["c-1"].clone();
    h.drag_world(
        Point::new(mb.x, mb.y),
        Point::new(mb.x + 30.0, mb.y),
        MODS_NONE,
    );
    assert_eq!(h.wall.store().clips()["c-1"], before, "not grabbed");
    assert!(h.wall.clip_menu_at(Point::new(mb.x, mb.y)).is_none());
}

#[test]
fn a_clip_turned_from_its_centre_or_shift_pressed_mid_drag_never_jumps() {
    let mut h = Harness::new();
    let (a, b, _, mb, _) = two_wires(&mut h);
    h.run_ok(&format!("wall.clip.add {} {} 90 {a} {b}", mb.x, mb.y));
    let pose = |h: &Harness| {
        let c = &h.wall.store().clips()["c-1"];
        (Point::new(c.x, c.y), c.angle)
    };
    let zoom = h.wall.camera().zoom();
    // Grabbed at its very centre and Shift-dragged straight out: the pointer
    // names a direction only once out, so nothing turns.
    let out = Point::new(mb.x + 40.0 / zoom, mb.y + 40.0 / zoom);
    h.drag_world(mb, out, MODS_SHIFT);
    assert_eq!(pose(&h), (mb, 90.0), "no jump from the centre");
    // Turned from out along its bar, then brought back near the centre
    // mid-turn: the angle holds there, no spin.
    let r0 = 20.0 / zoom;
    let (t0, t1, t2) = (
        h.screen_pt(Point::new(mb.x - 10.0 / zoom, mb.y)),
        h.screen_pt(Point::new(mb.x - r0 * 0.966, mb.y - r0 * 0.259)),
        h.screen_pt(Point::new(mb.x + 2.0 / zoom, mb.y + 1.0 / zoom)),
    );
    let down = h.ptr(t0, Some(Button::Left), Buttons::LEFT, MODS_SHIFT);
    h.wall.pointer_down(&down, &h.screens);
    let out1 = h.ptr(
        h.screen_pt(Point::new(mb.x - r0, mb.y)),
        None,
        Buttons::LEFT,
        MODS_SHIFT,
    );
    h.wall.pointer_move(&out1, &h.screens);
    let round = h.ptr(t1, None, Buttons::LEFT, MODS_SHIFT);
    h.wall.pointer_move(&round, &h.screens);
    let (_, turned) = pose(&h);
    let near = h.ptr(t2, None, Buttons::LEFT, MODS_SHIFT);
    h.wall.pointer_move(&near, &h.screens);
    assert_eq!(pose(&h).1, turned, "held near the centre");
    let up = h.ptr(t2, Some(Button::Left), Buttons::NONE, MODS_SHIFT);
    h.wall.pointer_up(&up, &h.screens);
    h.pump();
    h.run_ok("wall.clip.rotate c-1 90");
    // Moved, then Shift pressed with the pointer still: no turn, no jump.
    // Out along its bar, within its reach (the bar is 6 px each side, and
    // hits a slot and a half beyond).
    let r = 12.0 / zoom;
    let grab = Point::new(mb.x - r, mb.y);
    let (s0, s1) = (
        h.screen_pt(grab),
        h.screen_pt(Point::new(grab.x + 10.0 / zoom, grab.y)),
    );
    let down = h.ptr(s0, Some(Button::Left), Buttons::LEFT, MODS_NONE);
    h.wall.pointer_down(&down, &h.screens);
    let mv = h.ptr(s1, None, Buttons::LEFT, MODS_NONE);
    h.wall.pointer_move(&mv, &h.screens);
    let (moved, _) = pose(&h);
    assert!((moved.x - mb.x - 10.0 / zoom).abs() < 1e-6, "{moved:?}");
    let shift = h.ptr(s1, None, Buttons::LEFT, MODS_SHIFT);
    h.wall.pointer_move(&shift, &h.screens);
    assert_eq!(pose(&h), (moved, 90.0), "Shift pressed: still where it was");
    // Shift let go on an event that also moves: that motion is not lost.
    let s2 = h.screen_pt(Point::new(grab.x + 18.0 / zoom, grab.y));
    let mv2 = h.ptr(s2, None, Buttons::LEFT, MODS_NONE);
    h.wall.pointer_move(&mv2, &h.screens);
    let (again, _) = pose(&h);
    assert!(
        (again.x - mb.x - 18.0 / zoom).abs() < 1e-6,
        "moved with the pointer through the switch: {again:?}"
    );
    let up = h.ptr(s2, Some(Button::Left), Buttons::NONE, MODS_NONE);
    h.wall.pointer_up(&up, &h.screens);
    h.pump();
}

#[test]
fn a_clip_moved_away_and_back_gathers_nothing() {
    let mut h = Harness::new();
    let (a, b, c, _, _) = two_wires(&mut h);
    let spacing = h.wall.config().clip_spacing / h.wall.camera().zoom();
    // Upright where a's two wires still run close: dropped here, it would
    // gather a-c.
    let f = h.frame();
    let wire = |to: &str| {
        f.graph_edges
            .iter()
            .find(|e| e.to_terminal == to)
            .unwrap()
            .points
            .clone()
    };
    let (wb, wc) = (wire(&b), wire(&c));
    let k = (1..wb.len())
        .find(|&k| (wb[k].y - wc[k].y).abs() > spacing * 0.8)
        .unwrap();
    let at = wb[k];
    h.run_ok(&format!("wall.clip.add {} {} 0 {a} {b}", at.x, at.y));
    let zoom = h.wall.camera().zoom();
    let (s0, s1) = (
        h.screen_pt(at),
        h.screen_pt(Point::new(at.x + 30.0 / zoom, at.y)),
    );
    let down = h.ptr(s0, Some(Button::Left), Buttons::LEFT, MODS_NONE);
    h.wall.pointer_down(&down, &h.screens);
    let away = h.ptr(s1, None, Buttons::LEFT, MODS_NONE);
    h.wall.pointer_move(&away, &h.screens);
    // Back, a pixel off, as a hand brings it.
    let s0b = Point::new(s0.x + 1.0, s0.y);
    let back = h.ptr(s0b, None, Buttons::LEFT, MODS_NONE);
    h.wall.pointer_move(&back, &h.screens);
    let up = h.ptr(s0b, Some(Button::Left), Buttons::NONE, MODS_NONE);
    h.wall.pointer_up(&up, &h.screens);
    h.pump();
    assert_eq!(
        h.wall.store().clips()["c-1"].strands.len(),
        1,
        "back where it was: no drop, no gather"
    );
    // The same drag, dropped there after all, would have gathered.
    h.run_ok("wall.clip.gather c-1");
    assert_eq!(h.wall.store().clips()["c-1"].strands.len(), 2);
}

#[test]
fn tie_wires_from_the_palette_arms_the_next_plain_drag_on_the_canvas() {
    let mut h = Harness::new();
    let (_, _, _, mb, mc) = two_wires(&mut h);
    let x = (mb.x + mc.x) * 0.5;
    let (top, bottom) = (
        Point::new(x, mb.y.max(mc.y) + 15.0),
        Point::new(x, mb.y.min(mc.y) - 15.0),
    );
    h.run_ok("wall.clip.draw");
    h.drag_world(top, bottom, MODS_NONE);
    assert_eq!(h.wall.store().clips().len(), 1, "the armed drag tied them");
    // Armed, then used up by a press elsewhere (a terminal): the next plain
    // drag on the canvas pans.
    h.run_ok("wall.clip.draw");
    let first = h.wall.terminal_rect(&h.wall.model().order()[0]).unwrap();
    h.click_world(rect_center(first), MODS_NONE);
    h.drag_world(
        Point::new(x + 5.0, top.y),
        Point::new(x + 5.0, bottom.y),
        MODS_NONE,
    );
    assert_eq!(
        h.wall.store().clips().len(),
        1,
        "the arm went with that press"
    );
    // And Escape disarms it.
    h.run_ok("wall.clip.draw");
    h.key_press("Escape", "Escape", MODS_NONE);
    h.drag_world(
        Point::new(x + 5.0, top.y),
        Point::new(x + 5.0, bottom.y),
        MODS_NONE,
    );
    assert_eq!(h.wall.store().clips().len(), 1, "Escape disarmed it");
    // Disarmed after one: a plain drag pans again.
    h.drag_world(
        Point::new(x + 5.0, top.y),
        Point::new(x + 5.0, bottom.y),
        MODS_NONE,
    );
    assert_eq!(h.wall.store().clips().len(), 1);
}

#[test]
fn wall_mode_restart_is_the_switch_into_the_mode_the_wall_is_in() {
    use wall_core::run_mode::{ModeSwitch, RunMode, RunModeInfo};
    let mut h = Harness::new();
    assert!(h
        .wall
        .run("wall.mode restart")
        .text
        .contains("cannot restart"));
    h.wall.set_run_mode(RunModeInfo {
        mode: RunMode::Live,
        tree: Some("/src/wall-live".to_string()),
        build: None,
        log: None,
    });
    assert!(
        h.wall.run("wall.mode restart /x").is_err(),
        "a restart takes no tree"
    );
    let started = h.wall.run("wall.mode restart");
    assert!(
        started.text.contains("switching to live"),
        "{}",
        started.text
    );
    h.pump();
    assert_eq!(
        h.mode_switches,
        vec![(ModeSwitch::Live, "/src/wall-live".to_string())]
    );
    assert_eq!(
        h.wall.run_mode().restart_button(),
        None,
        "hidden while a switch is under way"
    );
}

#[test]
fn wall_focus_publish_is_off_until_asked_and_names_what_is_focused() {
    use wall_core::focus_publish::{focus_record, FocusRecord, FocusTarget};
    let mut h = Harness::new();
    h.wall.set_bus_snapshot(
        Some(AgentsSnapshot {
            gen: 1,
            host: Some("laptop-2".to_owned()),
            agents: vec![AgentRecord {
                name: "helper".to_owned(),
                host: Some("laptop-2".to_owned()),
                live: true,
                status: Some("idle".to_owned()),
                ..Default::default()
            }],
            ..Default::default()
        }),
        "",
    );
    assert_eq!(h.wall.focus_target(), FocusTarget::Nothing);
    let said = h.wall.run("wall.focus.publish");
    assert_eq!(
        said.text,
        "OK: focus publishing off · for any bot\nlast: nothing published yet"
    );
    assert!(!h.wall.config().focus_publish);

    h.run_ok("wall.spawn");
    h.settle();
    let raw = h
        .wall
        .focused_id()
        .expect("a new terminal is focused")
        .to_string();
    assert_eq!(h.wall.focus_target(), FocusTarget::Terminal(raw.clone()));
    h.run_ok("wall.attach helper");
    h.settle();
    assert_eq!(
        h.wall.focus_target(),
        FocusTarget::Agent("helper@laptop-2".into())
    );
    assert_eq!(
        focus_record(&h.wall.focus_target(), "rs-wall", "voicebot"),
        Some(FocusRecord {
            target_host: "laptop-2".into(),
            agent: Some("helper".into()),
            for_bot: Some("voicebot".into()),
            ..FocusRecord::default()
        })
    );

    // A bot's name turns it on for that bot; `any` keeps it on for every bot;
    // each set, from the verb or wall.config, bumps the epoch the host retries on.
    let e0 = h.wall.focus_epoch();
    let on = h.wall.run("wall.focus.publish voicebot");
    assert!(
        on.text
            .starts_with("OK: focus publishing on · for voicebot"),
        "{}",
        on.text
    );
    assert!(h.wall.config().focus_publish && h.wall.config().focus_for_bot == "voicebot");
    h.run_ok("wall.focus.publish any");
    assert_eq!(h.wall.config().focus_for_bot, "");
    h.run_ok("wall.config focusPublish false");
    assert!(
        h.wall.focus_epoch() >= e0 + 4,
        "{} -> {}",
        e0,
        h.wall.focus_epoch()
    );
    assert!(
        h.wall.run("wall.focus.publish -bad").is_err(),
        "not a bot's name"
    );
    h.wall.set_focus_report(Some("focus_clear · ok".into()));
    assert!(h
        .wall
        .run("wall.focus.publish")
        .text
        .ends_with("last: focus_clear · ok"));

    // Generic remote terminal (`<host>/<ns>/<id>`) splits into `terminal`, `ns` and
    // `target_host`; remote agent panels publish as the agent on its host.
    h.wall
        .terminal_appeared(TerminalAppeared::new("peer-a/rs-wall/clock-1", 80, 24));
    h.run_ok("wall.focus peer-a/rs-wall/clock-1");
    assert_eq!(
        h.wall.focus_target(),
        FocusTarget::ScopedTerminal {
            host: Some("peer-a".into()),
            ns: "rs-wall".into(),
            terminal: "clock-1".into(),
        }
    );
    assert_eq!(
        focus_record(&h.wall.focus_target(), "local-wall", "voicebot"),
        Some(FocusRecord {
            target_host: "peer-a".into(),
            ns: "rs-wall".into(),
            terminal: "clock-1".into(),
            agent: None,
            for_bot: Some("voicebot".into()),
        })
    );

    h.wall
        .terminal_appeared(TerminalAppeared::new("peer-a/agents/agent-lead", 80, 24));
    h.run_ok("wall.focus peer-a/agents/agent-lead");
    assert_eq!(
        h.wall.focus_target(),
        FocusTarget::Agent("lead@peer-a".into())
    );
    assert_eq!(
        focus_record(&h.wall.focus_target(), "local-wall", ""),
        Some(FocusRecord {
            target_host: "peer-a".into(),
            agent: Some("lead".into()),
            ..FocusRecord::default()
        })
    );

    // Local extra-namespace non-agent terminal (`<ns>/<id>`) publishes with its own `ns`.
    h.wall
        .terminal_appeared(TerminalAppeared::new("extra-ns/t9", 80, 24));
    h.run_ok("wall.focus extra-ns/t9");
    assert_eq!(
        h.wall.focus_target(),
        FocusTarget::ScopedTerminal {
            host: None,
            ns: "extra-ns".into(),
            terminal: "t9".into(),
        }
    );
    assert_eq!(
        focus_record(&h.wall.focus_target(), "rs-wall", ""),
        Some(FocusRecord {
            ns: "extra-ns".into(),
            terminal: "t9".into(),
            ..FocusRecord::default()
        })
    );

    // `wall.close` help distinguishes detaching remote/agent panels from killing local shells.
    let close_help = h.wall.run("help wall.close");
    assert!(
        !close_help.is_err()
            && close_help.text.contains("detach")
            && close_help.text.contains("kill"),
        "expected wall.close help to name both detach and kill: {}",
        close_help.text
    );
}

/// termd answers a resize some frames after the wall asks. A fullscreen
/// left before its answer came must still end at the canvas size: leaving
/// asks for the canvas size again, and the late answer to the fullscreen
/// ask is not taken over it. An answer naming a size nobody asked for
/// (termd's own) is taken; so is the answer to the newest ask.
#[test]
fn a_late_resize_answer_does_not_undo_a_newer_ask() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    h.run_ok("wall.fit");
    h.settle();
    let canvas = {
        let t = h.wall.terminal(&t1).expect("t1");
        (t.cols, t.rows)
    };
    // Step the clock with every effect but the resizes applied; those are held.
    let mut held: Vec<(String, u32, u32)> = Vec::new();
    let run = |h: &mut Harness, held: &mut Vec<(String, u32, u32)>| {
        for _ in 0..30 {
            h.now_ms += 16.0;
            let _ = h.wall.tick(0.016, h.now_ms);
            for e in h.wall.drain_effects() {
                if let WallEffect::ResizeTerminal { id, cols, rows, .. } = e {
                    held.push((id, cols, rows));
                }
            }
        }
    };
    let press = |h: &mut Harness| {
        let ev = KeyEvent {
            code: "Enter".into(),
            key: "Enter".into(),
            text: None,
            mods: MODS_META,
            repeat: false,
            pressed: true,
        };
        let _ = h.wall.key(&ev, &h.screens);
    };
    press(&mut h);
    run(&mut h, &mut held);
    press(&mut h);
    run(&mut h, &mut held);
    assert!(!h.wall.fullscreen().active());
    let asked: Vec<(u32, u32)> = held.iter().map(|(_, c, r)| (*c, *r)).collect();
    assert_eq!(
        asked.len(),
        2,
        "leaving asks for the canvas size again: {asked:?}"
    );
    assert_eq!(asked[1], canvas);
    // The answers arrive late, in order: the stale fullscreen answer updates read-only PTY only
    // without touching the durable or visual canvas box; the second confirms canvas size.
    let (id, c, r) = held[0].clone();
    h.wall.terminal_resized(&id, c, r);
    let t = h.wall.terminal(&t1).expect("t1");
    assert_eq!(
        t.durable_size(),
        canvas,
        "the stale answer does not change durable size"
    );
    assert_eq!(
        t.box_size(),
        canvas,
        "the stale answer does not change canvas box"
    );
    let (id, c, r) = held[1].clone();
    h.wall.terminal_resized(&id, c, r);
    let t = h.wall.terminal(&t1).expect("t1");
    assert_eq!((t.cols, t.rows), canvas);
    // A size no ask named is termd's own, and it is the size.
    h.wall.terminal_resized(&t1, 61, 17);
    let t = h.wall.terminal(&t1).expect("t1");
    assert_eq!((t.cols, t.rows), (61, 17));
}

// ── Layout history: who a step is from, and the open group's lifetime ───────

/// A history that only writes down what the wall told it.
#[derive(Clone, Default)]
struct HistoryLog(Arc<Mutex<Vec<String>>>);

impl HistoryLog {
    fn lines(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
    fn steps_by(&self, prefix: &str) -> Vec<String> {
        self.lines()
            .into_iter()
            .filter(|l| l.starts_with(prefix))
            .collect()
    }
}

impl wall_core::history::LayoutHistory for HistoryLog {
    fn record(
        &mut self,
        layout: &wall_core::history::LayoutProjection,
        what: &str,
        by: &wall_core::history::Actor,
    ) -> bool {
        let sizes: Vec<String> = layout
            .terminals
            .iter()
            .map(|(id, t)| format!("{id}={}x{}", t.cols, t.rows))
            .collect();
        self.0
            .lock()
            .unwrap()
            .push(format!("{} | {what} | {}", by.label(), sizes.join(",")));
        true
    }
    fn undo(&mut self) -> Result<Option<wall_core::history::Undone>, String> {
        Ok(None)
    }
    fn redo(&mut self) -> Result<Option<wall_core::history::Undone>, String> {
        Ok(None)
    }
    fn begin(&mut self, _by: &wall_core::history::Actor) -> Result<(), String> {
        self.0.lock().unwrap().push("begin".into());
        Ok(())
    }
    fn end(&mut self) {
        self.0.lock().unwrap().push("end".into());
    }
    fn depth(&self) -> (usize, usize) {
        (0, 0)
    }
    fn log(&self, _n: usize, _by: Option<&str>) -> Vec<wall_core::history::HistoryEntry> {
        Vec::new()
    }
}

fn with_history_log(h: &mut Harness) -> HistoryLog {
    let log = HistoryLog::default();
    h.wall.set_history(Box::new(log.clone()));
    log
}

/// No timer closes a group: an agent thinking for minutes, between reads,
/// still makes its own steps, and its end finds its group open.
#[test]
fn an_agents_group_waits_for_the_agent_however_long_it_thinks() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    let log = with_history_log(&mut h);
    h.run_ok("wall.history.begin agent x");
    h.run_ok(&format!("terminal.move {t1} 10 10"));
    h.run_ok("wall.list");
    h.now_ms += 10.0 * 60_000.0;
    h.wall.tick(0.016, h.now_ms);
    h.run_ok(&format!("terminal.move {t1} 20 10"));
    assert_eq!(log.steps_by("agent:x").len(), 2, "{:?}", log.lines());
    assert!(
        h.wall.run("wall.history.end agent y").is_err(),
        "not y's burst"
    );
    h.run_ok("wall.history.end agent x");
}

/// The palette's, menus' and panels' verbs are a person's hands, even during
/// an agent's burst.
#[test]
fn a_persons_panel_verbs_during_an_agents_burst_are_the_persons() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    let log = with_history_log(&mut h);
    h.run_ok("wall.history.begin agent x");
    assert!(!h
        .wall
        .as_person()
        .run(format!("wall.rename {t1} mine").as_str())
        .is_err());
    h.run_ok(&format!("terminal.move {t1} 3 3"));
    let lines = log.lines();
    assert!(
        lines.iter().any(|l| l.starts_with("person | wall.rename")),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("agent:x | terminal.move")),
        "{lines:?}"
    );
}

/// A panel verb that panics still hands the wall back as nobody's in
/// particular: the agent's next step is the agent's.
#[test]
fn a_panicking_panel_verb_leaves_later_steps_to_whoever_makes_them() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    let log = with_history_log(&mut h);
    h.run_ok("wall.history.begin agent x");
    let wall = &mut h.wall;
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut p = wall.as_person();
        p.run(format!("wall.rename {t1} mine").as_str());
        panic!("a panel verb panics");
    }));
    assert!(unwound.is_err());
    h.run_ok(&format!("terminal.move {t1} 3 3"));
    let lines = log.lines();
    assert!(
        lines.iter().any(|l| l.starts_with("person | wall.rename")),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("agent:x | terminal.move")),
        "{lines:?}"
    );
}

/// A person's drag in the middle of an agent's burst is the person's own step:
/// the group closes around it and opens again.
#[test]
fn a_persons_drag_during_an_agent_group_is_the_persons_own_step() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    let log = with_history_log(&mut h);
    h.run_ok("wall.history.begin agent x");
    let frame = h.frame();
    let bar = frame
        .title_bars
        .iter()
        .find(|b| b.terminal_id == t1)
        .expect("title bar");
    let from = rect_center(bar.rect);
    h.drag_world(from, Point::new(from.x + 6.0, from.y - 3.0), MODS_NONE);
    let lines = log.lines();
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("person | pointer gesture")),
        "the drag is the person's: {lines:?}"
    );
    assert!(log.steps_by("agent:x").is_empty(), "{lines:?}");
    assert!(
        !lines.contains(&"end".to_string()),
        "the agent's burst stays open: {lines:?}"
    );
}

/// Only the group's maker closes it by name; a second end is refused.
#[test]
fn a_history_group_is_closed_by_its_maker() {
    let mut h = Harness::new();
    h.spawn();
    let _log = with_history_log(&mut h);
    h.run_ok("wall.history.begin agent x");
    assert!(h.wall.run("wall.history.end agent y").is_err());
    h.run_ok("wall.history.end agent x");
    assert!(h.wall.run("wall.history.end").is_err());
}

/// Fullscreen sizes are the fullscreen's: the history keeps the canvas size
/// through going fullscreen and back.
#[test]
fn fullscreen_sizes_never_reach_the_history() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    let canvas = {
        let t = h.wall.terminal(&t1).expect("t1");
        format!("{t1}={}x{}", t.cols, t.rows)
    };
    let log = with_history_log(&mut h);
    h.run_ok(&format!("wall.fullscreen on {t1}"));
    h.settle();
    let fs_cols = h.wall.terminal(&t1).expect("t1").cols;
    assert!(!canvas.ends_with(&format!(
        "={fs_cols}x{}",
        h.wall.terminal(&t1).unwrap().rows
    )));
    h.run_ok("wall.fullscreen off");
    h.settle();
    for line in log.lines().iter().filter(|l| l.contains(" | ")) {
        assert!(
            line.ends_with(&canvas),
            "a recorded size is the fullscreen's: {line} (canvas {canvas})"
        );
    }
}

/// Every fullscreen enter, exit, and target switch emits at most one
/// `ResizeTerminal` ask per affected terminal (no duplicate asks or resize
/// oscillation across ungrouped, 1-member split, tile, and split groups).
#[test]
fn fullscreen_enter_exit_and_switch_emit_at_most_one_resize_per_transition() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    let t2 = h.spawn();
    let t3 = h.spawn();

    let count_resizes = |h: &mut Harness, id: &str| -> usize {
        let n = h.resizes.iter().filter(|(tid, _, _)| tid == id).count();
        h.resizes.clear();
        n
    };

    // 1. Ungrouped solo enter & exit.
    h.resizes.clear();
    h.run_ok(&format!("wall.fullscreen on {t1}"));
    h.settle();
    assert_eq!(
        count_resizes(&mut h, &t1),
        1,
        "ungrouped enter should ask once"
    );
    h.run_ok("wall.fullscreen off");
    h.settle();
    assert_eq!(
        count_resizes(&mut h, &t1),
        1,
        "ungrouped exit should ask once"
    );

    // 2. 1-member split group (matches live wall g-1) + 2-member split group (g-2).
    h.run_ok(&format!("wall.group {t1}"));
    h.run_ok("wall.group.layout g-1 split");
    h.run_ok(&format!("wall.group {t2} {t3}"));
    h.run_ok("wall.group.layout g-2 split");
    h.settle();
    h.resizes.clear();

    h.run_ok(&format!("wall.fullscreen on {t1}"));
    h.settle();
    assert_eq!(
        count_resizes(&mut h, &t1),
        1,
        "1-member split enter should ask once"
    );
    h.run_ok("wall.fullscreen off");
    h.settle();
    assert_eq!(
        count_resizes(&mut h, &t1),
        1,
        "1-member split exit should ask once"
    );

    // 3. Switch from 2-member split group fullscreen to t1 and back.
    h.run_ok("wall.fullscreen on g-2");
    h.settle();
    assert_eq!(
        count_resizes(&mut h, &t2),
        1,
        "g-2 enter should ask t2 once"
    );
    h.run_ok(&format!("wall.focus {t1}"));
    h.settle();
    assert_eq!(
        count_resizes(&mut h, &t1),
        1,
        "switch g-2 -> t1 should ask t1 once"
    );
    h.run_ok(&format!("wall.focus {t2}"));
    h.settle();
    assert_eq!(
        count_resizes(&mut h, &t1),
        1,
        "switch t1 -> g-2 should restore t1 once"
    );
    h.run_ok("wall.fullscreen off");
    h.settle();
    assert_eq!(
        count_resizes(&mut h, &t2),
        1,
        "g-2 exit should restore t2 once"
    );
}

/// At medium/overview zoom where member terminals hand off to map labels, no
/// placed map-label pill may ever overlap any visible group's header bar.
#[test]
fn map_labels_never_overlap_group_headers_at_medium_zoom() {
    use wall_core::labels::boxes_overlap;

    let mut h = Harness::new();
    let t1 = h.spawn();
    let t2 = h.spawn();
    let t3 = h.spawn();
    let t4 = h.spawn();
    let t5 = h.spawn();
    h.run_ok(&format!("wall.rename {t1} files"));
    h.run_ok(&format!("wall.rename {t2} graph"));
    h.run_ok(&format!("wall.rename {t3} diff"));
    h.run_ok(&format!("wall.rename {t4} rust"));
    h.run_ok(&format!("wall.rename {t5} prompt"));

    // Left: 1-col tile group `logs` (files over graph).
    h.run_ok(&format!("wall.group {t1} {t2}"));
    h.run_ok("wall.group.rename g-1 logs");
    h.run_ok("wall.group.columns g-1 1");

    // Right: 2-pane horizontal split group `code` (diff | rust).
    h.run_ok(&format!("wall.group {t3} {t4}"));
    h.run_ok("wall.group.rename g-2 code");
    h.run_ok("wall.group.layout g-2 split");
    h.pump();

    // Place `code` to the right of `logs` and `prompt` below `code`.
    let g1_box = h.wall.model().terminal_rect(&t1).expect("t1 rect");
    let g1_bot = h.wall.model().terminal_rect(&t2).expect("t2 rect");
    let right_x = g1_box.max_x + 28.0;
    h.run_ok(&format!(
        "wall.group.move g-2 {:.1} {:.1}",
        right_x, g1_box.max_y
    ));
    h.run_ok(&format!(
        "terminal.move {t5} {:.1} {:.1}",
        right_x + 12.0,
        g1_bot.max_y
    ));
    h.run_ok(&format!("wall.focus {t3}"));
    h.run_ok("wall.fit");
    h.settle();

    // Sweep across zoom levels where map labels are active (including the exact
    // medium-zoom band where group_pad * zoom + header_h exceeds standard Above2).
    let (vw, vh) = h.wall.camera().view();
    for target_zoom in [2.5, 2.2, 1.8, 1.4, 1.0, 0.6] {
        let cur = h.wall.camera().zoom();
        h.wall.pinch(vw * 0.5, vh * 0.5, target_zoom / cur);
        let frame = h.frame();
        assert_eq!(frame.groups.len(), 2, "expected logs and code groups");
        assert!(
            !frame.map_labels.is_empty(),
            "expected map labels active at zoom={target_zoom:.3}"
        );

        let pose = h.wall.camera().pose();
        for ml in &frame.map_labels {
            for g in &frame.groups {
                let header_box = pose.to_screen_box(g.header_rect, vw, vh);
                assert!(
                    !boxes_overlap(ml.label_box, header_box),
                    "map label '{}' ({:?}) overlaps group '{}' header ({:?}) at zoom={target_zoom:.3}",
                    ml.text,
                    ml.label_box,
                    g.name,
                    header_box,
                );
            }
        }
        // Pairwise map-label non-overlap still holds.
        for i in 0..frame.map_labels.len() {
            for j in (i + 1)..frame.map_labels.len() {
                assert!(
                    !boxes_overlap(frame.map_labels[i].label_box, frame.map_labels[j].label_box),
                    "map labels '{}' and '{}' overlap at zoom={target_zoom:.3}",
                    frame.map_labels[i].text,
                    frame.map_labels[j].text,
                );
            }
        }
    }
}

/// Even in a dense 3x2 tile group where the top-middle pane is surrounded on
/// left, right, and below by sibling terminals, its map label must never cover
/// the group header bar.
#[test]
fn map_labels_in_dense_3x2_group_never_overlap_group_header() {
    use wall_core::labels::boxes_overlap;

    let mut h = Harness::new();
    let ids: Vec<String> = (0..6).map(|_| h.spawn()).collect();
    for (i, id) in ids.iter().enumerate() {
        h.run_ok(&format!("wall.rename {id} pane-{}", i + 1));
    }
    h.run_ok(&format!("wall.group {}", ids.join(" ")));
    h.run_ok("wall.group.rename g-1 cluster");
    h.run_ok("wall.group.columns g-1 3");
    h.run_ok(&format!("wall.focus {}", ids[1])); // top-middle pane highest priority
    h.run_ok("wall.fit");
    h.settle();

    // Zoom to medium overview where width_px < 140 px AND group_pad*zoom + header_h > 26 px.
    let (vw, vh) = h.wall.camera().view();
    let cur = h.wall.camera().zoom();
    h.wall.pinch(vw * 0.5, vh * 0.5, 2.3 / cur);
    let frame = h.frame();
    assert_eq!(frame.groups.len(), 1);
    assert_eq!(
        frame.map_labels.len(),
        6,
        "all 6 panes should still place map labels"
    );

    let pose = h.wall.camera().pose();
    let header_box = pose.to_screen_box(frame.groups[0].header_rect, vw, vh);
    for ml in &frame.map_labels {
        assert!(
            !boxes_overlap(ml.label_box, header_box),
            "map label '{}' ({:?}) overlaps group header ({:?})",
            ml.text,
            ml.label_box,
            header_box,
        );
    }
    for i in 0..frame.map_labels.len() {
        for j in (i + 1)..frame.map_labels.len() {
            assert!(
                !boxes_overlap(frame.map_labels[i].label_box, frame.map_labels[j].label_box),
                "map labels '{}' and '{}' overlap",
                frame.map_labels[i].text,
                frame.map_labels[j].text,
            );
        }
    }
}

// ── Agent teams ─────────────────────────────────────────────────────────────

fn team_agent(name: &str, parent: &str) -> AgentRecord {
    AgentRecord {
        name: name.to_owned(),
        host: Some("host-a".to_owned()),
        parent: parent.to_owned(),
        live: true,
        status: Some("idle".to_owned()),
        ..AgentRecord::default()
    }
}

fn team_fleet(agents: &[(&str, &str)]) -> AgentsSnapshot {
    AgentsSnapshot {
        gen: 1,
        host: Some("host-a".to_owned()),
        dirs: Vec::new(),
        agents: agents.iter().map(|(n, p)| team_agent(n, p)).collect(),
        ..AgentsSnapshot::default()
    }
}

/// The request number of the (first) spawn or reattach effect in `effects`, for answering it
/// by hand with [`TerminalAppeared::answering`].
fn spawn_request(effects: &[WallEffect]) -> u64 {
    effects
        .iter()
        .find_map(|e| match e {
            WallEffect::SpawnTerminal { request, .. }
            | WallEffect::ReattachTerminal { request, .. } => Some(*request),
            _ => None,
        })
        .expect("a spawn or reattach effect")
}

fn appear_agent(h: &mut Harness, name: &str) -> String {
    let id = format!("gx-{name}");
    h.screens.insert(id.clone(), Screen::new(80, 24));
    h.wall
        .terminal_appeared(TerminalAppeared::new(&id, 80, 24).with_title(name));
    h.pump();
    id
}

fn team_group(h: &Harness, lead: &str) -> Option<String> {
    h.wall.groups().team_of(&format!("{lead}@host-a"))
}

fn fleet_task(id: &str, title: &str, state: &str, owner: &str) -> wall_core::fleet::FleetTask {
    wall_core::fleet::FleetTask {
        id: id.to_owned(),
        title: title.to_owned(),
        state: state.to_owned(),
        owner: owner.to_owned(),
        ..Default::default()
    }
}

/// A team's header shows its members' open tasks as chips (hub-t9):
/// the lead's first, a closed task or a non-member's left out; a click opens
/// the task in the docked Tasks tab; the team on screen keeps the tasks
/// wanted, off screen it does not; an agent leaving the team takes its
/// chips with it.
#[test]
fn a_teams_header_shows_its_members_open_tasks_as_chips() {
    let mut h = Harness::new();
    for name in ["lead", "ui", "solo"] {
        appear_agent(&mut h, name);
    }
    let fleet = [("lead", ""), ("ui", "lead"), ("solo", "")];
    let work = |fleet: &[(&str, &str)]| {
        let mut snap = team_fleet(fleet);
        snap.work = wall_core::fleet::FleetWork {
            tasks_host: "host-a".to_owned(),
            tasks: vec![
                fleet_task("t-3", "menu fix", "review", "ui@host-a"),
                fleet_task("t-1", "plan the release", "in_progress", "lead@host-a"),
                fleet_task("t-2", "old work", "done", "lead@host-a"),
                fleet_task("t-9", "solo's own", "open", "solo@host-a"),
            ],
            known: true,
            ..Default::default()
        };
        snap
    };
    h.wall.set_bus_snapshot(Some(work(&fleet)), "");
    h.pump();
    h.run_ok("wall.agents.teams on");
    h.run_ok("wall.fit");
    h.settle();
    let lead_g = team_group(&h, "lead").expect("lead's team");
    let frame = h.frame();
    let g = frame.groups.iter().find(|g| g.id == lead_g).unwrap();
    let ids: Vec<&str> = g
        .chips
        .iter()
        .filter_map(|c| c.task_id.as_deref())
        .collect();
    assert_eq!(
        ids,
        ["t-1", "t-3"],
        "the lead's first; done and non-members left out"
    );
    assert!(h.wall.has_team_chips(), "on screen: the tasks are wanted");
    // A click on a chip opens its task in the docked Tasks tab.
    let chip = g.chips[1].rect;
    h.click_world(rect_center(chip), MODS_NONE);
    let panel = h.wall.fleet_panel();
    assert!(
        panel.open && panel.selected.as_deref() == Some("t-3"),
        "{panel:?}"
    );
    // Hovered, it says what it is in full.
    let s = h.screen_pt(rect_center(chip));
    let hover = h.ptr(s, None, Buttons::NONE, MODS_NONE);
    h.wall.pointer_move(&hover, &h.screens);
    let frame = h.frame();
    let g = frame.groups.iter().find(|g| g.id == lead_g).unwrap();
    assert!(g.chips[1].hovered && g.chips[1].full.contains("menu fix"));
    // ui leaves the team (the fleet no longer says lead spawned it): its
    // chip goes from the header on the next frame.
    let parted = [("lead", ""), ("ui", ""), ("solo", "")];
    h.wall.set_bus_snapshot(Some(work(&parted)), "");
    h.pump();
    let frame = h.frame();
    let g = frame
        .groups
        .iter()
        .find(|g| g.id == lead_g)
        .expect("a team keeps its group");
    let ids: Vec<&str> = g
        .chips
        .iter()
        .filter_map(|c| c.task_id.as_deref())
        .collect();
    assert_eq!(ids, ["t-1"], "ui's left with it");
}

/// Team chips, the pointer and the screen (m2-lead's review of 939ff299):
/// a hover change redraws and shows a pointer cursor; where two teams'
/// headers overlap, the one on top answers; a team's header keeps the tasks
/// wanted until well past the viewport's edge, and starts to only once on
/// it; a header too small for chips wants nothing.
#[test]
fn team_chips_hover_redraws_answer_from_the_top_and_want_the_screen() {
    let mut h = Harness::new();
    for name in ["a", "a1", "b", "b1"] {
        appear_agent(&mut h, name);
    }
    let mut snap = team_fleet(&[("a", ""), ("a1", "a"), ("b", ""), ("b1", "b")]);
    // Owners named bare, the work's host qualifying them.
    snap.work = wall_core::fleet::FleetWork {
        tasks_host: "host-a".to_owned(),
        tasks: vec![
            fleet_task("ta", "a's task", "open", "a"),
            fleet_task("ta2", "a's second", "review", "a"),
            fleet_task("tb", "b's task", "open", "b"),
        ],
        known: true,
        ..Default::default()
    };
    h.wall.set_bus_snapshot(Some(snap), "");
    h.pump();
    h.run_ok("wall.agents.teams on");
    h.run_ok("wall.fit");
    h.settle();
    let (ga, gb) = (team_group(&h, "a").unwrap(), team_group(&h, "b").unwrap());
    // The two teams placed apart (teams form where their terminals are).
    let below = {
        let f = h.frame();
        let r = |g: &str| f.groups.iter().find(|x| x.id == g).unwrap().frame_rect;
        r(&ga).min_y - r(&gb).max_y - 20.0
    };
    h.run_ok(&format!("wall.group.move {gb} 0 {below}"));
    h.run_ok("wall.fit");
    h.settle();
    let chip_of = |h: &mut Harness, g: &str| {
        let f = h.frame();
        f.groups
            .iter()
            .find(|x| x.id == g)
            .and_then(|x| x.chips.first().cloned())
            .expect("a chip")
    };
    let (ca, cb) = (chip_of(&mut h, &ga), chip_of(&mut h, &gb));
    assert_eq!(
        ca.task_id.as_deref(),
        Some("ta"),
        "bare owner qualified by the work's host"
    );
    assert_eq!(cb.task_id.as_deref(), Some("tb"));

    // Hover: a change asks for a redraw, and the cursor says it clicks.
    let _ = h.wall.drain_effects();
    let s = h.screen_pt(rect_center(ca.rect));
    let over = h.ptr(s, None, Buttons::NONE, MODS_NONE);
    h.wall.pointer_move(&over, &h.screens);
    assert!(
        h.wall
            .drain_effects()
            .iter()
            .any(|e| matches!(e, WallEffect::Redraw)),
        "a hover change redraws"
    );
    assert_eq!(h.wall.cursor(), CursorIcon::Pointer);
    assert!(chip_of(&mut h, &ga).hovered);
    // Chip to chip in one header (the header's own hover unchanged): the
    // move still asks for a redraw, and the next chip is the hovered one.
    let second = {
        let f = h.frame();
        f.groups.iter().find(|x| x.id == ga).unwrap().chips[1].rect
    };
    let _ = h.wall.drain_effects();
    let s2 = h.screen_pt(rect_center(second));
    let next = h.ptr(s2, None, Buttons::NONE, MODS_NONE);
    h.wall.pointer_move(&next, &h.screens);
    assert!(
        h.wall
            .drain_effects()
            .iter()
            .any(|e| matches!(e, WallEffect::Redraw)),
        "chip to chip redraws"
    );
    {
        let f = h.frame();
        let chips = &f.groups.iter().find(|x| x.id == ga).unwrap().chips;
        assert!(!chips[0].hovered && chips[1].hovered);
    }

    // Overlapped: b's first chip moved onto a's; the header on top answers.
    let d = (
        rect_center(ca.rect).x - rect_center(cb.rect).x,
        rect_center(ca.rect).y - rect_center(cb.rect).y,
    );
    h.run_ok(&format!("wall.group.move {gb} {} {}", d.0, d.1));
    h.settle();
    let (ca, cb) = (chip_of(&mut h, &ga), chip_of(&mut h, &gb));
    let p = rect_center(ca.rect);
    assert!(cb.rect.contains(p), "the two chips overlap: {ca:?} {cb:?}");
    let top = match h.wall.hit(p) {
        Some(wall_core::pointer::CanvasHit::GroupHeader { group }) => group,
        other => panic!("{other:?}"),
    };
    h.click_world(p, MODS_NONE);
    let want = if top == ga { "ta" } else { "tb" };
    assert_eq!(h.wall.fleet_panel().selected.as_deref(), Some(want));

    // The edge: wanted on screen, still wanted just past the edge, let go
    // well past it; from there, wanted again only once back on screen.
    h.run_ok(&format!("wall.group.move {gb} {} {}", -d.0, -d.1));
    h.run_ok("wall.fit");
    h.settle();
    let _ = h.frame();
    assert!(h.wall.has_team_chips());
    let vis = h.wall.camera().visible_rect();
    let headers = |h: &mut Harness| {
        let f = h.frame();
        f.groups
            .iter()
            .filter(|g| g.id == ga || g.id == gb)
            .map(|g| g.header_rect)
            .collect::<Vec<_>>()
    };
    // Both teams moved right until their headers start just past the edge.
    let lefts: f64 = headers(&mut h)
        .iter()
        .map(|r| r.min_x)
        .fold(f64::MAX, f64::min);
    let past = vis.max_x - lefts + vis.width() * 0.1;
    for g in [&ga, &gb] {
        h.run_ok(&format!("wall.group.move {g} {past} 0"));
    }
    let _ = h.frame();
    assert!(h.wall.has_team_chips(), "just past the edge: still wanted");
    for g in [&ga, &gb] {
        h.run_ok(&format!("wall.group.move {g} {} 0", vis.width()));
    }
    let _ = h.frame();
    assert!(!h.wall.has_team_chips(), "well past it: let go");
    for g in [&ga, &gb] {
        h.run_ok(&format!("wall.group.move {g} {} 0", -vis.width()));
    }
    let _ = h.frame();
    assert!(
        !h.wall.has_team_chips(),
        "back to just past the edge: not yet"
    );
    for g in [&ga, &gb] {
        h.run_ok(&format!("wall.group.move {g} {} 0", -past));
    }
    let _ = h.frame();
    assert!(h.wall.has_team_chips(), "on screen again: wanted");

    // Zoomed out until a header is too small for chips: on screen, but it
    // shows no work, so wants none.
    h.wall.pinch(500.0, 400.0, 0.02);
    h.settle();
    let f = h.frame();
    assert!(
        f.groups.iter().all(|g| g.chips.is_empty()),
        "no chips at this zoom"
    );
    assert!(!h.wall.has_team_chips(), "too small to draw: not wanted");
}

/// A team chip's hover lets go when the pointer leaves the window, the
/// window loses focus, a press starts a drag, fullscreen comes and goes, or
/// the wall slides out from under a still pointer; and it stays with its
/// task when another task before it closes.
#[test]
fn a_team_chips_hover_lets_go_and_stays_with_its_task() {
    let mut h = Harness::new();
    for name in ["a", "a1"] {
        appear_agent(&mut h, name);
    }
    let snap = |tasks: &[(&str, &str)]| {
        let mut s = team_fleet(&[("a", ""), ("a1", "a")]);
        s.work = wall_core::fleet::FleetWork {
            tasks_host: "host-a".to_owned(),
            tasks: tasks
                .iter()
                .map(|(id, title)| fleet_task(id, title, "open", "a@host-a"))
                .collect(),
            known: true,
            ..Default::default()
        };
        s
    };
    h.wall
        .set_bus_snapshot(Some(snap(&[("t1", "first"), ("t2", "second")])), "");
    h.pump();
    h.run_ok("wall.agents.teams on");
    h.run_ok("wall.fit");
    h.settle();
    let ga = team_group(&h, "a").unwrap();
    let chips = |h: &mut Harness| {
        let f = h.frame();
        f.groups
            .iter()
            .find(|g| g.id == ga)
            .map(|g| g.chips.clone())
            .unwrap_or_default()
    };
    let hovered = |h: &mut Harness| {
        chips(h)
            .iter()
            .find(|c| c.hovered)
            .and_then(|c| c.task_id.clone())
    };
    let hover = |h: &mut Harness, task: &str| {
        let r = chips(h)
            .into_iter()
            .find(|c| c.task_id.as_deref() == Some(task))
            .unwrap()
            .rect;
        let s = h.screen_pt(rect_center(r));
        let ev = h.ptr(s, None, Buttons::NONE, MODS_NONE);
        h.wall.pointer_move(&ev, &h.screens);
        assert_eq!(hovered(h).as_deref(), Some(task));
        s
    };
    // The pointer leaves the window.
    hover(&mut h, "t2");
    assert!(h.wall.pointer_leave());
    assert_eq!(hovered(&mut h), None, "leave");
    // The window loses focus.
    hover(&mut h, "t2");
    h.wall.blur();
    assert_eq!(hovered(&mut h), None, "blur");
    // A press on the chip starts the header's drag: no tooltip rides it.
    let s = hover(&mut h, "t2");
    let down = h.ptr(s, Some(Button::Left), Buttons::LEFT, MODS_NONE);
    h.wall.pointer_down(&down, &h.screens);
    let mv = h.ptr(Point::new(s.x + 30.0, s.y), None, Buttons::LEFT, MODS_NONE);
    h.wall.pointer_move(&mv, &h.screens);
    assert_eq!(hovered(&mut h), None, "drag");
    let up = h.ptr(
        Point::new(s.x + 30.0, s.y),
        Some(Button::Left),
        Buttons::NONE,
        MODS_NONE,
    );
    h.wall.pointer_up(&up, &h.screens);
    h.pump();
    // Fullscreen comes and goes: no chip is lit after.
    hover(&mut h, "t2");
    h.run_ok("wall.fullscreen on gx-a");
    h.settle();
    let _ = h.frame();
    h.run_ok("wall.fullscreen off");
    h.settle();
    assert_eq!(hovered(&mut h), None, "fullscreen");
    // Tasks come and go: the hover is its own task's, never another's.
    h.run_ok("wall.fit");
    h.settle();
    hover(&mut h, "t2");
    // One arriving after it moves nothing: still lit.
    h.wall.set_bus_snapshot(
        Some(snap(&[("t1", "first"), ("t2", "second"), ("t9", "new")])),
        "",
    );
    h.pump();
    assert_eq!(hovered(&mut h).as_deref(), Some("t2"), "a task after it");
    // One closing before it slides it from under the pointer, another
    // chip arriving there: that one is not lit (the pointer has not moved
    // onto it), and neither is the moved one.
    h.wall
        .set_bus_snapshot(Some(snap(&[("t2", "second"), ("t9", "new")])), "");
    h.pump();
    assert_eq!(hovered(&mut h), None, "re-indexed: no other chip lit");
    // A wheel pan slides the chip away from the still pointer.
    let s = hover(&mut h, "t2");
    h.wall.wheel(&WheelEvent {
        x: s.x,
        y: s.y,
        delta_x: 0.0,
        delta_y: 300.0,
        delta_mode: DeltaMode::Pixel,
        mods: MODS_NONE,
        time_ms: h.now_ms,
    });
    h.settle();
    assert_eq!(hovered(&mut h), None, "the wall moved, the hover went");
}

/// Agent teams (2026-12-04): turned on, the agents already running are
/// grouped by who spawned whom, the lead's terminal first and a sub-team one
/// nested cell, each placing the lead's step. A newly spawned agent joins its
/// team; a person's move out of a team sticks; a team whose lead ended keeps
/// its group and its header says so.
#[test]
fn agent_teams_group_who_spawned_whom_and_a_persons_move_out_sticks() {
    let mut h = Harness::new();
    assert!(
        h.wall.config().agent_teams,
        "agentTeams defaults to true so newly spawned agents land in nested groups"
    );
    h.run_ok("wall.agents.teams off");
    let log = HistoryLog::default();
    h.wall.set_history(Box::new(log.clone()));
    for name in ["lead", "ui", "ui-helper", "solo"] {
        appear_agent(&mut h, name);
    }
    let fleet = [
        ("lead", ""),
        ("ui", "lead"),
        ("ui-helper", "ui"),
        ("db", "lead"),
        ("solo", ""),
    ];
    h.wall.set_bus_snapshot(Some(team_fleet(&fleet)), "");
    h.pump();
    assert!(
        h.wall.groups().ids().is_empty(),
        "no teams while the knob is off"
    );

    h.run_ok("wall.agents.teams on");
    let lead_g = team_group(&h, "lead").expect("lead's team");
    let ui_g = team_group(&h, "ui").expect("ui's team");
    let groups = h.wall.groups();
    assert_eq!(
        groups.group(&ui_g).unwrap().members,
        ["gx-ui", "gx-ui-helper"]
    );
    assert_eq!(groups.group(&lead_g).unwrap().members, ["gx-lead"]);
    assert_eq!(
        groups.parent_of(&ui_g),
        Some(lead_g.as_str()),
        "the sub-team nests in its lead's"
    );
    assert_eq!(
        groups.group_of("gx-solo"),
        None,
        "an agent that spawned none is no team"
    );
    assert_eq!(
        log.steps_by("agent:ui@host-a").len(),
        1,
        "{:#?}",
        log.lines()
    );
    assert_eq!(
        log.steps_by("agent:lead@host-a").len(),
        1,
        "{:#?}",
        log.lines()
    );
    let reply = h.wall.run("wall.agents.teams");
    assert!(
        reply.text.contains("agent teams on · 2 team(s)"),
        "{}",
        reply.text
    );

    // A person takes the sub-team out: a read that plans no team (an empty
    // fleet, the bus not yet connected) does not forget it, so the same fleet
    // read after it leaves the sub-team out.
    h.run_ok(&format!("wall.group.unnest {ui_g}"));
    assert_eq!(h.wall.groups().parent_of(&ui_g), None);
    h.wall.set_bus_snapshot(Some(team_fleet(&[])), "");
    h.wall.set_bus_snapshot(None, "");
    h.pump();
    h.wall.set_bus_snapshot(Some(team_fleet(&fleet)), "");
    h.pump();
    assert_eq!(
        h.wall.groups().parent_of(&ui_g),
        None,
        "a sub-team taken out stays out"
    );

    // A newly spawned agent joins its lead's team.
    appear_agent(&mut h, "db");
    assert_eq!(
        h.wall.groups().group(&lead_g).unwrap().members,
        ["gx-lead", "gx-db"]
    );

    // A person takes it out: the next fleet read leaves it out.
    h.run_ok("wall.group.remove gx-db");
    h.wall.set_bus_snapshot(Some(team_fleet(&fleet)), "");
    h.pump();
    assert_eq!(
        h.wall.groups().group_of("gx-db"),
        None,
        "a person's move out sticks"
    );

    // The lead ends: its team keeps its group, the header says so.
    let without_lead: Vec<(&str, &str)> = fleet
        .iter()
        .copied()
        .filter(|(n, _)| *n != "lead")
        .collect();
    h.wall.set_bus_snapshot(Some(team_fleet(&without_lead)), "");
    h.pump();
    assert_eq!(team_group(&h, "lead"), Some(lead_g.clone()));
    let header = h
        .frame()
        .groups
        .into_iter()
        .find(|g| g.id == lead_g)
        .unwrap()
        .name;
    assert!(header.ends_with("· ended"), "{header}");

    // A lead whose terminal comes after its team formed takes the first cell.
    let mut fleet2 = without_lead.clone();
    fleet2.extend([("boss", ""), ("k1", "boss"), ("k2", "boss")]);
    h.wall.set_bus_snapshot(Some(team_fleet(&fleet2)), "");
    appear_agent(&mut h, "k1");
    appear_agent(&mut h, "k2");
    let boss_g = team_group(&h, "boss").expect("a team of two spawned agents");
    assert_eq!(
        h.wall.groups().group(&boss_g).unwrap().members,
        ["gx-k1", "gx-k2"]
    );
    appear_agent(&mut h, "boss");
    assert_eq!(
        h.wall.groups().group(&boss_g).unwrap().members,
        ["gx-boss", "gx-k1", "gx-k2"]
    );
}

#[test]
fn wall_fleet_open_and_listing_verbs_update_panel_state_and_format_work() {
    use wall_core::fleet::{FleetDecision, FleetPanelState, FleetTab, FleetTask, FleetWork};

    let mut h = Harness::new();

    // Initially closed, no work loaded yet.
    assert_eq!(
        h.wall.fleet_panel(),
        &FleetPanelState {
            open: false,
            tab: FleetTab::Tasks,
            selected: None,
        }
    );
    let empty_tasks = h.wall.run("wall.fleet.tasks");
    assert!(!empty_tasks.is_err(), "{}", empty_tasks.text);
    assert!(
        empty_tasks.text.contains("no tasks loaded yet"),
        "{}",
        empty_tasks.text
    );
    let empty_dec = h.wall.run("wall.fleet.decisions");
    assert!(!empty_dec.is_err(), "{}", empty_dec.text);
    assert!(
        empty_dec.text.contains("no decisions loaded yet"),
        "{}",
        empty_dec.text
    );

    // `wall.fleet.open <tab> [id]` supports all 7 tabs with optional item id.
    for tab in FleetTab::ALL {
        let r = h.wall.run(["wall.fleet.open", tab.as_str()]);
        assert!(!r.is_err(), "{}: {}", tab.as_str(), r.text);
        assert_eq!(
            h.wall.fleet_panel(),
            &FleetPanelState {
                open: true,
                tab,
                selected: None,
            }
        );
    }
    let with_id = h.wall.run("wall.fleet.open decisions hub-d17");
    assert!(!with_id.is_err(), "{}", with_id.text);
    assert_eq!(
        h.wall.fleet_panel(),
        &FleetPanelState {
            open: true,
            tab: FleetTab::Decisions,
            selected: Some("hub-d17".to_string()),
        }
    );
    assert_eq!(
        with_id.data.as_ref().and_then(|d| d["selected"].as_str()),
        Some("hub-d17")
    );

    // Invalid tabs / missing args / extra args are refused cleanly without mutating panel state.
    assert!(h.wall.run("wall.fleet.open").is_err());
    assert!(h.wall.run("wall.fleet.open agents").is_err());
    assert!(h.wall.run("wall.fleet.open tasks a b").is_err());
    assert_eq!(h.wall.fleet_panel().tab, FleetTab::Decisions);
    assert_eq!(h.wall.fleet_panel().selected.as_deref(), Some("hub-d17"));

    // Populate `AgentsSnapshot.work` and verify `wall.fleet.tasks` + `wall.fleet.decisions` output.
    h.wall.set_bus_snapshot(
        Some(AgentsSnapshot {
            gen: 1,
            host: Some("host-a".to_string()),
            work: FleetWork {
                tasks_host: "hub".to_string(),
                tasks: vec![
                    FleetTask {
                        id: "hub-t31".to_string(),
                        title: "Shared fleet work base".to_string(),
                        state: "in_progress".to_string(),
                        priority: 2,
                        owner: "lead@host-a".to_string(),
                        source: "glyph3d-rs".to_string(),
                        blocked_reason: String::new(),
                        blocked_by_decision: false,
                        updated_at: "2026-12-05T08:47:56Z".to_string(),
                    },
                    FleetTask {
                        id: "hub-t8".to_string(),
                        title: "Docked Fleet panel".to_string(),
                        state: "blocked".to_string(),
                        priority: 1,
                        owner: String::new(),
                        source: "glyph3d-rs".to_string(),
                        blocked_reason: "waiting on t31".to_string(),
                        blocked_by_decision: true,
                        updated_at: "2026-12-05T08:48:00Z".to_string(),
                    },
                ],
                decisions: vec![FleetDecision {
                    id: "hub-d17".to_string(),
                    item_id: "hub-t8".to_string(),
                    kind: "design".to_string(),
                    blocking: true,
                    question: "Topbar badge stale behaviour?".to_string(),
                    status: "open".to_string(),
                }],
                known: true,
                stale: true,
            },
            ..AgentsSnapshot::default()
        }),
        "",
    );

    let tasks_out = h.wall.run("wall.fleet.tasks");
    assert!(!tasks_out.is_err(), "{}", tasks_out.text);
    assert!(tasks_out.text.contains("stale"), "{}", tasks_out.text);
    assert!(
        tasks_out
            .text
            .contains("hub-t31  [in_progress]  p2  lead@host-a"),
        "{}",
        tasks_out.text
    );
    assert!(
        tasks_out.text.contains("blocked-by-decision"),
        "{}",
        tasks_out.text
    );

    let dec_out = h.wall.run("wall.fleet.decisions");
    assert!(!dec_out.is_err(), "{}", dec_out.text);
    assert!(dec_out.text.contains("stale"), "{}", dec_out.text);
    assert!(
        dec_out
            .text
            .contains("hub-d17  [open]  design  blocking  hub-t8"),
        "{}",
        dec_out.text
    );

    // Flipping only `work` (e.g. stale bit) must not bump `bus_gen` or re-form teams.
    let gen_before = h.wall.bus_gen();
    let mut fresh_work = h.wall.fleet_work().expect("work present").clone();
    fresh_work.stale = false;
    assert!(h.wall.set_fleet_work(fresh_work.clone()));
    assert_eq!(h.wall.bus_gen(), gen_before);
    assert!(!h.wall.fleet_work().unwrap().stale);
    let mut snap_work_only = h.wall.bus_snapshot().unwrap().clone();
    snap_work_only.work.stale = true;
    h.wall.set_bus_snapshot(Some(snap_work_only), "");
    assert_eq!(h.wall.bus_gen(), gen_before);
    assert!(h.wall.fleet_work().unwrap().stale);

    // `wall.fleet.close` closes the panel and refuses extra arguments.
    assert!(h.wall.run("wall.fleet.close extra").is_err());
    assert!(h.wall.fleet_panel().open);
    let closed = h.wall.run("wall.fleet.close");
    assert!(!closed.is_err(), "{}", closed.text);
    assert!(!h.wall.fleet_panel().open);
    assert_eq!(h.wall.fleet_panel().tab, FleetTab::Decisions);
}

#[test]
fn panel_conn_state_projects_onto_entry_frame_and_title_bar_and_blocks_non_live_input() {
    use wall_core::conn::{LostReason, PanelConnState, ReconnectReason};
    use wall_core::input::KeyEvent;
    use wall_core::model::WallEffect;
    use wall_core::wall::TerminalAppeared;

    let mut h = Harness::new();
    let tid = "peer-a/rs-wall/t1";
    h.wall
        .terminal_appeared(TerminalAppeared::new(tid, 100, 30).with_title("shell"));
    h.wall.terminal_preview(tid, "user@peer-a:~$ ls");
    h.wall.terminal_modes(
        tid,
        term_cells::Modes {
            mouse: term_cells::MouseTracking::Normal,
            ..term_cells::Modes::default()
        },
    );
    let orig_rect = h.wall.model().terminal(tid).unwrap().position;
    h.wall.drain_effects();

    // Live panel starts Live and forwards typing/paste/scroll/resize normally.
    let live_frame = h.frame();
    let tf = live_frame.terminals.iter().find(|t| t.id == tid).unwrap();
    assert!(tf.conn_state.is_live());
    let bar = live_frame
        .title_bars
        .iter()
        .find(|b| b.terminal_id == tid)
        .unwrap();
    assert!(bar.conn_state.is_live());
    assert_eq!(bar.text, "shell");

    // Transition to Reconnecting(HostOffline): panel stays mounted at its durable box,
    // preview clears, title bar shows `offline`, and input effects are ignored.
    let reconnecting = PanelConnState::Reconnecting {
        reason: ReconnectReason::HostOffline,
        host: Some("peer-a".into()),
    };
    assert!(h.wall.terminal_conn_state(tid, reconnecting.clone()));
    assert!(h.wall.model().terminal(tid).is_some());
    assert_eq!(h.wall.model().terminal(tid).unwrap().position, orig_rect);
    assert_eq!(h.wall.model().terminal(tid).unwrap().preview, "");
    assert_eq!(
        h.wall.model().terminal(tid).unwrap().conn_state,
        reconnecting
    );

    let f_recon = h.frame();
    let tf = f_recon.terminals.iter().find(|t| t.id == tid).unwrap();
    assert_eq!(tf.conn_state, reconnecting);
    let bar = f_recon
        .title_bars
        .iter()
        .find(|b| b.terminal_id == tid)
        .unwrap();
    assert_eq!(bar.conn_state, reconnecting);
    assert_eq!(bar.text, "shell · offline");

    h.wall.drain_effects();
    // Typing is ignored.
    h.wall.key(
        &KeyEvent {
            code: "KeyA".into(),
            key: "a".into(),
            text: Some("a".into()),
            mods: Mods::default(),
            pressed: true,
            repeat: false,
        },
        &h.screens,
    );
    // Paste is ignored.
    h.wall.paste("hello world");
    h.wall.deliver_clipboard(tid, "hello world");
    // Mouse press on body does not forward SendMouse while non-live.
    let center = Point::new(
        (tf.body_rect.min_x + tf.body_rect.max_x) * 0.5,
        (tf.body_rect.min_y + tf.body_rect.max_y) * 0.5,
    );
    let screen_pt = h.screen_pt(center);
    let down = h.ptr(
        screen_pt,
        Some(Button::Left),
        Buttons::LEFT,
        Mods::default(),
    );
    h.wall.pointer_down(&down, &h.screens);
    let up = h.ptr(
        screen_pt,
        Some(Button::Left),
        Buttons::NONE,
        Mods::default(),
    );
    h.wall.pointer_up(&up, &h.screens);
    // Scroll / resize / refresh verbs emit no session effects while non-live.
    let _ = h.wall.run(format!("terminal.scroll {tid} 5"));
    let _ = h.wall.run(format!("terminal.resize {tid} 120 40"));
    let _ = h.wall.run(format!("terminal.refresh {tid}"));
    let effects = h.wall.drain_effects();
    assert!(
        !effects.iter().any(|e| matches!(
            e,
            WallEffect::SendKey { .. }
                | WallEffect::PasteTerminal { .. }
                | WallEffect::ReadClipboard { .. }
                | WallEffect::SendMouse { .. }
                | WallEffect::ScrollTerminal { .. }
                | WallEffect::ScrollTerminalLive { .. }
                | WallEffect::ResizeTerminal { .. }
                | WallEffect::RefreshTerminal { .. }
        )),
        "non-live panel must ignore terminal input effects, got {effects:?}"
    );

    // Lost(BrainFailed) also stays mounted with title pill `brain failed`.
    let lost = PanelConnState::Lost {
        reason: LostReason::BrainFailed,
        host: Some("peer-a".into()),
        detail: "engine stopped".into(),
    };
    assert!(h.wall.terminal_conn_state(tid, lost.clone()));
    let f_lost = h.frame();
    let bar_lost = f_lost
        .title_bars
        .iter()
        .find(|b| b.terminal_id == tid)
        .unwrap();
    assert_eq!(bar_lost.conn_state, lost);
    assert_eq!(bar_lost.text, "shell · brain failed");

    // Returning to Live restores input routing and clears the connection pill.
    let live_again = PanelConnState::Live {
        instance: "inst-peer".into(),
        generation: 3,
    };
    assert!(h.wall.terminal_conn_state(tid, live_again.clone()));
    h.wall.drain_effects();
    h.wall.key(
        &KeyEvent {
            code: "KeyB".into(),
            key: "b".into(),
            text: Some("b".into()),
            mods: Mods::default(),
            pressed: true,
            repeat: false,
        },
        &h.screens,
    );
    let live_effects = h.wall.drain_effects();
    assert!(
        live_effects
            .iter()
            .any(|e| matches!(e, WallEffect::SendKey { id, .. } if id == tid)),
        "live panel must resume forwarding keys"
    );
    let f_back = h.frame();
    let bar_back = f_back
        .title_bars
        .iter()
        .find(|b| b.terminal_id == tid)
        .unwrap();
    assert_eq!(bar_back.conn_state, live_again);
    assert_eq!(bar_back.text, "shell");
}

#[test]
fn remote_ended_card_stays_mounted_with_timestamp_until_dismissed_without_kill() {
    use wall_core::conn::{PanelConnState, PanelExitInfo};
    use wall_core::model::WallEffect;
    use wall_core::wall::TerminalAppeared;

    let mut h = Harness::new();
    let t1 = "peer-a/rs-wall/t1";
    let t2 = "peer-a/agents/agent-worker";
    h.wall
        .terminal_appeared(TerminalAppeared::new(t1, 80, 24).with_title("shell-1"));
    h.wall
        .terminal_appeared(TerminalAppeared::new(t2, 80, 24).with_title("worker"));
    let pos1 = h.wall.model().terminal(t1).unwrap().position;

    let ended = PanelConnState::Ended {
        exit: Some(PanelExitInfo {
            code: Some(0),
            signal: None,
        }),
        ended_at_ms: Some(1_796_662_800_000),
        ended_at_approx: false,
        dismissible: true,
    };
    assert!(h.wall.terminal_conn_state(t1, ended.clone()));
    assert!(h.wall.terminal_conn_state(t2, ended.clone()));

    // A stray `terminal_ended` notification must NOT unmount dismissible `[exited]` cards.
    h.wall.terminal_ended(t1);
    assert!(h.wall.model().terminal(t1).is_some());
    assert_eq!(h.wall.model().terminal(t1).unwrap().position, pos1);

    let frame = h.frame();
    let tf1 = frame.terminals.iter().find(|t| t.id == t1).unwrap();
    assert_eq!(tf1.conn_state, ended);
    let bar1 = frame
        .title_bars
        .iter()
        .find(|b| b.terminal_id == t1)
        .unwrap();
    assert_eq!(bar1.text, "shell-1 · exited");

    // `terminal.dismiss <id>` unmounts t1 and emits DismissTerminal (never KillTerminal).
    h.wall.drain_effects();
    let reply = h.wall.run(format!("terminal.dismiss {t1}"));
    assert!(!reply.is_err(), "{}", reply.text);
    assert!(h.wall.model().terminal(t1).is_none());
    let eff1 = h.wall.drain_effects();
    assert!(eff1.contains(&WallEffect::DismissTerminal { id: t1.into() }));
    assert!(!eff1
        .iter()
        .any(|e| matches!(e, WallEffect::KillTerminal { .. })));

    // `wall.close <id>` on a dismissible Ended card also emits DismissTerminal (never KillTerminal).
    let close_reply = h.wall.run(format!("wall.close {t2}"));
    assert!(!close_reply.is_err(), "{}", close_reply.text);
    assert!(h.wall.model().terminal(t2).is_none());
    let eff2 = h.wall.drain_effects();
    assert!(eff2.contains(&WallEffect::DismissTerminal { id: t2.into() }));
    assert!(!eff2
        .iter()
        .any(|e| matches!(e, WallEffect::KillTerminal { .. })));
}

#[test]
fn terminal_retry_emits_retry_effect_for_non_live_and_rejects_live_or_ended() {
    use wall_core::conn::{LostReason, PanelConnState, ReconnectReason};
    use wall_core::model::WallEffect;
    use wall_core::wall::TerminalAppeared;

    let mut h = Harness::new();
    let tid = "t-retry";
    h.wall.terminal_appeared(TerminalAppeared::new(tid, 80, 24));
    h.wall.drain_effects();

    // Live terminal: both `terminal.retry` and `terminal.dismiss` refuse.
    assert!(h.wall.run(format!("terminal.retry {tid}")).is_err());
    assert!(h.wall.run(format!("terminal.dismiss {tid}")).is_err());
    assert!(!h.wall.drain_effects().iter().any(|e| matches!(
        e,
        WallEffect::RetryTerminal { .. }
            | WallEffect::DismissTerminal { .. }
            | WallEffect::KillTerminal { .. }
    )));

    // Reconnecting local primary terminal: `terminal.retry` emits `WallEffect::RetryTerminal`,
    // while `terminal.dismiss` refuses because `termd` would immediately re-adopt it.
    h.wall.terminal_conn_state(
        tid,
        PanelConnState::Reconnecting {
            reason: ReconnectReason::TermdRestart,
            host: None,
        },
    );
    h.wall.drain_effects();
    assert!(
        h.wall.run(format!("terminal.dismiss {tid}")).is_err(),
        "local primary Reconnecting terminal must not be dismissible"
    );
    let ok = h.wall.run(format!("terminal.retry {tid}"));
    assert!(!ok.is_err(), "{}", ok.text);
    assert!(h
        .wall
        .drain_effects()
        .contains(&WallEffect::RetryTerminal { id: tid.into() }));

    // Remote Reconnecting terminal (`host: Some(...)`) IS dismissible (unsubscribes without kill).
    let remote_tid = "peer-a/rs-wall/t-off";
    h.wall
        .terminal_appeared(TerminalAppeared::new(remote_tid, 80, 24));
    h.wall.terminal_conn_state(
        remote_tid,
        PanelConnState::Reconnecting {
            reason: ReconnectReason::HostOffline,
            host: Some("peer-a".into()),
        },
    );
    h.wall.drain_effects();
    let dismiss_remote = h.wall.run(format!("terminal.dismiss {remote_tid}"));
    assert!(!dismiss_remote.is_err(), "{}", dismiss_remote.text);
    let eff_remote = h.wall.drain_effects();
    assert!(eff_remote.contains(&WallEffect::DismissTerminal {
        id: remote_tid.into(),
    }));
    assert!(!eff_remote
        .iter()
        .any(|e| matches!(e, WallEffect::KillTerminal { .. })));
    h.run_ok(&format!("wall.focus {tid}"));

    // Lost terminal: `terminal.retry` also works (defaulting to focused terminal when omitted).
    h.wall.terminal_conn_state(
        tid,
        PanelConnState::Lost {
            reason: LostReason::BrainFailed,
            host: None,
            detail: "engine down".into(),
        },
    );
    h.wall.drain_effects();
    let ok_focused = h.wall.run("terminal.retry");
    assert!(!ok_focused.is_err(), "{}", ok_focused.text);
    assert!(h
        .wall
        .drain_effects()
        .contains(&WallEffect::RetryTerminal { id: tid.into() }));

    // Ended terminal: `terminal.retry` refuses cleanly (suggesting dismiss).
    h.wall.terminal_conn_state(
        tid,
        PanelConnState::Ended {
            exit: None,
            ended_at_ms: Some(1_796_662_800_000),
            ended_at_approx: true,
            dismissible: true,
        },
    );
    h.wall.drain_effects();
    assert!(h.wall.run(format!("terminal.retry {tid}")).is_err());
    assert!(!h
        .wall
        .drain_effects()
        .iter()
        .any(|e| matches!(e, WallEffect::RetryTerminal { .. })));
}

#[test]
fn unreachable_host_in_bus_snapshot_turns_title_bar_map_label_and_sidebar_offline() {
    use wall_core::bus::{AgentRecord, AgentsSnapshot, HostUnreachable};

    let mut h = Harness::new();

    let make_snap = |reachable: bool| AgentsSnapshot {
        gen: if reachable { 1 } else { 2 },
        host: Some("local-box".into()),
        agents: vec![AgentRecord {
            name: "worker".into(),
            host: Some("peer-a".into()),
            live: true,
            status: Some("processing".into()),
            host_reachable: reachable,
            host_error: (!reachable).then(|| "host unreachable".into()),
            ..AgentRecord::default()
        }],
        unreachable_hosts: if reachable {
            Vec::new()
        } else {
            vec![
                HostUnreachable {
                    host: "peer-a".into(),
                    error: Some("host unreachable".into()),
                },
                HostUnreachable {
                    host: "peer-empty".into(),
                    error: Some("bus timeout".into()),
                },
            ]
        },
        ..AgentsSnapshot::default()
    };

    // Reachable host -> attach and check title bar shows `processing`.
    h.wall.set_bus_snapshot(Some(make_snap(true)), "");
    h.run_ok("wall.attach worker@peer-a");
    let tid = h.wall.model().order()[0].clone();
    let f_ok = h.frame();
    let bar_ok = f_ok
        .title_bars
        .iter()
        .find(|b| b.terminal_id == tid)
        .unwrap();
    assert_eq!(bar_ok.agent_status, Some(AgentStatus::Processing));
    assert_eq!(bar_ok.text, "worker@peer-a · processing");

    // Host drops (`HostView.reachable = false`) -> title bar and sidebar immediately show `offline`.
    h.wall.set_bus_snapshot(Some(make_snap(false)), "");
    let f_off = h.frame();
    let bar_off = f_off
        .title_bars
        .iter()
        .find(|b| b.terminal_id == tid)
        .unwrap();
    assert_eq!(bar_off.agent_status, Some(AgentStatus::Offline));
    assert_eq!(bar_off.text, "worker@peer-a · offline");

    let sb = h.wall.sidebar_bus_snapshot();
    assert_eq!(sb.agents.len(), 1);
    assert_eq!(sb.agents[0].status, "offline");
    assert_eq!(sb.agents[0].detail, "host unreachable");
    assert_eq!(sb.unreachable_hosts.len(), 2);

    // Zero-agent unreachable host (`peer-empty`) still receives an offline section in both modes.
    for mode in [
        wall_core::sidebar::SidebarMode::Host,
        wall_core::sidebar::SidebarMode::Group,
    ] {
        let model = wall_core::sidebar::build_sidebar(&wall_core::sidebar::SidebarInput {
            bus: sb.clone(),
            mode,
            ..wall_core::sidebar::SidebarInput::default()
        });
        assert!(
            model.rows.iter().any(|r| matches!(
                r,
                wall_core::sidebar::SidebarRow::Section(s)
                    if s.host == "peer-empty" && s.offline && s.count == 0 && s.count_label == "offline"
            )),
            "zero-agent unreachable host missing in {mode:?}: {:?}",
            model.tokens()
        );
    }
}

#[test]
fn non_live_panels_block_all_resize_paths_without_drifting_cols_or_rows() {
    use wall_core::conn::{PanelConnState, ReconnectReason};
    use wall_core::history::{Actor, HistoryEntry, LayoutHistory, LayoutProjection, Undone};

    struct SimpleUndo {
        stack: Vec<LayoutProjection>,
    }
    impl LayoutHistory for SimpleUndo {
        fn record(&mut self, layout: &LayoutProjection, _what: &str, _by: &Actor) -> bool {
            if self.stack.last() == Some(layout) {
                return false;
            }
            self.stack.push(layout.clone());
            true
        }
        fn undo(&mut self) -> Result<Option<Undone>, String> {
            if self.stack.len() < 2 {
                return Ok(None);
            }
            self.stack.pop();
            Ok(Some(Undone {
                layout: self.stack.last().unwrap().clone(),
                said: "undo".into(),
            }))
        }
        fn redo(&mut self) -> Result<Option<Undone>, String> {
            Ok(None)
        }
        fn begin(&mut self, _by: &Actor) -> Result<(), String> {
            Ok(())
        }
        fn end(&mut self) {}
        fn depth(&self) -> (usize, usize) {
            (self.stack.len().saturating_sub(1), 0)
        }
        fn log(&self, _n: usize, _by: Option<&str>) -> Vec<HistoryEntry> {
            Vec::new()
        }
    }

    let mut h = Harness::new();
    h.wall
        .set_history(Box::new(SimpleUndo { stack: Vec::new() }));
    let t1 = "t1";
    let t2 = "t2";
    h.wall.terminal_appeared(TerminalAppeared::new(t1, 80, 24));
    h.wall.terminal_appeared(TerminalAppeared::new(t2, 80, 24));
    h.wall.drain_effects();

    // Perform one live resize on t1 so undo has a prior size (80x24 -> 100x30) to try reverting.
    h.run_ok("terminal.resize t1 100 30");
    h.wall.terminal_resized(t1, 100, 30);
    h.wall.drain_effects();
    assert_eq!(
        (
            h.wall.model().terminal(t1).unwrap().cols,
            h.wall.model().terminal(t1).unwrap().rows,
        ),
        (100, 30)
    );

    // Move t1 to Reconnecting: ALL resize paths must freeze its cols/rows at (100, 30) and emit
    // zero ResizeTerminal effects for t1.
    h.wall.terminal_conn_state(
        t1,
        PanelConnState::Reconnecting {
            reason: ReconnectReason::HostOffline,
            host: Some("peer-a".into()),
        },
    );
    h.wall.drain_effects();
    let assert_t1_frozen = |h: &mut Harness, label: &str| {
        let effs = h.wall.drain_effects();
        assert!(
            !effs
                .iter()
                .any(|e| matches!(e, WallEffect::ResizeTerminal { id, .. } if id == t1)),
            "{label} emitted ResizeTerminal for non-live t1: {effs:?}"
        );
        let entry = h.wall.model().terminal(t1).unwrap();
        assert_eq!(
            (entry.cols, entry.rows),
            (100, 30),
            "{label} drifted non-live t1 cols/rows"
        );
    };

    // 1. Font / geometry change (`set_geometry_preserving_panels`).
    let mut new_geom = h.wall.model().geometry();
    new_geom.stride = Point::new(new_geom.stride.x * 1.5, new_geom.stride.y * 1.5);
    h.wall.set_geometry_preserving_panels(new_geom);
    assert_t1_frozen(&mut h, "set_geometry_preserving_panels");

    // 2. Fullscreen enter + exit (`push_fullscreen_resize`).
    let fs_on = h.wall.run(format!("wall.fullscreen on {t1}"));
    assert!(!fs_on.is_err(), "wall.fullscreen on failed: {}", fs_on.text);
    assert!(h.wall.fullscreen().active());
    assert_t1_frozen(&mut h, "fullscreen enter");
    let fs_off = h.wall.run("wall.fullscreen off");
    assert!(
        !fs_off.is_err(),
        "wall.fullscreen off failed: {}",
        fs_off.text
    );
    assert!(!h.wall.fullscreen().active());
    assert_t1_frozen(&mut h, "fullscreen exit");

    // 3. Undo (`apply_layout`).
    let _ = h.wall.run("wall.undo");
    assert_t1_frozen(&mut h, "wall.undo");

    // 4. Pointer border drag on left edge (must neither resize nor shift position).
    h.wall.run(format!("wall.frame {t1}"));
    h.wall.tick(1.0, 100.0);
    h.wall.drain_effects();
    h.resizes.clear();
    let pos_before = h.wall.model().terminal(t1).unwrap().position;
    let rect = h.wall.model().terminal_rect(t1).unwrap();
    let left_mid = Point::new(rect.min_x, 0.5 * (rect.min_y + rect.max_y));
    h.drag_world(
        left_mid,
        Point::new(left_mid.x - 10.0, left_mid.y),
        MODS_NONE,
    );
    assert!(
        !h.resizes.iter().any(|(id, _, _)| id == t1),
        "pointer border drag emitted ResizeTerminal for non-live t1: {:?}",
        h.resizes
    );
    assert_t1_frozen(&mut h, "pointer border drag");
    assert_eq!(
        h.wall.model().terminal(t1).unwrap().position,
        pos_before,
        "left-edge drag on non-live panel must not shift its position"
    );

    // 5. Split relayout (`Groups::relayout` via `GroupsBridge::resize_terminal`).
    let _ = h.wall.run(format!("wall.group {t1} {t2}"));
    let gid = h.wall.model().store().group_of(t1).unwrap().to_owned();
    let _ = h.wall.run(format!("wall.group.layout {gid} split"));
    assert_t1_frozen(&mut h, "split relayout");
}

#[test]
fn remote_plain_shell_attach_dedup_sidebar_and_reusable_path() {
    use wall_core::conn::{PanelConnState, ReconnectReason};
    use wall_core::sidebar::{build_sidebar, SidebarInput, SidebarMode, SidebarRow};

    let mut h = Harness::new();

    // Invalid remote id is refused at the command boundary.
    let bad = h.wall.attach_terminal("not-a-remote-id");
    assert!(bad.is_err(), "malformed remote id must fail: {}", bad.text);

    // `terminal.attach <host>/<ns>/<terminal>` emits `AttachTerminal` with no SSH fallback.
    let ok = h.wall.attach_terminal("peer-a/rs-wall/t1");
    assert!(!ok.is_err(), "terminal.attach failed: {}", ok.text);
    let effs = h.wall.drain_effects();
    assert!(
        effs.iter().any(|e| matches!(
            e,
            WallEffect::AttachTerminal {
                id,
                unlinked_fallback_argv: None,
                ..
            } if id == "peer-a/rs-wall/t1"
        )),
        "expected AttachTerminal for plain remote shell: {effs:?}"
    );

    // Mount the remote plain shell in offline `Reconnecting` state (like wall restore while peer sleeps).
    h.wall.terminal_appeared(
        TerminalAppeared::new("peer-a/rs-wall/t1", 80, 24)
            .with_title("t1@peer-a")
            .with_conn_state(PanelConnState::Reconnecting {
                reason: ReconnectReason::HostOffline,
                host: Some("peer-a".into()),
            }),
    );
    h.wall.drain_effects();

    // Re-attaching an already mounted remote shell via `wall.attach` focuses it without re-subscribing.
    let dup = h.wall.run("wall.attach peer-a/rs-wall/t1");
    assert!(!dup.is_err(), "duplicate wall.attach failed: {}", dup.text);
    let dup_effs = h.wall.drain_effects();
    assert!(
        !dup_effs
            .iter()
            .any(|e| matches!(e, WallEffect::AttachTerminal { .. })),
        "duplicate attach must focus existing panel without emitting AttachTerminal: {dup_effs:?}"
    );
    assert_eq!(h.wall.focused_id(), Some("peer-a/rs-wall/t1"));

    // Plain remote shell appears in the sidebar grouped under its remote host (`peer-a`).
    let sb = build_sidebar(&SidebarInput {
        terminals: vec![wall_core::sidebar::SidebarTerminal {
            id: "peer-a/rs-wall/t1".into(),
            name: "t1@peer-a".into(),
            hidden: false,
            group: None,
            attached: None,
            agent_view_open: false,
        }],
        mode: SidebarMode::Host,
        ..SidebarInput::default()
    });
    assert!(
        sb.rows
            .iter()
            .any(|r| matches!(r, SidebarRow::Section(s) if s.host == "peer-a" && s.count == 1)),
        "plain remote shell should group under peer-a in sidebar: {:?}",
        sb.tokens()
    );

    // `wall.attach <name>@<host>` uses the same `AttachTerminal` path with `<host>/agents/agent-<name>`
    // and carries the unlinked-host SSH fallback argv.
    let agent_reply = h.wall.run("wall.attach lead@peer-b");
    assert!(
        !agent_reply.is_err(),
        "wall.attach lead@peer-b failed: {}",
        agent_reply.text
    );
    let agent_effs = h.wall.drain_effects();
    assert!(
        agent_effs.iter().any(|e| matches!(
            e,
            WallEffect::AttachTerminal {
                id,
                unlinked_fallback_argv: Some(argv),
                ..
            } if id == "peer-b/agents/agent-lead" && argv.iter().any(|a| a.contains("lead@peer-b"))
        )),
        "remote agent attach should emit AttachTerminal with fallback argv: {agent_effs:?}"
    );

    // Raw `<name>@<host>` shorthand is rejected as a panel id by `terminal.attach`;
    // `wall.attach <name>@<host>` resolves to canonical `<host>/agents/agent-<name>`.
    for bad in [
        "coder@peer-a",
        "--clear@peer-a",
        "-x@peer-a",
        "_foo@peer-a",
        "lead.dev@peer-a",
        "coder@box.1",
    ] {
        let rep = h.wall.attach_terminal(bad);
        assert!(
            rep.is_err(),
            "expected {bad:?} to be rejected by terminal.attach: {}",
            rep.text
        );
    }
    let canon_ok = h.wall.attach_terminal("peer-a/agents/agent-coder");
    assert!(
        !canon_ok.is_err(),
        "terminal.attach peer-a/agents/agent-coder failed: {}",
        canon_ok.text
    );
    h.wall.drain_effects();
    h.wall
        .terminal_appeared(TerminalAppeared::new("peer-a/agents/agent-coder", 80, 24));
    h.wall.drain_effects();

    let via_wall = h.wall.run("wall.attach coder@peer-a");
    assert!(
        !via_wall.is_err(),
        "wall.attach coder@peer-a failed: {}",
        via_wall.text
    );
    assert!(
        !h.wall
            .drain_effects()
            .iter()
            .any(|e| matches!(e, WallEffect::AttachTerminal { .. })),
        "wall.attach coder@peer-a must focus mounted canonical panel instead of opening a duplicate"
    );
    assert_eq!(h.wall.focused_id(), Some("peer-a/agents/agent-coder"));

    let via_canon = h.wall.attach_terminal("peer-a/agents/agent-coder");
    assert!(!via_canon.is_err());
    assert!(
        !h.wall
            .drain_effects()
            .iter()
            .any(|e| matches!(e, WallEffect::AttachTerminal { .. })),
        "terminal.attach canonical id must focus mounted canonical panel instead of opening a duplicate"
    );
    assert_eq!(h.wall.focused_id(), Some("peer-a/agents/agent-coder"));

    // 3. Mounting canonical `"peer-b/agents/agent-lead"` deduplicates against `wall.attach lead@peer-b`.
    h.wall
        .terminal_appeared(TerminalAppeared::new("peer-b/agents/agent-lead", 80, 24));
    h.wall.drain_effects();
    let via_wall_lead = h.wall.run("wall.attach lead@peer-b");
    assert!(!via_wall_lead.is_err());
    assert!(
        !h.wall
            .drain_effects()
            .iter()
            .any(|e| matches!(e, WallEffect::AttachTerminal { .. })),
        "wall.attach lead@peer-b must focus mounted canonical panel instead of opening a duplicate"
    );
    assert_eq!(h.wall.focused_id(), Some("peer-b/agents/agent-lead"));

    // 4. Bare local agent name (`wall.attach t1`) must never hijack an unrelated local shell
    //    terminal with the same id `"t1"`.
    h.wall
        .terminal_appeared(TerminalAppeared::new("t1", 80, 24));
    h.wall.drain_effects();
    let local_agent_reply = h.wall.run("wall.attach t1");
    assert!(
        !local_agent_reply.is_err(),
        "wall.attach t1 failed: {}",
        local_agent_reply.text
    );
    let local_effs = h.wall.drain_effects();
    assert!(
        local_effs
            .iter()
            .any(|e| matches!(e, WallEffect::SpawnTerminal { .. } | WallEffect::ReattachTerminal { .. })),
        "wall.attach t1 must attach agent instead of focusing unrelated plain shell t1: {local_effs:?}"
    );
}

#[test]
fn deferred_resizes_reapply_automatically_on_return_to_live() {
    use wall_core::conn::{PanelConnState, ReconnectReason};

    let mut h = Harness::new();
    let t1 = "t1";
    let t2 = "t2";
    h.wall.terminal_appeared(TerminalAppeared::new(t1, 80, 24));
    h.wall.terminal_appeared(TerminalAppeared::new(t2, 80, 24));
    h.wall.drain_effects();

    // 1. Fullscreen exit while non-Live: restore resize is deferred until Live returns.
    let fs_on = h.wall.run(format!("wall.fullscreen on {t1}"));
    assert!(!fs_on.is_err(), "wall.fullscreen on failed: {}", fs_on.text);
    assert!(h.wall.fullscreen().active());
    let fs_effs = h.wall.drain_effects();
    let (fs_cols, fs_rows) = fs_effs
        .iter()
        .find_map(|e| match e {
            WallEffect::ResizeTerminal {
                id,
                cols,
                rows,
                take: false,
            } if id == t1 => Some((*cols, *rows)),
            _ => None,
        })
        .expect("entering fullscreen should resize live t1");
    assert_ne!((fs_cols, fs_rows), (80, 24));
    h.wall.terminal_resized(t1, fs_cols, fs_rows);
    h.wall.drain_effects();

    h.wall.terminal_conn_state(
        t1,
        PanelConnState::Reconnecting {
            reason: ReconnectReason::HostOffline,
            host: Some("peer-a".into()),
        },
    );
    h.wall.drain_effects();

    // Exit fullscreen while t1 is down: restore resize must NOT fire while down.
    h.wall.run("wall.fullscreen off");
    let while_down = h.wall.drain_effects();
    assert!(
        !while_down
            .iter()
            .any(|e| matches!(e, WallEffect::ResizeTerminal { id, .. } if id == t1)),
        "fullscreen exit must not resize non-live t1: {while_down:?}"
    );

    // Return to Live: deferred restore resize back to (80, 24) fires automatically!
    h.wall.terminal_conn_state(
        t1,
        PanelConnState::Live {
            instance: "inst".into(),
            generation: 2,
        },
    );
    let on_live = h.wall.drain_effects();
    assert!(
        on_live.iter().any(|e| matches!(
            e,
            WallEffect::ResizeTerminal {
                id,
                cols: 80,
                rows: 24,
                take: false,
            } if id == t1
        )),
        "returning to Live must replay deferred fullscreen restore resize (80x24): {on_live:?}"
    );
    h.wall.terminal_resized(t1, 80, 24);
    h.wall.drain_effects();

    // 2. Geometry change while non-Live: deferred size fires on return to Live.
    h.wall.terminal_conn_state(
        t1,
        PanelConnState::Reconnecting {
            reason: ReconnectReason::HostOffline,
            host: Some("peer-a".into()),
        },
    );
    h.wall.drain_effects();
    let mut wider_geom = h.wall.model().geometry();
    wider_geom.stride = Point::new(wider_geom.stride.x * 1.5, wider_geom.stride.y * 1.5);
    h.wall.set_geometry_preserving_panels(wider_geom);
    let geom_down = h.wall.drain_effects();
    assert!(
        !geom_down
            .iter()
            .any(|e| matches!(e, WallEffect::ResizeTerminal { id, .. } if id == t1)),
        "geometry change must not resize non-live t1: {geom_down:?}"
    );
    h.wall.terminal_conn_state(
        t1,
        PanelConnState::Live {
            instance: "inst".into(),
            generation: 3,
        },
    );
    let geom_live = h.wall.drain_effects();
    let (new_cols, new_rows) = geom_live
        .iter()
        .find_map(|e| match e {
            WallEffect::ResizeTerminal {
                id,
                cols,
                rows,
                take: false,
            } if id == t1 => Some((*cols, *rows)),
            _ => None,
        })
        .expect("returning to Live must replay deferred geometry resize");
    assert!(
        new_cols < 80 && new_rows < 24,
        "wider stride should shrink cols/rows on replay, got ({new_cols}, {new_rows})"
    );
    h.wall.terminal_resized(t1, new_cols, new_rows);
    h.wall.drain_effects();

    // 3. Split divider drag while t1 is non-Live: t2 resizes, t1 stays frozen while down,
    //    and returning to Live reruns split relayout to widen t1 into its new pane.
    let _ = h.wall.run(format!("wall.group {t1} {t2}"));
    let gid = h.wall.model().store().group_of(t1).unwrap().to_owned();
    let _ = h.wall.run(format!("wall.group.layout {gid} split"));
    h.run_ok("wall.fit");
    h.settle();
    h.wall.drain_effects();

    let r1_before = h.wall.terminal_rect(t1).expect("r1");
    let r2_before = h.wall.terminal_rect(t2).expect("r2");
    let cols1_before = h.wall.model().terminal(t1).unwrap().cols;
    let divider_pt = Point::new(
        (r1_before.max_x + r2_before.min_x) * 0.5,
        (r1_before.min_y + r1_before.max_y) * 0.5,
    );
    let delta_x = (r1_before.max_x - r1_before.min_x) * 0.25;

    h.wall.terminal_conn_state(
        t1,
        PanelConnState::Reconnecting {
            reason: ReconnectReason::HostOffline,
            host: Some("peer-a".into()),
        },
    );
    h.wall.drain_effects();
    h.resizes.clear();
    h.drag_world(
        divider_pt,
        Point::new(divider_pt.x + delta_x, divider_pt.y),
        MODS_NONE,
    );
    assert!(
        !h.resizes.iter().any(|(id, _, _)| id == t1),
        "split divider drag must not resize non-live t1: {:?}",
        h.resizes
    );
    assert_eq!(h.wall.model().terminal(t1).unwrap().cols, cols1_before);

    h.wall.terminal_conn_state(
        t1,
        PanelConnState::Live {
            instance: "inst".into(),
            generation: 4,
        },
    );
    let split_live = h.wall.drain_effects();
    let widened_cols = split_live
        .iter()
        .find_map(|e| match e {
            WallEffect::ResizeTerminal { id, cols, .. } if id == t1 => Some(*cols),
            _ => None,
        })
        .expect("returning to Live must rerun split relayout and resize t1");
    assert!(
        widened_cols > cols1_before,
        "returning to Live after rightward divider drag should widen t1 ({cols1_before} -> {widened_cols})"
    );
}

#[test]
fn non_owner_attach_panel_never_drifts_and_follows_confirmed_termd_size() {
    use wall_core::conn::Role;

    let mut h = Harness::new();
    let t1 = "gx-alpha";
    let t2 = "t2";
    h.wall
        .terminal_appeared(TerminalAppeared::new(t1, 80, 24).with_role(Role::Attach));
    h.wall
        .terminal_appeared(TerminalAppeared::new(t2, 80, 24).with_role(Role::Own));
    h.wall.drain_effects();
    assert_eq!(h.wall.model().terminal(t1).unwrap().role, Role::Attach);

    // 1. Explicit `terminal.resize` emits TakeTerminal (seamless `if_vacant: true` when vacant),
    //    and NEVER mutates `t1.cols`/`t1.rows` before `termd` confirms via `terminal_resized`.
    let reply = h.wall.run(format!("terminal.resize {t1} 120 40"));
    assert!(!reply.is_err(), "{}", reply.text);
    let effs = h.wall.drain_effects();
    assert!(
        effs.iter().any(|e| matches!(
            e,
            WallEffect::TakeTerminal {
                id,
                cols: 120,
                rows: 40,
                if_vacant: true,
                transient: false,
            } if id == t1
        )),
        "explicit resize on vacant Attach panel must emit TakeTerminal(if_vacant=true): {effs:?}"
    );
    assert_eq!(
        (
            h.wall.model().terminal(t1).unwrap().cols,
            h.wall.model().terminal(t1).unwrap().rows,
        ),
        (80, 24),
        "non-owner Attach panel must not optimistically mutate cols/rows before termd confirms"
    );

    // 2. Left-edge border drag on an unconfirmed Attach panel must neither drift size nor slide x.
    h.wall.run(format!("wall.frame {t1}"));
    h.wall.tick(1.0, 100.0);
    h.wall.drain_effects();
    let pos_before = h.wall.model().terminal(t1).unwrap().position;
    let rect = h.wall.model().terminal_rect(t1).unwrap();
    let left_mid = Point::new(rect.min_x, 0.5 * (rect.min_y + rect.max_y));
    let from_s = h.screen_pt(left_mid);
    let to_s = h.screen_pt(Point::new(left_mid.x - 10.0, left_mid.y));
    let down = h.ptr(from_s, Some(Button::Left), Buttons::LEFT, MODS_NONE);
    let mv = h.ptr(to_s, None, Buttons::LEFT, MODS_NONE);
    let up = h.ptr(to_s, Some(Button::Left), Buttons::NONE, MODS_NONE);
    let lookup = wall_core::wall::screen_lookup(|_| None);
    h.wall.pointer_down(&down, &lookup);
    h.wall.pointer_move(&mv, &lookup);
    h.wall.pointer_up(&up, &lookup);
    let drag_effs = h.wall.drain_effects();
    assert!(
        drag_effs.iter().any(|e| matches!(
            e,
            WallEffect::TakeTerminal {
                id,
                if_vacant: true,
                transient: false,
                ..
            } if id == t1
        )),
        "border drag on vacant Attach panel should emit TakeTerminal(if_vacant=true): {drag_effs:?}"
    );
    assert_eq!(
        (
            h.wall.model().terminal(t1).unwrap().cols,
            h.wall.model().terminal(t1).unwrap().rows,
        ),
        (80, 24),
        "border drag must not drift non-owner cols/rows before termd confirms"
    );
    assert_eq!(
        h.wall.model().terminal(t1).unwrap().position,
        pos_before,
        "left-edge drag on unconfirmed Attach panel must not slide panel position"
    );

    // 3. Global font/geometry change must not rewrite non-owner Attach cols/rows.
    let mut new_geom = h.wall.model().geometry();
    new_geom.stride = Point::new(new_geom.stride.x * 1.5, new_geom.stride.y * 1.5);
    h.wall.set_geometry_preserving_panels(new_geom);
    let geom_effs = h.wall.drain_effects();
    assert!(
        !geom_effs
            .iter()
            .any(|e| matches!(e, WallEffect::ResizeTerminal { id, .. } if id == t1)),
        "font/geometry change must not resize non-owner Attach panel: {geom_effs:?}"
    );
    assert_eq!(
        (
            h.wall.model().terminal(t1).unwrap().cols,
            h.wall.model().terminal(t1).unwrap().rows,
        ),
        (80, 24)
    );

    // 4. Fullscreen enter + exit and Split relayout never drift non-owner cols/rows.
    let _ = h.wall.run(format!("wall.fullscreen on {t1}"));
    h.wall.drain_effects();
    assert_eq!(
        (
            h.wall.model().terminal(t1).unwrap().cols,
            h.wall.model().terminal(t1).unwrap().rows,
        ),
        (80, 24)
    );
    let _ = h.wall.run("wall.fullscreen off");
    h.wall.drain_effects();
    assert_eq!(
        (
            h.wall.model().terminal(t1).unwrap().cols,
            h.wall.model().terminal(t1).unwrap().rows,
        ),
        (80, 24)
    );

    // 5. Once `termd` confirms `EVENT role(own)` + `EVENT size(120, 40)`, wall-core follows it.
    assert!(h.wall.terminal_role(t1, Role::Own));
    h.wall.terminal_resized(t1, 120, 40);
    assert_eq!(
        (
            h.wall.model().terminal(t1).unwrap().cols,
            h.wall.model().terminal(t1).unwrap().rows,
        ),
        (120, 40)
    );
    assert_eq!(h.wall.model().terminal(t1).unwrap().role, Role::Own);

    // 6. Watch-only panels never emit ResizeTerminal at all.
    let w1 = "peer-a/rs-wall/watch1";
    h.wall
        .terminal_appeared(TerminalAppeared::new(w1, 80, 24).with_role(Role::Watch));
    h.wall.drain_effects();
    let _ = h.wall.run(format!("terminal.resize {w1} 100 30"));
    let watch_effs = h.wall.drain_effects();
    assert!(
        !watch_effs
            .iter()
            .any(|e| matches!(e, WallEffect::ResizeTerminal { id, .. } if id == w1)),
        "Watch panel must never emit ResizeTerminal: {watch_effs:?}"
    );
}

#[test]
fn attach_pane_in_split_is_never_taken_by_boot_font_change_or_fullscreen_refit() {
    use wall_core::conn::Role;

    // 1. Build a split group holding `t1` (Own) and `gx-agent` (Attach), then persist its store.
    let storage = SharedStorage::default();
    let mut h1 = Harness::with_storage(storage.clone(), "split-attach", WallOptions::default());
    h1.wall
        .terminal_appeared(TerminalAppeared::new("t1", 80, 24).with_role(Role::Own));
    h1.wall
        .terminal_appeared(TerminalAppeared::new("gx-agent", 80, 24).with_role(Role::Attach));
    h1.wall.drain_effects();
    let reply = h1.wall.run("wall.group t1 gx-agent");
    assert!(!reply.is_err(), "{}", reply.text);
    let gid = h1.wall.store().group_of("gx-agent").unwrap().to_owned();
    let reply = h1.wall.run(format!("wall.group.layout {gid} split"));
    assert!(!reply.is_err(), "{}", reply.text);
    let split_effs = h1.wall.drain_effects();
    assert!(
        !split_effs
            .iter()
            .any(|e| matches!(e, WallEffect::ResizeTerminal { id, .. } if id == "gx-agent")),
        "passive split creation/relayout must never steal an Attach pane: {split_effs:?}"
    );

    // 2. Boot a fresh wall from the persisted store and adopt both panes (with `gx-agent` at a
    //    different real grid `(90, 28)` than the split pane rect): boot/adopt MUST NOT emit
    //    `ResizeTerminal` for `gx-agent`!
    let mut h2 = Harness::with_storage(storage, "split-attach", WallOptions::default());
    let wall = &mut h2.wall;
    wall.set_viewport(1400.0, 900.0, 1.0);
    wall.set_live_terminals(&["t1", "gx-agent"]);
    wall.terminal_appeared(TerminalAppeared::adopted("t1", 80, 24).with_role(Role::Own));
    wall.terminal_appeared(TerminalAppeared::adopted("gx-agent", 90, 28).with_role(Role::Attach));
    let boot_effs = wall.drain_effects();
    assert!(
        !boot_effs
            .iter()
            .any(|e| matches!(e, WallEffect::ResizeTerminal { id, .. } if id == "gx-agent")),
        "boot/adopt relayout must never emit ResizeTerminal for Attach pane in a split: {boot_effs:?}"
    );
    assert_eq!(
        (
            wall.model().terminal("gx-agent").unwrap().cols,
            wall.model().terminal("gx-agent").unwrap().rows,
        ),
        (90, 28)
    );

    // 3. Global font / cell-geometry change (`set_geometry_preserving_panels` and `set_geometry`):
    //    `t1` (Own) may resize, while `gx-agent` (Attach) must NEVER emit `ResizeTerminal`!
    let mut larger = wall.model().geometry();
    larger.stride = Point::new(larger.stride.x * 1.4, larger.stride.y * 1.4);
    wall.set_geometry_preserving_panels(larger);
    let font_effs = wall.drain_effects();
    assert!(
        !font_effs
            .iter()
            .any(|e| matches!(e, WallEffect::ResizeTerminal { id, .. } if id == "gx-agent")),
        "font/geometry change must never steal Attach pane in a split: {font_effs:?}"
    );
    assert_eq!(
        (
            wall.model().terminal("gx-agent").unwrap().cols,
            wall.model().terminal("gx-agent").unwrap().rows,
        ),
        (90, 28)
    );

    // 4. Solo AND group fullscreen enter, window resize (refit), and exit restore must NEVER
    //    emit `ResizeTerminal` for `gx-agent`!
    let _ = wall.run("wall.fullscreen on gx-agent");
    wall.set_viewport(1600.0, 1000.0, 1.0);
    let _ = wall.run("wall.fullscreen off");
    let _ = wall.run(format!("wall.fullscreen on {gid}"));
    wall.set_viewport(1280.0, 800.0, 1.0);
    let _ = wall.run("wall.fullscreen off");
    let fs_effs = wall.drain_effects();
    assert!(
        !fs_effs
            .iter()
            .any(|e| matches!(e, WallEffect::ResizeTerminal { id, .. } if id == "gx-agent")),
        "fullscreen enter/refit/restore must never emit ResizeTerminal for Attach pane: {fs_effs:?}"
    );
    assert_eq!(
        (
            wall.model().terminal("gx-agent").unwrap().cols,
            wall.model().terminal("gx-agent").unwrap().rows,
        ),
        (90, 28)
    );

    // 5. Direct user `terminal.resize` DOES emit `TakeTerminal` (seamless `if_vacant: true`).
    let _ = wall.run("terminal.resize gx-agent 100 32");
    let user_effs = wall.drain_effects();
    assert!(
        user_effs.iter().any(|e| matches!(
            e,
            WallEffect::TakeTerminal {
                id,
                cols: 100,
                rows: 32,
                if_vacant: true,
                transient: false,
            } if id == "gx-agent"
        )),
        "explicit user resize must emit TakeTerminal for vacant Attach pane: {user_effs:?}"
    );
}

#[test]
fn confirmed_take_resize_updates_durable_size_and_undo_history() {
    use wall_core::conn::Role;
    use wall_core::history::{Actor, HistoryEntry, LayoutHistory, LayoutProjection, Undone};

    struct RecordedUndo {
        steps: Vec<(LayoutProjection, bool)>,
    }
    impl LayoutHistory for RecordedUndo {
        fn record(&mut self, layout: &LayoutProjection, _what: &str, by: &Actor) -> bool {
            if self.steps.last().map(|(l, _)| l) == Some(layout) {
                return false;
            }
            let undoable = !matches!(by, Actor::System(_));
            self.steps.push((layout.clone(), undoable));
            true
        }
        fn undo(&mut self) -> Result<Option<Undone>, String> {
            let Some((_, true)) = self.steps.last() else {
                return Ok(None);
            };
            self.steps.pop();
            let prev = self.steps.last().map(|(l, _)| l.clone());
            Ok(prev.map(|layout| Undone {
                layout,
                said: "undo".into(),
            }))
        }
        fn redo(&mut self) -> Result<Option<Undone>, String> {
            Ok(None)
        }
        fn begin(&mut self, _by: &Actor) -> Result<(), String> {
            Ok(())
        }
        fn end(&mut self) {}
        fn depth(&self) -> (usize, usize) {
            (self.steps.iter().filter(|(_, u)| *u).count(), 0)
        }
        fn log(&self, _n: usize, _by: Option<&str>) -> Vec<HistoryEntry> {
            Vec::new()
        }
    }

    let mut h = Harness::new();
    h.wall
        .set_history(Box::new(RecordedUndo { steps: Vec::new() }));
    let id = "gx-alpha";
    h.wall
        .terminal_appeared(TerminalAppeared::new(id, 80, 24).with_role(Role::Attach));
    h.wall.drain_effects();

    // User asks to resize Attach panel: no premature undo step before termd confirms take+resize.
    h.run_ok("terminal.resize gx-alpha 110 34");
    h.wall.drain_effects();
    let premature_undo = h.wall.run("wall.undo");
    assert!(
        premature_undo.text.contains("nothing") || premature_undo.is_err(),
        "unconfirmed Attach resize must not create an undo step yet: {}",
        premature_undo.text
    );

    // termd confirms ownership (`Role::Own`) + confirmed size (`110x34`).
    assert!(h.wall.terminal_role(id, Role::Own));
    h.wall.terminal_resized(id, 110, 34);
    h.wall.drain_effects();
    assert_eq!(
        (
            h.wall.model().terminal(id).unwrap().cols,
            h.wall.model().terminal(id).unwrap().rows,
        ),
        (110, 34)
    );

    // Now `wall.undo` reverts back to the pre-take durable size (80x24)!
    let undo_reply = h.wall.run("wall.undo");
    assert!(!undo_reply.is_err(), "{}", undo_reply.text);
    let undo_effs = h.wall.drain_effects();
    assert!(
        undo_effs.iter().any(|e| matches!(
            e,
            WallEffect::ResizeTerminal {
                id: tid,
                cols: 80,
                rows: 24,
                take: false,
            } if tid == id
        )),
        "undo after confirmed take+resize must restore prior durable size 80x24: {undo_effs:?}"
    );
}

#[test]
fn pending_remote_attach_metadata_not_stolen_by_concurrent_local_spawn() {
    use wall_core::conn::Role;

    let mut h = Harness::new();
    h.wall.set_bus_snapshot(
        Some(AgentsSnapshot {
            gen: 1,
            host: Some("host-a".into()),
            dirs: Vec::new(),
            agents: vec![AgentRecord {
                name: "worker".into(),
                host: Some("host-b".into()),
                live: true,
                attached: Some(true),
                status: Some("idle".into()),
                ..AgentRecord::default()
            }],
            ..AgentsSnapshot::default()
        }),
        "",
    );
    // Start an async remote agent attach with agent-view open (`pending_named_spawns`).
    let reply = h.wall.run("wall.attach worker@host-b view");
    assert!(!reply.is_err(), "{}", reply.text);
    let _ = h.wall.drain_effects();

    // Concurrently request a plain local spawn (`pending_spawns`), and deliver it FIRST.
    let spawn_reply = h.wall.run("terminal.spawn");
    assert!(!spawn_reply.is_err(), "{}", spawn_reply.text);
    let local = spawn_request(&h.wall.drain_effects());
    h.wall
        .terminal_appeared(TerminalAppeared::new("t1", 80, 24).answering(local));
    assert!(
        h.wall.store().agent_view("t1").is_none(),
        "local spawn finishing first must NOT steal pending remote attach's open_agent_view"
    );

    // Now deliver the remote panel: it must receive its own `open_agent_view` metadata!
    h.wall.terminal_appeared(
        TerminalAppeared::new("host-b/agents/agent-worker", 80, 24).with_role(Role::Attach),
    );
    assert!(
        h.wall
            .store()
            .agent_view("host-b/agents/agent-worker")
            .is_some_and(|v| v.open),
        "remote panel must still receive its own pending agent-view metadata"
    );

    // Cancelling a second named pending attach must NOT drop an unrelated local spawn.
    let _ = h.wall.run("terminal.attach host-b/rs-wall/missing");
    let _ = h.wall.run("wall.spawn 300 400");
    let at = spawn_request(&h.wall.drain_effects());
    h.wall.cancel_pending_spawn_for("host-b/rs-wall/missing");
    h.wall
        .terminal_appeared(TerminalAppeared::new("t2", 80, 24).answering(at));
    let pos_t2 = h.wall.model().terminal("t2").unwrap().position;
    assert!(
        (pos_t2.x - 300.0).abs() < 1e-3,
        "cancel_pending_spawn_for must leave local spawn placement intact (got {pos_t2:?})"
    );
}

#[test]
fn remote_agent_joins_nested_team_by_default_and_release_collapses_empty_group() {
    use wall_core::conn::{PanelConnState, PanelExitInfo, Role};

    let mut h = Harness::new();
    assert!(h.wall.config().agent_teams);
    let lead_id = "gx-lead";
    let remote_sub_id = "peer-b/agents/agent-sub";
    let remote_leaf_id = "peer-b/agents/agent-leaf";

    h.wall.set_bus_snapshot(
        Some(AgentsSnapshot {
            gen: 1,
            host: Some("host-a".into()),
            dirs: Vec::new(),
            agents: vec![
                AgentRecord {
                    name: "lead".into(),
                    host: Some("host-a".into()),
                    live: true,
                    status: Some("idle".into()),
                    ..AgentRecord::default()
                },
                AgentRecord {
                    name: "sub".into(),
                    host: Some("peer-b".into()),
                    parent: "lead@host-a".into(),
                    live: true,
                    status: Some("idle".into()),
                    ..AgentRecord::default()
                },
                AgentRecord {
                    name: "leaf".into(),
                    host: Some("peer-b".into()),
                    parent: "sub@peer-b".into(),
                    live: true,
                    status: Some("processing".into()),
                    ..AgentRecord::default()
                },
            ],
            ..AgentsSnapshot::default()
        }),
        "",
    );

    h.wall
        .terminal_appeared(TerminalAppeared::new(lead_id, 80, 24).with_role(Role::Attach));
    h.wall
        .terminal_appeared(TerminalAppeared::new(remote_sub_id, 80, 24).with_role(Role::Attach));
    h.wall
        .terminal_appeared(TerminalAppeared::new(remote_leaf_id, 80, 24).with_role(Role::Attach));
    h.wall.drain_effects();

    // Direct `<host>/agents/agent-<name>` ids are recognized by `title_parts` and land in their
    // nested parent->child groups automatically because `agentTeams` defaults to true!
    let sub_gid = h
        .wall
        .groups()
        .group_of(remote_leaf_id)
        .expect("leaf should be grouped under sub's team");
    let lead_gid = h
        .wall
        .groups()
        .group_of(lead_id)
        .expect("lead should have outer team group");
    assert_eq!(
        h.wall.groups().parent_of(&sub_gid),
        Some(lead_gid.as_str()),
        "remote sub-team must nest inside local lead's team"
    );

    // Even when `remote_leaf_id` holds a dismissible `[exited]` card, `release_terminal`
    // (called on `agent cleanup`) unmounts it, forgets it from the store, and cleans up its group.
    h.wall.terminal_conn_state(
        remote_leaf_id,
        PanelConnState::Ended {
            exit: Some(PanelExitInfo {
                code: Some(0),
                signal: None,
            }),
            ended_at_ms: Some(1_796_662_800_000),
            ended_at_approx: false,
            dismissible: true,
        },
    );
    assert!(h.wall.release_terminal(remote_leaf_id));
    assert!(h.wall.model().terminal(remote_leaf_id).is_none());
    assert!(!h.wall.store().known_terminal_ids().contains(remote_leaf_id));
    assert!(h.wall.release_terminal(remote_sub_id));
    assert!(
        h.wall.groups().group(&sub_gid).is_none(),
        "empty nested sub-team group must collapse when its members are released"
    );
}

#[test]
fn wall_list_and_panel_snapshot_expose_termd_generation_and_live_upgrade_notice() {
    use wall_core::conn::PanelConnState;

    let mut h = Harness::new();
    let tid = "peer-a/rs-wall/t1";
    h.wall.terminal_appeared(
        TerminalAppeared::new(tid, 100, 30)
            .with_title("shell")
            .with_conn_state(PanelConnState::Live {
                instance: "inst-a".into(),
                generation: 1,
            }),
    );

    // Initial generation 1 appears in `wall.list` text, JSON data, and `Wall::snapshot()`.
    let listed1 = h.wall.run("wall.list");
    assert!(
        listed1.text.contains("gen=1"),
        "wall.list text must show gen=1: {}",
        listed1.text
    );
    let row1 = listed1.data.as_ref().unwrap()["terminals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == tid)
        .unwrap();
    assert_eq!(row1["generation"], 1);
    assert_eq!(row1["conn_state"]["state"], "live");
    assert_eq!(row1["conn_state"]["generation"], 1);
    assert_eq!(
        h.wall
            .snapshot()
            .terminals
            .iter()
            .find(|t| t.id == tid)
            .and_then(|t| t.generation),
        Some(1)
    );
    assert!(
        h.wall.snapshot().notice.is_none(),
        "initial mount must not trigger an upgrade notice"
    );

    // Live-to-live upgrade (`generation: 1 -> 2`) updates `wall.list`, `TerminalSnapshot`, and
    // raises a brief wall notice so live upgrades are observable both via RPC and pixels.
    assert!(h.wall.terminal_conn_state(
        tid,
        PanelConnState::Live {
            instance: "inst-a".into(),
            generation: 2,
        }
    ));
    let listed2 = h.wall.run("wall.list");
    assert!(
        listed2.text.contains("gen=2"),
        "wall.list text must show gen=2 after upgrade: {}",
        listed2.text
    );
    let row2 = listed2.data.as_ref().unwrap()["terminals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == tid)
        .unwrap();
    assert_eq!(row2["generation"], 2);
    assert_eq!(
        h.wall
            .snapshot()
            .terminals
            .iter()
            .find(|t| t.id == tid)
            .and_then(|t| t.generation),
        Some(2)
    );
    assert!(
        h.wall
            .snapshot()
            .notice
            .as_deref()
            .is_some_and(|n| n.contains("termd upgraded") && n.contains("gen 1 -> 2")),
        "live-to-live generation bump must raise upgrade notice: {:?}",
        h.wall.snapshot().notice
    );
}

#[test]
fn read_only_pty_resize_previews_box_confirms_durable_and_snaps_on_reject_or_demotion() {
    use wall_core::conn::{OwnerInfo, ResizeRejectReason, Role};

    let mut h = Harness::new();
    let tid = "t1";
    h.wall.terminal_appeared(TerminalAppeared::new(tid, 80, 24));
    h.wall.drain_effects();

    // Two canvas asks in flight: `box_size` previews immediately (`fit_ratio()`), while live PTY
    // and durable sizes stay read-only at `(80, 24)` until `termd` confirms the latest ask.
    let _ = h.wall.run("terminal.resize t1 100 30");
    let _ = h.wall.run("terminal.resize t1 110 34");
    h.wall.drain_effects();
    let mid = h.wall.model().terminal(tid).unwrap();
    assert_eq!(mid.pty_size(), (80, 24));
    assert_eq!(mid.durable_size(), (80, 24));
    assert_eq!(mid.box_size(), (110, 34));

    // Intermediate answer (100x30) updates live PTY only; box stays at preview (110x34) and
    // durable stays at (80x24).
    h.wall.terminal_resized(tid, 100, 30);
    let after_inter = h.wall.model().terminal(tid).unwrap();
    assert_eq!(after_inter.pty_size(), (100, 30));
    assert_eq!(after_inter.durable_size(), (80, 24));
    assert_eq!(after_inter.box_size(), (110, 34));

    // Foreign size (48x28) updates live PTY only while preserving durable size.
    h.wall.terminal_resized(tid, 48, 28);
    let after_foreign = h.wall.model().terminal(tid).unwrap();
    assert_eq!(after_foreign.pty_size(), (48, 28));
    assert_eq!(after_foreign.durable_size(), (80, 24));

    // Rounded newest answer (109x34) confirms durable + box size cleanly.
    h.wall.terminal_resized(tid, 109, 34);
    let confirmed = h.wall.model().terminal(tid).unwrap();
    assert_eq!(confirmed.pty_size(), (109, 34));
    assert_eq!(confirmed.durable_size(), (109, 34));
    assert_eq!(confirmed.box_size(), (109, 34));

    // `not_owner` / `too_large` / `owned` rejection snaps preview `box_size` back to confirmed
    // durable size (`109x34`) without ever touching live PTY size.
    for reason in [
        ResizeRejectReason::NotOwner,
        ResizeRejectReason::TooLarge,
        ResizeRejectReason::Owned(Some(OwnerInfo {
            conn: 7,
            client: "handset".into(),
            transient: true,
        })),
    ] {
        let _ = h.wall.run("terminal.resize t1 120 36");
        h.wall.drain_effects();
        assert_eq!(h.wall.model().terminal(tid).unwrap().box_size(), (120, 36));
        assert_eq!(h.wall.model().terminal(tid).unwrap().pty_size(), (109, 34));
        assert!(h.wall.terminal_resize_rejected(tid, reason));
        assert_eq!(h.wall.model().terminal(tid).unwrap().box_size(), (109, 34));
        assert_eq!(h.wall.model().terminal(tid).unwrap().pty_size(), (109, 34));
    }

    // Demoting role away from Own snaps preview `box_size` back to confirmed durable size.
    let _ = h.wall.run("terminal.resize t1 130 38");
    h.wall.drain_effects();
    assert_eq!(h.wall.model().terminal(tid).unwrap().box_size(), (130, 38));
    assert!(h.wall.terminal_role(tid, Role::Attach));
    assert_eq!(h.wall.model().terminal(tid).unwrap().box_size(), (109, 34));
    assert_eq!(h.wall.model().terminal(tid).unwrap().pty_size(), (109, 34));
}

/// Stage 2 R2 regressions (B9, R10, N7):
/// - Adjacent drag steps (`80 -> 81 -> 82 -> 83`) keep earlier answers classified as stale asks so
///   durable/box never drift behind the final PTY size (`83`).
/// - An unrelated `EVENT state` (title/writer/mode change at unchanged PTY size `80`) while `81`
///   is pending never settles the ask at `80` via ±2 tolerance.
/// - An older `too_large` refusal while a newer valid ask is pending pops only the older ask and
///   keeps the newer preview & pending ask intact (`R10`).
/// - Resizing a vacant `Attach` panel updates `box_size` preview immediately (`N7`), snapping back
///   to durable on `Owned` refusal.
#[test]
fn adjacent_drag_unrelated_state_too_large_and_attach_preview_stay_aligned() {
    use wall_core::conn::{OwnerInfo, ResizeRejectReason, Role};
    use wall_core::wall::TerminalStateUpdate;

    let mut h = Harness::new();
    let tid = "t1";
    h.wall.terminal_appeared(TerminalAppeared::new(tid, 80, 24));
    h.wall.drain_effects();

    // B9 case B: unrelated OSC title EVENT state at unchanged PTY (80x24) while adjacent ask
    // (81x24) is pending MUST NOT settle the ask at 80x24!
    let _ = h.wall.run("terminal.resize t1 81 24");
    h.wall.drain_effects();
    assert_eq!(h.wall.model().terminal(tid).unwrap().box_size(), (81, 24));
    h.wall.terminal_state_updated(
        tid,
        TerminalStateUpdate {
            role: Role::Own,
            owner: None,
            last_writer: None,
            cols: 80,
            rows: 24,
            title: Some("prompt-title"),
            modes: None,
        },
    );
    let mid_title = h.wall.model().terminal(tid).unwrap();
    assert_eq!(mid_title.pty_size(), (80, 24));
    assert_eq!(mid_title.durable_size(), (80, 24));
    assert_eq!(
        mid_title.box_size(),
        (81, 24),
        "unchanged-PTY title EVENT state must not settle pending 81x24 ask"
    );
    // Real 81x24 answer now settles cleanly!
    h.wall.terminal_resized(tid, 81, 24);
    assert_eq!(
        h.wall.model().terminal(tid).unwrap().durable_size(),
        (81, 24)
    );

    // B9 case A: adjacent drag burst 81 -> 82 -> 83 -> 84.
    let _ = h.wall.run("terminal.resize t1 82 24");
    let _ = h.wall.run("terminal.resize t1 83 24");
    let _ = h.wall.run("terminal.resize t1 84 24");
    h.wall.drain_effects();
    // Answer for 82 arrives while 84 is pending (within ±2 of 84!): MUST stay stale ask!
    h.wall.terminal_resized(tid, 82, 24);
    let after_82 = h.wall.model().terminal(tid).unwrap();
    assert_eq!(after_82.pty_size(), (82, 24));
    assert_eq!(after_82.durable_size(), (81, 24));
    assert_eq!(after_82.box_size(), (84, 24));
    // Answer for 83 arrives while 84 is pending (within ±1 of 84!): MUST stay stale ask!
    h.wall.terminal_resized(tid, 83, 24);
    let after_83 = h.wall.model().terminal(tid).unwrap();
    assert_eq!(after_83.pty_size(), (83, 24));
    assert_eq!(after_83.durable_size(), (81, 24));
    assert_eq!(after_83.box_size(), (84, 24));
    // Final answer 84 settles cleanly: durable == box == pty == 84!
    h.wall.terminal_resized(tid, 84, 24);
    let after_84 = h.wall.model().terminal(tid).unwrap();
    assert_eq!(after_84.pty_size(), (84, 24));
    assert_eq!(after_84.durable_size(), (84, 24));
    assert_eq!(after_84.box_size(), (84, 24));

    // R10: drag crosses max (500x200 -> too_large) then returns into valid range (100x30).
    let _ = h.wall.run("terminal.resize t1 500 200");
    let _ = h.wall.run("terminal.resize t1 100 30");
    h.wall.drain_effects();
    assert!(h
        .wall
        .terminal_resize_rejected(tid, ResizeRejectReason::TooLarge));
    // Newer 100x30 preview & pending ask must remain intact (no premature snap back to 84x24).
    assert_eq!(h.wall.model().terminal(tid).unwrap().box_size(), (100, 30));
    h.wall.terminal_resized(tid, 100, 30);
    let after_r10 = h.wall.model().terminal(tid).unwrap();
    assert_eq!(after_r10.pty_size(), (100, 30));
    assert_eq!(after_r10.durable_size(), (100, 30));
    assert_eq!(after_r10.box_size(), (100, 30));

    // N7: vacant `Attach` user resize keeps box/pty/durable un-drifted until ownership is granted
    // (preventing left/top-edge drags from sliding unowned panels), and opens the confirm card at
    // the requested size on `Owned` refusal (with `rmuxai-input/` prefix stripped, N11).
    h.wall.terminal_role(tid, Role::Attach);
    h.wall.terminal_owner(tid, None);
    let _ = h.wall.run("terminal.resize t1 116 32");
    h.wall.drain_effects();
    let att_pending = h.wall.model().terminal(tid).unwrap();
    assert_eq!(att_pending.box_size(), (100, 30));
    assert_eq!(att_pending.pty_size(), (100, 30));
    assert_eq!(att_pending.durable_size(), (100, 30));
    assert!(h.wall.terminal_resize_rejected(
        tid,
        ResizeRejectReason::Owned(Some(OwnerInfo {
            conn: 9,
            client: "rmuxai-input/handset".into(),
            transient: true,
        }))
    ));
    let att_snapped = h.wall.model().terminal(tid).unwrap();
    assert_eq!(att_snapped.box_size(), (100, 30));
    let confirm = h
        .wall
        .model()
        .pending_resize_confirm()
        .expect("owned refusal opens confirm card");
    assert_eq!((confirm.cols, confirm.rows), (116, 32));
    assert_eq!(confirm.prompt, "Owned by handset · Take & resize?");
}

#[test]
fn foreign_resize_preserves_durable_box_zero_relayout_zero_history_and_owner_badge() {
    use wall_core::conn::{OwnerInfo, Role};
    use wall_core::history::{Actor, HistoryEntry, LayoutHistory, LayoutProjection, Undone};

    #[derive(Clone, Default)]
    struct CountingHistory {
        steps: Arc<Mutex<Vec<(String, LayoutProjection)>>>,
    }
    impl LayoutHistory for CountingHistory {
        fn record(&mut self, layout: &LayoutProjection, what: &str, _by: &Actor) -> bool {
            let mut s = self.steps.lock().unwrap();
            if s.last().map(|(_, l)| l) == Some(layout) {
                return false;
            }
            s.push((what.to_owned(), layout.clone()));
            true
        }
        fn undo(&mut self) -> Result<Option<Undone>, String> {
            Err("unused".into())
        }
        fn redo(&mut self) -> Result<Option<Undone>, String> {
            Err("unused".into())
        }
        fn begin(&mut self, _by: &Actor) -> Result<(), String> {
            Ok(())
        }
        fn end(&mut self) {}
        fn depth(&self) -> (usize, usize) {
            (self.steps.lock().unwrap().len(), 0)
        }
        fn log(&self, _n: usize, _by: Option<&str>) -> Vec<HistoryEntry> {
            Vec::new()
        }
    }

    let mut h = Harness::new();
    let hist = CountingHistory::default();
    h.wall.set_history(Box::new(hist.clone()));

    let t1 = "t1";
    let t2 = "t2";
    h.wall.terminal_appeared(TerminalAppeared::new(t1, 127, 40));
    h.wall.terminal_appeared(TerminalAppeared::new(t2, 80, 24));
    h.run_ok("wall.group t1 t2");
    h.wall.drain_effects();

    let (durable_cols, durable_rows) = h.wall.model().terminal(t1).unwrap().durable_size();
    let t1_rect_before = h.wall.model().terminal_rect(t1).unwrap();
    let t2_pos_before = h.wall.model().terminal(t2).unwrap().position;
    let hist_len_before = hist.steps.lock().unwrap().len();

    // Another device (handset) takes transient ownership at 48x28.
    let handset = OwnerInfo {
        conn: 9,
        client: "handset".into(),
        transient: true,
    };
    assert!(h.wall.terminal_role(t1, Role::Attach));
    assert!(h.wall.terminal_owner(t1, Some(handset.clone())));
    h.wall.terminal_resized(t1, 48, 28);
    let effs = h.wall.drain_effects();
    assert!(
        effs.iter().any(|e| matches!(
            e,
            WallEffect::SetViewport { id, cols, rows }
                if id == t1 && (*cols, *rows) == (durable_cols, durable_rows)
        )),
        "demoting to Attach should report advisory durable viewport {durable_cols}x{durable_rows}: {effs:?}"
    );

    let entry = h.wall.model().terminal(t1).unwrap();
    assert_eq!(entry.pty_size(), (48, 28));
    assert_eq!(entry.durable_size(), (durable_cols, durable_rows));
    assert_eq!(entry.box_size(), (durable_cols, durable_rows));
    assert_eq!(
        h.wall.model().terminal_rect(t1).unwrap(),
        t1_rect_before,
        "foreign resize must keep durable body_rect unchanged"
    );
    assert_eq!(
        h.wall.model().terminal(t2).unwrap().position,
        t2_pos_before,
        "foreign resize must cause zero group relayout"
    );
    assert_eq!(
        hist.steps.lock().unwrap().len(),
        hist_len_before,
        "foreign resize must record zero wall-history steps"
    );

    let expected_fit = (f64::from(durable_cols) / 48.0).min(f64::from(durable_rows) / 28.0);
    let frame = h.frame();
    let tf = frame.terminals.iter().find(|t| t.id == t1).unwrap();
    assert_eq!((tf.pty_cols, tf.pty_rows), (48, 28));
    assert_eq!(
        (tf.durable_cols, tf.durable_rows),
        (durable_cols, durable_rows)
    );
    assert_eq!((tf.box_cols, tf.box_rows), (durable_cols, durable_rows));
    assert!(tf.is_letterboxed());
    assert!((tf.fit_ratio - expected_fit).abs() < 1e-9);
    assert!((tf.render_scale() - tf.scale * expected_fit).abs() < 1e-9);
    assert_eq!(tf.owner.as_ref(), Some(&handset));

    let bar = frame
        .title_bars
        .iter()
        .find(|b| b.terminal_id == t1)
        .unwrap();
    let badge = bar.owner_badge.as_ref().expect("non-owner badge");
    assert_eq!(badge.text, "48×28 · handset");
    assert_eq!(badge.owner_label.as_deref(), Some("handset"));
    assert!(badge.owner_transient);
    assert!(badge.can_take);

    // Vacant Attach shows "48×28 · shared"; Watch sets can_take=false; Own hides the badge.
    assert!(h.wall.terminal_owner(t1, None));
    let bar_shared = h
        .frame()
        .title_bars
        .into_iter()
        .find(|b| b.terminal_id == t1)
        .unwrap();
    assert_eq!(
        bar_shared.owner_badge.as_ref().map(|b| b.text.as_str()),
        Some("48×28 · shared")
    );
    assert!(h.wall.terminal_role(t1, Role::Watch));
    let bar_watch = h
        .frame()
        .title_bars
        .into_iter()
        .find(|b| b.terminal_id == t1)
        .unwrap();
    assert!(!bar_watch.owner_badge.as_ref().unwrap().can_take);

    // Returning to Own and restoring durable size clears the badge and restores fit_ratio=1.0.
    assert!(h.wall.terminal_role(t1, Role::Own));
    h.wall.terminal_resized(t1, durable_cols, durable_rows);
    let frame_back = h.frame();
    let tf_back = frame_back.terminals.iter().find(|t| t.id == t1).unwrap();
    assert!(!tf_back.is_letterboxed());
    assert!((tf_back.fit_ratio - 1.0).abs() < 1e-9);
    let bar_back = frame_back
        .title_bars
        .iter()
        .find(|b| b.terminal_id == t1)
        .unwrap();
    assert_eq!(bar_back.owner_badge, None);
}

#[test]
fn scaled_non_owner_panel_inverse_hit_testing_selection_links_and_mouse() {
    use term_cells::{Cell, Modes, MouseTracking, Screen};
    use wall_core::conn::Role;

    struct LinkedScreenLookup {
        id: String,
        screen: Screen,
        link_url: String,
        link_row: usize,
        link_col_start: usize,
        link_col_end: usize,
    }
    impl wall_core::links::ScreenView for LinkedScreenLookup {
        fn cells_screen(&self) -> &Screen {
            &self.screen
        }
        fn hyperlink_at(&self, row: usize, col: usize) -> Option<&str> {
            (row == self.link_row && col >= self.link_col_start && col < self.link_col_end)
                .then_some(self.link_url.as_str())
        }
    }
    impl wall_core::wall::ScreenLookup for LinkedScreenLookup {
        fn screen(&self, id: &str) -> Option<&Screen> {
            (id == self.id).then_some(&self.screen)
        }
        fn screen_view(&self, id: &str) -> Option<&dyn wall_core::links::ScreenView> {
            (id == self.id).then_some(self as &dyn wall_core::links::ScreenView)
        }
    }

    let mut h = Harness::new();
    let tid = "peer-a/rs-wall/t1";
    h.wall
        .terminal_appeared(TerminalAppeared::new(tid, 127, 40).with_role(Role::Attach));
    h.wall.terminal_resized(tid, 48, 28);
    h.wall.run(format!("wall.frame {tid}"));
    h.wall.tick(1.0, 100.0);
    h.wall.drain_effects();

    // Build a 48x28 screen with "hello world" at row 5, cols 10..21.
    let mut screen = Screen::new(48, 28);
    for (i, ch) in "hello world".chars().enumerate() {
        screen.cells[5 * 48 + 10 + i] = Cell {
            content: ch as u32,
            ..Cell::BLANK
        };
    }
    let lookup = LinkedScreenLookup {
        id: tid.to_owned(),
        screen,
        link_url: "https://example.com/scaled".into(),
        link_row: 5,
        link_col_start: 10,
        link_col_end: 21,
    };

    let geom = h.wall.model().geometry();
    let entry = h.wall.model().terminal(tid).unwrap().clone();
    let expected_fit = (127.0_f64 / 48.0).min(40.0 / 28.0);
    assert!((entry.fit_ratio() - expected_fit).abs() < 1e-9);
    let rscale = entry.render_scale();
    let origin = entry.cell_origin(geom);

    let cell_center_world = |col: u32, row: u32| {
        Point::new(
            origin.x + (f64::from(col) + 0.5) * geom.stride.x * rscale,
            origin.y - (f64::from(row) + 0.5) * geom.stride.y * rscale,
        )
    };
    let body = entry.body_rect(geom);
    // Point inside the right-hand letterbox margin (strictly inside body_rect, past col 48).
    let letterbox_world = Point::new(body.max_x - 1.0, origin.y - 5.5 * geom.stride.y * rscale);
    assert!(body.contains(letterbox_world));

    // 1. Direct inverse hit-test checks (both inside scaled grid and in letterbox margin).
    let hit_cell = entry.world_to_cell(geom, cell_center_world(10, 5));
    assert_eq!((hit_cell.col, hit_cell.row), (10, 5));
    assert_eq!(
        entry.world_to_exact_cell(geom, cell_center_world(10, 5)),
        Some((5, 10))
    );
    let clamped = entry.world_to_cell(geom, letterbox_world);
    assert_eq!(clamped.col, 47);
    assert_eq!(clamped.x, 48.0);
    assert_eq!(entry.world_to_exact_cell(geom, letterbox_world), None);

    // 2. OSC 8 link hover hits at scaled coordinates and returns None in letterbox margin.
    let link_mods = Mods {
        meta: true,
        ..MODS_NONE
    };
    let s_link = h.screen_pt(cell_center_world(12, 5));
    let mv_link = h.ptr(s_link, None, Buttons::NONE, link_mods);
    h.wall.pointer_move(&mv_link, &lookup);
    let hovered = h
        .frame()
        .terminals
        .into_iter()
        .find(|t| t.id == tid)
        .unwrap()
        .hovered_link;
    assert_eq!(
        hovered.as_ref().map(|l| l.url.as_str()),
        Some("https://example.com/scaled"),
        "OSC 8 hover must hit scaled cell (5, 12)"
    );
    let s_letterbox = h.screen_pt(letterbox_world);
    let mv_margin = h.ptr(s_letterbox, None, Buttons::NONE, link_mods);
    h.wall.pointer_move(&mv_margin, &lookup);
    let hovered_margin = h
        .frame()
        .terminals
        .into_iter()
        .find(|t| t.id == tid)
        .unwrap()
        .hovered_link;
    assert_eq!(
        hovered_margin, None,
        "OSC 8 hover in letterbox margin must not match last column"
    );

    // 3. Text selection drag at scaled coordinates selects exact substring "hello".
    let cell_left_world = |col: u32, row: u32| {
        Point::new(
            origin.x + (f64::from(col) + 0.1) * geom.stride.x * rscale,
            origin.y - (f64::from(row) + 0.5) * geom.stride.y * rscale,
        )
    };
    let s_start = h.screen_pt(cell_left_world(10, 5));
    let s_end = h.screen_pt(cell_left_world(15, 5));
    let sel_down = h.ptr(s_start, Some(Button::Left), Buttons::LEFT, MODS_NONE);
    let sel_mv = h.ptr(s_end, None, Buttons::LEFT, MODS_NONE);
    let sel_up = h.ptr(s_end, Some(Button::Left), Buttons::NONE, MODS_NONE);
    h.wall.pointer_down(&sel_down, &lookup);
    h.wall.pointer_move(&sel_mv, &lookup);
    h.wall.pointer_up(&sel_up, &lookup);
    assert_eq!(
        h.wall.selection_text(tid, &lookup),
        "hello",
        "text selection on scaled non-owner panel must map through 1 / render_scale"
    );

    // 4. DECSET mouse tracking forwards scaled coordinates clamped to 0..pty_cols, 0..pty_rows.
    let modes = Modes {
        mouse: MouseTracking::Normal,
        ..Modes::default()
    };
    h.wall.terminal_modes(tid, modes);
    h.wall.drain_effects();
    let s_mouse = h.screen_pt(cell_center_world(12, 5));
    let m_down = h.ptr(s_mouse, Some(Button::Left), Buttons::LEFT, MODS_NONE);
    let m_up = h.ptr(s_mouse, Some(Button::Left), Buttons::NONE, MODS_NONE);
    h.wall.pointer_down(&m_down, &lookup);
    h.wall.pointer_up(&m_up, &lookup);
    let mouse_effs = h.wall.drain_effects();
    let press = mouse_effs
        .iter()
        .find_map(|e| match e {
            WallEffect::SendMouse { id, event } if id == tid => Some(event),
            _ => None,
        })
        .expect("mouse press emitted");
    assert!((press.col - 12.5).abs() < 0.25, "got col {}", press.col);
    assert!((press.row - 5.5).abs() < 0.25, "got row {}", press.row);

    // Mouse press in right letterbox margin clamps cleanly to pty_cols (48.0).
    let lb_down = h.ptr(s_letterbox, Some(Button::Left), Buttons::LEFT, MODS_NONE);
    let lb_up = h.ptr(s_letterbox, Some(Button::Left), Buttons::NONE, MODS_NONE);
    h.wall.pointer_down(&lb_down, &lookup);
    h.wall.pointer_up(&lb_up, &lookup);
    let margin_effs = h.wall.drain_effects();
    let margin_press = margin_effs
        .iter()
        .find_map(|e| match e {
            WallEffect::SendMouse { id, event } if id == tid => Some(event),
            _ => None,
        })
        .expect("clamped letterbox mouse press emitted");
    assert_eq!(margin_press.col, 48.0);
    assert!(margin_press.row >= 0.0 && margin_press.row <= 28.0);

    // 5. Larger foreign PTY scaled down (`fit_ratio < 1.0`): 160x48 inside 80x24 box.
    let t2 = "peer-a/rs-wall/t2";
    h.wall
        .terminal_appeared(TerminalAppeared::new(t2, 80, 24).with_role(Role::Attach));
    h.wall.terminal_resized(t2, 160, 48);
    let e2 = h.wall.model().terminal(t2).unwrap();
    assert!((e2.fit_ratio() - 0.5).abs() < 1e-9);
    let o2 = e2.cell_origin(geom);
    let p2 = Point::new(
        o2.x + 100.5 * geom.stride.x * e2.render_scale(),
        o2.y - 30.5 * geom.stride.y * e2.render_scale(),
    );
    assert_eq!(e2.world_to_exact_cell(geom, p2), Some((30, 100)));
}

#[test]
fn take_release_verbs_and_symmetric_two_step_border_drag_confirm() {
    use wall_core::conn::{OwnerInfo, Role};

    let mut h = Harness::new();
    let tid = "peer-a/rs-wall/t1";
    let handset = OwnerInfo {
        conn: 4,
        client: "handset".into(),
        transient: true,
    };

    h.wall
        .terminal_appeared(TerminalAppeared::new(tid, 127, 40).with_role(Role::Attach));
    // Foreign take shrunk PTY to 48x28 while durable box stays 127x40.
    h.wall.terminal_resized(tid, 48, 28);
    h.wall.run(format!("wall.frame {tid}"));
    h.wall.tick(1.0, 100.0);
    h.wall.drain_effects();

    // 1. Vacant Attach panel: border drag starts from durable 127x40 and takes seamlessly
    //    via `if_vacant: true` without any confirm prompt.
    let rect = h.wall.model().terminal_rect(tid).unwrap();
    let right_mid = Point::new(rect.max_x, 0.5 * (rect.min_y + rect.max_y));
    let from_s = h.screen_pt(right_mid);
    let to_s = h.screen_pt(Point::new(right_mid.x + 10.0, right_mid.y));
    let lookup = wall_core::wall::screen_lookup(|_| None);
    let drag_down = h.ptr(from_s, Some(Button::Left), Buttons::LEFT, MODS_NONE);
    let drag_mv = h.ptr(to_s, None, Buttons::LEFT, MODS_NONE);
    let drag_up = h.ptr(to_s, Some(Button::Left), Buttons::NONE, MODS_NONE);
    h.wall.pointer_down(&drag_down, &lookup);
    h.wall.pointer_move(&drag_mv, &lookup);
    h.wall.pointer_up(&drag_up, &lookup);
    let vacant_drag_effs = h.wall.drain_effects();
    let (drag_cols, drag_rows) = vacant_drag_effs
        .iter()
        .rev()
        .find_map(|e| match e {
            WallEffect::TakeTerminal {
                id,
                cols,
                rows,
                if_vacant: true,
                transient: false,
            } if id == tid => Some((*cols, *rows)),
            _ => None,
        })
        .expect("vacant border drag must emit TakeTerminal(if_vacant=true)");
    assert!(
        drag_cols > 127,
        "border drag must measure from durable box 127x40, not foreign pty 48x28 (got {drag_cols}x{drag_rows})"
    );
    assert!(h.frame().resize_confirm.is_none());

    // Simulate a wire race where handset owned it: `terminal_take_refused` opens the exact
    // same 2-step confirm prompt for the dragged size!
    assert!(h.wall.terminal_take_refused(tid, Some(handset.clone())));
    let race_confirm = h.frame().resize_confirm.expect("race confirm prompt");
    assert_eq!(race_confirm.terminal_id, tid);
    assert_eq!(
        (race_confirm.cols, race_confirm.rows),
        (drag_cols, drag_rows)
    );
    assert_eq!(race_confirm.prompt, "Owned by handset · Take & resize?");

    // Escape dismisses the confirm prompt without sending any wire effect.
    let esc = KeyEvent {
        key: "Escape".into(),
        code: "Escape".into(),
        text: None,
        mods: MODS_NONE,
        repeat: false,
        pressed: true,
    };
    let _ = h.wall.key(&esc, &lookup);
    assert!(h.frame().resize_confirm.is_none());
    let esc_effs = h.wall.drain_effects();
    assert!(
        !esc_effs.iter().any(|e| matches!(
            e,
            WallEffect::TakeTerminal { .. }
                | WallEffect::ResizeTerminal { .. }
                | WallEffect::SendKey { .. }
        )),
        "Escape cancelling confirm must emit no wire effects: {esc_effs:?}"
    );

    // 2. Actively owned Attach panel (`owner = Some(handset)`):
    //    - `terminal.take` without `--force` refuses cleanly without stealing.
    let refused = h.wall.run(format!("terminal.take {tid}"));
    assert!(
        refused.is_err(),
        "expected refusal without --force: {}",
        refused.text
    );
    assert!(refused.text.contains("handset"));
    let refused_effs = h.wall.drain_effects();
    assert!(
        !refused_effs.iter().any(|e| matches!(
            e,
            WallEffect::TakeTerminal { .. } | WallEffect::ResizeTerminal { .. }
        )),
        "refused terminal.take without --force must emit no take/resize effect: {refused_effs:?}"
    );

    //    - `terminal.take --force` (or badge click `wall.take_terminal(tid, true)`) takes at
    //      durable_cols x durable_rows (127x40) with `if_vacant: false`.
    let forced = h.wall.take_terminal(tid, true);
    assert!(!forced.is_err(), "{}", forced.text);
    let take_effs = h.wall.drain_effects();
    assert!(
        take_effs.iter().any(|e| matches!(
            e,
            WallEffect::TakeTerminal {
                id,
                cols: 127,
                rows: 40,
                if_vacant: false,
                transient: false,
            } if id == tid
        )),
        "forced terminal.take must take durable 127x40 with if_vacant=false: {take_effs:?}"
    );

    //    - Border drag on actively owned panel emits ZERO TakeTerminal and opens 2-step confirm!
    let drag_down2 = h.ptr(from_s, Some(Button::Left), Buttons::LEFT, MODS_NONE);
    let drag_mv2 = h.ptr(to_s, None, Buttons::LEFT, MODS_NONE);
    let drag_up2 = h.ptr(to_s, Some(Button::Left), Buttons::NONE, MODS_NONE);
    h.wall.pointer_down(&drag_down2, &lookup);
    h.wall.pointer_move(&drag_mv2, &lookup);
    h.wall.pointer_up(&drag_up2, &lookup);
    let blocked_effs = h.wall.drain_effects();
    assert!(
        !blocked_effs
            .iter()
            .any(|e| matches!(e, WallEffect::TakeTerminal { .. } | WallEffect::ResizeTerminal { .. })),
        "dragging an actively owned non-owner border must prompt before sending TakeTerminal: {blocked_effs:?}"
    );
    let frame_confirm = h.frame();
    let confirm = frame_confirm
        .resize_confirm
        .as_ref()
        .expect("active owner drag must open resize_confirm");
    assert_eq!(confirm.prompt, "Owned by handset · Take & resize?");
    assert_eq!(confirm.cols, drag_cols);
    let tf_confirm = frame_confirm
        .terminals
        .iter()
        .find(|t| t.id == tid)
        .unwrap();
    assert_eq!(tf_confirm.resize_confirm.as_ref(), Some(confirm));

    //    - Confirming `confirm_resize_take` clears the prompt and emits `TakeTerminal(if_vacant=false)`.
    let ok_confirm = h.wall.confirm_resize_take(tid);
    assert!(!ok_confirm.is_err(), "{}", ok_confirm.text);
    assert!(h.frame().resize_confirm.is_none());
    let confirmed_effs = h.wall.drain_effects();
    assert!(
        confirmed_effs.iter().any(|e| matches!(
            e,
            WallEffect::TakeTerminal {
                id,
                cols,
                rows,
                if_vacant: false,
                transient: false,
            } if id == tid && *cols == drag_cols && *rows == drag_rows
        )),
        "confirming resize_take must emit TakeTerminal(if_vacant=false): {confirmed_effs:?}"
    );

    //    - Daemon confirms Role::Own + EVENT size(drag_cols, drag_rows): durable & pty sync!
    assert!(h.wall.terminal_role(tid, Role::Own));
    h.wall.terminal_resized(tid, drag_cols, drag_rows);
    let owned = h.wall.model().terminal(tid).unwrap();
    assert_eq!(owned.durable_size(), (drag_cols, drag_rows));
    assert_eq!(owned.pty_size(), (drag_cols, drag_rows));
    assert!((owned.fit_ratio() - 1.0).abs() < 1e-9);

    // 3. `terminal.release` emits ReleaseTerminal without closing the panel, and is idempotent
    //    once demoted to Attach.
    let rel = h.wall.release_ownership(tid);
    assert!(!rel.is_err(), "{}", rel.text);
    let rel_effs = h.wall.drain_effects();
    assert!(
        rel_effs
            .iter()
            .any(|e| matches!(e, WallEffect::ReleaseTerminal { id } if id == tid)),
        "terminal.release on Own panel must emit ReleaseTerminal: {rel_effs:?}"
    );
    assert!(h.wall.model().terminal(tid).is_some());
    assert!(h.wall.terminal_role(tid, Role::Attach));
    h.wall.drain_effects();
    let rel_again = h.wall.run(format!("terminal.release {tid}"));
    assert!(!rel_again.is_err(), "{}", rel_again.text);
    assert!(
        !h.wall
            .drain_effects()
            .iter()
            .any(|e| matches!(e, WallEffect::ReleaseTerminal { .. })),
        "terminal.release on already-Attach panel must be a no-op"
    );
}

#[test]
fn fullscreen_exit_after_mid_fullscreen_demotion_restores_durable_box_without_stealing_pty() {
    use wall_core::conn::Role;

    let mut h = Harness::new();
    let tid = "t1";
    h.wall
        .terminal_appeared(TerminalAppeared::new(tid, 100, 30));
    h.wall.drain_effects();

    let fs_reply = h.wall.run("wall.fullscreen on t1");
    assert!(!fs_reply.is_err(), "{}", fs_reply.text);
    let fs_asks = h.wall.drain_effects();
    let (fs_cols, fs_rows) = fs_asks
        .iter()
        .find_map(|e| match e {
            WallEffect::ResizeTerminal { id, cols, rows, .. } if id == tid => Some((*cols, *rows)),
            _ => None,
        })
        .expect("entering fullscreen resizes Own terminal");
    h.wall.terminal_resized(tid, fs_cols, fs_rows);
    assert_eq!(
        h.wall.model().terminal(tid).unwrap().durable_size(),
        (100, 30)
    );
    assert_eq!(
        h.wall.model().terminal(tid).unwrap().box_size(),
        (fs_cols, fs_rows)
    );

    // Mid-fullscreen, another device takes ownership at 48x28.
    assert!(h.wall.terminal_role(tid, Role::Attach));
    h.wall.terminal_resized(tid, 48, 28);
    h.wall.drain_effects();
    assert_eq!(h.wall.model().terminal(tid).unwrap().pty_size(), (48, 28));
    assert_eq!(
        h.wall.model().terminal(tid).unwrap().box_size(),
        (fs_cols, fs_rows)
    );

    // Exiting fullscreen restores box_size to durable 100x30 with zero ResizeTerminal/TakeTerminal!
    let off_reply = h.wall.run("wall.fullscreen off");
    assert!(!off_reply.is_err(), "{}", off_reply.text);
    let exit_effs = h.wall.drain_effects();
    assert!(
        !exit_effs.iter().any(|e| matches!(
            e,
            WallEffect::ResizeTerminal { .. } | WallEffect::TakeTerminal { .. }
        )),
        "exiting fullscreen on demoted Attach panel must never steal PTY: {exit_effs:?}"
    );
    let after = h.wall.model().terminal(tid).unwrap();
    assert_eq!(after.durable_size(), (100, 30));
    assert_eq!(after.box_size(), (100, 30));
    assert_eq!(after.pty_size(), (48, 28));
}

#[test]
fn no_size_change_take_never_leaves_stale_pending_take_resize_for_fullscreen() {
    use std::sync::{Arc, Mutex};
    use wall_core::conn::Role;
    use wall_core::history::{Actor, HistoryEntry, LayoutHistory, LayoutProjection, Undone};

    #[derive(Clone, Default)]
    struct LogHistory {
        steps: Arc<Mutex<Vec<(String, Actor)>>>,
    }
    impl LayoutHistory for LogHistory {
        fn record(&mut self, _layout: &LayoutProjection, what: &str, actor: &Actor) -> bool {
            self.steps
                .lock()
                .unwrap()
                .push((what.to_owned(), actor.clone()));
            true
        }
        fn undo(&mut self) -> Result<Option<Undone>, String> {
            Ok(None)
        }
        fn redo(&mut self) -> Result<Option<Undone>, String> {
            Ok(None)
        }
        fn begin(&mut self, _actor: &Actor) -> Result<(), String> {
            Ok(())
        }
        fn end(&mut self) {}
        fn depth(&self) -> (usize, usize) {
            (self.steps.lock().unwrap().len(), 0)
        }
        fn log(&self, _n: usize, _by: Option<&str>) -> Vec<HistoryEntry> {
            Vec::new()
        }
    }

    let mut h = Harness::new();
    let hist = LogHistory::default();
    h.wall.set_history(Box::new(hist.clone()));

    let tid = "t1";
    // Attach panel already at its durable size 127x40.
    h.wall
        .terminal_appeared(TerminalAppeared::new(tid, 127, 40).with_role(Role::Attach));
    h.wall.drain_effects();

    // User clicks Take (`terminal.take t1 --force`). Because PTY is already 127x40, termd emits
    // `EVENT role own` and NO `EVENT size`.
    let reply = h.wall.take_terminal(tid, true);
    assert!(!reply.is_err(), "{}", reply.text);
    h.wall.drain_effects();
    assert!(h.wall.terminal_role(tid, Role::Own));

    let steps_before = hist.steps.lock().unwrap().len();
    // Enter fullscreen (emits fullscreen refit) and answer with its cols/rows, then exit
    // fullscreen (emits restore to 127x40) and answer with 127x40.
    let fs_on = h.wall.run("wall.fullscreen on t1");
    assert!(!fs_on.is_err(), "{}", fs_on.text);
    let fs_effs = h.wall.drain_effects();
    let (fs_cols, fs_rows) = fs_effs
        .iter()
        .find_map(|e| match e {
            WallEffect::ResizeTerminal { id, cols, rows, .. } if id == tid => Some((*cols, *rows)),
            _ => None,
        })
        .expect("fullscreen on emits ResizeTerminal");
    h.wall.terminal_resized(tid, fs_cols, fs_rows);

    // Durable size must stay 127x40 (NOT overwritten by the fullscreen fit), and zero
    // bogus `Person` `"terminal.resize"` history steps may be recorded!
    assert_eq!(
        h.wall.model().terminal(tid).unwrap().durable_size(),
        (127, 40)
    );
    let fs_off = h.wall.run("wall.fullscreen off");
    assert!(!fs_off.is_err(), "{}", fs_off.text);
    h.wall.drain_effects();
    h.wall.terminal_resized(tid, 127, 40);

    let new_steps: Vec<_> = hist.steps.lock().unwrap()[steps_before..].to_vec();
    assert!(
        !new_steps
            .iter()
            .any(|(what, actor)| what == "terminal.resize" && matches!(actor, Actor::Person(_))),
        "fullscreen resize after no-size-change take must not record a bogus user terminal.resize: {new_steps:?}"
    );
    assert_eq!(
        h.wall.model().terminal(tid).unwrap().durable_size(),
        (127, 40)
    );
}

#[test]
fn geometry_rescale_split_relayout_and_fullscreen_resize_rollback_on_refusal() {
    use wall_core::conn::ResizeRejectReason;
    use wall_core::model::CellGeometry;

    let mut h = Harness::new();
    h.wall
        .terminal_appeared(TerminalAppeared::new("t1", 80, 24));
    h.wall.drain_effects();

    // 1. `set_geometry_preserving_panels` previews `box_size` via `push_effect` while keeping
    //    `pty` and `durable` read-only; refusal snaps `box_size` cleanly back to (80, 24).
    let old_geom = h.wall.model().geometry();
    let bigger = CellGeometry {
        stride: Point::new(old_geom.stride.x * 2.0, old_geom.stride.y * 2.0),
        ..old_geom
    };
    h.wall.set_geometry_preserving_panels(bigger);
    let preview = h.wall.model().terminal("t1").unwrap();
    assert_ne!(preview.box_size(), (80, 24));
    assert_eq!(preview.pty_size(), (80, 24));
    assert_eq!(preview.durable_size(), (80, 24));
    h.wall.drain_effects();

    assert!(h
        .wall
        .terminal_resize_rejected("t1", ResizeRejectReason::TooLarge));
    let after_geom = h.wall.model().terminal("t1").unwrap();
    assert_eq!(after_geom.pty_size(), (80, 24));
    assert_eq!(after_geom.durable_size(), (80, 24));
    assert_eq!(after_geom.box_size(), (80, 24));

    // 2. `push_fullscreen_resize` previews `box_size` while keeping `pty` and `durable` read-only;
    //    refusal snaps `box_size` back to durable (80, 24).
    let fs_on = h.wall.run("wall.fullscreen on t1");
    assert!(!fs_on.is_err(), "{}", fs_on.text);
    h.wall.drain_effects();
    assert_ne!(h.wall.model().terminal("t1").unwrap().box_size(), (80, 24));
    assert_eq!(h.wall.model().terminal("t1").unwrap().pty_size(), (80, 24));
    assert!(h
        .wall
        .terminal_resize_rejected("t1", ResizeRejectReason::NotOwner));
    let after_fs = h.wall.model().terminal("t1").unwrap();
    assert_eq!(after_fs.pty_size(), (80, 24));
    assert_eq!(after_fs.box_size(), (80, 24));
    assert_eq!(after_fs.durable_size(), (80, 24));
    let _ = h.wall.run("wall.fullscreen off");
    h.wall.drain_effects();

    // 3. Split pane layout previews `box_size` while keeping `pty` read-only; refusal snaps
    //    `box_size` cleanly back to confirmed durable (80, 24).
    let split = h.wall.run("wall.split right t1");
    assert!(!split.is_err(), "{}", split.text);
    let split_request = spawn_request(&h.wall.drain_effects());
    h.wall
        .terminal_appeared(TerminalAppeared::new("t2", 80, 24).answering(split_request));
    let split_effs = h.wall.drain_effects();
    assert!(
        split_effs
            .iter()
            .any(|e| matches!(e, WallEffect::ResizeTerminal { id, .. } if id == "t1")),
        "split should emit ResizeTerminal for t1: {split_effs:?}"
    );
    assert_ne!(h.wall.model().terminal("t1").unwrap().box_size(), (80, 24));
    assert_eq!(h.wall.model().terminal("t1").unwrap().pty_size(), (80, 24));
    assert!(h
        .wall
        .terminal_resize_rejected("t1", ResizeRejectReason::TooLarge));
    let after_split = h.wall.model().terminal("t1").unwrap();
    assert_eq!(after_split.pty_size(), (80, 24));
    assert_eq!(after_split.durable_size(), (80, 24));
    assert_eq!(after_split.box_size(), (80, 24));
}

#[test]
fn leaving_live_mid_resize_snaps_preview_and_defers_for_reconnect_without_drift() {
    use wall_core::conn::{PanelConnState, ReconnectReason, Role};

    let mut h = Harness::new();
    let tid = "t1";
    h.wall
        .terminal_appeared(TerminalAppeared::new(tid, 100, 30));
    h.wall.drain_effects();

    // User resizes Own panel from 100x30 -> 120x40 (`box_size` previews; PTY stays read-only).
    let r = h.wall.run("terminal.resize t1 120 40");
    assert!(!r.is_err(), "{}", r.text);
    h.wall.drain_effects();
    assert_eq!(h.wall.model().terminal(tid).unwrap().pty_size(), (100, 30));
    assert_eq!(h.wall.model().terminal(tid).unwrap().box_size(), (120, 40));

    // Connection drops before termd answers -> snaps preview box to 100x30 and queues deferred 120x40.
    assert!(h.wall.terminal_conn_state(
        tid,
        PanelConnState::Reconnecting {
            reason: ReconnectReason::TermdRestart,
            host: None,
        }
    ));
    let disconnected = h.wall.model().terminal(tid).unwrap();
    assert_eq!(disconnected.pty_size(), (100, 30));
    assert_eq!(disconnected.durable_size(), (100, 30));
    assert_eq!(disconnected.box_size(), (100, 30));

    // Case A: returns to Live still as Own -> re-emits ResizeTerminal(120, 40) cleanly!
    h.wall.drain_effects();
    assert!(h.wall.terminal_conn_state(
        tid,
        PanelConnState::Live {
            instance: "inst-2".into(),
            generation: 2,
        }
    ));
    let effs = h.wall.drain_effects();
    assert!(
        effs.iter().any(|e| matches!(
            e,
            WallEffect::ResizeTerminal {
                id,
                cols: 120,
                rows: 40,
                ..
            } if id == tid
        )),
        "returning to Live as Own must re-send deferred mid-disconnect resize: {effs:?}"
    );
    h.wall.terminal_resized(tid, 120, 40);
    assert_eq!(h.wall.model().terminal(tid).unwrap().pty_size(), (120, 40));

    // Case B: another resize 120x40 -> 150x50 drops, then peer preempts role -> Attach before Live:
    // deferred resize is cleared and panel stays cleanly at 120x40 with fit_ratio=1.0 (zero drift).
    let r2 = h.wall.run("terminal.resize t1 150 50");
    assert!(!r2.is_err(), "{}", r2.text);
    h.wall.drain_effects();
    assert!(h.wall.terminal_conn_state(
        tid,
        PanelConnState::Reconnecting {
            reason: ReconnectReason::TermdRestart,
            host: None,
        }
    ));
    assert!(h.wall.terminal_role(tid, Role::Attach));
    h.wall.drain_effects();
    assert!(h.wall.terminal_conn_state(
        tid,
        PanelConnState::Live {
            instance: "inst-3".into(),
            generation: 3,
        }
    ));
    let effs2 = h.wall.drain_effects();
    assert!(
        !effs2
            .iter()
            .any(|e| matches!(e, WallEffect::ResizeTerminal { .. })),
        "demoted Attach panel must not replay deferred resize: {effs2:?}"
    );
    let final_entry = h.wall.model().terminal(tid).unwrap();
    assert_eq!(final_entry.pty_size(), (120, 40));
    assert_eq!(final_entry.durable_size(), (120, 40));
    assert!((final_entry.fit_ratio() - 1.0).abs() < 1e-9);
}

#[test]
fn watch_role_blocks_pty_input_allows_scroll_and_repaint_and_resumes_on_attach() {
    use wall_core::conn::Role;
    use wall_core::input::{KeyEvent, Mods};
    use wall_core::model::WallEffect;
    use wall_core::wall::screen_lookup;

    let mut h = Harness::new();
    let tid = h.spawn();
    h.wall.drain_effects();
    let empty_screens = screen_lookup(|_| None);

    // Transition live Own -> Watch: typing, paste chord, paste/drop delivery, and take/resize
    // must emit ZERO PTY input effects, while scrollback view and refresh/repaint still work.
    assert!(h.wall.terminal_role(&tid, Role::Watch));
    h.wall.drain_effects();

    let key_a = KeyEvent {
        code: "KeyA".into(),
        key: "a".into(),
        text: Some("a".into()),
        mods: Mods::default(),
        repeat: false,
        pressed: true,
    };
    let _ = h.wall.key(&key_a, &empty_screens);
    let paste_chord = KeyEvent {
        code: "KeyV".into(),
        key: "v".into(),
        text: None,
        mods: Mods {
            meta: true,
            ..Mods::default()
        },
        repeat: false,
        pressed: true,
    };
    let _ = h.wall.key(&paste_chord, &empty_screens);
    h.wall.paste("blocked-paste");
    h.wall.deliver_clipboard(&tid, "blocked-drop");
    let effs_blocked = h.wall.drain_effects();
    assert!(
        !effs_blocked.iter().any(|e| matches!(
            e,
            WallEffect::SendKey { .. }
                | WallEffect::PasteTerminal { .. }
                | WallEffect::ReadClipboard { .. }
                | WallEffect::SendMouse { .. }
        )),
        "live Watch panel must block all interactive PTY input: {effs_blocked:?}"
    );
    assert!(h.wall.run(format!("terminal.take {tid}")).is_err());

    // Scrollback `view` and `repaint` MUST still work on live Watch.
    assert!(!h.wall.run(format!("terminal.scroll {tid} 5")).is_err());
    assert!(!h.wall.run(format!("terminal.scroll {tid} live")).is_err());
    assert!(!h.wall.run(format!("terminal.refresh {tid}")).is_err());
    let effs_ro = h.wall.drain_effects();
    assert!(effs_ro
        .iter()
        .any(|e| matches!(e, WallEffect::ScrollTerminal { id, .. } if id == &tid)));
    assert!(effs_ro
        .iter()
        .any(|e| matches!(e, WallEffect::ScrollTerminalLive { id } if id == &tid)));
    assert!(effs_ro
        .iter()
        .any(|e| matches!(e, WallEffect::RefreshTerminal { id } if id == &tid)));

    // Program mouse tracking and alt-screen wheel scrolling are also suppressed while Watch:
    // left-click/drag does not emit `SendMouse` (text selection still works), right-click opens
    // the wall context menu rather than yielding to the read-only program, and non-zero
    // `terminal.scroll` on the alt-screen emits ZERO `WallEffect::ScrollTerminal` (while
    // `terminal.scroll live` still works).
    let mouse_alt_modes = term_cells::Modes {
        mouse: term_cells::MouseTracking::Normal,
        alt_screen: true,
        ..term_cells::Modes::default()
    };
    h.wall.terminal_modes(&tid, mouse_alt_modes);
    h.wall.drain_effects();
    let alt_scroll_reply = h.wall.run(format!("terminal.scroll {tid} -3"));
    assert!(!alt_scroll_reply.is_err());
    assert!(
        !h.wall
            .drain_effects()
            .iter()
            .any(|e| matches!(e, WallEffect::ScrollTerminal { .. })),
        "alt-screen Watch terminal must not emit WallEffect::ScrollTerminal"
    );
    assert!(!h.wall.run(format!("terminal.scroll {tid} live")).is_err());
    assert!(h
        .wall
        .drain_effects()
        .iter()
        .any(|e| matches!(e, WallEffect::ScrollTerminalLive { id } if id == &tid)));

    let rect = h.wall.model().terminal_rect(&tid).expect("t1 rect");
    let body_center = h.screen_pt(Point::new(
        (rect.min_x + rect.max_x) * 0.5,
        (rect.min_y + rect.max_y) * 0.5,
    ));
    h.wall.pointer_down(
        &PointerEvent {
            pointer_id: 1,
            x: body_center.x,
            y: body_center.y,
            button: Some(Button::Left),
            buttons: Buttons::LEFT,
            mods: MODS_NONE,
            time_ms: h.now_ms,
        },
        &empty_screens,
    );
    h.wall.pointer_up(
        &PointerEvent {
            pointer_id: 1,
            x: body_center.x,
            y: body_center.y,
            button: Some(Button::Left),
            buttons: Buttons::NONE,
            mods: MODS_NONE,
            time_ms: h.now_ms + 10.0,
        },
        &empty_screens,
    );
    let effs_mouse = h.wall.drain_effects();
    assert!(
        !effs_mouse
            .iter()
            .any(|e| matches!(e, WallEffect::SendMouse { .. })),
        "live Watch panel must not send program mouse events: {effs_mouse:?}"
    );
    let ctx_watch = h.wall.context_menu(body_center.x, body_center.y, MODS_NONE);
    assert_eq!(
        ctx_watch.verdict,
        wall_core::menu::Verdict::Ours,
        "right-click on Watch terminal with mouse tracking should still open wall context menu"
    );
    assert!(
        h.wall.model().menu().is_some(),
        "context menu should open on Watch terminal body"
    );
    let _ = h.wall.key(
        &KeyEvent {
            code: "Escape".into(),
            key: "Escape".into(),
            text: None,
            mods: Mods::default(),
            repeat: false,
            pressed: true,
        },
        &empty_screens,
    );
    assert!(h.wall.model().menu().is_none());

    // Transition Watch -> Attach (input returns): key, paste, alt-screen scroll, and mouse
    // reporting all flow again.
    assert!(h.wall.terminal_role(&tid, Role::Attach));
    h.wall.drain_effects();
    let _ = h.wall.key(&key_a, &empty_screens);
    h.wall.paste("resumed-paste");
    assert!(!h.wall.run(format!("terminal.scroll {tid} -3")).is_err());
    h.wall.pointer_down(
        &PointerEvent {
            pointer_id: 1,
            x: body_center.x,
            y: body_center.y,
            button: Some(Button::Left),
            buttons: Buttons::LEFT,
            mods: MODS_NONE,
            time_ms: h.now_ms + 20.0,
        },
        &empty_screens,
    );
    let effs_resumed = h.wall.drain_effects();
    assert!(effs_resumed
        .iter()
        .any(|e| matches!(e, WallEffect::SendKey { id, .. } if id == &tid)));
    assert!(effs_resumed.iter().any(
        |e| matches!(e, WallEffect::PasteTerminal { id, text } if id == &tid && text == "resumed-paste")
    ));
    assert!(effs_resumed
        .iter()
        .any(|e| matches!(e, WallEffect::ScrollTerminal { id, lines: -3, .. } if id == &tid)));
    assert!(effs_resumed
        .iter()
        .any(|e| matches!(e, WallEffect::SendMouse { id, .. } if id == &tid)));
    let ctx_attach = h.wall.context_menu(body_center.x, body_center.y, MODS_NONE);
    assert_eq!(
        ctx_attach.verdict,
        wall_core::menu::Verdict::Program,
        "right-click on focused Attach terminal with mouse tracking yields to program again"
    );

    // Own -> Watch during an in-flight user resize clears any pending rollback record so a later
    // Watch -> Attach + resize rejection never surfaces a stale confirm card.
    assert!(h.wall.terminal_role(&tid, Role::Own));
    h.wall.drain_effects();
    assert!(!h.wall.run(format!("terminal.resize {tid} 120 35")).is_err());
    assert!(h.wall.terminal_role(&tid, Role::Watch));
    assert!(h.wall.terminal_role(&tid, Role::Attach));
    h.wall.terminal_owner(
        &tid,
        Some(wall_core::conn::OwnerInfo {
            conn: 2,
            client: "handset".into(),
            transient: false,
        }),
    );
    h.wall
        .terminal_resize_rejected(&tid, wall_core::conn::ResizeRejectReason::NotOwner);
    assert!(
        h.wall.model().pending_resize_confirm().is_none(),
        "in-flight resize before Own -> Watch must not leave stale demoted_user_resize for a later Attach"
    );
}

// ── Bug 1 & Bug 2 regression tests (2026-12-08) ─────────────────────────────

#[test]
fn tile_group_resizes_on_every_add_path_and_restores_on_remove() {
    let mut h = Harness::new();
    h.run_ok("wall.snap off");
    let t1 = h.spawn();
    let t2 = h.spawn();
    let t3 = h.spawn();
    let t4 = h.spawn();
    let t5 = h.spawn();
    let t6 = h.spawn();

    // 1. 2-terminal Tile group: adding t3 via `wall.group.add` adds a 2nd row and grows height
    //    proportionally without crushing t1/t2's row count; adding t4 fills row 2 without extra
    //    growth; removing t3 & t4 shrinks back to exact 1-row height.
    h.run_ok(&format!("wall.group {t1} {t2}"));
    let g1 = h.wall.groups().group_of(&t1).expect("g1");
    let frame_of = |h: &mut Harness, gid: &str| {
        h.frame()
            .groups
            .iter()
            .find(|g| g.id == gid)
            .expect("group frame")
            .clone()
    };
    let rows_before = h.wall.terminal(&t1).unwrap().rows;
    let f_two = frame_of(&mut h, &g1).frame_rect;

    h.run_ok(&format!("wall.group.add {g1} {t3}"));
    let f_three = frame_of(&mut h, &g1).frame_rect;
    assert!(
        f_three.height() > f_two.height() * 1.5,
        "adding 3rd terminal to 2-col tile must grow group height: {f_two:?} -> {f_three:?}"
    );
    assert_eq!(
        h.wall.terminal(&t1).unwrap().rows,
        rows_before,
        "existing member rows must not be crushed when a new row is added"
    );
    assert_eq!(h.wall.terminal(&t3).unwrap().rows, rows_before);

    // 2. Ctrl+Alt drag (`move_into_group`): adds t4 into g1, keeps it inside frame_rect, AND
    //    raises its Z above g1's backdrop (`apply_z_order`).
    h.run_ok(&format!("wall.group.frame {g1}"));
    h.settle();
    h.wall.pinch(640.0, 400.0, 1.4);
    h.settle();
    let g1_center = rect_center(frame_of(&mut h, &g1).frame_rect);
    drag_title_bar_mods(&mut h, &t4, g1_center, MODS_NEST);
    assert_eq!(h.wall.groups().group_of(&t4).as_deref(), Some(g1.as_str()));
    let g1_four = frame_of(&mut h, &g1);
    let r4 = h.wall.terminal_rect(&t4).unwrap();
    assert!(
        g1_four.frame_rect.contains(Point::new(r4.min_x, r4.max_y))
            && g1_four.frame_rect.contains(Point::new(r4.max_x, r4.min_y)),
        "dragged-in t4 {r4:?} must lie inside g1 frame {:?}",
        g1_four.frame_rect
    );
    assert!(
        h.wall.terminal(&t4).unwrap().z > g1_four.z,
        "move_into_group must run apply_z_order so t4 renders above group backdrop"
    );
    assert_eq!(h.wall.terminal(&t4).unwrap().rows, rows_before);

    // Removing t3 & t4 shrinks g1 cleanly back to 1-row height.
    h.run_ok(&format!("wall.group.remove {t3} {t4}"));
    let f_back = frame_of(&mut h, &g1).frame_rect;
    assert!(
        (f_back.height() - f_two.height()).abs() < 1e-6,
        "removing row-2 members must restore 1-row height: {f_two:?} vs {f_back:?}"
    );

    // 3. 1-terminal Tile group: adding t6 grows height to 2 rows instead of crushing both.
    h.run_ok(&format!("wall.group {t5}"));
    let g2 = h.wall.groups().group_of(&t5).expect("g2");
    let f_one = frame_of(&mut h, &g2).frame_rect;
    let rows_t5 = h.wall.terminal(&t5).unwrap().rows;
    h.run_ok(&format!("wall.group.add {g2} {t6}"));
    let f_one_plus = frame_of(&mut h, &g2).frame_rect;
    assert!(
        f_one_plus.height() > f_one.height() * 1.5,
        "adding 2nd terminal to 1-term tile must grow height: {f_one:?} -> {f_one_plus:?}"
    );
    assert_eq!(h.wall.terminal(&t5).unwrap().rows, rows_t5);
    assert_eq!(h.wall.terminal(&t6).unwrap().rows, rows_t5);
}

#[test]
fn non_owner_attach_agents_in_team_group_resize_group_and_fit_without_overlap_or_take() {
    use wall_core::conn::Role;

    let mut h = Harness::new();
    assert!(h.wall.config().agent_teams);
    let fleet = [("lead", ""), ("w1", "lead"), ("w2", "lead"), ("w3", "lead")];
    h.wall.set_bus_snapshot(Some(team_fleet(&fleet)), "");
    h.pump();

    let appear_attach = |h: &mut Harness, name: &str| {
        let id = format!("gx-{name}");
        h.screens.insert(id.clone(), Screen::new(80, 24));
        h.wall
            .terminal_appeared(TerminalAppeared::new(&id, 80, 24).with_role(Role::Attach));
        h.wall.drain_effects();
        id
    };

    let lead = appear_attach(&mut h, "lead");
    let w1 = appear_attach(&mut h, "w1");
    let gid = team_group(&h, "lead").expect("lead team group formed");
    let f2 = h
        .frame()
        .groups
        .into_iter()
        .find(|g| g.id == gid)
        .expect("g1 frame")
        .frame_rect;

    // Adding 3rd and 4th Attach agents must grow g1 to 2 rows, never overlap members, never
    // overflow g1's frame_rect, and never mutate PTY cols/rows or emit Resize/Take effects.
    let w2 = appear_attach(&mut h, "w2");
    let w3 = appear_attach(&mut h, "w3");
    let effs = h.wall.drain_effects();
    assert!(
        !effs.iter().any(|e| matches!(
            e,
            WallEffect::ResizeTerminal { .. } | WallEffect::TakeTerminal { .. }
        )),
        "passive team layout must never emit ResizeTerminal/TakeTerminal for Attach agents: {effs:?}"
    );

    let f4 = h
        .frame()
        .groups
        .into_iter()
        .find(|g| g.id == gid)
        .expect("g1 frame after 4 agents")
        .frame_rect;
    assert!(
        f4.height() > f2.height() * 1.5,
        "team tile group must grow for 2nd row of Attach agents: {f2:?} -> {f4:?}"
    );

    let ids = [&lead, &w1, &w2, &w3];
    let rects: Vec<Rect> = ids
        .iter()
        .map(|id| h.wall.terminal_rect(id).unwrap())
        .collect();
    for (id, r) in ids.iter().zip(&rects) {
        let entry = h.wall.model().terminal(id).unwrap();
        assert_eq!(entry.pty_size(), (80, 24), "{id} live PTY size untouched");
        assert!(
            f4.contains(Point::new(r.min_x, r.max_y)) && f4.contains(Point::new(r.max_x, r.min_y)),
            "{id} rect {r:?} must lie strictly inside group frame {f4:?}"
        );
    }
    for i in 0..rects.len() {
        for j in (i + 1)..rects.len() {
            assert!(
                !rects_overlap(rects[i], rects[j]),
                "Attach team members {} ({:?}) and {} ({:?}) must not overlap",
                ids[i],
                rects[i],
                ids[j],
                rects[j]
            );
        }
    }

    // Adding an Attach panel into a smaller Split pane fits its visual box (`fit_ratio < 1.0`)
    // without touching PTY size or emitting Resize/Take, and removing it restores its durable box.
    let own = h.spawn();
    let att = "gx-split-attach";
    h.screens.insert(att.to_owned(), Screen::new(100, 30));
    h.wall
        .terminal_appeared(TerminalAppeared::new(att, 100, 30).with_role(Role::Attach));
    h.wall.drain_effects();
    h.run_ok(&format!("wall.group {own}"));
    let sgid = h.wall.groups().group_of(&own).expect("split seed");
    h.run_ok(&format!("wall.group.layout {sgid} split"));
    h.wall.drain_effects();
    h.run_ok(&format!("wall.group.add {sgid} {att}"));
    let split_effs = h.wall.drain_effects();
    assert!(
        !split_effs.iter().any(|e| matches!(
            e,
            WallEffect::ResizeTerminal { id, .. } | WallEffect::TakeTerminal { id, .. } if id == att
        )),
        "adding Attach panel to split must never emit Resize/Take: {split_effs:?}"
    );
    let att_entry = h.wall.model().terminal(att).unwrap();
    assert_eq!(att_entry.pty_size(), (100, 30));
    assert_eq!(att_entry.durable_size(), (100, 30));
    assert!(
        att_entry.box_size().0 < 100 && att_entry.fit_ratio() < 1.0,
        "Attach panel in split half must fit its visual box via fit_ratio: box={:?} fit={}",
        att_entry.box_size(),
        att_entry.fit_ratio()
    );
    let r_own = h.wall.terminal_rect(&own).unwrap();
    let r_att = h.wall.terminal_rect(att).unwrap();
    assert!(
        !rects_overlap(r_own, r_att),
        "split panes {r_own:?} and {r_att:?} must not overlap"
    );

    // Leaving the split group restores the non-owner panel's visual box back to durable (100, 30).
    h.run_ok(&format!("wall.group.remove {att}"));
    let att_after = h.wall.model().terminal(att).unwrap();
    assert_eq!(att_after.box_size(), (100, 30));
    assert_eq!(att_after.fit_ratio(), 1.0);
}

#[test]
fn boot_restore_adopted_tile_group_keeps_rect_until_all_siblings_adopt() {
    let storage = SharedStorage::default();
    let (gid, saved_frame, saved_size) = {
        let mut h1 = Harness::with_storage(storage.clone(), "boot-tile", WallOptions::default());
        h1.run_ok("wall.snap off");
        let t1 = h1.spawn();
        let t2 = h1.spawn();
        let t3 = h1.spawn();
        h1.run_ok(&format!("wall.group {t1} {t2} {t3}"));
        let gid = h1.wall.groups().group_of(&t1).expect("gid");
        let f = h1
            .frame()
            .groups
            .into_iter()
            .find(|g| g.id == gid)
            .expect("saved group frame")
            .frame_rect;
        let sz = (
            h1.wall.terminal(&t1).unwrap().cols,
            h1.wall.terminal(&t1).unwrap().rows,
        );
        (gid, f, sz)
    };

    let mut h2 = Harness::with_storage(storage.clone(), "boot-tile", WallOptions::default());
    h2.wall.set_live_terminals(&["t1", "t2", "t3"]);
    h2.wall.drain_effects();

    // Adopt t1 alone: siblings t2 and t3 are still adopting, so g1 must NOT shrink to 1 row
    // or spuriously resize t1 to fill the entire group.
    h2.wall
        .terminal_appeared(TerminalAppeared::adopted("t1", saved_size.0, saved_size.1));
    let effs_partial = h2.wall.drain_effects();
    assert!(
        !effs_partial
            .iter()
            .any(|e| matches!(e, WallEffect::ResizeTerminal { id, .. } if id == "t1")),
        "partial boot adopt must not spuriously resize t1 before siblings arrive: {effs_partial:?}"
    );
    let f_partial = h2
        .frame()
        .groups
        .into_iter()
        .find(|g| g.id == gid)
        .expect("partial frame")
        .frame_rect;
    assert!(
        (f_partial.height() - saved_frame.height()).abs() < 1e-6,
        "partial boot adopt must preserve saved 2-row height: {saved_frame:?} vs {f_partial:?}"
    );

    // Adopt remaining siblings t2 and t3 -> full relayout runs once cleanly.
    h2.wall
        .terminal_appeared(TerminalAppeared::adopted("t2", saved_size.0, saved_size.1));
    h2.wall
        .terminal_appeared(TerminalAppeared::adopted("t3", saved_size.0, saved_size.1));
    h2.pump();
    let f_done = h2
        .frame()
        .groups
        .into_iter()
        .find(|g| g.id == gid)
        .expect("restored frame")
        .frame_rect;
    assert!(
        (f_done.height() - saved_frame.height()).abs() < 1e-6
            && (f_done.width() - saved_frame.width()).abs() < 1e-6,
        "restored tile frame {f_done:?} must match saved {saved_frame:?}"
    );
    for id in ["t1", "t2", "t3"] {
        let r = h2.wall.terminal_rect(id).unwrap();
        assert!(
            f_done.contains(Point::new(r.min_x, r.max_y))
                && f_done.contains(Point::new(r.max_x, r.min_y)),
            "restored {id} {r:?} must lie inside {f_done:?}"
        );
    }

    // Now reboot with the entire bottom row (`t3`) dead: `set_live_terminals(&["t1", "t2"])`
    // must reconcile the pruned tile's height from 2 rows down to 1 row so `t1` and `t2` keep
    // their original row height instead of stretching to 2x height.
    let mut h3 = Harness::with_storage(storage, "boot-tile", WallOptions::default());
    h3.wall.set_live_terminals(&["t1", "t2"]);
    h3.wall.drain_effects();
    h3.wall
        .terminal_appeared(TerminalAppeared::adopted("t1", saved_size.0, saved_size.1));
    h3.wall
        .terminal_appeared(TerminalAppeared::adopted("t2", saved_size.0, saved_size.1));
    h3.pump();
    let f_pruned = h3
        .frame()
        .groups
        .into_iter()
        .find(|g| g.id == gid)
        .expect("pruned frame")
        .frame_rect;
    assert!(
        f_pruned.height() < saved_frame.height() * 0.75,
        "rebooting with bottom row dead must shrink tile height to 1 row: saved={saved_frame:?} pruned={f_pruned:?}"
    );
    assert_eq!(
        h3.wall.terminal("t1").unwrap().rows,
        saved_size.1,
        "surviving t1 must keep original row height rather than stretching to 2x"
    );
}

#[test]
fn font_geometry_change_relays_out_tile_and_nested_groups_through_groups_owner() {
    use wall_core::conn::Role;

    let mut h = Harness::new();
    h.run_ok("wall.snap off");
    let t1 = h.spawn();
    let t2 = h.spawn();
    let t3 = h.spawn();
    let att = "gx-font-attach";
    h.screens.insert(att.to_owned(), Screen::new(80, 24));
    h.wall
        .terminal_appeared(TerminalAppeared::new(att, 80, 24).with_role(Role::Attach));
    h.wall.drain_effects();
    h.run_ok(&format!("wall.group {t1} {t2}"));
    let gid = h.wall.groups().group_of(&t1).expect("outer gid");
    h.run_ok(&format!("wall.group {t3} {att}"));
    let child_gid = h.wall.groups().group_of(&t3).expect("child gid");
    h.run_ok(&format!("wall.group.nest {child_gid} {gid}"));
    assert_eq!(h.wall.groups().parent_of(&child_gid), Some(gid.as_str()));
    h.wall.drain_effects();

    // Grow font cell stride by 1.4x: `Wall::set_geometry_preserving_panels` must lay out BOTH
    // the outer tile group and the nested child group through `Groups` (never legacy `WallModel`),
    // keeping every member inside its group frame and never emitting `ResizeTerminal` for `att`.
    let mut larger = h.wall.model().geometry();
    larger.stride = Point::new(larger.stride.x * 1.4, larger.stride.y * 1.4);
    h.wall.set_geometry_preserving_panels(larger);
    let effs = h.wall.drain_effects();
    assert!(
        !effs
            .iter()
            .any(|e| matches!(e, WallEffect::ResizeTerminal { id, .. } if id == att)),
        "font change must never emit ResizeTerminal for Attach member in nested tile: {effs:?}"
    );
    assert_eq!(h.wall.model().terminal(att).unwrap().pty_size(), (80, 24));

    let frames = h.frame().groups;
    let f_outer = frames
        .iter()
        .find(|g| g.id == gid)
        .expect("outer tile frame")
        .frame_rect;
    let f_child = frames
        .iter()
        .find(|g| g.id == child_gid)
        .expect("nested child frame")
        .frame_rect;
    assert!(
        f_outer.contains(Point::new(f_child.min_x, f_child.max_y))
            && f_outer.contains(Point::new(f_child.max_x, f_child.min_y)),
        "nested child frame {f_child:?} must remain inside outer frame {f_outer:?}"
    );
    for id in [&t1, &t2] {
        let r = h.wall.terminal_rect(id).unwrap();
        assert!(
            f_outer.contains(Point::new(r.min_x, r.max_y))
                && f_outer.contains(Point::new(r.max_x, r.min_y)),
            "after font change, outer tile member {id} {r:?} must remain inside {f_outer:?}"
        );
    }
    for id in [&t3, &att.to_owned()] {
        let r = h.wall.terminal_rect(id).unwrap();
        assert!(
            f_child.contains(Point::new(r.min_x, r.max_y))
                && f_child.contains(Point::new(r.max_x, r.min_y)),
            "after font change, nested tile member {id} {r:?} must remain inside {f_child:?}"
        );
    }
    assert!(
        !rects_overlap(
            h.wall.terminal_rect(&t1).unwrap(),
            h.wall.terminal_rect(&t2).unwrap()
        ),
        "outer t1 and t2 must not overlap after font geometry change"
    );
    assert!(
        !rects_overlap(
            h.wall.terminal_rect(&t3).unwrap(),
            h.wall.terminal_rect(att).unwrap()
        ),
        "nested t3 and att must not overlap after font geometry change"
    );
}

#[test]
fn group_header_drag_and_frame_resize_snap_drawn_frame_rect_to_grid() {
    let mut h = Harness::new();
    h.run_ok("wall.snap on");
    let t1 = h.spawn();
    let t2 = h.spawn();
    h.run_ok(&format!("wall.group {t1} {t2}"));
    let g1 = h.wall.groups().group_of(&t1).expect("g1");
    h.run_ok(&format!("wall.group.frame {g1}"));
    h.settle();

    let zoom = h.wall.model().camera().zoom();
    let grid = GridSpec::new(
        h.wall.config().grid_minor,
        h.wall.config().grid_major_every as u32,
        h.wall.config().grid_min_px,
    );
    let step = snap_step(grid, zoom);
    assert!(step > 0.0);

    // 1. Header drag with snap on must land the group's drawn `frame_rect` top-left 1:1 on grid.
    let gf0 = h
        .frame()
        .groups
        .into_iter()
        .find(|g| g.id == g1)
        .expect("g1");
    let grab = rect_center(gf0.header_rect);
    h.drag_world(
        grab,
        Point::new(grab.x + step * 1.37, grab.y - step * 0.63),
        MODS_NONE,
    );
    let gf1 = h
        .frame()
        .groups
        .into_iter()
        .find(|g| g.id == g1)
        .expect("g1 after drag")
        .frame_rect;
    assert!(
        (gf1.min_x - snap_to(gf1.min_x, step)).abs() < 1e-6,
        "snapped group frame_rect.min_x={} must lie on grid step={step}",
        gf1.min_x
    );
    assert!(
        (gf1.max_y - snap_to(gf1.max_y, step)).abs() < 1e-6,
        "snapped group frame_rect.max_y={} must lie on grid step={step}",
        gf1.max_y
    );

    // 2. Outer frame corner resize (`SplitResize`) with snap on must land EVERY dragged edge of
    //    the drawn `frame_rect` 1:1 on grid lines (not offset by `group_pad`).
    h.run_ok(&format!("wall.group.frame {g1}"));
    h.settle();
    let zoom2 = h.wall.model().camera().zoom();
    let step2 = snap_step(grid, zoom2);
    let gf2 = h
        .frame()
        .groups
        .into_iter()
        .find(|g| g.id == g1)
        .expect("g1 before resize")
        .frame_rect;
    let br = Point::new(gf2.max_x - 0.5, gf2.min_y + 0.5);
    h.drag_world(
        br,
        Point::new(br.x + step2 * 2.31, br.y - step2 * 1.73),
        MODS_NONE,
    );
    let gf3 = h
        .frame()
        .groups
        .into_iter()
        .find(|g| g.id == g1)
        .expect("g1 after BR resize")
        .frame_rect;
    assert!(
        (gf3.max_x - snap_to(gf3.max_x, step2)).abs() < 1e-6,
        "resized group frame_rect.max_x={} must lie on grid step={step2}",
        gf3.max_x
    );
    assert!(
        (gf3.min_y - snap_to(gf3.min_y, step2)).abs() < 1e-6,
        "resized group frame_rect.min_y={} must lie on grid step={step2}",
        gf3.min_y
    );

    // Top-left corner resize too!
    let tl = Point::new(gf3.min_x + 0.5, gf3.max_y - 0.5);
    h.drag_world(
        tl,
        Point::new(tl.x - step2 * 1.41, tl.y + step2 * 1.29),
        MODS_NONE,
    );
    let gf4 = h
        .frame()
        .groups
        .into_iter()
        .find(|g| g.id == g1)
        .expect("g1 after TL resize")
        .frame_rect;
    assert!(
        (gf4.min_x - snap_to(gf4.min_x, step2)).abs() < 1e-6,
        "resized group frame_rect.min_x={} must lie on grid step={step2}",
        gf4.min_x
    );
    assert!(
        (gf4.max_y - snap_to(gf4.max_y, step2)).abs() < 1e-6,
        "resized group frame_rect.max_y={} must lie on grid step={step2}",
        gf4.max_y
    );

    // 3. Container-only group (no direct terminals, holds only a nested group) also snaps its
    //    drawn `frame_rect` top-left onto the grid when dragged by its header.
    let t3 = h.spawn();
    h.run_ok(&format!("wall.group {t3}"));
    let g_child = h.wall.groups().group_of(&t3).expect("g_child");
    h.run_ok(&format!("wall.group.nest {g_child} {g1}"));
    h.run_ok(&format!("wall.group.remove {t1} {t2}"));
    assert!(h.wall.groups().group(&g1).unwrap().members.is_empty());
    h.run_ok(&format!("wall.group.frame {g1}"));
    h.settle();
    let step3 = snap_step(grid, h.wall.model().camera().zoom());
    let gc0 = h
        .frame()
        .groups
        .into_iter()
        .find(|g| g.id == g1)
        .expect("container g1");
    let cgrab = rect_center(gc0.header_rect);
    h.drag_world(
        cgrab,
        Point::new(cgrab.x + step3 * 1.23, cgrab.y - step3 * 0.77),
        MODS_NONE,
    );
    let gc1 = h
        .frame()
        .groups
        .into_iter()
        .find(|g| g.id == g1)
        .expect("container g1 after drag")
        .frame_rect;
    assert!(
        (gc1.min_x - snap_to(gc1.min_x, step3)).abs() < 1e-6
            && (gc1.max_y - snap_to(gc1.max_y, step3)).abs() < 1e-6,
        "container-only group frame_rect ({}, {}) must snap to grid step={step3}",
        gc1.min_x,
        gc1.max_y
    );
}

#[test]
fn exiting_fullscreen_keeps_grouped_non_owner_fitted_and_restores_standalone_non_owner() {
    use wall_core::conn::Role;

    let mut h = Harness::new();
    h.run_ok("wall.snap off");
    let own = h.spawn();
    let att = "gx-fs-attach";
    h.screens.insert(att.to_owned(), Screen::new(100, 30));
    h.wall
        .terminal_appeared(TerminalAppeared::new(att, 100, 30).with_role(Role::Attach));
    h.wall.drain_effects();

    h.run_ok(&format!("wall.group {own}"));
    let sgid = h.wall.groups().group_of(&own).expect("split seed");
    h.run_ok(&format!("wall.group.layout {sgid} split"));
    h.run_ok(&format!("wall.group.add {sgid} {att}"));
    h.wall.drain_effects();

    let fitted_before = h.wall.model().terminal(att).unwrap().box_size();
    assert!(fitted_before.0 < 100);

    // Enter fullscreen on the split group AND on the pane alone, then exit fullscreen:
    // `restore_box_to_durable` must run BEFORE `Groups::relayout` so `att` stays fitted in its pane.
    for cmd in [
        format!("wall.fullscreen on {sgid}"),
        format!("wall.fullscreen.pane on {att}"),
    ] {
        h.run_ok(&cmd);
        assert!(h.wall.fullscreen().active(), "{cmd} must enter fullscreen");
        h.wall.drain_effects();
        h.run_ok("wall.fullscreen off");
        assert!(!h.wall.fullscreen().active(), "must exit fullscreen");
        let exit_effs = h.wall.drain_effects();
        assert!(
            !exit_effs.iter().any(|e| matches!(
                e,
                WallEffect::ResizeTerminal { id, .. } | WallEffect::TakeTerminal { id, .. } if id == att
            )),
            "exiting fullscreen ({cmd}) must never emit Resize/Take for Attach panel: {exit_effs:?}"
        );
        let after = h.wall.model().terminal(att).unwrap();
        assert_eq!(after.pty_size(), (100, 30));
        assert_eq!(
            after.box_size(),
            fitted_before,
            "grouped Attach panel must stay fitted inside its split pane after exiting {cmd}"
        );
        assert!(after.fit_ratio() < 1.0);
        let r_own = h.wall.terminal_rect(&own).unwrap();
        let r_att = h.wall.terminal_rect(att).unwrap();
        assert!(
            !rects_overlap(r_own, r_att),
            "split panes {r_own:?} and {r_att:?} must not overlap after exiting {cmd}"
        );
    }

    // Standalone Attach panel entering & exiting fullscreen restores its durable 100x30 box.
    let solo = "gx-fs-solo";
    h.screens.insert(solo.to_owned(), Screen::new(100, 30));
    h.wall
        .terminal_appeared(TerminalAppeared::new(solo, 100, 30).with_role(Role::Attach));
    h.run_ok(&format!("wall.fullscreen on {solo}"));
    assert!(h.wall.fullscreen().active());
    h.run_ok("wall.fullscreen off");
    assert!(!h.wall.fullscreen().active());
    let solo_after = h.wall.model().terminal(solo).unwrap();
    assert_eq!(solo_after.box_size(), (100, 30));
    assert_eq!(solo_after.fit_ratio(), 1.0);
}

#[test]
fn non_owner_box_restores_on_freeform_switch_and_group_transfer() {
    use wall_core::conn::Role;

    let mut h = Harness::new();
    h.run_ok("wall.snap off");
    let own = h.spawn();
    let t_free = h.spawn();
    let t_new = h.spawn();
    let att = "gx-transfer-attach";
    h.screens.insert(att.to_owned(), Screen::new(100, 30));
    h.wall
        .terminal_appeared(TerminalAppeared::new(att, 100, 30).with_role(Role::Attach));
    h.wall.drain_effects();
    let durable_w = h.wall.terminal_rect(att).unwrap().width();

    // (a) Switching a Split group to Freeform restores non-owner boxes to durable.
    h.run_ok(&format!("wall.group {own}"));
    let g1 = h.wall.groups().group_of(&own).expect("g1");
    h.run_ok(&format!("wall.group.layout {g1} split"));
    h.run_ok(&format!("wall.group.add {g1} {att}"));
    assert!(h.wall.model().terminal(att).unwrap().box_size().0 < 100);
    h.run_ok(&format!("wall.group.layout {g1} freeform"));
    let att_ff = h.wall.model().terminal(att).unwrap();
    assert_eq!(
        att_ff.box_size(),
        (100, 30),
        "switching group to Freeform must restore non-owner box to durable"
    );
    assert_eq!(att_ff.fit_ratio(), 1.0);

    // (b) Moving a fitted non-owner out of a Split group into a Freeform group restores its box.
    h.run_ok(&format!("wall.ungroup {g1}"));
    h.run_ok(&format!("wall.group {own}"));
    let g_small = h.wall.groups().group_of(&own).expect("g_small");
    h.run_ok(&format!("wall.group.layout {g_small} split"));
    h.run_ok(&format!("wall.group.add {g_small} {att}"));
    assert!(h.wall.model().terminal(att).unwrap().box_size().0 < 100);
    h.run_ok(&format!("wall.group {t_free}"));
    let g_free = h.wall.groups().group_of(&t_free).expect("g_free");
    h.run_ok(&format!("wall.group.layout {g_free} freeform"));
    h.run_ok(&format!("wall.group.add {g_free} {att}"));
    let att_moved = h.wall.model().terminal(att).unwrap();
    assert_eq!(
        att_moved.box_size(),
        (100, 30),
        "moving non-owner from Split into Freeform group must restore durable box"
    );
    assert_eq!(att_moved.fit_ratio(), 1.0);

    // (c) Creating a brand-new Tile group taking a fitted non-owner from a Split group must
    //     measure it at its durable 100x30 footprint (not its squeezed 48x30 split pane).
    h.run_ok(&format!("wall.group.add {g_small} {att}"));
    assert!(h.wall.model().terminal(att).unwrap().box_size().0 < 100);
    h.run_ok(&format!("wall.group {att} {t_new}"));
    let g_new = h.wall.groups().group_of(att).expect("g_new");
    let att_new = h.wall.model().terminal(att).unwrap();
    assert_eq!(
        att_new.box_size(),
        (100, 30),
        "new Tile group taking non-owner from Split must measure durable 100x30 box"
    );
    assert_eq!(att_new.fit_ratio(), 1.0);
    let new_w = h
        .frame()
        .groups
        .into_iter()
        .find(|g| g.id == g_new)
        .expect("g_new frame")
        .frame_rect
        .width();
    assert!(
        new_w >= durable_w * 1.9,
        "new 2-col Tile group width {new_w} must fit full durable width ({durable_w} * 2)"
    );
}

#[test]
fn tile_group_grows_horizontally_for_nested_subteams_and_added_columns() {
    let mut h = Harness::new();
    h.run_ok("wall.snap off");
    h.run_ok("wall.agents.teams off");

    // (a) `form_team` with group_columns=0: `ui` + `ui-helper` form a 2-terminal sub-team, then
    //     `lead` forms a parent team with `first=[gx-lead]` and `nest=[ui_g]`. Neither `gx-lead`
    //     nor the nested sub-team `ui_g` may be crushed horizontally into 1 terminal's width.
    for name in ["lead", "ui", "ui-helper"] {
        appear_agent(&mut h, name);
    }
    let single_w = h.wall.terminal_rect("gx-lead").unwrap().width();
    let fleet = [("lead", ""), ("ui", "lead"), ("ui-helper", "ui")];
    h.wall.set_bus_snapshot(Some(team_fleet(&fleet)), "");
    h.pump();
    h.run_ok("wall.agents.teams on");

    let lead_g = team_group(&h, "lead").expect("lead team");
    let ui_g = team_group(&h, "ui").expect("ui sub-team");
    assert_eq!(h.wall.groups().parent_of(&ui_g), Some(lead_g.as_str()));
    assert_eq!(h.wall.groups().group(&lead_g).unwrap().columns, 2);
    let lead_frame = h
        .frame()
        .groups
        .into_iter()
        .find(|g| g.id == lead_g)
        .expect("lead frame")
        .frame_rect;
    assert!(
        lead_frame.width() >= single_w * 2.0,
        "lead team frame width {} must grow horizontally for lead + nested sub-team (single={single_w})",
        lead_frame.width()
    );
    assert!(
        h.wall.terminal("gx-lead").unwrap().cols >= 80,
        "gx-lead must not be crushed below 80 cols, got {}",
        h.wall.terminal("gx-lead").unwrap().cols
    );

    // (b) Explicit `groupColumns 2` on a 1-terminal tile group + adding a 2nd terminal must grow
    //     horizontally to 2 columns wide instead of crushing both terminals to half width.
    h.run_ok("wall.config groupColumns 2");
    let a = h.spawn();
    let b = h.spawn();
    let cols_a = h.wall.terminal(&a).unwrap().cols;
    h.run_ok(&format!("wall.group {a}"));
    let g_col2 = h.wall.groups().group_of(&a).expect("1-term tile");
    let w1 = h
        .frame()
        .groups
        .into_iter()
        .find(|g| g.id == g_col2)
        .expect("w1")
        .frame_rect
        .width();
    h.run_ok(&format!("wall.group.add {g_col2} {b}"));
    let w2 = h
        .frame()
        .groups
        .into_iter()
        .find(|g| g.id == g_col2)
        .expect("w2")
        .frame_rect
        .width();
    assert!(
        w2 >= w1 * 1.8,
        "adding 2nd terminal to 1-term groupColumns=2 tile must grow width: {w1} -> {w2}"
    );
    assert!(
        h.wall.terminal(&a).unwrap().cols + 2 >= cols_a
            && h.wall.terminal(&b).unwrap().cols + 2 >= cols_a,
        "neither terminal may be crushed horizontally: a={} b={} orig={cols_a}",
        h.wall.terminal(&a).unwrap().cols,
        h.wall.terminal(&b).unwrap().cols
    );
}

#[test]
fn tile_width_stays_stable_across_repeated_remove_hide_unnest_add_and_child_promotion() {
    let mut h = Harness::new();
    h.run_ok("wall.snap off");

    let width_of = |h: &mut Harness, gid: &str| {
        h.frame()
            .groups
            .into_iter()
            .find(|g| g.id == gid)
            .expect("group frame")
            .frame_rect
            .width()
    };

    // (a) Remove + re-add 5 cycles on a 2-column Tile group: width must remain stable (never 2W->4W->8W).
    let t1 = h.spawn();
    let t2 = h.spawn();
    let cols_orig = h.wall.terminal(&t1).unwrap().cols;
    h.run_ok(&format!("wall.group {t1} {t2}"));
    let g1 = h.wall.groups().group_of(&t1).expect("g1");
    let w_initial = width_of(&mut h, &g1);
    for cycle in 0..5 {
        h.run_ok(&format!("wall.group.remove {t2}"));
        h.run_ok(&format!("wall.group.add {g1} {t2}"));
        let w_now = width_of(&mut h, &g1);
        assert!(
            (w_now - w_initial).abs() < 1e-6,
            "remove+add cycle {cycle} drifted width: initial={w_initial} now={w_now}"
        );
        assert!(
            h.wall.terminal(&t1).unwrap().cols.abs_diff(cols_orig) <= 2,
            "cycle {cycle} changed t1 cols: orig={cols_orig} now={}",
            h.wall.terminal(&t1).unwrap().cols
        );
    }

    // (b) Hide + add: hiding t2 then adding t3 must keep 2-column width (never double to 4W).
    let t3 = h.spawn();
    h.run_ok(&format!("wall.hide {t2}"));
    h.run_ok(&format!("wall.group.add {g1} {t3}"));
    let w_hide_add = width_of(&mut h, &g1);
    assert!(
        (w_hide_add - w_initial).abs() < 1e-6,
        "hide+add drifted width: initial={w_initial} now={w_hide_add}"
    );
    h.run_ok(&format!("wall.show {t2}"));
    assert!(
        (width_of(&mut h, &g1) - w_initial).abs() < 1e-6,
        "showing t2 after hide+add must preserve width"
    );

    // (c) Unnest + nest 5 cycles on a 2-column Tile parent: width must remain stable.
    let p1 = h.spawn();
    let c1 = h.spawn();
    h.run_ok(&format!("wall.group {p1}"));
    let gp = h.wall.groups().group_of(&p1).expect("gp");
    h.run_ok(&format!("wall.group.columns {gp} 2"));
    h.run_ok(&format!("wall.group {c1}"));
    let gc = h.wall.groups().group_of(&c1).expect("gc");
    h.run_ok(&format!("wall.group.nest {gc} {gp}"));
    let wp_initial = width_of(&mut h, &gp);
    for cycle in 0..5 {
        h.run_ok(&format!("wall.group.unnest {gc}"));
        h.run_ok(&format!("wall.group.nest {gc} {gp}"));
        let wp_now = width_of(&mut h, &gp);
        assert!(
            (wp_now - wp_initial).abs() < 1e-6,
            "unnest+nest cycle {cycle} drifted parent width: initial={wp_initial} now={wp_now}"
        );
    }

    // (d) Moving a nested child's sole member into its 3-column parent prunes the child so the
    //     parent still has only 2 cells [q1, q2] and MUST NOT overcount to 3 columns wide.
    let q1 = h.spawn();
    let q2 = h.spawn();
    h.run_ok(&format!("wall.group {q1}"));
    let gq = h.wall.groups().group_of(&q1).expect("gq");
    h.run_ok(&format!("wall.group.columns {gq} 3"));
    h.run_ok(&format!("wall.group {q2}"));
    let gq_child = h.wall.groups().group_of(&q2).expect("gq_child");
    h.run_ok(&format!("wall.group.nest {gq_child} {gq}"));
    let wq_two_cells = width_of(&mut h, &gq);
    h.run_ok(&format!("wall.group.add {gq} {q2}"));
    assert!(
        h.wall.groups().group(&gq_child).is_none(),
        "emptied nested child must be pruned"
    );
    let wq_after = width_of(&mut h, &gq);
    assert!(
        (wq_after - wq_two_cells).abs() < 1e-6,
        "promoting nested child's last member must not overcount columns: before={wq_two_cells} after={wq_after}"
    );

    // (e) Close + add 3 cycles on a 2-column Tile group: width stays stable across `wall.close`.
    let c_a = h.spawn();
    let mut c_b = h.spawn();
    h.run_ok(&format!("wall.group {c_a} {c_b}"));
    let g_close = h.wall.groups().group_of(&c_a).expect("g_close");
    let wc_initial = width_of(&mut h, &g_close);
    for cycle in 0..3 {
        h.run_ok(&format!("wall.close {c_b}"));
        c_b = h.spawn();
        h.run_ok(&format!("wall.group.add {g_close} {c_b}"));
        let wc_now = width_of(&mut h, &g_close);
        assert!(
            (wc_now - wc_initial).abs() < 1e-6,
            "close+add cycle {cycle} drifted width: initial={wc_initial} now={wc_now}"
        );
    }
}

#[test]
fn boot_restore_adopt_failure_unblocks_and_relays_out_surviving_group_siblings() {
    let storage = SharedStorage::default();
    let (gid, saved_h, saved_size) = {
        let mut h1 = Harness::with_storage(storage.clone(), "adopt-fail", WallOptions::default());
        h1.run_ok("wall.snap off");
        let t1 = h1.spawn();
        let t2 = h1.spawn();
        let t3 = h1.spawn();
        h1.run_ok(&format!("wall.group {t1} {t2} {t3}"));
        let gid = h1.wall.groups().group_of(&t1).expect("gid");
        let h_frame = h1
            .frame()
            .groups
            .into_iter()
            .find(|g| g.id == gid)
            .expect("saved frame")
            .frame_rect
            .height();
        let sz = (
            h1.wall.terminal(&t1).unwrap().cols,
            h1.wall.terminal(&t1).unwrap().rows,
        );
        (gid, h_frame, sz)
    };

    // Case A: [Ok(t1), Ok(t2), Err(t3)] — t1 & t2 deferred while awaiting t3, then t3 fails to
    // adopt: `terminal_adopt_failed("t3")` must immediately trigger relayout so the group shrinks
    // to 1 row instead of staying stuck at 2 rows indefinitely.
    let mut h_a = Harness::with_storage(storage.clone(), "adopt-fail", WallOptions::default());
    h_a.wall.set_live_terminals(&["t1", "t2", "t3"]);
    h_a.wall
        .terminal_appeared(TerminalAppeared::adopted("t1", saved_size.0, saved_size.1));
    h_a.wall
        .terminal_appeared(TerminalAppeared::adopted("t2", saved_size.0, saved_size.1));
    // Still waiting on t3 before adopt failure arrives:
    let h_waiting = h_a
        .frame()
        .groups
        .into_iter()
        .find(|g| g.id == gid)
        .expect("waiting frame")
        .frame_rect
        .height();
    assert!((h_waiting - saved_h).abs() < 1e-6);

    h_a.wall.terminal_adopt_failed("t3");
    h_a.pump();
    let h_after_a = h_a
        .frame()
        .groups
        .into_iter()
        .find(|g| g.id == gid)
        .expect("unblocked frame")
        .frame_rect
        .height();
    assert!(
        h_after_a < saved_h * 0.75,
        "adopt failure on t3 must immediately unblock relayout: saved={saved_h} after={h_after_a}"
    );

    // Case B: [Ok(t1), Err(t2), Ok(t3)] — t2 fails mid-batch, then t3 adopts: t3's arrival must
    // ignore adopt-failed t2 and run relayout immediately (not wait forever for t2).
    let mut h_b = Harness::with_storage(storage, "adopt-fail", WallOptions::default());
    h_b.wall.set_live_terminals(&["t1", "t2", "t3"]);
    h_b.wall
        .terminal_appeared(TerminalAppeared::adopted("t1", saved_size.0, saved_size.1));
    h_b.wall.terminal_adopt_failed("t2");
    h_b.wall
        .terminal_appeared(TerminalAppeared::adopted("t3", saved_size.0, saved_size.1));
    h_b.pump();
    let h_after_b = h_b
        .frame()
        .groups
        .into_iter()
        .find(|g| g.id == gid)
        .expect("unblocked frame B")
        .frame_rect
        .height();
    assert!(
        h_after_b < saved_h * 0.75,
        "mid-batch adopt failure on t2 must let t3 unblock relayout: saved={saved_h} after={h_after_b}"
    );
}

#[test]
fn focus_history_steps_back_and_forward_and_restores_on_hide_or_close() {
    let mut h = Harness::new();
    let a = h.spawn();
    let b = h.spawn();
    let c = h.spawn();
    assert_eq!(h.wall.focused_id(), Some(c.as_str()));
    assert_eq!(
        h.wall.model().z_order().last().map(String::as_str),
        Some(c.as_str())
    );

    // Step back twice, hit start, then forward once.
    h.run_ok("wall.focus.history back");
    assert_eq!(h.wall.focused_id(), Some(b.as_str()));
    h.run_ok("wall.focus.history back");
    assert_eq!(h.wall.focused_id(), Some(a.as_str()));
    h.run_ok("wall.focus.history back");
    assert_eq!(h.wall.focused_id(), Some(a.as_str()));
    h.run_ok("wall.focus.history forward");
    assert_eq!(h.wall.focused_id(), Some(b.as_str()));

    // Hiding focused `b` restores focus to `a` (prior shown history stop) and removes `b` from shown order.
    h.run_ok(&format!("wall.hide {b}"));
    assert!(!h.wall.model().is_shown(&b));
    assert_eq!(h.wall.model().shown_order(), vec![a.clone(), c.clone()]);
    assert_eq!(h.wall.focused_id(), Some(a.as_str()));

    // Revealing `b` shows, focuses, and eases camera to frame it.
    h.run_ok(&format!("wall.reveal {b}"));
    assert!(h.wall.model().is_shown(&b));
    assert_eq!(h.wall.focused_id(), Some(b.as_str()));
    assert!(h.wall.model().camera().moving());

    // Closing `b` kills it, forgets its store spot, and restores focus.
    h.kills.clear();
    h.run_ok(&format!("wall.close {b}"));
    assert!(h.wall.terminal(&b).is_none());
    assert_eq!(h.wall.model().store().position(&b), None);
    assert!(h.kills.contains(&b));
    assert!(h.wall.focused_id().is_some());
}

#[test]
fn groups_tile_cycle_focus_across_groups_and_spawn_at_snaps_window_corner() {
    let mut h = Harness::new();
    let a = h.spawn();
    let b = h.spawn();
    let c = h.spawn();
    h.run_ok(&format!("wall.group {a} {b}"));
    let gid = h.wall.groups().group_of(&a).expect("gid");
    h.run_ok(&format!("wall.group.rename {gid} backend"));
    h.run_ok(&format!("wall.group.columns {gid} 2"));
    h.run_ok(&format!("wall.group.gap {gid} 2"));
    assert_eq!(
        h.wall
            .groups()
            .name_of(&gid, &|id| Some(h.wall.name_of(id)))
            .unwrap(),
        "backend"
    );

    // Snapshot reflects group from `Groups`.
    let snap = h.wall.snapshot();
    assert_eq!(snap.groups.len(), 1);
    assert_eq!(snap.groups[0].name, "backend");
    assert_eq!(
        snap.terminals
            .iter()
            .find(|t| t.id == a)
            .unwrap()
            .group
            .as_deref(),
        Some(gid.as_str())
    );

    // Cycling inside a 2-pane group stays within the group; group-cycling jumps to loose `c` and back.
    h.run_ok(&format!("wall.focus {a}"));
    let chord_mods = Mods {
        meta: true,
        ..Mods::default()
    };
    let group_mods = Mods {
        ctrl: true,
        shift: true,
        ..Mods::default()
    };
    h.key_press("]", "BracketRight", chord_mods);
    assert_eq!(h.wall.focused_id(), Some(b.as_str()));
    h.key_press("]", "BracketRight", chord_mods);
    assert_eq!(h.wall.focused_id(), Some(a.as_str()));
    h.key_press("]", "BracketRight", group_mods);
    assert_eq!(h.wall.focused_id(), Some(c.as_str()));
    h.key_press("]", "BracketRight", group_mods);
    assert_eq!(h.wall.focused_id(), Some(a.as_str()));

    // Explicit `wall.spawn x y` snaps body to gridMinor (4.0).
    h.run_ok("wall.spawn 101 53");
    let placed = h
        .wall
        .model()
        .order()
        .last()
        .expect("spawned terminal")
        .clone();
    let placed_pos = h.wall.terminal(&placed).unwrap().position;
    assert_eq!(placed_pos.x % 4.0, 0.0);
    assert_eq!(placed_pos.y % 4.0, 0.0);

    h.run_ok(&format!("wall.ungroup {gid}"));
    assert!(h.wall.groups().group(&gid).is_none());
}

#[test]
fn boot_restore_pruning_row1_member_of_multirow_tile_preserves_width() {
    let storage = SharedStorage::default();
    let (gid, saved_w, saved_h, saved_size) = {
        let mut h1 = Harness::with_storage(storage.clone(), "prune-row1", WallOptions::default());
        h1.run_ok("wall.snap off");
        let t1 = h1.spawn();
        let t2 = h1.spawn();
        let t3 = h1.spawn();
        let t4 = h1.spawn();
        h1.run_ok(&format!("wall.group {t1} {t2} {t3} {t4}"));
        let gid = h1.wall.groups().group_of(&t1).expect("gid");
        let frame = h1
            .frame()
            .groups
            .into_iter()
            .find(|g| g.id == gid)
            .expect("saved frame")
            .frame_rect;
        let sz = (
            h1.wall.terminal(&t1).unwrap().cols,
            h1.wall.terminal(&t1).unwrap().rows,
        );
        (gid, frame.width(), frame.height(), sz)
    };

    // Case A: row-1 member t2 dies -> [t1, t3, t4] still needs 2 columns x 2 rows.
    // Width MUST stay saved_w (never halve to 1 column).
    let mut h_a = Harness::with_storage(storage.clone(), "prune-row1", WallOptions::default());
    h_a.wall.set_live_terminals(&["t1", "t3", "t4"]);
    for id in ["t1", "t3", "t4"] {
        h_a.wall
            .terminal_appeared(TerminalAppeared::adopted(id, saved_size.0, saved_size.1));
    }
    h_a.pump();
    let frame_a = h_a
        .frame()
        .groups
        .into_iter()
        .find(|g| g.id == gid)
        .expect("frame A")
        .frame_rect;
    assert!(
        (frame_a.width() - saved_w).abs() < 1e-6,
        "pruning row-1 member t2 must preserve 2-column width: saved={saved_w} got={}",
        frame_a.width()
    );
    assert!(
        (frame_a.height() - saved_h).abs() < 1e-6,
        "pruning t2 leaves 3 members (2 rows): saved={saved_h} got={}",
        frame_a.height()
    );
    assert!(
        h_a.wall.terminal("t1").unwrap().cols.abs_diff(saved_size.0) <= 2,
        "t1 cols must not be crushed to half-width: saved={} got={}",
        saved_size.0,
        h_a.wall.terminal("t1").unwrap().cols
    );

    // Case B: t2 and t4 die -> [t1, t3] forms 2 columns x 1 row.
    // Width MUST stay saved_w while height shrinks to 1 row.
    let mut h_b = Harness::with_storage(storage.clone(), "prune-row1", WallOptions::default());
    h_b.wall.set_live_terminals(&["t1", "t3"]);
    for id in ["t1", "t3"] {
        h_b.wall
            .terminal_appeared(TerminalAppeared::adopted(id, saved_size.0, saved_size.1));
    }
    h_b.pump();
    let frame_b = h_b
        .frame()
        .groups
        .into_iter()
        .find(|g| g.id == gid)
        .expect("frame B")
        .frame_rect;
    assert!(
        (frame_b.width() - saved_w).abs() < 1e-6,
        "pruning t2+t4 leaves 2 columns: saved={saved_w} got={}",
        frame_b.width()
    );
    assert!(
        frame_b.height() < saved_h * 0.75,
        "pruning t2+t4 leaves 1 row: saved={saved_h} got={}",
        frame_b.height()
    );

    // Case C: t2, t3, t4 die -> sole survivor [t1] shrinks cleanly to 1 column x 1 row.
    let mut h_c = Harness::with_storage(storage, "prune-row1", WallOptions::default());
    h_c.wall.set_live_terminals(&["t1"]);
    h_c.wall
        .terminal_appeared(TerminalAppeared::adopted("t1", saved_size.0, saved_size.1));
    h_c.pump();
    let frame_c = h_c
        .frame()
        .groups
        .into_iter()
        .find(|g| g.id == gid)
        .expect("frame C")
        .frame_rect;
    assert!(
        frame_c.width() < saved_w * 0.75,
        "sole survivor [t1] must shrink to 1 column: saved={saved_w} got={}",
        frame_c.width()
    );
    assert!(
        frame_c.height() < saved_h * 0.75,
        "sole survivor [t1] must shrink to 1 row: saved={saved_h} got={}",
        frame_c.height()
    );
}

#[test]
fn boot_restore_adopts_fullscreen_before_group_relayout_without_canvas_resize() {
    // Case A: 1-member Tile group saved in group fullscreen -> adopting t1 at its saved
    // fullscreen grid must adopt fullscreen BEFORE Groups::relayout runs, emitting zero
    // spurious canvas-size ResizeTerminal effects.
    let storage_a = SharedStorage::default();
    let (canvas_a, fs_a) = {
        let mut h1 = Harness::with_storage(storage_a.clone(), "boot-fs-1", WallOptions::default());
        let t1 = h1.spawn();
        let canvas = (
            h1.wall.terminal(&t1).unwrap().cols,
            h1.wall.terminal(&t1).unwrap().rows,
        );
        h1.run_ok(&format!("wall.group {t1}"));
        let gid = h1.wall.groups().group_of(&t1).expect("gid");
        h1.run_ok(&format!("wall.fullscreen on {gid}"));
        assert!(h1.wall.fullscreen().active());
        let fs = (
            h1.wall.terminal(&t1).unwrap().cols,
            h1.wall.terminal(&t1).unwrap().rows,
        );
        assert_ne!(fs, canvas, "fullscreen should resize t1 beyond canvas size");
        (canvas, fs)
    };
    let mut h_a = Harness::with_storage(storage_a, "boot-fs-1", WallOptions::default());
    h_a.wall.set_live_terminals(&["t1"]);
    h_a.wall
        .terminal_appeared(TerminalAppeared::adopted("t1", fs_a.0, fs_a.1));
    let effects_a = h_a.wall.drain_effects();
    let canvas_resizes_a: Vec<_> = effects_a
        .iter()
        .filter(|e| {
            matches!(
                e,
                WallEffect::ResizeTerminal { id, cols, rows, .. }
                    if id == "t1" && (*cols, *rows) != fs_a
            )
        })
        .collect();
    assert!(
        canvas_resizes_a.is_empty(),
        "boot adopt of 1-member fullscreen group must not emit canvas resize before fs.adopt (canvas={canvas_a:?}, fs={fs_a:?}): {canvas_resizes_a:?}"
    );
    assert!(h_a.wall.fullscreen().active());
    assert_eq!(h_a.wall.fullscreen().solo_id(), Some("t1"));

    // Case B: 2-member Tile group [t1, t2] where t2 (adopted second) was saved in single-pane
    // fullscreen (`wall.fullscreen.pane`) -> adopting t1 then t2 must adopt solo fullscreen
    // BEFORE Groups::relayout runs so t2 receives zero spurious canvas-size ResizeTerminal.
    let storage_b = SharedStorage::default();
    let (canvas_t1, fs_t2) = {
        let mut h1 = Harness::with_storage(storage_b.clone(), "boot-fs-2", WallOptions::default());
        let t1 = h1.spawn();
        let t2 = h1.spawn();
        h1.run_ok(&format!("wall.group {t1} {t2}"));
        let c1 = (
            h1.wall.terminal(&t1).unwrap().cols,
            h1.wall.terminal(&t1).unwrap().rows,
        );
        let c2 = (
            h1.wall.terminal(&t2).unwrap().cols,
            h1.wall.terminal(&t2).unwrap().rows,
        );
        h1.run_ok(&format!("wall.fullscreen.pane on {t2}"));
        assert!(h1.wall.fullscreen().active());
        assert_eq!(h1.wall.fullscreen().solo_id(), Some(t2.as_str()));
        let f2 = (
            h1.wall.terminal(&t2).unwrap().cols,
            h1.wall.terminal(&t2).unwrap().rows,
        );
        assert_ne!(
            f2, c2,
            "solo fullscreen should resize t2 beyond canvas size"
        );
        (c1, f2)
    };
    let mut h_b = Harness::with_storage(storage_b, "boot-fs-2", WallOptions::default());
    h_b.wall.set_live_terminals(&["t1", "t2"]);
    h_b.wall
        .terminal_appeared(TerminalAppeared::adopted("t1", canvas_t1.0, canvas_t1.1));
    let _ = h_b.wall.drain_effects();
    h_b.wall
        .terminal_appeared(TerminalAppeared::adopted("t2", fs_t2.0, fs_t2.1));
    let effects_b = h_b.wall.drain_effects();
    let canvas_resizes_b: Vec<_> = effects_b
        .iter()
        .filter(|e| {
            matches!(
                e,
                WallEffect::ResizeTerminal { id, cols, rows, .. }
                    if id == "t2" && (*cols, *rows) != fs_t2
            )
        })
        .collect();
    assert!(
        canvas_resizes_b.is_empty(),
        "boot adopt of solo-fullscreen group member t2 must not emit canvas resize before fs.adopt (fs={fs_t2:?}): {canvas_resizes_b:?}"
    );
    assert!(h_b.wall.fullscreen().active());
    assert_eq!(h_b.wall.fullscreen().solo_id(), Some("t2"));
}

#[test]
fn low_zoom_group_header_right_click_beats_member_outer_edge_halo() {
    use wall_core::menu::MenuTarget;
    use wall_core::model::EDGE_GRAB_PX;
    use wall_core::pointer::CanvasHit;

    let mut h = Harness::new();
    let t1 = h.spawn();
    let t2 = h.spawn();
    let t3 = h.spawn();
    h.run_ok(&format!("wall.group {t1} {t2}"));
    let gid = h.wall.groups().ids().into_iter().next().expect("group id");
    h.run_ok("wall.fit");
    h.settle();

    // Zoom out until `EDGE_GRAB_PX / zoom > group_pad` (so a member terminal's outer top
    // edge-grab band would otherwise reach upward into its own group's header bar).
    h.wall.pinch(700.0, 450.0, 0.25);
    h.settle();
    let zoom = h.wall.camera().zoom();
    assert!(
        EDGE_GRAB_PX / zoom > h.wall.config().group_pad,
        "test requires low zoom where EDGE_GRAB_PX/zoom ({}) > group_pad ({})",
        EDGE_GRAB_PX / zoom,
        h.wall.config().group_pad
    );

    let frame = h.frame();
    let g_frame = frame
        .groups
        .iter()
        .find(|g| g.id == gid)
        .expect("group frame");
    // Point 1 logical px above the bottom edge of the group header (inside `header_rect`,
    // outside member windows, yet well within `EDGE_GRAB_PX` of the member's top edge).
    let header_screen_bot = h.wall.camera().to_screen(Point::new(
        0.5 * (g_frame.header_rect.min_x + g_frame.header_rect.max_x),
        g_frame.header_rect.min_y,
    ));
    let click_x = header_screen_bot.x;
    let click_y = header_screen_bot.y - 1.0;
    let click_world = h.wall.camera().to_world(Point::new(click_x, click_y));
    assert!(
        g_frame.header_rect.contains(click_world),
        "probe point must lie inside the group header rect"
    );

    // Hit-test and right-click must resolve to the group header (never the member's outer edge).
    assert_eq!(
        h.wall.hit(click_world),
        Some(CanvasHit::GroupHeader { group: gid.clone() }),
        "member outer resize halo must not steal hits inside its own group header"
    );
    let dec = h.wall.context_menu(click_x, click_y, MODS_NONE);
    assert_eq!(dec.verdict, Verdict::Ours);
    assert_eq!(
        h.wall.menu().map(|m| m.target.clone()),
        Some(MenuTarget::Group { id: gid.clone() })
    );
    h.run_ok(&format!("wall.group.layout {gid} split"));
    assert_eq!(
        h.wall.groups().group(&gid).expect("group").layout,
        GroupLayout::Split
    );
    h.run_ok("wall.menu close");

    // (a) A point strictly INSIDE an unrelated higher-Z terminal's window over the group
    // header must still hit that terminal.
    let t3_size = h.wall.terminal_rect(&t3).expect("t3 rect");
    h.run_ok(&format!(
        "terminal.move {t3} {:.2} {:.2}",
        click_world.x - 0.5 * t3_size.width(),
        click_world.y + 0.5 * t3_size.height()
    ));
    h.run_ok(&format!("terminal.focus {t3}"));
    let t3_overlap_win = h.wall.terminal_rect(&t3).expect("t3 overlap rect");
    assert!(
        t3_overlap_win.contains(click_world),
        "part (a) requires click_world {click_world:?} inside t3's window {t3_overlap_win:?}"
    );
    let t3_overlap_hit = h.wall.hit(click_world);
    assert!(
        matches!(t3_overlap_hit, Some(CanvasHit::Terminal { ref id, .. }) if id == &t3),
        "higher-Z terminal whose window covers the header must keep its hit, got {t3_overlap_hit:?}"
    );

    // (b) An unrelated higher-Z terminal positioned just outside `click_world` so only its
    // invisible outer edge-grab halo reaches across the header must yield to `GroupHeader`.
    let halo_tol = EDGE_GRAB_PX / zoom;
    h.run_ok(&format!(
        "terminal.move {t3} {:.2} {:.2}",
        click_world.x - 0.5 * t3_size.width(),
        click_world.y + t3_size.height() + 0.25 * halo_tol
    ));
    h.run_ok(&format!("terminal.focus {t3}"));
    let t3_halo_win = h.wall.terminal_rect(&t3).expect("t3 halo rect");
    assert!(
        !t3_halo_win.contains(click_world),
        "part (b) requires click_world {click_world:?} outside t3's window {t3_halo_win:?}"
    );
    let gap = t3_halo_win.min_y - click_world.y;
    assert!(
        gap > 0.0 && gap < halo_tol,
        "part (b) requires click_world inside t3's outer bottom halo (0 < gap={gap} < tol={halo_tol})"
    );
    assert_eq!(
        h.wall.hit(click_world),
        Some(CanvasHit::GroupHeader { group: gid.clone() }),
        "higher-Z terminal's outer resize halo must yield to a group header"
    );
}

#[test]
fn nested_group_header_beats_focused_outer_member_outer_edge_halo() {
    use wall_core::menu::MenuTarget;
    use wall_core::model::EDGE_GRAB_PX;
    use wall_core::pointer::CanvasHit;

    let mut h = Harness::new();
    let (ids, outer_gid, inner_gid) = two_groups(&mut h, "tile", None);
    h.run_ok(&format!("wall.group.nest {inner_gid} {outer_gid}"));
    h.run_ok(&format!("wall.group.columns {outer_gid} 2"));
    h.pump();
    h.run_ok(&format!("wall.group.frame {outer_gid}"));
    h.settle();

    // Focus the outer group's direct member so it sits highest in z above the nested group.
    let outer_member = &ids[0];
    h.run_ok(&format!("terminal.focus {outer_member}"));
    let factor = 0.5 / h.wall.camera().zoom();
    h.wall.pinch(700.0, 450.0, factor);
    h.settle();
    let zoom = h.wall.camera().zoom();
    assert!((zoom - 0.5).abs() < 1e-3, "expected zoom ~0.5, got {zoom}");

    let frame = h.frame();
    let inner = frame
        .groups
        .iter()
        .find(|g| g.id == inner_gid)
        .expect("nested group frame");
    let outer_win = h
        .wall
        .terminal_rect(outer_member)
        .expect("outer member rect");
    let halo_tol = EDGE_GRAB_PX / zoom;

    // Confirm the focused outer member sits directly above the nested header with its outer
    // bottom edge-grab halo reaching into the nested header.
    let probe_world = Point::new(
        0.5 * (inner.header_rect.min_x.max(outer_win.min_x)
            + inner.header_rect.max_x.min(outer_win.max_x)),
        inner.header_rect.max_y - 1.0,
    );
    assert!(
        inner.header_rect.contains(probe_world),
        "probe {probe_world:?} must lie inside nested header {:?}",
        inner.header_rect
    );
    assert!(
        !outer_win.contains(probe_world) && outer_win.min_y - probe_world.y < halo_tol,
        "focused outer member's outer bottom halo must reach probe {probe_world:?} (outer_win={outer_win:?}, tol={halo_tol})"
    );

    // Every sampled point across the nested header must resolve to `GroupHeader { inner_gid }`.
    for ix in 1..=9 {
        let tx = f64::from(ix) / 10.0;
        let x = inner.header_rect.min_x + tx * inner.header_rect.width();
        for iy in 1..=5 {
            let ty = f64::from(iy) / 6.0;
            let y = inner.header_rect.min_y + ty * inner.header_rect.height();
            let p = Point::new(x, y);
            assert_eq!(
                h.wall.hit(p),
                Some(CanvasHit::GroupHeader {
                    group: inner_gid.clone()
                }),
                "nested header point {p:?} was stolen at zoom {zoom}"
            );
        }
    }

    // Right-clicking the nested header opens the nested group's context menu.
    let probe_screen = h.wall.camera().to_screen(probe_world);
    let dec = h
        .wall
        .context_menu(probe_screen.x, probe_screen.y, MODS_NONE);
    assert_eq!(dec.verdict, Verdict::Ours);
    assert_eq!(
        h.wall.menu().map(|m| m.target.clone()),
        Some(MenuTarget::Group { id: inner_gid })
    );
}

/// A wall on host `hub` whose bus serves a roster: claude and agy there, claude on `laptop`.
fn agent_starting_wall() -> Harness {
    use std::collections::BTreeMap;
    use wall_core::new_agent::{RosterHost, RosterModel, RosterPick};
    let mut h = Harness::new();
    h.wall.set_bus_snapshot(
        Some(AgentsSnapshot {
            gen: 1,
            host: Some("hub".to_owned()),
            agents: vec![AgentRecord {
                name: "lead".to_owned(),
                host: Some("laptop".to_owned()),
                live: true,
                cwd: Some("/src/lead".to_owned()),
                ..AgentRecord::default()
            }],
            ..AgentsSnapshot::default()
        }),
        "",
    );
    let host = |name: &str, harnesses: &[&str], next: &str| RosterHost {
        host: name.to_owned(),
        reachable: true,
        harnesses: harnesses.iter().map(|s| (*s).to_owned()).collect(),
        models: vec![RosterModel {
            harness: "claude".to_owned(),
            model: "sonnet".to_owned(),
            available: true,
            ..RosterModel::default()
        }],
        suggested_names: BTreeMap::from([("claude".to_owned(), next.to_owned())]),
        recommended: Some(RosterPick {
            harness: "claude".to_owned(),
            model: String::new(),
        }),
        ..RosterHost::default()
    };
    h.wall.set_fleet_data(wall_core::fleet::FleetPanelData {
        roster: Some(vec![
            host("hub", &["claude", "agy", "shell"], "claude-1"),
            host("laptop", &["claude"], "claude-4"),
        ]),
        ..Default::default()
    });
    h
}

fn spawn_requests(h: &mut Harness) -> Vec<wall_core::new_agent::NewAgentRequest> {
    h.wall
        .drain_effects()
        .into_iter()
        .filter_map(|e| match e {
            WallEffect::SpawnAgent { request } => Some(request),
            _ => None,
        })
        .collect()
}

#[test]
fn a_new_agent_started_from_the_canvas_menu_lands_where_it_was_asked_for() {
    use wall_core::new_agent::AgentPlace;
    let mut h = agent_starting_wall();
    let t1 = h.spawn();
    h.run_ok("wall.fit");
    h.settle();
    let r1 = h.wall.terminal_rect(&t1).expect("t1 rect");
    let spot = h.screen_pt(Point::new(r1.max_x + 400.0, r1.max_y));
    assert_eq!(
        h.wall.context_menu(spot.x, spot.y, MODS_NONE).verdict,
        Verdict::Ours
    );
    let world = h.wall.menu().expect("menu").world;

    // The canvas menu offers it; picking it turns the menu into the form.
    h.person_ok(&format!("wall.agent.form open {} {}", world.x, world.y));
    let rows = h.wall.agent_form_items().expect("the form's rows");
    assert!(rows.iter().any(|r| r.id() == "start"));
    h.person_ok("wall.agent.form set name rev");
    h.person_ok("wall.agent.form set model sonnet");
    h.person_ok("wall.agent.form set dir /src/app");
    h.person_ok("wall.agent.form set message read the brief");
    let started = h.wall.as_person().run("wall.agent.form start");
    assert!(!started.is_err(), "{}", started.text);
    assert!(h.wall.menu().is_none(), "starting closes the menu");
    let asked = spawn_requests(&mut h);
    assert_eq!(asked.len(), 1);
    let req = &asked[0];
    assert_eq!(
        (
            req.name.as_str(),
            req.host.as_str(),
            req.harness.as_str(),
            req.model.as_str()
        ),
        ("rev", "", "claude", "sonnet")
    );
    assert_eq!(
        (req.dir.as_str(), req.message.as_str()),
        ("/src/app", "read the brief")
    );
    assert!(matches!(req.place, AgentPlace::At(p) if p == world));

    // Its terminal comes in adopted from the agents namespace, and still lands at the spot,
    // focused: a person asked for it.
    h.wall
        .terminal_appeared(TerminalAppeared::adopted("gx-rev", 100, 30).with_title("claude"));
    h.pump();
    let body = h.wall.terminal_rect("gx-rev").expect("rev on the wall");
    assert!(
        (body.min_x - world.x).abs() < 40.0,
        "lands at the spot: {body:?} vs {world:?}"
    );
    assert!(
        body.max_y <= world.y + 1.0 && body.max_y > world.y - 80.0,
        "its body under its bar at the spot: {body:?} vs {world:?}"
    );
    assert_eq!(h.wall.focused_id(), Some("gx-rev"));

    // The next form on hub suggests from the roster, and starts in the folder last used.
    let spot2 = h.screen_pt(Point::new(r1.min_x, r1.min_y - 500.0));
    h.wall.context_menu(spot2.x, spot2.y, MODS_NONE);
    h.person_ok("wall.agent.form open 0 0");
    let menu = h.wall.menu().expect("menu");
    let form = menu.agent_form.as_ref().expect("form");
    assert_eq!(
        (form.effective_name(), form.dir.as_str()),
        ("claude-1", "/src/app")
    );
}

#[test]
fn a_new_agent_beside_another_hosts_agent_starts_on_that_host_in_its_folder() {
    use wall_core::new_agent::AgentPlace;
    let mut h = agent_starting_wall();
    let lead = "laptop/agents/agent-lead";
    h.wall
        .terminal_appeared(TerminalAppeared::adopted(lead, 100, 30).with_title("lead"));
    h.run_ok("wall.fit");
    h.settle();
    let r = h.wall.terminal_rect(lead).expect("lead rect");
    let c = h.screen_pt(Point::new(
        (r.min_x + r.max_x) / 2.0,
        (r.min_y + r.max_y) / 2.0,
    ));
    h.wall.context_menu(c.x, c.y, MODS_NONE);
    h.person_ok(&format!("wall.agent.form open beside {lead}"));
    let form = h
        .wall
        .menu()
        .and_then(|m| m.agent_form.clone())
        .expect("form");
    assert_eq!(
        (form.host.as_str(), form.dir.as_str(), form.effective_name()),
        ("laptop", "/src/lead", "claude-4")
    );
    let started = h.wall.as_person().run("wall.agent.form start");
    assert!(!started.is_err(), "{}", started.text);
    let req = spawn_requests(&mut h).pop().expect("asked");
    assert_eq!(req.host, "laptop");
    assert_eq!(req.place, AgentPlace::Beside(lead.to_owned()));

    // The fleet attaches the new remote agent on its own; it still lands beside the lead.
    let id = "laptop/agents/agent-claude-4";
    let _ = h.wall.auto_attach_terminal(id);
    let _ = h.wall.drain_effects();
    h.wall.terminal_appeared(TerminalAppeared::new(id, 100, 30));
    h.pump();
    let body = h.wall.terminal_rect(id).expect("on the wall");
    assert!(
        body.min_x > r.max_x,
        "to the lead's right: {body:?} vs {r:?}"
    );
    assert!(
        (body.max_y - r.max_y).abs() < 1.0,
        "level with the lead's top: {body:?} vs {r:?}"
    );
    assert_eq!(h.wall.focused_id(), Some(id), "asked for, so focused");
}

#[test]
fn a_refused_new_agent_lands_nowhere_and_says_why() {
    let mut h = agent_starting_wall();
    let r = h
        .wall
        .as_person()
        .run("wall.agent.new rev harness=claude at=10,20");
    assert!(r.text.starts_with("OK"), "{}", r.text);
    assert_eq!(spawn_requests(&mut h).len(), 1);
    h.wall.agent_spawn_failed("rev", "", "rev already exists");
    assert!(h
        .wall
        .notice()
        .is_some_and(|n| n.contains("rev already exists")));
    // Arriving later on its own (someone else's spawn), it isn't placed or focused.
    let t1 = h.spawn();
    h.run_ok(&format!("wall.focus {t1}"));
    h.wall
        .terminal_appeared(TerminalAppeared::adopted("gx-rev", 100, 30));
    h.pump();
    assert_eq!(h.wall.focused_id(), Some(t1.as_str()));

    // What the wall can tell is wrong never reaches the bus.
    let refused = |h: &mut Harness, line: &str| h.wall.as_person().run(line).text;
    assert!(refused(&mut h, "wall.agent.new \"bad name\" harness=claude").contains("can't name"));
    assert!(refused(&mut h, "wall.agent.new rev2").contains("harness"));
    assert!(
        refused(&mut h, "wall.agent.new rev harness=claude").contains("already on the wall"),
        "rev is on the wall"
    );
    // From the control socket (no person behind it), the wall starts nothing.
    assert!(h
        .wall
        .run("wall.agent.new rev4 harness=claude")
        .text
        .contains("as the person"));
    assert!(spawn_requests(&mut h).is_empty());

    // A form can't open over a bus that serves no roster, and its rows aren't offered.
    let mut bare = Harness::new();
    bare.wall.context_menu(10.0, 10.0, MODS_NONE);
    assert!(!bare.wall.starts_agents());
    assert!(!bare
        .wall
        .run("wall.agent.form open 0 0")
        .text
        .starts_with("OK"));
}

#[test]
fn a_second_start_of_a_name_waits_and_a_refused_start_gives_its_form_back() {
    let mut h = agent_starting_wall();
    let t1 = h.spawn();
    h.run_ok("wall.fit");
    h.settle();
    let started = h
        .wall
        .as_person()
        .run("wall.agent.new rev harness=claude at=10,20");
    assert!(!started.is_err(), "{}", started.text);
    let again = h
        .wall
        .as_person()
        .run("wall.agent.new rev harness=claude at=30,40");
    assert!(again.text.contains("already starting"), "{}", again.text);
    assert_eq!(spawn_requests(&mut h).len(), 1, "one start a name");
    assert!(h.wall.expects_agents());

    // The form's start, refused by the bus: the next form opened shows it again, with why.
    h.wall.agent_spawn_failed("rev", "", "gone");
    assert!(!h.wall.expects_agents());
    h.wall.context_menu(30.0, 30.0, MODS_NONE);
    h.person_ok("wall.agent.form open 0 0");
    h.person_ok("wall.agent.form set name rev2");
    h.person_ok("wall.agent.form set dir /src/app");
    let started = h.wall.as_person().run("wall.agent.form start");
    assert!(!started.is_err(), "{}", started.text);
    let _ = spawn_requests(&mut h);
    h.wall.agent_spawn_failed("rev2", "", "rev2 already exists");
    h.wall.context_menu(60.0, 60.0, MODS_NONE);
    h.person_ok("wall.agent.form open 5 5");
    let form = h
        .wall
        .menu()
        .and_then(|m| m.agent_form.clone())
        .expect("the form");
    assert_eq!(
        (form.name.as_str(), form.dir.as_str()),
        ("rev2", "/src/app")
    );
    assert_eq!(form.error.as_deref(), Some("rev2 already exists"));

    // A relative folder is refused before the menu closes.
    h.person_ok("wall.agent.form set dir src/app");
    assert!(h.wall.as_person().run("wall.agent.form start").is_err());
    assert!(h.wall.menu().is_some(), "the form stays, with why");
    h.run_ok("wall.menu close");

    // Focus moved away after the start: the agent lands, and focus stays where it went.
    h.run_ok(&format!("wall.focus {t1}"));
    assert!(!h
        .wall
        .as_person()
        .run("wall.agent.new rev3 harness=claude at=500,20")
        .is_err());
    let t2 = h.spawn();
    h.run_ok(&format!("wall.focus {t2}"));
    h.settle();
    let pose = h.wall.camera().pose();
    h.wall
        .terminal_appeared(TerminalAppeared::adopted("gx-rev3", 100, 30));
    h.pump();
    assert!(h.wall.terminal_rect("gx-rev3").is_some());
    assert_eq!(
        h.wall.focused_id(),
        Some(t2.as_str()),
        "a person who moved on keeps their focus"
    );
    h.settle();
    assert_eq!(h.wall.camera().pose(), pose, "and their view");
}

#[test]
fn an_expected_agent_is_dropped_when_the_bus_goes_down_or_says_it_failed() {
    let mut h = agent_starting_wall();
    assert!(!h
        .wall
        .as_person()
        .run("wall.agent.new rev harness=claude at=10,20")
        .is_err());
    assert!(h.wall.expects_agents());
    let _ = h.wall.cancel_pending_spawn_for("gx-rev");
    assert!(
        !h.wall.expects_agents(),
        "a failed spawn or a clean-up ends it"
    );

    assert!(!h
        .wall
        .as_person()
        .run("wall.agent.new rev harness=claude at=10,20")
        .is_err());
    // Merely unconfirmed (a feed starting again) is not down: it still waits.
    h.wall.set_bus_stale(Some(wall_core::sidebar::BusStale {
        since_ms: 1,
        clock: "12:00".into(),
    }));
    assert!(h.wall.expects_agents());
    h.wall.drop_expected_agents();
    assert!(
        !h.wall.expects_agents(),
        "a feed that is down announces nothing"
    );
    // Arriving later on its own, it lands as any adopted terminal: unfocused.
    let t1 = h.spawn();
    h.run_ok(&format!("wall.focus {t1}"));
    h.wall
        .terminal_appeared(TerminalAppeared::adopted("gx-rev", 100, 30));
    h.pump();
    assert_eq!(h.wall.focused_id(), Some(t1.as_str()));
}

#[test]
fn an_open_form_follows_a_new_roster() {
    use std::collections::BTreeMap;
    let mut h = agent_starting_wall();
    h.wall.context_menu(30.0, 30.0, MODS_NONE);
    h.person_ok("wall.agent.form open 0 0");
    let suggested = |h: &Harness| {
        h.wall
            .menu()
            .and_then(|m| m.agent_form.clone())
            .unwrap()
            .suggested
    };
    assert_eq!(suggested(&h), "claude-1");
    let mut data = h.wall.fleet_data().clone();
    if let Some(roster) = data.roster.as_mut() {
        roster[0].suggested_names = BTreeMap::from([("claude".to_owned(), "claude-2".to_owned())]);
    }
    h.wall.set_fleet_data(data);
    assert_eq!(suggested(&h), "claude-2", "claude-1 was taken meanwhile");
}

#[test]
fn the_form_keeps_a_shells_folder_drops_a_shells_message_and_is_the_persons_alone() {
    let mut h = agent_starting_wall();
    let t1 = h.spawn();
    h.run_ok("wall.fit");
    h.settle();
    h.run_ok(&format!("wall.menu terminal {t1}"));
    // The form is the person's: a line from the control socket neither opens nor edits it.
    assert!(h
        .wall
        .run(format!("wall.agent.form open beside {t1} /x"))
        .is_err());
    h.person_ok(&format!("wall.agent.form open beside {t1} /src/shell"));
    assert!(h
        .wall
        .run("wall.agent.form set message from a script")
        .is_err());
    let dir = |h: &Harness| {
        h.wall
            .menu()
            .and_then(|m| m.agent_form.clone())
            .unwrap()
            .dir
    };
    assert_eq!(dir(&h), "/src/shell");
    h.person_ok("wall.agent.form set host laptop");
    assert_ne!(dir(&h), "/src/shell", "the shell's folder is this host's");
    h.person_ok("wall.agent.form set host hub");
    assert_eq!(
        dir(&h),
        "/src/shell",
        "back on its host, the shell's folder again"
    );

    // A message typed for claude stays in the draft, but a shell starts without it.
    h.person_ok("wall.agent.form set message read the brief");
    h.person_ok("wall.agent.form set harness shell");
    h.person_ok("wall.agent.form set name sh1");
    let started = h.wall.as_person().run("wall.agent.form start");
    assert!(!started.is_err(), "{}", started.text);
    let asked = spawn_requests(&mut h).pop().expect("asked");
    assert_eq!(
        (asked.harness.as_str(), asked.message.as_str()),
        ("shell", "")
    );

    // The bus goes down before it lands: the person reads why, and gets the form back.
    h.wall.drop_expected_agents();
    assert!(h
        .wall
        .notice()
        .is_some_and(|n| n.contains("the bus went down")));
    h.person_ok("wall.menu canvas 300 300");
    h.person_ok("wall.agent.form open 0 0");
    let form = h.wall.menu().and_then(|m| m.agent_form.clone()).unwrap();
    assert_eq!(form.name, "sh1");
    assert!(form
        .error
        .as_deref()
        .is_some_and(|e| e.contains("went down")));
}

/// Every shown terminal's window rect, by id.
fn window_rects(h: &Harness) -> Vec<(String, Rect)> {
    h.wall
        .snapshot()
        .terminals
        .iter()
        .filter(|t| !t.hidden)
        .filter_map(|t| h.wall.window_rect(&t.id).map(|r| (t.id.clone(), r)))
        .collect()
}

/// A harness with the rows on (`strips`, the wall's default; [`Harness::new`] turns
/// them off for the free canvas's scenarios).
fn strips_on() -> Harness {
    let mut h = Harness::new();
    h.run_ok("wall.config strips true");
    h
}

/// The rows as the strips view gives them: each row's unit ids, left to right.
fn rows_of(h: &Harness) -> Vec<Vec<String>> {
    h.wall
        .strips_view()
        .rows
        .iter()
        .map(|r| r.units.iter().map(|u| u.id.clone()).collect())
        .collect()
}

fn ids_of(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|s| (*s).to_owned()).collect()
}

/// Each terminal's position, by id.
fn positions_of(h: &Harness, ids: &[&str]) -> Vec<Point> {
    ids.iter()
        .map(|id| h.wall.terminal(id).expect("terminal").position)
        .collect()
}

/// A history that keeps every layout it was handed, and undoes by stepping back.
#[derive(Default)]
struct StackUndo {
    stack: Vec<wall_core::history::LayoutProjection>,
}

impl wall_core::history::LayoutHistory for StackUndo {
    fn record(
        &mut self,
        layout: &wall_core::history::LayoutProjection,
        _what: &str,
        _by: &wall_core::history::Actor,
    ) -> bool {
        if self.stack.last() == Some(layout) {
            return false;
        }
        self.stack.push(layout.clone());
        true
    }
    fn undo(&mut self) -> Result<Option<wall_core::history::Undone>, String> {
        if self.stack.len() < 2 {
            return Ok(None);
        }
        self.stack.pop();
        Ok(Some(wall_core::history::Undone {
            layout: self.stack.last().unwrap().clone(),
            said: "undo".into(),
        }))
    }
    fn redo(&mut self) -> Result<Option<wall_core::history::Undone>, String> {
        Ok(None)
    }
    fn begin(&mut self, _by: &wall_core::history::Actor) -> Result<(), String> {
        Ok(())
    }
    fn end(&mut self) {}
    fn depth(&self) -> (usize, usize) {
        (self.stack.len().saturating_sub(1), 0)
    }
    fn log(&self, _n: usize, _by: Option<&str>) -> Vec<wall_core::history::HistoryEntry> {
        Vec::new()
    }
}

/// Strips (2026-12-11): units sit in one row per section, never wrapping, tops
/// aligned; a new one opens right of the focused one and only what is right of it
/// moves; arranging again, or at another zoom, moves nothing; `wall.go n` counts in
/// row order; a terminal arriving unasked leaves the camera where it was.
#[test]
fn strips_place_a_new_unit_right_of_focus_and_move_only_whats_right_of_it() {
    let mut h = strips_on();
    let ids: Vec<String> = (0..4).map(|_| h.spawn()).collect();
    let [t1, t2, t3, t4] = [&ids[0], &ids[1], &ids[2], &ids[3]].map(String::as_str);
    assert_eq!(rows_of(&h), [ids_of(&[t1, t2, t3, t4])]);
    let gap = h.wall.config().arrange_gap;
    let rects = window_rects(&h);
    let rect = |id: &str| rects.iter().find(|(t, _)| t == id).expect("rect").1;
    for pair in [t1, t2, t3, t4].windows(2) {
        let (a, b) = (rect(pair[0]), rect(pair[1]));
        assert!(
            (a.max_y - b.max_y).abs() < 1e-6,
            "tops aligned: {a:?} {b:?}"
        );
        assert!(
            b.min_x >= a.max_x + gap - 1e-6,
            "{} then {}, a gap apart: {a:?} {b:?}",
            pair[0],
            pair[1]
        );
    }

    // A new terminal with t2 focused goes right of t2: t1 and t2 stay, t3 and t4
    // move right by its width and a gap, and nothing moves up or down.
    h.run_ok(&format!("wall.focus {t2}"));
    let before = positions_of(&h, &[t1, t2, t3, t4]);
    let t5 = h.spawn();
    assert_eq!(rows_of(&h), [ids_of(&[t1, t2, &t5, t3, t4])]);
    let after = positions_of(&h, &[t1, t2, t3, t4]);
    assert_eq!(
        after[..2],
        before[..2],
        "left of the new one, nothing moves"
    );
    let w5 = h.wall.window_rect(&t5).expect("t5").width();
    for i in 2..4 {
        assert!(
            (after[i].x - before[i].x - (w5 + gap)).abs() < 1e-6,
            "right of it, a step right"
        );
        assert_eq!(after[i].y, before[i].y);
    }

    // Arranging again moves nothing, at another zoom too.
    let once = positions_of(&h, &[t1, t2, &t5, t3, t4]);
    let reply = h.wall.run("wall.arrange");
    assert!(!reply.is_err(), "{}", reply.text);
    assert_eq!(
        reply.data.as_ref().and_then(|d| d["moved"].as_u64()),
        Some(0)
    );
    h.settle();
    let zoom = h.wall.camera().zoom();
    h.run_ok("wall.go 1");
    h.settle();
    assert!(
        (h.wall.camera().zoom() - zoom).abs() > 1e-6,
        "framing t1 zoomed"
    );
    h.run_ok("wall.arrange");
    assert_eq!(positions_of(&h, &[t1, t2, &t5, t3, t4]), once);

    // ⌘3 is the third unit on the row.
    h.run_ok("wall.go 3");
    assert_eq!(h.wall.focused_id(), Some(t5.as_str()));

    // A terminal nobody asked for lands right of the focused one; the camera stays.
    h.settle();
    let pose = h.wall.camera().pose();
    h.wall
        .terminal_appeared(TerminalAppeared::new("t9", 80, 24));
    h.pump();
    h.settle();
    assert_eq!(h.wall.camera().pose(), pose, "the camera stays put");
    assert_eq!(h.wall.focused_id(), Some(t5.as_str()));
    assert_eq!(rows_of(&h), [ids_of(&[t1, t2, &t5, "t9", t3, t4])]);

    // Closing one closes the gap.
    let t3_at = h.wall.terminal(t3).expect("t3").position;
    h.run_ok("wall.close t9");
    h.pump();
    assert!(h.wall.terminal(t3).expect("t3").position.x < t3_at.x);
    assert_eq!(rows_of(&h), [ids_of(&[t1, t2, &t5, t3, t4])]);
}

/// `wall.strip.focus`: left and right along the row, first and last, up and down
/// inside a column and on to the next row; the camera pans the least it must and
/// keeps clear of the UI on the left.
#[test]
fn strips_focus_walks_the_rows_and_the_camera_follows_the_least() {
    let mut h = strips_on();
    let ids: Vec<String> = (0..5).map(|_| h.spawn()).collect();
    let [t1, t2, t3, t4, t5] = [&ids[0], &ids[1], &ids[2], &ids[3], &ids[4]].map(String::as_str);
    let covers = 300.0;
    h.wall.set_ui_covers_left(covers);
    let in_view = |h: &Harness, id: &str| {
        let r = h.wall.window_rect(id).expect("rect");
        let a = h.wall.camera().to_screen(Point::new(r.min_x, r.max_y));
        let b = h.wall.camera().to_screen(Point::new(r.max_x, r.min_y));
        let (vw, vh) = h.wall.camera().view();
        a.x >= covers - 1e-6 && a.y >= -1e-6 && b.x <= vw + 1e-6 && b.y <= vh + 1e-6
    };
    h.run_ok("wall.strip.focus first");
    h.settle();
    assert_eq!(h.wall.focused_id(), Some(t1));
    assert!(in_view(&h, t1), "t1 is brought into view beside the panel");
    for want in [t2, t3, t4, t5] {
        h.run_ok("wall.strip.focus right");
        h.settle();
        assert_eq!(h.wall.focused_id(), Some(want));
        assert!(in_view(&h, want), "{want} in view");
    }
    // At the row's end, nothing further.
    h.run_ok("wall.strip.focus right");
    assert_eq!(h.wall.focused_id(), Some(t5));
    // One already in view: the camera does not move.
    h.run_ok("wall.strip.focus left");
    h.settle();
    let pose = h.wall.camera().pose();
    if in_view(&h, t5) {
        h.run_ok("wall.strip.focus right");
        h.settle();
        assert_eq!(h.wall.camera().pose(), pose, "t5 was in view: no pan");
    }
    h.run_ok("wall.strip.focus first");
    assert_eq!(h.wall.focused_id(), Some(t1));
    h.run_ok("wall.strip.focus last");
    assert_eq!(h.wall.focused_id(), Some(t5));

    // A column: t1 and t2 grouped. Down goes from t1 to t2, then to the row below
    // (t5's, moved there), and up comes back into the column.
    h.run_ok(&format!("wall.group {t1} {t2}"));
    let gid = h.wall.groups().group_of(t1).expect("grouped");
    assert_eq!(rows_of(&h), [ids_of(&[&gid, t3, t4, t5])]);
    h.run_ok(&format!("wall.focus {t5}"));
    h.run_ok("wall.strip.move down");
    assert_eq!(rows_of(&h), [ids_of(&[&gid, t3, t4]), ids_of(&[t5])]);
    h.run_ok(&format!("wall.focus {t1}"));
    h.run_ok("wall.strip.focus down");
    assert_eq!(h.wall.focused_id(), Some(t2), "down the column");
    h.run_ok("wall.strip.focus down");
    assert_eq!(h.wall.focused_id(), Some(t5), "past its end, the row below");
    h.run_ok("wall.strip.focus up");
    assert_eq!(
        h.wall.focused_id(),
        Some(t2),
        "back up, where it was in the column"
    );
    h.run_ok("wall.strip.focus up");
    assert_eq!(h.wall.focused_id(), Some(t1));

    // ⌘→ and ⌘↓ are the strip verbs.
    let mods = Mods {
        meta: true,
        ..MODS_NONE
    };
    h.key_press("ArrowRight", "ArrowRight", mods);
    assert_eq!(h.wall.focused_id(), Some(t3));
    h.key_press("End", "End", mods);
    assert_eq!(h.wall.focused_id(), Some(t4));

    // Strips off: the arrows are spatial again.
    h.run_ok("wall.arrange auto off");
    assert!(!h.wall.config().strips);
    h.run_ok(&format!("wall.focus {t3}"));
    let reply = h.wall.run("wall.strip.focus left");
    assert!(!reply.is_err(), "{}", reply.text);
    assert!(h.wall.run("wall.strip.focus first").is_err());
}

/// `wall.strip.move`, consume and expel, float, sort; and undo puts a move back.
#[test]
fn strips_move_consume_float_and_sort_and_undo_puts_a_move_back() {
    let mut h = strips_on();
    h.wall.set_history(Box::<StackUndo>::default());
    let ids: Vec<String> = (0..3).map(|_| h.spawn()).collect();
    let [t1, t2, t3] = [&ids[0], &ids[1], &ids[2]].map(String::as_str);
    let at_first = positions_of(&h, &[t1, t2, t3]);

    h.run_ok(&format!("wall.focus {t1}"));
    h.run_ok("wall.strip.move right");
    assert_eq!(rows_of(&h), [ids_of(&[t2, t1, t3])]);
    let moved = positions_of(&h, &[t1, t2, t3]);
    assert!(moved[0].x > moved[1].x, "t1 now right of t2");
    h.run_ok("wall.undo");
    assert_eq!(rows_of(&h), [ids_of(&[t1, t2, t3])]);
    assert_eq!(positions_of(&h, &[t1, t2, t3]), at_first);

    // Down past the last row makes a row; up brings it back.
    h.run_ok(&format!("wall.focus {t3}"));
    h.run_ok("wall.strip.move down");
    assert_eq!(rows_of(&h), [ids_of(&[t1, t2]), ids_of(&[t3])]);
    assert!(h.wall.terminal(t3).expect("t3").position.y < at_first[0].y);
    assert_eq!(h.wall.strips_view().rows[1].id, "row:1");
    // Up again, it lands in the slot over where it stands: row:1 starts at the
    // rows' left edge, so first.
    h.run_ok("wall.strip.move up");
    assert_eq!(rows_of(&h), [ids_of(&[t3, t1, t2])]);
    h.run_ok("wall.strip.move right");
    h.run_ok("wall.strip.move right");
    assert_eq!(rows_of(&h), [ids_of(&[t1, t2, t3])]);

    // Consume: t2 joins t1's column; expel: out again, beside it.
    h.run_ok(&format!("wall.focus {t2}"));
    h.run_ok("wall.strip.consume left");
    let gid = h.wall.groups().group_of(t2).expect("t2 joined a column");
    assert_eq!(h.wall.groups().group_of(t1).as_deref(), Some(gid.as_str()));
    assert_eq!(rows_of(&h), [ids_of(&[&gid, t3])]);
    h.run_ok("wall.strip.consume right");
    assert_eq!(h.wall.groups().group_of(t2), None, "t2 left the column");
    let row = &rows_of(&h)[0];
    let p2 = row.iter().position(|u| u == t2).expect("t2 on the row");
    assert_eq!(row[p2 + 1], t3, "right of its old column: {row:?}");

    // Float: off the rows, and it stays where it is; back on, it has a slot again.
    h.run_ok(&format!("wall.focus {t3}"));
    h.run_ok("wall.strip.float");
    let view = h.wall.strips_view();
    assert!(view.floating.iter().any(|u| u.id == t3));
    assert!(view.rows.iter().all(|r| r.units.iter().all(|u| u.id != t3)));
    h.run_ok("wall.strip.float off");
    assert!(rows_of(&h)[0].iter().any(|u| u == t3));

    // Sort: names in order, once.
    h.run_ok(&format!("wall.rename {t1} zz"));
    h.run_ok("wall.strip.sort");
    let row = &rows_of(&h)[0];
    // t1 is still in the column it was in (one member now), named for it.
    let t1_unit = h
        .wall
        .groups()
        .group_of(t1)
        .unwrap_or_else(|| t1.to_owned());
    assert_eq!(row.last(), Some(&t1_unit), "zz sorts last: {row:?}");
    assert_eq!(row.len(), 3);
}

/// Drag a title bar along the row: an insert hint shows where it would go, the drop
/// takes that slot; dropped off every row it floats where it was dropped.
#[test]
fn strips_drag_a_unit_to_a_new_slot_with_a_hint_or_off_the_rows_to_float() {
    let mut h = strips_on();
    let ids: Vec<String> = (0..4).map(|_| h.spawn()).collect();
    let [t1, t2, t3, t4] = [&ids[0], &ids[1], &ids[2], &ids[3]].map(String::as_str);
    h.run_ok("wall.fit");
    h.settle();
    let bar_of = |h: &mut Harness, id: &str| {
        h.frame()
            .title_bars
            .iter()
            .find(|b| b.terminal_id == id)
            .expect("bar")
            .rect
    };
    let r1 = h.wall.window_rect(t1).expect("t1");
    let r2 = h.wall.window_rect(t2).expect("t2");
    // t4's bar, dragged to the gap between t1 and t2.
    let from = rect_center(bar_of(&mut h, t4));
    let to = Point::new((r1.max_x + r2.min_x) * 0.5, from.y);
    let down = h.ptr(
        h.screen_pt(from),
        Some(Button::Left),
        Buttons::LEFT,
        MODS_NONE,
    );
    h.wall.pointer_down(&down, &h.screens);
    let mv = h.ptr(h.screen_pt(to), None, Buttons::LEFT, MODS_NONE);
    h.wall.pointer_move(&mv, &h.screens);
    let hint = h
        .frame()
        .drop_preview
        .expect("an insert hint while dragging");
    assert!(
        hint.rect.min_x >= r1.max_x - 1e-6 && hint.rect.max_x <= r2.min_x + 1e-6,
        "the hint sits between t1 and t2: {:?}",
        hint.rect
    );
    let up = h.ptr(
        h.screen_pt(to),
        Some(Button::Left),
        Buttons::NONE,
        MODS_NONE,
    );
    h.wall.pointer_up(&up, &h.screens);
    h.pump();
    assert!(h.frame().drop_preview.is_none());
    assert_eq!(rows_of(&h), [ids_of(&[t1, t4, t2, t3])]);
    let r4 = h.wall.window_rect(t4).expect("t4");
    assert!(
        (r4.max_y - r1.max_y).abs() < 1e-6,
        "laid in its slot, top aligned"
    );

    // Off every row: it floats, where it was dropped.
    let from = rect_center(bar_of(&mut h, t3));
    let to = Point::new(from.x, r1.min_y - 4.0 * r1.height());
    h.drag_world(from, to, MODS_NONE);
    let view = h.wall.strips_view();
    assert!(view.floating.iter().any(|u| u.id == t3), "t3 floats");
    assert_eq!(rows_of(&h), [ids_of(&[t1, t4, t2])]);
    let r3 = h.wall.window_rect(t3).expect("t3");
    assert!(
        r3.max_y < r1.min_y,
        "t3 stays below the rows where it was dropped"
    );
}

/// Fullscreen lays nothing out; the rows persist in the store and come back with it.
#[test]
fn strips_wait_out_fullscreen_and_persist_in_the_store() {
    let storage = SharedStorage::default();
    let opts = || WallOptions {
        platform: Platform::Mac,
        geometry: CellGeometry {
            stride: Point::new(0.6, 1.2),
            padding: Point::new(0.4, 0.4),
            scale_z: 1.0,
        },
        ..Default::default()
    };
    let mut h = Harness::with_storage(storage.clone(), "test", opts());
    let ids: Vec<String> = (0..3).map(|_| h.spawn()).collect();
    let [t1, t2, t3] = [&ids[0], &ids[1], &ids[2]].map(String::as_str);
    assert_eq!(rows_of(&h), [ids_of(&[t1, t2, t3])]);
    h.run_ok(&format!("wall.focus {t3}"));
    h.run_ok(&format!("wall.fullscreen on {t3}"));
    let before = positions_of(&h, &[t1, t2]);
    h.run_ok("wall.strip.move left");
    assert_eq!(
        positions_of(&h, &[t1, t2]),
        before,
        "fullscreen lays nothing out"
    );
    h.run_ok("wall.fullscreen off");
    assert!(
        h.wall.terminal(t3).expect("t3").position.x < h.wall.terminal(t2).expect("t2").position.x,
        "out of fullscreen, the move shows"
    );

    let again = Harness::with_storage(storage, "test", opts());
    let view = again.wall.strips_view();
    assert!(view.rows.is_empty(), "no terminals yet: no units");
    let rows = again.wall.store().strips().rows.clone();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].slots, ids_of(&[t1, t3, t2]));
}

/// The kit's rail and side panel cover the canvas's left edge: fitting (and every
/// framing) centres what it shows in the canvas beside them, not behind them.
#[test]
fn fit_keeps_clear_of_what_the_ui_covers_on_the_left() {
    let mut h = Harness::new();
    let ids: Vec<String> = (0..3).map(|_| h.spawn()).collect();
    let (vw, _) = h.wall.camera().view();
    let covers = (vw * 0.4).round();
    h.wall.set_ui_covers_left(covers);
    h.run_ok("wall.fit");
    h.settle();
    for id in &ids {
        let r = h.wall.window_rect(id).expect("rect");
        let left = h.screen_pt(Point::new(r.min_x, r.max_y)).x;
        assert!(
            left >= covers - 1e-6,
            "{id} starts at {left} px, under the {covers} px panel"
        );
    }
    // Nothing covering: the same fit uses the whole width again.
    h.wall.set_ui_covers_left(0.0);
    h.run_ok("wall.fit");
    h.settle();
    let lefts: Vec<f64> = ids
        .iter()
        .map(|id| {
            let r = h.wall.window_rect(id).expect("rect");
            h.screen_pt(Point::new(r.min_x, r.max_y)).x
        })
        .collect();
    assert!(
        lefts.iter().cloned().fold(f64::INFINITY, f64::min) < covers,
        "with nothing covering, the fit starts further left: {lefts:?}"
    );
}

/// `wall.go <unit id>` focuses and frames a group or a lone shown terminal by id,
/// refusing unknown or hidden ids while preserving `wall.go <n>` numbering.
#[test]
fn wall_go_by_unit_id_focuses_and_frames_group_or_terminal() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    let t2 = h.spawn();
    let t3 = h.spawn();
    h.run_ok(&format!("wall.group {t1} {t2}"));
    let gid = h.wall.groups().ids().into_iter().next().expect("group id");

    // Go to the lone terminal by id.
    let reply = h.wall.run(format!("wall.go {t3}"));
    assert!(!reply.is_err(), "{}", reply.text);
    assert_eq!(h.wall.focused_id(), Some(t3.as_str()));

    // Go to the group by id: focuses a member of the group and frames the group.
    let reply = h.wall.run(format!("wall.go {gid}"));
    assert!(!reply.is_err(), "{}", reply.text);
    assert_eq!(
        h.wall
            .groups()
            .group_of(h.wall.focused_id().expect("focused")),
        Some(gid.clone())
    );

    // Unknown and hidden units are refused.
    assert!(h.wall.run("wall.go nonexistent").is_err());
    h.run_ok(&format!("wall.hide {t3}"));
    assert!(h.wall.run(format!("wall.go {t3}")).is_err());
    assert!(h.wall.run("wall.go 0").is_err());
    assert!(h.wall.run("wall.go").is_err());
}

/// Attention: `StripsView` marks units holding a waiting agent (`UnitView.attention`),
/// ignores non-waiting agents and stale feeds, and `wall.attention next|prev` (`⌘J` / `⌘⇧J`)
/// cycles waiting terminals in `StripsView` row order.
#[test]
fn attention_fills_strips_view_and_cycles_waiting_agents_in_row_order() {
    let mut h = Harness::new();
    let make_agent = |name: &str, host: &str, status: &str| wall_core::bus::AgentRecord {
        name: name.to_owned(),
        host: Some(host.to_owned()),
        live: true,
        host_reachable: true,
        status: Some(status.to_owned()),
        ..Default::default()
    };
    let snap = wall_core::bus::AgentsSnapshot {
        host: Some("local".to_owned()),
        agents: vec![
            make_agent("alpha", "local", "waiting"),
            make_agent("beta", "local", "processing"),
            make_agent("gamma", "local", "waiting"),
            make_agent("delta", "remote", "waiting"),
        ],
        ..Default::default()
    };
    h.wall.set_bus_snapshot(Some(snap), "");
    // Mount four agent terminals (two local in a group, one local lone, one remote lone)
    // plus one plain shell.
    for id in [
        "gx-alpha",
        "gx-beta",
        "gx-gamma",
        "remote/agents/agent-delta",
    ] {
        h.screens.insert(id.to_owned(), Screen::new(80, 24));
        h.wall.terminal_appeared(TerminalAppeared::new(id, 80, 24));
    }
    let shell = h.spawn();

    // Put beta (processing) and gamma (waiting) in one group: the group wears attention.
    h.run_ok("wall.group gx-beta gx-gamma");
    let gid = h.wall.groups().ids().into_iter().next().expect("group");

    let view = h.wall.strips_view();
    let find_unit = |v: &wall_core::strips::StripsView, id: &str| {
        v.units()
            .find(|u| u.id == id)
            .unwrap_or_else(|| panic!("unit {id} missing from {v:?}"))
            .clone()
    };
    assert!(find_unit(&view, "gx-alpha").attention, "alpha is waiting");
    assert!(
        find_unit(&view, &gid).attention,
        "group containing waiting gamma wears attention"
    );
    assert!(
        find_unit(&view, "remote/agents/agent-delta").attention,
        "remote waiting agent wears attention"
    );
    assert!(
        !find_unit(&view, &shell).attention,
        "plain shell never wears attention"
    );

    // Cycle forward with `wall.attention next` from the plain shell: row order is
    // local host (alpha, group(beta, gamma)), then remote host (delta).
    h.run_ok(&format!("wall.focus {shell}"));
    h.run_ok("wall.attention next");
    assert_eq!(h.wall.focused_id(), Some("gx-alpha"));
    // Chord ⌘J advances to the next waiting terminal in row order (gx-gamma inside the group).
    let mods = wall_core::chord::chord_mods();
    h.key_press("j", "KeyJ", mods);
    assert_eq!(h.wall.focused_id(), Some("gx-gamma"));
    // Next advances to the remote waiting agent.
    h.run_ok("wall.attention next");
    assert_eq!(h.wall.focused_id(), Some("remote/agents/agent-delta"));
    // Wraps around back to gx-alpha.
    h.run_ok("wall.attention next");
    assert_eq!(h.wall.focused_id(), Some("gx-alpha"));
    // ⌘⇧J (`wall.attention prev`) steps backward, wrapping to remote delta.
    let shift_mods = Mods {
        shift: true,
        ..mods
    };
    h.key_press("J", "KeyJ", shift_mods);
    assert_eq!(h.wall.focused_id(), Some("remote/agents/agent-delta"));
    h.run_ok("wall.attention prev");
    assert_eq!(h.wall.focused_id(), Some("gx-gamma"));

    // Stale bus clears attention so stale waiting states aren't flagged or jumped to.
    h.wall.set_bus_stale(Some(wall_core::sidebar::BusStale {
        since_ms: 0,
        clock: "12:00".into(),
    }));
    let stale_view = h.wall.strips_view();
    assert!(
        stale_view.units().all(|u| !u.attention),
        "stale feed clears all attention flags"
    );
    let reply = h.wall.run("wall.attention next");
    assert!(!reply.is_err());
    assert!(
        reply.text.contains("no agent waiting"),
        "expected no agent waiting, got: {}",
        reply.text
    );
    assert!(h.wall.run("wall.attention sideways").is_err());
}

/// `wall.pan <x> <y>` centers `StripsView.viewport` (beside `ui_covers_left`) on `(x, y)`.
#[test]
fn wall_pan_centers_viewport_beside_left_ui() {
    let mut h = Harness::new();
    let _t1 = h.spawn();
    h.wall.set_ui_covers_left(240.0);
    h.run_ok("wall.pan 123.5 -42.25");
    let vp = h.wall.strips_view().viewport;
    let cx = 0.5 * (vp.min_x + vp.max_x);
    let cy = 0.5 * (vp.min_y + vp.max_y);
    assert!((cx - 123.5).abs() < 1e-6, "cx={cx}, vp={vp:?}");
    assert!((cy - -42.25).abs() < 1e-6, "cy={cy}, vp={vp:?}");
    assert!(h.wall.run("wall.pan NaN 0").is_err());
    assert!(h.wall.run("wall.pan 10").is_err());
}

/// Overview (`wall.overview toggle`, `⌘O`): saves camera, fits every row, `Esc` / `⌘O`
/// restores saved camera without forwarding `Esc` to terminals, and clicking a unit
/// focuses+frames it and leaves overview.
#[test]
fn overview_saves_camera_restores_on_esc_and_o_and_picks_unit_on_click() {
    let mut h = Harness::new();
    // Empty wall refuses overview.
    assert!(h.wall.run("wall.overview on").is_err());
    assert!(!h.wall.in_overview());

    let t1 = h.spawn();
    let t2 = h.spawn();
    let t3 = h.spawn();
    let t4 = h.spawn();
    h.run_ok(&format!("wall.group {t1} {t2}"));
    let gid = h.wall.groups().ids().into_iter().next().expect("group id");
    // Spread units far apart so overview zoom differs sharply from single-terminal framing.
    h.run_ok(&format!("wall.group.move {gid} -300 200"));
    h.run_ok("wall.arrange");
    h.run_ok(&format!("wall.reveal {t3}"));
    h.settle();
    let saved_pose = h.wall.camera().pose();
    assert_eq!(h.wall.focused_id(), Some(t3.as_str()));

    // ⌘O enters overview and zooms out to fit every unit.
    let mods = wall_core::chord::chord_mods();
    h.key_press("o", "KeyO", mods);
    assert!(h.wall.in_overview());
    h.settle();
    let overview_pose = h.wall.camera().pose();
    assert!(
        overview_pose.zoom < saved_pose.zoom * 0.9,
        "overview zoomed out: {overview_pose:?} vs {saved_pose:?}"
    );

    // Escape restores the saved camera and does NOT reach the focused terminal.
    h.keys_sent.clear();
    h.key_press("Escape", "Escape", MODS_NONE);
    assert!(!h.wall.in_overview());
    assert!(
        h.keys_sent.is_empty(),
        "Escape must not leak to focused terminal"
    );
    h.settle();
    let after_esc = h.wall.camera().pose();
    assert!(
        (after_esc.x - saved_pose.x).abs() < 1e-3
            && (after_esc.y - saved_pose.y).abs() < 1e-3
            && (after_esc.zoom - saved_pose.zoom).abs() < 1e-3,
        "after Esc {after_esc:?} != saved {saved_pose:?}"
    );

    // Enter overview again, then ⌘O toggles back and restores saved pose.
    h.key_press("o", "KeyO", mods);
    assert!(h.wall.in_overview());
    h.settle();
    h.key_press("o", "KeyO", mods);
    assert!(!h.wall.in_overview());
    h.settle();
    let after_toggle = h.wall.camera().pose();
    assert!(
        (after_toggle.x - saved_pose.x).abs() < 1e-3
            && (after_toggle.y - saved_pose.y).abs() < 1e-3
            && (after_toggle.zoom - saved_pose.zoom).abs() < 1e-3,
        "after ⌘O toggle {after_toggle:?} != saved {saved_pose:?}"
    );

    // Enter overview, drag past slop on t4: must NOT pick t4 or leave overview.
    h.run_ok("wall.overview on");
    h.settle();
    let t4_rect = h.wall.terminal_rect(&t4).expect("t4 rect");
    let t4_screen = h.screen_pt(rect_center(t4_rect));
    let down = h.ptr(t4_screen, Some(Button::Left), Buttons::LEFT, MODS_NONE);
    h.wall.pointer_down(&down, &h.screens);
    let moved = h.ptr(
        Point::new(t4_screen.x + 20.0, t4_screen.y),
        None,
        Buttons::LEFT,
        MODS_NONE,
    );
    h.wall.pointer_move(&moved, &h.screens);
    let up = h.ptr(
        Point::new(t4_screen.x + 20.0, t4_screen.y),
        Some(Button::Left),
        Buttons::NONE,
        MODS_NONE,
    );
    h.wall.pointer_up(&up, &h.screens);
    assert!(h.wall.in_overview(), "drag must not pick unit");
    assert_eq!(h.wall.focused_id(), Some(t3.as_str()));

    // Blur while pending pick is held clears it cleanly.
    let down = h.ptr(t4_screen, Some(Button::Left), Buttons::LEFT, MODS_NONE);
    h.wall.pointer_down(&down, &h.screens);
    h.wall.blur();
    let up = h.ptr(t4_screen, Some(Button::Left), Buttons::NONE, MODS_NONE);
    h.wall.pointer_up(&up, &h.screens);
    assert!(h.wall.in_overview(), "blur cancels pending pick");

    // Plain click on lone terminal t4 focuses + frames t4 and leaves overview.
    h.click_world(rect_center(t4_rect), MODS_NONE);
    assert!(!h.wall.in_overview());
    assert_eq!(h.wall.focused_id(), Some(t4.as_str()));
    h.settle();
    let framed_t4 = h.wall.camera().pose();
    assert!(
        framed_t4.zoom > overview_pose.zoom * 1.1,
        "click framed t4 instead of staying zoomed out: {framed_t4:?} vs {overview_pose:?}"
    );

    // Enter overview and click on the group unit (its member t2): focuses t2, frames group,
    // and leaves overview.
    h.run_ok("wall.overview on");
    h.settle();
    let t2_rect = h.wall.terminal_rect(&t2).expect("t2 rect");
    h.click_world(rect_center(t2_rect), MODS_NONE);
    assert!(!h.wall.in_overview());
    assert_eq!(h.wall.focused_id(), Some(t2.as_str()));
    h.settle();
    assert!(h.wall.camera().pose().zoom > overview_pose.zoom);

    // Entering overview from fullscreen exits fullscreen and saves the canvas camera.
    h.run_ok(&format!("wall.reveal {t3}"));
    h.settle();
    let pre_fs = h.wall.camera().pose();
    h.run_ok(&format!("wall.fullscreen on {t3}"));
    assert!(h.wall.fullscreen().active());
    h.run_ok("wall.overview toggle");
    assert!(!h.wall.fullscreen().active());
    assert!(h.wall.in_overview());
    h.key_press("Escape", "Escape", MODS_NONE);
    assert!(!h.wall.in_overview());
    h.settle();
    let restored_after_fs = h.wall.camera().pose();
    assert!(
        (restored_after_fs.x - pre_fs.x).abs() < 1e-3
            && (restored_after_fs.y - pre_fs.y).abs() < 1e-3
            && (restored_after_fs.zoom - pre_fs.zoom).abs() < 1e-3,
        "restored {restored_after_fs:?} != pre_fs {pre_fs:?}"
    );

    assert!(h.wall.run("wall.overview sideways").is_err());
}

/// Width presets (`wall.column.width next|prev`, `⌘R` / `⌘⇧R`, `columnWidths` knob):
/// resizes every member of the focused unit (lone terminal or group) to that fraction
/// of the view beside docked UI at reading zoom (`arrange_zoom`).
#[test]
fn column_width_presets_cycle_and_resize_lone_terminal_and_group_members() {
    let mut h = Harness::new();
    // Use a wide viewport so all three presets (1/3, 1/2, 2/3) are well above MIN_PANE_COLS.
    h.wall.set_viewport(2400.0, 1000.0, 1.0);
    let t1 = h.spawn();
    let t2 = h.spawn();
    let t3 = h.spawn();

    let arrange_zoom = wall_core::model::FRAME_MAX_LINE_PX / h.wall.model().geometry().stride.y;
    let view_world_w = 2400.0 / arrange_zoom;

    // Focus lone terminal t1 and cycle next through 0.333 -> 0.5 -> 0.667 -> 0.333.
    h.run_ok(&format!("wall.focus {t1}"));
    let mods = wall_core::chord::chord_mods();
    let shift_mods = Mods {
        shift: true,
        ..mods
    };

    let mut widths = Vec::new();
    for _ in 0..3 {
        h.key_press("r", "KeyR", mods);
        h.pump();
        let w = h.wall.terminal_rect(&t1).expect("t1 rect").width();
        widths.push(w / view_world_w);
    }
    // Check that we hit all three presets (within one column's width).
    let col_frac = h.wall.model().geometry().stride.x / view_world_w;
    for expected in [0.333, 0.5, 0.667] {
        assert!(
            widths
                .iter()
                .any(|&f| (f - expected).abs() <= col_frac + 1e-3),
            "expected preset {expected} among cycled fractions {widths:?} (col_frac={col_frac})"
        );
    }
    // One more `next` wraps back to the first preset in our cycle.
    h.run_ok("wall.column.width next");
    let wrapped = h.wall.terminal_rect(&t1).expect("t1 rect").width() / view_world_w;
    assert!(
        (wrapped - widths[0]).abs() <= col_frac + 1e-3,
        "expected wrap to {} got {wrapped}",
        widths[0]
    );
    // `⌘⇧R` (`prev`) reverses through all three presets back to `widths[0]`.
    for expected in [widths[2], widths[1], widths[0]] {
        h.key_press("R", "KeyR", shift_mods);
        h.pump();
        let back = h.wall.terminal_rect(&t1).expect("t1 rect").width() / view_world_w;
        assert!(
            (back - expected).abs() <= col_frac + 1e-3,
            "expected prev to hit {expected}, got {back}"
        );
    }

    // Group with two members (1-column tile or freeform): resizing cycles the group's
    // width and resizes BOTH members!
    h.run_ok(&format!("wall.group {t2} {t3}"));
    let gid = h.wall.groups().ids().into_iter().next().expect("group id");
    h.run_ok(&format!("wall.group.columns {gid} 1"));
    h.run_ok(&format!("wall.focus {t2}"));
    h.resizes.clear();
    h.run_ok("wall.column.width next");
    assert!(
        h.resizes.iter().any(|(id, _, _)| id == &t2)
            && h.resizes.iter().any(|(id, _, _)| id == &t3),
        "both group members must be resized: {:?}",
        h.resizes
    );
    let c2 = h.wall.terminal(&t2).expect("t2").cols;
    let c3 = h.wall.terminal(&t3).expect("t3").cols;
    assert_eq!(c2, c3, "1-column group members share column width");

    // Also works on a non-split (freeform) group: resizes every member directly.
    h.run_ok(&format!("wall.group.layout {gid} freeform"));
    h.resizes.clear();
    h.run_ok("wall.column.width next");
    assert!(
        h.resizes.iter().any(|(id, _, _)| id == &t2)
            && h.resizes.iter().any(|(id, _, _)| id == &t3),
        "both freeform group members must be resized: {:?}",
        h.resizes
    );

    // Respects `ui_covers_left` (shrinks view width beside left UI).
    h.run_ok(&format!("wall.focus {t1}"));
    h.run_ok("wall.config columnWidths 0.5");
    h.wall.set_ui_covers_left(0.0);
    h.run_ok("wall.column.width next");
    let cols_full = h.wall.terminal(&t1).expect("t1").cols;
    h.wall.set_ui_covers_left(600.0);
    h.run_ok("wall.column.width next");
    let cols_beside_panel = h.wall.terminal(&t1).expect("t1").cols;
    assert!(
        cols_beside_panel < cols_full,
        "column width must shrink beside 600px left UI: {cols_beside_panel} < {cols_full}"
    );

    // Refused when nothing is focused, when fullscreen, or with bad arg.
    assert!(h.wall.run("wall.column.width bogus").is_err());
    h.run_ok(&format!("wall.fullscreen on {t1}"));
    assert!(h.wall.run("wall.column.width next").is_err());
    h.run_ok("wall.fullscreen off");
    h.click_world(Point::new(-9999.0, -9999.0), MODS_NONE);
    assert!(h.wall.focused_id().is_none());
    assert!(h.wall.run("wall.column.width next").is_err());
}
