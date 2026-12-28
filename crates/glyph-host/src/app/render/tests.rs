//! Unit tests for live pose overrides, HUD hit-region exclusion, PNG capture path guards,
//! title-bar draw-list caching, occlusion preflight, swapchain acquire retry/hold recovery,
//! and deferred frame-latency reconfiguration.

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use glyph_live_api::PoseOverride;
use glyph_ui::UiDrawList;
use glyph_wm::{ClipBox, WindowId};

use super::prepare::apply_live_pose_override;
use super::*;
use crate::app::tests::ScratchDir;
use crate::screens::{AcquireHoldCause, AcquireLogEvent};

#[test]
fn live_pose_override_updates_transform_opacity_and_oriented_clip_box() {
    let bounds = glyph_wm::Bounds3D::flat(800.0, 600.0);
    let initial = glyph_wm::Transform3D::from_translation(glam::Vec3::new(0.0, 600.0, 0.0));
    let mut pw = PreparedWindow {
        id: WindowId(7),
        transform: initial,
        bounds,
        clip: Some(ClipBox::from_slab(initial, bounds)),
        focused: true,
        urgent: false,
        floating: false,
        kill_arm_progress: 0.0,
        fullscreen: false,
        opacity: 1.0,
        title_bar: Arc::new(UiDrawList::default()),
        screen: None,
        selection: None,
        texture: None,
        src_rect: None,
        overlays: Vec::new(),
        label: "term".to_owned(),
    };

    let yaw = 0.4_f32;
    apply_live_pose_override(
        &mut pw,
        PoseOverride {
            translation: [120.0, 580.0, 90.0],
            euler_ypr: [yaw, 0.05, 0.0],
            scale: 1.05,
            opacity: 0.85,
        },
    );
    assert_eq!(
        pw.transform.translation,
        glam::Vec3::new(120.0, 580.0, 90.0)
    );
    assert!((pw.transform.scale - 1.05).abs() < 1e-6);
    assert!((pw.opacity - 0.85).abs() < 1e-6);
    let center_world = pw
        .transform
        .transform_point(glam::Vec3::new(400.0, -300.0, 0.0));
    let clip = pw.clip.expect("recomputed clip box");
    assert!(
        clip.contains_world(center_world),
        "oriented clip box must contain the rotated slab center"
    );
    assert!(
        !clip.contains_world(glam::Vec3::new(5000.0, 5000.0, 0.0)),
        "oriented clip box must reject far-away points"
    );
}

#[test]
fn live_hud_layers_are_excluded_from_wm_hit_regions() {
    let dir = ScratchDir::new("live-hit-exclude");
    let app = crate::app::control::tests::test_app(&dir.0);
    let live_layer = glyph_wm::LayerSurfaceId(StageApp::LIVE_HUD_LAYER_BASE | 1);
    let dock_layer = glyph_wm::LayerSurfaceId(1);
    assert!(
        !app.is_wm_hud_hit_layer(live_layer),
        "live guest HUD layers must be excluded from WM hit_regions so guest hit IDs like close:7 cannot reach parse_hud_hit_action"
    );
    assert!(app.is_wm_hud_hit_layer(dock_layer));
}

