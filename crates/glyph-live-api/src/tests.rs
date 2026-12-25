//! Native unit tests for `glyph-live-api` ABI types, phase gating, effects, and `Host<T>`.

use std::sync::Arc;

use glyph_ui::validate_draw_list;

use crate::*;

fn sample_snapshot() -> Arc<HostSnapshot> {
    Arc::new(HostSnapshot {
        viewport: [1600.0, 1000.0],
        time_s: 12.5,
        dt_s: 0.016,
        fps: 120.0,
        frame_ms: 4.2,
        perspective: true,
        dock_collapsed: false,
        focused_window: 11,
        windows: vec![WindowPoseInfo {
            window_id: 11,
            translation: [100.0, 0.0, 0.0],
            size: [800.0, 600.0],
            depth: 8.0,
            focused: true,
            urgent: false,
            title: Text64::from_str_trunc("shell"),
            app_id: Text64::from_str_trunc("terminal"),
        }],
        programs: vec![ProgramSummary {
            name: Text64::from_str_trunc("arc_stage"),
            gen: 2,
            enabled: true,
            faulted: false,
            has_state: true,
            priority: 0,
            hooks_mask: HookKind::Arrange.bit() | HookKind::Hud.bit(),
            muted_mask: 0,
            is_world_owner: false,
            is_arrange_owner: true,
            last_fuel: 4200,
            last_alloc_bytes: 1024,
            total_calls: 15,
            last_error: Text128::EMPTY,
        }],
        local_terminal_group: Text64::from_str_trunc("live-1"),
        terminal_groups: vec![Text64::from_str_trunc("live-1")],
        terminals: vec![TerminalSummary {
            group: Text64::from_str_trunc("live-1"),
            termd_id: Text64::from_str_trunc("stage-1"),
            label: Text64::from_str_trunc("studio"),
            title: Text64::from_str_trunc("zsh"),
            cwd: Text128::from_str_trunc("/tmp"),
            window_id: 11,
            open: true,
            focused: true,
            local: true,
        }],
        fleet_enabled: true,
        fleet_connected: true,
        fleet_local_host: Text64::from_str_trunc("workstation"),
        fleet_agents: vec![FleetAgentSummary {
            name: Text64::from_str_trunc("builder"),
            host: Text64::from_str_trunc("workstation"),
            status: Text64::from_str_trunc("idle"),
            backend: Text64::from_str_trunc("agy"),
            session: Text64::from_str_trunc("agent-builder"),
            local: true,
        }],
        world_stats: WorldStatsSnapshot {
            active_glyphs: 42_000,
            active_groups: 12,
            scene_center: [10.0, 20.0, 30.0],
            scene_fit: 250.0,
            active_revision: 7,
            live_plugin_count: 1,
            live_plugin_rev: 99,
        },
        world_input: WorldInputSnapshot::default(),
    })
}

#[test]
fn fixed_text_truncates_safely_at_utf8_boundaries() {
    let emoji = "🦀".repeat(20); // 80 bytes > 64
    let t = Text64::from_str_trunc(&emoji);
    assert_eq!(t.len(), 64);
    assert_eq!(t.as_str().chars().count(), 16);
    assert!(!t.is_empty());
    assert!(Text64::EMPTY.is_empty());
    assert_eq!(Text64::EMPTY.as_str(), "");
}

#[test]
fn hook_kind_parses_short_and_export_names_and_marks_exclusives() {
    for kind in HookKind::ALL {
        assert_eq!(HookKind::parse(kind.as_str()), Some(kind));
        assert_eq!(HookKind::parse(kind.export_name()), Some(kind));
        assert_eq!(kind.name_text().as_str(), kind.as_str());
    }
    assert_eq!(HookKind::parse("event"), Some(HookKind::Event));
    assert_eq!(HookKind::parse("tick"), Some(HookKind::Tick));
    assert_eq!(HookKind::parse("command"), Some(HookKind::Command));
    assert_eq!(HookKind::parse("cmd"), Some(HookKind::Command));
    assert_eq!(HookKind::parse("bogus"), None);

    assert!(HookKind::World.is_exclusive());
    assert!(HookKind::Arrange.is_exclusive());
    assert!(!HookKind::Hud.is_exclusive());
    assert!(!HookKind::Event.is_exclusive());
    assert!(!HookKind::Tick.is_exclusive());
    assert!(!HookKind::Command.is_exclusive());
}

