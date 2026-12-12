//! `wgpu` multi-output 3D compositor backend (behind the `wgpu` feature).
//!
//! One [`StageCompositor`] owns everything shared across outputs: the `glyph-font` atlas and
//! its two Slug textures, the three stage shaders, bind group layouts, per-colour-format
//! pipelines, registered slab textures and per-window terminal instance caches. Each
//! [`StageCompositor::render`] call draws one [`ComposeFrame`] into one [`StageTarget`]:
//!
//! 1. **World pass** — colour and reverse-Z depth cleared (`0.0`); an optional floor grid in
//!    perspective; then every window slab in order: backing panel, content (terminal grid,
//!    textured quad with `expect_px` anchoring, `glyph-ui` list or placeholder card), title
//!    bar, focus/urgent frame; then the drag hint.
//! 2. **HUD pass** — colour kept, depth cleared to `0.0` again, `frame.hud_layers` drawn in a
//!    screen-space orthographic projection (top-left origin, `+Y` down), so HUD chrome always
//!    sits on top of the world like a game HUD.
//!
//! Every draw carries its own [`DrawUniform`] slot (view-projection, model, oriented clip
//! box, opacity, flags) in one dynamic-offset uniform buffer.

use std::collections::HashMap;
use std::ops::Range;
use std::time::Duration;

use glam::{Mat4, Vec3};
use glyph_font::{TextureBacking, TextureDirty, TEXTURE_WIDTH, U32S_PER_TEXEL};
use glyph_gpu::gpu::GpuContext;
use glyph_ui::ThemeTokens;
use glyph_wm::{CameraProjection, WindowId};

use crate::batch::{
    clamp_src_rect, floor_grid, floor_model, hud_view_proj, push_ui_rects, slab_model,
    src_rect_coverage, z, CellInstance, DrawUniform, ShapeInstance, StageFont, DRAW_UNIFORM_SIZE,
    FLAG_FORCE_OPAQUE, FLAG_PREMULTIPLIED, FLAG_TEXTURE_SRGB_VALUES,
};
use crate::fonts::load_stage_font;
use crate::frame::{ComposeFrame, SurfaceOverlay, WindowContent, WindowDraw};
use crate::gpu_import;
use crate::shaders::{STAGE_CELLS_WGSL, STAGE_QUAD_WGSL, STAGE_SHAPES_WGSL};

/// Reverse-Z depth format shared by all `glyph-compose` output targets.
pub const STAGE_DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;

/// Colour format [`StageCompositor::render_to_rgba`] renders and reads back.
pub const OFFSCREEN_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;

/// How long a readback waits for the device before treating it as hung.
const READBACK_WAIT: Duration = Duration::from_secs(30);

/// Renders a terminal cache may go undrawn (on every output) before it is dropped.
const TERMINAL_CACHE_IDLE_RENDERS: u64 = 600;

/// Bytes per RGBA32Uint texel.
const BYTES_PER_TEXEL: u32 = U32S_PER_TEXEL * 4;

/// Output render target views supplied by `glyph-host` (one per OS window/monitor).
pub struct StageTarget<'a> {
    pub color_view: &'a wgpu::TextureView,
    pub depth_view: &'a wgpu::TextureView,
    pub color_format: wgpu::TextureFormat,
    pub width: u32,
    pub height: u32,
    pub scale_factor: f32,
}

/// How a registered texture's colour values are encoded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextureEncoding {
    /// Sampling yields linear colour (an `*Srgb` format, or a float target).
    #[default]
    Linear,
    /// A non-sRGB format holding sRGB-encoded values (decoded after sampling).
    SrgbValues,
}

/// What the last [`StageCompositor::render`] did (for tests, HUD diagnostics and perf logs).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ComposeStats {
    /// Draw uniform slots used.
    pub draws: u32,
    /// Shape instances drawn (world + HUD).
    pub shape_instances: u32,
    /// Per-frame cell/glyph instances (UI text, labels), excluding terminals.
    pub cell_instances: u32,
    /// Terminal instance buffers rebuilt and uploaded (a changed `screen.generation`).
    pub terminal_uploads: u32,
    /// Terminal instances drawn.
    pub terminal_instances: u32,
    /// Slug atlas texels uploaded (curves + glyph map).
    pub glyph_texels_uploaded: u64,
    /// `WindowContent::Texture` draws whose `texture_id` was not registered.
    pub missing_textures: u32,
}

/// A vertex/uniform buffer that grows (doubling) to fit what is written to it.
struct GrowBuffer {
    buf: wgpu::Buffer,
    cap: u64,
    usage: wgpu::BufferUsages,
    label: &'static str,
}

impl GrowBuffer {
    fn new(
        device: &wgpu::Device,
        label: &'static str,
        usage: wgpu::BufferUsages,
        cap: u64,
    ) -> Self {
        let usage = usage | wgpu::BufferUsages::COPY_DST;
        let cap = cap.max(256);
        let buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: cap,
            usage,
            mapped_at_creation: false,
        });
        Self {
            buf,
            cap,
            usage,
            label,
        }
    }

    /// Write `bytes` from offset 0, growing first when needed. Returns whether it grew.
    fn write(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, bytes: &[u8]) -> bool {
        let need = bytes.len() as u64;
        let mut grew = false;
        if need > self.cap {
            self.cap = need.next_power_of_two().max(256);
            self.buf = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(self.label),
                size: self.cap,
                usage: self.usage,
                mapped_at_creation: false,
            });
            grew = true;
        }
        if !bytes.is_empty() {
            queue.write_buffer(&self.buf, 0, bytes);
        }
        grew
    }
}

/// One window's cached terminal instances (rebuilt only when its screen changes).
struct TermCache {
    generation: Option<u64>,
    cursor_visible: bool,
    buf: GrowBuffer,
    count: u32,
    last_used: u64,
}

struct RegisteredTexture {
    view: wgpu::TextureView,
    encoding: TextureEncoding,
    force_opaque: bool,
    bind_group: Option<wgpu::BindGroup>,
}

struct OwnedTexture {
    texture: wgpu::Texture,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
    /// Aliases a producer's memory (`import_gpu_surface`): never a CPU upload target.
    imported: bool,
}

/// The atlas's two Slug textures on the GPU and their bind group.
struct GlyphTextures {
    curves: wgpu::Texture,
    glyphmap: wgpu::Texture,
    bind_group: wgpu::BindGroup,
}

struct Pipelines {
    shapes: wgpu::RenderPipeline,
    cells: wgpu::RenderPipeline,
    quad: wgpu::RenderPipeline,
    /// Unclipped popups drawn after all window slabs with depth-write disabled so translucent
    /// shadows/corners never punch depth holes into neighboring windows.
    quad_popup: wgpu::RenderPipeline,
}

