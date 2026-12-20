//! Zero-sleep deterministic tests covering smooth terminal resizing in `glyph-host` (Task t513):
//! - A1: Atomic font zoom (`displayed_cell_size` vs `target_cell_size`, unchanged-grid immediate
//!   swap, rapid 2-tap coalescing without intermediate pop, `400 ms` safety cap via `WaitUntil`).
//! - A2: Pre-resize at `t = 0` + settle-synced animated pane transitions (`is_size_easing`, pure
//!   translation never stages, atomic swap on settle tick, fullscreen titlebar sync on enter/exit).
//! - A3: Smooth live drag throttling (`LIVE_DRAG_RESIZE_INTERVAL = 65 ms`, WM `flags.resizing`,
//!   dock edge drag, OS `WindowEvent::Resized` burst, `ScaleFactorChanged` + `Resized` pair, and
//!   immediate exact final flush on release/settle).
//! - Double-configure & rubber-band elimination (`drain_wm_effects` coalescing + Configure-before-
//!   Focus ordering, OS resize camera + `WindowAnimator` snap + single Configure with dock clamp,
//!   `apply_live_config_inner` layout + `cell_height` single resize, predicted spawn `(cols, rows)`,
//!   and floating terminal zoom immediate relayout).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use glam::Vec2;
use glyph_port::{Modifiers, MouseButton, SurfaceProvider};
use glyph_ui::UiDrawList;
use glyph_wm::{
    ClipBox, ConfigureSerial, Direction, GutterOrientation, OutputId, SplitPlacement, SurfaceId,
    WindowConfigure, WindowId, WindowStateFlags, WmAction, WmEffect,
};
use term_cells::Screen;
use term_session::{CoalescePolicy, HubOptions, PublishPace, Role, Target};
use winit::event_loop::ControlFlow;
use winit::keyboard::KeyCode;

use super::control::tests::{private_dir, test_app, test_app_with_hub_options};
use super::frame::{coalesce_and_order_wm_effects, ConfigureResizeMode};
use super::frame_pace_tests::{
    open_mock_terminal_on, term_handle, term_row0, tick_until, MockTermd114, ShortScratch,
    WakeSignal, WAIT,
};
use super::input::ZoomAction;
use super::*;
use crate::input::HostKeyCommand;
use crate::providers::terminal::{
    configure_to_cells, derive_terminal_cell_size, ATOMIC_ZOOM_SWAP_CAP, DEFAULT_CELL_SIZE,
    DEFAULT_FONT_ASPECT, LIVE_DRAG_RESIZE_INTERVAL, TERMINAL_ZOOM_STEP_PX,
    ZOOM_PTY_RESIZE_DEBOUNCE,
};
use crate::StageModKey;

fn mock_screen_with_row0(cols: u16, rows: u16, gen: u64, tag: &str) -> Screen {
    let mut scr = Screen::new(cols, rows);
    scr.generation = gen;
    for (i, ch) in tag.chars().enumerate() {
        if i >= usize::from(cols) {
            break;
        }
        scr.row_mut(0)[i].content = u32::from(ch);
    }
    scr.touch_row(0);
    scr
}

fn read_row0(screen: &Screen) -> String {
    screen
        .row(0)
        .iter()
        .filter_map(|c| char::from_u32(c.content))
        .filter(|&c| c != '\0')
        .collect::<String>()
        .trim_end()
        .to_owned()
}

fn setup_stage_with_output(
    dir: &std::path::Path,
    size: (f32, f32),
    anim_enabled: bool,
) -> (StageApp, OutputId, WorkspaceId) {
    let mut app = test_app(dir);
    app.live_config.anim.enabled = anim_enabled;
    app.animator.set_config(app.live_config.anim.clone());
    let out_id = *app.wm.outputs.keys().next().expect("default output");
    let ws_id = app.wm.outputs[&out_id].active_workspace;
    app.install_output_hud_layers(out_id);
    app.screens
        .register_test_output(out_id, (size.0 as u32, size.1 as u32));
    app.screens.register_test_camera(out_id, size);
    app.wm.dispatch(WmAction::ResizeOutput {
        output: out_id,
        logical_size: size,
        scale_factor: 1.0,
    });
    app.sync_dock_layers_all();
    app.drain_wm_effects();
    app.animator.snap_all(&app.wm);
    app.sync_and_snap_camera(out_id);
    (app, out_id, ws_id)
}

fn open_mock_terminal(
    app: &mut StageApp,
    ws: WorkspaceId,
    id: &str,
    role: Role,
    split: SplitPlacement,
    focus: bool,
) -> (WindowId, SurfaceId) {
    let sid = app.alloc_surface_id();
    let target = app.terms.local.clone();
    let mut provider = TerminalProvider::mock_for_stage_test(
        sid,
        target,
        id.to_owned(),
        role,
        80,
        24,
        DEFAULT_CELL_SIZE,
    );
    provider.set_home_namespace(true);
    let (win, sid) = app
        .register_provider_window_split(
            HostProvider::Terminal(Box::new(provider)),
            Some(ws),
            split,
            focus,
        )
        .expect("open mock terminal");
    app.drain_wm_effects();
    // Seed initial live screen matching the configured slot size.
    let (cols, rows) = match app.providers.get(&sid) {
        Some(HostProvider::Terminal(t)) => t.desired_cells(),
        _ => panic!("missing terminal"),
    };
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid) {
        t.push_mock_screen_for_test(mock_screen_with_row0(cols, rows, 1, "initial"));
        let _ = t.poll(0.0);
        let _ = t.take_mock_resizes_for_test();
    }
    (win, sid)
}

#[test]
fn a1_atomic_font_zoom_holds_old_grid_swaps_atomically_handles_unchanged_rapid_and_cap() {
    let dir = private_dir("a1-zoom");
    let (mut app, out_id, ws_id) = setup_stage_with_output(&dir.0, (1280.0, 800.0), false);
    let (win, sid) = open_mock_terminal(
        &mut app,
        ws_id,
        "z-term",
        Role::Own,
        SplitPlacement::Default,
        true,
    );
    let (init_cols, init_rows) = {
        let HostProvider::Terminal(t) = &app.providers[&sid] else {
            panic!()
        };
        let scr = t.cell_screen().unwrap();
        assert_eq!(t.cell_size(), DEFAULT_CELL_SIZE);
        (scr.cols, scr.rows)
    };
    app.screens.clear_redraw(out_id);

    // 1. Single-tap zoom IN (20 -> 24 px via ControlPort without notice): Frame 0 MUST hold
    //    (old_screen, old_cell_size) and NOT trigger a pointless Frame 0 redraw!
    let res = app
        .apply_content_zoom_to_surface(win, sid, ZoomAction::Set(24.0), false)
        .expect("zoom 24px");
    assert_eq!(res.font_px, 24.0);
    assert_eq!(res.cell_size, Some((11.0, 24.0)));
    assert!(
        !app.screens.needs_redraw(out_id),
        "holding old (screen, cell_size) with emit_notice=false must not trigger pointless Frame 0 redraw"
    );
    let (target_c, target_r) = {
        let HostProvider::Terminal(t) = app.providers.get_mut(&sid).unwrap() else {
            panic!()
        };
        assert_eq!(
            t.cell_size(),
            DEFAULT_CELL_SIZE,
            "Frame 0 must keep old displayed_cell_size so old grid never clips"
        );
        assert_eq!(t.target_cell_size(), (11.0, 24.0));
        assert!(t.has_pending_zoom_swap());
        let scr = t.cell_screen().unwrap();
        assert_eq!((scr.cols, scr.rows), (init_cols, init_rows));
        assert_eq!(
            t.take_mock_resizes_for_test(),
            vec![(t.desired_cells().0, t.desired_cells().1, None)]
        );
        // Live output at the OLD grid dimensions still displays normally while waiting.
        t.push_mock_screen_for_test(mock_screen_with_row0(init_cols, init_rows, 2, "old-live"));
        let _ = t.poll(0.0);
        assert_eq!(t.cell_size(), DEFAULT_CELL_SIZE);
        assert_eq!(read_row0(&t.cell_screen().unwrap()), "old-live");
        t.desired_cells()
    };

    // Delivering the matching resized screen swaps BOTH screen and cell_size on the exact same frame!
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid) {
        t.push_mock_screen_for_test(mock_screen_with_row0(target_c, target_r, 3, "zoomed-24"));
    }
    let t0 = Instant::now();
    let _ = app.tick_frame(t0);
    {
        let HostProvider::Terminal(t) = &app.providers[&sid] else {
            panic!()
        };
        assert_eq!(t.cell_size(), (11.0, 24.0));
        assert!(!t.has_pending_zoom_swap());
        let scr = t.cell_screen().unwrap();
        assert_eq!((scr.cols, scr.rows), (target_c, target_r));
        assert_eq!(read_row0(&scr), "zoomed-24");
    }
    assert!(app.screens.needs_redraw(out_id));

    // 2. Rapid 2-tap zoom (t1 = +0ms sends tap 1; t2 = +30ms debounces tap 2 to +120ms):
    //    if tap 1's intermediate grid arrives during the 90ms debounce window, it MUST be staged
    //    (never shown mismatched!), and tap 2's final grid swaps atomically!
    let t1 = t0 + Duration::from_millis(500);
    let (tap1_c, tap1_r, tap2_c, tap2_r, cell_28) = {
        let HostProvider::Terminal(t) = app.providers.get_mut(&sid).unwrap() else {
            panic!()
        };
        let (ch1, px1) = t.step_font_size(TERMINAL_ZOOM_STEP_PX, t1, false);
        assert!(ch1 && px1 == 26.0);
        let (c1, r1) = t.desired_cells();
        assert_eq!(t.take_mock_resizes_for_test(), vec![(c1, r1, None)]);
        assert_eq!(t.cell_size(), (11.0, 24.0));

        let t2 = t1 + Duration::from_millis(30);
        let (ch2, px2) = t.step_font_size(TERMINAL_ZOOM_STEP_PX, t2, false);
        assert!(ch2 && px2 == 28.0);
        let (c2, r2) = t.desired_cells();
        assert!(
            t.take_mock_resizes_for_test().is_empty(),
            "tap 2 within 90ms must debounce PTY resize"
        );
        // Tap 1's intermediate (c1, r1) arrives during debounce -> staged, NOT displayed!
        t.push_mock_screen_for_test(mock_screen_with_row0(c1, r1, 4, "tap1-mid"));
        let _ = t.poll(0.0);
        assert_eq!(t.cell_size(), (11.0, 24.0));
        assert_eq!(read_row0(&t.cell_screen().unwrap()), "zoomed-24");
        assert!(t.has_staged_screen());

        // Reaching debounce deadline flushes tap 2's final (c2, r2).
        assert!(t.flush_debounced_resize(t2 + ZOOM_PTY_RESIZE_DEBOUNCE));
        assert_eq!(t.take_mock_resizes_for_test(), vec![(c2, r2, None)]);
        // Tap 2's final (c2, r2) arrives -> atomic swap directly to (screen_2, cell_28)!
        t.push_mock_screen_for_test(mock_screen_with_row0(c2, r2, 5, "tap2-final"));
        let _ = t.poll(0.0);
        let cell_28 = derive_terminal_cell_size(28.0, DEFAULT_FONT_ASPECT);
        assert_eq!(t.cell_size(), cell_28);
        assert_eq!(read_row0(&t.cell_screen().unwrap()), "tap2-final");
        assert!(!t.has_staged_screen());
        assert!(!t.has_pending_zoom_swap());
        (c1, r1, c2, r2, cell_28)
    };
    let _ = (tap1_c, tap1_r, tap2_c, tap2_r);

    // 3. Safety cap (ATOMIC_ZOOM_SWAP_CAP = 400 ms) via ControlFlow::WaitUntil (ZERO busy-wait!):
    //    if a frozen terminal never delivers the resized screen, displayed_cell_size adopts
    //    target_cell_size cleanly at deadline without wedging forever.
    let t_cap = t1 + Duration::from_secs(2);
    let cell_30 = derive_terminal_cell_size(30.0, DEFAULT_FONT_ASPECT);
    {
        let HostProvider::Terminal(t) = app.providers.get_mut(&sid).unwrap() else {
            panic!()
        };
        let _ = t.step_font_size(TERMINAL_ZOOM_STEP_PX, t_cap, false);
        assert_eq!(t.cell_size(), cell_28);
        assert_eq!(
            t.next_pty_resize_deadline(),
            Some(t_cap + ATOMIC_ZOOM_SWAP_CAP)
        );
    }
    let (flow, _) = app.tick_frame(t_cap + Duration::from_millis(200));
    assert_eq!(
        flow,
        ControlFlow::WaitUntil(t_cap + ATOMIC_ZOOM_SWAP_CAP),
        "safety cap must schedule ControlFlow::WaitUntil, never busy-spin"
    );
    assert_eq!(
        app.providers[&sid].cell_size(),
        Some(cell_28),
        "before 400ms cap, displayed_cell_size remains held"
    );
    let (flow_after, _) = app.tick_frame(t_cap + ATOMIC_ZOOM_SWAP_CAP);
    assert_eq!(flow_after, ControlFlow::Wait);
    assert_eq!(
        app.providers[&sid].cell_size(),
        Some(cell_30),
        "at 400ms cap, displayed_cell_size adopts target_cell_size cleanly"
    );

    // 4. Unchanged (cols, rows) (e.g. tiny slot or Waiting backend) updates displayed_cell_size immediately!
    let mut waiting_term = TerminalProvider::waiting(
        SurfaceId(777),
        app.terms.local.clone(),
        "wait-zoom".into(),
        None,
        "waiting",
        DEFAULT_CELL_SIZE,
    );
    let _ = waiting_term.set_font_size_override(Some(24.0), None);
    assert_eq!(
        waiting_term.cell_size(),
        (11.0, 24.0),
        "Waiting backend must update displayed_cell_size immediately"
    );

    // Same-(cols, rows) live terminal: configure 92x120px with 12px (6x12) vs 14px (6x14? wait:
    // use a narrow box where min_cols/min_rows clamp or exact same (cols, rows) holds).
    let mut same_grid = TerminalProvider::mock_for_stage_test(
        SurfaceId(778),
        app.terms.local.clone(),
        "same-grid".into(),
        Role::Own,
        20,
        6,
        (9.0, 20.0),
    );
    // 180x120: at (9, 20) -> (20, 6); at (10, 22) -> min_cols=18, min_rows=5 (differs).
    // Instead test font_aspect tweak that keeps cell_h=20, changes cell_w 9->10 in a 90px box where
    // cols would clamp, OR direct screen already at target dims!
    same_grid.handle_configure_at(
        WindowConfigure {
            serial: ConfigureSerial(1),
            width: 110.0,
            height: 120.0,
            depth: 0.0,
            flags: WindowStateFlags::default(),
        },
        false,
        false,
        false,
        t_cap,
    );
    let target_24_cells = configure_to_cells(110.0, 120.0, (11.0, 24.0));
    same_grid.push_mock_screen_for_test(mock_screen_with_row0(
        target_24_cells.0,
        target_24_cells.1,
        10,
        "already-matching",
    ));
    let _ = same_grid.poll(0.0);
    let _ = same_grid.set_font_size_override_at(Some(24.0), t_cap, None, true);
    assert_eq!(
        same_grid.cell_size(),
        (11.0, 24.0),
        "when target (cols, rows) already equals displayed (cols, rows), displayed_cell_size updates immediately"
    );
    assert!(!same_grid.has_pending_zoom_swap());
}

