//! Within-frame window batching painter-order, outset-frame, and cached-before-field parity.

use super::*;

#[test]
fn gpu_batched_opaque_and_translucent_overlapping_painter_order_parity() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    comp.register_texture(TEXTURE_ID, green_texture(&gpu));
    let mut theme = glyph_ui::ThemeTokens::dark();
    theme.radius_md = 8.0;
    theme.border_width = 1.25;
    comp.set_theme(theme);

    let mut term_a = Screen::new(26, 8);
    term_a.default_bg = rgb(14, 20, 30);
    term_a.default_fg = rgb(220, 235, 245);
    let style_a_bg = term_a.push_resolved_style(term_a.default_fg, rgb(40, 70, 120), 0, 0);
    let style_a_plain = term_a.push_resolved_style(term_a.default_fg, 0, 0, 0);
    for (c, ch) in "Terminal A batched 🔥".chars().enumerate() {
        term_a.row_mut(0)[c] = Cell {
            content: ch as u32,
            style: if c < 8 { style_a_bg } else { style_a_plain },
            ..Cell::BLANK
        };
    }
    term_a.touch_row(0);

    let mut term_b = Screen::new(26, 8);
    term_b.default_bg = rgb(24, 14, 28);
    term_b.default_fg = rgb(245, 225, 190);
    let style_b_plain = term_b.push_resolved_style(term_b.default_fg, 0, 0, 0);
    for (c, ch) in "Terminal B batched 123".chars().enumerate() {
        term_b.row_mut(1)[c] = Cell {
            content: ch as u32,
            style: style_b_plain,
            ..Cell::BLANK
        };
    }
    term_b.touch_row(1);

    let make_tb = |w: f32, title: &str| {
        let mut dl = UiDrawList::new(w, 24.0);
        dl.rects.push(UiRect {
            rect: [0.0, 0.0, w, 24.0],
            fill: [0.16, 0.19, 0.25, 1.0],
            border: [0.0; 4],
            border_width: 0.0,
            radius: 6.0,
            corners: 12,
            z: 0.0,
        });
        dl.texts.push(UiText {
            pos: [8.0, 4.0],
            text: title.to_owned(),
            color: [0.92, 0.95, 1.0, 1.0],
            font_px: 14.0,
            max_width: Some(w - 16.0),
            z: 0.2,
        });
        dl
    };
    let tb0 = make_tb(270.0, "term-0 (focused)");
    let tb1 = make_tb(270.0, "term-1 (urgent)");
    let tb2 = make_tb(270.0, "ui-panel-2");
    let tb3 = make_tb(270.0, "ui-panel-3");

    let mut ui_panel = UiDrawList::new(270.0, 120.0);
    ui_panel.rects.push(UiRect {
        rect: [10.0, 10.0, 250.0, 100.0],
        fill: [0.18, 0.28, 0.36, 0.92],
        border: [0.45, 0.72, 0.95, 1.0],
        border_width: 1.5,
        radius: 6.0,
        corners: 0,
        z: 0.1,
    });
    ui_panel.texts.push(UiText {
        pos: [22.0, 30.0],
        text: "Panel text line one".to_owned(),
        color: [0.95, 0.95, 0.98, 1.0],
        font_px: 15.0,
        max_width: Some(220.0),
        z: 0.3,
    });

    let mut hud_top = UiDrawList::new(W as f32, 24.0);
    hud_top.rects.push(UiRect {
        rect: [0.0, 0.0, W as f32, 24.0],
        fill: [0.08, 0.10, 0.14, 0.92],
        border: [0.0; 4],
        border_width: 0.0,
        radius: 0.0,
        corners: 0,
        z: 0.0,
    });
    hud_top.texts.push(UiText {
        pos: [12.0, 4.0],
        text: "TOP STATUS BAR".to_owned(),
        color: [0.95, 0.95, 0.95, 1.0],
        font_px: 14.0,
        max_width: None,
        z: 0.2,
    });

    let mut hud_bot = UiDrawList::new(W as f32, 24.0);
    hud_bot.rects.push(UiRect {
        rect: [0.0, 0.0, W as f32, 24.0],
        fill: [0.10, 0.12, 0.18, 0.92],
        border: [0.0; 4],
        border_width: 0.0,
        radius: 0.0,
        corners: 0,
        z: 0.0,
    });
    hud_bot.texts.push(UiText {
        pos: [12.0, 4.0],
        text: "BOTTOM DOCK".to_owned(),
        color: [0.85, 0.92, 1.0, 1.0],
        font_px: 14.0,
        max_width: None,
        z: 0.2,
    });

    fn make_win<'a>(
        id: u64,
        x: f32,
        y: f32,
        focused: bool,
        urgent: bool,
        tb: &'a UiDrawList,
        content: WindowContent<'a>,
    ) -> WindowDraw<'a> {
        let transform = Transform3D::from_translation(Vec3::new(x, -y, 0.0));
        let bounds = Bounds3D::flat(270.0, 160.0);
        WindowDraw {
            id: WindowId(id),
            transform,
            bounds,
            clip: Some(ClipBox::from_slab(transform, bounds)),
            focused,
            urgent,
            floating: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: Some(tb),
            content,
            overlays: &[],
            glyph_mode: None,
        }
    }

    // Part A: 4 non-overlapping opaque slabs + 2 disjoint HUD layers.
    let disjoint_wins = [
        make_win(
            601,
            20.0,
            34.0,
            true,
            false,
            &tb0,
            WindowContent::Terminal {
                screen: &term_a,
                cell_size: (9.0, 16.0),
                cursor_visible: true,
                cursor_focused: true,
                selection: None,
            },
        ),
        make_win(
            602,
            340.0,
            34.0,
            false,
            true,
            &tb1,
            WindowContent::Terminal {
                screen: &term_b,
                cell_size: (9.0, 16.0),
                cursor_visible: false,
                cursor_focused: true,
                selection: None,
            },
        ),
        make_win(
            603,
            20.0,
            210.0,
            false,
            false,
            &tb2,
            WindowContent::Ui(&ui_panel),
        ),
        make_win(
            604,
            340.0,
            210.0,
            false,
            false,
            &tb3,
            WindowContent::Ui(&ui_panel),
        ),
    ];
    let disjoint_hud = [
        HudLayerDraw {
            layer_id: LayerSurfaceId(601),
            rect: Rect2D::new(0.0, 0.0, W as f32, 24.0),
            draw_list: &hud_top,
        },
        HudLayerDraw {
            layer_id: LayerSurfaceId(602),
            rect: Rect2D::new(0.0, (H - 24) as f32, W as f32, 24.0),
            draw_list: &hud_bot,
        },
    ];

    for (mode, gles) in [
        (GlyphRenderMode::AnalyticSlug, false),
        (GlyphRenderMode::CachedAtlas, false),
        (GlyphRenderMode::AnalyticSlug, true),
        (GlyphRenderMode::CachedAtlas, true),
    ] {
        comp.set_gles_downlevel(gles);
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: ortho_camera(),
            clear_color: CLEAR,
            windows: &disjoint_wins,
            hud_layers: &disjoint_hud,
            drag_hint: None,
            glyph_mode: Some(mode),
        };
        comp.disable_window_batching = false;
        let px_batched = comp.render_to_rgba(&gpu, W, H, &frame);
        let dump_batched = comp.inspect_last_plan().expect("batched dump");

        comp.disable_window_batching = true;
        let px_seq = comp.render_to_rgba(&gpu, W, H, &frame);
        let dump_seq = comp.inspect_last_plan().expect("sequential dump");
        comp.disable_window_batching = false;

        assert_eq!(
            differing_pixels(&px_batched, &px_seq),
            0,
            "batched disjoint scene ({mode:?}, gles={gles}) must match sequential order bit-for-bit"
        );
        if mode == GlyphRenderMode::AnalyticSlug {
            let batched_world_cells = dump_batched
                .draws
                .iter()
                .filter(|d| d.pass == "world" && d.kind == "cells")
                .count();
            let seq_world_cells = dump_seq
                .draws
                .iter()
                .filter(|d| d.pass == "world" && d.kind == "cells")
                .count();
            assert_eq!(
                batched_world_cells, 1,
                "4 slabs must merge into 1 FieldText"
            );
            assert_eq!(seq_world_cells, 4);

            let batched_hud_cells = dump_batched
                .draws
                .iter()
                .filter(|d| d.pass == "hud" && d.kind == "cells")
                .count();
            let seq_hud_cells = dump_seq
                .draws
                .iter()
                .filter(|d| d.pass == "hud" && d.kind == "cells")
                .count();
            assert_eq!(
                batched_hud_cells, 1,
                "2 disjoint HUD layers must merge into 1 FieldText"
            );
            assert_eq!(seq_hud_cells, 2);
        }
    }
    comp.set_gles_downlevel(false);

    // Part B: Overlapping translucent slab + kill-armed hazard window + clipped subsurface overlay
    // + overlapping translucent HUD modal over top bar must preserve strict painter's order!
    let overlay_above = [SurfaceOverlay {
        texture_id: TEXTURE_ID,
        offset: (20.0, 20.0),
        size: (80.0, 50.0),
        size_px: (16, 16),
        premultiplied: false,
        src_rect: None,
        z_order: 1,
        clipped_to_parent: true,
    }];
    let mut win_overlay = make_win(
        610,
        30.0,
        40.0,
        false,
        false,
        &tb0,
        WindowContent::Terminal {
            screen: &term_a,
            cell_size: (9.0, 16.0),
            cursor_visible: true,
            cursor_focused: true,
            selection: None,
        },
    );
    win_overlay.overlays = &overlay_above;

    let mut win_translucent = make_win(
        611,
        110.0,
        80.0,
        true,
        false,
        &tb2,
        WindowContent::Ui(&ui_panel),
    );
    win_translucent.opacity = 0.65;

    let mut win_hazard = make_win(
        612,
        240.0,
        120.0,
        false,
        true,
        &tb1,
        WindowContent::Terminal {
            screen: &term_b,
            cell_size: (9.0, 16.0),
            cursor_visible: false,
            cursor_focused: true,
            selection: None,
        },
    );
    win_hazard.kill_arm_progress = 0.6;

    let mut hud_modal = UiDrawList::new(260.0, 90.0);
    hud_modal.rects.push(UiRect {
        rect: [0.0, 0.0, 260.0, 90.0],
        fill: [0.85, 0.25, 0.25, 0.55],
        border: [1.0, 0.8, 0.8, 1.0],
        border_width: 1.0,
        radius: 6.0,
        corners: 0,
        z: 0.0,
    });
    hud_modal.texts.push(UiText {
        pos: [12.0, 10.0],
        text: "OVERLAPPING MODAL".to_owned(),
        color: [1.0, 1.0, 1.0, 1.0],
        font_px: 14.0,
        max_width: None,
        z: 0.2,
    });

    let overlapping_wins = [win_overlay, win_translucent, win_hazard];
    let overlapping_hud = [
        HudLayerDraw {
            layer_id: LayerSurfaceId(610),
            rect: Rect2D::new(0.0, 0.0, W as f32, 24.0),
            draw_list: &hud_top,
        },
        HudLayerDraw {
            layer_id: LayerSurfaceId(611),
            rect: Rect2D::new(20.0, 6.0, 260.0, 90.0),
            draw_list: &hud_modal,
        },
    ];
    let overlap_frame = ComposeFrame {
        output_id: OutputId(1),
        camera: ortho_camera(),
        clear_color: CLEAR,
        windows: &overlapping_wins,
        hud_layers: &overlapping_hud,
        drag_hint: None,
        glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
    };
    comp.disable_window_batching = false;
    let px_overlap_a = comp.render_to_rgba(&gpu, W, H, &overlap_frame);
    comp.disable_window_batching = true;
    let px_overlap_b = comp.render_to_rgba(&gpu, W, H, &overlap_frame);
    comp.disable_window_batching = false;
    assert_eq!(
        differing_pixels(&px_overlap_a, &px_overlap_b),
        0,
        "overlapping/translucent/hazard/modal scene must preserve exact painter's order"
    );
}