/// One recorded draw in a pass.
enum Cmd {
    Shapes { draw: u32, range: Range<u32> },
    Cells { draw: u32, range: Range<u32> },
    Terminal { draw: u32, window: WindowId },
    Quad { draw: u32, texture: u64 },
    PopupQuad { draw: u32, texture: u64 },
}

/// A frame's CPU-side draw list, built before anything is uploaded.
#[derive(Default)]
struct Plan {
    draws: Vec<DrawUniform>,
    shapes: Vec<ShapeInstance>,
    cells: Vec<CellInstance>,
    world: Vec<Cmd>,
    popups: Vec<Cmd>,
    hud: Vec<Cmd>,
}

impl Plan {
    fn push_draw(&mut self, d: DrawUniform) -> u32 {
        self.draws.push(d);
        (self.draws.len() - 1) as u32
    }

    /// Record a shapes draw of whatever `fill` appends (nothing recorded when it appends nothing).
    fn shapes(&mut self, draw: u32, fill: impl FnOnce(&mut Vec<ShapeInstance>)) -> Option<Cmd> {
        let start = self.shapes.len() as u32;
        fill(&mut self.shapes);
        let end = self.shapes.len() as u32;
        (end > start).then_some(Cmd::Shapes {
            draw,
            range: start..end,
        })
    }

    fn cells(&mut self, draw: u32, fill: impl FnOnce(&mut Vec<CellInstance>)) -> Option<Cmd> {
        let start = self.cells.len() as u32;
        fill(&mut self.cells);
        let end = self.cells.len() as u32;
        (end > start).then_some(Cmd::Cells {
            draw,
            range: start..end,
        })
    }
}

/// Multi-output 3D `wgpu` compositor sharing one [`GpuContext`] across 1..N outputs.
pub struct StageCompositor {
    target_format: wgpu::TextureFormat,
    textures: HashMap<u64, RegisteredTexture>,
    owned_textures: HashMap<u64, OwnedTexture>,
    theme: ThemeTokens,
    floor_grid: bool,
    font: Option<StageFont>,
    draw_bgl: wgpu::BindGroupLayout,
    glyph_bgl: wgpu::BindGroupLayout,
    quad_bgl: wgpu::BindGroupLayout,
    shapes_layout: wgpu::PipelineLayout,
    cells_layout: wgpu::PipelineLayout,
    quad_layout: wgpu::PipelineLayout,
    shapes_module: wgpu::ShaderModule,
    cells_module: wgpu::ShaderModule,
    quad_module: wgpu::ShaderModule,
    pipelines: HashMap<wgpu::TextureFormat, Pipelines>,
    sampler: wgpu::Sampler,
    glyphs: GlyphTextures,
    draw_stride: u64,
    draw_buf: GrowBuffer,
    draw_bind_group: wgpu::BindGroup,
    shape_buf: GrowBuffer,
    cell_buf: GrowBuffer,
    terminals: HashMap<WindowId, TermCache>,
    render_index: u64,
    stats: ComposeStats,
    /// The device's DMA-BUF import table, queried on the first GPU import.
    gpu_import_caps: Option<Option<glyph_gpu::DmabufCapabilities>>,
}

impl StageCompositor {
    /// Create a compositor whose default pipelines target `target_format`, loading the bundled
    /// fonts (else a system monospace family; without any font, text is skipped and logged).
    #[must_use]
    pub fn new(gpu: &GpuContext, target_format: wgpu::TextureFormat) -> Self {
        let font = match load_stage_font(None) {
            Ok(f) => Some(f),
            Err(e) => {
                log::error!(
                    "glyph-compose: no font loaded ({e}); text and terminal ink are skipped"
                );
                None
            }
        };
        Self::with_font(gpu, target_format, font)
    }

