//! Terminal selection highlighting, wide-char translucent cursors, hard-rect seamlessness,
//! and RLE terminal fill parity.

use super::*;

#[test]
fn terminal_selection_rebuilds_only_affected_rows_and_renders_highlight() {
    use crate::frame::CellSelection;

    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    let cell_size = (10.0, 20.0);
    let screen = Screen::new(10, 6);
    let (bw, bh) = (100.0, 120.0);
    let cam = StageCamera {
        target: Vec3::new(bw * 0.5, -bh * 0.5, 0.0),
        ..StageCamera::default()
    };

    let render = |comp: &mut StageCompositor, sel: Option<CellSelection>| {
        let win = WindowDraw {
            id: WindowId(98),
            transform: Transform3D::from_translation(Vec3::ZERO),
            bounds: Bounds3D::flat(bw, bh),
            clip: None,
            focused: true,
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
                selection: sel,
            },
            overlays: &[],
            glyph_mode: None,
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
        let px = comp.render_to_rgba(&gpu, bw as u32, bh as u32, &frame);
        (px, comp.stats())
    };

    let (_px0, s0) = render(&mut comp, None);
    assert_eq!(s0.terminal_rows_rebuilt, 6);

    // Selecting row 2 cols 1..5 rebuilds ONLY row 2 and paints the selection bg color.
    let sel1 = CellSelection {
        start_row: 2,
        start_col: 1,
        end_row: 2,
        end_col: 5,
        block: false,
        bg: term_cells::rgb(40, 180, 240),
        fg: Some(term_cells::rgb(255, 255, 255)),
    };
    let (px1, s1) = render(&mut comp, Some(sel1));
    assert_eq!(s1.terminal_uploads, 1);
    assert_eq!(s1.terminal_rows_rebuilt, 1, "only row 2 changed: {s1:?}");
    let tw = bw as usize;
    let sel_px = ((2 * 20 + 10) * tw + (2 * 10 + 5)) * 4;
    assert!(
        px1[sel_px + 2] > 200 && px1[sel_px] < 90,
        "selected cell must show blue-cyan highlight: {:?}",
        &px1[sel_px..sel_px + 4]
    );

    // Re-rendering with the exact same selection does 0 uploads and 0 rebuilds.
    let (_px_same, s_same) = render(&mut comp, Some(sel1));
    assert_eq!(s_same.terminal_uploads, 0);
    assert_eq!(s_same.terminal_rows_rebuilt, 0);

    // Extending selection on row 2 to row 3 rebuilds only row 2 (span 1..5 -> 1..10) + row 3.
    let sel2 = CellSelection {
        end_row: 3,
        end_col: 4,
        ..sel1
    };
    let (_px2, s2) = render(&mut comp, Some(sel2));
    assert_eq!(
        s2.terminal_rows_rebuilt, 2,
        "only rows 2 and 3 changed: {s2:?}"
    );

    // Clearing selection rebuilds only rows 2 and 3.
    let (_px3, s3) = render(&mut comp, None);
    assert_eq!(
        s3.terminal_rows_rebuilt, 2,
        "clearing rebuilds only rows 2 and 3: {s3:?}"
    );
}

