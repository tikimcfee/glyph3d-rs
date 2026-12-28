//! Core scene rendering, oriented/volumetric clip boxes, HUD clip regions, hazard overlay,
//! fontless fallback, and single-pass frame-slot invariants.

use super::*;

#[test]
fn gpu_terminal_quad_and_hud_render_in_ortho_and_perspective() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    assert!(comp.has_font(), "the repo's bundled fonts load");
    comp.register_texture(TEXTURE_ID, green_texture(&gpu));

    assert_full_scene(&mut comp, &gpu, ortho_camera());
    assert_full_scene(&mut comp, &gpu, perspective_camera());
}

/// A window whose clip box is a square rotated 45° about its centre: the card's centre and
/// points along its axes are drawn, its corners are clipped back to the clear colour.
#[test]
fn gpu_oriented_clip_box_clips_a_card_in_ortho_and_perspective() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    let slab = Transform3D::from_translation(Vec3::new(200.0, -80.0, 0.0));
    let bounds = Bounds3D::flat(240.0, 240.0);
    let center_local = Vec2::new(120.0, 120.0);
    let center_world = slab_model(slab).transform_point3(center_local.extend(0.0));
    let half = 80.0;
    let clip = ClipBox {
        world_to_unit: (Mat4::from_translation(center_world)
            * Mat4::from_quat(Quat::from_rotation_z(std::f32::consts::FRAC_PI_4))
            * Mat4::from_scale(Vec3::new(half, half, 16.0)))
        .inverse(),
    };
    let inside = [
        center_local,
        center_local + Vec2::new(90.0, 0.0),
        center_local + Vec2::new(0.0, -90.0),
    ];
    let outside = [
        Vec2::new(14.0, 14.0),
        Vec2::new(226.0, 14.0),
        Vec2::new(226.0, 226.0),
        Vec2::new(14.0, 226.0),
    ];
    for p in inside {
        assert!(clip.contains_world(slab_model(slab).transform_point3(p.extend(0.0))));
    }
    for p in outside {
        assert!(!clip.contains_world(slab_model(slab).transform_point3(p.extend(0.0))));
    }

    for cam in [ortho_camera(), perspective_camera()] {
        for clipped in [false, true] {
            let windows = [WindowDraw {
                id: WindowId(3),
                transform: slab,
                bounds,
                clip: clipped.then_some(clip),
                focused: false,
                urgent: false,
                floating: false,
                kill_arm_progress: 0.0,
                opacity: 1.0,
                title_bar: None,
                content: WindowContent::Placeholder {
                    color: [0.9, 0.8, 0.1, 1.0],
                    label: "",
                },
                overlays: &[],
                glyph_mode: None,
            }];
            let frame = ComposeFrame {
                output_id: OutputId(1),
                camera: cam,
                clear_color: CLEAR,
                windows: &windows,
                hud_layers: &[],
                drag_hint: None,
                glyph_mode: None,
            };
            let buf = comp.render_to_rgba(&gpu, W, H, &frame);
            let mode = cam.projection;
            dump(&format!("clip-{mode:?}-{clipped}"), &buf);
            for p in inside {
                let (x, y) = slab_px(&cam, slab, p);
                let c = pixel(&buf, x, y);
                assert!(
                    c[0] > 200 && c[1] > 180 && c[2] < 80,
                    "{mode:?} clip={clipped}: {p} {c:?}"
                );
            }
            for p in outside {
                let (x, y) = slab_px(&cam, slab, p);
                let c = pixel(&buf, x, y);
                if clipped {
                    assert!(is_clear(c), "{mode:?}: {p} should be clipped, got {c:?}");
                } else {
                    assert!(
                        !is_clear(c),
                        "{mode:?}: {p} drawn without a clip, got {c:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn gpu_volumetric_depth_slab_with_clip_box_renders_content_and_title() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    let view = green_texture(&gpu);
    comp.register_texture(99, view);

    let slab = Transform3D::from_translation(Vec3::new(100.0, -80.0, 0.0));
    let bounds = Bounds3D::volume(240.0, 200.0, 240.0);
    let clip = ClipBox::from_slab(slab, bounds);
    let theme = ThemeTokens::default();
    let title = glyph_ui::build_title_bar(
        &glyph_ui::TitleBarModel {
            window_id: 99,
            title: "repo-3d".to_owned(),
            app_id: "glyph.repo".to_owned(),
            focused: true,
            urgent: false,
            tabs: Vec::new(),
            status_badge: None,
            leading_inset: 0.0,
            ..glyph_ui::TitleBarModel::default()
        },
        bounds.width,
        &theme,
    );

    let windows = [WindowDraw {
        id: WindowId(99),
        transform: slab,
        bounds,
        clip: Some(clip),
        focused: true,
        urgent: false,
        floating: false,
        kill_arm_progress: 0.0,
        opacity: 1.0,
        title_bar: Some(&title),
        content: WindowContent::Texture {
            texture_id: 99,
            size_px: (64, 64),
            expect_px: (64, 64),
            premultiplied: false,
            src_rect: None,
        },
        overlays: &[],
        glyph_mode: None,
    }];
    let cam = ortho_camera();
    let frame = ComposeFrame {
        output_id: OutputId(1),
        camera: cam,
        clear_color: CLEAR,
        windows: &windows,
        hud_layers: &[],
        drag_hint: None,
        glyph_mode: None,
    };
    let buf = comp.render_to_rgba(&gpu, W, H, &frame);
    let (gx, gy) = slab_px(&cam, slab, Vec2::new(40.0, 48.0));
    let c = pixel(&buf, gx, gy);
    assert!(
        c[1] > 180 && c[0] < 60 && c[2] < 60,
        "volumetric depth=240 slab texture must survive its own ClipBox, got {c:?}"
    );
}

#[test]
fn gpu_hazard_overlay_unarmed_or_invalid_progress_is_bit_identical() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    let screen = terminal_screen();
    let title = title_bar();
    let sc = scene();

    let render_with = |comp: &mut StageCompositor, cam: StageCamera, progress: f32| {
        let windows = [WindowDraw {
            id: WindowId(701),
            transform: sc.term,
            bounds: TERM_BOUNDS,
            clip: Some(ClipBox::from_slab(sc.term, TERM_BOUNDS)),
            focused: true,
            urgent: false,
            floating: false,
            kill_arm_progress: progress,
            opacity: 1.0,
            title_bar: Some(&title),
            content: WindowContent::Terminal {
                screen: &screen,
                cell_size: CELL,
                cursor_visible: false,
                cursor_focused: true,
                selection: None,
            },
            overlays: &[],
            glyph_mode: None,
        }];
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: cam,
            clear_color: CLEAR,
            windows: &windows,
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: None,
        };
        let rgba = comp.render_to_rgba(&gpu, W, H, &frame);
        (rgba, comp.stats())
    };

    for cam in [ortho_camera(), perspective_camera()] {
        let (base, base_stats) = render_with(&mut comp, cam, 0.0);
        for inactive in [-0.5_f32, -0.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let (buf, stats) = render_with(&mut comp, cam, inactive);
            assert_eq!(
                buf, base,
                "{:?}: inactive progress {inactive:?} must be bit-identical",
                cam.projection
            );
            assert_eq!(stats.draws, base_stats.draws);
            assert_eq!(stats.shape_instances, base_stats.shape_instances);
        }
    }
}

#[test]
fn gpu_hazard_overlay_renders_diagonal_stripes_countdown_bar_and_keeps_content_readable() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    let screen = terminal_screen();
    let title = title_bar();
    let sc = scene();

    let render_with = |comp: &mut StageCompositor, cam: StageCamera, progress: f32| {
        let windows = [WindowDraw {
            id: WindowId(702),
            transform: sc.term,
            bounds: TERM_BOUNDS,
            clip: Some(ClipBox::from_slab(sc.term, TERM_BOUNDS)),
            focused: true,
            urgent: false,
            floating: false,
            kill_arm_progress: progress,
            opacity: 1.0,
            title_bar: Some(&title),
            content: WindowContent::Terminal {
                screen: &screen,
                cell_size: CELL,
                cursor_visible: false,
                cursor_focused: true,
                selection: None,
            },
            overlays: &[],
            glyph_mode: None,
        }];
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: cam,
            clear_color: CLEAR,
            windows: &windows,
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: None,
        };
        comp.render_to_rgba(&gpu, W, H, &frame)
    };

    for cam in [ortho_camera(), perspective_camera()] {
        let mode = cam.projection;
        let base = render_with(&mut comp, cam, 0.0);
        let base_stats = comp.stats();
        let armed_75 = render_with(&mut comp, cam, 0.75);
        let armed_stats = comp.stats();
        let armed_25 = render_with(&mut comp, cam, 0.25);
        dump(&format!("hazard-75-{mode:?}"), &armed_75);
        dump(&format!("hazard-25-{mode:?}"), &armed_25);

        assert_eq!(armed_stats.draws, base_stats.draws + 1, "{mode:?}");
        assert_eq!(
            armed_stats.shape_instances,
            base_stats.shape_instances + 1,
            "{mode:?}"
        );
        assert!(
            differing_pixels(&armed_75, &base) > 5_000,
            "{mode:?}: armed window must visibly change pixels"
        );
        assert!(
            differing_pixels(&armed_75, &armed_25) > 1_000,
            "{mode:?}: progress change must update stripes and countdown bar"
        );

        // 1. Sample along the top caution border (y = 3.5 px inside the 7 px frame) across x:
        //    must hit BOTH bold amber-yellow stripes and deep charcoal-crimson stripes with
        //    multiple transitions, proving a crisp repeating diagonal stripe pattern.
        let mut amber_hits = 0usize;
        let mut dark_hits = 0usize;
        let mut transitions = 0usize;
        let mut last_bright: Option<bool> = None;
        for step in 0..80 {
            let lx = 20.0 + step as f32 * 2.5;
            let (px, py) = slab_px(&cam, sc.term, Vec2::new(lx, 3.5));
            let c = pixel(&armed_75, px, py);
            let is_amber = c[0] > 180 && c[1] > 120 && c[2] < 70;
            let is_dark = c[0] < 70 && c[1] < 45 && c[2] < 45;
            if is_amber {
                amber_hits += 1;
            }
            if is_dark {
                dark_hits += 1;
            }
            if is_amber || is_dark {
                if let Some(prev) = last_bright {
                    if prev != is_amber {
                        transitions += 1;
                    }
                }
                last_bright = Some(is_amber);
            }
        }
        assert!(
            amber_hits >= 15 && dark_hits >= 15 && transitions >= 4,
            "{mode:?}: expected alternating amber/dark border stripes (amber={amber_hits}, dark={dark_hits}, transitions={transitions})"
        );

        // 2. Verify diagonal tilt: sampling along the left border (x = 3.5 px, varying y) ALSO
        //    alternates between amber and dark stripes!
        let mut left_amber = 0usize;
        let mut left_dark = 0usize;
        for step in 0..45 {
            let ly = 20.0 + step as f32 * 2.5;
            let (px, py) = slab_px(&cam, sc.term, Vec2::new(3.5, ly));
            let c = pixel(&armed_75, px, py);
            if c[0] > 180 && c[1] > 120 && c[2] < 70 {
                left_amber += 1;
            } else if c[0] < 70 && c[1] < 45 && c[2] < 45 {
                left_dark += 1;
            }
        }
        assert!(
            left_amber >= 8 && left_dark >= 8,
            "{mode:?}: expected alternating stripes along left border too (amber={left_amber}, dark={left_dark})"
        );

        // 3. Verify top inner depleting countdown bar (local y = 8.75 px, inside the 7 px border):
        //    at progress=0.75, 50% width is filled (vivid red/amber); at progress=0.25, 50% width
        //    has depleted to the dark track!
        let bar_y = 8.75;
        let (mid_x, mid_y) = slab_px(&cam, sc.term, Vec2::new(TERM_BOUNDS.width * 0.5, bar_y));
        let (left_x, left_y) = slab_px(&cam, sc.term, Vec2::new(30.0, bar_y));
        let (right_x, right_y) = slab_px(&cam, sc.term, Vec2::new(TERM_BOUNDS.width - 30.0, bar_y));
        let mid_75 = pixel(&armed_75, mid_x, mid_y);
        let mid_25 = pixel(&armed_25, mid_x, mid_y);
        let left_25 = pixel(&armed_25, left_x, left_y);
        let right_75 = pixel(&armed_75, right_x, right_y);
        assert!(
            mid_75[0] > 180 && left_25[0] > 180,
            "{mode:?}: filled part of countdown bar must be vivid danger red/amber (mid_75={mid_75:?}, left_25={left_25:?})"
        );
        assert!(
            mid_25[0] < 60 && right_75[0] < 60,
            "{mode:?}: depleted part of countdown bar must be dark track (mid_25={mid_25:?}, right_75={right_75:?})"
        );

        // 4. Verify terminal text inside the armed window remains readable (white "HELLO WORLD"
        //    glyph pixels retain bright luminance above the tinted dark terminal background).
        let title_h = title.size.1;
        let mut max_glyph_luma = 0u16;
        for row in 0..18 {
            for col in 0..100 {
                let (px, py) = slab_px(
                    &cam,
                    sc.term,
                    Vec2::new(14.0 + col as f32, title_h + 2.0 + row as f32),
                );
                let c = pixel(&armed_75, px, py);
                let luma = (u16::from(c[0]) + u16::from(c[1]) + u16::from(c[2])) / 3;
                max_glyph_luma = max_glyph_luma.max(luma);
            }
        }
        let (bg_x, bg_y) = slab_px(
            &cam,
            sc.term,
            Vec2::new(TERM_BOUNDS.width * 0.5, TERM_BOUNDS.height * 0.72),
        );
        let bg = pixel(&armed_75, bg_x, bg_y);
        let bg_luma = (u16::from(bg[0]) + u16::from(bg[1]) + u16::from(bg[2])) / 3;
        assert!(
            max_glyph_luma > bg_luma + 100,
            "{mode:?}: interior terminal text must stay clearly legible over hazard wash (max_glyph_luma={max_glyph_luma}, bg_luma={bg_luma}, bg={bg:?})"
        );

        // 5. Turning kill_arm_progress back to 0.0 restores the baseline frame byte-for-byte.
        assert_eq!(
            render_with(&mut comp, cam, 0.0),
            base,
            "{mode:?}: disarming must restore baseline pixels byte-for-byte"
        );
    }

    // Overdraw debug overlay must still render cleanly over an armed window without error.
    comp.set_debug_overlay(DebugOverlayFlags {
        overdraw: true,
        ..DebugOverlayFlags::default()
    });
    let heat = render_with(&mut comp, ortho_camera(), 0.6);
    let (bx, by) = slab_px(&ortho_camera(), sc.term, Vec2::new(3.5, 3.5));
    assert!(
        pixel(&heat, bx, by)[0] > 0,
        "overdraw heat must register armed hazard border"
    );
    comp.set_debug_overlay(DebugOverlayFlags::default());
}