    /// Create a compositor drawing text with `font` (`None`: no text).
    #[must_use]
    pub fn with_font(
        gpu: &GpuContext,
        target_format: wgpu::TextureFormat,
        mut font: Option<StageFont>,
    ) -> Self {
        let device = &gpu.device;
        let vf = wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT;
        let draw_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("glyph-compose draw bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: vf,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: wgpu::BufferSize::new(DRAW_UNIFORM_SIZE),
                },
                count: None,
            }],
        });
        let uint_tex = |binding: u32| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: vf,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Uint,
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let glyph_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("glyph-compose glyph bgl"),
            entries: &[uint_tex(0), uint_tex(1)],
        });
        let quad_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("glyph-compose quad bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let layout = |label: &str, bgls: &[Option<&wgpu::BindGroupLayout>]| {
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(label),
                bind_group_layouts: bgls,
                immediate_size: 0,
            })
        };
        let shapes_layout = layout("glyph-compose shapes pl", &[Some(&draw_bgl)]);
        let cells_layout = layout(
            "glyph-compose cells pl",
            &[Some(&draw_bgl), Some(&glyph_bgl)],
        );
        let quad_layout = layout("glyph-compose quad pl", &[Some(&draw_bgl), Some(&quad_bgl)]);
        let module = |label: &str, src: &str| {
            device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(label),
                source: wgpu::ShaderSource::Wgsl(src.into()),
            })
        };
        let shapes_module = module("stage_shapes.wgsl", STAGE_SHAPES_WGSL);
        let cells_module = module("stage_cells.wgsl", STAGE_CELLS_WGSL);
        let quad_module = module("stage_quad.wgsl", STAGE_QUAD_WGSL);

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("glyph-compose slab sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let glyphs = {
            if let Some(f) = font.as_mut() {
                // Everything so far goes up in the full upload below.
                let _ = f.atlas.take_dirty();
            }
            let curves = font.as_ref().map(|f| f.atlas.curve_texture());
            let map = font.as_ref().map(|f| f.atlas.glyphmap_texture());
            let curves = create_uint_texture(gpu, "glyph-compose slug curves", curves);
            let glyphmap = create_uint_texture(gpu, "glyph-compose slug glyphmap", map);
            let bind_group = glyph_bind_group(device, &glyph_bgl, &curves, &glyphmap);
            GlyphTextures {
                curves,
                glyphmap,
                bind_group,
            }
        };

        let align = u64::from(device.limits().min_uniform_buffer_offset_alignment).max(1);
        let draw_stride = DRAW_UNIFORM_SIZE.div_ceil(align) * align;
        let draw_buf = GrowBuffer::new(
            device,
            "glyph-compose draws",
            wgpu::BufferUsages::UNIFORM,
            draw_stride * 64,
        );
        let draw_bind_group = draw_bind_group(device, &draw_bgl, &draw_buf.buf);
        let shape_buf = GrowBuffer::new(
            device,
            "glyph-compose shapes",
            wgpu::BufferUsages::VERTEX,
            64 * 1024,
        );
        let cell_buf = GrowBuffer::new(
            device,
            "glyph-compose cells",
            wgpu::BufferUsages::VERTEX,
            64 * 1024,
        );

        let mut me = Self {
            target_format,
            textures: HashMap::new(),
            owned_textures: HashMap::new(),
            theme: ThemeTokens::default(),
            floor_grid: true,
            font,
            draw_bgl,
            glyph_bgl,
            quad_bgl,
            shapes_layout,
            cells_layout,
            quad_layout,
            shapes_module,
            cells_module,
            quad_module,
            pipelines: HashMap::new(),
            sampler,
            glyphs,
            draw_stride,
            draw_buf,
            draw_bind_group,
            shape_buf,
            cell_buf,
            terminals: HashMap::new(),
            render_index: 0,
            stats: ComposeStats::default(),
            gpu_import_caps: None,
        };
        me.ensure_pipelines(device, target_format);
        me
    }

    #[must_use]
    pub fn target_format(&self) -> wgpu::TextureFormat {
        self.target_format
    }

    /// Whether a font loaded (without one, text and terminal ink are skipped).
    #[must_use]
    pub fn has_font(&self) -> bool {
        self.font.is_some()
    }

    /// The compositor's font, for measuring text the same way it is drawn.
    #[must_use]
    pub fn font(&self) -> Option<&StageFont> {
        self.font.as_ref()
    }

    /// Theme tokens used for window panels, frames, placeholders and the drag hint.
    #[must_use]
    pub fn theme(&self) -> &ThemeTokens {
        &self.theme
    }

    pub fn set_theme(&mut self, theme: ThemeTokens) {
        self.theme = theme;
    }

    /// Show or hide the floor grid drawn in perspective mode.
    pub fn set_floor_grid(&mut self, on: bool) {
        self.floor_grid = on;
    }

    /// What the last render did.
    #[must_use]
    pub fn stats(&self) -> ComposeStats {
        self.stats
    }

    /// Number of currently registered external/offscreen GPU textures.
    #[must_use]
    pub fn texture_count(&self) -> usize {
        self.textures.len()
    }

    /// Register or replace an external/offscreen texture view by opaque surface texture id.
    /// The view is sampled as linear colour (see [`Self::register_texture_with_encoding`]).
    pub fn register_texture(&mut self, id: u64, view: wgpu::TextureView) {
        self.register_texture_with_encoding(id, view, TextureEncoding::Linear);
    }

    /// Register or replace a texture view, stating how its values are encoded.
    pub fn register_texture_with_encoding(
        &mut self,
        id: u64,
        view: wgpu::TextureView,
        encoding: TextureEncoding,
    ) {
        self.owned_textures.remove(&id);
        self.textures.insert(
            id,
            RegisteredTexture {
                view,
                encoding,
                force_opaque: false,
                bind_group: None,
            },
        );
    }

    /// Upload a CPU/SHM [`glyph_port::PixelFrame`] into an owned GPU texture registered under `id`.
    ///
    /// Wayland `ARGB8888`/`XRGB8888` frames map directly to `Bgra8UnormSrgb` with zero CPU
    /// channel swizzling; `Xrgb8` sets `FLAG_FORCE_OPAQUE` in `stage_quad.wgsl`.
    pub fn upload_pixel_frame(
        &mut self,
        gpu: &GpuContext,
        id: u64,
        frame: &glyph_port::PixelFrame,
    ) -> bool {
        let max_dim = gpu.device.limits().max_texture_dimension_2d.max(1);
        if frame.width == 0 || frame.height == 0 || frame.width > max_dim || frame.height > max_dim
        {
            return false;
        }
        let min_stride = frame.width.saturating_mul(4);
        if frame.stride < min_stride {
            return false;
        }
        let needed = (frame.stride as usize).saturating_mul(frame.height as usize);
        if frame.data.len() < needed {
            return false;
        }
        let force_opaque = frame.format == glyph_port::PixelFormat::Xrgb8;
        // Premultiplied translucent sRGB frames cannot use hardware `*UnormSrgb` decode
        // because hardware computes `decode(c * a)` instead of `decode(c) * a`. Upload as
        // linear `*Unorm` and let `stage_quad.wgsl` unpremultiply -> sRGB decode -> re-premultiply.
        let use_shader_premul_srgb = frame.premultiplied && !force_opaque;
        let (format, encoding) = match (frame.format, use_shader_premul_srgb) {
            (glyph_port::PixelFormat::Rgba8, true) => {
                (wgpu::TextureFormat::Rgba8Unorm, TextureEncoding::SrgbValues)
            }
            (glyph_port::PixelFormat::Bgra8 | glyph_port::PixelFormat::Xrgb8, true) => {
                (wgpu::TextureFormat::Bgra8Unorm, TextureEncoding::SrgbValues)
            }
            (glyph_port::PixelFormat::Rgba8, false) => {
                (wgpu::TextureFormat::Rgba8UnormSrgb, TextureEncoding::Linear)
            }
            (glyph_port::PixelFormat::Bgra8 | glyph_port::PixelFormat::Xrgb8, false) => {
                (wgpu::TextureFormat::Bgra8UnormSrgb, TextureEncoding::Linear)
            }
        };
        let needs_alloc = self.owned_textures.get(&id).is_none_or(|o| {
            o.imported || o.width != frame.width || o.height != frame.height || o.format != format
        });
        if needs_alloc {
            let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("glyph-compose uploaded pixel surface"),
                size: wgpu::Extent3d {
                    width: frame.width,
                    height: frame.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            self.owned_textures.insert(
                id,
                OwnedTexture {
                    texture,
                    width: frame.width,
                    height: frame.height,
                    format,
                    imported: false,
                },
            );
            self.textures.insert(
                id,
                RegisteredTexture {
                    view,
                    encoding,
                    force_opaque,
                    bind_group: None,
                },
            );
        } else if let Some(reg) = self.textures.get_mut(&id) {
            reg.encoding = encoding;
            reg.force_opaque = force_opaque;
        }

        if let Some(owned) = self.owned_textures.get(&id) {
            gpu.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &owned.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &frame.data[..needed],
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(frame.stride),
                    rows_per_image: Some(frame.height),
                },
                wgpu::Extent3d {
                    width: frame.width,
                    height: frame.height,
                    depth_or_array_layers: 1,
                },
            );
            return true;
        }
        false
    }

    /// Query Linux Vulkan DMA-BUF single-plane capabilities for advertising to Wayland clients.
    #[must_use]
    pub fn dmabuf_capabilities(gpu: &GpuContext) -> Option<glyph_gpu::DmabufCapabilities> {
        glyph_gpu::query_dmabuf_capabilities(gpu)
    }

    /// Import a platform-native zero-copy GPU surface handle (Linux DMA-BUF or macOS `IOSurface`)
    /// and register it under `id` without copying pixels through the CPU.
    pub fn import_gpu_surface(
        &mut self,
        gpu: &GpuContext,
        id: u64,
        handle: glyph_port::GpuSurfaceHandle,
    ) -> Result<(), String> {
        let caps = self
            .gpu_import_caps
            .get_or_insert_with(|| glyph_gpu::query_dmabuf_capabilities(gpu));
        let imported = gpu_import::import_handle(gpu, handle, caps.as_ref())?;
        let view = imported
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        self.owned_textures.insert(
            id,
            OwnedTexture {
                texture: imported.texture,
                width: imported.width,
                height: imported.height,
                format: imported.format,
                imported: true,
            },
        );
        self.textures.insert(
            id,
            RegisteredTexture {
                view,
                encoding: imported.encoding,
                force_opaque: imported.force_opaque,
                bind_group: None,
            },
        );
        Ok(())
    }

    /// Remove a previously registered texture view.
    pub fn unregister_texture(&mut self, id: u64) {
        self.owned_textures.remove(&id);
        self.textures.remove(&id);
    }

    /// Drop a closed window's cached GPU state (its terminal instance buffer).
    pub fn forget_window(&mut self, id: WindowId) {
        self.terminals.remove(&id);
    }

    fn ensure_pipelines(&mut self, device: &wgpu::Device, format: wgpu::TextureFormat) {
        if self.pipelines.contains_key(&format) {
            return;
        }
        let shape_attrs = wgpu::vertex_attr_array![
            0 => Float32x4, 1 => Float32x4, 2 => Float32x4, 3 => Float32x4, 4 => Uint32
        ];
        let cell_attrs = wgpu::vertex_attr_array![
            0 => Float32x4, 1 => Uint32, 2 => Uint32, 3 => Uint32, 4 => Float32
        ];
        let shapes = build_pipeline(
            device,
            "glyph-compose shapes",
            &self.shapes_layout,
            &self.shapes_module,
            ("vs_shape", "fs_shape"),
            Some(wgpu::VertexBufferLayout {
                array_stride: std::mem::size_of::<ShapeInstance>() as u64,
                step_mode: wgpu::VertexStepMode::Instance,
                attributes: &shape_attrs,
            }),
            format,
            true,
        );
        let cells = build_pipeline(
            device,
            "glyph-compose cells",
            &self.cells_layout,
            &self.cells_module,
            ("vs_cell", "fs_cell"),
            Some(wgpu::VertexBufferLayout {
                array_stride: std::mem::size_of::<CellInstance>() as u64,
                step_mode: wgpu::VertexStepMode::Instance,
                attributes: &cell_attrs,
            }),
            format,
            true,
        );
        let quad = build_pipeline(
            device,
            "glyph-compose quad",
            &self.quad_layout,
            &self.quad_module,
            ("vs_quad", "fs_quad"),
            None,
            format,
            true,
        );
        let quad_popup = build_pipeline(
            device,
            "glyph-compose quad popup",
            &self.quad_layout,
            &self.quad_module,
            ("vs_quad", "fs_quad"),
            None,
            format,
            false,
        );
        self.pipelines.insert(
            format,
            Pipelines {
                shapes,
                cells,
                quad,
                quad_popup,
            },
        );
    }

    /// Render one [`ComposeFrame`] into `target`.
    pub fn render(&mut self, gpu: &GpuContext, target: StageTarget<'_>, frame: &ComposeFrame<'_>) {
        self.render_index += 1;
        self.stats = ComposeStats::default();
        self.ensure_pipelines(&gpu.device, target.color_format);
        let target_srgb = target.color_format.is_srgb();
        let scale = if target.scale_factor > 0.0 {
            target.scale_factor
        } else {
            1.0
        };
        let viewport = (target.width as f32 / scale, target.height as f32 / scale);

        let plan = self.plan(gpu, frame, viewport, target_srgb);
        self.sync_glyphs(gpu);
        self.upload(gpu, &plan);
        self.prepare_textures(&gpu.device, &plan);

        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("glyph-compose-frame"),
            });
        let clear = clear_color(frame.clear_color, target_srgb);
        self.encode_pass(
            &mut encoder,
            &target,
            "glyph-compose world",
            wgpu::LoadOp::Clear(clear),
            &plan.world,
        );
        self.encode_pass(
            &mut encoder,
            &target,
            "glyph-compose hud",
            wgpu::LoadOp::Load,
            &plan.hud,
        );
        gpu.queue.submit(std::iter::once(encoder.finish()));

        let now = self.render_index;
        self.terminals
            .retain(|_, t| now.saturating_sub(t.last_used) <= TERMINAL_CACHE_IDLE_RENDERS);
    }

    /// Render `frame` offscreen at `width`×`height` (scale factor 1) and read back tightly packed
    /// sRGB RGBA8 rows, top row first. For deterministic GPU tests and captures.
    ///
    /// # Panics
    /// When the device does not finish within 30 s or the readback map fails.
    #[must_use]
    pub fn render_to_rgba(
        &mut self,
        gpu: &GpuContext,
        width: u32,
        height: u32,
        frame: &ComposeFrame<'_>,
    ) -> Vec<u8> {
        let (width, height) = (width.max(1), height.max(1));
        let device = &gpu.device;
        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let color = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("glyph-compose offscreen color"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: OFFSCREEN_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let color_view = color.create_view(&Default::default());
        let depth_view = glyph_gpu::create_depth(device, STAGE_DEPTH_FORMAT, width, height);
        self.render(
            gpu,
            StageTarget {
                color_view: &color_view,
                depth_view: &depth_view,
                color_format: OFFSCREEN_FORMAT,
                width,
                height,
                scale_factor: 1.0,
            },
            frame,
        );

        let unpadded = width * 4;
        let padded = unpadded.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
            * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("glyph-compose readback"),
            size: u64::from(padded) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("glyph-compose readback"),
        });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &color,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded),
                    rows_per_image: Some(height),
                },
            },
            size,
        );
        let submission = gpu.queue.submit(std::iter::once(encoder.finish()));

        let slice = readback.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        match device.poll(wgpu::PollType::Wait {
            submission_index: Some(submission),
            timeout: Some(READBACK_WAIT),
        }) {
            Ok(_) => {}
            Err(e) => panic!("glyph-compose readback: GPU wait failed: {e}"),
        }
        match rx.recv_timeout(READBACK_WAIT) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => panic!("glyph-compose readback map failed: {e}"),
            Err(e) => panic!("glyph-compose readback map callback never ran: {e}"),
        }
        let data = slice
            .get_mapped_range()
            .expect("glyph-compose readback is mapped");
        let mut pixels = Vec::with_capacity((unpadded * height) as usize);
        for row in 0..height {
            let start = (row * padded) as usize;
            pixels.extend_from_slice(&data[start..start + unpadded as usize]);
        }
        drop(data);
        readback.unmap();
        pixels
    }

    // ── Planning ────────────────────────────────────────────────────────────

    fn plan(
        &mut self,
        gpu: &GpuContext,
        frame: &ComposeFrame<'_>,
        viewport: (f32, f32),
        target_srgb: bool,
    ) -> Plan {
        let mut plan = Plan::default();
        let view_proj = frame.camera.view_proj(viewport);

        if self.floor_grid && frame.camera.projection == CameraProjection::Perspective {
            let floor_y = frame
                .windows
                .iter()
                .map(|w| {
                    w.transform
                        .transform_point(Vec3::new(0.0, -w.bounds.height, 0.0))
                        .y
                        .min(w.transform.translation.y)
                })
                .fold(frame.camera.target.y - 400.0, f32::min)
                - 60.0;
            let d = plan.push_draw(DrawUniform::new(
                view_proj,
                floor_model(frame.camera.target.x, floor_y, frame.camera.target.z),
                None,
                1.0,
                0.0,
                target_srgb,
            ));
            let accent = self.theme.border_subtle.0;
            if let Some(c) = plan.shapes(d, |out| {
                out.push(floor_grid(
                    6000.0,
                    100.0,
                    2.0,
                    [accent[0], accent[1], accent[2], 0.5],
                ));
            }) {
                plan.world.push(c);
            }
        }

        for w in frame.windows {
            self.plan_window(gpu, &mut plan, view_proj, w, target_srgb);
        }
        // Unclipped popups draw AFTER all window slabs (with depth-write disabled) so
        // translucent popup shadows/corners blend over neighboring windows without depth holes.
        plan.world.append(&mut plan.popups);

        if let Some(hint) = frame.drag_hint {
            let model = Mat4::from_translation(Vec3::new(0.0, 0.0, frame.camera.target.z))
                * Mat4::from_scale(Vec3::new(1.0, -1.0, 1.0));
            let d = plan.push_draw(DrawUniform::new(
                view_proj,
                model,
                None,
                1.0,
                24.0,
                target_srgb,
            ));
            let accent = self.theme.accent.0;
            let radius = self.theme.radius_md;
            if let Some(c) = plan.shapes(d, |out| {
                out.push(ShapeInstance::new(
                    [hint.x, hint.y, hint.width, hint.height],
                    [accent[0], accent[1], accent[2], 0.12],
                    [accent[0], accent[1], accent[2], 0.9],
                    2.0,
                    radius,
                    0.0,
                ));
            }) {
                plan.world.push(c);
            }
        }

        let hud_vp = hud_view_proj(viewport);
        for (i, layer) in frame.hud_layers.iter().enumerate() {
            let model = Mat4::from_translation(Vec3::new(layer.rect.x, layer.rect.y, 0.0));
            let d = plan.push_draw(DrawUniform::new(
                hud_vp,
                model,
                None,
                1.0,
                i as f32,
                target_srgb,
            ));
            if let Some(c) =
                plan.shapes(d, |out| push_ui_rects(layer.draw_list, 0.0, 0.0, 0.0, out))
            {
                plan.hud.push(c);
            }
            if let Some(font) = self.font.as_mut() {
                if let Some(c) = plan.cells(d, |out| {
                    font.push_ui_texts(layer.draw_list, 0.0, 0.0, 0.0, out)
                }) {
                    plan.hud.push(c);
                }
            }
        }

        self.stats.draws = plan.draws.len() as u32;
        self.stats.shape_instances = plan.shapes.len() as u32;
        self.stats.cell_instances = plan.cells.len() as u32;
        plan
    }

    fn plan_window(
        &mut self,
        gpu: &GpuContext,
        plan: &mut Plan,
        view_proj: Mat4,
        w: &WindowDraw<'_>,
        target_srgb: bool,
    ) {
        let model = slab_model(w.transform);
        let clip = w.clip.as_ref();
        let opacity = w.opacity.clamp(0.0, 1.0);
        let base = DrawUniform::new(view_proj, model, clip, opacity, 0.0, target_srgb);
        let d = plan.push_draw(base);
        let theme = &self.theme;
        let (bw, bh) = (w.bounds.width, w.bounds.height);
        let content = w.content_rect();
        let crect = [content.x, content.y, content.width, content.height];

        // Backing panel, content shapes and title-bar rects.
        let panel_fill = match &w.content {
            WindowContent::Terminal { screen, .. } => unpack_rgba(screen.default_bg | 0xFF00_0000),
            _ => theme.bg_panel.0,
        };
        let radius = theme.radius_md;
        let shapes = plan.shapes(d, |out| {
            out.push(ShapeInstance::new(
                [0.0, 0.0, bw, bh],
                panel_fill,
                [0.0; 4],
                0.0,
                radius,
                z::PANEL,
            ));
            match &w.content {
                WindowContent::Ui(list) => {
                    push_ui_rects(list, content.x, content.y, z::CONTENT, out);
                }
                WindowContent::Placeholder { color, .. } => {
                    let r = content.inset(theme.spacing);
                    out.push(ShapeInstance::new(
                        [r.x, r.y, r.width, r.height],
                        *color,
                        theme.border_subtle.0,
                        1.0,
                        theme.radius_md,
                        z::CONTENT,
                    ));
                }
                _ => {}
            }
            if let Some(title) = w.title_bar {
                push_ui_rects(title, 0.0, 0.0, z::TITLE, out);
            }
        });
        plan.world.extend(shapes);

        // Below-parent clipped subsurfaces (z_order < 0), sorted by z_order and distributed
        // across the `[z::CONTENT + 0.002, z::CONTENT + 0.008]` band so >9 layers never z-fight.
        let mut below: Vec<&SurfaceOverlay> = w
            .overlays
            .iter()
            .filter(|o| o.clipped_to_parent && o.z_order < 0)
            .collect();
        below.sort_by_key(|o| o.z_order);
        let below_count = below.len().max(1) as f32;
        for (below_rank, ov) in below.into_iter().enumerate() {
            push_overlay_quad(
                &self.textures,
                &mut self.stats.missing_textures,
                plan,
                &base,
                content,
                ov,
                z::CONTENT + 0.002 + (below_rank as f32 + 1.0) / (below_count + 1.0) * 0.006,
                false,
            );
        }

        // Content that draws with its own uniform.
        match &w.content {
            WindowContent::Terminal {
                screen,
                cell_size,
                cursor_visible,
            } => {
                if let Some(font) = self.font.as_mut() {
                    let cache = self.terminals.entry(w.id).or_insert_with(|| TermCache {
                        generation: None,
                        cursor_visible: *cursor_visible,
                        buf: GrowBuffer::new(
                            &gpu.device,
                            "glyph-compose terminal cells",
                            wgpu::BufferUsages::VERTEX,
                            16 * 1024,
                        ),
                        count: 0,
                        last_used: 0,
                    });
                    cache.last_used = self.render_index;
                    if cache.generation != Some(screen.generation)
                        || cache.cursor_visible != *cursor_visible
                    {
                        let mut cells = Vec::with_capacity(
                            usize::from(screen.cols) * usize::from(screen.rows) * 2 + 4,
                        );
                        font.build_terminal(screen, *cursor_visible, &mut cells);
                        cache
                            .buf
                            .write(&gpu.device, &gpu.queue, bytemuck::cast_slice(&cells));
                        cache.count = cells.len() as u32;
                        cache.generation = Some(screen.generation);
                        cache.cursor_visible = *cursor_visible;
                        self.stats.terminal_uploads += 1;
                    }
                    self.stats.terminal_instances += cache.count;
                    let mut t = base;
                    t.rect = [content.x, content.y, 0.0, 0.0];
                    t.aux = [cell_size.0.max(0.0), cell_size.1.max(0.0), 0.0, 0.0];
                    t.params[1] = z::CONTENT;
                    let td = plan.push_draw(t);
                    plan.world.push(Cmd::Terminal {
                        draw: td,
                        window: w.id,
                    });
                }
            }
            WindowContent::Texture {
                texture_id,
                size_px,
                expect_px,
                premultiplied,
                src_rect,
            } => {
                if let Some(tex) = self.textures.get(texture_id) {
                    let mut q = base;
                    q.rect = crect;
                    q.aux = [
                        size_px.0 as f32,
                        size_px.1 as f32,
                        expect_px.0 as f32,
                        expect_px.1 as f32,
                    ];
                    // A source crop is anchored top-left and covers `src.wh / expect_px` of the
                    // content rect (`expect_px` counts texels at the crop's scale); when a stale
                    // pre-resize frame is larger than `expect_px`, trim the crop to `expect_px` so
                    // it crops 1:1 from the top-left instead of squashing into the smaller rect.
                    if let Some(src) = src_rect.and_then(|r| clamp_src_rect(r, *size_px)) {
                        let mut clipped = src;
                        if expect_px.0 > 0 {
                            clipped[2] = clipped[2].min(expect_px.0 as f32);
                        }
                        if expect_px.1 > 0 {
                            clipped[3] = clipped[3].min(expect_px.1 as f32);
                        }
                        let cover = src_rect_coverage(clipped, *expect_px);
                        q.rect[2] *= cover[0];
                        q.rect[3] *= cover[1];
                        q.set_src_rect(clipped);
                    }
                    q.color = theme.bg_panel.0;
                    q.params[1] = z::CONTENT + 0.01;
                    if tex.encoding == TextureEncoding::SrgbValues {
                        q.add_flags(FLAG_TEXTURE_SRGB_VALUES);
                    }
                    if *premultiplied {
                        q.add_flags(FLAG_PREMULTIPLIED);
                    }
                    if tex.force_opaque {
                        q.add_flags(FLAG_FORCE_OPAQUE);
                    }
                    let qd = plan.push_draw(q);
                    plan.world.push(Cmd::Quad {
                        draw: qd,
                        texture: *texture_id,
                    });
                } else {
                    self.stats.missing_textures += 1;
                    log::debug!("glyph-compose: texture {texture_id} not registered");
                }
            }
            WindowContent::Ui(_) | WindowContent::Placeholder { .. } => {}
        }

        // Above-parent clipped subsurfaces (z_order >= 0), sorted by z_order.
        let mut above: Vec<&SurfaceOverlay> = w
            .overlays
            .iter()
            .filter(|o| o.clipped_to_parent && o.z_order >= 0)
            .collect();
        above.sort_by_key(|o| o.z_order);
        let above_count = above.len().max(1) as f32;
        for (above_rank, ov) in above.into_iter().enumerate() {
            push_overlay_quad(
                &self.textures,
                &mut self.stats.missing_textures,
                plan,
                &base,
                content,
                ov,
                z::CONTENT + 0.02 + (above_rank as f32 + 1.0) / (above_count + 1.0) * 0.35,
                false,
            );
        }

        // Text on the slab: content texts, placeholder label, title-bar texts.
        if let Some(font) = self.font.as_mut() {
            let text_color = theme.text_primary.0;
            let font_px = theme.font_px;
            let texts = plan.cells(d, |out| {
                match &w.content {
                    WindowContent::Ui(list) => {
                        font.push_ui_texts(list, content.x, content.y, z::CONTENT, out);
                    }
                    WindowContent::Placeholder { label, .. } => {
                        let c = content.center();
                        let tw = font.measure(label, font_px).min(content.width);
                        font.push_text(
                            label,
                            c.x - 0.5 * tw,
                            c.y - 0.5 * font_px,
                            font_px,
                            text_color,
                            Some(content.width),
                            z::CONTENT + z::UI_TEXT_BIAS + 0.01,
                            out,
                        );
                    }
                    _ => {}
                }
                if let Some(title) = w.title_bar {
                    font.push_ui_texts(title, 0.0, 0.0, z::TITLE, out);
                }
            });
            plan.world.extend(texts);
        }

        // Focus / urgent frame above everything on the slab.
        let (frame_color, frame_width) = if w.urgent {
            (theme.border_urgent.0, theme.border_width.max(1.0) * 2.0)
        } else if w.focused {
            (theme.border_focused.0, theme.border_width.max(1.0) * 2.0)
        } else {
            (theme.border_subtle.0, theme.border_width.max(1.0))
        };
        let frame = plan.shapes(d, |out| {
            out.push(ShapeInstance::new(
                [0.0, 0.0, bw, bh],
                [0.0; 4],
                frame_color,
                frame_width,
                radius,
                z::FRAME,
            ));
        });
        plan.world.extend(frame);

        // Unclipped popups (`xdg_popup`) float above all window slabs; deferred into `plan.popups`.
        let unclipped_base = DrawUniform::new(view_proj, model, None, opacity, 0.0, target_srgb);
        let mut popups: Vec<&SurfaceOverlay> =
            w.overlays.iter().filter(|o| !o.clipped_to_parent).collect();
        popups.sort_by_key(|o| o.z_order);
        for (popup_rank, ov) in popups.into_iter().enumerate() {
            push_overlay_quad(
                &self.textures,
                &mut self.stats.missing_textures,
                plan,
                &unclipped_base,
                content,
                ov,
                z::FRAME + 16.0 + popup_rank as f32 * 0.25,
                true,
            );
        }
    }

    // ── GPU sync and encoding ───────────────────────────────────────────────

    /// Upload whatever the atlas encoded since the last sync (regrowing textures it outgrew).
    fn sync_glyphs(&mut self, gpu: &GpuContext) {
        let Some(font) = self.font.as_mut() else {
            return;
        };
        let dirty = font.atlas.take_dirty();
        if !dirty.curves.is_dirty() && !dirty.glyphmap.is_dirty() {
            return;
        }
        let mut rebind = false;
        let mut texels = 0;
        texels += sync_texture(
            gpu,
            "glyph-compose slug curves",
            &dirty.curves,
            font.atlas.curve_texture(),
            &mut self.glyphs.curves,
            &mut rebind,
        );
        texels += sync_texture(
            gpu,
            "glyph-compose slug glyphmap",
            &dirty.glyphmap,
            font.atlas.glyphmap_texture(),
            &mut self.glyphs.glyphmap,
            &mut rebind,
        );
        if rebind {
            self.glyphs.bind_group = glyph_bind_group(
                &gpu.device,
                &self.glyph_bgl,
                &self.glyphs.curves,
                &self.glyphs.glyphmap,
            );
        }
        self.stats.glyph_texels_uploaded = texels;
    }

    fn upload(&mut self, gpu: &GpuContext, plan: &Plan) {
        let stride = self.draw_stride as usize;
        let mut bytes = vec![0u8; plan.draws.len().max(1) * stride];
        for (i, d) in plan.draws.iter().enumerate() {
            bytes[i * stride..i * stride + DRAW_UNIFORM_SIZE as usize]
                .copy_from_slice(bytemuck::bytes_of(d));
        }
        if self.draw_buf.write(&gpu.device, &gpu.queue, &bytes) {
            self.draw_bind_group = draw_bind_group(&gpu.device, &self.draw_bgl, &self.draw_buf.buf);
        }
        self.shape_buf
            .write(&gpu.device, &gpu.queue, bytemuck::cast_slice(&plan.shapes));
        self.cell_buf
            .write(&gpu.device, &gpu.queue, bytemuck::cast_slice(&plan.cells));
    }

    fn prepare_textures(&mut self, device: &wgpu::Device, plan: &Plan) {
        for cmd in &plan.world {
            if let Cmd::Quad { texture, .. } | Cmd::PopupQuad { texture, .. } = cmd {
                if let Some(t) = self.textures.get_mut(texture) {
                    if t.bind_group.is_none() {
                        t.bind_group = Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
                            label: Some("glyph-compose slab texture bg"),
                            layout: &self.quad_bgl,
                            entries: &[
                                wgpu::BindGroupEntry {
                                    binding: 0,
                                    resource: wgpu::BindingResource::TextureView(&t.view),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 1,
                                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                                },
                            ],
                        }));
                    }
                }
            }
        }
    }

    fn encode_pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        target: &StageTarget<'_>,
        label: &str,
        color_load: wgpu::LoadOp<wgpu::Color>,
        cmds: &[Cmd],
    ) {
        let pipes = &self.pipelines[&target.color_format];
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some(label),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target.color_view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: color_load,
                    store: wgpu::StoreOp::Store,
                },
                depth_slice: None,
            })],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: target.depth_view,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Clear(0.0),
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        let offset = |draw: u32| (u64::from(draw) * self.draw_stride) as u32;
        for cmd in cmds {
            match cmd {
                Cmd::Shapes { draw, range } => {
                    pass.set_pipeline(&pipes.shapes);
                    pass.set_bind_group(0, &self.draw_bind_group, &[offset(*draw)]);
                    pass.set_vertex_buffer(0, self.shape_buf.buf.slice(..));
                    pass.draw(0..6, range.clone());
                }
                Cmd::Cells { draw, range } => {
                    pass.set_pipeline(&pipes.cells);
                    pass.set_bind_group(0, &self.draw_bind_group, &[offset(*draw)]);
                    pass.set_bind_group(1, &self.glyphs.bind_group, &[]);
                    pass.set_vertex_buffer(0, self.cell_buf.buf.slice(..));
                    pass.draw(0..6, range.clone());
                }
                Cmd::Terminal { draw, window } => {
                    let Some(t) = self.terminals.get(window) else {
                        continue;
                    };
                    if t.count == 0 {
                        continue;
                    }
                    pass.set_pipeline(&pipes.cells);
                    pass.set_bind_group(0, &self.draw_bind_group, &[offset(*draw)]);
                    pass.set_bind_group(1, &self.glyphs.bind_group, &[]);
                    pass.set_vertex_buffer(0, t.buf.buf.slice(..));
                    pass.draw(0..6, 0..t.count);
                }
                Cmd::Quad { draw, texture } => {
                    let Some(bg) = self
                        .textures
                        .get(texture)
                        .and_then(|t| t.bind_group.as_ref())
                    else {
                        continue;
                    };
                    pass.set_pipeline(&pipes.quad);
                    pass.set_bind_group(0, &self.draw_bind_group, &[offset(*draw)]);
                    pass.set_bind_group(1, bg, &[]);
                    pass.draw(0..6, 0..1);
                }
                Cmd::PopupQuad { draw, texture } => {
                    let Some(bg) = self
                        .textures
                        .get(texture)
                        .and_then(|t| t.bind_group.as_ref())
                    else {
                        continue;
                    };
                    pass.set_pipeline(&pipes.quad_popup);
                    pass.set_bind_group(0, &self.draw_bind_group, &[offset(*draw)]);
                    pass.set_bind_group(1, bg, &[]);
                    pass.draw(0..6, 0..1);
                }
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared pipeline factory parameterized by shader entrypoints, layout, format and depth write"
)]
fn build_pipeline(
    device: &wgpu::Device,
    label: &str,
    layout: &wgpu::PipelineLayout,
    module: &wgpu::ShaderModule,
    (vs, fs): (&str, &str),
    instance: Option<wgpu::VertexBufferLayout<'_>>,
    format: wgpu::TextureFormat,
    depth_write: bool,
) -> wgpu::RenderPipeline {
    let buffers: Vec<Option<wgpu::VertexBufferLayout<'_>>> =
        instance.into_iter().map(Some).collect();
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module,
            entry_point: Some(vs),
            compilation_options: Default::default(),
            buffers: &buffers,
        },
        fragment: Some(wgpu::FragmentState {
            module,
            entry_point: Some(fs),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            cull_mode: None,
            ..Default::default()
        },
        depth_stencil: Some(wgpu::DepthStencilState {
            format: STAGE_DEPTH_FORMAT,
            depth_write_enabled: Some(depth_write),
            depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
            stencil: Default::default(),
            bias: Default::default(),
        }),
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    })
}

