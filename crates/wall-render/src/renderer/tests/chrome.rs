//! Chrome tests: paper grid, shapes, labels and the scrollback indicator.

use super::*;
use std::ops::Range;

/// Verifies drafting paper renders exact sRGB minor/major colours at world
/// grid crossings and hard-switches minor lines off below `min_px`.
#[test]
fn gpu_paper_draws_exact_minor_and_major_lines_and_hard_switches() {
    let ctx = glyph_gpu::gpu::test_device::context();
    let mut renderer = WallRenderer::new(
        &ctx.device,
        &ctx.queue,
        &glyph_text::default_emoji_sheet(),
        wgpu::TextureFormat::Rgba8UnormSrgb,
        WallStyle::default(),
    );

    let paper = PaperStyle {
        show: true,
        background: crate::srgb_hex(0x07080b, 1.0),
        minor_color: crate::srgb_hex(0x204080, 1.0),
        major_color: crate::srgb_hex(0x90b0d0, 1.0),
        minor_spacing: 4.0,
        major_every: 5,
        line_px: 2.0,
        min_px: 6.0,
    };
    let w = 256u32;
    let h = 256u32;
    let sample = |px: &[u8], cam: &WallCamera, world: Vec2| -> [u8; 3] {
        let s = cam.world_to_screen(world, (w, h));
        let x = (s.x.floor() as u32).min(w - 1);
        let y = (s.y.floor() as u32).min(h - 1);
        let i = ((y * w + x) * 4) as usize;
        [px[i], px[i + 1], px[i + 2]]
    };

    // Zoom 4.0: minor_px = 16 >= 6, major_px = 80 >= 6 -> both levels draw.
    let cam_both = WallCamera::new(Vec2::new(2.0, 2.0), 4.0);
    let px_both = render_rgba_bytes(
        &ctx,
        &mut renderer,
        &cam_both,
        &WallFrame {
            paper: Some(&paper),
            ..Default::default()
        },
        w,
        h,
    );
    let on_major = sample(&px_both, &cam_both, Vec2::new(0.0, 2.0));
    let on_minor = sample(&px_both, &cam_both, Vec2::new(4.0, 2.0));
    let on_bg = sample(&px_both, &cam_both, Vec2::new(2.0, 2.0));
    assert!(
        on_major[0].abs_diff(0x90) <= 1
            && on_major[1].abs_diff(0xb0) <= 1
            && on_major[2].abs_diff(0xd0) <= 1,
        "expected major line #90b0d0, got {on_major:?}"
    );
    assert!(
        on_minor[0].abs_diff(0x20) <= 1
            && on_minor[1].abs_diff(0x40) <= 1
            && on_minor[2].abs_diff(0x80) <= 1,
        "expected minor line #204080, got {on_minor:?}"
    );
    assert!(
        on_bg[0].abs_diff(0x07) <= 1
            && on_bg[1].abs_diff(0x08) <= 1
            && on_bg[2].abs_diff(0x0b) <= 1,
        "expected paper background #07080b, got {on_bg:?}"
    );

    // Zoom 1.0: minor_px = 4 < 6 (hard-switched off!), major_px = 20 >= 6 (still on!).
    let cam_major = WallCamera::new(Vec2::new(2.0, 2.0), 1.0);
    let px_major = render_rgba_bytes(
        &ctx,
        &mut renderer,
        &cam_major,
        &WallFrame {
            paper: Some(&paper),
            ..Default::default()
        },
        w,
        h,
    );
    let on_major2 = sample(&px_major, &cam_major, Vec2::new(0.0, 2.0));
    let on_hidden_minor = sample(&px_major, &cam_major, Vec2::new(4.0, 2.0));
    assert!(
        on_major2[0].abs_diff(0x90) <= 1
            && on_major2[1].abs_diff(0xb0) <= 1
            && on_major2[2].abs_diff(0xd0) <= 1,
        "expected major line still #90b0d0 at zoom 1.0, got {on_major2:?}"
    );
    assert!(
        on_hidden_minor[0].abs_diff(0x07) <= 1
            && on_hidden_minor[1].abs_diff(0x08) <= 1
            && on_hidden_minor[2].abs_diff(0x0b) <= 1,
        "minor line must hard-switch off to #07080b (never fade), got {on_hidden_minor:?}"
    );
}

