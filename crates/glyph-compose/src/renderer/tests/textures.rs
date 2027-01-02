//! Texture uploads (`PixelFrame`, `PixelBatch`), `src_rect` cropping, validation, and 2-plane NV12.

use super::*;

#[test]
fn upload_pixel_frame_premultiplied_alpha_decodes_linearly_not_darkened() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

    // 50% alpha white premultiplied in sRGB space: (1.0 * 0.5) => [128, 128, 128, 128].
    // Correct linear blend over black is 0.5 linear (~188 sRGB), whereas hardware UnormSrgb
    // decode of premultiplied bytes produces decode(0.5) = 0.214 linear (~128 sRGB).
    let frame_px = glyph_port::PixelFrame {
        width: 32,
        height: 32,
        stride: 32 * 4,
        format: glyph_port::PixelFormat::Bgra8,
        premultiplied: true,
        data: [128u8, 128, 128, 128].repeat(32 * 32),
    };
    assert!(comp.upload_pixel_frame(&gpu, 101, &frame_px));

    let slab = Transform3D::from_translation(Vec3::new(0.0, 0.0, 0.0));
    let bounds = Bounds3D::flat(200.0, 200.0);
    let windows = [WindowDraw {
        id: WindowId(101),
        transform: slab,
        bounds,
        clip: None,
        focused: false,
        urgent: false,
        floating: false,
        kill_arm_progress: 0.0,
        opacity: 1.0,
        title_bar: None,
        content: WindowContent::Texture {
            texture_id: 101,
            size_px: (32, 32),
            expect_px: (32, 32),
            premultiplied: true,
            src_rect: None,
        },
        overlays: &[],
        glyph_mode: None,
    }];
    let cam = ortho_camera();
    let compose_frame = ComposeFrame {
        output_id: OutputId(1),
        camera: cam,
        clear_color: [0.0, 0.0, 0.0, 1.0],
        windows: &windows,
        hud_layers: &[],
        drag_hint: None,
        glyph_mode: None,
    };
    let buf = comp.render_to_rgba(&gpu, W, H, &compose_frame);
    let (gx, gy) = slab_px(&cam, slab, Vec2::new(100.0, 100.0));
    let c = pixel(&buf, gx, gy);
    assert!(
        c[0] >= 175 && c[0] <= 200 && c[1] >= 175 && c[2] >= 175,
        "premultiplied 50%-alpha white over black must decode to ~188 sRGB (0.5 linear), got {c:?}"
    );
}

/// A 64x64 texture of four 32x32 quadrants: red top-left, green top-right, blue bottom-left,
/// yellow bottom-right (uploaded as an opaque BGRA pixel frame).
fn upload_quadrants(comp: &mut StageCompositor, gpu: &GpuContext, id: u64) {
    let mut data = Vec::with_capacity(64 * 64 * 4);
    for y in 0..64 {
        for x in 0..64 {
            let bgra: [u8; 4] = match (x < 32, y < 32) {
                (true, true) => [0, 0, 255, 255],
                (false, true) => [0, 255, 0, 255],
                (true, false) => [255, 0, 0, 255],
                (false, false) => [0, 255, 255, 255],
            };
            data.extend_from_slice(&bgra);
        }
    }
    let frame = glyph_port::PixelFrame {
        width: 64,
        height: 64,
        stride: 64 * 4,
        format: glyph_port::PixelFormat::Bgra8,
        premultiplied: false,
        data,
    };
    assert!(comp.upload_pixel_frame(gpu, id, &frame));
}

/// Pure green, red, blue or yellow within `tol` of each channel.
fn assert_rgb(got: [u8; 4], want: [u8; 3], what: &str) {
    let tol = 6;
    assert!(
        got[0].abs_diff(want[0]) <= tol
            && got[1].abs_diff(want[1]) <= tol
            && got[2].abs_diff(want[2]) <= tol,
        "{what}: got {got:?}, want {want:?}"
    );
}

fn render_one(comp: &mut StageCompositor, gpu: &GpuContext, window: WindowDraw<'_>) -> Vec<u8> {
    let windows = [window];
    let frame = ComposeFrame {
        output_id: OutputId(1),
        camera: ortho_camera(),
        clear_color: [0.0, 0.0, 0.0, 1.0],
        windows: &windows,
        hud_layers: &[],
        drag_hint: None,
        glyph_mode: None,
    };
    comp.render_to_rgba(gpu, W, H, &frame)
}