#[test]
fn a2_animated_pane_staging_pre_resizes_stages_until_settle_never_stages_translation_and_syncs_fullscreen_titlebar(
) {
    let dir = private_dir("a2-stage");
    let (mut app, out_id, ws_id) = setup_stage_with_output(&dir.0, (1600.0, 1000.0), true);
    let (win_a, sid_a) = open_mock_terminal(
        &mut app,
        ws_id,
        "pane-a",
        Role::Own,
        SplitPlacement::Default,
        true,
    );
    let (_win_b, sid_b) = open_mock_terminal(
        &mut app,
        ws_id,
        "pane-b",
        Role::Own,
        SplitPlacement::Vertical,
        false,
    );
    app.wm.dispatch(WmAction::FocusWindow(win_a));
    app.drain_wm_effects();
    app.animator.snap_all(&app.wm);
    // Sync initial live screens to post-split sizes.
    for sid in [sid_a, sid_b] {
        let (c, r) = match &app.providers[&sid] {
            HostProvider::Terminal(t) => t.desired_cells(),
            _ => panic!(),
        };
        if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid) {
            t.push_mock_screen_for_test(mock_screen_with_row0(c, r, 2, "split-steady"));
            let _ = t.poll(0.0);
            let _ = t.take_mock_resizes_for_test();
        }
    }
    let (tiled_c, tiled_r) = {
        let scr = app.providers[&sid_a].as_provider().cell_screen().unwrap();
        (scr.cols, scr.rows)
    };

    // 1. Pure position translation (swapping equal-size columns) NEVER stages live output!
    app.wm.dispatch(WmAction::MoveDir(Direction::Right));
    app.drain_wm_effects();
    let mut clock = Instant::now();
    let _ = app.tick_frame(clock);
    assert!(!app.animator.is_size_easing(win_a));
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a) {
        t.push_mock_screen_for_test(mock_screen_with_row0(tiled_c, tiled_r, 3, "live-pan"));
    }
    clock += Duration::from_millis(16);
    let _ = app.tick_frame(clock);
    assert_eq!(
        read_row0(&app.providers[&sid_a].as_provider().cell_screen().unwrap()),
        "live-pan",
        "pure position translation must NEVER stage terminal output"
    );
    app.animator.snap_all(&app.wm);

    // 2. Fullscreen enter: PTY resize fires at t = 0; arriving fullscreen screen stages while
    //    is_size_easing is true; titlebar stays aligned; exact settle tick swaps atomically!
    app.wm.dispatch(WmAction::ToggleFullscreen);
    app.drain_wm_effects();
    let (fs_c, fs_r) = {
        let HostProvider::Terminal(t) = app.providers.get_mut(&sid_a).unwrap() else {
            panic!()
        };
        let sent = t.take_mock_resizes_for_test();
        let target = t.desired_cells();
        assert_eq!(
            sent,
            vec![(target.0, target.1, None)],
            "A2 must send PTY RESIZE immediately at t = 0"
        );
        target
    };
    assert_ne!((fs_c, fs_r), (tiled_c, tiled_r));
    assert!(app.animator.is_window_size_easing(&app.wm.windows[&win_a]));

    // Pre-resized screen arrives early (t = 16ms) while slab is mid-ease -> STAGED!
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a) {
        t.push_mock_screen_for_test(mock_screen_with_row0(fs_c, fs_r, 4, "fs-ready"));
    }
    clock += Duration::from_millis(16);
    let _ = app.tick_frame(clock);
    assert!(app.animator.is_size_easing(win_a));
    {
        let HostProvider::Terminal(t) = &app.providers[&sid_a] else {
            panic!()
        };
        assert!(t.has_staged_screen());
        let scr = t.cell_screen().unwrap();
        assert_eq!((scr.cols, scr.rows), (tiled_c, tiled_r));
        assert_eq!(read_row0(&scr), "live-pan");
    }
    let mid_prep = app.prepare_base_windows(out_id);
    assert!(
        !mid_prep.iter().find(|p| p.id == win_a).unwrap().fullscreen,
        "titlebar must stay visible while entering fullscreen until slab settles"
    );

    // Step until the exact tick is_size_easing flips false -> zero post-settle delay!
    let mut entered_settled = false;
    for _ in 0..120 {
        app.screens.clear_redraw(out_id);
        clock += Duration::from_millis(16);
        let _ = app.tick_frame(clock);
        if !app.animator.is_size_easing(win_a) {
            entered_settled = true;
            let HostProvider::Terminal(t) = &app.providers[&sid_a] else {
                panic!()
            };
            assert!(!t.has_staged_screen());
            let scr = t.cell_screen().unwrap();
            assert_eq!((scr.cols, scr.rows), (fs_c, fs_r));
            assert_eq!(read_row0(&scr), "fs-ready");
            let post_prep = app.prepare_base_windows(out_id);
            assert!(post_prep.iter().find(|p| p.id == win_a).unwrap().fullscreen);
            assert!(app.screens.needs_redraw(out_id));
            break;
        }
        assert_eq!(
            read_row0(&app.providers[&sid_a].as_provider().cell_screen().unwrap()),
            "live-pan"
        );
    }
    assert!(entered_settled);

    // 3. Fullscreen exit: titlebar MUST stay hidden while shrinking (no 26px Frame 0 shift!)
    //    and swap cleanly alongside the staged tiled screen on settle!
    app.wm.dispatch(WmAction::ToggleFullscreen);
    app.drain_wm_effects();
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a) {
        let _ = t.take_mock_resizes_for_test();
        t.push_mock_screen_for_test(mock_screen_with_row0(tiled_c, tiled_r, 5, "tiled-back"));
    }
    clock += Duration::from_millis(16);
    let _ = app.tick_frame(clock);
    assert!(app.animator.is_size_easing(win_a));
    assert_eq!(
        read_row0(&app.providers[&sid_a].as_provider().cell_screen().unwrap()),
        "fs-ready"
    );
    assert!(
        app.prepare_base_windows(out_id)
            .iter()
            .find(|p| p.id == win_a)
            .unwrap()
            .fullscreen,
        "exiting fullscreen must keep titlebar hidden on Frame 0 until slab settles"
    );

    let mut exited_settled = false;
    for _ in 0..120 {
        clock += Duration::from_millis(16);
        let _ = app.tick_frame(clock);
        if !app.animator.is_size_easing(win_a) {
            exited_settled = true;
            assert_eq!(
                read_row0(&app.providers[&sid_a].as_provider().cell_screen().unwrap()),
                "tiled-back"
            );
            assert!(
                !app.prepare_base_windows(out_id)
                    .iter()
                    .find(|p| p.id == win_a)
                    .unwrap()
                    .fullscreen
            );
            break;
        }
    }
    assert!(exited_settled);
}

#[test]
fn a3_live_drag_throttles_pty_resizes_never_stages_and_flushes_exact_final_on_release() {
    let dir = private_dir("a3-drag");
    let (mut app, out_id, ws_id) = setup_stage_with_output(&dir.0, (1400.0, 900.0), true);
    let (_win, sid) = open_mock_terminal(
        &mut app,
        ws_id,
        "drag-term",
        Role::Own,
        SplitPlacement::Default,
        true,
    );

    // 1. WM drag (configure.flags.resizing == true): 10 steps across cell boundaries within 40ms
    //    send at most 1 PTY resize (NOT 10!), schedule WaitUntil(t0 + 65ms), never stage screens,
    //    and release (resizing: false) flushes the exact final (cols, rows) immediately!
    let t0 = Instant::now();
    {
        let HostProvider::Terminal(t) = app.providers.get_mut(&sid).unwrap() else {
            panic!()
        };
        for step in 0..10u32 {
            let w = 630.0 + (step as f32) * 18.0; // +2 cols per step
            t.handle_configure_at(
                WindowConfigure {
                    serial: ConfigureSerial(100 + u64::from(step)),
                    width: w,
                    height: 600.0,
                    depth: 0.0,
                    flags: WindowStateFlags {
                        resizing: true,
                        ..WindowStateFlags::default()
                    },
                },
                false,
                false,
                false,
                t0 + Duration::from_millis(u64::from(step) * 4),
            );
        }
        let sent_burst = t.take_mock_resizes_for_test();
        assert_eq!(
            sent_burst.len(),
            1,
            "10 drag steps in 36ms must throttle to 1 leading resize, got {sent_burst:?}"
        );
        assert_eq!(
            t.next_pty_resize_deadline(),
            Some(t0 + LIVE_DRAG_RESIZE_INTERVAL)
        );
        // Live screen arriving during drag is NEVER staged behind WindowAnimator!
        t.push_mock_screen_for_test(mock_screen_with_row0(70, 30, 10, "live-drag-frame"));
        let _ = t.poll(0.0);
        assert!(!t.has_staged_screen());
        assert_eq!(read_row0(&t.cell_screen().unwrap()), "live-drag-frame");

        // Explicit release (`resizing: false`) at t0 + 42ms flushes exact final (cols, rows) immediately!
        let final_w = 630.0 + 9.0 * 18.0; // 792 px -> 88 cols
        let expected_final = configure_to_cells(final_w, 600.0, DEFAULT_CELL_SIZE);
        t.handle_configure_at(
            WindowConfigure {
                serial: ConfigureSerial(200),
                width: final_w,
                height: 600.0,
                depth: 0.0,
                flags: WindowStateFlags {
                    resizing: false,
                    ..WindowStateFlags::default()
                },
            },
            false,
            false,
            false,
            t0 + Duration::from_millis(42),
        );
        assert_eq!(
            t.take_mock_resizes_for_test(),
            vec![(expected_final.0, expected_final.1, None)],
            "drag release must immediately flush exact final (cols, rows)"
        );
        assert_eq!(t.next_pty_resize_deadline(), None);
    }

    // 2. OS WindowEvent::Resized burst (10 steps in 36ms): throttles to 1 leading resize and
    //    flushes exact final (cols, rows) at trailing deadline t1 + 65ms via ControlFlow::WaitUntil!
    let t1 = t0 + Duration::from_secs(1);
    for step in 0..10u32 {
        let phys_w = 1000 + step * 27; // +3 cols per step
        app.on_output_resized_at_for_test(
            out_id,
            (phys_w, 800),
            None,
            t1 + Duration::from_millis(u64::from(step) * 4),
        );
    }
    let os_burst = match app.providers.get_mut(&sid).unwrap() {
        HostProvider::Terminal(t) => t.take_mock_resizes_for_test(),
        _ => panic!(),
    };
    assert_eq!(
        os_burst.len(),
        1,
        "10 OS resize events in 36ms must throttle to 1 resize, got {os_burst:?}"
    );
    let (flow_mid, _) = app.tick_frame(t1 + Duration::from_millis(40));
    assert_eq!(
        flow_mid,
        ControlFlow::WaitUntil(t1 + LIVE_DRAG_RESIZE_INTERVAL)
    );
    let _ = app.tick_frame(t1 + LIVE_DRAG_RESIZE_INTERVAL);
    let os_trailing = match app.providers.get_mut(&sid).unwrap() {
        HostProvider::Terminal(t) => {
            let final_desired = t.desired_cells();
            (t.take_mock_resizes_for_test(), final_desired)
        }
        _ => panic!(),
    };
    assert_eq!(
        os_trailing.0,
        vec![(os_trailing.1 .0, os_trailing.1 .1, None)],
        "trailing 65ms OS resize deadline must flush exact final (cols, rows)"
    );

    // 3. ScaleFactorChanged + compensating WindowEvent::Resized pair (same final logical size):
    //    MUST send ZERO stale intermediate PTY resizes!
    let t2 = t1 + Duration::from_secs(1);
    let cur_phys = (1243u32, 800u32);
    // ScaleFactorChanged arrives first with old physical size at 2.0x -> temporary half logical size
    app.on_output_resized_at_for_test(out_id, cur_phys, Some(2.0), t2);
    // 2ms later, OS sends compensating Resized with 2x physical size -> logical size unchanged!
    app.on_output_resized_at_for_test(
        out_id,
        (cur_phys.0 * 2, cur_phys.1 * 2),
        None,
        t2 + Duration::from_millis(2),
    );
    let _ = app.tick_frame(t2 + LIVE_DRAG_RESIZE_INTERVAL);
    let scale_pair_sent = match app.providers.get_mut(&sid).unwrap() {
        HostProvider::Terminal(t) => t.take_mock_resizes_for_test(),
        _ => panic!(),
    };
    assert!(
        scale_pair_sent.is_empty(),
        "ScaleFactorChanged + compensating Resized must emit 0 stale PTY resizes, got {scale_pair_sent:?}"
    );

    // 4. Dock live-drag throttle (dock.is_resizing() == true) + immediate release flush!
    let t3 = t2 + Duration::from_secs(1);
    let mut dock_cfg = app.live_config.clone();
    dock_cfg.dock.collapsed = false;
    dock_cfg.dock.width = 240.0;
    app.apply_live_config_inner(dock_cfg, false, false)
        .expect("expand dock");
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid) {
        let _ = t.take_mock_resizes_for_test();
    }
    let dock_rect = glyph_wm::Rect2D::new(0.0, 0.0, 240.0, 800.0);
    // Start dock resize drag on its right resize edge (x = 239.0).
    let press = app.dock.on_mouse_press(
        out_id,
        glam::Vec2::new(239.0, 400.0),
        (1243.0, 800.0),
        Some(dock_rect),
        None,
        glyph_port::MouseButton::Left,
    );
    assert!(press.consumed && app.dock.is_resizing());
    for step in 0..8u32 {
        let ev = app.dock.on_mouse_move(
            out_id,
            glam::Vec2::new(240.0 + (step as f32) * 18.0, 400.0),
            (1243.0, 800.0),
        );
        if ev.config_mutated {
            app.sync_dock_layers_all();
            app.drain_wm_effects_with_mode_at(
                super::frame::ConfigureResizeMode::Normal,
                t3 + Duration::from_millis(u64::from(step) * 4),
            );
        }
    }
    let dock_burst = match app.providers.get_mut(&sid).unwrap() {
        HostProvider::Terminal(t) => t.take_mock_resizes_for_test(),
        _ => panic!(),
    };
    assert_eq!(
        dock_burst.len(),
        1,
        "8 dock-drag moves in 28ms must throttle to 1 resize, got {dock_burst:?}"
    );
    let _ = app.dock.on_mouse_release(glyph_port::MouseButton::Left);
    assert!(!app.dock.is_resizing());
    app.flush_live_drag_resizes();
    let dock_final = match app.providers.get_mut(&sid).unwrap() {
        HostProvider::Terminal(t) => (t.take_mock_resizes_for_test(), t.desired_cells()),
        _ => panic!(),
    };
    assert_eq!(
        dock_final.0,
        vec![(dock_final.1 .0, dock_final.1 .1, None)],
        "ending dock drag must flush exact final (cols, rows) immediately"
    );
}