#[test]
fn gpu_with_font_none_renders_shapes_cleanly_without_panicking() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::with_font(&gpu, OFFSCREEN_FORMAT, None);
    assert!(!comp.has_font());
    assert!(comp.font().is_none());
    assert!(comp.active_family().is_none());
    assert!(!comp.set_font_family("monaspace-neon"));
    assert!(comp.shared_atlas().lock().expect("lock").gpu_bytes() < 256 * 1024);

    let screen = terminal_screen();
    let hud = hud_list();
    let sc = scene();
    let win = WindowDraw {
        id: WindowId(307),
        transform: sc.term,
        bounds: TERM_BOUNDS,
        clip: Some(ClipBox::from_slab(sc.term, TERM_BOUNDS)),
        focused: true,
        urgent: false,
        floating: false,
        kill_arm_progress: 0.0,
        opacity: 1.0,
        title_bar: None,
        content: WindowContent::Terminal {
            screen: &screen,
            cell_size: CELL,
            cursor_visible: true,
            cursor_focused: true,
            selection: None,
        },
        overlays: &[],
        glyph_mode: None,
    };
    let hud_layer = HudLayerDraw {
        layer_id: LayerSurfaceId(307),
        rect: Rect2D::new(0.0, 0.0, W as f32, H as f32),
        draw_list: &hud,
    };
    let frame = ComposeFrame {
        output_id: OutputId(1),
        camera: ortho_camera(),
        clear_color: CLEAR,
        windows: &[win],
        hud_layers: &[hud_layer],
        drag_hint: None,
        glyph_mode: None,
    };
    let px = comp.render_to_rgba(&gpu, W, H, &frame);
    let bar = pixel(&px, W - 20, H - 6);
    assert!(
        bar[0] > 220 && bar[1] < 40 && bar[2] > 220,
        "fontless compositor must still render HUD shapes: {bar:?}"
    );
    assert_eq!(comp.stats().cell_instances, 0);
    assert_eq!(comp.stats().terminal_instances, 0);
}

