use std::time::{Duration, Instant};

use glam::Vec3;
use glyph_compose::StageCamera;
use glyph_wm::CameraProjection;

use super::*;

impl ScreenSet {
    /// Current camera convergence rate applied to all outputs (and future outputs).
    pub(crate) fn camera_lerp_rate(&self) -> f32 {
        self.camera_lerp_rate
    }

    /// Immediately snap every output's camera to its `target_camera`.
    pub(crate) fn snap_all_cameras(&mut self) {
        let ids = self.output_ids();
        for id in ids {
            self.snap_camera(id);
        }
    }
}

/// Exponentially interpolate `cur` toward `target` over `dt_secs` using [`CAMERA_LERP_RATE`];
/// returns `true` while moving.
pub(crate) fn smooth_step_camera(
    cur: &mut StageCamera,
    target: &StageCamera,
    dt_secs: f32,
) -> bool {
    smooth_step_camera_with_rate(cur, target, dt_secs, CAMERA_LERP_RATE)
}

#[test]
fn physical_to_logical_handles_hidpi_and_clamps_scale() {
    assert_eq!(physical_to_logical((3200, 2000), 2.0), (1600.0, 1000.0));
    assert_eq!(physical_to_logical((1600, 1000), 1.0), (1600.0, 1000.0));
    assert_eq!(physical_to_logical((100, 200), 0.0), (400.0, 800.0));
}

#[test]
fn pick_surface_format_prefers_shared_or_srgb() {
    let offered = [
        wgpu::TextureFormat::Bgra8Unorm,
        wgpu::TextureFormat::Bgra8UnormSrgb,
        wgpu::TextureFormat::Rgba8UnormSrgb,
    ];
    assert_eq!(
        pick_surface_format(&offered, None),
        wgpu::TextureFormat::Bgra8UnormSrgb
    );
    assert_eq!(
        pick_surface_format(&offered, Some(wgpu::TextureFormat::Rgba8UnormSrgb)),
        wgpu::TextureFormat::Rgba8UnormSrgb
    );
    assert_eq!(
        pick_surface_format(&offered, Some(wgpu::TextureFormat::Rgba16Float)),
        wgpu::TextureFormat::Bgra8UnormSrgb
    );
}

#[test]
fn smooth_step_camera_converges_and_settles() {
    let mut cur = default_camera_for_viewport((1600.0, 1000.0));
    let mut target = cur;
    target.projection = CameraProjection::Perspective;
    target.target.x += 500.0;
    target.yaw = 0.5;
    target.zoom = 0.55;

    let mut moved_any = false;
    for _ in 0..120 {
        if smooth_step_camera(&mut cur, &target, 1.0 / 60.0) {
            moved_any = true;
        }
    }
    assert!(moved_any);
    assert_eq!(cur.projection, CameraProjection::Perspective);
    assert!((cur.target.x - target.target.x).abs() < 0.01);
    assert!((cur.yaw - target.yaw).abs() < 0.01);
    assert!((cur.zoom - target.zoom).abs() < 0.01);

    // Once settled, further ticks report no movement so idle frames don't spin.
    assert!(!smooth_step_camera(&mut cur, &target, 1.0 / 60.0));
}

#[test]
fn snap_camera_eliminates_residual_lerp_immediately() {
    let mut cur = default_camera_for_viewport((1600.0, 1000.0));
    let mut target = cur;
    target.projection = CameraProjection::Perspective;
    target.target += Vec3::new(320.0, -140.0, -45.0);
    target.zoom = 0.55;
    target.yaw = 0.42;
    target.pitch = -0.35;
    target.distance = 1450.0;

    // Mid-lerp leaves residual delta.
    assert!(smooth_step_camera(&mut cur, &target, 1.0 / 60.0));
    assert_ne!(cur, target);

    // Snap eliminates every residual delta immediately; subsequent step returns false.
    assert!(snap_camera_to_target(&mut cur, &target));
    assert_eq!(cur, target);
    assert!(!snap_camera_to_target(&mut cur, &target));
    assert!(!smooth_step_camera(&mut cur, &target, 1.0 / 60.0));
}