#[test]
fn capture_guards_reject_symlinks_and_permissive_parents() {
    let dir = ScratchDir::new("guards");

    // Atomic PNG write creates valid 0o600 PNG with no leftover temp files.
    let png_path = dir.0.join("shots").join("out.png");
    let rgba = vec![
        255u8, 0, 128, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
    ];
    let written = write_png_atomic(&png_path, 2, 2, rgba.clone()).expect("write png");
    assert!(written > 8);
    let raw = std::fs::read(&png_path).expect("read png");
    assert_eq!(&raw[..8], b"\x89PNG\r\n\x1a\n");

    // Reject empty path and existing directory target.
    assert!(verify_capture_target_path(Path::new("")).is_err());
    assert!(verify_capture_target_path(&dir.0.join("shots")).is_err());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mode = std::fs::symlink_metadata(&png_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        // Symlink leaf and user-owned symlinked parent dir must be rejected.
        let target = dir.0.join("untouched.png");
        std::fs::write(&target, b"KEEP").unwrap();
        let leaf_link = dir.0.join("link.png");
        std::os::unix::fs::symlink(&target, &leaf_link).unwrap();
        assert!(write_png_atomic(&leaf_link, 2, 2, rgba.clone()).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"KEEP");

        let real_dir = dir.0.join("real-cap");
        let nested = real_dir.join("sub");
        std::fs::create_dir_all(&nested).unwrap();
        let dir_link = dir.0.join("link-cap");
        std::os::unix::fs::symlink(&real_dir, &dir_link).unwrap();
        assert!(verify_capture_target_path(&dir_link.join("a.png")).is_err());

        // World-writable symlinked ancestor rejected; private 0o700 euid-owned ancestor allowed.
        std::fs::set_permissions(&real_dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(verify_capture_target_path(&dir_link.join("sub").join("a.png")).is_err());
        std::fs::set_permissions(&real_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        write_png_atomic(&dir_link.join("sub").join("a.png"), 2, 2, rgba)
            .expect("private euid-owned symlinked ancestor should succeed");
        assert!(nested.join("a.png").is_file());

        // Root sticky `/tmp` must be accepted for atomic capture output (`stagectl shot /tmp/out.png`).
        let tmp_shot =
            std::env::temp_dir().join(format!("glyph-stage-shot-check-{}.png", std::process::id()));
        verify_capture_target_path(&tmp_shot).expect("stagectl shot /tmp/<file>.png must succeed");
    }
}

#[test]
fn titlebar_cache_reuses_arc_when_unchanged_and_invalidates_on_mutation() {
    let dir = ScratchDir::new("tb-cache");
    let mut app = crate::app::control::tests::test_app(&dir.0);
    let out_id = *app.wm.outputs.keys().next().expect("output");
    let group = app.terms.local.clone();
    let (win1, _) = app
        .open_terminal_window(
            group,
            "tb-1".into(),
            Some("alpha".into()),
            "waiting",
            glyph_wm::SplitPlacement::Default,
            true,
        )
        .expect("win1");

    let p1 = app.prepare_base_windows(out_id);
    let p2 = app.prepare_base_windows(out_id);
    assert_eq!(p1.len(), 1);
    assert!(
        Arc::ptr_eq(&p1[0].title_bar, &p2[0].title_bar),
        "unchanged window must reuse cached title bar Arc<UiDrawList>"
    );
    assert!(
        Arc::ptr_eq(&p2[0].title_bar, &app.window_titlebars[&win1]),
        "window_titlebars map must share the same Arc without cloning"
    );

    // Title change invalidates cache.
    app.wm.windows.get_mut(&win1).unwrap().title = "beta".to_owned();
    let p3 = app.prepare_base_windows(out_id);
    assert!(!Arc::ptr_eq(&p2[0].title_bar, &p3[0].title_bar));

    // Unchanged second pass hits cache again.
    let p4 = app.prepare_base_windows(out_id);
    assert!(Arc::ptr_eq(&p3[0].title_bar, &p4[0].title_bar));

    // Focus flip invalidates cache.
    app.wm.windows.get_mut(&win1).unwrap().flags.focused = false;
    let p5 = app.prepare_base_windows(out_id);
    assert!(!Arc::ptr_eq(&p4[0].title_bar, &p5[0].title_bar));

    // Config generation bump invalidates cache.
    app.config_gen = app.config_gen.saturating_add(1);
    let p6 = app.prepare_base_windows(out_id);
    assert!(!Arc::ptr_eq(&p5[0].title_bar, &p6[0].title_bar));
}

#[test]
fn occlusion_skips_render_clears_redraw_and_unocclude_schedules_only_that_output() {
    let dir = ScratchDir::new("occluded-per-output");
    let mut app = crate::app::control::tests::test_app(&dir.0);
    let out_a = *app.wm.outputs.keys().next().expect("output A");
    let (out_b, _) = app.wm.add_output("out-b", (1280.0, 800.0), 1.0);
    app.install_output_hud_layers(out_a);
    app.install_output_hud_layers(out_b);
    app.screens.register_test_output(out_a, (1280, 800));
    app.screens.register_test_output(out_b, (1280, 800));
    app.drain_wm_effects();

    app.screens.mark_redraw(out_a);
    app.screens.mark_redraw(out_b);
    assert!(app.screens.needs_redraw(out_a) && app.screens.needs_redraw(out_b));

    // Occluding Output A sets occluded, clears A's needs_redraw, and leaves Output B intact.
    app.on_output_occluded(out_a, true);
    assert!(app.screens.is_occluded(out_a));
    assert!(!app.screens.is_occluded(out_b));
    assert!(!app.screens.needs_redraw(out_a));
    assert!(app.screens.needs_redraw(out_b));

    // Further redraw requests while A is occluded skip A completely while still marking B.
    let req_a_before = app.screens.redraw_requests(out_a);
    let req_b_before = app.screens.redraw_requests(out_b);
    app.screens.mark_redraw(out_a);
    app.screens.mark_redraw_all();
    assert!(!app.screens.needs_redraw(out_a));
    assert_eq!(app.screens.redraw_requests(out_a), req_a_before);
    assert!(app.screens.needs_redraw(out_b));
    assert_eq!(app.screens.redraw_requests(out_b), req_b_before + 1);

    // Even if a queued RedrawRequested arrives for occluded Output A, render_output returns
    // before presentation forward pass / get_current_texture() and clears needs_redraw.
    if let Some(st) = app.screens.draw_state_mut(out_a) {
        st.needs_redraw = true;
    }
    assert!(app.outputs[&out_a].hit_regions.is_empty());
    app.render_output(out_a);
    assert!(
        !app.screens.needs_redraw(out_a),
        "render_output on occluded output must clear needs_redraw"
    );
    assert!(
        app.outputs[&out_a].hit_regions.is_empty(),
        "occluded render_output must return before presentation forward pass and acquire"
    );

    // Un-occluding Output A clears occluded and schedules a redraw ONLY on Output A.
    app.screens.clear_redraw(out_b);
    let req_a_unocc = app.screens.redraw_requests(out_a);
    let req_b_unocc = app.screens.redraw_requests(out_b);
    app.on_output_occluded(out_a, false);
    assert!(!app.screens.is_occluded(out_a));
    assert!(app.screens.needs_redraw(out_a));
    assert_eq!(app.screens.redraw_requests(out_a), req_a_unocc + 1);
    assert!(!app.screens.needs_redraw(out_b));
    assert_eq!(app.screens.redraw_requests(out_b), req_b_unocc);

    // Non-occluded render_output with missing GPU runs forward pass and clears needs_redraw.
    app.render_output(out_a);
    assert!(!app.screens.needs_redraw(out_a));
    assert!(
        !app.outputs[&out_a].hit_regions.is_empty(),
        "un-occluded render_output must proceed past preflight"
    );
}

#[test]
fn failed_acquires_and_zero_size_clear_redraw_and_retry_only_when_renderable() {
    let dir = ScratchDir::new("failed-acquire-and-zero");
    let mut app = crate::app::control::tests::test_app(&dir.0);
    let out_a = *app.wm.outputs.keys().next().expect("output A");
    app.screens.register_test_output(out_a, (1280, 800));

    // 1. 0x0 size early return clears needs_redraw and suppresses redraw scheduling.
    app.screens.set_test_inner_size(out_a, (0, 0));
    if let Some(st) = app.screens.draw_state_mut(out_a) {
        st.needs_redraw = true;
    }
    let req0 = app.screens.redraw_requests(out_a);
    assert_eq!(app.render_output_preflight(out_a), None);
    assert!(!app.screens.needs_redraw(out_a));
    app.screens.mark_redraw(out_a);
    assert!(!app.screens.needs_redraw(out_a));
    assert_eq!(app.screens.redraw_requests(out_a), req0);

    // 2. Restore visible non-zero size -> `Occluded` and `Validation` both enter
    //    `acquire_hold` (0 Hz, no spin, `is_renderable() == false`). Per R4, `Occluded`
    //    does NOT arm `reconfigure_before_retry`, while `Validation` DOES.
    app.screens.set_test_inner_size(out_a, (1280, 800));
    app.screens.mark_redraw(out_a);
    assert!(app.screens.needs_redraw(out_a));
    let req_before_occ = app.screens.redraw_requests(out_a);
    let occ = app
        .render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Occluded)
        .expect("renderable output runs forward pass");
    assert_eq!(
        occ,
        AcquireRecovery {
            reconfigure: false,
            request_redraw: false,
        }
    );
    assert!(!app.screens.needs_redraw(out_a));
    assert_eq!(
        app.screens.acquire_hold_cause(out_a),
        Some(AcquireHoldCause::Occluded)
    );
    assert!(!app.screens.is_output_renderable(out_a));
    assert_eq!(app.screens.redraw_requests(out_a), req_before_occ);
    // While acquire-held, damage (`mark_redraw`) is suppressed just like occlusion.
    app.screens.mark_redraw(out_a);
    assert!(!app.screens.needs_redraw(out_a));
    assert_eq!(app.screens.redraw_requests(out_a), req_before_occ);

    // Un-occlude + present clears hold WITHOUT forcing a pre-acquire surface reconfigure (R4).
    app.on_output_occluded(out_a, false);
    assert!(app.screens.needs_redraw(out_a));
    let pre_reconf0 = app.screens.pre_acquire_reconfigures(out_a);
    app.present_output_for_test(out_a);
    assert_eq!(
        app.screens.pre_acquire_reconfigures(out_a),
        pre_reconf0,
        "R4: un-occluding from AcquireHoldCause::Occluded must not reconfigure surface"
    );
    assert!(!app.screens.is_acquire_held(out_a));

    app.screens.mark_redraw(out_a);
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
    assert!(!app.screens.needs_redraw(out_a));
    assert_eq!(
        app.screens.acquire_hold_cause(out_a),
        Some(AcquireHoldCause::Validation)
    );
    assert_eq!(app.screens.redraw_requests(out_a), req_before_val);

    // Recover via OS redraw + present -> `Validation` DOES reconfigure before acquire (R2/R4).
    let pre_reconf_val = app.screens.pre_acquire_reconfigures(out_a);
    app.present_output_for_test(out_a);
    assert_eq!(
        app.screens.pre_acquire_reconfigures(out_a),
        pre_reconf_val + 1
    );
    assert!(!app.screens.is_acquire_held(out_a));

    // 3. `Outdated` explicitly reaches `classify_surface_acquire` on a renderable output and
    //    maps to `AcquireOutcome::Outdated` (reconfiguring + retrying, NOT `Validation`).
    let req_before_outdated = app.screens.redraw_requests(out_a);
    let outdated_visible = app
        .render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Outdated)
        .expect("renderable output runs forward pass");
    assert_eq!(
        outdated_visible,
        AcquireRecovery {
            reconfigure: true,
            request_redraw: true,
        }
    );
    assert!(!app.screens.is_acquire_held(out_a));
    assert!(app.screens.needs_redraw(out_a));
    assert_eq!(app.screens.redraw_requests(out_a), req_before_outdated + 1);

    // Second reconfigure (`Lost`) uses the remaining retry slot, then the third gives up
    // and enters `acquire_hold = Some(AcquireHoldCause::Lost)`.
    let lost_visible = app
        .render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Lost)
        .expect("renderable output runs forward pass");
    assert_eq!(
        lost_visible,
        AcquireRecovery {
            reconfigure: true,
            request_redraw: true,
        }
    );
    assert!(!app.screens.is_acquire_held(out_a));
    let lost_give_up = app
        .render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Lost)
        .expect("renderable output runs forward pass");
    assert_eq!(
        lost_give_up,
        AcquireRecovery {
            reconfigure: false,
            request_redraw: false,
        }
    );
    assert_eq!(
        app.screens.acquire_hold_cause(out_a),
        Some(AcquireHoldCause::Lost)
    );
    assert!(!app.screens.needs_redraw(out_a));

    // 4. Lost | Outdated when occluded -> preflight returns None before snapshot/acquire;
    //    direct `finish_failed_acquire` also suppresses reconfigure and redraw.
    app.present_output_for_test(out_a);
    app.on_output_occluded(out_a, true);
    let req_occluded = app.screens.redraw_requests(out_a);
    assert_eq!(
        app.render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Lost),
        None
    );
    let lost_occluded = app.finish_failed_acquire(out_a, AcquireOutcome::Lost);
    assert_eq!(
        lost_occluded,
        AcquireRecovery {
            reconfigure: false,
            request_redraw: false,
        }
    );
    assert!(!app.screens.needs_redraw(out_a));
    assert_eq!(app.screens.redraw_requests(out_a), req_occluded);

    // 5. Lost | Outdated when 0x0 -> preflight returns None; direct `finish_failed_acquire`
    //    suppresses reconfigure and redraw.
    app.on_output_occluded(out_a, false);
    app.screens.set_test_inner_size(out_a, (0, 0));
    let req_zero = app.screens.redraw_requests(out_a);
    assert_eq!(
        app.render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Outdated),
        None
    );
    let lost_zero = app.finish_failed_acquire(out_a, AcquireOutcome::Outdated);
    assert_eq!(
        lost_zero,
        AcquireRecovery {
            reconfigure: false,
            request_redraw: false,
        }
    );
    assert!(!app.screens.needs_redraw(out_a));
    assert_eq!(app.screens.redraw_requests(out_a), req_zero);
}

