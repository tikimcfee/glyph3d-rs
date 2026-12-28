//! Lazy `CachedAtlas` allocation, steady-state parity, mode precedence, mid-frame wraps,
//! shader reload invalidation, and sparse overflow compaction.

use super::*;

#[test]
fn gpu_stage2_cached_atlas_matches_analytic_slug_and_hits_steady_state() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    assert!(
        comp.supports_glyph_cache(),
        "test GPU adapter must support R8Unorm/Rgba8Unorm glyph cache"
    );
    assert_eq!(comp.glyph_mode(), GlyphRenderMode::AnalyticSlug);

    let mut screen = Screen::new(26, 8);
    screen.default_bg = term_cells::rgb(12, 16, 24);
    screen.default_fg = term_cells::rgb(230, 236, 245);
    let lines = [
        "Hello Stage 2 Atlas!",
        "ABCDEFGHIJKLM 0123456789",
        "abcdefghijklmnopqrstuvwxyz",
        "{}[];:,.<>/?!@#$%^&*()",
    ];
    let default_fg = screen.default_fg;
    let st_default = screen.push_resolved_style(default_fg, 0, 0, 0);
    let st_green = screen.push_resolved_style(term_cells::rgb(90, 230, 140), 0, 0, 0);
    let st_red_bg = screen.push_resolved_style(default_fg, term_cells::rgb(140, 35, 50), 0, 0);
    let st_ul = screen.push_resolved_style(
        default_fg,
        0,
        0,
        term_cells::attrs::UNDERLINE_SINGLE << term_cells::attrs::UNDERLINE_SHIFT,
    );
    for (r, line) in lines.iter().enumerate() {
        for (c, ch) in line.chars().enumerate() {
            let cell = &mut screen.row_mut(r as u16)[c];
            cell.content = ch as u32;
            cell.style = if r == 1 {
                st_green
            } else if r == 2 && c < 6 {
                st_red_bg
            } else if r == 3 && c < 8 {
                st_ul
            } else {
                st_default
            };
        }
        screen.touch_row(r as u16);
    }
    screen.cursor = term_cells::Cursor {
        col: 2,
        row: 0,
        visible: true,
        shape: term_cells::CursorShape::Block,
        blink: false,
        wide_tail: false,
    };

    let cell_size = (12.0f32, 24.0f32);
    let bw = f32::from(screen.cols) * cell_size.0;
    let bh = f32::from(screen.rows) * cell_size.1;
    let tw = bw as u32;
    let th = (bh as u32) + 32;
    let mut hud = glyph_ui::UiDrawList::new(tw as f32, th as f32);
    hud.texts.push(glyph_ui::UiText {
        pos: [8.0, bh + 6.0],
        text: "HUD Status: 100% crisp".to_owned(),
        color: [0.95, 0.9, 0.4, 1.0],
        font_px: 18.0,
        max_width: Some(tw as f32 - 16.0),
        z: 1.0,
    });
    let cam = StageCamera {
        target: Vec3::new(tw as f32 * 0.5, -(th as f32) * 0.5, 0.0),
        ..StageCamera::default()
    };
    let make_frame = |mode: Option<GlyphRenderMode>| {
        let win = WindowDraw {
            id: WindowId(71),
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
                cursor_visible: true,
                cursor_focused: true,
                selection: None,
            },
            overlays: &[],
            glyph_mode: None,
        };
        let hud_layer = HudLayerDraw {
            layer_id: LayerSurfaceId(71),
            rect: Rect2D::new(0.0, 0.0, tw as f32, th as f32),
            draw_list: &hud,
        };
        (win, hud_layer, mode)
    };

    let (win_a, hud_a, mode_a) = make_frame(Some(GlyphRenderMode::AnalyticSlug));
    let frame_a = ComposeFrame {
        output_id: OutputId(1),
        camera: cam,
        clear_color: [0.05, 0.06, 0.09, 1.0],
        windows: &[win_a],
        hud_layers: &[hud_a],
        drag_hint: None,
        glyph_mode: mode_a,
    };
    let px_analytic = comp.render_to_rgba(&gpu, tw, th, &frame_a);
    let stats_a = comp.stats();
    assert_eq!(stats_a.glyph_cache_bakes, 0);
    let dump_a = comp.inspect_last_plan().expect("plan after analytic");
    assert!(dump_a.draws.iter().any(|d| d.kind == "terminal"));
    assert!(dump_a.draws.iter().any(|d| d.kind == "cells"));

    let (win_c, hud_c, mode_c) = make_frame(Some(GlyphRenderMode::CachedAtlas));
    let frame_c = ComposeFrame {
        output_id: OutputId(1),
        camera: cam,
        clear_color: [0.05, 0.06, 0.09, 1.0],
        windows: &[win_c],
        hud_layers: &[hud_c],
        drag_hint: None,
        glyph_mode: mode_c,
    };
    let px_cached_1 = comp.render_to_rgba(&gpu, tw, th, &frame_c);
    let stats_c1 = comp.stats();
    assert!(
        stats_c1.glyph_cache_bakes > 20,
        "first CachedAtlas frame must bake unique glyphs, got {stats_c1:?}"
    );
    let dump_c = comp.inspect_last_plan().expect("plan after cached");
    assert!(dump_c.draws.iter().any(|d| d.kind == "terminal_cached"));
    assert!(dump_c.draws.iter().any(|d| d.kind == "cells_cached"));

    // Second frame with identical content: zero bakes, zero uploads, byte-identical output.
    let px_cached_2 = comp.render_to_rgba(&gpu, tw, th, &frame_c);
    let stats_c2 = comp.stats();
    assert_eq!(stats_c2.glyph_cache_bakes, 0, "steady state: {stats_c2:?}");
    assert_eq!(stats_c2.terminal_uploads, 0, "steady state: {stats_c2:?}");
    assert_eq!(
        stats_c2.terminal_rows_rebuilt, 0,
        "steady state: {stats_c2:?}"
    );
    assert_eq!(
        px_cached_1, px_cached_2,
        "steady state frame must be identical"
    );

    // Verify glyphs actually drew bright ink pixels and match analytic Slug tightly.
    let mut bright_ink = 0usize;
    let mut term_max_diff = 0u32;
    let mut term_sum_diff = 0u64;
    let mut term_max_xy = (0u32, 0u32);
    let mut hud_max_diff = 0u32;
    let mut hud_sum_diff = 0u64;
    let mut hud_max_xy = (0u32, 0u32);
    let term_h = bh as u32;
    for y in 0..th {
        for x in 0..tw {
            let idx = (y * tw + x) as usize * 4;
            let a = &px_analytic[idx..idx + 4];
            let c = &px_cached_1[idx..idx + 4];
            if a[0] > 180 && a[1] > 180 && a[2] > 180 {
                bright_ink += 1;
            }
            let mut px_d = 0u32;
            for ch in 0..4 {
                px_d = px_d.max(u32::from(a[ch].abs_diff(c[ch])));
                if y < term_h {
                    term_sum_diff += u64::from(a[ch].abs_diff(c[ch]));
                } else {
                    hud_sum_diff += u64::from(a[ch].abs_diff(c[ch]));
                }
            }
            if y < term_h {
                if px_d > term_max_diff {
                    term_max_diff = px_d;
                    term_max_xy = (x, y);
                }
            } else if px_d > hud_max_diff {
                hud_max_diff = px_d;
                hud_max_xy = (x, y);
            }
        }
    }
    let term_mean = term_sum_diff as f64 / (tw * term_h * 4) as f64;
    let hud_mean = hud_sum_diff as f64 / (tw * (th - term_h) * 4) as f64;
    dump_sized("stage2-analytic", tw, th, &px_analytic);
    dump_sized("stage2-cached", tw, th, &px_cached_1);
    assert!(
        bright_ink > 200,
        "test scene must draw real glyph ink: {bright_ink}"
    );
    assert!(
        term_mean < 0.05 && term_max_diff <= 4,
        "CachedAtlas terminal (integer cell grid) must match AnalyticSlug tightly (mean={term_mean:.4}, max={term_max_diff} at {term_max_xy:?})"
    );
    assert!(
        hud_mean < 2.0,
        "CachedAtlas HUD text must closely match AnalyticSlug (mean={hud_mean:.4}, max={hud_max_diff} at {hud_max_xy:?})"
    );
}

