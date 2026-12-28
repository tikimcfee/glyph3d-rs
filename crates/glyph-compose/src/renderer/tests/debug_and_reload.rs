//! Atomic WGSL hot-reload, debug overlays, GPU memory/plan introspection, profiler timings,
//! TBDR empty-pass elisions, and idle zero-upload invariants.

use super::*;

/// The built-in shapes shader with its output colour channels swapped (valid, visibly different).
fn tinted_shapes_wgsl() -> String {
    let src = STAGE_SHAPES_WGSL.replace(
        "    return vec4<f32>(rgb * c.a, c.a);",
        "    return vec4<f32>(rgb.bgr * c.a, c.a);",
    );
    assert_ne!(src, STAGE_SHAPES_WGSL, "tint edit must land");
    src
}

#[test]
fn gpu_shader_reload_commits_or_rolls_back_atomically_across_two_formats() {
    const SURFACE: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8UnormSrgb;
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, SURFACE);
    with_debug_scene(ortho_camera(), |frame| {
        let base_rgba = render_format(&mut comp, &gpu, OFFSCREEN_FORMAT, frame);
        let base_bgra = render_format(&mut comp, &gpu, SURFACE, frame);
        assert_eq!(
            comp.stage_pipelines.by_format.len(),
            2,
            "two active formats"
        );
        let both = |comp: &mut StageCompositor| {
            (
                render_format(comp, &gpu, OFFSCREEN_FORMAT, frame),
                render_format(comp, &gpu, SURFACE, frame),
            )
        };
        assert_eq!(
            both(&mut comp),
            (base_rgba.clone(), base_bgra.clone()),
            "deterministic"
        );

        // 1. Syntax error: refused by naga before the device sees it.
        let err = comp
            .reload_shader(&gpu.device, StageShaderKind::Shapes, "fn vs_shape( {")
            .unwrap_err();
        assert!(err.contains("parse error"), "{err}");
        assert_eq!(both(&mut comp), (base_rgba.clone(), base_bgra.clone()));

        // 2. Draw uniform of the wrong size: refused by the ABI check.
        let short = STAGE_SHAPES_WGSL
            .replace("    params: vec4<f32>,\n};", "};")
            .replace("draw.params", "draw.color");
        let err = comp
            .reload_shader(&gpu.device, StageShaderKind::Shapes, &short)
            .unwrap_err();
        assert!(err.contains("240 bytes"), "{err}");
        assert_eq!(both(&mut comp), (base_rgba.clone(), base_bgra.clone()));

        // 3. Valid WGSL that only the GPU pipeline validation refuses (a vertex input no buffer
        //    provides): the error scope catches it and nothing is swapped in either format.
        let unfed = STAGE_SHAPES_WGSL.replace(
            "    @location(4) corners: u32,\n};",
            "    @location(4) corners: u32,\n    @location(9) unfed: vec4<f32>,\n};",
        );
        assert_ne!(unfed, STAGE_SHAPES_WGSL);
        let err = comp
            .reload_shader(&gpu.device, StageShaderKind::Shapes, &unfed)
            .unwrap_err();
        assert!(err.contains("GPU pipeline validation failed"), "{err}");
        assert_eq!(both(&mut comp), (base_rgba.clone(), base_bgra.clone()));

        // 4. A valid tint: committed to both formats.
        let report = comp
            .reload_shader(&gpu.device, StageShaderKind::Shapes, &tinted_shapes_wgsl())
            .expect("tinted shader reloads");
        assert_eq!(report.shader, StageShaderKind::Shapes);
        assert_eq!(report.formats_rebuilt, 2);
        assert!(report.compile_ms.is_finite() && report.compile_ms >= 0.0);
        let (tinted_rgba, tinted_bgra) = both(&mut comp);
        assert!(differing_pixels(&tinted_rgba, &base_rgba) > 1000);
        assert!(differing_pixels(&tinted_bgra, &base_bgra) > 1000);

        // 5. Reset to the built-in: byte-identical to the baseline again.
        let report = comp
            .reset_shader(&gpu.device, StageShaderKind::Shapes)
            .expect("reset");
        assert_eq!(report.formats_rebuilt, 2);
        assert_eq!(both(&mut comp), (base_rgba, base_bgra));

        // The other kinds reload their own built-ins cleanly too.
        for kind in [StageShaderKind::Quad, StageShaderKind::Cells] {
            comp.reset_shader(&gpu.device, kind)
                .unwrap_or_else(|e| panic!("{kind:?}: {e}"));
        }
    });
}