#[test]
fn lost_reconfigure_retries_are_bounded_and_timeout_retries_without_hold() {
    let mut state = crate::screens::OutputDrawState::new((1280, 800));
    let mut logs = Vec::new();
    let mut retried = 0u32;
    let mut held = 0u32;
    for i in 0..1_000u32 {
        let rec = handle_acquire_failure(&mut state, AcquireOutcome::Outdated, &mut logs);
        if i < u32::from(MAX_ACQUIRE_RECONFIGURE_RETRIES) {
            assert_eq!(
                rec,
                AcquireRecovery {
                    reconfigure: true,
                    request_redraw: true,
                },
                "initial Outdated attempt {i} must reconfigure and retry"
            );
            assert!(state.needs_redraw);
            assert!(!state.is_acquire_held());
            retried += 1;
        } else {
            assert_eq!(
                rec,
                AcquireRecovery {
                    reconfigure: false,
                    request_redraw: false,
                },
                "exhausted Outdated attempt {i} must hold without spinning"
            );
            assert!(!state.needs_redraw);
            assert_eq!(state.acquire_hold, Some(AcquireHoldCause::Outdated));
            assert!(state.reconfigure_before_retry);
            assert!(!state.is_renderable());
            held += 1;
        }
    }
    assert_eq!(retried, u32::from(MAX_ACQUIRE_RECONFIGURE_RETRIES));
    assert_eq!(held, 1_000 - u32::from(MAX_ACQUIRE_RECONFIGURE_RETRIES));
    assert_eq!(
        logs,
        vec![AcquireLogEvent::HoldEntered {
            cause: AcquireHoldCause::Outdated
        }],
        "HoldEntered must log strictly once on None -> Some(Outdated)"
    );
    assert!(!state.needs_redraw);

    // Once held, a recovery retry tries strictly ONCE with `reconfigure_before_acquire` set
    // per cause (`true` for Lost/Outdated/Validation, `false` for Occluded), and immediately
    // re-enters `acquire_hold` on any non-transient failure (`Lost`, `Outdated`, `Validation`,
    // `Occluded`).
    for (outcome, expected_cause) in [
        (AcquireOutcome::Lost, AcquireHoldCause::Lost),
        (AcquireOutcome::Outdated, AcquireHoldCause::Outdated),
        (AcquireOutcome::Validation, AcquireHoldCause::Validation),
        (AcquireOutcome::Occluded, AcquireHoldCause::Occluded),
    ] {
        let prev_cause = state.acquire_hold.expect("held");
        let want_reconf = prev_cause.needs_reconfigure_before_retry();
        let (redraw, ev) = state.request_acquire_recovery_retry("input", false);
        assert!(redraw);
        assert_eq!(
            ev,
            Some(AcquireLogEvent::HoldLeft {
                cause: prev_cause,
                trigger: "input",
            })
        );
        assert!(!state.is_acquire_held());
        assert!(state.acquire_retry_once);
        assert_eq!(state.reconfigure_before_retry, want_reconf);
        logs.clear();
        let preflight = begin_output_render(&mut state, &mut logs).expect("recovery retry runs");
        assert_eq!(
            preflight.reconfigure_before_acquire, want_reconf,
            "R2/R4 pre-acquire reconfigure mismatch for prev_cause={prev_cause:?}"
        );
        assert_eq!(
            handle_acquire_failure(&mut state, outcome, &mut logs),
            AcquireRecovery {
                reconfigure: false,
                request_redraw: false,
            },
            "failed recovery retry ({outcome:?}) must immediately re-enter hold"
        );
        assert_eq!(state.acquire_hold, Some(expected_cause));
        assert!(!state.acquire_retry_once);
        assert_eq!(
            state.reconfigure_before_retry,
            expected_cause.needs_reconfigure_before_retry()
        );
        assert!(!state.needs_redraw);
        assert_eq!(
            logs,
            vec![AcquireLogEvent::HoldEntered {
                cause: expected_cause
            }]
        );
    }

    // G1: `Timeout` during `acquire_retry_once` (from `Outdated`) retries without entering
    // hold and does NOT clear `acquire_retry_once`, so a subsequent `Outdated` still goes
    // straight back to hold!
    let _ = state.note_presented();
    logs.clear();
    let _ = handle_acquire_failure(&mut state, AcquireOutcome::Validation, &mut logs);
    assert_eq!(state.acquire_hold, Some(AcquireHoldCause::Validation));
    assert_eq!(state.consecutive_acquire_reconfigures, 0);
    logs.clear();
    let os_preflight = begin_output_render(&mut state, &mut logs).expect("OS redraw retries");
    assert!(os_preflight.reconfigure_before_acquire);
    assert_eq!(
        logs,
        vec![AcquireLogEvent::HoldLeft {
            cause: AcquireHoldCause::Validation,
            trigger: "os_redraw",
        }]
    );
    assert!(!state.is_acquire_held() && state.acquire_retry_once);
    logs.clear();
    for n in 1..=3u32 {
        assert_eq!(
            handle_acquire_failure(&mut state, AcquireOutcome::Timeout, &mut logs),
            AcquireRecovery {
                reconfigure: false,
                request_redraw: true,
            }
        );
        assert!(!state.is_acquire_held());
        assert!(state.acquire_retry_once);
        assert_eq!(state.consecutive_acquire_timeouts, n);
    }
    assert_eq!(
        logs,
        vec![
            AcquireLogEvent::Timeout {
                consecutive_timeouts: 1
            },
            AcquireLogEvent::Timeout {
                consecutive_timeouts: 2
            },
        ],
        "R5: Timeout warnings log only on powers of two (1, 2; not 3)"
    );
    // Now `Outdated` hits while `consecutive_acquire_reconfigures == 0` AND
    // `acquire_retry_once == true` (Q4 Gap 4): ends timeout run and goes STRAIGHT to hold!
    logs.clear();
    assert_eq!(
        handle_acquire_failure(&mut state, AcquireOutcome::Outdated, &mut logs),
        AcquireRecovery {
            reconfigure: false,
            request_redraw: false,
        }
    );
    assert_eq!(state.acquire_hold, Some(AcquireHoldCause::Outdated));
    assert_eq!(state.consecutive_acquire_timeouts, 0);
    assert_eq!(
        logs,
        vec![
            AcquireLogEvent::TimeoutRunEnded {
                consecutive_timeouts: 3,
                ended_by: "outdated",
            },
            AcquireLogEvent::HoldEntered {
                cause: AcquireHoldCause::Outdated,
            },
        ]
    );

    // G1: `Timeout` NEVER resets `consecutive_acquire_reconfigures`, so alternating
    // `Outdated` / `Timeout` still bounds `Outdated` to `MAX_ACQUIRE_RECONFIGURE_RETRIES`.
    let _ = state.note_presented();
    assert!(
        !state.is_acquire_held() && !state.acquire_retry_once && !state.reconfigure_before_retry
    );
    assert_eq!(state.consecutive_acquire_reconfigures, 0);
    assert_eq!(state.consecutive_acquire_timeouts, 0);

    logs.clear();
    let _ = handle_acquire_failure(&mut state, AcquireOutcome::Outdated, &mut logs);
    let _ = handle_acquire_failure(&mut state, AcquireOutcome::Timeout, &mut logs);
    assert_eq!(state.consecutive_acquire_reconfigures, 1);
    assert_eq!(state.consecutive_acquire_timeouts, 1);
    let _ = handle_acquire_failure(&mut state, AcquireOutcome::Outdated, &mut logs);
    assert_eq!(state.consecutive_acquire_reconfigures, 2);
    assert_eq!(state.consecutive_acquire_timeouts, 0);
    // Next `Outdated` exceeds bound and enters hold.
    assert_eq!(
        handle_acquire_failure(&mut state, AcquireOutcome::Outdated, &mut logs),
        AcquireRecovery {
            reconfigure: false,
            request_redraw: false,
        }
    );
    assert_eq!(state.acquire_hold, Some(AcquireHoldCause::Outdated));

    // Successful present resets hold and both counters, emitting `TimeoutRunEnded("presented")`.
    let _ = state.note_presented();
    assert!(!state.is_acquire_held() && !state.reconfigure_before_retry);
    assert_eq!(state.consecutive_acquire_reconfigures, 0);
    assert_eq!(state.consecutive_acquire_timeouts, 0);
    logs.clear();
    for _ in 0..10 {
        assert_eq!(
            handle_acquire_failure(&mut state, AcquireOutcome::Timeout, &mut logs),
            AcquireRecovery {
                reconfigure: false,
                request_redraw: true,
            }
        );
    }
    assert!(!state.is_acquire_held());
    assert_eq!(state.consecutive_acquire_timeouts, 10);
    assert_eq!(
        logs,
        vec![
            AcquireLogEvent::Timeout {
                consecutive_timeouts: 1
            },
            AcquireLogEvent::Timeout {
                consecutive_timeouts: 2
            },
            AcquireLogEvent::Timeout {
                consecutive_timeouts: 4
            },
            AcquireLogEvent::Timeout {
                consecutive_timeouts: 8
            },
        ]
    );
    let presented_logs: Vec<_> = state.note_presented().into_iter().flatten().collect();
    assert_eq!(
        presented_logs,
        vec![AcquireLogEvent::TimeoutRunEnded {
            consecutive_timeouts: 10,
            ended_by: "presented",
        }]
    );
    assert_eq!(state.consecutive_acquire_reconfigures, 0);
    assert_eq!(state.consecutive_acquire_timeouts, 0);

    // Non-held un-occlude also resets reconfigure retries and ends any timeout run.
    logs.clear();
    let _ = handle_acquire_failure(&mut state, AcquireOutcome::Lost, &mut logs);
    let _ = handle_acquire_failure(&mut state, AcquireOutcome::Timeout, &mut logs);
    let (eff, occ_events) = state.set_occluded(false);
    assert!(eff.request_redraw);
    assert_eq!(
        occ_events.into_iter().flatten().collect::<Vec<_>>(),
        vec![AcquireLogEvent::TimeoutRunEnded {
            consecutive_timeouts: 1,
            ended_by: "unoccluded",
        }]
    );
    assert_eq!(state.consecutive_acquire_reconfigures, 0);
    assert_eq!(state.consecutive_acquire_timeouts, 0);

    // `consecutive_acquire_timeouts` is `u32`: long stalls surpass 255 and log at 256.
    logs.clear();
    for _ in 0..300 {
        let rec = handle_acquire_failure(&mut state, AcquireOutcome::Timeout, &mut logs);
        assert_eq!(
            rec,
            AcquireRecovery {
                reconfigure: false,
                request_redraw: true,
            }
        );
    }
    assert_eq!(state.consecutive_acquire_timeouts, 300);
    assert_eq!(
        logs,
        [1, 2, 4, 8, 16, 32, 64, 128, 256]
            .into_iter()
            .map(|n| AcquireLogEvent::Timeout {
                consecutive_timeouts: n
            })
            .collect::<Vec<_>>()
    );
    let _ = state.note_presented();

    // R4: `on_resized(..., already_reconfigured = true)` skips pre-acquire reconfigure,
    // while `already_reconfigured = false` preserves it for Lost/Outdated/Validation only.
    let _ = state.enter_acquire_hold(AcquireHoldCause::Outdated);
    let (eff, _) = state.on_resized((1400, 900), false, true);
    assert!(eff.request_redraw);
    assert!(!state.reconfigure_before_retry);
    let _ = state.enter_acquire_hold(AcquireHoldCause::Outdated);
    let (eff, _) = state.on_resized((1400, 900), true, false);
    assert!(eff.request_redraw);
    assert!(state.reconfigure_before_retry);
    let _ = state.enter_acquire_hold(AcquireHoldCause::Occluded);
    let (eff, _) = state.on_resized((1400, 900), true, false);
    assert!(eff.request_redraw);
    assert!(!state.reconfigure_before_retry);
}

