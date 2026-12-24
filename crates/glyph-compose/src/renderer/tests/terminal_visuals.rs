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
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Terminal {
                screen: &screen,
                cell_size,
                cursor_visible: false,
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
    // Wide char at cols 2..4 (head col 2 width=2, tail col 3 width=0).
    screen.row_mut(0)[2] = Cell {
        content: '漢' as u32,
        fg: screen.default_fg,
        width: 2,
        ..Cell::BLANK
    };
    screen.row_mut(0)[3] = Cell {
        content: 0,
        fg: screen.default_fg,
        width: 0,
        ..Cell::BLANK
    };
    // Colored cell background at col 6 for translucent cursor blending check.
    screen.row_mut(0)[6] = Cell {
        content: 0,
        fg: screen.default_fg,
        bg: rgb(220, 30, 30),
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
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Terminal {
                screen: s,
                cell_size,
                cursor_visible: true,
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
    for cursor_col in [2u16, 3u16] {
        screen.cursor = Cursor {
            col: cursor_col,
            row: 0,
            visible: true,
            shape: CursorShape::Block,
            blink: false,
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
            "cursor at col {cursor_col} on wide cell must fill both col 2 ({c2:?}) and col 3 ({c3:?})"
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
        kill_arm_progress: 0.0,
        opacity: 1.0,
        title_bar: None,
        content: WindowContent::Terminal {
            screen: &screen,
            cell_size,
            cursor_visible: false,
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

    for r in 0..ROWS {
        let row = screen.row_mut(r);
        for (c, cell) in row.iter_mut().enumerate() {
            cell.content = b'A' as u32;
            cell.fg = rgb(230, 236, 245);
            if c < 14 {
                cell.bg = band_a;
            } else if (18..34).contains(&c) {
                cell.bg = band_b;
            }
            if r == 1 && (4..16).contains(&c) {
                cell.attrs |=
                    (attrs::UNDERLINE_SINGLE << attrs::UNDERLINE_SHIFT) | attrs::UNDERLINE_COLOR;
                cell.ul = ul_col;
            }
            if r == 2 && (6..22).contains(&c) {
                cell.attrs |= attrs::STRIKE;
            }
        }
        // Wide CJK inside selection on row 3.
        if r == 3 {
            row[8] = Cell {
                content: '漢' as u32,
                width: 2,
                fg: rgb(230, 236, 245),
                bg: band_a,
                ..Cell::BLANK
            };
            row[9] = Cell {
                content: 0,
                width: 0,
                bg: 0,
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
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Terminal {
                screen: s,
                cell_size,
                cursor_visible: true,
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
    screen.row_mut(0)[15].bg = rgb(40, 210, 90);
    screen.touch_row(0);
    let px3 = render(&mut comp, &screen);
    assert!(
        comp.last_terminal_fills_upload_bytes() > 0,
        "background change must re-upload fills_buf"
    );
    let p_green = px_at(&px3, 155, 1);
    assert!(p_green[1] > 180 && p_green[0] < 80, "green bg: {p_green:?}");
}