fn draw_bind_group(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    buf: &wgpu::Buffer,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("glyph-compose draw bg"),
        layout,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                buffer: buf,
                offset: 0,
                size: wgpu::BufferSize::new(DRAW_UNIFORM_SIZE),
            }),
        }],
    })
}

fn glyph_bind_group(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    curves: &wgpu::Texture,
    glyphmap: &wgpu::Texture,
) -> wgpu::BindGroup {
    let cv = curves.create_view(&Default::default());
    let mv = glyphmap.create_view(&Default::default());
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("glyph-compose glyph bg"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&mv),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(&cv),
            },
        ],
    })
}

/// Create an RGBA32Uint Slug texture sized to `backing` and upload it whole (a one-row zero
/// texture when there is no font).
fn create_uint_texture(
    gpu: &GpuContext,
    label: &str,
    backing: Option<TextureBacking<'_>>,
) -> wgpu::Texture {
    let (width, height) = backing
        .as_ref()
        .map_or((TEXTURE_WIDTH, 1), |b| (b.width, b.height));
    let tex = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba32Uint,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    if let Some(b) = backing {
        write_texels(gpu, &tex, &b, 0, 0, b.width, b.height);
    }
    tex
}

/// Write the `width`×`height` texel block at `(x, y)` of `backing` into `tex`.
fn write_texels(
    gpu: &GpuContext,
    tex: &wgpu::Texture,
    backing: &TextureBacking<'_>,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
) {
    // Dirty rects are single partial rows or full-width row spans: one contiguous slice.
    let start = ((y * backing.width + x) * U32S_PER_TEXEL) as usize;
    let end = start + (width * height * U32S_PER_TEXEL) as usize;
    gpu.queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: tex,
            mip_level: 0,
            origin: wgpu::Origin3d { x, y, z: 0 },
            aspect: wgpu::TextureAspect::All,
        },
        bytemuck::cast_slice(&backing.data[start..end]),
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width * BYTES_PER_TEXEL),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
}