#[test]
fn os_window_resize_snaps_camera_and_animator_and_emits_single_configure_with_dock_clamp() {
    let dir = private_dir("os-snap-dock");
    let (mut app, out_id, ws_id) = setup_stage_with_output(&dir.0, (1280.0, 800.0), true);
    // Configure wide dock (400px): fits on 1280px (1280 * 0.45 = 576 >= 400), but clamps to
    // 315px when viewport shrinks to 700px (700 * 0.45 = 315 < 400)!
    let mut cfg = app.live_config.clone();
    cfg.dock.collapsed = false;
    cfg.dock.width = 400.0;
    app.apply_live_config_inner(cfg, false, false)
        .expect("apply wide dock");
    app.animator.snap_all(&app.wm);
    app.sync_and_snap_camera(out_id);

    let (win, sid) = open_mock_terminal(
        &mut app,
        ws_id,
        "snap-term",
        Role::Own,
        SplitPlacement::Default,
        true,
    );
    app.animator.snap_all(&app.wm);
    app.sync_and_snap_camera(out_id);

    // Resize OS window from 1280x800 down to 700x600 (triggers dock clamping 400 -> 315px!).
    let t0 = Instant::now();
    app.on_output_resized_at_for_test(out_id, (700, 600), None, t0);

    // 1. WindowAnimator snapped immediately (zero rubber-banding, not size-easing).
    let win_ref = &app.wm.windows[&win];
    let vis = app.animator.visual_window(win_ref);
    assert_eq!(
        vis.bounds, win_ref.bounds,
        "OS resize must snap WindowAnimator bounds immediately"
    );
    assert_eq!(
        vis.transform, win_ref.pose,
        "OS resize must snap WindowAnimator pose immediately"
    );
    assert!(!app.animator.is_size_easing(win));

    // 2. Camera snapped immediately (camera == target_camera, zero detachment from screen-space HUD).
    let (cam, target_cam) = app.screens.test_camera(out_id).expect("test camera");
    assert_eq!(
        cam, target_cam,
        "OS resize must snap screen.camera to target_camera immediately even with anim.enabled=true"
    );

    // 3. Emitted AT MOST 1 resize (NOT 2: old 400px dock then clamped 315px dock!) AND its size
    //    matches the clamped 315px dock exclusive zone!
    let expected_w = app.wm.windows[&win].bounds.width;
    let expected_h =
        (app.wm.windows[&win].bounds.height - app.live_config.theme.titlebar_height).max(1.0);
    let expected_cells = configure_to_cells(expected_w, expected_h, DEFAULT_CELL_SIZE);
    let resizes = match app.providers.get_mut(&sid).unwrap() {
        HostProvider::Terminal(t) => t.take_mock_resizes_for_test(),
        _ => panic!(),
    };
    assert_eq!(
        resizes,
        vec![(expected_cells.0, expected_cells.1, None)],
        "OS resize with dock clamp must emit exactly 1 Configure/resize at clamped dock width"
    );

    // 4. Verify directly that syncing dock width before ResizeOutput emits AT MOST 1 raw
    //    `WmEffect::ConfigureWindow` per surface even BEFORE `drain_wm_effects` coalescing!
    app.sync_dock_layer_for_output_width(out_id, 600.0);
    app.wm.dispatch(WmAction::ResizeOutput {
        output: out_id,
        logical_size: (600.0, 600.0),
        scale_factor: 1.0,
    });
    app.sync_dock_layers_all();
    let raw_cfgs: Vec<_> = app
        .wm
        .drain_effects()
        .into_iter()
        .filter(|e| matches!(e, WmEffect::ConfigureWindow { surface, .. } if *surface == sid))
        .collect();
    assert_eq!(
        raw_cfgs.len(),
        1,
        "pre-syncing dock layer before ResizeOutput must emit 1 raw ConfigureWindow in WmState, got {raw_cfgs:?}"
    );
}

#[test]
fn drain_wm_effects_coalesces_duplicate_configures_and_orders_configure_before_focus() {
    let s1 = SurfaceId(11);
    let s2 = SurfaceId(12);
    let w1 = WindowId(1);
    let w2 = WindowId(2);
    let cfg_old = WindowConfigure {
        serial: ConfigureSerial(1),
        width: 500.0,
        height: 400.0,
        depth: 0.0,
        flags: WindowStateFlags {
            resizing: true,
            ..WindowStateFlags::default()
        },
    };
    let cfg_final = WindowConfigure {
        serial: ConfigureSerial(2),
        width: 900.0,
        height: 700.0,
        depth: 0.0,
        flags: WindowStateFlags {
            resizing: false,
            ..WindowStateFlags::default()
        },
    };

    // Pure ordering + coalescing test:
    // - FocusChanged precedes two ConfigureWindows for s1 -> coalesced to cfg_final (resizing=false)
    //   and delivered BEFORE FocusChanged.
    // - ConfigureWindow for s2 followed by CloseSurface(s2) is dropped cleanly.
    let batch = vec![
        WmEffect::ConfigureWindow {
            window: w2,
            surface: s2,
            configure: cfg_old,
        },
        WmEffect::FocusChanged {
            previous: Some(w2),
            current: Some(w1),
        },
        WmEffect::ConfigureWindow {
            window: w1,
            surface: s1,
            configure: cfg_old,
        },
        WmEffect::ConfigureWindow {
            window: w1,
            surface: s1,
            configure: cfg_final,
        },
        WmEffect::CloseSurface {
            window: w2,
            surface: s2,
        },
    ];
    let out = coalesce_and_order_wm_effects(batch);
    assert_eq!(out.len(), 3, "got {out:?}");
    assert!(matches!(
        out[0],
        WmEffect::ConfigureWindow {
            surface,
            configure,
            ..
        } if surface == s1 && configure == cfg_final
    ));
    assert!(matches!(
        out[1],
        WmEffect::FocusChanged {
            previous: Some(p),
            current: Some(c),
        } if p == w2 && c == w1
    ));
    assert!(matches!(
        out[2],
        WmEffect::CloseSurface { surface, .. } if surface == s2
    ));

    // StageApp end-to-end test: unfocused Role::Attach terminal receiving FocusChanged before
    // ConfigureWindow in one WM action (set_window_fullscreen) NEVER fires ExplicitFocus with stale
    // desired_cells!
    let dir = private_dir("drain-order");
    let (mut app, _out_id, ws_id) = setup_stage_with_output(&dir.0, (1400.0, 900.0), false);
    let (_w_foc, _s_foc) = open_mock_terminal(
        &mut app,
        ws_id,
        "foc-term",
        Role::Own,
        SplitPlacement::Default,
        true,
    );
    let (w_att, s_att) = open_mock_terminal(
        &mut app,
        ws_id,
        "att-term",
        Role::Attach,
        SplitPlacement::Vertical,
        false,
    );
    let stale_cells = match &app.providers[&s_att] {
        HostProvider::Terminal(t) => t.desired_cells(),
        _ => panic!(),
    };

    // Unfocused fullscreen toggle pushes FocusChanged + ConfigureWindow in one batch.
    app.wm.set_window_fullscreen(w_att, true);
    app.drain_wm_effects();

    let fs_cells = configure_to_cells(1400.0, 900.0, DEFAULT_CELL_SIZE);
    assert_ne!(fs_cells, stale_cells);
    let sent = match app.providers.get_mut(&s_att).unwrap() {
        HostProvider::Terminal(t) => t.take_mock_resizes_for_test(),
        _ => panic!(),
    };
    assert!(!sent.is_empty());
    assert!(
        sent.iter().all(|(c, r, _)| (*c, *r) == fs_cells),
        "Role::Attach ExplicitFocus must NEVER fire with stale {stale_cells:?}; got {sent:?}"
    );
}

#[test]
fn apply_live_config_editing_layout_and_cell_height_sends_single_resize() {
    let dir = private_dir("cfg-single-rsz");
    let (mut app, _out_id, ws_id) = setup_stage_with_output(&dir.0, (1400.0, 900.0), false);
    let (_win, sid) = open_mock_terminal(
        &mut app,
        ws_id,
        "cfg-term",
        Role::Own,
        SplitPlacement::Default,
        true,
    );

    // Edit layout (wm.gap + theme.titlebar_height) AND terminal.cell_height in ONE config patch.
    let mut next = app.live_config.clone();
    next.wm.gap = 28.0;
    next.theme.titlebar_height = 38.0;
    next.terminal.cell_height = 26.0;
    app.apply_live_config_inner(next, false, false)
        .expect("apply combined config");

    let expected_cell = derive_terminal_cell_size(26.0, DEFAULT_FONT_ASPECT);
    let win_id = app.wm.surface_window[&sid];
    let bounds = app.wm.windows[&win_id].bounds;
    let expected_cells =
        configure_to_cells(bounds.width, (bounds.height - 38.0).max(1.0), expected_cell);

    let sent = match app.providers.get_mut(&sid).unwrap() {
        HostProvider::Terminal(t) => t.take_mock_resizes_for_test(),
        _ => panic!(),
    };
    assert_eq!(
        sent,
        vec![(expected_cells.0, expected_cells.1, None)],
        "editing layout + terminal.cell_height together must send 1 resize, not 2; got {sent:?}"
    );
}

