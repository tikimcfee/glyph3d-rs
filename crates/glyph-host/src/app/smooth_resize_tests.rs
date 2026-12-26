//! Zero-sleep deterministic tests covering instant live terminal resizing, smooth 2D Ortho
//! window layout animations with frame-0 target-size PTY reflow, instant live font zoom, sticky
//! override auto-clearing, focused `Role::Attach` font-size ownership, and zero-delay structural
//! guarantees in `glyph-host`.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use glam::Vec2;
use glyph_port::{CompositorMessage, Modifiers, MouseButton, SurfaceProvider};
use glyph_ui::{DocumentMode, UiDrawList};
use glyph_wm::{
    CameraProjection, ClipBox, ConfigureSerial, Direction, GutterOrientation, OutputId,
    SplitPlacement, SurfaceId, WindowConfigure, WindowId, WindowStateFlags, WmAction, WmEffect,
};
use term_cells::Screen;
use term_session::{CoalescePolicy, HubOptions, Role, TakeOptions, Target};
use winit::event_loop::ControlFlow;
use winit::keyboard::KeyCode;

use super::control::tests::{private_dir, test_app, test_app_with_hub_options};
use super::frame::coalesce_and_order_wm_effects;
use super::frame_pace_tests::{
    open_mock_terminal_on, term_handle, term_row0, tick_until, MockTermd115, ShortScratch,
    WakeSignal, WAIT,
};
use super::input::ZoomAction;
use super::terminals::term_zoom_key;
use super::*;
use crate::input::HostKeyCommand;
use crate::links::{LinkOrigin, LoadedViewerFile};
use crate::providers::terminal::{
    configure_to_cells, derive_terminal_cell_size, DEFAULT_CELL_SIZE, DEFAULT_FONT_ASPECT,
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
fn instant_live_drag_sends_immediate_pty_resizes_with_zero_timers() {
    let dir = private_dir("instant-live-drag");
    let (mut app, out_id, ws_id) = setup_stage_with_output(&dir.0, (1400.0, 900.0), true);
    let (_win, sid) = open_mock_terminal(
        &mut app,
        ws_id,
        "drag-term",
        Role::Own,
        SplitPlacement::Default,
        true,
    );
    app.animator.snap_all(&app.wm);
    app.sync_and_snap_camera(out_id);

    // 1. 10 live drag steps across cell boundaries emit 10 immediate PTY resizes at t = 0 ms
    //    with ZERO timers, ZERO staging, and ControlFlow::Wait!
    let mut expected_sizes = Vec::new();
    {
        let HostProvider::Terminal(t) = app.providers.get_mut(&sid).unwrap() else {
            panic!()
        };
        for step in 0..10u32 {
            let w = 630.0 + (step as f32) * 18.0; // +2 cols per step
            expected_sizes.push((
                configure_to_cells(w, 600.0, DEFAULT_CELL_SIZE).0,
                configure_to_cells(w, 600.0, DEFAULT_CELL_SIZE).1,
                None,
            ));
            t.handle_message(CompositorMessage::Configure {
                surface: sid,
                configure: WindowConfigure {
                    serial: ConfigureSerial(100 + u64::from(step)),
                    width: w,
                    height: 600.0,
                    depth: 0.0,
                    flags: WindowStateFlags {
                        resizing: true,
                        ..WindowStateFlags::default()
                    },
                },
            });
        }
        assert_eq!(
            t.take_mock_resizes_for_test(),
            expected_sizes,
            "all 10 live drag steps crossing cell boundaries must send immediate PTY resizes"
        );

        // Live screen displays immediately with zero staging.
        t.push_mock_screen_for_test(mock_screen_with_row0(88, 30, 10, "live-drag-frame"));
        let _ = t.poll(0.0);
        assert_eq!(read_row0(&t.cell_screen().unwrap()), "live-drag-frame");
    }
    let t0 = Instant::now();
    let (flow, _) = app.tick_frame(t0);
    assert_eq!(
        flow,
        ControlFlow::Wait,
        "live drag must leave zero pending WaitUntil resize timers"
    );

    // 2. OS WindowEvent::Resized burst (10 steps across cell boundaries) sends immediate PTY
    //    resizes on every crossed column with zero trailing timer!
    let mut os_expected_count = 0usize;
    let mut prev_cells = match &app.providers[&sid] {
        HostProvider::Terminal(t) => t.desired_cells(),
        _ => panic!(),
    };
    for step in 0..10u32 {
        let phys_w = 1000 + step * 27; // +3 cols per step
        app.on_output_resized_for_test(out_id, (phys_w, 800), None);
        let cur_cells = match &app.providers[&sid] {
            HostProvider::Terminal(t) => t.desired_cells(),
            _ => panic!(),
        };
        if cur_cells != prev_cells {
            os_expected_count += 1;
            prev_cells = cur_cells;
        }
    }
    let os_sent = match app.providers.get_mut(&sid).unwrap() {
        HostProvider::Terminal(t) => t.take_mock_resizes_for_test(),
        _ => panic!(),
    };
    assert_eq!(
        os_sent.len(),
        os_expected_count,
        "every OS resize step crossing a cell boundary must send an immediate PTY resize"
    );
    let (flow_os, _) = app.tick_frame(t0 + Duration::from_millis(5));
    assert_eq!(flow_os, ControlFlow::Wait);

    // 3. `ScaleFactorChanged` with unchanged logical size keeps its zero-resize fast path!
    let cur_logical = app.wm.outputs[&out_id].logical_size;
    let doubled_phys = (
        (cur_logical.0 * 2.0).round() as u32,
        (cur_logical.1 * 2.0).round() as u32,
    );
    app.on_output_resized_for_test(out_id, doubled_phys, Some(2.0));
    let scale_same_sent = match app.providers.get_mut(&sid).unwrap() {
        HostProvider::Terminal(t) => t.take_mock_resizes_for_test(),
        _ => panic!(),
    };
    assert!(
        scale_same_sent.is_empty(),
        "ScaleFactorChanged with unchanged logical size must emit 0 PTY resizes, got {scale_same_sent:?}"
    );
    assert!((app.wm.outputs[&out_id].scale_factor - 2.0).abs() < 1e-4);

    // 4. Dock live-drag sends immediate PTY resizes on every crossed column with zero timer.
    let mut dock_cfg = app.live_config.clone();
    dock_cfg.dock.collapsed = false;
    dock_cfg.dock.width = 240.0;
    app.apply_live_config_inner(dock_cfg, false, false)
        .expect("expand dock");
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid) {
        let _ = t.take_mock_resizes_for_test();
    }
    let dock_rect = glyph_wm::Rect2D::new(0.0, 0.0, 240.0, 800.0);
    let press = app.dock_for_mut(out_id).unwrap().on_mouse_press(
        out_id,
        Vec2::new(239.0, 400.0),
        (1243.0, 800.0),
        Some(dock_rect),
        None,
        MouseButton::Left,
    );
    assert!(press.consumed && app.dock_for(out_id).unwrap().is_resizing());
    let mut dock_steps_changed = 0usize;
    let mut last_dock_cells = match &app.providers[&sid] {
        HostProvider::Terminal(t) => t.desired_cells(),
        _ => panic!(),
    };
    for step in 1..=6u32 {
        let ev = app.dock_for_mut(out_id).unwrap().on_mouse_move(
            out_id,
            Vec2::new(240.0 + (step as f32) * 18.0, 400.0),
            (1243.0, 800.0),
        );
        if ev.config_mutated {
            app.sync_dock_layer_for_output(out_id);
            app.drain_wm_effects();
            let now_cells = match &app.providers[&sid] {
                HostProvider::Terminal(t) => t.desired_cells(),
                _ => panic!(),
            };
            if now_cells != last_dock_cells {
                dock_steps_changed += 1;
                last_dock_cells = now_cells;
            }
        }
    }
    let dock_sent = match app.providers.get_mut(&sid).unwrap() {
        HostProvider::Terminal(t) => t.take_mock_resizes_for_test(),
        _ => panic!(),
    };
    assert_eq!(dock_steps_changed, 6);
    assert_eq!(
        dock_sent.len(),
        6,
        "every dock-drag step crossing a cell boundary must send an immediate PTY resize"
    );
    let _ = app
        .dock_for_mut(out_id)
        .unwrap()
        .on_mouse_release(MouseButton::Left);
}

