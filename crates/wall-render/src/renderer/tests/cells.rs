//! Cell pass tests: uploads, scale, faces, selection, wide cells, links, sprites, theme.

use super::*;
use term_cells::CursorShape;

/// Verifies generation-gated dirty-row uploads: first frame uploads all
/// rows, unchanged second frame uploads 0 bytes, editing rows {1,2} and {5}
/// uploads 3 rows in 2 coalesced writes, and GPU pixels reflect the edit.
#[test]
fn gpu_dirty_row_uploads_and_cursor_shapes() {
    let ctx = glyph_gpu::gpu::test_device::context();
    let mut renderer = WallRenderer::new(
        &ctx.device,
        &ctx.queue,
        &glyph_text::default_emoji_sheet(),
        wgpu::TextureFormat::Rgba8UnormSrgb,
        WallStyle::default(),
    );

    let mut screen = Screen::new(12, 8);
    screen.default_bg = rgb(0x10, 0x10, 0x10);
    fn make_draw(screen: &Screen, focused: bool) -> TerminalDraw<'_> {
        TerminalDraw {
            id: 42,
            screen,
            position: Vec2::ZERO,
            z: 0.0,
            scale: 1.0,
            focused,
            panel_opacity: Some(1.0),
            border_color: None,
            selection: None,
            hover_link: None,
            square_top: false,
            frame_size: None,
            frame_pad_scale: None,
        }
    }
    let cam = WallCamera::new(Vec2::new(3.0, -4.0), 32.0);
    let vp = (320, 320);

    // Frame 1: initial upload of all 8 rows in 1 write.
    let s1 = renderer.prepare(
        &ctx.device,
        &ctx.queue,
        vp,
        &cam,
        &WallFrame {
            terminals: &[make_draw(&screen, true)],
            ..Default::default()
        },
    );
    assert_eq!(
        s1,
        UploadStats {
            terminals_drawn: 1,
            terminals_uploaded: 1,
            rows_uploaded: 8,
            write_calls: 1
        }
    );
    assert_eq!(renderer.cached_terminal_count(), 1);

    // Frame 2: unchanged generation -> zero row uploads.
    let s2 = renderer.prepare(
        &ctx.device,
        &ctx.queue,
        vp,
        &cam,
        &WallFrame {
            terminals: &[make_draw(&screen, true)],
            ..Default::default()
        },
    );
    assert_eq!(
        s2,
        UploadStats {
            terminals_drawn: 1,
            terminals_uploaded: 0,
            rows_uploaded: 0,
            write_calls: 0
        }
    );

    // Frame 3: edit rows 1, 2 (contiguous) and row 5 (disjoint) -> 3 rows, 2 writes.
    screen.row_mut(1)[0].bg = rgb(0x00, 0xd0, 0x40);
    screen.touch_row(1);
    screen.row_mut(2)[0].bg = rgb(0x00, 0xd0, 0x40);
    screen.touch_row(2);
    screen.row_mut(5)[0].bg = rgb(0xe0, 0x30, 0x30);
    screen.touch_row(5);
    let s3 = renderer.prepare(
        &ctx.device,
        &ctx.queue,
        vp,
        &cam,
        &WallFrame {
            terminals: &[make_draw(&screen, true)],
            ..Default::default()
        },
    );
    assert_eq!(
        s3,
        UploadStats {
            terminals_drawn: 1,
            terminals_uploaded: 1,
            rows_uploaded: 3,
            write_calls: 2
        }
    );

    // Verify all 4 cursor states render into expected cell regions (Block, Bar, Underline, Hollow).
    let cell_w = renderer.metrics().cell_width;
    let cell_h = renderer.metrics().cell_height;
    let cell_cam = WallCamera::new(Vec2::new(cell_w * 0.5, -cell_h * 0.5), 64.0);
    let mut cursor_screen = Screen::new(4, 2);
    cursor_screen.default_bg = rgb(0x00, 0x00, 0x00);
    cursor_screen.cursor = term_cells::Cursor {
        col: 0,
        row: 0,
        visible: true,
        shape: CursorShape::Block,
        blink: false,
    };
    let w = 128u32;
    let h = 128u32;
    let sample_g = |px: &[u8], sx: f32, sy: f32| -> u8 {
        let x = (sx.round() as u32).min(w - 1);
        let y = (sy.round() as u32).min(h - 1);
        px[((y * w + x) * 4 + 1) as usize]
    };
    let center_px = cell_cam.world_to_screen(Vec2::new(cell_w * 0.5, -cell_h * 0.5), (w, h));
    let left_px = cell_cam.world_to_screen(Vec2::new(cell_w * 0.02, -cell_h * 0.5), (w, h));
    let right_px = cell_cam.world_to_screen(Vec2::new(cell_w * 0.85, -cell_h * 0.5), (w, h));
    let bottom_px = cell_cam.world_to_screen(Vec2::new(cell_w * 0.5, -cell_h * 0.96), (w, h));
    let top_mid_px = cell_cam.world_to_screen(Vec2::new(cell_w * 0.5, -cell_h * 0.2), (w, h));

    // 1. Focused Block: interior is lit green.
    let px_block = render_rgba_bytes(
        &ctx,
        &mut renderer,
        &cell_cam,
        &WallFrame {
            terminals: &[make_draw(&cursor_screen, true)],
            ..Default::default()
        },
        w,
        h,
    );
    assert!(
        sample_g(&px_block, center_px.x, center_px.y) > 80,
        "focused block interior should be lit"
    );

    // 2. Unfocused Hollow: border is lit green, interior center stays dark.
    let px_hollow = render_rgba_bytes(
        &ctx,
        &mut renderer,
        &cell_cam,
        &WallFrame {
            terminals: &[make_draw(&cursor_screen, false)],
            ..Default::default()
        },
        w,
        h,
    );
    assert!(
        sample_g(&px_hollow, left_px.x, left_px.y) > 80,
        "hollow cursor edge should be lit"
    );
    assert!(
        sample_g(&px_hollow, center_px.x, center_px.y) < 10,
        "hollow cursor centre must stay dark"
    );

    // 3. Focused Bar: left edge lit, right side dark.
    cursor_screen.cursor.shape = CursorShape::Bar;
    let px_bar = render_rgba_bytes(
        &ctx,
        &mut renderer,
        &cell_cam,
        &WallFrame {
            terminals: &[make_draw(&cursor_screen, true)],
            ..Default::default()
        },
        w,
        h,
    );
    assert!(
        sample_g(&px_bar, left_px.x, left_px.y) > 100,
        "bar cursor left edge should be lit"
    );
    assert!(
        sample_g(&px_bar, right_px.x, right_px.y) < 10,
        "bar cursor right side must stay dark"
    );

    // 4. Focused Underline: bottom edge lit, upper interior dark.
    cursor_screen.cursor.shape = CursorShape::Underline;
    let px_ul = render_rgba_bytes(
        &ctx,
        &mut renderer,
        &cell_cam,
        &WallFrame {
            terminals: &[make_draw(&cursor_screen, true)],
            ..Default::default()
        },
        w,
        h,
    );
    assert!(
        sample_g(&px_ul, bottom_px.x, bottom_px.y) > 100,
        "underline cursor bottom should be lit"
    );
    assert!(
        sample_g(&px_ul, top_mid_px.x, top_mid_px.y) < 10,
        "underline cursor top must stay dark"
    );

    assert!(renderer.remove_terminal(42));
    assert_eq!(renderer.cached_terminal_count(), 0);
}