#[test]
fn gpu_debug_overlays_change_pixels_and_turning_them_off_restores_the_frame() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    for cam in [ortho_camera(), perspective_camera()] {
        with_debug_scene(cam, |frame| {
            let mode = cam.projection;
            comp.set_debug_overlay(DebugOverlayFlags::default());
            let base = comp.render_to_rgba(&gpu, W, H, frame);
            let base_draws = comp.stats().draws;
            let single = [
                DebugOverlayFlags {
                    overdraw: true,
                    ..Default::default()
                },
                DebugOverlayFlags {
                    wireframe_bounds: true,
                    ..Default::default()
                },
                DebugOverlayFlags {
                    hit_boxes: true,
                    ..Default::default()
                },
                DebugOverlayFlags {
                    clip_boxes: true,
                    ..Default::default()
                },
            ];
            for flags in single {
                comp.set_debug_overlay(flags);
                let buf = comp.render_to_rgba(&gpu, W, H, frame);
                let n = differing_pixels(&buf, &base);
                assert!(n > 200, "{mode:?} {flags:?}: only {n} pixels changed");
                if !flags.overdraw {
                    assert!(comp.stats().draws > base_draws, "{mode:?} {flags:?}");
                }
            }
            let all = DebugOverlayFlags {
                overdraw: true,
                wireframe_bounds: true,
                hit_boxes: true,
                clip_boxes: true,
                ..Default::default()
            };
            comp.set_debug_overlay(all);
            let lit = comp.render_to_rgba(&gpu, W, H, frame);
            dump(&format!("debug-overlays-{mode:?}"), &lit);
            assert!(differing_pixels(&lit, &base) > 1000, "{mode:?}");
            comp.set_debug_overlay(DebugOverlayFlags::default());
            assert_eq!(
                comp.render_to_rgba(&gpu, W, H, frame),
                base,
                "{mode:?}: overlays off must restore the frame byte for byte"
            );
        });
    }

    // Overdraw heat accumulates: where the UI button sits on its slab (panel + button) the heat
    // is brighter than where only the panel draws (clear of the HUD badge).
    with_debug_scene(ortho_camera(), |frame| {
        comp.set_debug_overlay(DebugOverlayFlags {
            overdraw: true,
            ..Default::default()
        });
        let heat = comp.render_to_rgba(&gpu, W, H, frame);
        dump("overdraw-heat", &heat);
        let sc = scene();
        let title_h = title_bar().size.1;
        let (bx, by) = slab_px(&ortho_camera(), sc.term, Vec2::new(60.0, title_h + 40.0));
        let (px, py) = slab_px(&ortho_camera(), sc.term, Vec2::new(100.0, title_h + 100.0));
        let (button, panel) = (pixel(&heat, bx, by), pixel(&heat, px, py));
        assert!(
            panel[0] > 0 && button[0] > panel[0],
            "button {button:?} panel {panel:?}"
        );

        // A reload rebuilds the debug variant too: change the heat constant, see it.
        let hotter = STAGE_SHAPES_WGSL.replace(
            "vec4<f32>(0.10, 0.035, 0.012, 0.10)",
            "vec4<f32>(0.02, 0.30, 0.012, 0.10)",
        );
        assert_ne!(hotter, STAGE_SHAPES_WGSL);
        comp.reload_shader(&gpu.device, StageShaderKind::Shapes, &hotter)
            .expect("hotter heat");
        let green_heat = comp.render_to_rgba(&gpu, W, H, frame);
        let g = pixel(&green_heat, px, py);
        assert!(
            g[1] > g[0],
            "{g:?}: the overdraw pipeline still runs the old module"
        );
        comp.reset_shader(&gpu.device, StageShaderKind::Shapes)
            .expect("reset");
        assert_eq!(comp.render_to_rgba(&gpu, W, H, frame), heat);
        comp.set_debug_overlay(DebugOverlayFlags::default());
    });
}