#[test]
fn gpu_hud_clip_region_clips_shapes_cached_text_and_field_text_on_all_edges() {
    use glyph_ui::{UiClipRegion, UiDrawList, UiRect, UiText};

    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

    // Non-zero layer origin `(40, 30)` + clip rect `[60, 50, 160, 100]` ->
    // screen-space clip bounds `x in [100..260]`, `y in [80..180]`.
    let layer_x = 40.0_f32;
    let layer_y = 30.0_f32;
    let clip_rect = [60.0_f32, 50.0, 160.0, 100.0];
    let sx0 = (layer_x + clip_rect[0]) as u32; // 100
    let sy0 = (layer_y + clip_rect[1]) as u32; // 80
    let sx1 = (layer_x + clip_rect[0] + clip_rect[2]) as u32; // 260
    let sy1 = (layer_y + clip_rect[1] + clip_rect[3]) as u32; // 180

    let mut hud = UiDrawList::new(400.0, 300.0);
    let mut region = UiClipRegion {
        rect: clip_rect,
        rects: Vec::new(),
        texts: Vec::new(),
    };
    // Oversized teal shape extending 40px past ALL four clip edges.
    region.rects.push(UiRect {
        rect: [20.0, 10.0, 240.0, 180.0],
        fill: [0.05, 0.55, 0.70, 1.0],
        border: [0.0; 4],
        border_width: 0.0,
        radius: 0.0,
        corners: 0,
        z: 0.1,
    });
    // Oversized bright white text runs straddling left, right, top, and bottom clip edges.
    for (y, font_px, line) in [
        (40.0, 22.0, "MMMMMMMMMMMMMMMMMMMMMM"),
        (88.0, 24.0, "MMMMMMMMMMMMMMMMMMMMMM"),
        (138.0, 22.0, "MMMMMMMMMMMMMMMMMMMMMM"),
        (72.0, 48.0, "🔥🚀🔥🚀🔥🚀"),
    ] {
        region.texts.push(UiText {
            pos: [16.0, y],
            text: line.to_owned(),
            color: [1.0, 1.0, 1.0, 1.0],
            font_px,
            max_width: None,
            z: 0.25,
        });
    }
    hud.clips.push(region);

    let hud_layers = [HudLayerDraw {
        layer_id: LayerSurfaceId(401),
        rect: Rect2D::new(layer_x, layer_y, 400.0, 300.0),
        draw_list: &hud,
    }];

    // Verify Cached monochrome text (`Cmd::CellsCached`, +Y down clip), Slug/Field text + emoji
    // (`Cmd::FieldText`, +Y up clip), AND GLES 3.1 downlevel `GlesDrawUniform` clip!
    for (glyph_mode, gles) in [
        (GlyphRenderMode::CachedAtlas, false),
        (GlyphRenderMode::AnalyticSlug, false),
        (GlyphRenderMode::AnalyticSlug, true),
    ] {
        comp.set_gles_downlevel(gles);
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: ortho_camera(),
            clear_color: CLEAR,
            windows: &[],
            hud_layers: &hud_layers,
            drag_hint: None,
            glyph_mode: Some(glyph_mode),
        };
        let buf = comp.render_to_rgba(&gpu, W, H, &frame);
        let bg = pixel(&buf, 2, 2);

        // 1. Inside the clip rect, both teal shape pixels AND bright text pixels must appear.
        let mut inside_shape = 0usize;
        let mut inside_bright_text = 0usize;
        for y in (sy0 + 2)..(sy1 - 2) {
            for x in (sx0 + 2)..(sx1 - 2) {
                let p = pixel(&buf, x, y);
                if p[1] > 100 && p[2] > 140 {
                    inside_shape += 1;
                }
                if p[0] > 210 && p[1] > 210 && p[2] > 210 {
                    inside_bright_text += 1;
                }
            }
        }
        assert!(
            inside_shape > 1000,
            "{glyph_mode:?} gles={gles}: expected clipped shape pixels inside region, got {inside_shape}"
        );
        assert!(
            inside_bright_text > 80,
            "{glyph_mode:?} gles={gles}: expected clipped text pixels inside region, got {inside_bright_text}"
        );

        // 2. Outside ALL four clip edges (left, right, top, bottom), ZERO pixels may bleed!
        let mut bleed = 0usize;
        for y in 30..250 {
            for x in 40..360 {
                let outside = x < sx0.saturating_sub(1)
                    || x > sx1 + 1
                    || y < sy0.saturating_sub(1)
                    || y > sy1 + 1;
                if outside && pixel(&buf, x, y) != bg {
                    bleed += 1;
                }
            }
        }
        assert_eq!(
            bleed, 0,
            "{glyph_mode:?} gles={gles}: found {bleed} leaked pixels outside UiClipRegion [{sx0}..{sx1}, {sy0}..{sy1}]"
        );
    }
    comp.set_gles_downlevel(false);
}