/// Verifies `TerminalDraw::scale` scales panel, fills, ink, and cursor together.
#[test]
fn gpu_terminal_scale_scales_panel_fills_ink_and_cursor() {
    let ctx = glyph_gpu::gpu::test_device::context();
    let style = WallStyle {
        clear_color: [0.0, 0.0, 0.0, 1.0],
        ..WallStyle::default()
    };
    let mut renderer = WallRenderer::new(
        &ctx.device,
        &ctx.queue,
        &glyph_text::default_emoji_sheet(),
        wgpu::TextureFormat::Rgba8UnormSrgb,
        style,
    );

    let mut screen = Screen::new(10, 6);
    screen.default_bg = rgb(0x18, 0x20, 0x30);
    // Bright red fill at cell (4, 2) and cursor at cell (1, 1).
    screen.row_mut(2)[4].bg = rgb(0xe0, 0x20, 0x20);
    screen.touch_row(2);
    screen.cursor = term_cells::Cursor {
        col: 1,
        row: 1,
        visible: true,
        shape: CursorShape::Block,
        blink: false,
    };

    let origin = Vec2::ZERO;
    let half = TerminalDraw {
        id: 99,
        screen: &screen,
        position: origin,
        z: 1.0,
        scale: 0.5,
        focused: true,
        panel_opacity: Some(1.0),
        border_color: None,
        selection: None,
        hover_link: None,
        square_top: false,
        frame_size: None,
        frame_pad_scale: None,
    };

    let w = 256u32;
    let h = 256u32;
    let cam = WallCamera::new(Vec2::new(2.5, -3.0), 32.0);
    let px = render_rgba_bytes(
        &ctx,
        &mut renderer,
        &cam,
        &WallFrame {
            terminals: &[half],
            ..Default::default()
        },
        w,
        h,
    );
    let sample = |world: Vec2| -> [u8; 3] {
        let s = cam.world_to_screen(world, (w, h));
        let x = (s.x.round() as u32).min(w - 1);
        let y = (s.y.round() as u32).min(h - 1);
        let i = ((y * w + x) * 4) as usize;
        [px[i], px[i + 1], px[i + 2]]
    };

    let m_half = renderer.metrics().scaled(0.5);
    let m_full = renderer.metrics();

    // Red fill at scaled cell (4, 2) must be bright red; unscaled (8, 4) lies outside the 0.5x panel!
    let fill_half = sample(m_half.cell_rect(origin, 4, 2, 1).center());
    assert!(
        fill_half[0] > 200 && fill_half[2] < 50,
        "0.5x fill should be red, got {fill_half:?}"
    );
    let outside_half = sample(m_full.cell_rect(origin, 8, 4, 1).center());
    assert_eq!(
        outside_half,
        [0, 0, 0],
        "outside 0.5x panel must stay black, got {outside_half:?}"
    );

    // Green focused block cursor sits at scaled cell (1, 1).
    let cursor_half = sample(m_half.cell_rect(origin, 1, 1, 1).center());
    assert!(
        cursor_half[1] > 120,
        "0.5x focused block cursor should light green, got {cursor_half:?}"
    );
}

/// Verifies runtime font faces (regular/bold/italic/bold-italic draw distinct
/// pixels), cell sprites render, and switching font family updates cell/line
/// metrics and re-packs cached terminals.
#[test]
fn gpu_runtime_faces_and_family_switching() {
    use glyph_font::{DEFAULT_FONT_FAMILY, MONASPACE_ARGON_FAMILY, MONASPACE_NEON_FAMILY};
    use term_cells::attrs;

    let ctx = glyph_gpu::gpu::test_device::context();
    let style = WallStyle {
        clear_color: [0.0, 0.0, 0.0, 1.0],
        ..WallStyle::default()
    };
    let mut renderer = WallRenderer::new(
        &ctx.device,
        &ctx.queue,
        &glyph_text::default_emoji_sheet(),
        wgpu::TextureFormat::Rgba8UnormSrgb,
        style,
    );

    let neon_metrics = renderer.metrics();
    assert_eq!(
        renderer.font_family(),
        renderer
            .glyphs()
            .family_id(MONASPACE_NEON_FAMILY)
            .expect("neon")
    );

    let render_char = |renderer: &mut WallRenderer, ch: char, cell_attrs: u16| -> Vec<u8> {
        let mut s = Screen::new(2, 1);
        s.default_bg = rgb(0x00, 0x00, 0x00);
        s.row_mut(0)[0] = term_cells::Cell {
            content: ch as u32,
            fg: rgb(0xff, 0xff, 0xff),
            bg: 0,
            ul: 0,
            attrs: cell_attrs,
            width: 1,
            _pad: 0,
        };
        s.touch_row(0);
        let m = renderer.metrics();
        let cam = WallCamera::new(Vec2::new(m.cell_width * 0.5, -m.cell_height * 0.5), 64.0);
        let draw = TerminalDraw {
            id: 500 + u64::from(cell_attrs),
            screen: &s,
            position: Vec2::ZERO,
            z: 1.0,
            scale: 1.0,
            focused: false,
            panel_opacity: Some(1.0),
            border_color: None,
            selection: None,
            hover_link: None,
            square_top: false,
            frame_size: None,
            frame_pad_scale: None,
        };
        render_rgba_bytes(
            &ctx,
            renderer,
            &cam,
            &WallFrame {
                terminals: &[draw],
                ..Default::default()
            },
            64,
            96,
        )
    };

    let px_reg = render_char(&mut renderer, 'R', 0);
    let px_bold = render_char(&mut renderer, 'R', attrs::BOLD);
    let px_ital = render_char(&mut renderer, 'R', attrs::ITALIC);
    let px_bi = render_char(&mut renderer, 'R', attrs::BOLD | attrs::ITALIC);
    let lit = |px: &[u8]| px.as_chunks::<4>().0.iter().filter(|p| p[0] > 80).count();
    assert!(lit(&px_reg) > 50, "regular glyph should draw");
    assert!(
        lit(&px_bold) > lit(&px_reg),
        "bold should have more lit ink pixels than regular"
    );
    assert_ne!(px_reg, px_ital, "italic face must differ from regular");
    assert_ne!(px_bold, px_bi, "bold-italic face must differ from bold");

    // Switch family to Cousine: metrics match baked Cousine and cached terminal re-packs.
    let mut static_screen = Screen::new(4, 1);
    static_screen.row_mut(0)[0] = term_cells::Cell {
        content: 'M' as u32,
        fg: rgb(0xff, 0xff, 0xff),
        bg: 0,
        ul: 0,
        attrs: 0,
        width: 1,
        _pad: 0,
    };
    let draw_cached = TerminalDraw {
        id: 777,
        screen: &static_screen,
        position: Vec2::ZERO,
        z: 1.0,
        scale: 1.0,
        focused: false,
        panel_opacity: Some(1.0),
        border_color: None,
        selection: None,
        hover_link: None,
        square_top: false,
        frame_size: None,
        frame_pad_scale: None,
    };
    let cam = WallCamera::new(Vec2::new(1.0, -0.5), 48.0);
    let s_before = renderer.prepare(
        &ctx.device,
        &ctx.queue,
        (128, 128),
        &cam,
        &WallFrame {
            terminals: &[draw_cached],
            ..Default::default()
        },
    );
    assert_eq!(s_before.rows_uploaded, 1);

    assert!(renderer.set_font_family(DEFAULT_FONT_FAMILY));
    assert_eq!(
        renderer.metrics(),
        CellMetrics::from_primary(glyph_text::atlas::default_trie().metrics)
    );
    assert_ne!(renderer.metrics().cell_width, neon_metrics.cell_width);

    // Even with static_screen.generation == 0 unchanged, family switch forces re-pack.
    let draw_cached2 = TerminalDraw {
        id: 777,
        screen: &static_screen,
        position: Vec2::ZERO,
        z: 1.0,
        scale: 1.0,
        focused: false,
        panel_opacity: Some(1.0),
        border_color: None,
        selection: None,
        hover_link: None,
        square_top: false,
        frame_size: None,
        frame_pad_scale: None,
    };
    let s_after = renderer.prepare(
        &ctx.device,
        &ctx.queue,
        (128, 128),
        &cam,
        &WallFrame {
            terminals: &[draw_cached2],
            ..Default::default()
        },
    );
    assert_eq!(
        s_after.rows_uploaded, 1,
        "family switch must repack cached terminals"
    );
    assert!(renderer.set_font_family(MONASPACE_ARGON_FAMILY));
    assert!(!renderer.set_font_family("nonexistent-family"));
}