#[test]
fn gpu_texture_src_rect_shows_only_the_cropped_quadrant() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    upload_quadrants(&mut comp, &gpu, 201);
    let cam = ortho_camera();
    let slab = Transform3D::from_translation(Vec3::new(40.0, -40.0, 0.0));
    let bounds = Bounds3D::flat(200.0, 160.0);
    let window = |expect_px: (u32, u32), src_rect: Option<[f32; 4]>| WindowDraw {
        id: WindowId(201),
        transform: slab,
        bounds,
        clip: None,
        focused: false,
        urgent: false,
        floating: false,
        kill_arm_progress: 0.0,
        opacity: 1.0,
        title_bar: None,
        content: WindowContent::Texture {
            texture_id: 201,
            size_px: (64, 64),
            expect_px,
            premultiplied: false,
            src_rect,
        },
        overlays: &[],
        glyph_mode: None,
    };
    let at = |buf: &[u8], x: f32, y: f32| {
        let (px, py) = slab_px(&cam, slab, Vec2::new(x, y));
        pixel(buf, px, py)
    };
    const GREEN: [u8; 3] = [0, 255, 0];

    // The top-right quadrant stretched across the slab (expect_px == the crop's size): green.
    let buf = render_one(
        &mut comp,
        &gpu,
        window((32, 32), Some([32.0, 0.0, 32.0, 32.0])),
    );
    dump("src-rect-texture", &buf);
    assert_rgb(at(&buf, 100.0, 80.0), GREEN, "centre");
    assert_rgb(at(&buf, 20.0, 20.0), GREEN, "near the top-left");
    assert_rgb(at(&buf, 180.0, 140.0), GREEN, "near the bottom-right");

    // A 2x2-texel crop at the quadrant's corner next to red (left) and yellow (below),
    // stretched 100x: linear filtering would mix red into the left quarter and yellow into the
    // bottom quarter; the half-texel clamp keeps both out.
    let buf = render_one(
        &mut comp,
        &gpu,
        window((2, 2), Some([32.0, 30.0, 2.0, 2.0])),
    );
    assert_rgb(at(&buf, 10.0, 80.0), GREEN, "left quarter, next to red");
    assert_rgb(
        at(&buf, 100.0, 150.0),
        GREEN,
        "bottom quarter, next to yellow",
    );

    // Anchored: the slab shows 64x64 texels at the crop's scale, so the 32x32 crop covers its
    // top-left quarter 1:1 and the rest is the margin panel, never stretched texture.
    let buf = render_one(
        &mut comp,
        &gpu,
        window((64, 64), Some([32.0, 0.0, 32.0, 32.0])),
    );
    assert_rgb(at(&buf, 50.0, 40.0), GREEN, "anchored crop");
    let margin = at(&buf, 150.0, 120.0);
    assert!(margin[1] < 100 && margin[0] < 100, "margin {margin:?}");

    // Shrunk stale frame (`expect_px < src.zw`): a 64x64 4-quadrant crop drawn into a slab
    // expecting only 32x32 texels must trim to the top-left 32x32 (pure RED across the whole
    // slab), never squashing GREEN/BLUE/YELLOW into the shrunken rect.
    let buf = render_one(
        &mut comp,
        &gpu,
        window((32, 32), Some([0.0, 0.0, 64.0, 64.0])),
    );
    assert_rgb(at(&buf, 40.0, 40.0), [255, 0, 0], "shrunk crop top-left");
    assert_rgb(
        at(&buf, 160.0, 120.0),
        [255, 0, 0],
        "shrunk crop bottom-right stays RED (no squash)",
    );

    // Without a crop the full texture shows, as before: red at the top-left.
    let buf = render_one(&mut comp, &gpu, window((64, 64), None));
    assert_rgb(at(&buf, 40.0, 40.0), [255, 0, 0], "uncropped top-left");
    assert_rgb(
        at(&buf, 150.0, 120.0),
        [255, 255, 0],
        "uncropped bottom-right",
    );
}

