//! Headless GPU tests: every one holds `glyph_gpu::gpu::test_device`'s lock for its device.

use super::*;
use glam::{Quat, Vec2, Vec4};
use glyph_ui::{UiDrawList, UiRect, UiText};
use glyph_wm::{Bounds3D, ClipBox, LayerSurfaceId, OutputId, Rect2D, Transform3D};
use term_cells::{rgb, Cell, Screen};

use crate::camera::StageCamera;
use crate::frame::HudLayerDraw;

const W: u32 = 640;
const H: u32 = 400;
const VP: (f32, f32) = (W as f32, H as f32);
const CLEAR: [f32; 4] = [0.02, 0.02, 0.03, 1.0];
const TEXTURE_ID: u64 = 7;
const MAGENTA: [f32; 4] = [1.0, 0.0, 1.0, 1.0];

fn ortho_camera() -> StageCamera {
    StageCamera {
        target: Vec3::new(W as f32 * 0.5, -(H as f32) * 0.5, 0.0),
        ..StageCamera::default()
    }
}

fn perspective_camera() -> StageCamera {
    StageCamera {
        projection: CameraProjection::Perspective,
        target: Vec3::new(W as f32 * 0.5, -(H as f32) * 0.5, 0.0),
        yaw: 0.2,
        pitch: -0.12,
        distance: 760.0,
        ..StageCamera::default()
    }
}

fn pixel(buf: &[u8], x: u32, y: u32) -> [u8; 4] {
    let i = ((y.min(H - 1) * W + x.min(W - 1)) * 4) as usize;
    [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
}

/// Logical pixel where slab-local point `local` (top-left origin, +Y down) of `slab` lands.
fn slab_px(cam: &StageCamera, slab: Transform3D, local: Vec2) -> (u32, u32) {
    let world = slab_model(slab) * Vec4::new(local.x, local.y, 0.0, 1.0);
    let ndc = cam.view_proj(VP).project_point3(world.truncate() / world.w);
    let px = ((ndc.x + 1.0) * 0.5 * VP.0, (1.0 - ndc.y) * 0.5 * VP.1);
    assert!(
        px.0 >= 0.0 && px.0 < VP.0 && px.1 >= 0.0 && px.1 < VP.1,
        "{local} projects off screen: {px:?}"
    );
    (px.0 as u32, px.1 as u32)
}

/// The clear colour (sRGB 0.02, 0.02, 0.03 reads back as about 5, 5, 8).
fn is_clear(p: [u8; 4]) -> bool {
    p[0] < 12 && p[1] < 12 && p[2] < 14
}

/// Pixel ground truth for a person: when the test binary is BUILT with
/// `GLYPH_COMPOSE_DUMP_DIR=<dir>`, each rendered frame is also written there as a PPM.
fn dump(name: &str, buf: &[u8]) {
    let Some(dir) = option_env!("GLYPH_COMPOSE_DUMP_DIR") else {
        return;
    };
    let mut out = format!("P6 {W} {H} 255\n").into_bytes();
    for px in buf.chunks(4) {
        out.extend_from_slice(&px[..3]);
    }
    std::fs::write(format!("{dir}/{name}.ppm"), out).expect("write dump");
}

fn terminal_screen() -> Screen {
    let mut screen = Screen::new(20, 6);
    screen.default_bg = rgb(0x10, 0x14, 0x1c);
    for (col, ch) in "HELLO WORLD".chars().enumerate() {
        let cell = &mut screen.row_mut(0)[col];
        *cell = Cell {
            content: ch as u32,
            fg: rgb(255, 255, 255),
            ..Cell::BLANK
        };
    }
    for cell in &mut screen.row_mut(2)[0..6] {
        cell.bg = rgb(220, 30, 30);
    }
    screen.cursor.visible = false;
    screen
}

fn green_texture(gpu: &GpuContext) -> wgpu::TextureView {
    let size = wgpu::Extent3d {
        width: 64,
        height: 64,
        depth_or_array_layers: 1,
    };
    let tex = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("test slab texture"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8UnormSrgb,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let data: Vec<u8> = std::iter::repeat_n([0u8, 255, 0, 255], 64 * 64)
        .flatten()
        .collect();
    gpu.queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(64 * 4),
            rows_per_image: Some(64),
        },
        size,
    );
    tex.create_view(&Default::default())
}

fn title_bar() -> UiDrawList {
    let mut t = UiDrawList::new(260.0, 22.0);
    t.rects.push(UiRect {
        rect: [0.0, 0.0, 260.0, 22.0],
        fill: [0.16, 0.18, 0.24, 1.0],
        border: [0.0; 4],
        border_width: 0.0,
        radius: 0.0,
        corners: 0,
        z: 0.0,
    });
    t.texts.push(UiText {
        pos: [8.0, 4.0],
        text: "shell".to_owned(),
        color: [1.0; 4],
        font_px: 14.0,
        max_width: None,
        z: 0.1,
    });
    t
}