/// Verifies text selection highlighting: linear and block cell ranges,
/// JS wall default colours (`#cccccc` bg / `#0a0a1e` fg), `"keep"` foreground
/// mode (`foreground: None`), and minimal dirty-row uploads on selection edits.
#[test]
fn gpu_text_selection_linear_block_keep_fg_and_dirty_uploads() {
    let ctx = glyph_gpu::gpu::test_device::context();
    let mut renderer = WallRenderer::new(
        &ctx.device,
        &ctx.queue,
        &glyph_text::default_emoji_sheet(),
        wgpu::TextureFormat::Rgba8UnormSrgb,
        WallStyle::default(),
    );

    let mut screen = Screen::new(10, 5);
    screen.default_bg = rgb(0x0d, 0x10, 0x17);
    screen.default_fg = rgb(0xe0, 0x30, 0xe0);
    for r in 0..5u16 {
        for c in 0..10u16 {
            screen.row_mut(r)[c as usize] = term_cells::Cell {
                content: 'M' as u32,
                fg: rgb(0xe0, 0x30, 0xe0),
                bg: 0,
                ul: 0,
                attrs: 0,
                width: 1,
                _pad: 0,
            };
        }
        screen.touch_row(r);
    }

    fn make(s: &Screen, selection: Option<CellSelection>) -> TerminalDraw<'_> {
        TerminalDraw {
            id: 303,
            screen: s,
            position: Vec2::ZERO,
            z: 1.0,
            scale: 1.0,
            focused: false,
            panel_opacity: Some(1.0),
            border_color: None,
            selection,
            hover_link: None,
            square_top: false,
            frame_size: None,
            frame_pad_scale: None,
        }
    }

    let m = renderer.metrics();
    let w = 480u32;
    let h = 400u32;
    let cam = WallCamera::new(Vec2::new(5.0 * m.cell_width, -2.5 * m.cell_height), 64.0);

    let count_cell = |px: &[u8], col: u16, row: u16, pred: fn([u8; 3]) -> bool| -> usize {
        let rect = m.cell_rect(Vec2::ZERO, col, row, 1);
        let tl = cam.world_to_screen(Vec2::new(rect.min.x, rect.max.y), (w, h));
        let br = cam.world_to_screen(Vec2::new(rect.max.x, rect.min.y), (w, h));
        let x0 = (tl.x.ceil() as u32 + 1).min(w - 1);
        let x1 = (br.x.floor() as u32).saturating_sub(1).min(w);
        let y0 = (tl.y.ceil() as u32 + 1).min(h - 1);
        let y1 = (br.y.floor() as u32).saturating_sub(1).min(h);
        let mut n = 0usize;
        for y in y0..y1 {
            for x in x0..x1 {
                let i = ((y * w + x) * 4) as usize;
                if pred([px[i], px[i + 1], px[i + 2]]) {
                    n += 1;
                }
            }
        }
        n
    };

    // 1. Initial upload with no selection: all 5 rows uploaded, zero fills active.
    let s0 = renderer.prepare(
        &ctx.device,
        &ctx.queue,
        (w, h),
        &cam,
        &WallFrame {
            terminals: &[make(&screen, None)],
            ..Default::default()
        },
    );
    assert_eq!(s0.rows_uploaded, 5);
    assert_eq!(s0.write_calls, 1);

    // 2. Apply linear selection across rows 1..=3: (1,3)..(3,6) -> ONLY 3 rows uploaded!
    let lin = CellSelection::linear(1, 3, 3, 6);
    let s1 = renderer.prepare(
        &ctx.device,
        &ctx.queue,
        (w, h),
        &cam,
        &WallFrame {
            terminals: &[make(&screen, Some(lin))],
            ..Default::default()
        },
    );
    assert_eq!(
        s1,
        UploadStats {
            terminals_drawn: 1,
            terminals_uploaded: 1,
            rows_uploaded: 3,
            write_calls: 1
        }
    );

    // Steady frame with identical selection uploads 0 rows.
    let s1_idle = renderer.prepare(
        &ctx.device,
        &ctx.queue,
        (w, h),
        &cam,
        &WallFrame {
            terminals: &[make(&screen, Some(lin))],
            ..Default::default()
        },
    );
    assert_eq!(s1_idle.rows_uploaded, 0);
    assert_eq!(s1_idle.write_calls, 0);

    // Render and verify linear selection pixels (#cccccc bg, #0a0a1e fg on selected cells).
    let px_lin = render_rgba_bytes(
        &ctx,
        &mut renderer,
        &cam,
        &WallFrame {
            terminals: &[make(&screen, Some(lin))],
            ..Default::default()
        },
        w,
        h,
    );
    let is_sel_bg = |c: [u8; 3]| {
        c[0].abs_diff(0xcc) <= 3 && c[1].abs_diff(0xcc) <= 3 && c[2].abs_diff(0xcc) <= 3
    };
    let is_sel_fg = |c: [u8; 3]| {
        c[0].abs_diff(0x0a) <= 3 && c[1].abs_diff(0x0a) <= 3 && c[2].abs_diff(0x1e) <= 3
    };
    let is_orig_fg = |c: [u8; 3]| {
        c[0].abs_diff(0xe0) <= 3 && c[1].abs_diff(0x30) <= 3 && c[2].abs_diff(0xe0) <= 3
    };

    // Selected cells: (1, 5), (2, 0) [interior full row], (3, 4).
    for (col, row) in [(5, 1), (0, 2), (4, 3)] {
        assert!(
            count_cell(&px_lin, col, row, is_sel_bg) > 100,
            "cell ({col},{row}) should have #cccccc selection fill"
        );
        assert!(
            count_cell(&px_lin, col, row, is_sel_fg) > 40,
            "cell ({col},{row}) should have #0a0a1e selection fg"
        );
        assert_eq!(
            count_cell(&px_lin, col, row, is_orig_fg),
            0,
            "cell ({col},{row}) should override orig fg"
        );
    }
    // Unselected cells: (0, 0), (2, 1) [before start_col], (6, 3) [at end_col].
    for (col, row) in [(0, 0), (2, 1), (6, 3)] {
        assert_eq!(
            count_cell(&px_lin, col, row, is_sel_bg),
            0,
            "unselected cell ({col},{row}) must not have selection fill"
        );
        assert!(
            count_cell(&px_lin, col, row, is_orig_fg) > 40,
            "unselected cell ({col},{row}) must keep original fg"
        );
    }

    // 3. Extend drag right on row 3 -> ONLY 1 row (row 3) uploaded!
    let lin_ext = CellSelection::linear(1, 3, 3, 9);
    let s2 = renderer.prepare(
        &ctx.device,
        &ctx.queue,
        (w, h),
        &cam,
        &WallFrame {
            terminals: &[make(&screen, Some(lin_ext))],
            ..Default::default()
        },
    );
    assert_eq!(
        s2,
        UploadStats {
            terminals_drawn: 1,
            terminals_uploaded: 1,
            rows_uploaded: 1,
            write_calls: 1
        }
    );

    // 4. "keep" foreground mode (`foreground: None`): custom blue fill + original magenta fg preserved!
    let keep_sel = lin_ext.with_colors(rgb(0x28, 0x48, 0xa8), None);
    let s3 = renderer.prepare(
        &ctx.device,
        &ctx.queue,
        (w, h),
        &cam,
        &WallFrame {
            terminals: &[make(&screen, Some(keep_sel))],
            ..Default::default()
        },
    );
    assert_eq!(s3.rows_uploaded, 3);
    let px_keep = render_rgba_bytes(
        &ctx,
        &mut renderer,
        &cam,
        &WallFrame {
            terminals: &[make(&screen, Some(keep_sel))],
            ..Default::default()
        },
        w,
        h,
    );
    let is_blue_bg = |c: [u8; 3]| {
        c[0].abs_diff(0x28) <= 3 && c[1].abs_diff(0x48) <= 3 && c[2].abs_diff(0xa8) <= 3
    };
    assert!(
        count_cell(&px_keep, 5, 2, is_blue_bg) > 100,
        "keep mode should paint selection background"
    );
    assert!(
        count_cell(&px_keep, 5, 2, is_orig_fg) > 40,
        "keep mode must preserve cell's original magenta fg"
    );

    // 5. Column-block selection: rows 0..=2, cols 2..5 only.
    let blk = CellSelection::block(0, 2, 2, 5);
    let px_blk = render_rgba_bytes(
        &ctx,
        &mut renderer,
        &cam,
        &WallFrame {
            terminals: &[make(&screen, Some(blk))],
            ..Default::default()
        },
        w,
        h,
    );
    assert!(
        count_cell(&px_blk, 3, 1, is_sel_bg) > 100,
        "inside block must be selected"
    );
    assert_eq!(
        count_cell(&px_blk, 1, 1, is_sel_bg),
        0,
        "left of block must stay unselected"
    );
    assert_eq!(
        count_cell(&px_blk, 5, 1, is_sel_bg),
        0,
        "right of block must stay unselected"
    );

    // 6. Clearing selection re-uploads ONLY rows 0..=2 (3 rows) and restores original pixels.
    let s_clear = renderer.prepare(
        &ctx.device,
        &ctx.queue,
        (w, h),
        &cam,
        &WallFrame {
            terminals: &[make(&screen, None)],
            ..Default::default()
        },
    );
    assert_eq!(
        s_clear,
        UploadStats {
            terminals_drawn: 1,
            terminals_uploaded: 1,
            rows_uploaded: 3,
            write_calls: 1
        }
    );
    let px_clear = render_rgba_bytes(
        &ctx,
        &mut renderer,
        &cam,
        &WallFrame {
            terminals: &[make(&screen, None)],
            ..Default::default()
        },
        w,
        h,
    );
    assert_eq!(
        count_cell(&px_clear, 3, 1, is_sel_bg),
        0,
        "cleared selection must restore original background"
    );
    assert!(
        count_cell(&px_clear, 3, 1, is_orig_fg) > 40,
        "cleared selection must restore original fg"
    );
}