#[test]
fn gpu_stage2_explicit_mode_precedence_and_oversized_fallback() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

    let mut screen = Screen::new(8, 2);
    let st_hi = screen.push_resolved_style(term_cells::rgb(240, 240, 240), 0, 0, 0);
    for (c, ch) in "Hi!".chars().enumerate() {
        screen.row_mut(0)[c].content = ch as u32;
        screen.row_mut(0)[c].style = st_hi;
    }
    screen.touch_row(0);

    // Explicitly mix AnalyticSlug (window 1) and CachedAtlas (window 2) in one frame under a
    // Perspective camera (verifying there is NO implicit 2D-vs-3D camera heuristic).
    comp.set_glyph_mode(GlyphRenderMode::CachedAtlas);
    let win_analytic = WindowDraw {
        id: WindowId(81),
        transform: Transform3D::from_translation(Vec3::new(0.0, 0.0, 0.0)),
        bounds: Bounds3D::flat(96.0, 48.0),
        clip: None,
        focused: false,
        urgent: false,
        floating: false,
        kill_arm_progress: 0.0,
        opacity: 1.0,
        title_bar: None,
        content: WindowContent::Terminal {
            screen: &screen,
            cell_size: (12.0, 24.0),
            cursor_visible: false,
            cursor_focused: true,
            selection: None,
        },
        overlays: &[],
        glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
    };
    let win_cached = WindowDraw {
        id: WindowId(82),
        transform: Transform3D::from_translation(Vec3::new(110.0, 0.0, 0.0)),
        bounds: Bounds3D::flat(96.0, 48.0),
        clip: None,
        focused: false,
        urgent: false,
        floating: false,
        kill_arm_progress: 0.0,
        opacity: 1.0,
        title_bar: None,
        content: WindowContent::Terminal {
            screen: &screen,
            cell_size: (12.0, 24.0),
            cursor_visible: false,
            cursor_focused: true,
            selection: None,
        },
        overlays: &[],
        glyph_mode: None,
    };
    let mut hud = glyph_ui::UiDrawList::new(W as f32, H as f32);
    // Normal 18px text (cached) + oversized 80px text (> CACHE_MAX_GLYPH_H=64 -> analytic overflow).
    hud.texts.push(glyph_ui::UiText {
        pos: [12.0, 12.0],
        text: "small".to_owned(),
        color: [1.0, 1.0, 1.0, 1.0],
        font_px: 18.0,
        max_width: None,
        z: 1.0,
    });
    hud.texts.push(glyph_ui::UiText {
        pos: [12.0, 48.0],
        text: "BIG".to_owned(),
        color: [1.0, 0.5, 0.2, 1.0],
        font_px: 80.0,
        max_width: None,
        z: 1.0,
    });
    let hud_layers = [HudLayerDraw {
        layer_id: LayerSurfaceId(81),
        rect: Rect2D::new(0.0, 0.0, W as f32, H as f32),
        draw_list: &hud,
    }];
    let mixed_frame = ComposeFrame {
        output_id: OutputId(1),
        camera: perspective_camera(),
        clear_color: [0.0, 0.0, 0.0, 1.0],
        windows: &[win_analytic, win_cached],
        hud_layers: &hud_layers,
        drag_hint: None,
        glyph_mode: None,
    };
    let px_mixed = comp.render_to_rgba(&gpu, W, H, &mixed_frame);
    let dump = comp.inspect_last_plan().expect("plan after mixed");
    assert!(
        dump.draws.iter().any(|d| d.kind == "terminal"),
        "per-window AnalyticSlug override must emit analytic terminal draw: {:?}",
        dump.draws
    );
    assert!(
        dump.draws.iter().any(|d| d.kind == "terminal_cached"),
        "inherited CachedAtlas must emit cached terminal draw even in Perspective: {:?}",
        dump.draws
    );
    assert!(
        dump.draws
            .iter()
            .any(|d| d.pass == "hud" && d.kind == "cells_cached"),
        "small HUD text must use cells_cached: {:?}",
        dump.draws
    );
    assert!(
        dump.draws
            .iter()
            .any(|d| d.pass == "hud" && d.kind == "cells"),
        "oversized 80px HUD text must fall back to analytic cells: {:?}",
        dump.draws
    );

    // Oversized 80px "BIG" text must actually render orange pixels (not clipped or dropped).
    let orange_px = px_mixed
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[0] > 200 && p[1] > 80 && p[1] < 180 && p[2] < 90)
        .count();
    assert!(
        orange_px > 200,
        "oversized 80px glyph fallback must render visibly, got {orange_px} px"
    );

    // Oversized terminal cell (> 64px tall) in CachedAtlas mode falls back cleanly via TerminalOverflow.
    let make_big_term = |mode: GlyphRenderMode| WindowDraw {
        id: WindowId(83),
        transform: Transform3D::from_translation(Vec3::new(0.0, 0.0, 0.0)),
        bounds: Bounds3D::flat(320.0, 160.0),
        clip: None,
        focused: false,
        urgent: false,
        floating: false,
        kill_arm_progress: 0.0,
        opacity: 1.0,
        title_bar: None,
        content: WindowContent::Terminal {
            screen: &screen,
            cell_size: (40.0, 80.0),
            cursor_visible: false,
            cursor_focused: true,
            selection: None,
        },
        overlays: &[],
        glyph_mode: Some(mode),
    };
    let big_term_cached_win = [make_big_term(GlyphRenderMode::CachedAtlas)];
    let big_term_frame = ComposeFrame {
        output_id: OutputId(1),
        camera: StageCamera {
            target: Vec3::new(160.0, -80.0, 0.0),
            ..StageCamera::default()
        },
        clear_color: [0.0, 0.0, 0.0, 1.0],
        windows: &big_term_cached_win,
        hud_layers: &[],
        drag_hint: None,
        glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
    };
    let px_big_cached = comp.render_to_rgba(&gpu, 320, 160, &big_term_frame);
    let dump_big = comp.inspect_last_plan().expect("plan after big term");
    assert!(
        dump_big.draws.iter().any(|d| d.kind == "terminal_overflow"),
        "oversized terminal cells must emit terminal_overflow: {:?}",
        dump_big.draws
    );
    let big_term_analytic_win = [make_big_term(GlyphRenderMode::AnalyticSlug)];
    let big_analytic_frame = ComposeFrame {
        windows: &big_term_analytic_win,
        ..big_term_frame
    };
    let px_big_analytic = comp.render_to_rgba(&gpu, 320, 160, &big_analytic_frame);
    assert_eq!(
        px_big_cached, px_big_analytic,
        "oversized terminal fallback must be pixel-identical to AnalyticSlug"
    );
}

