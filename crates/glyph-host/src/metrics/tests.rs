use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use glyph_compose::{ComposeStats, GpuMemoryStats};
use glyph_gpu::budget::DeviceMemory;
use glyph_ui::ProbeSeverity;
use glyph_wm::OutputId;

use super::diagnostics::MAX_TRANSIENT_NOTICE_CHARS;
use super::hud::{MAX_PROBE_NOTICES, NOTICE_ERROR_COLOR, NOTICE_INFO_COLOR, NOTICE_WARN_COLOR};
use super::test_helpers::probe;
use super::*;
use crate::plugin::MAX_GENERATIONS_WARN;
use crate::providers::ProviderCounts;

#[test]
fn percentiles_empty_and_single_sample() {
    let mut metrics = StageMetrics::new();
    assert_eq!(metrics.sample_count(), 0);
    let empty = metrics.render_stats();
    assert_eq!(empty, RenderStats::default());

    metrics.record_render_ms(4.25);
    assert_eq!(metrics.sample_count(), 1);
    let single = metrics.render_stats();
    assert!((single.p50_ms - 4.25).abs() < 1e-9);
    assert!((single.p95_ms - 4.25).abs() < 1e-9);
    assert!((single.max_ms - 4.25).abs() < 1e-9);
    assert!((single.avg_ms - 4.25).abs() < 1e-9);
    assert_eq!(single.sample_count, 1);
}

#[test]
fn percentiles_full_window_and_ring_wraparound() {
    let mut metrics = StageMetrics::new();
    // Fill all 120 slots with 1.0..=120.0 in scrambled order.
    for i in (1..=FRAME_WINDOW_CAPACITY).rev() {
        metrics.record_render_ms(i as f64);
    }
    assert_eq!(metrics.sample_count(), FRAME_WINDOW_CAPACITY);
    let full = metrics.render_stats();
    assert!((full.p50_ms - 60.0).abs() < 1e-9);
    assert!((full.p95_ms - 114.0).abs() < 1e-9);
    assert!((full.max_ms - 120.0).abs() < 1e-9);
    assert!((full.avg_ms - 60.5).abs() < 1e-9);

    // Overwrite the entire ring buffer with 120 samples of 2.5ms (via Duration helper).
    for _ in 0..FRAME_WINDOW_CAPACITY {
        metrics.record_frame(Duration::from_micros(2500));
    }
    assert_eq!(metrics.sample_count(), FRAME_WINDOW_CAPACITY);
    let wrapped = metrics.render_stats();
    assert!((wrapped.p50_ms - 2.5).abs() < 1e-9);
    assert!((wrapped.p95_ms - 2.5).abs() < 1e-9);
    assert!((wrapped.max_ms - 2.5).abs() < 1e-9);
    assert!((wrapped.avg_ms - 2.5).abs() < 1e-9);
}

#[test]
fn non_finite_and_negative_samples_are_ignored() {
    let mut metrics = StageMetrics::new();
    metrics.record_render_ms(f64::NAN);
    metrics.record_render_ms(f64::INFINITY);
    metrics.record_render_ms(f64::NEG_INFINITY);
    metrics.record_render_ms(-1.0);
    assert_eq!(metrics.sample_count(), 0);

    metrics.record_render_ms(0.0);
    metrics.record_render_ms(10.0);
    metrics.record_render_ms(f64::NAN);
    metrics.record_render_ms(f64::INFINITY);
    metrics.record_render_ms(-0.001);
    assert_eq!(metrics.sample_count(), 2);
    let stats = metrics.render_stats();
    assert!((stats.avg_ms - 5.0).abs() < 1e-9);
    assert!((stats.max_ms - 10.0).abs() < 1e-9);
}

#[test]
fn rolling_fps_tracks_cadence_and_decays_to_zero_when_idle() {
    let t0 = Instant::now();
    let mut metrics = StageMetrics::with_start(t0);
    assert_eq!(metrics.fps_at(t0), 0.0);
    assert_eq!(metrics.total_frames(), 0);

    // Single tick inside the 1s window cannot establish a rate (0.0 FPS).
    metrics.record_frame_tick(t0);
    assert_eq!(metrics.total_frames(), 1);
    assert_eq!(metrics.fps_at(t0 + Duration::from_millis(200)), 0.0);
    assert_eq!(metrics.fps_at(t0 + Duration::from_millis(1200)), 0.0);

    // Simulate 120 frames at 16ms intervals (62.5 FPS) over ~1.9s.
    let mut t = t0 + Duration::from_secs(2);
    for _ in 0..120 {
        metrics.record_rendered_frame(t, Duration::from_micros(3200));
        t += Duration::from_millis(16);
    }
    let last_frame = t - Duration::from_millis(16);
    assert_eq!(metrics.total_frames(), 121);
    let fps = metrics.fps_at(last_frame);
    assert!((fps - 62.5).abs() < 0.01, "expected ~62.5 FPS, got {fps}");

    // Idle past 1 second drops FPS back to 0.0.
    assert_eq!(
        metrics.fps_at(last_frame + Duration::from_millis(1001)),
        0.0
    );

    // Multi-output FPS reports per-output rate (~62.5 FPS), NOT 2x summed (~125 FPS).
    let mut multi = StageMetrics::with_start(t0);
    let mut mt = t0;
    for _ in 0..60 {
        multi.record_output_frame(OutputId(1), mt, Duration::from_micros(1500));
        multi.record_output_frame(OutputId(2), mt, Duration::from_micros(1500));
        mt += Duration::from_millis(16);
    }
    let mlast = mt - Duration::from_millis(16);
    let mfps = multi.fps_at(mlast);
    assert!(
        (mfps - 62.5).abs() < 0.1,
        "two 62.5 Hz outputs must report ~62.5 FPS, got {mfps}"
    );
}

