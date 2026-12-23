//! Headless GPU tests: every one holds `glyph_gpu::gpu::test_device`'s lock for its device.

use super::*;
use glam::{Quat, Vec2, Vec4};
use glyph_ui::{UiDrawList, UiRect, UiText};
use glyph_wm::{Bounds3D, ClipBox, LayerSurfaceId, OutputId, Rect2D, Transform3D};
use term_cells::{rgb, Cell, Screen};

use crate::batch::slab_model;
use crate::camera::StageCamera;
use crate::frame::{HudLayerDraw, SurfaceOverlay, WindowContent, WindowDraw};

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
    dump_sized(name, W, H, buf);
}

fn dump_sized(name: &str, w: u32, h: u32, buf: &[u8]) {
    let Some(dir) = option_env!("GLYPH_COMPOSE_DUMP_DIR") else {
        return;
    };
    let mut out = format!("P6 {w} {h} 255\n").into_bytes();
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
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: Some(&title),
            content: WindowContent::Terminal {
                screen: &screen,
                cell_size: CELL,
                cursor_visible: false,
                selection: None,
            },
            overlays: &[],
            glyph_mode: None,
        },
        WindowDraw {
            id: WindowId(2),
            transform: sc.tex,
            bounds: TEX_BOUNDS,
            clip: None,
            focused: false,
            urgent: false,
            kill_arm_progress: 0.0,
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
            glyph_mode: None,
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
        glyph_mode: None,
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
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Terminal {
                screen,
                cell_size: CELL,
                cursor_visible: true,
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
                kill_arm_progress: 0.0,
                opacity: 1.0,
                title_bar: None,
                content: WindowContent::Placeholder {
                    color: [0.9, 0.8, 0.1, 1.0],
                    label: "",
                },
                overlays: &[],
                glyph_mode: None,
            }];
            let frame = ComposeFrame {
                output_id: OutputId(1),
                camera: cam,
                clear_color: CLEAR,
                windows: &windows,
                hud_layers: &[],
                drag_hint: None,
                glyph_mode: None,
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
            leading_inset: 0.0,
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
        kill_arm_progress: 0.0,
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
        glyph_mode: None,
    }];
    let cam = ortho_camera();
    let frame = ComposeFrame {
        output_id: OutputId(1),
        camera: cam,
        clear_color: CLEAR,
        windows: &windows,
        hud_layers: &[],
        drag_hint: None,
        glyph_mode: None,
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
            kill_arm_progress: 0.0,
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
            glyph_mode: None,
        }];
        let cam = ortho_camera();
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: cam,
            clear_color: [0.0, 0.0, 0.0, 1.0],
            windows: &windows,
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: None,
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
            kill_arm_progress: 0.0,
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
            glyph_mode: None,
        }];
        let cam = ortho_camera();
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: cam,
            clear_color: CLEAR,
            windows: &windows,
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: None,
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

// ── M5: shader hot-reload, debug overlays, introspection ────────────────────

/// Render `frame` into a fresh `format` target and read the raw texel bytes back (no swizzle).
fn render_format(
    comp: &mut StageCompositor,
    gpu: &GpuContext,
    format: wgpu::TextureFormat,
    frame: &ComposeFrame<'_>,
) -> Vec<u8> {
    let device = &gpu.device;
    let size = wgpu::Extent3d {
        width: W,
        height: H,
        depth_or_array_layers: 1,
    };
    let color = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("test target"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let color_view = color.create_view(&Default::default());
    let depth_view = glyph_gpu::create_depth(device, STAGE_DEPTH_FORMAT, W, H);
    comp.render(
        gpu,
        StageTarget {
            color_view: &color_view,
            depth_view: &depth_view,
            color_format: format,
            width: W,
            height: H,
            scale_factor: 1.0,
        },
        frame,
    );
    read_pixels(gpu, &color).expect("readback")
}

fn differing_pixels(a: &[u8], b: &[u8]) -> usize {
    assert_eq!(a.len(), b.len());
    a.chunks(4).zip(b.chunks(4)).filter(|(x, y)| x != y).count()
}

/// UI content with one hit box (for the `hit_boxes` overlay).
fn ui_content() -> UiDrawList {
    let mut ui = UiDrawList::new(240.0, 120.0);
    ui.rects.push(UiRect {
        rect: [20.0, 20.0, 120.0, 40.0],
        fill: [0.3, 0.5, 0.9, 1.0],
        border: [0.0; 4],
        border_width: 0.0,
        radius: 4.0,
        corners: 0,
        z: 0.0,
    });
    ui.hit_boxes.push(glyph_ui::UiHitBox {
        id: "button".to_owned(),
        rect: [20.0, 20.0, 120.0, 40.0],
    });
    ui
}

/// Run `body` with a two-window frame (a clipped UI slab with a title bar and a placeholder
/// slab) plus the HUD, every piece carrying hit boxes, in `cam`.
fn with_debug_scene<R>(cam: StageCamera, body: impl FnOnce(&ComposeFrame<'_>) -> R) -> R {
    let mut title = title_bar();
    title.hit_boxes.push(glyph_ui::UiHitBox {
        id: "close".to_owned(),
        rect: [236.0, 2.0, 18.0, 18.0],
    });
    let ui = ui_content();
    let mut hud = hud_list();
    hud.hit_boxes.push(glyph_ui::UiHitBox {
        id: "badge".to_owned(),
        rect: BADGE,
    });
    let sc = scene();
    let windows = [
        WindowDraw {
            id: WindowId(1),
            transform: sc.term,
            bounds: TERM_BOUNDS,
            clip: Some(ClipBox::from_slab(sc.term, TERM_BOUNDS)),
            focused: true,
            urgent: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: Some(&title),
            content: WindowContent::Ui(&ui),
            overlays: &[],
            glyph_mode: None,
        },
        WindowDraw {
            id: WindowId(2),
            transform: sc.tex,
            bounds: TEX_BOUNDS,
            clip: None,
            focused: false,
            urgent: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Placeholder {
                color: [0.8, 0.4, 0.1, 1.0],
                label: "loading",
            },
            overlays: &[],
            glyph_mode: None,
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
        glyph_mode: None,
    };
    body(&frame)
}

/// The built-in shapes shader with its output colour channels swapped (valid, visibly different).
fn tinted_shapes_wgsl() -> String {
    let src = STAGE_SHAPES_WGSL.replace(
        "    return vec4<f32>(rgb * c.a, c.a);",
        "    return vec4<f32>(rgb.bgr * c.a, c.a);",
    );
    assert_ne!(src, STAGE_SHAPES_WGSL, "tint edit must land");
    src
}

#[test]
fn gpu_shader_reload_commits_or_rolls_back_atomically_across_two_formats() {
    const SURFACE: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8UnormSrgb;
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, SURFACE);
    with_debug_scene(ortho_camera(), |frame| {
        let base_rgba = render_format(&mut comp, &gpu, OFFSCREEN_FORMAT, frame);
        let base_bgra = render_format(&mut comp, &gpu, SURFACE, frame);
        assert_eq!(comp.pipelines.len(), 2, "two active formats");
        let both = |comp: &mut StageCompositor| {
            (
                render_format(comp, &gpu, OFFSCREEN_FORMAT, frame),
                render_format(comp, &gpu, SURFACE, frame),
            )
        };
        assert_eq!(
            both(&mut comp),
            (base_rgba.clone(), base_bgra.clone()),
            "deterministic"
        );

        // 1. Syntax error: refused by naga before the device sees it.
        let err = comp
            .reload_shader(&gpu.device, StageShaderKind::Shapes, "fn vs_shape( {")
            .unwrap_err();
        assert!(err.contains("parse error"), "{err}");
        assert_eq!(both(&mut comp), (base_rgba.clone(), base_bgra.clone()));

        // 2. Draw uniform of the wrong size: refused by the ABI check.
        let short = STAGE_SHAPES_WGSL
            .replace("    params: vec4<f32>,\n};", "};")
            .replace("draw.params", "draw.color");
        let err = comp
            .reload_shader(&gpu.device, StageShaderKind::Shapes, &short)
            .unwrap_err();
        assert!(err.contains("240 bytes"), "{err}");
        assert_eq!(both(&mut comp), (base_rgba.clone(), base_bgra.clone()));

        // 3. Valid WGSL that only the GPU pipeline validation refuses (a vertex input no buffer
        //    provides): the error scope catches it and nothing is swapped in either format.
        let unfed = STAGE_SHAPES_WGSL.replace(
            "    @location(4) corners: u32,\n};",
            "    @location(4) corners: u32,\n    @location(9) unfed: vec4<f32>,\n};",
        );
        assert_ne!(unfed, STAGE_SHAPES_WGSL);
        let err = comp
            .reload_shader(&gpu.device, StageShaderKind::Shapes, &unfed)
            .unwrap_err();
        assert!(err.contains("GPU pipeline validation failed"), "{err}");
        assert_eq!(both(&mut comp), (base_rgba.clone(), base_bgra.clone()));

        // 4. A valid tint: committed to both formats.
        let report = comp
            .reload_shader(&gpu.device, StageShaderKind::Shapes, &tinted_shapes_wgsl())
            .expect("tinted shader reloads");
        assert_eq!(report.shader, StageShaderKind::Shapes);
        assert_eq!(report.formats_rebuilt, 2);
        assert!(report.compile_ms.is_finite() && report.compile_ms >= 0.0);
        let (tinted_rgba, tinted_bgra) = both(&mut comp);
        assert!(differing_pixels(&tinted_rgba, &base_rgba) > 1000);
        assert!(differing_pixels(&tinted_bgra, &base_bgra) > 1000);

        // 5. Reset to the built-in: byte-identical to the baseline again.
        let report = comp
            .reset_shader(&gpu.device, StageShaderKind::Shapes)
            .expect("reset");
        assert_eq!(report.formats_rebuilt, 2);
        assert_eq!(both(&mut comp), (base_rgba, base_bgra));

        // The other kinds reload their own built-ins cleanly too.
        for kind in [StageShaderKind::Quad, StageShaderKind::Cells] {
            comp.reset_shader(&gpu.device, kind)
                .unwrap_or_else(|e| panic!("{kind:?}: {e}"));
        }
    });
}

#[test]
fn gpu_debug_overlays_change_pixels_and_turning_them_off_restores_the_frame() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    for cam in [ortho_camera(), perspective_camera()] {
        with_debug_scene(cam, |frame| {
            let mode = cam.projection;
            comp.set_debug_overlay(DebugOverlayFlags::default());
            let base = comp.render_to_rgba(&gpu, W, H, frame);
            let base_draws = comp.stats().draws;
            let single = [
                DebugOverlayFlags {
                    overdraw: true,
                    ..Default::default()
                },
                DebugOverlayFlags {
                    wireframe_bounds: true,
                    ..Default::default()
                },
                DebugOverlayFlags {
                    hit_boxes: true,
                    ..Default::default()
                },
                DebugOverlayFlags {
                    clip_boxes: true,
                    ..Default::default()
                },
            ];
            for flags in single {
                comp.set_debug_overlay(flags);
                let buf = comp.render_to_rgba(&gpu, W, H, frame);
                let n = differing_pixels(&buf, &base);
                assert!(n > 200, "{mode:?} {flags:?}: only {n} pixels changed");
                if !flags.overdraw {
                    assert!(comp.stats().draws > base_draws, "{mode:?} {flags:?}");
                }
            }
            let all = DebugOverlayFlags {
                overdraw: true,
                wireframe_bounds: true,
                hit_boxes: true,
                clip_boxes: true,
                ..Default::default()
            };
            comp.set_debug_overlay(all);
            let lit = comp.render_to_rgba(&gpu, W, H, frame);
            dump(&format!("debug-overlays-{mode:?}"), &lit);
            assert!(differing_pixels(&lit, &base) > 1000, "{mode:?}");
            comp.set_debug_overlay(DebugOverlayFlags::default());
            assert_eq!(
                comp.render_to_rgba(&gpu, W, H, frame),
                base,
                "{mode:?}: overlays off must restore the frame byte for byte"
            );
        });
    }

    // Overdraw heat accumulates: where the UI button sits on its slab (panel + button) the heat
    // is brighter than where only the panel draws (clear of the HUD badge).
    with_debug_scene(ortho_camera(), |frame| {
        comp.set_debug_overlay(DebugOverlayFlags {
            overdraw: true,
            ..Default::default()
        });
        let heat = comp.render_to_rgba(&gpu, W, H, frame);
        dump("overdraw-heat", &heat);
        let sc = scene();
        let title_h = title_bar().size.1;
        let (bx, by) = slab_px(&ortho_camera(), sc.term, Vec2::new(60.0, title_h + 40.0));
        let (px, py) = slab_px(&ortho_camera(), sc.term, Vec2::new(100.0, title_h + 100.0));
        let (button, panel) = (pixel(&heat, bx, by), pixel(&heat, px, py));
        assert!(
            panel[0] > 0 && button[0] > panel[0],
            "button {button:?} panel {panel:?}"
        );

        // A reload rebuilds the debug variant too: change the heat constant, see it.
        let hotter = STAGE_SHAPES_WGSL.replace(
            "vec4<f32>(0.10, 0.035, 0.012, 0.10)",
            "vec4<f32>(0.02, 0.30, 0.012, 0.10)",
        );
        assert_ne!(hotter, STAGE_SHAPES_WGSL);
        comp.reload_shader(&gpu.device, StageShaderKind::Shapes, &hotter)
            .expect("hotter heat");
        let green_heat = comp.render_to_rgba(&gpu, W, H, frame);
        let g = pixel(&green_heat, px, py);
        assert!(
            g[1] > g[0],
            "{g:?}: the overdraw pipeline still runs the old module"
        );
        comp.reset_shader(&gpu.device, StageShaderKind::Shapes)
            .expect("reset");
        assert_eq!(comp.render_to_rgba(&gpu, W, H, frame), heat);
        comp.set_debug_overlay(DebugOverlayFlags::default());
    });
}

#[test]
fn gpu_memory_stats_and_last_plan_describe_what_was_drawn() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    assert!(comp.inspect_last_plan().is_none());
    assert!(comp.last_gpu_passes_ms().is_empty());
    comp.register_texture(TEXTURE_ID, green_texture(&gpu));
    let frame_px = glyph_port::PixelFrame {
        width: 32,
        height: 16,
        stride: 32 * 4,
        format: glyph_port::PixelFormat::Rgba8,
        premultiplied: false,
        data: vec![255; 32 * 16 * 4],
    };
    assert!(comp.upload_pixel_frame(&gpu, 99, &frame_px));

    assert_full_scene(&mut comp, &gpu, ortho_camera());
    let mem = comp.gpu_memory_stats();
    assert_eq!(mem.owned_texture_count, 1, "{mem:?}");
    assert_eq!(mem.owned_texture_bytes, 32 * 16 * 4, "{mem:?}");
    assert_eq!(mem.imported_texture_count, 1, "{mem:?}");
    assert_eq!(mem.terminal_cache_count, 1, "{mem:?}");
    assert!(mem.terminal_buffer_bytes >= 16 * 1024, "{mem:?}");
    assert!(mem.frame_buffer_bytes >= 2 * 64 * 1024, "{mem:?}");
    assert!(mem.atlas_texture_bytes > 0, "{mem:?}");
    assert_eq!(
        mem.total_tracked_bytes,
        mem.owned_texture_bytes
            + mem.terminal_buffer_bytes
            + mem.frame_buffer_bytes
            + mem.atlas_texture_bytes
    );

    let dump = comp.inspect_last_plan().expect("a plan after a render");
    assert_eq!(dump.viewport_px, [W, H]);
    assert_eq!(dump.projection, CameraProjection::Ortho);
    assert_eq!(dump.stats, comp.stats());
    let term = dump
        .draws
        .iter()
        .find(|d| d.kind == "terminal")
        .expect("terminal draw");
    assert_eq!(term.pass, "world");
    assert_eq!(term.instance_count, dump.stats.terminal_instances);
    assert!(term.has_clip);
    let quad = dump.draws.iter().find(|d| d.kind == "quad").expect("quad");
    assert_eq!(quad.texture_id, Some(TEXTURE_ID));
    assert!(!quad.has_clip);
    assert!(dump
        .draws
        .iter()
        .any(|d| d.pass == "hud" && d.kind == "shapes"));
    assert!(dump.draws.iter().all(|d| d.draw_slot < dump.stats.draws));
    assert_eq!(
        (dump.hud_rects, dump.hud_texts, dump.hud_hit_boxes),
        (2, 1, 0)
    );
    // No profiler on the test device: nothing recorded, nothing panicked.
    assert!(comp.last_gpu_passes_ms().is_empty());
}

#[test]
fn live_gpu_profiler_records_stage_world_and_stage_hud_and_disables_cleanly() {
    let mut gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    comp.register_texture(TEXTURE_ID, green_texture(&gpu));
    let enabled = gpu.enable_profiler();
    if !gpu
        .device
        .features()
        .contains(wgpu::Features::TIMESTAMP_QUERY)
    {
        assert!(!enabled);
        return;
    }
    assert!(enabled, "TIMESTAMP_QUERY device must enable profiler");
    comp.set_debug_overlay(DebugOverlayFlags {
        gpu_timestamps: true,
        ..DebugOverlayFlags::default()
    });
    // Render several frames so at least one profiled frame resolves from the GPU queue.
    let mut passes = BTreeMap::new();
    for _ in 0..4 {
        assert_full_scene(&mut comp, &gpu, ortho_camera());
        let _ = gpu.device.poll(wgpu::PollType::wait_indefinitely());
        passes = comp.last_gpu_passes_ms();
        if passes.contains_key("stage_world") && passes.contains_key("stage_hud") {
            break;
        }
    }
    assert!(
        passes.contains_key("stage_world") && passes.contains_key("stage_hud"),
        "expected stage_world and stage_hud GPU pass timings, got {passes:?}"
    );
    assert!(
        passes["stage_world"] > 0.0,
        "stage_world hardware timestamp must be strictly positive, got {:?}",
        passes["stage_world"]
    );
    for (label, ms) in &passes {
        assert!(ms.is_finite() && *ms >= 0.0, "{label}: {ms}");
    }

    // Offscreen scaled capture must preserve onscreen stats/last_dump and not panic on oversized dim.
    let before_stats = comp.stats();
    let before_dump = comp.inspect_last_plan();
    let cam = ortho_camera();
    let empty_frame = ComposeFrame {
        output_id: OutputId(1),
        camera: cam,
        clear_color: [0.0, 0.0, 0.0, 1.0],
        windows: &[],
        hud_layers: &[],
        drag_hint: None,
        glyph_mode: None,
    };
    let cap = comp
        .try_render_to_rgba_scaled(&gpu, 64, 48, 2.0, &empty_frame)
        .expect("try_render_to_rgba_scaled succeeds");
    assert_eq!(cap.len(), 64 * 48 * 4);
    assert_eq!(comp.stats(), before_stats);
    assert_eq!(comp.inspect_last_plan(), before_dump);
    assert!(
        comp.try_render_to_rgba_scaled(&gpu, u32::MAX, 64, 1.0, &empty_frame)
            .is_err(),
        "oversized capture must return Err instead of panicking"
    );

    // Turning gpu_timestamps off clears cached pass timings and drops the profiler cleanly.
    comp.set_debug_overlay(DebugOverlayFlags::default());
    gpu.disable_profiler();
    assert!(!gpu.is_profiler_enabled());
    assert!(comp.last_gpu_passes_ms().is_empty());
}

#[test]
fn gpu_hazard_overlay_unarmed_or_invalid_progress_is_bit_identical() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    let screen = terminal_screen();
    let title = title_bar();
    let sc = scene();

    let render_with = |comp: &mut StageCompositor, cam: StageCamera, progress: f32| {
        let windows = [WindowDraw {
            id: WindowId(701),
            transform: sc.term,
            bounds: TERM_BOUNDS,
            clip: Some(ClipBox::from_slab(sc.term, TERM_BOUNDS)),
            focused: true,
            urgent: false,
            kill_arm_progress: progress,
            opacity: 1.0,
            title_bar: Some(&title),
            content: WindowContent::Terminal {
                screen: &screen,
                cell_size: CELL,
                cursor_visible: false,
                selection: None,
            },
            overlays: &[],
            glyph_mode: None,
        }];
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: cam,
            clear_color: CLEAR,
            windows: &windows,
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: None,
        };
        let rgba = comp.render_to_rgba(&gpu, W, H, &frame);
        (rgba, comp.stats())
    };

    for cam in [ortho_camera(), perspective_camera()] {
        let (base, base_stats) = render_with(&mut comp, cam, 0.0);
        for inactive in [-0.5_f32, -0.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let (buf, stats) = render_with(&mut comp, cam, inactive);
            assert_eq!(
                buf, base,
                "{:?}: inactive progress {inactive:?} must be bit-identical",
                cam.projection
            );
            assert_eq!(stats.draws, base_stats.draws);
            assert_eq!(stats.shape_instances, base_stats.shape_instances);
        }
    }
}

#[test]
fn gpu_hazard_overlay_renders_diagonal_stripes_countdown_bar_and_keeps_content_readable() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    let screen = terminal_screen();
    let title = title_bar();
    let sc = scene();

    let render_with = |comp: &mut StageCompositor, cam: StageCamera, progress: f32| {
        let windows = [WindowDraw {
            id: WindowId(702),
            transform: sc.term,
            bounds: TERM_BOUNDS,
            clip: Some(ClipBox::from_slab(sc.term, TERM_BOUNDS)),
            focused: true,
            urgent: false,
            kill_arm_progress: progress,
            opacity: 1.0,
            title_bar: Some(&title),
            content: WindowContent::Terminal {
                screen: &screen,
                cell_size: CELL,
                cursor_visible: false,
                selection: None,
            },
            overlays: &[],
            glyph_mode: None,
        }];
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: cam,
            clear_color: CLEAR,
            windows: &windows,
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: None,
        };
        comp.render_to_rgba(&gpu, W, H, &frame)
    };

    for cam in [ortho_camera(), perspective_camera()] {
        let mode = cam.projection;
        let base = render_with(&mut comp, cam, 0.0);
        let base_stats = comp.stats();
        let armed_75 = render_with(&mut comp, cam, 0.75);
        let armed_stats = comp.stats();
        let armed_25 = render_with(&mut comp, cam, 0.25);
        dump(&format!("hazard-75-{mode:?}"), &armed_75);
        dump(&format!("hazard-25-{mode:?}"), &armed_25);

        assert_eq!(armed_stats.draws, base_stats.draws + 1, "{mode:?}");
        assert_eq!(
            armed_stats.shape_instances,
            base_stats.shape_instances + 1,
            "{mode:?}"
        );
        assert!(
            differing_pixels(&armed_75, &base) > 5_000,
            "{mode:?}: armed window must visibly change pixels"
        );
        assert!(
            differing_pixels(&armed_75, &armed_25) > 1_000,
            "{mode:?}: progress change must update stripes and countdown bar"
        );

        // 1. Sample along the top caution border (y = 3.5 px inside the 7 px frame) across x:
        //    must hit BOTH bold amber-yellow stripes and deep charcoal-crimson stripes with
        //    multiple transitions, proving a crisp repeating diagonal stripe pattern.
        let mut amber_hits = 0usize;
        let mut dark_hits = 0usize;
        let mut transitions = 0usize;
        let mut last_bright: Option<bool> = None;
        for step in 0..80 {
            let lx = 20.0 + step as f32 * 2.5;
            let (px, py) = slab_px(&cam, sc.term, Vec2::new(lx, 3.5));
            let c = pixel(&armed_75, px, py);
            let is_amber = c[0] > 180 && c[1] > 120 && c[2] < 70;
            let is_dark = c[0] < 70 && c[1] < 45 && c[2] < 45;
            if is_amber {
                amber_hits += 1;
            }
            if is_dark {
                dark_hits += 1;
            }
            if is_amber || is_dark {
                if let Some(prev) = last_bright {
                    if prev != is_amber {
                        transitions += 1;
                    }
                }
                last_bright = Some(is_amber);
            }
        }
        assert!(
            amber_hits >= 15 && dark_hits >= 15 && transitions >= 4,
            "{mode:?}: expected alternating amber/dark border stripes (amber={amber_hits}, dark={dark_hits}, transitions={transitions})"
        );

        // 2. Verify diagonal tilt: sampling along the left border (x = 3.5 px, varying y) ALSO
        //    alternates between amber and dark stripes!
        let mut left_amber = 0usize;
        let mut left_dark = 0usize;
        for step in 0..45 {
            let ly = 20.0 + step as f32 * 2.5;
            let (px, py) = slab_px(&cam, sc.term, Vec2::new(3.5, ly));
            let c = pixel(&armed_75, px, py);
            if c[0] > 180 && c[1] > 120 && c[2] < 70 {
                left_amber += 1;
            } else if c[0] < 70 && c[1] < 45 && c[2] < 45 {
                left_dark += 1;
            }
        }
        assert!(
            left_amber >= 8 && left_dark >= 8,
            "{mode:?}: expected alternating stripes along left border too (amber={left_amber}, dark={left_dark})"
        );

        // 3. Verify top inner depleting countdown bar (local y = 8.75 px, inside the 7 px border):
        //    at progress=0.75, 50% width is filled (vivid red/amber); at progress=0.25, 50% width
        //    has depleted to the dark track!
        let bar_y = 8.75;
        let (mid_x, mid_y) = slab_px(&cam, sc.term, Vec2::new(TERM_BOUNDS.width * 0.5, bar_y));
        let (left_x, left_y) = slab_px(&cam, sc.term, Vec2::new(30.0, bar_y));
        let (right_x, right_y) = slab_px(&cam, sc.term, Vec2::new(TERM_BOUNDS.width - 30.0, bar_y));
        let mid_75 = pixel(&armed_75, mid_x, mid_y);
        let mid_25 = pixel(&armed_25, mid_x, mid_y);
        let left_25 = pixel(&armed_25, left_x, left_y);
        let right_75 = pixel(&armed_75, right_x, right_y);
        assert!(
            mid_75[0] > 180 && left_25[0] > 180,
            "{mode:?}: filled part of countdown bar must be vivid danger red/amber (mid_75={mid_75:?}, left_25={left_25:?})"
        );
        assert!(
            mid_25[0] < 60 && right_75[0] < 60,
            "{mode:?}: depleted part of countdown bar must be dark track (mid_25={mid_25:?}, right_75={right_75:?})"
        );

        // 4. Verify terminal text inside the armed window remains readable (white "HELLO WORLD"
        //    glyph pixels retain bright luminance above the tinted dark terminal background).
        let title_h = title.size.1;
        let mut max_glyph_luma = 0u16;
        for row in 0..18 {
            for col in 0..100 {
                let (px, py) = slab_px(
                    &cam,
                    sc.term,
                    Vec2::new(14.0 + col as f32, title_h + 2.0 + row as f32),
                );
                let c = pixel(&armed_75, px, py);
                let luma = (u16::from(c[0]) + u16::from(c[1]) + u16::from(c[2])) / 3;
                max_glyph_luma = max_glyph_luma.max(luma);
            }
        }
        let (bg_x, bg_y) = slab_px(
            &cam,
            sc.term,
            Vec2::new(TERM_BOUNDS.width * 0.5, TERM_BOUNDS.height * 0.72),
        );
        let bg = pixel(&armed_75, bg_x, bg_y);
        let bg_luma = (u16::from(bg[0]) + u16::from(bg[1]) + u16::from(bg[2])) / 3;
        assert!(
            max_glyph_luma > bg_luma + 100,
            "{mode:?}: interior terminal text must stay clearly legible over hazard wash (max_glyph_luma={max_glyph_luma}, bg_luma={bg_luma}, bg={bg:?})"
        );

        // 5. Turning kill_arm_progress back to 0.0 restores the baseline frame byte-for-byte.
        assert_eq!(
            render_with(&mut comp, cam, 0.0),
            base,
            "{mode:?}: disarming must restore baseline pixels byte-for-byte"
        );
    }

    // Overdraw debug overlay must still render cleanly over an armed window without error.
    comp.set_debug_overlay(DebugOverlayFlags {
        overdraw: true,
        ..DebugOverlayFlags::default()
    });
    let heat = render_with(&mut comp, ortho_camera(), 0.6);
    let (bx, by) = slab_px(&ortho_camera(), sc.term, Vec2::new(3.5, 3.5));
    assert!(
        pixel(&heat, bx, by)[0] > 0,
        "overdraw heat must register armed hazard border"
    );
    comp.set_debug_overlay(DebugOverlayFlags::default());
}