#[test]
fn gpu_memory_stats_and_last_plan_describe_what_was_drawn() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    assert!(comp.inspect_last_plan().is_none());
    assert!(comp.last_gpu_passes_ms().is_empty());
    comp.register_texture(TEXTURE_ID, green_texture(&gpu));
    let frame_px = glyph_port::PixelFrame {
        width: 32,
        height: 16,
        stride: 32 * 4,
        format: glyph_port::PixelFormat::Rgba8,
        premultiplied: false,
        data: vec![255; 32 * 16 * 4],
    };
    assert!(comp.upload_pixel_frame(&gpu, 99, &frame_px));

    assert_full_scene(&mut comp, &gpu, ortho_camera());
    let mem = comp.gpu_memory_stats();
    assert_eq!(mem.owned_texture_count, 1, "{mem:?}");
    assert_eq!(mem.owned_texture_bytes, 32 * 16 * 4, "{mem:?}");
    assert_eq!(mem.imported_texture_count, 1, "{mem:?}");
    assert_eq!(mem.terminal_cache_count, 1, "{mem:?}");
    assert!(mem.terminal_buffer_bytes >= 16 * 1024, "{mem:?}");
    assert!(mem.frame_buffer_bytes >= 2 * 64 * 1024, "{mem:?}");
    assert!(mem.atlas_texture_bytes > 0, "{mem:?}");
    assert_eq!(
        mem.total_tracked_bytes,
        mem.owned_texture_bytes
            + mem.terminal_buffer_bytes
            + mem.frame_buffer_bytes
            + mem.atlas_texture_bytes
    );

    let dump = comp.inspect_last_plan().expect("a plan after a render");
    assert_eq!(dump.viewport_px, [W, H]);
    assert_eq!(dump.projection, CameraProjection::Ortho);
    assert_eq!(dump.stats, comp.stats());
    let term = dump
        .draws
        .iter()
        .find(|d| d.kind == "terminal")
        .expect("terminal draw");
    assert_eq!(term.pass, "world");
    assert_eq!(term.instance_count, dump.stats.terminal_instances);
    assert!(term.has_clip);
    let quad = dump.draws.iter().find(|d| d.kind == "quad").expect("quad");
    assert_eq!(quad.texture_id, Some(TEXTURE_ID));
    assert!(!quad.has_clip);
    assert!(dump
        .draws
        .iter()
        .any(|d| d.pass == "hud" && d.kind == "shapes"));
    assert!(dump.draws.iter().all(|d| d.draw_slot < dump.stats.draws));
    assert_eq!(
        (dump.hud_rects, dump.hud_texts, dump.hud_hit_boxes),
        (2, 1, 0)
    );
    // No profiler on the test device: nothing recorded, nothing panicked.
    assert!(comp.last_gpu_passes_ms().is_empty());
}

#[test]
fn live_gpu_profiler_records_stage_world_and_stage_hud_and_disables_cleanly() {
    let mut gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    comp.register_texture(TEXTURE_ID, green_texture(&gpu));
    let enabled = gpu.enable_profiler();
    if !gpu
        .device
        .features()
        .contains(wgpu::Features::TIMESTAMP_QUERY)
    {
        assert!(!enabled);
        return;
    }
    assert!(enabled, "TIMESTAMP_QUERY device must enable profiler");
    comp.set_debug_overlay(DebugOverlayFlags {
        gpu_timestamps: true,
        ..DebugOverlayFlags::default()
    });
    // Render several frames so at least one profiled frame resolves from the GPU queue.
    let mut passes = BTreeMap::new();
    for _ in 0..4 {
        assert_full_scene(&mut comp, &gpu, ortho_camera());
        let _ = gpu.device.poll(wgpu::PollType::wait_indefinitely());
        passes = comp.last_gpu_passes_ms();
        if passes.contains_key("stage_world") && passes.contains_key("stage_hud") {
            break;
        }
    }
    assert!(
        passes.contains_key("stage_world") && passes.contains_key("stage_hud"),
        "expected stage_world and stage_hud GPU pass timings, got {passes:?}"
    );
    assert!(
        passes["stage_world"] > 0.0,
        "stage_world hardware timestamp must be strictly positive, got {:?}",
        passes["stage_world"]
    );
    for (label, ms) in &passes {
        assert!(ms.is_finite() && *ms >= 0.0, "{label}: {ms}");
    }

    // Offscreen scaled capture must preserve onscreen stats/last_dump and not panic on oversized dim.
    let before_stats = comp.stats();
    let before_dump = comp.inspect_last_plan();
    let cam = ortho_camera();
    let empty_frame = ComposeFrame {
        output_id: OutputId(1),
        camera: cam,
        clear_color: [0.0, 0.0, 0.0, 1.0],
        windows: &[],
        hud_layers: &[],
        drag_hint: None,
        glyph_mode: None,
    };
    let cap = comp
        .try_render_to_rgba_scaled(&gpu, 64, 48, 2.0, &empty_frame)
        .expect("try_render_to_rgba_scaled succeeds");
    assert_eq!(cap.len(), 64 * 48 * 4);
    assert_eq!(comp.stats(), before_stats);
    assert_eq!(comp.inspect_last_plan(), before_dump);
    assert!(
        comp.try_render_to_rgba_scaled(&gpu, u32::MAX, 64, 1.0, &empty_frame)
            .is_err(),
        "oversized capture must return Err instead of panicking"
    );

    // Turning gpu_timestamps off clears cached pass timings and drops the profiler cleanly.
    comp.set_debug_overlay(DebugOverlayFlags::default());
    gpu.disable_profiler();
    assert!(!gpu.is_profiler_enabled());
    assert!(comp.last_gpu_passes_ms().is_empty());
}