#[test]
fn camera_lerp_rate_validation_and_speed_control() {
    let mut screens = ScreenSet::new();
    assert_eq!(screens.camera_lerp_rate(), CAMERA_LERP_RATE);
    for bad in [0.0, -1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert!(
            screens.set_camera_lerp_rate(bad).is_err(),
            "expected error for rate={bad}"
        );
    }
    assert_eq!(screens.camera_lerp_rate(), CAMERA_LERP_RATE);
    screens.set_camera_lerp_rate(28.0).expect("valid rate");
    assert_eq!(screens.camera_lerp_rate(), 28.0);
    screens.snap_all_cameras();

    let start = default_camera_for_viewport((1600.0, 1000.0));
    let mut target = start;
    target.target.x += 400.0;

    let mut slow = start;
    let mut fast = start;
    assert!(smooth_step_camera_with_rate(
        &mut slow,
        &target,
        1.0 / 60.0,
        6.0
    ));
    assert!(smooth_step_camera_with_rate(
        &mut fast,
        &target,
        1.0 / 60.0,
        28.0
    ));
    assert!(
        (target.target.x - fast.target.x).abs() < (target.target.x - slow.target.x).abs(),
        "higher lerp rate must advance closer to target in one frame"
    );
}

#[test]
fn smooth_step_camera_converges_without_zeno_stall_at_high_fps() {
    struct Scenario {
        label: &'static str,
        vp: (f32, f32),
        start_x: f32,
        target_x: f32,
        target_dist: f32,
    }
    let scenarios = [
        Scenario {
            label: "1080p",
            vp: (1920.0, 1080.0),
            start_x: 800.0,
            target_x: 960.0,
            target_dist: 1000.0,
        },
        Scenario {
            label: "1440p",
            vp: (2560.0, 1440.0),
            start_x: 1000.0,
            target_x: 1280.0,
            target_dist: 1200.0,
        },
        Scenario {
            label: "4K",
            vp: (3840.0, 2160.0),
            start_x: 1600.0,
            target_x: 1920.0,
            target_dist: 1450.0,
        },
        Scenario {
            label: "3D distance",
            vp: (2560.0, 1440.0),
            start_x: 1280.0,
            target_x: 1280.0,
            target_dist: 1450.0,
        },
        Scenario {
            label: "WS2 x=3840",
            vp: (2560.0, 1440.0),
            start_x: 1280.0,
            target_x: 3840.0,
            target_dist: 1450.0,
        },
    ];
    for &dt in &[0.000_295_f32, 1.0 / 240.0] {
        let max_steps = (2.0 / dt).ceil() as usize;
        for sc in &scenarios {
            let label = sc.label;
            let mut cur = default_camera_for_viewport(sc.vp);
            cur.target.x = sc.start_x;
            cur.distance = 900.0;
            let mut target = cur;
            target.target.x = sc.target_x;
            target.distance = sc.target_dist;
            target.zoom = 0.55;
            target.yaw = 0.35;

            let mut settled = false;
            for _ in 0..max_steps {
                if !smooth_step_camera_with_rate(&mut cur, &target, dt, CAMERA_LERP_RATE) {
                    settled = true;
                    break;
                }
            }
            assert!(
                settled,
                "camera Zeno-stalled on {label} at dt={dt}s: cur={cur:?} target={target:?}"
            );
            assert_eq!(
                cur, target,
                "{label} at dt={dt}s must land exactly on target"
            );
        }
    }
}

#[test]
fn frame_interval_from_millihertz_clamps_and_defaults_to_60hz() {
    assert_eq!(
        frame_interval_from_millihertz(None),
        DEFAULT_REFRESH_INTERVAL
    );
    assert_eq!(
        frame_interval_from_millihertz(Some(0)),
        DEFAULT_REFRESH_INTERVAL
    );
    assert_eq!(
        frame_interval_from_millihertz(Some(60_000)),
        Duration::from_nanos(16_666_666)
    );
    assert_eq!(
        frame_interval_from_millihertz(Some(240_000)),
        Duration::from_nanos(4_166_666)
    );
    // Out-of-range rates clamp to [30 Hz, 360 Hz].
    assert_eq!(
        frame_interval_from_millihertz(Some(10_000)),
        Duration::from_nanos(33_333_333)
    );
    assert_eq!(
        frame_interval_from_millihertz(Some(1_000_000)),
        Duration::from_nanos(2_777_777)
    );
}

