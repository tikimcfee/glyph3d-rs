//! Unit tests for `WaylandFrame`, `TimerPaced`, and mixed-rate `DisplayLink` render-time
//! animation stepping and shared dock scroll monotonicity.

use std::time::{Duration, Instant};

use glyph_wm::{SplitPlacement, WmAction};
use winit::event_loop::ControlFlow;

use super::tests_damage::{open_waiting_terminal_on, two_output_app};

#[test]
fn wayland_frame_animations_rearm_post_present_and_keep_control_flow_wait() {
    use crate::output_sync::OutputSyncMode;

    let dir = crate::app::control::tests::private_dir("wayland-frame-anim");
    let (mut app, out_a, ws_a1, out_b, ws_b1) = two_output_app(&dir.0);
    app.live_config.anim.enabled = true;
    app.animator.set_config(app.live_config.anim.clone());
    let interval_165 = Duration::from_nanos(6_060_606);
    app.screens
        .set_test_output_sync_mode(out_a, OutputSyncMode::WaylandFrame, interval_165);
    app.screens
        .set_test_output_sync_mode(out_b, OutputSyncMode::WaylandFrame, interval_165);

    let (win_a, _sid_a) = open_waiting_terminal_on(
        &mut app,
        ws_a1,
        "wl-anim-a",
        "a",
        SplitPlacement::Default,
        true,
    );
    let (_win_b, _sid_b) = open_waiting_terminal_on(
        &mut app,
        ws_a1,
        "wl-anim-b",
        "b",
        SplitPlacement::Vertical,
        false,
    );
    let (_win_c, _sid_c) = open_waiting_terminal_on(
        &mut app,
        ws_b1,
        "wl-anim-c",
        "c",
        SplitPlacement::Default,
        false,
    );
    app.drain_wm_effects();
    let _ = app.wm.snap_views();
    app.animator.snap_all(&app.wm);
    let mut now = Instant::now();
    let _ = app.tick_frame(now);
    assert!(app.present_output_at_for_test(out_a, now).is_some());
    assert!(app.present_output_at_for_test(out_b, now).is_some());
    now += Duration::from_millis(20);
    let _ = app.tick_frame(now);
    assert!(!app.screens.needs_redraw(out_a));
    assert!(
        !app.screens.needs_redraw(out_b),
        "out_b still dirty: view_anim={} win_anim={} cam={} cue={} prov={} dock={}",
        app.wm.has_pending_view_animation(out_b),
        app.animator.has_pending_for_output(&app.wm, out_b, None),
        app.screens.camera_needs_step(out_b),
        app.empty_cue_needs_step(out_b),
        app.output_has_animating_provider(out_b),
        app.dock.is_scroll_animating()
    );

    // Start a 2D Ortho fullscreen animation on WaylandFrame out_a (already focused).
    let tiled_w = app.wm.windows[&win_a].bounds.width;
    app.wm.dispatch(WmAction::ToggleFullscreen);
    app.drain_wm_effects();
    let target_w = app.wm.windows[&win_a].bounds.width;
    assert!(target_w > tiled_w + 10.0);

    now += Duration::from_millis(20);
    // Initial `ToggleFullscreen` emits a one-time WM relayout damage across outputs; present
    // `out_b` once so it is clean & idle while `out_a` runs its multi-frame 165 Hz ease.
    assert!(app.present_output_at_for_test(out_b, now).is_some());
    let req_b_0 = app.screens.redraw_requests(out_b);

    // tick_frame MUST return ControlFlow::Wait (zero WaitUntil anim timer on Wayland!).
    let (flow0, _) = app.tick_frame(now);
    assert_eq!(
        flow0,
        ControlFlow::Wait,
        "WaylandFrame must never arm a WaitUntil animation timer"
    );
    assert!(app.screens.needs_redraw(out_a));
    assert!(!app.screens.needs_redraw(out_b));
    assert_eq!(app.screens.redraw_requests(out_b), req_b_0);

    // Presenting while still animating immediately re-arms window.request_redraw() post-present
    // (held by winit until wl_callback.done), and subsequent tick_frame stays ControlFlow::Wait!
    let mut converged = false;
    for _ in 0..240 {
        let req_before = app.screens.redraw_requests(out_a);
        now += interval_165;
        assert!(app.present_output_at_for_test(out_a, now).is_some());
        let (flow, _) = app.tick_frame(now + Duration::from_micros(500));
        assert_eq!(
            flow,
            ControlFlow::Wait,
            "WaylandFrame must stay ControlFlow::Wait across every animation frame"
        );
        assert!(
            !app.screens.needs_redraw(out_b),
            "animating WaylandFrame out_a must never wake idle sibling out_b"
        );
        assert_eq!(app.screens.redraw_requests(out_b), req_b_0);
        if app.animator.visual_window(&app.wm.windows[&win_a]).bounds
            == app.wm.windows[&win_a].bounds
        {
            assert!(
                !app.screens.needs_redraw(out_a),
                "settled WaylandFrame animation must stop re-arming (true 0 Hz)"
            );
            assert_eq!(app.screens.redraw_requests(out_a), req_before);
            converged = true;
            break;
        }
        assert!(
            app.screens.needs_redraw(out_a),
            "in-flight WaylandFrame animation must re-arm request_redraw() post-present"
        );
        assert_eq!(app.screens.redraw_requests(out_a), req_before + 1);
    }
    assert!(converged, "WaylandFrame animation must converge cleanly");
}