#[test]
fn gpu_stage1_tbdr_elisions_skip_redundant_shapes_and_empty_passes() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    let theme = glyph_ui::ThemeTokens {
        radius_md: 0.0,
        border_subtle: glyph_ui::Color::rgba(0.0, 0.0, 0.0, 0.0),
        ..Default::default()
    };
    comp.set_theme(theme);

    let screen = terminal_screen();
    let cell_size = (10.0f32, 20.0f32);
    let bw = f32::from(screen.cols) * cell_size.0;
    let bh = f32::from(screen.rows) * cell_size.1;
    let win = WindowDraw {
        id: WindowId(51),
        transform: Transform3D::from_translation(Vec3::new(0.0, 0.0, 0.0)),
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
            selection: None,
        },
        overlays: &[],
        glyph_mode: None,
    };
    let cam = StageCamera {
        target: Vec3::new(bw * 0.5, -bh * 0.5, 0.0),
        ..StageCamera::default()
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
    let px_elided = comp.render_to_rgba(&gpu, bw as u32, bh as u32, &frame);
    let stats_elided = comp.stats();
    assert_eq!(
        stats_elided.shape_instances, 0,
        "opaque rectangular terminal with alpha=0 border must emit 0 shape instances, got {stats_elided:?}"
    );
    let dump = comp.inspect_last_plan().expect("plan recorded");
    assert!(
        dump.draws.iter().all(|d| d.pass == "world"),
        "world-only frame must emit no hud draws: {:?}",
        dump.draws
    );

    // Compare against a 1px non-zero radius so the backing panel renders: interior pixels match.
    let mut rounded_theme = comp.theme().clone();
    rounded_theme.radius_md = 1.0;
    comp.set_theme(rounded_theme);
    let px_panel = comp.render_to_rgba(&gpu, bw as u32, bh as u32, &frame);
    assert_eq!(comp.stats().shape_instances, 1);
    let tw = bw as usize;
    let th = bh as usize;
    let idx = ((th / 2) * tw + (tw / 2)) * 4;
    assert_eq!(
        &px_elided[idx..idx + 4],
        &px_panel[idx..idx + 4],
        "elided terminal interior must match"
    );

    // HUD-only frame clears directly in stage_hud and renders the HUD layer cleanly.
    let hud_dl = hud_list();
    let hud_frame = ComposeFrame {
        output_id: OutputId(1),
        camera: ortho_camera(),
        clear_color: [0.2, 0.4, 0.6, 1.0],
        windows: &[],
        hud_layers: &[HudLayerDraw {
            layer_id: LayerSurfaceId(7),
            rect: Rect2D::new(0.0, 0.0, W as f32, 24.0),
            draw_list: &hud_dl,
        }],
        drag_hint: None,
        glyph_mode: None,
    };
    let px_hud = comp.render_to_rgba(&gpu, W, H, &hud_frame);
    let bg_px = pixel(&px_hud, W / 2, 12);
    assert!(
        bg_px[2] > bg_px[0] && bg_px[2] > 120,
        "HUD-only pass must still apply frame clear_color: {bg_px:?}"
    );
    let bar_px = pixel(&px_hud, W / 2, H - 10);
    assert!(
        bar_px[0] > 200 && bar_px[2] > 200 && bar_px[1] < 20,
        "HUD bottom bar must draw magenta on top of cleared target: {bar_px:?}"
    );
}

#[test]
fn gpu_stage2_cached_atlas_matches_analytic_slug_and_hits_steady_state() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    assert!(
        comp.supports_glyph_cache(),
        "test GPU adapter must support R8Unorm/Rgba8Unorm glyph cache"
    );
    assert_eq!(comp.glyph_mode(), GlyphRenderMode::AnalyticSlug);

    let mut screen = Screen::new(26, 8);
    screen.default_bg = term_cells::rgb(12, 16, 24);
    screen.default_fg = term_cells::rgb(230, 236, 245);
    let lines = [
        "Hello Stage 2 Atlas!",
        "ABCDEFGHIJKLM 0123456789",
        "abcdefghijklmnopqrstuvwxyz",
        "{}[];:,.<>/?!@#$%^&*()",
    ];
    let default_fg = screen.default_fg;
    for (r, line) in lines.iter().enumerate() {
        for (c, ch) in line.chars().enumerate() {
            let cell = &mut screen.row_mut(r as u16)[c];
            cell.content = ch as u32;
            cell.fg = if r == 1 {
                term_cells::rgb(90, 230, 140)
            } else {
                default_fg
            };
            if r == 2 && c < 6 {
                cell.bg = term_cells::rgb(140, 35, 50);
            }
            if r == 3 && c < 8 {
                cell.attrs |=
                    term_cells::attrs::UNDERLINE_SINGLE << term_cells::attrs::UNDERLINE_SHIFT;
            }
        }
        screen.touch_row(r as u16);
    }
    screen.cursor = term_cells::Cursor {
        col: 2,
        row: 0,
        visible: true,
        shape: term_cells::CursorShape::Block,
        blink: false,
    };

    let cell_size = (12.0f32, 24.0f32);
    let bw = f32::from(screen.cols) * cell_size.0;
    let bh = f32::from(screen.rows) * cell_size.1;
    let tw = bw as u32;
    let th = (bh as u32) + 32;
    let mut hud = glyph_ui::UiDrawList::new(tw as f32, th as f32);
    hud.texts.push(glyph_ui::UiText {
        pos: [8.0, bh + 6.0],
        text: "HUD Status: 100% crisp".to_owned(),
        color: [0.95, 0.9, 0.4, 1.0],
        font_px: 18.0,
        max_width: Some(tw as f32 - 16.0),
        z: 1.0,
    });
    let cam = StageCamera {
        target: Vec3::new(tw as f32 * 0.5, -(th as f32) * 0.5, 0.0),
        ..StageCamera::default()
    };
    let make_frame = |mode: Option<GlyphRenderMode>| {
        let win = WindowDraw {
            id: WindowId(71),
            transform: Transform3D::from_translation(Vec3::new(0.0, 0.0, 0.0)),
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
                cursor_visible: true,
                selection: None,
            },
            overlays: &[],
            glyph_mode: None,
        };
        let hud_layer = HudLayerDraw {
            layer_id: LayerSurfaceId(71),
            rect: Rect2D::new(0.0, 0.0, tw as f32, th as f32),
            draw_list: &hud,
        };
        (win, hud_layer, mode)
    };

    let (win_a, hud_a, mode_a) = make_frame(Some(GlyphRenderMode::AnalyticSlug));
    let frame_a = ComposeFrame {
        output_id: OutputId(1),
        camera: cam,
        clear_color: [0.05, 0.06, 0.09, 1.0],
        windows: &[win_a],
        hud_layers: &[hud_a],
        drag_hint: None,
        glyph_mode: mode_a,
    };
    let px_analytic = comp.render_to_rgba(&gpu, tw, th, &frame_a);
    let stats_a = comp.stats();
    assert_eq!(stats_a.glyph_cache_bakes, 0);
    let dump_a = comp.inspect_last_plan().expect("plan after analytic");
    assert!(dump_a.draws.iter().any(|d| d.kind == "terminal"));
    assert!(dump_a.draws.iter().any(|d| d.kind == "cells"));

    let (win_c, hud_c, mode_c) = make_frame(Some(GlyphRenderMode::CachedAtlas));
    let frame_c = ComposeFrame {
        output_id: OutputId(1),
        camera: cam,
        clear_color: [0.05, 0.06, 0.09, 1.0],
        windows: &[win_c],
        hud_layers: &[hud_c],
        drag_hint: None,
        glyph_mode: mode_c,
    };
    let px_cached_1 = comp.render_to_rgba(&gpu, tw, th, &frame_c);
    let stats_c1 = comp.stats();
    assert!(
        stats_c1.glyph_cache_bakes > 20,
        "first CachedAtlas frame must bake unique glyphs, got {stats_c1:?}"
    );
    let dump_c = comp.inspect_last_plan().expect("plan after cached");
    assert!(dump_c.draws.iter().any(|d| d.kind == "terminal_cached"));
    assert!(dump_c.draws.iter().any(|d| d.kind == "cells_cached"));

    // Second frame with identical content: zero bakes, zero uploads, byte-identical output.
    let px_cached_2 = comp.render_to_rgba(&gpu, tw, th, &frame_c);
    let stats_c2 = comp.stats();
    assert_eq!(stats_c2.glyph_cache_bakes, 0, "steady state: {stats_c2:?}");
    assert_eq!(stats_c2.terminal_uploads, 0, "steady state: {stats_c2:?}");
    assert_eq!(
        stats_c2.terminal_rows_rebuilt, 0,
        "steady state: {stats_c2:?}"
    );
    assert_eq!(
        px_cached_1, px_cached_2,
        "steady state frame must be identical"
    );

    // Verify glyphs actually drew bright ink pixels and match analytic Slug tightly.
    let mut bright_ink = 0usize;
    let mut term_max_diff = 0u32;
    let mut term_sum_diff = 0u64;
    let mut term_max_xy = (0u32, 0u32);
    let mut hud_max_diff = 0u32;
    let mut hud_sum_diff = 0u64;
    let mut hud_max_xy = (0u32, 0u32);
    let term_h = bh as u32;
    for y in 0..th {
        for x in 0..tw {
            let idx = (y * tw + x) as usize * 4;
            let a = &px_analytic[idx..idx + 4];
            let c = &px_cached_1[idx..idx + 4];
            if a[0] > 180 && a[1] > 180 && a[2] > 180 {
                bright_ink += 1;
            }
            let mut px_d = 0u32;
            for ch in 0..4 {
                px_d = px_d.max(u32::from(a[ch].abs_diff(c[ch])));
                if y < term_h {
                    term_sum_diff += u64::from(a[ch].abs_diff(c[ch]));
                } else {
                    hud_sum_diff += u64::from(a[ch].abs_diff(c[ch]));
                }
            }
            if y < term_h {
                if px_d > term_max_diff {
                    term_max_diff = px_d;
                    term_max_xy = (x, y);
                }
            } else if px_d > hud_max_diff {
                hud_max_diff = px_d;
                hud_max_xy = (x, y);
            }
        }
    }
    let term_mean = term_sum_diff as f64 / (tw * term_h * 4) as f64;
    let hud_mean = hud_sum_diff as f64 / (tw * (th - term_h) * 4) as f64;
    dump_sized("stage2-analytic", tw, th, &px_analytic);
    dump_sized("stage2-cached", tw, th, &px_cached_1);
    assert!(
        bright_ink > 200,
        "test scene must draw real glyph ink: {bright_ink}"
    );
    assert!(
        term_mean < 0.05 && term_max_diff <= 4,
        "CachedAtlas terminal (integer cell grid) must match AnalyticSlug tightly (mean={term_mean:.4}, max={term_max_diff} at {term_max_xy:?})"
    );
    assert!(
        hud_mean < 2.0,
        "CachedAtlas HUD text must closely match AnalyticSlug (mean={hud_mean:.4}, max={hud_max_diff} at {hud_max_xy:?})"
    );
}

#[test]
fn gpu_stage2_explicit_mode_precedence_and_oversized_fallback() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

    let mut screen = Screen::new(8, 2);
    for (c, ch) in "Hi!".chars().enumerate() {
        screen.row_mut(0)[c].content = ch as u32;
        screen.row_mut(0)[c].fg = term_cells::rgb(240, 240, 240);
    }
    screen.touch_row(0);

    // Explicitly mix AnalyticSlug (window 1) and CachedAtlas (window 2) in one frame under a
    // Perspective camera (verifying there is NO implicit 2D-vs-3D camera heuristic).
    comp.set_glyph_mode(GlyphRenderMode::CachedAtlas);
    let win_analytic = WindowDraw {
        id: WindowId(81),
        transform: Transform3D::from_translation(Vec3::new(0.0, 0.0, 0.0)),
        bounds: Bounds3D::flat(96.0, 48.0),
        clip: None,
        focused: false,
        urgent: false,
        kill_arm_progress: 0.0,
        opacity: 1.0,
        title_bar: None,
        content: WindowContent::Terminal {
            screen: &screen,
            cell_size: (12.0, 24.0),
            cursor_visible: false,
            selection: None,
        },
        overlays: &[],
        glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
    };
    let win_cached = WindowDraw {
        id: WindowId(82),
        transform: Transform3D::from_translation(Vec3::new(110.0, 0.0, 0.0)),
        bounds: Bounds3D::flat(96.0, 48.0),
        clip: None,
        focused: false,
        urgent: false,
        kill_arm_progress: 0.0,
        opacity: 1.0,
        title_bar: None,
        content: WindowContent::Terminal {
            screen: &screen,
            cell_size: (12.0, 24.0),
            cursor_visible: false,
            selection: None,
        },
        overlays: &[],
        glyph_mode: None,
    };
    let mut hud = glyph_ui::UiDrawList::new(W as f32, H as f32);
    // Normal 18px text (cached) + oversized 80px text (> CACHE_MAX_GLYPH_H=64 -> analytic overflow).
    hud.texts.push(glyph_ui::UiText {
        pos: [12.0, 12.0],
        text: "small".to_owned(),
        color: [1.0, 1.0, 1.0, 1.0],
        font_px: 18.0,
        max_width: None,
        z: 1.0,
    });
    hud.texts.push(glyph_ui::UiText {
        pos: [12.0, 48.0],
        text: "BIG".to_owned(),
        color: [1.0, 0.5, 0.2, 1.0],
        font_px: 80.0,
        max_width: None,
        z: 1.0,
    });
    let hud_layers = [HudLayerDraw {
        layer_id: LayerSurfaceId(81),
        rect: Rect2D::new(0.0, 0.0, W as f32, H as f32),
        draw_list: &hud,
    }];
    let mixed_frame = ComposeFrame {
        output_id: OutputId(1),
        camera: perspective_camera(),
        clear_color: [0.0, 0.0, 0.0, 1.0],
        windows: &[win_analytic, win_cached],
        hud_layers: &hud_layers,
        drag_hint: None,
        glyph_mode: None,
    };
    let px_mixed = comp.render_to_rgba(&gpu, W, H, &mixed_frame);
    let dump = comp.inspect_last_plan().expect("plan after mixed");
    assert!(
        dump.draws.iter().any(|d| d.kind == "terminal"),
        "per-window AnalyticSlug override must emit analytic terminal draw: {:?}",
        dump.draws
    );
    assert!(
        dump.draws.iter().any(|d| d.kind == "terminal_cached"),
        "inherited CachedAtlas must emit cached terminal draw even in Perspective: {:?}",
        dump.draws
    );
    assert!(
        dump.draws
            .iter()
            .any(|d| d.pass == "hud" && d.kind == "cells_cached"),
        "small HUD text must use cells_cached: {:?}",
        dump.draws
    );
    assert!(
        dump.draws
            .iter()
            .any(|d| d.pass == "hud" && d.kind == "cells"),
        "oversized 80px HUD text must fall back to analytic cells: {:?}",
        dump.draws
    );

    // Oversized 80px "BIG" text must actually render orange pixels (not clipped or dropped).
    let orange_px = px_mixed
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[0] > 200 && p[1] > 80 && p[1] < 180 && p[2] < 90)
        .count();
    assert!(
        orange_px > 200,
        "oversized 80px glyph fallback must render visibly, got {orange_px} px"
    );

    // Oversized terminal cell (> 64px tall) in CachedAtlas mode falls back cleanly via TerminalOverflow.
    let make_big_term = |mode: GlyphRenderMode| WindowDraw {
        id: WindowId(83),
        transform: Transform3D::from_translation(Vec3::new(0.0, 0.0, 0.0)),
        bounds: Bounds3D::flat(320.0, 160.0),
        clip: None,
        focused: false,
        urgent: false,
        kill_arm_progress: 0.0,
        opacity: 1.0,
        title_bar: None,
        content: WindowContent::Terminal {
            screen: &screen,
            cell_size: (40.0, 80.0),
            cursor_visible: false,
            selection: None,
        },
        overlays: &[],
        glyph_mode: Some(mode),
    };
    let big_term_cached_win = [make_big_term(GlyphRenderMode::CachedAtlas)];
    let big_term_frame = ComposeFrame {
        output_id: OutputId(1),
        camera: StageCamera {
            target: Vec3::new(160.0, -80.0, 0.0),
            ..StageCamera::default()
        },
        clear_color: [0.0, 0.0, 0.0, 1.0],
        windows: &big_term_cached_win,
        hud_layers: &[],
        drag_hint: None,
        glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
    };
    let px_big_cached = comp.render_to_rgba(&gpu, 320, 160, &big_term_frame);
    let dump_big = comp.inspect_last_plan().expect("plan after big term");
    assert!(
        dump_big.draws.iter().any(|d| d.kind == "terminal_overflow"),
        "oversized terminal cells must emit terminal_overflow: {:?}",
        dump_big.draws
    );
    let big_term_analytic_win = [make_big_term(GlyphRenderMode::AnalyticSlug)];
    let big_analytic_frame = ComposeFrame {
        windows: &big_term_analytic_win,
        ..big_term_frame
    };
    let px_big_analytic = comp.render_to_rgba(&gpu, 320, 160, &big_analytic_frame);
    assert_eq!(
        px_big_cached, px_big_analytic,
        "oversized terminal fallback must be pixel-identical to AnalyticSlug"
    );
}

