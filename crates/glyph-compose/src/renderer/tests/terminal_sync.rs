//! Incremental terminal `row_gen` / subrange uploads, screen swaps, origin shifts,
//! cursor blink sync, and wall-clock idle terminal cache eviction.

use super::*;

#[test]
fn gpu_terminal_instances_upload_only_when_the_screen_changes() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    let mut screen = terminal_screen();
    let render = |comp: &mut StageCompositor, screen: &Screen| {
        let windows = [WindowDraw {
            id: WindowId(9),
            transform: Transform3D::from_translation(Vec3::new(20.0, -20.0, 0.0)),
            bounds: TERM_BOUNDS,
            clip: None,
            focused: false,
            urgent: false,
            floating: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Terminal {
                screen,
                cell_size: CELL,
                cursor_visible: true,
                cursor_focused: true,
                selection: None,
            },
            overlays: &[],
            glyph_mode: None,
        }];
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: ortho_camera(),
            clear_color: CLEAR,
            windows: &windows,
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: None,
        };
        let _ = comp.render_to_rgba(&gpu, 64, 64, &frame);
        comp.stats()
    };
    assert_eq!(render(&mut comp, &screen).terminal_uploads, 1);
    assert_eq!(render(&mut comp, &screen).terminal_uploads, 0);
    screen.row_mut(1)[0].content = 'Z' as u32;
    screen.generation += 1;
    let s = render(&mut comp, &screen);
    assert_eq!(s.terminal_uploads, 1);
    assert!(
        s.glyph_texels_uploaded > 0,
        "the new glyph went up to the atlas: {s:?}"
    );
    comp.forget_window(WindowId(9));
    assert_eq!(render(&mut comp, &screen).terminal_uploads, 1);
}