/// Colour parity with the JS browser wall: `Theme::default()` carries `#cccccc` fg,
/// `#0a0a1e` panel bg, `#6ee7a0` cursor, and `terminalPalette.js`'s 16 ANSI colours
/// (`bold_is_bright = false`), and SGR 2 (`DIM`) blends in sRGB space toward `cell_bg`
/// on an `Rgba8UnormSrgb` target so both dark-panel dim and dim-inverse match WebGL.
#[test]
fn js_wall_theme_and_srgb_dim_match_browser_wall() {
    let ctx = glyph_gpu::gpu::test_device::context();
    let mut renderer = WallRenderer::new(
        &ctx.device,
        &ctx.queue,
        &glyph_text::default_emoji_sheet(),
        wgpu::TextureFormat::Rgba8UnormSrgb,
        WallStyle::default(),
    );

    // Col 0: plain '█' (#cccccc on #0a0a1e)
    // Col 1: dim '█' (sRGB 50% mix of #cccccc and #0a0a1e -> #6b6b75)
    // Col 2: dim inverse 'M' (#0a0a1e on #cccccc fill -> sRGB 50% mix #6b6b75 on #cccccc)
    // Col 3: ANSI blue '█' (#1a1ae6)
    // Col 4: bold ANSI red '█' (bold_is_bright=false -> still #b31a1a, not #ff4d4d)
    // Col 5: empty panel cell (#0a0a1e)
    // Col 6: cursor cell 'M' (focused solid block #6ee7a0 with #0a0a1e glyph ink)
    let stream = "\x1b[H\x1b[2J█\x1b[2m█\x1b[0;2;7mM\x1b[0;34m█\x1b[0;1;31m█\x1b[0m M\x1b[1;7H";
    let screen = crate::replay::replay_screen(stream.as_bytes(), 8, 1);
    assert_eq!(screen.default_fg, term_cells::rgb(0xcc, 0xcc, 0xcc));
    assert_eq!(screen.default_bg, term_cells::rgb(0x0a, 0x0a, 0x1e));
    assert_eq!(screen.cursor_color, term_cells::rgb(0x6e, 0xe7, 0xa0));
    assert_eq!(screen.cursor.col, 6);

    let w = 640u32;
    let h = 160u32;
    let m = renderer.metrics();
    let bounds = m.panel_rect(
        Vec2::ZERO,
        screen.cols,
        screen.rows,
        renderer.style().panel_padding,
    );
    let cam = WallCamera::frame_rect(bounds, (w, h), 1.05);
    let draw = TerminalDraw {
        id: 1,
        screen: &screen,
        position: Vec2::ZERO,
        z: 2.0,
        scale: 1.0,
        focused: true,
        panel_opacity: None,
        border_color: None,
        selection: None,
        hover_link: None,
        square_top: false,
        frame_size: None,
        frame_pad_scale: None,
    };
    let px = render_rgba_bytes(
        &ctx,
        &mut renderer,
        &cam,
        &WallFrame {
            terminals: &[draw],
            ..Default::default()
        },
        w,
        h,
    );

    let cell_center_rgb = |col: u16| -> [u8; 3] {
        let world = Vec2::new((f32::from(col) + 0.5) * m.cell_width, -0.5 * m.cell_height);
        let sp = cam.world_to_screen(world, (w, h));
        let x = (sp.x.round() as u32).min(w - 1);
        let y = (sp.y.round() as u32).min(h - 1);
        let idx = ((y * w + x) * 4) as usize;
        [px[idx], px[idx + 1], px[idx + 2]]
    };
    let count_cell = |col: u16, pred: fn([u8; 3]) -> bool| -> usize {
        let p0 = cam.world_to_screen(Vec2::new(f32::from(col) * m.cell_width, 0.0), (w, h));
        let p1 = cam.world_to_screen(
            Vec2::new(f32::from(col + 1) * m.cell_width, -m.cell_height),
            (w, h),
        );
        let x0 = (p0.x.ceil() as u32).min(w);
        let x1 = (p1.x.floor() as u32).min(w);
        let y0 = (p0.y.ceil() as u32).min(h);
        let y1 = (p1.y.floor() as u32).min(h);
        let mut n = 0usize;
        for y in y0..y1 {
            for x in x0..x1 {
                let idx = ((y * w + x) * 4) as usize;
                if pred([px[idx], px[idx + 1], px[idx + 2]]) {
                    n += 1;
                }
            }
        }
        n
    };

    let close = |actual: [u8; 3], expected: [u8; 3]| -> bool {
        actual[0].abs_diff(expected[0]) <= 2
            && actual[1].abs_diff(expected[1]) <= 2
            && actual[2].abs_diff(expected[2]) <= 2
    };

    let plain = cell_center_rgb(0);
    let dim = cell_center_rgb(1);
    let blue = cell_center_rgb(3);
    let bold_red = cell_center_rgb(4);
    let panel = cell_center_rgb(5);

    assert!(
        close(plain, [0xcc, 0xcc, 0xcc]),
        "default fg must be #cccccc, got {plain:?}"
    );
    assert!(
        close(dim, [0x6b, 0x6b, 0x75]),
        "sRGB 50% dim of #cccccc on #0a0a1e must be #6b6b75 (not linear #969697), got {dim:?}"
    );
    assert!(
        close(blue, [0x1a, 0x1a, 0xe6]),
        "ANSI blue must be #1a1ae6, got {blue:?}"
    );
    assert!(
        close(bold_red, [0xb3, 0x1a, 0x1a]),
        "bold ANSI red with bold_is_bright=false must stay #b31a1a, got {bold_red:?}"
    );
    assert!(
        close(panel, [0x0a, 0x0a, 0x1e]),
        "panel bg must be #0a0a1e, got {panel:?}"
    );

    // Col 2: dim inverse 'M' -> #cccccc fill + #6b6b75 ink (not washed-out linear #969697).
    let dim_inv_fill = count_cell(2, |c| {
        c[0].abs_diff(0xcc) <= 2 && c[1].abs_diff(0xcc) <= 2 && c[2].abs_diff(0xcc) <= 2
    });
    let dim_inv_ink = count_cell(2, |c| {
        c[0].abs_diff(0x6b) <= 3 && c[1].abs_diff(0x6b) <= 3 && c[2].abs_diff(0x75) <= 3
    });
    assert!(
        dim_inv_fill > 200,
        "dim inverse fill must be #cccccc ({dim_inv_fill} px)"
    );
    assert!(
        dim_inv_ink > 80,
        "dim inverse ink must be #6b6b75 ({dim_inv_ink} px)"
    );

    // Col 6: focused block cursor uses Theme::default().cursor (#6ee7a0) with #0a0a1e ink.
    let cursor_fill = count_cell(6, |c| {
        c[0].abs_diff(0x6e) <= 3 && c[1].abs_diff(0xe7) <= 3 && c[2].abs_diff(0xa0) <= 3
    });
    let cursor_ink = count_cell(6, |c| {
        c[0].abs_diff(0x0a) <= 3 && c[1].abs_diff(0x0a) <= 3 && c[2].abs_diff(0x1e) <= 3
    });
    assert!(
        cursor_fill > 200,
        "focused block cursor must be #6ee7a0 ({cursor_fill} px)"
    );
    assert!(
        cursor_ink > 80,
        "glyph over focused cursor must be #0a0a1e ({cursor_ink} px)"
    );
}