#[test]
fn gpu_stage2_incremental_row_gen_rebuilds_only_dirty_rows() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    comp.set_glyph_mode(GlyphRenderMode::CachedAtlas);

    let mut screen = Screen::new(16, 12);
    screen.default_bg = term_cells::rgb(10, 12, 16);
    screen.default_fg = term_cells::rgb(235, 235, 235);
    for r in 0..12u16 {
        for (c, ch) in format!("row-{r:02} ok").chars().enumerate() {
            screen.row_mut(r)[c].content = ch as u32;
            screen.row_mut(r)[c].fg = screen.default_fg;
        }
        screen.touch_row(r);
    }
    screen.cursor = term_cells::Cursor {
        col: 1,
        row: 2,
        visible: true,
        shape: term_cells::CursorShape::Block,
        blink: false,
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
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Terminal {
                screen: s,
                cell_size,
                cursor_visible,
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
    screen.row_mut(4)[0].content = 'X' as u32;
    screen.row_mut(4)[0].bg = term_cells::rgb(220, 40, 40);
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
        for r in 0..8u16 {
            for (c, ch) in format!("{prefix}-{r:02} item").chars().enumerate() {
                s.row_mut(r)[c].content = ch as u32;
                s.row_mut(r)[c].fg = fg;
                s.row_mut(r)[c].bg = bg;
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
fn gpu_stage2_reload_cells_shader_invalidates_and_rebakes_glyph_cache() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    comp.set_glyph_mode(GlyphRenderMode::CachedAtlas);

    let mut hud = glyph_ui::UiDrawList::new(160.0, 64.0);
    hud.texts.push(glyph_ui::UiText {
        pos: [8.0, 16.0],
        text: "RELOAD".to_owned(),
        color: [1.0, 1.0, 1.0, 1.0],
        font_px: 20.0,
        max_width: None,
        z: 1.0,
    });
    let frame = ComposeFrame {
        output_id: OutputId(1),
        camera: ortho_camera(),
        clear_color: [0.0, 0.0, 0.0, 1.0],
        windows: &[],
        hud_layers: &[HudLayerDraw {
            layer_id: LayerSurfaceId(95),
            rect: Rect2D::new(0.0, 0.0, 160.0, 64.0),
            draw_list: &hud,
        }],
        drag_hint: None,
        glyph_mode: None,
    };

    let _ = comp.render_to_rgba(&gpu, 160, 64, &frame);
    assert!(comp.stats().glyph_cache_bakes > 0);
    let _ = comp.render_to_rgba(&gpu, 160, 64, &frame);
    assert_eq!(comp.stats().glyph_cache_bakes, 0);

    // Reloading `StageShaderKind::Cells` (unified `glyph_field_derived.wgsl`) must rebuild the
    // bake pipeline and clear the cached atlas.
    comp.reload_shader(
        &gpu.device,
        StageShaderKind::Cells,
        GLYPH_FIELD_DERIVED_WGSL,
    )
    .expect("reload built-in unified cells shader");
    let _ = comp.render_to_rgba(&gpu, 160, 64, &frame);
    assert!(
        comp.stats().glyph_cache_bakes > 0,
        "reload_shader(Cells) must force glyph cache re-bake"
    );
}

#[test]
fn gpu_stage2_midframe_atlas_wrap_replans_both_windows_cleanly() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    comp.set_glyph_mode(GlyphRenderMode::CachedAtlas);

    let mut s1 = Screen::new(8, 2);
    for (c, ch) in "WIN_ONE".chars().enumerate() {
        s1.row_mut(0)[c].content = ch as u32;
        s1.row_mut(0)[c].fg = term_cells::rgb(240, 240, 240);
    }
    s1.touch_row(0);
    let mut s2 = Screen::new(8, 2);
    for (c, ch) in "WIN_TWO!".chars().enumerate() {
        s2.row_mut(0)[c].content = ch as u32;
        s2.row_mut(0)[c].fg = term_cells::rgb(120, 240, 160);
    }
    s2.touch_row(0);

    let cell_size = (12.0f32, 24.0f32);
    let cam = StageCamera {
        target: Vec3::new(110.0, -32.0, 0.0),
        ..StageCamera::default()
    };
    let wins = [
        WindowDraw {
            id: WindowId(96),
            transform: Transform3D::from_translation(Vec3::new(4.0, -4.0, 0.0)),
            bounds: Bounds3D::flat(96.0, 48.0),
            clip: None,
            focused: false,
            urgent: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Terminal {
                screen: &s1,
                cell_size,
                cursor_visible: false,
                selection: None,
            },
            overlays: &[],
            glyph_mode: None,
        },
        WindowDraw {
            id: WindowId(97),
            transform: Transform3D::from_translation(Vec3::new(112.0, -4.0, 0.0)),
            bounds: Bounds3D::flat(96.0, 48.0),
            clip: None,
            focused: false,
            urgent: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Terminal {
                screen: &s2,
                cell_size,
                cursor_visible: false,
                selection: None,
            },
            overlays: &[],
            glyph_mode: None,
        },
    ];
    let frame_analytic = ComposeFrame {
        output_id: OutputId(1),
        camera: cam,
        clear_color: [0.0, 0.0, 0.0, 1.0],
        windows: &wins,
        hud_layers: &[],
        drag_hint: None,
        glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
    };
    let px_analytic = comp.render_to_rgba(&gpu, 220, 64, &frame_analytic);

    // Fill the atlas to exact capacity minus 6 slots (12x24 + 2px gutter = 14x26 per tile).
    // Window 1 ("WIN_ONE", 6 unique glyphs) packs in `epoch_pre_wrap`, then Window 2 ("WIN_TWO!",
    // +2 unique glyphs) overflows and forces a mid-frame wrap + full replan of both windows.
    comp.ensure_glyph_cache(&gpu);
    let epoch_pre_wrap = {
        let atlas = &mut comp.glyph_cache.as_mut().expect("glyph cache").atlas;
        atlas.clear();
        let cols = usize::from(atlas.width()) / 14;
        let rows = usize::from(atlas.height()) / 26;
        let cap = cols * rows;
        for i in 0..cap.saturating_sub(6) {
            let _ = atlas.get_or_insert(glyph_font::GlyphCacheKey {
                slot: 400_000 + i as u32,
                width_px: 12,
                height_px: 24,
            });
        }
        let _ = atlas.take_bakes();
        atlas.epoch()
    };

    let frame_both = ComposeFrame {
        glyph_mode: Some(GlyphRenderMode::CachedAtlas),
        ..frame_analytic
    };
    let px_both = comp.render_to_rgba(&gpu, 220, 64, &frame_both);
    let epoch_post_wrap = comp
        .glyph_cache
        .as_ref()
        .expect("glyph cache")
        .atlas
        .epoch();
    assert!(
        epoch_post_wrap > epoch_pre_wrap,
        "test must have triggered a mid-frame wrap ({epoch_pre_wrap} -> {epoch_post_wrap})"
    );
    let max_diff = px_analytic
        .iter()
        .zip(px_both.iter())
        .map(|(&a, &b)| a.abs_diff(b))
        .max()
        .unwrap_or(0);
    assert!(
        max_diff <= 4,
        "both windows after mid-frame wrap must match AnalyticSlug (max_diff={max_diff})"
    );
}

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
fn gpu_slug_vertical_stems_have_smooth_midtones_and_live_text_config_takes_effect() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

    let mut screen = Screen::new(32, 3);
    screen.default_bg = term_cells::rgb(12, 16, 24);
    screen.default_fg = term_cells::rgb(228, 234, 244);
    let rows = [
        "Il1|![]{}() HHH MMM NNN ||| iii",
        "The quick brown fox jumps 012345",
        "=== --- ___ ooo eee ccc sss ggg",
    ];
    let default_fg = screen.default_fg;
    for (r, line) in rows.iter().enumerate() {
        for (c, ch) in line.chars().enumerate() {
            let cell = &mut screen.row_mut(r as u16)[c];
            cell.content = ch as u32;
            cell.fg = default_fg;
        }
        screen.touch_row(r as u16);
    }
    screen.cursor.visible = false;

    let cell_size = (9.0f32, 20.0f32);
    let bw = f32::from(screen.cols) * cell_size.0;
    let bh = f32::from(screen.rows) * cell_size.1;
    let (tw, th) = (bw as u32, bh as u32);
    let cam = StageCamera {
        target: Vec3::new(bw * 0.5, -bh * 0.5, 0.0),
        ..StageCamera::default()
    };
    let render_with = |comp: &mut StageCompositor, mode: GlyphRenderMode| {
        let win = WindowDraw {
            id: WindowId(91),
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
                selection: None,
            },
            overlays: &[],
            glyph_mode: Some(mode),
        };
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: cam,
            clear_color: [0.05, 0.06, 0.09, 1.0],
            windows: &[win],
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: None,
        };
        comp.render_to_rgba(&gpu, tw, th, &frame)
    };

    // 1. Default config eliminates the 0.50..0.87 midtone gap on vertical stems.
    let px_default = render_with(&mut comp, GlyphRenderMode::AnalyticSlug);
    let bg_luma = (12.0 + 16.0 + 24.0) / (3.0 * 255.0);
    let fg_luma = (228.0 + 234.0 + 244.0) / (3.0 * 255.0);
    let mut ink_total = 0usize;
    let mut mid_50_87 = 0usize;
    for px in px_default.as_chunks::<4>().0 {
        let l = (f32::from(px[0]) + f32::from(px[1]) + f32::from(px[2])) / (3.0 * 255.0);
        if l > bg_luma + 0.02 {
            ink_total += 1;
            let norm = ((l - bg_luma) / (fg_luma - bg_luma)).clamp(0.0, 1.0);
            if (0.50..0.875).contains(&norm) {
                mid_50_87 += 1;
            }
        }
    }
    let mid_frac = mid_50_87 as f32 / ink_total.max(1) as f32;
    assert!(
        ink_total > 800 && mid_frac >= 0.20,
        "vertical stems must populate smooth 0.50..0.87 midtones (ink={ink_total}, mid_frac={mid_frac:.3})"
    );

    // 2. CachedAtlas matches AnalyticSlug tightly under non-unit gamma & softness.
    let px_cached = render_with(&mut comp, GlyphRenderMode::CachedAtlas);
    let max_diff = px_default
        .iter()
        .zip(px_cached.iter())
        .map(|(&a, &b)| a.abs_diff(b))
        .max()
        .unwrap_or(0);
    assert!(
        max_diff <= 4,
        "CachedAtlas must match AnalyticSlug under perceptual gamma+softness (max_diff={max_diff})"
    );

    // 3. Live TextRenderConfig updates (gamma + weight) measurably change rendered ink energy.
    let ink_energy = |buf: &[u8]| -> u64 {
        buf.as_chunks::<4>()
            .0
            .iter()
            .map(|p| u64::from(p[0]) + u64::from(p[1]) + u64::from(p[2]))
            .sum()
    };
    comp.set_text_render_config(
        &gpu,
        crate::batch::TextRenderConfig {
            gamma: 1.0,
            softness: 1.0,
            font_weight: 300.0,
        },
    );
    let px_light = render_with(&mut comp, GlyphRenderMode::AnalyticSlug);
    comp.set_text_render_config(
        &gpu,
        crate::batch::TextRenderConfig {
            gamma: 1.0,
            softness: 1.0,
            font_weight: 700.0,
        },
    );
    let px_heavy = render_with(&mut comp, GlyphRenderMode::AnalyticSlug);
    assert!(
        ink_energy(&px_heavy) > ink_energy(&px_light) + 100_000,
        "live font_weight 300 -> 700 must measurably thicken rendered strokes ({} vs {})",
        ink_energy(&px_heavy),
        ink_energy(&px_light)
    );
    comp.set_text_render_config(
        &gpu,
        crate::batch::TextRenderConfig {
            gamma: 2.0,
            ..crate::batch::TextRenderConfig::default()
        },
    );
    let px_soft_gamma = render_with(&mut comp, GlyphRenderMode::AnalyticSlug);
    assert!(
        differing_pixels(&px_default, &px_soft_gamma) > 500,
        "live gamma default -> 2.0 must visibly change light-on-dark edge pixels"
    );
}

#[test]
fn gpu_cached_atlas_is_lazy_zero_alloc_in_analytic_mode() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    assert!(
        comp.supports_glyph_cache(),
        "test GPU adapter should advertise R8Unorm/Rgba8Unorm cache support"
    );
    assert!(
        !comp.glyph_cache_allocated(),
        "StageCompositor::new must not eagerly allocate CachedAtlas GPU resources"
    );
    assert!(
        !comp.pipelines[&OFFSCREEN_FORMAT]
            .0
            .contains_key(&CACHED_KEY),
        "AnalyticSlug startup must not compile CellsCached pipeline"
    );

    let screen = terminal_screen();
    let hud = hud_list();
    let win = WindowDraw {
        id: WindowId(120),
        transform: Transform3D::from_translation(Vec3::new(10.0, -10.0, 0.0)),
        bounds: Bounds3D::flat(260.0, 140.0),
        clip: None,
        focused: true,
        urgent: false,
        kill_arm_progress: 0.0,
        opacity: 1.0,
        title_bar: None,
        content: WindowContent::Terminal {
            screen: &screen,
            cell_size: CELL,
            cursor_visible: false,
            selection: None,
        },
        overlays: &[],
        glyph_mode: None,
    };
    let hud_layer = HudLayerDraw {
        layer_id: LayerSurfaceId(1),
        rect: Rect2D::new(0.0, 0.0, W as f32, H as f32),
        draw_list: &hud,
    };
    let frame_analytic = ComposeFrame {
        output_id: OutputId(1),
        camera: ortho_camera(),
        clear_color: CLEAR,
        windows: &[win],
        hud_layers: &[hud_layer],
        drag_hint: None,
        glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
    };

    // Pure AnalyticSlug rendering (including overdraw debug mode) keeps CachedAtlas unallocated.
    let _ = comp.render_to_rgba(&gpu, W, H, &frame_analytic);
    comp.set_debug_overlay(DebugOverlayFlags {
        overdraw: true,
        ..DebugOverlayFlags::default()
    });
    let _ = comp.render_to_rgba(&gpu, W, H, &frame_analytic);
    comp.set_debug_overlay(DebugOverlayFlags::default());

    assert!(
        !comp.glyph_cache_allocated(),
        "AnalyticSlug renders must leave glyph_cache unallocated"
    );
    assert!(
        !comp.pipelines[&OFFSCREEN_FORMAT]
            .0
            .contains_key(&CACHED_KEY)
            && !comp.pipelines[&OFFSCREEN_FORMAT]
                .0
                .contains_key(&OVERDRAW_CACHED_KEY),
        "AnalyticSlug renders must not build CellsCached pipelines"
    );
    let mem_before = comp.gpu_memory_stats();

    // First CachedAtlas request lazily allocates the coverage texture, bake pipeline, and draw pipeline.
    let frame_cached = ComposeFrame {
        glyph_mode: Some(GlyphRenderMode::CachedAtlas),
        ..frame_analytic
    };
    let _ = comp.render_to_rgba(&gpu, W, H, &frame_cached);
    assert!(
        comp.glyph_cache_allocated(),
        "CachedAtlas render must lazily allocate glyph_cache"
    );
    assert!(
        comp.pipelines[&OFFSCREEN_FORMAT]
            .0
            .contains_key(&CACHED_KEY),
        "CachedAtlas render must lazily build CellsCached pipeline"
    );
    assert!(comp.stats().glyph_cache_bakes > 0);
    let mem_after = comp.gpu_memory_stats();
    assert!(
        mem_after.atlas_texture_bytes >= mem_before.atlas_texture_bytes + 512 * 512,
        "lazy coverage atlas allocation must appear in atlas_texture_bytes ({} -> {})",
        mem_before.atlas_texture_bytes,
        mem_after.atlas_texture_bytes
    );
}