#[test]
fn ortho_2d_layout_changes_animate_smoothly_with_frame0_configure_while_direct_drag_and_os_resize_snap(
) {
    let dir = private_dir("ortho-smooth-anim");
    let (mut app, out_id, ws_id) = setup_stage_with_output(&dir.0, (1600.0, 1000.0), true);
    let mut cfg = app.live_config.clone();
    cfg.dock.collapsed = true;
    app.apply_live_config_inner(cfg, false, false)
        .expect("collapse dock");
    app.animator.snap_all(&app.wm);
    app.sync_and_snap_camera(out_id);

    let (win_a, sid_a) = open_mock_terminal(
        &mut app,
        ws_id,
        "pane-a",
        Role::Own,
        SplitPlacement::Default,
        true,
    );
    let (win_b, _sid_b) = open_mock_terminal(
        &mut app,
        ws_id,
        "pane-b",
        Role::Own,
        SplitPlacement::Vertical,
        false,
    );
    app.wm.dispatch(WmAction::FocusWindow(win_a));
    app.drain_wm_effects();
    let _ = app.wm.snap_views();
    app.animator.snap_all(&app.wm);
    app.sync_and_snap_camera(out_id);
    if let HostProvider::Terminal(t) = app.providers.get_mut(&sid_a).unwrap() {
        let _ = t.take_mock_resizes_for_test();
    }

    let mut clock = Instant::now();
    let assert_all_settled = |app: &StageApp, wins: &[WindowId], label: &str| {
        for &w in wins {
            let win = &app.wm.windows[&w];
            let vis = app.animator.visual_window(win);
            assert_eq!(
                vis.bounds, win.bounds,
                "{label}: bounds must converge for {w:?}"
            );
            assert_eq!(
                vis.transform, win.pose,
                "{label}: pose must converge for {w:?}"
            );
            assert_eq!(vis.clip, win.clip, "{label}: clip must converge for {w:?}");
        }
    };
    let step_render_frame = |app: &mut StageApp, clock: &mut Instant| -> ControlFlow {
        *clock = match app.screens.next_slot(out_id) {
            Some(slot) if slot > *clock => slot,
            _ => *clock + Duration::from_micros(16_667),
        };
        let _ = app.tick_frame(*clock);
        if app.screens.needs_redraw(out_id) && !app.screens.is_redraw_deferred(out_id) {
            let _ = app.present_output_at_for_test(out_id, *clock);
        }
        app.tick_frame(*clock).0
    };
    let tick_until_settled = |app: &mut StageApp, clock: &mut Instant, label: &str| {
        let mut settled = false;
        for _ in 0..240 {
            let flow = step_render_frame(app, clock);
            if flow == ControlFlow::Wait && !app.screens.needs_redraw(out_id) {
                settled = true;
                break;
            }
        }
        assert!(
            settled,
            "{label}: animation must converge to ControlFlow::Wait"
        );
    };

    // 1. Toggle fullscreen enter & exit -> fires ConfigureWindow / PTY Op::Resize ONCE on Frame 0
    //    with the final target `(cols, rows)` and flips `fullscreen` on Frame 0, while smoothly
    //    easing visual bounds/pose/clip over render frames without `prepare_base_windows` snapping early!
    let tiled_w = app.wm.windows[&win_a].bounds.width;
    app.wm.dispatch(WmAction::ToggleFullscreen);
    app.drain_wm_effects();
    let fs_w = app.wm.windows[&win_a].bounds.width;
    assert!(fs_w > tiled_w + 10.0);
    if let HostProvider::Terminal(t) = app.providers.get_mut(&sid_a).unwrap() {
        let target = t.desired_cells();
        assert_eq!(
            t.take_mock_resizes_for_test(),
            vec![(target.0, target.1, None)],
            "fullscreen enter must send ONE final target PTY resize on Frame 0"
        );
    }
    let prep_f0 = app.prepare_base_windows(out_id);
    let p_f0 = prep_f0.iter().find(|p| p.id == win_a).unwrap();
    assert!(
        p_f0.fullscreen,
        "fullscreen flag flips immediately on Frame 0"
    );
    assert_eq!(
        p_f0.bounds.width, tiled_w,
        "prepare_base_windows must not snap 2D Ortho bounds before animation ticks"
    );

    let flow_fs = step_render_frame(&mut app, &mut clock);
    assert!(
        matches!(flow_fs, ControlFlow::WaitUntil(_)),
        "2D Ortho fullscreen enter must animate smoothly over ticks, got {flow_fs:?}"
    );
    let mid_fs = app.animator.visual_window(&app.wm.windows[&win_a]);
    assert!(
        mid_fs.bounds.width > tiled_w && mid_fs.bounds.width < fs_w,
        "fullscreen enter mid width={} must be strictly between {} and {}",
        mid_fs.bounds.width,
        tiled_w,
        fs_w
    );
    assert_eq!(
        mid_fs.clip,
        Some(ClipBox::from_slab(mid_fs.transform, mid_fs.bounds))
    );
    tick_until_settled(&mut app, &mut clock, "fullscreen enter");
    assert_all_settled(&app, &[win_a], "fullscreen enter");

    app.wm.dispatch(WmAction::ToggleFullscreen);
    app.drain_wm_effects();
    if let HostProvider::Terminal(t) = app.providers.get_mut(&sid_a).unwrap() {
        let target = t.desired_cells();
        assert_eq!(
            t.take_mock_resizes_for_test(),
            vec![(target.0, target.1, None)],
            "fullscreen exit must send ONE final target PTY resize on Frame 0"
        );
    }
    let flow_exit = step_render_frame(&mut app, &mut clock);
    assert!(matches!(flow_exit, ControlFlow::WaitUntil(_)));
    let mid_exit = app.animator.visual_window(&app.wm.windows[&win_a]);
    assert!(mid_exit.bounds.width < fs_w && mid_exit.bounds.width > tiled_w);
    assert!(
        !app.prepare_base_windows(out_id)
            .iter()
            .find(|p| p.id == win_a)
            .unwrap()
            .fullscreen
    );
    tick_until_settled(&mut app, &mut clock, "fullscreen exit");
    assert_all_settled(&app, &[win_a, win_b], "fullscreen exit");

    // 2. Full-width toggle (`ToggleFullWidth`) -> Frame 0 PTY resize + smooth bounds easing.
    app.wm.dispatch(WmAction::FocusWindow(win_a));
    app.wm.dispatch(WmAction::ToggleFullWidth);
    app.drain_wm_effects();
    let fw_w = app.wm.windows[&win_a].bounds.width;
    assert!(fw_w > tiled_w + 10.0);
    if let HostProvider::Terminal(t) = app.providers.get_mut(&sid_a).unwrap() {
        let target = t.desired_cells();
        assert_eq!(
            t.take_mock_resizes_for_test(),
            vec![(target.0, target.1, None)],
            "ToggleFullWidth must send ONE final target PTY resize on Frame 0"
        );
    }
    let flow_fw = step_render_frame(&mut app, &mut clock);
    assert!(matches!(flow_fw, ControlFlow::WaitUntil(_)));
    let mid_fw = app
        .animator
        .visual_window(&app.wm.windows[&win_a])
        .bounds
        .width;
    assert!(mid_fw > tiled_w && mid_fw < fw_w);
    tick_until_settled(&mut app, &mut clock, "ToggleFullWidth enter");
    assert_all_settled(&app, &[win_a, win_b], "ToggleFullWidth enter");

    app.wm.dispatch(WmAction::ToggleFullWidth);
    app.drain_wm_effects();
    let _ = app.wm.snap_views();
    tick_until_settled(&mut app, &mut clock, "ToggleFullWidth exit");
    app.sync_and_snap_camera(out_id);

    // 3. Pane swap (`MoveDir`) -> animates swapped X poses smoothly over ticks.
    let old_a_x = app.wm.windows[&win_a].pose.translation.x;
    app.wm.dispatch(WmAction::MoveDir(Direction::Right));
    app.drain_wm_effects();
    let new_a_x = app.wm.windows[&win_a].pose.translation.x;
    assert!(new_a_x > old_a_x + 10.0);
    let flow_swap = step_render_frame(&mut app, &mut clock);
    assert!(matches!(flow_swap, ControlFlow::WaitUntil(_)));
    let mid_a_x = app
        .animator
        .visual_window(&app.wm.windows[&win_a])
        .transform
        .translation
        .x;
    assert!(mid_a_x > old_a_x && mid_a_x < new_a_x);
    tick_until_settled(&mut app, &mut clock, "pane swap");
    assert_all_settled(&app, &[win_a, win_b], "pane swap");

    // 4. Split open & close + width preset + equalize + sidebar toggle all animate smoothly.
    let (win_c, _sid_c) = open_mock_terminal(
        &mut app,
        ws_id,
        "pane-c",
        Role::Own,
        SplitPlacement::Horizontal,
        true,
    );
    let flow_split = step_render_frame(&mut app, &mut clock);
    assert!(matches!(flow_split, ControlFlow::WaitUntil(_)));
    tick_until_settled(&mut app, &mut clock, "pane split");
    assert_all_settled(&app, &[win_a, win_b, win_c], "pane split");

    app.wm.dispatch(WmAction::CloseWindow(win_c));
    app.drain_wm_effects();
    let flow_close = step_render_frame(&mut app, &mut clock);
    assert!(matches!(flow_close, ControlFlow::WaitUntil(_)));
    tick_until_settled(&mut app, &mut clock, "pane close");
    assert_all_settled(&app, &[win_a, win_b], "pane close");

    app.wm.dispatch(WmAction::FocusWindow(win_a));
    app.wm
        .dispatch(WmAction::CycleWidthPreset { forward: false });
    app.drain_wm_effects();
    let flow_preset = step_render_frame(&mut app, &mut clock);
    assert!(matches!(flow_preset, ControlFlow::WaitUntil(_)));
    tick_until_settled(&mut app, &mut clock, "width preset");
    assert_all_settled(&app, &[win_a, win_b], "width preset");

    app.wm.dispatch(WmAction::EqualizeSplits);
    app.drain_wm_effects();
    let flow_eq = step_render_frame(&mut app, &mut clock);
    assert!(matches!(flow_eq, ControlFlow::WaitUntil(_)));
    tick_until_settled(&mut app, &mut clock, "equalize splits");
    assert_all_settled(&app, &[win_a, win_b], "equalize splits");

    let w_before_dock = app.wm.windows[&win_a].bounds.width;
    app.dock_for_mut(out_id).unwrap().toggle_collapsed();
    app.sync_dock_layer_for_output(out_id);
    app.drain_wm_effects();
    assert!(app.wm.windows[&win_a].bounds.width < w_before_dock);
    let flow_dock = step_render_frame(&mut app, &mut clock);
    assert!(matches!(flow_dock, ControlFlow::WaitUntil(_)));
    let mid_dock = app
        .animator
        .visual_window(&app.wm.windows[&win_a])
        .bounds
        .width;
    assert!(mid_dock < w_before_dock && mid_dock > app.wm.windows[&win_a].bounds.width);
    tick_until_settled(&mut app, &mut clock, "sidebar toggle");
    assert_all_settled(&app, &[win_a, win_b], "sidebar toggle");

    // 5. OS window resize STILL snaps immediately via `snap_output` with ZERO animation lag!
    app.on_output_resized_for_test(out_id, (1200, 800), None);
    assert_all_settled(&app, &[win_a, win_b], "OS window resize immediate snap");
    clock += Duration::from_millis(16);
    let (flow_os, _) = app.tick_frame(clock);
    assert_eq!(
        flow_os,
        ControlFlow::Wait,
        "OS window resize must settle immediately with zero lingering animation ticks"
    );

    // 6. Smooth StageCamera panning IS preserved for workspace switches & strip scrolling!
    let (win_s3, _) = open_mock_terminal(
        &mut app,
        ws_id,
        "strip-3",
        Role::Own,
        SplitPlacement::Default,
        false,
    );
    app.wm.dispatch(WmAction::FocusWindow(win_a));
    app.wm.dispatch(WmAction::ToggleFullWidth);
    app.drain_wm_effects();
    let _ = app.wm.snap_views();
    app.animator.snap_all(&app.wm);
    app.sync_and_snap_camera(out_id);
    let (cam_before_strip, _) = app
        .screens
        .test_camera(out_id)
        .expect("camera before strip");
    app.wm.dispatch(WmAction::FocusWindow(win_s3));
    app.drain_wm_effects();
    let flow_strip = step_render_frame(&mut app, &mut clock);
    assert!(
        matches!(flow_strip, ControlFlow::WaitUntil(_)),
        "strip scroll camera pan must remain smoothly animated, got {flow_strip:?}"
    );
    let (cam_strip, target_strip) = app.screens.test_camera(out_id).expect("camera strip");
    assert!(
        (cam_strip.target.x - cam_before_strip.target.x).abs() > 1.0
            && (cam_strip.target.x - target_strip.target.x).abs() > 1.0,
        "strip scroll camera must ease smoothly horizontally"
    );
    app.sync_and_snap_camera(out_id);

    let ws2 = app
        .wm
        .create_workspace(out_id, "ws-2")
        .expect("second workspace");
    let (_win_ws2, _) = open_mock_terminal(
        &mut app,
        ws2,
        "ws2-pane",
        Role::Own,
        SplitPlacement::Default,
        false,
    );
    let (cam_before_ws, _) = app.screens.test_camera(out_id).expect("camera before ws");
    app.wm.dispatch(WmAction::SwitchWorkspace(ws2));
    app.drain_wm_effects();
    let flow_ws = step_render_frame(&mut app, &mut clock);
    assert!(
        matches!(flow_ws, ControlFlow::WaitUntil(_)),
        "workspace switch camera pan must remain smoothly animated, got {flow_ws:?}"
    );
    let (cam_ws, target_ws) = app.screens.test_camera(out_id).expect("camera");
    assert!(
        (cam_ws.target.y - cam_before_ws.target.y).abs() > 1.0
            && (cam_ws.target.y - target_ws.target.y).abs() > 1.0,
        "workspace switch camera must ease smoothly toward ws-2: before={} mid={} target={}",
        cam_before_ws.target.y,
        cam_ws.target.y,
        target_ws.target.y
    );

    // 6. Overview & 3D Perspective camera & pose transitions remain smoothly animated!
    app.wm.dispatch(WmAction::SwitchWorkspace(ws_id));
    app.drain_wm_effects();
    app.sync_and_snap_camera(out_id);
    app.wm.dispatch(WmAction::ToggleOverview);
    app.drain_wm_effects();
    let flow_ov = step_render_frame(&mut app, &mut clock);
    assert!(
        matches!(flow_ov, ControlFlow::WaitUntil(_)),
        "Overview camera zoom must animate smoothly"
    );
    let (cam_ov, target_ov) = app.screens.test_camera(out_id).expect("camera overview");
    assert!((cam_ov.zoom - target_ov.zoom).abs() > 0.01);
    app.wm.dispatch(WmAction::ToggleOverview);
    app.drain_wm_effects();
    app.sync_and_snap_camera(out_id);

    app.wm
        .dispatch(WmAction::SetProjection(CameraProjection::Perspective));
    app.drain_wm_effects();
    app.animator.snap_all(&app.wm);
    app.wm.dispatch(WmAction::FocusWindow(win_a));
    app.wm
        .dispatch(WmAction::CycleWidthPreset { forward: true });
    app.drain_wm_effects();
    let flow_3d = step_render_frame(&mut app, &mut clock);
    assert!(
        matches!(flow_3d, ControlFlow::WaitUntil(_)),
        "3D Perspective pose/bounds transition must keep easing smoothly"
    );
    assert_ne!(
        app.animator.visual_window(&app.wm.windows[&win_a]).bounds,
        app.wm.windows[&win_a].bounds
    );
}