#[test]
fn deferred_frame_latency_reconfigures_in_begin_output_render_and_clears_on_resize() {
    let dir = ScratchDir::new("deferred-frame-latency");
    let mut app = crate::app::control::tests::test_app(&dir.0);
    let out_a = *app.wm.outputs.keys().next().expect("output A");
    app.screens.register_test_output(out_a, (1280, 800));
    let t0 = Instant::now();
    app.screens
        .set_test_output_pacing(out_a, true, std::time::Duration::from_micros(16_667));
    assert!(app.present_output_at_for_test(out_a, t0).is_some());
    assert!(app.screens.next_slot(out_a).is_some());
    assert!(!app.screens.is_reconfigure_pending(out_a));

    // 1. Occluded output: `set_frame_latency` clears `next_slot` and latches
    //    `reconfigure_pending`; `begin_output_render` while occluded skips and preserves it;
    //    un-occluding + presenting consumes it right before acquire (exactly once).
    app.on_output_occluded(out_a, true);
    assert!(app.screens.set_frame_latency(None, 1));
    assert_eq!(app.screens.next_slot(out_a), None);
    assert!(app.screens.is_reconfigure_pending(out_a));
    assert_eq!(app.render_output_preflight(out_a), None);
    assert!(
        app.screens.is_reconfigure_pending(out_a),
        "non-renderable preflight must preserve reconfigure_pending"
    );

    let reconf_before = app.screens.pre_acquire_reconfigures(out_a);
    app.on_output_occluded(out_a, false);
    assert!(app.screens.is_reconfigure_pending(out_a));
    assert!(app.present_output_at_for_test(out_a, t0).is_some());
    assert_eq!(
        app.screens.pre_acquire_reconfigures(out_a),
        reconf_before + 1,
        "begin_output_render must consume reconfigure_pending before acquire"
    );
    assert!(!app.screens.is_reconfigure_pending(out_a));
    // Next present must NOT reconfigure again.
    assert!(app.present_output_at_for_test(out_a, t0).is_some());
    assert_eq!(
        app.screens.pre_acquire_reconfigures(out_a),
        reconf_before + 1
    );

    // 2. `0x0` output: `set_frame_latency` latches `reconfigure_pending`, and a non-zero
    //    resize (`ScreenSet::resize`, `already_reconfigured = true`) clears it without a
    //    redundant second reconfigure in `begin_output_render`.
    app.on_output_resized_for_test(out_a, (0, 0), None);
    assert!(app.screens.set_frame_latency(None, 3));
    assert!(app.screens.is_reconfigure_pending(out_a));
    assert_eq!(app.render_output_preflight(out_a), None);
    assert!(app.screens.is_reconfigure_pending(out_a));

    let reconf_before_resize = app.screens.pre_acquire_reconfigures(out_a);
    app.on_output_resized_for_test(out_a, (1280, 800), None);
    assert!(
        !app.screens.is_reconfigure_pending(out_a),
        "non-zero resize must clear reconfigure_pending"
    );
    assert!(app.present_output_at_for_test(out_a, t0).is_some());
    assert_eq!(
        app.screens.pre_acquire_reconfigures(out_a),
        reconf_before_resize,
        "already-reconfigured resize must not trigger a second pre-acquire reconfigure"
    );

    // 3. `0x0` output restored WITHOUT a resize event (live size returns non-zero before
    //    `RedrawRequested`): `begin_output_render` consumes `reconfigure_pending`.
    app.screens.set_test_inner_size(out_a, (0, 0));
    assert!(app.screens.set_frame_latency(None, 1));
    assert!(app.screens.is_reconfigure_pending(out_a));
    app.screens.set_test_inner_size(out_a, (1280, 800));
    let reconf_before_direct = app.screens.pre_acquire_reconfigures(out_a);
    assert!(app.present_output_at_for_test(out_a, t0).is_some());
    assert_eq!(
        app.screens.pre_acquire_reconfigures(out_a),
        reconf_before_direct + 1
    );
    assert!(!app.screens.is_reconfigure_pending(out_a));

    // 4. `acquire_hold = Some(AcquireHoldCause::Occluded)`: `reconfigure_before_retry` is
    //    `false` per R4, but a deferred `set_frame_latency` latches `reconfigure_pending`,
    //    survives `AcquireHoldCause::Occluded` recovery retries, and reconfigures right
    //    before `get_current_texture()` in `begin_output_render`.
    let _ = app
        .render_output_acquire_failure_for_test(out_a, wgpu::CurrentSurfaceTexture::Occluded)
        .expect("enters Occluded acquire hold");
    assert_eq!(
        app.screens.acquire_hold_cause(out_a),
        Some(AcquireHoldCause::Occluded)
    );
    assert!(app.screens.set_frame_latency(None, 2));
    assert!(app.screens.is_reconfigure_pending(out_a));

    // Un-occlude arms an Occluded recovery retry (`reconfigure_before_retry == false`),
    // preserving `reconfigure_pending == true` until `begin_output_render` runs.
    let reconf_before_held = app.screens.pre_acquire_reconfigures(out_a);
    app.on_output_occluded(out_a, false);
    assert!(app.screens.is_reconfigure_pending(out_a));
    let mut logs = Vec::new();
    let preflight = begin_output_render(
        app.screens.draw_state_mut(out_a).expect("draw state"),
        &mut logs,
    )
    .expect("renderable retry runs");
    assert!(
        preflight.reconfigure_before_acquire,
        "Occluded hold recovery must still apply deferred frame_latency reconfigure"
    );
    assert!(!app.screens.is_reconfigure_pending(out_a));
    // Confirm full `present_output_at_for_test` path increments `pre_acquire_reconfigures`
    // when triggered directly by OS redraw out of `AcquireHoldCause::Occluded`.
    let _ = app.screens.draw_state_mut(out_a).map(|st| {
        let _ = st.enter_acquire_hold(AcquireHoldCause::Occluded);
    });
    assert!(app.screens.set_frame_latency(None, 3));
    assert!(app.screens.is_reconfigure_pending(out_a));
    assert!(app.present_output_at_for_test(out_a, t0).is_some());
    assert_eq!(
        app.screens.pre_acquire_reconfigures(out_a),
        reconf_before_held + 1
    );
    assert!(!app.screens.is_reconfigure_pending(out_a));
}
