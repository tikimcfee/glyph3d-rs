//! Offscreen renders to PNG: the wall, the test pattern, the chrome pattern and a
//! replayed terminal byte stream.

use std::path::Path;

use glam::Vec2;

use crate::gpu::GpuContext;

use crate::wall::camera::WallCamera;
use crate::wall::replay::replay_screen;

use super::{TerminalDraw, WallFrame, WallRenderer, WallStyle, WallTarget, WALL_DEPTH_FORMAT};

/// Render a wall frame offscreen into a PNG at `path` (reused by `--wall-test-pattern`).
pub fn render_wall_to_png(
    ctx: &GpuContext,
    renderer: &mut WallRenderer,
    camera: &WallCamera,
    frame: &WallFrame<'_>,
    viewport: (u32, u32),
    frames: u32,
    path: &Path,
) {
    render_wall_to_png_with_overlay(
        ctx,
        renderer,
        camera,
        frame,
        viewport,
        frames,
        path,
        |_, _| {},
    );
}

/// Render a wall frame offscreen into a PNG at `path`, invoking `overlay` after
/// the wall's render pass on the final frame (e.g. to paint `WallUi` over the scene).
#[expect(
    clippy::too_many_arguments,
    reason = "offscreen capture helper extending render_wall_to_png with an overlay hook"
)]
pub fn render_wall_to_png_with_overlay(
    ctx: &GpuContext,
    renderer: &mut WallRenderer,
    camera: &WallCamera,
    frame: &WallFrame<'_>,
    viewport: (u32, u32),
    frames: u32,
    path: &Path,
    mut overlay: impl FnMut(&mut wgpu::CommandEncoder, &wgpu::TextureView),
) {
    let (width, height) = viewport;
    let device = &ctx.device;
    let format = renderer.color_format;
    let size = wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    };
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("wall offscreen target"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let color_view = texture.create_view(&Default::default());
    let depth_view = crate::scene::create_depth(device, WALL_DEPTH_FORMAT, width, height);

    let unpadded_bpr = width * 4;
    let padded_bpr = unpadded_bpr.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
        * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("wall readback"),
        size: u64::from(padded_bpr * height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });

    let frames = frames.max(1);
    let t0 = std::time::Instant::now();
    for frame_idx in 0..frames {
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("wall offscreen frame"),
        });
        let target = WallTarget {
            color_view: &color_view,
            depth_view: &depth_view,
            width,
            height,
        };
        renderer.render(device, &ctx.queue, &mut encoder, &target, camera, frame);
        if frame_idx == frames - 1 {
            overlay(&mut encoder, &color_view);
            encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture: &texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &readback,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(padded_bpr),
                        rows_per_image: Some(height),
                    },
                },
                size,
            );
        }
        ctx.queue.submit([encoder.finish()]);
    }

    let slice = readback.slice(..);
    glyph_field::map_read(
        device,
        &slice,
        crate::config::settings().gpu.wait_limit(),
        "wall offscreen readback",
    );
    let data = slice.get_mapped_range().expect("wall readback not mapped");
    let mut pixels = Vec::with_capacity((unpadded_bpr * height) as usize);
    for row in 0..height {
        let start = (row * padded_bpr) as usize;
        pixels.extend_from_slice(&data[start..start + unpadded_bpr as usize]);
    }
    drop(data);
    readback.unmap();

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).expect("create wall screenshot directory");
        }
    }
    image::save_buffer(path, &pixels, width, height, image::ColorType::Rgba8)
        .expect("failed to write wall PNG");

    println!(
        "wall offscreen: {}x{}, {} terminal(s), {} frame(s) in {:.2?}",
        width,
        height,
        frame.terminals.len(),
        frames,
        t0.elapsed(),
    );
    println!("wrote {}", path.display());
}

