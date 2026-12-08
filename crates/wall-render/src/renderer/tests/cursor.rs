//! Cursor tests: blink phases and the block cursor.

use super::*;
use std::time::{Duration, Instant};

use term_cells::CursorShape;

use crate::renderer::cursor::CursorBlinkState;

#[test]
fn cursor_blink_state_phases_reset_and_idle() {
    let mut screen = Screen::new(10, 4);
    screen.cursor = term_cells::Cursor {
        col: 2,
        row: 1,
        visible: true,
        shape: CursorShape::Block,
        blink: false,
    };
    fn make(id: u64, s: &Screen, focused: bool) -> TerminalDraw<'_> {
        TerminalDraw {
            id,
            screen: s,
            position: Vec2::ZERO,
            z: 0.0,
            scale: 1.0,
            focused,
            panel_opacity: None,
            border_color: None,
            selection: None,
            hover_link: None,
            square_top: false,
            frame_size: None,
            frame_pad_scale: None,
        }
    }

    let mut blink = CursorBlinkState::default();
    let t0 = Instant::now();

    // Non-blinking focused cursor needs no timer and stays visible.
    assert_eq!(blink.update(&[make(1, &screen, true)], 530, t0), None);
    assert!(blink.visible);

    // Unfocused blinking cursor stays hollow and never schedules a timer.
    screen.cursor.blink = true;
    assert_eq!(blink.update(&[make(1, &screen, false)], 530, t0), None);
    assert!(blink.visible);

    // Disabled blink (half_period_ms = 0) never schedules a timer.
    assert_eq!(blink.update(&[make(1, &screen, true)], 0, t0), None);
    assert!(blink.visible);

    // Focused blinking cursor alternates ON / OFF every 530 ms.
    let d0 = blink.update(&[make(1, &screen, true)], 530, t0);
    assert_eq!(d0, Some(t0 + Duration::from_millis(530)));
    assert!(blink.visible);

    let d1 = blink.update(
        &[make(1, &screen, true)],
        530,
        t0 + Duration::from_millis(529),
    );
    assert_eq!(d1, Some(t0 + Duration::from_millis(530)));
    assert!(blink.visible);

    let d2 = blink.update(
        &[make(1, &screen, true)],
        530,
        t0 + Duration::from_millis(530),
    );
    assert_eq!(d2, Some(t0 + Duration::from_millis(1060)));
    assert!(!blink.visible);

    let d3 = blink.update(
        &[make(1, &screen, true)],
        530,
        t0 + Duration::from_millis(1060),
    );
    assert_eq!(d3, Some(t0 + Duration::from_millis(1590)));
    assert!(blink.visible);

    // Moving the cursor during an OFF phase resets it immediately solid-on.
    let t_off = t0 + Duration::from_millis(600);
    let _ = blink.update(&[make(1, &screen, true)], 530, t_off);
    assert!(!blink.visible);
    screen.cursor.col = 3;
    let d_moved = blink.update(&[make(1, &screen, true)], 530, t_off);
    assert!(blink.visible);
    assert_eq!(d_moved, Some(t_off + Duration::from_millis(530)));

    // Hiding the cursor stops timers immediately.
    screen.cursor.visible = false;
    assert_eq!(blink.update(&[make(1, &screen, true)], 530, t_off), None);
    assert!(blink.visible);
}