#[test]
fn hud_phase_produces_valid_draw_list_and_reads_os_snapshots() {
    let mut ctx = LiveCtx::new(HookKind::Hud, "os_procman", sample_snapshot());
    Host::with_scoped(&mut ctx, |h| {
        assert_eq!(phase(h), HookKind::Hud);
        assert_eq!(self_program(h).as_str(), "os_procman");
        assert_eq!(viewport(h), [1600.0, 1000.0]);
        assert_eq!(fps(h), 120.0);
        assert!(is_perspective(h));
        assert!(!dock_collapsed(h));
        assert_eq!(window_count(h), 1);
        assert_eq!(focused_window(h), 11);
        assert_eq!(window_info(h, 0).title.as_str(), "shell");
        assert_eq!(program_count(h), 1);
        let p = program_info(h, 0);
        assert_eq!(p.name.as_str(), "arc_stage");
        assert!(p.is_arrange_owner);
        assert!(p.is_hook_active(HookKind::Arrange));
        assert_eq!(local_terminal_group(h).as_str(), "live-1");
        assert_eq!(terminal_group_count(h), 1);
        assert_eq!(terminal_group_name(h, 0).as_str(), "live-1");
        assert_eq!(terminal_count(h), 1);
        assert_eq!(terminal_info(h, 0).label.as_str(), "studio");
        assert!(fleet_enabled(h));
        assert!(fleet_connected(h));
        assert_eq!(fleet_local_host(h).as_str(), "workstation");
        assert_eq!(fleet_agent_count(h), 1);
        assert_eq!(fleet_agent_info(h, 0).name.as_str(), "builder");

        canvas_card(h, 24.0, 40.0, 280.0, 96.0);
        canvas_rect(
            h,
            0.0,
            0.0,
            280.0,
            96.0,
            [0.08, 0.1, 0.16, 0.92],
            [0.3, 0.7, 1.0, 1.0],
            1.5,
            10.0,
        );
        canvas_text(h, 14.0, 16.0, "LIVE HUD", 15.0, [1.0, 1.0, 1.0, 1.0]);
        canvas_button(
            h,
            "act",
            14.0,
            52.0,
            110.0,
            28.0,
            "Click",
            [0.2, 0.4, 0.8, 1.0],
            [1.0, 1.0, 1.0, 1.0],
        );

        // Out-of-phase mutations cleanly no-op in Hud phase.
        pose_set_window(h, 0, 1.0, 2.0, 3.0, 0.0, 0.0, 1.0, 1.0);
        world_clear(h, 1.0, 0.0, 0.0, 1.0);
        reply(h, "ignored");
    });
    assert_eq!(ctx.hud.origin, [24.0, 40.0]);
    assert_eq!(ctx.hud.draw_list.size, (280.0, 96.0));
    assert_eq!(ctx.hud.draw_list.rects.len(), 2);
    assert_eq!(ctx.hud.draw_list.texts.len(), 2);
    assert_eq!(ctx.hud.draw_list.hit_boxes.len(), 1);
    assert_eq!(ctx.hud.draw_list.hit_test(40.0, 64.0), Some("act"));
    assert!(!ctx.world.active);
    assert!(ctx.reply.is_none());
    assert!(ctx.pose_overrides.is_empty());
    validate_draw_list(&ctx.hud.draw_list).unwrap();
}

#[test]
fn arrange_world_and_event_phases_gate_mutations_and_emit_effects() {
    // Arrange phase
    let mut arr = LiveCtx::new(HookKind::Arrange, "arc", sample_snapshot());
    Host::with_scoped(&mut arr, |h| {
        assert_eq!(pose_window_count(h), 1);
        assert_eq!(pose_window(h, 0).window_id, 11);
        pose_set_window(h, 0, 50.0, 10.0, 80.0, -0.2, 0.0, 1.05, 0.95);
        pose_set_window(h, 99, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 1.0);
        canvas_card(h, 10.0, 10.0, 100.0, 100.0); // no-op in Arrange
    });
    let ov = arr.pose_overrides[0].unwrap();
    assert_eq!(ov.translation, [50.0, 10.0, 80.0]);
    assert_eq!(ov.scale, 1.05);
    assert_eq!(arr.hud.draw_list.size, (0.0, 0.0));

    // Event phase + all LiveEffect syscalls
    let mut ev = LiveCtx::for_event(
        "os_launcher",
        EVENT_IPC,
        "os_procman",
        "ping",
        "hello",
        sample_snapshot(),
    );
    Host::with_scoped(&mut ev, |h| {
        assert_eq!(event_kind(h), EVENT_IPC);
        assert_eq!(event_sender(h).as_str(), "os_procman");
        assert_eq!(event_topic(h).as_str(), "ping");
        assert_eq!(event_payload(h).as_str(), "hello");
        assert!(command_payload(h).is_empty());
        notice(h, "done", [0.2, 0.8, 0.5, 1.0]);
        toggle_dock(h);
        set_program_enabled(h, "arc_stage", false);
        set_hook_muted(h, "arc_stage", HookKind::Arrange, true);
        send_message(h, "os_procman", "pong", "ok");
        spawn_terminal(h, "Studio", "", "");
        set_terminal_label(h, "live-1", "stage-1", "Studio");
        focus_terminal(h, "live-1", "stage-1");
        spawn_agent(h, "worker-1", "agy", "", "");
        emit(h, &LiveEffect::TogglePerspective);
        reply(h, "ponged");
    });
    assert_eq!(ev.reply.as_deref(), Some("ponged"));
    assert_eq!(ev.effects.len(), 11);

    // World phase
    let mut world = LiveCtx::new(HookKind::World, "plaza", sample_snapshot());
    Host::with_scoped(&mut world, |h| {
        assert_eq!(world_glyph_count(h), 42_000);
        assert_eq!(world_group_count(h), 12);
        assert_eq!(world_active_revision(h), 7);
        world_clear(h, 0.04, 0.06, 0.09, 1.0);
        world_env(h, WORLD_ENV_GROUND, true, -20.0);
        world_camera_look_at(h, 0.0, 10.0, 50.0, 0.0, 10.0, 0.0);
        world_set_revision(h, 8);
        world_block(
            h,
            "hero.rs",
            "LIVE STAGE",
            0.0,
            12.0,
            -20.0,
            0.0,
            0.0,
            0.0,
            2.0,
            [0.22, 0.85, 1.0, 1.0],
        );
        world_group_pose(
            h, 0, 1.0, 2.0, 3.0, 0.2, 0.0, 0.0, 1.5, 1.5, 1.5, [1.0; 4], 1.0,
        );
        world_cube(
            h,
            0.0,
            0.0,
            -22.0,
            30.0,
            18.0,
            1.0,
            0.0,
            0.0,
            0.0,
            [0.08, 0.1, 0.15, 0.95],
            true,
        );
        world_quad(
            h,
            0.0,
            -10.0,
            0.0,
            100.0,
            100.0,
            1.0,
            0.0,
            core::f32::consts::FRAC_PI_2,
            0.0,
            [0.1, 0.2, 0.3, 0.4],
            false,
        );
        request_tick(h);
    });
    assert!(world.world.active);
    assert!(world.wants_tick);
    assert_eq!(world.world.blocks_revision, Some(8));
    assert_eq!(world.world.blocks.len(), 1);
    assert_eq!(world.world.group_updates.len(), 1);
    assert_eq!(world.world.cubes.len(), 1);
    assert_eq!(world.world.quads.len(), 1);
    let cam = world.world.camera.expect("camera set");
    assert!(cam.yaw.abs() < 1e-4);
    assert!(cam.pitch.abs() < 1e-4);
}

