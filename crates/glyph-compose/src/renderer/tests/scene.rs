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

#[test]
fn gpu_empty_slot_glow_is_border_only_with_vertical_gradient_and_hover_boost() {
    use crate::frame::WorldEmptySlot;

    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    comp.set_floor_grid(false);

    let bg_clear = [0.06, 0.09, 0.14, 1.0];
    let cam = ortho_camera();
    let empty_frame = ComposeFrame {
        output_id: OutputId(1),
        camera: cam,
        clear_color: bg_clear,
        windows: &[],
        hud_layers: &[],
        drag_hint: None,
        glyph_mode: None,
    };

    comp.set_world_empty_slots(Vec::new());
    let base_buf = comp.render_to_rgba(&gpu, W, H, &empty_frame);
    let clear_px = pixel(&base_buf, 160, 180);
    let luma = |p: [u8; 4]| -> u32 { u32::from(p[0]) + u32::from(p[1]) + u32::from(p[2]) };
    let clear_luma = luma(clear_px);

    let left_origin = Vec3::new(30.0, -50.0, 0.0);
    let right_origin = Vec3::new(340.0, -50.0, 0.0);
    let slot_size = (260.0_f32, 260.0_f32);
    comp.set_world_empty_slots(vec![
        WorldEmptySlot {
            workspace_id: 1,
            origin: left_origin,
            size: slot_size,
            label: "1".to_owned(),
            active: false,
            hovered: false,
            zoomed_out: false,
            opacity: 1.0,
        },
        WorldEmptySlot {
            workspace_id: 2,
            origin: right_origin,
            size: slot_size,
            label: "2".to_owned(),
            active: false,
            hovered: true,
            zoomed_out: false,
            opacity: 1.0,
        },
    ]);
    let glow_buf = comp.render_to_rgba(&gpu, W, H, &empty_frame);
    dump("empty-slot-glow", &glow_buf);

    // 1. Interior pixels (center + upper & lower interior where old stepped sheen bands used to
    //    draw) MUST equal exact `clear_color` (0 interior fill / pure transparent canvas).
    for (label, origin) in [("inactive", left_origin), ("hovered", right_origin)] {
        let slab = Transform3D::from_translation(origin);
        for sample in [
            Vec2::new(130.0, 130.0),
            Vec2::new(130.0, 50.0),
            Vec2::new(130.0, 210.0),
            Vec2::new(60.0, 130.0),
            Vec2::new(200.0, 130.0),
        ] {
            let (px, py) = slab_px(&cam, slab, sample);
            assert_eq!(
                pixel(&glow_buf, px, py),
                clear_px,
                "{label} slot interior at {sample:?} must show pure clear_color (0 interior fill)"
            );
        }
    }

    // Helper: peak luma within ±1 px vertically around an edge sample.
    let edge_peak_luma = |origin: Vec3, lx: f32, ly: f32| -> u32 {
        let slab = Transform3D::from_translation(origin);
        let (px, py) = slab_px(&cam, slab, Vec2::new(lx, ly));
        ((py.saturating_sub(1))..=(py + 1).min(H - 1))
            .map(|y| luma(pixel(&glow_buf, px, y)))
            .max()
            .unwrap_or(0)
    };

    // 2. Top border glows visibly and brighter than the bottom border (smooth vertical gradient).
    let inactive_top = edge_peak_luma(left_origin, 130.0, 0.0);
    let inactive_bot = edge_peak_luma(left_origin, 130.0, slot_size.1);
    let hovered_top = edge_peak_luma(right_origin, 130.0, 0.0);
    let hovered_bot = edge_peak_luma(right_origin, 130.0, slot_size.1);

    assert!(
        inactive_top > clear_luma + 15,
        "inactive top border must glow above clear_color ({inactive_top} vs {clear_luma})"
    );
    assert!(
        inactive_top > inactive_bot + 10,
        "inactive top border ({inactive_top}) must glow brighter than bottom border ({inactive_bot})"
    );
    assert!(
        hovered_top > hovered_bot + 40,
        "hovered top border ({hovered_top}) must glow brighter than bottom border ({hovered_bot})"
    );

    // 3. Hovered slot glows noticeably brighter than inactive slot (both hairline and outer halo).
    assert!(
        hovered_top > inactive_top + 40,
        "hovered top border ({hovered_top}) must glow brighter than inactive ({inactive_top})"
    );
    let (h_halo_x, h_halo_y) = slab_px(
        &cam,
        Transform3D::from_translation(right_origin),
        Vec2::new(130.0, -4.0),
    );
    let (i_halo_x, i_halo_y) = slab_px(
        &cam,
        Transform3D::from_translation(left_origin),
        Vec2::new(130.0, -4.0),
    );
    assert!(
        luma(pixel(&glow_buf, h_halo_x, h_halo_y)) > luma(pixel(&glow_buf, i_halo_x, i_halo_y)),
        "hovered outer border halo must glow brighter than inactive outer halo"
    );

    // 4. Perspective camera also preserves pure transparent interior.
    let persp_cam = perspective_camera();
    let persp_frame = ComposeFrame {
        camera: persp_cam,
        ..empty_frame
    };
    let persp_buf = comp.render_to_rgba(&gpu, W, H, &persp_frame);
    let (cx, cy) = slab_px(
        &persp_cam,
        Transform3D::from_translation(right_origin),
        Vec2::new(130.0, 130.0),
    );
    assert_eq!(
        pixel(&persp_buf, cx, cy),
        clear_px,
        "perspective empty slot interior must remain pure clear_color"
    );
    comp.set_world_empty_slots(Vec::new());
}