/// A card's drop shadow, as the HUD draws it: it darkens the scrim around and below the card,
/// fades to nothing a blur away, never paints over the card, and lies under the card's
/// anti-aliased edge. Each claim is checked against the render it would equal if the shadow
/// were drawn in the wrong place in the one shape draw (before the scrim, after the card).
#[test]
fn gpu_hud_card_shadow_darkens_the_scrim_and_stays_under_its_card() {
    use glyph_ui::{UiDrawList, UiRect};

    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    // The card's bottom edge on a pixel centre (row 260), so that row is half card.
    let card = [200.0_f32, 100.0, 240.0, 160.5];
    let list = |scrim: bool, shadow: bool| {
        let mut dl = UiDrawList::new(VP.0, VP.1);
        if scrim {
            dl.rects.push(UiRect {
                rect: [0.0, 0.0, VP.0, VP.1],
                fill: [0.5, 0.5, 0.5, 0.5],
                border: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                corners: 0,
                z: 0.0,
            });
        }
        dl.rects.push(UiRect {
            rect: card,
            fill: [0.9, 0.9, 0.9, 1.0],
            border: [0.0; 4],
            border_width: 0.0,
            radius: 10.0,
            corners: 0,
            z: 0.10,
        });
        if shadow {
            dl.push_shadow(
                [card[0], card[1] + 6.0, card[2], card[3]],
                [0.0, 0.0, 0.0, 0.44],
                10.0,
                24.0,
                0.04,
            );
        }
        dl
    };
    let mut render = |dl: &UiDrawList| {
        let hud_layers = [HudLayerDraw {
            layer_id: LayerSurfaceId(402),
            rect: Rect2D::new(0.0, 0.0, VP.0, VP.1),
            draw_list: dl,
        }];
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: ortho_camera(),
            clear_color: CLEAR,
            windows: &[],
            hud_layers: &hud_layers,
            drag_hint: None,
            glyph_mode: None,
        };
        comp.render_to_rgba(&gpu, W, H, &frame)
    };
    let luma = |buf: &[u8], x: u32, y: u32| {
        let p = pixel(buf, x, y);
        u32::from(p[0]) + u32::from(p[1]) + u32::from(p[2])
    };
    let full = render(&list(true, true));
    let unshadowed = render(&list(true, false));
    let bare = render(&list(false, true));
    assert_eq!(full.len(), (W * H * 4) as usize);

    let scrim = luma(&unshadowed, 20, 20);
    // Below the card, the shadow darkens the scrim, most near the card, and is gone a blur
    // (24 px) past its box (which ends at 267).
    let column: Vec<u32> = (262..300).map(|y| luma(&full, 320, y)).collect();
    assert!(column[0] + 30 < scrim, "{} vs scrim {scrim}", column[0]);
    assert!(
        column.windows(2).all(|w| w[0] <= w[1]),
        "the shadow lightens away from the card: {column:?}"
    );
    assert_eq!(luma(&full, 320, 296), scrim, "nothing a blur past the box");
    // Beside the card too, less of it, and gone past the blur.
    assert!(luma(&full, 446, 180) < scrim);
    assert_eq!(luma(&full, 470, 180), scrim);

    // The scrim is still under the shadow: drawn before it, not depth-tested away by it.
    assert!(
        luma(&full, 320, 270) > luma(&bare, 320, 270) + 20,
        "with the scrim {} vs without {}",
        luma(&full, 320, 270),
        luma(&bare, 320, 270)
    );
    // The card is untouched by its shadow, and its half-covered bottom row has the shadow
    // under it: drawn before the card, not depth-tested away under the card's edge.
    assert_eq!(pixel(&full, 320, 180), pixel(&unshadowed, 320, 180));
    assert_eq!(pixel(&full, 320, 258), pixel(&unshadowed, 320, 258));
    assert!(
        luma(&full, 320, 260) + 10 < luma(&unshadowed, 320, 260),
        "edge {} with the shadow vs {} without",
        luma(&full, 320, 260),
        luma(&unshadowed, 320, 260)
    );
}