#[test]
fn rolling_fps_handles_zero_span_and_out_of_order_ticks_safely() {
    let t0 = Instant::now();
    let mut metrics = StageMetrics::with_start(t0);
    metrics.record_frame_tick(t0 + Duration::from_millis(100));
    metrics.record_frame_tick(t0 + Duration::from_millis(100));
    // Zero span must stay finite (0.0), never infinity or NaN.
    let fps = metrics.fps_at(t0 + Duration::from_millis(100));
    assert!(fps.is_finite() && fps == 0.0);

    // Earlier timestamp still increments total_frames without breaking ordering.
    metrics.record_frame_tick(t0);
    assert_eq!(metrics.total_frames(), 3);
}

#[test]
fn parse_proc_statm_handles_valid_and_invalid_inputs() {
    // 4 KiB pages: 2560 resident pages = 10,240 KiB (10 MiB).
    assert_eq!(
        parse_proc_statm_rss_kib("10000 2560 1200 100 0 800 0\n", 4096),
        Some(10_240)
    );
    // 16 KiB pages (Apple/ARM64 kernels): 100 resident pages = 1,600 KiB.
    assert_eq!(
        parse_proc_statm_rss_kib("500 100 50 10 0 40 0", 16_384),
        Some(1_600)
    );
    // Zero pages is valid.
    assert_eq!(parse_proc_statm_rss_kib("10 0 0 0 0 0 0", 4096), Some(0));
    // Invalid/truncated strings and zero page size return None.
    assert_eq!(parse_proc_statm_rss_kib("", 4096), None);
    assert_eq!(parse_proc_statm_rss_kib("12345", 4096), None);
    assert_eq!(parse_proc_statm_rss_kib("12345 not_a_num 0", 4096), None);
    assert_eq!(parse_proc_statm_rss_kib("12345 100 0", 0), None);
}

#[test]
fn real_process_rss_kib_and_cpu_ms_are_readable_on_unix() {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let rss = read_process_rss_kib().expect("RSS should be readable on Linux/macOS");
        assert!(rss > 0, "expected positive RSS KiB, got {rss}");
    }
    #[cfg(unix)]
    {
        let cpu = read_process_cpu_ms().expect("process CPU ms should be readable on Unix");
        assert!(cpu.is_finite() && cpu >= 0.0, "got cpu_ms={cpu}");
    }
}

