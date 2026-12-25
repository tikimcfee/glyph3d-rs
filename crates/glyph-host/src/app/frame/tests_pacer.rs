//! Unit tests for event-driven frame pacing, early-return redraw cleanup, pending terminal
//! latency clearing, and end-to-end `DisplayLink` cadence.

use std::time::{Duration, Instant};

use glyph_wm::{SplitPlacement, SurfaceId, WmAction};
use winit::event_loop::ControlFlow;

use super::tests_damage::{open_waiting_terminal_on, settle_and_clear_redraws, two_output_app};
use crate::app::StageApp;
use crate::providers::terminal::TerminalProvider;
use crate::providers::HostProvider;

#[test]
fn early_returns_clear_needs_redraw_and_keep_timer_slot_clean() {
    let dir = crate::app::control::tests::private_dir("defer-paced-anim");
    let (mut app, out_a, _ws_a1, out_b, _ws_b1) = two_output_app(&dir.0);
    let interval_60 = Duration::from_micros(16_667);
    app.screens.set_test_output_sync_mode(
        out_a,
        crate::screens::OutputSyncMode::TimerPaced,
        interval_60,
    );
    app.screens.set_test_output_sync_mode(
        out_b,
        crate::screens::OutputSyncMode::TimerPaced,
        interval_60,
    );
    let t0 = Instant::now();
    settle_and_clear_redraws(&mut app, out_a, out_b, t0);

    // Present Output A at t0 and mark a deferred event redraw on Output A due at `t0 + 16.667 ms`.
    assert!(app.present_output_at_for_test(out_a, t0).is_some());
    let due = t0 + interval_60;
    let _ = app
        .screens
        .mark_redraw_at(out_a, t0 + Duration::from_millis(1));
    assert!(app.screens.is_redraw_deferred(out_a));

    // 1. Output B receives a non-retrying acquire failure (`Validation`) while marked dirty
    //    -> must enter `acquire_held` and clear `needs_redraw(out_b)` while Output A keeps
    //    sleeping cleanly to `due`.
    app.screens.mark_redraw_unpaced(out_b);
    assert!(app.screens.needs_redraw(out_b));
    let rec = app
        .render_output_acquire_failure_for_test(out_b, wgpu::CurrentSurfaceTexture::Validation)
        .expect("renderable output runs forward pass");
    assert!(!rec.reconfigure && !rec.request_redraw);
    assert!(app.screens.is_acquire_held(out_b));
    assert!(!app.screens.needs_redraw(out_b));

    let (flow, _) = app.tick_frame(t0 + Duration::from_millis(2));
    assert_eq!(flow, ControlFlow::WaitUntil(due));

    // Recover Output B before exercising 0x0 and occlusion preflight clears.
    app.present_output_for_test(out_b);
    assert!(!app.screens.is_acquire_held(out_b));

    // 2. Output B becomes 0x0 while dirty -> preflight clears `needs_redraw(out_b)`.
    app.screens.mark_redraw_unpaced(out_b);
    app.screens.set_test_inner_size(out_b, (0, 0));
    if let Some(st) = app.screens.draw_state_mut(out_b) {
        st.needs_redraw = true;
    }
    assert_eq!(app.render_output_preflight(out_b), None);
    assert!(!app.screens.needs_redraw(out_b));

    let (flow, _) = app.tick_frame(t0 + Duration::from_millis(4));
    assert_eq!(flow, ControlFlow::WaitUntil(due));

    // 3. Output B is occluded while dirty -> preflight clears `needs_redraw(out_b)`.
    app.screens.set_test_inner_size(out_b, (1280, 800));
    app.screens.mark_redraw_unpaced(out_b);
    app.on_output_occluded(out_b, true);
    assert!(!app.screens.needs_redraw(out_b));

    let (flow, _) = app.tick_frame(t0 + Duration::from_millis(6));
    assert_eq!(flow, ControlFlow::WaitUntil(due));
}