#[test]
fn new_terminal_spawn_predicts_slot_cells_and_floating_zoom_relayouts_bounds() {
    let dir = private_dir("spawn-predict");
    let (mut app, _out_id, _ws_id) = setup_stage_with_output(&dir.0, (1600.0, 1000.0), false);
    // Collapse dock so the single column spans the full 1600x1000 working area cleanly.
    let mut cfg = app.live_config.clone();
    cfg.dock.collapsed = true;
    app.apply_live_config_inner(cfg, false, false)
        .expect("collapse dock");

    // 1. Spawn first terminal: predicted spawn options match actual slot (NOT hardcoded 100x32!).
    let (w1, s1) = app
        .spawn_terminal_with_placement(None, None, None, SplitPlacement::Default)
        .expect("spawn term 1");
    let expected_1 = app.predicted_spawn_cells(w1, s1).expect("predicted 1");
    assert_ne!(
        expected_1,
        (100, 32),
        "1600x1000 slot must differ from hardcoded 100x32 fallback"
    );
    let opts_1 = match &app.providers[&s1] {
        HostProvider::Terminal(t) => t.spawn_options().expect("unborn spawn opts").clone(),
        _ => panic!(),
    };
    assert_eq!(
        (opts_1.cols, opts_1.rows),
        expected_1,
        "new terminal spawn must use predicted slot (cols, rows)"
    );

    // 2. Vertical split spawn predicts the half-width slot (cols, rows) instead of 100x32.
    let (w2, s2) = app
        .spawn_terminal_with_placement(None, None, None, SplitPlacement::Vertical)
        .expect("spawn term 2 split");
    let expected_2 = app.predicted_spawn_cells(w2, s2).expect("predicted 2");
    assert!(
        expected_2.0 < expected_1.0,
        "vertical split slot cols ({}) must be narrower than single column ({})",
        expected_2.0,
        expected_1.0
    );
    let opts_2 = match &app.providers[&s2] {
        HostProvider::Terminal(t) => t.spawn_options().expect("unborn split opts").clone(),
        _ => panic!(),
    };
    assert_eq!((opts_2.cols, opts_2.rows), expected_2);

    // 3. Floating terminal zoom triggers immediate relayout so outer bounds snap to the new
    //    SizeConstraints immediately (no delayed pop on a later unrelated click) AND sends 1 resize!
    let ws_id = app.wm.active_workspace().expect("active ws");
    let (wf, sf) = open_mock_terminal(
        &mut app,
        ws_id,
        "float-term",
        Role::Own,
        SplitPlacement::Default,
        true,
    );
    app.wm.dispatch(WmAction::ToggleFloating);
    app.wm.dispatch(WmAction::ResizeFloating {
        window: wf,
        x: 100.0,
        y: 100.0,
        width: 450.0,
        height: 300.0,
    });
    app.drain_wm_effects();
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sf) {
        let _ = t.take_mock_resizes_for_test();
    }
    let bounds_before = app.wm.windows[&wf].bounds;
    // Zoom to 28px (step_x = 13, step_y = 28): 450 is NOT a multiple of 13 and 300 is NOT a
    // multiple of 28, so floating constraints MUST re-clamp win.bounds IMMEDIATELY!
    let _ = app
        .apply_content_zoom_to_surface(wf, sf, ZoomAction::Set(28.0), false)
        .expect("zoom floating terminal");
    let bounds_after = app.wm.windows[&wf].bounds;
    assert_ne!(
        (bounds_after.width, bounds_after.height),
        (bounds_before.width, bounds_before.height),
        "floating zoom must relayout outer bounds immediately instead of delaying until later click"
    );
    let constraints = app.wm.windows[&wf].constraints;
    let (clamped_w, clamped_h) = constraints.clamp_size_with_chrome_inset(
        bounds_after.width,
        bounds_after.height,
        app.wm.titlebar_height(),
    );
    assert_eq!(
        (bounds_after.width, bounds_after.height),
        (clamped_w, clamped_h)
    );
    let sent = match app.providers.get_mut(&sf).unwrap() {
        HostProvider::Terminal(t) => t.take_mock_resizes_for_test(),
        _ => panic!(),
    };
    assert_eq!(
        sent.len(),
        1,
        "floating zoom with relayout must send 1 resize, not 2; got {sent:?}"
    );
}

/// Combined 3-crate end-to-end test (`term-session` + `glyph-wm` + `glyph-host`, zero sleeps):
/// `Super + =` sends 1 `RESIZE`, real `MockTermd114` emits raw pre-`SIGWINCH` `CELLS (FULL)`
/// followed by TUI `SIGWINCH` redraw -> `term-session` holds raw `FULL` while granting `CREDIT`,
/// `glyph-host` holds old `(screen, cell_size)`, and Stage presents EXACTLY ONE atomic
/// `(new_screen_tui, new_cell_size)` swap (zero raw pre-`SIGWINCH` flash, zero Frame 0 clip).
#[test]
fn e2e_atomic_font_zoom_and_requested_resize_hold_swaps_once_with_tui_redraw() {
    let scratch = ShortScratch::new("e2e-zoom");
    let dir = private_dir("e2e-zoom");
    let wake = Arc::new(WakeSignal::default());
    // Generous quiet window so loopback `CREDIT` -> TUI redraw always lands well inside it under
    // heavy parallel test load, with zero wall-clock sleeps anywhere in the test.
    let hub_opts = HubOptions {
        client_name: crate::TERMD_CLIENT_NAME.to_owned(),
        coalesce: CoalescePolicy {
            resize_redraw_quiet: Duration::from_millis(350),
            resize_redraw_max: Duration::from_secs(3),
            ..CoalescePolicy::default()
        },
        ..HubOptions::new(PublishPace::Frames)
    };
    let mut app = test_app_with_hub_options(&dir.0, wake.waker(), hub_opts);
    app.live_config.anim.enabled = false;
    app.animator.set_config(app.live_config.anim.clone());
    let out_id = *app.wm.outputs.keys().next().expect("default output");
    let ws_id = app.wm.outputs[&out_id].active_workspace;
    app.install_output_hud_layers(out_id);
    app.screens.register_test_output(out_id, (1280, 800));
    app.screens.register_test_camera(out_id, (1280.0, 800.0));
    let mut cfg = app.live_config.clone();
    cfg.dock.collapsed = true;
    app.apply_live_config_inner(cfg, false, false)
        .expect("collapse dock");
    app.wm.dispatch(WmAction::ResizeOutput {
        output: out_id,
        logical_size: (1280.0, 800.0),
        scale_factor: 1.0,
    });
    app.sync_dock_layers_all();
    app.drain_wm_effects();
    app.animator.snap_all(&app.wm);
    app.sync_and_snap_camera(out_id);

    // Pre-open the waiting terminal so we know the exact placed slot `(init_cols, init_rows)`
    // before connecting `MockTermd114` (avoiding any spurious initial attach resize).
    let sock = scratch.sock();
    let group = Target::Socket(sock.clone());
    app.terms.local = group.clone();
    let (win, sid) =
        open_mock_terminal_on(&mut app, &group, ws_id, "z1", SplitPlacement::Default, true);
    app.drain_wm_effects();
    let (init_cols, init_rows) = match app.providers.get(&sid) {
        Some(HostProvider::Terminal(t)) => t.desired_cells(),
        _ => panic!("missing terminal"),
    };

    let pending = MockTermd114::start_owned(sock, &["z1"], (init_cols, init_rows));
    app.terms.dir.watch(&group);
    let mut mock = pending.connected();
    let mut clock = Instant::now();
    tick_until(
        &mut app,
        &wake,
        &mut clock,
        "attach z1",
        |a| matches!(a.providers.get(&sid), Some(HostProvider::Terminal(t)) if t.is_live()),
    );
    let handle = term_handle(&app, sid);
    mock.send_state_sized(handle, init_cols, init_rows, "own");
    mock.send_cells_sized_row0(handle, init_cols, init_rows, true, "before-zoom");
    tick_until(&mut app, &wake, &mut clock, "initial screen", |a| {
        term_row0(a, sid) == "before-zoom"
    });
    // Present initial screen so `term-session` has full room (`has_room == true`) and grants CREDIT.
    assert_eq!(app.present_output_for_test(out_id), Some(vec![win]));
    mock.expect_credit_for(handle);
    assert!(
        mock.try_next_resize().is_none(),
        "initial attach at matching slot size must send 0 resizes"
    );
    assert_eq!(app.providers[&sid].cell_size(), Some(DEFAULT_CELL_SIZE));

    // Confirm `Super + =` binds to `HostKeyCommand::ContentZoomIn`, then invoke the exact zoom path.
    assert_eq!(
        app.keybinds.lookup_command(
            KeyCode::Equal,
            Modifiers {
                super_key: true,
                ..Modifiers::default()
            },
        ),
        Some(HostKeyCommand::ContentZoomIn)
    );
    let zoom_res = app
        .dispatch_content_zoom(ZoomAction::In { repeat: false })
        .expect("Super+= zoom");
    let expected_cell =
        derive_terminal_cell_size(20.0 + TERMINAL_ZOOM_STEP_PX, DEFAULT_FONT_ASPECT);
    assert_eq!(zoom_res.cell_size, Some(expected_cell));
    let (zoom_cols, zoom_rows) = (
        zoom_res.cols.expect("zoom cols"),
        zoom_res.rows.expect("zoom rows"),
    );
    assert_ne!((zoom_cols, zoom_rows), (init_cols, init_rows));

    // Frame 0: Stage sent EXACTLY ONE `RESIZE(zoom_cols, zoom_rows)` and holds the old
    // `(before-zoom, DEFAULT_CELL_SIZE)` with zero Frame 0 clip (even if the HUD notice presents).
    assert_eq!(mock.next_resize(), (handle, zoom_cols, zoom_rows));
    assert!(
        mock.try_next_resize().is_none(),
        "Super+= must emit exactly 1 RESIZE"
    );
    assert_eq!(
        app.providers[&sid].cell_size(),
        Some(DEFAULT_CELL_SIZE),
        "Frame 0 must hold old cell_size until matching zoomed screen arrives"
    );
    {
        let scr = app.providers[&sid].as_provider().cell_screen().unwrap();
        assert_eq!((scr.cols, scr.rows), (init_cols, init_rows));
        assert_eq!(term_row0(&app, sid), "before-zoom");
    }
    assert_eq!(app.present_output_for_test(out_id), Some(vec![win]));

    // Daemon emits `EVENT state` + raw pre-`SIGWINCH` `CELLS (FULL)` at `(zoom_cols, zoom_rows)`.
    mock.send_state_sized(handle, zoom_cols, zoom_rows, "own");
    mock.send_cells_sized_row0(handle, zoom_cols, zoom_rows, true, "raw-pre-winch");

    // Deterministic barrier (zero sleeps): wait for wire `CREDIT` proving `term-session` received
    // the raw pre-`SIGWINCH` `FULL`, held it in `resize_hold`, and granted `CREDIT` WITHOUT
    // publishing `"raw-pre-winch"` to Stage!
    let credit_deadline = Instant::now() + WAIT;
    loop {
        clock += Duration::from_millis(1);
        let _ = app.tick_frame(clock);
        assert_ne!(
            term_row0(&app, sid),
            "raw-pre-winch",
            "raw pre-SIGWINCH FULL must NEVER flash on Stage"
        );
        assert_eq!(
            app.providers[&sid].cell_size(),
            Some(DEFAULT_CELL_SIZE),
            "displayed_cell_size must stay locked to old grid while term-session holds raw FULL"
        );
        if let Some(h) = mock.try_recv_credit() {
            assert_eq!(h, handle);
            break;
        }
        assert!(
            Instant::now() < credit_deadline,
            "term-session never granted CREDIT while holding pre-SIGWINCH FULL"
        );
        std::thread::yield_now();
    }

    // Daemon receives `CREDIT` and immediately emits the TUI's `SIGWINCH` redraw delta.
    mock.send_cells_sized_row0(handle, zoom_cols, zoom_rows, false, "tui-sigwinch");

    // Wait on `WakeSignal` condvar (zero sleeps), recording every distinct visual snapshot Stage
    // ever exposes -> MUST observe EXACTLY ONE atomic `(tui-sigwinch, expected_cell)` swap!
    let mut transitions: Vec<((f32, f32), u16, u16, String)> = Vec::new();
    let mut last_state = (
        DEFAULT_CELL_SIZE,
        init_cols,
        init_rows,
        "before-zoom".to_owned(),
    );
    assert!(
        wake.wait_until(WAIT, || {
            clock += Duration::from_millis(1);
            let _ = app.tick_frame(clock);
            let cell = app.providers[&sid].cell_size().expect("cell size");
            let scr = app.providers[&sid].as_provider().cell_screen().unwrap();
            let cur = (cell, scr.cols, scr.rows, term_row0(&app, sid));
            assert_ne!(
                cur.3, "raw-pre-winch",
                "raw pre-SIGWINCH FULL must never appear on Stage"
            );
            if cur != last_state {
                // Every visual transition must keep cell_size paired with matching grid dims!
                if cur.0 == expected_cell {
                    assert_eq!((cur.1, cur.2), (zoom_cols, zoom_rows));
                }
                transitions.push(cur.clone());
                last_state = cur;
            }
            last_state.0 == expected_cell && last_state.3 == "tui-sigwinch"
        }),
        "timed out waiting for atomic zoomed TUI swap; observed={transitions:?}"
    );
    assert_eq!(
        transitions,
        vec![(
            expected_cell,
            zoom_cols,
            zoom_rows,
            "tui-sigwinch".to_owned()
        )],
        "Stage must present EXACTLY ONE atomic (new_screen_tui, new_cell_size) swap"
    );
    assert!(
        mock.try_next_resize().is_none(),
        "total RESIZE requests across entire zoom must remain 1"
    );
    if let HostProvider::Terminal(t) = &app.providers[&sid] {
        assert!(!t.has_pending_zoom_swap());
    }
    assert_eq!(app.present_output_for_test(out_id), Some(vec![win]));
    mock.expect_credit_for(handle);
}