/// Wide & combining edge cases at the right margin and inside wide cells:
/// 1. Wide glyph (`漢`) and wide colour emoji (`🚀`) placed in the last column clip cleanly at
///    the right cell boundary and never bleed into the right padding or past the border.
/// 2. Combining-mark cluster (`e\u{0301}`) in the last column draws cleanly inside the cell
///    without bleeding past the right margin.
/// 3. Text selections that split a wide cell (ending on its head OR starting on its tail)
///    widen to cover both columns so neither half disappears.
/// 4. A focused solid block cursor on the trailing half of a wide cell snaps to the head and
///    spans both columns, drawing inverted dark ink over both halves.
#[test]
fn gpu_wide_and_combining_right_margin_split_selection_and_trailing_cursor() {
    let ctx = glyph_gpu::gpu::test_device::context();
    let mut renderer = WallRenderer::new(
        &ctx.device,
        &ctx.queue,
        &glyph_text::default_emoji_sheet(),
        wgpu::TextureFormat::Rgba8UnormSrgb,
        WallStyle::default(),
    );

    let cols = 10u16;
    let rows = 5u16;
    let mut screen = Screen::new(cols, rows);
    screen.default_fg = rgb(0xcc, 0xcc, 0xcc);
    screen.default_bg = rgb(0x0a, 0x0a, 0x1e);
    screen.cursor_color = rgb(0x6e, 0xe7, 0xa0);

    let fg = rgb(0xcc, 0xcc, 0xcc);
    let cyan = rgb(0x4d, 0xff, 0xff);
    let magenta = rgb(0xff, 0x4d, 0xff);

    // Row 0: normal wide outline 'W' (width=2, font-covered across both columns) at cols 1..3
    // and an orphan wide outline 'W' (width=2) in the last column (col 9).
    screen.row_mut(0)[1] = term_cells::Cell {
        content: 'W' as u32,
        fg,
        bg: 0,
        ul: 0,
        attrs: 0,
        width: 2,
        _pad: 0,
    };
    screen.row_mut(0)[2] = term_cells::Cell {
        content: 0,
        fg: 0,
        bg: 0,
        ul: 0,
        attrs: 0,
        width: 0,
        _pad: 0,
    };
    screen.row_mut(0)[9] = term_cells::Cell {
        content: 'W' as u32,
        fg: cyan,
        bg: 0,
        ul: 0,
        attrs: 0,
        width: 2,
        _pad: 0,
    };
    screen.touch_row(0);

    // Row 1: orphan wide colour emoji '🚀' (width=2) at last column (col 9).
    screen.row_mut(1)[9] = term_cells::Cell {
        content: '🚀' as u32,
        fg,
        bg: 0,
        ul: 0,
        attrs: 0,
        width: 2,
        _pad: 0,
    };
    screen.touch_row(1);

    // Row 2: combining cluster 'e\u{0301}' (width=1) at last column (col 9).
    let cid = term_cells::CLUSTER_BASE + screen.clusters.len() as u32;
    screen.clusters.push("e\u{0301}".to_string());
    screen.row_mut(2)[9] = term_cells::Cell {
        content: cid,
        fg: magenta,
        bg: 0,
        ul: 0,
        attrs: 0,
        width: 1,
        _pad: 0,
    };
    screen.touch_row(2);

    // Row 3: two wide outline 'W' cells (width=2) at cols 2..4 and 6..8 for split-selection checks.
    for head in [2usize, 6usize] {
        screen.row_mut(3)[head] = term_cells::Cell {
            content: 'W' as u32,
            fg: cyan,
            bg: 0,
            ul: 0,
            attrs: 0,
            width: 2,
            _pad: 0,
        };
        screen.row_mut(3)[head + 1] = term_cells::Cell {
            content: 0,
            fg: 0,
            bg: 0,
            ul: 0,
            attrs: 0,
            width: 0,
            _pad: 0,
        };
    }
    screen.touch_row(3);

    // Row 4: wide outline 'W' (width=2) at cols 3..5 with focused block cursor landing on TRAILING half col 4!
    screen.row_mut(4)[3] = term_cells::Cell {
        content: 'W' as u32,
        fg: cyan,
        bg: 0,
        ul: 0,
        attrs: 0,
        width: 2,
        _pad: 0,
    };
    screen.row_mut(4)[4] = term_cells::Cell {
        content: 0,
        fg: 0,
        bg: 0,
        ul: 0,
        attrs: 0,
        width: 0,
        _pad: 0,
    };
    screen.touch_row(4);
    screen.cursor = term_cells::Cursor {
        col: 4,
        row: 4,
        visible: true,
        shape: CursorShape::Block,
        blink: false,
    };

    // Selection splits BOTH wide cells on row 3: starts on tail col 3, ends on head col 6 (excl 7)!
    let split_sel = CellSelection::linear(3, 3, 3, 7);

    let w = 800u32;
    let h = 480u32;
    let m = renderer.metrics();
    let pad = renderer.style().panel_padding;
    let bounds = m.panel_rect(Vec2::ZERO, cols, rows, pad);
    // Frame wider than panel so pixels outside the right border are visible in the buffer.
    let cam = WallCamera::frame_rect(bounds, (w, h), 1.35);

    let draw = TerminalDraw {
        id: 404,
        screen: &screen,
        position: Vec2::ZERO,
        z: 2.0,
        scale: 1.0,
        focused: true,
        panel_opacity: Some(1.0),
        border_color: None,
        selection: Some(split_sel),
        hover_link: None,
        square_top: false,
        frame_size: None,
        frame_pad_scale: None,
    };
    let frame = WallFrame {
        terminals: &[draw],
        ..Default::default()
    };
    let px = render_rgba_bytes(&ctx, &mut renderer, &cam, &frame, w, h);

    if let Ok(path) = std::env::var("GLYPH_WALL_EDGE_SHOT") {
        if !path.is_empty() {
            render_wall_to_png(
                &ctx,
                &mut renderer,
                &cam,
                &frame,
                (w, h),
                1,
                Path::new(&path),
            );
        }
    }

    let count_rect =
        |x0_w: f32, x1_w: f32, y_top_w: f32, y_bot_w: f32, pred: fn([u8; 3]) -> bool| -> usize {
            let p0 = cam.world_to_screen(Vec2::new(x0_w, y_top_w), (w, h));
            let p1 = cam.world_to_screen(Vec2::new(x1_w, y_bot_w), (w, h));
            let x0 = (p0.x.ceil() as u32).min(w);
            let x1 = (p1.x.floor() as u32).min(w);
            let y0 = (p0.y.ceil() as u32).min(h);
            let y1 = (p1.y.floor() as u32).min(h);
            let mut n = 0usize;
            for y in y0..y1 {
                for x in x0..x1 {
                    let idx = ((y * w + x) * 4) as usize;
                    if pred([px[idx], px[idx + 1], px[idx + 2]]) {
                        n += 1;
                    }
                }
            }
            n
        };
    let count_cell = |col: u16, row: u16, pred: fn([u8; 3]) -> bool| -> usize {
        count_rect(
            f32::from(col) * m.cell_width,
            f32::from(col + 1) * m.cell_width,
            -f32::from(row) * m.cell_height,
            -f32::from(row + 1) * m.cell_height,
            pred,
        )
    };

    let is_cyan = |c: [u8; 3]| c[1] > 180 && c[2] > 180 && c[0] < 120;
    let is_magenta = |c: [u8; 3]| c[0] > 180 && c[2] > 180 && c[1] < 120;
    let is_non_bg_non_border = |c: [u8; 3]| {
        // Outside panel: clear colour (#0e1016) or dark navy panel (#0a0a1e).
        let is_panel =
            c[0].abs_diff(0x0a) <= 4 && c[1].abs_diff(0x0a) <= 4 && c[2].abs_diff(0x1e) <= 4;
        let is_clear =
            c[0].abs_diff(0x0e) <= 4 && c[1].abs_diff(0x10) <= 4 && c[2].abs_diff(0x16) <= 4;
        let is_green_border = c[1] > 150 && c[0] < 140 && c[2] > 100 && c[2] < 200;
        !is_panel && !is_clear && !is_green_border
    };
    let is_sel_bg = |c: [u8; 3]| {
        c[0].abs_diff(0xcc) <= 3 && c[1].abs_diff(0xcc) <= 3 && c[2].abs_diff(0xcc) <= 3
    };
    let is_dark_ink = |c: [u8; 3]| {
        c[0].abs_diff(0x0a) <= 4 && c[1].abs_diff(0x0a) <= 4 && c[2].abs_diff(0x1e) <= 4
    };
    let is_cursor = |c: [u8; 3]| {
        c[0].abs_diff(0x6e) <= 4 && c[1].abs_diff(0xe7) <= 4 && c[2].abs_diff(0xa0) <= 4
    };

    let grid_right = f32::from(cols) * m.cell_width;
    let outside_right = grid_right + pad + m.cell_width;

    // 1. Last-column wide '漢' (row 0, col 9): visible inside col 9, ZERO cyan bleed past grid_right.
    assert!(
        count_cell(9, 0, is_cyan) > 80,
        "last-column wide '漢' should draw inside col 9"
    );
    assert_eq!(
        count_rect(
            grid_right + 0.02,
            outside_right,
            0.0,
            -m.cell_height,
            is_cyan
        ),
        0,
        "last-column wide '漢' must clip at grid_right and never bleed past the right margin"
    );

    // 2. Last-column wide emoji '🚀' (row 1, col 9): visible inside col 9, ZERO bleed past grid_right.
    assert!(
        count_cell(9, 1, is_non_bg_non_border) > 60,
        "last-column emoji '🚀' should draw inside col 9"
    );
    assert_eq!(
        count_rect(
            grid_right + 0.02,
            outside_right,
            -m.cell_height,
            -2.0 * m.cell_height,
            is_non_bg_non_border
        ),
        0,
        "last-column emoji '🚀' must clip at grid_right and never bleed past the right margin"
    );

    // 3. Last-column combining cluster 'e\u{0301}' (row 2, col 9): visible inside col 9, ZERO bleed past grid_right.
    assert!(
        count_cell(9, 2, is_magenta) > 50,
        "last-column combining cluster should draw visibly inside col 9"
    );
    assert_eq!(
        count_rect(
            grid_right + 0.02,
            outside_right,
            -2.0 * m.cell_height,
            -3.0 * m.cell_height,
            is_magenta
        ),
        0,
        "last-column combining cluster must not bleed past grid_right"
    );

    // 4. Split selection `3..7` on row 3 widens to `2..8` so BOTH halves of BOTH wide '漢' cells
    //    fill with #cccccc and draw dark #0a0a1e ink (zero cyan left over).
    for col in [2u16, 3, 6, 7] {
        assert!(
            count_cell(col, 3, is_sel_bg) > 120,
            "split-selected wide cell col {col} must have #cccccc selection fill"
        );
        assert!(
            count_cell(col, 3, is_dark_ink) > 40,
            "split-selected wide cell col {col} must draw dark #0a0a1e ink"
        );
        assert_eq!(
            count_cell(col, 3, is_cyan),
            0,
            "split-selected wide cell col {col} must not leave unselected cyan ink"
        );
    }

    // 5. Cursor on trailing half (col 4) of wide '漢' at cols 3..5 snaps to head (col 3)
    //    and spans BOTH columns 3 and 4 with solid #6ee7a0 fill and #0a0a1e ink.
    for col in [3u16, 4] {
        assert!(
            count_cell(col, 4, is_cursor) > 120,
            "cursor on trailing half must fill both wide columns (col {col})"
        );
        assert!(
            count_cell(col, 4, is_dark_ink) > 40,
            "wide glyph under trailing-half cursor must invert ink across both columns (col {col})"
        );
        assert_eq!(
            count_cell(col, 4, is_cyan),
            0,
            "wide glyph under trailing-half cursor must not leak un-inverted cyan (col {col})"
        );
    }
}