#[test]
fn event_driven_frame_pacer_gates_releases_suspends_on_occlude_and_separates_outputs() {
    use crate::providers::terminal::DEFAULT_CELL_SIZE;
    use crate::screens::RedrawSchedule;
    use term_cells::Screen;
    use term_session::Role;

    let dir = crate::app::control::tests::private_dir("event-frame-pacer");
    let (mut app, out_a, ws_a1, out_b, ws_b1) = two_output_app(&dir.0);

    let interval_60 = Duration::from_micros(16_667);
    let interval_120 = Duration::from_micros(8_333);

    // Configure out_a as 60 Hz TimerPaced output and out_b as WaylandFrame first.
    app.screens.set_test_output_pacing(out_a, true, interval_60);
    app.screens
        .set_test_output_pacing(out_b, false, interval_60);

    // Mount a Mock terminal on out_a to verify visibility/suspend behavior across deferral & occlusion.
    let sid_a = app.alloc_surface_id();
    let mock_a = TerminalProvider::mock_for_stage_test(
        sid_a,
        app.terms.local.clone(),
        "pacer-mock-a".into(),
        Role::Own,
        80,
        24,
        DEFAULT_CELL_SIZE,
    );
    app.register_provider_window_split(
        HostProvider::Terminal(Box::new(mock_a)),
        Some(ws_a1),
        SplitPlacement::Default,
        true,
    )
    .expect("register mock terminal on out_a");

    // Mount a Mock terminal on out_b as well for multi-output refresh-rate testing.
    let sid_b = app.alloc_surface_id();
    let mock_b = TerminalProvider::mock_for_stage_test(
        sid_b,
        app.terms.local.clone(),
        "pacer-mock-b".into(),
        Role::Own,
        80,
        24,
        DEFAULT_CELL_SIZE,
    );
    app.register_provider_window_split(
        HostProvider::Terminal(Box::new(mock_b)),
        Some(ws_b1),
        SplitPlacement::Default,
        false,
    )
    .expect("register mock terminal on out_b");

    let take_sent_a = |app: &mut StageApp| match app.providers.get_mut(&sid_a) {
        Some(HostProvider::Terminal(t)) => t.take_mock_sent_for_test(),
        _ => panic!("missing mock terminal A"),
    };

    let t0 = Instant::now();
    settle_and_clear_redraws(&mut app, out_a, out_b, t0);
    let _ = take_sent_a(&mut app);

    // 1. Present out_a (acquire at t0) -> event mark at t0 + 5 ms is Gated(t0 + refresh),
    //    needs_redraw == true, redraw_requests unchanged, gated incremented, and
    //    tick_frame(t0 + 5 ms) returns WaitUntil(slot).
    assert!(app.present_output_at_for_test(out_a, t0).is_some());
    let expected_slot = t0 + interval_60;
    assert_eq!(app.screens.next_slot(out_a), Some(expected_slot));
    let req_a0 = app.screens.redraw_requests(out_a);
    let t5 = t0 + Duration::from_millis(5);
    assert_eq!(
        app.screens.mark_redraw_at(out_a, t5),
        RedrawSchedule::Gated(expected_slot)
    );
    assert!(app.screens.needs_redraw(out_a));
    assert!(app.screens.is_redraw_deferred(out_a));
    assert_eq!(app.screens.redraw_requests(out_a), req_a0);

    let (flow_t5, _) = app.tick_frame(t5);
    assert_eq!(
        flow_t5,
        ControlFlow::WaitUntil(expected_slot),
        "tick_frame while gated must return WaitUntil(slot)"
    );
    assert_eq!(app.screens.redraw_requests(out_a), req_a0);
    let frames_snap = app.metrics.sample_frames(false, false);
    assert_eq!(frames_snap.gated, 1, "gated counter must increment");

    // 2. tick_frame(slot): OS redraw_requests increments by 1 and deferred clears.
    let (flow_slot, _) = app.tick_frame(expected_slot);
    assert_eq!(flow_slot, ControlFlow::Wait);
    assert_eq!(
        app.screens.redraw_requests(out_a),
        req_a0 + 1,
        "reaching slot must release exactly one OS redraw"
    );
    assert!(app.screens.needs_redraw(out_a));
    assert!(!app.screens.is_redraw_deferred(out_a));

    // 3. Unpaced recovery mark bypasses the gate immediately.
    let t1 = expected_slot + Duration::from_millis(1);
    assert!(app.present_output_at_for_test(out_a, t1).is_some());
    let req_a1 = app.screens.redraw_requests(out_a);
    app.screens.mark_redraw_unpaced(out_a);
    assert_eq!(
        app.screens.redraw_requests(out_a),
        req_a1 + 1,
        "unpaced recovery mark must bypass the frame gate"
    );
    assert!(!app.screens.is_redraw_deferred(out_a));

    // 4 & 5. Mock terminal with news on a deferred output: redraw waits until `slot2`,
    //        and occluding while deferred yields `needs_redraw == false`, zero OS redraws,
    //        and dispatches `Visibility(false)` (`Op::Suspend`) once!
    let t2 = t1 + Duration::from_millis(40);
    assert!(app.present_output_at_for_test(out_a, t2).is_some());
    let slot2 = t2 + interval_60;
    let req_a2 = app.screens.redraw_requests(out_a);

    let mut scr_deferred = Screen::new(80, 24);
    scr_deferred.generation = 10;
    scr_deferred.row_mut(0)[0].content = u32::from('A');
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a) {
        t.push_mock_screen_for_test(scr_deferred);
    }
    let (flow_news, _) = app.tick_frame(t2 + Duration::from_millis(5));
    assert_eq!(flow_news, ControlFlow::WaitUntil(slot2));
    assert!(app.screens.needs_redraw(out_a));
    assert!(app.screens.is_redraw_deferred(out_a));
    assert_eq!(app.screens.redraw_requests(out_a), req_a2);

    // Release at slot2 and present.
    let _ = app.tick_frame(slot2);
    assert_eq!(app.screens.redraw_requests(out_a), req_a2 + 1);
    assert!(app.present_output_at_for_test(out_a, slot2).is_some());

    // Scenario 4: Occlude while deferred -> needs_redraw == false, 0 OS redraws, and
    // `Visibility(false)` dispatched cleanly (idempotently).
    let t3 = slot2 + Duration::from_millis(40);
    assert!(app.present_output_at_for_test(out_a, t3).is_some());
    let req_a3 = app.screens.redraw_requests(out_a);
    let _ = take_sent_a(&mut app);
    let mut scr_occ = Screen::new(80, 24);
    scr_occ.generation = 11;
    scr_occ.row_mut(0)[0].content = u32::from('B');
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a) {
        t.push_mock_screen_for_test(scr_occ);
    }
    let _ = app.tick_frame(t3 + Duration::from_millis(5));
    assert!(app.screens.needs_redraw(out_a) && app.screens.is_redraw_deferred(out_a));
    app.on_output_occluded(out_a, true);
    assert!(!app.screens.needs_redraw(out_a));
    assert!(!app.screens.is_redraw_deferred(out_a));
    let (flow_occ, _) = app.tick_frame(t3 + Duration::from_millis(30));
    assert_eq!(flow_occ, ControlFlow::Wait);
    assert_eq!(
        app.screens.redraw_requests(out_a),
        req_a3,
        "occluded deferred output must issue 0 OS redraws"
    );
    assert_eq!(
        take_sent_a(&mut app),
        vec![crate::providers::terminal::MockSent::Visibility(false)],
        "occluded deferred output must suspend terminal via Visibility(false) exactly once"
    );
    // Un-occlude for scenario 7 -> resumes via Visibility(true).
    app.on_output_occluded(out_a, false);
    assert_eq!(
        take_sent_a(&mut app),
        vec![crate::providers::terminal::MockSent::Visibility(true)],
        "un-occluding output must resume terminal via Visibility(true) exactly once"
    );
    app.screens.clear_redraw(out_a);

    // 6. Compositor-paced (WaylandFrame) output out_b: event mark at t4 + 5 ms is NOT gated.
    let t4 = t3 + Duration::from_millis(40);
    assert!(app.present_output_at_for_test(out_b, t4).is_some());
    let req_b0 = app.screens.redraw_requests(out_b);
    assert_eq!(
        app.screens
            .mark_redraw_at(out_b, t4 + Duration::from_millis(5)),
        RedrawSchedule::Request,
        "compositor-paced (WaylandFrame) output must NOT be gated"
    );
    assert_eq!(app.screens.redraw_requests(out_b), req_b0 + 1);
    app.screens.clear_redraw(out_b);

    // 7. Multi-output with different refresh intervals (out_a = 60 Hz, out_b = 120 Hz):
    //    each output gates at its own cached interval, and min_frame_interval() uses 120 Hz.
    app.screens.set_test_output_pacing(out_a, true, interval_60);
    app.screens
        .set_test_output_pacing(out_b, true, interval_120);
    assert_eq!(app.screens.min_frame_interval(), interval_120);

    let t5_multi = t4 + Duration::from_millis(30);
    assert!(app.present_output_at_for_test(out_a, t5_multi).is_some());
    assert!(app.present_output_at_for_test(out_b, t5_multi).is_some());
    let slot_a = t5_multi + interval_60;
    let slot_b = t5_multi + interval_120;
    assert!(slot_b < slot_a);

    let req_a_m = app.screens.redraw_requests(out_a);
    let req_b_m = app.screens.redraw_requests(out_b);
    assert_eq!(
        app.screens
            .mark_redraw_at(out_a, t5_multi + Duration::from_millis(5)),
        RedrawSchedule::Gated(slot_a)
    );
    assert_eq!(
        app.screens
            .mark_redraw_at(out_b, t5_multi + Duration::from_millis(5)),
        RedrawSchedule::Gated(slot_b)
    );

    // At t5_multi + 5 ms, WaitUntil picks the earliest slot (120 Hz out_b).
    let (flow_m0, _) = app.tick_frame(t5_multi + Duration::from_millis(5));
    assert_eq!(flow_m0, ControlFlow::WaitUntil(slot_b));
    assert_eq!(app.screens.redraw_requests(out_a), req_a_m);
    assert_eq!(app.screens.redraw_requests(out_b), req_b_m);

    // At slot_b (~8.3 ms), ONLY 120 Hz out_b releases; 60 Hz out_a stays gated until slot_a!
    let (flow_m1, _) = app.tick_frame(slot_b);
    assert_eq!(flow_m1, ControlFlow::WaitUntil(slot_a));
    assert_eq!(app.screens.redraw_requests(out_b), req_b_m + 1);
    assert_eq!(app.screens.redraw_requests(out_a), req_a_m);

    // At slot_a (~16.7 ms), 60 Hz out_a releases too!
    let (flow_m2, _) = app.tick_frame(slot_a);
    assert_eq!(flow_m2, ControlFlow::Wait);
    assert_eq!(app.screens.redraw_requests(out_a), req_a_m + 1);
    assert_eq!(app.screens.redraw_requests(out_b), req_b_m + 1);
}

