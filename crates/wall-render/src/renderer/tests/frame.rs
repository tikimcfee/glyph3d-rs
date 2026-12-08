//! Frame tests: clipping, uniform layout, depth, culling, far LOD and pipeline landing.

use super::*;
use crate::metrics::WorldRect;
use crate::renderer::cells::TerminalUniform;
use crate::renderer::frame::{fold_line_uniforms, screen_clip, WallFrameUniform};

#[test]
fn a_terminal_s_text_is_clipped_to_its_panel_on_screen() {
    // Zoom 10 px per world unit, centred on the origin, 200 x 100 px target.
    let cam = WallCamera::new(Vec2::ZERO, 10.0);
    let rect = WorldRect::new(Vec2::new(-5.0, -2.0), Vec2::new(5.0, 3.0));
    assert_eq!(screen_clip(&cam, (200, 100), rect), [50, 20, 100, 50]);
    // Past the target's edge it is cut there; wholly off it, it is empty.
    let wide = WorldRect::new(Vec2::new(-50.0, -2.0), Vec2::new(5.0, 3.0));
    assert_eq!(screen_clip(&cam, (200, 100), wide), [0, 20, 150, 50]);
    let off = WorldRect::new(Vec2::new(30.0, 0.0), Vec2::new(40.0, 1.0));
    assert_eq!(screen_clip(&cam, (200, 100), off)[2], 0);
}

#[test]
fn uniform_sizes_match_wgsl() {
    assert_eq!(std::mem::size_of::<WallFrameUniform>(), 224);
    assert_eq!(std::mem::size_of::<TerminalUniform>(), 80);
}