/// Hover-link underline (`TerminalDraw::hover_link` / `CellLinkHover`):
/// - Underlines single-row and soft-wrapped multi-row URLs in the cell's own fg or a custom colour
/// - Snaps split wide characters so both columns underline cleanly
/// - Uploads ONLY the row(s) whose hover-link span changed (0 rows steady, 1–2 rows on hover/clear)
#[test]
fn gpu_hover_link_underline_single_multi_row_wide_and_dirty_uploads() {
    let ctx = glyph_gpu::gpu::test_device::context();
    let mut renderer = WallRenderer::new(
        &ctx.device,
        &ctx.queue,
        &glyph_text::default_emoji_sheet(),
        wgpu::TextureFormat::Rgba8UnormSrgb,
        WallStyle::default(),
    );

    // Build a 32x4 screen with a plain URL on row 0, a wrapped OSC 8 link across rows 1..2,
    // and a wide 'W' cell inside row 3.
    let mut screen = Screen::new(32, 4);
    screen.default_fg = rgb(0xcc, 0xcc, 0xcc);
    screen.default_bg = rgb(0x0a, 0x0a, 0x1e);
    let cyan = rgb(0x7d, 0xcf, 0xff);
    let green = rgb(0x6e, 0xe7, 0xa0);
    let fg = screen.default_fg;

    crate::test_pattern::write_run(
        &mut screen,
        0,
        1,
        "see ",
        crate::test_pattern::RunStyle::fg(fg),
    );
    crate::test_pattern::write_run(
        &mut screen,
        0,
        5,
        "https://glyph3d.dev/wall",
        crate::test_pattern::RunStyle::fg(cyan),
    );
    crate::test_pattern::write_run(
        &mut screen,
        1,
        1,
        "wrapped link: ",
        crate::test_pattern::RunStyle::fg(fg),
    );
    crate::test_pattern::write_run(
        &mut screen,
        1,
        15,
        "https://example.o",
        crate::test_pattern::RunStyle::fg(green),
    );
    crate::test_pattern::write_run(
        &mut screen,
        2,
        0,
        "rg/docs/rendering",
        crate::test_pattern::RunStyle::fg(green),
    );
    crate::test_pattern::write_run(
        &mut screen,
        3,
        1,
        "plain text row (no link)",
        crate::test_pattern::RunStyle::fg(fg),
    );

    let m = renderer.metrics();
    let w = 960u32;
    let h = 240u32;
    let bounds = m.panel_rect(
        Vec2::ZERO,
        screen.cols,
        screen.rows,
        renderer.style().panel_padding,
    );
    let cam = WallCamera::frame_rect(bounds, (w, h), 1.08);

    let make = |hover_link: Option<CellLinkHover>| TerminalDraw {
        id: 505,
        screen: &screen,
        position: Vec2::ZERO,
        z: 2.0,
        scale: 1.0,
        focused: true,
        panel_opacity: Some(1.0),
        border_color: None,
        selection: None,
        hover_link,
        square_top: false,
        frame_size: None,
        frame_pad_scale: None,
    };

    // 1. Initial upload without hover link -> all 4 rows uploaded.
    let s0 = renderer.prepare(
        &ctx.device,
        &ctx.queue,
        (w, h),
        &cam,
        &WallFrame {
            terminals: &[make(None)],
            ..Default::default()
        },
    );
    assert_eq!(s0.rows_uploaded, 4);

    // 2. Hover row 0 URL `5..29` -> ONLY row 0 uploaded (1 row, 1 write_call)!
    let link0 = CellLinkHover::single_row(0, 5, 29);
    let s1 = renderer.prepare(
        &ctx.device,
        &ctx.queue,
        (w, h),
        &cam,
        &WallFrame {
            terminals: &[make(Some(link0))],
            ..Default::default()
        },
    );
    assert_eq!(
        s1,
        UploadStats {
            terminals_drawn: 1,
            terminals_uploaded: 1,
            rows_uploaded: 1,
            write_calls: 1
        }
    );

    // Steady frame with same hover_link uploads 0 rows.
    let s1_idle = renderer.prepare(
        &ctx.device,
        &ctx.queue,
        (w, h),
        &cam,
        &WallFrame {
            terminals: &[make(Some(link0))],
            ..Default::default()
        },
    );
    assert_eq!(s1_idle.rows_uploaded, 0);

    // Count ink pixels in the underline band below the baseline (bottom 15% of cell height).
    let count_ul_band = |px: &[u8], col: u16, row: u16, pred: fn([u8; 3]) -> bool| -> usize {
        let p0 = cam.world_to_screen(
            Vec2::new(
                f32::from(col) * m.cell_width,
                -(f32::from(row) + 0.85) * m.cell_height,
            ),
            (w, h),
        );
        let p1 = cam.world_to_screen(
            Vec2::new(
                f32::from(col + 1) * m.cell_width,
                -f32::from(row + 1) * m.cell_height,
            ),
            (w, h),
        );
        let x0 = (p0.x.ceil() as u32).min(w);
        let x1 = (p1.x.floor() as u32).min(w);
        let y0 = (p0.y.ceil() as u32).min(h);
        let y1 = (p1.y.floor() as u32).min(h);
        let mut n = 0usize;
        for y in y0..y1 {
            for x in x0..x1 {
                let idx = ((y * w + x) * 4) as usize;
                if pred([px[idx], px[idx + 1], px[idx + 2]]) {
                    n += 1;
                }
            }
        }
        n
    };
    let is_cyan = |c: [u8; 3]| c[0].abs_diff(0x7d) <= 15 && c[1].abs_diff(0xcf) <= 15 && c[2] > 220;
    let is_amber = |c: [u8; 3]| c[0] > 210 && c[1] > 150 && c[2] < 130;

    let px_row0 = render_rgba_bytes(
        &ctx,
        &mut renderer,
        &cam,
        &WallFrame {
            terminals: &[make(Some(link0))],
            ..Default::default()
        },
        w,
        h,
    );
    // Col 5 ('h') and col 13 ('l') have cyan hover underline; col 2 ('e' in "see") has none.
    assert!(
        count_ul_band(&px_row0, 5, 0, is_cyan) > 12,
        "hovered URL start cell should draw cyan underline"
    );
    assert!(
        count_ul_band(&px_row0, 13, 0, is_cyan) > 12,
        "hovered URL interior cell should draw cyan underline"
    );
    assert_eq!(
        count_ul_band(&px_row0, 2, 0, is_cyan),
        0,
        "unhovered cell before URL must have no cyan underline"
    );

    // 3. Move hover to multi-row wrapped URL (1,15)..(2,17) with custom amber underline colour ->
    //    ONLY rows 0..3 (3 rows: old row 0 + new rows 1..=2) uploaded; row 3 untouched!
    let link_wrap = CellLinkHover::new(1, 15, 2, 17).with_color(rgb(0xf0, 0xb4, 0x5a));
    let s2 = renderer.prepare(
        &ctx.device,
        &ctx.queue,
        (w, h),
        &cam,
        &WallFrame {
            terminals: &[make(Some(link_wrap))],
            ..Default::default()
        },
    );
    assert_eq!(
        s2,
        UploadStats {
            terminals_drawn: 1,
            terminals_uploaded: 1,
            rows_uploaded: 3,
            write_calls: 1
        }
    );

    let wrap_frame = WallFrame {
        terminals: &[make(Some(link_wrap))],
        ..Default::default()
    };
    let px_wrap = render_rgba_bytes(&ctx, &mut renderer, &cam, &wrap_frame, w, h);
    if let Ok(path) = std::env::var("GLYPH_WALL_LINK_SHOT") {
        if !path.is_empty() {
            render_wall_to_png(
                &ctx,
                &mut renderer,
                &cam,
                &wrap_frame,
                (w, h),
                1,
                Path::new(&path),
            );
        }
    }
    // Row 0 underline is gone; rows 1 (col 16) and 2 (col 4) show amber underline!
    assert_eq!(
        count_ul_band(&px_wrap, 5, 0, is_cyan),
        0,
        "clearing row 0 hover must remove its underline"
    );
    assert!(
        count_ul_band(&px_wrap, 16, 1, is_amber) > 12,
        "wrapped hover link row 1 must draw amber underline"
    );
    assert!(
        count_ul_band(&px_wrap, 4, 2, is_amber) > 12,
        "wrapped hover link row 2 must draw amber underline"
    );
    assert_eq!(
        count_ul_band(&px_wrap, 10, 1, is_amber),
        0,
        "cells before wrapped link must not underline"
    );

    // 4. Clearing hover link uploads ONLY rows 1..3 (2 rows) and removes underline cleanly.
    let s3 = renderer.prepare(
        &ctx.device,
        &ctx.queue,
        (w, h),
        &cam,
        &WallFrame {
            terminals: &[make(None)],
            ..Default::default()
        },
    );
    assert_eq!(
        s3,
        UploadStats {
            terminals_drawn: 1,
            terminals_uploaded: 1,
            rows_uploaded: 2,
            write_calls: 1
        }
    );
    let px_clear = render_rgba_bytes(
        &ctx,
        &mut renderer,
        &cam,
        &WallFrame {
            terminals: &[make(None)],
            ..Default::default()
        },
        w,
        h,
    );
    assert_eq!(
        count_ul_band(&px_clear, 16, 1, is_amber),
        0,
        "cleared hover link must leave zero underline"
    );
    assert_eq!(
        count_ul_band(&px_clear, 4, 2, is_amber),
        0,
        "cleared hover link row 2 must leave zero underline"
    );
}