#[test]
fn gpu_terminal_emoji_clusters_cjk_sprites_and_tofu_render_in_both_modes() {
    use term_cells::{attrs, CLUSTER_BASE};

    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    assert!(
        comp.font()
            .and_then(StageFontMetrics::emoji_source)
            .is_some(),
        "default StageCompositor must wire SparseEmojiSource"
    );

    let mut screen = Screen::new(30, 3);
    screen.default_bg = rgb(10, 14, 22);
    // Vivid neon-green foreground so monochrome Slug glyphs (`g > r + 60 && g > b + 60`) are
    // unmistakably distinct from untinted full-colour emojis (including blue-grey silhouettes).
    let fg = rgb(30, 255, 110);
    screen.default_fg = fg;
    screen.cursor.visible = false;

    let put_ch =
        |screen: &mut Screen, row: u16, col: usize, ch: char, width: u8, bg: u32, a: u16| {
            screen.row_mut(row)[col] = Cell {
                content: ch as u32,
                fg,
                bg,
                attrs: a,
                width,
                ..Cell::BLANK
            };
            if width == 2 {
                screen.row_mut(row)[col + 1] = Cell {
                    content: 0,
                    fg,
                    bg,
                    attrs: a,
                    width: 0,
                    ..Cell::BLANK
                };
            }
        };
    let put_cluster = |screen: &mut Screen, row: u16, col: usize, text: &str, width: u8| {
        let idx = screen.clusters.len() as u32;
        screen.clusters.push(text.to_owned());
        screen.row_mut(row)[col] = Cell {
            content: CLUSTER_BASE + idx,
            fg,
            width,
            ..Cell::BLANK
        };
        if width == 2 {
            screen.row_mut(row)[col + 1] = Cell {
                content: 0,
                fg,
                width: 0,
                ..Cell::BLANK
            };
        }
    };

    // Row 0: ASCII, CJK, single emojis, VS16 heart, VS15 heart, ?2027h ZWJ family, skin-tone,
    // box-drawing sprites, BMP Emoji_Presentation=Yes (⚡, ⌚), and unassigned -> U+FFFD tofu.
    put_ch(&mut screen, 0, 0, 'A', 1, 0, 0);
    put_ch(&mut screen, 0, 2, '漢', 2, 0, 0);
    put_ch(&mut screen, 0, 5, '🔥', 2, 0, 0);
    put_ch(&mut screen, 0, 8, '😀', 2, 0, 0);
    put_cluster(&mut screen, 0, 11, "\u{2764}\u{FE0F}", 2); // ❤️ VS16 colour emoji
    put_cluster(&mut screen, 0, 14, "\u{2764}\u{FE0E}", 1); // ❤︎ VS15 monochrome text
    put_cluster(&mut screen, 0, 16, "👨\u{200D}👩\u{200D}👧", 2); // 👨‍👩‍👧 ZWJ family
    put_cluster(&mut screen, 0, 19, "👍🏽", 2); // 👍🏽 skin-tone modifier
    put_ch(&mut screen, 0, 22, '┌', 1, 0, 0);
    put_ch(&mut screen, 0, 23, '─', 1, 0, 0);
    put_ch(&mut screen, 0, 24, '┐', 1, 0, 0);
    put_ch(&mut screen, 0, 26, '\u{10FF00}', 1, 0, 0); // Unassigned -> U+FFFD tofu
    screen.touch_row(0);

    // Row 1: aspect-true centred 🚀 over #005f87 fill + DIM 🔥 vs normal 🔥 + BMP ⚡ & ⌚.
    let fill_bg = rgb(0x00, 0x5f, 0x87);
    put_ch(&mut screen, 1, 2, '🚀', 2, fill_bg, 0);
    put_ch(&mut screen, 1, 6, '🔥', 2, 0, attrs::DIM);
    put_ch(&mut screen, 1, 10, '🔥', 2, 0, 0);
    put_ch(&mut screen, 1, 14, '⚡', 2, 0, 0);
    put_ch(&mut screen, 1, 18, '⌚', 2, 0, 0);
    screen.touch_row(1);

    let cell_size = (16.0f32, 28.0f32);
    let bw = f32::from(screen.cols) * cell_size.0;
    let bh = f32::from(screen.rows) * cell_size.1;
    let (tw, th) = (bw as u32, bh as u32);
    let cam = StageCamera {
        target: Vec3::new(bw * 0.5, -bh * 0.5, 0.0),
        ..StageCamera::default()
    };

    let render_mode = |comp: &mut StageCompositor, mode: GlyphRenderMode| {
        let win = WindowDraw {
            id: WindowId(121),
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
                selection: None,
            },
            overlays: &[],
            glyph_mode: Some(mode),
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

    let px_analytic = render_mode(&mut comp, GlyphRenderMode::AnalyticSlug);
    assert!(!comp.glyph_cache_allocated());
    let px_cached = render_mode(&mut comp, GlyphRenderMode::CachedAtlas);
    assert!(comp.glyph_cache_allocated());

    let cell_stats = |buf: &[u8], row: u32, col_start: u32, col_span: u32| {
        let x0 = col_start * cell_size.0 as u32;
        let x1 = (col_start + col_span) * cell_size.0 as u32;
        let y0 = row * cell_size.1 as u32;
        let y1 = (row + 1) * cell_size.1 as u32;
        let mut fg_green_px = 0usize;
        let mut untinted_red_px = 0usize;
        let mut warm_px = 0usize;
        let mut chroma_px = 0usize;
        let mut luma_sum = 0u64;
        for y in y0..y1 {
            for x in x0..x1 {
                let i = ((y * tw + x) * 4) as usize;
                let (r, g, b) = (buf[i], buf[i + 1], buf[i + 2]);
                luma_sum += u64::from(r) + u64::from(g) + u64::from(b);
                if g > r.saturating_add(50) && g > b.saturating_add(30) && g > 100 {
                    fg_green_px += 1;
                }
                // Impossible for neon-green `fg = (30, 255, 110)` over dark `bg = (10, 14, 22)` at
                // any AA coverage (`r <= 30`), so `r > 55` proves untinted bitmap artwork.
                if r > 55 {
                    untinted_red_px += 1;
                    let max_c = r.max(g).max(b);
                    let min_c = r.min(g).min(b);
                    if max_c - min_c >= 30 {
                        chroma_px += 1;
                    }
                }
                if r > b.saturating_add(50) && r > 100 {
                    warm_px += 1;
                }
            }
        }
        (fg_green_px, untinted_red_px, warm_px, chroma_px, luma_sum)
    };

    for (label, buf) in [("AnalyticSlug", &px_analytic), ("CachedAtlas", &px_cached)] {
        // Monochrome green glyphs (ASCII, wide CJK, VS15 heart, box-drawing sprites, U+FFFD tofu).
        for (name, col, span, min_px) in [
            ("ASCII 'A'", 0, 1, 15),
            ("wide CJK '漢'", 2, 2, 20),
            ("VS15 heart '❤︎'", 14, 1, 10),
            ("box sprites '┌─┐'", 22, 3, 25),
            ("U+FFFD tofu", 26, 1, 10),
        ] {
            let (fg_px, untinted_px, warm, _, _) = cell_stats(buf, 0, col, span);
            assert!(
                fg_px >= min_px && untinted_px == 0 && warm == 0,
                "{label} {name}: expected >= {min_px} fg-tinted px and 0 untinted px, got fg={fg_px} untinted={untinted_px} warm={warm}"
            );
        }

        // Warm-coloured untinted emojis (must have vivid warm RGB even with green terminal `fg`).
        for (name, col, span) in [
            ("fire '🔥'", 5, 2),
            ("grin '😀'", 8, 2),
            ("VS16 heart '❤️'", 11, 2),
            ("skin-tone '👍🏽'", 19, 2),
        ] {
            let (fg_px, untinted_px, warm, chroma, _) = cell_stats(buf, 0, col, span);
            assert!(
                warm >= 40 && untinted_px >= 40 && chroma >= 40 && fg_px == 0,
                "{label} {name}: expected vivid warm untinted emoji pixels, got fg={fg_px} untinted={untinted_px} warm={warm} chroma={chroma}"
            );
        }

        // ZWJ family '👨‍👩‍👧' (Unicode 15.1 Noto Color Emoji grey silhouettes: `r > 55` proves real
        // untinted bitmap artwork, impossible from neon-green terminal `fg`, and `fg_px == 0`).
        let (fam_fg, fam_untinted, _, _, _) = cell_stats(buf, 0, 16, 2);
        assert!(
            fam_untinted >= 100 && fam_fg == 0,
            "{label} ZWJ family '👨‍👩‍👧': expected >= 100 untinted bitmap px and 0 fg-green px, got fg={fam_fg} untinted={fam_untinted}"
        );

        // Aspect-true horizontal centring on 🚀 over #005f87 fill: for cell_size=(16,28)
        // (box_w=32, box_h=28, emoji aspect 136/128=1.0625 => quad_w=29.75, 1.125 px side margin),
        // the leftmost and rightmost 1 px columns inside cols 2..4 stay pure #005f87 while the
        // interior draws vivid rocket colour (never stretched across the full 32 px).
        let rocket_mid_y = cell_size.1 as u32 + cell_size.1 as u32 / 2;
        for (strip_name, sx) in [
            ("left", 2 * cell_size.0 as u32),
            ("right", 4 * cell_size.0 as u32 - 1),
        ] {
            let i = ((rocket_mid_y * tw + sx) * 4) as usize;
            let p = [buf[i], buf[i + 1], buf[i + 2]];
            assert!(
                p[0] <= 4 && p[1].abs_diff(0x5f) <= 4 && p[2].abs_diff(0x87) <= 4,
                "{label} 🚀 {strip_name} aspect-margin strip must stay pure #005f87, got {p:?}"
            );
        }
        let (_, _, rocket_warm, _, _) = cell_stats(buf, 1, 2, 2);
        assert!(
            rocket_warm >= 25,
            "{label} 🚀 must draw coloured ink inside centred box (got {rocket_warm})"
        );

        // BMP Emoji_Presentation=Yes (⚡, ⌚) render untinted full-colour bitmaps.
        for (name, col) in [("lightning '⚡'", 14u32), ("watch '⌚'", 18u32)] {
            let (fg_px, untinted_px, _, _, _) = cell_stats(buf, 1, col, 2);
            assert!(
                untinted_px >= 35 && fg_px == 0,
                "{label} {name}: expected >= 35 untinted colour pixels and 0 fg-green px, got fg={fg_px} untinted={untinted_px}"
            );
        }

        // `attrs::DIM` dims emoji alpha without destroying colour chroma.
        let (_, _, dim_warm, _, dim_luma) = cell_stats(buf, 1, 6, 2);
        let (_, _, norm_warm, _, norm_luma) = cell_stats(buf, 1, 10, 2);
        assert!(
            dim_warm >= 20 && dim_luma < norm_luma,
            "{label} DIM 🔥 must remain coloured ({dim_warm}/{norm_warm}) with lower luminance ({dim_luma} < {norm_luma})"
        );
    }

    // Both modes route colour emojis through `glyph_field_derived.wgsl` + `SparseEmojiTexture`, so
    // emoji cell pixels match tightly between `AnalyticSlug` and `CachedAtlas`.
    let mut emoji_max_diff = 0u8;
    for col_start in [5u32, 8, 11, 16, 19] {
        for y in 0..cell_size.1 as u32 {
            for x in (col_start * cell_size.0 as u32)..((col_start + 2) * cell_size.0 as u32) {
                let i = ((y * tw + x) * 4) as usize;
                for c in 0..4 {
                    emoji_max_diff =
                        emoji_max_diff.max(px_analytic[i + c].abs_diff(px_cached[i + c]));
                }
            }
        }
    }
    assert!(
        emoji_max_diff <= 2,
        "AnalyticSlug vs CachedAtlas emoji cells must match closely (max_diff={emoji_max_diff})"
    );

    // Non-sRGB render target (`Rgba8Unorm`) applies exact IEC `linear_to_srgb3` to `emoji_tex`
    // samples so opaque emoji interior colours match the sRGB target (not darkened linear RGB).
    let unorm_tex = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("emoji non-srgb target"),
        size: wgpu::Extent3d {
            width: tw,
            height: th,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let unorm_view = unorm_tex.create_view(&Default::default());
    let unorm_depth = glyph_gpu::create_depth(&gpu.device, STAGE_DEPTH_FORMAT, tw, th);
    {
        let win = WindowDraw {
            id: WindowId(121),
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
        comp.render(
            &gpu,
            StageTarget {
                color_view: &unorm_view,
                depth_view: &unorm_depth,
                color_format: wgpu::TextureFormat::Rgba8Unorm,
                width: tw,
                height: th,
                scale_factor: 1.0,
            },
            &frame,
        );
    }
    let px_unorm = read_pixels(&gpu, &unorm_tex).expect("read back Rgba8Unorm emoji target");
    // Compare mean RGB across warm interior pixels of 🔥 (cols 5..7) and 👍🏽 (cols 19..21):
    // missing `linear_to_srgb3` would darken midtones by ~60+ LSB.
    for (name, col_start) in [("🔥", 5u32), ("👍🏽", 19u32)] {
        let mut srgb_sum = [0u64; 3];
        let mut unorm_sum = [0u64; 3];
        let mut n = 0u64;
        for y in 0..cell_size.1 as u32 {
            for x in (col_start * cell_size.0 as u32)..((col_start + 2) * cell_size.0 as u32) {
                let i = ((y * tw + x) * 4) as usize;
                if px_analytic[i] > 140 {
                    for c in 0..3 {
                        srgb_sum[c] += u64::from(px_analytic[i + c]);
                        unorm_sum[c] += u64::from(px_unorm[i + c]);
                    }
                    n += 1;
                }
            }
        }
        assert!(n >= 20, "{name} expected >= 20 bright interior pixels");
        for c in 0..3 {
            let mean_srgb = srgb_sum[c] / n;
            let mean_unorm = unorm_sum[c] / n;
            assert!(
                mean_srgb.abs_diff(mean_unorm) <= 12,
                "{name} ch {c}: non-sRGB target ({mean_unorm}) diverged from sRGB target ({mean_srgb})"
            );
        }
    }

    // Live font-weight reload preserves SparseEmojiSource + SparseEmojiTexture cleanly.
    comp.set_text_render_config(
        &gpu,
        crate::batch::TextRenderConfig {
            font_weight: 640.0,
            ..crate::batch::TextRenderConfig::default()
        },
    );
    let px_reloaded = render_mode(&mut comp, GlyphRenderMode::AnalyticSlug);
    let (_, _, fire_after, _, _) = cell_stats(&px_reloaded, 0, 5, 2);
    assert!(
        fire_after >= 40,
        "colour emojis must keep rendering after live font_weight reload (got {fire_after})"
    );
}

#[test]
fn gpu_ui_text_emoji_zwj_cjk_renders_colored_non_overlapping_in_both_modes() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    let font_px = 26.0f32;
    let adv = comp.font().expect("font loaded").advance(font_px);

    // "A"(0..1) " "(1..2) "🔥"(2..4) " "(4..5) "漢"(5..7) " "(7..8) "👨‍👩‍👧"(8..10) " "(10..11) "👍🏽"(11..13)
    let text = "A 🔥 漢 👨\u{200D}👩\u{200D}👧 👍🏽";
    let bw = 360.0f32;
    let bh = 56.0f32;
    let (tw, th) = (bw as u32, bh as u32);
    let origin_x = 12.0f32;
    let origin_y = 14.0f32;

    let mut ui = UiDrawList::new(bw, bh);
    ui.rects.push(UiRect {
        rect: [0.0, 0.0, bw, bh],
        fill: [0.04, 0.05, 0.08, 1.0],
        border: [0.0; 4],
        border_width: 0.0,
        radius: 0.0,
        corners: 0,
        z: 0.0,
    });
    ui.texts.push(UiText {
        pos: [origin_x, origin_y],
        text: text.to_owned(),
        color: [0.12, 1.0, 0.43, 1.0], // neon green so monochrome vs colour emoji is unmistakable
        font_px,
        max_width: None,
        z: 0.1,
    });

    let cam = StageCamera {
        target: Vec3::new(bw * 0.5, -bh * 0.5, 0.0),
        ..StageCamera::default()
    };
    let render_mode = |comp: &mut StageCompositor, mode: GlyphRenderMode| {
        let win = WindowDraw {
            id: WindowId(122),
            transform: Transform3D::from_translation(Vec3::ZERO),
            bounds: Bounds3D::flat(bw, bh),
            clip: None,
            focused: false,
            urgent: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Ui(&ui),
            overlays: &[],
            glyph_mode: Some(mode),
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

    let px_analytic = render_mode(&mut comp, GlyphRenderMode::AnalyticSlug);
    let px_cached = render_mode(&mut comp, GlyphRenderMode::CachedAtlas);

    let span_stats = |buf: &[u8], col0: f32, col1: f32| {
        let x0 = (origin_x + col0 * adv).ceil().clamp(0.0, bw) as u32;
        let x1 = (origin_x + col1 * adv).floor().clamp(0.0, bw) as u32;
        let y0 = origin_y.floor() as u32;
        let y1 = (origin_y + font_px).ceil().min(bh) as u32;
        let mut fg_green = 0usize;
        let mut untinted_red = 0usize;
        let mut chroma = 0usize;
        let mut bright = 0usize;
        for y in y0..y1 {
            for x in x0..x1 {
                let i = ((y * tw + x) * 4) as usize;
                let (r, g, b) = (buf[i], buf[i + 1], buf[i + 2]);
                if r > 40 || g > 40 || b > 50 {
                    bright += 1;
                }
                if g > r.saturating_add(50) && g > b.saturating_add(30) && g > 100 {
                    fg_green += 1;
                }
                if r > 55 {
                    untinted_red += 1;
                    let max_c = r.max(g).max(b);
                    let min_c = r.min(g).min(b);
                    if max_c - min_c >= 30 {
                        chroma += 1;
                    }
                }
            }
        }
        (fg_green, untinted_red, chroma, bright)
    };

    for (label, buf) in [("AnalyticSlug", &px_analytic), ("CachedAtlas", &px_cached)] {
        let (a_fg, a_untinted, _, _) = span_stats(buf, 0.0, 1.0);
        assert!(
            a_fg >= 12 && a_untinted == 0,
            "{label} 'A': fg={a_fg} untinted={a_untinted}"
        );

        let (cjk_fg, cjk_untinted, _, _) = span_stats(buf, 5.0, 7.0);
        assert!(
            cjk_fg >= 20 && cjk_untinted == 0,
            "{label} '漢': fg={cjk_fg} untinted={cjk_untinted}"
        );

        for (name, c0, c1, min_chroma) in [
            ("🔥", 2.0, 4.0, 35),
            ("👨‍👩‍👧", 8.0, 10.0, 0),
            ("👍🏽", 11.0, 13.0, 35),
        ] {
            let (fg, untinted, chroma, _) = span_stats(buf, c0, c1);
            assert!(
                untinted >= 35 && chroma >= min_chroma && fg == 0,
                "{label} UiText {name}: expected >= 35 untinted px (chroma>={min_chroma}) and 0 fg-green px, got fg={fg} untinted={untinted} chroma={chroma}"
            );
        }

        // Interior of space separators stays clear background (non-overlapping cluster layout).
        for (name, c0, c1) in [
            ("sp1", 1.25, 1.75),
            ("sp2", 4.25, 4.75),
            ("sp3", 7.25, 7.75),
            ("sp4", 10.25, 10.75),
        ] {
            let (_, _, _, bright) = span_stats(buf, c0, c1);
            assert_eq!(
                bright, 0,
                "{label} space separator {name} must stay clear (got {bright} overlapping px)"
            );
        }
    }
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
fn gpu_dirty_row_subrange_upload_and_titlebar_origin_shift_zero_slot_bytes() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

    const COLS: u16 = 120;
    const ROWS: u16 = 40;
    let cell_size = (8.0f32, 16.0f32);
    let mut screen = Screen::new(COLS, ROWS);
    screen.default_bg = rgb(12, 16, 22);
    screen.default_fg = rgb(235, 240, 248);
    for r in 0..ROWS {
        for (c, ch) in format!("line-{r:02}: unified DerivedField sub-range sync")
            .chars()
            .enumerate()
        {
            screen.row_mut(r)[c].content = ch as u32;
            screen.row_mut(r)[c].fg = screen.default_fg;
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
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: with_title.then_some(&title),
            content: WindowContent::Terminal {
                screen: s,
                cell_size,
                cursor_visible: false,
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
    for c in 0..8 {
        screen.row_mut(17)[c].content = 'W' as u32;
        screen.row_mut(17)[c].fg = rgb(255, 80, 40);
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
fn gpu_gles_downlevel_zero_storage_buffers_matches_desktop_in_both_modes() {
    use term_cells::CLUSTER_BASE;

    // 1. Verify lowered GLES 3.1 WGSL has ZERO storage buffers and validates under Capabilities::empty().
    let gles_wgsl = glyph_field_derived::gles_source(GLYPH_FIELD_DERIVED_WGSL);
    let module = naga::front::wgsl::parse_str(&gles_wgsl)
        .unwrap_or_else(|e| panic!("gles parse: {}", e.emit_to_string(&gles_wgsl)));
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    )
    .validate(&module)
    .unwrap_or_else(|e| panic!("gles validate: {}", e.emit_to_string(&gles_wgsl)));
    for (_, var) in module.global_variables.iter() {
        assert!(
            !matches!(var.space, naga::AddressSpace::Storage { .. }),
            "GLES 3.1 shader must declare 0 storage buffers, found {:?}",
            var.name
        );
    }

    // 2. Render identical rich scene (terminal + wide CJK + emojis + ZWJ + box sprites + clip box
    //    + HUD text) on desktop 3-bind-group AND GLES 3.1 downlevel (AnalyticSlug + CachedAtlas).
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

    let mut screen = Screen::new(22, 3);
    screen.default_bg = rgb(12, 16, 24);
    let fg = rgb(220, 240, 255);
    screen.default_fg = fg;
    screen.cursor.visible = false;
    for (col, ch) in "GLES3.1".chars().enumerate() {
        screen.row_mut(0)[col] = Cell {
            content: ch as u32,
            fg,
            ..Cell::BLANK
        };
    }
    screen.row_mut(0)[8] = Cell {
        content: '漢' as u32,
        fg,
        width: 2,
        ..Cell::BLANK
    };
    screen.row_mut(0)[9] = Cell {
        content: 0,
        fg,
        width: 0,
        ..Cell::BLANK
    };
    screen.row_mut(0)[11] = Cell {
        content: '🔥' as u32,
        fg,
        width: 2,
        ..Cell::BLANK
    };
    screen.row_mut(0)[12] = Cell {
        content: 0,
        fg,
        width: 0,
        ..Cell::BLANK
    };
    screen.clusters.push("👨\u{200D}👩\u{200D}👧".to_owned());
    screen.row_mut(0)[14] = Cell {
        content: CLUSTER_BASE,
        fg,
        width: 2,
        ..Cell::BLANK
    };
    screen.row_mut(0)[15] = Cell {
        content: 0,
        fg,
        width: 0,
        ..Cell::BLANK
    };
    screen.row_mut(0)[17] = Cell {
        content: '⚡' as u32,
        fg,
        width: 2,
        ..Cell::BLANK
    };
    screen.row_mut(0)[18] = Cell {
        content: 0,
        fg,
        width: 0,
        ..Cell::BLANK
    };
    screen.row_mut(1)[0] = Cell {
        content: '┌' as u32,
        fg,
        ..Cell::BLANK
    };
    screen.row_mut(1)[1] = Cell {
        content: '─' as u32,
        fg,
        ..Cell::BLANK
    };
    screen.row_mut(1)[2] = Cell {
        content: '┐' as u32,
        fg,
        ..Cell::BLANK
    };
    screen.touch_row(0);
    screen.touch_row(1);

    let cell_size = (14.0f32, 26.0f32);
    let bw = f32::from(screen.cols) * cell_size.0;
    let bh = f32::from(screen.rows) * cell_size.1;
    let (tw, th) = (bw as u32 + 20, bh as u32 + 48);
    let slab = Transform3D::from_translation(Vec3::new(10.0, -10.0, 0.0));
    let bounds = Bounds3D::flat(bw, bh);
    let clip = ClipBox::from_slab(slab, bounds);

    let mut hud = UiDrawList::new(tw as f32, th as f32);
    hud.texts.push(UiText {
        pos: [10.0, bh + 16.0],
        text: "HUD 🚀 OK".to_owned(),
        color: [0.3, 1.0, 0.5, 1.0],
        font_px: 20.0,
        max_width: None,
        z: 0.2,
    });
    let cam = StageCamera {
        target: Vec3::new(tw as f32 * 0.5, -(th as f32) * 0.5, 0.0),
        ..StageCamera::default()
    };

    let render_cfg = |comp: &mut StageCompositor, gles: bool, mode: GlyphRenderMode| {
        comp.set_gles_downlevel(gles);
        assert_eq!(comp.is_gles_downlevel(), gles);
        let win = WindowDraw {
            id: WindowId(303),
            transform: slab,
            bounds,
            clip: Some(clip),
            focused: false,
            urgent: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Terminal {
                screen: &screen,
                cell_size,
                cursor_visible: false,
                selection: None,
            },
            overlays: &[],
            glyph_mode: Some(mode),
        };
        let hud_layer = HudLayerDraw {
            layer_id: LayerSurfaceId(303),
            rect: Rect2D::new(0.0, 0.0, tw as f32, th as f32),
            draw_list: &hud,
        };
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: cam,
            clear_color: [0.03, 0.04, 0.06, 1.0],
            windows: &[win],
            hud_layers: &[hud_layer],
            drag_hint: None,
            glyph_mode: Some(mode),
        };
        comp.render_to_rgba(&gpu, tw, th, &frame)
    };

    let desk_analytic = render_cfg(&mut comp, false, GlyphRenderMode::AnalyticSlug);
    let gles_analytic = render_cfg(&mut comp, true, GlyphRenderMode::AnalyticSlug);
    let max_diff_analytic = desk_analytic
        .iter()
        .zip(gles_analytic.iter())
        .map(|(&a, &b)| a.abs_diff(b))
        .max()
        .unwrap_or(0);
    assert!(
        max_diff_analytic <= 2,
        "GLES 3.1 AnalyticSlug must match desktop tightly (max_diff={max_diff_analytic})"
    );

    // GLES 3.1 CachedAtlas: bake pass + MODE_BITMAP emoji overflow via GLES dynamic uniforms.
    let gles_cached_1 = render_cfg(&mut comp, true, GlyphRenderMode::CachedAtlas);
    assert!(comp.glyph_cache_allocated());
    assert!(comp.stats().glyph_cache_bakes > 5);
    let gles_cached_2 = render_cfg(&mut comp, true, GlyphRenderMode::CachedAtlas);
    assert_eq!(comp.stats().glyph_cache_bakes, 0);
    assert_eq!(gles_cached_1, gles_cached_2);
    let desk_cached = render_cfg(&mut comp, false, GlyphRenderMode::CachedAtlas);
    let max_diff_cached = desk_cached
        .iter()
        .zip(gles_cached_2.iter())
        .map(|(&a, &b)| a.abs_diff(b))
        .max()
        .unwrap_or(0);
    assert!(
        max_diff_cached <= 2,
        "GLES 3.1 CachedAtlas + emoji overflow must match desktop tightly (max_diff={max_diff_cached})"
    );

    // GLES 3.1 Overdraw debug mode renders cleanly without validation errors.
    comp.set_debug_overlay(DebugOverlayFlags {
        overdraw: true,
        ..DebugOverlayFlags::default()
    });
    let gles_overdraw = render_cfg(&mut comp, true, GlyphRenderMode::AnalyticSlug);
    assert!(gles_overdraw.iter().any(|&v| v > 10));
    comp.set_debug_overlay(DebugOverlayFlags::default());
    comp.set_gles_downlevel(false);
}

#[test]
fn gpu_shared_atlas_constructor_shares_single_atlas_and_stays_under_10_mib() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let pipelines = Arc::new(Mutex::new(DerivedPipelines::new(&gpu.device)));
    let stage_font = load_stage_font(None).expect("bundled stage font loads");
    let (atlas, family, emoji) = stage_font.into_parts();
    let shared_atlas = {
        let p = pipelines.lock().expect("lock pipelines");
        Arc::new(Mutex::new(SharedGlyphAtlas::new(
            &gpu.device,
            &gpu.queue,
            p.layouts(),
            atlas,
            emoji,
        )))
    };

    let mut comp_a = StageCompositor::with_shared_atlas(
        &gpu,
        OFFSCREEN_FORMAT,
        Arc::clone(&pipelines),
        Arc::clone(&shared_atlas),
        family,
    );
    let comp_b = StageCompositor::with_shared_atlas(
        &gpu,
        OFFSCREEN_FORMAT,
        Arc::clone(&pipelines),
        Arc::clone(&shared_atlas),
        family,
    );
    // An atlas that came from outside is its owner's to rebuild when it fills, from the start.
    assert!(comp_a.atlas_handed_out.load(Ordering::Relaxed));
    assert!(comp_b.atlas_handed_out.load(Ordering::Relaxed));
    assert!(Arc::ptr_eq(comp_a.shared_atlas(), comp_b.shared_atlas()));
    assert!(Arc::ptr_eq(
        comp_a.shared_pipelines(),
        comp_b.shared_pipelines()
    ));
    assert!(!comp_a.glyph_cache_allocated());
    assert!(!comp_b.glyph_cache_allocated());

    let mut hud = UiDrawList::new(320.0, 64.0);
    hud.texts.push(UiText {
        pos: [8.0, 12.0],
        text: "Shared 🔥😀❤️⚡⌚🚀👍🏽 漢字".to_owned(),
        color: [1.0; 4],
        font_px: 24.0,
        max_width: None,
        z: 0.1,
    });
    let frame = ComposeFrame {
        output_id: OutputId(1),
        camera: ortho_camera(),
        clear_color: [0.02, 0.02, 0.03, 1.0],
        windows: &[],
        hud_layers: &[HudLayerDraw {
            layer_id: LayerSurfaceId(304),
            rect: Rect2D::new(0.0, 0.0, 320.0, 64.0),
            draw_list: &hud,
        }],
        drag_hint: None,
        glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
    };
    let _ = comp_a.render_to_rgba(&gpu, 320, 64, &frame);
    assert!(!comp_a.glyph_cache_allocated());
    let vram = shared_atlas.lock().expect("lock atlas").gpu_bytes();
    assert!(
        vram > 0 && vram < 10 * 1024 * 1024,
        "SharedGlyphAtlas with emojis must stay compact (< 10 MiB), got {vram} B"
    );
    eprintln!("measured SharedGlyphAtlas::gpu_bytes() with emojis = {vram} B");
}

#[test]
fn gpu_live_font_weight_applies_to_active_non_default_variable_family_and_keeps_emojis() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    assert!(
        comp.set_font_family("monaspace-argon"),
        "bundled monaspace-argon must be swappable"
    );

    let mut screen = Screen::new(20, 2);
    screen.default_bg = rgb(10, 14, 22);
    screen.default_fg = rgb(235, 240, 248);
    for (c, ch) in "HHH MMM NNN".chars().enumerate() {
        screen.row_mut(0)[c].content = ch as u32;
        screen.row_mut(0)[c].fg = screen.default_fg;
    }
    screen.row_mut(0)[13] = Cell {
        content: '🔥' as u32,
        fg: rgb(30, 255, 110),
        width: 2,
        ..Cell::BLANK
    };
    screen.row_mut(0)[14] = Cell {
        content: 0,
        fg: rgb(30, 255, 110),
        width: 0,
        ..Cell::BLANK
    };
    screen.touch_row(0);
    screen.cursor.visible = false;

    let cell_size = (12.0f32, 24.0f32);
    let bw = f32::from(screen.cols) * cell_size.0;
    let bh = f32::from(screen.rows) * cell_size.1;
    let (tw, th) = (bw as u32, bh as u32);
    let cam = StageCamera {
        target: Vec3::new(bw * 0.5, -bh * 0.5, 0.0),
        ..StageCamera::default()
    };
    let render = |comp: &mut StageCompositor| {
        let win = WindowDraw {
            id: WindowId(305),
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

    comp.set_text_render_config(
        &gpu,
        TextRenderConfig {
            gamma: 1.0,
            softness: 1.0,
            font_weight: 300.0,
        },
    );
    let px_light = render(&mut comp);
    comp.set_text_render_config(
        &gpu,
        TextRenderConfig {
            gamma: 1.0,
            softness: 1.0,
            font_weight: 700.0,
        },
    );
    let px_heavy = render(&mut comp);

    // Active family stayed monaspace-argon after weight reload.
    {
        let shared = comp.shared_atlas().lock().expect("lock atlas");
        assert_eq!(
            shared.font_atlas().family_id("monaspace-argon"),
            comp.active_family()
        );
    }

    // Strokes in cols 0..11 measurably thickened from wght 300 -> 700.
    let col_energy = |buf: &[u8]| -> u64 {
        let mut sum = 0u64;
        for y in 0..24u32 {
            for x in 0..(11 * 12) {
                let i = ((y * tw + x) * 4) as usize;
                sum += u64::from(buf[i]) + u64::from(buf[i + 1]) + u64::from(buf[i + 2]);
            }
        }
        sum
    };
    assert!(
        col_energy(&px_heavy) > col_energy(&px_light) + 40_000,
        "monaspace-argon wght 300 -> 700 must visibly thicken strokes ({} vs {})",
        col_energy(&px_heavy),
        col_energy(&px_light)
    );

    // 🔥 emoji in cols 13..15 kept rendering in warm untinted colour after weight reload.
    let mut fire_warm = 0usize;
    for y in 0..24u32 {
        for x in (13 * 12)..(15 * 12) {
            let i = ((y * tw + x) * 4) as usize;
            if px_heavy[i] > px_heavy[i + 2].saturating_add(50) && px_heavy[i] > 100 {
                fire_warm += 1;
            }
        }
    }
    assert!(
        fire_warm >= 25,
        "🔥 emoji must survive active-family weight reload (got {fire_warm} warm px)"
    );
}

#[test]
fn gpu_cells_shader_reload_commits_tinted_unified_shader_and_resets_cleanly() {
    const SURFACE: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8UnormSrgb;
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, SURFACE);

    let mut hud = UiDrawList::new(W as f32, H as f32);
    hud.texts.push(UiText {
        pos: [16.0, 24.0],
        text: "HOT RELOAD CELLS".to_owned(),
        color: [1.0, 0.2, 0.1, 1.0],
        font_px: 32.0,
        max_width: None,
        z: 0.1,
    });
    let hud_layers = [HudLayerDraw {
        layer_id: LayerSurfaceId(306),
        rect: Rect2D::new(0.0, 0.0, W as f32, H as f32),
        draw_list: &hud,
    }];
    let frame = ComposeFrame {
        output_id: OutputId(1),
        camera: ortho_camera(),
        clear_color: CLEAR,
        windows: &[],
        hud_layers: &hud_layers,
        drag_hint: None,
        glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
    };

    let base_rgba = render_format(&mut comp, &gpu, OFFSCREEN_FORMAT, &frame);
    let base_bgra = render_format(&mut comp, &gpu, SURFACE, &frame);
    assert!(comp.cells_override.is_none());

    // Tint the unified `glyph_field_derived.wgsl` foreground output channels (red -> blue).
    let tinted = GLYPH_FIELD_DERIVED_WGSL.replace(
        "let fg_rgb = srgb_to_output(in.color_alpha.rgb) * fg_alpha;",
        "let fg_rgb = srgb_to_output(in.color_alpha.bgr) * fg_alpha;",
    );
    assert_ne!(tinted, GLYPH_FIELD_DERIVED_WGSL, "tint edit must land");
    let report = comp
        .reload_shader(&gpu.device, StageShaderKind::Cells, &tinted)
        .expect("tinted unified cells shader reloads");
    assert_eq!(report.shader, StageShaderKind::Cells);
    assert_eq!(report.formats_rebuilt, 2);
    assert!(comp.cells_override.is_some());

    let tinted_rgba = render_format(&mut comp, &gpu, OFFSCREEN_FORMAT, &frame);
    let tinted_bgra = render_format(&mut comp, &gpu, SURFACE, &frame);
    assert!(differing_pixels(&tinted_rgba, &base_rgba) > 400);
    assert!(differing_pixels(&tinted_bgra, &base_bgra) > 400);

    // Toggling GLES 3.1 downlevel mode while a `Cells` override is active must lazily re-lower
    // the override module instead of building a GLES pipeline against the desktop module.
    comp.set_gles_downlevel(true);
    let tinted_gles_rgba = render_format(&mut comp, &gpu, OFFSCREEN_FORMAT, &frame);
    let max_diff = tinted_gles_rgba
        .iter()
        .zip(tinted_rgba.iter())
        .map(|(a, b)| a.abs_diff(*b))
        .max()
        .unwrap_or(0);
    assert!(
        max_diff <= 1,
        "GLES downlevel tinted cells diverged from desktop by {max_diff} (expected <= 1 LSB)"
    );
    comp.set_gles_downlevel(false);
    assert_eq!(
        render_format(&mut comp, &gpu, OFFSCREEN_FORMAT, &frame),
        tinted_rgba
    );

    // Reset returns to sharing `shared_pipelines` and restores byte-identical output.
    let reset = comp
        .reset_shader(&gpu.device, StageShaderKind::Cells)
        .expect("reset cells shader");
    assert_eq!(reset.formats_rebuilt, 2);
    assert!(comp.cells_override.is_none());
    assert_eq!(
        render_format(&mut comp, &gpu, OFFSCREEN_FORMAT, &frame),
        base_rgba
    );
    assert_eq!(render_format(&mut comp, &gpu, SURFACE, &frame), base_bgra);
}

#[test]
fn gpu_with_font_none_renders_shapes_cleanly_without_panicking() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::with_font(&gpu, OFFSCREEN_FORMAT, None);
    assert!(!comp.has_font());
    assert!(comp.font().is_none());
    assert!(comp.active_family().is_none());
    assert!(!comp.set_font_family("monaspace-neon"));
    assert!(comp.shared_atlas().lock().expect("lock").gpu_bytes() < 256 * 1024);

    let screen = terminal_screen();
    let hud = hud_list();
    let sc = scene();
    let win = WindowDraw {
        id: WindowId(307),
        transform: sc.term,
        bounds: TERM_BOUNDS,
        clip: Some(ClipBox::from_slab(sc.term, TERM_BOUNDS)),
        focused: true,
        urgent: false,
        kill_arm_progress: 0.0,
        opacity: 1.0,
        title_bar: None,
        content: WindowContent::Terminal {
            screen: &screen,
            cell_size: CELL,
            cursor_visible: true,
            selection: None,
        },
        overlays: &[],
        glyph_mode: None,
    };
    let hud_layer = HudLayerDraw {
        layer_id: LayerSurfaceId(307),
        rect: Rect2D::new(0.0, 0.0, W as f32, H as f32),
        draw_list: &hud,
    };
    let frame = ComposeFrame {
        output_id: OutputId(1),
        camera: ortho_camera(),
        clear_color: CLEAR,
        windows: &[win],
        hud_layers: &[hud_layer],
        drag_hint: None,
        glyph_mode: None,
    };
    let px = comp.render_to_rgba(&gpu, W, H, &frame);
    let bar = pixel(&px, W - 20, H - 6);
    assert!(
        bar[0] > 220 && bar[1] < 40 && bar[2] > 220,
        "fontless compositor must still render HUD shapes: {bar:?}"
    );
    assert_eq!(comp.stats().cell_instances, 0);
    assert_eq!(comp.stats().terminal_instances, 0);
}

#[test]
fn gpu_cached_atlas_terminal_overflow_is_compacted_to_exact_sparse_slots() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

    const COLS: u16 = 120;
    const ROWS: u16 = 50;
    const TOTAL_SLOTS: u32 = (COLS as u32) * (ROWS as u32);
    let cell_size = (8.0f32, 16.0f32);
    let mut screen = Screen::new(COLS, ROWS);
    screen.default_bg = rgb(10, 14, 20);
    screen.default_fg = rgb(225, 235, 245);
    screen.cursor.visible = false;
    for r in 0..ROWS {
        for (c, ch) in format!("row-{r:02}: cached monochrome terminal text")
            .chars()
            .enumerate()
        {
            screen.row_mut(r)[c] = Cell {
                content: ch as u32,
                fg: screen.default_fg,
                ..Cell::BLANK
            };
        }
        screen.touch_row(r);
    }

    // Place exactly TWO colour emojis (`MODE_BITMAP` overflow slots) across the 6,000-cell grid.
    let place_emoji = |s: &mut Screen, row: u16, col: usize, ch: char| {
        s.row_mut(row)[col] = Cell {
            content: ch as u32,
            fg: s.default_fg,
            width: 2,
            ..Cell::BLANK
        };
        s.row_mut(row)[col + 1] = Cell {
            content: 0,
            fg: s.default_fg,
            width: 0,
            ..Cell::BLANK
        };
        s.touch_row(row);
    };
    place_emoji(&mut screen, 1, 4, '🔥');
    place_emoji(&mut screen, 42, 80, '⚡');

    let bw = f32::from(COLS) * cell_size.0;
    let bh = f32::from(ROWS) * cell_size.1;
    let (tw, th) = (bw as u32, bh as u32);
    let cam = StageCamera {
        target: Vec3::new(bw * 0.5, -bh * 0.5, 0.0),
        ..StageCamera::default()
    };
    let win_id = WindowId(401);

    let render = |comp: &mut StageCompositor, s: &Screen, mode: GlyphRenderMode| {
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
                cursor_visible: false,
                selection: None,
            },
            overlays: &[],
            glyph_mode: Some(mode),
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

    // 1. CachedAtlas compacts `TerminalOverflow` from 6,000 grid slots down to exact 2 slots!
    let px_cached = render(&mut comp, &screen, GlyphRenderMode::CachedAtlas);
    let tc = comp.terminals.get(&win_id).expect("terminal cache");
    assert_eq!(
        tc.grid_slots, 2,
        "only 2 overflow slots must be drawn, not {TOTAL_SLOTS}"
    );
    assert_eq!(tc.field_non_blank, 2);
    let mut ranges = Vec::new();
    tc.draw_ranges(&mut ranges);
    assert_eq!(ranges, vec![(0, 0..2)]);
    assert_eq!(
        comp.last_terminal_sync_stats().slot_bytes_uploaded,
        40,
        "2 compact DerivedSlots = 40 B, not 120,000 B"
    );
    let dump = comp.inspect_last_plan().expect("scene dump");
    let overflow_slot = dump
        .draws
        .iter()
        .find(|d| d.kind == "terminal_overflow")
        .expect("terminal_overflow command present");
    assert_eq!(overflow_slot.instance_count, 2);

    // Verify both sparse emojis rendered in warm colour at their exact (row, col) coordinates.
    let count_warm = |px: &[u8], row: u32, col: u32| {
        let mut n = 0usize;
        for y in (row * 16)..((row + 1) * 16) {
            for x in (col * 8)..((col + 2) * 8) {
                let i = ((y * tw + x) * 4) as usize;
                if px[i] > px[i + 2].saturating_add(40) && px[i] > 90 {
                    n += 1;
                }
            }
        }
        n
    };
    assert!(
        count_warm(&px_cached, 1, 4) >= 15,
        "🔥 emoji at (row 1, col 4) must render via compacted overflow"
    );
    assert!(
        count_warm(&px_cached, 42, 80) >= 15,
        "⚡ emoji at (row 42, col 80) must render via compacted overflow"
    );

    // 2. Editing a pure-ASCII row rebuilds 1 row and uploads ZERO overflow slot bytes.
    screen.row_mut(25)[0].content = 'Z' as u32;
    screen.touch_row(25);
    let _px_ascii_edit = render(&mut comp, &screen, GlyphRenderMode::CachedAtlas);
    assert_eq!(comp.stats().terminal_rows_rebuilt, 1);
    assert_eq!(comp.terminals[&win_id].grid_slots, 2);
    assert_eq!(
        comp.last_terminal_sync_stats().slot_bytes_uploaded,
        0,
        "pure-ASCII edit must not re-upload unchanged compact overflow slots"
    );

    // 3. GLES 3.1 downlevel renders identically with the same 2 compact overflow slots.
    comp.set_gles_downlevel(true);
    let px_gles = render(&mut comp, &screen, GlyphRenderMode::CachedAtlas);
    assert_eq!(comp.terminals[&win_id].grid_slots, 2);
    assert_eq!(
        differing_pixels(&px_gles, &_px_ascii_edit),
        0,
        "GLES 3.1 compact TerminalOverflow must match desktop byte-for-byte"
    );
    comp.set_gles_downlevel(false);

    // 4. Clearing both emojis shrinks `grid_slots` to 0 and omits `terminal_overflow`.
    for &(r, c) in &[(1u16, 4usize), (42, 80)] {
        screen.row_mut(r)[c] = Cell::BLANK;
        screen.row_mut(r)[c + 1] = Cell::BLANK;
        screen.touch_row(r);
    }
    let _px_no_emoji = render(&mut comp, &screen, GlyphRenderMode::CachedAtlas);
    assert_eq!(comp.terminals[&win_id].grid_slots, 0);
    assert_eq!(comp.terminals[&win_id].field_non_blank, 0);
    let dump_clean = comp.inspect_last_plan().expect("dump");
    assert!(
        !dump_clean
            .draws
            .iter()
            .any(|d| d.kind == "terminal_overflow"),
        "zero overflow cells must omit Cmd::TerminalOverflow"
    );

    // 5. Mode switch CachedAtlas -> AnalyticSlug restores full 6,000-slot fixed grid,
    //    and switching back to CachedAtlas compacts cleanly to 2 slots again.
    place_emoji(&mut screen, 1, 4, '🔥');
    place_emoji(&mut screen, 42, 80, '⚡');
    let _px_analytic = render(&mut comp, &screen, GlyphRenderMode::AnalyticSlug);
    assert_eq!(comp.terminals[&win_id].grid_slots, TOTAL_SLOTS);
    let px_back = render(&mut comp, &screen, GlyphRenderMode::CachedAtlas);
    assert_eq!(comp.terminals[&win_id].grid_slots, 2);
    assert_eq!(comp.terminals[&win_id].field_non_blank, 2);
    assert_eq!(differing_pixels(&px_back, &_px_ascii_edit), 0);
}

#[test]
fn gpu_render_batch_multi_target_matches_individual_renders_desktop_and_gles() {
    let gpu = glyph_gpu::gpu::test_device::context();

    let make_target = |label: &str, w: u32, h: u32| {
        let color = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: OFFSCREEN_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let color_view = color.create_view(&Default::default());
        let depth_view = glyph_gpu::create_depth(&gpu.device, STAGE_DEPTH_FORMAT, w, h);
        (color, color_view, depth_view, w, h)
    };

    // Pass 0: HUD bar (CachedAtlas text + rect)
    let mut hud0 = UiDrawList::new(320.0, 48.0);
    hud0.rects.push(glyph_ui::UiRect {
        rect: [4.0, 4.0, 312.0, 40.0],
        fill: [0.12, 0.18, 0.28, 1.0],
        border: [0.4, 0.7, 1.0, 1.0],
        border_width: 2.0,
        radius: 6.0,
        corners: 0,
        z: 0.0,
    });
    hud0.texts.push(UiText {
        pos: [16.0, 14.0],
        text: "HUD BATCH 60FPS 🔥".to_owned(),
        color: [0.95, 0.96, 1.0, 1.0],
        font_px: 18.0,
        max_width: None,
        z: 0.2,
    });

    // Pass 1: Dock bar (different dimensions & CachedAtlas text)
    let mut dock1 = UiDrawList::new(320.0, 64.0);
    dock1.rects.push(glyph_ui::UiRect {
        rect: [8.0, 8.0, 120.0, 48.0],
        fill: [0.15, 0.45, 0.22, 1.0],
        border: [0.8, 0.95, 0.85, 1.0],
        border_width: 2.0,
        radius: 8.0,
        corners: 0,
        z: 0.0,
    });
    dock1.texts.push(UiText {
        pos: [22.0, 22.0],
        text: "SEND NOW".to_owned(),
        color: [1.0, 1.0, 1.0, 1.0],
        font_px: 20.0,
        max_width: None,
        z: 0.2,
    });

    // Pass 2: Scroll tile (AnalyticSlug text over white e-ink background)
    let mut tile2 = UiDrawList::new(256.0, 96.0);
    tile2.texts.push(UiText {
        pos: [10.0, 12.0],
        text: "Chat tile message ⚡".to_owned(),
        color: [0.05, 0.05, 0.08, 1.0],
        font_px: 20.0,
        max_width: None,
        z: 0.1,
    });

    // Pass 3: Live terminal with ASCII + emoji in CachedAtlas
    let cell_size = (10.0f32, 18.0f32);
    let mut screen = Screen::new(24, 6);
    screen.default_bg = rgb(14, 18, 26);
    screen.default_fg = rgb(230, 240, 250);
    screen.cursor.visible = false;
    for (c, ch) in "termd live batch".chars().enumerate() {
        screen.row_mut(0)[c] = Cell {
            content: ch as u32,
            fg: screen.default_fg,
            ..Cell::BLANK
        };
    }
    screen.row_mut(2)[2] = Cell {
        content: '🚀' as u32,
        fg: screen.default_fg,
        width: 2,
        ..Cell::BLANK
    };
    screen.row_mut(2)[3] = Cell {
        content: 0,
        fg: screen.default_fg,
        width: 0,
        ..Cell::BLANK
    };
    screen.touch_row(0);
    screen.touch_row(2);

    // Pass 4: Overlay composited over Pass 0 (`preserve_background = true`)
    let mut overlay4 = UiDrawList::new(320.0, 48.0);
    overlay4.rects.push(glyph_ui::UiRect {
        rect: [260.0, 8.0, 48.0, 32.0],
        fill: [0.9, 0.2, 0.2, 1.0],
        border: [1.0, 1.0, 1.0, 1.0],
        border_width: 1.0,
        radius: 4.0,
        corners: 0,
        z: 0.5,
    });

    for gles_downlevel in [false, true] {
        let mut comp_ref = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
        let mut comp_batch = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
        comp_ref.set_gles_downlevel(gles_downlevel);
        comp_batch.set_gles_downlevel(gles_downlevel);

        let ref_t0 = make_target("ref_hud", 320, 48);
        let ref_t1 = make_target("ref_dock", 320, 64);
        let ref_t2 = make_target("ref_tile", 256, 96);
        let ref_t3 = make_target("ref_term", 240, 108);

        let bat_t0 = make_target("bat_hud", 320, 48);
        let bat_t1 = make_target("bat_dock", 320, 64);
        let bat_t2 = make_target("bat_tile", 256, 96);
        let bat_t3 = make_target("bat_term", 240, 108);

        let hud0_layer = [HudLayerDraw {
            layer_id: LayerSurfaceId(410),
            rect: Rect2D::new(0.0, 0.0, 320.0, 48.0),
            draw_list: &hud0,
        }];
        let dock1_layer = [HudLayerDraw {
            layer_id: LayerSurfaceId(411),
            rect: Rect2D::new(0.0, 0.0, 320.0, 64.0),
            draw_list: &dock1,
        }];
        let tile2_layer = [HudLayerDraw {
            layer_id: LayerSurfaceId(412),
            rect: Rect2D::new(0.0, 0.0, 256.0, 96.0),
            draw_list: &tile2,
        }];
        let overlay4_layer = [HudLayerDraw {
            layer_id: LayerSurfaceId(414),
            rect: Rect2D::new(0.0, 0.0, 320.0, 48.0),
            draw_list: &overlay4,
        }];
        let term_win = [WindowDraw {
            id: WindowId(413),
            transform: Transform3D::from_translation(Vec3::ZERO),
            bounds: Bounds3D::flat(240.0, 108.0),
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
                selection: None,
            },
            overlays: &[],
            glyph_mode: Some(GlyphRenderMode::CachedAtlas),
        }];

        let f0 = ComposeFrame {
            output_id: OutputId(1),
            camera: StageCamera {
                target: Vec3::new(160.0, -24.0, 0.0),
                ..StageCamera::default()
            },
            clear_color: [0.05, 0.06, 0.08, 1.0],
            windows: &[],
            hud_layers: &hud0_layer,
            drag_hint: None,
            glyph_mode: Some(GlyphRenderMode::CachedAtlas),
        };
        let f1 = ComposeFrame {
            output_id: OutputId(2),
            camera: StageCamera {
                target: Vec3::new(160.0, -32.0, 0.0),
                ..StageCamera::default()
            },
            clear_color: [0.95, 0.95, 0.95, 1.0],
            windows: &[],
            hud_layers: &dock1_layer,
            drag_hint: None,
            glyph_mode: Some(GlyphRenderMode::CachedAtlas),
        };
        let f2 = ComposeFrame {
            output_id: OutputId(3),
            camera: StageCamera {
                target: Vec3::new(128.0, -48.0, 0.0),
                ..StageCamera::default()
            },
            clear_color: [1.0, 1.0, 1.0, 1.0],
            windows: &[],
            hud_layers: &tile2_layer,
            drag_hint: None,
            glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
        };
        let f3 = ComposeFrame {
            output_id: OutputId(4),
            camera: StageCamera {
                target: Vec3::new(120.0, -54.0, 0.0),
                ..StageCamera::default()
            },
            clear_color: [0.02, 0.02, 0.03, 1.0],
            windows: &term_win,
            hud_layers: &[],
            drag_hint: None,
            glyph_mode: Some(GlyphRenderMode::CachedAtlas),
        };
        let f4 = ComposeFrame {
            output_id: OutputId(5),
            camera: StageCamera {
                target: Vec3::new(160.0, -24.0, 0.0),
                ..StageCamera::default()
            },
            clear_color: [0.0, 0.0, 0.0, 1.0],
            windows: &[],
            hud_layers: &overlay4_layer,
            drag_hint: None,
            glyph_mode: Some(GlyphRenderMode::CachedAtlas),
        };

        fn target_of(
            t: &(
                wgpu::Texture,
                wgpu::TextureView,
                wgpu::TextureView,
                u32,
                u32,
            ),
        ) -> StageTarget<'_> {
            StageTarget {
                color_view: &t.1,
                depth_view: &t.2,
                color_format: OFFSCREEN_FORMAT,
                width: t.3,
                height: t.4,
                scale_factor: 1.0,
            }
        }

        // Reference: individual serial renders with wait between them.
        comp_ref.render(&gpu, target_of(&ref_t0), &f0);
        comp_ref.render(&gpu, target_of(&ref_t1), &f1);
        comp_ref.render(&gpu, target_of(&ref_t2), &f2);
        comp_ref.render(&gpu, target_of(&ref_t3), &f3);
        comp_ref.render_over_background(&gpu, target_of(&ref_t0), &f4);

        // Batched: all 5 passes in ONE `render_batch` call, ZERO `device.poll()` in between.
        let passes = [
            StageBatchPass::new(target_of(&bat_t0), f0),
            StageBatchPass::new(target_of(&bat_t1), f1),
            StageBatchPass::new(target_of(&bat_t2), f2),
            StageBatchPass::new(target_of(&bat_t3), f3),
            StageBatchPass::over_background(target_of(&bat_t0), f4),
        ];
        comp_batch.render_batch(&gpu, &passes);
        assert!(
            comp_batch.frame_slots.len() >= 10,
            "double-buffered ring must hold >= 2x batch passes (got {})",
            comp_batch.frame_slots.len()
        );
        assert!(comp_batch.stats().draws >= 5);
        assert!(comp_batch.stats().glyph_cache_bakes > 0);
        // Back-to-back second batch rotates into the second half of the ring cleanly.
        comp_batch.render_batch(&gpu, &passes);
        assert_eq!(comp_batch.stats().glyph_cache_bakes, 0);

        for (name, ref_t, bat_t) in [
            ("hud+overlay", &ref_t0.0, &bat_t0.0),
            ("dock", &ref_t1.0, &bat_t1.0),
            ("tile", &ref_t2.0, &bat_t2.0),
            ("term", &ref_t3.0, &bat_t3.0),
        ] {
            let ref_px = read_pixels(&gpu, ref_t).expect("read ref");
            let bat_px = read_pixels(&gpu, bat_t).expect("read bat");
            assert_eq!(
                differing_pixels(&ref_px, &bat_px),
                0,
                "render_batch target '{name}' (gles_downlevel={gles_downlevel}) must match individual renders byte-for-byte"
            );
        }
    }
}

#[test]
fn gpu_render_batch_splits_duplicate_terminal_window_id_without_corruption() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

    let cell_size = (10.0f32, 18.0f32);
    let mut screen_red = Screen::new(16, 2);
    screen_red.default_bg = rgb(10, 10, 14);
    screen_red.cursor.visible = false;
    for (c, ch) in "RED TERMINAL".chars().enumerate() {
        screen_red.row_mut(0)[c] = Cell {
            content: ch as u32,
            fg: rgb(255, 40, 40),
            ..Cell::BLANK
        };
    }
    screen_red.touch_row(0);

    let mut screen_blue = Screen::new(16, 2);
    screen_blue.default_bg = rgb(10, 10, 14);
    screen_blue.cursor.visible = false;
    for (c, ch) in "BLUE TERMINAL".chars().enumerate() {
        screen_blue.row_mut(0)[c] = Cell {
            content: ch as u32,
            fg: rgb(40, 120, 255),
            ..Cell::BLANK
        };
    }
    // Bump `screen_blue` to a distinct generation from `screen_red` so `TermCache` detects the update.
    screen_blue.touch_row(0);
    screen_blue.touch_row(0);

    let make_tex = |label: &str| {
        let color = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: 160,
                height: 36,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: OFFSCREEN_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let color_view = color.create_view(&Default::default());
        let depth_view = glyph_gpu::create_depth(&gpu.device, STAGE_DEPTH_FORMAT, 160, 36);
        (color, color_view, depth_view)
    };
    let ta = make_tex("dup_term_a");
    let tb = make_tex("dup_term_b");

    let shared_id = WindowId(420);
    let win_a = [WindowDraw {
        id: shared_id,
        transform: Transform3D::from_translation(Vec3::ZERO),
        bounds: Bounds3D::flat(160.0, 36.0),
        clip: None,
        focused: false,
        urgent: false,
        kill_arm_progress: 0.0,
        opacity: 1.0,
        title_bar: None,
        content: WindowContent::Terminal {
            screen: &screen_red,
            cell_size,
            cursor_visible: false,
            selection: None,
        },
        overlays: &[],
        glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
    }];
    let win_b = [WindowDraw {
        id: shared_id,
        transform: Transform3D::from_translation(Vec3::ZERO),
        bounds: Bounds3D::flat(160.0, 36.0),
        clip: None,
        focused: false,
        urgent: false,
        kill_arm_progress: 0.0,
        opacity: 1.0,
        title_bar: None,
        content: WindowContent::Terminal {
            screen: &screen_blue,
            cell_size,
            cursor_visible: false,
            selection: None,
        },
        overlays: &[],
        glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
    }];
    let cam = StageCamera {
        target: Vec3::new(80.0, -18.0, 0.0),
        ..StageCamera::default()
    };
    let passes = [
        StageBatchPass::new(
            StageTarget {
                color_view: &ta.1,
                depth_view: &ta.2,
                color_format: OFFSCREEN_FORMAT,
                width: 160,
                height: 36,
                scale_factor: 1.0,
            },
            ComposeFrame {
                output_id: OutputId(1),
                camera: cam,
                clear_color: [0.0, 0.0, 0.0, 1.0],
                windows: &win_a,
                hud_layers: &[],
                drag_hint: None,
                glyph_mode: None,
            },
        ),
        StageBatchPass::new(
            StageTarget {
                color_view: &tb.1,
                depth_view: &tb.2,
                color_format: OFFSCREEN_FORMAT,
                width: 160,
                height: 36,
                scale_factor: 1.0,
            },
            ComposeFrame {
                output_id: OutputId(2),
                camera: cam,
                clear_color: [0.0, 0.0, 0.0, 1.0],
                windows: &win_b,
                hud_layers: &[],
                drag_hint: None,
                glyph_mode: None,
            },
        ),
    ];

    comp.render_batch(&gpu, &passes);
    let px_a = read_pixels(&gpu, &ta.0).expect("read a");
    let px_b = read_pixels(&gpu, &tb.0).expect("read b");

    let red_in_a = px_a
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[0] > 180 && p[2] < 80)
        .count();
    let blue_in_a = px_a
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[2] > 180 && p[0] < 80)
        .count();
    let red_in_b = px_b
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[0] > 180 && p[2] < 80)
        .count();
    let blue_in_b = px_b
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[2] > 180 && p[0] < 80)
        .count();
    assert!(
        red_in_a > 50 && blue_in_a == 0,
        "pass A must stay red: red={red_in_a} blue={blue_in_a}"
    );
    assert!(
        blue_in_b > 50 && red_in_b == 0,
        "pass B must stay blue: red={red_in_b} blue={blue_in_b}"
    );
}