#[test]
fn pending_terminal_latencies_clear_on_occlusion_zero_size_and_workspace_hide() {
    use crate::providers::terminal::DEFAULT_CELL_SIZE;
    use glyph_port::{Modifiers, SurfaceInput};
    use term_cells::Screen;
    use term_session::Role;

    let dir = crate::app::control::tests::private_dir("hide-clears-latencies");
    let (mut app, out_a, ws_a1, out_b, ws_b1) = two_output_app(&dir.0);
    let ws_a2 = app
        .wm
        .create_workspace(out_a, "ws-a2")
        .expect("second workspace on out_a");

    let interval_60 = Duration::from_micros(16_667);
    app.screens.set_test_output_pacing(out_a, true, interval_60);
    app.screens
        .set_test_output_pacing(out_b, false, interval_60);

    let sid_a = app.alloc_surface_id();
    let mock_a = TerminalProvider::mock_for_stage_test(
        sid_a,
        app.terms.local.clone(),
        "lat-mock-a".into(),
        Role::Own,
        80,
        24,
        DEFAULT_CELL_SIZE,
    );
    app.register_provider_window_split(
        HostProvider::Terminal(Box::new(mock_a)),
        Some(ws_a1),
        SplitPlacement::Default,
        true,
    )
    .expect("register mock terminal A");

    let sid_b = app.alloc_surface_id();
    let mock_b = TerminalProvider::mock_for_stage_test(
        sid_b,
        app.terms.local.clone(),
        "lat-mock-b".into(),
        Role::Own,
        80,
        24,
        DEFAULT_CELL_SIZE,
    );
    app.register_provider_window_split(
        HostProvider::Terminal(Box::new(mock_b)),
        Some(ws_b1),
        SplitPlacement::Default,
        false,
    )
    .expect("register mock terminal B");

    let mut next_gen = 100u64;
    let mut send_key_and_commit = |app: &mut StageApp, sid: SurfaceId, ch: char, now: Instant| {
        next_gen += 1;
        let key_input = SurfaceInput::Key {
            key: ch.to_string(),
            code: Some("KeyA".to_owned()),
            text: Some(ch.to_string()),
            pressed: true,
            repeat: false,
            mods: Modifiers::default(),
        };
        app.route_surface_events(vec![(sid, key_input)]);
        let mut scr = Screen::new(80, 24);
        scr.generation = next_gen;
        scr.row_mut(0)[0].content = u32::from(ch);
        if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid) {
            t.push_mock_screen_for_test(scr);
        }
        let _ = app.tick_frame(now);
    };

    let mut t = Instant::now();
    settle_and_clear_redraws(&mut app, out_a, out_b, t);

    // Positive control: commit on gated out_a that presents without hiding records 1 sample
    // for both `key_to_present` and `cells_to_present`.
    assert!(app.present_output_at_for_test(out_a, t).is_some());
    t += Duration::from_millis(5);
    send_key_and_commit(&mut app, sid_a, 'a', t);
    assert!(app.screens.is_redraw_deferred(out_a));
    t += Duration::from_millis(20);
    let _ = app.tick_frame(t);
    assert!(app.present_output_at_for_test(out_a, t).is_some());
    let snap0 = app.metrics.sample_frames(false, false);
    assert_eq!(snap0.key_to_present.sample_count, 1);
    assert_eq!(snap0.cells_to_present.sample_count, 1);

    // 1. Occlusion before present: gated commit on out_a + live commit on out_b.
    //    Occluding out_a clears out_a's latencies (0 recorded on reveal) while leaving out_b
    //    untouched (1 recorded on out_b present).
    t += Duration::from_millis(5);
    send_key_and_commit(&mut app, sid_a, 'b', t);
    send_key_and_commit(&mut app, sid_b, 'z', t);
    assert!(app.screens.is_redraw_deferred(out_a));
    app.on_output_occluded(out_a, true);
    app.on_output_occluded(out_a, false);
    t += Duration::from_millis(20);
    assert!(app.present_output_at_for_test(out_a, t).is_some());
    let snap1 = app.metrics.sample_frames(false, false);
    assert_eq!(
        snap1.key_to_present.sample_count, 1,
        "commit followed by occlusion before present must not record key_to_present on reveal"
    );
    assert_eq!(
        snap1.cells_to_present.sample_count, 1,
        "commit followed by occlusion before present must not record cells_to_present on reveal"
    );
    assert!(app.present_output_at_for_test(out_b, t).is_some());
    let snap1b = app.metrics.sample_frames(false, false);
    assert_eq!(
        snap1b.key_to_present.sample_count, 2,
        "occluding out_a must not clear unrelated out_b latencies"
    );
    assert_eq!(snap1b.cells_to_present.sample_count, 2);

    // 2. Resize to `0x0` before present: gated commit on out_a cleared on 0x0 resize so
    //    restoring non-zero size and presenting records 0 samples.
    t += Duration::from_millis(5);
    send_key_and_commit(&mut app, sid_a, 'c', t);
    assert!(app.screens.is_redraw_deferred(out_a));
    app.on_output_resized_for_test(out_a, (0, 0), None);
    app.on_output_resized_for_test(out_a, (1280, 800), None);
    t += Duration::from_millis(20);
    assert!(app.present_output_at_for_test(out_a, t).is_some());
    let snap2 = app.metrics.sample_frames(false, false);
    assert_eq!(
        snap2.key_to_present.sample_count, 2,
        "commit followed by 0x0 resize before present must not record key_to_present on restore"
    );
    assert_eq!(
        snap2.cells_to_present.sample_count, 2,
        "commit followed by 0x0 resize before present must not record cells_to_present on restore"
    );

    // 3. Workspace switch (hiding ws_a1) before present: switching ws_a1 -> ws_a2 clears
    //    ws_a1's terminal latencies so switching back and presenting records 0 samples.
    t += Duration::from_millis(5);
    send_key_and_commit(&mut app, sid_a, 'd', t);
    assert!(app.screens.is_redraw_deferred(out_a));
    app.wm.dispatch(WmAction::SwitchWorkspace(ws_a2));
    app.drain_wm_effects();
    app.wm.dispatch(WmAction::SwitchWorkspace(ws_a1));
    app.drain_wm_effects();
    t += Duration::from_millis(20);
    assert!(app.present_output_at_for_test(out_a, t).is_some());
    let snap3 = app.metrics.sample_frames(false, false);
    assert_eq!(
        snap3.key_to_present.sample_count, 2,
        "commit followed by workspace hide before present must not record key_to_present on reveal"
    );
    assert_eq!(
        snap3.cells_to_present.sample_count, 2,
        "commit followed by workspace hide before present must not record cells_to_present on reveal"
    );

    // 4. Fresh key + commit AFTER reveal records cleanly again.
    t += Duration::from_millis(5);
    send_key_and_commit(&mut app, sid_a, 'e', t);
    t += Duration::from_millis(20);
    let _ = app.tick_frame(t);
    assert!(app.present_output_at_for_test(out_a, t).is_some());
    let snap4 = app.metrics.sample_frames(false, false);
    assert_eq!(snap4.key_to_present.sample_count, 3);
    assert_eq!(snap4.cells_to_present.sample_count, 3);
}