#[test]
fn output_draw_state_frame_pacer_gates_releases_and_respects_unpaced_and_occlusion() {
    let t0 = Instant::now();
    let interval_60 = Duration::from_micros(16_667);
    let expected_slot = t0 + interval_60;

    let mut st =
        OutputDrawState::new_with_sync((1280, 800), interval_60, OutputSyncMode::TimerPaced);
    st.note_acquire_completed_at(t0, Duration::from_micros(200));
    let _ = st.note_presented_at(t0, 0.0, false);
    assert_eq!(st.sync.next_slot, Some(expected_slot));
    assert!(!st.needs_redraw);
    assert!(!st.sync.redraw_deferred);

    // Event mark at t0 + 5ms -> Gated(slot), needs_redraw=true, redraw_requests unchanged.
    let t5 = t0 + Duration::from_millis(5);
    assert_eq!(
        st.mark_redraw_at(t5, 0.005).0,
        RedrawSchedule::Gated(expected_slot)
    );
    assert!(st.needs_redraw);
    assert!(st.sync.redraw_deferred);
    assert_eq!(st.redraw_requests, 0);
    assert_eq!(st.sync.gated_redraws, 1);
    assert_eq!(st.deferred_redraw_deadline(), Some(expected_slot));
    assert!(!st.release_due_redraw_at(t5));

    // Release at slot -> requests OS redraw once and clears deferred deadline.
    assert!(st.release_due_redraw_at(expected_slot));
    assert_eq!(st.redraw_requests, 1);
    assert!(st.needs_redraw);
    assert!(!st.sync.redraw_deferred);
    assert_eq!(st.deferred_redraw_deadline(), None);
    assert!(!st.release_due_redraw_at(expected_slot));

    // Unpaced recovery mark bypasses the gate immediately.
    let t1 = expected_slot + Duration::from_millis(1);
    st.note_acquire_completed_at(t1, Duration::from_micros(200));
    let _ = st.note_presented_at(t1, 0.018, false);
    let slot1 = st.sync.next_slot.expect("next slot");
    assert_eq!(
        slot1,
        expected_slot + interval_60,
        "TimerPaced must advance drift-free from prev_slot + refresh"
    );
    assert!(st.mark_redraw_unpaced());
    assert_eq!(st.redraw_requests, 2);
    assert!(st.needs_redraw && !st.sync.redraw_deferred);
    assert_eq!(st.deferred_redraw_deadline(), None);
    assert!(t1 + Duration::from_millis(5) < slot1);

    // Event mark while an unpaced redraw is already in flight coalesces cleanly:
    // returns Skip without deferring or incrementing gated_redraws.
    let gated_before_coalesce = st.sync.gated_redraws;
    let req_before_coalesce = st.redraw_requests;
    assert_eq!(
        st.mark_redraw_at(t1 + Duration::from_millis(5), 0.023).0,
        RedrawSchedule::Skip
    );
    assert!(st.needs_redraw && !st.sync.redraw_deferred);
    assert_eq!(st.sync.gated_redraws, gated_before_coalesce);
    assert_eq!(st.redraw_requests, req_before_coalesce);
    assert_eq!(st.deferred_redraw_deadline(), None);

    // Occluding a deferred output clears needs_redraw, redraw_deferred, and next_slot.
    let t2 = slot1 + Duration::from_millis(2);
    st.note_acquire_completed_at(t2, Duration::from_micros(200));
    let _ = st.note_presented_at(t2, 0.036, false);
    assert!(matches!(
        st.mark_redraw_at(t2 + Duration::from_millis(5), 0.041).0,
        RedrawSchedule::Gated(_)
    ));
    let (occ_eff, _) = st.set_occluded(true);
    assert!(!occ_eff.request_redraw);
    assert!(!st.needs_redraw && !st.sync.redraw_deferred);
    assert_eq!(st.sync.next_slot, None);
    assert_eq!(st.deferred_redraw_deadline(), None);
    assert!(!st.release_due_redraw_at(t2 + Duration::from_secs(1)));

    // WaylandFrame output never gates event marks.
    let mut wl =
        OutputDrawState::new_with_sync((1280, 800), interval_60, OutputSyncMode::WaylandFrame);
    wl.note_acquire_completed_at(t0, Duration::from_micros(200));
    let _ = wl.note_presented_at(t0, 0.0, false);
    assert_eq!(wl.sync.next_slot, None);
    assert_eq!(wl.mark_redraw_at(t5, 0.005).0, RedrawSchedule::Request);
    assert_eq!(wl.redraw_requests, 1);
    assert_eq!(wl.sync.gated_redraws, 0);
}