#[test]
fn single_pass_render_keeps_one_frame_slot_and_preserve_state_is_non_intrusive() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    assert_eq!(comp.frame_slots.len(), 1);

    let (w, h) = (64u32, 64u32);
    let color = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("single-slot test color"),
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
    let make_target = || StageTarget {
        color_view: &color_view,
        depth_view: &depth_view,
        color_format: OFFSCREEN_FORMAT,
        width: w,
        height: h,
        scale_factor: 1.0,
    };
    let cam = ortho_camera();
    let frame = ComposeFrame {
        output_id: OutputId(1),
        camera: cam,
        clear_color: [0.1, 0.2, 0.3, 1.0],
        windows: &[],
        hud_layers: &[],
        drag_hint: None,
        glyph_mode: None,
    };

    comp.render(&gpu, make_target(), &frame);
    assert_eq!(
        comp.frame_slots.len(),
        1,
        "single-pass render must keep lazy 1-slot frame_slots allocation"
    );
    let stats_after = comp.stats();
    let index_after = comp.telemetry.render_index;
    let cursor_after = comp.frame_slot_cursor;

    comp.render_inner(&gpu, make_target(), &frame, true, false, Instant::now());
    assert_eq!(comp.frame_slots.len(), 1);
    assert_eq!(comp.stats(), stats_after);
    assert_eq!(comp.telemetry.render_index, index_after);
    assert_eq!(comp.frame_slot_cursor, cursor_after);

    comp.render_batch(&gpu, &[StageBatchPass::new(make_target(), frame)]);
    assert!(
        comp.frame_slots.len() >= 2,
        "render_batch must double-buffer frame_slots for TBDR safety"
    );
}