/// CLI driver for `--wall-test-pattern --screenshot OUT.png` (three terminals + full D3 chrome).
pub fn render_test_pattern_offscreen(
    ctx: &GpuContext,
    emoji_sheet: &Path,
    path: &Path,
    frames: u32,
    zoom_multiplier: f32,
) {
    let mut renderer = WallRenderer::new(
        &ctx.device,
        &ctx.queue,
        emoji_sheet,
        wgpu::TextureFormat::Rgba8UnormSrgb,
        WallStyle::default(),
    );
    let placed = crate::wall::test_pattern::build_overlapping_test_pattern(renderer.metrics());
    let draws: Vec<TerminalDraw<'_>> = placed
        .iter()
        .map(|t| TerminalDraw {
            id: t.id,
            screen: &t.screen,
            position: t.position,
            z: t.z,
            scale: t.scale,
            focused: t.focused,
            panel_opacity: None,
            border_color: t.border_color,
            selection: t.selection,
            hover_link: None,
            square_top: false,
            frame_size: None,
        })
        .collect();

    let pad = renderer.style().panel_padding;
    let metrics = renderer.metrics();
    let infos: Vec<crate::wall::test_pattern::ChromeTerminalInfo<'_>> = placed
        .iter()
        .map(|t| crate::wall::test_pattern::ChromeTerminalInfo {
            id: t.id,
            title: &t.title,
            cols: t.screen.cols,
            rows: t.screen.rows,
            position: t.position,
            z: t.z,
            scale: t.scale,
            focused: t.focused,
        })
        .collect();

    let vp = (crate::OFFSCREEN_WIDTH, crate::OFFSCREEN_HEIGHT);
    let family = renderer.font_family();
    // Two-pass framing: first estimate zoom from rough bounds, then build chrome at that
    // zoom and frame the exact union of terminals + group header + lasso + drop + map label.
    let probe = crate::wall::test_pattern::build_test_pattern_chrome(
        metrics,
        renderer.glyphs_mut().atlas_mut(),
        family,
        pad,
        20.0,
        &infos,
    );
    let mut camera = WallCamera::frame_rect(probe.chrome_bounds, vp, 1.08);
    let fitted = crate::wall::test_pattern::build_test_pattern_chrome(
        metrics,
        renderer.glyphs_mut().atlas_mut(),
        family,
        pad,
        camera.zoom,
        &infos,
    );
    camera = WallCamera::frame_rect(fitted.chrome_bounds, vp, 1.08);
    if zoom_multiplier > 0.0 && zoom_multiplier.is_finite() {
        camera.zoom *= zoom_multiplier;
    }
    let chrome = crate::wall::test_pattern::build_test_pattern_chrome(
        metrics,
        renderer.glyphs_mut().atlas_mut(),
        family,
        pad,
        camera.zoom,
        &infos,
    );
    let frame = WallFrame {
        paper: Some(&chrome.paper),
        terminals: &draws,
        shapes: &chrome.shapes,
        labels: &chrome.labels,
    };
    render_wall_to_png(ctx, &mut renderer, &camera, &frame, vp, frames, path);
}

