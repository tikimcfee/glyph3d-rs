//! Headless GPU tests: every one holds `glyph_gpu::gpu::test_device`'s lock for its device.

use super::*;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use glam::{Mat4, Vec3};
use glyph_field::GlyphField;
use glyph_field_derived::DerivedPipelines;
use glyph_text::SharedGlyphAtlas;
use glyph_ui::ThemeTokens;

use super::atlas::{ATLAS_REBUILDS_FORCED, ATLAS_REFILLED_AT_ONCE_SYNCS};
use super::pipelines::{CACHED_KEY, OVERDRAW_CACHED_KEY};
use super::render::{read_pixels, TERMINAL_CACHE_IDLE_EVICT};
use crate::batch::{ShapeInstance, StageFontMetrics, TextRenderConfig};
use crate::fonts::load_stage_font;
use crate::shaders::{GLYPH_FIELD_DERIVED_WGSL, STAGE_SHAPES_WGSL};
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
    let white = screen.push_resolved_style(rgb(255, 255, 255), 0, 0, 0);
    let red_bg = screen.push_resolved_style(screen.default_fg, rgb(220, 30, 30), 0, 0);
    for (col, ch) in "HELLO WORLD".chars().enumerate() {
        let cell = &mut screen.row_mut(0)[col];
        *cell = Cell {
            content: ch as u32,
            style: white,
            ..Cell::BLANK
        };
    }
    for cell in &mut screen.row_mut(2)[0..6] {
        cell.style = red_bg;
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
            floating: false,
            kill_arm_progress: 0.0,
            opacity: 1.0,
            title_bar: Some(&title),
            content: WindowContent::Terminal {
                screen: &screen,
                cell_size: CELL,
                cursor_visible: false,
                cursor_focused: true,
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
            floating: false,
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
            floating: false,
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
            floating: false,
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

mod atlas_lifecycle;
mod debug_and_reload;
mod glyph_cache;
mod gpu_import;
mod render_batch;
mod scene;
mod terminal_sync;
mod terminal_visuals;
mod text_and_gles;
mod textures;
mod unit;
mod window_batch;