#[test]
fn gpu_overlay_src_rect_stretches_the_cropped_quadrant_to_its_logical_size() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    upload_quadrants(&mut comp, &gpu, 202);
    let cam = ortho_camera();
    let slab = Transform3D::from_translation(Vec3::new(40.0, -40.0, 0.0));
    let bounds = Bounds3D::flat(240.0, 200.0);
    let overlay = |src_rect: Option<[f32; 4]>| SurfaceOverlay {
        texture_id: 202,
        offset: (20.0, 30.0),
        size: (160.0, 120.0),
        size_px: (64, 64),
        src_rect,
        premultiplied: false,
        clipped_to_parent: true,
        z_order: 1,
    };
    let draw = |comp: &mut StageCompositor, ov: &[SurfaceOverlay]| {
        render_one(
            comp,
            &gpu,
            WindowDraw {
                id: WindowId(202),
                transform: slab,
                bounds,
                clip: Some(ClipBox::from_slab(slab, bounds)),
                focused: false,
                urgent: false,
                floating: false,
                kill_arm_progress: 0.0,
                opacity: 1.0,
                title_bar: None,
                content: WindowContent::Placeholder {
                    color: [0.1, 0.1, 0.1, 1.0],
                    label: "",
                },
                overlays: ov,
                glyph_mode: None,
            },
        )
    };
    let at = |buf: &[u8], x: f32, y: f32| {
        let (px, py) = slab_px(&cam, slab, Vec2::new(x, y));
        pixel(buf, px, py)
    };
    const BLUE: [u8; 3] = [0, 0, 255];

    let buf = draw(&mut comp, &[overlay(Some([0.0, 32.0, 32.0, 32.0]))]);
    dump("src-rect-overlay", &buf);
    assert_eq!(comp.stats().missing_textures, 0);
    // Overlay centre (content-local 20 + 80, 30 + 60) and its edges: blue only (the 32 texels
    // stretched to 160x120, so a bleed would reach several px in from the yellow and red sides).
    assert_rgb(at(&buf, 100.0, 90.0), BLUE, "overlay centre");
    assert_rgb(at(&buf, 178.0, 90.0), BLUE, "right edge, next to yellow");
    assert_rgb(at(&buf, 100.0, 31.0), BLUE, "top edge, next to red");
    // Outside the overlay: not blue.
    let outside = at(&buf, 200.0, 170.0);
    assert!(outside[2] < 100, "outside the overlay {outside:?}");

    // Without a crop the whole texture is stretched to the overlay: four quadrants.
    let buf = draw(&mut comp, &[overlay(None)]);
    assert_rgb(
        at(&buf, 60.0, 60.0),
        [255, 0, 0],
        "uncropped overlay top-left",
    );
    assert_rgb(
        at(&buf, 140.0, 120.0),
        [255, 255, 0],
        "uncropped overlay bottom-right",
    );
}