#[test]
fn gpu_focus_border_width_unclamped_and_unfocused_zero_disables_border() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    let slab = Transform3D::from_translation(Vec3::new(160.0, -100.0, 0.0));
    let bounds = Bounds3D::flat(220.0, 140.0);
    let clip = ClipBox::from_slab(slab, bounds);
    let cam = ortho_camera();

    let render = |comp: &mut StageCompositor, focused: bool| {
        let windows = [WindowDraw {
            id: WindowId(801),
            transform: slab,
            bounds,
            clip: Some(clip),
            focused,
            urgent: false,
            floating: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Placeholder {
                color: [0.15, 0.25, 0.35, 1.0],
                label: "",
            },
            overlays: &[],
            glyph_mode: None,
        }];
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: cam,
            clear_color: [0.0, 0.0, 0.0, 1.0],
            windows: &windows,
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: None,
        };
        comp.render_to_rgba(&gpu, W, H, &frame)
    };

    // (a) Focused border at 4.0px vs 1.0px (with glow disabled so we measure pure border width):
    // 3px outside the left slab edge (x=157, y=170) is bright blue at 4.0px and black at 1.0px.
    let mut narrow = ThemeTokens::dark();
    narrow.radius_md = 0.0;
    narrow.border_focused = glyph_ui::Color::rgba(0.2, 0.6, 1.0, 1.0);
    narrow.focus_border_width = 1.0;
    narrow.focus_glow_width = 0.0;
    comp.set_theme(narrow.clone());
    let px_narrow = render(&mut comp, true);

    let mut wide = narrow.clone();
    wide.focus_border_width = 4.0;
    comp.set_theme(wide);
    let px_wide = render(&mut comp, true);

    // Count bright blue exterior pixels along the mid-height scanline to the left of the slab.
    let blue_span = |buf: &[u8]| {
        (148..160)
            .filter(|&x| {
                let p = pixel(buf, x, 170);
                p[2] > 180
            })
            .count()
    };
    assert_eq!(
        blue_span(&px_narrow),
        1,
        "1.0px focused border should light 1px outside slab"
    );
    assert_eq!(
        blue_span(&px_wide),
        4,
        "4.0px focused border must not clamp to 1.5px; expected 4px outside slab"
    );
    let p_3px_narrow = pixel(&px_narrow, 157, 170);
    let p_3px_wide = pixel(&px_wide, 157, 170);
    assert!(
        p_3px_narrow[2] < 5 && p_3px_wide[2] > 180,
        "3px outside edge: narrow={p_3px_narrow:?}, wide={p_3px_wide:?}"
    );

    // (b) Unfocused border_width = 0.0 genuinely disables unfocused borders.
    let mut zero_unf = ThemeTokens::dark();
    zero_unf.radius_md = 0.0;
    zero_unf.border_subtle = glyph_ui::Color::rgba(0.9, 0.9, 0.9, 1.0);
    zero_unf.border_width = 0.0;
    comp.set_theme(zero_unf.clone());
    let px_zero = render(&mut comp, false);
    assert_eq!(
        pixel(&px_zero, 159, 170),
        [0, 0, 0, 255],
        "unfocused border_width=0.0 must draw zero border outside slab"
    );
    zero_unf.border_width = 3.0;
    comp.set_theme(zero_unf);
    let px_three = render(&mut comp, false);
    assert!(
        pixel(&px_three, 157, 170)[0] > 180,
        "unfocused border_width=3.0 must paint 3px outside slab"
    );
}