#[test]
fn surface_config_uses_clamped_frame_latency_and_screen_set_tracks_updates() {
    for (input, expected) in [(0, 1), (1, 1), (2, 2), (3, 3), (4, 3), (99, 3)] {
        let cfg = build_surface_config(
            wgpu::TextureFormat::Bgra8UnormSrgb,
            1280,
            800,
            wgpu::CompositeAlphaMode::Opaque,
            input,
        );
        assert_eq!(cfg.present_mode, wgpu::PresentMode::Fifo);
        assert_eq!(
            cfg.desired_maximum_frame_latency, expected,
            "frame_latency={input} should clamp to {expected}"
        );
    }

    let mut screens = ScreenSet::new();
    assert_eq!(screens.frame_latency(), 2);
    assert!(!screens.set_frame_latency(None, 2));
    assert!(screens.set_frame_latency(None, 1));
    assert_eq!(screens.frame_latency(), 1);
    assert!(
        !screens.set_frame_latency(None, 0),
        "0 clamps to 1 (unchanged)"
    );
    assert!(screens.set_frame_latency(None, 5));
    assert_eq!(screens.frame_latency(), 3);
}

#[test]
fn surface_config_update_defers_non_renderable_outputs_and_clears_on_resize() {
    let t0 = Instant::now();
    let interval = Duration::from_micros(16_667);

    // 1. Renderable output with non-zero live & config sizes configures immediately.
    let mut live =
        OutputDrawState::new_with_sync((1280, 800), interval, OutputSyncMode::TimerPaced);
    live.note_acquire_completed_at(t0, Duration::from_micros(100));
    live.reconfigure_pending = true;
    assert!(live.apply_surface_config_update((1280, 800), (1280, 800), true));
    assert_eq!(live.sync.next_slot, None);
    assert!(!live.reconfigure_pending);

    // 2. Minimized (`0x0`) live window with stale non-zero `screen.config` MUST defer,
    //    sync `inner_size` to `(0, 0)`, clear `next_slot`, and latch `reconfigure_pending`.
    let mut minimized =
        OutputDrawState::new_with_sync((1280, 800), interval, OutputSyncMode::TimerPaced);
    minimized.note_acquire_completed_at(t0, Duration::from_micros(100));
    assert!(!minimized.apply_surface_config_update((0, 0), (1280, 800), true));
    assert_eq!(minimized.inner_size, (0, 0));
    assert_eq!(minimized.sync.next_slot, None);
    assert!(minimized.reconfigure_pending);

    // Another 0x0 resize keeps `reconfigure_pending` latched.
    let (eff_zero, _) = minimized.on_resized((0, 0), false, false);
    assert!(!eff_zero.request_redraw);
    assert!(minimized.reconfigure_pending);

    // Non-zero `ScreenSet::resize` (`already_reconfigured = true`) clears `reconfigure_pending`.
    let (eff_restore, _) = minimized.on_resized((1280, 800), false, true);
    assert!(eff_restore.request_redraw);
    assert!(!minimized.reconfigure_pending);

    // 3. Stale `0x0` config dimensions with non-zero live size also defer safely.
    let mut zero_cfg =
        OutputDrawState::new_with_sync((1280, 800), interval, OutputSyncMode::TimerPaced);
    zero_cfg.note_acquire_completed_at(t0, Duration::from_micros(100));
    assert!(!zero_cfg.apply_surface_config_update((1280, 800), (0, 0), true));
    assert_eq!(zero_cfg.sync.next_slot, None);
    assert!(zero_cfg.reconfigure_pending);

    // 4. Occluded output MUST NOT configure live; preserves `reconfigure_pending` through
    //    un-occlude until `begin_output_render` or `ScreenSet::resize` consumes it.
    let mut occ = OutputDrawState::new_with_sync((1280, 800), interval, OutputSyncMode::TimerPaced);
    occ.note_acquire_completed_at(t0, Duration::from_micros(100));
    let _ = occ.set_occluded(true);
    assert!(!occ.apply_surface_config_update((1280, 800), (1280, 800), true));
    assert_eq!(occ.sync.next_slot, None);
    assert!(occ.reconfigure_pending);
    let (eff_unocc, _) = occ.set_occluded(false);
    assert!(eff_unocc.request_redraw);
    assert!(
        occ.reconfigure_pending,
        "un-occluding must preserve reconfigure_pending for begin_output_render"
    );

    // 5. `acquire_hold = Some(AcquireHoldCause::Occluded)` MUST NOT configure live, and
    //    `reconfigure_pending` must survive `AcquireHoldCause::Occluded` recovery retries
    //    (both `request_acquire_recovery_retry` and `arm_os_redraw_recovery_retry` + mid-retry
    //    re-hold), while clearing on `on_resized(..., already_reconfigured = true)`.
    let mut held =
        OutputDrawState::new_with_sync((1280, 800), interval, OutputSyncMode::TimerPaced);
    held.note_acquire_completed_at(t0, Duration::from_micros(100));
    let _ = held.enter_acquire_hold(AcquireHoldCause::Occluded);
    assert!(!held.reconfigure_before_retry);
    assert!(!held.apply_surface_config_update((1280, 800), (1280, 800), true));
    assert_eq!(held.sync.next_slot, None);
    assert!(held.reconfigure_pending);

    // Recovery retry via un-occlude / input does NOT clear `reconfigure_pending`.
    let (retry_redraw, _) = held.request_acquire_recovery_retry("input", false);
    assert!(retry_redraw);
    assert!(!held.reconfigure_before_retry);
    assert!(
        held.reconfigure_pending,
        "AcquireHoldCause::Occluded recovery retry must preserve reconfigure_pending"
    );

    // Mid-retry occlusion re-enters `AcquireHoldCause::Occluded` preserving `reconfigure_pending`.
    let _ = held.set_occluded(true);
    assert_eq!(held.acquire_hold, Some(AcquireHoldCause::Occluded));
    assert!(held.reconfigure_pending);
    let _ = held.set_occluded(false);
    assert!(held.acquire_retry_once);
    assert!(held.reconfigure_pending);

    // OS-redraw recovery from `AcquireHoldCause::Occluded` also preserves `reconfigure_pending`.
    let _ = held.enter_acquire_hold(AcquireHoldCause::Occluded);
    assert!(held.arm_os_redraw_recovery_retry().is_some());
    assert!(!held.reconfigure_before_retry);
    assert!(held.reconfigure_pending);

    // Re-entering hold and resizing with `already_reconfigured = true` clears `reconfigure_pending`.
    let _ = held.enter_acquire_hold(AcquireHoldCause::Occluded);
    let (eff_resize, _) = held.on_resized((1440, 900), false, true);
    assert!(eff_resize.request_redraw);
    assert!(!held.reconfigure_before_retry);
    assert!(
        !held.reconfigure_pending,
        "ScreenSet::resize already reconfigured the surface and must clear reconfigure_pending"
    );
}