/// CLI driver for `--wall-chrome-pattern --screenshot OUT.png` (exercises every
/// builder and state in [`crate::wall::chrome`]).
pub fn render_chrome_pattern_offscreen(
    ctx: &GpuContext,
    emoji_sheet: &Path,
    path: &Path,
    frames: u32,
    zoom_multiplier: f32,
) {
    let mut renderer = WallRenderer::new(
        &ctx.device,
        &ctx.queue,
        emoji_sheet,
        wgpu::TextureFormat::Rgba8UnormSrgb,
        WallStyle::default(),
    );
    let placed = crate::wall::chrome::build_chrome_pattern_terminals(renderer.metrics());
    let draws: Vec<TerminalDraw<'_>> = placed
        .iter()
        .map(|t| TerminalDraw {
            id: t.id,
            screen: &t.screen,
            position: t.position,
            z: t.z,
            scale: t.scale,
            focused: t.focused,
            panel_opacity: None,
            border_color: t.border_color,
            selection: t.selection,
            hover_link: None,
            square_top: false,
            frame_size: None,
        })
        .collect();

    let pad = renderer.style().panel_padding;
    let metrics = renderer.metrics();
    let vp = (crate::OFFSCREEN_WIDTH, crate::OFFSCREEN_HEIGHT);
    let family = renderer.font_family();

    let probe_cam = WallCamera::new(Vec2::ZERO, 20.0);
    let probe = {
        let mut fonts = crate::wall::chrome::ChromeFonts::new(
            metrics,
            renderer.glyphs_mut().atlas_mut(),
            family,
        );
        crate::wall::chrome::build_chrome_pattern_scene(
            &mut fonts, pad, probe_cam, vp, 1.0, &placed,
        )
    };
    let mut camera = WallCamera::frame_rect(probe.chrome_bounds, vp, 1.06);
    let fitted = {
        let mut fonts = crate::wall::chrome::ChromeFonts::new(
            metrics,
            renderer.glyphs_mut().atlas_mut(),
            family,
        );
        crate::wall::chrome::build_chrome_pattern_scene(&mut fonts, pad, camera, vp, 1.0, &placed)
    };
    camera = WallCamera::frame_rect(fitted.chrome_bounds, vp, 1.06);
    if zoom_multiplier > 0.0 && zoom_multiplier.is_finite() {
        camera.zoom = (camera.zoom * zoom_multiplier)
            .clamp(crate::wall::camera::MIN_ZOOM, crate::wall::camera::MAX_ZOOM);
    }
    let chrome = {
        let mut fonts = crate::wall::chrome::ChromeFonts::new(
            metrics,
            renderer.glyphs_mut().atlas_mut(),
            family,
        );
        crate::wall::chrome::build_chrome_pattern_scene(&mut fonts, pad, camera, vp, 1.0, &placed)
    };
    let frame = WallFrame {
        paper: Some(&chrome.paper),
        terminals: &draws,
        shapes: &chrome.shapes,
        labels: &chrome.labels,
    };
    render_wall_to_png(ctx, &mut renderer, &camera, &frame, vp, frames, path);
}

/// CLI driver for `--wall-replay FILE [--wall-size COLSxROWS] --screenshot OUT.png`.
#[expect(
    clippy::too_many_arguments,
    reason = "CLI entry point forwarding decoded replay parameters directly to the wall renderer"
)]
pub fn render_replay_offscreen(
    ctx: &GpuContext,
    bytes: &[u8],
    cols: u16,
    rows: u16,
    emoji_sheet: &Path,
    path: &Path,
    frames: u32,
    zoom_multiplier: f32,
) {
    let screen = replay_screen(bytes, cols, rows);
    let mut renderer = WallRenderer::new(
        &ctx.device,
        &ctx.queue,
        emoji_sheet,
        wgpu::TextureFormat::Rgba8UnormSrgb,
        WallStyle::default(),
    );

    let position = Vec2::ZERO;
    let draws = [TerminalDraw {
        id: 1,
        screen: &screen,
        position,
        z: 2.0,
        scale: 1.0,
        focused: true,
        panel_opacity: None,
        border_color: None,
        selection: None,
        hover_link: None,
        square_top: false,
        frame_size: None,
    }];

    let pad = renderer.style().panel_padding;
    let bounds = renderer
        .metrics()
        .panel_rect(position, screen.cols, screen.rows, pad);
    let mut camera = WallCamera::frame_rect(
        bounds,
        (crate::OFFSCREEN_WIDTH, crate::OFFSCREEN_HEIGHT),
        1.06,
    );
    if zoom_multiplier > 0.0 && zoom_multiplier.is_finite() {
        camera.zoom *= zoom_multiplier;
    }

    render_wall_to_png(
        ctx,
        &mut renderer,
        &camera,
        &WallFrame {
            terminals: &draws,
            ..Default::default()
        },
        (crate::OFFSCREEN_WIDTH, crate::OFFSCREEN_HEIGHT),
        frames,
        path,
    );
}