/// Verifies world-space shapes: opaque rect behind a terminal is occluded,
/// dashed rect in front alternates dash/gap over the terminal, polygon fills
/// and strokes cleanly, and leader draws both its line and anchor dot.
#[test]
fn gpu_shapes_rect_dashed_polygon_leader_and_z_order() {
    use crate::metrics::WorldRect;
    use crate::shapes::{DashStyle, LeaderShape, PolygonShape, RectShape};

    let ctx = glyph_gpu::gpu::test_device::context();
    let mut renderer = WallRenderer::new(
        &ctx.device,
        &ctx.queue,
        &glyph_text::default_emoji_sheet(),
        wgpu::TextureFormat::Rgba8UnormSrgb,
        WallStyle::default(),
    );

    let mut term = Screen::new(6, 4);
    term.default_bg = rgb(0x10, 0x30, 0x80);
    let draw = TerminalDraw {
        id: 7,
        screen: &term,
        position: Vec2::new(-1.5, 2.0),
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

    let shapes = vec![
        // Opaque yellow backdrop BEHIND terminal (z = 0.0) -> hidden behind terminal, visible outside it.
        Shape::Rect(RectShape {
            rect: WorldRect::new(Vec2::new(-5.0, -4.0), Vec2::new(5.0, 4.0)),
            z: 0.0,
            fill: Some([0.9, 0.8, 0.1, 1.0]),
            stroke: None,
            stroke_px: 0.0,
            dash: DashStyle::SOLID,
            corner_radius_px: 0.0,
            corners: crate::shapes::Corners::ALL,
        }),
        // Translucent dashed red rect IN FRONT of terminal (z = 5.0).
        Shape::Rect(RectShape {
            rect: WorldRect::new(Vec2::new(-2.0, -2.0), Vec2::new(2.0, 2.0)),
            z: 5.0,
            fill: Some([0.9, 0.1, 0.1, 0.2]),
            stroke: Some([1.0, 0.1, 0.1, 1.0]),
            stroke_px: 4.0,
            dash: DashStyle::new(16.0, 16.0),
            corner_radius_px: 0.0,
            corners: crate::shapes::Corners::ALL,
        }),
        // Leader line + dot on the right side (z = 5.0).
        Shape::Leader(LeaderShape {
            from: Vec2::new(6.0, 0.0),
            to: Vec2::new(9.0, 0.0),
            z: 5.0,
            color: [0.1, 0.95, 0.4, 1.0],
            width_px: 3.0,
            dot_radius_px: 5.0,
            dash: DashStyle::SOLID,
        }),
        // Closed polygon on the left side (z = 5.0).
        Shape::Polygon(PolygonShape {
            points: vec![
                Vec2::new(-9.0, -2.0),
                Vec2::new(-6.0, -2.0),
                Vec2::new(-6.0, 2.0),
                Vec2::new(-9.0, 2.0),
            ],
            z: 5.0,
            fill: Some([0.2, 0.6, 1.0, 0.8]),
            stroke: [1.0, 1.0, 1.0, 1.0],
            stroke_px: 2.0,
            dash: DashStyle::SOLID,
        }),
    ];

    let w = 400u32;
    let h = 200u32;
    let cam = WallCamera::new(Vec2::ZERO, 18.0);
    let px = render_rgba_bytes(
        &ctx,
        &mut renderer,
        &cam,
        &WallFrame {
            paper: None,
            terminals: &[draw],
            shapes: &shapes,
            labels: &[],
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

    // Backdrop outside terminal is bright yellow.
    let outside_backdrop = sample(Vec2::new(4.0, 3.0));
    assert!(
        outside_backdrop[0] > 200 && outside_backdrop[1] > 180 && outside_backdrop[2] < 50,
        "backdrop outside terminal should be yellow, got {outside_backdrop:?}"
    );
    // Inside terminal + translucent red overlay: blue terminal shows through (NOT yellow backdrop!).
    let inside_term = sample(Vec2::new(0.0, 0.0));
    assert!(
        inside_term[2] > 90 && inside_term[0] > 60 && inside_term[1] < 60,
        "translucent red tint should blend over blue terminal, got {inside_term:?}"
    );

    // Along the top border of the dashed red rect (y = 2.0, 1px inside), we must see BOTH
    // bright red dash pixels AND non-red gap pixels!
    let top_left = cam.world_to_screen(Vec2::new(-2.0, 2.0), (w, h));
    let top_right = cam.world_to_screen(Vec2::new(2.0, 2.0), (w, h));
    let y_row = (top_left.y.round() as u32 + 1).min(h - 1);
    let (mut dashes, mut gaps) = (0usize, 0usize);
    for x in (top_left.x.round() as u32 + 4)..(top_right.x.round() as u32 - 4) {
        let i = ((y_row * w + x) * 4) as usize;
        if px[i] > 230 && px[i + 2] < 45 {
            dashes += 1;
        } else {
            gaps += 1;
        }
    }
    assert!(
        dashes > 10 && gaps > 10,
        "dashed border must show both dashes ({dashes}) and gaps ({gaps})"
    );

    // Leader midpoint and anchor dot are bright green.
    let leader_mid = sample(Vec2::new(7.5, 0.0));
    let leader_dot = sample(Vec2::new(9.0, 0.0));
    assert!(
        leader_mid[1] > 200,
        "leader line should be green, got {leader_mid:?}"
    );
    assert!(
        leader_dot[1] > 200,
        "leader dot should be green, got {leader_dot:?}"
    );

    // Polygon interior is blue.
    let poly_mid = sample(Vec2::new(-7.5, 0.0));
    assert!(
        poly_mid[2] > 180,
        "polygon fill should be blue, got {poly_mid:?}"
    );
}

/// Verifies non-terminal Slug labels render at world height, stay constant
/// pixel height under ScreenPx across zoom changes, and clip cleanly to a world rect.
#[test]
fn gpu_labels_world_screen_px_and_clip_rect() {
    use crate::metrics::WorldRect;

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

    let w = 256u32;
    let h = 128u32;
    let count_green_px = |px: &[u8], x_range: Range<u32>| -> usize {
        let mut n = 0usize;
        for y in 0..h {
            for x in x_range.clone() {
                let i = ((y * w + x) * 4) as usize;
                if px[i + 1] > 80 {
                    n += 1;
                }
            }
        }
        n
    };

    // 1. Clipped world label: "MMMMMM" starting at x = 0 clipped to x <= 2.0 (right half stays dark).
    let cam = WallCamera::new(Vec2::new(2.0, -1.0), 32.0);
    let clip_x_px = cam.world_to_screen(Vec2::new(2.0, 0.0), (w, h)).x.round() as u32;
    let clipped = Label::new(
        "MMMMMM",
        Vec2::new(0.0, 0.0),
        LabelHeight::World(2.0),
        [0.2, 1.0, 0.4, 1.0],
        1.0,
    )
    .with_clip(WorldRect::new(Vec2::new(0.0, -2.0), Vec2::new(2.0, 0.0)));
    let px_clip = render_rgba_bytes(
        &ctx,
        &mut renderer,
        &cam,
        &WallFrame {
            labels: &[clipped],
            ..Default::default()
        },
        w,
        h,
    );
    let left_lit = count_green_px(&px_clip, 0..clip_x_px);
    let right_lit = count_green_px(&px_clip, (clip_x_px + 1)..w);
    assert!(
        left_lit > 100,
        "clipped label should draw inside clip rect ({left_lit} px)"
    );
    assert_eq!(
        right_lit, 0,
        "clipped label must draw zero pixels past clip.max.x"
    );

    // 2. ScreenPx label: same pixel count at zoom 12.0 and zoom 48.0 (constant pixel size).
    let px_label = Label::new(
        "HELLO",
        Vec2::new(0.0, 0.0),
        LabelHeight::ScreenPx(24.0),
        [0.2, 1.0, 0.4, 1.0],
        1.0,
    );
    let px_z12 = render_rgba_bytes(
        &ctx,
        &mut renderer,
        &WallCamera::new(Vec2::new(3.0, -1.0), 12.0),
        &WallFrame {
            labels: std::slice::from_ref(&px_label),
            ..Default::default()
        },
        w,
        h,
    );
    let px_z48 = render_rgba_bytes(
        &ctx,
        &mut renderer,
        &WallCamera::new(Vec2::new(0.75, -0.25), 48.0),
        &WallFrame {
            labels: &[px_label],
            ..Default::default()
        },
        w,
        h,
    );
    let n12 = count_green_px(&px_z12, 0..w);
    let n48 = count_green_px(&px_z48, 0..w);
    assert!(
        n12 > 100 && n48 > 100,
        "ScreenPx label should draw at both zooms ({n12}, {n48})"
    );
    let ratio = n12 as f32 / n48 as f32;
    assert!(
        (ratio - 1.0).abs() < 0.08,
        "ScreenPx label size should stay constant across 4x zoom change (n12={n12}, n48={n48})"
    );
}

/// Scrolled-back terminal state:
/// - Replaying a `g3d-termd` scrollback `REPAINT` (`\x1b[?25l` cursor hidden) draws ZERO
///   focused cursor pixels on the cell grid.
/// - `push_scrollback_indicator` draws the right-edge thumb and top-right `↑42` pill in the
///   JS `AgentViewOverlay` `liveChip` palette (`#1a3026` / `#356b4f` / `#8ef0b8`).
#[test]
fn gpu_scrolled_back_hides_cursor_and_draws_chrome_indicator() {
    use crate::metrics::WorldRect;
    let ctx = glyph_gpu::gpu::test_device::context();
    let mut renderer = WallRenderer::new(
        &ctx.device,
        &ctx.queue,
        &glyph_text::default_emoji_sheet(),
        wgpu::TextureFormat::Rgba8UnormSrgb,
        WallStyle::default(),
    );

    // Simulate g3d-termd's `repaint::view` payload: historical lines + `\x1b[0m\x1b[?25l`.
    let mut vt_stream = String::from("\x1b[?1049l\x1b[!p\x1b[H\x1b[2J");
    for i in 1..=10 {
        vt_stream.push_str(&format!(
            "HISTLINE_{i:02}  scrolled history output from earlier build"
        ));
        if i < 10 {
            vt_stream.push_str("\r\n");
        }
    }
    vt_stream.push_str("\x1b[5;12H\x1b[0m\x1b[?25l");
    let screen = crate::replay::replay_screen(vt_stream.as_bytes(), 60, 10);
    assert!(
        !screen.cursor.visible,
        "termd scrollback view must hide the cursor via DECTCEM"
    );

    let m = renderer.metrics();
    let pad = renderer.style().panel_padding;
    let body_rect = m.panel_rect(Vec2::ZERO, screen.cols, screen.rows, pad);
    let w = 960u32;
    let h = 360u32;
    let cam = WallCamera::frame_rect(body_rect, (w, h), 1.10);

    let mut shapes = Vec::new();
    let mut labels = Vec::new();
    let family = renderer.font_family();
    let pill_rect = {
        let mut fonts =
            crate::chrome::ChromeFonts::new(m, renderer.glyphs_mut().atlas_mut(), family);
        crate::chrome::push_scrollback_indicator(
            &mut shapes,
            &mut labels,
            &mut fonts,
            crate::chrome::ChromeView::new(cam.zoom, 1.0),
            &crate::chrome::ScrollbackIndicatorDesc {
                body_rect,
                z: 2.0,
                offset: 42,
                max: 200,
                visible_rows: screen.rows,
                viewing: true,
                focused: true,
                hovered: false,
            },
        )
    }
    .expect("scrolled-back terminal must emit scrollback badge");

    let draw = TerminalDraw {
        id: 606,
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
        paper: None,
        terminals: &[draw],
        shapes: &shapes,
        labels: &labels,
    };
    let px = render_rgba_bytes(&ctx, &mut renderer, &cam, &frame, w, h);
    if let Ok(path) = std::env::var("GLYPH_WALL_SCROLL_SHOT") {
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

    let count_rect = |r: WorldRect, pred: fn([u8; 3]) -> bool| -> usize {
        let p0 = cam.world_to_screen(Vec2::new(r.min.x, r.max.y), (w, h));
        let p1 = cam.world_to_screen(Vec2::new(r.max.x, r.min.y), (w, h));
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

    // 1. Cursor at (col 11, row 4) must be completely hidden (0 bright #6ee7a0 cursor pixels).
    let cur_rect = WorldRect::new(
        Vec2::new(11.0 * m.cell_width, -5.0 * m.cell_height),
        Vec2::new(12.0 * m.cell_width, -4.0 * m.cell_height),
    );
    let is_cursor = |c: [u8; 3]| {
        c[0].abs_diff(0x6e) <= 6 && c[1].abs_diff(0xe7) <= 6 && c[2].abs_diff(0xa0) <= 6
    };
    assert_eq!(
        count_rect(cur_rect, is_cursor),
        0,
        "hidden scrollback cursor must draw 0 cursor pixels"
    );

    // 2. Top-right pill shows #1a3026 fill and #8ef0b8 text (strictly brighter than #356b4f border g=107).
    let is_pill_bg = |c: [u8; 3]| {
        c[0].abs_diff(0x1a) <= 4 && c[1].abs_diff(0x30) <= 4 && c[2].abs_diff(0x26) <= 4
    };
    let is_pill_fg = |c: [u8; 3]| c[1] >= 135 && c[2] >= 95 && c[1] > c[0] + 35;
    let bg_px = count_rect(pill_rect, is_pill_bg);
    let fg_px = count_rect(pill_rect, is_pill_fg);
    assert!(
        bg_px > 100,
        "scrollback pill must draw #1a3026 fill (got {bg_px} px)"
    );
    assert!(
        fg_px >= 25,
        "scrollback pill must draw #8ef0b8 text (got {fg_px} px)"
    );

    // 3. Right-edge thumb appears along the right inside edge of body_rect.
    let right_strip = WorldRect::new(
        Vec2::new(
            body_rect.max.x - 8.0 / cam.zoom,
            body_rect.min.y + 4.0 / cam.zoom,
        ),
        Vec2::new(
            body_rect.max.x - 2.0 / cam.zoom,
            body_rect.max.y - 4.0 / cam.zoom,
        ),
    );
    let is_thumb = |c: [u8; 3]| c[1] > 120 && c[1] > c[0] + 30;
    assert!(
        count_rect(right_strip, is_thumb) > 30,
        "scrollback right-edge thumb must be visible"
    );
}

/// Verifies that the backing grid (`wall_paper.wgsl`), group outline shapes (`wall_shapes.wgsl`),
/// and terminal panels (`wall_cells.wgsl`) agree 1:1 on world `(0, 0)` and `(20, 20)` at 1px grid
/// line width — both vertical and horizontal grid lines light pixel `(floor(sx), floor(sy))`,
/// matching WebGPU top-left quad rasterization with zero 1px X-vs-Y offset.
#[test]
fn gpu_grid_and_content_rects_agree_on_world_origin_and_crossings_at_1px() {
    use crate::shapes::{Corners, DashStyle, RectShape, Shape};
    use crate::WorldRect;

    let ctx = glyph_gpu::gpu::test_device::context();
    let mut renderer = WallRenderer::new(
        &ctx.device,
        &ctx.queue,
        &glyph_text::default_emoji_sheet(),
        wgpu::TextureFormat::Rgba8UnormSrgb,
        WallStyle::default(),
    );

    let paper = PaperStyle {
        show: true,
        background: crate::srgb_hex(0x07080b, 1.0),
        minor_color: crate::srgb_hex(0x204080, 1.0),
        major_color: crate::srgb_hex(0x90b0d0, 1.0),
        minor_spacing: 4.0,
        major_every: 5,
        line_px: 1.0,
        min_px: 6.0,
    };
    let w = 256u32;
    let h = 256u32;
    // Place world (0, 0) at screen (120.0, 136.0) and world (20, 20) at (200.0, 56.0).
    let cam = WallCamera::new(Vec2::new(2.0, 2.0), 4.0);
    let px_grid = render_rgba_bytes(
        &ctx,
        &mut renderer,
        &cam,
        &WallFrame {
            paper: Some(&paper),
            ..Default::default()
        },
        w,
        h,
    );
    let pixel = |px: &[u8], x: u32, y: u32| -> [u8; 3] {
        let i = ((y * w + x) * 4) as usize;
        [px[i], px[i + 1], px[i + 2]]
    };
    let is_major = |c: [u8; 3]| {
        c[0].abs_diff(0x90) <= 1 && c[1].abs_diff(0xb0) <= 1 && c[2].abs_diff(0xd0) <= 1
    };
    let is_bg = |c: [u8; 3]| {
        c[0].abs_diff(0x07) <= 1 && c[1].abs_diff(0x08) <= 1 && c[2].abs_diff(0x0b) <= 1
    };

    // Check both (0, 0) and (20, 20): 1px major line must sit at exact pixel `(floor(sx), floor(sy))`
    // on BOTH X and Y (never shifted 1px left to `sx - 1` on X!).
    for world in [Vec2::new(0.0, 0.0), Vec2::new(20.0, 20.0)] {
        let s = cam.world_to_screen(world, (w, h));
        let gx = s.x.floor() as u32;
        let gy = s.y.floor() as u32;
        // Vertical line sampled 10px away from horizontal crossing.
        assert!(
            is_major(pixel(&px_grid, gx, gy + 10)),
            "vertical grid line at world {world:?} must light x={gx}, got {:?}",
            pixel(&px_grid, gx, gy + 10)
        );
        assert!(
            is_bg(pixel(&px_grid, gx - 1, gy + 10)),
            "pixel x={} left of vertical grid line at {world:?} must be bg, got {:?}",
            gx - 1,
            pixel(&px_grid, gx - 1, gy + 10)
        );
        // Horizontal line sampled 10px away from vertical crossing.
        assert!(
            is_major(pixel(&px_grid, gx + 10, gy)),
            "horizontal grid line at world {world:?} must light y={gy}, got {:?}",
            pixel(&px_grid, gx + 10, gy)
        );
        assert!(
            is_bg(pixel(&px_grid, gx + 10, gy - 1)),
            "pixel y={} above horizontal grid line at {world:?} must be bg, got {:?}",
            gy - 1,
            pixel(&px_grid, gx + 10, gy - 1)
        );
    }

    // Now draw a filled shape rect anchored at top-left (0, 0) (width 16, height 12) over the
    // same grid: its first lit pixel must be the exact same `(gx, gy)` where both grid lines sit!
    let shape = Shape::Rect(RectShape {
        rect: WorldRect::new(Vec2::new(0.0, -12.0), Vec2::new(16.0, 0.0)),
        z: 1.0,
        fill: Some(crate::srgb_hex(0x20a050, 1.0)),
        stroke: None,
        stroke_px: 0.0,
        dash: DashStyle::SOLID,
        corner_radius_px: 0.0,
        corners: Corners::ALL,
    });
    let px_both = render_rgba_bytes(
        &ctx,
        &mut renderer,
        &cam,
        &WallFrame {
            paper: Some(&paper),
            shapes: &[shape],
            ..Default::default()
        },
        w,
        h,
    );
    let s0 = cam.world_to_screen(Vec2::ZERO, (w, h));
    let (gx, gy) = (s0.x.floor() as u32, s0.y.floor() as u32);
    let is_fill = |c: [u8; 3]| {
        c[0].abs_diff(0x20) <= 1 && c[1].abs_diff(0xa0) <= 1 && c[2].abs_diff(0x50) <= 1
    };
    assert!(
        is_fill(pixel(&px_both, gx, gy)),
        "shape top-left at world (0,0) must land on exact grid crossing pixel ({gx},{gy}), got {:?}",
        pixel(&px_both, gx, gy)
    );
    assert!(
        is_bg(pixel(&px_both, gx - 1, gy + 10)),
        "no 1px grid bleed left of shape edge at ({},{}), got {:?}",
        gx - 1,
        gy + 10,
        pixel(&px_both, gx - 1, gy + 10)
    );
    assert!(
        is_bg(pixel(&px_both, gx + 10, gy - 1)),
        "no 1px grid bleed above shape edge at ({},{}), got {:?}",
        gx + 10,
        gy - 1,
        pixel(&px_both, gx + 10, gy - 1)
    );

    // Also draw a terminal panel (`wall_cells.wgsl`) whose body_rect top-left is at world (0, 0)
    // (cell_origin offset inward by `panel_padding`): its first lit border/panel pixel must also
    // land on the exact same `(gx, gy)` with zero grid bleed left or above.
    let pad = renderer.style().panel_padding;
    let mut screen = Screen::new(20, 8);
    screen.default_bg = term_cells::rgb(0x18, 0x20, 0x38);
    let draw = TerminalDraw {
        id: 77,
        screen: &screen,
        position: Vec2::new(pad, -pad),
        z: 1.0,
        scale: 1.0,
        focused: true,
        panel_opacity: Some(1.0),
        border_color: Some(term_cells::rgb(0x6e, 0xe7, 0xa0)),
        selection: None,
        hover_link: None,
        square_top: false,
        frame_size: None,
        frame_pad_scale: None,
    };
    let px_term = render_rgba_bytes(
        &ctx,
        &mut renderer,
        &cam,
        &WallFrame {
            paper: Some(&paper),
            terminals: &[draw],
            ..Default::default()
        },
        w,
        h,
    );
    let tl_term = pixel(&px_term, gx, gy);
    assert!(
        tl_term[1] > 150,
        "terminal panel top-left at world (0,0) must land on exact grid crossing pixel ({gx},{gy}), got {tl_term:?}"
    );
    assert!(
        is_bg(pixel(&px_term, gx - 1, gy + 10)),
        "no 1px grid bleed left of terminal edge at ({},{}), got {:?}",
        gx - 1,
        gy + 10,
        pixel(&px_term, gx - 1, gy + 10)
    );
    assert!(
        is_bg(pixel(&px_term, gx + 10, gy - 1)),
        "no 1px grid bleed above terminal edge at ({},{}), got {:?}",
        gx + 10,
        gy - 1,
        pixel(&px_term, gx + 10, gy - 1)
    );
}