/// Phase 2c Check (4) — GPU compositor half:
/// Verifies `StageCompositor::upload_pixel_batch` shares `TextureEncoding::SrgbValues` parity,
/// uploads multi-rect patches atomically at non-zero origins (including unaligned strides via
/// `Queue::write_texture`), rejects out-of-bounds rects atomically (rect 1 untouched when rect 2
/// is out of bounds), rejects patches against `owned.imported == true` without modifying pixels,
/// and cleanly reallocates an owned texture when a `FULL_FRAME` replaces an imported texture.
#[test]
fn upload_pixel_batch_atomic_rects_srgb_parity_and_imported_rejection() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    let cam = ortho_camera();
    let slab = Transform3D::from_translation(Vec3::new(0.0, 0.0, 0.0));
    let bounds = Bounds3D::flat(200.0, 200.0);

    let draw_tex = |comp: &mut StageCompositor, id: u64, size: (u32, u32), premul: bool| {
        render_one(
            comp,
            &gpu,
            WindowDraw {
                id: WindowId(id),
                transform: slab,
                bounds,
                clip: None,
                focused: false,
                urgent: false,
                floating: false,
                kill_arm_progress: 0.0,
                opacity: 1.0,
                title_bar: None,
                content: WindowContent::Texture {
                    texture_id: id,
                    size_px: size,
                    expect_px: size,
                    premultiplied: premul,
                    src_rect: None,
                },
                overlays: &[],
                glyph_mode: None,
            },
        )
    };

    // 1. Patch without existing texture must fail cleanly.
    let no_backing = glyph_port::PixelBatch {
        layer: 0,
        batch_seq: 1,
        surface_gen: 1,
        width: 64,
        height: 64,
        scale_fp8: 256,
        format: glyph_port::PixelFormat::Bgra8,
        color_space: glyph_port::ColorSpace::Srgb,
        premultiplied: true,
        full_frame: false,
        ack_configure: None,
        rects: vec![glyph_port::PixelRectUpdate {
            x: 0,
            y: 0,
            width: 8,
            height: 8,
            stride: 8 * 4,
            data: [0, 0, 255, 255].repeat(8 * 8),
        }],
    };
    assert!(!comp.upload_pixel_batch(&gpu, 810, &no_backing));

    // 2. FULL_FRAME premultiplied 50%-alpha white matches upload_pixel_frame TextureEncoding::SrgbValues.
    let full_premul = glyph_port::PixelBatch {
        layer: 0,
        batch_seq: 1,
        surface_gen: 1,
        width: 64,
        height: 64,
        scale_fp8: 256,
        format: glyph_port::PixelFormat::Bgra8,
        color_space: glyph_port::ColorSpace::Srgb,
        premultiplied: true,
        full_frame: true,
        ack_configure: None,
        rects: vec![glyph_port::PixelRectUpdate {
            x: 0,
            y: 0,
            width: 64,
            height: 64,
            stride: 64 * 4,
            data: [128u8, 128, 128, 128].repeat(64 * 64),
        }],
    };
    assert!(comp.upload_pixel_batch(&gpu, 810, &full_premul));
    let buf = draw_tex(&mut comp, 810, (64, 64), true);
    let (cx, cy) = slab_px(&cam, slab, Vec2::new(100.0, 100.0));
    let c = pixel(&buf, cx, cy);
    assert!(
        c[0] >= 175 && c[0] <= 200 && c[1] >= 175 && c[2] >= 175,
        "upload_pixel_batch premul sRGB must match upload_pixel_frame (~188), got {c:?}"
    );

    // 3. Multi-rect dirty patch (4 quadrants: red, green, blue, yellow) with non-256-aligned stride.
    let patch_4 = glyph_port::PixelBatch {
        layer: 0,
        batch_seq: 2,
        surface_gen: 1,
        width: 64,
        height: 64,
        scale_fp8: 256,
        format: glyph_port::PixelFormat::Bgra8,
        color_space: glyph_port::ColorSpace::Srgb,
        premultiplied: true,
        full_frame: false,
        ack_configure: None,
        rects: vec![
            glyph_port::PixelRectUpdate {
                x: 0,
                y: 0,
                width: 30, // 120 bytes/row (not 256-aligned!)
                height: 30,
                stride: 30 * 4,
                data: [0, 0, 255, 255].repeat(30 * 30), // red (BGRA)
            },
            glyph_port::PixelRectUpdate {
                x: 34,
                y: 0,
                width: 30,
                height: 30,
                stride: 30 * 4,
                data: [0, 255, 0, 255].repeat(30 * 30), // green
            },
            glyph_port::PixelRectUpdate {
                x: 0,
                y: 34,
                width: 30,
                height: 30,
                stride: 30 * 4,
                data: [255, 0, 0, 255].repeat(30 * 30), // blue
            },
            glyph_port::PixelRectUpdate {
                x: 34,
                y: 34,
                width: 30,
                height: 30,
                stride: 30 * 4,
                data: [0, 255, 255, 255].repeat(30 * 30), // yellow
            },
        ],
    };
    assert!(comp.upload_pixel_batch(&gpu, 810, &patch_4));
    let buf4 = draw_tex(&mut comp, 810, (64, 64), true);
    let (tlx, tly) = slab_px(&cam, slab, Vec2::new(40.0, 40.0));
    let (trx, try_) = slab_px(&cam, slab, Vec2::new(160.0, 40.0));
    let (blx, bly) = slab_px(&cam, slab, Vec2::new(40.0, 160.0));
    let (brx, bry) = slab_px(&cam, slab, Vec2::new(160.0, 160.0));
    assert_rgb(pixel(&buf4, tlx, tly), [255, 0, 0], "top-left red");
    assert_rgb(pixel(&buf4, trx, try_), [0, 255, 0], "top-right green");
    assert_rgb(pixel(&buf4, blx, bly), [0, 0, 255], "bottom-left blue");
    assert_rgb(pixel(&buf4, brx, bry), [255, 255, 0], "bottom-right yellow");

    // 4. Atomic out-of-bounds rejection: rect #1 is valid (cyan over top-left red), rect #2 is OOB.
    //    Entire batch MUST fail and top-left MUST remain red (zero partial upload!).
    let oob_atomic = glyph_port::PixelBatch {
        layer: 0,
        batch_seq: 3,
        surface_gen: 1,
        width: 64,
        height: 64,
        scale_fp8: 256,
        format: glyph_port::PixelFormat::Bgra8,
        color_space: glyph_port::ColorSpace::Srgb,
        premultiplied: true,
        full_frame: false,
        ack_configure: None,
        rects: vec![
            glyph_port::PixelRectUpdate {
                x: 0,
                y: 0,
                width: 30,
                height: 30,
                stride: 30 * 4,
                data: [255, 255, 0, 255].repeat(30 * 30), // cyan
            },
            glyph_port::PixelRectUpdate {
                x: 60,
                y: 0,
                width: 8, // 60 + 8 = 68 > 64 -> OOB!
                height: 8,
                stride: 8 * 4,
                data: [255, 255, 255, 255].repeat(64),
            },
        ],
    };
    assert!(
        !comp.upload_pixel_batch(&gpu, 810, &oob_atomic),
        "out-of-bounds rect #2 must reject entire batch"
    );
    let buf_after_oob = draw_tex(&mut comp, 810, (64, 64), true);
    assert_rgb(
        pixel(&buf_after_oob, tlx, tly),
        [255, 0, 0],
        "atomic OOB rejection must leave rect #1 (red) untouched",
    );

    // 5. `owned.imported == true`: patch MUST be rejected atomically without modifying pixels,
    //    while `FULL_FRAME` cleanly reallocates an owned (`imported == false`) texture.
    comp.textures.owned.get_mut(&810).expect("owned").imported = true;
    let patch_on_imported = glyph_port::PixelBatch {
        layer: 0,
        batch_seq: 4,
        surface_gen: 1,
        width: 64,
        height: 64,
        scale_fp8: 256,
        format: glyph_port::PixelFormat::Bgra8,
        color_space: glyph_port::ColorSpace::Srgb,
        premultiplied: true,
        full_frame: false,
        ack_configure: None,
        rects: vec![glyph_port::PixelRectUpdate {
            x: 0,
            y: 0,
            width: 30,
            height: 30,
            stride: 30 * 4,
            data: [255, 255, 255, 255].repeat(30 * 30),
        }],
    };
    assert!(
        !comp.upload_pixel_batch(&gpu, 810, &patch_on_imported),
        "patch against owned.imported == true must be rejected"
    );
    let buf_imported = draw_tex(&mut comp, 810, (64, 64), true);
    assert_rgb(
        pixel(&buf_imported, tlx, tly),
        [255, 0, 0],
        "rejected patch on imported texture must leave pixels untouched",
    );

    // FULL_FRAME transitions cleanly from imported -> owned (and resizes to 128x128).
    let full_replaces_imported = glyph_port::PixelBatch {
        layer: 0,
        batch_seq: 5,
        surface_gen: 2,
        width: 128,
        height: 128,
        scale_fp8: 512,
        format: glyph_port::PixelFormat::Bgra8,
        color_space: glyph_port::ColorSpace::Srgb,
        premultiplied: false,
        full_frame: true,
        ack_configure: None,
        rects: vec![glyph_port::PixelRectUpdate {
            x: 0,
            y: 0,
            width: 128,
            height: 128,
            stride: 128 * 4,
            data: [0, 255, 0, 255].repeat(128 * 128), // solid green
        }],
    };
    assert!(comp.upload_pixel_batch(&gpu, 810, &full_replaces_imported));
    assert!(!comp.textures.owned[&810].imported);
    assert_eq!(
        (
            comp.textures.owned[&810].width,
            comp.textures.owned[&810].height
        ),
        (128, 128)
    );
    let buf_replaced = draw_tex(&mut comp, 810, (128, 128), false);
    assert_rgb(
        pixel(&buf_replaced, cx, cy),
        [0, 255, 0],
        "FULL_FRAME replacing imported texture must render green",
    );
}