#[test]
fn gpu_batched_outset_frame_full_bleed_texture_and_terminal_parity() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    comp.register_texture(TEXTURE_ID, green_texture(&gpu));
    let mut theme = glyph_ui::ThemeTokens::dark();
    theme.radius_md = 8.0;
    theme.border_width = 1.5;
    theme.border_focused = glyph_ui::Color::rgba(0.25, 0.60, 1.0, 1.0);
    theme.border_urgent = glyph_ui::Color::rgba(1.0, 0.30, 0.20, 1.0);
    theme.border_subtle = glyph_ui::Color::rgba(0.55, 0.65, 0.75, 0.85);
    comp.set_theme(theme);

    // Full-bleed terminal matching slab size (24*10 = 240, 10*15 = 150) with bright boundary fills.
    let mut term = Screen::new(24, 10);
    term.default_bg = rgb(220, 60, 180);
    term.default_fg = rgb(250, 250, 250);
    let style_edge = term.push_resolved_style(rgb(255, 240, 120), rgb(30, 210, 140), 0, 0);
    let style_inner = term.push_resolved_style(term.default_fg, 0, 0, 0);
    for r in 0..10 {
        for c in 0..24 {
            let is_edge = r == 0 || r == 9 || c == 0 || c == 23;
            term.row_mut(r)[c] = Cell {
                content: if is_edge { b'#' as u32 } else { b'.' as u32 },
                style: if is_edge { style_edge } else { style_inner },
                ..Cell::BLANK
            };
        }
        term.touch_row(r);
    }

    let mut tb = UiDrawList::new(240.0, 22.0);
    tb.rects.push(UiRect {
        rect: [0.0, 0.0, 240.0, 22.0],
        fill: [0.22, 0.30, 0.42, 1.0],
        border: [0.0; 4],
        border_width: 0.0,
        radius: 8.0,
        corners: 12,
        z: 0.0,
    });
    tb.texts.push(UiText {
        pos: [6.0, 3.0],
        text: "Texture slab".to_owned(),
        color: [0.96, 0.98, 1.0, 1.0],
        font_px: 14.0,
        max_width: Some(220.0),
        z: 0.2,
    });

    fn make_slab<'a>(
        id: u64,
        x: f32,
        y: f32,
        focused: bool,
        urgent: bool,
        title_bar: Option<&'a UiDrawList>,
        content: WindowContent<'a>,
    ) -> WindowDraw<'a> {
        let transform = Transform3D::from_translation(Vec3::new(x, -y, 0.0));
        let bounds = Bounds3D::flat(240.0, 150.0);
        WindowDraw {
            id: WindowId(id),
            transform,
            bounds,
            clip: Some(ClipBox::from_slab(transform, bounds)),
            focused,
            urgent,
            floating: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar,
            content,
            overlays: &[],
            glyph_mode: None,
        }
    }

    let wins = [
        // Slab 1: full-bleed WindowContent::Texture (no title bar) with focused outset frame.
        make_slab(
            751,
            30.0,
            30.0,
            true,
            false,
            None,
            WindowContent::Texture {
                texture_id: TEXTURE_ID,
                size_px: (64, 64),
                expect_px: (64, 64),
                premultiplied: false,
                src_rect: None,
            },
        ),
        // Slab 2: full-bleed Terminal (no title bar) with urgent outset frame.
        make_slab(
            752,
            330.0,
            30.0,
            false,
            true,
            None,
            WindowContent::Terminal {
                screen: &term,
                cell_size: (10.0, 15.0),
                cursor_visible: true,
                cursor_focused: true,
                selection: None,
            },
        ),
        // Slab 3: title-barred full-bleed Texture with subtle outset frame.
        make_slab(
            753,
            180.0,
            220.0,
            false,
            false,
            Some(&tb),
            WindowContent::Texture {
                texture_id: TEXTURE_ID,
                size_px: (64, 64),
                expect_px: (64, 64),
                premultiplied: false,
                src_rect: None,
            },
        ),
    ];

    let cameras = [
        (
            "fractional-pan-zoom",
            StageCamera {
                target: Vec3::new(320.37, -200.63, 0.0),
                zoom: 0.93,
                ..StageCamera::default()
            },
        ),
        (
            "zoomed-out-ortho",
            StageCamera {
                target: Vec3::new(320.25, -200.25, 0.0),
                zoom: 0.55,
                ..StageCamera::default()
            },
        ),
        ("perspective", perspective_camera()),
    ];

    for (cam_label, camera) in cameras {
        for (mode, gles) in [
            (GlyphRenderMode::AnalyticSlug, false),
            (GlyphRenderMode::CachedAtlas, false),
            (GlyphRenderMode::AnalyticSlug, true),
            (GlyphRenderMode::CachedAtlas, true),
        ] {
            comp.set_gles_downlevel(gles);
            let frame = ComposeFrame {
                output_id: OutputId(1),
                camera,
                clear_color: CLEAR,
                windows: &wins,
                hud_layers: &[],
                drag_hint: None,
                glyph_mode: Some(mode),
            };
            comp.disable_window_batching = false;
            let px_batched = comp.render_to_rgba(&gpu, W, H, &frame);
            let dump_batched = comp.inspect_last_plan().expect("batched dump");

            comp.disable_window_batching = true;
            let px_seq = comp.render_to_rgba(&gpu, W, H, &frame);
            comp.disable_window_batching = false;

            let diff = differing_pixels(&px_batched, &px_seq);
            assert_eq!(
                diff, 0,
                "{cam_label} ({mode:?}, gles={gles}): batched outset-frame full-bleed scene must match sequential bit-exact ({diff} differing pixels)"
            );

            // Confirm batching actually ran and outset frames land after slab content (Phase 5).
            let world_kinds: Vec<&str> = dump_batched
                .draws
                .iter()
                .filter(|d| d.pass == "world")
                .map(|d| d.kind.as_ref())
                .collect();
            let last_quad = world_kinds
                .iter()
                .rposition(|&k| k == "quad")
                .expect("batched scene must include textured slabs");
            let last_shapes = world_kinds
                .iter()
                .rposition(|&k| k == "shapes")
                .expect("batched scene must include outset frame shapes");
            assert!(
                last_shapes > last_quad,
                "{cam_label} ({mode:?}, gles={gles}): outset frame shapes must emit after quad/text phases: {world_kinds:?}"
            );
        }
    }
    comp.set_gles_downlevel(false);
}

