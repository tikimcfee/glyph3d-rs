//! Shader hot-reload tests.

use super::*;
use std::time::Instant;

use crate::renderer::shader_watch::SHADER_POLL_INTERVAL;

#[test]
fn gpu_shader_hot_reload_validates_swaps_and_keeps_old_on_error() {
    let ctx = glyph_gpu::gpu::test_device::context();
    let mut renderer = WallRenderer::new(
        &ctx.device,
        &ctx.queue,
        &glyph_text::default_emoji_sheet(),
        wgpu::TextureFormat::Rgba8UnormSrgb,
        WallStyle::default(),
    );
    // With watcher disabled, poll_shaders is a zero-work no-op.
    renderer.set_shader_watch_dir(None);
    assert_eq!(
        renderer.poll_shaders(&ctx.device, Instant::now()),
        (false, None)
    );
    assert!(renderer.shader_error_notice().is_none());

    // Stage all three shaders in a temporary watch directory.
    let tmp =
        std::env::temp_dir().join(format!("glyph3d-shader-reload-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).expect("create temp shader dir");
    let cells_src = include_str!("../../../shaders/wall_cells.wgsl");
    std::fs::write(
        tmp.join("wall_paper.wgsl"),
        include_str!("../../../shaders/wall_paper.wgsl"),
    )
    .unwrap();
    std::fs::write(
        tmp.join("wall_shapes.wgsl"),
        include_str!("../../../shaders/wall_shapes.wgsl"),
    )
    .unwrap();
    std::fs::write(tmp.join("wall_cells.wgsl"), cells_src).unwrap();

    renderer.set_shader_watch_dir(Some(tmp.clone()));
    let mut screen = Screen::new(4, 2);
    screen.default_bg = rgb(0x10, 0x10, 0x20);
    let draws = [TerminalDraw {
        id: 1,
        screen: &screen,
        position: Vec2::new(-2.0, 2.0),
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
    }];
    let cam = WallCamera::new(Vec2::ZERO, 32.0);
    let (w, h) = (128, 128);

    let center_rgb = |px: &[u8]| -> [u8; 3] {
        let i = ((h / 2) * w + (w / 2)) as usize * 4;
        [px[i], px[i + 1], px[i + 2]]
    };

    // Baseline: dark blue panel (#101020).
    let px0 = render_rgba_bytes(
        &ctx,
        &mut renderer,
        &cam,
        &WallFrame {
            terminals: &draws,
            ..Default::default()
        },
        w,
        h,
    );
    let c0 = center_rgb(&px0);
    assert!(c0[2] > c0[1], "baseline should be dark blue, got {c0:?}");

    // 1. Valid edit: force panel fragment output to bright green (0.0, 0.8, 0.2).
    let green_src = cells_src.replacen(
        "let final_rgb = mix(in.fill_color.rgb, in.border_color.rgb, rim);",
        "let final_rgb = mix(srgb_to_output(vec3<f32>(0.0, 0.8, 0.2)), in.border_color.rgb, rim);",
        1,
    );
    assert_ne!(
        green_src, cells_src,
        "expected final_rgb line in wall_cells.wgsl"
    );
    std::fs::write(tmp.join("wall_cells.wgsl"), &green_src).unwrap();
    let (dirty, next) = renderer.poll_shaders(&ctx.device, Instant::now() + SHADER_POLL_INTERVAL);
    assert!(dirty, "valid edit must trigger reload");
    assert!(next.is_some());
    assert!(renderer.shader_error_notice().is_none());

    let px1 = render_rgba_bytes(
        &ctx,
        &mut renderer,
        &cam,
        &WallFrame {
            terminals: &draws,
            ..Default::default()
        },
        w,
        h,
    );
    let c1 = center_rgb(&px1);
    assert!(
        c1[1] > 180 && c1[0] < 30,
        "reloaded shader should draw green panel, got {c1:?}"
    );

    // 2. Broken WGSL: keep green pipeline intact, expose error notice, and do not re-dirty on repeat poll.
    std::fs::write(tmp.join("wall_cells.wgsl"), "fn broken( { !!!").unwrap();
    let (dirty_err, _) =
        renderer.poll_shaders(&ctx.device, Instant::now() + SHADER_POLL_INTERVAL * 3);
    assert!(dirty_err, "new shader error should dirty notice");
    let notice = renderer
        .shader_error_notice()
        .expect("error notice should be set");
    assert!(
        notice.contains("wall_cells.wgsl"),
        "notice should name shader: {notice}"
    );

    let (dirty_repeat, _) =
        renderer.poll_shaders(&ctx.device, Instant::now() + SHADER_POLL_INTERVAL * 5);
    assert!(
        !dirty_repeat,
        "unchanged broken file must not spam redraws/errors"
    );

    let px2 = render_rgba_bytes(
        &ctx,
        &mut renderer,
        &cam,
        &WallFrame {
            terminals: &draws,
            ..Default::default()
        },
        w,
        h,
    );
    let c2 = center_rgb(&px2);
    assert!(
        c2[1] > 180 && c2[0] < 30,
        "old green pipeline must stay active on error, got {c2:?}"
    );

    // 3. Fix back to original: clears notice and restores dark blue panel.
    std::fs::write(tmp.join("wall_cells.wgsl"), cells_src).unwrap();
    let (dirty_fix, _) =
        renderer.poll_shaders(&ctx.device, Instant::now() + SHADER_POLL_INTERVAL * 7);
    assert!(dirty_fix, "fixed shader must reload and clear notice");
    assert!(renderer.shader_error_notice().is_none());
    let px3 = render_rgba_bytes(
        &ctx,
        &mut renderer,
        &cam,
        &WallFrame {
            terminals: &draws,
            ..Default::default()
        },
        w,
        h,
    );
    let c3 = center_rgb(&px3);
    assert!(
        c3[2] > c3[1] && c3[1] < 40,
        "restored shader should draw dark blue again, got {c3:?}"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}