#[test]
fn gpu_wide_char_cursor_spans_two_cols_and_translucent_cursor_blends_over_cell_bg() {
    use term_cells::{rgba, Cursor, CursorShape};

    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

    let cell_size = (16.0f32, 28.0f32);
    let mut screen = Screen::new(10, 2);
    screen.default_bg = rgb(10, 14, 22);
    screen.default_fg = rgb(230, 235, 245);
    let st_default = screen.push_resolved_style(screen.default_fg, 0, 0, 0);
    let st_red_bg = screen.push_resolved_style(screen.default_fg, rgb(220, 30, 30), 0, 0);
    // Wide char at cols 2..4 (head col 2 width=2, tail col 3 width=0).
    screen.row_mut(0)[2] = Cell {
        content: '漢' as u32,
        style: st_default,
        width: 2,
        ..Cell::BLANK
    };
    screen.row_mut(0)[3] = Cell {
        content: 0,
        style: st_default,
        width: 0,
        ..Cell::BLANK
    };
    // Colored cell background at col 6 for translucent cursor blending check.
    screen.row_mut(0)[6] = Cell {
        content: 0,
        style: st_red_bg,
        width: 1,
        ..Cell::BLANK
    };
    screen.touch_row(0);

    let bw = f32::from(screen.cols) * cell_size.0;
    let bh = f32::from(screen.rows) * cell_size.1;
    let (tw, th) = (bw as u32, bh as u32);
    let cam = StageCamera {
        target: Vec3::new(bw * 0.5, -bh * 0.5, 0.0),
        ..StageCamera::default()
    };

    let render = |comp: &mut StageCompositor, s: &Screen| {
        let win = WindowDraw {
            id: WindowId(123),
            transform: Transform3D::from_translation(Vec3::ZERO),
            bounds: Bounds3D::flat(bw, bh),
            clip: None,
            focused: true,
            urgent: false,
            floating: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Terminal {
                screen: s,
                cell_size,
                cursor_visible: true,
                cursor_focused: true,
                selection: None,
            },
            overlays: &[],
            glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
        };
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: cam,
            clear_color: [0.04, 0.05, 0.08, 1.0],
            windows: &[win],
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: None,
        };
        comp.render_to_rgba(&gpu, tw, th, &frame)
    };

    // 1. Wide-char block cursor covers BOTH col 2 and col 3 (from head col 2 AND snapped from tail col 3).
    screen.cursor_color = rgb(40, 220, 80);
    for (cursor_col, wide_tail) in [(2u16, false), (3u16, false), (3u16, true)] {
        screen.cursor = Cursor {
            col: cursor_col,
            row: 0,
            visible: true,
            shape: CursorShape::Block,
            blink: false,
            wide_tail,
        };
        let px = render(&mut comp, &screen);
        let sample_corner = |col: u32| {
            let x = col * cell_size.0 as u32 + 1;
            let y = 1u32;
            let i = ((y * tw + x) * 4) as usize;
            [px[i], px[i + 1], px[i + 2]]
        };
        let c1 = sample_corner(1);
        let c2 = sample_corner(2);
        let c3 = sample_corner(3);
        let c4 = sample_corner(4);
        assert!(
            c2[1] > 180 && c3[1] > 180,
            "cursor at col {cursor_col} (wide_tail={wide_tail}) on wide cell must fill both col 2 ({c2:?}) and col 3 ({c3:?})"
        );
        assert!(
            c1[1] < 40 && c4[1] < 40,
            "adjacent cols 1 ({c1:?}) and 4 ({c4:?}) must remain dark"
        );
    }

    // 2. Translucent cursor (`z = 0.03`) blends over red cell fill (`z = 0.02`) rather than
    //    rejecting the cell fill via depth-write order.
    screen.cursor = Cursor {
        col: 6,
        row: 0,
        visible: true,
        shape: CursorShape::Block,
        blink: false,
        wide_tail: false,
    };
    screen.cursor_color = rgba(0, 80, 255, 128);
    let px_blend = render(&mut comp, &screen);
    let x6 = 6 * cell_size.0 as u32 + 8;
    let y0 = 14u32;
    let i6 = ((y0 * tw + x6) * 4) as usize;
    let p6 = [px_blend[i6], px_blend[i6 + 1], px_blend[i6 + 2]];
    assert!(
        p6[0] > 120 && p6[2] > 100,
        "translucent blue cursor over red cell bg must blend both channels (red>120, blue>100), got {p6:?}"
    );
}