#[test]
fn display_link_stage_app_end_to_end_frame0_burst_late_guard_idle_and_occlusion() {
    use crate::output_sync::{DisplayLinkState, OutputSyncMode};

    let dir = crate::app::control::tests::private_dir("display-link-e2e");
    let (mut app, out_a, ws_a1, out_b, _ws_b1) = two_output_app(&dir.0);
    let interval_60 = Duration::from_micros(16_667);
    app.screens
        .set_test_output_sync_mode(out_a, OutputSyncMode::DisplayLink, interval_60);
    app.screens
        .set_test_output_sync_mode(out_b, OutputSyncMode::DisplayLink, interval_60);

    let (_win_a, sid_a) = open_waiting_terminal_on(
        &mut app,
        ws_a1,
        "dl-term",
        "dl",
        SplitPlacement::Default,
        true,
    );
    let origin = Instant::now();
    app.screens.set_test_media_origin(origin);
    settle_and_clear_redraws(&mut app, out_a, out_b, origin);

    // 1. Idle -> Frame 0 immediate (0 ms wait), stays Idle, ControlFlow::Wait.
    let t_f0 = origin + Duration::from_secs(1);
    let req0 = app.screens.redraw_requests(out_a);
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a) {
        t.wait("key-1");
    }
    let (flow0, _) = app.tick_frame(t_f0);
    assert_eq!(flow0, ControlFlow::Wait);
    assert_eq!(app.screens.redraw_requests(out_a), req0 + 1);
    assert_eq!(
        app.screens.sync_state(out_a).unwrap().dl_state,
        DisplayLinkState::Idle
    );

    // Present Frame 0 late (0.8 ms before V_1 = 1.016667 s) at t = 1.015867 s.
    let t_present_late = origin + Duration::from_micros(1_015_867);
    assert!(app
        .present_output_at_for_test(out_a, t_present_late)
        .is_some());
    assert_eq!(
        app.screens.sync_state(out_a).unwrap().dl_state,
        DisplayLinkState::Idle
    );

    // 2. Burst commit #2 arrives 0.3 ms later -> unpauses DisplayLink (Active), coalesces
    //    without calling immediate OS redraw, and stays ControlFlow::Wait!
    let req1 = app.screens.redraw_requests(out_a);
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a) {
        t.wait("key-2");
    }
    let (flow1, _) = app.tick_frame(t_present_late + Duration::from_micros(300));
    assert_eq!(flow1, ControlFlow::Wait);
    assert_eq!(
        app.screens.redraw_requests(out_a),
        req1,
        "burst commit < refresh must coalesce into DisplayLink without immediate redraw"
    );
    let st1 = app.screens.sync_state(out_a).unwrap();
    assert_eq!(st1.dl_state, DisplayLinkState::Active);
    assert!(st1.dl_dirty);

    // 3. Hardware VSync D_1 at 1.016667 s (<= 1.015867 + 0.0015): 1.5 ms late-arrival guard
    //    skips drawing on D_1 while staying Active!
    let d1_time = origin + Duration::from_micros(1_016_667);
    assert!(
        !app.handle_output_vsync_at(out_a, 1.016_667, 1.0 / 60.0, d1_time),
        "late-arrival guard must skip drawing on D_1"
    );
    assert_eq!(app.screens.redraw_requests(out_a), req1);
    assert_eq!(
        app.screens.sync_state(out_a).unwrap().dl_state,
        DisplayLinkState::Active
    );

    // 4. Hardware VSync D_2 at 1.033333 s -> consumes dirty and draws Frame 1!
    let d2_time = origin + Duration::from_micros(1_033_333);
    assert!(
        app.handle_output_vsync_at(out_a, 1.033_333, 1.0 / 60.0, d2_time),
        "D_2 must draw coalesced burst frame"
    );
    assert_eq!(app.screens.redraw_requests(out_a), req1 + 1);
    assert!(app
        .present_output_at_for_test(out_a, d2_time + Duration::from_millis(2))
        .is_some());

    // 5. Next clean VSync D_3 at 1.050000 s (!dirty && !animating) -> pauses DisplayLink
    //    (Idle, 0 Hz) and clears last_present_t!
    let d3_time = origin + Duration::from_micros(1_050_000);
    assert!(!app.handle_output_vsync_at(out_a, 1.050_000, 1.0 / 60.0, d3_time));
    let st_idle = app.screens.sync_state(out_a).unwrap();
    assert_eq!(st_idle.dl_state, DisplayLinkState::Idle);
    assert_eq!(st_idle.dl_last_present_t, None);

    // 6. Enter Active again via burst, then occlude -> pauses DisplayLink immediately;
    //    un-occlude draws immediate unpaced Frame 0!
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a) {
        t.wait("pre-occ-1");
    }
    let _ = app.tick_frame(d3_time + Duration::from_millis(20));
    assert!(app
        .present_output_at_for_test(out_a, d3_time + Duration::from_millis(21))
        .is_some());
    if let Some(HostProvider::Terminal(t)) = app.providers.get_mut(&sid_a) {
        t.wait("pre-occ-2");
    }
    let _ = app.tick_frame(d3_time + Duration::from_millis(25));
    assert_eq!(
        app.screens.sync_state(out_a).unwrap().dl_state,
        DisplayLinkState::Active
    );
    app.on_output_occluded(out_a, true);
    let st_occ = app.screens.sync_state(out_a).unwrap();
    assert_eq!(st_occ.dl_state, DisplayLinkState::Idle);
    assert!(!st_occ.dl_dirty);
    assert_eq!(st_occ.dl_last_present_t, None);

    let req_before_unocc = app.screens.redraw_requests(out_a);
    app.on_output_occluded(out_a, false);
    assert_eq!(
        app.screens.redraw_requests(out_a),
        req_before_unocc + 1,
        "un-occlude must request an immediate unpaced Frame 0 without waiting on a paused link"
    );
}
