//! Multi-target `render_batch` submits, duplicate terminal-id splitting, mid-batch glyph-cache
//! wrap recovery, and back-to-back glyph bake ring-slot rotation.

use super::*;

#[test]
fn gpu_render_batch_multi_target_matches_individual_renders_desktop_and_gles() {
    let gpu = glyph_gpu::gpu::test_device::context();

    let make_target = |label: &str, w: u32, h: u32| {
        let color = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: OFFSCREEN_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let color_view = color.create_view(&Default::default());
        let depth_view = glyph_gpu::create_depth(&gpu.device, STAGE_DEPTH_FORMAT, w, h);
        (color, color_view, depth_view, w, h)
    };

    // Pass 0: HUD bar (CachedAtlas text + rect)
    let mut hud0 = UiDrawList::new(320.0, 48.0);
    hud0.rects.push(glyph_ui::UiRect {
        rect: [4.0, 4.0, 312.0, 40.0],
        fill: [0.12, 0.18, 0.28, 1.0],
        border: [0.4, 0.7, 1.0, 1.0],
        border_width: 2.0,
        radius: 6.0,
        corners: 0,
        z: 0.0,
    });
    hud0.texts.push(UiText {
        pos: [16.0, 14.0],
        text: "HUD BATCH 60FPS 🔥".to_owned(),
        color: [0.95, 0.96, 1.0, 1.0],
        font_px: 18.0,
        max_width: None,
        z: 0.2,
    });

    // Pass 1: Dock bar (different dimensions & CachedAtlas text)
    let mut dock1 = UiDrawList::new(320.0, 64.0);
    dock1.rects.push(glyph_ui::UiRect {
        rect: [8.0, 8.0, 120.0, 48.0],
        fill: [0.15, 0.45, 0.22, 1.0],
        border: [0.8, 0.95, 0.85, 1.0],
        border_width: 2.0,
        radius: 8.0,
        corners: 0,
        z: 0.0,
    });
    dock1.texts.push(UiText {
        pos: [22.0, 22.0],
        text: "SEND NOW".to_owned(),
        color: [1.0, 1.0, 1.0, 1.0],
        font_px: 20.0,
        max_width: None,
        z: 0.2,
    });

    // Pass 2: Scroll tile (AnalyticSlug text over white e-ink background)
    let mut tile2 = UiDrawList::new(256.0, 96.0);
    tile2.texts.push(UiText {
        pos: [10.0, 12.0],
        text: "Chat tile message ⚡".to_owned(),
        color: [0.05, 0.05, 0.08, 1.0],
        font_px: 20.0,
        max_width: None,
        z: 0.1,
    });

    // Pass 3: Live terminal with ASCII + emoji in CachedAtlas
    let cell_size = (10.0f32, 18.0f32);
    let mut screen = Screen::new(24, 6);
    screen.default_bg = rgb(14, 18, 26);
    screen.default_fg = rgb(230, 240, 250);
    screen.cursor.visible = false;
    let st_fg = screen.push_resolved_style(screen.default_fg, 0, 0, 0);
    for (c, ch) in "termd live batch".chars().enumerate() {
        screen.row_mut(0)[c] = Cell {
            content: ch as u32,
            style: st_fg,
            ..Cell::BLANK
        };
    }
    screen.row_mut(2)[2] = Cell {
        content: '🚀' as u32,
        style: st_fg,
        width: 2,
        ..Cell::BLANK
    };
    screen.row_mut(2)[3] = Cell {
        content: 0,
        style: st_fg,
        width: 0,
        ..Cell::BLANK
    };
    screen.touch_row(0);
    screen.touch_row(2);

    // Pass 4: Overlay composited over Pass 0 (`preserve_background = true`)
    let mut overlay4 = UiDrawList::new(320.0, 48.0);
    overlay4.rects.push(glyph_ui::UiRect {
        rect: [260.0, 8.0, 48.0, 32.0],
        fill: [0.9, 0.2, 0.2, 1.0],
        border: [1.0, 1.0, 1.0, 1.0],
        border_width: 1.0,
        radius: 4.0,
        corners: 0,
        z: 0.5,
    });

    for gles_downlevel in [false, true] {
        let mut comp_ref = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
        let mut comp_batch = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
        comp_ref.set_gles_downlevel(gles_downlevel);
        comp_batch.set_gles_downlevel(gles_downlevel);

        let ref_t0 = make_target("ref_hud", 320, 48);
        let ref_t1 = make_target("ref_dock", 320, 64);
        let ref_t2 = make_target("ref_tile", 256, 96);
        let ref_t3 = make_target("ref_term", 240, 108);

        let bat_t0 = make_target("bat_hud", 320, 48);
        let bat_t1 = make_target("bat_dock", 320, 64);
        let bat_t2 = make_target("bat_tile", 256, 96);
        let bat_t3 = make_target("bat_term", 240, 108);

        let hud0_layer = [HudLayerDraw {
            layer_id: LayerSurfaceId(410),
            rect: Rect2D::new(0.0, 0.0, 320.0, 48.0),
            draw_list: &hud0,
        }];
        let dock1_layer = [HudLayerDraw {
            layer_id: LayerSurfaceId(411),
            rect: Rect2D::new(0.0, 0.0, 320.0, 64.0),
            draw_list: &dock1,
        }];
        let tile2_layer = [HudLayerDraw {
            layer_id: LayerSurfaceId(412),
            rect: Rect2D::new(0.0, 0.0, 256.0, 96.0),
            draw_list: &tile2,
        }];
        let overlay4_layer = [HudLayerDraw {
            layer_id: LayerSurfaceId(414),
            rect: Rect2D::new(0.0, 0.0, 320.0, 48.0),
            draw_list: &overlay4,
        }];
        let term_win = [WindowDraw {
            id: WindowId(413),
            transform: Transform3D::from_translation(Vec3::ZERO),
            bounds: Bounds3D::flat(240.0, 108.0),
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
            glyph_mode: Some(GlyphRenderMode::CachedAtlas),
        }];

        let f0 = ComposeFrame {
            output_id: OutputId(1),
            camera: StageCamera {
                target: Vec3::new(160.0, -24.0, 0.0),
                ..StageCamera::default()
            },
            clear_color: [0.05, 0.06, 0.08, 1.0],
            windows: &[],
            hud_layers: &hud0_layer,
            drag_hint: None,
            glyph_mode: Some(GlyphRenderMode::CachedAtlas),
        };
        let f1 = ComposeFrame {
            output_id: OutputId(2),
            camera: StageCamera {
                target: Vec3::new(160.0, -32.0, 0.0),
                ..StageCamera::default()
            },
            clear_color: [0.95, 0.95, 0.95, 1.0],
            windows: &[],
            hud_layers: &dock1_layer,
            drag_hint: None,
            glyph_mode: Some(GlyphRenderMode::CachedAtlas),
        };
        let f2 = ComposeFrame {
            output_id: OutputId(3),
            camera: StageCamera {
                target: Vec3::new(128.0, -48.0, 0.0),
                ..StageCamera::default()
            },
            clear_color: [1.0, 1.0, 1.0, 1.0],
            windows: &[],
            hud_layers: &tile2_layer,
            drag_hint: None,
            glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
        };
        let f3 = ComposeFrame {
            output_id: OutputId(4),
            camera: StageCamera {
                target: Vec3::new(120.0, -54.0, 0.0),
                ..StageCamera::default()
            },
            clear_color: [0.02, 0.02, 0.03, 1.0],
            windows: &term_win,
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: Some(GlyphRenderMode::CachedAtlas),
        };
        let f4 = ComposeFrame {
            output_id: OutputId(5),
            camera: StageCamera {
                target: Vec3::new(160.0, -24.0, 0.0),
                ..StageCamera::default()
            },
            clear_color: [0.0, 0.0, 0.0, 1.0],
            windows: &[],
            hud_layers: &overlay4_layer,
            drag_hint: None,
            glyph_mode: Some(GlyphRenderMode::CachedAtlas),
        };

        fn target_of(
            t: &(
                wgpu::Texture,
                wgpu::TextureView,
                wgpu::TextureView,
                u32,
                u32,
            ),
        ) -> StageTarget<'_> {
            StageTarget {
                color_view: &t.1,
                depth_view: &t.2,
                color_format: OFFSCREEN_FORMAT,
                width: t.3,
                height: t.4,
                scale_factor: 1.0,
            }
        }

        // Reference: individual serial renders with wait between them.
        comp_ref.render(&gpu, target_of(&ref_t0), &f0);
        comp_ref.render(&gpu, target_of(&ref_t1), &f1);
        comp_ref.render(&gpu, target_of(&ref_t2), &f2);
        comp_ref.render(&gpu, target_of(&ref_t3), &f3);
        comp_ref.render_over_background(&gpu, target_of(&ref_t0), &f4);

        // Batched: all 5 passes in ONE `render_batch` call, ZERO `device.poll()` in between.
        let passes = [
            StageBatchPass::new(target_of(&bat_t0), f0),
            StageBatchPass::new(target_of(&bat_t1), f1),
            StageBatchPass::new(target_of(&bat_t2), f2),
            StageBatchPass::new(target_of(&bat_t3), f3),
            StageBatchPass::over_background(target_of(&bat_t0), f4),
        ];
        comp_batch.render_batch(&gpu, &passes);
        assert!(
            comp_batch.frame_slots.len() >= 10,
            "double-buffered ring must hold >= 2x batch passes (got {})",
            comp_batch.frame_slots.len()
        );
        assert!(comp_batch.stats().draws >= 5);
        assert!(comp_batch.stats().glyph_cache_bakes > 0);
        // Back-to-back second batch rotates into the second half of the ring cleanly.
        comp_batch.render_batch(&gpu, &passes);
        assert_eq!(comp_batch.stats().glyph_cache_bakes, 0);

        for (name, ref_t, bat_t) in [
            ("hud+overlay", &ref_t0.0, &bat_t0.0),
            ("dock", &ref_t1.0, &bat_t1.0),
            ("tile", &ref_t2.0, &bat_t2.0),
            ("term", &ref_t3.0, &bat_t3.0),
        ] {
            let ref_px = read_pixels(&gpu, ref_t).expect("read ref");
            let bat_px = read_pixels(&gpu, bat_t).expect("read bat");
            assert_eq!(
                differing_pixels(&ref_px, &bat_px),
                0,
                "render_batch target '{name}' (gles_downlevel={gles_downlevel}) must match individual renders byte-for-byte"
            );
        }
    }
}