#[test]
fn gpu_stage2_reload_cells_shader_invalidates_and_rebakes_glyph_cache() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    comp.set_glyph_mode(GlyphRenderMode::CachedAtlas);

    let mut hud = glyph_ui::UiDrawList::new(160.0, 64.0);
    hud.texts.push(glyph_ui::UiText {
        pos: [8.0, 16.0],
        text: "RELOAD".to_owned(),
        color: [1.0, 1.0, 1.0, 1.0],
        font_px: 20.0,
        max_width: None,
        z: 1.0,
    });
    let frame = ComposeFrame {
        output_id: OutputId(1),
        camera: ortho_camera(),
        clear_color: [0.0, 0.0, 0.0, 1.0],
        windows: &[],
        hud_layers: &[HudLayerDraw {
            layer_id: LayerSurfaceId(95),
            rect: Rect2D::new(0.0, 0.0, 160.0, 64.0),
            draw_list: &hud,
        }],
        drag_hint: None,
        glyph_mode: None,
    };

    let _ = comp.render_to_rgba(&gpu, 160, 64, &frame);
    assert!(comp.stats().glyph_cache_bakes > 0);
    let _ = comp.render_to_rgba(&gpu, 160, 64, &frame);
    assert_eq!(comp.stats().glyph_cache_bakes, 0);

    // Reloading `StageShaderKind::Cells` (unified `glyph_field_derived.wgsl`) must rebuild the
    // bake pipeline and clear the cached atlas.
    comp.reload_shader(
        &gpu.device,
        StageShaderKind::Cells,
        GLYPH_FIELD_DERIVED_WGSL,
    )
    .expect("reload built-in unified cells shader");
    let _ = comp.render_to_rgba(&gpu, 160, 64, &frame);
    assert!(
        comp.stats().glyph_cache_bakes > 0,
        "reload_shader(Cells) must force glyph cache re-bake"
    );
}