/// Bring one Slug texture up to date with its atlas backing. Returns texels uploaded.
fn sync_texture(
    gpu: &GpuContext,
    label: &str,
    dirty: &TextureDirty,
    backing: TextureBacking<'_>,
    tex: &mut wgpu::Texture,
    rebind: &mut bool,
) -> u64 {
    let size = tex.size();
    if dirty.grew || size.width != backing.width || size.height != backing.height {
        *tex = create_uint_texture(gpu, label, Some(backing));
        *rebind = true;
        return u64::from(backing.width) * u64::from(backing.height);
    }
    let mut texels = 0;
    for r in dirty.rects() {
        debug_assert!(r.height == 1 || (r.x == 0 && r.width == backing.width));
        write_texels(gpu, tex, &backing, r.x, r.y, r.width, r.height);
        texels += u64::from(r.width) * u64::from(r.height);
    }
    texels
}

/// The clear colour: `frame.clear_color` is sRGB; an sRGB target clears in linear.
fn clear_color(c: [f32; 4], target_srgb: bool) -> wgpu::Color {
    let ch = |v: f32| {
        let v = f64::from(v.clamp(0.0, 1.0));
        if !target_srgb {
            v
        } else if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    wgpu::Color {
        r: ch(c[0]),
        g: ch(c[1]),
        b: ch(c[2]),
        a: f64::from(c[3].clamp(0.0, 1.0)),
    }
}

/// Unpack a `term_cells::rgba` colour into `[0, 1]` floats.
fn unpack_rgba(c: u32) -> [f32; 4] {
    let ch = |s: u32| ((c >> s) & 0xFF) as f32 / 255.0;
    [ch(0), ch(8), ch(16), ch(24)]
}

/// Record one child subsurface or popup textured quad into `plan`.
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper recording one overlay quad draw into plan.world or plan.popups"
)]
fn push_overlay_quad(
    textures: &HashMap<u64, RegisteredTexture>,
    missing_textures: &mut u32,
    plan: &mut Plan,
    base: &DrawUniform,
    content: glyph_wm::Rect2D,
    ov: &SurfaceOverlay,
    z_layer: f32,
    popup: bool,
) {
    if ov.size.0 <= 0.0 || ov.size.1 <= 0.0 || ov.size_px.0 == 0 || ov.size_px.1 == 0 {
        return;
    }
    let Some(tex) = textures.get(&ov.texture_id) else {
        *missing_textures += 1;
        log::debug!(
            "glyph-compose: overlay texture {} not registered",
            ov.texture_id
        );
        return;
    };
    let mut q = *base;
    q.rect = [
        content.x + ov.offset.0,
        content.y + ov.offset.1,
        ov.size.0,
        ov.size.1,
    ];
    q.aux = [
        ov.size_px.0 as f32,
        ov.size_px.1 as f32,
        ov.size_px.0 as f32,
        ov.size_px.1 as f32,
    ];
    // A source crop is stretched across the overlay's logical size (`wp_viewport` destination).
    if let Some(src) = ov.src_rect.and_then(|r| clamp_src_rect(r, ov.size_px)) {
        q.set_src_rect(src);
    }
    q.color = [0.0, 0.0, 0.0, 0.0];
    q.params[1] = z_layer;
    if tex.encoding == TextureEncoding::SrgbValues {
        q.add_flags(FLAG_TEXTURE_SRGB_VALUES);
    }
    if ov.premultiplied {
        q.add_flags(FLAG_PREMULTIPLIED);
    }
    if tex.force_opaque {
        q.add_flags(FLAG_FORCE_OPAQUE);
    }
    let qd = plan.push_draw(q);
    if popup {
        plan.popups.push(Cmd::PopupQuad {
            draw: qd,
            texture: ov.texture_id,
        });
    } else {
        plan.world.push(Cmd::Quad {
            draw: qd,
            texture: ov.texture_id,
        });
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod unit {
    use super::*;
    use crate::batch::pack_rgba;

    #[test]
    fn unpack_inverts_pack() {
        let c = [0.2, 0.4, 0.6, 1.0];
        let u = unpack_rgba(pack_rgba(c));
        for i in 0..4 {
            assert!((u[i] - c[i]).abs() < 1.0 / 255.0);
        }
    }

    #[test]
    fn clear_colour_decodes_srgb_only_for_srgb_targets() {
        let lin = clear_color([0.5, 0.5, 0.5, 1.0], true);
        assert!((lin.r - 0.214_041).abs() < 1e-5, "{}", lin.r);
        let raw = clear_color([0.5, 0.5, 0.5, 1.0], false);
        assert!((raw.r - 0.5).abs() < 1e-9);
    }
}