/// A screen of letters under stacks of combining marks, every stack new, fills the shared glyph
/// atlas; so does a program that prints them for long enough. Text already resolved keeps
/// drawing, new stacks come out as their letters, no texture the device would refuse is asked
/// for, and the atlas gets its room back when the compositor rebuilds it: at once the first
/// time, then not before `ATLAS_REBUILD_MIN_INTERVAL` has passed. A terminal drawn before
/// a rebuild draws the same after it.
#[test]
fn gpu_a_full_glyph_atlas_keeps_drawing_and_is_rebuilt_from_what_is_on_screen() {
    use term_cells::CLUSTER_BASE;

    const HW: u32 = 320;
    const HH: u32 = 80;
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    // A budget this test can fill in a few frames: 16 rows of curves.
    comp.shared_atlas().lock().unwrap().set_max_rows(16);

    // Lit pixels of one line of HUD text.
    let render = |comp: &mut StageCompositor, text: &str, font_px: f32, now: Instant| -> usize {
        let mut list = UiDrawList::new(HW as f32, HH as f32);
        list.texts.push(UiText {
            pos: [8.0, 8.0],
            text: text.to_owned(),
            color: [1.0, 1.0, 1.0, 1.0],
            font_px,
            max_width: None,
            z: 0.1,
        });
        let layers = [HudLayerDraw {
            layer_id: LayerSurfaceId(440),
            rect: Rect2D::new(0.0, 0.0, HW as f32, HH as f32),
            draw_list: &list,
        }];
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: StageCamera {
                target: Vec3::new(HW as f32 / 2.0, -(HH as f32) / 2.0, 0.0),
                ..StageCamera::default()
            },
            clear_color: [0.0, 0.0, 0.0, 1.0],
            windows: &[],
            hud_layers: &layers,
            drag_hint: None,
            glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
        };
        let rgba = comp.render_to_rgba_at(&gpu, HW, HH, &frame, now);
        rgba.as_chunks::<4>().0.iter().filter(|p| p[0] > 96).count()
    };
    // A terminal window, as the pixels it draws.
    let sc = scene();
    let screen = terminal_screen();
    let draw_terminal =
        |comp: &mut StageCompositor, id: u64, screen: &Screen, now: Instant| -> Vec<u8> {
            let windows = [WindowDraw {
                id: WindowId(id),
                transform: sc.term,
                bounds: TERM_BOUNDS,
                clip: Some(ClipBox::from_slab(sc.term, TERM_BOUNDS)),
                focused: true,
                urgent: false,
                kill_arm_progress: 0.0,
                opacity: 1.0,
                title_bar: None,
                content: WindowContent::Terminal {
                    screen,
                    cell_size: CELL,
                    cursor_visible: false,
                    selection: None,
                },
                overlays: &[],
                glyph_mode: None,
            }];
            let frame = ComposeFrame {
                output_id: OutputId(2),
                camera: ortho_camera(),
                clear_color: CLEAR,
                windows: &windows,
                hud_layers: &[],
                drag_hint: None,
                glyph_mode: None,
            };
            comp.render_to_rgba_at(&gpu, W, H, &frame, now)
        };
    let terminal =
        |comp: &mut StageCompositor, now: Instant| draw_terminal(comp, 441, &screen, now);
    let lit = |rgba: &[u8]| rgba.as_chunks::<4>().0.iter().filter(|p| p[0] > 96).count();
    let marks: Vec<char> = (0x0300u32..0x0370).filter_map(char::from_u32).collect();
    // `count` letters, each under a stack of twelve marks that spells its number.
    let stacks = |from: usize, count: usize| -> String {
        let m = marks.len();
        let mut s = String::new();
        for n in from..from + count {
            s.push('a');
            for digit in [n % m, (n / m) % m] {
                s.push(marks[digit]);
            }
            for k in 0..10 {
                s.push(marks[(k * 7 + 3) % m]);
            }
        }
        s
    };
    // Draws new stacks, forty to a frame, until the atlas is full: how many it drew.
    let fill = |comp: &mut StageCompositor, from: usize, now: &mut Instant| -> usize {
        let mut drawn = 0usize;
        while !comp.shared_atlas().lock().unwrap().is_full() {
            assert!(drawn < 20_000, "{drawn} stacks fit in 16 rows of curves");
            let _ = render(comp, &stacks(from + drawn, 40), 12.0, *now);
            *now += Duration::from_millis(16);
            drawn += 40;
        }
        drawn
    };
    let wait_interval = |comp: &mut StageCompositor, now: &mut Instant| {
        *now += ATLAS_REBUILD_MIN_INTERVAL;
        let _ = render(comp, "x", 12.0, *now);
    };

    let mut now = Instant::now();
    let scope = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
    let plain = render(&mut comp, "HELLO", 40.0, now);
    assert!(plain > 400, "plain text drew {plain} lit pixels");
    // The bare letter is drawn before the atlas fills, as letters on a real screen are: a
    // glyph first asked for once it is full has no room either, and draws nothing.
    let bare = render(&mut comp, "a", 40.0, now);
    assert!(bare > 40, "a bare letter drew {bare} lit pixels");
    let terminal_before = terminal(&mut comp, now);
    assert!(!comp.atlas_rebuild_due_at(now));

    let first_stack = render(&mut comp, &stacks(0, 1), 40.0, now);
    assert!(
        first_stack > bare,
        "a stack with room drew {first_stack} lit pixels, its letter alone {bare}"
    );
    let drawn = fill(&mut comp, 1, &mut now);
    assert!(
        comp.atlas_rebuild_pending(),
        "nobody is asked to draw the frame that would rebuild it"
    );
    let generation = comp.shared_atlas().lock().unwrap().generation();
    {
        // Frozen from the first slot that did not fit: of the forty stacks that filled it,
        // some are on the GPU and the rest are not.
        let shared = comp.shared_atlas().lock().unwrap();
        let from = shared.font_atlas().frozen_from();
        assert_eq!(from, Some(shared.uploaded_slots()));
        assert!(from.is_some_and(|from| from < shared.font_atlas().slot_count()));
    }
    // Full: what was resolved before still draws, marks and all.
    assert_eq!(render(&mut comp, "HELLO", 40.0, now), plain);
    assert_eq!(terminal(&mut comp, now), terminal_before);
    assert_eq!(render(&mut comp, "a", 40.0, now), bare);
    assert_eq!(render(&mut comp, &stacks(0, 1), 40.0, now), first_stack);
    // A glyph first asked for now has no room: it draws nothing (not somebody else's curves).
    assert_eq!(render(&mut comp, "\u{0416}", 40.0, now), 0);
    // A stack first asked for now draws as its letter. So does the last of the stacks that
    // filled the atlas, which has a slot the GPU never got: nobody is handed it again.
    let frozen_stack = render(&mut comp, &stacks(1_000_000, 1), 40.0, now);
    assert_eq!(
        frozen_stack, bare,
        "a stack new to a full atlas is not its bare letter"
    );
    let filling_stack = render(&mut comp, &stacks(drawn, 1), 40.0, now);
    assert_eq!(
        filling_stack, bare,
        "a stack of the frame that filled the atlas drew {filling_stack} lit pixels, its \
         letter {bare}"
    );
    assert_eq!(comp.shared_atlas().lock().unwrap().generation(), generation);

    // Rebuilt: room again, the same stack has its marks, and the terminal draws as it did
    // (from slots resolved anew: the old numbers mean other glyphs now).
    assert!(comp.atlas_rebuild_due_at(now));
    assert_eq!(comp.atlas_rebuild_deadline(now), None);
    assert!(comp.rebuild_full_atlas_at(&gpu, now));
    {
        let shared = comp.shared_atlas().lock().unwrap();
        assert!(!shared.is_full() && shared.font_atlas().frozen_from().is_none());
        assert!(
            shared.generation() > generation,
            "nobody is told the slots are void"
        );
    }
    assert!(!comp.atlas_rebuild_pending());
    let marked = render(&mut comp, &stacks(1_000_000, 1), 40.0, now);
    assert!(
        marked > bare,
        "the rebuilt atlas drew {marked} pixels, the bare letter {bare}"
    );
    assert_eq!(render(&mut comp, "HELLO", 40.0, now), plain);
    assert_eq!(terminal(&mut comp, now), terminal_before);
    assert!(
        render(&mut comp, "\u{0416}", 40.0, now) > 40,
        "and a new glyph has room"
    );

    // With room, nothing is due however much time passes.
    wait_interval(&mut comp, &mut now);
    assert!(!comp.atlas_rebuild_due_at(now) && !comp.rebuild_full_atlas_at(&gpu, now));

    // A terminal whose new stacks fill the atlas (thirty of them, after thirty others; about
    // forty-seven fit). That frame encodes its rows with slots the GPU never gets, and a
    // terminal's rows are kept from frame to frame: these are encoded again in the next,
    // where each such stack is its letter.
    let mut stack_screen = Screen::new(20, 6);
    stack_screen.default_bg = rgb(0x10, 0x14, 0x1c);
    stack_screen.row_mut(1)[0] = Cell {
        content: 'a' as u32,
        fg: rgb(255, 255, 255),
        ..Cell::BLANK
    };
    stack_screen.cursor.visible = false;
    let letter_alone = lit(&draw_terminal(&mut comp, 442, &stack_screen, now));
    assert!(letter_alone > 10, "one letter lit {letter_alone} pixels");
    let _ = render(&mut comp, &stacks(6_000_000, 30), 12.0, now);
    assert!(!comp.shared_atlas().lock().unwrap().is_full());
    for row in [0, 2] {
        for col in 0..15 {
            let index = stack_screen.clusters.len();
            stack_screen.clusters.push(stacks(5_000_000 + index, 1));
            stack_screen.row_mut(row)[col] = Cell {
                content: CLUSTER_BASE + index as u32,
                fg: rgb(255, 255, 255),
                ..Cell::BLANK
            };
        }
        stack_screen.touch_row(row);
    }
    let filling = lit(&draw_terminal(&mut comp, 442, &stack_screen, now));
    assert!(
        comp.shared_atlas().lock().unwrap().is_full(),
        "sixty stacks fit in 16 rows of curves"
    );
    let after = lit(&draw_terminal(&mut comp, 442, &stack_screen, now));
    assert!(
        after > filling,
        "the rows of the frame that filled the atlas were kept as they were encoded: \
         {filling} lit pixels then, {after} a frame later"
    );
    assert_eq!(
        lit(&draw_terminal(&mut comp, 442, &stack_screen, now)),
        after,
        "and it is steady from then on"
    );
    wait_interval(&mut comp, &mut now);
    assert!(comp.rebuild_full_atlas_at(&gpu, now));
    let rebuilt = lit(&draw_terminal(&mut comp, 442, &stack_screen, now));
    assert!(
        rebuilt > after,
        "rebuilt, the stacks have their marks back: {after} lit pixels before, {rebuilt} after"
    );
    assert!(!comp.shared_atlas().lock().unwrap().is_full());

    // Full again, long after the last rebuild: rebuilt at once. Full again straight after
    // that: not rebuilt at every frame, only once `ATLAS_REBUILD_MIN_INTERVAL` has passed.
    wait_interval(&mut comp, &mut now);
    fill(&mut comp, 2_000_000, &mut now);
    let rebuilt_at = now;
    assert!(comp.rebuild_full_atlas_at(&gpu, rebuilt_at));
    fill(&mut comp, 3_000_000, &mut now);
    assert!(!comp.atlas_rebuild_due_at(now) && !comp.rebuild_full_atlas_at(&gpu, now));
    wait_interval(&mut comp, &mut now);
    assert!(comp.atlas_rebuild_due_at(now) && comp.rebuild_full_atlas_at(&gpu, now));
    assert_eq!(terminal(&mut comp, now), terminal_before);
    // A host that cannot wait (it is about to load a repo scene) has it rebuilt at once, if
    // it is full.
    assert!(
        !comp.rebuild_full_atlas_now_at(&gpu, now),
        "an atlas with room"
    );
    fill(&mut comp, 3_500_000, &mut now);
    assert!(!comp.atlas_rebuild_due_at(now));
    assert!(comp.rebuild_full_atlas_now_at(&gpu, now));
    assert!(!comp.shared_atlas().lock().unwrap().is_full());
    assert_eq!(terminal(&mut comp, now), terminal_before);

    // One frame that alone holds more stacks than there is room for: full again at once.
    // Drawing more frames would not help it, so none is asked for; it is still rebuilt once
    // `ATLAS_REBUILD_MIN_INTERVAL` has passed.
    let _ = render(&mut comp, &stacks(4_000_000, 2_000), 12.0, now);
    assert!(comp.shared_atlas().lock().unwrap().is_full());
    assert!(
        !comp.atlas_rebuild_pending(),
        "frames are asked for on behalf of a screen that cannot fit"
    );
    assert!(!comp.atlas_rebuild_due_at(now));
    assert_eq!(comp.atlas_rebuild_deadline(now), None);
    wait_interval(&mut comp, &mut now);
    assert!(comp.atlas_rebuild_due_at(now) && comp.rebuild_full_atlas_at(&gpu, now));
    assert_eq!(terminal(&mut comp, now), terminal_before);

    // The atlas filled by someone else's sync since this compositor last drew (a scene's own
    // renderer): asked to rebuild it now, the compositor looks at the atlas, not at what it
    // remembers of it.
    {
        let family = comp.active_family().expect("the active family");
        let pipelines = comp.shared_pipelines().lock().unwrap();
        let mut shared = comp.shared_atlas().lock().unwrap();
        let mut n = 8_000_000;
        while !shared.is_full() {
            let _ =
                shared
                    .font_atlas_mut()
                    .cluster(family, glyph_font::Face::Regular, &stacks(n, 1));
            let _ = shared.sync(&gpu.device, &gpu.queue, pipelines.layouts());
            n += 1;
        }
    }
    assert!(!comp.atlas_rebuild_due_at(now) && !comp.atlas_rebuild_pending());
    assert!(comp.rebuild_full_atlas_now_at(&gpu, now));
    assert!(!comp.shared_atlas().lock().unwrap().is_full());

    // Something that fills the atlas again inside every wait (output that never stops, a font
    // that no longer loads): a host is asked to keep drawing for eight rebuilds in a row and
    // then no more, though the atlas is still rebuilt. Room for a whole wait starts the count
    // again.
    wait_interval(&mut comp, &mut now);
    let refill = |comp: &mut StageCompositor, from: usize, now: &mut Instant| {
        // Not at once: a few frames first, as a screen that fits would draw.
        for _ in 0..ATLAS_REFILLED_AT_ONCE_SYNCS {
            let _ = render(comp, "x", 12.0, *now);
            *now += Duration::from_millis(16);
        }
        fill(comp, from, now);
    };
    for round in 0..usize::from(ATLAS_REBUILDS_FORCED) {
        refill(&mut comp, 9_000_000 + 10_000 * round, &mut now);
        assert!(comp.atlas_rebuild_pending(), "rebuild {round} in a row");
        assert!(comp.rebuild_full_atlas_now_at(&gpu, now));
    }
    refill(&mut comp, 9_500_000, &mut now);
    assert!(
        !comp.atlas_rebuild_pending(),
        "frames are asked for without end"
    );
    assert!(comp.rebuild_full_atlas_now_at(&gpu, now));
    wait_interval(&mut comp, &mut now);
    refill(&mut comp, 9_600_000, &mut now);
    assert!(comp.atlas_rebuild_pending());

    let error = pollster::block_on(scope.pop());
    assert!(error.is_none(), "the device refused something: {error:?}");
}