#[test]
fn gpu_stage2_midframe_atlas_wrap_replans_both_windows_cleanly() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    comp.set_glyph_mode(GlyphRenderMode::CachedAtlas);

    let mut s1 = Screen::new(8, 2);
    let st1 = s1.push_resolved_style(term_cells::rgb(240, 240, 240), 0, 0, 0);
    for (c, ch) in "WIN_ONE".chars().enumerate() {
        s1.row_mut(0)[c].content = ch as u32;
        s1.row_mut(0)[c].style = st1;
    }
    s1.touch_row(0);
    let mut s2 = Screen::new(8, 2);
    let st2 = s2.push_resolved_style(term_cells::rgb(120, 240, 160), 0, 0, 0);
    for (c, ch) in "WIN_TWO!".chars().enumerate() {
        s2.row_mut(0)[c].content = ch as u32;
        s2.row_mut(0)[c].style = st2;
    }
    s2.touch_row(0);

    let cell_size = (12.0f32, 24.0f32);
    let cam = StageCamera {
        target: Vec3::new(110.0, -32.0, 0.0),
        ..StageCamera::default()
    };
    let wins = [
        WindowDraw {
            id: WindowId(96),
            transform: Transform3D::from_translation(Vec3::new(4.0, -4.0, 0.0)),
            bounds: Bounds3D::flat(96.0, 48.0),
            clip: None,
            focused: false,
            urgent: false,
            floating: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Terminal {
                screen: &s1,
                cell_size,
                cursor_visible: false,
                cursor_focused: true,
                selection: None,
            },
            overlays: &[],
            glyph_mode: None,
        },
        WindowDraw {
            id: WindowId(97),
            transform: Transform3D::from_translation(Vec3::new(112.0, -4.0, 0.0)),
            bounds: Bounds3D::flat(96.0, 48.0),
            clip: None,
            focused: false,
            urgent: false,
            floating: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Terminal {
                screen: &s2,
                cell_size,
                cursor_visible: false,
                cursor_focused: true,
                selection: None,
            },
            overlays: &[],
            glyph_mode: None,
        },
    ];
    let frame_analytic = ComposeFrame {
        output_id: OutputId(1),
        camera: cam,
        clear_color: [0.0, 0.0, 0.0, 1.0],
        windows: &wins,
        hud_layers: &[],
        drag_hint: None,
        glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
    };
    let px_analytic = comp.render_to_rgba(&gpu, 220, 64, &frame_analytic);

    // Fill the atlas to exact capacity minus 6 slots (12x24 + 2px gutter = 14x26 per tile).
    // Window 1 ("WIN_ONE", 6 unique glyphs) packs in `epoch_pre_wrap`, then Window 2 ("WIN_TWO!",
    // +2 unique glyphs) overflows and forces a mid-frame wrap + full replan of both windows.
    comp.ensure_glyph_cache(&gpu);
    let epoch_pre_wrap = {
        let atlas = &mut comp.glyph_cache.as_mut().expect("glyph cache").atlas;
        atlas.clear();
        let cols = usize::from(atlas.width()) / 14;
        let rows = usize::from(atlas.height()) / 26;
        let cap = cols * rows;
        for i in 0..cap.saturating_sub(6) {
            let _ = atlas.get_or_insert(glyph_font::GlyphCacheKey {
                slot: 400_000 + i as u32,
                width_px: 12,
                height_px: 24,
            });
        }
        let _ = atlas.take_bakes();
        atlas.epoch()
    };

    let frame_both = ComposeFrame {
        glyph_mode: Some(GlyphRenderMode::CachedAtlas),
        ..frame_analytic
    };
    let px_both = comp.render_to_rgba(&gpu, 220, 64, &frame_both);
    let epoch_post_wrap = comp
        .glyph_cache
        .as_ref()
        .expect("glyph cache")
        .atlas
        .epoch();
    assert!(
        epoch_post_wrap > epoch_pre_wrap,
        "test must have triggered a mid-frame wrap ({epoch_pre_wrap} -> {epoch_post_wrap})"
    );
    let max_diff = px_analytic
        .iter()
        .zip(px_both.iter())
        .map(|(&a, &b)| a.abs_diff(b))
        .max()
        .unwrap_or(0);
    assert!(
        max_diff <= 4,
        "both windows after mid-frame wrap must match AnalyticSlug (max_diff={max_diff})"
    );
}