#[test]
fn gpu_batched_cached_before_field_blend_order_parity() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    let mut theme = glyph_ui::ThemeTokens::dark();
    theme.radius_md = 4.0;
    comp.set_theme(theme);

    // Overlapping cached ASCII glyph ("WW") and analytic bitmap emoji ("🔥") at the exact same
    // position and Z so reversing `CellsCached` vs `FieldText` changes blended pixels!
    let make_overlap_ui = |w: f32, h: f32| {
        let mut dl = UiDrawList::new(w, h);
        dl.rects.push(UiRect {
            rect: [0.0, 0.0, w, h],
            fill: [0.12, 0.14, 0.20, 1.0],
            border: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            corners: 0,
            z: 0.0,
        });
        dl.texts.push(UiText {
            pos: [12.0, 8.0],
            text: "WW".to_owned(),
            color: [1.0, 0.15, 0.15, 0.65],
            font_px: 20.0,
            max_width: None,
            z: 0.2,
        });
        dl.texts.push(UiText {
            pos: [12.0, 8.0],
            text: "🔥".to_owned(),
            color: [1.0, 1.0, 1.0, 0.70],
            font_px: 20.0,
            max_width: None,
            z: 0.2,
        });
        dl
    };

    let ui_a = make_overlap_ui(220.0, 100.0);
    let ui_b = make_overlap_ui(220.0, 100.0);
    let hud_top = make_overlap_ui(W as f32, 36.0);
    let hud_bot = make_overlap_ui(W as f32, 36.0);

    // Also include a terminal slab with cached ASCII + overflow emoji (`🔥`) so both
    // `TerminalCached` -> `TerminalOverflow` and `CellsCached` -> `FieldText` are verified.
    let mut term = Screen::new(18, 4);
    term.default_bg = rgb(16, 20, 28);
    term.default_fg = rgb(230, 235, 245);
    let style_term = term.push_resolved_style(term.default_fg, 0, 0, 0);
    for (c, ch) in "Cached + 🔥".chars().enumerate() {
        term.row_mut(0)[c] = Cell {
            content: ch as u32,
            style: style_term,
            ..Cell::BLANK
        };
    }
    term.touch_row(0);

    fn make_win<'a>(id: u64, x: f32, y: f32, content: WindowContent<'a>) -> WindowDraw<'a> {
        let transform = Transform3D::from_translation(Vec3::new(x, -y, 0.0));
        let bounds = Bounds3D::flat(220.0, 100.0);
        WindowDraw {
            id: WindowId(id),
            transform,
            bounds,
            clip: Some(ClipBox::from_slab(transform, bounds)),
            focused: false,
            urgent: false,
            floating: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content,
            overlays: &[],
            glyph_mode: None,
        }
    }

    let wins = [
        make_win(761, 30.0, 60.0, WindowContent::Ui(&ui_a)),
        make_win(762, 340.0, 60.0, WindowContent::Ui(&ui_b)),
        make_win(
            763,
            30.0,
            210.0,
            WindowContent::Terminal {
                screen: &term,
                cell_size: (9.0, 16.0),
                cursor_visible: false,
                cursor_focused: true,
                selection: None,
            },
        ),
    ];
    let huds = [
        HudLayerDraw {
            layer_id: LayerSurfaceId(761),
            rect: Rect2D::new(0.0, 0.0, W as f32, 36.0),
            draw_list: &hud_top,
        },
        HudLayerDraw {
            layer_id: LayerSurfaceId(762),
            rect: Rect2D::new(0.0, (H - 36) as f32, W as f32, 36.0),
            draw_list: &hud_bot,
        },
    ];

    let frame = ComposeFrame {
        output_id: OutputId(1),
        camera: ortho_camera(),
        clear_color: CLEAR,
        windows: &wins,
        hud_layers: &huds,
        drag_hint: None,
        glyph_mode: Some(GlyphRenderMode::CachedAtlas),
    };

    comp.disable_window_batching = false;
    let px_batched = comp.render_to_rgba(&gpu, W, H, &frame);
    let dump_batched = comp.inspect_last_plan().expect("batched dump");

    comp.disable_window_batching = true;
    let px_seq = comp.render_to_rgba(&gpu, W, H, &frame);
    comp.disable_window_batching = false;

    let diff = differing_pixels(&px_batched, &px_seq);
    assert_eq!(
        diff, 0,
        "batched CellsCached -> FieldText blend order must match sequential bit-exact ({diff} differing pixels)"
    );

    for pass_name in ["world", "hud"] {
        let kinds: Vec<&str> = dump_batched
            .draws
            .iter()
            .filter(|d| d.pass == pass_name)
            .map(|d| d.kind.as_ref())
            .collect();
        let last_cached = kinds
            .iter()
            .rposition(|&k| k == "cells_cached" || k == "terminal_cached")
            .unwrap_or_else(|| panic!("{pass_name} pass must emit cells_cached: {kinds:?}"));
        let first_field = kinds
            .iter()
            .position(|&k| k == "cells" || k == "terminal_overflow")
            .unwrap_or_else(|| panic!("{pass_name} pass must emit field cells: {kinds:?}"));
        assert!(
            last_cached < first_field,
            "{pass_name} pass must emit all cached text before field text: {kinds:?}"
        );
        if pass_name == "world" {
            assert!(
                kinds.contains(&"terminal_cached") && kinds.contains(&"terminal_overflow"),
                "world pass must exercise terminal_cached + terminal_overflow ordering: {kinds:?}"
            );
        }
    }
}