/// Independent ITU-R BT.709 RGB -> NV12 (Y, Cb, Cr) forward encoder for GPU shader verification.
fn rgb_to_bt709_ycbcr(rgb: [u8; 3], full_range: bool) -> (u8, u8, u8) {
    let r = f64::from(rgb[0]) / 255.0;
    let g = f64::from(rgb[1]) / 255.0;
    let b = f64::from(rgb[2]) / 255.0;
    let y_f = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    let cb_f = (b - y_f) / 1.8556;
    let cr_f = (r - y_f) / 1.5748;
    let (y, cb, cr) = if full_range {
        (255.0 * y_f, 128.0 + 255.0 * cb_f, 128.0 + 255.0 * cr_f)
    } else {
        (
            16.0 + 219.0 * y_f,
            128.0 + 224.0 * cb_f,
            128.0 + 224.0 * cr_f,
        )
    };
    (
        y.round().clamp(0.0, 255.0) as u8,
        cb.round().clamp(0.0, 255.0) as u8,
        cr.round().clamp(0.0, 255.0) as u8,
    )
}

fn build_nv12_quadrants(
    w: u32,
    h: u32,
    colors: [[u8; 3]; 4],
    full_range: bool,
) -> (Vec<u8>, Vec<u8>) {
    let mut y_plane = vec![0u8; (w * h) as usize];
    let uv_w = w / 2;
    let uv_h = h / 2;
    let mut uv_plane = vec![0u8; (uv_w * uv_h * 2) as usize];
    let quad_of = |x: u32, y: u32| -> usize {
        let right = usize::from(x >= w / 2);
        let bottom = usize::from(y >= h / 2);
        bottom * 2 + right
    };
    for y in 0..h {
        for x in 0..w {
            let (yv, _, _) = rgb_to_bt709_ycbcr(colors[quad_of(x, y)], full_range);
            y_plane[(y * w + x) as usize] = yv;
        }
    }
    for cy in 0..uv_h {
        for cx in 0..uv_w {
            let (_, cb, cr) = rgb_to_bt709_ycbcr(colors[quad_of(cx * 2, cy * 2)], full_range);
            let idx = ((cy * uv_w + cx) * 2) as usize;
            uv_plane[idx] = cb;
            uv_plane[idx + 1] = cr;
        }
    }
    (y_plane, uv_plane)
}