#[test]
fn gpu_cached_atlas_is_lazy_zero_alloc_in_analytic_mode() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    assert!(
        comp.supports_glyph_cache(),
        "test GPU adapter should advertise R8Unorm/Rgba8Unorm cache support"
    );
    assert!(
        !comp.glyph_cache_allocated(),
        "StageCompositor::new must not eagerly allocate CachedAtlas GPU resources"
    );
    assert!(
        !comp.stage_pipelines.by_format[&OFFSCREEN_FORMAT]
            .0
            .contains_key(&CACHED_KEY),
        "AnalyticSlug startup must not compile CellsCached pipeline"
    );

    let screen = terminal_screen();
    let hud = hud_list();
    let win = WindowDraw {
        id: WindowId(120),
        transform: Transform3D::from_translation(Vec3::new(10.0, -10.0, 0.0)),
        bounds: Bounds3D::flat(260.0, 140.0),
        clip: None,
        focused: true,
        urgent: false,
        floating: false,
        kill_arm_progress: 0.0,
        opacity: 1.0,
        title_bar: None,
        content: WindowContent::Terminal {
            screen: &screen,
            cell_size: CELL,
            cursor_visible: false,
            cursor_focused: true,
            selection: None,
        },
        overlays: &[],
        glyph_mode: None,
    };
    let hud_layer = HudLayerDraw {
        layer_id: LayerSurfaceId(1),
        rect: Rect2D::new(0.0, 0.0, W as f32, H as f32),
        draw_list: &hud,
    };
    let frame_analytic = ComposeFrame {
        output_id: OutputId(1),
        camera: ortho_camera(),
        clear_color: CLEAR,
        windows: &[win],
        hud_layers: &[hud_layer],
        drag_hint: None,
        glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
    };

    // Pure AnalyticSlug rendering (including overdraw debug mode) keeps CachedAtlas unallocated.
    let _ = comp.render_to_rgba(&gpu, W, H, &frame_analytic);
    comp.set_debug_overlay(DebugOverlayFlags {
        overdraw: true,
        ..DebugOverlayFlags::default()
    });
    let _ = comp.render_to_rgba(&gpu, W, H, &frame_analytic);
    comp.set_debug_overlay(DebugOverlayFlags::default());

    assert!(
        !comp.glyph_cache_allocated(),
        "AnalyticSlug renders must leave glyph_cache unallocated"
    );
    assert!(
        !comp.stage_pipelines.by_format[&OFFSCREEN_FORMAT]
            .0
            .contains_key(&CACHED_KEY)
            && !comp.stage_pipelines.by_format[&OFFSCREEN_FORMAT]
                .0
                .contains_key(&OVERDRAW_CACHED_KEY),
        "AnalyticSlug renders must not build CellsCached pipelines"
    );
    let mem_before = comp.gpu_memory_stats();

    // First CachedAtlas request lazily allocates the coverage texture, bake pipeline, and draw pipeline.
    let frame_cached = ComposeFrame {
        glyph_mode: Some(GlyphRenderMode::CachedAtlas),
        ..frame_analytic
    };
    let _ = comp.render_to_rgba(&gpu, W, H, &frame_cached);
    assert!(
        comp.glyph_cache_allocated(),
        "CachedAtlas render must lazily allocate glyph_cache"
    );
    assert!(
        comp.stage_pipelines.by_format[&OFFSCREEN_FORMAT]
            .0
            .contains_key(&CACHED_KEY),
        "CachedAtlas render must lazily build CellsCached pipeline"
    );
    assert!(comp.stats().glyph_cache_bakes > 0);
    let mem_after = comp.gpu_memory_stats();
    assert!(
        mem_after.atlas_texture_bytes >= mem_before.atlas_texture_bytes + 512 * 512,
        "lazy coverage atlas allocation must appear in atlas_texture_bytes ({} -> {})",
        mem_before.atlas_texture_bytes,
        mem_after.atlas_texture_bytes
    );
}