/// A host that draws in batches from the coverage cache and never takes the atlas, as the
/// tablet's does. Full, the atlas is rebuilt by the compositor itself as the next frame
/// begins, and no more often than a rebuild is due; while it is full, the frame after the one
/// that filled it draws a letter where that one drew nothing.
#[test]
fn gpu_a_compositor_that_kept_its_atlas_rebuilds_it_as_a_frame_begins() {
    use term_cells::CLUSTER_BASE;

    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    if !comp.supports_glyph_cache() {
        eprintln!("skipping: this adapter has no format for the coverage cache");
        return;
    }
    comp.set_glyph_mode(GlyphRenderMode::CachedAtlas);
    // Stage's budget is on from the start. This test swaps it for one it can fill in a few
    // frames: 16 rows of curves (about 47 stacks).
    assert_eq!(comp.lock_atlas().max_rows(), ATLAS_MAX_ROWS);
    comp.lock_atlas().set_max_rows(16);

    let color = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("kept atlas target"),
        size: wgpu::Extent3d {
            width: W,
            height: H,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: OFFSCREEN_FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let color_view = color.create_view(&Default::default());
    let depth_view = glyph_gpu::create_depth(&gpu.device, STAGE_DEPTH_FORMAT, W, H);
    let sc = scene();
    // One batch of one pass: a line of HUD text, over a terminal if there is one. The lit
    // pixels it drew.
    let frame = |comp: &mut StageCompositor,
                 text: &str,
                 font_px: f32,
                 screen: Option<&Screen>,
                 now: Instant| {
        let mut list = UiDrawList::new(W as f32, H as f32);
        list.texts.push(UiText {
            pos: [8.0, 300.0],
            text: text.to_owned(),
            color: [1.0, 1.0, 1.0, 1.0],
            font_px,
            max_width: None,
            z: 0.1,
        });
        let layers = [HudLayerDraw {
            layer_id: LayerSurfaceId(450),
            rect: Rect2D::new(0.0, 0.0, W as f32, H as f32),
            draw_list: &list,
        }];
        let windows: Vec<WindowDraw<'_>> = screen
            .map(|screen| WindowDraw {
                id: WindowId(451),
                transform: sc.term,
                bounds: TERM_BOUNDS,
                clip: Some(ClipBox::from_slab(sc.term, TERM_BOUNDS)),
                focused: true,
                urgent: false,
                kill_arm_progress: 0.0,
                opacity: 1.0,
                title_bar: None,
                content: WindowContent::Terminal {
                    screen,
                    cell_size: CELL,
                    cursor_visible: false,
                    selection: None,
                },
                overlays: &[],
                glyph_mode: None,
            })
            .into_iter()
            .collect();
        let compose = ComposeFrame {
            output_id: OutputId(1),
            camera: ortho_camera(),
            clear_color: [0.0, 0.0, 0.0, 1.0],
            windows: &windows,
            hud_layers: &layers,
            drag_hint: None,
            glyph_mode: None,
        };
        let target = StageTarget {
            color_view: &color_view,
            depth_view: &depth_view,
            color_format: OFFSCREEN_FORMAT,
            width: W,
            height: H,
            scale_factor: 1.0,
        };
        comp.render_batch_at(&gpu, &[StageBatchPass::new(target, compose)], now);
        let rgba = read_pixels(&gpu, &color).expect("read the frame back");
        rgba.as_chunks::<4>().0.iter().filter(|p| p[0] > 96).count()
    };
    let marks: Vec<char> = (0x0300u32..0x0370).filter_map(char::from_u32).collect();
    // `count` letters, each under a stack of twelve marks that spells its number.
    let stacks = |from: usize, count: usize| -> String {
        let m = marks.len();
        let mut s = String::new();
        for n in from..from + count {
            s.push('a');
            for digit in [n % m, (n / m) % m] {
                s.push(marks[digit]);
            }
            for k in 0..10 {
                s.push(marks[(k * 7 + 3) % m]);
            }
        }
        s
    };
    let full = |comp: &StageCompositor| comp.lock_atlas().is_full();

    let mut now = Instant::now();
    let scope = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
    let bare = frame(&mut comp, "a", 40.0, None, now);
    assert!(bare > 40, "a bare letter drew {bare} lit pixels");
    let marked = frame(&mut comp, &stacks(0, 1), 40.0, None, now);
    assert!(
        marked > bare,
        "a stack drew {marked} lit pixels, its letter {bare}"
    );

    // Full. The next frame begins by rebuilding the atlas, so a stack nobody has drawn before
    // has its marks at once, and what was drawn before draws as it did.
    let mut drawn = 1;
    while !full(&comp) {
        assert!(drawn < 20_000, "{drawn} stacks fit in 16 rows of curves");
        let _ = frame(&mut comp, &stacks(drawn, 40), 12.0, None, now);
        now += Duration::from_millis(16);
        drawn += 40;
    }
    let generation = comp.lock_atlas().generation();
    assert!(comp.atlas_rebuild_pending());
    let rebuilt_at = now;
    let fresh = frame(&mut comp, &stacks(1_000_000, 1), 40.0, None, rebuilt_at);
    assert!(
        fresh > bare,
        "a new stack drew {fresh} lit pixels in the frame after the atlas filled, its letter \
         {bare}: the atlas was not rebuilt"
    );
    assert!(!full(&comp) && comp.lock_atlas().generation() > generation);
    assert!(!comp.atlas_rebuild_pending());
    assert_eq!(frame(&mut comp, "a", 40.0, None, now), bare);
    assert_eq!(frame(&mut comp, &stacks(0, 1), 40.0, None, now), marked);

    // Full again straight away, by a terminal's rows this time (thirty stacks after thirty
    // others). No rebuild is due yet, so the atlas stays full for now: the frame that filled
    // it drew nothing for the stacks that did not fit, and the next draws their letters.
    let mut screen = Screen::new(20, 6);
    screen.default_bg = rgb(0x10, 0x14, 0x1c);
    screen.row_mut(1)[0] = Cell {
        content: 'a' as u32,
        fg: rgb(255, 255, 255),
        ..Cell::BLANK
    };
    screen.cursor.visible = false;
    let _ = frame(&mut comp, &stacks(6_000_000, 30), 12.0, Some(&screen), now);
    assert!(!full(&comp));
    for row in [0, 2] {
        for col in 0..15 {
            let index = screen.clusters.len();
            screen.clusters.push(stacks(5_000_000 + index, 1));
            screen.row_mut(row)[col] = Cell {
                content: CLUSTER_BASE + index as u32,
                fg: rgb(255, 255, 255),
                ..Cell::BLANK
            };
        }
        screen.touch_row(row);
    }
    let filling = frame(&mut comp, "", 12.0, Some(&screen), now);
    assert!(full(&comp), "sixty stacks fit in 16 rows of curves");
    let after = frame(&mut comp, "", 12.0, Some(&screen), now);
    assert!(
        after > filling,
        "the rows of the frame that filled the atlas were kept as they were encoded: \
         {filling} lit pixels then, {after} a frame later"
    );
    assert!(full(&comp), "the atlas is rebuilt at every frame");
    assert_eq!(
        frame(&mut comp, &stacks(3_000_000, 1), 40.0, None, now),
        bare,
        "a stack new to a full atlas is not its bare letter"
    );

    // Once `ATLAS_REBUILD_MIN_INTERVAL` has passed it is rebuilt, unasked, and the terminal's
    // stacks have their marks.
    now = rebuilt_at + ATLAS_REBUILD_MIN_INTERVAL - Duration::from_millis(1);
    let _ = frame(&mut comp, "x", 12.0, None, now);
    assert!(
        full(&comp),
        "rebuilt before ATLAS_REBUILD_MIN_INTERVAL elapsed"
    );
    now = rebuilt_at + ATLAS_REBUILD_MIN_INTERVAL;
    let _ = frame(&mut comp, "x", 12.0, None, now);
    assert!(!full(&comp), "a full atlas was left as it was");
    let rebuilt = frame(&mut comp, "", 12.0, Some(&screen), now);
    assert!(
        rebuilt > after,
        "rebuilt, the stacks have their marks back: {after} lit pixels before, {rebuilt} after"
    );
    assert!(!full(&comp));

    let error = pollster::block_on(scope.pop());
    assert!(error.is_none(), "the device refused something: {error:?}");
}

#[test]
fn gpu_render_batch_recovers_cleanly_when_glyph_cache_wraps_mid_batch() {
    use glyph_font::GlyphCacheKey;

    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp_ref = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    let mut comp_batch = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

    // Ensure the lazy coverage atlas exists, then pre-fill shelves so Pass 0 fits in the last
    // remaining space and Pass 1 overflows and triggers a mid-batch epoch wrap + full replan.
    comp_batch.ensure_glyph_cache(&gpu);
    if let Some(cache) = comp_batch.glyph_cache.as_mut() {
        cache.atlas.clear();
        // Pad = 2*gutter (gutter = 1) -> 128x62 tiles pack exact 8x16 = 128 (0 px right slack,
        // 32 px bottom slack < 44 px glyphs), leaving exact 256 px on the final shelf so Pass 0
        // fits and Pass 1 overflows and wraps.
        let cols = usize::from(cache.atlas.width()) / 128;
        let rows = usize::from(cache.atlas.height()) / 62;
        let cap = cols * rows;
        for i in 0..cap.saturating_sub(2) {
            let _ = cache.atlas.get_or_insert(GlyphCacheKey {
                slot: 410_000 + i as u32,
                width_px: 126,
                height_px: 60,
            });
        }
        let _ = cache.atlas.take_bakes();
    }

    let make_tex = |label: &str| {
        let color = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: 320,
                height: 80,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: OFFSCREEN_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let color_view = color.create_view(&Default::default());
        let depth_view = glyph_gpu::create_depth(&gpu.device, STAGE_DEPTH_FORMAT, 320, 80);
        (color, color_view, depth_view)
    };

    let mut hud_a = UiDrawList::new(320.0, 80.0);
    hud_a.texts.push(UiText {
        pos: [12.0, 12.0],
        text: "ALPHA BETA".to_owned(),
        color: [0.95, 0.95, 0.95, 1.0],
        font_px: 44.0,
        max_width: None,
        z: 0.1,
    });
    let mut hud_b = UiDrawList::new(320.0, 80.0);
    hud_b.texts.push(UiText {
        pos: [12.0, 12.0],
        text: "GAMMA DELTA 0123456789".to_owned(),
        color: [0.2, 0.9, 0.4, 1.0],
        font_px: 44.0,
        max_width: None,
        z: 0.1,
    });

    let layer_a = [HudLayerDraw {
        layer_id: LayerSurfaceId(430),
        rect: Rect2D::new(0.0, 0.0, 320.0, 80.0),
        draw_list: &hud_a,
    }];
    let layer_b = [HudLayerDraw {
        layer_id: LayerSurfaceId(431),
        rect: Rect2D::new(0.0, 0.0, 320.0, 80.0),
        draw_list: &hud_b,
    }];
    let cam = StageCamera {
        target: Vec3::new(160.0, -40.0, 0.0),
        ..StageCamera::default()
    };
    let fa = ComposeFrame {
        output_id: OutputId(1),
        camera: cam,
        clear_color: [0.05, 0.05, 0.08, 1.0],
        windows: &[],
        hud_layers: &layer_a,
        drag_hint: None,
        glyph_mode: Some(GlyphRenderMode::CachedAtlas),
    };
    let fb = ComposeFrame {
        output_id: OutputId(2),
        camera: cam,
        clear_color: [0.05, 0.05, 0.08, 1.0],
        windows: &[],
        hud_layers: &layer_b,
        drag_hint: None,
        glyph_mode: Some(GlyphRenderMode::CachedAtlas),
    };

    let ra = make_tex("wrap_ref_a");
    let rb = make_tex("wrap_ref_b");
    let ba = make_tex("wrap_bat_a");
    let bb = make_tex("wrap_bat_b");

    fn tgt(t: &(wgpu::Texture, wgpu::TextureView, wgpu::TextureView)) -> StageTarget<'_> {
        StageTarget {
            color_view: &t.1,
            depth_view: &t.2,
            color_format: OFFSCREEN_FORMAT,
            width: 320,
            height: 80,
            scale_factor: 1.0,
        }
    }

    comp_ref.render(&gpu, tgt(&ra), &fa);
    comp_ref.render(&gpu, tgt(&rb), &fb);

    let epoch_before = comp_batch
        .glyph_cache
        .as_ref()
        .map_or(0, |c| c.atlas.epoch());
    comp_batch.render_batch(
        &gpu,
        &[
            StageBatchPass::new(tgt(&ba), fa),
            StageBatchPass::new(tgt(&bb), fb),
        ],
    );
    let epoch_after = comp_batch
        .glyph_cache
        .as_ref()
        .map_or(0, |c| c.atlas.epoch());
    assert!(
        epoch_after > epoch_before,
        "test must exercise a real mid-batch epoch wrap (before={epoch_before}, after={epoch_after})"
    );

    let px_ra = read_pixels(&gpu, &ra.0).expect("read ra");
    let px_rb = read_pixels(&gpu, &rb.0).expect("read rb");
    let px_ba = read_pixels(&gpu, &ba.0).expect("read ba");
    let px_bb = read_pixels(&gpu, &bb.0).expect("read bb");
    assert_eq!(
        differing_pixels(&px_ra, &px_ba),
        0,
        "pass A must replan cleanly after mid-batch atlas wrap without dropping glyphs"
    );
    assert_eq!(
        differing_pixels(&px_rb, &px_bb),
        0,
        "pass B must render identically after mid-batch atlas wrap"
    );
}