#[test]
fn gpu_cursor_comet_renders_vivid_head_tapered_trail_and_clean_outside() {
    use crate::frame::CursorTrailDraw;

    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    comp.set_floor_grid(false);

    let cam = ortho_camera();
    let luma = |p: [u8; 4]| -> u32 { u32::from(p[0]) + u32::from(p[1]) + u32::from(p[2]) };
    let is_cyan = |p: [u8; 4]| -> bool { p[1] > 80 && p[2] > 90 && p[2] > p[0] + 40 };

    // Part A: Horizontal comet streaking across the gap between two dark panes (no pane clipping).
    let left_slab = Transform3D::from_translation(Vec3::new(30.0, -60.0, 0.0));
    let right_slab = Transform3D::from_translation(Vec3::new(320.0, -60.0, 0.0));
    let pane_bounds = Bounds3D::flat(220.0, 220.0);
    let panes = [
        WindowDraw {
            id: WindowId(861),
            transform: left_slab,
            bounds: pane_bounds,
            clip: Some(ClipBox::from_slab(left_slab, pane_bounds)),
            focused: false,
            urgent: false,
            floating: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Placeholder {
                color: [0.06, 0.07, 0.10, 1.0],
                label: "",
            },
            overlays: &[],
            glyph_mode: None,
        },
        WindowDraw {
            id: WindowId(862),
            transform: right_slab,
            bounds: pane_bounds,
            clip: Some(ClipBox::from_slab(right_slab, pane_bounds)),
            focused: true,
            urgent: false,
            floating: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Placeholder {
                color: [0.06, 0.07, 0.10, 1.0],
                label: "",
            },
            overlays: &[],
            glyph_mode: None,
        },
    ];
    comp.set_cursor_trails(vec![CursorTrailDraw {
        head_origin: Vec3::new(400.0, -140.0, 0.0),
        head_size: (12.0, 22.0),
        tail_center: Vec3::new(140.0, -151.0, 0.0),
        tail_scale: 0.12,
        color: [0.20, 0.95, 1.0, 1.0],
        opacity: 1.0,
        glow_px: 5.0,
    }]);
    let horiz_frame = ComposeFrame {
        output_id: OutputId(1),
        camera: cam,
        clear_color: CLEAR,
        windows: &panes,
        hud_layers: &[],
        drag_hint: None,
        glyph_mode: None,
    };
    let horiz_buf = comp.render_to_rgba(&gpu, W, H, &horiz_frame);
    dump("cursor-comet-horizontal", &horiz_buf);

    let head_px = pixel(&horiz_buf, 406, 151);
    let gap_mid_px = pixel(&horiz_buf, 285, 151);
    let near_tail_px = pixel(&horiz_buf, 150, 151);
    let ahead_px = pixel(&horiz_buf, 422, 151);
    let outside_gap_px = pixel(&horiz_buf, 285, 80);

    assert!(
        head_px[1] > 210 && head_px[2] > 220,
        "comet head must be vivid cyan, got {head_px:?}"
    );
    assert!(
        is_cyan(gap_mid_px),
        "comet trail must cross the inter-pane gap unclipped, got {gap_mid_px:?}"
    );
    assert!(
        is_cyan(near_tail_px),
        "comet trail near tail tip must still be visible, got {near_tail_px:?}"
    );
    assert!(
        luma(head_px) > luma(near_tail_px) + 40,
        "comet head ({head_px:?}) must be brighter than fading tail ({near_tail_px:?})"
    );
    assert!(
        !is_cyan(ahead_px),
        "comet must not bulge far ahead of cursor leading edge, got {ahead_px:?}"
    );
    assert!(
        is_clear(outside_gap_px),
        "pixels outside horizontal comet must remain clean clear_color, got {outside_gap_px:?}"
    );

    // Tapering check: vertical bright span near the head (x=380) must be wider than near tail (x=165).
    let vertical_span = |x: u32| -> usize {
        (125..178)
            .filter(|&y| is_cyan(pixel(&horiz_buf, x, y)))
            .count()
    };
    let head_span = vertical_span(380);
    let tail_span = vertical_span(165);
    assert!(
        head_span > tail_span + 4,
        "comet trail must taper cleanly toward tail (head_span={head_span}, tail_span={tail_span})"
    );

    // Part B: Diagonal comet on empty canvas (verifies diagonal SDF + clean outside inside AABB).
    comp.set_cursor_trails(vec![CursorTrailDraw {
        head_origin: Vec3::new(420.0, -80.0, 0.0),
        head_size: (12.0, 22.0),
        tail_center: Vec3::new(160.0, -280.0, 0.0),
        tail_scale: 0.10,
        color: [0.20, 0.95, 1.0, 1.0],
        opacity: 1.0,
        glow_px: 4.0,
    }]);
    let diag_frame = ComposeFrame {
        output_id: OutputId(1),
        camera: cam,
        clear_color: CLEAR,
        windows: &[],
        hud_layers: &[],
        drag_hint: None,
        glyph_mode: None,
    };
    let diag_buf = comp.render_to_rgba(&gpu, W, H, &diag_frame);
    dump("cursor-comet-diagonal", &diag_buf);

    let diag_head = pixel(&diag_buf, 426, 91);
    assert!(
        diag_head[1] > 210 && diag_head[2] > 220,
        "diagonal comet head must be vivid cyan, got {diag_head:?}"
    );
    for t in [0.25_f32, 0.50, 0.75] {
        let x = (426.0 + (160.0 - 426.0) * t).round() as u32;
        let y = (91.0 + (280.0 - 91.0) * t).round() as u32;
        let p = pixel(&diag_buf, x, y);
        assert!(
            is_cyan(p),
            "diagonal comet sample t={t} at ({x},{y}) must be cyan, got {p:?}"
        );
    }
    let diag_tail = pixel(&diag_buf, 175, 268);
    assert!(
        luma(diag_head) > luma(diag_tail) + 30,
        "diagonal comet head ({diag_head:?}) must outshine tail ({diag_tail:?})"
    );
    // Off-diagonal corners inside the AABB must stay pure clear_color (analytic SDF, not filled AABB).
    assert!(
        is_clear(pixel(&diag_buf, 426, 280)),
        "off-diagonal AABB corner (426, 280) must be clear: {:?}",
        pixel(&diag_buf, 426, 280)
    );
    assert!(
        is_clear(pixel(&diag_buf, 160, 91)),
        "off-diagonal AABB corner (160, 91) must be clear: {:?}",
        pixel(&diag_buf, 160, 91)
    );

    // Part C: Short-jump degenerate capsule (`len_v < r0 - r1`) must not produce NaN.
    comp.set_cursor_trails(vec![CursorTrailDraw {
        head_origin: Vec3::new(200.0, -150.0, 0.0),
        head_size: (12.0, 24.0),
        tail_center: Vec3::new(203.0, -162.0, 0.0),
        tail_scale: 0.08,
        color: [0.20, 0.95, 1.0, 1.0],
        opacity: 1.0,
        glow_px: 3.0,
    }]);
    let short_buf = comp.render_to_rgba(&gpu, W, H, &diag_frame);
    let short_head = pixel(&short_buf, 206, 162);
    assert!(
        short_head[1] > 210 && short_head[2] > 220,
        "short-jump comet must render vivid head without NaN, got {short_head:?}"
    );
    comp.set_cursor_trails(Vec::new());
}

