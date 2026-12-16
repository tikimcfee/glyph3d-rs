//! Puts a draw list on the screen, or into PNGs: one `glyph-compose` HUD layer over the
//! background, nothing else.

use std::path::Path;
use std::sync::Arc;

use glam::Vec3;
use glyph_compose::fonts::load_stage_font;
use glyph_compose::{
    ComposeFrame, HudLayerDraw, StageCamera, StageCompositor, StageTarget, STAGE_DEPTH_FORMAT,
};
use glyph_gpu::{create_depth, GpuContext};
use glyph_ui::UiDrawList;
use glyph_wm::{LayerSurfaceId, OutputId, Rect2D};

use crate::nav::Key;
use crate::pages::Tab;
use crate::App;

fn compositor(gpu: &GpuContext, format: wgpu::TextureFormat) -> (StageCompositor, f32) {
    let font = load_stage_font(None).expect("the stage font loads (DejaVu Sans Mono)");
    let aspect = font.aspect;
    (StageCompositor::with_font(gpu, format, Some(font)), aspect)
}

fn render(
    comp: &mut StageCompositor,
    gpu: &GpuContext,
    dl: &UiDrawList,
    target: StageTarget<'_>,
    scale: f32,
    clear: [f32; 4],
) {
    let (w, h) = (target.width as f32 / scale, target.height as f32 / scale);
    let huds = [HudLayerDraw {
        layer_id: LayerSurfaceId(1),
        rect: Rect2D {
            x: 0.0,
            y: 0.0,
            width: w,
            height: h,
        },
        draw_list: dl,
    }];
    let frame = ComposeFrame {
        output_id: OutputId(1),
        camera: StageCamera {
            target: Vec3::new(w * 0.5, -h * 0.5, 0.0),
            ..StageCamera::default()
        },
        clear_color: clear,
        windows: &[],
        hud_layers: &huds,
        drag_hint: None,
        glyph_mode: None,
    };
    comp.render(gpu, target, &frame);
}

pub struct Window {
    gpu: GpuContext,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    depth: wgpu::TextureView,
    comp: StageCompositor,
    aspect: f32,
}

impl Window {
    pub fn new(window: Arc<winit::window::Window>) -> Window {
        let gpu = pollster::block_on(glyph_gpu::init(None));
        let surface = gpu
            .instance
            .create_surface(Arc::clone(&window))
            .expect("a wgpu surface for the window");
        let caps = surface.get_capabilities(&gpu.adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(wgpu::TextureFormat::is_srgb)
            .unwrap_or(caps.formats[0]);
        let size = window.inner_size();
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 2,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
        };
        surface.configure(&gpu.device, &config);
        let depth = create_depth(&gpu.device, STAGE_DEPTH_FORMAT, config.width, config.height);
        let (comp, aspect) = compositor(&gpu, format);
        Window {
            gpu,
            surface,
            config,
            depth,
            comp,
            aspect,
        }
    }

    pub fn aspect(&self) -> f32 {
        self.aspect
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        self.config.width = width.max(1);
        self.config.height = height.max(1);
        self.surface.configure(&self.gpu.device, &self.config);
        self.depth = create_depth(
            &self.gpu.device,
            STAGE_DEPTH_FORMAT,
            self.config.width,
            self.config.height,
        );
    }

    pub fn present(&mut self, dl: &UiDrawList, scale: f32, bg: [f32; 4]) {
        let tex = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(t)
            | wgpu::CurrentSurfaceTexture::Suboptimal(t) => t,
            wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Outdated => {
                self.resize(self.config.width, self.config.height);
                return;
            }
            _ => return,
        };
        let view = tex.texture.create_view(&Default::default());
        let target = StageTarget {
            color_view: &view,
            depth_view: &self.depth,
            color_format: self.config.format,
            width: self.config.width,
            height: self.config.height,
            scale_factor: scale,
        };
        render(&mut self.comp, &self.gpu, dl, target, scale, bg);
        self.gpu.queue.present(tex);
    }
}

/// Draws each page (and the approve confirmation, a host filter and a narrow window, the
/// size of a Stage tile) offscreen into `dir` as PNGs.
pub fn shots(mut app: App, dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let gpu = pollster::block_on(glyph_gpu::init(None));
    let (mut comp, aspect) = compositor(&gpu, SHOT_FORMAT);
    let mut pages: Vec<(String, Vec<Key>, (u32, u32))> = Tab::ALL
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let n = char::from(b'1' + i as u8);
            (
                t.label().to_lowercase(),
                vec![Key::Char(n), Key::Down, Key::Down],
                (1600, 1000),
            )
        })
        .collect();
    let type_wait: Vec<Key> = "/wait".chars().map(Key::Char).collect();
    let approve = [
        vec![Key::Char('1')],
        type_wait,
        vec![Key::Enter, Key::Char('a')],
    ]
    .concat();
    pages.push(("approve".into(), approve, (1600, 1000)));
    let filtered = vec![Key::Escape, Key::Escape, Key::Char('3'), Key::Char('h')];
    pages.push(("filtered".into(), filtered, (1600, 1000)));
    let narrow = vec![
        Key::Char('h'),
        Key::Char('h'),
        Key::Char('h'),
        Key::Char('1'),
    ];
    pages.push(("narrow".into(), narrow, (720, 960)));
    for (name, keys, size) in pages {
        for k in keys {
            app.key(k);
        }
        let dl = app.draw((size.0 as f32, size.1 as f32), aspect);
        let path = dir.join(format!("{name}.png"));
        capture(&gpu, &mut comp, &dl, size, &path, app.palette.bg)?;
        println!("{}", path.display());
    }
    Ok(())
}

const SHOT_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;

fn capture(
    gpu: &GpuContext,
    comp: &mut StageCompositor,
    dl: &UiDrawList,
    (w, h): (u32, u32),
    path: &Path,
    bg: [f32; 4],
) -> Result<(), String> {
    let size = wgpu::Extent3d {
        width: w,
        height: h,
        depth_or_array_layers: 1,
    };
    let tex = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("agent-manager shot"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: SHOT_FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = tex.create_view(&Default::default());
    let depth = create_depth(&gpu.device, STAGE_DEPTH_FORMAT, w, h);
    // Rows of a texture copy are padded to 256 bytes.
    let row = (w * 4).div_ceil(256) * 256;
    let buf = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("agent-manager shot readback"),
        size: u64::from(row * h),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let target = StageTarget {
        color_view: &view,
        depth_view: &depth,
        color_format: SHOT_FORMAT,
        width: w,
        height: h,
        scale_factor: 1.0,
    };
    render(comp, gpu, dl, target, 1.0, bg);
    let mut enc = gpu.device.create_command_encoder(&Default::default());
    enc.copy_texture_to_buffer(
        tex.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buf,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row),
                rows_per_image: Some(h),
            },
        },
        size,
    );
    gpu.queue.submit([enc.finish()]);
    let slice = buf.slice(..);
    slice.map_async(wgpu::MapMode::Read, |_| {});
    gpu.device
        .poll(wgpu::PollType::wait_indefinitely())
        .map_err(|e| format!("gpu wait: {e}"))?;
    let padded = slice
        .get_mapped_range()
        .map_err(|e| format!("map: {e:?}"))?
        .to_vec();
    let pixels: Vec<u8> = padded
        .chunks(row as usize)
        .flat_map(|r| &r[..(w * 4) as usize])
        .copied()
        .collect();
    image::save_buffer(path, &pixels, w, h, image::ExtendedColorType::Rgba8)
        .map_err(|e| format!("{}: {e}", path.display()))
}
