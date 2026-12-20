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

use std::time::{Duration, Instant};

use glyph_port::SurfaceProvider;
use glyph_wm::{
    ConfigureSerial, Direction, OutputId, SplitPlacement, SurfaceId, WindowConfigure, WindowId,
    WindowStateFlags, WmAction, WmEffect,
};
use term_cells::Screen;
use term_session::Role;
use winit::event_loop::ControlFlow;

use super::control::tests::{private_dir, test_app};
use super::frame::coalesce_and_order_wm_effects;
use super::input::ZoomAction;
use super::*;
use crate::providers::terminal::{
    configure_to_cells, derive_terminal_cell_size, ATOMIC_ZOOM_SWAP_CAP, DEFAULT_CELL_SIZE,
    DEFAULT_FONT_ASPECT, LIVE_DRAG_RESIZE_INTERVAL, TERMINAL_ZOOM_STEP_PX,
    ZOOM_PTY_RESIZE_DEBOUNCE,
};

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
    let (clamped_w, clamped_h) = constraints.clamp_size(bounds_after.width, bounds_after.height);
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