#[test]
fn gpu_stage1_tbdr_elisions_skip_redundant_shapes_and_empty_passes() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    let theme = glyph_ui::ThemeTokens {
        radius_md: 0.0,
        border_subtle: glyph_ui::Color::rgba(0.0, 0.0, 0.0, 0.0),
        ..Default::default()
    };
    comp.set_theme(theme);

    let screen = terminal_screen();
    let cell_size = (10.0f32, 20.0f32);
    let bw = f32::from(screen.cols) * cell_size.0;
    let bh = f32::from(screen.rows) * cell_size.1;
    let win = WindowDraw {
        id: WindowId(51),
        transform: Transform3D::from_translation(Vec3::new(0.0, 0.0, 0.0)),
        bounds: Bounds3D::flat(bw, bh),
        clip: None,
        focused: false,
        urgent: false,
        floating: false,
        kill_arm_progress: 0.0,
        opacity: 1.0,
        title_bar: None,
        content: WindowContent::Terminal {
            screen: &screen,
            cell_size,
            cursor_visible: false,
            cursor_focused: true,
            selection: None,
        },
        overlays: &[],
        glyph_mode: None,
    };
    let cam = StageCamera {
        target: Vec3::new(bw * 0.5, -bh * 0.5, 0.0),
        ..StageCamera::default()
    };
    let frame = ComposeFrame {
        output_id: OutputId(1),
        camera: cam,
        clear_color: [0.0, 0.0, 0.0, 1.0],
        windows: &[win],
        hud_layers: &[],
        drag_hint: None,
        glyph_mode: None,
    };
    let px_elided = comp.render_to_rgba(&gpu, bw as u32, bh as u32, &frame);
    let stats_elided = comp.stats();
    assert_eq!(
        stats_elided.shape_instances, 0,
        "opaque rectangular terminal with alpha=0 border must emit 0 shape instances, got {stats_elided:?}"
    );
    let dump = comp.inspect_last_plan().expect("plan recorded");
    assert!(
        dump.draws.iter().all(|d| d.pass == "world"),
        "world-only frame must emit no hud draws: {:?}",
        dump.draws
    );

    // Compare against a 1px non-zero radius so the backing panel renders: interior pixels match.
    let mut rounded_theme = comp.theme().clone();
    rounded_theme.radius_md = 1.0;
    comp.set_theme(rounded_theme);
    let px_panel = comp.render_to_rgba(&gpu, bw as u32, bh as u32, &frame);
    assert_eq!(comp.stats().shape_instances, 1);
    let tw = bw as usize;
    let th = bh as usize;
    let idx = ((th / 2) * tw + (tw / 2)) * 4;
    assert_eq!(
        &px_elided[idx..idx + 4],
        &px_panel[idx..idx + 4],
        "elided terminal interior must match"
    );

    // HUD-only frame clears directly in stage_hud and renders the HUD layer cleanly.
    let hud_dl = hud_list();
    let hud_frame = ComposeFrame {
        output_id: OutputId(1),
        camera: ortho_camera(),
        clear_color: [0.2, 0.4, 0.6, 1.0],
        windows: &[],
        hud_layers: &[HudLayerDraw {
            layer_id: LayerSurfaceId(7),
            rect: Rect2D::new(0.0, 0.0, W as f32, 24.0),
            draw_list: &hud_dl,
        }],
        drag_hint: None,
        glyph_mode: None,
    };
    let px_hud = comp.render_to_rgba(&gpu, W, H, &hud_frame);
    let bg_px = pixel(&px_hud, W / 2, 12);
    assert!(
        bg_px[2] > bg_px[0] && bg_px[2] > 120,
        "HUD-only pass must still apply frame clear_color: {bg_px:?}"
    );
    let bar_px = pixel(&px_hud, W / 2, H - 10);
    assert!(
        bar_px[0] > 200 && bar_px[2] > 200 && bar_px[1] < 20,
        "HUD bottom bar must draw magenta on top of cleared target: {bar_px:?}"
    );
}