#[test]
fn gpu_render_batch_splits_duplicate_terminal_window_id_without_corruption() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

    let cell_size = (10.0f32, 18.0f32);
    let mut screen_red = Screen::new(16, 2);
    screen_red.default_bg = rgb(10, 10, 14);
    screen_red.cursor.visible = false;
    let st_red = screen_red.push_resolved_style(rgb(255, 40, 40), 0, 0, 0);
    for (c, ch) in "RED TERMINAL".chars().enumerate() {
        screen_red.row_mut(0)[c] = Cell {
            content: ch as u32,
            style: st_red,
            ..Cell::BLANK
        };
    }
    screen_red.touch_row(0);

    let mut screen_blue = Screen::new(16, 2);
    screen_blue.default_bg = rgb(10, 10, 14);
    screen_blue.cursor.visible = false;
    let st_blue = screen_blue.push_resolved_style(rgb(40, 120, 255), 0, 0, 0);
    for (c, ch) in "BLUE TERMINAL".chars().enumerate() {
        screen_blue.row_mut(0)[c] = Cell {
            content: ch as u32,
            style: st_blue,
            ..Cell::BLANK
        };
    }
    // Bump `screen_blue` to a distinct generation from `screen_red` so `TermCache` detects the update.
    screen_blue.touch_row(0);
    screen_blue.touch_row(0);

    let make_tex = |label: &str| {
        let color = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: 160,
                height: 36,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: OFFSCREEN_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let color_view = color.create_view(&Default::default());
        let depth_view = glyph_gpu::create_depth(&gpu.device, STAGE_DEPTH_FORMAT, 160, 36);
        (color, color_view, depth_view)
    };
    let ta = make_tex("dup_term_a");
    let tb = make_tex("dup_term_b");

    let shared_id = WindowId(420);
    let win_a = [WindowDraw {
        id: shared_id,
        transform: Transform3D::from_translation(Vec3::ZERO),
        bounds: Bounds3D::flat(160.0, 36.0),
        clip: None,
        focused: false,
        urgent: false,
        floating: false,
        kill_arm_progress: 0.0,
        opacity: 1.0,
        title_bar: None,
        content: WindowContent::Terminal {
            screen: &screen_red,
            cell_size,
            cursor_visible: false,
            cursor_focused: true,
            selection: None,
        },
        overlays: &[],
        glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
    }];
    let win_b = [WindowDraw {
        id: shared_id,
        transform: Transform3D::from_translation(Vec3::ZERO),
        bounds: Bounds3D::flat(160.0, 36.0),
        clip: None,
        focused: false,
        urgent: false,
        floating: false,
        kill_arm_progress: 0.0,
        opacity: 1.0,
        title_bar: None,
        content: WindowContent::Terminal {
            screen: &screen_blue,
            cell_size,
            cursor_visible: false,
            cursor_focused: true,
            selection: None,
        },
        overlays: &[],
        glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
    }];
    let cam = StageCamera {
        target: Vec3::new(80.0, -18.0, 0.0),
        ..StageCamera::default()
    };
    let passes = [
        StageBatchPass::new(
            StageTarget {
                color_view: &ta.1,
                depth_view: &ta.2,
                color_format: OFFSCREEN_FORMAT,
                width: 160,
                height: 36,
                scale_factor: 1.0,
            },
            ComposeFrame {
                output_id: OutputId(1),
                camera: cam,
                clear_color: [0.0, 0.0, 0.0, 1.0],
                windows: &win_a,
                hud_layers: &[],
                drag_hint: None,
                glyph_mode: None,
            },
        ),
        StageBatchPass::new(
            StageTarget {
                color_view: &tb.1,
                depth_view: &tb.2,
                color_format: OFFSCREEN_FORMAT,
                width: 160,
                height: 36,
                scale_factor: 1.0,
            },
            ComposeFrame {
                output_id: OutputId(2),
                camera: cam,
                clear_color: [0.0, 0.0, 0.0, 1.0],
                windows: &win_b,
                hud_layers: &[],
                drag_hint: None,
                glyph_mode: None,
            },
        ),
    ];

    comp.render_batch(&gpu, &passes);
    let px_a = read_pixels(&gpu, &ta.0).expect("read a");
    let px_b = read_pixels(&gpu, &tb.0).expect("read b");

    let red_in_a = px_a
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[0] > 180 && p[2] < 80)
        .count();
    let blue_in_a = px_a
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[2] > 180 && p[0] < 80)
        .count();
    let red_in_b = px_b
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[0] > 180 && p[2] < 80)
        .count();
    let blue_in_b = px_b
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[2] > 180 && p[0] < 80)
        .count();
    assert!(
        red_in_a > 50 && blue_in_a == 0,
        "pass A must stay red: red={red_in_a} blue={blue_in_a}"
    );
    assert!(
        blue_in_b > 50 && red_in_b == 0,
        "pass B must stay blue: red={red_in_b} blue={blue_in_b}"
    );
}