/// Screen rect of a HUD badge that sits over the terminal window in both cameras.
const BADGE: [f32; 4] = [230.0, 160.0, 50.0, 30.0];

/// A HUD status bar across the bottom, plus a HUD badge drawn over the terminal window.
fn hud_list() -> UiDrawList {
    let mut hud = UiDrawList::new(W as f32, H as f32);
    hud.rects.push(UiRect {
        rect: BADGE,
        fill: MAGENTA,
        border: [0.0; 4],
        border_width: 0.0,
        radius: 0.0,
        corners: 0,
        z: 0.0,
    });
    hud.rects.push(UiRect {
        rect: [0.0, H as f32 - 28.0, W as f32, 28.0],
        fill: MAGENTA,
        border: [0.0; 4],
        border_width: 0.0,
        radius: 0.0,
        corners: 0,
        z: 0.0,
    });
    hud.texts.push(UiText {
        pos: [8.0, H as f32 - 22.0],
        text: "WS 1  STATUS".to_owned(),
        color: [1.0; 4],
        font_px: 16.0,
        max_width: None,
        z: 0.1,
    });
    hud
}

struct Scene {
    term: Transform3D,
    tex: Transform3D,
}

const TERM_BOUNDS: Bounds3D = Bounds3D::flat(260.0, 160.0);
const TEX_BOUNDS: Bounds3D = Bounds3D::flat(240.0, 200.0);
const CELL: (f32, f32) = (12.0, 22.0);

fn scene() -> Scene {
    Scene {
        term: Transform3D::from_translation(Vec3::new(30.0, -40.0, 0.0)),
        tex: Transform3D::from_translation(Vec3::new(340.0, -40.0, 0.0)),
    }
}

/// Terminal + textured quad + HUD status bar render distinct, non-clear pixels in `cam`.
fn assert_full_scene(comp: &mut StageCompositor, gpu: &GpuContext, cam: StageCamera) {
    let screen = terminal_screen();
    let title = title_bar();
    let hud = hud_list();
    let sc = scene();
    let windows = [
        WindowDraw {
            id: WindowId(1),
            transform: sc.term,
            bounds: TERM_BOUNDS,
            clip: Some(ClipBox::from_slab(sc.term, TERM_BOUNDS)),
            focused: true,
            urgent: false,
            opacity: 1.0,
            title_bar: Some(&title),
            content: WindowContent::Terminal {
                screen: &screen,
                cell_size: CELL,
                cursor_visible: false,
            },
            overlays: &[],
        },
        WindowDraw {
            id: WindowId(2),
            transform: sc.tex,
            bounds: TEX_BOUNDS,
            clip: None,
            focused: false,
            urgent: false,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Texture {
                texture_id: TEXTURE_ID,
                size_px: (64, 64),
                // The slab shows 120x100 texels: the 64x64 texture covers its top-left only.
                expect_px: (120, 100),
                premultiplied: false,
                src_rect: None,
            },
            overlays: &[],
        },
    ];
    let hud_layers = [HudLayerDraw {
        layer_id: LayerSurfaceId(1),
        rect: Rect2D::new(0.0, 0.0, W as f32, H as f32),
        draw_list: &hud,
    }];
    let frame = ComposeFrame {
        output_id: OutputId(1),
        camera: cam,
        clear_color: CLEAR,
        windows: &windows,
        hud_layers: &hud_layers,
        drag_hint: None,
    };
    let buf = comp.render_to_rgba(gpu, W, H, &frame);
    let mode = cam.projection;
    dump(&format!("scene-{mode:?}"), &buf);
    let stats = comp.stats();
    assert_eq!(stats.missing_textures, 0);
    assert!(stats.terminal_instances > 0, "{mode:?}: {stats:?}");

    // Terminal: a red cell background on row 2.
    let title_h = title.size.1;
    let red = pixel(
        &buf,
        slab_px(
            &cam,
            sc.term,
            Vec2::new(1.5 * CELL.0, title_h + 2.5 * CELL.1),
        )
        .0,
        slab_px(
            &cam,
            sc.term,
            Vec2::new(1.5 * CELL.0, title_h + 2.5 * CELL.1),
        )
        .1,
    );
    assert!(
        red[0] > 180 && red[1] < 80 && red[2] < 80,
        "{mode:?}: cell bg {red:?}"
    );
    // Terminal: Slug ink of "HELLO" on row 0 — bright pixels, but not a solid block.
    let (x0, y0) = slab_px(&cam, sc.term, Vec2::new(0.0, title_h));
    let (x1, y1) = slab_px(&cam, sc.term, Vec2::new(5.0 * CELL.0, title_h + CELL.1));
    let (mut bright, mut total) = (0, 0);
    for y in y0.min(y1)..y0.max(y1) {
        for x in x0.min(x1)..x0.max(x1) {
            let p = pixel(&buf, x, y);
            total += 1;
            if p[0] > 170 && p[1] > 170 && p[2] > 170 {
                bright += 1;
            }
        }
    }
    assert!(
        bright > total / 12 && bright < total * 2 / 3,
        "{mode:?}: glyph ink {bright}/{total} bright pixels"
    );
    // Terminal panel (row 5, no ink, no fill, clear of the HUD badge): its own background.
    let (px, py) = slab_px(
        &cam,
        sc.term,
        Vec2::new(2.5 * CELL.0, title_h + 5.5 * CELL.1),
    );
    let panel = pixel(&buf, px, py);
    // default_bg 0x10141c, the terminal's own background.
    assert!(
        panel[0].abs_diff(0x10) <= 3
            && panel[1].abs_diff(0x14) <= 3
            && panel[2].abs_diff(0x1c) <= 3,
        "{mode:?}: panel {panel:?}"
    );

    // Textured quad: green where the texture covers (top-left 64/120 x 64/100), margin elsewhere.
    let (gx, gy) = slab_px(&cam, sc.tex, Vec2::new(60.0, 60.0));
    let green = pixel(&buf, gx, gy);
    assert!(
        green[1] > 200 && green[0] < 60 && green[2] < 60,
        "{mode:?}: texture {green:?}"
    );
    let (mx, my) = slab_px(&cam, sc.tex, Vec2::new(200.0, 170.0));
    let margin = pixel(&buf, mx, my);
    assert!(
        margin[1] < 100,
        "{mode:?}: margin is not stretched texture {margin:?}"
    );
    assert!(!is_clear(margin), "{mode:?}: margin panel drawn {margin:?}");

    // HUD status bar: magenta across the bottom, on top of everything.
    let bar = pixel(&buf, W - 20, H - 6);
    assert!(
        bar[0] > 220 && bar[1] < 40 && bar[2] > 220,
        "{mode:?}: HUD bar {bar:?}"
    );
    // The HUD badge wins over the nearer-than-HUD-depth terminal slab: the HUD pass clears depth.
    let (bx, by) = (
        (BADGE[0] + 0.5 * BADGE[2]) as u32,
        (BADGE[1] + 0.5 * BADGE[3]) as u32,
    );
    let under = slab_px(&cam, sc.term, Vec2::ZERO);
    let under_br = slab_px(
        &cam,
        sc.term,
        Vec2::new(TERM_BOUNDS.width, TERM_BOUNDS.height),
    );
    assert!(
        (under.0..under_br.0).contains(&bx) && (under.1..under_br.1).contains(&by),
        "{mode:?}: the badge must overlap the terminal window"
    );
    let badge = pixel(&buf, bx, by);
    assert!(
        badge[0] > 220 && badge[1] < 40 && badge[2] > 220,
        "{mode:?}: HUD badge {badge:?}"
    );
    // HUD text ink inside the bar.
    let mut ink = 0;
    for y in H - 24..H - 6 {
        for x in 8..120 {
            let p = pixel(&buf, x, y);
            if p[1] > 170 {
                ink += 1;
            }
        }
    }
    assert!(ink > 40, "{mode:?}: HUD text ink {ink}");
}