#[test]
fn instant_font_zoom_and_key_repeat_update_cell_size_and_send_resize_immediately() {
    let dir = private_dir("instant-zoom-repeat");
    let (mut app, out_id, ws_id) = setup_stage_with_output(&dir.0, (1280.0, 800.0), false);
    let (win, sid) = open_mock_terminal(
        &mut app,
        ws_id,
        "z-term",
        Role::Own,
        SplitPlacement::Default,
        true,
    );
    assert_eq!(app.providers[&sid].cell_size(), Some(DEFAULT_CELL_SIZE));
    app.screens.clear_redraw(out_id);

    // Holding Super + = (1 initial press + 4 rapid repeats) updates cell_size and sends RESIZE
    // IMMEDIATELY on EVERY step with zero debounce timer and zero WaitUntil deadline!
    let expected_pxs = [22.0_f32, 24.0, 26.0, 28.0, 30.0];
    let mut expected_resizes = Vec::new();
    for (idx, &want_px) in expected_pxs.iter().enumerate() {
        let res = app
            .apply_content_zoom_to_surface(win, sid, ZoomAction::In { repeat: idx > 0 }, false)
            .expect("zoom step");
        let want_cell = derive_terminal_cell_size(want_px, DEFAULT_FONT_ASPECT);
        assert_eq!(res.font_px, want_px);
        assert_eq!(res.cell_size, Some(want_cell));
        assert_eq!(
            app.providers[&sid].cell_size(),
            Some(want_cell),
            "cell_size must update IMMEDIATELY on zoom step {idx} ({want_px}px) with zero hold"
        );
        expected_resizes.push((res.cols.unwrap(), res.rows.unwrap(), None));
    }
    assert!(
        app.screens.needs_redraw(out_id),
        "immediate font zoom must schedule redraw on Frame 0"
    );
    let sent = match app.providers.get_mut(&sid).unwrap() {
        HostProvider::Terminal(t) => t.take_mock_resizes_for_test(),
        _ => panic!(),
    };
    assert_eq!(
        sent, expected_resizes,
        "every rapid/repeated Super+= step must send an immediate PTY resize (0 debounce)"
    );

    let (flow, _) = app.tick_frame(Instant::now());
    assert_eq!(
        flow,
        ControlFlow::Wait,
        "font zoom must leave zero debounce or atomic-swap WaitUntil timers"
    );

    // Waiting backend also updates cell_size immediately.
    let mut waiting_term = TerminalProvider::waiting(
        SurfaceId(777),
        app.terms.local.clone(),
        "wait-zoom".into(),
        None,
        "waiting",
        DEFAULT_CELL_SIZE,
    );
    let _ = waiting_term.set_font_size_override(Some(24.0));
    assert_eq!(waiting_term.cell_size(), (11.0, 24.0));
}