/// Combined end-to-end split-seam and floating drag test (`DragController` -> `WmState` ->
/// `StageApp` -> `TerminalProvider`, zero sleeps):
/// - Column-seam press emits `BeginResizeColumnSeam` setting `flags.resizing == true` on BOTH
///   left and right partner windows (leaving unrelated columns `false`).
/// - Rapid drag motion throttles PTY resizes on EVERY coupled partner without staging behind
///   `WindowAnimator`.
/// - Release (`EndResizeDrag`) and cancel (`cancel_window_drag` -> `wm.cancel_resize_drag`)
///   clear `flags.resizing` on all partners and flush exact final `(cols, rows)` immediately.
/// - Stack-seam (`BeginResizeStackSeam`) and floating-edge (`BeginResizeFloating`) drags follow
///   the exact same lifecycle.
#[test]
fn e2e_split_seam_and_floating_drags_wire_resizing_flag_throttle_partners_and_flush_on_release_and_cancel(
) {
    let dir = private_dir("e2e-seam-drag");
    let vp = (1600.0_f32, 1000.0_f32);
    let (mut app, out_id, ws_id) = setup_stage_with_output(&dir.0, vp, true);
    let mut cfg = app.live_config.clone();
    cfg.dock.collapsed = true;
    app.apply_live_config_inner(cfg, false, false)
        .expect("collapse dock");
    app.animator.snap_all(&app.wm);
    app.sync_and_snap_camera(out_id);

    // Col 0: w_left; Col 1: [w_right_top / w_right_bot]; Col 2: w_other (unrelated).
    let (w_left, s_left) = open_mock_terminal(
        &mut app,
        ws_id,
        "left",
        Role::Own,
        SplitPlacement::Default,
        true,
    );
    let (w_right_top, s_right_top) = open_mock_terminal(
        &mut app,
        ws_id,
        "right-top",
        Role::Own,
        SplitPlacement::Vertical,
        true,
    );
    let (w_right_bot, s_right_bot) = open_mock_terminal(
        &mut app,
        ws_id,
        "right-bot",
        Role::Own,
        SplitPlacement::Horizontal,
        false,
    );
    app.wm.dispatch(WmAction::FocusWindow(w_right_top));
    app.drain_wm_effects();
    let (w_other, s_other) = open_mock_terminal(
        &mut app,
        ws_id,
        "other",
        Role::Own,
        SplitPlacement::Vertical,
        false,
    );
    app.wm.snap_views();
    app.animator.snap_all(&app.wm);
    app.sync_and_snap_camera(out_id);

    let all_sids = [s_left, s_right_top, s_right_bot, s_other];
    for sid in all_sids {
        let (c, r) = match &app.providers[&sid] {
            HostProvider::Terminal(t) => t.desired_cells(),
            _ => panic!(),
        };
        if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid) {
            t.push_mock_screen_for_test(mock_screen_with_row0(c, r, 2, "steady"));
            let _ = t.poll(0.0);
            let _ = t.take_mock_resizes_for_test();
        }
    }

    let (cam, _) = app.screens.test_camera(out_id).expect("test camera");
    let tbs: HashMap<WindowId, UiDrawList> = HashMap::new();
    let tb_h = app.live_config.theme.titlebar_height;

    // 1. Press vertical column seam between Col 0 (w_left) and Col 1 (w_right_top + w_right_bot).
    let v_gutter = app
        .wm
        .split_gutters(out_id)
        .into_iter()
        .find(|g| g.orientation == GutterOrientation::Vertical && g.col == 0)
        .expect("col 0-1 vertical gutter");
    let v_mid = Vec2::new(
        v_gutter.rect.x + v_gutter.rect.width * 0.5,
        v_gutter.rect.y + v_gutter.rect.height * 0.5,
    );
    let t0 = Instant::now();
    let ev_press = app.drag.on_mouse_press_at(
        out_id,
        v_mid,
        vp,
        &cam,
        &app.wm,
        &app.animator,
        &[],
        &tbs,
        tb_h,
        MouseButton::Left,
        Modifiers::default(),
        StageModKey::Super,
        t0,
    );
    assert!(ev_press.consumed);
    assert_eq!(
        ev_press.actions,
        vec![WmAction::BeginResizeColumnSeam { left_col: 0 }]
    );
    for a in ev_press.actions {
        app.dispatch_wm_action(a);
    }
    app.drain_wm_effects_with_mode_at(ConfigureResizeMode::Normal, t0);

    // Coupled left + right partners MUST have flags.resizing == true; unrelated w_other stays false!
    for w in [w_left, w_right_top, w_right_bot] {
        assert!(
            app.wm.windows[&w].flags.resizing,
            "partner {w:?} must have flags.resizing == true"
        );
        assert!(app.is_live_resizing_window(w));
    }
    assert!(
        !app.wm.windows[&w_other].flags.resizing,
        "unrelated column {w_other:?} must NOT be marked resizing"
    );
    assert!(!app.is_live_resizing_window(w_other));

    // Rapid 8-step column seam drag across 28ms -> throttles ALL 3 partners to 1 leading resize!
    for step in 1..=8u32 {
        let pt = v_mid + Vec2::new((step as f32) * 18.0, 0.0);
        let ev_m = app.drag.on_mouse_move(out_id, pt, vp, &cam, &app.wm);
        assert!(ev_m.consumed);
        for a in ev_m.actions {
            app.dispatch_wm_action(a);
        }
        app.drain_wm_effects_with_mode_at(
            ConfigureResizeMode::Normal,
            t0 + Duration::from_millis(u64::from(step) * 4),
        );
    }
    for sid in [s_left, s_right_top, s_right_bot] {
        let HostProvider::Terminal(t) = app.providers.get_mut(&sid).unwrap() else {
            panic!()
        };
        let burst = t.take_mock_resizes_for_test();
        assert_eq!(
            burst.len(),
            1,
            "8 seam-drag moves in 28ms must throttle partner {sid:?} to 1 leading resize, got {burst:?}"
        );
        assert!(
            t.next_pty_resize_deadline().is_some(),
            "partner {sid:?} must hold trailing throttle deadline for pending final cells"
        );
    }
    if let HostProvider::Terminal(t) = app.providers.get_mut(&s_other).unwrap() {
        assert!(
            t.take_mock_resizes_for_test().is_empty(),
            "unrelated column must receive 0 resizes during col 0-1 seam drag"
        );
    }

    // Release at t0 + 36ms (BEFORE 65ms throttle deadline) -> `EndResizeDrag` clears resizing on
    // ALL 3 partners AND flushes exact final `(cols, rows)` immediately via `ConfigureWindow`!
    let rel_pt = v_mid + Vec2::new(8.0 * 18.0, 0.0);
    let ev_rel = app
        .drag
        .on_mouse_release(out_id, rel_pt, vp, &cam, &app.wm, MouseButton::Left);
    assert!(ev_rel.consumed);
    assert_eq!(ev_rel.actions, vec![WmAction::EndResizeDrag]);
    for a in ev_rel.actions {
        app.dispatch_wm_action(a);
    }
    app.drain_wm_effects_with_mode_at(ConfigureResizeMode::Normal, t0 + Duration::from_millis(36));

    assert!(!app.wm.has_active_resize_drag());
    for (w, sid) in [
        (w_left, s_left),
        (w_right_top, s_right_top),
        (w_right_bot, s_right_bot),
    ] {
        assert!(!app.wm.windows[&w].flags.resizing);
        assert!(!app.is_live_resizing_window(w));
        let HostProvider::Terminal(t) = app.providers.get_mut(&sid).unwrap() else {
            panic!()
        };
        let final_cells = t.desired_cells();
        assert_eq!(
            t.take_mock_resizes_for_test(),
            vec![(final_cells.0, final_cells.1, None)],
            "EndResizeDrag release must immediately flush exact final (cols, rows) on partner {sid:?}"
        );
        assert_eq!(t.next_pty_resize_deadline(), None);
    }

    // 2. Cancel path (`cancel_window_drag` -> `wm.cancel_resize_drag` + `drain_wm_effects`):
    //    re-press moved vertical gutter, drag 6 rapid steps left, then cancel mid-drag!
    let v_gutter2 = app
        .wm
        .split_gutters(out_id)
        .into_iter()
        .find(|g| g.orientation == GutterOrientation::Vertical && g.col == 0)
        .expect("moved col 0-1 gutter");
    let v_mid2 = Vec2::new(
        v_gutter2.rect.x + v_gutter2.rect.width * 0.5,
        v_gutter2.rect.y + v_gutter2.rect.height * 0.5,
    );
    let t1 = t0 + Duration::from_secs(1);
    let ev_p2 = app.drag.on_mouse_press_at(
        out_id,
        v_mid2,
        vp,
        &cam,
        &app.wm,
        &app.animator,
        &[],
        &tbs,
        tb_h,
        MouseButton::Left,
        Modifiers::default(),
        StageModKey::Super,
        t1,
    );
    for a in ev_p2.actions {
        app.dispatch_wm_action(a);
    }
    app.drain_wm_effects_with_mode_at(ConfigureResizeMode::Normal, t1);
    assert!(app.wm.windows[&w_left].flags.resizing);
    assert!(app.wm.windows[&w_right_top].flags.resizing);
    assert!(app.wm.windows[&w_right_bot].flags.resizing);

    for step in 1..=6u32 {
        let pt = v_mid2 - Vec2::new((step as f32) * 18.0, 0.0);
        let ev_m = app.drag.on_mouse_move(out_id, pt, vp, &cam, &app.wm);
        for a in ev_m.actions {
            app.dispatch_wm_action(a);
        }
        app.drain_wm_effects_with_mode_at(
            ConfigureResizeMode::Normal,
            t1 + Duration::from_millis(u64::from(step) * 4),
        );
    }
    for sid in [s_left, s_right_top, s_right_bot] {
        let HostProvider::Terminal(t) = app.providers.get_mut(&sid).unwrap() else {
            panic!()
        };
        assert_eq!(t.take_mock_resizes_for_test().len(), 1);
    }

    assert!(app.cancel_window_drag());
    assert!(!app.drag.is_active());
    assert!(!app.wm.has_active_resize_drag());
    for (w, sid) in [
        (w_left, s_left),
        (w_right_top, s_right_top),
        (w_right_bot, s_right_bot),
    ] {
        assert!(
            !app.wm.windows[&w].flags.resizing,
            "cancel_window_drag must leave zero partner windows stuck with resizing == true"
        );
        let HostProvider::Terminal(t) = app.providers.get_mut(&sid).unwrap() else {
            panic!()
        };
        let final_cells = t.desired_cells();
        assert_eq!(
            t.take_mock_resizes_for_test(),
            vec![(final_cells.0, final_cells.1, None)],
            "cancel_window_drag must immediately flush exact final (cols, rows) on partner {sid:?}"
        );
        assert_eq!(t.next_pty_resize_deadline(), None);
    }

    // 3. Horizontal stack seam (`BeginResizeStackSeam`) throttles only the two stacked partners
    //    in Col 1 and flushes on `EndResizeDrag`.
    let h_gutter = app
        .wm
        .split_gutters(out_id)
        .into_iter()
        .find(|g| g.orientation == GutterOrientation::Horizontal && g.col == 1 && g.row == Some(0))
        .expect("col 1 stack gutter");
    let h_mid = Vec2::new(
        h_gutter.rect.x + h_gutter.rect.width * 0.5,
        h_gutter.rect.y + h_gutter.rect.height * 0.5,
    );
    let t2 = t1 + Duration::from_secs(1);
    let ev_hp = app.drag.on_mouse_press_at(
        out_id,
        h_mid,
        vp,
        &cam,
        &app.wm,
        &app.animator,
        &[],
        &tbs,
        tb_h,
        MouseButton::Left,
        Modifiers::default(),
        StageModKey::Super,
        t2,
    );
    assert_eq!(
        ev_hp.actions,
        vec![WmAction::BeginResizeStackSeam { col: 1, top_idx: 0 }]
    );
    for a in ev_hp.actions {
        app.dispatch_wm_action(a);
    }
    app.drain_wm_effects_with_mode_at(ConfigureResizeMode::Normal, t2);
    assert!(!app.wm.windows[&w_left].flags.resizing);
    assert!(app.wm.windows[&w_right_top].flags.resizing);
    assert!(app.wm.windows[&w_right_bot].flags.resizing);
    assert!(!app.wm.windows[&w_other].flags.resizing);
    for step in 1..=5u32 {
        let ev_m = app.drag.on_mouse_move(
            out_id,
            h_mid + Vec2::new(0.0, (step as f32) * 24.0),
            vp,
            &cam,
            &app.wm,
        );
        for a in ev_m.actions {
            app.dispatch_wm_action(a);
        }
        app.drain_wm_effects_with_mode_at(
            ConfigureResizeMode::Normal,
            t2 + Duration::from_millis(u64::from(step) * 4),
        );
    }
    for sid in [s_right_top, s_right_bot] {
        let HostProvider::Terminal(t) = app.providers.get_mut(&sid).unwrap() else {
            panic!()
        };
        assert_eq!(t.take_mock_resizes_for_test().len(), 1);
    }
    let ev_hr = app.drag.on_mouse_release(
        out_id,
        h_mid + Vec2::new(0.0, 120.0),
        vp,
        &cam,
        &app.wm,
        MouseButton::Left,
    );
    assert_eq!(ev_hr.actions, vec![WmAction::EndResizeDrag]);
    for a in ev_hr.actions {
        app.dispatch_wm_action(a);
    }
    app.drain_wm_effects_with_mode_at(ConfigureResizeMode::Normal, t2 + Duration::from_millis(30));
    assert!(!app.wm.windows[&w_right_top].flags.resizing);
    assert!(!app.wm.windows[&w_right_bot].flags.resizing);
    for sid in [s_right_top, s_right_bot] {
        let HostProvider::Terminal(t) = app.providers.get_mut(&sid).unwrap() else {
            panic!()
        };
        let final_cells = t.desired_cells();
        assert_eq!(
            t.take_mock_resizes_for_test(),
            vec![(final_cells.0, final_cells.1, None)]
        );
    }

    // 4. Floating edge drag (`BeginResizeFloating` -> throttled motion -> `EndResizeDrag`).
    app.wm.dispatch(WmAction::FocusWindow(w_other));
    app.wm.dispatch(WmAction::ToggleFloating);
    app.wm.dispatch(WmAction::ResizeFloating {
        window: w_other,
        x: 200.0,
        y: 150.0,
        width: 450.0,
        height: 306.0,
    });
    app.drain_wm_effects();
    if let HostProvider::Terminal(t) = app.providers.get_mut(&s_other).unwrap() {
        let _ = t.take_mock_resizes_for_test();
    }
    let float_rect = app.wm.floating_rect(w_other).expect("floating rect");
    let east_grab = Vec2::new(float_rect.right() - 2.0, float_rect.y + 100.0);
    let t3 = t2 + Duration::from_secs(1);
    let ev_fp = app.drag.on_mouse_press_at(
        out_id,
        east_grab,
        vp,
        &cam,
        &app.wm,
        &app.animator,
        &[],
        &tbs,
        tb_h,
        MouseButton::Left,
        Modifiers::default(),
        StageModKey::Super,
        t3,
    );
    assert_eq!(
        ev_fp.actions,
        vec![
            WmAction::RaiseFloating(w_other),
            WmAction::BeginResizeFloating(w_other),
        ]
    );
    for a in ev_fp.actions {
        app.dispatch_wm_action(a);
    }
    app.drain_wm_effects_with_mode_at(ConfigureResizeMode::Normal, t3);
    assert!(app.wm.windows[&w_other].flags.resizing);
    for step in 1..=6u32 {
        let ev_m = app.drag.on_mouse_move(
            out_id,
            east_grab + Vec2::new((step as f32) * 18.0, 0.0),
            vp,
            &cam,
            &app.wm,
        );
        for a in ev_m.actions {
            app.dispatch_wm_action(a);
        }
        app.drain_wm_effects_with_mode_at(
            ConfigureResizeMode::Normal,
            t3 + Duration::from_millis(u64::from(step) * 4),
        );
    }
    if let HostProvider::Terminal(t) = app.providers.get_mut(&s_other).unwrap() {
        assert_eq!(t.take_mock_resizes_for_test().len(), 1);
    }
    let ev_fr = app.drag.on_mouse_release(
        out_id,
        east_grab + Vec2::new(108.0, 0.0),
        vp,
        &cam,
        &app.wm,
        MouseButton::Left,
    );
    assert_eq!(ev_fr.actions, vec![WmAction::EndResizeDrag]);
    for a in ev_fr.actions {
        app.dispatch_wm_action(a);
    }
    app.drain_wm_effects_with_mode_at(ConfigureResizeMode::Normal, t3 + Duration::from_millis(30));
    assert!(!app.wm.windows[&w_other].flags.resizing);
    if let HostProvider::Terminal(t) = app.providers.get_mut(&s_other).unwrap() {
        let final_cells = t.desired_cells();
        assert_eq!(
            t.take_mock_resizes_for_test(),
            vec![(final_cells.0, final_cells.1, None)]
        );
    }
}