#[test]
fn inspect_snapshot_serializes_expected_schema() {
    let t0 = Instant::now();
    let mut metrics = StageMetrics::with_start(t0);
    metrics.record_rendered_frame(t0 + Duration::from_millis(100), Duration::from_millis(2));
    metrics.record_rendered_frame(t0 + Duration::from_millis(120), Duration::from_millis(4));

    let snap = metrics.snapshot_at(
        t0 + Duration::from_millis(120),
        InspectInputs {
            window_count: 3,
            output_count: 1,
            workspace_count: 2,
            providers: ProviderCounts {
                terminal: 2,
                agent_chat: 0,
                scene3d: 0,
                wayland: 1,
                external_ring: 0,
                remote_stream: 0,
                remote_media: 0,
            },
            gpu_textures: 4,
            dmabuf_enabled: true,
            dmabuf_frames: 42,
            shm_frames: 7,
            tracked_apps: 1,
            cached_apps: 128,
            adapters: vec!["fleet".to_owned()],
        },
    );

    let val = serde_json::to_value(&snap).expect("serialize InspectSnapshot");
    assert!((val["uptime_secs"].as_f64().unwrap() - 0.12).abs() < 1e-6);
    assert_eq!(val["total_frames"].as_u64(), Some(2));
    assert!((val["fps"].as_f64().unwrap() - 50.0).abs() < 0.01);
    assert!((val["render_ms_p50"].as_f64().unwrap() - 2.0).abs() < 1e-6);
    assert!((val["render_ms_p95"].as_f64().unwrap() - 4.0).abs() < 1e-6);
    assert!((val["render_ms_max"].as_f64().unwrap() - 4.0).abs() < 1e-6);
    assert!((val["render_ms_avg"].as_f64().unwrap() - 3.0).abs() < 1e-6);
    assert_eq!(val["window_count"].as_u64(), Some(3));
    assert_eq!(val["output_count"].as_u64(), Some(1));
    assert_eq!(val["workspace_count"].as_u64(), Some(2));
    assert_eq!(val["providers"]["terminal"].as_u64(), Some(2));
    assert_eq!(val["providers"]["wayland"].as_u64(), Some(1));
    assert_eq!(val["gpu_textures"].as_u64(), Some(4));
    assert_eq!(val["dmabuf_enabled"].as_bool(), Some(true));
    assert_eq!(val["dmabuf_frames"].as_u64(), Some(42));
    assert_eq!(val["shm_frames"].as_u64(), Some(7));
    assert_eq!(val["tracked_apps"].as_u64(), Some(1));
    assert_eq!(val["cached_apps"].as_u64(), Some(128));
    assert_eq!(val["adapters"], serde_json::json!(["fleet"]));
    assert_eq!(val["jank20_count"].as_u64(), Some(0));
    assert!(val["phases"].is_object());
    for phase in PHASE_NAMES {
        assert!(val["phases"][phase].is_object(), "missing phase {phase}");
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    assert!(val["rss_kib"].as_u64().unwrap_or(0) > 0);
}

#[test]
fn seven_phase_percentiles_jank_worst_frame_and_reset() {
    let t0 = Instant::now();
    let mut metrics = StageMetrics::with_start(t0);

    // Record 100 frames with ascending phase durations + 3 jank frames (`dt_ms > 20.0`).
    for i in 1..=100u64 {
        let f = i as f64;
        let phases = FramePhases {
            tick_ms: f * 0.1,
            providers_ms: f * 0.2,
            hud_build_ms: f * 0.05,
            acquire_ms: 8.0, // vsync wait excluded from cpu_work_ms
            compose_ms: f * 0.5,
            present_ms: f * 0.05,
            gpu_release_ms: f * 0.1,
            dt_ms: if i > 97 { 25.0 } else { 16.0 },
            after_idle: false,
            refresh_ms: 0.0,
        };
        // Verify cpu_work_ms excludes acquire_ms while wall_ms includes it.
        assert!((phases.cpu_work_ms() - f).abs() < 1e-9);
        assert!((phases.total_ms() - f).abs() < 1e-9);
        assert!((phases.wall_ms() - (f + 8.0)).abs() < 1e-9);

        metrics.record_output_frame_phases(OutputId(1), t0 + Duration::from_millis(i * 16), phases);
    }

    assert_eq!(metrics.phase_sample_count(), 100);
    assert_eq!(metrics.jank20_count(), 3);

    let phases = metrics.phase_stats();
    assert_eq!(phases.len(), 7);
    let compose = phases["compose"];
    assert!((compose.p50_ms - 25.0).abs() < 1e-9);
    assert!((compose.p95_ms - 47.5).abs() < 1e-9);
    assert!((compose.max_ms - 50.0).abs() < 1e-9);
    assert!((compose.avg_ms - 25.25).abs() < 1e-9);

    let acquire = phases["acquire"];
    assert!((acquire.p50_ms - 8.0).abs() < 1e-9);
    assert!((acquire.max_ms - 8.0).abs() < 1e-9);

    let worst = metrics.worst_frame().expect("worst frame recorded");
    assert_eq!(worst.frame_index, 100);
    assert!((worst.cpu_work_ms - 100.0).abs() < 1e-9);

    // sample_frames(reset=false, include_raw=true) returns full ring without clearing.
    let dump = metrics.sample_frames(false, true);
    assert_eq!(dump.sample_count, 100);
    assert_eq!(dump.capacity, SAMPLE_CAPACITY);
    assert_eq!(dump.jank20_count, 3);
    assert_eq!(dump.raw.as_ref().map(Vec::len), Some(100));
    assert!(!dump.reset);

    // sample_frames(reset=true, include_raw=false) returns summary, omits raw, and clears ring.
    let cleared = metrics.sample_frames(true, false);
    assert_eq!(cleared.sample_count, 100);
    assert!(cleared.reset);
    assert!(cleared.raw.is_none());

    assert_eq!(metrics.phase_sample_count(), 0);
    assert_eq!(metrics.jank20_count(), 0);
    assert_eq!(metrics.worst_frame(), None);
    let after = metrics.sample_frames(false, true);
    assert_eq!(after.sample_count, 0);
    assert_eq!(after.raw, Some(Vec::new()));
    assert_eq!(after.worst_frame, None);
}

#[test]
fn phase_ring_caps_at_sample_capacity_and_sanitizes_non_finite() {
    let mut metrics = StageMetrics::new();
    let total = SAMPLE_CAPACITY + 25;
    for i in 0..total {
        metrics.record_frame_phases(FramePhases {
            tick_ms: if i == total - 3 { f64::NAN } else { 1.0 },
            providers_ms: if i == total - 2 { -5.0 } else { 2.0 },
            hud_build_ms: if i == total - 1 { f64::INFINITY } else { 0.5 },
            acquire_ms: 0.25,
            compose_ms: 3.0,
            present_ms: 0.25,
            gpu_release_ms: 0.1,
            dt_ms: 16.0,
            after_idle: false,
            refresh_ms: 0.0,
        });
    }
    assert_eq!(metrics.phase_sample_count(), SAMPLE_CAPACITY);
    let dump = metrics.sample_frames(false, true);
    let raw = dump.raw.expect("raw samples");
    assert_eq!(raw.len(), SAMPLE_CAPACITY);
    assert_eq!(
        raw.first().unwrap().frame_index,
        26,
        "ring should evict the oldest 25 samples"
    );
    assert_eq!(raw.last().unwrap().frame_index, total as u64);
    for (_, stats) in metrics.phase_stats() {
        assert!(stats.p50_ms.is_finite());
        assert!(stats.p95_ms.is_finite());
        assert!(stats.max_ms.is_finite());
        assert!(stats.avg_ms.is_finite());
    }
}

#[test]
fn idle_pause_frames_do_not_count_as_jank_or_skew_dt_stats() {
    let mut metrics = StageMetrics::new();
    // Fast 1 ms frame woken after a 500 ms idle pause: not jank, excluded from continuous dt.
    metrics.record_frame_phases(FramePhases {
        tick_ms: 0.2,
        providers_ms: 0.2,
        hud_build_ms: 0.1,
        acquire_ms: 0.1,
        compose_ms: 0.3,
        present_ms: 0.1,
        gpu_release_ms: 0.0,
        dt_ms: 500.0,
        after_idle: true,
        refresh_ms: 0.0,
    });
    assert_eq!(metrics.jank20_count(), 0);
    // Continuous 16 ms frame contributes to dt percentiles.
    metrics.record_frame_phases(FramePhases {
        compose_ms: 2.0,
        dt_ms: 16.0,
        after_idle: false,
        ..FramePhases::default()
    });
    let dump = metrics.sample_frames(false, false);
    assert_eq!(dump.jank20_count, 0);
    assert!((dump.dt.max_ms - 16.0).abs() < 1e-9);
    // An isolated idle-woken frame whose actual render work exceeds 20 ms STILL counts as jank.
    metrics.record_frame_phases(FramePhases {
        compose_ms: 25.0,
        dt_ms: 500.0,
        after_idle: true,
        ..FramePhases::default()
    });
    assert_eq!(metrics.jank20_count(), 1);
}

#[test]
fn wake_hz_tracks_rolling_window_and_decays_to_zero() {
    let t0 = Instant::now();
    let mut metrics = StageMetrics::with_start(t0);
    assert_eq!(metrics.wake_hz_at(t0), 0.0);

    for i in 0..10u64 {
        metrics.record_wake(t0 + Duration::from_millis(i * 100));
    }
    assert!((metrics.wake_hz_at(t0 + Duration::from_millis(950)) - 10.0).abs() < 1e-9);
    assert_eq!(metrics.wake_hz_at(t0 + Duration::from_millis(2000)), 0.0);
}

#[test]
fn build_perf_hud_model_and_extended_snapshot_populate_vram_and_notices() {
    let t0 = Instant::now();
    let mut metrics = StageMetrics::with_start(t0);
    let mut t = t0;
    for i in 0..10u64 {
        metrics.record_wake(t);
        metrics.record_output_frame_phases(
            OutputId(1),
            t,
            FramePhases {
                tick_ms: 0.4,
                providers_ms: 0.8,
                hud_build_ms: 0.3,
                acquire_ms: 5.0,
                compose_ms: 1.5 + (i as f64) * 0.1,
                present_ms: 0.2,
                gpu_release_ms: 0.1,
                dt_ms: if i == 5 { 24.0 } else { 16.0 },
                after_idle: false,
                refresh_ms: 0.0,
            },
        );
        t += Duration::from_millis(16);
    }
    let now = t - Duration::from_millis(16);

    let inputs = InspectInputs {
        window_count: 5,
        output_count: 2,
        workspace_count: 3,
        gpu_textures: 9,
        dmabuf_frames: 120,
        shm_frames: 14,
        ..InspectInputs::default()
    };
    let mut gpu_passes_ms = BTreeMap::new();
    gpu_passes_ms.insert("world".to_owned(), 1.25);
    gpu_passes_ms.insert("hud".to_owned(), 0.35);
    let mut shader_errors = BTreeMap::new();
    shader_errors.insert(
        "shapes".to_owned(),
        format!(
            "┌─ stage_shapes.wgsl:42:7 expected `;` {}\nsecond line",
            "─".repeat(80)
        ),
    );
    let telemetry = InspectTelemetry {
        compose_stats: ComposeStats {
            draws: 18,
            shape_instances: 64,
            missing_textures: 2,
            ..ComposeStats::default()
        },
        gpu_memory: GpuMemoryStats {
            owned_texture_bytes: 16 * 1024 * 1024,
            total_tracked_bytes: 24 * 1024 * 1024,
            ..GpuMemoryStats::default()
        },
        device_memory: Some(DeviceMemory {
            heap_bytes: 32 * 1024 * 1024 * 1024,
            budget_bytes: 28 * 1024 * 1024 * 1024,
            usage_bytes: 512 * 1024 * 1024,
        }),
        gpu_passes_ms,
        config_gen: 7,
        shader_gen: 4,
        shader_errors,
        config_error: Some("wm.gap must be finite and >= 0".to_owned()),
        ..InspectTelemetry::default()
    };

    let hud = metrics.build_perf_hud_model_at(now, &inputs, &telemetry);
    assert!(hud.fps.is_finite() && hud.fps > 50.0);
    assert!(hud.frame_p50_ms.is_finite() && hud.frame_p50_ms > 0.0);
    assert!(hud.frame_p95_ms >= hud.frame_p50_ms);
    assert!(hud.frame_max_ms >= hud.frame_p95_ms);
    assert_eq!(hud.jank20, 1);
    assert!((hud.wake_hz - 10.0).abs() < 1e-9);
    assert_eq!(hud.phase_ms.len(), 7);
    assert_eq!(hud.gpu_passes_ms.len(), 2);
    assert!(hud.rss_mib.is_finite());
    assert!((hud.vram_used_mib.unwrap() - 512.0).abs() < 1e-6);
    assert!((hud.vram_budget_mib.unwrap() - 28.0 * 1024.0).abs() < 1e-3);
    assert_eq!(hud.window_count, 5);
    assert_eq!(hud.gpu_textures, 9);
    assert_eq!(hud.dmabuf_frames, 120);
    assert_eq!(hud.shm_frames, 14);
    assert_eq!(hud.config_gen, 7);
    assert_eq!(hud.shader_gen, 4);
    assert_eq!(hud.notices.len(), 3);
    assert!(hud.notices[0].0.starts_with("config: "));
    assert!(hud.notices[1].0.starts_with("shader shapes: "));
    assert!(hud.notices[1].0.ends_with("..."));
    assert!(hud.notices[1].0.len() <= 120);
    assert_eq!(hud.notices[2].0, "missing textures: 2");

    // Snapshot with telemetry carries VRAM, generations, errors, and compose/GPU memory stats.
    let snap = metrics.snapshot_at_with_telemetry(now, inputs, telemetry);
    assert_eq!(snap.vram_usage_bytes, Some(512 * 1024 * 1024));
    assert_eq!(snap.vram_budget_bytes, Some(28 * 1024 * 1024 * 1024));
    assert_eq!(snap.vram_heap_bytes, Some(32 * 1024 * 1024 * 1024));
    assert_eq!(snap.config_gen, 7);
    assert_eq!(snap.shader_gen, 4);
    assert_eq!(snap.compose_stats.draws, 18);
    assert_eq!(snap.gpu_memory.total_tracked_bytes, 24 * 1024 * 1024);
    assert_eq!(snap.shader_errors.len(), 1);
    assert!(snap.config_error.is_some());
    #[cfg(target_os = "linux")]
    assert!(snap.host_mem_available_bytes.unwrap_or(0) > 0);
}

#[test]
fn inspect_snapshot_carries_plugin_template_and_probe_fields() {
    let metrics = StageMetrics::new();
    let empty = serde_json::to_value(metrics.snapshot(InspectInputs::default())).unwrap();
    assert_eq!(empty["plugin_gen"], 0);
    assert_eq!(empty["plugin_generations_loaded"], 0);
    assert!(empty["plugin_error"].is_null());
    assert_eq!(empty["template_count"], 0);
    assert_eq!(empty["active_probes"], serde_json::json!([]));

    let snap = metrics.snapshot_with_telemetry(
        InspectInputs::default(),
        InspectTelemetry {
            plugin_gen: 5,
            plugin_generations_loaded: 4,
            plugin_error: Some("rolled back".to_owned()),
            template_count: 2,
            active_probes: vec![probe("p1", ProbeSeverity::Error, true)],
            ..InspectTelemetry::default()
        },
    );
    let val = serde_json::to_value(snap).unwrap();
    assert_eq!(val["plugin_gen"], 5);
    assert_eq!(val["plugin_generations_loaded"], 4);
    assert_eq!(val["plugin_error"], "rolled back");
    assert_eq!(val["template_count"], 2);
    assert_eq!(val["active_probes"][0]["id"], "p1");
    assert_eq!(val["active_probes"][0]["severity"], "error");
}

#[test]
fn perf_hud_notices_cover_plugin_errors_reload_warning_and_probes() {
    let metrics = StageMetrics::new();
    let notices = |telemetry: InspectTelemetry| {
        metrics
            .build_perf_hud_model(&InspectInputs::default(), &telemetry)
            .notices
    };
    assert!(notices(InspectTelemetry::default()).is_empty());
    assert!(notices(InspectTelemetry {
        plugin_error: Some("  ".to_owned()),
        plugin_generations_loaded: MAX_GENERATIONS_WARN - 1,
        active_probes: vec![probe("idle", ProbeSeverity::Error, false)],
        ..InspectTelemetry::default()
    })
    .is_empty());

    let got = notices(InspectTelemetry {
        plugin_error: Some("bad abi\nbacktrace".to_owned()),
        plugin_generations_loaded: MAX_GENERATIONS_WARN,
        active_probes: vec![
            probe("i", ProbeSeverity::Info, true),
            probe("w1", ProbeSeverity::Warn, true),
            probe("off", ProbeSeverity::Error, false),
            probe("e", ProbeSeverity::Error, true),
            probe("w2", ProbeSeverity::Warn, true),
        ],
        ..InspectTelemetry::default()
    });
    let want: Vec<(String, [f32; 4])> = [
        ("plugin: bad abi", NOTICE_ERROR_COLOR),
        ("plugin reloads: 256 (restart soon)", NOTICE_WARN_COLOR),
        ("probe: e label", NOTICE_ERROR_COLOR),
        ("probe: w1 label", NOTICE_WARN_COLOR),
        ("probe: w2 label", NOTICE_WARN_COLOR),
        ("probe: i label", NOTICE_INFO_COLOR),
    ]
    .map(|(t, c)| (t.to_owned(), c))
    .to_vec();
    assert_eq!(got, want);

    let many = notices(InspectTelemetry {
        active_probes: (0..MAX_PROBE_NOTICES + 3)
            .map(|i| probe(&format!("p{i}"), ProbeSeverity::Info, true))
            .collect(),
        ..InspectTelemetry::default()
    });
    assert_eq!(many.len(), MAX_PROBE_NOTICES + 1);
    assert_eq!(many[MAX_PROBE_NOTICES].0, "+3 more probes");
}

#[test]
fn stage_diagnostics_ring_buffer_cap_notice_lifecycle_and_inspect_json() {
    let mut diag = StageDiagnostics::new(Some("/tmp/state/stage-rs-stage.log".to_owned()));
    assert!(diag.is_empty());
    assert_eq!(diag.log_path(), Some("/tmp/state/stage-rs-stage.log"));
    assert_eq!(diag.last_error(), None);
    assert_eq!(diag.notice(), None);

    // Push 80 events (> 64 cap) and verify FIFO eviction keeps seq 17..=80.
    for i in 1..=80u64 {
        let level = if i == 75 { "error" } else { "info" };
        let seq = diag.record_at(1_000 + i, level, "repo", format!("event #{i}"));
        assert_eq!(seq, i);
    }
    assert_eq!(diag.len(), DIAGNOSTIC_EVENT_CAPACITY);
    let events = diag.recent_events();
    assert_eq!(events.first().unwrap().seq, 17);
    assert_eq!(events.last().unwrap().seq, 80);
    assert_eq!(diag.last_error(), Some("event #75"));

    // Transient HUD notice lifecycle (event-driven, zero timers).
    diag.record_action_error(
        "repo",
        "REPO ERR: this label is intentionally much longer than 28 chars",
        "refusing home dir",
    );
    assert_eq!(diag.last_error(), Some("refusing home dir"));
    let (pill, color) = diag.notice().expect("transient notice must be active");
    assert!(pill.chars().count() <= MAX_TRANSIENT_NOTICE_CHARS);
    assert!(pill.ends_with('…'));
    assert_eq!(color, NOTICE_ACTION_ERROR_COLOR);
    assert!(diag.clear_notice(), "first clear_notice returns true");
    assert_eq!(diag.notice(), None);
    assert!(!diag.clear_notice(), "second clear_notice returns false");

    // InspectSnapshot serializes diagnostic fields and deserializes cleanly from legacy JSON.
    let metrics = StageMetrics::new();
    let snap = metrics.snapshot_with_telemetry(
        InspectInputs::default(),
        InspectTelemetry {
            log_path: diag.log_path().map(str::to_owned),
            last_error: diag.last_error().map(str::to_owned),
            recent_events: diag.recent_events(),
            ..InspectTelemetry::default()
        },
    );
    let mut json = serde_json::to_value(&snap).expect("serialize InspectSnapshot");
    assert_eq!(json["log_path"], "/tmp/state/stage-rs-stage.log");
    assert_eq!(json["last_error"], "refusing home dir");
    assert_eq!(
        json["recent_events"].as_array().unwrap().len(),
        DIAGNOSTIC_EVENT_CAPACITY
    );

    let roundtrip: InspectSnapshot =
        serde_json::from_value(json.clone()).expect("deserialize full InspectSnapshot");
    assert_eq!(roundtrip.log_path, snap.log_path);
    assert_eq!(roundtrip.last_error, snap.last_error);
    assert_eq!(roundtrip.recent_events.len(), DIAGNOSTIC_EVENT_CAPACITY);

    // Backwards-compatibility: strip the new fields and verify #[serde(default)] succeeds.
    let obj = json.as_object_mut().expect("json object");
    obj.remove("log_path");
    obj.remove("last_error");
    obj.remove("recent_events");
    obj.remove("dt_burst");
    obj.remove("overpaced");
    obj.remove("acquire_blocked");
    obj.remove("gated");
    obj.remove("key_to_present");
    obj.remove("cells_to_present");
    let legacy: InspectSnapshot =
        serde_json::from_value(json).expect("legacy InspectSnapshot JSON must deserialize");
    assert_eq!(legacy.log_path, None);
    assert_eq!(legacy.last_error, None);
    assert!(legacy.recent_events.is_empty());
    assert_eq!(legacy.overpaced, 0);
    assert_eq!(legacy.acquire_blocked, 0);
    assert_eq!(legacy.gated, 0);
    assert_eq!(legacy.dt_burst, PhaseStats::default());
    assert_eq!(legacy.key_to_present, LatencyStats::default());
    assert_eq!(legacy.cells_to_present, LatencyStats::default());
}

#[test]
fn pacing_telemetry_tracks_dt_burst_overpaced_acquire_blocked_gated_and_reset() {
    let mut metrics = StageMetrics::new();
    let r60 = 1000.0 / 60.0;
    let r120 = 1000.0 / 120.0;

    // 1. First frame (dt_ms == 0.0): excluded from dt_burst and NOT overpaced.
    metrics.record_frame_phases(FramePhases {
        compose_ms: 1.0,
        acquire_ms: 0.2,
        dt_ms: 0.0,
        after_idle: true,
        refresh_ms: r60,
        ..FramePhases::default()
    });
    // 2. Idle wake after 500 ms pause: excluded from dt_burst (> 2*r60), not jank (wall <= 20).
    metrics.record_frame_phases(FramePhases {
        compose_ms: 1.0,
        acquire_ms: 0.2,
        dt_ms: 500.0,
        after_idle: true,
        refresh_ms: r60,
        ..FramePhases::default()
    });
    // 3. Normal event-driven streaming frame on 60 Hz: included in dt_burst even with after_idle=true.
    metrics.record_frame_phases(FramePhases {
        compose_ms: 1.5,
        acquire_ms: 0.3,
        dt_ms: 16.6,
        after_idle: true,
        refresh_ms: r60,
        ..FramePhases::default()
    });
    // 4. Overpaced double-present + blocked acquire (0.56 ms < 8.33 ms, 25.7 ms > 4.17 ms).
    //    Also wall_ms = 26.7 > 20 -> keeps after_idle jank20 semantics intact!
    metrics.record_frame_phases(FramePhases {
        compose_ms: 1.0,
        acquire_ms: 25.7,
        dt_ms: 0.56,
        after_idle: true,
        refresh_ms: r60,
        ..FramePhases::default()
    });
    // 5. 120 Hz output: dt=6.0 ms (>= 4.17 ms -> NOT overpaced, <= 16.67 ms -> IN dt_burst),
    //    acquire=3.0 ms (> 2.08 ms -> acquire_blocked).
    metrics.record_frame_phases(FramePhases {
        compose_ms: 1.0,
        acquire_ms: 3.0,
        dt_ms: 6.0,
        after_idle: true,
        refresh_ms: r120,
        ..FramePhases::default()
    });
    // 6. 120 Hz overpaced frame: dt=3.0 ms (< 4.17 ms -> overpaced), acquire=0.2 ms (not blocked).
    metrics.record_frame_phases(FramePhases {
        compose_ms: 1.0,
        acquire_ms: 0.2,
        dt_ms: 3.0,
        after_idle: true,
        refresh_ms: r120,
        ..FramePhases::default()
    });
    // 7. 120 Hz 20 ms gap (> 2 * 8.33 = 16.67 ms): excluded from dt_burst.
    metrics.record_frame_phases(FramePhases {
        compose_ms: 1.0,
        acquire_ms: 0.2,
        dt_ms: 20.0,
        after_idle: true,
        refresh_ms: r120,
        ..FramePhases::default()
    });

    metrics.record_gated_redraw();
    metrics.record_gated_redraws(3);

    // dt_burst samples sorted: [0.56, 3.0, 6.0, 16.6] (n=4 -> p50 idx 1 = 3.0, p95/max = 16.6).
    let dump = metrics.sample_frames(false, false);
    assert_eq!(dump.jank20_count, 1, "after_idle wall_ms jank preserved");
    assert_eq!(dump.overpaced, 2, "0.56ms@60Hz + 3.0ms@120Hz");
    assert_eq!(dump.acquire_blocked, 2, "25.7ms@60Hz + 3.0ms@120Hz");
    assert_eq!(dump.gated, 4);
    assert!((dump.dt_burst.p50_ms - 3.0).abs() < 1e-9);
    assert!((dump.dt_burst.p95_ms - 16.6).abs() < 1e-9);
    assert!((dump.dt_burst.max_ms - 16.6).abs() < 1e-9);
    assert_eq!(
        dump.dt,
        PhaseStats::default(),
        "all frames had after_idle=true"
    );
    assert_eq!(dump.latency_basis, LATENCY_BASIS_QUEUE_PRESENT);

    // InspectSnapshot carries the same counters & percentiles.
    let snap = metrics.snapshot(InspectInputs::default());
    assert_eq!(snap.overpaced, 2);
    assert_eq!(snap.acquire_blocked, 2);
    assert_eq!(snap.gated, 4);
    assert_eq!(snap.dt_burst, dump.dt_burst);

    // sample_frames(reset=true, ...) returns the pre-reset counts and clears them.
    let cleared = metrics.sample_frames(true, false);
    assert_eq!(cleared.overpaced, 2);
    assert_eq!(cleared.acquire_blocked, 2);
    assert_eq!(cleared.gated, 4);
    let after = metrics.sample_frames(false, false);
    assert_eq!(after.overpaced, 0);
    assert_eq!(after.acquire_blocked, 0);
    assert_eq!(after.gated, 0);
    assert_eq!(after.dt_burst, PhaseStats::default());
}

#[test]
fn latency_rings_compute_percentiles_cap_at_64_and_ignore_invalid() {
    let mut metrics = StageMetrics::new();
    assert_eq!(metrics.key_to_present_stats(), LatencyStats::default());
    assert_eq!(metrics.cells_to_present_stats(), LatencyStats::default());

    // Invalid values are ignored.
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.5] {
        metrics.record_key_to_present_ms(bad);
        metrics.record_cells_to_present_ms(bad);
    }
    assert_eq!(metrics.key_to_present_stats().sample_count, 0);
    assert_eq!(metrics.cells_to_present_stats().sample_count, 0);

    // Push 80 samples (1..=80): ring keeps the newest 64 (17..=80).
    for i in 1..=80u32 {
        metrics.record_key_to_present_ms(f64::from(i));
        metrics.record_cells_to_present_ms(f64::from(i) * 0.5);
    }
    let key = metrics.key_to_present_stats();
    assert_eq!(key.sample_count, LATENCY_CAPACITY);
    // Sorted 17..=80 (64 items): rank 50% = 32 -> idx 31 -> 17+31 = 48;
    // rank 95% = ceil(64*95/100) = 61 -> idx 60 -> 17+60 = 77; max = 80.
    assert!((key.p50_ms - 48.0).abs() < 1e-9);
    assert!((key.p95_ms - 77.0).abs() < 1e-9);
    assert!((key.max_ms - 80.0).abs() < 1e-9);

    let cells = metrics.cells_to_present_stats();
    assert_eq!(cells.sample_count, LATENCY_CAPACITY);
    assert!((cells.p50_ms - 24.0).abs() < 1e-9);
    assert!((cells.p95_ms - 38.5).abs() < 1e-9);
    assert!((cells.max_ms - 40.0).abs() < 1e-9);

    // Exposed in both SampleFramesPayload and InspectSnapshot, cleared on reset.
    let snap = metrics.snapshot(InspectInputs::default());
    assert_eq!(snap.key_to_present, key);
    assert_eq!(snap.cells_to_present, cells);

    let dump = metrics.sample_frames(true, false);
    assert_eq!(dump.key_to_present, key);
    assert_eq!(dump.cells_to_present, cells);
    assert_eq!(metrics.key_to_present_stats(), LatencyStats::default());
    assert_eq!(metrics.cells_to_present_stats(), LatencyStats::default());
}