#[test]
fn sticky_font_size_override_auto_clears_on_return_to_default_for_terminal_viewer_and_guide() {
    let dir = private_dir("sticky-override-clear");
    let (mut app, _out_id, ws_id) = setup_stage_with_output(&dir.0, (1280.0, 800.0), false);
    app.booted = true;
    let (win_a, sid_a) = open_mock_terminal(
        &mut app,
        ws_id,
        "term-a",
        Role::Own,
        SplitPlacement::Default,
        true,
    );
    let (win_b, sid_b) = open_mock_terminal(
        &mut app,
        ws_id,
        "term-b",
        Role::Own,
        SplitPlacement::Vertical,
        false,
    );
    app.wm.dispatch(WmAction::FocusWindow(win_a));
    app.drain_wm_effects();
    let key_a = term_zoom_key(&app.terms.local, "term-a");
    let key_b = term_zoom_key(&app.terms.local, "term-b");

    // 1. Terminal A: step +2px (20 -> 22) -> pinned override; step -2px (22 -> 20) -> back to
    //    default MUST clear font_size_override to None AND remove `pane_font_sizes[key_a]`!
    let up_a = app
        .dispatch_content_zoom(ZoomAction::In { repeat: false })
        .expect("term-a +");
    assert_eq!(up_a.override_font_px, Some(22.0));
    assert_eq!(app.pane_font_sizes.get(&key_a), Some(&22.0));

    let back_a = app
        .dispatch_content_zoom(ZoomAction::Out { repeat: false })
        .expect("term-a -");
    assert_eq!(back_a.font_px, 20.0);
    assert_eq!(
        back_a.override_font_px, None,
        "stepping terminal back to global default must clear override to None"
    );
    assert!(
        !app.pane_font_sizes.contains_key(&key_a),
        "returning terminal to default must remove its pane_font_sizes entry"
    );

    // Terminal B: step to non-default 26px -> stays pinned!
    let pin_b = app
        .apply_content_zoom_to_surface(win_b, sid_b, ZoomAction::Set(26.0), false)
        .expect("term-b 26px");
    assert_eq!(pin_b.override_font_px, Some(26.0));
    assert_eq!(app.pane_font_sizes.get(&key_b), Some(&26.0));

    // Changing Settings terminal.cell_height (20 -> 24) MUST resize term-a (returned to default)
    // while keeping term-b pinned at 26px!
    let mut next_cfg = app.live_config.clone();
    next_cfg.terminal.cell_height = 24.0;
    app.apply_live_config_inner(next_cfg, false, false)
        .expect("settings cell_height = 24");
    assert_eq!(
        app.providers[&sid_a].font_px(),
        Some(24.0),
        "term-a returned to default must follow Settings terminal.cell_height"
    );
    assert_eq!(
        app.providers[&sid_b].font_px(),
        Some(26.0),
        "term-b pinned to non-default 26px must stay 26px across Settings change"
    );

    // 2. FileViewer: step + then - back to default clears override & removes pane_font_sizes,
    //    so Settings viewer.text_scale subsequently scales it (including fractional scale 1.4x!).
    app.viewer.open_loaded(
        LoadedViewerFile {
            path: PathBuf::from("/tmp/notes.md"),
            title: "notes.md".into(),
            subtitle: "/tmp/notes.md".into(),
            mode: DocumentMode::Markdown,
            text: "# Title\n\nBody.\n".into(),
        },
        LinkOrigin::Local,
        None,
        false,
    );
    let v_up = app
        .dispatch_content_zoom(ZoomAction::In { repeat: false })
        .expect("viewer +");
    assert_eq!(v_up.override_font_px, Some(15.0));
    assert_eq!(app.pane_font_sizes.get(VIEWER_ZOOM_KEY), Some(&15.0));

    let v_back = app
        .dispatch_content_zoom(ZoomAction::Out { repeat: false })
        .expect("viewer -");
    assert_eq!(v_back.override_font_px, None);
    assert!(!app.pane_font_sizes.contains_key(VIEWER_ZOOM_KEY));

    let mut scale_cfg = app.live_config.clone();
    scale_cfg.viewer.text_scale = 1.4; // 13 * 1.4 = 18.2 (fractional default!)
    app.apply_live_config_inner(scale_cfg, false, false)
        .expect("viewer.text_scale = 1.4");
    let theme_px = app.live_config.theme.font_px;
    assert!(
        (app.viewer.effective_font_px(theme_px) - 18.2).abs() < 0.05,
        "viewer returned to default must follow viewer.text_scale=1.4"
    );
    // Even with fractional default 18.2px, stepping +2 (20px) then -2 (18px) clears back to None!
    let _ = app.dispatch_content_zoom(ZoomAction::In { repeat: false });
    assert_eq!(app.viewer.font_px_override(), Some(20.0));
    let _ = app.dispatch_content_zoom(ZoomAction::Out { repeat: false });
    assert_eq!(app.viewer.font_px_override(), None);
    assert!(!app.pane_font_sizes.contains_key(VIEWER_ZOOM_KEY));

    // Stepping viewer to non-default 22px stays pinned across viewer.text_scale change.
    let _ = app.dispatch_content_zoom(ZoomAction::Set(22.0));
    assert_eq!(app.viewer.font_px_override(), Some(22.0));
    let mut scale_cfg2 = app.live_config.clone();
    scale_cfg2.viewer.text_scale = 1.2;
    app.apply_live_config_inner(scale_cfg2, false, false)
        .expect("viewer.text_scale = 1.2");
    assert_eq!(app.viewer.effective_font_px(theme_px), 22.0);
    app.viewer.close();

    // 3. Guide: step + then - back to default clears override & removes pane_font_sizes,
    //    while non-default stays pinned across Settings viewer.text_scale changes!
    app.guide.open();
    let g_up = app
        .dispatch_content_zoom(ZoomAction::In { repeat: false })
        .expect("guide +");
    assert!(g_up.override_font_px.is_some());
    assert!(app.pane_font_sizes.contains_key(GUIDE_ZOOM_KEY));
    let g_back = app
        .dispatch_content_zoom(ZoomAction::Out { repeat: false })
        .expect("guide -");
    assert_eq!(g_back.override_font_px, None);
    assert!(!app.pane_font_sizes.contains_key(GUIDE_ZOOM_KEY));

    let mut scale_cfg3 = app.live_config.clone();
    scale_cfg3.viewer.text_scale = 1.5; // 13 * 1.5 = 19.5
    app.apply_live_config_inner(scale_cfg3, false, false)
        .expect("viewer.text_scale = 1.5");
    assert!(
        (app.guide.effective_font_px(theme_px) - 19.5).abs() < 0.05,
        "guide returned to default must follow viewer.text_scale=1.5"
    );
    let _ = app.dispatch_content_zoom(ZoomAction::Set(24.0));
    let mut scale_cfg4 = app.live_config.clone();
    scale_cfg4.viewer.text_scale = 1.0;
    app.apply_live_config_inner(scale_cfg4, false, false)
        .expect("viewer.text_scale = 1.0");
    assert_eq!(
        app.guide.effective_font_px(theme_px),
        24.0,
        "guide pinned to non-default 24px must stay pinned"
    );
    app.guide.close();

    // 4. `restore_pane_font_sizes` (`app/boot.rs`): persisted entries matching current defaults
    //    are treated as None cleanly, while non-default entries remain pinned.
    let mut persisted = BTreeMap::new();
    persisted.insert(key_a.clone(), 24.0); // matches current terminal.cell_height = 24.0
    persisted.insert(key_b.clone(), 28.0); // non-default
    persisted.insert(VIEWER_ZOOM_KEY.to_owned(), 13.0); // matches current viewer default 13.0
    persisted.insert(GUIDE_ZOOM_KEY.to_owned(), 19.0); // non-default
    app.restore_pane_font_sizes(&persisted);
    assert!(
        !app.pane_font_sizes.contains_key(&key_a),
        "restore_pane_font_sizes must drop default terminal entry"
    );
    assert_eq!(app.pane_font_sizes.get(&key_b), Some(&28.0));
    assert!(!app.pane_font_sizes.contains_key(VIEWER_ZOOM_KEY));
    assert_eq!(app.pane_font_sizes.get(GUIDE_ZOOM_KEY), Some(&19.0));
    assert_eq!(app.providers[&sid_a].font_px_override(), None);
    assert_eq!(app.providers[&sid_b].font_px_override(), Some(28.0));
    assert_eq!(app.viewer.font_px_override(), None);
    assert_eq!(app.guide.font_px_override(), Some(19.0));
}

