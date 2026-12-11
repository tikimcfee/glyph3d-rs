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
            },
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
        },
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
        },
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