#[test]
fn gpu_cached_atlas_terminal_overflow_is_compacted_to_exact_sparse_slots() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

    const COLS: u16 = 120;
    const ROWS: u16 = 50;
    const TOTAL_SLOTS: u32 = (COLS as u32) * (ROWS as u32);
    let cell_size = (8.0f32, 16.0f32);
    let mut screen = Screen::new(COLS, ROWS);
    screen.default_bg = rgb(10, 14, 20);
    screen.default_fg = rgb(225, 235, 245);
    screen.cursor.visible = false;
    let st_fg = screen.push_resolved_style(screen.default_fg, 0, 0, 0);
    for r in 0..ROWS {
        for (c, ch) in format!("row-{r:02}: cached monochrome terminal text")
            .chars()
            .enumerate()
        {
            screen.row_mut(r)[c] = Cell {
                content: ch as u32,
                style: st_fg,
                ..Cell::BLANK
            };
        }
        screen.touch_row(r);
    }

    // Place exactly TWO colour emojis (`MODE_BITMAP` overflow slots) across the 6,000-cell grid.
    let place_emoji = |s: &mut Screen, row: u16, col: usize, ch: char| {
        s.row_mut(row)[col] = Cell {
            content: ch as u32,
            style: st_fg,
            width: 2,
            ..Cell::BLANK
        };
        s.row_mut(row)[col + 1] = Cell {
            content: 0,
            style: st_fg,
            width: 0,
            ..Cell::BLANK
        };
        s.touch_row(row);
    };
    place_emoji(&mut screen, 1, 4, '🔥');
    place_emoji(&mut screen, 42, 80, '⚡');

    let bw = f32::from(COLS) * cell_size.0;
    let bh = f32::from(ROWS) * cell_size.1;
    let (tw, th) = (bw as u32, bh as u32);
    let cam = StageCamera {
        target: Vec3::new(bw * 0.5, -bh * 0.5, 0.0),
        ..StageCamera::default()
    };
    let win_id = WindowId(401);

    let render = |comp: &mut StageCompositor, s: &Screen, mode: GlyphRenderMode| {
        let win = WindowDraw {
            id: win_id,
            transform: Transform3D::from_translation(Vec3::ZERO),
            bounds: Bounds3D::flat(bw, bh),
            clip: None,
            focused: false,
            urgent: false,
            floating: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Terminal {
                screen: s,
                cell_size,
                cursor_visible: false,
                cursor_focused: true,
                selection: None,
            },
            overlays: &[],
            glyph_mode: Some(mode),
        };
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: cam,
            clear_color: [0.02, 0.02, 0.03, 1.0],
            windows: &[win],
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: None,
        };
        comp.render_to_rgba(&gpu, tw, th, &frame)
    };

    // 1. CachedAtlas compacts `TerminalOverflow` from 6,000 grid slots down to exact 2 slots!
    let px_cached = render(&mut comp, &screen, GlyphRenderMode::CachedAtlas);
    let tc = comp.terminals.get(&win_id).expect("terminal cache");
    assert_eq!(
        tc.grid_slots, 2,
        "only 2 overflow slots must be drawn, not {TOTAL_SLOTS}"
    );
    assert_eq!(tc.field_non_blank, 2);
    let mut ranges = Vec::new();
    tc.draw_ranges(&mut ranges);
    assert_eq!(ranges, vec![(0, 0..2)]);
    assert_eq!(
        comp.last_terminal_sync_stats().slot_bytes_uploaded,
        40,
        "2 compact DerivedSlots = 40 B, not 120,000 B"
    );
    let dump = comp.inspect_last_plan().expect("scene dump");
    let overflow_slot = dump
        .draws
        .iter()
        .find(|d| d.kind == "terminal_overflow")
        .expect("terminal_overflow command present");
    assert_eq!(overflow_slot.instance_count, 2);

    // Verify both sparse emojis rendered in warm colour at their exact (row, col) coordinates.
    let count_warm = |px: &[u8], row: u32, col: u32| {
        let mut n = 0usize;
        for y in (row * 16)..((row + 1) * 16) {
            for x in (col * 8)..((col + 2) * 8) {
                let i = ((y * tw + x) * 4) as usize;
                if px[i] > px[i + 2].saturating_add(40) && px[i] > 90 {
                    n += 1;
                }
            }
        }
        n
    };
    assert!(
        count_warm(&px_cached, 1, 4) >= 15,
        "🔥 emoji at (row 1, col 4) must render via compacted overflow"
    );
    assert!(
        count_warm(&px_cached, 42, 80) >= 15,
        "⚡ emoji at (row 42, col 80) must render via compacted overflow"
    );

    // 2. Editing a pure-ASCII row rebuilds 1 row and uploads ZERO overflow slot bytes.
    screen.row_mut(25)[0].content = 'Z' as u32;
    screen.touch_row(25);
    let _px_ascii_edit = render(&mut comp, &screen, GlyphRenderMode::CachedAtlas);
    assert_eq!(comp.stats().terminal_rows_rebuilt, 1);
    assert_eq!(comp.terminals[&win_id].grid_slots, 2);
    assert_eq!(
        comp.last_terminal_sync_stats().slot_bytes_uploaded,
        0,
        "pure-ASCII edit must not re-upload unchanged compact overflow slots"
    );

    // 3. GLES 3.1 downlevel renders identically with the same 2 compact overflow slots.
    comp.set_gles_downlevel(true);
    let px_gles = render(&mut comp, &screen, GlyphRenderMode::CachedAtlas);
    assert_eq!(comp.terminals[&win_id].grid_slots, 2);
    assert_eq!(
        differing_pixels(&px_gles, &_px_ascii_edit),
        0,
        "GLES 3.1 compact TerminalOverflow must match desktop byte-for-byte"
    );
    comp.set_gles_downlevel(false);

    // 4. Clearing both emojis shrinks `grid_slots` to 0 and omits `terminal_overflow`.
    for &(r, c) in &[(1u16, 4usize), (42, 80)] {
        screen.row_mut(r)[c] = Cell::BLANK;
        screen.row_mut(r)[c + 1] = Cell::BLANK;
        screen.touch_row(r);
    }
    let _px_no_emoji = render(&mut comp, &screen, GlyphRenderMode::CachedAtlas);
    assert_eq!(comp.terminals[&win_id].grid_slots, 0);
    assert_eq!(comp.terminals[&win_id].field_non_blank, 0);
    let dump_clean = comp.inspect_last_plan().expect("dump");
    assert!(
        !dump_clean
            .draws
            .iter()
            .any(|d| d.kind == "terminal_overflow"),
        "zero overflow cells must omit Cmd::TerminalOverflow"
    );

    // 5. Mode switch CachedAtlas -> AnalyticSlug restores full 6,000-slot fixed grid,
    //    and switching back to CachedAtlas compacts cleanly to 2 slots again.
    place_emoji(&mut screen, 1, 4, '🔥');
    place_emoji(&mut screen, 42, 80, '⚡');
    let _px_analytic = render(&mut comp, &screen, GlyphRenderMode::AnalyticSlug);
    assert_eq!(comp.terminals[&win_id].grid_slots, TOTAL_SLOTS);
    let px_back = render(&mut comp, &screen, GlyphRenderMode::CachedAtlas);
    assert_eq!(comp.terminals[&win_id].grid_slots, 2);
    assert_eq!(comp.terminals[&win_id].field_non_blank, 2);
    assert_eq!(differing_pixels(&px_back, &_px_ascii_edit), 0);
}