#[test]
fn timer_paced_unifies_events_and_animations_drift_free_over_30_frames_and_snaps_on_vsync_block() {
    use crate::output_sync::OutputSyncMode;

    let dir = crate::app::control::tests::private_dir("timer-paced-drift-free");
    let (mut app, out_a, ws_a1, out_b, _ws_b1) = two_output_app(&dir.0);
    app.live_config.anim.enabled = true;
    app.animator.set_config(app.live_config.anim.clone());
    let refresh = Duration::from_micros(16_667);
    app.screens
        .set_test_output_sync_mode(out_a, OutputSyncMode::TimerPaced, refresh);
    app.screens
        .set_test_output_sync_mode(out_b, OutputSyncMode::TimerPaced, refresh);

    // Open 2 windows on out_a and start a smooth fullscreen spring so out_a animates for >30
    // frames at a gentle spring duration (`spring_duration = 1.2`).
    app.live_config.anim.spring_duration = 1.2;
    app.animator.set_config(app.live_config.anim.clone());
    let (win_a, _sid_a) =
        open_waiting_terminal_on(&mut app, ws_a1, "tp-a", "a", SplitPlacement::Default, true);
    let (_win_b, _sid_b) = open_waiting_terminal_on(
        &mut app,
        ws_a1,
        "tp-b",
        "b",
        SplitPlacement::Vertical,
        false,
    );
    app.drain_wm_effects();
    app.animator.snap_all(&app.wm);
    app.screens.clear_redraw(out_a);
    app.screens.clear_redraw(out_b);

    app.wm.dispatch(WmAction::FocusWindow(win_a));
    app.wm.dispatch(WmAction::ToggleFullscreen);
    app.drain_wm_effects();

    let t0 = Instant::now();
    let _ = app.tick_frame(t0);
    assert!(app
        .present_output_with_acquire_for_test(out_a, t0, Duration::from_micros(200))
        .is_some());
    let mut expected_slot = t0 + refresh;
    assert_eq!(app.screens.next_slot(out_a), Some(expected_slot));

    // 30 consecutive frames with realistic 0..2.5 ms OS timer wakeup jitter and fast acquire
    // (< 0.25 * refresh): unified slot MUST stay pinned to `t0 + k * refresh` (zero -1 ms drift!).
    for frame in 1..=30u32 {
        // Mid-interval tick before slot returns WaitUntil(expected_slot) and does NOT fire early.
        let mid = expected_slot - Duration::from_millis(5);
        let (flow_mid, _) = app.tick_frame(mid);
        assert_eq!(flow_mid, ControlFlow::WaitUntil(expected_slot));
        assert!(app.screens.is_redraw_deferred(out_a));

        let jitter = Duration::from_micros(u64::from((frame * 521) % 2_500));
        let wake_at = expected_slot + jitter;
        let (flow_due, _) = app.tick_frame(wake_at);
        assert_eq!(flow_due, ControlFlow::Wait);
        assert!(!app.screens.is_redraw_deferred(out_a));
        assert!(app
            .present_output_with_acquire_for_test(
                out_a,
                wake_at + Duration::from_micros(150),
                Duration::from_micros(150),
            )
            .is_some());
        expected_slot += refresh;
        assert_eq!(
            app.screens.next_slot(out_a),
            Some(expected_slot),
            "TimerPaced drifted on frame {frame}"
        );
    }
    assert_eq!(app.screens.next_slot(out_a), Some(t0 + refresh * 31));

    // Now simulate a VSync acquire block (`acquire_duration = 6 ms > 0.25 * 16.667 ms`):
    // next_slot MUST snap to `acquire_end + refresh`!
    let _ = app.tick_frame(expected_slot);
    let snap_end = expected_slot + Duration::from_millis(6);
    assert!(app
        .present_output_with_acquire_for_test(out_a, snap_end, Duration::from_millis(6))
        .is_some());
    assert_eq!(
        app.screens.next_slot(out_a),
        Some(snap_end + refresh),
        "acquire_ms > 0.25 * refresh must snap TimerPaced slot to acquire_end + refresh"
    );
}