#[test]
fn gpu_unfocused_dim_darkens_unfocused_slab_only_in_single_and_batched_paths() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    let cam = ortho_camera();
    let left = Transform3D::from_translation(Vec3::new(40.0, -80.0, 0.0));
    let right = Transform3D::from_translation(Vec3::new(340.0, -80.0, 0.0));
    let bounds = Bounds3D::flat(220.0, 160.0);

    let make_win = |id: u64, transform: Transform3D, focused: bool, urgent: bool| WindowDraw {
        id: WindowId(id),
        transform,
        bounds,
        clip: Some(ClipBox::from_slab(transform, bounds)),
        focused,
        urgent,
        floating: false,
        kill_arm_progress: 0.0,
        opacity: 1.0,
        title_bar: None,
        content: WindowContent::Placeholder {
            color: [0.80, 0.80, 0.80, 1.0],
            label: "",
        },
        overlays: &[],
        glyph_mode: None,
    };

    let luma = |buf: &[u8], x: u32, y: u32| -> u32 {
        let p = pixel(buf, x, y);
        u32::from(p[0]) + u32::from(p[1]) + u32::from(p[2])
    };
    let (lx, ly) = slab_px(&cam, left, Vec2::new(110.0, 80.0));
    let (rx, ry) = slab_px(&cam, right, Vec2::new(110.0, 80.0));

    // Batched path (two disjoint windows: left unfocused, right focused).
    let pair = [
        make_win(811, left, false, false),
        make_win(812, right, true, false),
    ];
    let frame = ComposeFrame {
        output_id: OutputId(1),
        camera: cam,
        clear_color: CLEAR,
        windows: &pair,
        hud_layers: &[],
        drag_hint: None,
        glyph_mode: None,
    };
    comp.set_unfocused_dim(0.0);
    let buf_clear = comp.render_to_rgba(&gpu, W, H, &frame);
    comp.set_unfocused_dim(0.35);
    let buf_dim = comp.render_to_rgba(&gpu, W, H, &frame);

    assert!(
        luma(&buf_dim, lx, ly) + 80 < luma(&buf_clear, lx, ly),
        "unfocused slab must be noticeably darker with unfocused_dim=0.35: dim={} vs clear={}",
        luma(&buf_dim, lx, ly),
        luma(&buf_clear, lx, ly)
    );
    assert_eq!(
        pixel(&buf_dim, rx, ry),
        pixel(&buf_clear, rx, ry),
        "focused slab must stay completely untouched by unfocused_dim"
    );

    // Urgent slab is also never dimmed (single-slab path).
    let urgent_only = [make_win(813, left, false, true)];
    let urgent_frame = ComposeFrame {
        output_id: OutputId(1),
        camera: cam,
        clear_color: CLEAR,
        windows: &urgent_only,
        hud_layers: &[],
        drag_hint: None,
        glyph_mode: None,
    };
    comp.set_unfocused_dim(0.0);
    let urgent_clear = comp.render_to_rgba(&gpu, W, H, &urgent_frame);
    comp.set_unfocused_dim(0.45);
    let urgent_dim = comp.render_to_rgba(&gpu, W, H, &urgent_frame);
    assert_eq!(
        pixel(&urgent_dim, lx, ly),
        pixel(&urgent_clear, lx, ly),
        "urgent slab must not be dimmed by unfocused_dim"
    );
}