#[test]
fn gpu_unfocused_fx_blurs_desaturates_dims_tiled_only_keeps_focused_and_floating_sharp_and_frees_vram(
) {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    comp.set_floor_grid(false);
    comp.set_floating_shadow(false);
    let mut theme = ThemeTokens::dark();
    theme.radius_md = 0.0;
    theme.border_width = 0.0;
    theme.focus_border_width = 0.0;
    theme.focus_glow_width = 0.0;
    comp.set_theme(theme);

    // High-contrast 1:1 6px alternating vivid red & cyan stripe texture: sensitive to blur
    // across the full ramp (0.5px -> 1.5px -> 10px), desaturation (chroma collapses), and dim
    // (linear luminance drops proportionally).
    let tex_w = 192u32;
    let tex_h = 192u32;
    let stripe_tex = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("unfocused-fx stripe test tex"),
        size: wgpu::Extent3d {
            width: tex_w,
            height: tex_h,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8UnormSrgb,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let mut tex_data = Vec::with_capacity((tex_w * tex_h * 4) as usize);
    for _y in 0..tex_h {
        for x in 0..tex_w {
            let px = if (x / 6) % 2 == 0 {
                [250u8, 20, 20, 255]
            } else {
                [20u8, 240, 250, 255]
            };
            tex_data.extend_from_slice(&px);
        }
    }
    gpu.queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &stripe_tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &tex_data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(tex_w * 4),
            rows_per_image: Some(tex_h),
        },
        wgpu::Extent3d {
            width: tex_w,
            height: tex_h,
            depth_or_array_layers: 1,
        },
    );
    const STRIPE_TEX_ID: u64 = 901;
    comp.register_texture(STRIPE_TEX_ID, stripe_tex.create_view(&Default::default()));

    let cam = ortho_camera();
    let unfocused_tiled_t = Transform3D::from_translation(Vec3::new(20.0, -60.0, 0.0));
    let focused_tiled_t = Transform3D::from_translation(Vec3::new(240.0, -60.0, 0.0));
    let unfocused_float_t = Transform3D::from_translation(Vec3::new(460.0, -60.0, 8.0));
    let tiled_b = Bounds3D::flat(192.0, 192.0);
    let float_b = Bounds3D::flat(160.0, 192.0);

    let mk_win = |id: u64, t: Transform3D, b: Bounds3D, focused: bool, floating: bool| WindowDraw {
        id: WindowId(id),
        transform: t,
        bounds: b,
        clip: Some(ClipBox::from_slab(t, b)),
        focused,
        urgent: false,
        floating,
        kill_arm_progress: 0.0,
        opacity: 1.0,
        title_bar: None,
        content: WindowContent::Texture {
            texture_id: STRIPE_TEX_ID,
            size_px: (tex_w, tex_h),
            expect_px: (tex_w, tex_h),
            premultiplied: false,
            src_rect: None,
        },
        overlays: &[],
        glyph_mode: None,
    };

    let windows = [
        mk_win(901, unfocused_tiled_t, tiled_b, false, false),
        mk_win(902, focused_tiled_t, tiled_b, true, false),
        mk_win(903, unfocused_float_t, float_b, false, true),
    ];
    let frame = ComposeFrame {
        output_id: OutputId(1),
        camera: cam,
        clear_color: CLEAR,
        windows: &windows,
        hud_layers: &[],
        drag_hint: None,
        glyph_mode: None,
    };

    // Scanline metrics inside each pane interior (away from pane edges):
    // (peak_stripe_contrast, mean_chroma, mean_linear_luma).
    let srgb_to_lin = |b: u8| -> f32 {
        let c = f32::from(b) / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    let measure = |buf: &[u8], x0: u32, x1: u32, y: u32| -> (u32, f32, f32) {
        let mut min_r = 255u32;
        let mut max_r = 0u32;
        let mut chroma_sum = 0.0f32;
        let mut lin_luma_sum = 0.0f32;
        let mut count = 0.0f32;
        for x in x0..x1 {
            let p = pixel(buf, x, y);
            let r = u32::from(p[0]);
            let g = u32::from(p[1]);
            let b = u32::from(p[2]);
            min_r = min_r.min(r);
            max_r = max_r.max(r);
            let mx = r.max(g).max(b);
            let mn = r.min(g).min(b);
            chroma_sum += (mx - mn) as f32;
            lin_luma_sum += 0.2126 * srgb_to_lin(p[0])
                + 0.7152 * srgb_to_lin(p[1])
                + 0.0722 * srgb_to_lin(p[2]);
            count += 1.0;
        }
        (max_r - min_r, chroma_sum / count, lin_luma_sum / count)
    };

    // 1. Fast path (blur = 0, desat = 0): zero offscreen bytes before and after render.
    assert_eq!(comp.unfocused_fx_bytes(), 0);
    let mem_off_before = comp.gpu_memory_stats();
    let buf_base = comp.render_to_rgba(&gpu, W, H, &frame);
    assert_eq!(comp.unfocused_fx_bytes(), 0);

    let base_unf = measure(&buf_base, 50, 180, 156);
    let base_foc = measure(&buf_base, 270, 400, 156);
    let base_flt = measure(&buf_base, 485, 595, 156);
    assert!(
        base_unf.0 > 180 && base_unf.1 > 180.0,
        "baseline unfocused stripes must be sharp & vivid: {base_unf:?}"
    );
    assert!(base_foc.0 > 180 && base_flt.0 > 180);

    // 2. Desaturate-only + dim (blur = 0, desat = 0.95, dim = 0.30): skips Kawase pyramid.
    comp.set_unfocused_blur(0.0);
    comp.set_unfocused_desaturate(0.95);
    comp.set_unfocused_dim(0.30);
    let buf_desat = comp.render_to_rgba(&gpu, W, H, &frame);
    let desat_bytes = comp.unfocused_fx_bytes();
    assert!(desat_bytes > 0, "desat-only must allocate scene target");
    let mem_desat = comp.gpu_memory_stats();
    assert!(
        mem_desat.frame_buffer_bytes >= mem_off_before.frame_buffer_bytes + desat_bytes,
        "gpu_memory_stats must account for unfocused_fx bytes"
    );
    assert_eq!(
        mem_desat.total_tracked_bytes,
        mem_desat.owned_texture_bytes
            + mem_desat.terminal_buffer_bytes
            + mem_desat.frame_buffer_bytes
            + mem_desat.atlas_texture_bytes
    );
    let desat_unf = measure(&buf_desat, 50, 180, 156);
    let desat_flt = measure(&buf_desat, 485, 595, 156);
    assert!(
        desat_unf.1 < 25.0,
        "desat=0.95 must strip chroma from unfocused tiled pane: {desat_unf:?}"
    );
    assert!(
        (desat_unf.2 - base_unf.2 * 0.70).abs() < 0.03,
        "dim=0.30 must darken linear luminance by ~30% on unfocused tiled pane: {desat_unf:?} vs {base_unf:?}"
    );
    assert!(
        desat_flt.1 > 130.0 && (desat_flt.2 - base_flt.2 * 0.70).abs() < 0.03,
        "unfocused floating pane must stay full chroma and dim by ~30%: {desat_flt:?} vs {base_flt:?}"
    );

    // 3. Verify dim is NOT double-applied to unfocused tiled pane (compare fast-path pure dim vs
    //    unfocused-fx composite dim with negligible desat).
    comp.set_unfocused_blur(0.0);
    comp.set_unfocused_desaturate(0.0);
    comp.set_unfocused_dim(0.40);
    let buf_dim_fast = comp.render_to_rgba(&gpu, W, H, &frame);
    let luma_dim_fast = measure(&buf_dim_fast, 50, 180, 156).2;

    comp.set_unfocused_desaturate(0.005);
    let buf_dim_fx = comp.render_to_rgba(&gpu, W, H, &frame);
    let luma_dim_fx = measure(&buf_dim_fx, 50, 180, 156).2;
    assert!(
        (luma_dim_fx - luma_dim_fast).abs() < 0.02,
        "unfocused tiled pane must not be double-dimmed (fx={luma_dim_fx:.4} vs fast={luma_dim_fast:.4})"
    );

    // 4. Combined Dual-Kawase blur + desaturate + dim:
    //    - unfocused tiled softens, desaturates, and dims;
    //    - focused tiled stays pixel-identical to baseline (razor-sharp & full chroma);
    //    - unfocused floating stays razor-sharp & full chroma (only dimmed!).
    comp.set_unfocused_blur(12.0);
    comp.set_unfocused_desaturate(0.85);
    comp.set_unfocused_dim(0.25);
    let buf_fx = comp.render_to_rgba(&gpu, W, H, &frame);
    dump("unfocused-fx-combined", &buf_fx);
    let blur_bytes = comp.unfocused_fx_bytes();
    assert!(
        blur_bytes > desat_bytes,
        "enabling blur=12 must lazily allocate Kawase pyramid ({blur_bytes} > {desat_bytes})"
    );

    let fx_unf = measure(&buf_fx, 50, 180, 156);
    let fx_flt = measure(&buf_fx, 485, 595, 156);
    assert!(
        fx_unf.0 < 35,
        "blur=12 must strongly soften 4px stripe contrast on unfocused tiled pane: {fx_unf:?}"
    );
    assert!(
        fx_unf.1 < 40.0,
        "desat=0.85 must strongly reduce chroma on unfocused tiled pane: {fx_unf:?}"
    );
    assert!(
        (fx_unf.2 - base_unf.2 * 0.75).abs() < 0.04,
        "dim=0.25 must darken linear luminance by ~25% on unfocused tiled pane: {fx_unf:?} vs {base_unf:?}"
    );
    // Focused tiled pane must match baseline bit-for-bit across its entire interior!
    for y in 70..240 {
        for x in 250..420 {
            assert_eq!(
                pixel(&buf_fx, x, y),
                pixel(&buf_base, x, y),
                "focused pane pixel ({x},{y}) must stay untouched by unfocused_fx"
            );
        }
    }
    // Unfocused floating pane stays razor-sharp & chromatic (only dimmed).
    assert!(
        fx_flt.0 > 150 && fx_flt.1 > 140.0,
        "unfocused floating pane must stay sharp & chromatic: {fx_flt:?}"
    );
    assert!(
        (fx_flt.2 - base_flt.2 * 0.75).abs() < 0.03,
        "unfocused floating pane must still receive unfocused_dim: {fx_flt:?} vs {base_flt:?}"
    );

    // 5. Smooth sub-radius ramp (0 -> 0.5 -> 1.5 -> 10.0) monotonically softens contrast.
    comp.set_unfocused_desaturate(0.0);
    comp.set_unfocused_dim(0.0);
    comp.set_unfocused_blur(0.5);
    let c_05 = measure(&comp.render_to_rgba(&gpu, W, H, &frame), 50, 180, 156).0;
    comp.set_unfocused_blur(1.5);
    let c_15 = measure(&comp.render_to_rgba(&gpu, W, H, &frame), 50, 180, 156).0;
    comp.set_unfocused_blur(10.0);
    let c_10 = measure(&comp.render_to_rgba(&gpu, W, H, &frame), 50, 180, 156).0;
    assert!(
        base_unf.0 > c_05 && c_05 > c_15 && c_15 > c_10,
        "blur contrast must decay smoothly from 0 ({}) -> 0.5 ({c_05}) -> 1.5 ({c_15}) -> 10.0 ({c_10})",
        base_unf.0
    );

    // 6. `preserve_background` composites blurred unfocused tiled pane with premultiplied alpha
    //    over a pre-rendered background without erasing it.
    comp.set_unfocused_blur(8.0);
    comp.set_unfocused_desaturate(0.85);
    comp.set_unfocused_dim(0.25);
    let preserved = comp
        .try_render_to_rgba_scaled_with_bg(&gpu, W, H, 1.0, &frame, |_tex, view, _d, _f, _w, _h| {
            let mut enc = gpu
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("unfocused-fx preserve bg prefill"),
                });
            {
                let _rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("prefill magenta"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color {
                                r: 0.70,
                                g: 0.02,
                                b: 0.70,
                                a: 1.0,
                            }),
                            store: wgpu::StoreOp::Store,
                        },
                        depth_slice: None,
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
            }
            gpu.queue.submit(std::iter::once(enc.finish()));
            true
        })
        .expect("preserve_background render");
    let bg_px = pixel(&preserved, 10, 360);
    assert!(
        bg_px[0] > 180 && bg_px[1] < 60 && bg_px[2] > 180,
        "preserve_background must keep live 3D background intact outside panes, got {bg_px:?}"
    );
    let preserved_unf = measure(&preserved, 50, 180, 156);
    assert!(
        preserved_unf.0 < 50 && preserved_unf.1 < 50.0,
        "preserve_background must still blur & desaturate unfocused tiled pane: {preserved_unf:?}"
    );

    // 7. Ultra blur (3-level Kawase: half + quarter + eighth) + canvas/empty-slot preservation
    //    (D1) + mixed-size multi-output target caching & idle eviction (D3) + non-sRGB desat.
    comp.set_unfocused_blur(28.0);
    comp.set_unfocused_desaturate(0.90);
    comp.set_unfocused_dim(0.20);
    let buf_ultra = comp.render_to_rgba(&gpu, W, H, &frame);
    let ultra_bytes = comp.unfocused_fx_bytes();
    assert!(
        ultra_bytes > blur_bytes,
        "blur=28 must allocate 3rd Kawase level ({ultra_bytes} > {blur_bytes})"
    );
    let ultra_unf = measure(&buf_ultra, 50, 180, 156);
    assert!(
        ultra_unf.0 < 12 && ultra_unf.1 < 25.0,
        "blur=28 + desat=0.90 must strongly soften & desaturate: {ultra_unf:?}"
    );

    // D1 regression proof: with a chromatic canvas clear color + an empty-slot glow outside the
    // unfocused pane, enabling blur+desat+dim must leave BOTH the canvas pixels AND the empty-slot
    // border glow completely undimmed, undesaturated, and unblurred!
    let d1_clear = [0.60, 0.20, 0.20, 1.0];
    let d1_slot = WorldEmptySlot {
        workspace_id: 77,
        origin: Vec3::new(320.0, -300.0, 0.0),
        size: (200.0, 70.0),
        label: String::new(),
        active: true,
        hovered: false,
        zoomed_out: false,
        opacity: 1.0,
    };
    let d1_frame = ComposeFrame {
        clear_color: d1_clear,
        ..frame
    };
    comp.set_world_empty_slots(vec![d1_slot.clone()]);
    comp.set_unfocused_blur(0.0);
    comp.set_unfocused_desaturate(0.0);
    comp.set_unfocused_dim(0.40);
    let d1_off = comp.render_to_rgba(&gpu, W, H, &d1_frame);

    comp.set_world_empty_slots(vec![d1_slot]);
    comp.set_unfocused_blur(10.0);
    comp.set_unfocused_desaturate(0.95);
    comp.set_unfocused_dim(0.40);
    let d1_on = comp.render_to_rgba(&gpu, W, H, &d1_frame);
    comp.set_world_empty_slots(Vec::new());
    // Canvas pixel far from all panes must remain bit-for-bit identical (no dim/desat bleed!).
    assert_eq!(
        pixel(&d1_on, 10, 360),
        pixel(&d1_off, 10, 360),
        "FX pass must never dim or desaturate the background canvas clear color"
    );
    // Empty-slot top border pixel at world (420, -300) -> screen (420, 300) must differ from the
    // canvas clear color (confirming the border glow actually drew!) and stay bit-for-bit
    // identical when unfocused_fx turns on (not dimmed, greyed, or blurred!).
    let slot_off = pixel(&d1_off, 420, 300);
    assert_ne!(
        slot_off,
        pixel(&d1_off, 10, 360),
        "empty-slot top border pixel must visibly glow over the canvas"
    );
    assert_eq!(
        pixel(&d1_on, 420, 300),
        slot_off,
        "FX pass must never dim, desaturate, or blur world empty-slot glows"
    );

    // D3 regression proof: alternating two outputs of different pixel sizes (640x400 and 480x300)
    // must hit the FX target cache with 0 reallocations per frame, while sustained single-size
    // rendering past `FX_TARGET_IDLE_BATCHES` still evicts stale resized targets cleanly.
    comp.set_unfocused_blur(12.0);
    comp.set_unfocused_desaturate(0.85);
    comp.set_unfocused_dim(0.20);
    let _ = comp.render_to_rgba(&gpu, W, H, &frame);
    let _ = comp.render_to_rgba(&gpu, 480, 300, &frame);
    let allocs_warm = comp.unfocused_fx_target_allocs();
    for _ in 0..4 {
        let _ = comp.render_to_rgba(&gpu, W, H, &frame);
        let _ = comp.render_to_rgba(&gpu, 480, 300, &frame);
    }
    assert_eq!(
        comp.unfocused_fx_target_allocs(),
        allocs_warm,
        "alternating mixed-size outputs must reuse cached FX targets with 0 reallocations"
    );
    // Sustained renders at 320x200 age out and evict the stale 640x400 + 480x300 targets.
    for _ in 0..=(crate::renderer::unfocused_fx::FX_TARGET_IDLE_BATCHES + 1) {
        let _ = comp.render_to_rgba(&gpu, 320, 200, &frame);
    }
    let small_bytes = comp.unfocused_fx_bytes();
    assert!(
        small_bytes > 0 && small_bytes * 2 < ultra_bytes,
        "aged resize to 320x200 must evict stale 640x400/480x300 offscreen targets ({small_bytes} vs {ultra_bytes})"
    );
    // Non-sRGB target (`Rgba8Unorm`) exercises the explicit sRGB<->linear Rec.709 desat branch.
    comp.set_unfocused_blur(4.0);
    comp.set_unfocused_desaturate(0.95);
    comp.set_unfocused_dim(0.20);
    let unorm_buf = render_format(&mut comp, &gpu, wgpu::TextureFormat::Rgba8Unorm, &frame);
    let unorm_unf = measure(&unorm_buf, 50, 180, 156);
    assert!(
        unorm_unf.1 < 25.0,
        "non-sRGB target must still desaturate unfocused tiled pane cleanly: {unorm_unf:?}"
    );

    // 8. Setting blur = 0 & desat = 0 immediately frees offscreen textures (0 B VRAM) and
    //    restores exact baseline pixels.
    comp.set_unfocused_blur(0.0);
    comp.set_unfocused_desaturate(0.0);
    comp.set_unfocused_dim(0.0);
    assert_eq!(
        comp.unfocused_fx_bytes(),
        0,
        "disabling blur & desaturate must immediately drop offscreen fx textures"
    );
    let buf_restored = comp.render_to_rgba(&gpu, W, H, &frame);
    assert_eq!(comp.unfocused_fx_bytes(), 0);
    assert_eq!(
        buf_restored, buf_base,
        "disabling unfocused_fx must restore baseline frame bit-for-bit"
    );

    // 9. Frame with NO unfocused tiled windows skips offscreen allocation completely even when
    //    blur & desat are enabled!
    let focused_only = [mk_win(902, focused_tiled_t, tiled_b, true, false)];
    let focused_frame = ComposeFrame {
        windows: &focused_only,
        ..frame
    };
    comp.set_unfocused_blur(14.0);
    comp.set_unfocused_desaturate(0.8);
    let _ = comp.render_to_rgba(&gpu, W, H, &focused_frame);
    assert_eq!(
        comp.unfocused_fx_bytes(),
        0,
        "frame with zero unfocused tiled windows must skip offscreen fx allocation"
    );
    comp.set_unfocused_blur(0.0);
    comp.set_unfocused_desaturate(0.0);
}