#[test]
fn render_time_animation_stepping_uses_real_vsync_dt_and_never_double_steps_mixed_rate_outputs() {
    use crate::output_sync::OutputSyncMode;

    let dir = crate::app::control::tests::private_dir("render-time-anim-mixed-rate");
    let (mut app, out_fast, ws_fast, out_slow, ws_slow) = two_output_app(&dir.0);
    app.live_config.anim.enabled = true;
    app.animator.set_config(app.live_config.anim.clone());

    let interval_240 = Duration::from_nanos(4_166_667); // 240 Hz
    let interval_60 = Duration::from_micros(16_667); // 60 Hz
    app.screens
        .set_test_output_sync_mode(out_fast, OutputSyncMode::WaylandFrame, interval_240);
    app.screens
        .set_test_output_sync_mode(out_slow, OutputSyncMode::WaylandFrame, interval_60);
    app.screens.register_test_camera(out_fast, (1280.0, 800.0));
    app.screens.register_test_camera(out_slow, (1280.0, 800.0));
    app.sync_and_snap_camera(out_fast);
    app.sync_and_snap_camera(out_slow);

    let (win_fast, _) = open_waiting_terminal_on(
        &mut app,
        ws_fast,
        "fast-a",
        "fast-a",
        SplitPlacement::Default,
        true,
    );
    let (_win_fast2, _) = open_waiting_terminal_on(
        &mut app,
        ws_fast,
        "fast-b",
        "fast-b",
        SplitPlacement::Vertical,
        false,
    );
    let (_win_slow, _) = open_waiting_terminal_on(
        &mut app,
        ws_slow,
        "slow-a",
        "slow-a",
        SplitPlacement::Default,
        false,
    );
    app.drain_wm_effects();
    app.animator.snap_all(&app.wm);
    app.sync_and_snap_camera(out_fast);
    app.sync_and_snap_camera(out_slow);
    let t_settle = Instant::now();
    let _ = app.tick_frame(t_settle);
    app.screens.clear_redraw(out_fast);
    app.screens.clear_redraw(out_slow);

    // 1. Trigger animation ONLY on 240 Hz out_fast (fullscreen + overview camera zoom).
    let tiled_w = app.wm.windows[&win_fast].bounds.width;
    app.wm.dispatch(WmAction::FocusWindow(win_fast));
    app.wm.dispatch(WmAction::ToggleFullscreen);
    app.drain_wm_effects();
    let target_w = app.wm.windows[&win_fast].bounds.width;
    assert!(target_w > tiled_w + 10.0);

    let t0 = t_settle + Duration::from_millis(20);
    let req_slow_0 = app.screens.redraw_requests(out_slow);

    // `tick_frame` (AboutToWait) MUST NOT step animation poses prematurely (`dt ≈ 1 ms` bug!).
    let (flow0, _) = app.tick_frame(t0);
    assert_eq!(flow0, ControlFlow::Wait);
    assert_eq!(
        app.animator
            .visual_window(&app.wm.windows[&win_fast])
            .bounds
            .width,
        tiled_w,
        "AboutToWait tick_frame must NOT step animated poses before render_output"
    );
    assert_eq!(
        app.screens.redraw_requests(out_slow),
        req_slow_0,
        "animating 240 Hz out_fast must NEVER wake idle 60 Hz out_slow"
    );

    // Render Frame 0 at t0, then tick_frame 1 ms later (AboutToWait post-present tail):
    // pose advances on Frame 0 render, and stays IDENTICAL across AboutToWait at t0 + 1 ms!
    assert!(app.present_output_at_for_test(out_fast, t0).is_some());
    let w_after_f0 = app
        .animator
        .visual_window(&app.wm.windows[&win_fast])
        .bounds
        .width;
    assert!(w_after_f0 > tiled_w && w_after_f0 < target_w);
    let _ = app.tick_frame(t0 + Duration::from_millis(1));
    assert_eq!(
        app.animator
            .visual_window(&app.wm.windows[&win_fast])
            .bounds
            .width,
        w_after_f0,
        "AboutToWait at t0 + 1 ms must NOT advance pose by dt = 1 ms"
    );

    // Render Frame 1 at real 240 Hz VSync (t0 + 4.167 ms) -> advances by exact 4.167 ms dt!
    // Under closed-form springs, Frame 0 + Frame 1 (2 * dt_240) matches sampling `2 * dt_240`
    // directly with zero integrator drift.
    let t1 = t0 + interval_240;
    assert!(app.present_output_at_for_test(out_fast, t1).is_some());
    let w_after_f1 = app
        .animator
        .visual_window(&app.wm.windows[&win_fast])
        .bounds
        .width;
    let expected_w_f1 = glyph_motion::sample(
        app.live_config.anim.spring(),
        tiled_w,
        0.0,
        target_w,
        2.0 * interval_240.as_secs_f32(),
    )
    .x;
    assert!(
        (w_after_f1 - expected_w_f1).abs() < 1e-2,
        "Frame 1 must step with exact VSync dt ({interval_240:?}): got {w_after_f1}, expected {expected_w_f1}"
    );
    assert_eq!(
        app.screens.redraw_requests(out_slow),
        req_slow_0,
        "240 Hz render must never wake 60 Hz sibling output"
    );

    // Exit fullscreen on out_fast so its dock sidebar is visible again, and populate enough
    // windows on a background workspace so `OTHER WINDOWS` genuinely overflows the dock
    // viewport (keeping live `build_hud_layers` -> `sync_scroll_bounds` max_scroll > 0).
    app.wm.dispatch(WmAction::ToggleFullscreen);
    let ws_bg = app.wm.create_workspace(out_fast, "bg-scroll").unwrap();
    for i in 0..30u32 {
        let _ = open_waiting_terminal_on(
            &mut app,
            ws_bg,
            &format!("scroll-pad-{i}"),
            &format!("pad-{i}"),
            SplitPlacement::Default,
            false,
        );
    }
    app.drain_wm_effects();
    let _ = app.wm.snap_views();
    app.animator.snap_all(&app.wm);
    app.sync_and_snap_camera(out_fast);
    app.sync_and_snap_camera(out_slow);
    let t_prep_scroll = t1 + Duration::from_millis(25);
    assert!(app
        .present_output_at_for_test(out_fast, t_prep_scroll)
        .is_some());
    assert!(app
        .present_output_at_for_test(out_slow, t_prep_scroll)
        .is_some());
    let group_bounds = app.outputs[&out_fast].dock_scroll_bounds.hidden_terminals;
    assert!(
        group_bounds.content_height > group_bounds.viewport_height + 200.0,
        "dock GROUPS list must overflow viewport for real scroll test: {group_bounds:?}"
    );

    // 2. Shared dock scroll across 240 Hz out_fast AND 60 Hz out_slow:
    //    build an identical standalone reference DockController stepped once by total elapsed
    //    time (opening 4.167 ms + 4 * 4.167 ms = 20.833 ms) to prove ZERO double-stepping
    //    when out_fast renders 4 frames and out_slow renders at t = 16.667 ms!
    let t_scroll0 = t_prep_scroll + Duration::from_millis(50);
    app.dock.start_hidden_scroll_ease_for_test(
        group_bounds.content_height,
        group_bounds.viewport_height,
        4.0,
        t_scroll0,
    );
    assert!(app.dock.is_scroll_animating());

    let mut reference_dock = crate::dock::DockController::default();
    reference_dock.start_hidden_scroll_ease_for_test(
        group_bounds.content_height,
        group_bounds.viewport_height,
        4.0,
        t_scroll0,
    );

    // Frame 0 on out_fast at t_scroll0 (opening dt = interval_240), then simultaneous Frame 0
    // on out_slow at the EXACT same instant t_scroll0 -> monotonic guard gives global_dt = 0.0!
    assert!(app
        .present_output_at_for_test(out_fast, t_scroll0)
        .is_some());
    let _ = reference_dock.step_scroll(interval_240.as_secs_f32());
    let px_after_fast0 = app.dock.hidden_scroll_px();
    assert!(
        (px_after_fast0 - reference_dock.hidden_scroll_px()).abs() < 1e-4,
        "opening dock scroll frame must match reference: got {px_after_fast0}, ref {}",
        reference_dock.hidden_scroll_px()
    );
    assert!(app
        .present_output_at_for_test(out_slow, t_scroll0)
        .is_some());
    assert_eq!(
        app.dock.hidden_scroll_px(),
        px_after_fast0,
        "rendering out_slow at same timestamp must NOT double-step shared dock scroll"
    );

    // Advance 4 frames on 240 Hz out_fast (total +16.667 ms), then 1 frame on 60 Hz out_slow
    // at t_scroll0 + 16.667 ms: out_slow draws the exact monotonic pose with ZERO double-step!
    for k in 1..=4u32 {
        let tk = t_scroll0 + interval_240 * k;
        assert!(app.present_output_at_for_test(out_fast, tk).is_some());
        let _ = reference_dock.step_scroll(interval_240.as_secs_f32());
    }
    let px_before_slow = app.dock.hidden_scroll_px();
    let t_slow1 = t_scroll0 + interval_240 * 4;
    assert!(app.present_output_at_for_test(out_slow, t_slow1).is_some());
    assert_eq!(
        app.dock.hidden_scroll_px(),
        px_before_slow,
        "60 Hz out_slow render at t_slow1 must NOT double-step shared dock scroll"
    );
    assert!(
        (app.dock.hidden_scroll_px() - reference_dock.hidden_scroll_px()).abs() < 1e-3,
        "mixed-rate shared dock scroll must equal single-timeline monotonic ease: got {}, ref {}",
        app.dock.hidden_scroll_px(),
        reference_dock.hidden_scroll_px()
    );
}