/// Cell-renderer parity regressions:
/// 1. Shade sprites (`░` 25%, `▒` 50%, `▓` 75%, `█` 100%) blend in sRGB on `Rgba8UnormSrgb`
///    so the ramp matches JS WebGL2 (`(58,58,74)`, `(107,107,117)`, `(156,156,160)`, `(204,204,204)`).
/// 2. Colour emoji (`🚀`) preserve native bitmap aspect ratio and keep symmetric top/bottom
///    breathing room inside a cell fill (matching `EmojiRasterWorker.js`).
#[test]
fn gpu_shade_sprites_srgb_ramp_and_emoji_aspect_vertical_centering() {
    let ctx = glyph_gpu::gpu::test_device::context();
    let mut renderer = WallRenderer::new(
        &ctx.device,
        &ctx.queue,
        &glyph_text::default_emoji_sheet(),
        wgpu::TextureFormat::Rgba8UnormSrgb,
        WallStyle::default(),
    );

    let mut screen = Screen::new(10, 2);
    screen.default_bg = rgb(0x0a, 0x0a, 0x1e);
    screen.default_fg = rgb(0xcc, 0xcc, 0xcc);
    screen.cursor.visible = false;

    // Row 0: ░ (col 1), ▒ (col 3), ▓ (col 5), █ (col 7) over panel bg #0a0a1e.
    for (col, ch) in [(1usize, '░'), (3, '▒'), (5, '▓'), (7, '█')] {
        screen.row_mut(0)[col] = term_cells::Cell {
            content: ch as u32,
            fg: screen.default_fg,
            bg: 0,
            ul: 0,
            attrs: 0,
            width: 1,
            _pad: 0,
        };
    }
    screen.touch_row(0);

    // Row 1: wide rocket emoji 🚀 on a #005f87 fill at cols 2..4.
    let fill_bg = rgb(0x00, 0x5f, 0x87);
    screen.row_mut(1)[2] = term_cells::Cell {
        content: '🚀' as u32,
        fg: screen.default_fg,
        bg: fill_bg,
        ul: 0,
        attrs: 0,
        width: 2,
        _pad: 0,
    };
    screen.row_mut(1)[3] = term_cells::Cell {
        content: 0,
        fg: screen.default_fg,
        bg: fill_bg,
        ul: 0,
        attrs: 0,
        width: 0,
        _pad: 0,
    };
    screen.touch_row(1);

    let m = renderer.metrics();
    let bounds = m.panel_rect(
        Vec2::ZERO,
        screen.cols,
        screen.rows,
        renderer.style().panel_padding,
    );
    let w = 640u32;
    let h = 280u32;
    let cam = WallCamera::frame_rect(bounds, (w, h), 1.15);
    let draw = TerminalDraw {
        id: 707,
        screen: &screen,
        position: Vec2::ZERO,
        z: 2.0,
        scale: 1.0,
        focused: true,
        panel_opacity: Some(1.0),
        border_color: None,
        selection: None,
        hover_link: None,
        square_top: false,
        frame_size: None,
        frame_pad_scale: None,
    };
    let frame = WallFrame {
        terminals: &[draw],
        ..Default::default()
    };
    let px = render_rgba_bytes(&ctx, &mut renderer, &cam, &frame, w, h);

    let sample = |col: f32, row: f32| -> [u8; 3] {
        let p = cam.world_to_screen(Vec2::new(col * m.cell_width, -row * m.cell_height), (w, h));
        let x = (p.x.round() as u32).min(w - 1);
        let y = (p.y.round() as u32).min(h - 1);
        let i = ((y * w + x) * 4) as usize;
        [px[i], px[i + 1], px[i + 2]]
    };

    // 1. Shade ramp on #0a0a1e -> #cccccc matches sRGB mixing within +/-2 LSB.
    let expected = [
        (1.5_f32, [59u8, 59, 74], "░ 25%"),
        (3.5_f32, [107u8, 107, 117], "▒ 50%"),
        (5.5_f32, [156u8, 156, 160], "▓ 75%"),
        (7.5_f32, [204u8, 204, 204], "█ 100%"),
    ];
    for (col_c, exp, label) in expected {
        let got = sample(col_c, 0.5);
        for ch in 0..3 {
            assert!(
                got[ch].abs_diff(exp[ch]) <= 2,
                "{label}: expected sRGB {exp:?}, got {got:?}"
            );
        }
    }

    // 2. Emoji vertical centring: top 4% and bottom 4% strips of row 1 cols 2..4 show pure fill
    //    (#005f87), while the middle of the cell shows rocket ink.
    let top_band = sample(3.0, 1.03);
    let bot_band = sample(3.0, 1.97);
    for (band, name) in [(top_band, "top"), (bot_band, "bottom")] {
        assert!(
            band[0] <= 4 && band[1].abs_diff(0x5f) <= 4 && band[2].abs_diff(0x87) <= 4,
            "emoji {name} breathing strip must stay pure cell fill #005f87, got {band:?}"
        );
    }
    let mut rocket_ink = 0usize;
    let p0 = cam.world_to_screen(Vec2::new(2.0 * m.cell_width, -m.cell_height), (w, h));
    let p1 = cam.world_to_screen(Vec2::new(4.0 * m.cell_width, -2.0 * m.cell_height), (w, h));
    for y in (p0.y.ceil() as u32)..(p1.y.floor() as u32).min(h) {
        for x in (p0.x.ceil() as u32)..(p1.x.floor() as u32).min(w) {
            let i = ((y * w + x) * 4) as usize;
            if px[i] > 120 {
                rocket_ink += 1;
            }
        }
    }
    assert!(
        rocket_ink > 150,
        "rocket emoji must draw inside centred box (got {rocket_ink} px)"
    );
}