/// Verifies both Risk 4 (exact IEC sRGB round-trip on dark #1a1b26 without
/// pow(2.2) crush) and reverse-Z depth occlusion (nearer terminal covers
/// farther terminal regardless of input slice order).
#[test]
fn gpu_dark_srgb_round_trip_and_depth_occlusion() {
    let ctx = glyph_gpu::gpu::test_device::context();
    let mut renderer = WallRenderer::new(
        &ctx.device,
        &ctx.queue,
        &glyph_text::default_emoji_sheet(),
        wgpu::TextureFormat::Rgba8UnormSrgb,
        WallStyle::default(),
    );

    let mut far_screen = Screen::new(10, 4);
    far_screen.default_bg = rgb(0xc8, 0x20, 0x20);
    let mut near_screen = Screen::new(10, 4);
    near_screen.default_bg = rgb(0x1a, 0x1b, 0x26);

    let w = 256u32;
    let h = 128u32;
    let cam = WallCamera::new(Vec2::new(2.5, -2.0), 24.0);

    // Pass near BEFORE far AND far BEFORE near: in both orders, near (z=5) must cover far (z=0).
    for reverse_input in [false, true] {
        let far = TerminalDraw {
            id: 1,
            screen: &far_screen,
            position: Vec2::new(0.0, 0.0),
            z: 0.0,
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
        let near = TerminalDraw {
            id: 2,
            screen: &near_screen,
            position: Vec2::new(0.0, 0.0),
            z: 5.0,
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
        let list = if reverse_input {
            [near, far]
        } else {
            [far, near]
        };
        let frame = WallFrame {
            terminals: &list,
            ..Default::default()
        };
        let px = render_rgba_bytes(&ctx, &mut renderer, &cam, &frame, w, h);
        let center_idx = ((h / 2) * w + (w / 2)) as usize * 4;
        let got = [px[center_idx], px[center_idx + 1], px[center_idx + 2]];
        assert!(
            got[0].abs_diff(0x1a) <= 1
                && got[1].abs_diff(0x1b) <= 1
                && got[2].abs_diff(0x26) <= 1,
            "expected uncrushed #1a1b26 (26,27,38) from nearer terminal (reverse_input={reverse_input}), got {got:?}"
        );
    }
}

#[test]
fn fold_line_uniforms_matches_js_rules() {
    let mut style = WallStyle {
        underline_y: 0.1127,
        strike_y: 0.38,
        line_thickness: 0.0314,
        line_thickness_scale: 1.0,
        underline_raise: 0.0,
        curly_amplitude: 1.5,
        ..WallStyle::default()
    };
    let (a, b) = fold_line_uniforms(&style);
    assert!((a[0] - 0.1127).abs() < 1e-6);
    assert!((a[1] - 0.0314).abs() < 1e-6);
    assert!((a[2] - 0.38).abs() < 1e-6);
    let expected_amp = 0.0314 * 1.5;
    let expected_lower = 0.1127 - 0.0314;
    assert!((b[0] - expected_lower).abs() < 1e-6);
    assert!((b[1] - (expected_lower + 2.0 * 0.0314)).abs() < 1e-6);
    assert!((b[2] - 0.1127_f32.max(expected_amp + 0.0314 * 0.5)).abs() < 1e-6);
    assert!((b[3] - expected_amp).abs() < 1e-6);

    // User knobs scale font thickness and raise underline cleanly.
    style.line_thickness_scale = 2.0;
    style.underline_raise = 0.05;
    let (a2, b2) = fold_line_uniforms(&style);
    assert!((a2[1] - 0.0628).abs() < 1e-6);
    assert!((a2[0] - 0.1627).abs() < 1e-6);
    assert!((b2[3] - 0.0628 * 1.5).abs() < 1e-6);

    // Zero curly_amplitude flattens wave amplitude to 0.
    style.curly_amplitude = 0.0;
    let (a3, b3) = fold_line_uniforms(&style);
    assert_eq!(b3[3], 0.0);
    assert!((b3[2] - a3[0]).abs() < 1e-6);

    // Extreme scale and raises clamp safely without panicking.
    style.line_thickness_scale = 100.0;
    style.underline_raise = -10.0;
    let (a_lo, _) = fold_line_uniforms(&style);
    assert_eq!(a_lo[1], 1.0);
    assert!((a_lo[0] - 0.5).abs() < 1e-6);
}

#[test]
fn gpu_new_fast_renders_paper_immediately_and_fills_terminals_when_pipelines_land() {
    let ctx = glyph_gpu::gpu::test_device::context();
    let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let wakes_c = Arc::clone(&wakes);
    let mut renderer = WallRenderer::new_fast(
        &ctx.device,
        &ctx.queue,
        &ctx.adapter,
        &glyph_text::default_emoji_sheet(),
        wgpu::TextureFormat::Rgba8UnormSrgb,
        WallStyle::default(),
        Arc::new(move || {
            wakes_c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }),
    );

    let paper = PaperStyle {
        show: true,
        background: [0.05, 0.06, 0.09, 1.0],
        minor_color: [0.25, 0.30, 0.40, 1.0],
        major_color: [0.45, 0.55, 0.70, 1.0],
        minor_spacing: 4.0,
        major_every: 4,
        line_px: 2.0,
        min_px: 4.0,
    };
    let cam = WallCamera::new(Vec2::ZERO, 16.0);
    // Frame 1: paper renders cleanly even before shapes/cells finish compiling.
    let px_paper = render_rgba_bytes(
        &ctx,
        &mut renderer,
        &cam,
        &WallFrame {
            paper: Some(&paper),
            ..Default::default()
        },
        128,
        128,
    );
    assert!(
        px_paper.as_chunks::<4>().0.iter().any(|p| p[2] > 60),
        "paper grid lines must render immediately on frame 1"
    );

    // Wait for background shapes + cells pipelines, then verify terminals draw normally.
    renderer.wait_for_pipelines();
    assert!(renderer.pipelines_ready());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while wakes.load(std::sync::atomic::Ordering::Relaxed) < 2
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(
        wakes.load(std::sync::atomic::Ordering::Relaxed) >= 2,
        "expected >= 2 pipeline wakes within deadline, got {}",
        wakes.load(std::sync::atomic::Ordering::Relaxed)
    );

    let mut screen = Screen::new(4, 2);
    screen.default_bg = rgb(0x10, 0x80, 0x20);
    let draws = [TerminalDraw {
        id: 1,
        screen: &screen,
        position: Vec2::new(-2.0, 2.0),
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
    }];
    let px_term = render_rgba_bytes(
        &ctx,
        &mut renderer,
        &cam,
        &WallFrame {
            paper: Some(&paper),
            terminals: &draws,
            ..Default::default()
        },
        128,
        128,
    );
    let center = ((64 * 128) + 64) * 4;
    assert!(
        px_term[center + 1] > 100,
        "terminal panel must render once background pipelines land (got {:?})",
        &px_term[center..center + 3]
    );
}

#[test]
fn gpu_culls_offscreen_terminals_while_keeping_gpu_buffers_cached() {
    let ctx = glyph_gpu::gpu::test_device::context();
    let mut renderer = WallRenderer::new(
        &ctx.device,
        &ctx.queue,
        &glyph_text::default_emoji_sheet(),
        wgpu::TextureFormat::Rgba8UnormSrgb,
        WallStyle::default(),
    );
    let mut s1 = Screen::new(8, 4);
    s1.default_bg = rgb(0x10, 0x20, 0x30);
    s1.generation = 1;
    let mut s2 = Screen::new(8, 4);
    s2.default_bg = rgb(0x30, 0x10, 0x20);
    s2.generation = 1;
    let draws = [
        TerminalDraw {
            id: 1,
            screen: &s1,
            position: Vec2::new(-2.0, 2.0),
            z: 1.0,
            scale: 1.0,
            focused: true,
            panel_opacity: Some(1.0),
            border_color: None,
            selection: None,
            hover_link: None,
            square_top: false,
            frame_size: None,
            frame_pad_scale: None,
        },
        TerminalDraw {
            id: 2,
            screen: &s2,
            position: Vec2::new(500.0, 2.0),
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
        },
    ];
    let frame = WallFrame {
        terminals: &draws,
        ..Default::default()
    };

    // Camera centered on terminal 1: terminal 2 at x=500 is off-screen and culled.
    let cam1 = WallCamera::new(Vec2::ZERO, 16.0);
    let st1 = renderer.prepare(&ctx.device, &ctx.queue, (256, 256), &cam1, &frame);
    assert_eq!(st1.terminals_drawn, 1);
    assert_eq!(renderer.last_culled_terminals(), 1);
    assert_eq!(st1.terminals_uploaded, 1);
    assert_eq!(renderer.cached_terminal_count(), 1);

    // Pan to terminal 2: terminal 1 is culled (but stays cached on GPU!), terminal 2 uploads.
    let cam2 = WallCamera::new(Vec2::new(502.0, 0.0), 16.0);
    let st2 = renderer.prepare(&ctx.device, &ctx.queue, (256, 256), &cam2, &frame);
    assert_eq!(st2.terminals_drawn, 1);
    assert_eq!(renderer.last_culled_terminals(), 1);
    assert_eq!(st2.terminals_uploaded, 1);
    assert_eq!(
        renderer.cached_terminal_count(),
        2,
        "culled terminal 1 GPU buffer must remain cached"
    );

    // Pan back to terminal 1: already cached, so zero cell rows re-upload!
    let st3 = renderer.prepare(&ctx.device, &ctx.queue, (256, 256), &cam1, &frame);
    assert_eq!(st3.terminals_drawn, 1);
    assert_eq!(renderer.last_culled_terminals(), 1);
    assert_eq!(st3.terminals_uploaded, 0);
    assert_eq!(st3.rows_uploaded, 0);
    assert_eq!(renderer.cached_terminal_count(), 2);
}

#[test]
fn gpu_far_lod_skips_cell_passes_and_tints_panel_below_show_glyphs_px() {
    let ctx = glyph_gpu::gpu::test_device::context();
    let style = WallStyle {
        show_glyphs_px: 1.0,
        far_backdrop_gain: 0.7,
        border_width_px: 0.0,
        ..Default::default()
    };
    let mut renderer = WallRenderer::new(
        &ctx.device,
        &ctx.queue,
        &glyph_text::default_emoji_sheet(),
        wgpu::TextureFormat::Rgba8UnormSrgb,
        style,
    );
    let mut empty = Screen::new(40, 24);
    empty.default_bg = rgb(0x10, 0x10, 0x18);
    empty.generation = 1;

    let mut red_text = Screen::new(40, 24);
    red_text.default_bg = rgb(0x10, 0x10, 0x18);
    for cell in &mut red_text.cells {
        cell.content = u32::from(b'M');
        cell.fg = rgb(0xff, 0x20, 0x20);
    }
    red_text.generation = 1;

    // Place both terminals visible at zoom=0.5 (cell_height_px = 0.5 < 1.0 => far-LOD).
    let draws = [
        TerminalDraw {
            id: 1,
            screen: &empty,
            position: Vec2::new(-30.0, 12.0),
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
        },
        TerminalDraw {
            id: 2,
            screen: &red_text,
            position: Vec2::new(5.0, 12.0),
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
        },
    ];
    let frame = WallFrame {
        terminals: &draws,
        ..Default::default()
    };
    let far_cam = WallCamera::new(Vec2::ZERO, 0.5);
    let st_far = renderer.prepare(&ctx.device, &ctx.queue, (256, 256), &far_cam, &frame);
    assert_eq!(st_far.terminals_drawn, 2);
    assert_eq!(renderer.last_far_lod_terminals(), 2);
    assert_eq!(
        st_far.terminals_uploaded, 0,
        "far-LOD must not pack/upload cell rows"
    );
    assert_eq!(st_far.rows_uploaded, 0);

    let px = render_rgba_bytes(&ctx, &mut renderer, &far_cam, &frame, 256, 256);
    let m = renderer.metrics();
    let p_empty = far_cam.world_to_screen(
        m.grid_rect(Vec2::new(-30.0, 12.0), 40, 24).center(),
        (256, 256),
    );
    let p_red = far_cam.world_to_screen(
        m.grid_rect(Vec2::new(5.0, 12.0), 40, 24).center(),
        (256, 256),
    );
    let i_empty = ((p_empty.y as u32 * 256 + p_empty.x as u32) * 4) as usize;
    let i_red = ((p_red.y as u32 * 256 + p_red.x as u32) * 4) as usize;
    assert!(
        px[i_red] > px[i_empty] + 30,
        "far-LOD red-ink terminal panel ({:?}) must show reddish wash over empty panel ({:?})",
        &px[i_red..i_red + 3],
        &px[i_empty..i_empty + 3]
    );

    // Zoom in above show_glyphs_px: switches back to near-LOD and uploads cells cleanly!
    let near_cam = WallCamera::new(Vec2::new(15.0, 0.0), 16.0);
    let st_near = renderer.prepare(&ctx.device, &ctx.queue, (256, 256), &near_cam, &frame);
    assert_eq!(st_near.terminals_drawn, 1);
    assert_eq!(renderer.last_far_lod_terminals(), 0);
    assert_eq!(st_near.terminals_uploaded, 1);
    assert_eq!(st_near.rows_uploaded, 24);
}