#[test]
fn mixed_rate_display_link_dock_scroll_settle_notifies_slower_sibling_output() {
    use crate::output_sync::{DisplayLinkState, OutputSyncMode};

    let dir = crate::app::control::tests::private_dir("mixed-rate-dl-dock-settle");
    let (mut app, out_fast, ws_fast, out_slow, ws_slow) = two_output_app(&dir.0);
    app.live_config.anim.enabled = true;
    app.animator.set_config(app.live_config.anim.clone());

    let interval_120 = Duration::from_nanos(8_333_333); // 120 Hz
    let interval_60 = Duration::from_micros(16_667); // 60 Hz
    app.screens
        .set_test_output_sync_mode(out_fast, OutputSyncMode::DisplayLink, interval_120);
    app.screens
        .set_test_output_sync_mode(out_slow, OutputSyncMode::DisplayLink, interval_60);
    app.screens.register_test_camera(out_fast, (1280.0, 800.0));
    app.screens.register_test_camera(out_slow, (1280.0, 800.0));
    app.sync_and_snap_camera(out_fast);
    app.sync_and_snap_camera(out_slow);

    // Populate enough background windows so the shared dock GROUPS list overflows the
    // viewport on both outputs (preserving real `build_hud_layers` scroll bounds).
    let _ = open_waiting_terminal_on(
        &mut app,
        ws_fast,
        "dl-fast-a",
        "fast-a",
        SplitPlacement::Default,
        true,
    );
    let _ = open_waiting_terminal_on(
        &mut app,
        ws_slow,
        "dl-slow-a",
        "slow-a",
        SplitPlacement::Default,
        false,
    );
    let ws_bg = app.wm.create_workspace(out_fast, "bg-dl-scroll").unwrap();
    for i in 0..30u32 {
        let _ = open_waiting_terminal_on(
            &mut app,
            ws_bg,
            &format!("dl-pad-{i}"),
            &format!("pad-{i}"),
            SplitPlacement::Default,
            false,
        );
    }
    app.drain_wm_effects();
    let _ = app.wm.snap_views();
    app.animator.snap_all(&app.wm);
    app.sync_and_snap_camera(out_fast);
    app.sync_and_snap_camera(out_slow);

    let origin = Instant::now();
    app.screens.set_test_media_origin(origin);
    assert!(app.output_has_expanded_dock(out_fast));
    assert!(app.output_has_expanded_dock(out_slow));
    assert!(app.present_output_at_for_test(out_fast, origin).is_some());
    assert!(app.present_output_at_for_test(out_slow, origin).is_some());
    app.screens.clear_redraw(out_fast);
    app.screens.clear_redraw(out_slow);

    let group_bounds = app.outputs[&out_fast].dock_scroll_bounds.hidden_terminals;
    assert!(
        group_bounds.content_height > group_bounds.viewport_height + 200.0,
        "dock GROUPS list must overflow viewport: {group_bounds:?}"
    );

    // Start a shared dock scroll ease at t = 1.000 s. Both 120 Hz and 60 Hz outputs present
    // Frame 0 and transition DisplayLink Idle -> Active.
    let t0 = origin + Duration::from_secs(1);
    app.dock.start_hidden_scroll_ease_for_test(
        group_bounds.content_height,
        group_bounds.viewport_height,
        4.0,
        t0,
    );
    assert!(app.dock.is_scroll_animating());
    let _ = app.tick_frame(t0);
    assert!(app.present_output_at_for_test(out_fast, t0).is_some());
    assert!(app.present_output_at_for_test(out_slow, t0).is_some());
    assert_eq!(
        app.screens.sync_state(out_fast).unwrap().dl_state,
        DisplayLinkState::Active
    );
    assert_eq!(
        app.screens.sync_state(out_slow).unwrap().dl_state,
        DisplayLinkState::Active
    );

    // Drive 120 Hz VSyncs on out_fast (`t0 + k * 8.333 ms`) and offset 60 Hz VSyncs on
    // out_slow (`t0 + 4 ms + m * 16.667 ms`, strictly interleaved between 120 Hz ticks)
    // until out_fast snaps dock scroll to its final settled offset!
    let mut slow_last_drawn_px = app.dock.hidden_scroll_px();
    let mut next_fast = t0 + interval_120;
    let mut next_slow = t0 + Duration::from_millis(4) + interval_60;
    let mut settled_on_fast = false;
    let mut req_slow_at_settle = 0;

    for _ in 0..240 {
        if next_fast <= next_slow {
            let ts_fast = next_fast.duration_since(origin).as_secs_f64();
            assert!(
                app.handle_output_vsync_at(out_fast, ts_fast, 1.0 / 120.0, next_fast),
                "120 Hz out_fast must draw while dock scroll is animating"
            );
            let req_slow_before = app.screens.redraw_requests(out_slow);
            assert!(app
                .present_output_at_for_test(out_fast, next_fast + Duration::from_micros(500))
                .is_some());
            assert_eq!(
                app.screens.redraw_requests(out_slow),
                req_slow_before,
                "120 Hz dock step must coalesce onto Active 60 Hz DisplayLink with zero mid-interval redraw"
            );
            next_fast += interval_120;
            if !app.dock.is_scroll_animating() {
                settled_on_fast = true;
                req_slow_at_settle = req_slow_before;
                break;
            }
        } else {
            let ts_slow = next_slow.duration_since(origin).as_secs_f64();
            assert!(
                app.handle_output_vsync_at(out_slow, ts_slow, 1.0 / 60.0, next_slow),
                "60 Hz out_slow must draw while dock scroll is animating"
            );
            assert!(app
                .present_output_at_for_test(out_slow, next_slow + Duration::from_micros(500))
                .is_some());
            slow_last_drawn_px = app.dock.hidden_scroll_px();
            next_slow += interval_60;
        }
    }
    assert!(
        settled_on_fast,
        "dock scroll must settle on 120 Hz out_fast between 60 Hz ticks"
    );
    let final_scroll_px = app.dock.hidden_scroll_px();
    assert!(
        final_scroll_px > slow_last_drawn_px,
        "dock scroll must have moved past out_slow's last painted offset ({slow_last_drawn_px} -> {final_scroll_px})"
    );
    assert!(
        !app.output_has_pending_animation(out_slow, next_slow),
        "dock scroll is already settled before out_slow's next 60 Hz VSync"
    );
    let st_slow_before = app.screens.sync_state(out_slow).unwrap();
    assert_eq!(st_slow_before.dl_state, DisplayLinkState::Active);
    assert!(
        st_slow_before.dl_dirty,
        "120 Hz settle step must mark 60 Hz sibling dl_dirty so it paints the final settled dock offset"
    );
    assert_eq!(app.screens.redraw_requests(out_slow), req_slow_at_settle);

    // Next 60 Hz VSync on out_slow MUST consume dl_dirty and draw the final settled frame
    // instead of pausing Active -> Idle prematurely!
    let ts_slow_final = next_slow.duration_since(origin).as_secs_f64();
    assert!(
        app.handle_output_vsync_at(out_slow, ts_slow_final, 1.0 / 60.0, next_slow),
        "60 Hz out_slow must draw the final settled dock scroll frame on its next VSync"
    );
    assert_eq!(
        app.screens.redraw_requests(out_slow),
        req_slow_at_settle + 1
    );
    assert!(app
        .present_output_at_for_test(out_slow, next_slow + Duration::from_micros(500))
        .is_some());
    assert_eq!(app.dock.hidden_scroll_px(), final_scroll_px);

    // The following 60 Hz VSync (!dl_dirty && !output_animating) pauses out_slow cleanly (0 Hz).
    let next_slow_idle = next_slow + interval_60;
    let ts_slow_idle = next_slow_idle.duration_since(origin).as_secs_f64();
    assert!(
        !app.handle_output_vsync_at(out_slow, ts_slow_idle, 1.0 / 60.0, next_slow_idle),
        "subsequent clean 60 Hz VSync must pause DisplayLink back to Idle (0 Hz)"
    );
    assert_eq!(
        app.screens.sync_state(out_slow).unwrap().dl_state,
        DisplayLinkState::Idle
    );
}