/// Combined end-to-end floating terminal titlebar snap + zoom re-clamp test (`StageApp` boot +
/// `apply_live_config_inner` + `wm.set_titlebar_height` + `wm.set_window_constraints`, zero sleeps):
/// - `StageApp` boots with `wm.titlebar_height() == 26.0`, so floating terminals snap content
///   height `(outer_h - 26.0)` to exact multiples of `cell_h` (`0 px` dead bottom band).
/// - North-edge floating drags preserve the anchored bottom edge with `titlebar_height = 26.0`.
/// - Live `theme.titlebar_height` config edits re-snap floating terminals with `0 px` dead margin.
/// - Zooming a compact floating terminal (and `SurfaceMessage::UpdateMeta` constraint updates)
///   re-clamps `floating_rect`, `local_rect`, `bounds`, and `clip` cleanly through
///   `wm.set_window_constraints` with zero stale clipping and 1 PTY resize.
#[test]
fn e2e_floating_terminal_titlebar_snap_and_zoom_reclamp_through_wm_constraints() {
    let dir = private_dir("e2e-float-snap");
    let vp = (1600.0_f32, 1000.0_f32);
    let (mut app, out_id, ws_id) = setup_stage_with_output(&dir.0, vp, false);

    // 1. Boot/init wires `wm.titlebar_height() == live_config.theme.titlebar_height` (> 0).
    let default_tb = app.live_config.theme.titlebar_height;
    assert!(default_tb > 0.0);
    assert!(
        (app.wm.titlebar_height() - default_tb).abs() < 1e-4,
        "StageApp init must sync wm.titlebar_height ({}) to live_config.theme.titlebar_height ({default_tb})",
        app.wm.titlebar_height()
    );

    // Configure `theme.titlebar_height = 26.0` (non-multiple of `cell_h = 20.0`) so any missing
    // chrome-inset snap leaves a visible 6px/14px dead bottom band.
    let mut cfg_26 = app.live_config.clone();
    cfg_26.theme.titlebar_height = 26.0;
    app.apply_live_config_inner(cfg_26, false, false)
        .expect("apply titlebar_height = 26");
    assert!((app.wm.titlebar_height() - 26.0).abs() < 1e-4);

    // 2. Floating terminal (`cell_h = 20.0`) requested at `300 px` snaps `outer_h - 26.0` to
    //    `260.0 = 13 * 20.0` -> `outer_h = 286.0` (0 px dead bottom band!).
    let (wf, sf) = open_mock_terminal(
        &mut app,
        ws_id,
        "float-snap",
        Role::Own,
        SplitPlacement::Default,
        true,
    );
    app.wm.dispatch(WmAction::ToggleFloating);
    app.wm.dispatch(WmAction::ResizeFloating {
        window: wf,
        x: 200.0,
        y: 200.0,
        width: 450.0,
        height: 300.0,
    });
    app.drain_wm_effects();
    let win = &app.wm.windows[&wf];
    assert!(
        (win.bounds.height - 286.0).abs() < 1e-3,
        "expected outer_h = 260 + 26 = 286.0 (0px dead band), got {}",
        win.bounds.height
    );
    assert!(
        ((win.bounds.height - 26.0) % 20.0).abs() < 1e-3,
        "content height must be an exact multiple of cell_h=20"
    );
    assert_eq!(win.floating_rect.unwrap().height, win.bounds.height);
    assert_eq!(win.local_rect.height, win.bounds.height);
    assert_eq!(win.clip, Some(ClipBox::from_slab(win.pose, win.bounds)));

    // 3. North-edge drag with `titlebar_height = 26.0` keeps bottom edge pinned to the exact pixel
    //    and keeps `outer_h - 26.0` snapped to `cell_h = 20.0`.
    let start_rect = app.wm.floating_rect(wf).expect("floating rect");
    let (cam, _) = app.screens.test_camera(out_id).expect("test camera");
    let tbs: HashMap<WindowId, UiDrawList> = HashMap::new();
    let north_grab = Vec2::new(start_rect.x + 120.0, start_rect.y + 2.0);
    let ev_p = app.drag.on_mouse_press(
        out_id,
        north_grab,
        vp,
        &cam,
        &app.wm,
        &app.animator,
        &[],
        &tbs,
        26.0,
        MouseButton::Left,
        Modifiers::default(),
        StageModKey::Super,
    );
    assert!(ev_p.consumed);
    for a in ev_p.actions {
        app.dispatch_wm_action(a);
    }
    let ev_m = app.drag.on_mouse_move(
        out_id,
        north_grab + Vec2::new(0.0, -55.0),
        vp,
        &cam,
        &app.wm,
    );
    for a in ev_m.actions {
        app.dispatch_wm_action(a);
    }
    let ev_r = app.drag.on_mouse_release(
        out_id,
        north_grab + Vec2::new(0.0, -55.0),
        vp,
        &cam,
        &app.wm,
        MouseButton::Left,
    );
    for a in ev_r.actions {
        app.dispatch_wm_action(a);
    }
    app.drain_wm_effects();
    let after_north = app.wm.floating_rect(wf).expect("north-resized rect");
    assert!(
        (after_north.bottom() - start_rect.bottom()).abs() < 1e-3,
        "North-edge drag must keep bottom edge pinned: {} vs {}",
        after_north.bottom(),
        start_rect.bottom()
    );
    assert!(
        ((after_north.height - 26.0) % 20.0).abs() < 1e-3,
        "North-edge drag height {} must keep (outer_h - 26) a multiple of 20",
        after_north.height
    );

    // 4. Live `theme.titlebar_height` change (`26.0 -> 34.0`) updates `wm.titlebar_height()`
    //    before relayout and re-snaps floating terminal height to exact `(k * 20) + 34.0`!
    let mut next_cfg = app.live_config.clone();
    next_cfg.theme.titlebar_height = 34.0;
    app.apply_live_config_inner(next_cfg, false, false)
        .expect("apply titlebar_height = 34");
    assert!((app.wm.titlebar_height() - 34.0).abs() < 1e-4);
    let h_34 = app.wm.windows[&wf].bounds.height;
    assert!(
        ((h_34 - 34.0) % 20.0).abs() < 1e-3,
        "live titlebar_height=34 must snap outer_h={h_34} so (outer_h - 34) % 20 == 0"
    );
    let mut restore_cfg = app.live_config.clone();
    restore_cfg.theme.titlebar_height = 26.0;
    app.apply_live_config_inner(restore_cfg, false, false)
        .expect("restore titlebar_height = 26");
    assert!((app.wm.titlebar_height() - 26.0).abs() < 1e-4);

    // 5. Zooming a compact 12px floating terminal (`180 x 122`, `content_h = 96 = 8 * 12`) up to
    //    20px (`min_height = 120`, `outer_min_h = 146 > 122`) MUST grow and re-clamp
    //    `floating_rect`, `local_rect`, `bounds`, AND `clip` immediately via
    //    `wm.set_window_constraints` (zero stale `122px` clipping, 1 PTY resize), and zooming to
    //    48px re-snaps to `2 * 48 + 26 = 122` with 0px dead bottom band!
    let _ = app
        .apply_content_zoom_to_surface(wf, sf, ZoomAction::Set(12.0), false)
        .expect("zoom floating to 12px");
    app.wm.dispatch(WmAction::ResizeFloating {
        window: wf,
        x: 200.0,
        y: 200.0,
        width: 180.0,
        height: 122.0,
    });
    app.drain_wm_effects();
    let compact = app.wm.windows[&wf].bounds;
    assert!((compact.height - 122.0).abs() < 1e-3);
    if let HostProvider::Terminal(t) = app.providers.get_mut(&sf).unwrap() {
        let _ = t.take_mock_resizes_for_test();
    }

    let _ = app
        .apply_content_zoom_to_surface(wf, sf, ZoomAction::Set(20.0), false)
        .expect("zoom floating 12px -> 20px");
    let zoomed = &app.wm.windows[&wf];
    assert_eq!(zoomed.constraints.step_y, Some(20.0));
    assert!(
        zoomed.bounds.height > 122.0
            && (zoomed.bounds.height - (zoomed.constraints.min_height + 26.0)).abs() < 1e-3,
        "zoomed floating height {} must grow past 122px to min_height {} + titlebar 26",
        zoomed.bounds.height,
        zoomed.constraints.min_height
    );
    assert!(
        ((zoomed.bounds.height - 26.0) % 20.0).abs() < 1e-3,
        "zoomed floating content height must have 0px dead bottom band"
    );
    assert_eq!(
        zoomed.floating_rect.unwrap().width,
        zoomed.bounds.width,
        "floating_rect must stay synchronized with bounds"
    );
    assert_eq!(zoomed.floating_rect.unwrap().height, zoomed.bounds.height);
    assert_eq!(zoomed.local_rect.width, zoomed.bounds.width);
    assert_eq!(zoomed.local_rect.height, zoomed.bounds.height);
    assert_eq!(
        zoomed.clip,
        Some(ClipBox::from_slab(zoomed.pose, zoomed.bounds)),
        "clip must cover the full grown floating slab with zero stale 122px clipping"
    );
    if let HostProvider::Terminal(t) = app.providers.get_mut(&sf).unwrap() {
        assert_eq!(
            t.take_mock_resizes_for_test().len(),
            1,
            "floating zoom re-clamp must send exactly 1 PTY resize"
        );
    }

    // Zooming to 48px also re-snaps both width (step_x = 22) and height (2 * 48 + 26 = 122).
    let _ = app
        .apply_content_zoom_to_surface(wf, sf, ZoomAction::Set(48.0), false)
        .expect("zoom floating to 48px");
    let cell_48 = derive_terminal_cell_size(48.0, DEFAULT_FONT_ASPECT);
    let zoomed_48 = &app.wm.windows[&wf];
    assert!((zoomed_48.bounds.width % cell_48.0).abs() < 1e-3);
    assert!(((zoomed_48.bounds.height - 26.0) % cell_48.1).abs() < 1e-3);
    assert_eq!(
        zoomed_48.clip,
        Some(ClipBox::from_slab(zoomed_48.pose, zoomed_48.bounds))
    );

    // 6. `SurfaceMessage::UpdateMeta { constraints: Some(...) }` in `app/frame.rs` also flows
    //    through `wm.set_window_constraints` and immediately re-clamps a floating window!
    let (wf2, sf2) = open_mock_terminal(
        &mut app,
        ws_id,
        "float-meta",
        Role::Own,
        SplitPlacement::Default,
        true,
    );
    app.wm.dispatch(WmAction::ToggleFloating);
    let _ = app
        .apply_content_zoom_to_surface(wf2, sf2, ZoomAction::Set(12.0), false)
        .expect("zoom float-meta to 12px");
    app.wm.dispatch(WmAction::ResizeFloating {
        window: wf2,
        x: 300.0,
        y: 220.0,
        width: 180.0,
        height: 122.0,
    });
    app.drain_wm_effects();
    assert!((app.wm.windows[&wf2].bounds.height - 122.0).abs() < 1e-3);
    // Mutate provider font size directly so `constraints_dirty` emits `SurfaceMessage::UpdateMeta`
    // on the next `tick_frame` (exercising `app/frame.rs` -> `wm.set_window_constraints`).
    if let HostProvider::Terminal(t) = app.providers.get_mut(&sf2).unwrap() {
        let _ = t.set_font_size_override(Some(20.0), None);
    }
    let _ = app.tick_frame(Instant::now());
    let meta_win = &app.wm.windows[&wf2];
    assert!(
        meta_win.bounds.height > 122.0
            && (meta_win.bounds.height - (meta_win.constraints.min_height + 26.0)).abs() < 1e-3,
        "UpdateMeta constraints must re-clamp floating bounds immediately, got {:?}",
        meta_win.bounds
    );
    assert!(
        ((meta_win.bounds.height - 26.0) % 20.0).abs() < 1e-3,
        "UpdateMeta re-clamped outer_h={} must keep 0px dead bottom band",
        meta_win.bounds.height
    );
    assert_eq!(
        meta_win.clip,
        Some(ClipBox::from_slab(meta_win.pose, meta_win.bounds))
    );
}