/// Phase 3a — `stage_quad_nv12.wgsl` 2-plane `R8Unorm` + `Rg8Unorm` GPU render pixel-readback test:
/// Verifies both BT.709 limited/video range and BT.709 full range via `upload_nv12_frame`,
/// external zero-copy plane views via `register_nv12_planes`, exact `memory_stats` accounting,
/// and odd-dimension rejection.
#[test]
fn stage_quad_nv12_bt709_limited_full_and_external_planes_render_accurately() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    let cam = ortho_camera();
    let slab = Transform3D::from_translation(Vec3::new(0.0, 0.0, 0.0));
    let bounds = Bounds3D::flat(200.0, 200.0);

    let draw_nv12 = |comp: &mut StageCompositor, id: u64, size: (u32, u32)| {
        render_one(
            comp,
            &gpu,
            WindowDraw {
                id: WindowId(id),
                transform: slab,
                bounds,
                clip: None,
                focused: false,
                urgent: false,
                floating: false,
                kill_arm_progress: 0.0,
                opacity: 1.0,
                title_bar: None,
                content: WindowContent::Texture {
                    texture_id: id,
                    size_px: size,
                    expect_px: size,
                    premultiplied: false,
                    src_rect: None,
                },
                overlays: &[],
                glyph_mode: None,
            },
        )
    };

    // Odd dimensions must be rejected cleanly.
    assert!(!comp.upload_nv12_frame(
        &gpu,
        920,
        63,
        64,
        &[0u8; 63 * 64],
        63,
        &[128u8; 64 * 32],
        64,
        Nv12ColorRange::Limited,
    ));

    let (tlx, tly) = slab_px(&cam, slab, Vec2::new(40.0, 40.0));
    let (trx, try_) = slab_px(&cam, slab, Vec2::new(160.0, 40.0));
    let (blx, bly) = slab_px(&cam, slab, Vec2::new(40.0, 160.0));
    let (brx, bry) = slab_px(&cam, slab, Vec2::new(160.0, 160.0));

    // 1. BT.709 Limited range (video standard): Red, Green, Blue, White.
    let limited_colors = [[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 255]];
    let (y_lim, uv_lim) = build_nv12_quadrants(64, 64, limited_colors, false);
    assert!(comp.upload_nv12_frame(
        &gpu,
        920,
        64,
        64,
        &y_lim,
        64,
        &uv_lim,
        64,
        Nv12ColorRange::Limited,
    ));
    let mem = comp.gpu_memory_stats();
    assert_eq!(
        mem.owned_texture_bytes,
        64 * 64 + 32 * 32 * 2,
        "NV12 memory accounting should be Y (W*H) + UV (W/2 * H/2 * 2): {mem:?}"
    );
    let buf_lim = draw_nv12(&mut comp, 920, (64, 64));
    assert_rgb(pixel(&buf_lim, tlx, tly), [255, 0, 0], "NV12 limited red");
    assert_rgb(
        pixel(&buf_lim, trx, try_),
        [0, 255, 0],
        "NV12 limited green",
    );
    assert_rgb(pixel(&buf_lim, blx, bly), [0, 0, 255], "NV12 limited blue");
    assert_rgb(
        pixel(&buf_lim, brx, bry),
        [255, 255, 255],
        "NV12 limited white",
    );

    // 2. BT.709 Full range (PC range): Yellow, Cyan, Magenta, Mid-Gray.
    let full_colors = [[255, 255, 0], [0, 255, 255], [255, 0, 255], [128, 128, 128]];
    let (y_full, uv_full) = build_nv12_quadrants(64, 64, full_colors, true);
    assert!(comp.upload_nv12_frame(
        &gpu,
        920,
        64,
        64,
        &y_full,
        64,
        &uv_full,
        64,
        Nv12ColorRange::Full,
    ));
    let buf_full = draw_nv12(&mut comp, 920, (64, 64));
    assert_rgb(
        pixel(&buf_full, tlx, tly),
        [255, 255, 0],
        "NV12 full yellow",
    );
    assert_rgb(pixel(&buf_full, trx, try_), [0, 255, 255], "NV12 full cyan");
    assert_rgb(
        pixel(&buf_full, blx, bly),
        [255, 0, 255],
        "NV12 full magenta",
    );
    assert_rgb(
        pixel(&buf_full, brx, bry),
        [128, 128, 128],
        "NV12 full mid-gray",
    );

    // 3. External 2-plane registration (`register_nv12_planes`, matching Vulkan NV12 Plane0/Plane1
    //    or macOS IOSurface plane views): Black, Orange, Teal, White.
    let ext_colors = [[0, 0, 0], [240, 120, 20], [20, 180, 160], [255, 255, 255]];
    let (y_ext, uv_ext) = build_nv12_quadrants(64, 64, ext_colors, false);
    let y_tex = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("ext nv12 y"),
        size: wgpu::Extent3d {
            width: 64,
            height: 64,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::R8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let uv_tex = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("ext nv12 uv"),
        size: wgpu::Extent3d {
            width: 32,
            height: 32,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rg8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    gpu.queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &y_tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &y_ext,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(64),
            rows_per_image: Some(64),
        },
        wgpu::Extent3d {
            width: 64,
            height: 64,
            depth_or_array_layers: 1,
        },
    );
    gpu.queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &uv_tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &uv_ext,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(64),
            rows_per_image: Some(32),
        },
        wgpu::Extent3d {
            width: 32,
            height: 32,
            depth_or_array_layers: 1,
        },
    );
    comp.register_nv12_planes(
        921,
        y_tex.create_view(&wgpu::TextureViewDescriptor::default()),
        uv_tex.create_view(&wgpu::TextureViewDescriptor::default()),
        Nv12ColorRange::Limited,
    );
    let buf_ext = draw_nv12(&mut comp, 921, (64, 64));
    assert_rgb(pixel(&buf_ext, tlx, tly), [0, 0, 0], "ext NV12 black");
    assert_rgb(
        pixel(&buf_ext, trx, try_),
        [240, 120, 20],
        "ext NV12 orange",
    );
    assert_rgb(pixel(&buf_ext, blx, bly), [20, 180, 160], "ext NV12 teal");
    assert_rgb(pixel(&buf_ext, brx, bry), [255, 255, 255], "ext NV12 white");
}