#[test]
fn gpu_cells_shader_reload_commits_tinted_unified_shader_and_resets_cleanly() {
    const SURFACE: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8UnormSrgb;
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, SURFACE);

    let mut hud = UiDrawList::new(W as f32, H as f32);
    hud.texts.push(UiText {
        pos: [16.0, 24.0],
        text: "HOT RELOAD CELLS".to_owned(),
        color: [1.0, 0.2, 0.1, 1.0],
        font_px: 32.0,
        max_width: None,
        z: 0.1,
    });
    let hud_layers = [HudLayerDraw {
        layer_id: LayerSurfaceId(306),
        rect: Rect2D::new(0.0, 0.0, W as f32, H as f32),
        draw_list: &hud,
    }];
    let frame = ComposeFrame {
        output_id: OutputId(1),
        camera: ortho_camera(),
        clear_color: CLEAR,
        windows: &[],
        hud_layers: &hud_layers,
        drag_hint: None,
        glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
    };

    let base_rgba = render_format(&mut comp, &gpu, OFFSCREEN_FORMAT, &frame);
    let base_bgra = render_format(&mut comp, &gpu, SURFACE, &frame);
    assert!(comp.stage_pipelines.cells_override.is_none());

    // Tint the unified `glyph_field_derived.wgsl` foreground output channels (red -> blue).
    let tinted = GLYPH_FIELD_DERIVED_WGSL.replace(
        "let fg_rgb = srgb_to_output(in.color_alpha.rgb) * fg_alpha;",
        "let fg_rgb = srgb_to_output(in.color_alpha.bgr) * fg_alpha;",
    );
    assert_ne!(tinted, GLYPH_FIELD_DERIVED_WGSL, "tint edit must land");
    let report = comp
        .reload_shader(&gpu.device, StageShaderKind::Cells, &tinted)
        .expect("tinted unified cells shader reloads");
    assert_eq!(report.shader, StageShaderKind::Cells);
    assert_eq!(report.formats_rebuilt, 2);
    assert!(comp.stage_pipelines.cells_override.is_some());

    let tinted_rgba = render_format(&mut comp, &gpu, OFFSCREEN_FORMAT, &frame);
    let tinted_bgra = render_format(&mut comp, &gpu, SURFACE, &frame);
    assert!(differing_pixels(&tinted_rgba, &base_rgba) > 400);
    assert!(differing_pixels(&tinted_bgra, &base_bgra) > 400);

    // Toggling GLES 3.1 downlevel mode while a `Cells` override is active must lazily re-lower
    // the override module instead of building a GLES pipeline against the desktop module.
    comp.set_gles_downlevel(true);
    let tinted_gles_rgba = render_format(&mut comp, &gpu, OFFSCREEN_FORMAT, &frame);
    let max_diff = tinted_gles_rgba
        .iter()
        .zip(tinted_rgba.iter())
        .map(|(a, b)| a.abs_diff(*b))
        .max()
        .unwrap_or(0);
    assert!(
        max_diff <= 1,
        "GLES downlevel tinted cells diverged from desktop by {max_diff} (expected <= 1 LSB)"
    );
    comp.set_gles_downlevel(false);
    assert_eq!(
        render_format(&mut comp, &gpu, OFFSCREEN_FORMAT, &frame),
        tinted_rgba
    );

    // Reset returns to sharing `shared_pipelines` and restores byte-identical output.
    let reset = comp
        .reset_shader(&gpu.device, StageShaderKind::Cells)
        .expect("reset cells shader");
    assert_eq!(reset.formats_rebuilt, 2);
    assert!(comp.stage_pipelines.cells_override.is_none());
    assert_eq!(
        render_format(&mut comp, &gpu, OFFSCREEN_FORMAT, &frame),
        base_rgba
    );
    assert_eq!(render_format(&mut comp, &gpu, SURFACE, &frame), base_bgra);
}