#[test]
fn focused_attach_terminal_font_zoom_uses_explicit_focus_while_unfocused_settings_stays_passive() {
    let dir = private_dir("attach-font-focus");
    let (mut app, _out_id, ws_id) = setup_stage_with_output(&dir.0, (1400.0, 900.0), false);
    let (win_foc, sid_foc) = open_mock_terminal(
        &mut app,
        ws_id,
        "att-focused",
        Role::Attach,
        SplitPlacement::Default,
        true,
    );
    let (_win_unfoc, sid_unfoc) = open_mock_terminal(
        &mut app,
        ws_id,
        "att-unfocused",
        Role::Attach,
        SplitPlacement::Vertical,
        false,
    );
    // Mark both as foreign non-isolated attached terminals (e.g. agents/* or shared session).
    for sid in [sid_foc, sid_unfoc] {
        if let HostProvider::Terminal(t) = app.providers.get_mut(&sid).unwrap() {
            t.set_home_namespace(false);
            t.set_isolated(false);
        }
    }
    app.wm.dispatch(WmAction::FocusWindow(win_foc));
    app.drain_wm_effects();
    for sid in [sid_foc, sid_unfoc] {
        if let HostProvider::Terminal(t) = app.providers.get_mut(&sid).unwrap() {
            let _ = t.take_mock_resizes_for_test();
        }
    }

    // 1. Focused Role::Attach `Super + =` sends TakeAndResize with ExplicitFocus (if_vacant=false)!
    let _ = app
        .dispatch_content_zoom(ZoomAction::In { repeat: false })
        .expect("focused attach zoom in");
    let foc_zoom = match app.providers.get_mut(&sid_foc).unwrap() {
        HostProvider::Terminal(t) => t.take_mock_resizes_for_test(),
        _ => panic!(),
    };
    assert_eq!(foc_zoom.len(), 1);
    assert_eq!(
        foc_zoom[0].2,
        Some(TakeOptions::default()),
        "focused Role::Attach Super+= must take ownership (if_vacant=false), got {foc_zoom:?}"
    );

    // Reset back to default so Settings edits apply to both terminals.
    let _ = app
        .dispatch_content_zoom(ZoomAction::Reset)
        .expect("focused attach reset");
    let foc_reset = match app.providers.get_mut(&sid_foc).unwrap() {
        HostProvider::Terminal(t) => t.take_mock_resizes_for_test(),
        _ => panic!(),
    };
    assert_eq!(foc_reset.len(), 1);
    assert_eq!(foc_reset[0].2, Some(TakeOptions::default()));

    // 2. Settings `terminal.cell_height` change:
    //    - Focused Role::Attach sends ExplicitFocus (`if_vacant: false`)!
    //    - Unfocused Role::Attach stays PassiveConfigure (`if_vacant: true`)!
    let mut cfg1 = app.live_config.clone();
    cfg1.terminal.cell_height = 24.0;
    app.apply_live_config_inner(cfg1, false, false)
        .expect("settings cell_height = 24");
    let foc_cfg = match app.providers.get_mut(&sid_foc).unwrap() {
        HostProvider::Terminal(t) => t.take_mock_resizes_for_test(),
        _ => panic!(),
    };
    let unfoc_cfg = match app.providers.get_mut(&sid_unfoc).unwrap() {
        HostProvider::Terminal(t) => t.take_mock_resizes_for_test(),
        _ => panic!(),
    };
    assert_eq!(foc_cfg.len(), 1, "focused attach must send 1 resize");
    assert_eq!(
        foc_cfg[0].2,
        Some(TakeOptions::default()),
        "focused Role::Attach updated by Settings must use ExplicitFocus (if_vacant=false)"
    );
    assert_eq!(unfoc_cfg.len(), 1, "unfocused attach must send 1 resize");
    assert!(
        unfoc_cfg[0]
            .2
            .as_ref()
            .is_some_and(|o| o.if_vacant && !o.transient),
        "unfocused Role::Attach updated by Settings must stay PassiveConfigure (if_vacant=true)"
    );

    // 2b. Combined layout (`wm.gap`) + `terminal.cell_height` Settings patch sends EXACTLY 1
    //     resize on focused Role::Attach with ExplicitFocus (`if_vacant: false`)!
    let mut cfg_combo = app.live_config.clone();
    cfg_combo.wm.gap = 24.0;
    cfg_combo.terminal.cell_height = 26.0;
    app.apply_live_config_inner(cfg_combo, false, false)
        .expect("combined settings gap + cell_height");
    let foc_combo = match app.providers.get_mut(&sid_foc).unwrap() {
        HostProvider::Terminal(t) => t.take_mock_resizes_for_test(),
        _ => panic!(),
    };
    let unfoc_combo = match app.providers.get_mut(&sid_unfoc).unwrap() {
        HostProvider::Terminal(t) => t.take_mock_resizes_for_test(),
        _ => panic!(),
    };
    assert_eq!(
        foc_combo.len(),
        1,
        "combined layout+cell_height Settings edit must send 1 resize on focused attach, got {foc_combo:?}"
    );
    assert_eq!(
        foc_combo[0].2,
        Some(TakeOptions::default()),
        "combined layout+cell_height Settings edit on focused attach must use ExplicitFocus"
    );
    assert_eq!(unfoc_combo.len(), 1);
    assert!(unfoc_combo[0]
        .2
        .as_ref()
        .is_some_and(|o| o.if_vacant && !o.transient));

    // 3. Floating focused Role::Attach terminal zoom re-clamps bounds and sends 1 resize with
    //    ExplicitFocus (`if_vacant: false`)!
    app.wm.dispatch(WmAction::ToggleFloating);
    app.wm.dispatch(WmAction::ResizeFloating {
        window: win_foc,
        x: 120.0,
        y: 120.0,
        width: 450.0,
        height: 300.0,
    });
    app.drain_wm_effects();
    if let HostProvider::Terminal(t) = app.providers.get_mut(&sid_foc).unwrap() {
        let _ = t.take_mock_resizes_for_test();
    }
    let _ = app
        .dispatch_content_zoom(ZoomAction::Set(28.0))
        .expect("floating focused attach zoom 28px");
    let float_zoom = match app.providers.get_mut(&sid_foc).unwrap() {
        HostProvider::Terminal(t) => t.take_mock_resizes_for_test(),
        _ => panic!(),
    };
    assert_eq!(
        float_zoom.len(),
        1,
        "floating focused Role::Attach zoom must send 1 resize, got {float_zoom:?}"
    );
    assert_eq!(
        float_zoom[0].2,
        Some(TakeOptions::default()),
        "floating focused Role::Attach zoom must use ExplicitFocus (if_vacant=false)"
    );

    // 4. Isolated foreign Stage (`isolated == true && !home_namespace`) still stays vacant-only!
    if let HostProvider::Terminal(t) = app.providers.get_mut(&sid_foc).unwrap() {
        t.set_isolated(true);
    }
    let _ = app
        .dispatch_content_zoom(ZoomAction::Set(22.0))
        .expect("isolated foreign focused attach zoom");
    let iso_zoom = match app.providers.get_mut(&sid_foc).unwrap() {
        HostProvider::Terminal(t) => t.take_mock_resizes_for_test(),
        _ => panic!(),
    };
    assert_eq!(iso_zoom.len(), 1);
    assert!(
        iso_zoom[0]
            .2
            .as_ref()
            .is_some_and(|o| o.if_vacant && !o.transient),
        "isolated foreign terminal must stay vacant-only even on focused zoom"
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
    app.on_output_resized_for_test(out_id, (700, 600), None);

    // 1. WindowAnimator snapped immediately (zero rubber-banding).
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
/// `Super + =` (including key repeat!) updates `cell_size` immediately and sends `RESIZE` on EVERY
/// step with zero debounce timer; `MockTermd115` delivers resized `CELLS (FULL)` + follow-up TUI
/// redraw and Stage displays both live while IO `FRAME_ACK`s flow cleanly without GPU coupling.
#[test]
fn e2e_instant_live_font_zoom_updates_immediately_and_acks_frames_with_mock_termd() {
    let scratch = ShortScratch::new("e2e-zoom");
    let dir = private_dir("e2e-zoom");
    let wake = Arc::new(WakeSignal::default());
    let hub_opts = HubOptions {
        client_name: crate::TERMD_CLIENT_NAME.to_owned(),
        coalesce: CoalescePolicy {
            resize_redraw_quiet: Duration::ZERO,
            resize_redraw_max: Duration::ZERO,
            ..CoalescePolicy::default()
        },
        ..HubOptions::default()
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

    let pending = MockTermd115::start_owned(sock, &["z1"], (init_cols, init_rows));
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
    assert_eq!(app.present_output_for_test(out_id), Some(vec![win]));
    mock.expect_frame_ack_at_least(handle, 1);
    assert!(
        mock.try_next_resize().is_none(),
        "initial attach at matching slot size must send 0 resizes"
    );
    assert_eq!(app.providers[&sid].cell_size(), Some(DEFAULT_CELL_SIZE));

    // Confirm `Super + =` binds to `HostKeyCommand::ContentZoomIn`.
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

    // Press Super+= (20 -> 22) and immediately repeat (22 -> 24): BOTH update cell_size and emit
    // RESIZE immediately with ZERO debounce timer!
    let zoom1 = app
        .dispatch_content_zoom(ZoomAction::In { repeat: false })
        .expect("Super+= #1");
    let cell1 = derive_terminal_cell_size(22.0, DEFAULT_FONT_ASPECT);
    assert_eq!(app.providers[&sid].cell_size(), Some(cell1));
    let (z1_c, z1_r) = (zoom1.cols.unwrap(), zoom1.rows.unwrap());
    assert_eq!(mock.next_resize(), (handle, z1_c, z1_r));

    let zoom2 = app
        .dispatch_content_zoom(ZoomAction::In { repeat: true })
        .expect("Super+= #2 repeat");
    let cell2 = derive_terminal_cell_size(24.0, DEFAULT_FONT_ASPECT);
    assert_eq!(app.providers[&sid].cell_size(), Some(cell2));
    let (z2_c, z2_r) = (zoom2.cols.unwrap(), zoom2.rows.unwrap());
    assert_ne!((z2_c, z2_r), (z1_c, z1_r));
    assert_eq!(mock.next_resize(), (handle, z2_c, z2_r));

    // Daemon emits `EVENT state` + resized `CELLS (FULL)` at `(z2_c, z2_r)` -> displays immediately!
    mock.send_state_sized(handle, z2_c, z2_r, "own");
    mock.send_cells_sized_row0(handle, z2_c, z2_r, true, "zoomed-live");
    assert!(
        wake.wait_until(WAIT, || {
            clock += Duration::from_millis(1);
            let _ = app.tick_frame(clock);
            term_row0(&app, sid) == "zoomed-live"
        }),
        "timed out waiting for instant zoomed FULL screen"
    );
    {
        let scr = app.providers[&sid].as_provider().cell_screen().unwrap();
        assert_eq!((scr.cols, scr.rows), (z2_c, z2_r));
    }
    assert_eq!(app.present_output_for_test(out_id), Some(vec![win]));
    mock.expect_frame_ack_at_least(handle, 1);

    // Follow-up TUI redraw delta displays immediately on the next tick and acks its window slot.
    mock.send_cells_sized_row0(handle, z2_c, z2_r, false, "tui-sigwinch");
    assert!(
        wake.wait_until(WAIT, || {
            clock += Duration::from_millis(1);
            let _ = app.tick_frame(clock);
            term_row0(&app, sid) == "tui-sigwinch"
        }),
        "timed out waiting for follow-up TUI redraw"
    );
    assert_eq!(app.present_output_for_test(out_id), Some(vec![win]));
    mock.expect_frame_ack_at_least(handle, 1);
}

/// Combined end-to-end split-seam and floating drag test (`DragController` -> `WmState` ->
/// `StageApp` -> `TerminalProvider`, zero sleeps):
/// - Column-seam press emits `BeginResizeColumnSeam` setting `flags.resizing == true` on BOTH
///   left and right partner windows (leaving unrelated columns `false`).
/// - Every drag step crossing a cell boundary reflows ALL coupled partners immediately at t = 0 ms
///   with zero throttle timer and zero WindowAnimator rubber-band frames.
/// - Release (`EndResizeDrag`) and cancel (`cancel_window_drag` -> `wm.cancel_resize_drag`)
///   clear `flags.resizing` on all partners cleanly.
/// - Stack-seam (`BeginResizeStackSeam`) and floating-edge (`BeginResizeFloating`) drags follow
///   the exact same lifecycle.
#[test]
fn e2e_split_seam_and_floating_drags_wire_resizing_flag_reflow_partners_immediately_and_clear_on_release_and_cancel(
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
    app.drain_wm_effects();

    // Coupled left + right partners MUST have flags.resizing == true; unrelated w_other stays false!
    for w in [w_left, w_right_top, w_right_bot] {
        assert!(
            app.wm.windows[&w].flags.resizing,
            "partner {w:?} must have flags.resizing == true"
        );
    }
    assert!(
        !app.wm.windows[&w_other].flags.resizing,
        "unrelated column {w_other:?} must NOT be marked resizing"
    );

    // 8 column seam drag steps crossing 2 cols each -> sends 8 immediate PTY resizes on ALL 3
    // partners (zero throttle!), while unrelated w_other receives 0 resizes.
    for step in 1..=8u32 {
        let pt = v_mid + Vec2::new((step as f32) * 18.0, 0.0);
        let ev_m = app.drag.on_mouse_move(out_id, pt, vp, &cam, &app.wm);
        assert!(ev_m.consumed);
        for a in ev_m.actions {
            app.dispatch_wm_action(a);
        }
        app.drain_wm_effects();
    }
    for sid in [s_left, s_right_top, s_right_bot] {
        let HostProvider::Terminal(t) = app.providers.get_mut(&sid).unwrap() else {
            panic!()
        };
        let burst = t.take_mock_resizes_for_test();
        assert_eq!(
            burst.len(),
            8,
            "8 seam-drag steps crossing cell boundaries must send 8 immediate resizes on partner {sid:?}, got {burst:?}"
        );
        assert_eq!(
            burst.last().map(|(c, r, _)| (*c, *r)),
            Some(t.desired_cells())
        );
    }
    if let HostProvider::Terminal(t) = app.providers.get_mut(&s_other).unwrap() {
        assert!(
            t.take_mock_resizes_for_test().is_empty(),
            "unrelated column must receive 0 resizes during col 0-1 seam drag"
        );
    }

    // Release -> `EndResizeDrag` clears resizing on ALL 3 partners cleanly!
    let rel_pt = v_mid + Vec2::new(8.0 * 18.0, 0.0);
    let ev_rel = app
        .drag
        .on_mouse_release(out_id, rel_pt, vp, &cam, &app.wm, MouseButton::Left);
    assert!(ev_rel.consumed);
    assert_eq!(ev_rel.actions, vec![WmAction::EndResizeDrag]);
    for a in ev_rel.actions {
        app.dispatch_wm_action(a);
    }
    app.drain_wm_effects();
    assert!(!app.wm.has_active_resize_drag());
    for w in [w_left, w_right_top, w_right_bot] {
        assert!(!app.wm.windows[&w].flags.resizing);
    }

    // 2. Cancel path (`cancel_window_drag` -> `wm.cancel_resize_drag` + `drain_wm_effects`).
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
    app.drain_wm_effects();
    assert!(app.wm.windows[&w_left].flags.resizing);
    assert!(app.wm.windows[&w_right_top].flags.resizing);
    assert!(app.wm.windows[&w_right_bot].flags.resizing);

    for step in 1..=6u32 {
        let pt = v_mid2 - Vec2::new((step as f32) * 18.0, 0.0);
        let ev_m = app.drag.on_mouse_move(out_id, pt, vp, &cam, &app.wm);
        for a in ev_m.actions {
            app.dispatch_wm_action(a);
        }
        app.drain_wm_effects();
    }
    for sid in [s_left, s_right_top, s_right_bot] {
        let HostProvider::Terminal(t) = app.providers.get_mut(&sid).unwrap() else {
            panic!()
        };
        assert_eq!(t.take_mock_resizes_for_test().len(), 6);
    }

    assert!(app.cancel_window_drag());
    assert!(!app.drag.is_active());
    assert!(!app.wm.has_active_resize_drag());
    for w in [w_left, w_right_top, w_right_bot] {
        assert!(
            !app.wm.windows[&w].flags.resizing,
            "cancel_window_drag must leave zero partner windows stuck with resizing == true"
        );
    }

    // 3. Horizontal stack seam (`BeginResizeStackSeam`) reflows only the two stacked partners.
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
    app.drain_wm_effects();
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
        app.drain_wm_effects();
    }
    for sid in [s_right_top, s_right_bot] {
        let HostProvider::Terminal(t) = app.providers.get_mut(&sid).unwrap() else {
            panic!()
        };
        assert_eq!(t.take_mock_resizes_for_test().len(), 5);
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
    app.drain_wm_effects();
    assert!(!app.wm.windows[&w_right_top].flags.resizing);
    assert!(!app.wm.windows[&w_right_bot].flags.resizing);

    // 4. Floating edge drag (`BeginResizeFloating` -> instant per-step motion -> `EndResizeDrag`).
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
    app.drain_wm_effects();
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
        app.drain_wm_effects();
    }
    if let HostProvider::Terminal(t) = app.providers.get_mut(&s_other).unwrap() {
        assert_eq!(t.take_mock_resizes_for_test().len(), 6);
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
    app.drain_wm_effects();
    assert!(!app.wm.windows[&w_other].flags.resizing);
}

/// Combined end-to-end floating terminal titlebar snap + zoom re-clamp test (`StageApp` boot +
/// `apply_live_config_inner` + `wm.set_titlebar_height` + `wm.set_window_constraints`, zero sleeps).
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
    //    `wm.set_window_constraints` (zero stale `122px` clipping, 1 PTY resize)!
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
    assert_eq!(zoomed.floating_rect.unwrap().width, zoomed.bounds.width);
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
    if let HostProvider::Terminal(t) = app.providers.get_mut(&sf2).unwrap() {
        let _ = t.set_font_size_override(Some(20.0));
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
fn fullscreen_titlebar_hit_testing_matches_win_flags_immediately_on_toggle_and_floating_transition()
{
    let dir = private_dir("fs-hit-instant");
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

    let tbs: HashMap<WindowId, UiDrawList> = HashMap::new();
    let (cam, _) = app.screens.test_camera(out_id).expect("test camera");

    // 1. Enter fullscreen: titlebar disappears IMMEDIATELY on Frame 0 and top strip hits
    //    WindowSurface row 0 (no drag Grab)!
    app.wm.dispatch(WmAction::ToggleFullscreen);
    app.drain_wm_effects();
    let enter_prep = app.prepare_base_windows(out_id);
    assert!(
        enter_prep
            .iter()
            .find(|p| p.id == win_a)
            .unwrap()
            .fullscreen
    );
    let fs_rect = app.wm.windows[&win_a].local_rect;
    let top_strip = Vec2::new(fs_rect.x + 80.0, fs_rect.y + 10.0);
    let (fs_owner, _, fs_local) =
        crate::input::resolve_hit(out_id, top_strip, vp, &cam, &app.wm, &[], &[], 26.0);
    assert!(matches!(
        fs_owner,
        Some(crate::input::HoverOwner::WindowSurface(w, _)) if w == win_a
    ));
    assert!(fs_local.is_some_and(|p| (p.y - 10.0).abs() < 1.0));
    assert_eq!(
        app.drag
            .hover_cursor(out_id, top_strip, vp, &cam, &app.wm, &[], &tbs, 26.0),
        crate::drag::DragCursorHint::Default
    );

    // 2. Exit fullscreen: titlebar returns IMMEDIATELY on Frame 0 and top strip hits TitleBar!
    app.wm.dispatch(WmAction::ToggleFullscreen);
    app.drain_wm_effects();
    let exit_prep = app.prepare_base_windows(out_id);
    assert!(!exit_prep.iter().find(|p| p.id == win_a).unwrap().fullscreen);
    let tiled_rect = app.wm.windows[&win_a].local_rect;
    let tiled_top = Vec2::new(tiled_rect.x + 80.0, tiled_rect.y + 10.0);
    let (tiled_owner, _, _) =
        crate::input::resolve_hit(out_id, tiled_top, vp, &cam, &app.wm, &[], &[], 26.0);
    assert_eq!(
        tiled_owner,
        Some(crate::input::HoverOwner::WindowTitleBar(win_a))
    );
    assert_eq!(
        app.drag
            .hover_cursor(out_id, tiled_top, vp, &cam, &app.wm, &[], &tbs, 26.0),
        crate::drag::DragCursorHint::Grab
    );

    // 3. Fullscreen -> ToggleFloating immediately exposes floating titlebar & resize handles!
    app.wm.dispatch(WmAction::ToggleFullscreen);
    app.drain_wm_effects();
    app.wm.dispatch(WmAction::ToggleFloating);
    app.drain_wm_effects();
    let flt_prep = app.prepare_base_windows(out_id);
    assert!(!flt_prep.iter().find(|p| p.id == win_a).unwrap().fullscreen);
    let flt_rect = app.wm.floating_rect(win_a).expect("floating rect");
    let flt_top = Vec2::new(flt_rect.x + 120.0, flt_rect.y + 14.0);
    assert_eq!(
        app.drag
            .hover_cursor(out_id, flt_top, vp, &cam, &app.wm, &[], &tbs, 26.0),
        crate::drag::DragCursorHint::Grab
    );
    assert!(
        app.drag
            .begin_client_resize(out_id, win_a, 10, flt_top, &app.wm)
            .consumed
    );
    app.drag.cancel();
}

#[test]
fn multi_output_os_resize_snaps_only_resized_output_views_and_preserves_other_output_animations() {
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

    // Populate Output A & Output B with 3 panes each so scrolling creates view_offset != target.
    let (a1, _) = open_mock_terminal(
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

    // Start strip-scroll animations on BOTH Output B and Output A.
    app.wm.dispatch(WmAction::FocusWindow(b1));
    app.wm.dispatch(WmAction::ToggleFullWidth);
    app.wm.dispatch(WmAction::FocusWindow(b3));
    app.wm.dispatch(WmAction::FocusWindow(a1));
    app.wm.dispatch(WmAction::ToggleFullWidth);
    app.wm.dispatch(WmAction::FocusWindow(a3));
    app.drain_wm_effects();
    let b_view_before_resize = app.wm.workspaces[&ws_b].view_offset;
    assert_ne!(
        b_view_before_resize, app.wm.workspaces[&ws_b].target_view_offset,
        "Output B must have an active strip-scroll animation"
    );
    assert_ne!(
        app.wm.workspaces[&ws_a].view_offset, app.wm.workspaces[&ws_a].target_view_offset,
        "Output A must have an active strip-scroll animation"
    );

    // OS resize on Output A ONLY.
    app.on_output_resized_for_test(out_a, (900, 700), None);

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
}