#[test]
fn gpu_terminal_quad_and_hud_render_in_ortho_and_perspective() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    assert!(comp.has_font(), "the repo's bundled fonts load");
    comp.register_texture(TEXTURE_ID, green_texture(&gpu));

    assert_full_scene(&mut comp, &gpu, ortho_camera());
    assert_full_scene(&mut comp, &gpu, perspective_camera());
}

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
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Terminal {
                screen,
                cell_size: CELL,
                cursor_visible: true,
            },
            overlays: &[],
        }];
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: ortho_camera(),
            clear_color: CLEAR,
            windows: &windows,
            hud_layers: &[],
            drag_hint: None,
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

/// A window whose clip box is a square rotated 45° about its centre: the card's centre and
/// points along its axes are drawn, its corners are clipped back to the clear colour.
#[test]
fn gpu_oriented_clip_box_clips_a_card_in_ortho_and_perspective() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    let slab = Transform3D::from_translation(Vec3::new(200.0, -80.0, 0.0));
    let bounds = Bounds3D::flat(240.0, 240.0);
    let center_local = Vec2::new(120.0, 120.0);
    let center_world = slab_model(slab).transform_point3(center_local.extend(0.0));
    let half = 80.0;
    let clip = ClipBox {
        world_to_unit: (Mat4::from_translation(center_world)
            * Mat4::from_quat(Quat::from_rotation_z(std::f32::consts::FRAC_PI_4))
            * Mat4::from_scale(Vec3::new(half, half, 16.0)))
        .inverse(),
    };
    let inside = [
        center_local,
        center_local + Vec2::new(90.0, 0.0),
        center_local + Vec2::new(0.0, -90.0),
    ];
    let outside = [
        Vec2::new(14.0, 14.0),
        Vec2::new(226.0, 14.0),
        Vec2::new(226.0, 226.0),
        Vec2::new(14.0, 226.0),
    ];
    for p in inside {
        assert!(clip.contains_world(slab_model(slab).transform_point3(p.extend(0.0))));
    }
    for p in outside {
        assert!(!clip.contains_world(slab_model(slab).transform_point3(p.extend(0.0))));
    }

    for cam in [ortho_camera(), perspective_camera()] {
        for clipped in [false, true] {
            let windows = [WindowDraw {
                id: WindowId(3),
                transform: slab,
                bounds,
                clip: clipped.then_some(clip),
                focused: false,
                urgent: false,
                opacity: 1.0,
                title_bar: None,
                content: WindowContent::Placeholder {
                    color: [0.9, 0.8, 0.1, 1.0],
                    label: "",
                },
                overlays: &[],
            }];
            let frame = ComposeFrame {
                output_id: OutputId(1),
                camera: cam,
                clear_color: CLEAR,
                windows: &windows,
                hud_layers: &[],
                drag_hint: None,
            };
            let buf = comp.render_to_rgba(&gpu, W, H, &frame);
            let mode = cam.projection;
            dump(&format!("clip-{mode:?}-{clipped}"), &buf);
            for p in inside {
                let (x, y) = slab_px(&cam, slab, p);
                let c = pixel(&buf, x, y);
                assert!(
                    c[0] > 200 && c[1] > 180 && c[2] < 80,
                    "{mode:?} clip={clipped}: {p} {c:?}"
                );
            }
            for p in outside {
                let (x, y) = slab_px(&cam, slab, p);
                let c = pixel(&buf, x, y);
                if clipped {
                    assert!(is_clear(c), "{mode:?}: {p} should be clipped, got {c:?}");
                } else {
                    assert!(
                        !is_clear(c),
                        "{mode:?}: {p} drawn without a clip, got {c:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn gpu_volumetric_depth_slab_with_clip_box_renders_content_and_title() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    let view = green_texture(&gpu);
    comp.register_texture(99, view);

    let slab = Transform3D::from_translation(Vec3::new(100.0, -80.0, 0.0));
    let bounds = Bounds3D::volume(240.0, 200.0, 240.0);
    let clip = ClipBox::from_slab(slab, bounds);
    let theme = ThemeTokens::default();
    let title = glyph_ui::build_title_bar(
        &glyph_ui::TitleBarModel {
            window_id: 99,
            title: "repo-3d".to_owned(),
            app_id: "glyph.repo".to_owned(),
            focused: true,
            urgent: false,
            tabs: Vec::new(),
            status_badge: None,
        },
        bounds.width,
        &theme,
    );

    let windows = [WindowDraw {
        id: WindowId(99),
        transform: slab,
        bounds,
        clip: Some(clip),
        focused: true,
        urgent: false,
        opacity: 1.0,
        title_bar: Some(&title),
        content: WindowContent::Texture {
            texture_id: 99,
            size_px: (64, 64),
            expect_px: (64, 64),
            premultiplied: false,
            src_rect: None,
        },
        overlays: &[],
    }];
    let cam = ortho_camera();
    let frame = ComposeFrame {
        output_id: OutputId(1),
        camera: cam,
        clear_color: CLEAR,
        windows: &windows,
        hud_layers: &[],
        drag_hint: None,
    };
    let buf = comp.render_to_rgba(&gpu, W, H, &frame);
    let (gx, gy) = slab_px(&cam, slab, Vec2::new(40.0, 48.0));
    let c = pixel(&buf, gx, gy);
    assert!(
        c[1] > 180 && c[0] < 60 && c[2] < 60,
        "volumetric depth=240 slab texture must survive its own ClipBox, got {c:?}"
    );
}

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
    }];
    let cam = ortho_camera();
    let compose_frame = ComposeFrame {
        output_id: OutputId(1),
        camera: cam,
        clear_color: [0.0, 0.0, 0.0, 1.0],
        windows: &windows,
        hud_layers: &[],
        drag_hint: None,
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
                opacity: 1.0,
                title_bar: None,
                content: WindowContent::Placeholder {
                    color: [0.1, 0.1, 0.1, 1.0],
                    label: "",
                },
                overlays: ov,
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

/// Zero-copy DMA-BUF import end to end on the real Vulkan device: a linear, exportable
/// `VkImage` filled from the host is exported with `vkGetMemoryFdKHR`, imported through
/// [`StageCompositor::import_gpu_surface`], drawn as a window slab, and read back.
#[cfg(target_os = "linux")]
mod dmabuf {
    use std::os::fd::{FromRawFd, OwnedFd};

    use ash::vk;
    use glyph_port::{
        GpuSurfaceHandle, DRM_FORMAT_ABGR8888, DRM_FORMAT_ARGB8888, DRM_FORMAT_MOD_INVALID,
        DRM_FORMAT_MOD_LINEAR, DRM_FORMAT_XRGB8888,
    };

    use super::*;

    const SRC: u32 = 64;

    /// An exporter image and its memory, destroyed on drop (before the device: bind the
    /// [`glyph_gpu::gpu::test_device`] context first).
    struct Exported {
        device: ash::Device,
        image: vk::Image,
        memory: vk::DeviceMemory,
    }

    impl Drop for Exported {
        fn drop(&mut self) {
            // SAFETY: both were made on `device` by `export_linear`; the GPU finished with
            // the aliasing import (render_to_rgba waits for its readback).
            unsafe {
                self.device.destroy_image(self.image, None);
                self.device.free_memory(self.memory, None);
            }
        }
    }

    fn dmabuf_device(gpu: &GpuContext) -> bool {
        let ok = gpu
            .device
            .features()
            .contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF)
            && StageCompositor::dmabuf_capabilities(gpu).is_some_and(|c| {
                c.formats
                    .contains(&(DRM_FORMAT_ARGB8888, DRM_FORMAT_MOD_LINEAR))
            });
        if !ok {
            eprintln!("skip: device has no linear AR24 DMA-BUF import");
        }
        ok
    }

    /// A `SRC`×`SRC` linear DMA-BUF of `format` whose every texel holds `texel` bytes, as
    /// `(fd, row_pitch, offset, exporter)`.
    fn export_linear(
        gpu: &GpuContext,
        format: vk::Format,
        texel: [u8; 4],
    ) -> (OwnedFd, u32, u32, Exported) {
        // SAFETY: raw Vulkan calls on the test device's own handles, each struct living
        // through its call; the hal guard is dropped before wgpu is used again.
        unsafe {
            let hal = gpu
                .device
                .as_hal::<wgpu::hal::api::Vulkan>()
                .expect("Vulkan device");
            let device = hal.raw_device().clone();
            let instance = hal.shared_instance().raw_instance().clone();
            let phys = hal.raw_physical_device();
            drop(hal);

            let mods = [DRM_FORMAT_MOD_LINEAR];
            let mut mod_list =
                vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(&mods);
            let mut ext = vk::ExternalMemoryImageCreateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let info = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(format)
                .extent(vk::Extent3D {
                    width: SRC,
                    height: SRC,
                    depth: 1,
                })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                .usage(vk::ImageUsageFlags::SAMPLED)
                .sharing_mode(vk::SharingMode::EXCLUSIVE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .push_next(&mut ext)
                .push_next(&mut mod_list);
            let image = device.create_image(&info, None).expect("exportable image");
            let req = device.get_image_memory_requirements(image);
            let props = instance.get_physical_device_memory_properties(phys);
            let want =
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
            let type_index = (0..props.memory_type_count)
                .find(|&i| {
                    req.memory_type_bits & (1 << i) != 0
                        && props.memory_types[i as usize].property_flags.contains(want)
                })
                .expect("a host-visible memory type for a linear exportable image");
            let mut export = vk::ExportMemoryAllocateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
            let alloc = vk::MemoryAllocateInfo::default()
                .allocation_size(req.size)
                .memory_type_index(type_index)
                .push_next(&mut export)
                .push_next(&mut dedicated);
            let memory = device.allocate_memory(&alloc, None).expect("export memory");
            let exported = Exported {
                device: device.clone(),
                image,
                memory,
            };
            device
                .bind_image_memory(image, memory, 0)
                .expect("bind export memory");
            let layout = device.get_image_subresource_layout(
                image,
                vk::ImageSubresource {
                    aspect_mask: vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
                    mip_level: 0,
                    array_layer: 0,
                },
            );
            let ptr = device
                .map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
                .expect("map export memory")
                .cast::<u8>();
            for y in 0..u64::from(SRC) {
                let row = ptr.add((layout.offset + y * layout.row_pitch) as usize);
                for x in 0..SRC as usize {
                    std::ptr::copy_nonoverlapping(texel.as_ptr(), row.add(x * 4), 4);
                }
            }
            device.unmap_memory(memory);
            let fd_fn = ash::khr::external_memory_fd::Device::new(&instance, &device);
            let raw_fd = fd_fn
                .get_memory_fd(
                    &vk::MemoryGetFdInfoKHR::default()
                        .memory(memory)
                        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT),
                )
                .expect("vkGetMemoryFdKHR");
            (
                OwnedFd::from_raw_fd(raw_fd),
                u32::try_from(layout.row_pitch).expect("row pitch fits"),
                u32::try_from(layout.offset).expect("offset fits"),
                exported,
            )
        }
    }

    fn handle(fd: OwnedFd, stride: u32, offset: u32, drm_format: u32) -> GpuSurfaceHandle {
        GpuSurfaceHandle::DmaBuf {
            fd,
            width: SRC,
            height: SRC,
            stride,
            offset,
            drm_format,
            modifier: DRM_FORMAT_MOD_LINEAR,
            acquire_fence: None,
            premultiplied: true,
        }
    }

    /// Draw texture `id` on one 200×200 slab and return the pixel at its centre.
    fn draw_centre(comp: &mut StageCompositor, gpu: &GpuContext, id: u64) -> [u8; 4] {
        let slab = Transform3D::from_translation(Vec3::ZERO);
        let windows = [WindowDraw {
            id: WindowId(id),
            transform: slab,
            bounds: Bounds3D::flat(200.0, 200.0),
            clip: None,
            focused: false,
            urgent: false,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Texture {
                texture_id: id,
                size_px: (SRC, SRC),
                expect_px: (SRC, SRC),
                premultiplied: true,
                src_rect: None,
            },
            overlays: &[],
        }];
        let cam = ortho_camera();
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: cam,
            clear_color: [0.0, 0.0, 0.0, 1.0],
            windows: &windows,
            hud_layers: &[],
            drag_hint: None,
        };
        let buf = comp.render_to_rgba(gpu, W, H, &frame);
        assert_eq!(comp.stats().missing_textures, 0, "texture {id} registered");
        let (gx, gy) = slab_px(&cam, slab, Vec2::new(100.0, 100.0));
        pixel(&buf, gx, gy)
    }

    fn assert_near(got: [u8; 4], want: [u8; 3], what: &str) {
        let ok = got
            .iter()
            .zip(want)
            .all(|(&g, w)| (i32::from(g) - i32::from(w)).abs() <= 6);
        assert!(ok, "{what}: got {got:?}, want ~{want:?}");
    }

    #[test]
    fn gpu_dmabuf_import_renders_linear_bgra_and_rgba_zero_copy() {
        let gpu = glyph_gpu::gpu::test_device::context();
        if !dmabuf_device(&gpu) {
            return;
        }
        let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

        // Teal, AR24: memory bytes [B, G, R, A].
        let (fd, stride, offset, _teal_src) =
            export_linear(&gpu, vk::Format::B8G8R8A8_UNORM, [180, 160, 20, 255]);
        comp.import_gpu_surface(&gpu, 301, handle(fd, stride, offset, DRM_FORMAT_ARGB8888))
            .expect("AR24 import");
        assert_near(
            draw_centre(&mut comp, &gpu, 301),
            [20, 160, 180],
            "AR24 teal",
        );

        // Coral, AB24: memory bytes [R, G, B, A].
        let (fd, stride, offset, _coral_src) =
            export_linear(&gpu, vk::Format::R8G8B8A8_UNORM, [240, 110, 80, 255]);
        comp.import_gpu_surface(&gpu, 302, handle(fd, stride, offset, DRM_FORMAT_ABGR8888))
            .expect("AB24 import");
        assert_near(
            draw_centre(&mut comp, &gpu, 302),
            [240, 110, 80],
            "AB24 coral",
        );

        // XR24 with a zero X byte: the alpha channel is ignored, so the slab shows the colour.
        let (fd, stride, offset, _x_src) =
            export_linear(&gpu, vk::Format::B8G8R8A8_UNORM, [180, 160, 20, 0]);
        comp.import_gpu_surface(&gpu, 303, handle(fd, stride, offset, DRM_FORMAT_XRGB8888))
            .expect("XR24 import");
        assert_near(
            draw_centre(&mut comp, &gpu, 303),
            [20, 160, 180],
            "XR24 opaque",
        );

        // A later CPU frame under an imported id gets its own texture, never written into the
        // producer's memory (the import has no COPY_DST usage: a write would fail validation).
        // Same size and wgpu format as import 301 (premultiplied BGRA -> `Bgra8Unorm`), so
        // only the import mark forces the new allocation.
        let cpu = glyph_port::PixelFrame {
            width: SRC,
            height: SRC,
            stride: SRC * 4,
            format: glyph_port::PixelFormat::Bgra8,
            premultiplied: true,
            data: [30u8, 200, 10, 255].repeat((SRC * SRC) as usize),
        };
        assert!(comp.upload_pixel_frame(&gpu, 301, &cpu));
        assert_near(
            draw_centre(&mut comp, &gpu, 301),
            [10, 200, 30],
            "CPU frame after import",
        );
    }

    #[test]
    fn gpu_dmabuf_import_refuses_bad_params_and_non_dmabuf_fds() {
        let gpu = glyph_gpu::gpu::test_device::context();
        if !dmabuf_device(&gpu) {
            return;
        }
        let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
        let (fd, stride, offset, _src) =
            export_linear(&gpu, vk::Format::B8G8R8A8_UNORM, [1, 2, 3, 255]);
        let dup = |fd: &OwnedFd| fd.try_clone().expect("dup dmabuf fd");
        let with = |f: &dyn Fn(&mut GpuSurfaceHandle)| {
            let mut h = handle(dup(&fd), stride, offset, DRM_FORMAT_ARGB8888);
            f(&mut h);
            h
        };
        let cases: [(&str, GpuSurfaceHandle); 6] = [
            (
                "zero width",
                with(&|h| {
                    if let GpuSurfaceHandle::DmaBuf { width, .. } = h {
                        *width = 0;
                    }
                }),
            ),
            (
                "over-limit height",
                with(&|h| {
                    if let GpuSurfaceHandle::DmaBuf { height, .. } = h {
                        *height = u32::MAX;
                    }
                }),
            ),
            (
                "unknown fourcc",
                with(&|h| {
                    if let GpuSurfaceHandle::DmaBuf { drm_format, .. } = h {
                        *drm_format = u32::from_le_bytes(*b"NV12");
                    }
                }),
            ),
            (
                "stride below width*4",
                with(&|h| {
                    if let GpuSurfaceHandle::DmaBuf { stride, .. } = h {
                        *stride = SRC * 4 - 4;
                    }
                }),
            ),
            (
                "implicit modifier",
                with(&|h| {
                    if let GpuSurfaceHandle::DmaBuf { modifier, .. } = h {
                        *modifier = DRM_FORMAT_MOD_INVALID;
                    }
                }),
            ),
            (
                "unadvertised modifier",
                with(&|h| {
                    if let GpuSurfaceHandle::DmaBuf { modifier, .. } = h {
                        *modifier = 0x00de_adbe_ef00_0001;
                    }
                }),
            ),
        ];
        for (what, h) in cases {
            let err = comp.import_gpu_surface(&gpu, 400, h).expect_err(what);
            eprintln!("{what}: {err}");
        }
        // A fd that is not a DMA-BUF at all: Vulkan refuses it with an error code.
        let not_dmabuf: OwnedFd = std::fs::File::open("/dev/null").expect("/dev/null").into();
        let err = comp
            .import_gpu_surface(
                &gpu,
                400,
                handle(not_dmabuf, stride, offset, DRM_FORMAT_ARGB8888),
            )
            .expect_err("non-DMA-BUF fd");
        eprintln!("non-DMA-BUF fd: {err}");
        assert!(
            !comp.textures.contains_key(&400),
            "no refused import registered"
        );
        // The valid handle still imports after all the refusals.
        comp.import_gpu_surface(&gpu, 401, handle(fd, stride, offset, DRM_FORMAT_ARGB8888))
            .expect("valid import after refusals");
    }

    #[test]
    fn iosurface_handle_is_refused_off_macos() {
        let gpu = glyph_gpu::gpu::test_device::context();
        let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
        let err = comp
            .import_gpu_surface(
                &gpu,
                500,
                GpuSurfaceHandle::IoSurface {
                    iosurface_id: 7,
                    width: 16,
                    height: 16,
                    format: glyph_port::PixelFormat::Bgra8,
                    premultiplied: true,
                },
            )
            .expect_err("no IOSurface off macOS");
        assert!(err.contains("macOS"), "{err}");
    }
}

#[cfg(target_os = "macos")]
mod iosurface_import {
    use std::ffi::c_void;

    use glyph_port::{GpuSurfaceHandle, PixelFormat};

    use super::*;

    type CFTypeRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFMutableDictionaryRef = *mut c_void;
    type IOSurfaceRef = *mut c_void;

    const PIXEL_FORMAT_BGRA: i32 = i32::from_be_bytes(*b"BGRA");
    const K_CF_NUMBER_SINT32_TYPE: isize = 3;

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;
        static kCFBooleanTrue: CFTypeRef;
        fn CFDictionaryCreateMutable(
            allocator: CFTypeRef,
            capacity: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> CFMutableDictionaryRef;
        fn CFDictionarySetValue(dict: CFMutableDictionaryRef, key: CFTypeRef, value: CFTypeRef);
        fn CFNumberCreate(allocator: CFTypeRef, the_type: isize, value: *const c_void)
            -> CFTypeRef;
        fn CFRelease(cf: CFTypeRef);
    }

    #[link(name = "IOSurface", kind = "framework")]
    extern "C" {
        static kIOSurfaceWidth: CFStringRef;
        static kIOSurfaceHeight: CFStringRef;
        static kIOSurfaceBytesPerElement: CFStringRef;
        static kIOSurfaceBytesPerRow: CFStringRef;
        static kIOSurfacePixelFormat: CFStringRef;
        static kIOSurfaceIsGlobal: CFStringRef;
        fn IOSurfaceCreate(properties: CFMutableDictionaryRef) -> IOSurfaceRef;
        fn IOSurfaceGetID(buffer: IOSurfaceRef) -> u32;
        fn IOSurfaceLock(buffer: IOSurfaceRef, options: u32, seed: *mut u32) -> i32;
        fn IOSurfaceUnlock(buffer: IOSurfaceRef, options: u32, seed: *mut u32) -> i32;
        fn IOSurfaceGetBaseAddress(buffer: IOSurfaceRef) -> *mut c_void;
        fn IOSurfaceGetBytesPerRow(buffer: IOSurfaceRef) -> usize;
    }

    struct OwnedIoSurface(IOSurfaceRef);

    impl OwnedIoSurface {
        fn new_solid_bgra(width: u32, height: u32, bgra: [u8; 4]) -> Self {
            let number = |v: i32| {
                // SAFETY: `v` lives across `CFNumberCreate`, which copies the i32 by value.
                unsafe {
                    CFNumberCreate(
                        std::ptr::null(),
                        K_CF_NUMBER_SINT32_TYPE,
                        (&raw const v).cast(),
                    )
                }
            };
            // SAFETY: CoreFoundation/IOSurface FFI calls with valid non-null dictionary and
            // surface handles; every temporary CF object is released after insertion, and the
            // locked base address covers `height * stride` bytes (`stride >= width * 4`).
            unsafe {
                let dict = CFDictionaryCreateMutable(
                    std::ptr::null(),
                    0,
                    &raw const kCFTypeDictionaryKeyCallBacks,
                    &raw const kCFTypeDictionaryValueCallBacks,
                );
                assert!(!dict.is_null(), "CFDictionaryCreateMutable failed");
                let pairs = [
                    (kIOSurfaceWidth, number(width as i32)),
                    (kIOSurfaceHeight, number(height as i32)),
                    (kIOSurfaceBytesPerElement, number(4)),
                    (kIOSurfaceBytesPerRow, number(width as i32 * 4)),
                    (kIOSurfacePixelFormat, number(PIXEL_FORMAT_BGRA)),
                ];
                for (k, v) in pairs {
                    assert!(!v.is_null(), "CFNumberCreate failed");
                    CFDictionarySetValue(dict, k, v);
                    CFRelease(v);
                }
                CFDictionarySetValue(dict, kIOSurfaceIsGlobal, kCFBooleanTrue);
                let surf = IOSurfaceCreate(dict);
                CFRelease(dict.cast());
                assert!(!surf.is_null(), "IOSurfaceCreate failed");
                assert_eq!(IOSurfaceLock(surf, 0, std::ptr::null_mut()), 0);
                let base = IOSurfaceGetBaseAddress(surf).cast::<u8>();
                let stride = IOSurfaceGetBytesPerRow(surf);
                assert!(!base.is_null(), "IOSurfaceGetBaseAddress returned null");
                assert!(
                    stride >= width as usize * 4,
                    "IOSurface stride {stride} < width*4"
                );
                for y in 0..height as usize {
                    let row =
                        std::slice::from_raw_parts_mut(base.add(y * stride), width as usize * 4);
                    for px in row.as_chunks_mut::<4>().0 {
                        *px = bgra;
                    }
                }
                assert_eq!(IOSurfaceUnlock(surf, 0, std::ptr::null_mut()), 0);
                Self(surf)
            }
        }

        fn id(&self) -> u32 {
            // SAFETY: `self.0` is a live retained `IOSurfaceRef`.
            unsafe { IOSurfaceGetID(self.0) }
        }
    }

    impl Drop for OwnedIoSurface {
        fn drop(&mut self) {
            // SAFETY: `self.0` was created with +1 retain count by `IOSurfaceCreate`.
            unsafe { CFRelease(self.0.cast()) };
        }
    }

    #[test]
    fn gpu_iosurface_zero_copy_import_renders_exact_pixels() {
        let gpu = glyph_gpu::gpu::test_device::context();
        let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

        // Solid BGRA = [200, 220, 40, 255] => expected RGBA readback [40, 220, 200, 255].
        let surf = OwnedIoSurface::new_solid_bgra(64, 64, [200, 220, 40, 255]);
        let id = surf.id();
        assert_ne!(id, 0, "global IOSurface must have non-zero ID");

        comp.import_gpu_surface(
            &gpu,
            601,
            GpuSurfaceHandle::IoSurface {
                iosurface_id: id,
                width: 64,
                height: 64,
                format: PixelFormat::Bgra8,
                premultiplied: true,
            },
        )
        .expect("Metal zero-copy IOSurface import");

        let slab = Transform3D::from_translation(Vec3::new(0.0, 0.0, 0.0));
        let bounds = Bounds3D::flat(200.0, 200.0);
        let windows = [WindowDraw {
            id: WindowId(601),
            transform: slab,
            bounds,
            clip: None,
            focused: false,
            urgent: false,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Texture {
                texture_id: 601,
                size_px: (64, 64),
                expect_px: (64, 64),
                premultiplied: true,
                src_rect: None,
            },
            overlays: &[],
        }];
        let cam = ortho_camera();
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: cam,
            clear_color: CLEAR,
            windows: &windows,
            hud_layers: &[],
            drag_hint: None,
        };
        let buf = comp.render_to_rgba(&gpu, W, H, &frame);
        let (gx, gy) = slab_px(&cam, slab, Vec2::new(100.0, 100.0));
        let c = pixel(&buf, gx, gy);
        assert!(
            (c[0] as i32 - 40).abs() <= 4
                && (c[1] as i32 - 220).abs() <= 4
                && (c[2] as i32 - 200).abs() <= 4,
            "expected IOSurface BGRA [200,220,40,255] -> RGBA ~[40,220,200], got {c:?}"
        );

        // Zero or mismatched dimensions must fail cleanly.
        assert!(comp
            .import_gpu_surface(
                &gpu,
                602,
                GpuSurfaceHandle::IoSurface {
                    iosurface_id: id,
                    width: 32,
                    height: 64,
                    format: PixelFormat::Bgra8,
                    premultiplied: true,
                },
            )
            .is_err());
    }
}