#[test]
fn gpu_clipped_ui_slab_excluded_from_batch_matches_sequential_parity() {
    use glyph_ui::UiClipRegion;

    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

    let mut plain_ui = UiDrawList::new(220.0, 140.0);
    plain_ui.rects.push(UiRect {
        rect: [8.0, 8.0, 204.0, 124.0],
        fill: [0.16, 0.22, 0.30, 1.0],
        border: [0.4, 0.6, 0.85, 1.0],
        border_width: 1.0,
        radius: 4.0,
        corners: 0,
        z: 0.1,
    });
    plain_ui.texts.push(UiText {
        pos: [16.0, 24.0],
        text: "Plain batchable slab".to_owned(),
        color: [0.95, 0.96, 1.0, 1.0],
        font_px: 14.0,
        max_width: Some(180.0),
        z: 0.2,
    });

    let mut clipped_ui = UiDrawList::new(220.0, 140.0);
    clipped_ui.clips.push(UiClipRegion {
        rect: [20.0, 20.0, 160.0, 80.0],
        rects: vec![UiRect {
            rect: [0.0, 0.0, 210.0, 130.0],
            fill: [0.10, 0.65, 0.72, 1.0],
            border: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            corners: 0,
            z: 0.2,
        }],
        texts: vec![UiText {
            pos: [4.0, 44.0],
            text: "CLIPPED SLAB TEXT OVERFLOW".to_owned(),
            color: [1.0, 1.0, 1.0, 1.0],
            font_px: 18.0,
            max_width: None,
            z: 0.3,
        }],
    });

    let make_win = |id: u64, x: f32, y: f32, content| {
        let transform = Transform3D::from_translation(Vec3::new(x, -y, 0.0));
        let bounds = Bounds3D::flat(220.0, 140.0);
        WindowDraw {
            id: WindowId(id),
            transform,
            bounds,
            clip: Some(ClipBox::from_slab(transform, bounds)),
            focused: id == 781,
            urgent: false,
            floating: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content,
            overlays: &[],
            glyph_mode: None,
        }
    };

    let wins = [
        make_win(781, 30.0, 40.0, WindowContent::Ui(&plain_ui)),
        make_win(782, 310.0, 40.0, WindowContent::Ui(&clipped_ui)),
        make_win(783, 30.0, 210.0, WindowContent::Ui(&plain_ui)),
    ];
    let frame = ComposeFrame {
        output_id: OutputId(1),
        camera: ortho_camera(),
        clear_color: CLEAR,
        windows: &wins,
        hud_layers: &[],
        drag_hint: None,
        glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
    };

    comp.disable_window_batching = false;
    let px_batched = comp.render_to_rgba(&gpu, W, H, &frame);
    comp.disable_window_batching = true;
    let px_seq = comp.render_to_rgba(&gpu, W, H, &frame);
    comp.disable_window_batching = false;

    assert_eq!(
        differing_pixels(&px_batched, &px_seq),
        0,
        "scene mixing clipped UI slab and batchable slabs must match sequential bit-exact"
    );
}