#[test]
fn gpu_back_to_back_glyph_bake_submits_rotate_disjoint_bake_slots_in_gles_and_desktop() {
    let gpu = glyph_gpu::gpu::test_device::context();

    let make_tex = |label: &str| {
        let color = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: 240,
                height: 48,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: OFFSCREEN_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let color_view = color.create_view(&Default::default());
        let depth_view = glyph_gpu::create_depth(&gpu.device, STAGE_DEPTH_FORMAT, 240, 48);
        (color, color_view, depth_view)
    };

    // 4 disjoint glyph sets submitted back-to-back with ZERO waits in between (mirroring
    // startup pre-warm symbols + Frames 1..3 introducing new text on Adreno 509).
    let texts = [
        "▼▲▾▴★▶●○",
        "Unify Terminal",
        "3 pinned · 3 agents",
        "build-host · claude",
    ];
    let cam = StageCamera {
        target: Vec3::new(120.0, -24.0, 0.0),
        ..StageCamera::default()
    };

    for gles_downlevel in [false, true] {
        let mut comp_ref = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
        let mut comp_fast = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
        comp_ref.set_gles_downlevel(gles_downlevel);
        comp_fast.set_gles_downlevel(gles_downlevel);

        let ref_texs: Vec<_> = (0..texts.len())
            .map(|i| make_tex(&format!("bake_ref_{i}")))
            .collect();
        let fast_texs: Vec<_> = (0..texts.len())
            .map(|i| make_tex(&format!("bake_fast_{i}")))
            .collect();

        let lists: Vec<UiDrawList> = texts
            .iter()
            .map(|&s| {
                let mut d = UiDrawList::new(240.0, 48.0);
                d.texts.push(UiText {
                    pos: [10.0, 12.0],
                    text: s.to_owned(),
                    color: [0.05, 0.05, 0.08, 1.0],
                    font_px: 20.0,
                    max_width: None,
                    z: 0.1,
                });
                d
            })
            .collect();

        // Reference: render each with full device drain between submits.
        for (i, list) in lists.iter().enumerate() {
            let layers = [HudLayerDraw {
                layer_id: LayerSurfaceId(450 + i as u64),
                rect: Rect2D::new(0.0, 0.0, 240.0, 48.0),
                draw_list: list,
            }];
            let frame = ComposeFrame {
                output_id: OutputId(1 + i as u64),
                camera: cam,
                clear_color: [1.0, 1.0, 1.0, 1.0],
                windows: &[],
                hud_layers: &layers,
                drag_hint: None,
                glyph_mode: Some(GlyphRenderMode::CachedAtlas),
            };
            comp_ref.render(
                &gpu,
                StageTarget {
                    color_view: &ref_texs[i].1,
                    depth_view: &ref_texs[i].2,
                    color_format: OFFSCREEN_FORMAT,
                    width: 240,
                    height: 48,
                    scale_factor: 1.0,
                },
                &frame,
            );
            let _ = gpu.device.poll(wgpu::PollType::wait_indefinitely());
        }

        // Fast: submit all 4 back-to-back with ZERO waits, verifying every bake rotates slots.
        let mut seen_cursors = Vec::new();
        for (i, list) in lists.iter().enumerate() {
            let layers = [HudLayerDraw {
                layer_id: LayerSurfaceId(460 + i as u64),
                rect: Rect2D::new(0.0, 0.0, 240.0, 48.0),
                draw_list: list,
            }];
            let pass = StageBatchPass::new(
                StageTarget {
                    color_view: &fast_texs[i].1,
                    depth_view: &fast_texs[i].2,
                    color_format: OFFSCREEN_FORMAT,
                    width: 240,
                    height: 48,
                    scale_factor: 1.0,
                },
                ComposeFrame {
                    output_id: OutputId(1 + i as u64),
                    camera: cam,
                    clear_color: [1.0, 1.0, 1.0, 1.0],
                    windows: &[],
                    hud_layers: &layers,
                    drag_hint: None,
                    glyph_mode: Some(GlyphRenderMode::CachedAtlas),
                },
            );
            comp_fast.render_batch(&gpu, &[pass]);
            assert!(
                comp_fast.stats().glyph_cache_bakes > 0,
                "submit {i} must bake new glyphs"
            );
            let cursor = comp_fast
                .glyph_cache
                .as_ref()
                .expect("cache")
                .bake_slot_cursor;
            seen_cursors.push(cursor);
        }
        assert_eq!(
            seen_cursors,
            vec![1, 2, 3, 0],
            "4 consecutive glyph-bake submits must rotate cleanly across all 4 disjoint bake slots"
        );
        if gles_downlevel {
            let cache = comp_fast.glyph_cache.as_ref().expect("cache");
            assert!(
                cache.bake_slots.iter().all(|s| s.gles_bake.is_some()),
                "every rotating bake slot must own its own GLES uniform draw buffer"
            );
        }

        for i in 0..texts.len() {
            let ref_px = read_pixels(&gpu, &ref_texs[i].0).expect("read ref");
            let fast_px = read_pixels(&gpu, &fast_texs[i].0).expect("read fast");
            assert_eq!(
                differing_pixels(&ref_px, &fast_px),
                0,
                "back-to-back bake submit {i} (gles_downlevel={gles_downlevel}) must match settled reference byte-for-byte"
            );
        }
    }
}

#[test]
fn gpu_hud_clip_region_clips_shapes_cached_text_and_field_text_on_all_edges() {
    use glyph_ui::{UiClipRegion, UiDrawList, UiRect, UiText};

    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

    // Non-zero layer origin `(40, 30)` + clip rect `[60, 50, 160, 100]` ->
    // screen-space clip bounds `x in [100..260]`, `y in [80..180]`.
    let layer_x = 40.0_f32;
    let layer_y = 30.0_f32;
    let clip_rect = [60.0_f32, 50.0, 160.0, 100.0];
    let sx0 = (layer_x + clip_rect[0]) as u32; // 100
    let sy0 = (layer_y + clip_rect[1]) as u32; // 80
    let sx1 = (layer_x + clip_rect[0] + clip_rect[2]) as u32; // 260
    let sy1 = (layer_y + clip_rect[1] + clip_rect[3]) as u32; // 180

    let mut hud = UiDrawList::new(400.0, 300.0);
    let mut region = UiClipRegion {
        rect: clip_rect,
        rects: Vec::new(),
        texts: Vec::new(),
    };
    // Oversized teal shape extending 40px past ALL four clip edges.
    region.rects.push(UiRect {
        rect: [20.0, 10.0, 240.0, 180.0],
        fill: [0.05, 0.55, 0.70, 1.0],
        border: [0.0; 4],
        border_width: 0.0,
        radius: 0.0,
        corners: 0,
        z: 0.1,
    });
    // Oversized bright white text runs straddling left, right, top, and bottom clip edges.
    for (y, font_px, line) in [
        (40.0, 22.0, "MMMMMMMMMMMMMMMMMMMMMM"),
        (88.0, 24.0, "MMMMMMMMMMMMMMMMMMMMMM"),
        (138.0, 22.0, "MMMMMMMMMMMMMMMMMMMMMM"),
        (72.0, 48.0, "🔥🚀🔥🚀🔥🚀"),
    ] {
        region.texts.push(UiText {
            pos: [16.0, y],
            text: line.to_owned(),
            color: [1.0, 1.0, 1.0, 1.0],
            font_px,
            max_width: None,
            z: 0.25,
        });
    }
    hud.clips.push(region);

    let hud_layers = [HudLayerDraw {
        layer_id: LayerSurfaceId(401),
        rect: Rect2D::new(layer_x, layer_y, 400.0, 300.0),
        draw_list: &hud,
    }];

    // Verify Cached monochrome text (`Cmd::CellsCached`, +Y down clip), Slug/Field text + emoji
    // (`Cmd::FieldText`, +Y up clip), AND GLES 3.1 downlevel `GlesDrawUniform` clip!
    for (glyph_mode, gles) in [
        (GlyphRenderMode::CachedAtlas, false),
        (GlyphRenderMode::AnalyticSlug, false),
        (GlyphRenderMode::AnalyticSlug, true),
    ] {
        comp.set_gles_downlevel(gles);
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: ortho_camera(),
            clear_color: CLEAR,
            windows: &[],
            hud_layers: &hud_layers,
            drag_hint: None,
            glyph_mode: Some(glyph_mode),
        };
        let buf = comp.render_to_rgba(&gpu, W, H, &frame);
        let bg = pixel(&buf, 2, 2);

        // 1. Inside the clip rect, both teal shape pixels AND bright text pixels must appear.
        let mut inside_shape = 0usize;
        let mut inside_bright_text = 0usize;
        for y in (sy0 + 2)..(sy1 - 2) {
            for x in (sx0 + 2)..(sx1 - 2) {
                let p = pixel(&buf, x, y);
                if p[1] > 100 && p[2] > 140 {
                    inside_shape += 1;
                }
                if p[0] > 210 && p[1] > 210 && p[2] > 210 {
                    inside_bright_text += 1;
                }
            }
        }
        assert!(
            inside_shape > 1000,
            "{glyph_mode:?} gles={gles}: expected clipped shape pixels inside region, got {inside_shape}"
        );
        assert!(
            inside_bright_text > 80,
            "{glyph_mode:?} gles={gles}: expected clipped text pixels inside region, got {inside_bright_text}"
        );

        // 2. Outside ALL four clip edges (left, right, top, bottom), ZERO pixels may bleed!
        let mut bleed = 0usize;
        for y in 30..250 {
            for x in 40..360 {
                let outside = x < sx0.saturating_sub(1)
                    || x > sx1 + 1
                    || y < sy0.saturating_sub(1)
                    || y > sy1 + 1;
                if outside && pixel(&buf, x, y) != bg {
                    bleed += 1;
                }
            }
        }
        assert_eq!(
            bleed, 0,
            "{glyph_mode:?} gles={gles}: found {bleed} leaked pixels outside UiClipRegion [{sx0}..{sx1}, {sy0}..{sy1}]"
        );
    }
    comp.set_gles_downlevel(false);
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
        for r in 0..ROWS {
            let line = format!("{tag} row-{r:02}: cached atlas sub-range sync test 0123456789");
            for (c, ch) in line.chars().enumerate() {
                s.row_mut(r)[c] = Cell {
                    content: ch as u32,
                    fg: s.default_fg,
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
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content: WindowContent::Terminal {
                screen: s,
                cell_size,
                cursor_visible: cursor_vis,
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

#[test]
fn gpu_batched_opaque_and_translucent_overlapping_painter_order_parity() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    comp.register_texture(TEXTURE_ID, green_texture(&gpu));
    let mut theme = glyph_ui::ThemeTokens::dark();
    theme.radius_md = 8.0;
    theme.border_width = 1.25;
    comp.set_theme(theme);

    let mut term_a = Screen::new(26, 8);
    term_a.default_bg = rgb(14, 20, 30);
    term_a.default_fg = rgb(220, 235, 245);
    for (c, ch) in "Terminal A batched 🔥".chars().enumerate() {
        term_a.row_mut(0)[c] = Cell {
            content: ch as u32,
            fg: term_a.default_fg,
            bg: if c < 8 { rgb(40, 70, 120) } else { 0 },
            ..Cell::BLANK
        };
    }
    term_a.touch_row(0);

    let mut term_b = Screen::new(26, 8);
    term_b.default_bg = rgb(24, 14, 28);
    term_b.default_fg = rgb(245, 225, 190);
    for (c, ch) in "Terminal B batched 123".chars().enumerate() {
        term_b.row_mut(1)[c] = Cell {
            content: ch as u32,
            fg: term_b.default_fg,
            ..Cell::BLANK
        };
    }
    term_b.touch_row(1);

    let make_tb = |w: f32, title: &str| {
        let mut dl = UiDrawList::new(w, 24.0);
        dl.rects.push(UiRect {
            rect: [0.0, 0.0, w, 24.0],
            fill: [0.16, 0.19, 0.25, 1.0],
            border: [0.0; 4],
            border_width: 0.0,
            radius: 6.0,
            corners: 12,
            z: 0.0,
        });
        dl.texts.push(UiText {
            pos: [8.0, 4.0],
            text: title.to_owned(),
            color: [0.92, 0.95, 1.0, 1.0],
            font_px: 14.0,
            max_width: Some(w - 16.0),
            z: 0.2,
        });
        dl
    };
    let tb0 = make_tb(270.0, "term-0 (focused)");
    let tb1 = make_tb(270.0, "term-1 (urgent)");
    let tb2 = make_tb(270.0, "ui-panel-2");
    let tb3 = make_tb(270.0, "ui-panel-3");

    let mut ui_panel = UiDrawList::new(270.0, 120.0);
    ui_panel.rects.push(UiRect {
        rect: [10.0, 10.0, 250.0, 100.0],
        fill: [0.18, 0.28, 0.36, 0.92],
        border: [0.45, 0.72, 0.95, 1.0],
        border_width: 1.5,
        radius: 6.0,
        corners: 0,
        z: 0.1,
    });
    ui_panel.texts.push(UiText {
        pos: [22.0, 30.0],
        text: "Panel text line one".to_owned(),
        color: [0.95, 0.95, 0.98, 1.0],
        font_px: 15.0,
        max_width: Some(220.0),
        z: 0.3,
    });

    let mut hud_top = UiDrawList::new(W as f32, 24.0);
    hud_top.rects.push(UiRect {
        rect: [0.0, 0.0, W as f32, 24.0],
        fill: [0.08, 0.10, 0.14, 0.92],
        border: [0.0; 4],
        border_width: 0.0,
        radius: 0.0,
        corners: 0,
        z: 0.0,
    });
    hud_top.texts.push(UiText {
        pos: [12.0, 4.0],
        text: "TOP STATUS BAR".to_owned(),
        color: [0.95, 0.95, 0.95, 1.0],
        font_px: 14.0,
        max_width: None,
        z: 0.2,
    });

    let mut hud_bot = UiDrawList::new(W as f32, 24.0);
    hud_bot.rects.push(UiRect {
        rect: [0.0, 0.0, W as f32, 24.0],
        fill: [0.10, 0.12, 0.18, 0.92],
        border: [0.0; 4],
        border_width: 0.0,
        radius: 0.0,
        corners: 0,
        z: 0.0,
    });
    hud_bot.texts.push(UiText {
        pos: [12.0, 4.0],
        text: "BOTTOM DOCK".to_owned(),
        color: [0.85, 0.92, 1.0, 1.0],
        font_px: 14.0,
        max_width: None,
        z: 0.2,
    });

    fn make_win<'a>(
        id: u64,
        x: f32,
        y: f32,
        focused: bool,
        urgent: bool,
        tb: &'a UiDrawList,
        content: WindowContent<'a>,
    ) -> WindowDraw<'a> {
        let transform = Transform3D::from_translation(Vec3::new(x, -y, 0.0));
        let bounds = Bounds3D::flat(270.0, 160.0);
        WindowDraw {
            id: WindowId(id),
            transform,
            bounds,
            clip: Some(ClipBox::from_slab(transform, bounds)),
            focused,
            urgent,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: Some(tb),
            content,
            overlays: &[],
            glyph_mode: None,
        }
    }

    // Part A: 4 non-overlapping opaque slabs + 2 disjoint HUD layers.
    let disjoint_wins = [
        make_win(
            601,
            20.0,
            34.0,
            true,
            false,
            &tb0,
            WindowContent::Terminal {
                screen: &term_a,
                cell_size: (9.0, 16.0),
                cursor_visible: true,
                selection: None,
            },
        ),
        make_win(
            602,
            340.0,
            34.0,
            false,
            true,
            &tb1,
            WindowContent::Terminal {
                screen: &term_b,
                cell_size: (9.0, 16.0),
                cursor_visible: false,
                selection: None,
            },
        ),
        make_win(
            603,
            20.0,
            210.0,
            false,
            false,
            &tb2,
            WindowContent::Ui(&ui_panel),
        ),
        make_win(
            604,
            340.0,
            210.0,
            false,
            false,
            &tb3,
            WindowContent::Ui(&ui_panel),
        ),
    ];
    let disjoint_hud = [
        HudLayerDraw {
            layer_id: LayerSurfaceId(601),
            rect: Rect2D::new(0.0, 0.0, W as f32, 24.0),
            draw_list: &hud_top,
        },
        HudLayerDraw {
            layer_id: LayerSurfaceId(602),
            rect: Rect2D::new(0.0, (H - 24) as f32, W as f32, 24.0),
            draw_list: &hud_bot,
        },
    ];

    for (mode, gles) in [
        (GlyphRenderMode::AnalyticSlug, false),
        (GlyphRenderMode::CachedAtlas, false),
        (GlyphRenderMode::AnalyticSlug, true),
        (GlyphRenderMode::CachedAtlas, true),
    ] {
        comp.set_gles_downlevel(gles);
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: ortho_camera(),
            clear_color: CLEAR,
            windows: &disjoint_wins,
            hud_layers: &disjoint_hud,
            drag_hint: None,
            glyph_mode: Some(mode),
        };
        comp.disable_window_batching = false;
        let px_batched = comp.render_to_rgba(&gpu, W, H, &frame);
        let dump_batched = comp.inspect_last_plan().expect("batched dump");

        comp.disable_window_batching = true;
        let px_seq = comp.render_to_rgba(&gpu, W, H, &frame);
        let dump_seq = comp.inspect_last_plan().expect("sequential dump");
        comp.disable_window_batching = false;

        assert_eq!(
            differing_pixels(&px_batched, &px_seq),
            0,
            "batched disjoint scene ({mode:?}, gles={gles}) must match sequential order bit-for-bit"
        );
        if mode == GlyphRenderMode::AnalyticSlug {
            let batched_world_cells = dump_batched
                .draws
                .iter()
                .filter(|d| d.pass == "world" && d.kind == "cells")
                .count();
            let seq_world_cells = dump_seq
                .draws
                .iter()
                .filter(|d| d.pass == "world" && d.kind == "cells")
                .count();
            assert_eq!(
                batched_world_cells, 1,
                "4 slabs must merge into 1 FieldText"
            );
            assert_eq!(seq_world_cells, 4);

            let batched_hud_cells = dump_batched
                .draws
                .iter()
                .filter(|d| d.pass == "hud" && d.kind == "cells")
                .count();
            let seq_hud_cells = dump_seq
                .draws
                .iter()
                .filter(|d| d.pass == "hud" && d.kind == "cells")
                .count();
            assert_eq!(
                batched_hud_cells, 1,
                "2 disjoint HUD layers must merge into 1 FieldText"
            );
            assert_eq!(seq_hud_cells, 2);
        }
    }
    comp.set_gles_downlevel(false);

    // Part B: Overlapping translucent slab + kill-armed hazard window + clipped subsurface overlay
    // + overlapping translucent HUD modal over top bar must preserve strict painter's order!
    let overlay_above = [SurfaceOverlay {
        texture_id: TEXTURE_ID,
        offset: (20.0, 20.0),
        size: (80.0, 50.0),
        size_px: (16, 16),
        premultiplied: false,
        src_rect: None,
        z_order: 1,
        clipped_to_parent: true,
    }];
    let mut win_overlay = make_win(
        610,
        30.0,
        40.0,
        false,
        false,
        &tb0,
        WindowContent::Terminal {
            screen: &term_a,
            cell_size: (9.0, 16.0),
            cursor_visible: true,
            selection: None,
        },
    );
    win_overlay.overlays = &overlay_above;

    let mut win_translucent = make_win(
        611,
        110.0,
        80.0,
        true,
        false,
        &tb2,
        WindowContent::Ui(&ui_panel),
    );
    win_translucent.opacity = 0.65;

    let mut win_hazard = make_win(
        612,
        240.0,
        120.0,
        false,
        true,
        &tb1,
        WindowContent::Terminal {
            screen: &term_b,
            cell_size: (9.0, 16.0),
            cursor_visible: false,
            selection: None,
        },
    );
    win_hazard.kill_arm_progress = 0.6;

    let mut hud_modal = UiDrawList::new(260.0, 90.0);
    hud_modal.rects.push(UiRect {
        rect: [0.0, 0.0, 260.0, 90.0],
        fill: [0.85, 0.25, 0.25, 0.55],
        border: [1.0, 0.8, 0.8, 1.0],
        border_width: 1.0,
        radius: 6.0,
        corners: 0,
        z: 0.0,
    });
    hud_modal.texts.push(UiText {
        pos: [12.0, 10.0],
        text: "OVERLAPPING MODAL".to_owned(),
        color: [1.0, 1.0, 1.0, 1.0],
        font_px: 14.0,
        max_width: None,
        z: 0.2,
    });

    let overlapping_wins = [win_overlay, win_translucent, win_hazard];
    let overlapping_hud = [
        HudLayerDraw {
            layer_id: LayerSurfaceId(610),
            rect: Rect2D::new(0.0, 0.0, W as f32, 24.0),
            draw_list: &hud_top,
        },
        HudLayerDraw {
            layer_id: LayerSurfaceId(611),
            rect: Rect2D::new(20.0, 6.0, 260.0, 90.0),
            draw_list: &hud_modal,
        },
    ];
    let overlap_frame = ComposeFrame {
        output_id: OutputId(1),
        camera: ortho_camera(),
        clear_color: CLEAR,
        windows: &overlapping_wins,
        hud_layers: &overlapping_hud,
        drag_hint: None,
        glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
    };
    comp.disable_window_batching = false;
    let px_overlap_a = comp.render_to_rgba(&gpu, W, H, &overlap_frame);
    comp.disable_window_batching = true;
    let px_overlap_b = comp.render_to_rgba(&gpu, W, H, &overlap_frame);
    comp.disable_window_batching = false;
    assert_eq!(
        differing_pixels(&px_overlap_a, &px_overlap_b),
        0,
        "overlapping/translucent/hazard/modal scene must preserve exact painter's order"
    );
}

#[test]
fn gpu_batched_outset_frame_full_bleed_texture_and_terminal_parity() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    comp.register_texture(TEXTURE_ID, green_texture(&gpu));
    let mut theme = glyph_ui::ThemeTokens::dark();
    theme.radius_md = 8.0;
    theme.border_width = 1.5;
    theme.border_focused = glyph_ui::Color::rgba(0.25, 0.60, 1.0, 1.0);
    theme.border_urgent = glyph_ui::Color::rgba(1.0, 0.30, 0.20, 1.0);
    theme.border_subtle = glyph_ui::Color::rgba(0.55, 0.65, 0.75, 0.85);
    comp.set_theme(theme);

    // Full-bleed terminal matching slab size (24*10 = 240, 10*15 = 150) with bright boundary fills.
    let mut term = Screen::new(24, 10);
    term.default_bg = rgb(220, 60, 180);
    term.default_fg = rgb(250, 250, 250);
    for r in 0..10 {
        for c in 0..24 {
            let is_edge = r == 0 || r == 9 || c == 0 || c == 23;
            term.row_mut(r)[c] = Cell {
                content: if is_edge { b'#' as u32 } else { b'.' as u32 },
                fg: if is_edge {
                    rgb(255, 240, 120)
                } else {
                    term.default_fg
                },
                bg: if is_edge { rgb(30, 210, 140) } else { 0 },
                ..Cell::BLANK
            };
        }
        term.touch_row(r);
    }

    let mut tb = UiDrawList::new(240.0, 22.0);
    tb.rects.push(UiRect {
        rect: [0.0, 0.0, 240.0, 22.0],
        fill: [0.22, 0.30, 0.42, 1.0],
        border: [0.0; 4],
        border_width: 0.0,
        radius: 8.0,
        corners: 12,
        z: 0.0,
    });
    tb.texts.push(UiText {
        pos: [6.0, 3.0],
        text: "Texture slab".to_owned(),
        color: [0.96, 0.98, 1.0, 1.0],
        font_px: 14.0,
        max_width: Some(220.0),
        z: 0.2,
    });

    fn make_slab<'a>(
        id: u64,
        x: f32,
        y: f32,
        focused: bool,
        urgent: bool,
        title_bar: Option<&'a UiDrawList>,
        content: WindowContent<'a>,
    ) -> WindowDraw<'a> {
        let transform = Transform3D::from_translation(Vec3::new(x, -y, 0.0));
        let bounds = Bounds3D::flat(240.0, 150.0);
        WindowDraw {
            id: WindowId(id),
            transform,
            bounds,
            clip: Some(ClipBox::from_slab(transform, bounds)),
            focused,
            urgent,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar,
            content,
            overlays: &[],
            glyph_mode: None,
        }
    }

    let wins = [
        // Slab 1: full-bleed WindowContent::Texture (no title bar) with focused outset frame.
        make_slab(
            751,
            30.0,
            30.0,
            true,
            false,
            None,
            WindowContent::Texture {
                texture_id: TEXTURE_ID,
                size_px: (64, 64),
                expect_px: (64, 64),
                premultiplied: false,
                src_rect: None,
            },
        ),
        // Slab 2: full-bleed Terminal (no title bar) with urgent outset frame.
        make_slab(
            752,
            330.0,
            30.0,
            false,
            true,
            None,
            WindowContent::Terminal {
                screen: &term,
                cell_size: (10.0, 15.0),
                cursor_visible: true,
                selection: None,
            },
        ),
        // Slab 3: title-barred full-bleed Texture with subtle outset frame.
        make_slab(
            753,
            180.0,
            220.0,
            false,
            false,
            Some(&tb),
            WindowContent::Texture {
                texture_id: TEXTURE_ID,
                size_px: (64, 64),
                expect_px: (64, 64),
                premultiplied: false,
                src_rect: None,
            },
        ),
    ];

    let cameras = [
        (
            "fractional-pan-zoom",
            StageCamera {
                target: Vec3::new(320.37, -200.63, 0.0),
                zoom: 0.93,
                ..StageCamera::default()
            },
        ),
        (
            "zoomed-out-ortho",
            StageCamera {
                target: Vec3::new(320.25, -200.25, 0.0),
                zoom: 0.55,
                ..StageCamera::default()
            },
        ),
        ("perspective", perspective_camera()),
    ];

    for (cam_label, camera) in cameras {
        for (mode, gles) in [
            (GlyphRenderMode::AnalyticSlug, false),
            (GlyphRenderMode::CachedAtlas, false),
            (GlyphRenderMode::AnalyticSlug, true),
            (GlyphRenderMode::CachedAtlas, true),
        ] {
            comp.set_gles_downlevel(gles);
            let frame = ComposeFrame {
                output_id: OutputId(1),
                camera,
                clear_color: CLEAR,
                windows: &wins,
                hud_layers: &[],
                drag_hint: None,
                glyph_mode: Some(mode),
            };
            comp.disable_window_batching = false;
            let px_batched = comp.render_to_rgba(&gpu, W, H, &frame);
            let dump_batched = comp.inspect_last_plan().expect("batched dump");

            comp.disable_window_batching = true;
            let px_seq = comp.render_to_rgba(&gpu, W, H, &frame);
            comp.disable_window_batching = false;

            let diff = differing_pixels(&px_batched, &px_seq);
            assert_eq!(
                diff, 0,
                "{cam_label} ({mode:?}, gles={gles}): batched outset-frame full-bleed scene must match sequential bit-exact ({diff} differing pixels)"
            );

            // Confirm batching actually ran and outset frames land after slab content (Phase 5).
            let world_kinds: Vec<&str> = dump_batched
                .draws
                .iter()
                .filter(|d| d.pass == "world")
                .map(|d| d.kind.as_ref())
                .collect();
            let last_quad = world_kinds
                .iter()
                .rposition(|&k| k == "quad")
                .expect("batched scene must include textured slabs");
            let last_shapes = world_kinds
                .iter()
                .rposition(|&k| k == "shapes")
                .expect("batched scene must include outset frame shapes");
            assert!(
                last_shapes > last_quad,
                "{cam_label} ({mode:?}, gles={gles}): outset frame shapes must emit after quad/text phases: {world_kinds:?}"
            );
        }
    }
    comp.set_gles_downlevel(false);
}