#[test]
fn upload_pixel_frame_and_batch_delegate_validation_and_preserve_state_on_rejection() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    let max_dim = gpu.device.limits().max_texture_dimension_2d.max(1);

    let make_frame = |w: u32, h: u32, stride: u32, len: usize| glyph_port::PixelFrame {
        width: w,
        height: h,
        stride,
        format: glyph_port::PixelFormat::Bgra8,
        premultiplied: true,
        data: vec![0x80; len],
    };

    let over_dim = max_dim.saturating_add(1);
    let over_dim_stride = over_dim.saturating_mul(4);
    let over_dim_frame = make_frame(over_dim, 1, over_dim_stride, over_dim_stride as usize);
    // Counterfactual check: valid stride & payload, so rejection is strictly due to `max_dim`.
    assert!(
        over_dim_frame
            .validate(max_dim)
            .expect_err("over_dim frame must fail max_dim check")
            .contains("exceeds"),
        "over_dim frame must fail specifically on max_dim limit"
    );

    // Frame validation rejections leave owned_textures / textures untouched.
    let bad_frames = [
        ("zero width", make_frame(0, 4, 16, 64)),
        ("zero height", make_frame(4, 0, 16, 64)),
        ("over max_dim", over_dim_frame),
        ("short stride", make_frame(4, 4, 12, 64)),
        ("short data", make_frame(4, 4, 16, 63)),
    ];
    for (label, bad) in bad_frames {
        assert!(
            !comp.upload_pixel_frame(&gpu, 930, &bad),
            "upload_pixel_frame must reject {label}"
        );
        assert!(
            !comp.textures.owned.contains_key(&930) && !comp.textures.registered.contains_key(&930),
            "rejected frame ({label}) must not register texture state"
        );
    }

    // Valid padded-stride frame registers texture 930; subsequent invalid frame preserves it.
    let valid_padded = make_frame(4, 3, 20, 60);
    assert!(comp.upload_pixel_frame(&gpu, 930, &valid_padded));
    assert_eq!(
        (
            comp.textures.owned[&930].width,
            comp.textures.owned[&930].height
        ),
        (4, 3)
    );
    assert!(!comp.upload_pixel_frame(&gpu, 930, &make_frame(8, 8, 32, 8 * 8 * 4 - 1)));
    assert_eq!(
        (
            comp.textures.owned[&930].width,
            comp.textures.owned[&930].height
        ),
        (4, 3),
        "rejected resize frame must preserve existing owned texture"
    );

    // Batch validation rejections delegated to PixelBatch::validate leave texture 931 absent.
    let rect = |x: u32, y: u32, w: u32, h: u32| glyph_port::PixelRectUpdate {
        x,
        y,
        width: w,
        height: h,
        stride: w * 4,
        data: vec![0x40; (w * h * 4) as usize],
    };
    let make_batch =
        |full_frame: bool, rects: Vec<glyph_port::PixelRectUpdate>| glyph_port::PixelBatch {
            layer: 0,
            batch_seq: 1,
            surface_gen: 1,
            width: 8,
            height: 8,
            scale_fp8: 256,
            format: glyph_port::PixelFormat::Bgra8,
            color_space: glyph_port::ColorSpace::Srgb,
            premultiplied: true,
            full_frame,
            ack_configure: None,
            rects,
        };

    // Counterfactual `(max_dim + 1) x 1` batch with valid stride and a single full-coverage rect,
    // so rejection is strictly due to `max_dim`.
    let mut over_max = make_batch(true, vec![rect(0, 0, over_dim, 1)]);
    over_max.width = over_dim;
    over_max.height = 1;
    assert!(
        over_max
            .validate(max_dim)
            .expect_err("over_dim batch must fail max_dim check")
            .contains("exceeds"),
        "over_dim batch must fail specifically on max_dim limit"
    );
    let mut zero_scale = make_batch(true, vec![rect(0, 0, 8, 8)]);
    zero_scale.scale_fp8 = 0;
    let mut p3_space = make_batch(true, vec![rect(0, 0, 8, 8)]);
    p3_space.color_space = glyph_port::ColorSpace::DisplayP3;
    let empty_rects = make_batch(true, vec![]);
    let zero_rect = make_batch(false, vec![rect(0, 0, 0, 4)]);
    let incomplete_full = make_batch(true, vec![rect(0, 0, 4, 8)]);
    let mut overflow_rect = make_batch(false, vec![rect(0, 0, 4, 4)]);
    overflow_rect.rects[0].x = u32::MAX;
    let mut short_stride_rect = make_batch(true, vec![rect(0, 0, 8, 8)]);
    short_stride_rect.rects[0].stride = 28;
    let mut short_rect = make_batch(true, vec![rect(0, 0, 8, 8)]);
    short_rect.rects[0].data.pop();

    let bad_batches = [
        ("over max_dim", over_max),
        ("zero scale_fp8", zero_scale),
        ("non-sRGB color space", p3_space),
        ("empty rects", empty_rects),
        ("zero-width rect", zero_rect),
        ("incomplete full_frame coverage", incomplete_full),
        ("u32::MAX rect.x overflow", overflow_rect),
        ("short rect stride", short_stride_rect),
        ("short rect payload", short_rect),
    ];
    for (label, bad) in bad_batches {
        assert!(
            !comp.upload_pixel_batch(&gpu, 931, &bad),
            "upload_pixel_batch must reject {label}"
        );
        assert!(
            !comp.textures.owned.contains_key(&931) && !comp.textures.registered.contains_key(&931),
            "rejected batch ({label}) must not register texture state"
        );
    }

    // Valid multi-rect FULL_FRAME passes zero-Vec coverage check and allocates texture 931.
    let two_half_full = make_batch(true, vec![rect(0, 0, 8, 4), rect(0, 4, 8, 4)]);
    assert!(comp.upload_pixel_batch(&gpu, 931, &two_half_full));
    assert_eq!(
        (
            comp.textures.owned[&931].width,
            comp.textures.owned[&931].height
        ),
        (8, 8)
    );

    // Compose-specific partial-patch invariant: mismatched encoding/premultiplied must reject.
    let mut wrong_encoding = make_batch(false, vec![rect(0, 0, 4, 4)]);
    wrong_encoding.premultiplied = false;
    assert!(
        !comp.upload_pixel_batch(&gpu, 931, &wrong_encoding),
        "partial batch with mismatched premultiplied/encoding must reject"
    );
    let mut wrong_opacity = make_batch(false, vec![rect(0, 0, 4, 4)]);
    wrong_opacity.format = glyph_port::PixelFormat::Xrgb8;
    assert!(
        !comp.upload_pixel_batch(&gpu, 931, &wrong_opacity),
        "partial batch with mismatched force_opaque/format must reject"
    );
}