#[test]
fn gpu_hard_rect_adjacent_translucent_selection_cells_have_zero_seam() {
    use crate::frame::CellSelection;

    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

    let cell_size = (16.0f32, 24.0f32);
    let mut screen = Screen::new(8, 2);
    screen.default_bg = rgb(10, 14, 22);
    screen.cursor.visible = false;

    let bw = f32::from(screen.cols) * cell_size.0;
    let bh = f32::from(screen.rows) * cell_size.1;
    let (tw, th) = (bw as u32, bh as u32);
    let sel = CellSelection {
        start_row: 0,
        start_col: 1,
        end_row: 0,
        end_col: 6,
        block: false,
        bg: term_cells::rgba(80, 140, 255, 128),
        fg: None,
    };
    let win = WindowDraw {
        id: WindowId(302),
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
            screen: &screen,
            cell_size,
            cursor_visible: false,
            cursor_focused: true,
            selection: Some(sel),
        },
        overlays: &[],
        glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
    };
    let frame = ComposeFrame {
        output_id: OutputId(1),
        camera: StageCamera {
            target: Vec3::new(bw * 0.5, -bh * 0.5, 0.0),
            ..StageCamera::default()
        },
        clear_color: [0.0, 0.0, 0.0, 1.0],
        windows: &[win],
        hud_layers: &[],
        drag_hint: None,
        glyph_mode: None,
    };
    let px = comp.render_to_rgba(&gpu, tw, th, &frame);
    let y = 12usize;
    let cell_w = 16usize;
    let ref_x = cell_w + 8;
    let ref_i = (y * tw as usize + ref_x) * 4;
    let ref_px = [px[ref_i], px[ref_i + 1], px[ref_i + 2], px[ref_i + 3]];
    assert!(
        ref_px[2] > 140 && ref_px[2] < 245,
        "translucent selection must blend over dark panel: {ref_px:?}"
    );
    // Every pixel across adjacent cells cols 1..6 (including cell boundaries x=31,32,47,48,63,64,79,80)
    // must match ref_px identically — zero double-blend fringe seam and zero gap!
    for x in cell_w..(6 * cell_w) {
        let i = (y * tw as usize + x) * 4;
        let got = [px[i], px[i + 1], px[i + 2], px[i + 3]];
        assert_eq!(
            got, ref_px,
            "SHAPE_MODE_HARD_RECT seam/gap at x={x}: got {got:?}, expected {ref_px:?}"
        );
    }
}