#[test]
fn gpu_batched_cached_before_field_blend_order_parity() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    let mut theme = glyph_ui::ThemeTokens::dark();
    theme.radius_md = 4.0;
    comp.set_theme(theme);

    // Overlapping cached ASCII glyph ("WW") and analytic bitmap emoji ("🔥") at the exact same
    // position and Z so reversing `CellsCached` vs `FieldText` changes blended pixels!
    let make_overlap_ui = |w: f32, h: f32| {
        let mut dl = UiDrawList::new(w, h);
        dl.rects.push(UiRect {
            rect: [0.0, 0.0, w, h],
            fill: [0.12, 0.14, 0.20, 1.0],
            border: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            corners: 0,
            z: 0.0,
        });
        dl.texts.push(UiText {
            pos: [12.0, 8.0],
            text: "WW".to_owned(),
            color: [1.0, 0.15, 0.15, 0.65],
            font_px: 20.0,
            max_width: None,
            z: 0.2,
        });
        dl.texts.push(UiText {
            pos: [12.0, 8.0],
            text: "🔥".to_owned(),
            color: [1.0, 1.0, 1.0, 0.70],
            font_px: 20.0,
            max_width: None,
            z: 0.2,
        });
        dl
    };

    let ui_a = make_overlap_ui(220.0, 100.0);
    let ui_b = make_overlap_ui(220.0, 100.0);
    let hud_top = make_overlap_ui(W as f32, 36.0);
    let hud_bot = make_overlap_ui(W as f32, 36.0);

    // Also include a terminal slab with cached ASCII + overflow emoji (`🔥`) so both
    // `TerminalCached` -> `TerminalOverflow` and `CellsCached` -> `FieldText` are verified.
    let mut term = Screen::new(18, 4);
    term.default_bg = rgb(16, 20, 28);
    term.default_fg = rgb(230, 235, 245);
    for (c, ch) in "Cached + 🔥".chars().enumerate() {
        term.row_mut(0)[c] = Cell {
            content: ch as u32,
            fg: term.default_fg,
            ..Cell::BLANK
        };
    }
    term.touch_row(0);

    fn make_win<'a>(id: u64, x: f32, y: f32, content: WindowContent<'a>) -> WindowDraw<'a> {
        let transform = Transform3D::from_translation(Vec3::new(x, -y, 0.0));
        let bounds = Bounds3D::flat(220.0, 100.0);
        WindowDraw {
            id: WindowId(id),
            transform,
            bounds,
            clip: Some(ClipBox::from_slab(transform, bounds)),
            focused: false,
            urgent: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: None,
            content,
            overlays: &[],
            glyph_mode: None,
        }
    }

    let wins = [
        make_win(761, 30.0, 60.0, WindowContent::Ui(&ui_a)),
        make_win(762, 340.0, 60.0, WindowContent::Ui(&ui_b)),
        make_win(
            763,
            30.0,
            210.0,
            WindowContent::Terminal {
                screen: &term,
                cell_size: (9.0, 16.0),
                cursor_visible: false,
                selection: None,
            },
        ),
    ];
    let huds = [
        HudLayerDraw {
            layer_id: LayerSurfaceId(761),
            rect: Rect2D::new(0.0, 0.0, W as f32, 36.0),
            draw_list: &hud_top,
        },
        HudLayerDraw {
            layer_id: LayerSurfaceId(762),
            rect: Rect2D::new(0.0, (H - 36) as f32, W as f32, 36.0),
            draw_list: &hud_bot,
        },
    ];

    let frame = ComposeFrame {
        output_id: OutputId(1),
        camera: ortho_camera(),
        clear_color: CLEAR,
        windows: &wins,
        hud_layers: &huds,
        drag_hint: None,
        glyph_mode: Some(GlyphRenderMode::CachedAtlas),
    };

    comp.disable_window_batching = false;
    let px_batched = comp.render_to_rgba(&gpu, W, H, &frame);
    let dump_batched = comp.inspect_last_plan().expect("batched dump");

    comp.disable_window_batching = true;
    let px_seq = comp.render_to_rgba(&gpu, W, H, &frame);
    comp.disable_window_batching = false;

    let diff = differing_pixels(&px_batched, &px_seq);
    assert_eq!(
        diff, 0,
        "batched CellsCached -> FieldText blend order must match sequential bit-exact ({diff} differing pixels)"
    );

    for pass_name in ["world", "hud"] {
        let kinds: Vec<&str> = dump_batched
            .draws
            .iter()
            .filter(|d| d.pass == pass_name)
            .map(|d| d.kind.as_ref())
            .collect();
        let last_cached = kinds
            .iter()
            .rposition(|&k| k == "cells_cached" || k == "terminal_cached")
            .unwrap_or_else(|| panic!("{pass_name} pass must emit cells_cached: {kinds:?}"));
        let first_field = kinds
            .iter()
            .position(|&k| k == "cells" || k == "terminal_overflow")
            .unwrap_or_else(|| panic!("{pass_name} pass must emit field cells: {kinds:?}"));
        assert!(
            last_cached < first_field,
            "{pass_name} pass must emit all cached text before field text: {kinds:?}"
        );
        if pass_name == "world" {
            assert!(
                kinds.contains(&"terminal_cached") && kinds.contains(&"terminal_overflow"),
                "world pass must exercise terminal_cached + terminal_overflow ordering: {kinds:?}"
            );
        }
    }
}

#[test]
fn gpu_idle_frame_zero_upload_bytes_borrowed_dump_and_memory_accounting() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);

    let screen = terminal_screen();
    let hud_dl = hud_list();
    let transform = Transform3D::from_translation(Vec3::new(40.0, -40.0, 0.0));
    let bounds = Bounds3D::flat(280.0, 180.0);
    let win = WindowDraw {
        id: WindowId(701),
        transform,
        bounds,
        clip: Some(ClipBox::from_slab(transform, bounds)),
        focused: true,
        urgent: false,
        kill_arm_progress: 0.0,
        opacity: 1.0,
        title_bar: None,
        content: WindowContent::Terminal {
            screen: &screen,
            cell_size: (10.0, 20.0),
            cursor_visible: true,
            selection: None,
        },
        overlays: &[],
        glyph_mode: None,
    };
    let hud_layer = HudLayerDraw {
        layer_id: LayerSurfaceId(701),
        rect: Rect2D::new(0.0, 0.0, W as f32, H as f32),
        draw_list: &hud_dl,
    };

    let windows = [win];
    let hud_layers = [hud_layer];

    for (mode, gles) in [
        (GlyphRenderMode::AnalyticSlug, false),
        (GlyphRenderMode::CachedAtlas, false),
        (GlyphRenderMode::AnalyticSlug, true),
    ] {
        comp.set_gles_downlevel(gles);
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: ortho_camera(),
            clear_color: CLEAR,
            windows: &windows,
            hud_layers: &hud_layers,
            drag_hint: None,
            glyph_mode: Some(mode),
        };
        let px1 = comp.render_to_rgba(&gpu, W, H, &frame);
        let px2 = comp.render_to_rgba(&gpu, W, H, &frame);
        assert_eq!(
            px1, px2,
            "{mode:?} gles={gles}: idle frame must match bit-exact"
        );
        assert_eq!(
            comp.last_frame_upload_bytes(),
            0,
            "{mode:?} gles={gles}: unchanged idle frame must upload 0 frame bytes"
        );
        assert_eq!(
            comp.last_terminal_fills_upload_bytes(),
            0,
            "{mode:?} gles={gles}: idle frame must upload 0 terminal fill bytes"
        );
        assert_eq!(
            comp.last_terminal_cached_upload_bytes(),
            0,
            "{mode:?} gles={gles}: idle frame must upload 0 terminal cached bytes"
        );
        let sync = comp.last_terminal_sync_stats();
        assert_eq!(
            sync.slot_bytes_uploaded + sync.item_bytes_uploaded + sync.override_bytes_uploaded,
            0,
            "{mode:?} gles={gles}: idle frame must upload 0 field sync bytes"
        );

        let dump = comp.inspect_last_plan().expect("scene dump");
        assert!(!dump.draws.is_empty());
        for slot in &dump.draws {
            assert!(
                matches!(slot.pass, Cow::Borrowed(_)) && matches!(slot.kind, Cow::Borrowed(_)),
                "SceneDrawSlot must borrow static strings without allocating: {slot:?}"
            );
        }

        let mem = comp.gpu_memory_stats();
        assert_eq!(
            mem.total_tracked_bytes,
            mem.owned_texture_bytes
                + mem.terminal_buffer_bytes
                + mem.frame_buffer_bytes
                + mem.atlas_texture_bytes
        );
        assert!(mem.frame_buffer_bytes > 0 && mem.terminal_buffer_bytes > 0);
    }
    comp.set_gles_downlevel(false);
}

/// At 240 Hz (1,200 frames over 5 s), `ATLAS_REBUILD_MIN_INTERVAL` still blocks a premature full
/// atlas rebuild (where a 600-frame threshold would have rebuilt twice) and allows rebuilding
/// once `>= 10 s` elapses — while `glyph_syncs`, `ATLAS_REFILLED_AT_ONCE_SYNCS`, and
/// `ATLAS_REBUILDS_FORCED` guards stay intact on both host-owned and compositor-owned paths.
#[test]
fn gpu_atlas_rebuild_min_interval_blocks_240hz_thrash_and_preserves_forced_guards() {
    const TW: u32 = 64;
    const TH: u32 = 64;
    const FRAME_240HZ: Duration = Duration::from_nanos(4_166_667);

    let gpu = glyph_gpu::gpu::test_device::context();
    let color = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("atlas-240hz-target"),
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

    let marks: Vec<char> = (0x0300u32..0x0370).filter_map(char::from_u32).collect();
    let stacks = |from: usize, count: usize| -> String {
        let m = marks.len();
        let mut s = String::new();
        for n in from..from + count {
            s.push('a');
            for digit in [n % m, (n / m) % m] {
                s.push(marks[digit]);
            }
            for k in 0..10 {
                s.push(marks[(k * 7 + 3) % m]);
            }
        }
        s
    };
    let draw_text = |comp: &mut StageCompositor, text: &str, now: Instant| {
        let mut list = UiDrawList::new(TW as f32, TH as f32);
        list.texts.push(UiText {
            pos: [4.0, 4.0],
            text: text.to_owned(),
            color: [1.0, 1.0, 1.0, 1.0],
            font_px: 12.0,
            max_width: None,
            z: 0.1,
        });
        let layers = [HudLayerDraw {
            layer_id: LayerSurfaceId(710),
            rect: Rect2D::new(0.0, 0.0, TW as f32, TH as f32),
            draw_list: &list,
        }];
        let frame = ComposeFrame {
            output_id: OutputId(1),
            camera: StageCamera {
                target: Vec3::new(TW as f32 * 0.5, -(TH as f32) * 0.5, 0.0),
                ..StageCamera::default()
            },
            clear_color: [0.0, 0.0, 0.0, 1.0],
            windows: &[],
            hud_layers: &layers,
            drag_hint: None,
            glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
        };
        comp.render_at(&gpu, make_target(), &frame, now);
    };
    let fill = |comp: &mut StageCompositor, from: usize, now: &mut Instant| {
        let mut drawn = 0usize;
        while !comp.lock_atlas().is_full() {
            assert!(drawn < 20_000, "{drawn} stacks fit in 16 rows");
            draw_text(comp, &stacks(from + drawn, 40), *now);
            *now += FRAME_240HZ;
            drawn += 40;
        }
    };

    // ── Part 1: Host-owned atlas (`shared_atlas()` taken) ───────────────────
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    comp.shared_atlas().lock().unwrap().set_max_rows(16);
    let mut now = Instant::now();

    // First fill is immediately due (no prior rebuild).
    fill(&mut comp, 0, &mut now);
    assert!(comp.atlas_rebuild_due_at(now));
    assert!(comp.atlas_rebuild_pending());
    assert_eq!(comp.atlas_rebuild_deadline(now), None);
    let rebuilt_at = now;
    assert!(comp.rebuild_full_atlas_at(&gpu, rebuilt_at));

    // Refill after `ATLAS_REFILLED_AT_ONCE_SYNCS` light frames so it is pending (not refilled at once).
    for _ in 0..ATLAS_REFILLED_AT_ONCE_SYNCS {
        now += FRAME_240HZ;
        draw_text(&mut comp, "x", now);
    }
    fill(&mut comp, 100_000, &mut now);
    assert!(comp.atlas_rebuild_pending());
    assert!(!comp.atlas_rebuild_due_at(now));

    // 1,200 frames at 240 Hz (~5.0 s elapsed, 2× old 600-frame limit): MUST remain blocked!
    let syncs_before = comp.glyph_syncs();
    for _ in 0..1_200 {
        now += FRAME_240HZ;
        draw_text(&mut comp, "x", now);
    }
    assert_eq!(
        comp.glyph_syncs() - syncs_before,
        1_200,
        "glyph_syncs must still count every frame for forced-frame stall detection"
    );
    assert!(
        now.saturating_duration_since(rebuilt_at) < ATLAS_REBUILD_MIN_INTERVAL,
        "test setup must remain under ATLAS_REBUILD_MIN_INTERVAL after 1,200 @ 240 Hz frames"
    );
    assert!(
        !comp.atlas_rebuild_due_at(now),
        "1,200 frames over ~5 s at 240 Hz must not trigger premature atlas rebuild"
    );
    assert!(!comp.rebuild_full_atlas_at(&gpu, now));
    assert!(comp.atlas_rebuild_pending());
    assert_eq!(
        comp.atlas_rebuild_deadline(now),
        Some(rebuilt_at + ATLAS_REBUILD_MIN_INTERVAL)
    );

    // 1 ms before 10 s: still blocked.
    let almost_due = rebuilt_at + ATLAS_REBUILD_MIN_INTERVAL - Duration::from_millis(1);
    assert!(!comp.atlas_rebuild_due_at(almost_due));
    assert!(!comp.rebuild_full_atlas_at(&gpu, almost_due));
    assert_eq!(
        comp.atlas_rebuild_deadline(almost_due),
        Some(rebuilt_at + ATLAS_REBUILD_MIN_INTERVAL)
    );

    // At exact 10 s: due and rebuild succeeds!
    now = rebuilt_at + ATLAS_REBUILD_MIN_INTERVAL;
    assert!(comp.atlas_rebuild_due_at(now));
    assert_eq!(comp.atlas_rebuild_deadline(now), None);
    assert!(comp.rebuild_full_atlas_at(&gpu, now));
    assert!(!comp.lock_atlas().is_full());
    assert!(!comp.atlas_rebuild_pending());

    // Guard 1: `ATLAS_REFILLED_AT_ONCE_SYNCS` still suppresses pending forced frames.
    draw_text(&mut comp, &stacks(200_000, 2_000), now);
    assert!(comp.lock_atlas().is_full());
    assert!(
        !comp.atlas_rebuild_pending(),
        "immediate refill (< ATLAS_REFILLED_AT_ONCE_SYNCS) must suppress pending frames"
    );
    assert_eq!(comp.atlas_rebuild_deadline(now), None);
    assert!(comp.rebuild_full_atlas_now_at(&gpu, now));

    // Guard 2: `ATLAS_REBUILDS_FORCED` cap does not reset after 1,200 non-full frames in 5 s,
    // and DOES reset once >= 10 s elapses with room.
    now += ATLAS_REBUILD_MIN_INTERVAL;
    draw_text(&mut comp, "x", now);
    for round in 0..usize::from(ATLAS_REBUILDS_FORCED) {
        for _ in 0..ATLAS_REFILLED_AT_ONCE_SYNCS {
            now += FRAME_240HZ;
            draw_text(&mut comp, "x", now);
        }
        fill(&mut comp, 300_000 + 10_000 * round, &mut now);
        assert!(comp.atlas_rebuild_pending(), "round {round} should pend");
        assert!(comp.rebuild_full_atlas_now_at(&gpu, now));
    }
    // 1,200 idle (room-available) frames over 5 s at 240 Hz must NOT reset `atlas_rebuilds_in_a_row`.
    for _ in 0..1_200 {
        now += FRAME_240HZ;
        draw_text(&mut comp, "x", now);
    }
    assert!(!comp.lock_atlas().is_full());
    fill(&mut comp, 500_000, &mut now);
    assert!(
        !comp.atlas_rebuild_pending(),
        "5 s of 240 Hz idle frames (< 10 s) must not reset ATLAS_REBUILDS_FORCED"
    );
    assert!(comp.rebuild_full_atlas_now_at(&gpu, now));
    // Now wait >= 10 s with room: `atlas_rebuilds_in_a_row` resets and pending resumes.
    now += ATLAS_REBUILD_MIN_INTERVAL;
    draw_text(&mut comp, "x", now);
    for _ in 0..ATLAS_REFILLED_AT_ONCE_SYNCS {
        now += FRAME_240HZ;
        draw_text(&mut comp, "x", now);
    }
    fill(&mut comp, 600_000, &mut now);
    assert!(
        comp.atlas_rebuild_pending(),
        "a full ATLAS_REBUILD_MIN_INTERVAL with room must reset ATLAS_REBUILDS_FORCED"
    );

    // ── Part 2: Compositor-owned atlas (`render_batch_at` self-rebuild) ─────
    let mut owned = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    owned.lock_atlas().set_max_rows(16);
    let mut bnow = Instant::now();
    let batch_draw = |comp: &mut StageCompositor, text: &str, now: Instant| {
        let mut list = UiDrawList::new(TW as f32, TH as f32);
        list.texts.push(UiText {
            pos: [4.0, 4.0],
            text: text.to_owned(),
            color: [1.0, 1.0, 1.0, 1.0],
            font_px: 12.0,
            max_width: None,
            z: 0.1,
        });
        let layers = [HudLayerDraw {
            layer_id: LayerSurfaceId(711),
            rect: Rect2D::new(0.0, 0.0, TW as f32, TH as f32),
            draw_list: &list,
        }];
        let compose = ComposeFrame {
            output_id: OutputId(1),
            camera: StageCamera {
                target: Vec3::new(TW as f32 * 0.5, -(TH as f32) * 0.5, 0.0),
                ..StageCamera::default()
            },
            clear_color: [0.0, 0.0, 0.0, 1.0],
            windows: &[],
            hud_layers: &layers,
            drag_hint: None,
            glyph_mode: Some(GlyphRenderMode::AnalyticSlug),
        };
        comp.render_batch_at(&gpu, &[StageBatchPass::new(make_target(), compose)], now);
    };
    let mut drawn = 0usize;
    while !owned.lock_atlas().is_full() {
        batch_draw(&mut owned, &stacks(700_000 + drawn, 40), bnow);
        bnow += FRAME_240HZ;
        drawn += 40;
    }
    // First self-rebuild happens immediately on next batch frame.
    let owned_rebuilt_at = bnow;
    batch_draw(&mut owned, "x", owned_rebuilt_at);
    assert!(!owned.lock_atlas().is_full());
    // Refill straight away, then run 1,200 batch frames over ~5 s at 240 Hz: must stay full.
    drawn = 0;
    while !owned.lock_atlas().is_full() {
        batch_draw(&mut owned, &stacks(800_000 + drawn, 40), bnow);
        bnow += FRAME_240HZ;
        drawn += 40;
    }
    for _ in 0..1_200 {
        bnow += FRAME_240HZ;
        batch_draw(&mut owned, "x", bnow);
    }
    assert!(
        owned.lock_atlas().is_full(),
        "compositor-owned atlas must not self-rebuild after 1,200 @ 240 Hz frames (< 10 s)"
    );
    // At exact 10 s, the next batch frame self-rebuilds.
    bnow = owned_rebuilt_at + ATLAS_REBUILD_MIN_INTERVAL;
    batch_draw(&mut owned, "x", bnow);
    assert!(
        !owned.lock_atlas().is_full(),
        "compositor-owned atlas must self-rebuild once ATLAS_REBUILD_MIN_INTERVAL elapses"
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
        kill_arm_progress: 0.0,
        opacity: 1.0,
        title_bar: None,
        content: WindowContent::Terminal {
            screen: &screen,
            cell_size: CELL,
            cursor_visible: false,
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
    let render_idx_before = comp.render_index;
    for _ in 0..1_200 {
        now += FRAME_240HZ;
        comp.render_at(&gpu, make_target(), &make_frame(&active_only), now);
    }
    assert_eq!(
        comp.render_index - render_idx_before,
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
    comp.owned_textures.get_mut(&810).expect("owned").imported = true;
    let patch_on_imported = glyph_port::PixelBatch {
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
    assert!(!comp.owned_textures[&810].imported);
    assert_eq!(
        (
            comp.owned_textures[&810].width,
            comp.owned_textures[&810].height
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
fn single_pass_render_keeps_one_frame_slot_and_preserve_state_is_non_intrusive() {
    let gpu = glyph_gpu::gpu::test_device::context();
    let mut comp = StageCompositor::new(&gpu, OFFSCREEN_FORMAT);
    assert_eq!(comp.frame_slots.len(), 1);

    let (w, h) = (64u32, 64u32);
    let color = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("single-slot test color"),
        size: wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: OFFSCREEN_FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let color_view = color.create_view(&Default::default());
    let depth_view = glyph_gpu::create_depth(&gpu.device, STAGE_DEPTH_FORMAT, w, h);
    let make_target = || StageTarget {
        color_view: &color_view,
        depth_view: &depth_view,
        color_format: OFFSCREEN_FORMAT,
        width: w,
        height: h,
        scale_factor: 1.0,
    };
    let cam = ortho_camera();
    let frame = ComposeFrame {
        output_id: OutputId(1),
        camera: cam,
        clear_color: [0.1, 0.2, 0.3, 1.0],
        windows: &[],
        hud_layers: &[],
        drag_hint: None,
        glyph_mode: None,
    };

    comp.render(&gpu, make_target(), &frame);
    assert_eq!(
        comp.frame_slots.len(),
        1,
        "single-pass render must keep lazy 1-slot frame_slots allocation"
    );
    let stats_after = comp.stats();
    let index_after = comp.render_index;
    let cursor_after = comp.frame_slot_cursor;

    comp.render_inner(&gpu, make_target(), &frame, true, false, Instant::now());
    assert_eq!(comp.frame_slots.len(), 1);
    assert_eq!(comp.stats(), stats_after);
    assert_eq!(comp.render_index, index_after);
    assert_eq!(comp.frame_slot_cursor, cursor_after);

    comp.render_batch(&gpu, &[StageBatchPass::new(make_target(), frame)]);
    assert!(
        comp.frame_slots.len() >= 2,
        "render_batch must double-buffer frame_slots for TBDR safety"
    );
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
            !comp.owned_textures.contains_key(&930) && !comp.textures.contains_key(&930),
            "rejected frame ({label}) must not register texture state"
        );
    }

    // Valid padded-stride frame registers texture 930; subsequent invalid frame preserves it.
    let valid_padded = make_frame(4, 3, 20, 60);
    assert!(comp.upload_pixel_frame(&gpu, 930, &valid_padded));
    assert_eq!(
        (
            comp.owned_textures[&930].width,
            comp.owned_textures[&930].height
        ),
        (4, 3)
    );
    assert!(!comp.upload_pixel_frame(&gpu, 930, &make_frame(8, 8, 32, 8 * 8 * 4 - 1)));
    assert_eq!(
        (
            comp.owned_textures[&930].width,
            comp.owned_textures[&930].height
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
            !comp.owned_textures.contains_key(&931) && !comp.textures.contains_key(&931),
            "rejected batch ({label}) must not register texture state"
        );
    }

    // Valid multi-rect FULL_FRAME passes zero-Vec coverage check and allocates texture 931.
    let two_half_full = make_batch(true, vec![rect(0, 0, 8, 4), rect(0, 4, 8, 4)]);
    assert!(comp.upload_pixel_batch(&gpu, 931, &two_half_full));
    assert_eq!(
        (
            comp.owned_textures[&931].width,
            comp.owned_textures[&931].height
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