#[test]
fn rapid_fullscreen_enter_exit_mid_ease_discards_stale_staged_screen_on_settle() {
    let dir = private_dir("fs-enter-exit-stale");
    let (mut app, out_id, ws_id) = setup_stage_with_output(&dir.0, (1280.0, 800.0), true);
    let (win_a, sid_a) = open_mock_terminal(
        &mut app,
        ws_id,
        "fs-bounce-a",
        Role::Own,
        SplitPlacement::Default,
        true,
    );
    let (_win_b, _sid_b) = open_mock_terminal(
        &mut app,
        ws_id,
        "fs-bounce-b",
        Role::Own,
        SplitPlacement::Default,
        false,
    );
    app.wm.dispatch(WmAction::FocusWindow(win_a));
    app.drain_wm_effects();
    app.animator.snap_all(&app.wm);

    let (tiled_c, tiled_r) = match app.providers.get(&sid_a).unwrap() {
        HostProvider::Terminal(t) => t.desired_cells(),
        _ => panic!(),
    };
    if let HostProvider::Terminal(t) = app.providers.get_mut(&sid_a).unwrap() {
        t.push_mock_screen_for_test(mock_screen_with_row0(tiled_c, tiled_r, 2, "tiled-A"));
        let _ = t.poll(0.0);
        let _ = t.take_mock_resizes_for_test();
    }

    let mut clock = Instant::now();
    // 1. Enter fullscreen (A -> B): screen B arrives mid-ease and stages in `staged_screen`.
    app.wm.dispatch(WmAction::ToggleFullscreen);
    app.drain_wm_effects();
    let (fs_c, fs_r) = match app.providers.get_mut(&sid_a).unwrap() {
        HostProvider::Terminal(t) => {
            let _ = t.take_mock_resizes_for_test();
            t.desired_cells()
        }
        _ => panic!(),
    };
    assert_ne!((fs_c, fs_r), (tiled_c, tiled_r));
    if let HostProvider::Terminal(t) = app.providers.get_mut(&sid_a).unwrap() {
        t.push_mock_screen_for_test(mock_screen_with_row0(fs_c, fs_r, 3, "fs-B"));
    }
    clock += Duration::from_millis(16);
    let _ = app.tick_frame(clock);
    assert!(app.animator.is_size_easing(win_a));
    {
        let HostProvider::Terminal(t) = &app.providers[&sid_a] else {
            panic!()
        };
        assert!(t.has_staged_screen(), "fullscreen B should stage mid-ease");
        assert_eq!(read_row0(&t.cell_screen().unwrap()), "tiled-A");
    }

    // 2. Exit fullscreen (B -> A) mid-ease BEFORE settle, without a new A screen arriving yet
    //    (modeling term-session's >=20ms resize_redraw_quiet hold). Settling back to A MUST NOT
    //    promote stale fullscreen B over A!
    app.wm.dispatch(WmAction::ToggleFullscreen);
    app.drain_wm_effects();
    let mut settled = false;
    for _ in 0..120 {
        clock += Duration::from_millis(16);
        let _ = app.tick_frame(clock);
        if !app.animator.is_size_easing(win_a) {
            settled = true;
            break;
        }
    }
    assert!(settled, "reverse fullscreen ease must settle");
    let HostProvider::Terminal(t) = &app.providers[&sid_a] else {
        panic!()
    };
    assert!(
        !t.has_staged_screen(),
        "stale fullscreen staged_screen B must be discarded on return to A"
    );
    let scr = t.cell_screen().unwrap();
    assert_eq!(
        (scr.cols, scr.rows),
        (tiled_c, tiled_r),
        "settling back to tiled A must NOT overwrite displayed grid A with stale fullscreen B"
    );
    assert_eq!(read_row0(&scr), "tiled-A");
    assert!(
        !app.prepare_base_windows(out_id)
            .iter()
            .find(|p| p.id == win_a)
            .unwrap()
            .fullscreen
    );

    // 3. Ordering 2 (in-flight race): exit fullscreen BEFORE B arrives, then delayed in-flight
    //    fullscreen B lands while reverse ease is still running -> `promote_staged_if_ready`
    //    defense-in-depth MUST discard stale B on settle and keep tiled A!
    app.wm.dispatch(WmAction::ToggleFullscreen);
    app.drain_wm_effects();
    clock += Duration::from_millis(16);
    let _ = app.tick_frame(clock);
    assert!(app.animator.is_size_easing(win_a));
    // Reverse back to A before B arrives.
    app.wm.dispatch(WmAction::ToggleFullscreen);
    app.drain_wm_effects();
    // Delayed fullscreen B arrives while reverse ease is still in flight.
    if let HostProvider::Terminal(t) = app.providers.get_mut(&sid_a).unwrap() {
        t.push_mock_screen_for_test(mock_screen_with_row0(fs_c, fs_r, 4, "late-fs-B"));
    }
    clock += Duration::from_millis(16);
    let _ = app.tick_frame(clock);
    assert!(app.animator.is_size_easing(win_a));
    let mut settled_late = false;
    for _ in 0..120 {
        clock += Duration::from_millis(16);
        let _ = app.tick_frame(clock);
        if !app.animator.is_size_easing(win_a) {
            settled_late = true;
            break;
        }
    }
    assert!(settled_late);
    let HostProvider::Terminal(t) = &app.providers[&sid_a] else {
        panic!()
    };
    assert!(
        !t.has_staged_screen(),
        "promote_staged_if_ready must discard delayed stale fullscreen B when displayed == desired A"
    );
    let scr_late = t.cell_screen().unwrap();
    assert_eq!((scr_late.cols, scr_late.rows), (tiled_c, tiled_r));
    assert_eq!(read_row0(&scr_late), "tiled-A");
}