#[test]
fn gpu_render_batch_recovers_cleanly_when_glyph_cache_wraps_mid_batch() {
    use glyph_font::GlyphCacheKey;

    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp_ref = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    let mut comp_batch = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

    // Ensure the lazy coverage atlas exists, then pre-fill shelves so Pass 0 fits in the last
    // remaining space and Pass 1 overflows and triggers a mid-batch epoch wrap + full replan.
    comp_batch.ensure_glyph_cache(&gpu);
    if let Some(cache) = comp_batch.glyph_cache.as_mut() {
        cache.atlas.clear();
        // Pad = 2*gutter (gutter = 1) -> 128x62 tiles pack exact 8x16 = 128 (0 px right slack,
        // 32 px bottom slack < 44 px glyphs), leaving exact 256 px on the final shelf so Pass 0
        // fits and Pass 1 overflows and wraps.
        let cols = usize::from(cache.atlas.width()) / 128;
        let rows = usize::from(cache.atlas.height()) / 62;
        let cap = cols * rows;
        for i in 0..cap.saturating_sub(2) {
            let _ = cache.atlas.get_or_insert(GlyphCacheKey {
                slot: 410_000 + i as u32,
                width_px: 126,
                height_px: 60,
            });
        }
        let _ = cache.atlas.take_bakes();
    }

    let make_tex = |label: &str| {
        let color = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: 320,
                height: 80,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: OFFSCREEN_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let color_view = color.create_view(&Default::default());
        let depth_view = glyph_gpu::create_depth(&gpu.device, STAGE_DEPTH_FORMAT, 320, 80);
        (color, color_view, depth_view)
    };

    let mut hud_a = UiDrawList::new(320.0, 80.0);
    hud_a.texts.push(UiText {
        pos: [12.0, 12.0],
        text: "ALPHA BETA".to_owned(),
        color: [0.95, 0.95, 0.95, 1.0],
        font_px: 44.0,
        max_width: None,
        z: 0.1,
    });
    let mut hud_b = UiDrawList::new(320.0, 80.0);
    hud_b.texts.push(UiText {
        pos: [12.0, 12.0],
        text: "GAMMA DELTA 0123456789".to_owned(),
        color: [0.2, 0.9, 0.4, 1.0],
        font_px: 44.0,
        max_width: None,
        z: 0.1,
    });

    let layer_a = [HudLayerDraw {
        layer_id: LayerSurfaceId(430),
        rect: Rect2D::new(0.0, 0.0, 320.0, 80.0),
        draw_list: &hud_a,
    }];
    let layer_b = [HudLayerDraw {
        layer_id: LayerSurfaceId(431),
        rect: Rect2D::new(0.0, 0.0, 320.0, 80.0),
        draw_list: &hud_b,
    }];
    let cam = StageCamera {
        target: Vec3::new(160.0, -40.0, 0.0),
        ..StageCamera::default()
    };
    let fa = ComposeFrame {
        output_id: OutputId(1),
        camera: cam,
        clear_color: [0.05, 0.05, 0.08, 1.0],
        windows: &[],
        hud_layers: &layer_a,
        drag_hint: None,
        glyph_mode: Some(GlyphRenderMode::CachedAtlas),
    };
    let fb = ComposeFrame {
        output_id: OutputId(2),
        camera: cam,
        clear_color: [0.05, 0.05, 0.08, 1.0],
        windows: &[],
        hud_layers: &layer_b,
        drag_hint: None,
        glyph_mode: Some(GlyphRenderMode::CachedAtlas),
    };

    let ra = make_tex("wrap_ref_a");
    let rb = make_tex("wrap_ref_b");
    let ba = make_tex("wrap_bat_a");
    let bb = make_tex("wrap_bat_b");

    fn tgt(t: &(wgpu::Texture, wgpu::TextureView, wgpu::TextureView)) -> StageTarget<'_> {
        StageTarget {
            color_view: &t.1,
            depth_view: &t.2,
            color_format: OFFSCREEN_FORMAT,
            width: 320,
            height: 80,
            scale_factor: 1.0,
        }
    }

    comp_ref.render(&gpu, tgt(&ra), &fa);
    comp_ref.render(&gpu, tgt(&rb), &fb);

    let epoch_before = comp_batch
        .glyph_cache
        .as_ref()
        .map_or(0, |c| c.atlas.epoch());
    comp_batch.render_batch(
        &gpu,
        &[
            StageBatchPass::new(tgt(&ba), fa),
            StageBatchPass::new(tgt(&bb), fb),
        ],
    );
    let epoch_after = comp_batch
        .glyph_cache
        .as_ref()
        .map_or(0, |c| c.atlas.epoch());
    assert!(
        epoch_after > epoch_before,
        "test must exercise a real mid-batch epoch wrap (before={epoch_before}, after={epoch_after})"
    );

    let px_ra = read_pixels(&gpu, &ra.0).expect("read ra");
    let px_rb = read_pixels(&gpu, &rb.0).expect("read rb");
    let px_ba = read_pixels(&gpu, &ba.0).expect("read ba");
    let px_bb = read_pixels(&gpu, &bb.0).expect("read bb");
    assert_eq!(
        differing_pixels(&px_ra, &px_ba),
        0,
        "pass A must replan cleanly after mid-batch atlas wrap without dropping glyphs"
    );
    assert_eq!(
        differing_pixels(&px_rb, &px_bb),
        0,
        "pass B must render identically after mid-batch atlas wrap"
    );
}