#[test]
fn gpu_window_ui_clip_region_clips_shapes_and_text_flat_and_tilted_3d() {
    use glyph_ui::{UiClipRegion, UiDrawList, UiRect, UiText};

    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    let mut theme = ThemeTokens::dark();
    theme.radius_md = 0.0;
    theme.bg_panel = glyph_ui::Color::rgba(0.06, 0.07, 0.10, 1.0);
    theme.border_width = 0.0;
    theme.focus_border_width = 0.0;
    theme.focus_glow_width = 0.0;
    comp.set_theme(theme);

    // 320x260 slab with a 28px dark title bar -> content rect is `[0, 28, 320, 232]`.
    let bounds = Bounds3D::flat(320.0, 260.0);
    let title_h = 28.0_f32;
    let mut tb = UiDrawList::new(bounds.width, title_h);
    tb.rects.push(UiRect {
        rect: [0.0, 0.0, bounds.width, title_h],
        fill: [0.08, 0.09, 0.12, 1.0],
        border: [0.0; 4],
        border_width: 0.0,
        radius: 0.0,
        corners: 0,
        z: 0.0,
    });

    // Content-local clip region `[60, 40, 160, 110]` -> slab-local `[60..220, 68..178]`.
    let clip_rect = [60.0_f32, 40.0, 160.0, 110.0];
    let mut ui = UiDrawList::new(bounds.width, bounds.height - title_h);
    let mut region = UiClipRegion {
        rect: clip_rect,
        rects: Vec::new(),
        texts: Vec::new(),
    };
    // Oversized bright cyan/teal shape overflowing all 4 clip edges (and upward into title bar).
    region.rects.push(UiRect {
        rect: [10.0, -20.0, 290.0, 230.0],
        fill: [0.05, 0.62, 0.78, 1.0],
        border: [0.0; 4],
        border_width: 0.0,
        radius: 0.0,
        corners: 0,
        z: 0.2,
    });
    // Oversized bright white text runs straddling left, right, top, and bottom clip edges.
    for (y, font_px, line) in [
        (30.0, 22.0, "MMMMMMMMMMMMMMMMMMMMMMMMMM"),
        (72.0, 24.0, "MMMMMMMMMMMMMMMMMMMMMMMMMM"),
        (114.0, 22.0, "MMMMMMMMMMMMMMMMMMMMMMMMMM"),
        (140.0, 22.0, "MMMMMMMMMMMMMMMMMMMMMMMMMM"),
    ] {
        region.texts.push(UiText {
            pos: [12.0, y],
            text: line.to_owned(),
            color: [1.0, 1.0, 1.0, 1.0],
            font_px,
            max_width: None,
            z: 0.4,
        });
    }
    ui.clips.push(region);

    let flat_slab = Transform3D::from_translation(Vec3::new(160.0, -70.0, 0.0));
    let tilted_slab = Transform3D {
        translation: Vec3::new(160.0, -70.0, 0.0),
        rotation: Quat::from_rotation_y(0.32) * Quat::from_rotation_x(-0.18),
        scale: 1.0,
    };

    let sx0 = clip_rect[0];
    let sy0 = title_h + clip_rect[1];
    let sx1 = clip_rect[0] + clip_rect[2];
    let sy1 = title_h + clip_rect[1] + clip_rect[3];

    let configs = [
        (
            "flat-ortho-slug",
            ortho_camera(),
            flat_slab,
            GlyphRenderMode::AnalyticSlug,
            false,
        ),
        (
            "flat-ortho-cached",
            ortho_camera(),
            flat_slab,
            GlyphRenderMode::CachedAtlas,
            false,
        ),
        (
            "flat-ortho-gles",
            ortho_camera(),
            flat_slab,
            GlyphRenderMode::AnalyticSlug,
            true,
        ),
        (
            "tilted-persp-slug",
            perspective_camera(),
            tilted_slab,
            GlyphRenderMode::AnalyticSlug,
            false,
        ),
        (
            "tilted-persp-cached",
            perspective_camera(),
            tilted_slab,
            GlyphRenderMode::CachedAtlas,
            false,
        ),
        (
            "tilted-persp-gles",
            perspective_camera(),
            tilted_slab,
            GlyphRenderMode::AnalyticSlug,
            true,
        ),
    ];

    for (label, cam, slab, mode, gles) in configs {
        comp.set_gles_downlevel(gles);
        let windows = [WindowDraw {
            id: WindowId(910),
            transform: slab,
            bounds,
            clip: Some(ClipBox::from_slab(slab, bounds)),
            focused: true,
            urgent: false,
            floating: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: Some(&tb),
            content: WindowContent::Ui(&ui),
            overlays: &[],
            glyph_mode: Some(mode),
        }];
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: cam,
            clear_color: CLEAR,
            windows: &windows,
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: Some(mode),
        };
        let buf = comp.render_to_rgba(&gpu, W, H, &frame);
        dump(&format!("ui-clip-{label}"), &buf);

        // 1. Inside the UiClipRegion: both bright teal shape pixels and bright white text pixels render.
        let mut inside_teal = 0usize;
        let mut inside_white = 0usize;
        for gy in 0..24 {
            let ly = sy0 + 6.0 + (gy as f32 / 23.0) * (clip_rect[3] - 12.0);
            for gx in 0..32 {
                let lx = sx0 + 6.0 + (gx as f32 / 31.0) * (clip_rect[2] - 12.0);
                let (px, py) = slab_px(&cam, slab, Vec2::new(lx, ly));
                let c = pixel(&buf, px, py);
                if c[1] > 120 && c[2] > 160 && c[0] < 80 {
                    inside_teal += 1;
                }
                if c[0] > 200 && c[1] > 200 && c[2] > 200 {
                    inside_white += 1;
                }
            }
        }
        assert!(
            inside_teal > 200,
            "{label}: expected clipped teal shape pixels inside region, got {inside_teal}"
        );
        assert!(
            inside_white > 40,
            "{label}: expected clipped white text pixels inside region, got {inside_white}"
        );

        // 2. Outside ALL 4 edges of the UiClipRegion (margins on slab + title bar): zero teal or white leaks!
        let outside_bands = [
            // Left margin inside slab
            (18.0_f32, 52.0_f32, title_h + 10.0, bounds.height - 10.0),
            // Right margin inside slab
            (
                sx1 + 8.0,
                bounds.width - 18.0,
                title_h + 10.0,
                bounds.height - 10.0,
            ),
            // Top margin below title bar and inside title bar
            (18.0, bounds.width - 18.0, 6.0, sy0 - 8.0),
            // Bottom margin inside slab
            (18.0, bounds.width - 18.0, sy1 + 8.0, bounds.height - 10.0),
        ];
        for (bx0, bx1, by0, by1) in outside_bands {
            for gy in 0..8 {
                let ly = by0 + (gy as f32 / 7.0) * (by1 - by0);
                for gx in 0..12 {
                    let lx = bx0 + (gx as f32 / 11.0) * (bx1 - bx0);
                    let (px, py) = slab_px(&cam, slab, Vec2::new(lx, ly));
                    let c = pixel(&buf, px, py);
                    assert!(
                        c[0] < 60 && c[1] < 60 && c[2] < 70,
                        "{label}: leaked clipped pixel at slab ({lx:.1},{ly:.1}) -> screen ({px},{py}) = {c:?}"
                    );
                }
            }
        }
    }
    comp.set_gles_downlevel(false);

    // 3. Narrower slab ClipBox (e.g. slot-clamped / Unfurl 150px wide on a 320px slab) further
    //    clamps the UiClipRegion right edge cleanly.
    let narrow_bounds = Bounds3D::flat(150.0, bounds.height);
    let windows = [WindowDraw {
        id: WindowId(911),
        transform: tilted_slab,
        bounds,
        clip: Some(ClipBox::from_slab(tilted_slab, narrow_bounds)),
        focused: true,
        urgent: false,
        floating: false,
        kill_arm_progress: 0.0,
        opacity: 1.0,
        title_bar: Some(&tb),
        content: WindowContent::Ui(&ui),
        overlays: &[],
        glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
    }];
    let cam = perspective_camera();
    let frame = ComposeFrame {
        output_id: OutputId(1),
        camera: cam,
        clear_color: CLEAR,
        windows: &windows,
        hud_layers: &[],
        drag_hint: None,
        glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
    };
    let narrow_buf = comp.render_to_rgba(&gpu, W, H, &frame);
    // Point at slab x=100 (inside both clip region and 150px narrow slab clip) draws teal/white.
    let (in_px, in_py) = slab_px(&cam, tilted_slab, Vec2::new(100.0, sy0 + 50.0));
    let in_c = pixel(&narrow_buf, in_px, in_py);
    assert!(
        in_c[1] > 120 || in_c[2] > 160,
        "narrow slab clip must keep left interior visible, got {in_c:?}"
    );
    // Point at slab x=180 (inside UiClipRegion [60..220], outside 150px narrow slab clip) is clear!
    let (out_px, out_py) = slab_px(&cam, tilted_slab, Vec2::new(180.0, sy0 + 50.0));
    let out_c = pixel(&narrow_buf, out_px, out_py);
    assert!(
        is_clear(out_c),
        "narrow slab clip must clamp UiClipRegion right edge to clear color, got {out_c:?}"
    );
}
