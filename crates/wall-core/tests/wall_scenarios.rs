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
    /// The takes and releases the wall asked of termd (unanswered: a test plays termd).
    ownership: Vec<String>,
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
            ownership: Vec::new(),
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
                    WallEffect::TakeTerminal {
                        id,
                        cols,
                        rows,
                        if_vacant,
                        transient,
                    } => {
                        self.ownership.push(format!(
                            "take {id} {cols}x{rows}{}{}",
                            if transient { " transient" } else { "" },
                            if if_vacant { " if_vacant" } else { "" }
                        ));
                    }
                    WallEffect::ReleaseTerminal { id } => {
                        self.ownership.push(format!("release {id}"));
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
    assert_eq!(grp.layout, GroupLayout::Stack);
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

    // Switch the column to tabs via verb: one member drawn, a tab for each.
    h.run_ok(&format!("wall.group.layout {gid} tabs"));
    let frame1 = h.frame();
    assert_eq!(frame1.groups[0].layout, GroupLayout::Tabs);
    assert_eq!(frame1.terminals.len(), 1, "only the shown tab is drawn");
    assert_eq!(frame1.terminals[0].id, t1);
    let ids: Vec<&str> = frame1.groups[0]
        .tabs
        .iter()
        .map(|t| t.id.as_str())
        .collect();
    assert_eq!(ids, [t1.as_str(), t2.as_str(), t3.as_str()]);
    assert!(frame1.groups[0].tabs[0].shown);
    // Clicking t3's tab shows it.
    let tab3 = rect_center(frame1.groups[0].tabs[2].rect);
    h.click_world(tab3, MODS_NONE);
    let frame2 = h.frame();
    assert_eq!(h.wall.focused_id(), Some(t3.as_str()));
    assert_eq!(frame2.terminals.len(), 1);
    assert_eq!(frame2.terminals[0].id, t3);
}

#[test]
fn chord_d_puts_a_new_terminal_below_in_the_column_and_shift_d_a_column_right() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    let orig_cols = h.wall.terminal(&t1).expect("t1").cols;

    // ⌘D: a new terminal below t1, the two a column.
    h.key_press("d", "KeyD", MODS_META);
    h.settle();
    let t2 = "t2".to_owned();
    assert!(h.wall.terminal(&t2).is_some(), "Cmd+D must spawn t2");
    assert_eq!(h.wall.focused_id(), Some(t2.as_str()));
    let frame = h.frame();
    assert_eq!(frame.groups.len(), 1);
    assert_eq!(frame.groups[0].layout, GroupLayout::Stack);
    let gid = frame.groups[0].id.clone();
    assert_eq!(
        h.wall.groups().group(&gid).unwrap().members,
        [t1.as_str(), "t2"]
    );
    let r1 = h.wall.terminal_rect(&t1).expect("r1");
    let r2 = h.wall.terminal_rect(&t2).expect("r2");
    assert!(r2.max_y < r1.min_y, "t2 below t1: r1={r1:?} r2={r2:?}");
    assert!((r2.min_x - r1.min_x).abs() < 1e-9, "one column");
    assert_eq!(
        h.wall.terminal(&t1).expect("t1").cols,
        orig_cols,
        "as wide as t1 was"
    );

    // ⌘D on t1 (the top): the new one goes right below it, not at the end.
    h.run_ok(&format!("terminal.focus {t1}"));
    h.key_press("d", "KeyD", MODS_META);
    h.settle();
    assert_eq!(
        h.wall.groups().group(&gid).unwrap().members,
        [t1.as_str(), "t3", "t2"]
    );

    // ⌘⇧D: a new terminal on its own, right of t3's column.
    h.key_press("D", "KeyD", MODS_META_SHIFT);
    h.settle();
    let t4 = "t4".to_owned();
    assert!(h.wall.terminal(&t4).is_some());
    assert_eq!(h.wall.groups().group_of(&t4), None, "a column of its own");
    assert_eq!(h.wall.focused_id(), Some(t4.as_str()));
    let column = h
        .frame()
        .groups
        .iter()
        .find(|g| g.id == gid)
        .map(|g| g.frame_rect)
        .expect("the column's frame");
    let r4 = h.wall.terminal_rect(&t4).expect("r4");
    assert!(
        r4.min_x > column.max_x,
        "right of the column: {column:?} {r4:?}"
    );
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