#[test]
fn gpu_floating_drop_shadow_darkens_outside_slab_when_enabled() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    let mut theme = ThemeTokens::dark();
    theme.border_width = 0.0;
    theme.focus_border_width = 0.0;
    theme.focus_glow_width = 0.0;
    comp.set_theme(theme);

    let bg_clear = [0.65, 0.68, 0.72, 1.0];
    let slab = Transform3D::from_translation(Vec3::new(180.0, -90.0, 8.0));
    let bounds = Bounds3D::flat(240.0, 150.0);
    let clip = ClipBox::from_slab(slab, bounds);
    let luma = |buf: &[u8], x: u32, y: u32| -> u32 {
        let p = pixel(buf, x, y);
        u32::from(p[0]) + u32::from(p[1]) + u32::from(p[2])
    };

    for cam in [ortho_camera(), perspective_camera()] {
        let mode = cam.projection;
        let render = |comp: &mut StageCompositor, floating: bool, shadow_on: bool| {
            comp.set_floating_shadow(shadow_on);
            let windows = [WindowDraw {
                id: WindowId(821),
                transform: slab,
                bounds,
                clip: Some(clip),
                focused: true,
                urgent: false,
                floating,
                kill_arm_progress: 0.0,
                opacity: 1.0,
                title_bar: None,
                content: WindowContent::Placeholder {
                    color: [0.90, 0.90, 0.92, 1.0],
                    label: "",
                },
                overlays: &[],
                glyph_mode: None,
            }];
            let frame = ComposeFrame {
                output_id: OutputId(1),
                camera: cam,
                clear_color: bg_clear,
                windows: &windows,
                hud_layers: &[],
                drag_hint: None,
                glyph_mode: None,
            };
            comp.render_to_rgba(&gpu, W, H, &frame)
        };

        let shadowed = render(&mut comp, true, true);
        let shadow_disabled = render(&mut comp, true, false);
        let tiled = render(&mut comp, false, true);

        // floating=false and floating_shadow=false must be bit-identical (no shadow emitted).
        assert_eq!(
            tiled, shadow_disabled,
            "{mode:?}: floating=false must match floating_shadow=false"
        );

        let (below_x, below_y) = slab_px(&cam, slab, Vec2::new(120.0, bounds.height + 10.0));
        let (side_x, side_y) = slab_px(&cam, slab, Vec2::new(bounds.width + 8.0, 75.0));
        let (far_x, far_y) = slab_px(&cam, slab, Vec2::new(120.0, bounds.height + 55.0));
        let (inside_x, inside_y) = slab_px(&cam, slab, Vec2::new(120.0, 75.0));

        let bg_below = luma(&shadow_disabled, below_x, below_y);
        let bg_side = luma(&shadow_disabled, side_x, side_y);
        assert!(
            luma(&shadowed, below_x, below_y) + 40 < bg_below,
            "{mode:?}: floating shadow must darken pixels below slab (shadow={} vs bg={bg_below})",
            luma(&shadowed, below_x, below_y)
        );
        assert!(
            luma(&shadowed, side_x, side_y) + 15 < bg_side,
            "{mode:?}: floating shadow must darken pixels beside slab (shadow={} vs bg={bg_side})",
            luma(&shadowed, side_x, side_y)
        );
        assert_eq!(
            pixel(&shadowed, far_x, far_y),
            pixel(&shadow_disabled, far_x, far_y),
            "{mode:?}: shadow must fade cleanly to nothing past blur distance"
        );
        assert_eq!(
            pixel(&shadowed, inside_x, inside_y),
            pixel(&shadow_disabled, inside_x, inside_y),
            "{mode:?}: shadow must stay behind the floating slab interior"
        );
    }

    // Multi-slab batched path: two disjoint floating slabs both cast drop shadows, and a floating
    // slab overlapping a tiled slab beneath it flushes its batch and darkens the tiled slab cleanly.
    let cam = ortho_camera();
    let tiled_under = Transform3D::from_translation(Vec3::new(40.0, -40.0, 0.0));
    let tiled_bounds = Bounds3D::flat(260.0, 260.0);
    let float_a = Transform3D::from_translation(Vec3::new(80.0, -70.0, 8.0));
    let float_b = Transform3D::from_translation(Vec3::new(400.0, -70.0, 8.0));
    let f_bounds = Bounds3D::flat(180.0, 120.0);
    let mk = |id: u64, t: Transform3D, b: Bounds3D, floating: bool, color: [f32; 4]| WindowDraw {
        id: WindowId(id),
        transform: t,
        bounds: b,
        clip: Some(ClipBox::from_slab(t, b)),
        focused: false,
        urgent: false,
        floating,
        kill_arm_progress: 0.0,
        opacity: 1.0,
        title_bar: None,
        content: WindowContent::Placeholder { color, label: "" },
        overlays: &[],
        glyph_mode: None,
    };
    let windows = [
        mk(
            822,
            tiled_under,
            tiled_bounds,
            false,
            [0.75, 0.78, 0.82, 1.0],
        ),
        mk(823, float_a, f_bounds, true, [0.20, 0.30, 0.45, 1.0]),
        mk(824, float_b, f_bounds, true, [0.20, 0.30, 0.45, 1.0]),
    ];
    let frame = ComposeFrame {
        output_id: OutputId(1),
        camera: cam,
        clear_color: bg_clear,
        windows: &windows,
        hud_layers: &[],
        drag_hint: None,
        glyph_mode: None,
    };
    comp.set_floating_shadow(false);
    let multi_off = comp.render_to_rgba(&gpu, W, H, &frame);
    comp.set_floating_shadow(true);
    let multi_on = comp.render_to_rgba(&gpu, W, H, &frame);

    let (a_x, a_y) = slab_px(&cam, float_a, Vec2::new(90.0, f_bounds.height + 10.0));
    let (b_x, b_y) = slab_px(&cam, float_b, Vec2::new(90.0, f_bounds.height + 10.0));
    assert!(
        luma(&multi_on, a_x, a_y) + 40 < luma(&multi_off, a_x, a_y),
        "floating slab over tiled window must darken tiled window beneath its bottom edge"
    );
    assert!(
        luma(&multi_on, b_x, b_y) + 40 < luma(&multi_off, b_x, b_y),
        "second batched floating slab must also cast its drop shadow"
    );
}