#[test]
fn native_host_rejects_stale_reentrant_abi_mismatch_and_recovers_on_unwind() {
    let mut ctx = LiveCtx::new(HookKind::Hud, "test", sample_snapshot());
    let stale = Host::with_scoped(&mut ctx, |h| {
        assert!(!h.handle().is_null());
        assert_ne!(h.handle().table_tag(), 0);
        assert_ge_one(h.handle().slot_gen());
        let reentrant = h.with(|_| h.with(|_| ()).is_err()).unwrap();
        assert!(reentrant);
        h
    });
    assert!(stale.with(|_| ()).is_err());

    // Re-entering a new scope advances the recycled slot's generation so `stale` stays invalid.
    let mut ctx2 = LiveCtx::new(HookKind::Hud, "test2", sample_snapshot());
    Host::with_scoped(&mut ctx2, |h2| {
        assert_eq!(h2.handle().slot_index(), stale.handle().slot_index());
        assert_eq!(h2.handle().slot_gen(), stale.handle().slot_gen() + 1);
        assert!(stale.with(|_| ()).is_err());
    });

    // Explicit AbiDigest mismatch returns Invalid, reentrancy returns Busy, and panic unwinds
    // cleanly without leaving the slot stuck BUSY.
    let good_abi = LIVE_API_ABI_DIGEST;
    let bad_abi = AbiDigest::from_words(good_abi.lo ^ 1, good_abi.hi);
    let mut ctx3 = LiveCtx::new(HookKind::Hud, "test3", sample_snapshot());
    Host::with_scoped_abi(&mut ctx3, good_abi, |h3| {
        assert_eq!(h3.with_abi(bad_abi, |_| ()), ClaimOutcome::Invalid);
        let nested = h3.with_abi(good_abi, |_| {
            assert_eq!(h3.with_abi(good_abi, |_| ()), ClaimOutcome::Busy);
            42u32
        });
        assert_eq!(nested, ClaimOutcome::Claimed(42));

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = h3.with_abi(good_abi, |_| panic!("boom"));
        }));
        assert!(panicked.is_err());
        assert_eq!(h3.with_abi(good_abi, |_| 7u32), ClaimOutcome::Claimed(7));
    });
}

fn assert_ge_one(v: u32) {
    assert!(v >= 1, "expected generation >= 1, got {v}");
}

#[test]
fn live_api_abi_digest_and_hook_tokens_are_nonzero_and_unique() {
    assert!(!LIVE_API_ABI_DIGEST.is_zero());
    for (i, &h) in HookKind::ALL.iter().enumerate() {
        for (j, &other) in HookKind::ALL.iter().enumerate() {
            if i != j {
                assert_ne!(h.fn_token(), other.fn_token());
            }
        }
    }
    let s1 = state_abi_digest("mod::State", 16, 8, "a:u64,b:u64");
    let s2 = state_abi_digest("mod::State", 16, 8, "a:u64,b:u32");
    assert_ne!(s1, s2);
}