#[test]
fn gpu_stage2_incremental_row_gen_rebuilds_only_dirty_rows() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    comp.set_glyph_mode(GlyphRenderMode::CachedAtlas);

    let mut screen = Screen::new(16, 12);
    screen.default_bg = term_cells::rgb(10, 12, 16);
    screen.default_fg = term_cells::rgb(235, 235, 235);
    let st_default = screen.push_resolved_style(screen.default_fg, 0, 0, 0);
    for r in 0..12u16 {
        for (c, ch) in format!("row-{r:02} ok").chars().enumerate() {
            screen.row_mut(r)[c].content = ch as u32;
            screen.row_mut(r)[c].style = st_default;
        }
        screen.touch_row(r);
    }
    screen.cursor = term_cells::Cursor {
        col: 1,
        row: 2,
        visible: true,
        shape: term_cells::CursorShape::Block,
        blink: false,
        wide_tail: false,
    };

    let cell_size = (10.0f32, 20.0f32);
    let bw = f32::from(screen.cols) * cell_size.0;
    let bh = f32::from(screen.rows) * cell_size.1;
    let cam = StageCamera {
        target: Vec3::new(bw * 0.5, -bh * 0.5, 0.0),
        ..StageCamera::default()
    };
    let render = |comp: &mut StageCompositor, s: &Screen, cursor_visible: bool| {
        let win = WindowDraw {
            id: WindowId(91),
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
                screen: s,
                cell_size,
                cursor_visible,
                cursor_focused: true,
                selection: None,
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

    let (px1, s1) = render(&mut comp, &screen, true);
    assert_eq!(s1.terminal_uploads, 1);
    assert_eq!(s1.terminal_rows_rebuilt, 12);

    let (px2, s2) = render(&mut comp, &screen, true);
    assert_eq!(s2.terminal_uploads, 0);
    assert_eq!(s2.terminal_rows_rebuilt, 0);
    assert_eq!(px1, px2);

    // Touch only row 4 -> only 1 row rebuilt, and rendered pixels update on row 4.
    let st_red_bg =
        screen.push_resolved_style(screen.default_fg, term_cells::rgb(220, 40, 40), 0, 0);
    screen.row_mut(4)[0].content = 'X' as u32;
    screen.row_mut(4)[0].style = st_red_bg;
    screen.touch_row(4);
    let (px3, s3) = render(&mut comp, &screen, true);
    assert_eq!(s3.terminal_uploads, 1);
    assert_eq!(s3.terminal_rows_rebuilt, 1, "only touched row 4: {s3:?}");
    let tw = bw as usize;
    let r4_idx = ((4 * 20 + 2) * tw + 2) * 4;
    assert!(
        px3[r4_idx] > 180 && px3[r4_idx + 1] < 80,
        "row 4 red bg must appear: {:?}",
        &px3[r4_idx..r4_idx + 4]
    );

    // Move block cursor from row 2 -> row 7 without touching cells -> only 2 rows rebuilt.
    screen.cursor.row = 7;
    screen.cursor.col = 3;
    screen.generation += 1;
    let (_px4, s4) = render(&mut comp, &screen, true);
    assert_eq!(s4.terminal_uploads, 1);
    assert_eq!(
        s4.terminal_rows_rebuilt, 2,
        "block cursor move rebuilds only old + new cursor rows: {s4:?}"
    );

    // Bar cursor toggle rebuilds 0 rows (only header cursor fill changes).
    screen.cursor.shape = term_cells::CursorShape::Bar;
    screen.generation += 1;
    let _ = render(&mut comp, &screen, true);
    let (_px5, s5) = render(&mut comp, &screen, false);
    assert_eq!(s5.terminal_uploads, 1);
    assert_eq!(
        s5.terminal_rows_rebuilt, 0,
        "bar cursor visibility toggle rebuilds 0 rows: {s5:?}"
    );
}

#[test]
fn gpu_screen_swap_same_window_and_size_with_colliding_row_gen_rebuilds_all_rows() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    assert_eq!(comp.glyph_mode(), GlyphRenderMode::AnalyticSlug);

    let make_screen = |prefix: &str, bg: u32, fg: u32, touch_rows: std::ops::Range<u16>| {
        let mut s = Screen::new(16, 8);
        s.default_bg = term_cells::rgb(10, 12, 16);
        s.default_fg = fg;
        let st = s.push_resolved_style(fg, bg, 0, 0);
        for r in 0..8u16 {
            for (c, ch) in format!("{prefix}-{r:02} item").chars().enumerate() {
                s.row_mut(r)[c].content = ch as u32;
                s.row_mut(r)[c].style = st;
            }
        }
        for r in touch_rows {
            s.touch_row(r);
        }
        s
    };

    // Screen A: red-backed rows touched across gens 2..=9, cursor at (0, 0).
    let mut screen_a = make_screen(
        "OLD",
        term_cells::rgb(180, 30, 30),
        term_cells::rgb(245, 220, 220),
        0..8,
    );
    screen_a.cursor = term_cells::Cursor {
        col: 0,
        row: 0,
        visible: true,
        shape: term_cells::CursorShape::Block,
        blink: false,
        wide_tail: false,
    };

    // Screen B: brand-new Screen at IDENTICAL (16, 8) with colliding row_gen[0..4] (gens 2..=5),
    // untouched rows 4..8 at gen 1 (so `.all()` in unnamed_change is false), and moved cursor
    // (so `shown.header != want.header`). Without `Layout::screen_id`, rows 0..4 would collide
    // and retain stale Screen A GPU slots!
    let mut screen_b = make_screen(
        "NEW",
        term_cells::rgb(24, 150, 56),
        term_cells::rgb(230, 250, 235),
        0..4,
    );
    screen_b.cursor = term_cells::Cursor {
        col: 4,
        row: 7,
        visible: true,
        shape: term_cells::CursorShape::Block,
        blink: false,
        wide_tail: false,
    };
    assert_eq!(screen_a.row_gen[0..4], screen_b.row_gen[0..4]);
    assert_ne!(screen_a.screen_id, screen_b.screen_id);

    let cell_size = (10.0f32, 20.0f32);
    let bw = f32::from(screen_a.cols) * cell_size.0;
    let bh = f32::from(screen_a.rows) * cell_size.1;
    let cam = StageCamera {
        target: Vec3::new(bw * 0.5, -bh * 0.5, 0.0),
        ..StageCamera::default()
    };
    let render_win = |c: &mut StageCompositor, win_id: WindowId, s: &Screen| {
        let win = WindowDraw {
            id: win_id,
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
                screen: s,
                cell_size,
                cursor_visible: true,
                cursor_focused: true,
                selection: None,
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
        let px = c.render_to_rgba(&gpu, bw as u32, bh as u32, &frame);
        (px, c.stats())
    };

    let (_px_a, s_a) = render_win(&mut comp, WindowId(92), &screen_a);
    assert_eq!(s_a.terminal_rows_rebuilt, 8);

    // Swap to fresh Screen B on the SAME WindowId(92): must rebuild ALL 8 rows and match a
    // clean WindowId(93) rendering Screen B byte-for-byte (zero stale Screen A rows or slots).
    let (px_b_swapped, s_b) = render_win(&mut comp, WindowId(92), &screen_b);
    assert_eq!(
        s_b.terminal_rows_rebuilt, 8,
        "fresh Screen on same WindowId must force full rebuild despite colliding row_gen: {s_b:?}"
    );
    let (px_b_ref, _) = render_win(&mut comp, WindowId(93), &screen_b);
    assert_eq!(
        px_b_swapped, px_b_ref,
        "swapped Screen B pixels must match a fresh render byte-for-byte with zero stale rows"
    );

    // Verify DerivedField slots (both host and GPU) match the clean reference verbatim.
    let swapped_slots = comp.terminals[&WindowId(92)].field.host_slots().blocks()[0].clone();
    let ref_slots = comp.terminals[&WindowId(93)].field.host_slots().blocks()[0].clone();
    assert_eq!(
        &swapped_slots[..],
        &ref_slots[..],
        "DerivedField slots must match reference with zero stale Screen A glyphs"
    );

    // Cloning Screen B preserves screen_id -> incremental 1-row update rebuilds only 1 row.
    let mut screen_b_clone = screen_b.clone();
    screen_b_clone.row_mut(2)[0].content = 'Z' as u32;
    screen_b_clone.touch_row(2);
    let (_px_inc, s_inc) = render_win(&mut comp, WindowId(92), &screen_b_clone);
    assert_eq!(
        s_inc.terminal_rows_rebuilt, 1,
        "Clone must preserve screen_id so incremental row caching stays intact: {s_inc:?}"
    );

    // Explicit `reset_id()` forces a full rebuild even when cells/row_gen are unchanged.
    screen_b_clone.reset_id();
    let (_px_reset, s_reset) = render_win(&mut comp, WindowId(92), &screen_b_clone);
    assert_eq!(
        s_reset.terminal_rows_rebuilt, 8,
        "reset_id() must force a full row rebuild: {s_reset:?}"
    );
}

#[test]
fn gpu_dirty_row_subrange_upload_and_titlebar_origin_shift_zero_slot_bytes() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

    const COLS: u16 = 120;
    const ROWS: u16 = 40;
    let cell_size = (8.0f32, 16.0f32);
    let mut screen = Screen::new(COLS, ROWS);
    screen.default_bg = rgb(12, 16, 22);
    screen.default_fg = rgb(235, 240, 248);
    let st_fg = screen.push_resolved_style(screen.default_fg, 0, 0, 0);
    for r in 0..ROWS {
        for (c, ch) in format!("line-{r:02}: unified DerivedField sub-range sync")
            .chars()
            .enumerate()
        {
            screen.row_mut(r)[c].content = ch as u32;
            screen.row_mut(r)[c].style = st_fg;
        }
        screen.touch_row(r);
    }
    screen.cursor.visible = false;

    let bw = f32::from(COLS) * cell_size.0;
    let bh = f32::from(ROWS) * cell_size.1;
    let title = title_bar();
    let total_h = bh + title.size.1;
    let cam = StageCamera {
        target: Vec3::new(bw * 0.5, -total_h * 0.5, 0.0),
        ..StageCamera::default()
    };

    let render = |comp: &mut StageCompositor, s: &Screen, with_title: bool| {
        let win = WindowDraw {
            id: WindowId(301),
            transform: Transform3D::from_translation(Vec3::ZERO),
            bounds: Bounds3D::flat(bw, if with_title { total_h } else { bh }),
            clip: None,
            focused: false,
            urgent: false,
            floating: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: with_title.then_some(&title),
            content: WindowContent::Terminal {
                screen: s,
                cell_size,
                cursor_visible: false,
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
        let px = comp.render_to_rgba(&gpu, bw as u32, total_h as u32, &frame);
        (px, comp.stats(), comp.last_terminal_sync_stats())
    };

    // 1. Initial upload: all 40 rows (120 * 40 * 20 = 96,000 B).
    let (_px0, s0, sync0) = render(&mut comp, &screen, false);
    assert_eq!(s0.terminal_uploads, 1);
    assert_eq!(s0.terminal_rows_rebuilt, u32::from(ROWS));
    assert_eq!(
        sync0.slot_bytes_uploaded,
        u64::from(COLS) * u64::from(ROWS) * 20
    );

    // 2. Unchanged frame: 0 slot bytes, 0 item bytes.
    let (_px1, s1, sync1) = render(&mut comp, &screen, false);
    assert_eq!(s1.terminal_uploads, 0);
    assert_eq!(sync1.slot_bytes_uploaded, 0);
    assert_eq!(sync1.item_bytes_uploaded, 0);

    // 3. Touch ONLY row 17: sub-range sync must upload EXACTLY `cols * 20` = 2,400 B (NOT 96 KiB).
    let st_orange = screen.push_resolved_style(rgb(255, 80, 40), 0, 0, 0);
    for c in 0..8 {
        screen.row_mut(17)[c].content = 'W' as u32;
        screen.row_mut(17)[c].style = st_orange;
    }
    screen.touch_row(17);
    let (px2, s2, sync2) = render(&mut comp, &screen, false);
    assert_eq!(s2.terminal_uploads, 1);
    assert_eq!(s2.terminal_rows_rebuilt, 1);
    assert_eq!(
        sync2.slot_bytes_uploaded,
        u64::from(COLS) * 20,
        "1 dirty 120-col row must upload exact 2,400 B sub-range: {sync2:?}"
    );
    let tw = bw as usize;
    let mut orange_r17 = 0usize;
    for y in (17 * 16)..(18 * 16) {
        for x in 0..(8 * 8) {
            let i = (y * tw + x) * 4;
            if px2[i] > 170 && px2[i + 2] < 80 {
                orange_r17 += 1;
            }
        }
    }
    assert!(
        orange_r17 > 40,
        "dirty row 17 update must render: {orange_r17}"
    );

    // 4. Titlebar toggle shifts `content.y` by +22 px: uploads ONLY the 80 B ItemParamsGpu,
    //    ZERO DerivedSlot bytes!
    let (px_titled, s3, sync3) = render(&mut comp, &screen, true);
    assert_eq!(s3.terminal_uploads, 0);
    assert_eq!(s3.terminal_rows_rebuilt, 0);
    assert_eq!(
        sync3.slot_bytes_uploaded, 0,
        "content.xy shift must upload 0 slot bytes: {sync3:?}"
    );
    assert_eq!(
        sync3.item_bytes_uploaded, 80,
        "content.xy shift must upload only 80 B ItemParamsGpu: {sync3:?}"
    );
    // Verify row 17's orange text actually shifted down by `title.size.1` (22 px).
    let y_off = title.size.1 as usize;
    let mut shifted_orange = 0usize;
    for y in (y_off + 17 * 16)..(y_off + 18 * 16) {
        for x in 0..(8 * 8) {
            let i = (y * tw + x) * 4;
            if px_titled[i] > 170 && px_titled[i + 2] < 80 {
                shifted_orange += 1;
            }
        }
    }
    assert!(
        shifted_orange > 40,
        "shifted terminal ink must appear at +title_h: {shifted_orange}"
    );
}

#[test]
fn gpu_cached_atlas_subrange_dirty_row_upload_cursor_blink_and_screen_id() {
    use term_cells::{Cursor, CursorShape};

    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

    const COLS: u16 = 120;
    const ROWS: u16 = 36;
    const ROW_BYTES: u64 = (COLS as u64) * 32;
    const FULL_BYTES: u64 = (COLS as u64) * (ROWS as u64) * 32;
    let cell_size = (8.0f32, 16.0f32);
    let bw = f32::from(COLS) * cell_size.0;
    let bh = f32::from(ROWS) * cell_size.1;
    let (tw, th) = (bw as u32, bh as u32);
    let cam = StageCamera {
        target: Vec3::new(bw * 0.5, -bh * 0.5, 0.0),
        ..StageCamera::default()
    };

    let make_screen = |screen_id: u64, tag: &str| {
        let mut s = Screen::new(COLS, ROWS);
        s.screen_id = screen_id;
        s.default_bg = rgb(10, 14, 22);
        s.default_fg = rgb(230, 236, 245);
        let st_fg = s.push_resolved_style(s.default_fg, 0, 0, 0);
        for r in 0..ROWS {
            let line = format!("{tag} row-{r:02}: cached atlas sub-range sync test 0123456789");
            for (c, ch) in line.chars().enumerate() {
                s.row_mut(r)[c] = Cell {
                    content: ch as u32,
                    style: st_fg,
                    ..Cell::BLANK
                };
            }
            s.touch_row(r);
        }
        s.cursor = Cursor {
            col: 2,
            row: 5,
            visible: true,
            shape: CursorShape::Block,
            blink: false,
            wide_tail: false,
        };
        s
    };

    let win_id = WindowId(502);
    let render = |comp: &mut StageCompositor, s: &Screen, cursor_vis: bool| {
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
                cursor_visible: cursor_vis,
                cursor_focused: true,
                selection: None,
            },
            overlays: &[],
            glyph_mode: Some(GlyphRenderMode::CachedAtlas),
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

    let mut screen = make_screen(100, "S1");
    // 1. Cold full upload.
    let _px_cold = render(&mut comp, &screen, true);
    assert_eq!(comp.last_terminal_cached_upload_bytes(), FULL_BYTES);

    // 2. Idle steady-state frame: 0 B uploaded everywhere.
    let _px_idle = render(&mut comp, &screen, true);
    assert_eq!(comp.last_frame_upload_bytes(), 0);
    assert_eq!(comp.last_terminal_cached_upload_bytes(), 0);
    assert_eq!(comp.last_terminal_fills_upload_bytes(), 0);

    // 3. 1-dirty-row ASCII edit: exact 1-row sub-range upload (3,840 B <= 4.5 KiB) & 0 fills upload!
    for (c, ch) in "UPDATED ROW 10 SUBRANGE SYNC!".chars().enumerate() {
        screen.row_mut(10)[c].content = ch as u32;
    }
    screen.touch_row(10);
    let px_edited = render(&mut comp, &screen, true);
    assert_eq!(comp.stats().terminal_rows_rebuilt, 1);
    assert_eq!(
        comp.last_terminal_cached_upload_bytes(),
        ROW_BYTES,
        "1-dirty-row CachedAtlas sync must upload exact 1 row ({ROW_BYTES} B <= 4.5 KiB)"
    );
    assert!(comp.last_terminal_cached_upload_bytes() <= 4_500);
    assert_eq!(comp.last_terminal_fills_upload_bytes(), 0);
    assert_eq!(comp.last_terminal_sync_stats().slot_bytes_uploaded, 0);

    let mut fresh = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    let px_edited_ref = render(&mut fresh, &screen, true);
    assert_eq!(
        differing_pixels(&px_edited, &px_edited_ref),
        0,
        "sub-range CachedAtlas update must match fresh full upload bit-for-bit"
    );

    // 4. Erasing row 10 to blank uploads 1 row of zeroed slots and leaves no stale glyphs behind.
    for cell in screen.row_mut(10) {
        *cell = Cell::BLANK;
    }
    screen.touch_row(10);
    let px_erased = render(&mut comp, &screen, true);
    assert_eq!(comp.last_terminal_cached_upload_bytes(), ROW_BYTES);
    let mut fresh_erased = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    let px_erased_ref = render(&mut fresh_erased, &screen, true);
    assert_eq!(
        differing_pixels(&px_erased, &px_erased_ref),
        0,
        "erased row must clear stale cached glyphs bit-for-bit"
    );

    // 5. Bar cursor blink uploads 0 B to cached_buf.
    screen.cursor.shape = CursorShape::Bar;
    let _ = render(&mut comp, &screen, true);
    let _ = render(&mut comp, &screen, false);
    assert_eq!(
        comp.last_terminal_cached_upload_bytes(),
        0,
        "bar cursor blink must not touch cached_buf"
    );

    // 6. Block cursor blink on a blank cell (row 10, col 5) uploads 0 B to cached_buf.
    screen.cursor = Cursor {
        col: 5,
        row: 10,
        visible: true,
        shape: CursorShape::Block,
        blink: false,
        wide_tail: false,
    };
    let _ = render(&mut comp, &screen, true);
    let _ = render(&mut comp, &screen, false);
    assert_eq!(
        comp.last_terminal_cached_upload_bytes(),
        0,
        "block cursor blink on blank cell must upload 0 B to cached_buf"
    );

    // 7. Block cursor blink on a text cell (row 5, col 3 = 'r') uploads at most 1 row (3,840 B <= 4.5 KiB).
    screen.cursor = Cursor {
        col: 3,
        row: 5,
        visible: true,
        shape: CursorShape::Block,
        blink: false,
        wide_tail: false,
    };
    let _ = render(&mut comp, &screen, true);
    let _ = render(&mut comp, &screen, false);
    assert_eq!(comp.last_terminal_cached_upload_bytes(), ROW_BYTES);

    // 8. Swapping `screen_id` (`24187f73`) on the same WindowId invalidates and re-uploads full grid.
    let screen2 = make_screen(200, "S2");
    let px_swapped = render(&mut comp, &screen2, true);
    assert_eq!(comp.last_terminal_cached_upload_bytes(), FULL_BYTES);
    let mut fresh2 = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    let px_swapped_ref = render(&mut fresh2, &screen2, true);
    assert_eq!(
        differing_pixels(&px_swapped, &px_swapped_ref),
        0,
        "screen_id swap must invalidate full cached grid cleanly"
    );
}

/// At 240 Hz (1,200 frames over 5 s), an idle `TermCache` is NOT evicted until
/// `>= TERMINAL_CACHE_IDLE_EVICT` (10 s) wall-clock elapses, stays alive if touched within 10 s,
/// IS evicted once `>= 10 s` elapses without drawing it, works identically on `render_batch`,
/// and is never evicted by `preserve_state` (`CaptureOutput`) renders.
#[test]
fn gpu_terminal_cache_evicts_by_wall_clock_not_frame_count() {
    const TW: u32 = 128;
    const TH: u32 = 96;
    const FRAME_240HZ: Duration = Duration::from_nanos(4_166_667);

    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    let color = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("term-cache-evict-target"),
        size: wgpu::Extent3d {
            width: TW,
            height: TH,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: OFFSCREEN_FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let color_view = color.create_view(&Default::default());
    let depth_view = glyph_gpu::create_depth(&gpu.device, STAGE_DEPTH_FORMAT, TW, TH);
    let make_target = || StageTarget {
        color_view: &color_view,
        depth_view: &depth_view,
        color_format: OFFSCREEN_FORMAT,
        width: TW,
        height: TH,
        scale_factor: 1.0,
    };

    let sc = scene();
    let screen = terminal_screen();
    let make_win = |id: WindowId| WindowDraw {
        id,
        transform: sc.term,
        bounds: TERM_BOUNDS,
        clip: Some(ClipBox::from_slab(sc.term, TERM_BOUNDS)),
        focused: false,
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
        glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
    };
    fn make_frame<'a>(windows: &'a [WindowDraw<'a>]) -> ComposeFrame<'a> {
        ComposeFrame {
            output_id: OutputId(1),
            camera: ortho_camera(),
            clear_color: CLEAR,
            windows,
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
        }
    }

    let win_idle = WindowId(720);
    let win_active = WindowId(721);
    let both = [make_win(win_idle), make_win(win_active)];
    let active_only = [make_win(win_active)];

    let t0 = Instant::now();
    let mut now = t0;
    comp.render_at(&gpu, make_target(), &make_frame(&both), now);
    assert!(comp.terminals.contains_key(&win_idle));
    assert!(comp.terminals.contains_key(&win_active));
    assert_eq!(comp.terminals[&win_idle].last_used_at, t0);

    // 1,200 frames at 240 Hz (~5.0 s, 2× old 600-render limit) without `win_idle`: MUST stay!
    let render_idx_before = comp.telemetry.render_index;
    for _ in 0..1_200 {
        now += FRAME_240HZ;
        comp.render_at(&gpu, make_target(), &make_frame(&active_only), now);
    }
    assert_eq!(
        comp.telemetry.render_index - render_idx_before,
        1_200,
        "render_index must remain intact for scene diagnostics"
    );
    assert!(
        now.saturating_duration_since(t0) < TERMINAL_CACHE_IDLE_EVICT,
        "test setup must remain under TERMINAL_CACHE_IDLE_EVICT after 1,200 @ 240 Hz frames"
    );
    assert!(
        comp.terminals.contains_key(&win_idle),
        "idle TermCache must NOT be evicted after 1,200 renders in ~5 s (< 10 s)"
    );
    assert!(comp.terminals.contains_key(&win_active));

    // 1 ms before 10 s: still alive.
    now = t0 + TERMINAL_CACHE_IDLE_EVICT - Duration::from_millis(1);
    comp.render_at(&gpu, make_target(), &make_frame(&active_only), now);
    assert!(
        comp.terminals.contains_key(&win_idle),
        "idle TermCache must stay alive 1 ms before TERMINAL_CACHE_IDLE_EVICT"
    );

    // Touch `win_idle` within 10 s: resets its idle timer so it stays alive past `t0 + 10 s`.
    let touched_at = now;
    comp.render_at(&gpu, make_target(), &make_frame(&both), touched_at);
    assert_eq!(comp.terminals[&win_idle].last_used_at, touched_at);

    now = touched_at + TERMINAL_CACHE_IDLE_EVICT - Duration::from_millis(1);
    assert!(now > t0 + TERMINAL_CACHE_IDLE_EVICT);
    comp.render_at(&gpu, make_target(), &make_frame(&active_only), now);
    assert!(
        comp.terminals.contains_key(&win_idle),
        "TermCache touched within 10 s must stay alive past the original t0 + 10 s deadline"
    );

    // Exact 10 s after `touched_at` without drawing `win_idle`: MUST be evicted!
    now = touched_at + TERMINAL_CACHE_IDLE_EVICT;
    comp.render_at(&gpu, make_target(), &make_frame(&active_only), now);
    assert!(
        !comp.terminals.contains_key(&win_idle),
        "idle TermCache must be evicted once TERMINAL_CACHE_IDLE_EVICT (10 s) elapses"
    );
    assert!(
        comp.terminals.contains_key(&win_active),
        "active TermCache must remain cached"
    );

    // Same wall-clock eviction rule on `render_batch_at` (> 600 batch renders in < 10 s stay;
    // >= 10 s evicts).
    let win_batch = WindowId(722);
    let batch_with = [make_win(win_batch), make_win(win_active)];
    let batch_t0 = now;
    comp.render_batch_at(
        &gpu,
        &[StageBatchPass::new(make_target(), make_frame(&batch_with))],
        batch_t0,
    );
    assert!(comp.terminals.contains_key(&win_batch));

    for _ in 0..700 {
        now += FRAME_240HZ;
        comp.render_batch_at(
            &gpu,
            &[StageBatchPass::new(make_target(), make_frame(&active_only))],
            now,
        );
    }
    assert!(now.saturating_duration_since(batch_t0) < TERMINAL_CACHE_IDLE_EVICT);
    assert!(
        comp.terminals.contains_key(&win_batch),
        "render_batch must NOT evict idle TermCache after 700 renders in < 10 s"
    );
    now = batch_t0 + TERMINAL_CACHE_IDLE_EVICT;
    comp.render_batch_at(
        &gpu,
        &[StageBatchPass::new(make_target(), make_frame(&active_only))],
        now,
    );
    assert!(
        !comp.terminals.contains_key(&win_batch),
        "render_batch must evict idle TermCache once TERMINAL_CACHE_IDLE_EVICT elapses"
    );

    // `preserve_state == true` (CaptureOutput) must NOT evict idle terminal caches even past 10 s.
    let win_cap = WindowId(723);
    let cap_with = [make_win(win_cap), make_win(win_active)];
    comp.render_at(&gpu, make_target(), &make_frame(&cap_with), now);
    assert!(comp.terminals.contains_key(&win_cap));
    comp.render_inner(
        &gpu,
        make_target(),
        &make_frame(&active_only),
        true,
        false,
        now + TERMINAL_CACHE_IDLE_EVICT + Duration::from_secs(10),
    );
    assert!(
        comp.terminals.contains_key(&win_cap),
        "preserve_state (CaptureOutput) render must not evict onscreen idle terminal caches"
    );
}