#[test]
fn fullscreen_titlebar_hit_testing_stays_in_lockstep_with_anim_fullscreen_during_eases() {
    let dir = private_dir("fs-hit-lockstep");
    let vp = (1280.0_f32, 800.0_f32);
    let (mut app, out_id, ws_id) = setup_stage_with_output(&dir.0, vp, true);
    let mut cfg = app.live_config.clone();
    cfg.dock.collapsed = true;
    cfg.theme.titlebar_height = 26.0;
    app.apply_live_config_inner(cfg, false, false)
        .expect("collapse dock & set titlebar 26px");
    app.animator.snap_all(&app.wm);
    app.sync_and_snap_camera(out_id);

    let (win_a, _sid_a) = open_mock_terminal(
        &mut app,
        ws_id,
        "fs-hit-a",
        Role::Own,
        SplitPlacement::Default,
        true,
    );
    let (_win_b, _sid_b) = open_mock_terminal(
        &mut app,
        ws_id,
        "fs-hit-b",
        Role::Own,
        SplitPlacement::Default,
        false,
    );
    app.wm.dispatch(WmAction::FocusWindow(win_a));
    app.drain_wm_effects();
    let _ = app.wm.snap_views();
    app.animator.snap_all(&app.wm);
    app.sync_and_snap_camera(out_id);

    let mut clock = Instant::now();
    // 1. Enter fullscreen: mid-ease, logical `win.flags.fullscreen == true`, while visual
    //    `prepare_base_windows.fullscreen == false` (titlebar IS still visible!). Clicking the top
    //    26px strip of `win_a` MUST hit `TitleBar(win_a)`, NOT `TerminalBody` (row 0)!
    app.wm.dispatch(WmAction::ToggleFullscreen);
    app.drain_wm_effects();
    clock += Duration::from_millis(16);
    let _ = app.tick_frame(clock);
    assert!(app.wm.windows[&win_a].flags.fullscreen);
    assert!(app.animator.is_size_easing(win_a));
    let enter_prep = app.prepare_base_windows(out_id);
    assert!(
        !enter_prep
            .iter()
            .find(|p| p.id == win_a)
            .unwrap()
            .fullscreen,
        "visual titlebar must still be shown during fullscreen-enter ease"
    );
    let enter_rect = app.wm.windows[&win_a].local_rect;
    let enter_top_strip = Vec2::new(enter_rect.x + 80.0, enter_rect.y + 10.0);
    let enter_body = Vec2::new(enter_rect.x + 80.0, enter_rect.y + 46.0);
    let (cam, _) = app.screens.test_camera(out_id).expect("test camera");
    let tbs: HashMap<WindowId, UiDrawList> = HashMap::new();
    let (enter_owner, _, _) = crate::input::resolve_hit(
        out_id,
        enter_top_strip,
        vp,
        &cam,
        &app.wm,
        &app.animator,
        &[],
        &[],
        26.0,
    );
    assert_eq!(
        enter_owner,
        Some(crate::input::HoverOwner::WindowTitleBar(win_a)),
        "clicking visible titlebar during fullscreen-enter ease must hit TitleBar, not terminal row 0"
    );
    assert_eq!(
        app.drag.hover_cursor(
            out_id,
            enter_top_strip,
            vp,
            &cam,
            &app.wm,
            &app.animator,
            &[],
            &tbs,
            26.0
        ),
        crate::drag::DragCursorHint::Grab,
        "hovering visible titlebar during fullscreen-enter ease must show Grab"
    );
    // DragController::on_mouse_press on visible titlebar during fullscreen-enter ease consumes press.
    let enter_drag = app.drag.on_mouse_press(
        out_id,
        enter_top_strip,
        vp,
        &cam,
        &app.wm,
        &app.animator,
        &[],
        &tbs,
        26.0,
        MouseButton::Left,
        Modifiers::default(),
        StageModKey::Super,
    );
    assert!(
        enter_drag.consumed,
        "pressing visible titlebar during fullscreen-enter ease must start titlebar interaction"
    );
    app.drag.cancel();

    // PointerRouter capture (`project_onto_window_content`) & `hit_popup_region` subtract 26px
    // titlebar during fullscreen-enter ease!
    let sid_a = app.wm.windows[&win_a].surface;
    let enter_press = app.pointer_router.route_button_with_popups(
        out_id,
        enter_body,
        vp,
        &cam,
        &app.wm,
        &app.animator,
        &[],
        &[],
        &tbs,
        26.0,
        MouseButton::Left,
        true,
        Modifiers::default(),
    );
    assert!(matches!(
        enter_press.surface_events.as_slice(),
        [(_, glyph_port::SurfaceInput::PointerButton { y, .. })] if (*y - 20.0).abs() < 1.0
    ));
    let enter_drag_motion = app.pointer_router.route_motion_with_popups(
        out_id,
        Vec2::new(enter_rect.x + 120.0, enter_rect.y + 56.0),
        vp,
        &cam,
        &app.wm,
        &app.animator,
        &[],
        &[],
        26.0,
        Modifiers::default(),
    );
    assert!(matches!(
        enter_drag_motion.surface_events.as_slice(),
        [(_, glyph_port::SurfaceInput::PointerMotion { y, .. })] if (*y - 30.0).abs() < 1.0
    ));
    let _ = app.pointer_router.route_button_with_popups(
        out_id,
        Vec2::new(enter_rect.x + 120.0, enter_rect.y + 56.0),
        vp,
        &cam,
        &app.wm,
        &app.animator,
        &[],
        &[],
        &tbs,
        26.0,
        MouseButton::Left,
        false,
        Modifiers::default(),
    );
    let popup_on_row0 = crate::input::PopupHitRegion {
        window: win_a,
        surface: sid_a,
        content_rect: glyph_wm::Rect2D::new(0.0, 0.0, 200.0, 20.0),
    };
    assert!(
        crate::input::hit_popup_region(
            enter_top_strip,
            vp,
            &cam,
            &app.wm,
            &app.animator,
            &[popup_on_row0],
            26.0
        )
        .is_none(),
        "top 26px titlebar strip is at content y < 0 while titlebar is still shown during enter ease"
    );
    assert!(
        crate::input::hit_popup_region(
            Vec2::new(enter_rect.x + 80.0, enter_rect.y + 36.0),
            vp,
            &cam,
            &app.wm,
            &app.animator,
            &[popup_on_row0],
            26.0
        )
        .is_some(),
        "popup at content y=0..20 must hit at slab y=36 (below 26px titlebar) during enter ease"
    );

    // Step until fullscreen-enter settles.
    for _ in 0..120 {
        clock += Duration::from_millis(16);
        let _ = app.tick_frame(clock);
        if !app.animator.is_size_easing(win_a) {
            break;
        }
    }
    assert!(!app.animator.is_size_easing(win_a));
    assert!(
        app.prepare_base_windows(out_id)
            .iter()
            .find(|p| p.id == win_a)
            .unwrap()
            .fullscreen
    );

    // 2. Exit fullscreen: mid-ease, logical `win.flags.fullscreen == false`, while visual
    //    `prepare_base_windows.fullscreen == true` (NO titlebar drawn yet!). Clicking the top
    //    26px strip of `win_a` MUST hit `WindowSurface` (row 0), NOT `WindowTitleBar(win_a)`!
    app.wm.dispatch(WmAction::ToggleFullscreen);
    app.drain_wm_effects();
    clock += Duration::from_millis(16);
    let _ = app.tick_frame(clock);
    assert!(!app.wm.windows[&win_a].flags.fullscreen);
    assert!(app.animator.is_size_easing(win_a));
    let exit_prep = app.prepare_base_windows(out_id);
    assert!(
        exit_prep.iter().find(|p| p.id == win_a).unwrap().fullscreen,
        "visual titlebar must stay hidden during fullscreen-exit ease"
    );
    let exit_rect = app.wm.windows[&win_a].local_rect;
    let exit_top_strip = Vec2::new(exit_rect.x + 80.0, exit_rect.y + 10.0);
    let (cam_exit, _) = app.screens.test_camera(out_id).expect("test camera");
    let (exit_owner, _, exit_local) = crate::input::resolve_hit(
        out_id,
        exit_top_strip,
        vp,
        &cam_exit,
        &app.wm,
        &app.animator,
        &[],
        &[],
        26.0,
    );
    assert!(
        matches!(exit_owner, Some(crate::input::HoverOwner::WindowSurface(w, _)) if w == win_a),
        "clicking top strip with no visible titlebar during fullscreen-exit ease must hit WindowSurface row 0, got {exit_owner:?}"
    );
    assert!(
        exit_local.is_some_and(|p| (p.y - 10.0).abs() < 1.0),
        "fullscreen-exit ease top-strip click must land at content y~10 (row 0), got {exit_local:?}"
    );
    assert_eq!(
        app.drag.hover_cursor(
            out_id,
            exit_top_strip,
            vp,
            &cam_exit,
            &app.wm,
            &app.animator,
            &[],
            &tbs,
            26.0
        ),
        crate::drag::DragCursorHint::Default,
        "hovering top strip with no visible titlebar during fullscreen-exit ease must NOT show Grab"
    );
    // DragController::on_mouse_press & begin_client_move must NOT drag while visually fullscreen!
    let exit_drag = app.drag.on_mouse_press(
        out_id,
        exit_top_strip,
        vp,
        &cam_exit,
        &app.wm,
        &app.animator,
        &[],
        &tbs,
        26.0,
        MouseButton::Left,
        Modifiers::default(),
        StageModKey::Super,
    );
    assert!(
        !exit_drag.consumed,
        "clicking top strip with no visible titlebar during fullscreen-exit ease must NOT start titlebar drag"
    );
    assert!(
        !app.drag
            .begin_client_move(
                out_id,
                win_a,
                exit_top_strip,
                vp,
                &cam_exit,
                &app.wm,
                &app.animator
            )
            .consumed,
        "begin_client_move must respect displayed_fullscreen == true during fullscreen-exit ease"
    );
    // PointerRouter capture (`project_onto_window_content`) & `hit_popup_region` use th = 0.0!
    let exit_press = app.pointer_router.route_button_with_popups(
        out_id,
        exit_top_strip,
        vp,
        &cam_exit,
        &app.wm,
        &app.animator,
        &[],
        &[],
        &tbs,
        26.0,
        MouseButton::Left,
        true,
        Modifiers::default(),
    );
    assert!(matches!(
        exit_press.surface_events.as_slice(),
        [(_, glyph_port::SurfaceInput::PointerButton { y, .. })] if (*y - 10.0).abs() < 1.0
    ));
    let exit_drag_motion = app.pointer_router.route_motion_with_popups(
        out_id,
        Vec2::new(exit_rect.x + 120.0, exit_rect.y + 15.0),
        vp,
        &cam_exit,
        &app.wm,
        &app.animator,
        &[],
        &[],
        26.0,
        Modifiers::default(),
    );
    assert!(matches!(
        exit_drag_motion.surface_events.as_slice(),
        [(_, glyph_port::SurfaceInput::PointerMotion { y, .. })] if (*y - 15.0).abs() < 1.0
    ));
    let _ = app.pointer_router.route_button_with_popups(
        out_id,
        Vec2::new(exit_rect.x + 120.0, exit_rect.y + 15.0),
        vp,
        &cam_exit,
        &app.wm,
        &app.animator,
        &[],
        &[],
        &tbs,
        26.0,
        MouseButton::Left,
        false,
        Modifiers::default(),
    );
    let popup_hit = crate::input::hit_popup_region(
        exit_top_strip,
        vp,
        &cam_exit,
        &app.wm,
        &app.animator,
        &[popup_on_row0],
        26.0,
    );
    assert!(
        popup_hit.is_some_and(|(_, _, pt)| (pt.y - 10.0).abs() < 1.0),
        "popup at content y=0..20 must hit at slab y=10 (th=0) during fullscreen-exit ease, got {popup_hit:?}"
    );

    // 3. Fullscreen window transitioning directly to floating (`ToggleFloating` from fullscreen)
    //    also respects `displayed_fullscreen` in `DragController::hover_cursor` (floating
    //    titlebar check) and `begin_client_resize` while easing down from fullscreen.
    for _ in 0..120 {
        clock += Duration::from_millis(16);
        let _ = app.tick_frame(clock);
        if !app.animator.is_size_easing(win_a) {
            break;
        }
    }
    app.wm.dispatch(WmAction::FocusWindow(win_a));
    // Enter fullscreen and settle.
    app.wm.dispatch(WmAction::ToggleFullscreen);
    app.drain_wm_effects();
    for _ in 0..120 {
        clock += Duration::from_millis(16);
        let _ = app.tick_frame(clock);
        if !app.animator.is_size_easing(win_a) {
            break;
        }
    }
    assert!(app.wm.windows[&win_a].flags.fullscreen);
    // ToggleFloating exits fullscreen directly into a floating window: mid-ease,
    // `flags.floating == true`, `flags.fullscreen == false`, while `displayed_fullscreen == true`
    // (no titlebar drawn yet!).
    app.wm.dispatch(WmAction::ToggleFloating);
    app.drain_wm_effects();
    clock += Duration::from_millis(16);
    let _ = app.tick_frame(clock);
    assert!(app.wm.windows[&win_a].flags.floating);
    assert!(!app.wm.windows[&win_a].flags.fullscreen);
    assert!(app.animator.displayed_fullscreen(&app.wm.windows[&win_a]));
    let flt_rect = app.wm.floating_rect(win_a).expect("floating rect");
    let flt_top_strip = Vec2::new(flt_rect.x + 120.0, flt_rect.y + 14.0);
    let (cam_flt, _) = app.screens.test_camera(out_id).expect("test camera");
    assert_eq!(
        app.drag.hover_cursor(
            out_id,
            flt_top_strip,
            vp,
            &cam_flt,
            &app.wm,
            &app.animator,
            &[],
            &tbs,
            26.0
        ),
        crate::drag::DragCursorHint::Default,
        "floating window exiting fullscreen must not show Grab on top strip before titlebar appears"
    );
    assert!(
        !app.drag
            .begin_client_resize(out_id, win_a, 10, flt_top_strip, &app.wm, &app.animator)
            .consumed,
        "begin_client_resize must respect displayed_fullscreen == true during floating fullscreen-exit ease"
    );
}

#[test]
fn multi_output_os_resize_snaps_only_resized_output_views_and_syncs_size_easing_immediately() {
    let dir = private_dir("multi-out-os-resize");
    let (mut app, out_a, ws_a) = setup_stage_with_output(&dir.0, (1200.0, 800.0), true);
    let (out_b, ws_b) = app.wm.add_output("out-b", (1200.0, 800.0), 1.0);
    app.install_output_hud_layers(out_b);
    app.screens.register_test_output(out_b, (1200, 800));
    app.screens.register_test_camera(out_b, (1200.0, 800.0));
    app.sync_dock_layers_all();
    app.drain_wm_effects();
    app.animator.snap_all(&app.wm);
    app.sync_and_snap_camera(out_a);
    app.sync_and_snap_camera(out_b);

    // Populate Output A with 3 panes so scrolling to a3 creates view_offset != target_view_offset,
    // and trigger a size-ease on a1 with a staged screen.
    let (a1, sid_a1) = open_mock_terminal(
        &mut app,
        ws_a,
        "out-a-1",
        Role::Own,
        SplitPlacement::Default,
        true,
    );
    let (_a2, _) = open_mock_terminal(
        &mut app,
        ws_a,
        "out-a-2",
        Role::Own,
        SplitPlacement::Default,
        false,
    );
    let (a3, _) = open_mock_terminal(
        &mut app,
        ws_a,
        "out-a-3",
        Role::Own,
        SplitPlacement::Default,
        false,
    );

    // Populate Output B with 3 panes so scrolling to b3 starts an active strip-scroll animation.
    let (b1, _) = open_mock_terminal(
        &mut app,
        ws_b,
        "out-b-1",
        Role::Own,
        SplitPlacement::Default,
        true,
    );
    let (_b2, _) = open_mock_terminal(
        &mut app,
        ws_b,
        "out-b-2",
        Role::Own,
        SplitPlacement::Default,
        false,
    );
    let (b3, _) = open_mock_terminal(
        &mut app,
        ws_b,
        "out-b-3",
        Role::Own,
        SplitPlacement::Default,
        false,
    );
    let _ = app.wm.snap_views();
    app.animator.snap_all(&app.wm);

    // Seed a1's displayed screen to its current 3-pane tiled grid before toggling full-width so
    // the full-width screen has distinct `(cols, rows)` and stages while size-easing.
    let (a1_tiled_c, a1_tiled_r) = match app.providers.get(&sid_a1).unwrap() {
        HostProvider::Terminal(t) => t.desired_cells(),
        _ => panic!(),
    };
    if let HostProvider::Terminal(t) = app.providers.get_mut(&sid_a1).unwrap() {
        t.push_mock_screen_for_test(mock_screen_with_row0(a1_tiled_c, a1_tiled_r, 1, "a1-tiled"));
        let _ = t.poll(0.0);
        let _ = t.take_mock_resizes_for_test();
    }

    // Start strip-scroll animation on Output B (make b1 full width, focus b3).
    app.wm.dispatch(WmAction::FocusWindow(b1));
    app.wm.dispatch(WmAction::ToggleFullWidth);
    app.wm.dispatch(WmAction::FocusWindow(b3));
    app.drain_wm_effects();
    let b_view_before = app.wm.workspaces[&ws_b].view_offset;
    let b_target = app.wm.workspaces[&ws_b].target_view_offset;
    assert_ne!(
        b_view_before, b_target,
        "Output B must have an active strip-scroll animation before Output A resizes"
    );

    // Start strip-scroll + size-ease with a staged screen on Output A.
    app.wm.dispatch(WmAction::FocusWindow(a1));
    app.wm.dispatch(WmAction::ToggleFullWidth);
    app.drain_wm_effects();
    let t0 = Instant::now();
    // Tick once so `sync_terminal_size_easing_states` marks a1 `size_easing = true`, then
    // deliver the resized screen so it stages cleanly while easing.
    let _ = app.tick_frame(t0 + Duration::from_millis(16));
    assert!(app.animator.is_size_easing(a1));
    let (a1_c, a1_r) = match app.providers.get(&sid_a1).unwrap() {
        HostProvider::Terminal(t) => t.desired_cells(),
        _ => panic!(),
    };
    if let HostProvider::Terminal(t) = app.providers.get_mut(&sid_a1).unwrap() {
        t.push_mock_screen_for_test(mock_screen_with_row0(a1_c, a1_r, 2, "a1-staged"));
    }
    let _ = app.tick_frame(t0 + Duration::from_millis(32));
    assert!(app.animator.is_size_easing(a1));
    assert!(
        matches!(app.providers.get(&sid_a1), Some(HostProvider::Terminal(t)) if t.has_staged_screen()),
        "a1 should hold staged screen while size-easing before OS resize"
    );
    app.wm.dispatch(WmAction::FocusWindow(a3));
    app.drain_wm_effects();
    assert_ne!(
        app.wm.workspaces[&ws_a].view_offset,
        app.wm.workspaces[&ws_a].target_view_offset
    );
    let b_view_before_resize = app.wm.workspaces[&ws_b].view_offset;
    let b_target_before_resize = app.wm.workspaces[&ws_b].target_view_offset;
    assert_ne!(b_view_before_resize, b_target_before_resize);

    // OS resize on Output A ONLY (no tick_frame yet — simulates RedrawRequested before about_to_wait!).
    app.on_output_resized_at_for_test(out_a, (900, 700), None, t0 + Duration::from_millis(32));

    // 1. Output A's workspace view_offset snapped immediately.
    assert_eq!(
        app.wm.workspaces[&ws_a].view_offset, app.wm.workspaces[&ws_a].target_view_offset,
        "OS resize on Output A must snap Output A's view_offset"
    );
    // 2. Output B's active strip-scroll animation is completely untouched!
    assert_eq!(
        app.wm.workspaces[&ws_b].view_offset, b_view_before_resize,
        "OS resize on Output A must NOT snap Output B's active strip-scroll animation"
    );
    assert_ne!(
        app.wm.workspaces[&ws_b].view_offset,
        app.wm.workspaces[&ws_b].target_view_offset
    );
    // 3. Output A's terminal synced `size_easing = false` immediately inside apply_output_resize_state
    //    (flushing its staged screen without waiting 1 frame for about_to_wait!).
    assert!(
        matches!(app.providers.get(&sid_a1), Some(HostProvider::Terminal(t)) if !t.has_staged_screen()),
        "apply_output_resize_state must sync terminal size_easing immediately after animator.snap_output"
    );
}