#[test]
fn gpu_idle_frame_zero_upload_bytes_borrowed_dump_and_memory_accounting() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

    let screen = terminal_screen();
    let hud_dl = hud_list();
    let transform = Transform3D::from_translation(Vec3::new(40.0, -40.0, 0.0));
    let bounds = Bounds3D::flat(280.0, 180.0);
    let win = WindowDraw {
        id: WindowId(701),
        transform,
        bounds,
        clip: Some(ClipBox::from_slab(transform, bounds)),
        focused: true,
        urgent: false,
        floating: false,
        kill_arm_progress: 0.0,
        opacity: 1.0,
        title_bar: None,
        content: WindowContent::Terminal {
            screen: &screen,
            cell_size: (10.0, 20.0),
            cursor_visible: true,
            cursor_focused: true,
            selection: None,
        },
        overlays: &[],
        glyph_mode: None,
    };
    let hud_layer = HudLayerDraw {
        layer_id: LayerSurfaceId(701),
        rect: Rect2D::new(0.0, 0.0, W as f32, H as f32),
        draw_list: &hud_dl,
    };

    let windows = [win];
    let hud_layers = [hud_layer];

    for (mode, gles) in [
        (GlyphRenderMode::AnalyticSlug, false),
        (GlyphRenderMode::CachedAtlas, false),
        (GlyphRenderMode::AnalyticSlug, true),
    ] {
        comp.set_gles_downlevel(gles);
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: ortho_camera(),
            clear_color: CLEAR,
            windows: &windows,
            hud_layers: &hud_layers,
            drag_hint: None,
            glyph_mode: Some(mode),
        };
        let px1 = comp.render_to_rgba(&gpu, W, H, &frame);
        let px2 = comp.render_to_rgba(&gpu, W, H, &frame);
        assert_eq!(
            px1, px2,
            "{mode:?} gles={gles}: idle frame must match bit-exact"
        );
        assert_eq!(
            comp.last_frame_upload_bytes(),
            0,
            "{mode:?} gles={gles}: unchanged idle frame must upload 0 frame bytes"
        );
        assert_eq!(
            comp.last_terminal_fills_upload_bytes(),
            0,
            "{mode:?} gles={gles}: idle frame must upload 0 terminal fill bytes"
        );
        assert_eq!(
            comp.last_terminal_cached_upload_bytes(),
            0,
            "{mode:?} gles={gles}: idle frame must upload 0 terminal cached bytes"
        );
        let sync = comp.last_terminal_sync_stats();
        assert_eq!(
            sync.slot_bytes_uploaded + sync.item_bytes_uploaded + sync.override_bytes_uploaded,
            0,
            "{mode:?} gles={gles}: idle frame must upload 0 field sync bytes"
        );

        let dump = comp.inspect_last_plan().expect("scene dump");
        assert!(!dump.draws.is_empty());
        for slot in &dump.draws {
            assert!(
                matches!(slot.pass, Cow::Borrowed(_)) && matches!(slot.kind, Cow::Borrowed(_)),
                "SceneDrawSlot must borrow static strings without allocating: {slot:?}"
            );
        }

        let mem = comp.gpu_memory_stats();
        assert_eq!(
            mem.total_tracked_bytes,
            mem.owned_texture_bytes
                + mem.terminal_buffer_bytes
                + mem.frame_buffer_bytes
                + mem.atlas_texture_bytes
        );
        assert!(mem.frame_buffer_bytes > 0 && mem.terminal_buffer_bytes > 0);
    }
    comp.set_gles_downlevel(false);
}