#[test]
fn gpu_rle_terminal_fills_and_selection_dirty_gate_and_pixel_parity() {
    use term_cells::{attrs, rgba, Cursor, CursorShape};

    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

    const COLS: u16 = 40;
    const ROWS: u16 = 6;
    let cell_size = (10.0f32, 20.0f32);
    let bw = f32::from(COLS) * cell_size.0;
    let bh = f32::from(ROWS) * cell_size.1;
    let (tw, th) = (bw as u32, bh as u32);
    let cam = StageCamera {
        target: Vec3::new(bw * 0.5, -bh * 0.5, 0.0),
        ..StageCamera::default()
    };

    let mut screen = Screen::new(COLS, ROWS);
    screen.default_bg = rgb(14, 18, 26);
    screen.default_fg = rgb(230, 236, 245);
    let band_a = rgb(36, 64, 110);
    let band_b = rgb(110, 42, 58);
    let ul_col = rgb(255, 200, 50);
    let fg_main = rgb(230, 236, 245);
    let ul_attr = (attrs::UNDERLINE_SINGLE << attrs::UNDERLINE_SHIFT) | attrs::UNDERLINE_COLOR;

    for r in 0..ROWS {
        for c in 0..usize::from(COLS) {
            let bg = if c < 14 {
                band_a
            } else if (18..34).contains(&c) {
                band_b
            } else {
                0
            };
            let mut a = 0u16;
            let mut ul = 0u32;
            if r == 1 && (4..16).contains(&c) {
                a |= ul_attr;
                ul = ul_col;
            }
            if r == 2 && (6..22).contains(&c) {
                a |= attrs::STRIKE;
            }
            let style = screen.push_resolved_style(fg_main, bg, ul, a);
            let cell = &mut screen.row_mut(r)[c];
            cell.content = b'A' as u32;
            cell.style = style;
        }
        // Wide CJK inside selection on row 3.
        if r == 3 {
            let st_wide = screen.push_resolved_style(fg_main, band_a, 0, 0);
            let row = screen.row_mut(r);
            row[8] = Cell {
                content: '漢' as u32,
                width: 2,
                style: st_wide,
                ..Cell::BLANK
            };
            row[9] = Cell {
                content: 0,
                width: 0,
                style: 0,
                ..Cell::BLANK
            };
        }
        screen.touch_row(r);
    }
    screen.cursor = Cursor {
        col: 2,
        row: 0,
        visible: true,
        shape: CursorShape::Block,
        blink: false,
        wide_tail: false,
    };

    let selection = Some(crate::frame::CellSelection {
        start_row: 2,
        start_col: 4,
        end_row: 4,
        end_col: 30,
        block: false,
        bg: rgba(70, 140, 235, 145),
        fg: None,
    });
    let win_id = WindowId(501);
    let render = |comp: &mut StageCompositor, s: &Screen| {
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
                cursor_visible: true,
                cursor_focused: true,
                selection,
            },
            overlays: &[],
            glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
        };
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: cam,
            clear_color: CLEAR,
            windows: &[win],
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: None,
        };
        comp.render_to_rgba(&gpu, tw, th, &frame)
    };

    let px1 = render(&mut comp, &screen);
    // RLE must collapse >180 coloured/selected/lined cells down to <= 20 merged hard rects.
    let fills_count = comp.terminals[&win_id].fills_count;
    assert!(
        fills_count <= 20,
        "expected RLE-merged fills_count <= 20, got {fills_count}"
    );
    assert!(comp.last_terminal_fills_upload_bytes() > 0);

    // Verify band_a (row 0 col 5), band_b (row 0 col 25), and translucent selection over band_a
    // (row 3 col 6) all painted distinct expected colours (checking top edge of each cell, above ink).
    let px_at = |buf: &[u8], x: u32, y: u32| -> [u8; 4] {
        let i = ((y * tw + x) * 4) as usize;
        [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
    };
    let p_band_a = px_at(&px1, 55, 1);
    let p_band_b = px_at(&px1, 255, 1);
    let p_sel_wide = px_at(&px1, 85, 3 * 20 + 1);
    assert!(p_band_a[2] > p_band_a[0] + 40, "band_a blue: {p_band_a:?}");
    assert!(p_band_b[0] > p_band_b[2] + 30, "band_b red: {p_band_b:?}");
    assert!(
        p_sel_wide[2] > p_band_a[2] + 20,
        "translucent selection over wide cell must brighten blue: {p_sel_wide:?} vs {p_band_a:?}"
    );

    // Text-only 1-dirty-row edit must upload 0 B to `fills_buf` while updating the glyph!
    screen.row_mut(0)[6].content = b'Z' as u32;
    screen.touch_row(0);
    let px2 = render(&mut comp, &screen);
    assert_eq!(
        comp.last_terminal_fills_upload_bytes(),
        0,
        "text-only row edit must skip fills_buf upload"
    );
    assert_eq!(
        comp.last_terminal_sync_stats().slot_bytes_uploaded,
        u64::from(COLS) * 20
    );
    assert!(
        differing_pixels(&px1, &px2) > 5,
        "text edit must change rendered glyph pixels"
    );

    // A bar cursor draws over the cells and changes no row, so moving it changes the cursor's
    // instance alone: that one instance is rewritten in place, and the frame is the one a
    // compositor that never saw the old cursor draws from a whole upload.
    screen.cursor.shape = CursorShape::Bar;
    screen.generation += 1;
    let px3 = render(&mut comp, &screen);
    screen.cursor.col += 7;
    screen.cursor.row += 2;
    screen.generation += 1;
    let px4 = render(&mut comp, &screen);
    assert_eq!(
        comp.last_terminal_fills_upload_bytes(),
        std::mem::size_of::<ShapeInstance>() as u64,
        "a cursor move re-uploaded more than the cursor"
    );
    assert!(
        differing_pixels(&px3, &px4) > 5,
        "the cursor did not move on screen"
    );
    let mut fresh = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    let px4_whole = render(&mut fresh, &screen);
    assert_eq!(
        differing_pixels(&px4, &px4_whole),
        0,
        "the cursor written in place is not the frame a whole upload draws"
    );

    // Changing a cell's background colour triggers a `fills_buf` re-upload and updates pixels.
    let st_green_bg = screen.push_resolved_style(fg_main, rgb(40, 210, 90), 0, 0);
    screen.row_mut(0)[15].style = st_green_bg;
    screen.touch_row(0);
    let px3 = render(&mut comp, &screen);
    assert!(
        comp.last_terminal_fills_upload_bytes() > 0,
        "background change must re-upload fills_buf"
    );
    let p_green = px_at(&px3, 155, 1);
    assert!(p_green[1] > 180 && p_green[0] < 80, "green bg: {p_green:?}");
}