/// A new terminal made in fullscreen or maximize keeps the mode, carried to
/// it: fullscreen goes to the new terminal; a maximized column takes it in
/// (`⌘D` below); and leaving gives the column its canvas sizes back, the new
/// one stacked under the old at the old one's width.
#[test]
fn a_new_terminal_made_in_fullscreen_or_maximize_carries_the_mode_to_it() {
    let mut h = Harness::new();
    let t1 = h.spawn();
    h.run_ok("wall.fit");
    h.settle();
    let orig_cols = h.wall.terminal(&t1).expect("t1").cols;

    h.key_press("Enter", "Enter", MODS_META);
    h.settle();
    assert_eq!(h.wall.fullscreen().id(), Some(t1.as_str()));

    // ⌘D in fullscreen: a column of t1 and t2, fullscreen on t2 alone.
    h.key_press("d", "KeyD", MODS_META);
    h.settle();
    let t2 = "t2".to_owned();
    let gid = h.wall.groups().group_of(&t2).expect("a column of the two");
    assert_eq!(
        h.wall.groups().group(&gid).unwrap().members,
        [t1.as_str(), "t2"]
    );
    let f = h.frame();
    assert_eq!(
        f.fullscreen_backdrop.as_ref().map(|b| b.mode),
        Some(FullscreenMode::Single)
    );
    assert_eq!(h.wall.fullscreen().id(), Some(t2.as_str()));
    assert_eq!(h.wall.focused_id(), Some(t2.as_str()));

    // Maximized, ⌘D again: the column takes the third in.
    h.run_ok("wall.maximize on");
    h.settle();
    assert_eq!(h.wall.fullscreen().group_id(), Some(gid.as_str()));
    h.run_ok("wall.split down");
    h.settle();
    let f = h.frame();
    assert_eq!(
        f.fullscreen_backdrop.as_ref().map(|b| b.target.as_str()),
        Some(gid.as_str())
    );
    assert_eq!(f.terminals.iter().filter(|t| t.fullscreen).count(), 3);

    // Leaving gives the canvas back: one column, t1 as wide as it was.
    h.key_press("Enter", "Enter", MODS_META_SHIFT);
    h.settle();
    assert!(!h.wall.fullscreen().active());
    let cols1 = h.wall.terminal(&t1).expect("t1").cols;
    assert!(
        cols1.abs_diff(orig_cols) <= 1,
        "t1 keeps its canvas width: {cols1} of {orig_cols}"
    );
    let x = |id: &str| h.wall.terminal(id).unwrap().position.x;
    assert_eq!(x("t2"), x(&t1));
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
        r2.max_y < r1.min_y && (r1.min_x - r2.min_x).abs() < 1e-6,
        "one column: {r1:?} {r2:?}"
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
    let inner = Point::new((r1.min_x + r1.max_x) * 0.5, r1.min_y);
    assert_ne!(
        hover(&mut h, inner),
        CursorIcon::RowResize,
        "no divider between a column's cells"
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
    let ids: Vec<String> = (0..5).map(|_| h.spawn()).collect();
    let (t1, t2, t3, t4, t5) = (&ids[0], &ids[1], &ids[2], &ids[3], &ids[4]);
    h.run_ok(&format!("wall.group {t1} {t2} {t5}"));
    h.run_ok(&format!("wall.group {t3} {t4}"));
    let g1 = h.wall.groups().group_of(t1).expect("g1");
    let g2 = h.wall.groups().group_of(t3).expect("g2");
    assert_ne!(g1, g2);
    h.run_ok(&format!("wall.group.layout {g2} stack"));
    h.run_ok(&format!("wall.group.move {g2} 300 0"));
    // Close enough that a title bar is taller than the edge-grab band.
    h.run_ok(&format!("wall.reveal {t1}"));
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
    assert_eq!(
        h.wall.store().group(&g1).unwrap().members,
        vec![t2.clone(), t5.clone()]
    );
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

/// A short drag inside its own group's frame moves a terminal into no group
/// behind that frame, even with the grouping key held.
#[test]
fn a_short_drag_inside_its_own_frame_never_reaches_a_group_behind() {
    let mut h = Harness::new();
    let (ids, g1, g2) = two_groups(&mut h, "stack", None);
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
    let t3 = h.spawn();
    h.run_ok(&format!("wall.group {t1} {t2} {t3}"));
    let g1 = h.wall.groups().group_of(&t1).unwrap();
    h.run_ok("wall.snap off");
    h.run_ok(&format!("wall.reveal {t1}"));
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
    assert_eq!(g1_now.members, vec![t2.clone(), t3.clone()]);
    assert_eq!(
        wall_core::split::leaves(&g1_now.split.as_ref().unwrap().tree),
        vec![t2.clone(), t3.clone()],
        "g1 relayed out around t2 and t3"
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

    // 3. Two columns: ungrouping one selects its old members, leaving the other.
    h.run_ok(&format!("wall.group {t1} {t2}"));
    h.run_ok(&format!("wall.group {t3} {t4}"));
    let left = h.wall.groups().group_of(&t1).unwrap();
    let right = h.wall.groups().group_of(&t3).unwrap();
    h.run_ok("wall.select none");
    h.run_ok(&format!("wall.ungroup {left}"));
    assert_eq!(h.wall.model().selection(), &[t1.clone(), t2.clone()]);
    assert_eq!(
        h.wall.groups().group_of(&t3).as_deref(),
        Some(right.as_str())
    );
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

    // 2. In a column: Cmd+Enter is the focused terminal alone; Cmd+Shift+Enter
    // maximizes the column; Cmd+Enter from there is the terminal alone and,
    // again, back to the column.
    h.key_press("d", "KeyD", MODS_META);
    let t2 = "t2".to_owned();
    h.settle();
    let gid = h.wall.groups().group_of(&t2).expect("a column");

    h.key_press("Enter", "Enter", MODS_META);
    h.settle();
    let sfs = h.frame();
    assert_eq!(
        sfs.fullscreen_backdrop.as_ref().map(|b| b.target.as_str()),
        Some(t2.as_str())
    );
    h.key_press("Enter", "Enter", MODS_META);
    h.settle();
    assert!(!h.wall.fullscreen().active());

    h.key_press("Enter", "Enter", MODS_META_SHIFT);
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

    // Zoom into the focused terminal (t2) alone with Cmd+Enter.
    h.key_press("Enter", "Enter", MODS_META);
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

    // Cmd+Enter again returns to the maximized column.
    h.key_press("Enter", "Enter", MODS_META);
    h.settle();
    assert_eq!(
        h.frame().fullscreen_backdrop.as_ref().map(|b| b.mode),
        Some(FullscreenMode::Group)
    );

    // Cmd+Shift+Enter (or Cmd+F) leaves to the canvas.
    h.key_press("f", "KeyF", MODS_META);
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
        h.run_ok(&format!("wall.group.layout {gid} tabs"));
        h.run_ok(&format!("wall.group.rename {gid} work"));
        h.settle();

        // Focus t1 and maximize its column so maximize persists across restart too.
        h.run_ok(&format!("terminal.focus {t1}"));
        h.key_press("Enter", "Enter", MODS_META_SHIFT);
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
        Some(GroupLayout::Tabs)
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

    // Leaving the adopted maximize returns cleanly to the canvas.
    h2.key_press("Enter", "Enter", MODS_META_SHIFT);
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

    // `wall.pane down` moves focus from t1 to t2, below it in its column.
    h.run_ok(&format!("terminal.focus {t1}"));
    assert_eq!(h.wall.focused_id(), Some(t1.as_str()));
    h.run_ok("wall.pane down");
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
    h.run_ok(&format!("wall.maximize on {gid}"));
    h.settle();
    let f_fs = h.frame();
    assert!(
        f_fs.groups.iter().all(|g| !g.hovered),
        "fullscreen must not report any group header as hovered"
    );
}

#[test]
fn frame_fullscreen_backdrop_exposes_opacity_and_cutouts_for_single_stack_and_tabs() {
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
    h.run_ok(&format!("wall.fullscreen on {t1}"));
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
    h.run_ok(&format!("wall.maximize on {gid}"));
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

    // 3. A maximized tabs column: one cutout, its shown tab's window.
    h.run_ok(&format!("wall.group.layout {gid} tabs"));
    h.run_ok(&format!("wall.maximize on {gid}"));
    h.settle();
    let f_tabs = h.frame();
    let veil_tabs = f_tabs
        .fullscreen_backdrop
        .as_ref()
        .expect("tabs maximize backdrop");
    assert_eq!(veil_tabs.cutouts.len(), 1, "one tab shown, one cutout");
    assert!(f_tabs.terminals.iter().all(|t| t.id == t1));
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
    // A loose third far to the right: the wall is wide, so width bounds the fit.
    let t3 = h.spawn();
    let r = h.wall.terminal_rect(&t1).expect("t1");
    h.run_ok(&format!(
        "terminal.move {t3} {} {}",
        r.max_x + 300.0,
        r.max_y
    ));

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

    h.run_ok(&format!("wall.maximize on {gid}"));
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
    h.run_ok(&format!("wall.maximize on {gid}"));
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
    h.run_ok("wall.group.layout g-1 stack");
    h.run_ok(&format!("wall.group {t2} {t3}"));
    h.run_ok("wall.group.layout g-2 stack");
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
    h.run_ok("wall.maximize on g-2");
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

    // Right: 2-pane horizontal split group `code` (diff | rust).
    h.run_ok(&format!("wall.group {t3} {t4}"));
    h.run_ok("wall.group.rename g-2 code");
    h.run_ok("wall.group.layout g-2 stack");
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

/// A team column with more members than `teamTabsOver` (3) opens as tabs,
/// once, as it crosses: stacked again by hand it stays a stack as it grows.
#[test]
fn a_team_column_past_team_tabs_over_turns_to_tabs_once() {
    let mut h = Harness::new();
    let fleet = [
        ("lead", ""),
        ("w1", "lead"),
        ("w2", "lead"),
        ("w3", "lead"),
        ("w4", "lead"),
    ];
    h.wall.set_bus_snapshot(Some(team_fleet(&fleet)), "");
    h.pump();
    for name in ["lead", "w1", "w2"] {
        appear_agent(&mut h, name);
    }
    let gid = team_group(&h, "lead").expect("lead's team");
    let layout = |h: &Harness| h.wall.groups().group(&gid).unwrap().layout;
    assert_eq!(layout(&h), GroupLayout::Stack, "three members: a stack");
    appear_agent(&mut h, "w3");
    assert_eq!(
        layout(&h),
        GroupLayout::Tabs,
        "four: past teamTabsOver, tabs"
    );
    // Tabs: one member drawn, a tab each, the lead's shown.
    let f = h.frame();
    let g = f.groups.iter().find(|g| g.id == gid).unwrap();
    assert_eq!(g.tabs.len(), 4);
    assert_eq!(f.terminals.len(), 1);
    assert_eq!(f.terminals[0].id, "gx-lead");

    h.run_ok(&format!("wall.column.tabs off {gid}"));
    appear_agent(&mut h, "w4");
    assert_eq!(
        h.wall.groups().group(&gid).unwrap().members.len(),
        5,
        "w4 joined"
    );
    assert_eq!(layout(&h), GroupLayout::Stack, "a person's stack stays");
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
    let ui_g = team_group(&h, "ui").expect("ui's team");
    let groups = h.wall.groups();
    assert_eq!(
        groups.group(&ui_g).unwrap().members,
        ["gx-ui", "gx-ui-helper"]
    );
    assert_eq!(
        team_group(&h, "lead"),
        None,
        "lead's own terminal alone (its sub-team beside it) makes no column"
    );
    assert_eq!(groups.group_of("gx-lead"), None);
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
    let reply = h.wall.run("wall.agents.teams");
    assert!(
        reply.text.contains("agent teams on · 1 team(s)"),
        "{}",
        reply.text
    );

    // A newly spawned agent of the lead's: the lead's column forms, lead first.
    appear_agent(&mut h, "db");
    let lead_g = team_group(&h, "lead").expect("lead's team");
    assert_eq!(
        h.wall.groups().group(&lead_g).unwrap().members,
        ["gx-lead", "gx-db"]
    );
    assert_eq!(
        log.steps_by("agent:lead@host-a").len(),
        1,
        "{:#?}",
        log.lines()
    );

    // The lead ends: its team keeps its column, the header says so.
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

    // A person takes db out: the column of one left dissolves, and the next
    // fleet read leaves db out.
    h.run_ok("wall.group.remove gx-db");
    assert_eq!(team_group(&h, "lead"), None);
    h.wall.set_bus_snapshot(Some(team_fleet(&fleet)), "");
    h.pump();
    assert_eq!(
        h.wall.groups().group_of("gx-db"),
        None,
        "a person's move out sticks"
    );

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
    let _ = h.wall.run(format!("wall.group.layout {gid} stack"));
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

    // 3. A column's frame widened while t1 is non-Live: t2 resizes, t1 stays frozen
    //    while down, and returning to Live reruns the column's layout to widen t1.
    let _ = h.wall.run(format!("wall.group {t1} {t2}"));
    let gid = h.wall.model().store().group_of(t1).unwrap().to_owned();
    let _ = h.wall.run(format!("wall.group.layout {gid} stack"));
    h.run_ok("wall.fit");
    h.settle();
    h.wall.drain_effects();

    let r1_before = h.wall.terminal_rect(t1).expect("r1");
    let cols1_before = h.wall.model().terminal(t1).unwrap().cols;
    let frame = h
        .frame()
        .groups
        .iter()
        .find(|g| g.id == gid)
        .expect("column frame")
        .frame_rect;
    let divider_pt = Point::new(
        (frame.max_x + r1_before.max_x) * 0.5,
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
        "a frame drag must not resize non-live t1: {:?}",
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
        .expect("returning to Live must rerun the column's layout and resize t1");
    assert!(
        widened_cols > cols1_before,
        "returning to Live after widening the column should widen t1 ({cols1_before} -> {widened_cols})"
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
    let reply = h1.wall.run(format!("wall.group.layout {gid} stack"));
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
    let _ = wall.run(format!("wall.maximize on {gid}"));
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
fn remote_agent_joins_its_team_column_by_default_and_release_dissolves_it() {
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

    // Direct `<host>/agents/agent-<name>` ids are recognized by `title_parts` and land in
    // their team's column automatically because `agentTeams` defaults to true: sub leads
    // its own column (sub, leaf); lead, alone beside it, makes none.
    let sub_gid = h
        .wall
        .groups()
        .group_of(remote_leaf_id)
        .expect("leaf should be grouped under sub's team");
    assert_eq!(
        h.wall.groups().group(&sub_gid).unwrap().members,
        [remote_sub_id, remote_leaf_id]
    );
    assert_eq!(h.wall.groups().group_of(lead_id), None);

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
    assert!(
        h.wall.groups().group(&sub_gid).is_none(),
        "a team column left with one member dissolves when the other is released"
    );
    assert!(h.wall.release_terminal(remote_sub_id));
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

    // Vacant Attach wears none (nobody holds its size); Watch sets can_take=false; Own
    // hides the badge.
    assert!(h.wall.terminal_owner(t1, None));
    let bar_vacant = h
        .frame()
        .title_bars
        .into_iter()
        .find(|b| b.terminal_id == t1)
        .unwrap();
    assert_eq!(bar_vacant.owner_badge, None);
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

    // 3. A column's layout previews `box_size` while keeping `pty` read-only (a
    //    wider t2 below widens t1's cell); refusal snaps `box_size` cleanly
    //    back to confirmed durable (80, 24).
    let split = h.wall.run("wall.split down t1");
    assert!(!split.is_err(), "{}", split.text);
    let split_request = spawn_request(&h.wall.drain_effects());
    h.wall
        .terminal_appeared(TerminalAppeared::new("t2", 100, 24).answering(split_request));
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
fn a_column_resizes_on_every_add_path_and_restores_on_remove() {
    let mut h = Harness::new();
    h.run_ok("wall.snap off");
    let t1 = h.spawn();
    let t2 = h.spawn();
    let t3 = h.spawn();
    let t4 = h.spawn();
    let t5 = h.spawn();
    let t6 = h.spawn();

    // 1. A 2-terminal column: adding t3 via `wall.group.add` adds a 3rd row and grows its
    //    height proportionally without crushing t1/t2's row count; removing t3 & t4 shrinks
    //    it back to its exact 2-row height.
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
        f_three.height() > f_two.height() * 1.4,
        "adding a 3rd terminal to a 2-row column must grow its height: {f_two:?} -> {f_three:?}"
    );
    assert!(
        h.wall.terminal(&t1).unwrap().rows.abs_diff(rows_before) <= 1,
        "existing member rows must not be crushed when a new row is added"
    );
    assert!(h.wall.terminal(&t3).unwrap().rows.abs_diff(rows_before) <= 1);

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
    assert!(h.wall.terminal(&t4).unwrap().rows.abs_diff(rows_before) <= 1);

    // Removing t3 & t4 shrinks g1 cleanly back to its 2-row height.
    h.run_ok(&format!("wall.group.remove {t3} {t4}"));
    let f_back = frame_of(&mut h, &g1).frame_rect;
    assert!(
        (f_back.height() - f_two.height()).abs() < 1e-6,
        "removing the added members must restore the 2-row height: {f_two:?} vs {f_back:?}"
    );

    // 3. A 1-terminal column: adding t6 grows height to 2 rows instead of crushing both.
    h.run_ok(&format!("wall.group {t5}"));
    let g2 = h.wall.groups().group_of(&t5).expect("g2");
    let f_one = frame_of(&mut h, &g2).frame_rect;
    let rows_t5 = h.wall.terminal(&t5).unwrap().rows;
    h.run_ok(&format!("wall.group.add {g2} {t6}"));
    let f_one_plus = frame_of(&mut h, &g2).frame_rect;
    assert!(
        f_one_plus.height() > f_one.height() * 1.5,
        "adding a 2nd terminal to a column of one must grow its height: {f_one:?} -> {f_one_plus:?}"
    );
    assert_eq!(h.wall.terminal(&t5).unwrap().rows, rows_t5);
    assert_eq!(h.wall.terminal(&t6).unwrap().rows, rows_t5);
}

#[test]
fn non_owner_attach_agents_in_team_group_resize_group_and_fit_without_overlap_or_take() {
    use wall_core::conn::Role;

    let mut h = Harness::new();
    assert!(h.wall.config().agent_teams);
    // Four members stay a stack (past `teamTabsOver` they would be tabs).
    h.run_ok("wall.config teamTabsOver 9");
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
        "team column must grow for the 3rd and 4th Attach agents: {f2:?} -> {f4:?}"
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
    h.run_ok(&format!("terminal.resize {own} 60 20"));
    h.settle();
    let att = "gx-split-attach";
    h.screens.insert(att.to_owned(), Screen::new(100, 30));
    h.wall
        .terminal_appeared(TerminalAppeared::new(att, 100, 30).with_role(Role::Attach));
    h.wall.drain_effects();
    h.run_ok(&format!("wall.group {own}"));
    let sgid = h.wall.groups().group_of(&own).expect("split seed");
    h.run_ok(&format!("wall.group.layout {sgid} stack"));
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
fn font_geometry_change_relays_out_both_columns_through_groups_owner() {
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
}

#[test]
fn exiting_fullscreen_keeps_grouped_non_owner_fitted_and_restores_standalone_non_owner() {
    use wall_core::conn::Role;

    let mut h = Harness::new();
    h.run_ok("wall.snap off");
    let own = h.spawn();
    // Narrower than the Attach panel, so a column of the two squeezes it.
    h.run_ok(&format!("terminal.resize {own} 60 20"));
    h.settle();
    let att = "gx-fs-attach";
    h.screens.insert(att.to_owned(), Screen::new(100, 30));
    h.wall
        .terminal_appeared(TerminalAppeared::new(att, 100, 30).with_role(Role::Attach));
    h.wall.drain_effects();

    h.run_ok(&format!("wall.group {own}"));
    let sgid = h.wall.groups().group_of(&own).expect("split seed");
    h.run_ok(&format!("wall.group.layout {sgid} stack"));
    h.run_ok(&format!("wall.group.add {sgid} {att}"));
    h.wall.drain_effects();
    let fitted_before = h.wall.model().terminal(att).unwrap().box_size();
    assert!(fitted_before.0 < 100);

    // Enter fullscreen on the split group AND on the pane alone, then exit fullscreen:
    // `restore_box_to_durable` must run BEFORE `Groups::relayout` so `att` stays fitted in its pane.
    for cmd in [
        format!("wall.maximize on {sgid}"),
        format!("wall.fullscreen on {att}"),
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
fn non_owner_box_restores_on_leaving_a_column_and_group_transfer() {
    use wall_core::conn::Role;

    let mut h = Harness::new();
    h.run_ok("wall.snap off");
    let own = h.spawn();
    // Narrower than the Attach panel, so a column of the two squeezes it.
    h.run_ok(&format!("terminal.resize {own} 60 20"));
    h.settle();
    let t_free = h.spawn();
    let t_new = h.spawn();
    let att = "gx-transfer-attach";
    h.screens.insert(att.to_owned(), Screen::new(100, 30));
    h.wall
        .terminal_appeared(TerminalAppeared::new(att, 100, 30).with_role(Role::Attach));
    h.wall.drain_effects();
    let durable_w = h.wall.terminal_rect(att).unwrap().width();

    // (a) Taking a non-owner out of its column restores its box to durable.
    h.run_ok(&format!("wall.group {own}"));
    let g1 = h.wall.groups().group_of(&own).expect("g1");
    h.run_ok(&format!("wall.group.add {g1} {att}"));
    assert!(h.wall.model().terminal(att).unwrap().box_size().0 < 100);
    h.run_ok(&format!("wall.group.remove {att}"));
    let att_ff = h.wall.model().terminal(att).unwrap();
    assert_eq!(
        att_ff.box_size(),
        (100, 30),
        "leaving its column must restore non-owner box to durable"
    );
    assert_eq!(att_ff.fit_ratio(), 1.0);

    // (b) Moving a fitted non-owner from a narrow column into a wide one restores its box.
    if let Some(g1) = h.wall.groups().group_of(&own) {
        h.run_ok(&format!("wall.ungroup {g1}"));
    }
    h.run_ok(&format!("wall.group {own}"));
    let g_small = h.wall.groups().group_of(&own).expect("g_small");
    h.run_ok(&format!("wall.group.layout {g_small} stack"));
    h.run_ok(&format!("wall.group.add {g_small} {att}"));
    assert!(h.wall.model().terminal(att).unwrap().box_size().0 < 100);
    h.run_ok(&format!("wall.group {t_free}"));
    let g_free = h.wall.groups().group_of(&t_free).expect("g_free");
    h.run_ok(&format!("wall.group.layout {g_free} stack"));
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
    // (g_small, left with `own` alone when att moved, dissolved.)
    assert!(h.wall.groups().group(&g_small).is_none());
    h.run_ok(&format!("wall.group {own}"));
    let g_own = h.wall.groups().group_of(&own).expect("g_own");
    h.run_ok(&format!("wall.group.add {g_own} {att}"));
    assert!(h.wall.model().terminal(att).unwrap().box_size().0 < 100);
    h.run_ok(&format!("wall.group {att} {t_new}"));
    let g_new = h.wall.groups().group_of(att).expect("g_new");
    let att_new = h.wall.model().terminal(att).unwrap();
    assert_eq!(
        att_new.box_size(),
        (100, 30),
        "a new column taking a non-owner from another must measure its durable 100x30 box"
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
        new_w >= durable_w,
        "a new column {new_w} must fit the full durable width ({durable_w})"
    );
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
fn boot_restore_pruning_members_of_a_column_keeps_its_width_and_row_height() {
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
    let frame_of = |h: &mut Harness| {
        h.frame()
            .groups
            .into_iter()
            .find(|g| g.id == gid)
            .map(|g| g.frame_rect)
    };

    // Case A: t2 dies -> [t1, t3, t4], three rows of the same height, as wide.
    let mut h_a = Harness::with_storage(storage.clone(), "prune-row1", WallOptions::default());
    h_a.wall.set_live_terminals(&["t1", "t3", "t4"]);
    for id in ["t1", "t3", "t4"] {
        h_a.wall
            .terminal_appeared(TerminalAppeared::adopted(id, saved_size.0, saved_size.1));
    }
    h_a.pump();
    let frame_a = frame_of(&mut h_a).expect("frame A");
    assert!(
        (frame_a.width() - saved_w).abs() < 1e-6,
        "pruning t2 must keep the column's width: saved={saved_w} got={}",
        frame_a.width()
    );
    let share = frame_a.height() / saved_h;
    assert!(
        (0.65..0.85).contains(&share),
        "pruning t2 leaves 3 of 4 rows: saved={saved_h} got={}",
        frame_a.height()
    );
    assert!(
        h_a.wall.terminal("t1").unwrap().rows.abs_diff(saved_size.1) <= 1,
        "t1 rows must not be crushed: saved={} got={}",
        saved_size.1,
        h_a.wall.terminal("t1").unwrap().rows
    );

    // Case B: t2 and t4 die -> [t1, t3], two rows.
    let mut h_b = Harness::with_storage(storage.clone(), "prune-row1", WallOptions::default());
    h_b.wall.set_live_terminals(&["t1", "t3"]);
    for id in ["t1", "t3"] {
        h_b.wall
            .terminal_appeared(TerminalAppeared::adopted(id, saved_size.0, saved_size.1));
    }
    h_b.pump();
    let frame_b = frame_of(&mut h_b).expect("frame B");
    assert!((frame_b.width() - saved_w).abs() < 1e-6);
    let share = frame_b.height() / saved_h;
    assert!((0.4..0.6).contains(&share), "two of four rows: {share}");

    // Case C: t2, t3, t4 die -> t1 alone: the column dissolves into a lone terminal.
    let mut h_c = Harness::with_storage(storage, "prune-row1", WallOptions::default());
    h_c.wall.set_live_terminals(&["t1"]);
    h_c.wall
        .terminal_appeared(TerminalAppeared::adopted("t1", saved_size.0, saved_size.1));
    h_c.pump();
    assert_eq!(
        frame_of(&mut h_c),
        None,
        "a column left with one member dissolves"
    );
    assert_eq!(h_c.wall.groups().group_of("t1"), None);
}

#[test]
fn boot_restore_adopts_fullscreen_before_group_relayout_without_canvas_resize() {
    // Case A: 1-member column saved maximized -> adopting t1 at its saved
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
        h1.run_ok(&format!("wall.maximize on {gid}"));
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
    assert!(
        h_a.wall.fullscreen().maximized(),
        "a column of one maximizes as a column"
    );

    // Case B: 2-member column [t1, t2] where t2 (adopted second) was saved in
    // fullscreen (`wall.fullscreen`) -> adopting t1 then t2 must adopt solo fullscreen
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
        h1.run_ok(&format!("wall.fullscreen on {t2}"));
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
    h.run_ok(&format!("wall.group.layout {gid} stack"));
    assert_eq!(
        h.wall.groups().group(&gid).expect("group").layout,
        GroupLayout::Stack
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

/// The rows with each desktop shown by its panes, column by column, top to bottom
/// (`t1+t2` for a desktop of two): a one-pane desktop reads as its terminal.
fn pane_rows(h: &Harness) -> Vec<Vec<String>> {
    rows_of(h)
        .into_iter()
        .map(|row| row.into_iter().map(|d| panes_of(h, &d)).collect())
        .collect()
}

/// Desktop `gid`'s panes, column by column, joined by `+`.
fn panes_of(h: &Harness, gid: &str) -> String {
    h.wall
        .groups()
        .desktop(gid)
        .map(|d| d.pane_ids().cloned().collect::<Vec<_>>().join("+"))
        .unwrap_or_else(|| gid.to_owned())
}

/// The desktop pane `id` is in.
fn desk_of(h: &Harness, id: &str) -> String {
    h.wall.groups().group_of(id).expect("in a desktop")
}

/// Each unit's box on the rows (a desktop's whole strip), by its first pane.
fn unit_rect_of(h: &Harness, pane: &str) -> Rect {
    let gid = desk_of(h, pane);
    h.wall
        .strips_view()
        .rows
        .iter()
        .flat_map(|r| r.units.iter())
        .find(|u| u.id == gid)
        .expect("a unit on the rows")
        .rect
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
    // Each a desktop of its own, on one row.
    assert_eq!(pane_rows(&h), [ids_of(&[t1, t2, t3, t4])]);
    let gap = h.wall.config().arrange_gap;
    for pair in [t1, t2, t3, t4].windows(2) {
        let (a, b) = (unit_rect_of(&h, pair[0]), unit_rect_of(&h, pair[1]));
        assert!(
            (a.max_y - b.max_y).abs() < 1e-6,
            "tops aligned: {a:?} {b:?}"
        );
        assert!(
            (b.min_x - (a.max_x + gap)).abs() < 1e-6,
            "{} then {}, a gap apart: {a:?} {b:?}",
            pair[0],
            pair[1]
        );
    }

    // A new terminal with t2 focused is a desktop right of t2's: t1 and t2 stay, t3
    // and t4 move right by its width and a gap, and nothing moves up or down.
    h.run_ok(&format!("wall.focus {t2}"));
    let before = positions_of(&h, &[t1, t2, t3, t4]);
    let t5 = h.spawn();
    assert_eq!(pane_rows(&h), [ids_of(&[t1, t2, &t5, t3, t4])]);
    let after = positions_of(&h, &[t1, t2, t3, t4]);
    assert_eq!(
        after[..2],
        before[..2],
        "left of the new one, nothing moves"
    );
    let w5 = unit_rect_of(&h, &t5).width();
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
        "entering t1's desktop zoomed"
    );
    h.run_ok("wall.arrange");
    assert_eq!(positions_of(&h, &[t1, t2, &t5, t3, t4]), once);

    // ⌘3 enters the third desktop on the row.
    h.run_ok("wall.go 3");
    assert_eq!(h.wall.focused_id(), Some(t5.as_str()));
    h.run_ok("wall.desk.leave");

    // On the canvas, a terminal nobody asked for is a desktop right of the focused
    // one's; the camera stays.
    h.settle();
    let pose = h.wall.camera().pose();
    h.wall
        .terminal_appeared(TerminalAppeared::new("t9", 80, 24));
    h.pump();
    h.settle();
    assert_eq!(h.wall.camera().pose(), pose, "the camera stays put");
    assert_eq!(h.wall.focused_id(), Some(t5.as_str()));
    assert_eq!(pane_rows(&h), [ids_of(&[t1, t2, &t5, "t9", t3, t4])]);

    // Closing one closes the gap.
    let t3_at = h.wall.terminal(t3).expect("t3").position;
    h.run_ok("wall.close t9");
    h.pump();
    assert!(h.wall.terminal(t3).expect("t3").position.x < t3_at.x);
    assert_eq!(pane_rows(&h), [ids_of(&[t1, t2, &t5, t3, t4])]);
}

/// `wall.strip.focus`: left and right along the row of desktops, first and last, up
/// and down to the next row; the camera pans the least it must and keeps clear of the
/// UI on the left.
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
    // Every unit in view (a fit): stepping along the row moves no camera.
    h.run_ok("wall.fit");
    h.settle();
    let pose = h.wall.camera().pose();
    for id in [t1, t2, t3, t4, t5] {
        assert!(in_view(&h, id), "{id} in view after the fit");
    }
    h.run_ok("wall.strip.focus left");
    h.settle();
    assert_eq!(h.wall.focused_id(), Some(t4));
    h.run_ok("wall.strip.focus right");
    h.settle();
    assert_eq!(h.wall.focused_id(), Some(t5));
    assert_eq!(h.wall.camera().pose(), pose, "in view already: no pan");
    h.run_ok("wall.strip.focus first");
    assert_eq!(h.wall.focused_id(), Some(t1));
    h.run_ok("wall.strip.focus last");
    assert_eq!(h.wall.focused_id(), Some(t5));

    // Two rows of desktops: t5's moved below. Down goes to the row below, up comes
    // back to the desktop nearest across.
    h.run_ok(&format!("wall.focus {t5}"));
    h.run_ok("wall.strip.move down");
    assert_eq!(pane_rows(&h), [ids_of(&[t1, t2, t3, t4]), ids_of(&[t5])]);
    h.run_ok(&format!("wall.focus {t1}"));
    h.run_ok("wall.strip.focus down");
    assert_eq!(h.wall.focused_id(), Some(t5), "the row below");
    h.run_ok("wall.strip.focus up");
    assert_eq!(h.wall.focused_id(), Some(t1), "back up, nearest across");

    // ⌘→ and ⌘End are the strip verbs on the canvas.
    let mods = Mods {
        meta: true,
        ..MODS_NONE
    };
    h.key_press("ArrowRight", "ArrowRight", mods);
    assert_eq!(h.wall.focused_id(), Some(t2));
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

/// `wall.strip.move`, float, sort, of desktops on the canvas; and undo puts a move back.
#[test]
fn strips_move_float_and_sort_desktops_and_undo_puts_a_move_back() {
    let mut h = strips_on();
    h.wall.set_history(Box::<StackUndo>::default());
    let ids: Vec<String> = (0..3).map(|_| h.spawn()).collect();
    let [t1, t2, t3] = [&ids[0], &ids[1], &ids[2]].map(String::as_str);
    let at_first = positions_of(&h, &[t1, t2, t3]);

    h.run_ok(&format!("wall.focus {t1}"));
    h.run_ok("wall.strip.move right");
    assert_eq!(pane_rows(&h), [ids_of(&[t2, t1, t3])]);
    let moved = positions_of(&h, &[t1, t2, t3]);
    assert!(moved[0].x > moved[1].x, "t1 now right of t2");
    h.run_ok("wall.undo");
    assert_eq!(pane_rows(&h), [ids_of(&[t1, t2, t3])]);
    assert_eq!(positions_of(&h, &[t1, t2, t3]), at_first);

    // Down past the last row makes a row; up brings it back.
    h.run_ok(&format!("wall.focus {t3}"));
    h.run_ok("wall.strip.move down");
    assert_eq!(pane_rows(&h), [ids_of(&[t1, t2]), ids_of(&[t3])]);
    assert!(h.wall.terminal(t3).expect("t3").position.y < at_first[0].y);
    assert_eq!(h.wall.strips_view().rows[1].id, "row:1");
    // Up again, it lands in the slot over where it stands: row:1 starts at the
    // rows' left edge, so first.
    h.run_ok("wall.strip.move up");
    assert_eq!(pane_rows(&h), [ids_of(&[t3, t1, t2])]);
    h.run_ok("wall.strip.move right");
    h.run_ok("wall.strip.move right");
    assert_eq!(pane_rows(&h), [ids_of(&[t1, t2, t3])]);

    // Float: off the rows, and it stays where it is; back on, it has a slot again.
    h.run_ok(&format!("wall.focus {t3}"));
    h.run_ok("wall.strip.float");
    let d3 = desk_of(&h, t3);
    let view = h.wall.strips_view();
    assert!(view.floating.iter().any(|u| u.id == d3));
    assert!(view.rows.iter().all(|r| r.units.iter().all(|u| u.id != d3)));
    h.run_ok("wall.strip.float off");
    assert!(pane_rows(&h)[0].iter().any(|u| u == t3));

    // Sort: names in order, once.
    h.run_ok(&format!("wall.rename {t1} zz"));
    h.run_ok("wall.strip.sort");
    assert_eq!(pane_rows(&h), [ids_of(&[t2, t3, t1])], "zz sorts last");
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
    assert_eq!(pane_rows(&h), [ids_of(&[t1, t4, t2, t3])]);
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
    assert!(
        view.floating.iter().any(|u| u.id == desk_of(&h, t3)),
        "t3's desktop floats"
    );
    assert_eq!(pane_rows(&h), [ids_of(&[t1, t4, t2])]);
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
    assert_eq!(pane_rows(&h), [ids_of(&[t1, t2, t3])]);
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

    // The store keeps the rows of desktops.
    let [d1, d2, d3] = [t1, t2, t3].map(|t| desk_of(&h, t));
    let again = Harness::with_storage(storage, "test", opts());
    let view = again.wall.strips_view();
    assert!(view.rows.is_empty(), "no terminals yet: no units");
    let rows = again.wall.store().strips().rows.clone();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].slots, [d1, d3, d2]);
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
/// preferring an exact unit-id match over 1-based reading-order numbering while still
/// refusing unknown or hidden ids.
#[test]
fn wall_go_by_unit_id_focuses_and_frames_group_or_terminal() {
    let mut h = strips_on();
    let t1 = h.spawn();
    let t2 = h.spawn();
    let t3 = h.spawn();
    h.run_ok(&format!("wall.group {t1} {t2}"));
    let gid = h.wall.groups().ids().into_iter().next().expect("group id");
    // Mount a lone terminal whose id is numeric `"2"` at slot 3 (after `gid` and `t3`).
    h.screens.insert("2".to_owned(), Screen::new(80, 24));
    h.wall.terminal_appeared(TerminalAppeared::new("2", 80, 24));
    h.pump();
    let view = h.wall.strips_view();
    assert!(
        view.rows.len() == 1 && view.floating.is_empty(),
        "expected 1 real row and no floating fallback, got {view:?}"
    );
    assert_eq!(
        pane_rows(&h),
        vec![vec![gid.clone(), t3.clone(), "2".into()]]
    );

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

    // Exact unit id wins over reading-order number: `"2"` is unit 3, NOT unit 2 (`t3`).
    let reply = h.wall.run("wall.go 2");
    assert!(!reply.is_err(), "{}", reply.text);
    assert_eq!(
        h.wall.focused_id(),
        Some("2"),
        "wall.go 2 must prefer exact unit id '2' over 2nd unit ({t3})"
    );

    // When no unit has that id, numeric argument still resolves by 1-based reading order.
    let reply = h.wall.run("wall.go 1");
    assert!(!reply.is_err(), "{}", reply.text);
    assert_eq!(
        h.wall
            .groups()
            .group_of(h.wall.focused_id().expect("focused")),
        Some(gid.clone())
    );

    // A numeric terminal inside a group is a member, not a unit id: `wall.go 3` resolves
    // to the 3rd unit (`"2"`), not member `"3"` inside `gid`.
    h.screens.insert("3".to_owned(), Screen::new(80, 24));
    h.wall.terminal_appeared(TerminalAppeared::new("3", 80, 24));
    h.run_ok(&format!("wall.group.add {gid} 3"));
    h.pump();
    assert_eq!(
        pane_rows(&h),
        vec![vec![gid.clone(), t3.clone(), "2".into()]]
    );
    let reply = h.wall.run("wall.go 3");
    assert!(!reply.is_err(), "{}", reply.text);
    assert_eq!(
        h.wall.focused_id(),
        Some("2"),
        "wall.go 3 must jump to unit 3 ('2'), not grouped member '3'"
    );

    // Unknown and hidden units are refused.
    assert!(h.wall.run("wall.go nonexistent").is_err());
    h.run_ok(&format!("wall.hide {t3}"));
    assert!(h.wall.run(format!("wall.go {t3}")).is_err());
    assert!(h.wall.run("wall.go 0").is_err());
    assert!(h.wall.run("wall.go").is_err());
}

/// Attention: with `strips = true`, `StripsView` populates real rows, marks units
/// holding a waiting agent (`UnitView.attention`), ignores non-waiting agents and stale
/// feeds, and `wall.attention next|prev` (`⌘J` / `⌘⇧J`) cycles waiting terminals in
/// `StripsView` row order.
#[test]
fn attention_fills_strips_view_and_cycles_waiting_agents_in_row_order() {
    let mut h = strips_on();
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

    // Put beta (processing) and gamma (waiting) in one stack column: the column wears attention.
    h.run_ok("wall.group gx-beta gx-gamma");
    h.pump();
    let gid = h.wall.groups().ids().into_iter().next().expect("group");

    let view = h.wall.strips_view();
    assert!(
        view.rows.len() == 3 && view.floating.is_empty(),
        "expected 3 real strip rows (host:, host:remote, shells) with no floating fallback, got rows={:?} floating={}",
        view.rows.iter().map(|r| &r.id).collect::<Vec<_>>(),
        view.floating.len()
    );
    let row_ids: Vec<&str> = view.rows.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(row_ids, vec!["host:", "host:remote", "shells"]);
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

/// Waiting agent on an inactive tab of a `Tabs` column (with `strips = true`):
/// the column wears `UnitView.attention` in `StripsView`, and `⌘J` / `⌘⇧J`
/// (`wall.attention`) focuses the waiting agent and switches the active tab to it.
#[test]
fn attention_reaches_waiting_agent_on_hidden_tab_in_tabs_column() {
    let mut h = strips_on();
    let make_agent = |name: &str, status: &str| wall_core::bus::AgentRecord {
        name: name.to_owned(),
        host: Some("local".to_owned()),
        live: true,
        host_reachable: true,
        status: Some(status.to_owned()),
        ..Default::default()
    };
    let snap = wall_core::bus::AgentsSnapshot {
        host: Some("local".to_owned()),
        agents: vec![
            make_agent("lead", "processing"),
            make_agent("worker1", "idle"),
            make_agent("worker2", "waiting"),
        ],
        ..Default::default()
    };
    h.wall.set_bus_snapshot(Some(snap), "");
    for id in ["gx-lead", "gx-worker1", "gx-worker2"] {
        h.screens.insert(id.to_owned(), Screen::new(80, 24));
        h.wall.terminal_appeared(TerminalAppeared::new(id, 80, 24));
    }
    let shell = h.spawn();
    h.run_ok("wall.group gx-lead gx-worker1 gx-worker2");
    let gid = h.wall.groups().ids().into_iter().next().expect("group");
    h.run_ok(&format!("wall.group.layout {gid} tabs"));
    h.run_ok("wall.focus gx-lead");
    h.pump();
    h.settle();

    // Confirm real rows and that gx-worker2 is currently on an inactive (hidden) tab.
    let view = h.wall.strips_view();
    assert!(
        view.rows.len() == 2 && view.floating.is_empty(),
        "expected 2 real rows (host:, shells), got rows={:?} floating={}",
        view.rows.iter().map(|r| &r.id).collect::<Vec<_>>(),
        view.floating.len()
    );
    let shown_before: Vec<String> = h.frame().terminals.iter().map(|t| t.id.clone()).collect();
    assert!(
        shown_before.iter().any(|id| id == "gx-lead")
            && !shown_before.iter().any(|id| id == "gx-worker2"),
        "gx-worker2 must be on an inactive tab before attention jump: {shown_before:?}"
    );

    let col_unit = view
        .units()
        .find(|u| u.id == gid)
        .expect("tabs column in strips_view");
    assert!(
        col_unit.attention,
        "tabs column holding a waiting agent on an inactive tab must wear attention"
    );

    // ⌘J from the shell reaches gx-worker2 and exposes its tab.
    h.run_ok(&format!("wall.focus {shell}"));
    let mods = wall_core::chord::chord_mods();
    h.key_press("j", "KeyJ", mods);
    h.settle();
    assert_eq!(h.wall.focused_id(), Some("gx-worker2"));
    let shown_after: Vec<String> = h.frame().terminals.iter().map(|t| t.id.clone()).collect();
    assert!(
        shown_after.iter().any(|id| id == "gx-worker2"),
        "⌘J must switch the tabs column to show gx-worker2: {shown_after:?}"
    );

    // Put lead back active, focus shell, and verify ⌘⇧J (`prev`) also reaches gx-worker2.
    h.run_ok("wall.focus gx-lead");
    h.run_ok(&format!("wall.focus {shell}"));
    let shift_mods = Mods {
        shift: true,
        ..mods
    };
    h.key_press("J", "KeyJ", shift_mods);
    h.settle();
    assert_eq!(h.wall.focused_id(), Some("gx-worker2"));
}

/// `wall.pan <x> <y>` centers `StripsView.viewport` (beside `ui_covers_left`) on `(x, y)`.
#[test]
fn wall_pan_centers_viewport_beside_left_ui() {
    let mut h = strips_on();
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

/// Overview (`wall.overview toggle`, `⌘O`) with `strips = true` and multiple real rows:
/// saves camera, fits every row, `Esc` / `⌘O` restores saved camera without forwarding
/// `Esc` to terminals, and clicking a unit focuses+frames it and leaves overview.
#[test]
fn overview_saves_camera_restores_on_esc_and_o_and_picks_unit_on_click() {
    let mut h = strips_on();
    // Empty wall refuses overview.
    assert!(h.wall.run("wall.overview on").is_err());
    assert!(!h.wall.in_overview());

    // Build two real rows: local agent column on `host:` plus two shells on `shells`.
    let make_agent = |name: &str| wall_core::bus::AgentRecord {
        name: name.to_owned(),
        host: Some("local".to_owned()),
        live: true,
        host_reachable: true,
        status: Some("idle".to_owned()),
        ..Default::default()
    };
    let snap = wall_core::bus::AgentsSnapshot {
        host: Some("local".to_owned()),
        agents: vec![make_agent("a1"), make_agent("a2")],
        ..Default::default()
    };
    h.wall.set_bus_snapshot(Some(snap), "");
    for id in ["gx-a1", "gx-a2"] {
        h.screens.insert(id.to_owned(), Screen::new(80, 24));
        h.wall.terminal_appeared(TerminalAppeared::new(id, 80, 24));
    }
    let t3 = h.spawn();
    let t4 = h.spawn();
    h.run_ok("wall.group gx-a1 gx-a2");
    h.pump();
    let view = h.wall.strips_view();
    assert!(
        view.rows.len() == 2 && view.floating.is_empty(),
        "overview test must exercise real strip rows, got rows={:?} floating={}",
        view.rows.iter().map(|r| &r.id).collect::<Vec<_>>(),
        view.floating.len()
    );

    h.run_ok(&format!("wall.reveal {t3}"));
    h.settle();
    let saved_pose = h.wall.camera().pose();
    assert_eq!(h.wall.focused_id(), Some(t3.as_str()));

    // ⌘O enters overview and zooms out to fit every unit across all rows.
    let mods = wall_core::chord::chord_mods();
    h.key_press("o", "KeyO", mods);
    assert!(h.wall.in_overview());
    h.settle();
    let overview_pose = h.wall.camera().pose();
    assert!(
        overview_pose.zoom < saved_pose.zoom * 0.9,
        "overview zoomed out: {overview_pose:?} vs {saved_pose:?}"
    );
    let ov_view = h.wall.strips_view();
    for u in ov_view.units() {
        assert!(
            u.rect.min_x >= ov_view.viewport.min_x - 1.0
                && u.rect.max_x <= ov_view.viewport.max_x + 1.0
                && u.rect.min_y >= ov_view.viewport.min_y - 1.0
                && u.rect.max_y <= ov_view.viewport.max_y + 1.0,
            "overview viewport {:?} must contain unit {} {:?}",
            ov_view.viewport,
            u.id,
            u.rect
        );
    }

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

    // Enter overview and click on the column unit (its member gx-a2): focuses gx-a2,
    // frames the column, and leaves overview.
    h.run_ok("wall.overview on");
    h.settle();
    let a2_rect = h.wall.terminal_rect("gx-a2").expect("gx-a2 rect");
    h.click_world(rect_center(a2_rect), MODS_NONE);
    assert!(!h.wall.in_overview());
    assert_eq!(h.wall.focused_id(), Some("gx-a2"));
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

/// Pressing `⌘O` (overview) then `⌘F` (maximize focused column) with `strips = true`
/// leaves overview so left-clicks and `Esc` inside the maximized terminal are not
/// hijacked by overview state.
#[test]
fn overview_then_maximize_chord_exits_overview_and_does_not_hijack_clicks_or_esc() {
    let mut h = strips_on();
    let t1 = h.spawn();
    let t2 = h.spawn();
    let t3 = h.spawn();
    h.run_ok(&format!("wall.group {t1} {t2}"));
    h.pump();
    let view = h.wall.strips_view();
    assert!(
        view.rows.len() == 1 && view.floating.is_empty(),
        "expected real strip row, got {view:?}"
    );
    h.run_ok(&format!("wall.reveal {t1}"));
    h.settle();

    let mods = wall_core::chord::chord_mods();
    h.key_press("o", "KeyO", mods);
    assert!(h.wall.in_overview());
    h.settle();

    // ⌘F enters maximize and MUST leave overview.
    h.key_press("f", "KeyF", mods);
    h.pump();
    h.settle();
    assert!(h.wall.fullscreen().active(), "⌘F must enter maximize");
    assert!(
        !h.wall.in_overview(),
        "entering maximize from overview (⌘O then ⌘F) must exit overview"
    );

    // Clicking inside the maximized terminal must not hijack the click as an overview pick.
    let pose_before_click = h.wall.camera().pose();
    let t1_rect = h.wall.terminal_rect(&t1).expect("t1 rect");
    h.click_world(rect_center(t1_rect), MODS_NONE);
    h.settle();
    assert!(
        h.wall.fullscreen().active(),
        "click inside maximized terminal must stay maximized"
    );
    assert_eq!(h.wall.focused_id(), Some(t1.as_str()));
    let pose_after_click = h.wall.camera().pose();
    assert!(
        (pose_after_click.x - pose_before_click.x).abs() < 1e-3
            && (pose_after_click.y - pose_before_click.y).abs() < 1e-3
            && (pose_after_click.zoom - pose_before_click.zoom).abs() < 1e-3,
        "click inside maximized terminal must not jump camera: {pose_after_click:?} vs {pose_before_click:?}"
    );

    // Escape reaches the maximized terminal rather than being swallowed by overview_exit.
    h.keys_sent.clear();
    h.key_press("Escape", "Escape", MODS_NONE);
    assert!(
        h.keys_sent
            .iter()
            .any(|(id, key)| id == &t1 && key.key == "Escape"),
        "Escape must reach maximized terminal {t1}, got {:?}",
        h.keys_sent
    );
    assert!(h.wall.fullscreen().active());
    let _ = t3;
}

/// Width presets (`wall.column.width next|prev`, `⌘R` / `⌘⇧R`, `columnWidths` knob)
/// with `strips = true`: resizes every member of the focused unit (lone terminal or
/// column) to that fraction of the view beside docked UI at reading zoom (`arrange_zoom`)
/// and reflows the strip row without overlapping neighbors.
#[test]
fn column_width_presets_cycle_and_resize_lone_terminal_and_group_members() {
    let mut h = strips_on();
    // Use a wide viewport so all three presets (1/3, 1/2, 2/3) are well above MIN_PANE_COLS.
    h.wall.set_viewport(2400.0, 1000.0, 1.0);
    let t1 = h.spawn();
    let t2 = h.spawn();
    let t3 = h.spawn();
    h.pump();
    let init_view = h.wall.strips_view();
    assert!(
        init_view.rows.len() == 1 && init_view.floating.is_empty(),
        "expected 1 real row with strips on, got {init_view:?}"
    );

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
        let r1 = h.wall.terminal_rect(&t1).expect("t1 rect");
        let r2 = h.wall.terminal_rect(&t2).expect("t2 rect");
        assert!(
            r1.max_x <= r2.min_x + 1e-6,
            "widening t1 on a strip row must push neighbor t2 right without overlap: {r1:?} vs {r2:?}"
        );
        widths.push(r1.width() / view_world_w);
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

    // A column of two members: resizing cycles the column's width and
    // resizes BOTH members!
    h.run_ok(&format!("wall.group {t2} {t3}"));
    let gid = h.wall.groups().ids().into_iter().next().expect("group id");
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

    // A tabs column: the shown tab takes the new width; another, shown, too.
    h.run_ok(&format!("wall.group.layout {gid} tabs"));
    h.resizes.clear();
    h.run_ok("wall.column.width next");
    assert!(
        h.resizes.iter().any(|(id, _, _)| id == &t2),
        "the shown tab is resized: {:?}",
        h.resizes
    );
    h.settle();
    h.run_ok(&format!("wall.focus {t3}"));
    h.settle();
    assert_eq!(
        h.wall.terminal(&t3).expect("t3").cols,
        h.wall.terminal(&t2).expect("t2").cols,
        "a tab shown later fills the same width"
    );
    h.run_ok(&format!("wall.focus {t2}"));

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

/// A store from before columns, its nested team on the wall again: every
/// group comes back a column (stacked, parents cleared), and the rows place
/// the once-nested column right after its old parent's.
#[test]
fn an_old_stores_nested_group_comes_back_a_column_right_of_its_old_parent() {
    let storage = SharedStorage::default();
    let doc = serde_json::json!({
        "positions": {
            "t1": { "x": 0.0, "y": 0.0 }, "t2": { "x": 0.0, "y": -40.0 },
            "t3": { "x": 600.0, "y": 0.0 }, "t4": { "x": 600.0, "y": -40.0 },
            "t5": { "x": 300.0, "y": 0.0 }
        },
        "groups": {
            "g-1": { "name": "team", "layout": "tile", "columns": 2, "gap": 2.0,
                     "members": ["t1", "t2"] },
            "g-2": { "name": "sub", "layout": "tile", "columns": 1, "gap": 2.0,
                     "members": ["t3", "t4"], "parent": "g-1" }
        }
    });
    storage
        .save("old-store", &serde_json::to_vec(&doc).unwrap())
        .unwrap();
    let mut h = Harness::with_storage(storage, "old-store", WallOptions::default());
    h.wall.set_live_terminals(&["t1", "t2", "t3", "t4", "t5"]);
    // t5 comes back before the once-nested group's terminals: placed by
    // arrival alone, g-2 would land after it.
    for id in ["t1", "t2", "t5", "t3", "t4"] {
        h.screens.insert(id.to_owned(), Screen::new(80, 24));
        h.wall
            .terminal_appeared(TerminalAppeared::adopted(id, 80, 24));
    }
    h.pump();
    h.settle();

    assert_eq!(h.wall.groups().ids(), ["g-1", "g-2"]);
    for gid in ["g-1", "g-2"] {
        let g = h.wall.groups().group(gid).unwrap();
        assert_eq!(g.layout, GroupLayout::Stack);
    }
    let row: Vec<String> = h.wall.strips_view().rows[0]
        .units
        .iter()
        .map(|u| u.id.clone())
        .collect();
    let at = |id: &str| row.iter().position(|u| u == id).expect("on the row");
    assert_eq!(at("g-2"), at("g-1") + 1, "{row:?}");
}

/// ⌘↓ / ⌘↑ (`wall.strip.focus down|up`) walk a column's members first, a tabs
/// column's hidden tabs included: the focus shows the tab it lands on.
#[test]
fn strip_focus_up_and_down_walks_a_tabs_columns_tabs() {
    let mut h = strips_on();
    let t1 = h.spawn();
    let t2 = h.spawn();
    let t3 = h.spawn();
    h.run_ok(&format!("wall.group {t1} {t2} {t3}"));
    let gid = h.wall.groups().group_of(&t1).expect("column");
    h.run_ok(&format!("wall.group.layout {gid} tabs"));
    h.run_ok(&format!("wall.focus {t1}"));
    h.settle();
    let shown = |h: &mut Harness| -> Vec<String> {
        h.frame().terminals.iter().map(|t| t.id.clone()).collect()
    };
    assert_eq!(shown(&mut h), std::slice::from_ref(&t1));

    h.key_press("ArrowDown", "ArrowDown", MODS_META);
    h.settle();
    assert_eq!(h.wall.focused_id(), Some(t2.as_str()));
    assert_eq!(
        shown(&mut h),
        std::slice::from_ref(&t2),
        "the tab focus landed on is shown"
    );
    h.key_press("ArrowDown", "ArrowDown", MODS_META);
    h.settle();
    assert_eq!(h.wall.focused_id(), Some(t3.as_str()));
    h.key_press("ArrowUp", "ArrowUp", MODS_META);
    h.key_press("ArrowUp", "ArrowUp", MODS_META);
    h.settle();
    assert_eq!(h.wall.focused_id(), Some(t1.as_str()));
    assert_eq!(shown(&mut h), std::slice::from_ref(&t1));
}

/// The options the scenario harness walls are made with, for a reopened store.
fn harness_opts() -> WallOptions {
    WallOptions {
        platform: Platform::Mac,
        geometry: CellGeometry {
            stride: Point::new(0.6, 1.2),
            padding: Point::new(0.4, 0.4),
            scale_z: 1.0,
        },
        ..Default::default()
    }
}

/// The rows survive a restart: the terminals come back one at a time (as the app
/// adopts them) into the slots they had, a person's row and a floating one
/// included; a terminal really closed gives its slot up.
#[test]
fn strips_survive_a_restart_with_terminals_coming_back_one_at_a_time() {
    let storage = SharedStorage::default();
    let mut h = Harness::with_storage(storage.clone(), "test", harness_opts());
    let ids: Vec<String> = (0..5).map(|_| h.spawn()).collect();
    let [t1, t2, t3, t4, t5] = [&ids[0], &ids[1], &ids[2], &ids[3], &ids[4]].map(String::as_str);
    h.run_ok(&format!("wall.focus {t3}"));
    h.run_ok("wall.strip.move left");
    h.run_ok(&format!("wall.focus {t4}"));
    h.run_ok("wall.strip.move down");
    h.run_ok(&format!("wall.strip.float on {t5}"));
    let want = vec![ids_of(&[t1, t3, t2]), ids_of(&[t4])];
    assert_eq!(pane_rows(&h), want);
    let at_before = positions_of(&h, &[t1, t2, t3, t4]);
    let size = |id: &str| {
        let t = h.wall.terminal(id).expect("terminal");
        (t.cols, t.rows)
    };
    let sizes: Vec<(String, (u32, u32))> = [t1, t2, t5, t4, t3]
        .iter()
        .map(|id| ((*id).to_owned(), size(id)))
        .collect();

    let mut again = Harness::with_storage(storage.clone(), "test", harness_opts());
    for (id, (cols, rows)) in &sizes {
        again
            .screens
            .insert(id.clone(), Screen::new(*cols as u16, *rows as u16));
        again
            .wall
            .terminal_appeared(TerminalAppeared::adopted(id, *cols, *rows));
        again.pump();
    }
    again.settle();
    assert_eq!(pane_rows(&again), want, "each back in its slot");
    for (a, b) in positions_of(&again, &[t1, t2, t3, t4])
        .iter()
        .zip(&at_before)
    {
        assert!(
            (a.x - b.x).abs() < 1e-6 && (a.y - b.y).abs() < 1e-6,
            "where it was: {a:?} vs {b:?}"
        );
    }
    let d5 = desk_of(&again, t5);
    assert!(again.wall.strips_view().floating.iter().any(|u| u.id == d5));

    // Closed for good: its desktop's slot goes, and the row closes up.
    let d3 = desk_of(&again, t3);
    again.run_ok(&format!("wall.close {t3}"));
    again.wall.terminal_ended(t3);
    again.pump();
    assert!(!again.wall.store().strips().holds(&d3));
    assert_eq!(pane_rows(&again)[0], ids_of(&[t1, t2]));
}

/// When the rows reflow (a desktop left of the focused one grows, or the focused
/// one moves along its row), the camera goes with the focused desktop: it stays
/// where it was on screen.
#[test]
fn strips_keep_the_focused_unit_still_on_screen_when_the_rows_reflow() {
    let mut h = strips_on();
    let ids: Vec<String> = (0..3).map(|_| h.spawn()).collect();
    let [t1, _t2, t3] = [&ids[0], &ids[1], &ids[2]].map(String::as_str);
    h.run_ok(&format!("wall.focus {t3}"));
    h.settle();
    let on_screen = |h: &Harness, id: &str| {
        let r = h.wall.window_rect(id).expect("rect");
        h.wall.camera().to_screen(Point::new(r.min_x, r.max_y))
    };
    let close = |a: Point, b: Point| (a.x - b.x).abs() < 1e-6 && (a.y - b.y).abs() < 1e-6;
    let before = on_screen(&h, t3);
    let world_before = h.wall.terminal(t3).expect("t3").position;
    // t1's desktop grows (a view of its own, wider than the viewport's).
    let d1 = desk_of(&h, t1);
    let w = unit_rect_of(&h, t1).width();
    h.run_ok(&format!("wall.desk.size {} 40 {d1}", w * 1.5));
    h.pump();
    h.settle();
    assert_ne!(
        h.wall.terminal(t3).expect("t3").position,
        world_before,
        "t1's desktop grew: t3 moved right on its row"
    );
    let after = on_screen(&h, t3);
    assert!(
        close(before, after),
        "t3 stays put on screen: {before:?} -> {after:?}"
    );
    // Moving the focused unit along the row: the camera goes with it.
    h.run_ok("wall.strip.move left");
    h.settle();
    let moved = on_screen(&h, t3);
    assert!(
        close(after, moved),
        "t3 stays put on screen: {after:?} -> {moved:?}"
    );
}

/// A unit being dragged stays under the pointer while the rows would change (a
/// terminal arriving): they are laid out when it is dropped. A strip drag that is
/// cancelled puts the unit back in its slot.
#[test]
fn strips_hold_the_layout_while_a_unit_is_dragged_and_lay_out_on_drop_or_cancel() {
    let mut h = strips_on();
    let ids: Vec<String> = (0..4).map(|_| h.spawn()).collect();
    let [t1, t2, _t3, t4] = [&ids[0], &ids[1], &ids[2], &ids[3]].map(String::as_str);
    h.run_ok("wall.fit");
    h.settle();
    let bar = h
        .frame()
        .title_bars
        .iter()
        .find(|b| b.terminal_id == t4)
        .expect("bar")
        .rect;
    let r1 = h.wall.window_rect(t1).expect("t1");
    let r2 = h.wall.window_rect(t2).expect("t2");
    let from = rect_center(bar);
    let to = Point::new((r1.max_x + r2.min_x) * 0.5, from.y);
    let down = h.ptr(
        h.screen_pt(from),
        Some(Button::Left),
        Buttons::LEFT,
        MODS_NONE,
    );
    h.wall.pointer_down(&down, &h.screens);
    let mid = Point::new((from.x + to.x) * 0.5, from.y);
    let mv = h.ptr(h.screen_pt(mid), None, Buttons::LEFT, MODS_NONE);
    h.wall.pointer_move(&mv, &h.screens);
    let dragged = h.wall.terminal(t4).expect("t4").position;
    h.screens.insert("t9".to_owned(), Screen::new(80, 24));
    h.wall
        .terminal_appeared(TerminalAppeared::new("t9", 80, 24));
    h.pump();
    assert_eq!(
        h.wall.terminal(t4).expect("t4").position,
        dragged,
        "t4 stays under the pointer"
    );
    let up = h.ptr(
        h.screen_pt(to),
        Some(Button::Left),
        Buttons::NONE,
        MODS_NONE,
    );
    h.wall.pointer_up(&up, &h.screens);
    h.pump();
    let row = &pane_rows(&h)[0];
    assert_eq!(row[..3], ids_of(&[t1, t4, t2]), "{row:?}");
    assert!(row.iter().any(|u| u == "t9"), "t9 has its slot: {row:?}");
    let r4 = h.wall.window_rect(t4).expect("t4");
    assert!((r4.max_y - r1.max_y).abs() < 1e-6, "dropped and laid out");

    // A drag cancelled (the window lost focus) mid-way: back in its slot.
    let slot = h.wall.terminal(t2).expect("t2").position;
    let bar = h
        .frame()
        .title_bars
        .iter()
        .find(|b| b.terminal_id == t2)
        .expect("bar")
        .rect;
    let from = rect_center(bar);
    let down = h.ptr(
        h.screen_pt(from),
        Some(Button::Left),
        Buttons::LEFT,
        MODS_NONE,
    );
    h.wall.pointer_down(&down, &h.screens);
    let away = Point::new(from.x + 3.0 * r1.width(), from.y - 2.0 * r1.height());
    let mv = h.ptr(h.screen_pt(away), None, Buttons::LEFT, MODS_NONE);
    h.wall.pointer_move(&mv, &h.screens);
    assert_ne!(h.wall.terminal(t2).expect("t2").position, slot);
    h.wall.blur();
    h.pump();
    let back = h.wall.terminal(t2).expect("t2").position;
    assert!(
        (back.x - slot.x).abs() < 1e-6 && (back.y - slot.y).abs() < 1e-6,
        "back in its slot: {back:?} vs {slot:?}"
    );
}

/// `⌘⇧D` (`wall.split right`) opens the new terminal right of the one split, on
/// that one's row: an agent's row as much as the shells'; named, it is that one.
#[test]
fn strips_split_right_opens_beside_its_source_on_the_sources_row() {
    let mut h = strips_on();
    h.screens.insert("gx-lead".to_owned(), Screen::new(80, 24));
    h.wall
        .terminal_appeared(TerminalAppeared::adopted("gx-lead", 80, 24));
    h.pump();
    let t1 = h.spawn();
    let t2 = h.spawn();
    assert_eq!(
        pane_rows(&h),
        [ids_of(&["gx-lead"]), ids_of(&[&t1, &t2])],
        "the agent on this host's row, shells on theirs"
    );
    h.run_ok("wall.focus gx-lead");
    let born = format!("t{}", h.next_id);
    h.run_ok("wall.split right");
    h.settle();
    assert_eq!(pane_rows(&h)[0], ids_of(&["gx-lead", &born]));
    // Named: right of t1, though t2 has the focus.
    h.run_ok(&format!("wall.focus {t2}"));
    let born2 = format!("t{}", h.next_id);
    h.run_ok(&format!("wall.split right {t1}"));
    h.settle();
    assert_eq!(pane_rows(&h)[1], ids_of(&[&t1, &born2, &t2]));
}

/// The rows are laid out again when their spacing changes, and when they are
/// turned back on after terminals were moved off their slots.
#[test]
fn strips_lay_out_again_when_the_gap_changes_or_they_come_back_on() {
    let mut h = strips_on();
    let ids: Vec<String> = (0..2).map(|_| h.spawn()).collect();
    let [t1, t2] = [&ids[0], &ids[1]].map(String::as_str);
    let gap_now = |h: &Harness| unit_rect_of(h, t2).min_x - unit_rect_of(h, t1).max_x;
    h.run_ok("wall.config arrangeGap 36");
    assert!((gap_now(&h) - 36.0).abs() < 1e-6, "gap {}", gap_now(&h));
    let slot = h.wall.terminal(t2).expect("t2").position;
    h.run_ok("wall.config strips false");
    // Free on the canvas, t2's desktop moves where it is put.
    let d2 = desk_of(&h, t2);
    h.run_ok(&format!("wall.group.move {d2} 120 -90"));
    assert_ne!(h.wall.terminal(t2).expect("t2").position, slot);
    h.run_ok("wall.config strips true");
    assert_eq!(
        h.wall.terminal(t2).expect("t2").position,
        slot,
        "back in its slot"
    );
}

/// A terminal asked for at a point floats there, off the rows; a column floats by
/// its id.
#[test]
fn strips_a_spawn_at_a_point_floats_there_and_a_column_floats_by_id() {
    let mut h = strips_on();
    let ids: Vec<String> = (0..3).map(|_| h.spawn()).collect();
    let [t1, t2, t3] = [&ids[0], &ids[1], &ids[2]].map(String::as_str);
    let born = format!("t{}", h.next_id);
    h.run_ok("wall.spawn 400 -600");
    h.settle();
    let born_desk = desk_of(&h, &born);
    assert!(
        h.wall
            .strips_view()
            .floating
            .iter()
            .any(|u| u.id == born_desk),
        "its desktop floats"
    );
    assert_eq!(
        pane_rows(&h),
        [ids_of(&[t1, t2, t3])],
        "the rows are as they were"
    );
    let r = h.wall.window_rect(&born).expect("born");
    assert!(
        (r.min_x - 400.0).abs() < 8.0 && (r.max_y + 600.0).abs() < 8.0,
        "where it was asked for: {r:?}"
    );
    h.run_ok(&format!("wall.group {t1} {t2}"));
    let gid = h.wall.groups().group_of(t1).expect("column");
    h.run_ok(&format!("wall.strip.float on {gid}"));
    assert!(h.wall.strips_view().floating.iter().any(|u| u.id == gid));
    assert_eq!(pane_rows(&h), [ids_of(&[t3])]);
}

// ── Columns fix round (lane B, 2026-12-11) ───────────────────────────────────

/// Fullscreen and maximize keep clear of the window's UI on the left (the
/// kit's rail and panel), and follow it when it changes while they are on.
#[test]
fn fullscreen_and_maximize_keep_clear_of_the_ui_on_the_real_wall() {
    let mut h = strips_on();
    let t1 = h.spawn();
    let t2 = h.spawn();
    h.run_ok(&format!("wall.group {t1} {t2}"));
    h.run_ok(&format!("wall.focus {t1}"));
    h.wall.set_ui_covers_left(0.0);
    h.run_ok("wall.fullscreen on");
    h.settle();
    let wide = h.wall.terminal(&t1).unwrap().cols;
    let left_px = |h: &Harness, id: &str| {
        let r = h.wall.model().terminal_rect(id).unwrap();
        h.screen_pt(Point::new(r.min_x, r.max_y)).x
    };
    // The panel opens while fullscreen is on: it refits beside it at once.
    h.wall.set_ui_covers_left(400.0);
    h.settle();
    assert!(
        h.wall.terminal(&t1).unwrap().cols < wide,
        "re-wrapped narrower"
    );
    assert!(
        left_px(&h, &t1) >= 400.0 - 1.0,
        "beside the panel: {}",
        left_px(&h, &t1)
    );
    h.run_ok("wall.fullscreen off");
    h.settle();
    h.run_ok("wall.maximize on");
    h.settle();
    for id in [&t1, &t2] {
        assert!(left_px(&h, id) >= 400.0 - 1.0, "{id} beside the panel");
    }
}

/// A tabs column's tabs it isn't showing are still its members: dissolving
/// it hands its slot to every member in order (rvf-7).
#[test]
fn a_dissolved_tabs_column_hands_its_slot_to_every_tab_in_order() {
    let mut h = strips_on();
    let ids: Vec<String> = (0..4).map(|_| h.spawn()).collect();
    let [t1, t2, t3, t4] = [&ids[0], &ids[1], &ids[2], &ids[3]].map(String::as_str);
    h.run_ok(&format!("wall.group {t1} {t2} {t3}"));
    let gid = h.wall.groups().group_of(t1).unwrap();
    h.run_ok(&format!("wall.column.tabs on {gid}"));
    h.run_ok(&format!("wall.focus {t4}"));
    h.settle();
    assert_eq!(rows_of(&h), [ids_of(&[&gid, t4])]);
    h.run_ok(&format!("wall.ungroup {gid}"));
    h.settle();
    assert_eq!(rows_of(&h), [ids_of(&[t1, t2, t3, t4])]);
}

/// The width presets' reply counts a tabs column's members, not its shown tab.
#[test]
fn column_width_counts_every_tab() {
    let mut h = strips_on();
    let ids: Vec<String> = (0..3).map(|_| h.spawn()).collect();
    h.run_ok(&format!("wall.group {} {} {}", ids[0], ids[1], ids[2]));
    let gid = h.wall.groups().group_of(&ids[0]).unwrap();
    h.run_ok(&format!("wall.column.tabs on {gid}"));
    h.run_ok(&format!("wall.focus {}", ids[0]));
    let reply = h.wall.run("wall.column.width next").text;
    assert!(reply.contains("3 member"), "{reply}");
}

/// An agent waiting on a tab its column isn't showing: the column wears
/// attention on the rows, ⌘J goes to it and shows its tab (rvg-4); and the
/// column's row is its first member's, whichever tab shows (rvg-7).
#[test]
fn a_waiting_agent_on_a_hidden_tab_wears_attention_and_the_column_keeps_its_row() {
    let mut h = strips_on();
    let agent = |name: &str, host: &str, status: &str| wall_core::bus::AgentRecord {
        name: name.to_owned(),
        host: Some(host.to_owned()),
        live: true,
        host_reachable: true,
        status: Some(status.to_owned()),
        ..Default::default()
    };
    h.wall.set_bus_snapshot(
        Some(wall_core::bus::AgentsSnapshot {
            host: Some("local".to_owned()),
            agents: vec![
                agent("alpha", "local", "processing"),
                agent("beta", "local", "waiting"),
                agent("delta", "remote", "processing"),
            ],
            ..Default::default()
        }),
        "",
    );
    let (alpha, beta, delta) = ("gx-alpha", "gx-beta", "remote/agents/agent-delta");
    for id in [alpha, beta, delta] {
        h.screens.insert(id.to_owned(), Screen::new(80, 24));
        h.wall.terminal_appeared(TerminalAppeared::new(id, 80, 24));
    }
    let shell = h.spawn();
    h.run_ok(&format!("wall.group {alpha} {beta} {delta}"));
    let gid = h.wall.groups().group_of(alpha).unwrap();
    h.run_ok(&format!("wall.column.tabs on {gid}"));
    h.run_ok(&format!("wall.focus {shell}"));
    h.settle();
    let row_of = |h: &Harness, id: &str| {
        h.wall
            .strips_view()
            .rows
            .iter()
            .find(|r| r.units.iter().any(|u| u.id == id))
            .map(|r| r.id.clone())
    };
    let unit = h
        .wall
        .strips_view()
        .units()
        .find(|u| u.id == gid)
        .cloned()
        .expect("the column on a row");
    assert!(unit.attention, "beta waits on a hidden tab");
    let home = row_of(&h, &gid);
    h.run_ok("wall.attention next");
    assert_eq!(h.wall.focused_id(), Some(beta));
    assert!(
        h.frame().terminals.iter().any(|t| t.id == beta),
        "its tab shows"
    );

    // Showing the remote member's tab, a fresh arrange keeps the column on its row.
    h.run_ok(&format!("wall.focus {delta}"));
    h.run_ok("wall.arrange");
    h.settle();
    assert_eq!(row_of(&h, &gid), home);
}

/// A maximized column of two loses one: the column dissolves, maximize
/// ends, and the one left gets its canvas size back (rvf-4).
#[test]
fn a_maximized_column_of_two_losing_one_gives_the_other_its_size_back() {
    let mut h = strips_on();
    let t1 = h.spawn();
    let t2 = h.spawn();
    h.run_ok(&format!("wall.group {t1} {t2}"));
    h.settle();
    let canvas = |h: &Harness| {
        let t = h.wall.terminal(&t1).unwrap();
        (t.cols, t.rows)
    };
    let before = canvas(&h);
    h.run_ok(&format!("wall.focus {t1}"));
    h.run_ok("wall.maximize toggle");
    h.settle();
    assert_ne!(canvas(&h), before, "maximized");
    h.run_ok(&format!("wall.close {t2}"));
    h.wall.terminal_ended(&t2);
    h.pump();
    h.settle();
    assert!(
        !h.wall.fullscreen().active(),
        "maximize ended with its column"
    );
    assert_eq!(h.wall.groups().group_of(&t1), None);
    assert_eq!(canvas(&h), before, "t1's canvas size is back");
}

/// Undo takes away the column a maximize is on: maximize ends rather than
/// staying on nothing (rvf-5).
#[test]
fn undoing_the_maximized_columns_grouping_ends_maximize() {
    let mut h = strips_on();
    h.wall.set_history(Box::<StackUndo>::default());
    let t1 = h.spawn();
    let t2 = h.spawn();
    h.run_ok(&format!("wall.group {t1} {t2}"));
    h.run_ok(&format!("wall.focus {t1}"));
    h.run_ok("wall.maximize toggle");
    h.settle();
    assert!(h.wall.fullscreen().active());
    h.run_ok("wall.undo");
    h.settle();
    assert!(h.wall.groups().ids().is_empty(), "the grouping undone");
    assert!(
        !h.wall.fullscreen().active(),
        "maximize is not left on nothing"
    );
    assert_eq!(h.wall.snapshot().fullscreen, None);
}

/// Switching tabs, or stack and tabs, while a column is maximized keeps
/// every member's canvas size for the way out (rvg-6).
#[test]
fn tab_switches_and_layout_changes_while_maximized_keep_canvas_sizes() {
    let mut h = strips_on();
    let t1 = h.spawn();
    let t2 = h.spawn();
    let t3 = h.spawn();
    h.run_ok(&format!("wall.group {t1} {t2} {t3}"));
    let gid = h.wall.groups().group_of(&t1).unwrap();
    h.settle();
    let size = |h: &Harness, id: &str| {
        let t = h.wall.terminal(id).unwrap();
        (t.cols, t.rows)
    };
    // Canvas sizes as tabs (one cell each).
    h.run_ok(&format!("wall.column.tabs on {gid}"));
    h.run_ok(&format!("wall.focus {t1}"));
    for id in [&t2, &t3, &t1] {
        h.run_ok(&format!("wall.focus {id}"));
        h.settle();
    }
    let canvas: Vec<(u32, u32)> = [&t1, &t2, &t3].iter().map(|id| size(&h, id)).collect();

    h.run_ok("wall.maximize on");
    h.settle();
    h.key_press("ArrowDown", "ArrowDown", MODS_META);
    h.settle();
    assert_eq!(h.wall.focused_id(), Some(t2.as_str()));
    h.run_ok("wall.maximize off");
    h.settle();
    let after: Vec<(u32, u32)> = [&t1, &t2, &t3].iter().map(|id| size(&h, id)).collect();
    assert_eq!(after, canvas, "a tab switched to while maximized");

    // ⌘E twice while maximized: tabs to a stack and back.
    h.run_ok("wall.maximize on");
    h.settle();
    h.key_press("e", "KeyE", MODS_META);
    h.settle();
    h.key_press("e", "KeyE", MODS_META);
    h.settle();
    h.run_ok("wall.maximize off");
    h.settle();
    let after: Vec<(u32, u32)> = [&t1, &t2, &t3].iter().map(|id| size(&h, id)).collect();
    assert_eq!(after, canvas, "stack and tabs while maximized");
}

/// ⌘O then ⌘F: maximize leaves the overview (rvg-5).
#[test]
fn maximize_from_the_overview_leaves_it() {
    let mut h = strips_on();
    let t1 = h.spawn();
    let _t2 = h.spawn();
    h.run_ok(&format!("wall.focus {t1}"));
    h.key_press("o", "KeyO", MODS_META);
    h.settle();
    assert!(h.wall.in_overview());
    h.key_press("f", "KeyF", MODS_META);
    h.settle();
    assert!(h.wall.fullscreen().active());
    assert!(!h.wall.in_overview(), "maximize leaves the overview");
}

/// A fullscreen adopted at boot focuses nothing: ⌘↵ still leaves it (rvg-12).
#[test]
fn fullscreen_toggle_leaves_an_adopted_fullscreen_with_nothing_focused() {
    let storage = SharedStorage::default();
    {
        let mut h1 = Harness::with_storage(storage.clone(), "fs-boot", WallOptions::default());
        let t1 = h1.spawn();
        h1.run_ok(&format!("wall.fullscreen on {t1}"));
        assert!(h1.wall.fullscreen().active());
    }
    let mut h = Harness::with_storage(storage, "fs-boot", WallOptions::default());
    h.wall.set_live_terminals(&["t1"]);
    h.wall
        .terminal_appeared(TerminalAppeared::adopted("t1", 80, 24));
    h.pump();
    assert!(h.wall.fullscreen().active(), "adopted");
    assert_eq!(h.wall.focused_id(), None);
    h.key_press("Enter", "Enter", MODS_META);
    h.settle();
    assert!(!h.wall.fullscreen().active(), "⌘↵ leaves it");
}

/// `wall.list` names a column's layout (rvg-14).
#[test]
fn wall_list_names_each_columns_layout() {
    let mut h = strips_on();
    let ids: Vec<String> = (0..4).map(|_| h.spawn()).collect();
    h.run_ok(&format!("wall.group {} {}", ids[0], ids[1]));
    h.run_ok(&format!("wall.group {} {}", ids[2], ids[3]));
    let g2 = h.wall.groups().group_of(&ids[2]).unwrap();
    h.run_ok(&format!("wall.group.layout {g2} tabs"));
    let text = h.wall.run("wall.list").text;
    assert!(text.contains("stack, gap"), "{text}");
    assert!(text.contains("tabs, gap"), "{text}");
    assert!(!text.contains("freeform"), "{text}");
}

/// A double-click on a column's tab is two clicks on it: it shows that tab
/// and does not frame the column.
#[test]
fn a_double_click_on_a_tab_shows_it_without_framing_the_column() {
    let mut h = strips_on();
    let ids: Vec<String> = (0..3).map(|_| h.spawn()).collect();
    h.run_ok(&format!("wall.group {} {} {}", ids[0], ids[1], ids[2]));
    let gid = h.wall.groups().group_of(&ids[0]).unwrap();
    h.run_ok(&format!("wall.column.tabs on {gid}"));
    h.run_ok(&format!("wall.focus {}", ids[0]));
    h.run_ok("wall.fit");
    h.settle();
    let tab = h.frame().groups.iter().find(|g| g.id == gid).unwrap().tabs[2].rect;
    let pose = h.wall.camera().pose();
    let at = rect_center(tab);
    h.click_world(at, MODS_NONE);
    let dbl = h.ptr(
        h.screen_pt(at),
        Some(Button::Left),
        Buttons::NONE,
        MODS_NONE,
    );
    h.wall.pointer_double_click(&dbl);
    h.settle();
    assert_eq!(h.wall.focused_id(), Some(ids[2].as_str()), "the tab shows");
    assert_eq!(h.wall.camera().pose(), pose, "the column is not framed");
}

/// Taking one of two out of a column into another dissolves the first: an
/// Attach panel left alone in it gets its durable box back.
#[test]
fn a_column_dissolved_by_a_move_gives_its_lone_non_owner_its_box_back() {
    use wall_core::conn::Role;
    let mut h = strips_on();
    let own = h.spawn();
    h.run_ok(&format!("terminal.resize {own} 60 20"));
    h.settle();
    let other = h.spawn();
    let att = "gx-lone-attach";
    h.screens.insert(att.to_owned(), Screen::new(100, 30));
    h.wall
        .terminal_appeared(TerminalAppeared::new(att, 100, 30).with_role(Role::Attach));
    h.wall.drain_effects();
    h.run_ok(&format!("wall.group {own}"));
    let g1 = h.wall.groups().group_of(&own).unwrap();
    h.run_ok(&format!("wall.group.add {g1} {att}"));
    assert!(
        h.wall.model().terminal(att).unwrap().box_size().0 < 100,
        "squeezed"
    );
    h.run_ok(&format!("wall.group {other}"));
    let g2 = h.wall.groups().group_of(&other).unwrap();
    h.run_ok(&format!("wall.group.add {g2} {own}"));
    assert_eq!(
        h.wall.groups().group(&g1),
        None,
        "g1, left with att, dissolved"
    );
    assert_eq!(h.wall.model().terminal(att).unwrap().box_size(), (100, 30));
}

/// A lone terminal switched from fullscreen to maximize comes back maximized
/// after a restart, and says so with its own chord.
#[test]
fn a_lone_terminals_maximize_survives_a_restart_and_says_so() {
    let storage = SharedStorage::default();
    {
        let mut h1 = Harness::with_storage(storage.clone(), "solo-max", WallOptions::default());
        let t1 = h1.spawn();
        h1.run_ok(&format!("wall.focus {t1}"));
        h1.run_ok("wall.fullscreen on");
        h1.run_ok("wall.maximize on");
        assert!(h1.wall.fullscreen().maximized());
    }
    let mut h = Harness::with_storage(storage, "solo-max", WallOptions::default());
    h.wall.set_live_terminals(&["t1"]);
    h.wall
        .terminal_appeared(TerminalAppeared::adopted("t1", 80, 24));
    h.pump();
    assert!(h.wall.fullscreen().maximized(), "back maximized");
    let notice = h.frame().notice.unwrap_or_default();
    assert!(
        notice.starts_with("maximized:") && (notice.contains("⌘⇧↵") || notice.contains("Shift+↵")),
        "{notice}"
    );
}

/// Ungrouping the maximized column ends the maximize: it is not left on a
/// column that is gone.
#[test]
fn ungrouping_the_maximized_column_ends_maximize() {
    let mut h = strips_on();
    let t1 = h.spawn();
    let t2 = h.spawn();
    h.run_ok(&format!("wall.group {t1} {t2}"));
    let gid = h.wall.groups().group_of(&t1).unwrap();
    h.settle();
    h.run_ok(&format!("wall.maximize on {gid}"));
    h.settle();
    assert!(h.wall.fullscreen().maximized());
    h.run_ok(&format!("wall.ungroup {gid}"));
    h.settle();
    assert!(
        !h.wall.fullscreen().active(),
        "maximize is not left on nothing"
    );
    for id in [&t1, &t2] {
        let t = h.wall.terminal(id).unwrap();
        assert_eq!((t.cols, t.rows), (100, 30), "{id}'s canvas size is back");
    }
}

/// The kit's panel dragged wider while a column is maximized: no size is
/// asked while it moves, one per member once it holds still (as a window
/// or dock change refits).
#[test]
fn a_panel_dragged_while_maximized_refits_once_it_settles() {
    let mut h = strips_on();
    let t1 = h.spawn();
    let t2 = h.spawn();
    h.run_ok(&format!("wall.group {t1} {t2}"));
    let gid = h.wall.groups().group_of(&t1).unwrap();
    h.run_ok(&format!("wall.maximize on {gid}"));
    h.settle();
    let resizes = |h: &mut Harness| {
        h.wall
            .drain_effects()
            .into_iter()
            .filter_map(|e| match e {
                WallEffect::ResizeTerminal { id, cols, .. } => Some((id, cols)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    resizes(&mut h);
    let before = h.wall.terminal(&t1).unwrap().cols;
    // Twenty frames of a drag, 16 ms apart.
    for i in 0..20 {
        h.wall.set_ui_covers_left(200.0 + 20.0 * f64::from(i));
        h.now_ms += 16.0;
        let animating = h.wall.tick(0.016, h.now_ms);
        assert!(animating, "a settle in wait keeps frames coming");
        assert_eq!(resizes(&mut h), [], "frame {i}: nothing asked mid-drag");
    }
    // Held still: frames until the settle has run (termd not answering).
    let mut asked = Vec::new();
    for _ in 0..30 {
        h.now_ms += 16.0;
        h.wall.tick(0.016, h.now_ms);
        asked.extend(resizes(&mut h));
    }
    let mut ids: Vec<&str> = asked.iter().map(|(id, _)| id.as_str()).collect();
    ids.sort_unstable();
    let mut want = vec![t1.as_str(), t2.as_str()];
    want.sort_unstable();
    assert_eq!(ids, want, "one ask per member once it settles: {asked:?}");
    assert!(
        asked.iter().all(|(_, cols)| *cols < before),
        "narrower: {asked:?}"
    );
}

/// The camera follows the focused unit only when the rows moved its slot: a
/// focused unit put back in its own slot by a cancelled drag moves no camera, and
/// a framing ease in flight (the new terminal `⌘⇧D` focuses) is not cut short by
/// the layout that follows.
#[test]
fn strips_move_no_camera_for_a_unit_put_back_and_keep_a_framing_ease() {
    let mut h = strips_on();
    let ids: Vec<String> = (0..3).map(|_| h.spawn()).collect();
    let [t1, t2, _t3] = [&ids[0], &ids[1], &ids[2]].map(String::as_str);
    h.run_ok("wall.fit");
    h.settle();
    h.run_ok(&format!("wall.focus {t2}"));
    let pose = h.wall.camera().pose();
    let slot = h.wall.terminal(t2).expect("t2").position;
    let bar = h
        .frame()
        .title_bars
        .iter()
        .find(|b| b.terminal_id == t2)
        .expect("bar")
        .rect;
    let from = rect_center(bar);
    let r = h.wall.window_rect(t2).expect("t2");
    let away = Point::new(from.x + 1.5 * r.width(), from.y - 1.5 * r.height());
    let down = h.ptr(
        h.screen_pt(from),
        Some(Button::Left),
        Buttons::LEFT,
        MODS_NONE,
    );
    h.wall.pointer_down(&down, &h.screens);
    let mv = h.ptr(h.screen_pt(away), None, Buttons::LEFT, MODS_NONE);
    h.wall.pointer_move(&mv, &h.screens);
    h.wall.blur();
    h.pump();
    h.settle();
    let back = h.wall.terminal(t2).expect("t2").position;
    assert!((back.x - slot.x).abs() < 1e-6 && (back.y - slot.y).abs() < 1e-6);
    assert_eq!(
        h.wall.camera().pose(),
        pose,
        "the camera stays where it was"
    );

    // ⌘⇧D on t1: the new terminal is framed, though the layout moved it after.
    h.run_ok(&format!("wall.focus {t1}"));
    let born = format!("t{}", h.next_id);
    h.run_ok("wall.split right");
    h.settle();
    assert_eq!(h.wall.focused_id(), Some(born.as_str()));
    let r = h.wall.window_rect(&born).expect("born");
    let cam = h.wall.camera().pose();
    assert!(
        (cam.x - r.centre().x).abs() < 1.0,
        "the new terminal is framed: camera x {} vs its centre {}",
        cam.x,
        r.centre().x
    );
}

/// A live config edit of a knob the rows hang on lays them out at once.
#[test]
fn strips_lay_out_on_a_live_config_edit_of_the_gap() {
    let mut h = strips_on();
    let ids: Vec<String> = (0..2).map(|_| h.spawn()).collect();
    let [t1, t2] = [&ids[0], &ids[1]].map(String::as_str);
    let delta = wall_core::live_config::WallConfigDelta {
        knobs_set: vec![(
            "arrangeGap".to_owned(),
            wall_core::settings::KnobValue::Number(36.0),
        )],
        ..Default::default()
    };
    let changed = h.wall.apply_live_config_delta(&delta);
    assert_eq!(changed, ["arrangeGap"]);
    let gap = unit_rect_of(&h, t2).min_x - unit_rect_of(&h, t1).max_x;
    assert!((gap - 36.0).abs() < 1e-6, "gap {gap}");
}

/// Closing the shown tab of a maximized tabs column of three: the tab shown
/// in its place has its canvas size saved before the refit, so when it is
/// hidden again (a tab switch) it gets that size back, not the fullscreen one.
#[test]
fn closing_the_shown_tab_while_maximized_keeps_the_next_tabs_canvas_size() {
    let mut h = strips_on();
    let ids: Vec<String> = (0..3).map(|_| h.spawn()).collect();
    h.run_ok(&format!("wall.group {} {} {}", ids[0], ids[1], ids[2]));
    let gid = h.wall.groups().group_of(&ids[0]).unwrap();
    h.run_ok(&format!("wall.column.tabs on {gid}"));
    h.run_ok(&format!("wall.focus {}", ids[0]));
    h.settle();
    let size = |h: &Harness, id: &str| {
        let t = h.wall.terminal(id).unwrap();
        (t.cols, t.rows)
    };
    let canvas = size(&h, &ids[1]);
    h.run_ok("wall.maximize on");
    h.settle();
    h.wall.terminal_ended(&ids[0]);
    h.pump();
    h.settle();
    assert!(h.wall.fullscreen().maximized(), "still maximized on two");
    assert_ne!(size(&h, &ids[1]), canvas, "shown in its place, fullscreen");
    h.run_ok(&format!("wall.focus {}", ids[2]));
    h.settle();
    assert_eq!(size(&h, &ids[1]), canvas, "hidden again, its canvas size");
    h.run_ok("wall.maximize off");
    h.settle();
    assert_eq!(size(&h, &ids[1]), canvas, "and after the maximize");
}

/// ⌃⇧] onto a tabs column no focus history reaches lands on its shown tab,
/// not its first member (rvg #4).
#[test]
fn cycling_onto_a_tabs_column_lands_on_its_shown_tab() {
    let storage = SharedStorage::default();
    {
        let mut h1 = Harness::with_storage(storage.clone(), "cyc", harness_opts());
        let ids: Vec<String> = (0..4).map(|_| h1.spawn()).collect();
        h1.run_ok(&format!("wall.group {} {} {}", ids[0], ids[1], ids[2]));
        let gid = h1.wall.groups().group_of(&ids[0]).unwrap();
        h1.run_ok(&format!("wall.column.tabs on {gid}"));
        h1.run_ok(&format!("wall.focus {}", ids[1]));
        h1.settle();
    }
    let mut h = Harness::with_storage(storage, "cyc", harness_opts());
    let names = ["t1", "t2", "t3", "t4"];
    h.wall.set_live_terminals(&names);
    for id in names {
        h.wall
            .terminal_appeared(TerminalAppeared::adopted(id, 80, 24));
    }
    h.pump();
    h.run_ok("wall.focus t4");
    let shift_ctrl = Mods {
        shift: true,
        ..MODS_CTRL
    };
    // Around the units until the column's turn.
    for _ in 0..2 {
        h.key_press("]", "BracketRight", shift_ctrl);
        h.settle();
        if h.wall.focused_id() != Some("t4") {
            break;
        }
    }
    assert_eq!(h.wall.focused_id(), Some("t2"), "the shown tab");
}

/// A new terminal the rows place away from where it landed: its framing ease
/// lands on its slot, and the view does not jump on the frame it arrives.
#[test]
fn strips_a_new_terminal_placed_by_the_rows_is_framed_without_a_jump() {
    let mut h = strips_on();
    let ids: Vec<String> = (0..4).map(|_| h.spawn()).collect();
    let t1 = ids[0].as_str();
    h.run_ok(&format!("wall.focus {t1}"));
    // Framed on the canvas (not entered: inside a desktop a spawn is a column).
    h.run_ok(&format!("wall.reveal {t1}"));
    h.settle();
    let before = h.wall.camera().pose();
    let born = format!("t{}", h.next_id);
    h.run_ok("wall.spawn");
    assert_eq!(pane_rows(&h)[0][..2], ids_of(&[t1, &born]), "right of t1");
    let now = h.wall.camera().pose();
    assert!(
        (now.x - before.x).abs() < 1e-6 && (now.y - before.y).abs() < 1e-6,
        "no jump on arrival: {before:?} -> {now:?}"
    );
    h.settle();
    let r = h.wall.window_rect(&born).expect("born");
    let cam = h.wall.camera().pose();
    assert!(
        (cam.x - r.centre().x).abs() < 1.0,
        "framed on its slot: camera x {} vs its centre {}",
        cam.x,
        r.centre().x
    );
}

// ── Fullscreen holds and the wall owning vacant terminals (2026-12-11) ───────

use wall_core::conn::OwnerInfo;

/// An `Attach` terminal on the wall, as `agent spawn` leaves one: nobody owns it
/// (vacant) unless `owner` says who does.
fn attach_terminal(h: &mut Harness, id: &str, owner: Option<OwnerInfo>) {
    use wall_core::conn::Role;
    h.screens.insert(id.to_owned(), Screen::new(80, 24));
    h.wall.terminal_appeared(
        TerminalAppeared::new(id, 80, 24)
            .with_role(Role::Attach)
            .with_owner(owner),
    );
    h.pump();
}

fn handset_owner() -> OwnerInfo {
    OwnerInfo {
        conn: 7,
        client: "rmuxai-input/handset".into(),
        transient: false,
    }
}

/// The takes and releases the wall asked of termd since the last call.
fn ownership_asks(h: &mut Harness) -> Vec<String> {
    h.pump();
    std::mem::take(&mut h.ownership)
}

/// termd granting the wall's transient take: the wall owns it for now, at that size.
fn grant_hold(h: &mut Harness, id: &str, cols: u32, rows: u32) {
    use wall_core::conn::Role;
    h.wall.terminal_role(id, Role::Own);
    h.wall.terminal_owner(
        id,
        Some(OwnerInfo {
            conn: 1,
            client: "glyph3d-wall".into(),
            transient: true,
        }),
    );
    h.wall.terminal_resized(id, cols, rows);
    h.pump();
}

#[test]
fn fullscreen_holds_a_vacant_terminal_and_gives_it_back() {
    use wall_core::conn::Role;
    let mut h = strips_on();
    let t1 = h.spawn();
    attach_terminal(&mut h, "ag", None);
    let _ = t1;
    h.settle();
    ownership_asks(&mut h);
    let before = h.wall.model().terminal("ag").unwrap().clone();
    assert!(
        h.frame()
            .title_bars
            .iter()
            .all(|b| b.terminal_id != "ag" || b.owner_badge.is_none()),
        "a vacant terminal wears no badge"
    );

    h.run_ok("wall.fullscreen on ag");
    let asks = ownership_asks(&mut h);
    assert_eq!(asks.len(), 1, "{asks:?}");
    assert!(
        asks[0].starts_with("take ag ") && asks[0].ends_with(" transient"),
        "a hold, not a durable take nor an if_vacant one: {asks:?}"
    );
    let size: Vec<u32> = asks[0]
        .split_whitespace()
        .nth(2)
        .unwrap()
        .split('x')
        .map(|n| n.parse().unwrap())
        .collect();
    grant_hold(&mut h, "ag", size[0], size[1]);
    let frame = h.frame();
    let tf = frame.terminals.iter().find(|t| t.id == "ag").unwrap();
    assert_eq!((tf.pty_cols, tf.pty_rows), (size[0], size[1]));
    assert!(!tf.is_letterboxed(), "it fills the view");

    h.run_ok("wall.fullscreen off");
    assert_eq!(ownership_asks(&mut h), ["release ag"]);
    // termd gives the size back and the wall is a viewer again.
    h.wall.terminal_role("ag", Role::Attach);
    h.wall.terminal_owner("ag", None);
    h.wall.terminal_resized("ag", before.cols, before.rows);
    h.settle();
    let after = h.wall.model().terminal("ag").unwrap();
    assert_eq!(after.pty_size(), before.pty_size());
    assert_eq!(after.durable_size(), before.durable_size());
    assert_eq!(after.box_size(), before.box_size());
    assert_eq!(ownership_asks(&mut h), Vec::<String>::new());
}

#[test]
fn fullscreen_holds_a_terminal_another_device_owns_and_gives_it_back() {
    use wall_core::conn::Role;
    let mut h = strips_on();
    attach_terminal(&mut h, "ph", Some(handset_owner()));
    h.settle();
    ownership_asks(&mut h);
    h.run_ok("wall.fullscreen on ph");
    let asks = ownership_asks(&mut h);
    assert!(
        asks.len() == 1 && asks[0].ends_with(" transient"),
        "a hold over the handset's size (termd keeps it to give back): {asks:?}"
    );
    grant_hold(&mut h, "ph", 150, 40);
    h.run_ok("wall.fullscreen off");
    assert_eq!(ownership_asks(&mut h), ["release ph"]);
    // termd reinstates the handset at its size.
    h.wall.terminal_role("ph", Role::Attach);
    h.wall.terminal_owner("ph", Some(handset_owner()));
    h.wall.terminal_resized("ph", 80, 24);
    h.settle();
    assert_eq!(ownership_asks(&mut h), Vec::<String>::new(), "no take back");
    let badge = h
        .frame()
        .title_bars
        .into_iter()
        .find(|b| b.terminal_id == "ph")
        .and_then(|b| b.owner_badge)
        .expect("the handset's badge");
    assert!(badge.text.ends_with("· handset"), "{}", badge.text);
}

#[test]
fn a_refused_hold_letterboxes_and_is_not_asked_again() {
    let mut h = strips_on();
    attach_terminal(&mut h, "ag", None);
    h.settle();
    let durable = h.wall.model().terminal("ag").unwrap().durable_size();
    ownership_asks(&mut h);
    h.run_ok("wall.fullscreen on ag");
    assert_eq!(ownership_asks(&mut h).len(), 1);
    // termd refuses (an upgrade handing over: busy).
    h.wall
        .terminal_resize_rejected("ag", wall_core::conn::ResizeRejectReason::ReadOnly);
    h.settle();
    assert_eq!(h.wall.model().terminal("ag").unwrap().box_size(), durable);
    assert!(
        h.wall.model().pending_resize_confirm().is_none(),
        "no prompt"
    );
    // A refit (the window resized) does not ask again.
    h.wall.set_viewport(1300.0, 800.0, 1.0);
    h.settle();
    assert_eq!(ownership_asks(&mut h), Vec::<String>::new());
    h.run_ok("wall.fullscreen off");
    assert_eq!(
        ownership_asks(&mut h),
        Vec::<String>::new(),
        "nothing to release"
    );
    // A new fullscreen asks again.
    h.run_ok("wall.fullscreen on ag");
    assert_eq!(ownership_asks(&mut h).len(), 1);
}

#[test]
fn a_hold_moves_with_fullscreen_to_the_next_terminal() {
    let mut h = strips_on();
    attach_terminal(&mut h, "a1", None);
    attach_terminal(&mut h, "a2", None);
    h.settle();
    ownership_asks(&mut h);
    h.run_ok("wall.fullscreen on a1");
    assert_eq!(ownership_asks(&mut h).len(), 1);
    grant_hold(&mut h, "a1", 150, 40);
    h.run_ok("wall.focus a2");
    h.settle();
    let asks = ownership_asks(&mut h);
    assert!(asks.contains(&"release a1".to_string()), "{asks:?}");
    assert!(
        asks.iter()
            .any(|a| a.starts_with("take a2 ") && a.ends_with(" transient")),
        "{asks:?}"
    );
}

#[test]
fn a_hold_another_device_takes_back_is_not_fought_for() {
    use wall_core::conn::Role;
    let mut h = strips_on();
    attach_terminal(&mut h, "ag", None);
    h.settle();
    ownership_asks(&mut h);
    h.run_ok("wall.fullscreen on ag");
    ownership_asks(&mut h);
    grant_hold(&mut h, "ag", 150, 40);
    // The handset takes it durably: termd hands it over.
    h.wall.terminal_role("ag", Role::Attach);
    h.wall.terminal_owner("ag", Some(handset_owner()));
    h.wall.terminal_resized("ag", 60, 20);
    h.settle();
    h.wall.set_viewport(1300.0, 800.0, 1.0);
    h.settle();
    assert_eq!(ownership_asks(&mut h), Vec::<String>::new(), "no take back");
    h.run_ok("wall.fullscreen off");
    assert_eq!(ownership_asks(&mut h), Vec::<String>::new(), "nothing held");
}

#[test]
fn the_layout_takes_a_vacant_terminal_for_good_once() {
    use wall_core::conn::Role;
    let mut h = strips_on();
    let t1 = h.spawn();
    attach_terminal(&mut h, "ag", None);
    h.settle();
    ownership_asks(&mut h);
    h.run_ok(&format!("wall.group {t1} ag"));
    h.settle();
    let asks = ownership_asks(&mut h);
    assert_eq!(asks.len(), 1, "{asks:?}");
    assert!(
        asks[0].starts_with("take ag ") && asks[0].ends_with(" if_vacant"),
        "{asks:?}"
    );
    // Another relayout while the answer is out (a third member: every cell changes
    // size) asks nothing more.
    let gid = h.wall.groups().group_of(&t1).unwrap();
    let box_before = h.wall.model().terminal("ag").unwrap().box_size();
    let t3 = h.spawn();
    h.run_ok(&format!("wall.group.add {gid} {t3}"));
    h.settle();
    assert_ne!(
        h.wall.model().terminal("ag").unwrap().box_size(),
        box_before,
        "the relayout reached it"
    );
    assert_eq!(ownership_asks(&mut h), Vec::<String>::new());
    // Granted: the wall owns it and sizes it from then on, durably.
    let size: Vec<u32> = asks[0]
        .split_whitespace()
        .nth(2)
        .unwrap()
        .split('x')
        .map(|n| n.parse().unwrap())
        .collect();
    h.wall.terminal_role("ag", Role::Own);
    h.wall.terminal_resized("ag", size[0], size[1]);
    h.settle();
    // (Granted at the size asked; the wall then gives it the column's cell now.)
    let entry = h.wall.model().terminal("ag").unwrap();
    assert_eq!(
        entry.durable_size(),
        entry.box_size(),
        "its own size, no letterbox"
    );
    assert_eq!(entry.pty_size(), entry.box_size());
    assert!(h
        .frame()
        .title_bars
        .iter()
        .all(|b| b.terminal_id != "ag" || b.owner_badge.is_none()));
}

#[test]
fn a_refused_layout_take_letterboxes_without_a_prompt() {
    let mut h = strips_on();
    let t1 = h.spawn();
    attach_terminal(&mut h, "ag", None);
    h.settle();
    ownership_asks(&mut h);
    h.run_ok(&format!("wall.group {t1} ag"));
    assert_eq!(ownership_asks(&mut h).len(), 1);
    // The handset got there first.
    h.wall.terminal_resize_rejected(
        "ag",
        wall_core::conn::ResizeRejectReason::Owned(Some(handset_owner())),
    );
    h.settle();
    assert!(
        h.wall.model().pending_resize_confirm().is_none(),
        "no prompt"
    );
    assert_eq!(
        h.wall.model().terminal("ag").unwrap().owner.as_ref(),
        Some(&handset_owner())
    );
    let gid = h.wall.groups().group_of(&t1).unwrap();
    h.run_ok(&format!("wall.group.layout {gid} tabs"));
    h.run_ok(&format!("wall.group.layout {gid} stack"));
    h.settle();
    assert_eq!(
        ownership_asks(&mut h),
        Vec::<String>::new(),
        "owned: letterboxed, not asked again"
    );
}

#[test]
fn leaving_before_a_hold_is_granted_only_releases_it() {
    let mut h = strips_on();
    attach_terminal(&mut h, "ag", None);
    h.settle();
    ownership_asks(&mut h);
    h.run_ok("wall.fullscreen on ag");
    assert_eq!(ownership_asks(&mut h).len(), 1);
    // termd has not answered yet.
    h.run_ok("wall.fullscreen off");
    h.settle();
    assert_eq!(
        ownership_asks(&mut h),
        ["release ag"],
        "no take to give it back"
    );
}

// ── Hold review fixes (rvh, 2026-12-11) ──────────────────────────────────────

/// The ResizeTerminal asks for `id` since the last call.
fn resizes_of(h: &mut Harness, id: &str) -> Vec<(u32, u32)> {
    h.pump();
    let out = h
        .resizes
        .iter()
        .filter(|(t, _, _)| t == id)
        .map(|(_, c, r)| (*c, *r))
        .collect();
    h.resizes.clear();
    out
}

fn reconnecting() -> wall_core::conn::PanelConnState {
    wall_core::conn::PanelConnState::Reconnecting {
        reason: wall_core::conn::ReconnectReason::HostOffline,
        host: None,
    }
}

fn live() -> wall_core::conn::PanelConnState {
    wall_core::conn::PanelConnState::Live {
        instance: "i".into(),
        generation: 1,
    }
}

/// rvh-1: a refusal after the hold is granted (a refit's resize too large) keeps the
/// lease, and leaving fullscreen still releases it.
#[test]
fn a_refusal_after_the_grant_keeps_the_hold_and_its_release() {
    let mut h = strips_on();
    attach_terminal(&mut h, "ph", Some(handset_owner()));
    h.settle();
    ownership_asks(&mut h);
    h.run_ok("wall.fullscreen on ph");
    ownership_asks(&mut h);
    grant_hold(&mut h, "ph", 150, 40);
    h.wall.set_viewport(1300.0, 800.0, 1.0);
    h.settle();
    h.wall
        .terminal_resize_rejected("ph", wall_core::conn::ResizeRejectReason::TooLarge);
    h.settle();
    h.run_ok("wall.fullscreen off");
    assert_eq!(ownership_asks(&mut h), ["release ph"]);
}

/// rvh-2: refits before the grant ask no second take; once granted, it is sized to what
/// fullscreen wants by then.
#[test]
fn refits_before_the_grant_ask_once_and_the_size_follows_the_grant() {
    let mut h = strips_on();
    attach_terminal(&mut h, "ag", None);
    h.settle();
    ownership_asks(&mut h);
    h.run_ok("wall.fullscreen on ag");
    let asks = ownership_asks(&mut h);
    assert_eq!(asks.len(), 1, "{asks:?}");
    h.wall.set_viewport(1300.0, 800.0, 1.0);
    h.settle();
    h.wall.set_viewport(1500.0, 950.0, 1.0);
    h.settle();
    assert_eq!(
        ownership_asks(&mut h),
        Vec::<String>::new(),
        "one take out at a time"
    );
    let want = h.wall.model().terminal("ag").unwrap().box_size();
    resizes_of(&mut h, "ag");
    // termd grants the first ask, at its size.
    let asked: Vec<u32> = asks[0]
        .split_whitespace()
        .nth(2)
        .unwrap()
        .split('x')
        .map(|n| n.parse().unwrap())
        .collect();
    assert_ne!(
        (asked[0], asked[1]),
        want,
        "the window changed while it was out"
    );
    use wall_core::conn::Role;
    h.wall.terminal_role("ag", Role::Own);
    h.pump();
    assert_eq!(resizes_of(&mut h, "ag").last(), Some(&want), "sized to now");
}

/// rvh-3: after the release nothing resizes it as ours until termd's role says the
/// release is done, and re-entering fullscreen in that window asks a hold afterwards.
#[test]
fn a_hold_being_let_go_is_not_resized_as_ours_and_reentering_asks_after_it() {
    use wall_core::conn::Role;
    let mut h = strips_on();
    let t1 = h.spawn();
    attach_terminal(&mut h, "ph", Some(handset_owner()));
    h.run_ok(&format!("wall.group {t1} ph"));
    h.settle();
    let gid = h.wall.groups().group_of(&t1).unwrap();
    ownership_asks(&mut h);
    h.run_ok(&format!("wall.maximize on {gid}"));
    h.settle();
    assert!(ownership_asks(&mut h)
        .iter()
        .any(|a| a.starts_with("take ph ")));
    grant_hold(&mut h, "ph", 150, 40);
    resizes_of(&mut h, "ph");
    h.run_ok("wall.maximize off");
    h.settle();
    assert_eq!(ownership_asks(&mut h), ["release ph"]);
    assert_eq!(resizes_of(&mut h, "ph"), [], "no resize after the release");
    // Back in before termd's role event: no take, no resize yet.
    h.run_ok(&format!("wall.maximize on {gid}"));
    h.settle();
    assert_eq!(ownership_asks(&mut h), Vec::<String>::new());
    assert_eq!(resizes_of(&mut h, "ph"), []);
    // termd: released, the handset owns it again. Now the hold is asked.
    h.wall.terminal_role("ph", Role::Attach);
    h.wall.terminal_owner("ph", Some(handset_owner()));
    h.pump();
    let asks = ownership_asks(&mut h);
    assert!(
        asks.len() == 1 && asks[0].starts_with("take ph ") && asks[0].ends_with(" transient"),
        "{asks:?}"
    );
}

/// rvh-4 (wall side): a hold's connection drops (termd ends the lease with it); back live,
/// nothing is resized as ours on the stale role, and once termd says it is not ours the
/// hold is asked again (no recall by term-session: the wall is the only controller).
#[test]
fn a_hold_lost_with_its_connection_is_asked_again_once_termd_says_so() {
    use wall_core::conn::Role;
    let mut h = strips_on();
    attach_terminal(&mut h, "ag", None);
    h.settle();
    ownership_asks(&mut h);
    h.run_ok("wall.fullscreen on ag");
    ownership_asks(&mut h);
    grant_hold(&mut h, "ag", 150, 40);
    resizes_of(&mut h, "ag");
    h.wall.terminal_conn_state("ag", reconnecting());
    h.wall.terminal_conn_state("ag", live());
    h.settle();
    assert_eq!(
        ownership_asks(&mut h),
        Vec::<String>::new(),
        "no release to a dead lease"
    );
    assert_eq!(resizes_of(&mut h, "ag"), [], "not ours on a stale role");
    h.wall.terminal_role("ag", Role::Attach);
    h.wall.terminal_owner("ag", None);
    h.settle();
    let asks = ownership_asks(&mut h);
    assert!(
        asks.len() == 1 && asks[0].ends_with(" transient"),
        "{asks:?}"
    );
}

/// rvh-5: a layout take refused without an owner (busy) is not asked on every relayout.
#[test]
fn a_layout_take_refused_without_an_owner_is_not_asked_again() {
    let mut h = strips_on();
    let t1 = h.spawn();
    attach_terminal(&mut h, "ag", None);
    h.settle();
    ownership_asks(&mut h);
    h.run_ok(&format!("wall.group {t1} ag"));
    assert_eq!(ownership_asks(&mut h).len(), 1);
    h.wall
        .terminal_resize_rejected("ag", wall_core::conn::ResizeRejectReason::ReadOnly);
    let gid = h.wall.groups().group_of(&t1).unwrap();
    let t3 = h.spawn();
    h.run_ok(&format!("wall.group.add {gid} {t3}"));
    h.settle();
    assert_eq!(ownership_asks(&mut h), Vec::<String>::new());
}

/// rvh-6: a layout take out when the connection drops is asked again by the next layout.
#[test]
fn a_layout_take_lost_with_its_connection_is_asked_again() {
    let mut h = strips_on();
    let t1 = h.spawn();
    attach_terminal(&mut h, "ag", None);
    h.settle();
    ownership_asks(&mut h);
    h.run_ok(&format!("wall.group {t1} ag"));
    assert_eq!(ownership_asks(&mut h).len(), 1);
    h.wall.terminal_conn_state("ag", reconnecting());
    h.wall.terminal_conn_state("ag", live());
    let gid = h.wall.groups().group_of(&t1).unwrap();
    let t3 = h.spawn();
    h.run_ok(&format!("wall.group.add {gid} {t3}"));
    h.settle();
    let asks = ownership_asks(&mut h);
    assert!(
        asks.len() == 1 && asks[0].ends_with(" if_vacant"),
        "{asks:?}"
    );
}

/// rvh-7: a person's resize racing the layout's take answers for itself: its refusal
/// opens the "Owned by … · Take & resize?" prompt.
#[test]
fn a_resize_racing_the_layout_take_keeps_its_prompt() {
    let mut h = strips_on();
    let t1 = h.spawn();
    attach_terminal(&mut h, "ag", None);
    h.settle();
    ownership_asks(&mut h);
    h.run_ok(&format!("wall.group {t1} ag"));
    assert_eq!(ownership_asks(&mut h).len(), 1);
    h.run_ok("terminal.resize ag 90 20");
    assert!(ownership_asks(&mut h)
        .iter()
        .any(|a| a == "take ag 90x20 if_vacant"));
    h.wall.terminal_resize_rejected(
        "ag",
        wall_core::conn::ResizeRejectReason::Owned(Some(handset_owner())),
    );
    assert!(
        h.wall.model().pending_resize_confirm().is_some(),
        "the person's prompt"
    );
}

/// rvh-4, the other order: termd says the lease is over before the connection is back.
#[test]
fn a_hold_lost_with_its_connection_is_asked_again_when_the_role_comes_first() {
    use wall_core::conn::Role;
    let mut h = strips_on();
    attach_terminal(&mut h, "ag", None);
    h.settle();
    ownership_asks(&mut h);
    h.run_ok("wall.fullscreen on ag");
    ownership_asks(&mut h);
    grant_hold(&mut h, "ag", 150, 40);
    h.wall.terminal_conn_state("ag", reconnecting());
    h.wall.terminal_role("ag", Role::Attach);
    h.wall.terminal_owner("ag", None);
    h.settle();
    assert_eq!(
        ownership_asks(&mut h),
        Vec::<String>::new(),
        "not while it is away"
    );
    h.wall.terminal_conn_state("ag", live());
    h.settle();
    let asks = ownership_asks(&mut h);
    assert!(
        asks.len() == 1 && asks[0].ends_with(" transient"),
        "{asks:?}"
    );
}

fn live_gen(generation: u64) -> wall_core::conn::PanelConnState {
    wall_core::conn::PanelConnState::Live {
        instance: "i".into(),
        generation,
    }
}

/// rvh-4, an engine upgrade: termd drops every lease with the old brain and the
/// connection stays live at a new generation. Not "taken back": fullscreen asks again,
/// whichever of the role and the generation comes first.
#[test]
fn a_hold_ended_by_an_engine_upgrade_is_asked_again() {
    use wall_core::conn::Role;
    for role_first in [true, false] {
        let mut h = strips_on();
        attach_terminal(&mut h, "ag", None);
        h.wall.terminal_conn_state("ag", live_gen(1));
        h.settle();
        ownership_asks(&mut h);
        h.run_ok("wall.fullscreen on ag");
        ownership_asks(&mut h);
        grant_hold(&mut h, "ag", 150, 40);
        if role_first {
            h.wall.terminal_role("ag", Role::Attach);
            h.wall.terminal_owner("ag", None);
            h.wall.terminal_conn_state("ag", live_gen(2));
        } else {
            h.wall.terminal_conn_state("ag", live_gen(2));
            h.wall.terminal_role("ag", Role::Attach);
            h.wall.terminal_owner("ag", None);
        }
        h.settle();
        let asks = ownership_asks(&mut h);
        assert!(
            asks.len() == 1 && asks[0].ends_with(" transient"),
            "role first: {role_first}: {asks:?}"
        );
    }
}

/// rvh-4, the order a real `g3d upgrade` gave on a scratch wall: termd demotes the lease
/// (role Attach), the connection reconnects, and comes back live on the new engine.
#[test]
fn a_hold_ended_by_an_upgrade_in_the_order_termd_sends_is_asked_again() {
    use wall_core::conn::Role;
    let mut h = strips_on();
    attach_terminal(&mut h, "ag", None);
    h.wall.terminal_conn_state("ag", live_gen(1));
    h.settle();
    ownership_asks(&mut h);
    h.run_ok("wall.fullscreen on ag");
    ownership_asks(&mut h);
    grant_hold(&mut h, "ag", 150, 40);
    h.wall.terminal_role("ag", Role::Attach);
    h.wall.terminal_conn_state(
        "ag",
        wall_core::conn::PanelConnState::Reconnecting {
            reason: wall_core::conn::ReconnectReason::TermdRestart,
            host: None,
        },
    );
    h.wall.terminal_conn_state("ag", live_gen(2));
    h.wall.terminal_role("ag", Role::Attach);
    h.settle();
    let asks = ownership_asks(&mut h);
    assert!(
        asks.len() == 1 && asks[0].ends_with(" transient"),
        "{asks:?}"
    );
}

// ── Hold confirm-pass fixes (rvh N1–N4, 2026-12-11) ──────────────────────────

/// N1: a hold let go before termd granted it is just forgotten (whatever the wall sends
/// next, termd handles after the release): fullscreen asks again, and the layout's own
/// durable take is sized as ours afterwards.
#[test]
fn a_hold_let_go_before_its_grant_blocks_nothing_after() {
    use wall_core::conn::Role;
    let mut h = strips_on();
    let t1 = h.spawn();
    attach_terminal(&mut h, "ag", None);
    h.settle();
    ownership_asks(&mut h);
    h.run_ok("wall.fullscreen on ag");
    h.run_ok("wall.fullscreen off");
    h.settle();
    let asks = ownership_asks(&mut h);
    assert!(asks.len() == 2 && asks[1] == "release ag", "{asks:?}");
    // termd: granted and released, which may reach the wall as no role change at all.
    h.run_ok("wall.fullscreen on ag");
    h.settle();
    let asks = ownership_asks(&mut h);
    assert!(
        asks.len() == 1 && asks[0].ends_with(" transient"),
        "asked again: {asks:?}"
    );
    h.run_ok("wall.fullscreen off");
    h.settle();
    ownership_asks(&mut h);
    // Into a column: the layout takes it for good, and resizes it as ours from then on.
    h.run_ok(&format!("wall.group {t1} ag"));
    h.settle();
    let asks = ownership_asks(&mut h);
    let take = asks
        .iter()
        .find(|a| a.ends_with(" if_vacant"))
        .expect("the layout's take");
    let size: Vec<u32> = take
        .split_whitespace()
        .nth(2)
        .unwrap()
        .split('x')
        .map(|n| n.parse().unwrap())
        .collect();
    h.wall.terminal_role("ag", Role::Own);
    h.wall.terminal_resized("ag", size[0], size[1]);
    h.settle();
    resizes_of(&mut h, "ag");
    let gid = h.wall.groups().group_of(&t1).unwrap();
    let t3 = h.spawn();
    h.run_ok(&format!("wall.group.add {gid} {t3}"));
    h.settle();
    assert!(!resizes_of(&mut h, "ag").is_empty(), "sized as ours");
}

/// N2 and N4 (a durable take during fullscreen): once termd says the wall owns it for
/// good, no hold is left: fullscreen sizes it as ours and nothing is released on exit.
#[test]
fn a_terminal_the_wall_comes_to_own_is_sized_as_ours_and_not_released() {
    use wall_core::conn::Role;
    for refused_first in [true, false] {
        let mut h = strips_on();
        attach_terminal(&mut h, "ph", Some(handset_owner()));
        h.settle();
        ownership_asks(&mut h);
        h.run_ok("wall.fullscreen on ph");
        ownership_asks(&mut h);
        grant_hold(&mut h, "ph", 150, 40);
        if refused_first {
            // The handset takes it back (Refused), then a person takes it on the wall.
            h.wall.terminal_role("ph", Role::Attach);
            h.wall.terminal_owner("ph", Some(handset_owner()));
            h.wall.terminal_resized("ph", 60, 20);
            h.settle();
            h.wall.terminal_role("ph", Role::Own);
        }
        // termd: the wall owns it for good.
        h.wall.terminal_owner(
            "ph",
            Some(OwnerInfo {
                conn: 1,
                client: "glyph3d-wall".into(),
                transient: false,
            }),
        );
        h.settle();
        resizes_of(&mut h, "ph");
        h.wall.set_viewport(1300.0, 800.0, 1.0);
        h.settle();
        assert!(
            !resizes_of(&mut h, "ph").is_empty(),
            "refused first: {refused_first}: sized as ours"
        );
        h.run_ok("wall.fullscreen off");
        assert_eq!(
            ownership_asks(&mut h),
            Vec::<String>::new(),
            "refused first: {refused_first}: the person's ownership is kept"
        );
    }
}

/// N4: a person's own refused take on a terminal whose hold was refused gets its prompt.
#[test]
fn a_persons_refused_take_on_a_held_terminal_gets_its_prompt() {
    let mut h = strips_on();
    attach_terminal(&mut h, "ag", None);
    h.settle();
    ownership_asks(&mut h);
    h.run_ok("wall.fullscreen on ag");
    ownership_asks(&mut h);
    h.wall
        .terminal_resize_rejected("ag", wall_core::conn::ResizeRejectReason::ReadOnly);
    h.run_ok("terminal.resize ag 90 20");
    assert!(ownership_asks(&mut h)
        .iter()
        .any(|a| a == "take ag 90x20 if_vacant"));
    assert!(!h.wall.model().asks_on_its_own("ag"), "the person's: said");
    h.wall.terminal_resize_rejected(
        "ag",
        wall_core::conn::ResizeRejectReason::Owned(Some(handset_owner())),
    );
    assert!(
        h.wall.model().pending_resize_confirm().is_some(),
        "the prompt"
    );
}

/// N3: while the window is hidden fullscreen holds nothing (the handset has its size
/// back); shown again, it asks its hold again.
#[test]
fn a_hidden_window_lets_its_holds_go_and_asks_again_when_shown() {
    use wall_core::conn::Role;
    let mut h = strips_on();
    attach_terminal(&mut h, "ph", Some(handset_owner()));
    h.settle();
    ownership_asks(&mut h);
    h.run_ok("wall.fullscreen on ph");
    ownership_asks(&mut h);
    grant_hold(&mut h, "ph", 150, 40);
    assert!(h.wall.set_window_visible(false));
    h.settle();
    assert_eq!(ownership_asks(&mut h), ["release ph"]);
    h.wall.terminal_role("ph", Role::Attach);
    h.wall.terminal_owner("ph", Some(handset_owner()));
    h.wall.set_viewport(1300.0, 800.0, 1.0);
    h.settle();
    assert_eq!(
        ownership_asks(&mut h),
        Vec::<String>::new(),
        "nothing while hidden"
    );
    assert!(h.wall.set_window_visible(true));
    h.settle();
    let asks = ownership_asks(&mut h);
    assert!(
        asks.len() == 1 && asks[0].ends_with(" transient"),
        "{asks:?}"
    );
}

/// N2 without owner news (a termd without owner_meta): the role alone saying the wall owns
/// it ends a refused hold, and fullscreen sizes it as ours.
#[test]
fn a_refused_hold_the_wall_comes_to_own_by_role_alone_is_sized_as_ours() {
    use wall_core::conn::Role;
    let mut h = strips_on();
    attach_terminal(&mut h, "ag", None);
    h.settle();
    ownership_asks(&mut h);
    h.run_ok("wall.fullscreen on ag");
    ownership_asks(&mut h);
    h.wall
        .terminal_resize_rejected("ag", wall_core::conn::ResizeRejectReason::ReadOnly);
    h.wall.terminal_role("ag", Role::Own);
    h.settle();
    resizes_of(&mut h, "ag");
    h.wall.set_viewport(1300.0, 800.0, 1.0);
    h.settle();
    assert!(!resizes_of(&mut h, "ag").is_empty(), "sized as ours");
}

// ── Hold second-confirm fixes (rvh C2, C3, 2026-12-11) ───────────────────────

/// C2: a refit outside fullscreen's own pass while the window is hidden (a column's
/// relayout) records a size to take again; termd's release event must not then ask it
/// while the window is still hidden.
#[test]
fn a_hidden_window_asks_no_hold_when_its_release_lands() {
    use wall_core::conn::Role;
    let mut h = strips_on();
    let t1 = h.spawn();
    attach_terminal(&mut h, "ph", Some(handset_owner()));
    h.run_ok(&format!("wall.group {t1} ph"));
    h.settle();
    let gid = h.wall.groups().group_of(&t1).unwrap();
    ownership_asks(&mut h);
    h.run_ok(&format!("wall.maximize on {gid}"));
    h.settle();
    ownership_asks(&mut h);
    grant_hold(&mut h, "ph", 150, 40);
    assert!(h.wall.set_window_visible(false));
    assert_eq!(ownership_asks(&mut h), ["release ph"]);
    // The column changes while hidden (its gap: every cell is refit, outside fullscreen's
    // own pass), and termd's release event lands before any other pass.
    h.run_ok(&format!("wall.group.gap {gid} 6"));
    h.wall.terminal_role("ph", Role::Attach);
    h.wall.terminal_owner("ph", Some(handset_owner()));
    h.settle();
    assert_eq!(
        ownership_asks(&mut h),
        Vec::<String>::new(),
        "not while hidden"
    );
    assert!(h.wall.set_window_visible(true));
    h.settle();
    assert!(
        ownership_asks(&mut h)
            .iter()
            .any(|a| a.starts_with("take ph ")),
        "asked when shown"
    );
}

/// C3: a refusal while both a person's ask and the hold's take are out leaves the hold
/// refused (whichever it answered), not waiting on a take that may be gone.
#[test]
fn a_refusal_with_a_persons_ask_and_the_holds_take_out_ends_the_hold() {
    let mut h = strips_on();
    attach_terminal(&mut h, "ag", None);
    h.settle();
    ownership_asks(&mut h);
    h.run_ok("wall.fullscreen on ag");
    assert_eq!(ownership_asks(&mut h).len(), 1, "the hold's take");
    h.run_ok("terminal.resize ag 90 20");
    ownership_asks(&mut h);
    h.wall.terminal_resize_rejected(
        "ag",
        wall_core::conn::ResizeRejectReason::Owned(Some(handset_owner())),
    );
    assert!(
        h.wall.model().pending_resize_confirm().is_some(),
        "the person's prompt"
    );
    h.run_ok("wall.fullscreen off");
    assert_eq!(
        ownership_asks(&mut h),
        Vec::<String>::new(),
        "no hold left waiting (nothing to release)"
    );
}

// ── Rows polish batch: UI top/bottom edge covers (lane C, 2026-12-11) ────────

/// Fullscreen and maximize keep clear of bottom and top host UI covers (such as
/// the kit's bottom status bar), refitting once after `REFIT_SETTLE_MS` when a
/// cover changes while active (no per-frame refit).
#[test]
fn fullscreen_and_maximize_keep_clear_of_bottom_and_top_covers_and_settle_on_change() {
    use wall_core::dock::UiCovers;

    let mut h = strips_on();
    let (vw, vh) = h.wall.camera().view();
    let t1 = h.spawn();
    let t2 = h.spawn();
    h.run_ok(&format!("wall.group {t1} {t2}"));
    h.run_ok(&format!("wall.focus {t1}"));

    assert!(!h.wall.set_ui_covers(UiCovers::default()));
    h.run_ok("wall.fullscreen on");
    h.settle();
    let tall_rows = h.wall.terminal(&t1).expect("t1").rows;
    let pad = h.wall.config().fullscreen_pad;

    let resizes = |h: &mut Harness| {
        h.wall
            .drain_effects()
            .into_iter()
            .filter_map(|e| match e {
                WallEffect::ResizeTerminal { id, cols, rows, .. } => Some((id, cols, rows)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    resizes(&mut h);

    // Step the bottom cover across 10 frames (16 ms apart): reports change, settles
    // without asking termd mid-change, then issues one resize after REFIT_SETTLE_MS.
    for i in 1..=10 {
        let changed = h.wall.set_ui_covers(UiCovers {
            bottom: 12.0 * f64::from(i),
            ..UiCovers::default()
        });
        assert!(
            changed,
            "bottom cover step {i} reports change in fullscreen"
        );
        h.now_ms += 16.0;
        let animating = h.wall.tick(0.016, h.now_ms);
        assert!(animating, "settle timer keeps ticks running");
        assert_eq!(resizes(&mut h), [], "step {i}: no per-frame resize");
    }
    // Unchanged cover (within 0.5 px) does not trigger another change.
    assert!(
        !h.wall.set_ui_covers(UiCovers {
            bottom: 120.2,
            ..UiCovers::default()
        }),
        "sub-0.5px jitter ignored"
    );
    let mut asked = Vec::new();
    for _ in 0..30 {
        h.now_ms += 16.0;
        h.wall.tick(0.016, h.now_ms);
        for (id, cols, rows) in resizes(&mut h) {
            asked.push((id.clone(), cols, rows));
            h.screens
                .insert(id.clone(), Screen::new(cols as u16, rows as u16));
            h.wall.terminal_resized(&id, cols, rows);
        }
    }
    assert_eq!(asked.len(), 1, "exactly one settled resize: {asked:?}");
    assert_eq!(asked[0].0, t1);
    assert!(
        asked[0].2 < tall_rows,
        "bottom cover 120px must shrink rows: {} < {tall_rows}",
        asked[0].2
    );
    h.settle();

    let sbox = |h: &Harness, id: &str, body_only: bool| {
        let rect = if body_only {
            h.wall.model().terminal_rect(id).expect("body rect")
        } else {
            h.wall.window_rect(id).expect("window rect")
        };
        h.wall.camera().to_screen_box(rect)
    };
    let fb = h
        .frame()
        .fullscreen_backdrop
        .expect("fullscreen backdrop active");
    assert!((fb.area.height - (vh - 120.0)).abs() < 1e-6);
    let b1 = sbox(&h, &t1, true);
    assert!(
        b1.bottom <= vh - 120.0 - pad + 1.0,
        "solo fullscreen bottom {:.1} must stay clear of 120px bottom cover (<= {:.1})",
        b1.bottom,
        vh - 120.0 - pad
    );

    // Add left + top + bottom covers together and settle.
    let covers = UiCovers {
        left: 44.0,
        right: 0.0,
        top: 40.0,
        bottom: 80.0,
    };
    assert!(h.wall.set_ui_covers(covers));
    h.settle();
    let fb2 = h.frame().fullscreen_backdrop.expect("fullscreen backdrop");
    assert!((fb2.area.left - 44.0).abs() < 1e-6);
    assert!((fb2.area.top - 40.0).abs() < 1e-6);
    assert!((fb2.area.width - (vw - 44.0)).abs() < 1e-6);
    assert!((fb2.area.height - (vh - 40.0 - 80.0)).abs() < 1e-6);
    let b2 = sbox(&h, &t1, true);
    assert!(b2.left >= 44.0 + pad - 1.0, "left clear: {b2:?}");
    assert!(b2.top >= 40.0 + pad - 1.0, "top clear: {b2:?}");
    assert!(
        b2.bottom <= vh - 80.0 - pad + 1.0,
        "bottom clear: {b2:?} (vh={vh}, pad={pad})"
    );

    // Maximize the two-terminal column with the same covers: both windows stay clear.
    h.run_ok("wall.fullscreen off");
    h.settle();
    h.run_ok("wall.maximize on");
    h.settle();
    let fb_max = h.frame().fullscreen_backdrop.expect("maximize backdrop");
    assert!((fb_max.area.top - 40.0).abs() < 1e-6);
    assert!((fb_max.area.height - (vh - 40.0 - 80.0)).abs() < 1e-6);
    for id in [&t1, &t2] {
        let w = sbox(&h, id, false);
        assert!(w.left >= 44.0 - 1.0, "{id} left clear: {w:?}");
        assert!(w.top >= 40.0 - 1.0, "{id} top clear: {w:?}");
        assert!(
            w.bottom <= vh - 80.0 + 1.0,
            "{id} bottom clear of status bar: {w:?} (vh={vh})"
        );
    }
}

/// Framing (`wall.fit`, `wall.go`, `wall.overview`), `reveal` (focus follow), and the
/// minimap's viewport (`StripsView.viewport` + `wall.pan`) all respect bottom and top
/// host UI covers alongside left/right covers.
#[test]
fn fit_framing_overview_reveal_and_minimap_viewport_keep_clear_of_bottom_and_top_covers() {
    use wall_core::dock::UiCovers;

    let mut h = strips_on();
    let (vw, vh) = h.wall.camera().view();
    let make_agent = |name: &str| wall_core::bus::AgentRecord {
        name: name.to_owned(),
        host: Some("local".to_owned()),
        live: true,
        host_reachable: true,
        status: Some("idle".to_owned()),
        ..Default::default()
    };
    h.wall.set_bus_snapshot(
        Some(wall_core::bus::AgentsSnapshot {
            host: Some("local".to_owned()),
            agents: vec![make_agent("a1"), make_agent("a2")],
            ..Default::default()
        }),
        "",
    );
    for id in ["gx-a1", "gx-a2"] {
        h.screens.insert(id.to_owned(), Screen::new(80, 24));
        h.wall.terminal_appeared(TerminalAppeared::new(id, 80, 24));
    }
    let s1 = h.spawn();
    let s2 = h.spawn();
    h.run_ok("wall.group gx-a1 gx-a2");
    let gid = h.wall.groups().ids().into_iter().next().expect("group");
    h.pump();

    let covers = UiCovers {
        left: 44.0,
        right: 20.0,
        top: 36.0,
        bottom: 160.0,
    };
    h.wall.set_ui_covers(covers);
    let area_cy = covers.top + (vh - covers.top - covers.bottom) * 0.5;
    let area_cx = covers.left + (vw - covers.left - covers.right) * 0.5;

    // 1. `wall.fit` fits every terminal inside [left, vw-right] × [top, vh-bottom] and
    //    centres vertically in the uncovered area.
    h.run_ok("wall.fit");
    h.settle();
    let mut min_top = f64::INFINITY;
    let mut max_bottom = f64::NEG_INFINITY;
    for id in ["gx-a1", "gx-a2", s1.as_str(), s2.as_str()] {
        let win = h.wall.window_rect(id).expect("win rect");
        let sb = h.wall.camera().to_screen_box(win);
        assert!(sb.left >= covers.left - 1.0, "{id} left: {sb:?}");
        assert!(sb.right <= vw - covers.right + 1.0, "{id} right: {sb:?}");
        assert!(sb.top >= covers.top - 1.0, "{id} top: {sb:?}");
        assert!(
            sb.bottom <= vh - covers.bottom + 1.0,
            "{id} bottom: {sb:?} (vh={vh})"
        );
        min_top = min_top.min(sb.top);
        max_bottom = max_bottom.max(sb.bottom);
    }
    let fit_cy = 0.5 * (min_top + max_bottom);
    assert!(
        (fit_cy - area_cy).abs() < 2.0,
        "wall.fit vertical center {fit_cy:.1} must match uncovered area center {area_cy:.1}"
    );

    // 2. `wall.go <unit>` frames both a lone terminal and a column inside the uncovered area.
    h.run_ok(&format!("wall.go {s1}"));
    h.settle();
    let s1_box = h
        .wall
        .camera()
        .to_screen_box(h.wall.window_rect(&s1).expect("s1 win"));
    assert!(
        ((s1_box.top + s1_box.bottom) * 0.5 - area_cy).abs() < 2.0,
        "wall.go {s1} centered vertically in uncovered area: {s1_box:?} vs area_cy={area_cy}"
    );
    assert!(
        ((s1_box.left + s1_box.right) * 0.5 - area_cx).abs() < 2.0,
        "wall.go {s1} centered horizontally in uncovered area: {s1_box:?} vs area_cx={area_cx}"
    );

    h.run_ok(&format!("wall.go {gid}"));
    h.settle();
    let g_rect = h
        .wall
        .strips_view()
        .units()
        .find(|u| u.id == gid)
        .expect("group unit")
        .rect;
    let g_box = h.wall.camera().to_screen_box(g_rect);
    assert!(g_box.top >= covers.top - 1.0, "group top clear: {g_box:?}");
    assert!(
        g_box.bottom <= vh - covers.bottom + 1.0,
        "group bottom clear: {g_box:?}"
    );

    // 3. `wall.overview on` keeps every unit across real rows inside the uncovered area
    //    and inside `StripsView.viewport`.
    h.run_ok("wall.overview on");
    h.settle();
    let ov = h.wall.strips_view();
    assert_eq!(ov.rows.len(), 2, "two real rows in overview");
    for u in ov.units() {
        let sb = h.wall.camera().to_screen_box(u.rect);
        assert!(sb.top >= covers.top - 1.0, "overview {} top: {sb:?}", u.id);
        assert!(
            sb.bottom <= vh - covers.bottom + 1.0,
            "overview {} bottom: {sb:?}",
            u.id
        );
        assert!(
            u.rect.min_y >= ov.viewport.min_y - 1.0 && u.rect.max_y <= ov.viewport.max_y + 1.0,
            "overview viewport {:?} must contain unit {} {:?}",
            ov.viewport,
            u.id,
            u.rect
        );
    }
    h.run_ok("wall.overview off");
    h.settle();

    // 4. `reveal` (focus follow) pans a terminal whose bottom is hidden under the bottom
    //    cover back up into the clear area (and likewise for a top cover).
    h.run_ok(&format!("wall.go {s2}"));
    h.settle();
    let s1_win = h.wall.window_rect(&s1).expect("s1 win");
    let z = h.wall.camera().pose().zoom;
    // Place camera so s1's bottom sits at `vh - 80` (inside the 160px bottom cover,
    // which would have been inside `vh - 24` without bottom cover).
    let wanted_bottom = vh - 80.0;
    let cam_y = s1_win.min_y + (wanted_bottom - vh * 0.5) / z;
    let cam_x = 0.5 * (s1_win.min_x + s1_win.max_x);
    h.run_ok(&format!("wall.pan {cam_x:.3} {cam_y:.3}"));
    // Double-check s1 starts clipped by the bottom cover.
    let before_rev = h.wall.camera().to_screen_box(s1_win);
    assert!(
        before_rev.bottom > vh - covers.bottom,
        "precondition: s1 bottom {:.1} under bottom cover (> {:.1})",
        before_rev.bottom,
        vh - covers.bottom
    );
    h.run_ok(&format!("wall.focus {s2}"));
    h.run_ok("wall.strip.focus left");
    assert_eq!(h.wall.focused_id(), Some(s1.as_str()));
    h.settle();
    let after_rev = h.wall.camera().to_screen_box(s1_win);
    assert!(
        after_rev.bottom <= vh - covers.bottom + 1.0,
        "reveal must lift s1 above bottom cover: {:.1} <= {:.1}",
        after_rev.bottom,
        vh - covers.bottom
    );
    assert!(
        after_rev.top >= covers.top - 1.0,
        "reveal must keep s1 below top cover: {:.1} >= {:.1}",
        after_rev.top,
        covers.top
    );

    // 5. `StripsView.viewport` shrinks by all four covers, and `wall.pan` centers it exactly.
    h.run_ok("wall.pan 123.5 -42.25");
    let cam = h.wall.camera();
    let vis = cam.visible_rect();
    let zoom = cam.pose().zoom;
    let vp = h.wall.strips_view().viewport;
    assert!((vp.min_x - (vis.min_x + covers.left / zoom)).abs() < 1e-6);
    assert!((vp.max_x - (vis.max_x - covers.right / zoom)).abs() < 1e-6);
    assert!((vp.min_y - (vis.min_y + covers.bottom / zoom)).abs() < 1e-6);
    assert!((vp.max_y - (vis.max_y - covers.top / zoom)).abs() < 1e-6);
    let vp_cx = 0.5 * (vp.min_x + vp.max_x);
    let vp_cy = 0.5 * (vp.min_y + vp.max_y);
    assert!((vp_cx - 123.5).abs() < 1e-6, "vp_cx={vp_cx}, vp={vp:?}");
    assert!((vp_cy - -42.25).abs() < 1e-6, "vp_cy={vp_cy}, vp={vp:?}");
}

/// The terminals fullscreen shows, by id.
fn elevated(h: &mut Harness) -> Vec<String> {
    let f = h.frame();
    let mut ids: Vec<String> = f
        .terminals
        .iter()
        .filter(|t| t.fullscreen)
        .map(|t| t.id.clone())
        .collect();
    ids.sort();
    ids
}

/// A member added to a maximized column (`wall.group.add`, the group API every join uses)
/// comes out as wide as the column, not at its own width: a terminal of the wall's is
/// resized to it, another device's is held at it (the transient take asks the column's
/// width), and both are shown.
#[test]
fn a_member_added_to_a_maximized_column_comes_out_as_wide_as_the_column() {
    let mut h = strips_on();
    let t1 = h.spawn();
    let t2 = h.spawn();
    let narrow = h.spawn();
    h.run_ok(&format!("terminal.resize {narrow} 50 12"));
    attach_terminal(&mut h, "ag", None);
    h.run_ok(&format!("wall.group {t1} {t2}"));
    h.settle();
    let gid = h.wall.groups().group_of(&t1).unwrap();
    h.run_ok(&format!("wall.maximize on {gid}"));
    h.settle();
    ownership_asks(&mut h);
    let width = h.wall.terminal(&t1).unwrap().cols;

    h.run_ok(&format!("wall.group.add {gid} {narrow}"));
    h.settle();
    assert_eq!(
        h.wall.terminal(&narrow).unwrap().cols,
        width,
        "the wall's own"
    );
    assert_eq!(h.wall.terminal(&t2).unwrap().cols, width);

    h.run_ok(&format!("wall.group.add {gid} ag"));
    h.settle();
    let asks = ownership_asks(&mut h);
    assert_eq!(asks.len(), 1, "one take: {asks:?}");
    assert!(
        asks[0].starts_with(&format!("take ag {width}x")) && asks[0].ends_with(" transient"),
        "another device's, held at the column's width {width}: {asks:?}"
    );
    let mut all = vec![t1, t2, narrow, "ag".to_owned()];
    all.sort();
    assert_eq!(elevated(&mut h), all);
}

/// `⌘D` in a maximized column joins it without leaving the maximize: the new terminal
/// is shown as wide as the rest, and a hold on another device's member stays held (no
/// release and take again, so that device never gets its size back in between).
#[test]
fn a_split_into_a_maximized_column_keeps_its_holds() {
    let mut h = strips_on();
    let t1 = h.spawn();
    attach_terminal(&mut h, "ph", Some(handset_owner()));
    h.run_ok(&format!("wall.group {t1} ph"));
    h.settle();
    let gid = h.wall.groups().group_of(&t1).unwrap();
    h.run_ok(&format!("wall.maximize on {gid}"));
    h.settle();
    assert_eq!(ownership_asks(&mut h).len(), 1, "the hold's take");
    grant_hold(&mut h, "ph", 105, 14);
    h.settle();
    h.run_ok(&format!("wall.focus {t1}"));

    h.key_press("d", "KeyD", MODS_META);
    h.settle();
    let new = h.wall.focused_id().unwrap().to_owned();
    assert_ne!(new, t1);
    assert_eq!(
        h.wall.groups().group_of(&new).as_deref(),
        Some(gid.as_str())
    );
    assert_eq!(
        h.wall.fullscreen().group_id(),
        Some(gid.as_str()),
        "still maximized"
    );
    assert_eq!(
        ownership_asks(&mut h),
        Vec::<String>::new(),
        "the hold stays held"
    );
    let width = h.wall.terminal(&t1).unwrap().cols;
    assert_eq!(h.wall.terminal(&new).unwrap().cols, width);
    assert_eq!(h.wall.terminal("ph").unwrap().cols, width);
    assert_eq!(elevated(&mut h).len(), 3);
}

/// A team growing while its column is maximized: the new member joins at the column's
/// width and is shown.
#[test]
fn a_team_growing_while_maximized_joins_at_the_columns_width() {
    let mut h = Harness::new();
    let fleet = [("lead", ""), ("w1", "lead"), ("w2", "lead")];
    h.wall.set_bus_snapshot(Some(team_fleet(&fleet)), "");
    h.pump();
    for name in ["lead", "w1"] {
        appear_agent(&mut h, name);
    }
    let gid = team_group(&h, "lead").expect("lead's team");
    h.settle();
    h.run_ok(&format!("wall.maximize on {gid}"));
    h.settle();
    let width = h.wall.terminal("gx-lead").unwrap().cols;

    h.screens.insert("gx-w2".to_owned(), Screen::new(60, 20));
    h.wall
        .terminal_appeared(TerminalAppeared::new("gx-w2", 60, 20).with_title("w2"));
    h.pump();
    h.settle();
    assert_eq!(
        h.wall.groups().group(&gid).unwrap().members.len(),
        3,
        "w2 joined"
    );
    assert_eq!(h.wall.fullscreen().group_id(), Some(gid.as_str()));
    assert_eq!(h.wall.terminal("gx-w2").unwrap().cols, width);
    assert_eq!(elevated(&mut h).len(), 3);
}

/// Press `id`'s title bar, move it to `to` (world), read the drop hint there, and
/// release: the hint the drag showed just before the drop. A second apart from the
/// last press, so two drags of one bar are no double click; pressed low on the bar,
/// clear of the top edge's grip (a column member's bar is thin).
fn drag_bar_with_hint(h: &mut Harness, id: &str, to: Point) -> Option<Rect> {
    drag_bar_with_hint_mods(h, id, to, MODS_NONE)
}

/// [`drag_bar_with_hint`], holding `mods` through the move and the release.
fn drag_bar_with_hint_mods(h: &mut Harness, id: &str, to: Point, mods: Mods) -> Option<Rect> {
    h.now_ms += 1000.0;
    let bar = h
        .frame()
        .title_bars
        .iter()
        .find(|b| b.terminal_id == id)
        .expect("title bar")
        .rect;
    let from = h.screen_pt(Point::new(bar.centre().x, bar.min_y + bar.height() * 0.2));
    let to = h.screen_pt(to);
    let down = h.ptr(from, Some(Button::Left), Buttons::LEFT, MODS_NONE);
    h.wall.pointer_down(&down, &h.screens);
    for k in 1..=3 {
        let f = f64::from(k) / 3.0;
        let mv = h.ptr(
            Point::new(from.x + (to.x - from.x) * f, from.y + (to.y - from.y) * f),
            None,
            Buttons::LEFT,
            mods,
        );
        h.wall.pointer_move(&mv, &h.screens);
    }
    let hint = h.frame().drop_preview.map(|d| d.rect);
    let up = h.ptr(to, Some(Button::Left), Buttons::NONE, mods);
    h.wall.pointer_up(&up, &h.screens);
    h.pump();
    h.settle();
    hint
}

/// Rows polish (2026-12-11): the rows stand `arrangeRowGap` apart, and a live edit
/// of it lays them out again.
#[test]
fn strips_rows_stand_the_row_gap_apart() {
    let mut h = strips_on();
    let ids: Vec<String> = (0..2).map(|_| h.spawn()).collect();
    let [t1, t2] = [&ids[0], &ids[1]].map(String::as_str);
    h.run_ok(&format!("wall.focus {t2}"));
    h.run_ok("wall.strip.move down");
    assert_eq!(pane_rows(&h), [ids_of(&[t1]), ids_of(&[t2])]);
    // Between the desktops' boxes, measured at the camera's zoom, where a header may be a
    // little shorter than at the reading zoom the rows are laid out at: the gap is the
    // knob's to within that, and moves with it.
    let between = |h: &Harness| unit_rect_of(h, t1).min_y - unit_rect_of(h, t2).max_y;
    let gap = h.wall.config().arrange_row_gap;
    let at_default = between(&h);
    assert!((at_default - gap).abs() < 0.5, "{at_default} vs {gap}");
    h.run_ok(&format!("wall.config arrangeRowGap {}", gap + 22.0));
    assert!(
        (between(&h) - at_default - 22.0).abs() < 1e-6,
        "{}",
        between(&h)
    );
}

/// A free terminal dragged over a column joins it where the hint shows, between
/// its members; dragged out again (plainly) it leaves it for the slot it is
/// dropped in, or floats off the rows; both undo. Near a column's side it is a
/// slot move beside the column, as between any two units.
#[test]
fn strips_drag_a_terminal_into_a_column_and_back_out() {
    let mut h = strips_on();
    h.wall.set_history(Box::<StackUndo>::default());
    let ids: Vec<String> = (0..4).map(|_| h.spawn()).collect();
    let [t1, t2, t3, t4] = [&ids[0], &ids[1], &ids[2], &ids[3]].map(String::as_str);
    h.run_ok(&format!("wall.group {t2} {t3}"));
    let gid = h.wall.groups().group_of(t2).expect("a column");
    h.run_ok("wall.fit");
    h.settle();
    assert_eq!(rows_of(&h), [ids_of(&[t1, &gid, t4])]);
    let before = positions_of(&h, &[t1, t2, t3, t4]);

    // Over the column, between t2 and t3: the hint is a bar between them.
    let r2 = h.wall.window_rect(t2).expect("t2");
    let r3 = h.wall.window_rect(t3).expect("t3");
    let between = Point::new(r2.centre().x, (r2.min_y + r3.max_y) * 0.5);
    let hint = drag_bar_with_hint(&mut h, t4, between).expect("a hint inside the column");
    assert!(
        hint.min_y >= r3.max_y - 1e-6 && hint.max_y <= r2.min_y + 1e-6,
        "the hint sits between t2 and t3: {hint:?}"
    );
    assert!(hint.min_x <= r2.min_x && hint.max_x >= r2.max_x, "{hint:?}");
    let members = |h: &Harness| h.wall.store().group(&gid).expect("column").members.clone();
    assert_eq!(members(&h), ids_of(&[t2, t4, t3]), "joined between them");
    assert_eq!(rows_of(&h), [ids_of(&[t1, &gid])]);
    h.run_ok("wall.undo");
    assert_eq!(members(&h), ids_of(&[t2, t3]));
    assert_eq!(rows_of(&h), [ids_of(&[t1, &gid, t4])]);
    assert_eq!(positions_of(&h, &[t1, t2, t3, t4]), before);
    let (w1, w4) = (
        h.wall.window_rect(t1).expect("t1"),
        h.wall.window_rect(t4).expect("t4"),
    );
    assert!(
        (w4.height() - w1.height()).abs() < 1e-6,
        "out of the column again, t4 has its own title bar back: {w4:?} vs {w1:?}"
    );

    // Above the first member: it goes first.
    let r2 = h.wall.window_rect(t2).expect("t2");
    let top = Point::new(r2.centre().x, r2.max_y - 1.0);
    drag_bar_with_hint(&mut h, t4, top).expect("a hint");
    assert_eq!(members(&h), ids_of(&[t4, t2, t3]));

    // Dragged out plainly, into the gap left of the column: it leaves it there.
    // The column, focused, moves right for it, and the camera stays: a drop by
    // hand moves no camera.
    h.run_ok(&format!("wall.focus {t2}"));
    h.settle();
    let pose = h.wall.camera().pose();
    let r1 = h.wall.window_rect(t1).expect("t1");
    let col = h.wall.window_rect(t2).expect("t2");
    let gap = Point::new((r1.max_x + col.min_x) * 0.5, r1.centre().y);
    let hint = drag_bar_with_hint(&mut h, t4, gap).expect("a slot hint");
    assert!(
        h.wall.window_rect(t2).expect("t2").min_x > col.min_x,
        "the column moved right"
    );
    assert_eq!(h.wall.camera().pose(), pose, "no camera moved for the drop");
    assert!(hint.max_x <= col.min_x + 1e-6, "{hint:?}");
    assert_eq!(h.wall.groups().group_of(t4), None, "t4 left the column");
    assert_eq!(members(&h), ids_of(&[t2, t3]));
    assert_eq!(rows_of(&h), [ids_of(&[t1, t4, &gid])]);
    h.run_ok("wall.undo");
    assert_eq!(members(&h), ids_of(&[t4, t2, t3]), "undo puts it back in");
    assert_eq!(rows_of(&h), [ids_of(&[t1, &gid])]);

    // Near the column's side, it takes the slot beside the column, not a place in it.
    h.run_ok(&format!("wall.group.remove {t4}"));
    assert_eq!(rows_of(&h), [ids_of(&[t1, &gid, t4])]);
    let col = h.wall.window_rect(t2).expect("t2");
    let side = Point::new(col.min_x + col.width() * 0.05, col.centre().y);
    drag_bar_with_hint(&mut h, t4, side).expect("a slot hint");
    assert_eq!(h.wall.groups().group_of(t4), None);
    assert_eq!(rows_of(&h), [ids_of(&[t1, t4, &gid])]);

    // A member dragged off every row floats there, out of its column (a column of
    // one is none: t2 keeps the column's slot).
    let r1 = h.wall.window_rect(t1).expect("t1");
    let below = Point::new(r1.centre().x, r1.min_y - 4.0 * r1.height());
    assert!(
        drag_bar_with_hint(&mut h, t3, below).is_none(),
        "no hint: it floats"
    );
    assert_eq!(h.wall.groups().group_of(t3), None);
    assert!(h.wall.strips_view().floating.iter().any(|u| u.id == t3));
    assert_eq!(rows_of(&h), [ids_of(&[t1, t4, t2])]);
    let w3 = h.wall.window_rect(t3).expect("t3");
    assert!(
        w3.max_y < r1.min_y - 2.0 * r1.height(),
        "t3 floats where it was dropped, not where its tile was: {w3:?}"
    );
}

/// A tabs column takes a dragged terminal as a tab: the hint is its header.
#[test]
fn strips_drag_a_terminal_onto_a_tabs_column_header_joins_it_as_a_tab() {
    let mut h = strips_on();
    let ids: Vec<String> = (0..3).map(|_| h.spawn()).collect();
    let [t1, t2, t3] = [&ids[0], &ids[1], &ids[2]].map(String::as_str);
    h.run_ok(&format!("wall.group {t1} {t2}"));
    let gid = h.wall.groups().group_of(t1).expect("a column");
    h.run_ok(&format!("wall.column.tabs on {gid}"));
    h.run_ok("wall.fit");
    h.settle();
    let column = h.wall.strips_view().rows[0].units[0].rect;
    let hint = drag_bar_with_hint(&mut h, t3, column.centre()).expect("the header lit");
    assert!(
        (hint.max_y - column.max_y).abs() < 1e-6 && hint.height() < column.height() * 0.5,
        "the hint is the header, on top: {hint:?} of {column:?}"
    );
    assert_eq!(
        h.wall.store().group(&gid).expect("column").members,
        ids_of(&[t1, t2, t3])
    );
    assert_eq!(rows_of(&h), [ids_of(&[&gid])]);
}

/// Taking a member out of its column (the menu's "take out of", `wall.group.remove`)
/// puts it right of the column, wherever focus is; "join … on the left"
/// (`wall.strip.consume left <id>`) puts it back; both undo.
#[test]
fn strips_a_member_taken_out_lands_right_of_its_column_and_joins_back() {
    let mut h = strips_on();
    h.wall.set_history(Box::<StackUndo>::default());
    let ids: Vec<String> = (0..5).map(|_| h.spawn()).collect();
    let [t1, t2, t3, t4, t5] = [&ids[0], &ids[1], &ids[2], &ids[3], &ids[4]].map(String::as_str);
    h.run_ok(&format!("wall.group {t2} {t3} {t4}"));
    let gid = h.wall.groups().group_of(t2).expect("a column");
    assert_eq!(rows_of(&h), [ids_of(&[t1, &gid, t5])]);
    h.run_ok(&format!("wall.focus {t1}"));
    h.run_ok(&format!("wall.group.remove {t4}"));
    assert_eq!(
        rows_of(&h),
        [ids_of(&[t1, &gid, t4, t5])],
        "right of its column"
    );
    h.run_ok("wall.undo");
    assert_eq!(rows_of(&h), [ids_of(&[t1, &gid, t5])]);
    assert_eq!(h.wall.groups().group_of(t4).as_deref(), Some(gid.as_str()));
    h.run_ok(&format!("wall.group.remove {t4}"));
    h.run_ok(&format!("wall.strip.consume left {t4}"));
    assert_eq!(h.wall.groups().group_of(t4).as_deref(), Some(gid.as_str()));
    assert_eq!(rows_of(&h), [ids_of(&[t1, &gid, t5])]);
    assert_eq!(h.wall.focused_id(), Some(t4), "the named one is focused");
    h.run_ok("wall.undo");
    assert_eq!(h.wall.groups().group_of(t4), None);
    assert_eq!(rows_of(&h), [ids_of(&[t1, &gid, t4, t5])]);
}

/// rvr #2: in a column, the member above's outer border halo does not take the
/// thin title bar of the member below it (they stand a `groupGap` apart), even
/// zoomed out far enough that the halo reaches past the top of that bar.
#[test]
fn a_column_members_bar_is_its_own_under_the_halo_of_the_one_above() {
    let mut h = strips_on();
    let ids: Vec<String> = (0..6).map(|_| h.spawn()).collect();
    let [t1, t2] = [&ids[0], &ids[1]].map(String::as_str);
    h.run_ok(&format!("wall.group {t1} {t2}"));
    h.run_ok("wall.fit");
    h.settle();
    h.run_ok(&format!("wall.focus {t1}"));
    h.settle();
    let w1 = h.wall.window_rect(t1).expect("t1");
    let w2 = h.wall.window_rect(t2).expect("t2");
    let body2 = h.wall.terminal_rect(t2).expect("t2");
    let bar = w2.max_y - body2.max_y;
    assert!(w2.max_y < w1.min_y, "t2 stands below t1");
    // Halfway down t2's bar: below its own top grip (40% of the bar), the title.
    let at = Point::new(w2.centre().x, w2.max_y - bar * 0.5);
    let tol = wall_core::model::EDGE_GRAB_PX / h.wall.camera().zoom();
    assert!(
        w1.min_y - at.y < tol,
        "zoomed out so far that t1's halo ({tol}) reaches the point"
    );
    assert_eq!(
        h.wall.hit(at),
        Some(wall_core::pointer::CanvasHit::Terminal {
            id: t2.to_owned(),
            part: wall_core::layout::HitPart::Title
        })
    );
}

/// rvr #5: a terminal dropped where two columns overlap joins the one in front.
#[test]
fn a_terminal_dropped_on_overlapping_columns_joins_the_front_one() {
    let mut h = strips_on();
    let ids: Vec<String> = (0..5).map(|_| h.spawn()).collect();
    let [t1, t2, t3, t4, t5] = [&ids[0], &ids[1], &ids[2], &ids[3], &ids[4]].map(String::as_str);
    h.run_ok(&format!("wall.group {t1} {t2}"));
    h.run_ok(&format!("wall.group {t3} {t4}"));
    let g1 = h.wall.groups().group_of(t1).expect("g1");
    let g2 = h.wall.groups().group_of(t3).expect("g2");
    h.run_ok(&format!("wall.strip.float on {g1}"));
    h.run_ok(&format!("wall.strip.float on {g2}"));
    h.run_ok("wall.fit");
    h.settle();
    // g2 right over g1, then raised in front of it by a click on its header.
    let frame_of = |h: &mut Harness, gid: &str| {
        let f = h.frame();
        let g = f.groups.iter().find(|g| g.id == gid).expect("group");
        (g.frame_rect, g.header_rect)
    };
    let (f1, _) = frame_of(&mut h, &g1);
    let (f2, _) = frame_of(&mut h, &g2);
    h.run_ok(&format!(
        "wall.group.move {g2} {} {}",
        f1.min_x - f2.min_x,
        f1.max_y - f2.max_y
    ));
    h.settle();
    let (_, header2) = frame_of(&mut h, &g2);
    h.now_ms += 1000.0;
    h.click_world(rect_center(header2), MODS_NONE);
    h.settle();
    let (f2, _) = frame_of(&mut h, &g2);
    drag_bar_with_hint(&mut h, t5, f2.centre()).expect("a hint in the front column");
    assert_eq!(h.wall.groups().group_of(t5).as_deref(), Some(g2.as_str()));
}

/// rvr #6: with the grouping key held, a drag the rows take shows the hint its
/// release follows; a member dropped on its own column's header stays in it.
#[test]
fn strips_a_grouping_key_drag_shows_what_its_drop_does() {
    let mut h = strips_on();
    let ids: Vec<String> = (0..4).map(|_| h.spawn()).collect();
    let [t1, t2, t3, t4] = [&ids[0], &ids[1], &ids[2], &ids[3]].map(String::as_str);
    h.run_ok(&format!("wall.group {t2} {t3}"));
    let gid = h.wall.groups().group_of(t2).expect("a column");
    h.run_ok("wall.fit");
    h.settle();
    assert_eq!(rows_of(&h), [ids_of(&[t1, &gid, t4])]);
    // t4 to the gap between t1 and the column, Ctrl+Alt held: a hint, and the slot.
    let r1 = h.wall.window_rect(t1).expect("t1");
    let col = h.wall.window_rect(t2).expect("t2");
    let gap = Point::new((r1.max_x + col.min_x) * 0.5, r1.centre().y);
    let hint = drag_bar_with_hint_mods(&mut h, t4, gap, MODS_NEST);
    assert!(hint.is_some(), "the hint shows what the drop does");
    assert_eq!(rows_of(&h), [ids_of(&[t1, t4, &gid])]);
    // t3 dropped on its own column's header with Ctrl+Alt: it stays in the column.
    let header = {
        let f = h.frame();
        f.groups
            .iter()
            .find(|g| g.id == gid)
            .expect("column")
            .header_rect
    };
    drag_bar_with_hint_mods(&mut h, t3, rect_center(header), MODS_NEST);
    assert_eq!(h.wall.groups().group_of(t3).as_deref(), Some(gid.as_str()));
}

/// rvr (pre-existing): a column member dragged and then cancelled (the window
/// lost focus mid-drag) goes back to its own tile; the column keeps its order.
#[test]
fn a_cancelled_member_drag_keeps_its_columns_order() {
    let mut h = Harness::new();
    let ids: Vec<String> = (0..2).map(|_| h.spawn()).collect();
    let [t1, t2] = [&ids[0], &ids[1]].map(String::as_str);
    h.run_ok(&format!("wall.group {t1} {t2}"));
    let gid = h.wall.groups().group_of(t1).expect("a column");
    h.run_ok(&format!("wall.group.frame {gid}"));
    h.settle();
    let before = h.wall.store().group(&gid).expect("column").members.clone();
    let at = positions_of(&h, &[t1, t2]);
    let bar = h
        .frame()
        .title_bars
        .iter()
        .find(|b| b.terminal_id == t1)
        .expect("bar")
        .rect;
    let w2 = h.wall.window_rect(t2).expect("t2");
    let from = h.screen_pt(Point::new(bar.centre().x, bar.min_y + bar.height() * 0.2));
    let to = h.screen_pt(Point::new(w2.centre().x, w2.min_y + 1.0));
    let down = h.ptr(from, Some(Button::Left), Buttons::LEFT, MODS_NONE);
    h.wall.pointer_down(&down, &h.screens);
    let mv = h.ptr(to, None, Buttons::LEFT, MODS_NONE);
    h.wall.pointer_move(&mv, &h.screens);
    assert!(h.frame().drop_preview.is_some(), "dragging, over t2's tile");
    h.wall.blur();
    h.pump();
    h.settle();
    assert_eq!(h.wall.store().group(&gid).expect("column").members, before);
    assert_eq!(positions_of(&h, &[t1, t2]), at, "both back in their tiles");
}

/// `⌘D` from a lone terminal maximized makes a column of the two, laid out on the canvas
/// first (its split tree built), then maximized: only a split into the column already
/// maximized joins it in place.
#[test]
fn a_split_from_a_lone_maximized_terminal_lays_its_new_column_out() {
    let mut h = strips_on();
    let t1 = h.spawn();
    h.settle();
    h.run_ok(&format!("wall.maximize on {t1}"));
    h.settle();
    h.key_press("d", "KeyD", MODS_META);
    h.settle();
    let gid = h.wall.groups().group_of(&t1).expect("a column of the two");
    assert_eq!(h.wall.fullscreen().group_id(), Some(gid.as_str()));
    assert!(
        h.wall.groups().group(&gid).unwrap().split.is_some(),
        "the new column is laid out"
    );
    assert_eq!(elevated(&mut h).len(), 2);
}

/// A split in another column while one is maximized carries the maximize there and
/// leaves the first by its exit: a member that joined it while maximized is laid out in
/// it again (the column's width, under the others), not left at its own size.
#[test]
fn a_split_in_another_column_while_maximized_relays_the_column_left() {
    let mut h = strips_on();
    let (a1, a2, b1, b2, n) = (h.spawn(), h.spawn(), h.spawn(), h.spawn(), h.spawn());
    h.run_ok(&format!("terminal.resize {n} 50 12"));
    h.run_ok(&format!("wall.group {a1} {a2}"));
    h.run_ok(&format!("wall.group {b1} {b2}"));
    h.settle();
    let ga = h.wall.groups().group_of(&a1).unwrap();
    let gb = h.wall.groups().group_of(&b1).unwrap();
    h.run_ok(&format!("wall.maximize on {ga}"));
    h.settle();
    h.run_ok(&format!("wall.group.add {ga} {n}"));
    h.settle();

    h.run_ok(&format!("wall.split down {b1}"));
    h.settle();
    assert_eq!(h.wall.fullscreen().group_id(), Some(gb.as_str()));
    let (ta, tn) = (h.wall.terminal(&a1).unwrap(), h.wall.terminal(&n).unwrap());
    assert_eq!(tn.cols, ta.cols, "the joined member at the column's width");
    assert!(
        (tn.position.x - ta.position.x).abs() < 1e-6,
        "and in the column: {} vs {}",
        tn.position.x,
        ta.position.x
    );
}

/// Taking one of two members out of a maximized column dissolves it, and the maximize on
/// it ends (as an ungroup's does): both get their canvas back and the hold on another
/// device's member is let go, not left on a column that is gone.
#[test]
fn a_maximized_column_dissolved_by_a_remove_ends_its_maximize() {
    let mut h = strips_on();
    let t1 = h.spawn();
    attach_terminal(&mut h, "ph", Some(handset_owner()));
    h.run_ok(&format!("wall.group {t1} ph"));
    h.settle();
    let gid = h.wall.groups().group_of(&t1).unwrap();
    let canvas_cols = h.wall.terminal(&t1).unwrap().cols;
    h.run_ok(&format!("wall.maximize on {gid}"));
    h.settle();
    grant_hold(&mut h, "ph", 105, 14);
    h.settle();
    ownership_asks(&mut h);

    h.run_ok("wall.group.remove ph");
    h.settle();
    assert!(
        h.wall.groups().group(&gid).is_none(),
        "the column dissolved"
    );
    assert!(!h.wall.fullscreen().active(), "its maximize ended");
    assert_eq!(ownership_asks(&mut h), ["release ph"]);
    assert_eq!(
        h.wall.terminal(&t1).unwrap().cols,
        canvas_cols,
        "t1's canvas back"
    );
    assert!(elevated(&mut h).is_empty());
}

// ── Desktops batch (lane D3: DesktopView, overview, Wall list) ───────────────

/// `Wall::desktops_view()` / `desktop_view(id)`, overview (`⌘O`), and the kit's
/// Wall list (`Wall::shell()`) expose desktops in row order with their columns,
/// panes, tabbed state, and waiting-agent attention.
#[test]
fn desktops_view_overview_and_wall_shell_reflect_desktops_and_panes() {
    let mut h = strips_on();
    let make_agent = |name: &str, status: &str| wall_core::bus::AgentRecord {
        name: name.to_owned(),
        host: Some("local".to_owned()),
        live: true,
        host_reachable: true,
        status: Some(status.to_owned()),
        ..Default::default()
    };
    h.wall.set_bus_snapshot(
        Some(wall_core::bus::AgentsSnapshot {
            host: Some("local".to_owned()),
            agents: vec![
                make_agent("lead", "processing"),
                make_agent("worker", "waiting"),
            ],
            ..Default::default()
        }),
        "",
    );
    for id in ["gx-lead", "gx-worker"] {
        h.screens.insert(id.to_owned(), Screen::new(80, 24));
        h.wall.terminal_appeared(TerminalAppeared::new(id, 80, 24));
    }
    let shell = h.spawn();
    h.run_ok("wall.group gx-lead gx-worker");
    let gid = h
        .wall
        .groups()
        .ids()
        .into_iter()
        .next()
        .expect("desktop id");
    h.run_ok(&format!("wall.group.rename {gid} team"));
    h.run_ok(&format!("wall.group.layout {gid} tabs"));
    h.run_ok("wall.focus gx-lead");
    h.pump();

    let dv = h.wall.desktops_view();
    assert_eq!(dv.rows.len(), 2, "two rows: host: and shells");
    assert_eq!(dv.rows[0].id, "host:");
    assert_eq!(dv.rows[1].id, "shells");
    let team = h.wall.desktop_view(&gid).expect("team desktop");
    assert_eq!(team.label, "team");
    assert_eq!(team.pane_count, 2);
    assert_eq!(team.columns.len(), 1);
    assert!(team.columns[0].tabbed);
    assert_eq!(team.columns[0].panes, vec!["gx-lead", "gx-worker"]);
    assert!(
        team.attention && team.columns[0].attention,
        "waiting worker on inactive tab flags both desktop and column"
    );

    // Overview fits all desktops across rows, and clicking the desktop header picks & frames it.
    h.run_ok("wall.overview on");
    h.settle();
    assert!(h.wall.in_overview());
    let team_rect = h.wall.desktop_view(&gid).expect("team rect").rect;
    h.click_world(rect_center(team_rect), MODS_NONE);
    h.settle();
    assert!(!h.wall.in_overview());
    assert_eq!(
        h.wall
            .groups()
            .group_of(h.wall.focused_id().expect("focused")),
        Some(gid.clone())
    );

    // Kit's Wall list (`wall.view open wall`) lists desktops and their panes by row.
    h.run_ok("wall.view open wall");
    h.run_ok("wall.view.sort order");
    let panel = h.wall.shell().and_then(|s| s.panel).expect("wall panel");
    let ui_kit::PanelBody::List(list) = panel.body else {
        panic!("expected Wall list view");
    };
    let sec_titles: Vec<&str> = list.sections.iter().map(|s| s.title.as_str()).collect();
    assert_eq!(sec_titles, ["here", "shells"]);
    let here = &list.sections[0];
    assert_eq!(here.rows[0].id, format!("desktop:{gid}"));
    assert_eq!(here.rows[0].title, "team");
    assert_eq!(here.rows[0].depth, 0);
    assert_eq!(here.rows[1].depth, 1);
    assert_eq!(here.rows[2].depth, 1);
    assert_eq!(here.rows[2].meta.as_deref(), Some("tab"));
    let _ = shell;
}