#[test]
fn gpu_back_to_back_glyph_bake_submits_rotate_disjoint_bake_slots_in_gles_and_desktop() {
    let gpu = glyph_gpu::gpu::test_device::context();

    let make_tex = |label: &str| {
        let color = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: 240,
                height: 48,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: OFFSCREEN_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let color_view = color.create_view(&Default::default());
        let depth_view = glyph_gpu::create_depth(&gpu.device, STAGE_DEPTH_FORMAT, 240, 48);
        (color, color_view, depth_view)
    };

    // 4 disjoint glyph sets submitted back-to-back with ZERO waits in between (mirroring
    // startup pre-warm symbols + Frames 1..3 introducing new text on Adreno 509).
    let texts = [
        "▼▲▾▴★▶●○",
        "Unify Terminal",
        "3 pinned · 3 agents",
        "build-host · claude",
    ];
    let cam = StageCamera {
        target: Vec3::new(120.0, -24.0, 0.0),
        ..StageCamera::default()
    };

    for gles_downlevel in [false, true] {
        let mut comp_ref = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
        let mut comp_fast = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
        comp_ref.set_gles_downlevel(gles_downlevel);
        comp_fast.set_gles_downlevel(gles_downlevel);

        let ref_texs: Vec<_> = (0..texts.len())
            .map(|i| make_tex(&format!("bake_ref_{i}")))
            .collect();
        let fast_texs: Vec<_> = (0..texts.len())
            .map(|i| make_tex(&format!("bake_fast_{i}")))
            .collect();

        let lists: Vec<UiDrawList> = texts
            .iter()
            .map(|&s| {
                let mut d = UiDrawList::new(240.0, 48.0);
                d.texts.push(UiText {
                    pos: [10.0, 12.0],
                    text: s.to_owned(),
                    color: [0.05, 0.05, 0.08, 1.0],
                    font_px: 20.0,
                    max_width: None,
                    z: 0.1,
                });
                d
            })
            .collect();

        // Reference: render each with full device drain between submits.
        for (i, list) in lists.iter().enumerate() {
            let layers = [HudLayerDraw {
                layer_id: LayerSurfaceId(450 + i as u64),
                rect: Rect2D::new(0.0, 0.0, 240.0, 48.0),
                draw_list: list,
            }];
            let frame = ComposeFrame {
                output_id: OutputId(1 + i as u64),
                camera: cam,
                clear_color: [1.0, 1.0, 1.0, 1.0],
                windows: &[],
                hud_layers: &layers,
                drag_hint: None,
                glyph_mode: Some(GlyphRenderMode::CachedAtlas),
            };
            comp_ref.render(
                &gpu,
                StageTarget {
                    color_view: &ref_texs[i].1,
                    depth_view: &ref_texs[i].2,
                    color_format: OFFSCREEN_FORMAT,
                    width: 240,
                    height: 48,
                    scale_factor: 1.0,
                },
                &frame,
            );
            let _ = gpu.device.poll(wgpu::PollType::wait_indefinitely());
        }

        // Fast: submit all 4 back-to-back with ZERO waits, verifying every bake rotates slots.
        let mut seen_cursors = Vec::new();
        for (i, list) in lists.iter().enumerate() {
            let layers = [HudLayerDraw {
                layer_id: LayerSurfaceId(460 + i as u64),
                rect: Rect2D::new(0.0, 0.0, 240.0, 48.0),
                draw_list: list,
            }];
            let pass = StageBatchPass::new(
                StageTarget {
                    color_view: &fast_texs[i].1,
                    depth_view: &fast_texs[i].2,
                    color_format: OFFSCREEN_FORMAT,
                    width: 240,
                    height: 48,
                    scale_factor: 1.0,
                },
                ComposeFrame {
                    output_id: OutputId(1 + i as u64),
                    camera: cam,
                    clear_color: [1.0, 1.0, 1.0, 1.0],
                    windows: &[],
                    hud_layers: &layers,
                    drag_hint: None,
                    glyph_mode: Some(GlyphRenderMode::CachedAtlas),
                },
            );
            comp_fast.render_batch(&gpu, &[pass]);
            assert!(
                comp_fast.stats().glyph_cache_bakes > 0,
                "submit {i} must bake new glyphs"
            );
            let cursor = comp_fast
                .glyph_cache
                .as_ref()
                .expect("cache")
                .bake_slot_cursor;
            seen_cursors.push(cursor);
        }
        assert_eq!(
            seen_cursors,
            vec![1, 2, 3, 0],
            "4 consecutive glyph-bake submits must rotate cleanly across all 4 disjoint bake slots"
        );
        if gles_downlevel {
            let cache = comp_fast.glyph_cache.as_ref().expect("cache");
            assert!(
                cache.bake_slots.iter().all(|s| s.gles_bake.is_some()),
                "every rotating bake slot must own its own GLES uniform draw buffer"
            );
        }

        for i in 0..texts.len() {
            let ref_px = read_pixels(&gpu, &ref_texs[i].0).expect("read ref");
            let fast_px = read_pixels(&gpu, &fast_texs[i].0).expect("read fast");
            assert_eq!(
                differing_pixels(&ref_px, &fast_px),
                0,
                "back-to-back bake submit {i} (gles_downlevel={gles_downlevel}) must match settled reference byte-for-byte"
            );
        }
    }
}