#[test]
fn gpu_block_hollow_cursor_draws_outline_without_inverting_ink_and_honors_wide_tail() {
    use term_cells::{Cursor, CursorShape};

    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

    let cell_size = (16.0f32, 28.0f32);
    let mut screen = Screen::new(10, 2);
    screen.default_bg = rgb(10, 14, 22);
    screen.default_fg = rgb(30, 255, 110);
    screen.cursor_color = rgb(255, 180, 40);
    let st_green = screen.push_resolved_style(screen.default_fg, 0, 0, 0);

    // Col 1: narrow bright-green glyph 'H'; Cols 4..6: wide bright-green glyph '漢'.
    screen.row_mut(0)[1] = Cell {
        content: 'H' as u32,
        style: st_green,
        width: 1,
        ..Cell::BLANK
    };
    screen.row_mut(0)[4] = Cell {
        content: '漢' as u32,
        style: st_green,
        width: 2,
        ..Cell::BLANK
    };
    screen.row_mut(0)[5] = Cell {
        content: 0,
        style: st_green,
        width: 0,
        ..Cell::BLANK
    };
    screen.touch_row(0);

    let bw = f32::from(screen.cols) * cell_size.0;
    let bh = f32::from(screen.rows) * cell_size.1;
    let (tw, th) = (bw as u32, bh as u32);
    let cw = cell_size.0 as u32;
    let ch = cell_size.1 as u32;
    let cam = StageCamera {
        target: Vec3::new(bw * 0.5, -bh * 0.5, 0.0),
        ..StageCamera::default()
    };

    let render = |comp: &mut StageCompositor, s: &Screen| {
        let win = WindowDraw {
            id: WindowId(509),
            transform: Transform3D::from_translation(Vec3::ZERO),
            bounds: Bounds3D::flat(bw, bh),
            clip: None,
            focused: true,
            urgent: false,
            floating: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Terminal {
                screen: s,
                cell_size,
                cursor_visible: true,
                cursor_focused: true,
                selection: None,
            },
            overlays: &[],
            glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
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

    let px_at = |buf: &[u8], x: u32, y: u32| -> [u8; 3] {
        let i = ((y * tw + x) * 4) as usize;
        [buf[i], buf[i + 1], buf[i + 2]]
    };
    let is_amber = |p: [u8; 3]| p[0] > 200 && p[1] > 140 && p[2] < 80;
    let is_green_ink = |p: [u8; 3]| p[1] > p[0].saturating_add(80) && p[1] > 160;
    let is_dark_bg = |p: [u8; 3]| p[0] < 30 && p[1] < 30 && p[2] < 40;

    // 1. Narrow BlockHollow on col 1 ('H'): 1px amber outline, transparent interior, green ink NOT inverted.
    screen.cursor = Cursor {
        col: 1,
        row: 0,
        visible: true,
        shape: CursorShape::BlockHollow,
        blink: false,
        wide_tail: false,
    };
    let px_hollow = render(&mut comp, &screen);
    for (edge, x, y) in [
        ("top", cw + cw / 2, 0),
        ("bottom", cw + cw / 2, ch - 1),
        ("left", cw, ch / 2),
        ("right", 2 * cw - 1, ch / 2),
    ] {
        let p = px_at(&px_hollow, x, y);
        assert!(
            is_amber(p),
            "BlockHollow {edge} border at ({x},{y}) must be amber: {p:?}"
        );
    }
    // Outside border stays dark (zero bleed into adjacent cols).
    assert!(is_dark_bg(px_at(&px_hollow, cw - 1, ch / 2)));
    assert!(is_dark_bg(px_at(&px_hollow, 2 * cw, ch / 2)));

    let (mut interior_amber, mut interior_green, mut interior_dark) = (0usize, 0usize, 0usize);
    for y in 1..(ch - 1) {
        for x in (cw + 1)..(2 * cw - 1) {
            let p = px_at(&px_hollow, x, y);
            if is_amber(p) {
                interior_amber += 1;
            }
            if is_green_ink(p) {
                interior_green += 1;
            }
            if is_dark_bg(p) {
                interior_dark += 1;
            }
        }
    }
    assert_eq!(
        interior_amber, 0,
        "BlockHollow interior must remain unfilled"
    );
    assert!(
        interior_green >= 20,
        "BlockHollow must NOT invert text ink (got {interior_green} green px)"
    );
    assert!(
        interior_dark >= 50,
        "BlockHollow interior background must remain dark (got {interior_dark} dark px)"
    );

    // 2. Moving BlockHollow updates ONLY the single cursor ShapeInstance in-place (0 rows rebuilt).
    screen.cursor.col = 8;
    screen.generation += 1;
    let _ = render(&mut comp, &screen);
    assert_eq!(comp.stats().terminal_rows_rebuilt, 0);
    assert_eq!(
        comp.last_terminal_fills_upload_bytes(),
        std::mem::size_of::<ShapeInstance>() as u64
    );

    // 3. Switching to solid Block on col 1 DOES fill interior with amber and inverts green ink.
    screen.cursor = Cursor {
        col: 1,
        row: 0,
        visible: true,
        shape: CursorShape::Block,
        blink: false,
        wide_tail: false,
    };
    screen.generation += 1;
    let px_solid = render(&mut comp, &screen);
    let (mut solid_amber, mut solid_green) = (0usize, 0usize);
    for y in 1..(ch - 1) {
        for x in (cw + 1)..(2 * cw - 1) {
            let p = px_at(&px_solid, x, y);
            if is_amber(p) {
                solid_amber += 1;
            }
            if is_green_ink(p) {
                solid_green += 1;
            }
        }
    }
    assert!(
        solid_amber >= 100 && solid_green == 0,
        "solid Block must fill interior ({solid_amber}) and invert text ink (green={solid_green})"
    );

    // 4. Wide-tail BlockHollow on col 5 (`wide_tail: true`): snaps left to col 4 across cols 4..6,
    //    leaves interior hollow (no divider at col 5 boundary), and keeps '漢' ink un-inverted.
    screen.cursor = Cursor {
        col: 5,
        row: 0,
        visible: true,
        shape: CursorShape::BlockHollow,
        blink: false,
        wide_tail: true,
    };
    screen.generation += 1;
    let px_wide_hollow = render(&mut comp, &screen);
    for (edge, x, y) in [
        ("left", 4 * cw, ch / 2),
        ("right", 6 * cw - 1, ch / 2),
        ("top-left-half", 4 * cw + cw / 2, 0),
        ("top-right-half", 5 * cw + cw / 2, 0),
        ("bottom-left-half", 4 * cw + cw / 2, ch - 1),
        ("bottom-right-half", 5 * cw + cw / 2, ch - 1),
    ] {
        let p = px_at(&px_wide_hollow, x, y);
        assert!(
            is_amber(p),
            "wide BlockHollow {edge} border at ({x},{y}) must be amber: {p:?}"
        );
    }
    let (mut wide_amber, mut wide_green) = (0usize, 0usize);
    for y in 1..(ch - 1) {
        for x in (4 * cw + 1)..(6 * cw - 1) {
            let p = px_at(&px_wide_hollow, x, y);
            if is_amber(p) {
                wide_amber += 1;
            }
            if is_green_ink(p) {
                wide_green += 1;
            }
        }
    }
    assert_eq!(
        wide_amber, 0,
        "wide BlockHollow interior must be continuous and hollow across cols 4..6"
    );
    assert!(
        wide_green >= 20,
        "wide BlockHollow must keep '漢' ink un-inverted (got {wide_green} green px)"
    );

    // 5. Direct `wide_tail: true` on row 1 (plain blank narrow cells at cols 6..8) still snaps left to col 6.
    screen.cursor = Cursor {
        col: 7,
        row: 1,
        visible: true,
        shape: CursorShape::BlockHollow,
        blink: false,
        wide_tail: true,
    };
    screen.generation += 1;
    let px_direct_tail = render(&mut comp, &screen);
    assert!(is_amber(px_at(&px_direct_tail, 6 * cw, ch + ch / 2)));
    assert!(is_amber(px_at(&px_direct_tail, 8 * cw - 1, ch + ch / 2)));
    assert!(is_dark_bg(px_at(&px_direct_tail, 7 * cw, ch + ch / 2)));
}

#[test]
fn gpu_unfocused_terminal_cursor_renders_hollow_outline_and_toggles_without_glyph_rebuild() {
    use term_cells::{Cursor, CursorShape};

    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

    let cell_size = (16.0f32, 28.0f32);
    let mut screen = Screen::new(10, 4);
    screen.default_bg = rgb(10, 14, 22);
    screen.default_fg = rgb(30, 255, 110);
    screen.cursor_color = rgb(255, 180, 40);
    let st_green = screen.push_resolved_style(screen.default_fg, 0, 0, 0);
    let st_blue_bg = screen.push_resolved_style(screen.default_fg, rgb(30, 80, 220), 0, 0);

    // Row 0 col 1: narrow bright-green glyph 'H'; cols 4..6: wide glyph '漢'.
    screen.row_mut(0)[1] = Cell {
        content: 'H' as u32,
        style: st_green,
        width: 1,
        ..Cell::BLANK
    };
    screen.row_mut(0)[4] = Cell {
        content: '漢' as u32,
        style: st_green,
        width: 2,
        ..Cell::BLANK
    };
    screen.row_mut(0)[5] = Cell {
        content: 0,
        style: st_green,
        width: 0,
        ..Cell::BLANK
    };
    screen.touch_row(0);

    // Row 2 col 3: blank cell with vivid blue background to prove interior keeps cell bg.
    screen.row_mut(2)[3] = Cell {
        content: 0,
        style: st_blue_bg,
        width: 1,
        ..Cell::BLANK
    };
    screen.touch_row(2);

    let bw = f32::from(screen.cols) * cell_size.0;
    let bh = f32::from(screen.rows) * cell_size.1;
    let (tw, th) = (bw as u32, bh as u32);
    let cw = cell_size.0 as u32;
    let ch = cell_size.1 as u32;
    let cam = StageCamera {
        target: Vec3::new(bw * 0.5, -bh * 0.5, 0.0),
        ..StageCamera::default()
    };

    let render =
        |comp: &mut StageCompositor, s: &Screen, cursor_visible: bool, cursor_focused: bool| {
            let win = WindowDraw {
                id: WindowId(512),
                transform: Transform3D::from_translation(Vec3::ZERO),
                bounds: Bounds3D::flat(bw, bh),
                clip: None,
                focused: cursor_focused,
                urgent: false,
                floating: false,
                kill_arm_progress: 0.0,
                opacity: 1.0,
                title_bar: None,
                content: WindowContent::Terminal {
                    screen: s,
                    cell_size,
                    cursor_visible,
                    cursor_focused,
                    selection: None,
                },
                overlays: &[],
                glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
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

    let px_at = |buf: &[u8], x: u32, y: u32| -> [u8; 3] {
        let i = ((y * tw + x) * 4) as usize;
        [buf[i], buf[i + 1], buf[i + 2]]
    };
    let is_amber = |p: [u8; 3]| p[0] > 200 && p[1] > 140 && p[2] < 80;
    let is_green_ink = |p: [u8; 3]| p[1] > p[0].saturating_add(80) && p[1] > 160;
    let is_dark_bg = |p: [u8; 3]| p[0] < 30 && p[1] < 30 && p[2] < 40;
    let is_blue_bg = |p: [u8; 3]| p[2] > 180 && p[0] < 60 && p[1] < 110;

    // 1. Focused Block cursor on blue-bg cell (row 2 col 3) fills center pixel with amber.
    screen.cursor = Cursor {
        col: 3,
        row: 2,
        visible: true,
        shape: CursorShape::Block,
        blink: false,
        wide_tail: false,
    };
    let px_focused_block = render(&mut comp, &screen, true, true);
    assert!(
        is_amber(px_at(&px_focused_block, 3 * cw + cw / 2, 2 * ch + ch / 2)),
        "focused Block cursor must fill interior center pixel with cursor_color"
    );

    // 2. Toggling `cursor_focused: true -> false` on blank cell (row 2 col 3) updates ONLY the
    //    single cursor ShapeInstance in-place with ZERO row/glyph-slot rebuilds, and reveals the
    //    cell's blue background inside a crisp amber outline.
    let px_unfocused_blue = render(&mut comp, &screen, true, false);
    assert_eq!(
        comp.stats().terminal_rows_rebuilt,
        0,
        "focus toggle on blank Block cell must rebuild 0 rows"
    );
    assert_eq!(
        comp.last_terminal_sync_stats().slot_bytes_uploaded,
        0,
        "focus toggle on blank Block cell must upload 0 glyph slot bytes"
    );
    assert_eq!(
        comp.last_terminal_fills_upload_bytes(),
        std::mem::size_of::<ShapeInstance>() as u64,
        "focus toggle must rewrite only the single cursor ShapeInstance in-place"
    );
    for (edge, x, y) in [
        ("top", 3 * cw + cw / 2, 2 * ch),
        ("bottom", 3 * cw + cw / 2, 3 * ch - 1),
        ("left", 3 * cw, 2 * ch + ch / 2),
        ("right", 4 * cw - 1, 2 * ch + ch / 2),
    ] {
        let p = px_at(&px_unfocused_blue, x, y);
        assert!(
            is_amber(p),
            "unfocused Block {edge} border at ({x},{y}) must match cursor_color: {p:?}"
        );
    }
    let center_blue = px_at(&px_unfocused_blue, 3 * cw + cw / 2, 2 * ch + ch / 2);
    assert!(
        is_blue_bg(center_blue),
        "unfocused Block center pixel must keep cell background: {center_blue:?}"
    );

    // 3. Unfocused Block, Bar, and Underline on col 1 ('H') all draw a crisp hollow outline and
    //    keep the interior dark background + un-inverted bright-green glyph ink.
    for shape in [CursorShape::Block, CursorShape::Bar, CursorShape::Underline] {
        screen.cursor = Cursor {
            col: 1,
            row: 0,
            visible: true,
            shape,
            blink: false,
            wide_tail: false,
        };
        screen.generation += 1;
        let px_unfocused = render(&mut comp, &screen, true, false);
        for (edge, x, y) in [
            ("top", cw + cw / 2, 0),
            ("bottom", cw + cw / 2, ch - 1),
            ("left", cw, ch / 2),
            ("right", 2 * cw - 1, ch / 2),
        ] {
            let p = px_at(&px_unfocused, x, y);
            assert!(
                is_amber(p),
                "unfocused {shape:?} {edge} border at ({x},{y}) must be amber: {p:?}"
            );
        }
        let (mut interior_amber, mut interior_green, mut interior_dark) = (0usize, 0usize, 0usize);
        for y in 1..(ch - 1) {
            for x in (cw + 1)..(2 * cw - 1) {
                let p = px_at(&px_unfocused, x, y);
                if is_amber(p) {
                    interior_amber += 1;
                }
                if is_green_ink(p) {
                    interior_green += 1;
                }
                if is_dark_bg(p) {
                    interior_dark += 1;
                }
            }
        }
        assert_eq!(
            interior_amber, 0,
            "unfocused {shape:?} interior must remain transparent"
        );
        assert!(
            interior_green >= 20,
            "unfocused {shape:?} must preserve un-inverted glyph ink (got {interior_green} px)"
        );
        assert!(
            interior_dark >= 50,
            "unfocused {shape:?} interior background must remain dark (got {interior_dark} px)"
        );
    }

    // 4. Switching `cursor_focused: true -> false` on a glyph cell with `Bar` cursor invalidates
    //    ONLY the cursor fill (in-place) with ZERO row or glyph-slot rebuilds.
    screen.cursor = Cursor {
        col: 1,
        row: 0,
        visible: true,
        shape: CursorShape::Bar,
        blink: false,
        wide_tail: false,
    };
    screen.generation += 1;
    let px_bar_focused = render(&mut comp, &screen, true, true);
    let px_bar_unfocused = render(&mut comp, &screen, true, false);
    assert_eq!(comp.stats().terminal_rows_rebuilt, 0);
    assert_eq!(comp.last_terminal_sync_stats().slot_bytes_uploaded, 0);
    assert_eq!(
        comp.last_terminal_fills_upload_bytes(),
        std::mem::size_of::<ShapeInstance>() as u64
    );
    assert!(
        is_dark_bg(px_at(&px_bar_focused, 2 * cw - 1, ch / 2)),
        "focused Bar cursor must not paint right edge"
    );
    assert!(
        is_amber(px_at(&px_bar_unfocused, 2 * cw - 1, ch / 2)),
        "unfocused Bar cursor must switch to full-cell hollow outline"
    );

    // 5. Unfocused wide-glyph cursor frames both columns (`4..6`) cleanly.
    screen.cursor = Cursor {
        col: 5,
        row: 0,
        visible: true,
        shape: CursorShape::Block,
        blink: false,
        wide_tail: true,
    };
    screen.generation += 1;
    let px_wide_unfocused = render(&mut comp, &screen, true, false);
    assert!(is_amber(px_at(&px_wide_unfocused, 4 * cw, ch / 2)));
    assert!(is_amber(px_at(&px_wide_unfocused, 6 * cw - 1, ch / 2)));
    let mut wide_green = 0usize;
    for y in 1..(ch - 1) {
        for x in (4 * cw + 1)..(6 * cw - 1) {
            let p = px_at(&px_wide_unfocused, x, y);
            assert!(
                !is_amber(p),
                "unfocused wide hollow interior must stay unfilled at ({x},{y})"
            );
            if is_green_ink(p) {
                wide_green += 1;
            }
        }
    }
    assert!(
        wide_green >= 20,
        "unfocused wide hollow cursor must preserve '漢' ink (got {wide_green} px)"
    );

    // 6. Hidden cursor (`cursor_visible: false`) with `cursor_focused: false` draws no border.
    let px_hidden = render(&mut comp, &screen, false, false);
    assert!(is_dark_bg(px_at(&px_hidden, 4 * cw, ch / 2)));
    assert!(is_dark_bg(px_at(&px_hidden, 6 * cw - 1, ch / 2)));
}