/// Verifies solid focused block cursor fills opaque, draws glyph text over it in
/// the cell's background colour, honours `Screen::cursor_color` (alpha 0 fallback),
/// leaves bar/underline/hollow glyphs untouched, and suppresses cursor on blink-off.
#[test]
fn gpu_block_cursor_solid_text_inversion_color_and_blink() {
    let ctx = glyph_gpu::gpu::test_device::context();
    let style = WallStyle {
        cursor_color: [0.431, 0.906, 0.627, 1.0], // #6ee7a0 -> ~(110, 231, 160)
        cursor_blink_ms: 500,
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
    let w = 96u32;
    let h = 144u32;
    let cam = WallCamera::new(Vec2::new(m.cell_width * 0.5, -m.cell_height * 0.5), 96.0);

    let mut screen = Screen::new(4, 2);
    screen.default_bg = rgb(0x0d, 0x10, 0x17);
    screen.row_mut(0)[0] = term_cells::Cell {
        content: 'M' as u32,
        fg: rgb(0xe0, 0x20, 0xe0),
        bg: 0,
        ul: 0,
        attrs: 0,
        width: 1,
        _pad: 0,
    };
    screen.touch_row(0);
    screen.cursor = term_cells::Cursor {
        col: 0,
        row: 0,
        visible: true,
        shape: CursorShape::Block,
        blink: false,
    };

    fn make(s: &Screen, focused: bool) -> TerminalDraw<'_> {
        TerminalDraw {
            id: 1,
            screen: s,
            position: Vec2::ZERO,
            z: 1.0,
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

    let tl = cam.world_to_screen(Vec2::ZERO, (w, h));
    let br = cam.world_to_screen(Vec2::new(m.cell_width, -m.cell_height), (w, h));
    let x0 = (tl.x.ceil() as u32 + 2).min(w - 1);
    let x1 = (br.x.floor() as u32).saturating_sub(2).min(w);
    let y0 = (tl.y.ceil() as u32 + 2).min(h - 1);
    let y1 = (br.y.floor() as u32).saturating_sub(2).min(h);
    let count_matching = |px: &[u8], pred: fn([u8; 3]) -> bool| -> usize {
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

    // 1. Focused Block on default bg: solid green cursor fill + dark #0d1017 'M' ink, zero magenta.
    let px_solid = render_rgba_bytes(
        &ctx,
        &mut renderer,
        &cam,
        &WallFrame {
            terminals: &[make(&screen, true)],
            ..Default::default()
        },
        w,
        h,
    );
    let solid_green = count_matching(&px_solid, |c| {
        c[0].abs_diff(110) <= 3 && c[1].abs_diff(231) <= 3 && c[2].abs_diff(160) <= 3
    });
    let dark_ink = count_matching(&px_solid, |c| {
        c[0].abs_diff(0x0d) <= 3 && c[1].abs_diff(0x10) <= 3 && c[2].abs_diff(0x17) <= 3
    });
    let magenta_ink = count_matching(&px_solid, |c| c[0] > 180 && c[2] > 180 && c[1] < 80);
    assert!(
        solid_green > 500,
        "focused block cursor must fill solid #6ee7a0 ({solid_green} px)"
    );
    assert!(
        dark_ink > 100,
        "glyph over solid block cursor must draw in default_bg #0d1017 ({dark_ink} px)"
    );
    assert_eq!(
        magenta_ink, 0,
        "glyph over solid block cursor must not draw in cell fg"
    );

    // 2. Explicit cell bg (#1830b0): glyph draws in cell's own bg over solid green cursor.
    screen.row_mut(0)[0].bg = rgb(0x18, 0x30, 0xb0);
    screen.touch_row(0);
    let px_cell_bg = render_rgba_bytes(
        &ctx,
        &mut renderer,
        &cam,
        &WallFrame {
            terminals: &[make(&screen, true)],
            ..Default::default()
        },
        w,
        h,
    );
    let blue_ink = count_matching(&px_cell_bg, |c| {
        c[0].abs_diff(0x18) <= 3 && c[1].abs_diff(0x30) <= 3 && c[2].abs_diff(0xb0) <= 3
    });
    assert!(
        blue_ink > 100,
        "glyph over solid block cursor must draw in explicit cell.bg ({blue_ink} px)"
    );
    screen.row_mut(0)[0].bg = 0;
    screen.touch_row(0);

    // 3. Screen::cursor_color overrides style cursor_color when alpha > 0, falls back when 0.
    screen.cursor_color = rgb(0xff, 0x55, 0x00);
    let px_orange = render_rgba_bytes(
        &ctx,
        &mut renderer,
        &cam,
        &WallFrame {
            terminals: &[make(&screen, true)],
            ..Default::default()
        },
        w,
        h,
    );
    let orange_cursor = count_matching(&px_orange, |c| {
        c[0].abs_diff(0xff) <= 3 && c[1].abs_diff(0x55) <= 3 && c[2] <= 3
    });
    assert!(
        orange_cursor > 500,
        "Screen::cursor_color must override style cursor colour ({orange_cursor} px)"
    );
    screen.cursor_color = 0;

    // 4. Bar, Underline, and Unfocused Hollow leave glyph fg magenta untouched.
    for (focused, shape) in [
        (false, CursorShape::Block),
        (true, CursorShape::Bar),
        (true, CursorShape::Underline),
    ] {
        screen.cursor.shape = shape;
        let px = render_rgba_bytes(
            &ctx,
            &mut renderer,
            &cam,
            &WallFrame {
                terminals: &[make(&screen, focused)],
                ..Default::default()
            },
            w,
            h,
        );
        let mag = count_matching(&px, |c| {
            c[0].abs_diff(0xe0) <= 3 && c[1].abs_diff(0x20) <= 3 && c[2].abs_diff(0xe0) <= 3
        });
        assert!(
            mag > 100,
            "cursor (focused={focused}, shape={shape:?}) must leave glyph fg untouched ({mag} px)"
        );
    }

    // 5. Blink OFF phase suppresses focused block cursor and restores magenta glyph ink.
    screen.cursor.shape = CursorShape::Block;
    screen.cursor.blink = true;
    let t0 = Instant::now();
    let draw = make(&screen, true);
    let deadline = renderer.next_cursor_blink(std::slice::from_ref(&draw), t0);
    assert_eq!(deadline, Some(t0 + Duration::from_millis(500)));
    assert!(renderer.cursor_blink_visible());

    let _ =
        renderer.next_cursor_blink(std::slice::from_ref(&draw), t0 + Duration::from_millis(500));
    assert!(!renderer.cursor_blink_visible());
    let px_off = render_rgba_bytes(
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
    let green_when_off = count_matching(&px_off, |c| {
        c[0].abs_diff(110) <= 5 && c[1].abs_diff(231) <= 5 && c[2].abs_diff(160) <= 5
    });
    let magenta_when_off = count_matching(&px_off, |c| {
        c[0].abs_diff(0xe0) <= 3 && c[1].abs_diff(0x20) <= 3 && c[2].abs_diff(0xe0) <= 3
    });
    assert_eq!(green_when_off, 0, "blink-off must hide the block cursor");
    assert!(
        magenta_when_off > 100,
        "blink-off must restore normal glyph fg ({magenta_when_off} px)"
    );
}