#[test]
fn letterboxed_foreign_pty_scales_top_left_with_default_bg_margin_and_exact_box_bounds() {
    let ctx = glyph_gpu::gpu::test_device::context();
    let style = WallStyle {
        clear_color: [0.02, 0.02, 0.04, 1.0],
        border_width_px: 0.0,
        panel_corner_radius_px: 0.0,
        ..WallStyle::default()
    };
    let mut renderer = WallRenderer::new(
        &ctx.device,
        &ctx.queue,
        &glyph_text::default_emoji_sheet(),
        wgpu::TextureFormat::Rgba8UnormSrgb,
        style,
    );
    let m = renderer.metrics();
    let pad = renderer.style().panel_padding;

    // Durable box is 127x40 at scale=1.0; foreign PTY is 48x28 (fit_ratio = 40/28).
    let durable_cols = 127u16;
    let durable_rows = 40u16;
    let pty_cols = 48u16;
    let pty_rows = 28u16;
    let fit_ratio = (f32::from(durable_cols) / f32::from(pty_cols))
        .min(f32::from(durable_rows) / f32::from(pty_rows));

    let mut screen = Screen::new(pty_cols, pty_rows);
    screen.cursor.visible = false;
    // Distinct deep blue panel default_bg (#102040) and bright green cell fill (#20c860).
    screen.default_bg = term_cells::rgba(0x10, 0x20, 0x40, 0xff);
    let cell_bg = term_cells::rgba(0x20, 0xc8, 0x60, 0xff);
    for r in 0..pty_rows {
        for c in 0..pty_cols {
            screen.row_mut(r)[usize::from(c)] = term_cells::Cell {
                content: b'X' as u32,
                fg: term_cells::rgba(0xff, 0xff, 0xff, 0xff),
                bg: cell_bg,
                ul: 0,
                attrs: 0,
                width: 1,
                _pad: 0,
            };
        }
        screen.touch_row(r);
    }

    let durable_rect = m.panel_rect(Vec2::ZERO, durable_cols, durable_rows, pad);
    let durable_size = Vec2::new(durable_rect.width(), durable_rect.height());
    let w = 960u32;
    let h = 540u32;
    let cam = WallCamera::frame_rect(durable_rect, (w, h), 1.25);

    let draw = TerminalDraw {
        id: 909,
        screen: &screen,
        position: Vec2::ZERO,
        z: 2.0,
        scale: fit_ratio,
        focused: false,
        panel_opacity: Some(1.0),
        border_color: None,
        selection: None,
        hover_link: None,
        square_top: false,
        frame_size: Some(durable_size),
        frame_pad_scale: Some(1.0),
    };
    // Panel world bounds must match durable_rect exactly (zero border shift despite fit_ratio > 1).
    let got_rect = renderer.panel_world_rect(&draw);
    assert!((got_rect.min.x - durable_rect.min.x).abs() < 1e-4);
    assert!((got_rect.max.x - durable_rect.max.x).abs() < 1e-4);
    assert!((got_rect.min.y - durable_rect.min.y).abs() < 1e-4);
    assert!((got_rect.max.y - durable_rect.max.y).abs() < 1e-4);

    let frame = WallFrame {
        terminals: &[draw],
        ..Default::default()
    };
    let px = render_rgba_bytes(&ctx, &mut renderer, &cam, &frame, w, h);

    let sample_world = |wx: f32, wy: f32| -> [u8; 3] {
        let p = cam.world_to_screen(Vec2::new(wx, wy), (w, h));
        let x = (p.x.round().clamp(0.0, (w - 1) as f32)) as u32;
        let y = (p.y.round().clamp(0.0, (h - 1) as f32)) as u32;
        let i = ((y * w + x) * 4) as usize;
        [px[i], px[i + 1], px[i + 2]]
    };

    // 1. Inside the scaled 48x28 cell area (col 10, row 10): green cell fill (high G).
    let scaled_w = m.cell_width * fit_ratio;
    let scaled_h = m.cell_height * fit_ratio;
    let in_grid = sample_world(10.5 * scaled_w, -10.5 * scaled_h);
    assert!(
        in_grid[1] > 140,
        "scaled cell interior should show green cell fill/text, got {in_grid:?}"
    );

    // 2. Right-side letterbox margin (past col 48, well inside durable_rect.max.x): pure default_bg #102040.
    let grid_right = f32::from(pty_cols) * scaled_w;
    let letterbox_x = 0.5 * (grid_right + durable_rect.max.x - pad);
    let letterbox_y = -0.5 * f32::from(pty_rows) * scaled_h;
    let lb = sample_world(letterbox_x, letterbox_y);
    assert!(
        lb[0].abs_diff(0x10) <= 4 && lb[1].abs_diff(0x20) <= 4 && lb[2].abs_diff(0x40) <= 4,
        "right letterbox margin must be pure default_bg #102040, got {lb:?}"
    );

    // 3. Outside durable_rect to the right and bottom: canvas clear color (dark), proving no overflow.
    let outside_right = sample_world(durable_rect.max.x + 2.0 * m.cell_width, letterbox_y);
    let outside_bottom = sample_world(10.5 * scaled_w, durable_rect.min.y - 2.0 * m.cell_height);
    for (sample, side) in [(outside_right, "right"), (outside_bottom, "bottom")] {
        assert!(
            sample[2] < 0x25 && sample[1] < 0x25,
            "outside {side} of durable box must be canvas clear, got {sample:?}"
        );
    }
}
