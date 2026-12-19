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
//!
//! Live introspection: [`StageCompositor::reload_shader`] swaps one WGSL shader atomically
//! across every colour format (naga-checked first, GPU-validated in an error scope, rolled back
//! whole on any error); [`DebugOverlayFlags`] adds overdraw heat and outline overlays (module
//! `debug`); with `GpuContext::profiler` set (`GLYPH_PROFILE=1`) both passes are timed as
//! `stage_world` and `stage_hud` ([`StageCompositor::last_gpu_passes_ms`]).

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use glam::{Mat4, Vec3};
use glyph_font::{
    BandedSlugBuffer, GlyphCacheAtlas, GlyphCacheKey, GlyphCacheSync, TextureBacking, TextureDirty,
    TEXTURE_WIDTH, U32S_PER_TEXEL,
};
use glyph_gpu::gpu::GpuContext;
use glyph_port::{DebugOverlayFlags, StageShaderKind};
use glyph_text::{EmojiAtlasParams, SparseEmojiTexture};
use glyph_ui::ThemeTokens;
use glyph_wm::{CameraProjection, WindowId};
use serde::{Deserialize, Serialize};

use crate::batch::{
    floor_grid, floor_model, hud_view_proj, push_ui_rects, CellInstance, DrawUniform,
    ShapeInstance, StageFont, TextRenderConfig, DRAW_UNIFORM_SIZE, FLAG_BAKE_SQRT,
    FLAG_DEBUG_OVERDRAW, KIND_GLYPH,
};
use crate::fonts::{load_stage_font, load_stage_font_with_weight_and_emoji};
use crate::frame::{ComposeFrame, GlyphRenderMode};
use crate::gpu_import;
use crate::shaders::{
    STAGE_CELLS_CACHED_WGSL, STAGE_CELLS_WGSL, STAGE_QUAD_WGSL, STAGE_SHAPES_WGSL,
};

mod debug;
mod pipelines;
mod reload;
mod terminal;
mod window;

use pipelines::{
    PipeKey, PipeKind, PipeMode, PipelineFactory, Pipelines, CACHED_KEY, NORMAL_SET,
    OVERDRAW_CACHED_KEY, OVERDRAW_SET, OVERLAY_KEY,
};
use terminal::{CellScratch, TermCache};
use window::PlanPass;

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
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComposeStats {
    /// Draw uniform slots used.
    pub draws: u32,
    /// Shape instances drawn (world + HUD).
    pub shape_instances: u32,
    /// Per-frame cell/glyph instances (UI text, labels), excluding terminals.
    pub cell_instances: u32,
    /// Terminal instance buffers rebuilt and uploaded (a changed `screen.generation`).
    pub terminal_uploads: u32,
    /// Terminal rows rebuilt on the CPU (via `Screen::row_gen` incremental diffing).
    pub terminal_rows_rebuilt: u32,
    /// Terminal instances drawn.
    pub terminal_instances: u32,
    /// Slug atlas texels uploaded (curves + glyph map).
    pub glyph_texels_uploaded: u64,
    /// Missed glyph tiles baked into the shared `R8Unorm` coverage cache this frame.
    pub glyph_cache_bakes: u32,
    /// `WindowContent::Texture` draws whose `texture_id` was not registered.
    pub missing_textures: u32,
}

/// Summary returned after an atomic WGSL hot-reload or built-in reset.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ShaderReloadReport {
    pub shader: StageShaderKind,
    pub compile_ms: f64,
    pub formats_rebuilt: usize,
}

/// Per-subsystem GPU memory accounting tracked inside [`StageCompositor`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuMemoryStats {
    pub owned_texture_bytes: u64,
    pub owned_texture_count: usize,
    pub imported_texture_count: usize,
    pub terminal_buffer_bytes: u64,
    pub terminal_cache_count: usize,
    pub frame_buffer_bytes: u64,
    pub atlas_texture_bytes: u64,
    pub total_tracked_bytes: u64,
}

/// One encoded draw slot captured by [`StageCompositor::inspect_last_plan`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SceneDrawSlot {
    pub pass: String,
    pub kind: String,
    pub draw_slot: u32,
    pub z: f32,
    pub flags: u32,
    pub has_clip: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub texture_id: Option<u64>,
    pub instance_count: u32,
}

/// CPU render-plan summary for `ControlCommand::DumpScene`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SceneDump {
    pub render_index: u64,
    pub projection: CameraProjection,
    pub viewport_px: [u32; 2],
    pub view_proj: [f32; 16],
    pub stats: ComposeStats,
    pub draws: Vec<SceneDrawSlot>,
    pub hud_rects: usize,
    pub hud_texts: usize,
    pub hud_hit_boxes: usize,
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

/// Shared GPU `R8Unorm` (or `Rgba8Unorm` fallback) coverage atlas backing
/// [`GlyphRenderMode::CachedAtlas`]. Missed glyphs are baked once via the analytic Slug shader
/// (`stage_cells.wgsl`) in a depth-free, blend-free pass before world/HUD rendering.
struct GlyphCacheGpu {
    atlas: GlyphCacheAtlas,
    format: wgpu::TextureFormat,
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
    sample_bind_group: wgpu::BindGroup,
    bake_pipeline: wgpu::RenderPipeline,
    bake_draw_buf: wgpu::Buffer,
    bake_draw_bind_group: wgpu::BindGroup,
    bake_instances: GrowBuffer,
}

impl GlyphCacheGpu {
    fn inv_size(&self) -> [f32; 2] {
        [
            1.0 / f32::from(self.atlas.width()),
            1.0 / f32::from(self.atlas.height()),
        ]
    }

    fn texture_bytes(&self) -> u64 {
        let bpp = u64::from(self.format.block_copy_size(None).unwrap_or(1));
        u64::from(self.atlas.width()) * u64::from(self.atlas.height()) * bpp
    }
}

/// The coverage atlas as a plan found it: one that wraps while planning changes its epoch, and the
/// frame is planned again.
#[derive(Clone, Copy)]
struct AtlasPass {
    epoch: u64,
    inv_size: [f32; 2],
    /// Physical pixels per logical pixel its tiles are baked for.
    scale: f32,
}

impl AtlasPass {
    /// `draw`, set up to sample `atlas` when there is one.
    fn sampled_by(atlas: Option<Self>, mut draw: DrawUniform) -> DrawUniform {
        if let Some(atlas) = atlas {
            [draw.aux[2], draw.aux[3]] = atlas.inv_size;
            draw.params[3] = atlas.scale;
        }
        draw
    }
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

/// The atlas's two 4×4 banded Slug textures, sparse colour-emoji `D2Array` texture, and their
/// shared `@group(1)` bind group.
struct GlyphTextures {
    banded: BandedSlugBuffer,
    curves: wgpu::Texture,
    glyphmap: wgpu::Texture,
    emoji: SparseEmojiTexture,
    bind_group: wgpu::BindGroup,
    synced_slots: u32,
}

/// One recorded draw in a pass.
enum Cmd {
    Shapes {
        draw: u32,
        range: Range<u32>,
    },
    Cells {
        draw: u32,
        range: Range<u32>,
    },
    CellsCached {
        draw: u32,
        range: Range<u32>,
    },
    Terminal {
        draw: u32,
        window: WindowId,
    },
    TerminalCached {
        draw: u32,
        window: WindowId,
    },
    TerminalOverflow {
        draw: u32,
        window: WindowId,
    },
    Quad {
        draw: u32,
        texture: u64,
    },
    /// Unclipped popups drawn after all window slabs with depth-write disabled so translucent
    /// shadows/corners never punch depth holes into neighboring windows.
    PopupQuad {
        draw: u32,
        texture: u64,
    },
    /// Debug overlay outlines (always on top; see module `debug`).
    Overlay {
        draw: u32,
        range: Range<u32>,
    },
}

/// A frame's CPU-side draw list, built before anything is uploaded.
#[derive(Default)]
struct Plan {
    draws: Vec<DrawUniform>,
    shapes: Vec<ShapeInstance>,
    cells: Vec<CellInstance>,
    cached_cells: Vec<CellInstance>,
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

    /// Like [`Self::shapes`], recorded as a debug overlay draw.
    fn overlay(&mut self, draw: u32, fill: impl FnOnce(&mut Vec<ShapeInstance>)) -> Option<Cmd> {
        self.shapes(draw, fill).map(|c| match c {
            Cmd::Shapes { draw, range } => Cmd::Overlay { draw, range },
            other => other,
        })
    }

    /// Record `raw` text as atlas tiles, then colour-emoji bitmaps and glyphs too large for a
    /// tile as analytic cells.
    fn cached_text(
        &mut self,
        draw: u32,
        raw: &[CellInstance],
        scale: f32,
        font_atlas: &glyph_font::FontAtlas,
        atlas: &mut GlyphCacheAtlas,
    ) -> [Option<Cmd>; 2] {
        let tiles = self.cached_cells.len() as u32;
        let large = self.cells.len() as u32;
        partition_cached_cells(
            raw,
            (1.0, 1.0),
            scale,
            font_atlas,
            atlas,
            &mut self.cached_cells,
            &mut self.cells,
        );
        let tiles = tiles..self.cached_cells.len() as u32;
        let large = large..self.cells.len() as u32;
        [
            (!tiles.is_empty()).then_some(Cmd::CellsCached { draw, range: tiles }),
            (!large.is_empty()).then_some(Cmd::Cells { draw, range: large }),
        ]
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
    glyph_mode: GlyphRenderMode,
    text_config: TextRenderConfig,
    debug_overlay: DebugOverlayFlags,
    font: Option<StageFont>,
    draw_bgl: wgpu::BindGroupLayout,
    glyph_bgl: wgpu::BindGroupLayout,
    quad_bgl: wgpu::BindGroupLayout,
    shapes_layout: wgpu::PipelineLayout,
    cells_layout: wgpu::PipelineLayout,
    quad_layout: wgpu::PipelineLayout,
    shapes_module: wgpu::ShaderModule,
    cells_module: wgpu::ShaderModule,
    cells_cached_module: wgpu::ShaderModule,
    quad_module: wgpu::ShaderModule,
    pipelines: HashMap<wgpu::TextureFormat, Pipelines>,
    /// Persistent Vulkan pipeline cache (`None` without `PIPELINE_CACHE`, e.g. on Metal).
    pipeline_cache: Option<wgpu::PipelineCache>,
    pipeline_cache_path: Option<PathBuf>,
    sampler: wgpu::Sampler,
    glyphs: GlyphTextures,
    /// Supported texture format for the lazy `CachedAtlas` (`None` when adapter cannot back it).
    glyph_cache_format: Option<wgpu::TextureFormat>,
    /// Lazily allocated on the first frame requesting [`GlyphRenderMode::CachedAtlas`].
    glyph_cache: Option<GlyphCacheGpu>,
    draw_stride: u64,
    draw_buf: GrowBuffer,
    draw_bind_group: wgpu::BindGroup,
    shape_buf: GrowBuffer,
    cell_buf: GrowBuffer,
    cached_cell_buf: GrowBuffer,
    terminals: HashMap<WindowId, TermCache>,
    scratch: CellScratch,
    render_index: u64,
    stats: ComposeStats,
    /// Latest resolved GPU pass timings (ms) by profiler label.
    last_gpu_passes: BTreeMap<String, f64>,
    /// The last render's plan summary (its slot `Vec` reused frame to frame).
    last_dump: Option<SceneDump>,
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
            entries: &[
                uint_tex(0),
                uint_tex(1),
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2Array,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: vf,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: wgpu::BufferSize::new(
                            std::mem::size_of::<EmojiAtlasParams>() as u64,
                        ),
                    },
                    count: None,
                },
            ],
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
        let cells_cached_module = module("stage_cells_cached.wgsl", STAGE_CELLS_CACHED_WGSL);
        let quad_module = module("stage_quad.wgsl", STAGE_QUAD_WGSL);
        let (pipeline_cache, pipeline_cache_path) =
            match pipelines::open_pipeline_cache(device, &gpu.adapter) {
                Some((cache, path)) => (Some(cache), Some(path)),
                None => (None, None),
            };

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("glyph-compose slab sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let glyphs = {
            let banded = BandedSlugBuffer::new(4, 2);
            let curves = create_uint_texture(
                gpu,
                "glyph-compose banded slug curves",
                Some(banded.curve_texture()),
            );
            let glyphmap = create_uint_texture(
                gpu,
                "glyph-compose banded slug glyphmap",
                Some(banded.glyphmap_texture()),
            );
            let mut emoji = SparseEmojiTexture::new(device, &gpu.queue);
            if let Some(src) = font.as_ref().and_then(StageFont::emoji_source) {
                let _ = emoji.sync(device, &gpu.queue, src);
            }
            let bind_group = glyph_bind_group(device, &glyph_bgl, &curves, &glyphmap, &emoji);
            let mut g = GlyphTextures {
                banded,
                curves,
                glyphmap,
                emoji,
                bind_group,
                synced_slots: 0,
            };
            if let Some(f) = font.as_mut() {
                let _ = f.atlas.take_dirty();
                let n_slots = f.atlas.slot_count();
                if n_slots > 0 {
                    let _ = sync_banded_slots(gpu, &glyph_bgl, &f.atlas, 0..n_slots, &mut g);
                    g.synced_slots = n_slots;
                }
            }
            g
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
        let cached_cell_buf = GrowBuffer::new(
            device,
            "glyph-compose cached cells",
            wgpu::BufferUsages::VERTEX,
            64 * 1024,
        );
        let text_config = TextRenderConfig::default();
        // Probe capability once without allocating the coverage atlas texture or bake pipeline;
        // desktop `AnalyticSlug` sessions pay 0 MiB VRAM / 0 pipelines until a frame requests
        // `GlyphRenderMode::CachedAtlas` (see `ensure_glyph_cache`).
        let glyph_cache_format = pick_glyph_cache_format(&gpu.adapter)
            .filter(|_| device.limits().max_texture_dimension_2d >= 512);

        let mut me = Self {
            target_format,
            textures: HashMap::new(),
            owned_textures: HashMap::new(),
            theme: ThemeTokens::default(),
            floor_grid: true,
            glyph_mode: GlyphRenderMode::default(),
            text_config,
            debug_overlay: DebugOverlayFlags::default(),
            font,
            draw_bgl,
            glyph_bgl,
            quad_bgl,
            shapes_layout,
            cells_layout,
            quad_layout,
            shapes_module,
            cells_module,
            cells_cached_module,
            quad_module,
            pipelines: HashMap::new(),
            pipeline_cache,
            pipeline_cache_path,
            sampler,
            glyphs,
            glyph_cache_format,
            glyph_cache: None,
            draw_stride,
            draw_buf,
            draw_bind_group,
            shape_buf,
            cell_buf,
            cached_cell_buf,
            terminals: HashMap::new(),
            scratch: CellScratch::default(),
            render_index: 0,
            stats: ComposeStats::default(),
            last_gpu_passes: BTreeMap::new(),
            last_dump: None,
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

    /// Swap the compositor's active primary font family by registered id (e.g.
    /// `"monaspace-neon"`, `"cousine"`, `"monaspace-argon"`), clearing cached terminal instances
    /// and coverage tiles so the next frame renders with the new family's glyphs and metrics.
    pub fn set_font_family(&mut self, name: &str) -> bool {
        let Some(font) = self.font.as_mut() else {
            return false;
        };
        if !font.set_family_by_name(name) {
            return false;
        }
        self.terminals.clear();
        if let Some(cache) = self.glyph_cache.as_mut() {
            cache.atlas.clear();
        }
        true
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

    /// Whether the perspective floor grid is currently enabled.
    #[must_use]
    pub const fn floor_grid(&self) -> bool {
        self.floor_grid
    }

    /// Default [`GlyphRenderMode`] used when [`ComposeFrame::glyph_mode`] and
    /// [`WindowDraw::glyph_mode`](crate::WindowDraw::glyph_mode) are `None` (defaults to [`GlyphRenderMode::AnalyticSlug`]).
    #[must_use]
    pub const fn glyph_mode(&self) -> GlyphRenderMode {
        self.glyph_mode
    }

    /// Set the compositor's default [`GlyphRenderMode`].
    pub fn set_glyph_mode(&mut self, mode: GlyphRenderMode) {
        self.glyph_mode = mode;
    }

    /// Current live-tunable text rendering configuration (`gamma`, `softness`, `font_weight`).
    #[must_use]
    pub const fn text_render_config(&self) -> TextRenderConfig {
        self.text_config
    }

    /// Update live-tunable text rendering parameters (`gamma`, `softness`, `font_weight`).
    ///
    /// Cheap no-op when unchanged. Changing `softness` invalidates the cached coverage atlas so
    /// tiles re-bake at the new filter width; changing `font_weight` reloads Stage's bundled font
    /// at the new variable `wght` axis and invalidates terminal/atlas caches.
    pub fn set_text_render_config(&mut self, gpu: &GpuContext, cfg: TextRenderConfig) {
        let next = cfg.sanitized();
        let prev = self.text_config;
        let gamma_changed = (next.gamma - prev.gamma).abs() > 1e-4;
        let softness_changed = (next.softness - prev.softness).abs() > 1e-4;
        let weight_changed = (next.font_weight - prev.font_weight).abs() > 0.5;
        if !gamma_changed && !softness_changed && !weight_changed {
            return;
        }
        self.text_config.gamma = next.gamma;
        if softness_changed {
            self.text_config.softness = next.softness;
            if let Some(cache) = self.glyph_cache.as_mut() {
                let bake_draw = glyph_bake_draw_uniform(
                    cache.atlas.width(),
                    cache.atlas.height(),
                    next.softness,
                );
                gpu.queue
                    .write_buffer(&cache.bake_draw_buf, 0, bytemuck::bytes_of(&bake_draw));
                cache.atlas.clear();
            }
        }
        if weight_changed {
            self.text_config.font_weight = next.font_weight;
            if self.font.is_some() {
                let existing_emoji = self.font.as_ref().and_then(|f| f.emoji_source().cloned());
                let prev_family_name = self.font.as_ref().and_then(|f| {
                    f.atlas
                        .family_ids()
                        .into_iter()
                        .find(|&id| f.atlas.family_id(id) == Some(f.family))
                        .map(str::to_owned)
                });
                match load_stage_font_with_weight_and_emoji(None, next.font_weight, existing_emoji)
                {
                    Ok(mut fresh) => {
                        if let Some(ref name) = prev_family_name {
                            let _ = fresh.set_family_by_name(name);
                        }
                        let _ = fresh.atlas.take_dirty();
                        let banded = BandedSlugBuffer::new(4, 2);
                        let curves = create_uint_texture(
                            gpu,
                            "glyph-compose banded slug curves",
                            Some(banded.curve_texture()),
                        );
                        let glyphmap = create_uint_texture(
                            gpu,
                            "glyph-compose banded slug glyphmap",
                            Some(banded.glyphmap_texture()),
                        );
                        self.glyphs.banded = banded;
                        self.glyphs.curves = curves;
                        self.glyphs.glyphmap = glyphmap;
                        self.glyphs.synced_slots = 0;
                        if let Some(src) = fresh.emoji_source() {
                            let _ = self.glyphs.emoji.sync(&gpu.device, &gpu.queue, src);
                        }
                        self.glyphs.bind_group = glyph_bind_group(
                            &gpu.device,
                            &self.glyph_bgl,
                            &self.glyphs.curves,
                            &self.glyphs.glyphmap,
                            &self.glyphs.emoji,
                        );
                        let n_slots = fresh.atlas.slot_count();
                        if n_slots > 0 {
                            let _ = sync_banded_slots(
                                gpu,
                                &self.glyph_bgl,
                                &fresh.atlas,
                                0..n_slots,
                                &mut self.glyphs,
                            );
                            self.glyphs.synced_slots = n_slots;
                        }
                        self.font = Some(fresh);
                        self.terminals.clear();
                        if let Some(cache) = self.glyph_cache.as_mut() {
                            cache.atlas.clear();
                        }
                    }
                    Err(e) => {
                        log::warn!(
                            "glyph-compose: font reload at wght={} failed ({e}); keeping previous font",
                            next.font_weight
                        );
                    }
                }
            }
        }
    }

    /// Whether the GPU adapter supports the shared coverage cache required by
    /// [`GlyphRenderMode::CachedAtlas`].
    #[must_use]
    pub fn supports_glyph_cache(&self) -> bool {
        self.glyph_cache_format.is_some()
    }

    /// Whether the lazy [`GlyphRenderMode::CachedAtlas`] GPU texture and bake pipeline have been
    /// allocated yet (stays `false` in pure `AnalyticSlug` sessions).
    #[must_use]
    pub fn glyph_cache_allocated(&self) -> bool {
        self.glyph_cache.is_some()
    }

    /// Lazily allocate the shared `R8Unorm` (or `Rgba8Unorm`) glyph coverage cache and bake
    /// pipeline on the first frame that requests [`GlyphRenderMode::CachedAtlas`].
    fn ensure_glyph_cache(&mut self, gpu: &GpuContext) {
        if self.glyph_cache.is_some() || self.glyph_cache_format.is_none() {
            return;
        }
        let factory = self.pipeline_factory(&gpu.device);
        self.glyph_cache = create_glyph_cache(
            gpu,
            &self.draw_bgl,
            &self.quad_bgl,
            &factory,
            &self.cells_module,
            &self.sampler,
            self.text_config.softness,
        );
    }

    /// Update active compositor debug overlays (`OVERDRAW`, `WIREFRAME_BOUNDS`, `CLIP_BOXES`, `HIT_BOXES`).
    pub fn set_debug_overlay(&mut self, flags: DebugOverlayFlags) {
        if !flags.gpu_timestamps {
            self.last_gpu_passes.clear();
        }
        self.debug_overlay = flags;
    }

    /// Current compositor debug overlay flags.
    #[must_use]
    pub const fn debug_overlay(&self) -> DebugOverlayFlags {
        self.debug_overlay
    }

    /// Per-subsystem GPU allocation accounting for `ControlCommand::Inspect`: owned (uploaded)
    /// textures by size and format, imported/registered views by count only (their memory
    /// belongs to the producer), terminal instance buffers, the per-frame draw/shape/cell
    /// buffers and the two Slug atlas textures, all by allocated capacity.
    #[must_use]
    pub fn gpu_memory_stats(&self) -> GpuMemoryStats {
        self.compute_memory_stats()
    }

    /// Snapshot of the last rendered CPU plan (`ControlCommand::DumpScene`); `None` before the
    /// first render.
    #[must_use]
    pub fn inspect_last_plan(&self) -> Option<SceneDump> {
        self.last_dump.clone()
    }

    /// Most recent resolved GPU pass timings (milliseconds) collected via `GpuContext.profiler`,
    /// by pass label (`stage_world`, `stage_hud`). Empty without a profiler, and until the GPU
    /// has finished a profiled frame.
    #[must_use]
    pub fn last_gpu_passes_ms(&self) -> BTreeMap<String, f64> {
        self.last_gpu_passes.clone()
    }

    /// Atomically validate and reload one WGSL shader across every active pipeline format.
    ///
    /// 1. `naga` parses and validates `src`, then checks the stage ABI (entry points, a
    ///    [`DRAW_UNIFORM_SIZE`] uniform at `@group(0) @binding(0)`, the kind's `@group(1)`
    ///    resources) without touching the device.
    /// 2. Inside one validation error scope, the module and every pipeline of that kind (all
    ///    built variants, normal and debug) are rebuilt for every colour format rendered so far.
    /// 3. Zero errors: the new module and pipelines replace the old ones together. Any error:
    ///    every new object is dropped and the live module and pipelines are left untouched.
    ///
    /// # Errors
    /// The `naga` or `wgpu` validation message; the compositor keeps drawing the previous shader.
    pub fn reload_shader(
        &mut self,
        device: &wgpu::Device,
        kind: StageShaderKind,
        src: &str,
    ) -> Result<ShaderReloadReport, String> {
        reload::check_stage_wgsl(kind, src)?;
        let started = Instant::now();
        // Trap Validation, Internal (backend SPIR-V/MSL compiler errors), and OutOfMemory so a
        // failing backend compile or allocation never commits a broken pipeline into `self.pipelines`.
        let scope_val = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let scope_int = device.push_error_scope(wgpu::ErrorFilter::Internal);
        let scope_oom = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(kind.file_name()),
            source: wgpu::ShaderSource::Wgsl(src.into()),
        });
        let target_kind = PipeKind::from_stage(kind);
        let factory = self.pipeline_factory(device);
        let mut rebuilt: Vec<(wgpu::TextureFormat, PipeKey, wgpu::RenderPipeline)> = Vec::new();
        for (format, pipes) in &self.pipelines {
            for key in pipes.0.keys().filter(|k| k.kind == target_kind) {
                rebuilt.push((*format, *key, factory.build(*key, &module, *format)));
            }
        }
        let rebuilt_bake = if kind == StageShaderKind::Cells {
            self.glyph_cache
                .as_ref()
                .map(|cache| factory.build_glyph_bake(&module, cache.format))
        } else {
            None
        };
        // Pop all three scopes in LIFO order before inspecting so no scope is ever left unbalanced.
        let err_oom = pollster::block_on(scope_oom.pop());
        let err_int = pollster::block_on(scope_int.pop());
        let err_val = pollster::block_on(scope_val.pop());
        if let Some(err) = err_val {
            return Err(format!(
                "{}: GPU pipeline validation failed: {err}",
                kind.file_name()
            ));
        }
        if let Some(err) = err_int.or(err_oom) {
            return Err(format!(
                "{}: GPU pipeline build failed: {err}",
                kind.file_name()
            ));
        }
        let compile_ms = started.elapsed().as_secs_f64() * 1000.0;
        let mut formats: Vec<wgpu::TextureFormat> = Vec::new();
        for (format, key, pipeline) in rebuilt {
            if !formats.contains(&format) {
                formats.push(format);
            }
            if let Some(pipes) = self.pipelines.get_mut(&format) {
                pipes.0.insert(key, pipeline);
            }
        }
        if let (Some(cache), Some(bake_pipe)) = (self.glyph_cache.as_mut(), rebuilt_bake) {
            cache.bake_pipeline = bake_pipe;
            // Re-bake cached tiles against the newly reloaded `stage_cells.wgsl` coverage shader.
            cache.atlas.clear();
        }
        match kind {
            StageShaderKind::Shapes => self.shapes_module = module,
            StageShaderKind::Quad => self.quad_module = module,
            StageShaderKind::Cells => self.cells_module = module,
        }
        log::info!(
            "glyph-compose: reloaded {} in {compile_ms:.1} ms across {} format(s)",
            kind.file_name(),
            formats.len()
        );
        Ok(ShaderReloadReport {
            shader: kind,
            compile_ms,
            formats_rebuilt: formats.len(),
        })
    }

    /// Restore one WGSL shader back to its compiled-in embedded source.
    ///
    /// # Errors
    /// As [`Self::reload_shader`] (the built-in source only fails on a device error).
    pub fn reset_shader(
        &mut self,
        device: &wgpu::Device,
        kind: StageShaderKind,
    ) -> Result<ShaderReloadReport, String> {
        let builtin = match kind {
            StageShaderKind::Shapes => STAGE_SHAPES_WGSL,
            StageShaderKind::Quad => STAGE_QUAD_WGSL,
            StageShaderKind::Cells => STAGE_CELLS_WGSL,
        };
        self.reload_shader(device, kind, builtin)
    }

    /// Persist the pipeline cache to disk (no-op without `PIPELINE_CACHE`, e.g. on Metal).
    /// Atomic and safe to call any number of times; call it on shutdown or after a reload.
    /// A failed write is logged, never fatal.
    pub fn save_pipeline_cache(&self) {
        if let (Some(cache), Some(path)) = (&self.pipeline_cache, &self.pipeline_cache_path) {
            if let Err(e) = pipelines::save_pipeline_cache(cache, path) {
                log::warn!("glyph-compose: pipeline cache not saved: {e}");
            }
        }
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

    fn pipeline_factory<'a>(&'a self, device: &'a wgpu::Device) -> PipelineFactory<'a> {
        PipelineFactory {
            device,
            cache: self.pipeline_cache.as_ref(),
            shapes_layout: &self.shapes_layout,
            cells_layout: &self.cells_layout,
            quad_layout: &self.quad_layout,
        }
    }

    fn module(&self, kind: PipeKind) -> &wgpu::ShaderModule {
        match kind {
            PipeKind::Shapes => &self.shapes_module,
            PipeKind::Quad => &self.quad_module,
            PipeKind::Cells => &self.cells_module,
            PipeKind::CellsCached => &self.cells_cached_module,
        }
    }

    /// Build the normal pipeline set for `format` (first render to it).
    fn ensure_pipelines(&mut self, device: &wgpu::Device, format: wgpu::TextureFormat) {
        self.ensure_keys(device, format, &NORMAL_SET);
    }

    /// Build whichever of `keys` `format` lacks (debug variants are built on first use).
    fn ensure_keys(
        &mut self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        keys: &[PipeKey],
    ) {
        let have = self.pipelines.get(&format);
        let missing: Vec<PipeKey> = keys
            .iter()
            .copied()
            .filter(|k| have.is_none_or(|p| !p.0.contains_key(k)))
            .collect();
        if missing.is_empty() {
            return;
        }
        let factory = self.pipeline_factory(device);
        let built: Vec<(PipeKey, wgpu::RenderPipeline)> = missing
            .into_iter()
            .map(|k| (k, factory.build(k, self.module(k.kind), format)))
            .collect();
        self.pipelines.entry(format).or_default().0.extend(built);
    }

    /// Render one [`ComposeFrame`] into `target`.
    pub fn render(&mut self, gpu: &GpuContext, target: StageTarget<'_>, frame: &ComposeFrame<'_>) {
        self.render_inner(gpu, target, frame, false, false);
    }

    /// Render one [`ComposeFrame`] over an already-rendered colour background (e.g. a live
    /// 3D `glyph-engine` world pass rendered into `target` first). Preserves colour contents
    /// while still clearing depth for Stage's 3D window and HUD passes.
    pub fn render_over_background(
        &mut self,
        gpu: &GpuContext,
        target: StageTarget<'_>,
        frame: &ComposeFrame<'_>,
    ) {
        self.render_inner(gpu, target, frame, false, true);
    }

    /// Core render implementation. When `preserve_state` is `true` (used by live offscreen
    /// `CaptureOutput`), onscreen `stats`, `last_dump`, `render_index`, and `gpu.profiler` state
    /// are preserved so captures do not skew live diagnostics or close profiler frames.
    /// When `preserve_background` is `true`, the first pass loads existing colour contents
    /// instead of clearing to `frame.clear_color`.
    fn render_inner(
        &mut self,
        gpu: &GpuContext,
        target: StageTarget<'_>,
        frame: &ComposeFrame<'_>,
        preserve_state: bool,
        preserve_background: bool,
    ) {
        let saved_stats = preserve_state.then_some(self.stats);
        let saved_render_index = self.render_index;
        if !preserve_state {
            self.render_index += 1;
        }
        self.stats = ComposeStats::default();
        let overlay = self.debug_overlay;
        let overdraw = overlay.overdraw;
        let outlines = overlay.wireframe_bounds || overlay.hit_boxes || overlay.clip_boxes;
        self.ensure_pipelines(&gpu.device, target.color_format);
        if overdraw {
            self.ensure_keys(&gpu.device, target.color_format, &OVERDRAW_SET);
        }
        if outlines {
            self.ensure_keys(&gpu.device, target.color_format, &[OVERLAY_KEY]);
        }
        let frame_default_mode = frame.glyph_mode.unwrap_or(self.glyph_mode);
        let wants_cache = frame_default_mode == GlyphRenderMode::CachedAtlas
            || frame.windows.iter().any(|w| {
                w.glyph_mode.unwrap_or(frame_default_mode) == GlyphRenderMode::CachedAtlas
            });
        if wants_cache {
            self.ensure_glyph_cache(gpu);
            if self.glyph_cache.is_some() {
                if overdraw {
                    self.ensure_keys(
                        &gpu.device,
                        target.color_format,
                        &[CACHED_KEY, OVERDRAW_CACHED_KEY],
                    );
                } else {
                    self.ensure_keys(&gpu.device, target.color_format, &[CACHED_KEY]);
                }
            }
        }
        let target_srgb = target.color_format.is_srgb();
        let scale = if target.scale_factor > 0.0 {
            target.scale_factor
        } else {
            1.0
        };
        let viewport = (target.width as f32 / scale, target.height as f32 / scale);
        let view_proj = frame.camera.view_proj(viewport);

        let mut plan = {
            let epoch0 = self.glyph_cache.as_ref().map_or(0, |c| c.atlas.epoch());
            let p1 = self.plan(gpu, frame, viewport, scale, target_srgb, false);
            let epoch1 = self.glyph_cache.as_ref().map_or(0, |c| c.atlas.epoch());
            if epoch1 != epoch0 {
                // Coverage atlas wrapped mid-frame: reset to empty and replan once so every window
                // and HUD layer references the same epoch.
                if let Some(cache) = self.glyph_cache.as_mut() {
                    cache.atlas.clear();
                }
                let epoch2 = self.glyph_cache.as_ref().map_or(0, |c| c.atlas.epoch());
                let p2 = self.plan(gpu, frame, viewport, scale, target_srgb, false);
                let epoch3 = self.glyph_cache.as_ref().map_or(0, |c| c.atlas.epoch());
                if epoch3 != epoch2 {
                    // Single frame exceeded full coverage-atlas capacity: drop partial bakes and
                    // render this frame via analytic Slug so no glyph is ever lost or clipped.
                    if let Some(cache) = self.glyph_cache.as_mut() {
                        cache.atlas.clear();
                    }
                    log::warn!(
                        "glyph-compose: frame exceeded glyph coverage atlas capacity; falling back to AnalyticSlug for this frame"
                    );
                    self.plan(gpu, frame, viewport, scale, target_srgb, true)
                } else {
                    p2
                }
            } else {
                p1
            }
        };
        if overdraw {
            for d in &mut plan.draws {
                d.add_flags(FLAG_DEBUG_OVERDRAW);
            }
        }
        if outlines {
            self.plan_debug_overlays(&mut plan, frame, view_proj, viewport, target_srgb);
            self.stats.draws = plan.draws.len() as u32;
            self.stats.shape_instances = plan.shapes.len() as u32;
        }
        self.sync_glyphs(gpu);
        self.upload(gpu, &plan);
        self.prepare_textures(&gpu.device, &plan);
        let plan_uses_cache = !plan.cached_cells.is_empty()
            || plan
                .world
                .iter()
                .any(|c| matches!(c, Cmd::TerminalCached { .. }));
        let cache_sync = if plan_uses_cache {
            self.glyph_cache
                .as_mut()
                .map(|c| c.atlas.take_bakes())
                .filter(GlyphCacheSync::has_work)
        } else {
            None
        };
        if let Some(sync) = cache_sync.as_ref() {
            self.stats.glyph_cache_bakes = sync.bakes.len() as u32;
        }
        if !preserve_state {
            self.record_scene_dump(&plan, frame, view_proj, [target.width, target.height]);
        }

        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("glyph-compose-frame"),
            });
        // Overdraw heat accumulates over black so its brightness reads as layer count.
        let clear = if overdraw {
            wgpu::Color::BLACK
        } else {
            clear_color(frame.clear_color, target_srgb)
        };
        let profiler = if preserve_state {
            None
        } else {
            gpu.profiler.as_ref()
        };
        if let Some(sync) = cache_sync {
            let query = profiler.map(|p| {
                p.borrow()
                    .begin_pass_query("stage_glyph_bake", &mut encoder)
            });
            self.encode_glyph_bake_pass(
                gpu,
                &mut encoder,
                &sync,
                query
                    .as_ref()
                    .and_then(|q| q.render_pass_timestamp_writes()),
            );
            if let (Some(p), Some(q)) = (profiler, query) {
                p.borrow().end_query(&mut encoder, q);
            }
        }
        // Skip empty passes so TBDR GPUs (Adreno/Apple) never pay a redundant GMEM↔DRAM
        // load/store round-trip for a HUD-only or world-only frame; merge the colour clear into
        // `stage_hud` when `plan.world` is empty and `plan.hud` is non-empty.
        let first_load = if preserve_background && !overdraw {
            wgpu::LoadOp::Load
        } else {
            wgpu::LoadOp::Clear(clear)
        };
        let mut passes: Vec<(&str, wgpu::LoadOp<wgpu::Color>, &[Cmd])> = Vec::with_capacity(2);
        if !plan.world.is_empty() || plan.hud.is_empty() {
            passes.push(("stage_world", first_load, &plan.world));
            if !plan.hud.is_empty() {
                passes.push(("stage_hud", wgpu::LoadOp::Load, &plan.hud));
            }
        } else {
            passes.push(("stage_hud", first_load, &plan.hud));
        }
        for (label, load, cmds) in passes {
            let query = profiler.map(|p| p.borrow().begin_pass_query(label, &mut encoder));
            self.encode_pass(
                &mut encoder,
                &target,
                label,
                load,
                cmds,
                query
                    .as_ref()
                    .and_then(|q| q.render_pass_timestamp_writes()),
            );
            if let (Some(p), Some(q)) = (profiler, query) {
                p.borrow().end_query(&mut encoder, q);
            }
        }
        if let Some(p) = profiler {
            p.borrow_mut().resolve_queries(&mut encoder);
        }
        gpu.queue.submit(std::iter::once(encoder.finish()));
        if profiler.is_some() {
            self.collect_gpu_timings(gpu);
        }

        if let Some(prev) = saved_stats {
            self.stats = prev;
            self.render_index = saved_render_index;
        } else {
            let now = self.render_index;
            self.terminals
                .retain(|_, t| now.saturating_sub(t.last_used) <= TERMINAL_CACHE_IDLE_RENDERS);
        }
    }

    /// Close this render's profiler frame and replace [`Self::last_gpu_passes_ms`] with the latest
    /// finished GPU frame's pass timings (evicting stale pass labels cleanly).
    fn collect_gpu_timings(&mut self, gpu: &GpuContext) {
        let Some(p) = gpu.profiler.as_ref() else {
            return;
        };
        if let Err(e) = p.borrow_mut().end_frame() {
            log::debug!("glyph-compose: profiler end_frame: {e}");
        }
        let _ = gpu.device.poll(wgpu::PollType::Poll);
        let period = gpu.queue.get_timestamp_period();
        while let Some(results) = p.borrow_mut().process_finished_frame(period) {
            let mut next = BTreeMap::new();
            for r in results {
                if let Some(t) = r.time {
                    next.insert(r.label, (t.end - t.start).max(0.0) * 1000.0);
                }
            }
            if !next.is_empty() {
                self.last_gpu_passes = next;
            }
        }
    }

    /// Render `frame` offscreen at `width`×`height` (scale factor 1) and read back tightly packed
    /// sRGB RGBA8 rows, top row first. For deterministic GPU tests.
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
        self.try_render_to_rgba_inner(gpu, width, height, 1.0, frame, false, |_, _, _, _, _, _| {
            false
        })
        .unwrap_or_else(|e| panic!("glyph-compose render_to_rgba failed: {e}"))
    }

    /// Fallible offscreen RGBA8 capture at physical `width`×`height` and `scale_factor` for live
    /// `ControlCommand::CaptureOutput`. Preserves onscreen `stats`, `last_dump`, `render_index`,
    /// and profiler state, and returns `Err` instead of panicking on oversized targets or GPU loss.
    pub fn try_render_to_rgba_scaled(
        &mut self,
        gpu: &GpuContext,
        width: u32,
        height: u32,
        scale_factor: f32,
        frame: &ComposeFrame<'_>,
    ) -> Result<Vec<u8>, String> {
        self.try_render_to_rgba_inner(
            gpu,
            width,
            height,
            scale_factor,
            frame,
            true,
            |_, _, _, _, _, _| false,
        )
    }

    /// Like [`Self::try_render_to_rgba_scaled`], but invokes `pre_render` on the newly created
    /// offscreen colour/depth target before compositing Stage windows and HUD. When `pre_render`
    /// returns `true`, Stage composites over the pre-rendered background without clearing it.
    pub fn try_render_to_rgba_scaled_with_bg<F>(
        &mut self,
        gpu: &GpuContext,
        width: u32,
        height: u32,
        scale_factor: f32,
        frame: &ComposeFrame<'_>,
        pre_render: F,
    ) -> Result<Vec<u8>, String>
    where
        F: FnOnce(
            &wgpu::Texture,
            &wgpu::TextureView,
            &wgpu::TextureView,
            wgpu::TextureFormat,
            u32,
            u32,
        ) -> bool,
    {
        self.try_render_to_rgba_inner(gpu, width, height, scale_factor, frame, true, pre_render)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal RGBA capture helper threading target dimensions, frame, state mode, and background hook"
    )]
    fn try_render_to_rgba_inner<F>(
        &mut self,
        gpu: &GpuContext,
        width: u32,
        height: u32,
        scale_factor: f32,
        frame: &ComposeFrame<'_>,
        preserve_state: bool,
        pre_render: F,
    ) -> Result<Vec<u8>, String>
    where
        F: FnOnce(
            &wgpu::Texture,
            &wgpu::TextureView,
            &wgpu::TextureView,
            wgpu::TextureFormat,
            u32,
            u32,
        ) -> bool,
    {
        let (width, height) = (width.max(1), height.max(1));
        let limits = gpu.device.limits();
        let max_dim = limits.max_texture_dimension_2d;
        if width > max_dim || height > max_dim {
            return Err(format!(
                "capture size {width}x{height} exceeds device max_texture_dimension_2d ({max_dim})"
            ));
        }
        let unpadded = u64::from(width) * 4;
        let align = u64::from(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let padded = unpadded.div_ceil(align) * align;
        let readback_bytes = padded.saturating_mul(u64::from(height));
        if readback_bytes > limits.max_buffer_size {
            return Err(format!(
                "capture readback buffer {readback_bytes} bytes ({width}x{height}) exceeds device max_buffer_size ({})",
                limits.max_buffer_size
            ));
        }
        let scale_factor = if scale_factor.is_finite() && scale_factor > 0.0 {
            scale_factor
        } else {
            1.0
        };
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
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let color_view = color.create_view(&Default::default());
        let depth_view = glyph_gpu::create_depth(device, STAGE_DEPTH_FORMAT, width, height);
        let preserve_bg = pre_render(
            &color,
            &color_view,
            &depth_view,
            OFFSCREEN_FORMAT,
            width,
            height,
        );
        self.render_inner(
            gpu,
            StageTarget {
                color_view: &color_view,
                depth_view: &depth_view,
                color_format: OFFSCREEN_FORMAT,
                width,
                height,
                scale_factor,
            },
            frame,
            preserve_state,
            preserve_bg,
        );
        read_pixels(gpu, &color)
    }

    // ── Planning ────────────────────────────────────────────────────────────

    fn plan(
        &mut self,
        gpu: &GpuContext,
        frame: &ComposeFrame<'_>,
        viewport: (f32, f32),
        scale: f32,
        target_srgb: bool,
        force_analytic: bool,
    ) -> Plan {
        self.stats = ComposeStats::default();
        let mut plan = Plan::default();
        let view_proj = frame.camera.view_proj(viewport);
        let atlas = self.glyph_cache.as_ref().filter(|_| !force_analytic);
        let pass = PlanPass {
            view_proj,
            target_srgb,
            glyph_mode: frame.glyph_mode.unwrap_or(self.glyph_mode),
            atlas: atlas.map(|c| AtlasPass {
                epoch: c.atlas.epoch(),
                inv_size: c.inv_size(),
                scale,
            }),
        };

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
            self.plan_window(gpu, &mut plan, &pass, w);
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
        let hud_atlas = pass.atlas_for(pass.glyph_mode);
        for (i, layer) in frame.hud_layers.iter().enumerate() {
            let list = layer.draw_list;
            let model = Mat4::from_translation(Vec3::new(layer.rect.x, layer.rect.y, 0.0));
            let hud = DrawUniform::new(hud_vp, model, None, 1.0, i as f32, target_srgb);
            let d = plan.push_draw(AtlasPass::sampled_by(hud_atlas, hud));
            let shapes = plan.shapes(d, |out| push_ui_rects(list, 0.0, 0.0, 0.0, out));
            plan.hud.extend(shapes);
            let text = self.plan_text(&mut plan, d, hud_atlas, |font, out| {
                font.push_ui_texts(list, 0.0, 0.0, 0.0, out);
            });
            plan.hud.extend(text.into_iter().flatten());
        }

        let text_params = [self.text_config.gamma, self.text_config.softness, 0.0, 0.0];
        for cmd in plan.world.iter().chain(plan.hud.iter()) {
            match *cmd {
                Cmd::Cells { draw, .. }
                | Cmd::CellsCached { draw, .. }
                | Cmd::Terminal { draw, .. }
                | Cmd::TerminalCached { draw, .. }
                | Cmd::TerminalOverflow { draw, .. } => {
                    if let Some(d) = plan.draws.get_mut(draw as usize) {
                        d.color = text_params;
                    }
                }
                _ => {}
            }
        }

        self.stats.draws = plan.draws.len() as u32;
        self.stats.shape_instances = plan.shapes.len() as u32;
        self.stats.cell_instances = (plan.cells.len() + plan.cached_cells.len()) as u32;
        plan
    }

    // ── GPU sync and encoding ───────────────────────────────────────────────

    /// Encode and upload whatever glyphs the atlas added since the last sync into the
    /// 4×4 banded Slug textures and sparse colour-emoji `D2Array` texture (regrowing textures and
    /// rebuilding `@group(1)` when either reallocates).
    fn sync_glyphs(&mut self, gpu: &GpuContext) {
        let Some(font) = self.font.as_mut() else {
            return;
        };
        let dirty = font.atlas.take_dirty();
        let n_slots = font.atlas.slot_count();
        let start = self.glyphs.synced_slots.min(n_slots);
        let range = if let Some(r) = dirty.glyphmap.texel_range {
            r.start.min(start)..r.end.max(n_slots)
        } else if start < n_slots {
            start..n_slots
        } else {
            0..0
        };
        let emoji_rebound = font
            .emoji_source()
            .is_some_and(|src| self.glyphs.emoji.sync(&gpu.device, &gpu.queue, src));
        let mut slug_rebound = false;
        if !range.is_empty() {
            let (texels, rebound) =
                sync_banded_slots_raw(gpu, &font.atlas, range, &mut self.glyphs);
            self.glyphs.synced_slots = n_slots;
            self.stats.glyph_texels_uploaded = texels;
            slug_rebound = rebound;
        }
        if slug_rebound || emoji_rebound {
            self.glyphs.bind_group = glyph_bind_group(
                &gpu.device,
                &self.glyph_bgl,
                &self.glyphs.curves,
                &self.glyphs.glyphmap,
                &self.glyphs.emoji,
            );
        }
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
        self.cached_cell_buf.write(
            &gpu.device,
            &gpu.queue,
            bytemuck::cast_slice(&plan.cached_cells),
        );
    }

    fn encode_glyph_bake_pass(
        &mut self,
        gpu: &GpuContext,
        encoder: &mut wgpu::CommandEncoder,
        sync: &GlyphCacheSync,
        timestamp_writes: Option<wgpu::RenderPassTimestampWrites<'_>>,
    ) {
        let Some(cache) = self.glyph_cache.as_mut() else {
            return;
        };
        if !sync.bakes.is_empty() {
            self.scratch.raw.clear();
            self.scratch.raw.reserve(sync.bakes.len());
            for bake in &sync.bakes {
                self.scratch.raw.push(CellInstance::glyph(
                    [
                        f32::from(bake.entry.x),
                        f32::from(bake.entry.y),
                        f32::from(bake.entry.width_px),
                        f32::from(bake.entry.height_px),
                    ],
                    bake.key.slot,
                    0xFFFF_FFFF,
                    0.0,
                ));
            }
            cache.bake_instances.write(
                &gpu.device,
                &gpu.queue,
                bytemuck::cast_slice(&self.scratch.raw),
            );
        }
        let load = if sync.needs_clear {
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
        } else {
            wgpu::LoadOp::Load
        };
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("stage_glyph_bake"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &cache.view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load,
                    store: wgpu::StoreOp::Store,
                },
                depth_slice: None,
            })],
            depth_stencil_attachment: None,
            timestamp_writes,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        if !sync.bakes.is_empty() {
            pass.set_pipeline(&cache.bake_pipeline);
            pass.set_bind_group(0, &cache.bake_draw_bind_group, &[0]);
            pass.set_bind_group(1, &self.glyphs.bind_group, &[]);
            pass.set_vertex_buffer(0, cache.bake_instances.buf.slice(..));
            pass.draw(0..6, 0..sync.bakes.len() as u32);
        }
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
        timestamp_writes: Option<wgpu::RenderPassTimestampWrites<'_>>,
    ) {
        let pipes = &self.pipelines[&target.color_format];
        let (mode, popup_mode) = if self.debug_overlay.overdraw {
            (PipeMode::Overdraw, PipeMode::Overdraw)
        } else {
            (PipeMode::Normal, PipeMode::NoDepthWrite)
        };
        let shapes_pipe = pipes.get(PipeKind::Shapes, mode);
        let cells_pipe = pipes.get(PipeKind::Cells, mode);
        let cells_cached_pipe = pipes.0.get(&PipeKey::new(PipeKind::CellsCached, mode));
        let quad_pipe = pipes.get(PipeKind::Quad, mode);
        let popup_pipe = pipes.get(PipeKind::Quad, popup_mode);
        let overlay_pipe = pipes.0.get(&OVERLAY_KEY);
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
                    store: wgpu::StoreOp::Discard,
                }),
                stencil_ops: None,
            }),
            timestamp_writes,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        let offset = |draw: u32| (u64::from(draw) * self.draw_stride) as u32;
        for cmd in cmds {
            match cmd {
                Cmd::Shapes { draw, range } => {
                    pass.set_pipeline(shapes_pipe);
                    pass.set_bind_group(0, &self.draw_bind_group, &[offset(*draw)]);
                    pass.set_vertex_buffer(0, self.shape_buf.buf.slice(..));
                    pass.draw(0..6, range.clone());
                }
                Cmd::Cells { draw, range } => {
                    pass.set_pipeline(cells_pipe);
                    pass.set_bind_group(0, &self.draw_bind_group, &[offset(*draw)]);
                    pass.set_bind_group(1, &self.glyphs.bind_group, &[]);
                    pass.set_vertex_buffer(0, self.cell_buf.buf.slice(..));
                    pass.draw(0..6, range.clone());
                }
                Cmd::CellsCached { draw, range } => {
                    let (Some(cache), Some(pipe)) = (self.glyph_cache.as_ref(), cells_cached_pipe)
                    else {
                        continue;
                    };
                    pass.set_pipeline(pipe);
                    pass.set_bind_group(0, &self.draw_bind_group, &[offset(*draw)]);
                    pass.set_bind_group(1, &cache.sample_bind_group, &[]);
                    pass.set_vertex_buffer(0, self.cached_cell_buf.buf.slice(..));
                    pass.draw(0..6, range.clone());
                }
                Cmd::Terminal { draw, window } => {
                    let Some(t) = self.terminals.get(window) else {
                        continue;
                    };
                    if t.count == 0 {
                        continue;
                    }
                    pass.set_pipeline(cells_pipe);
                    pass.set_bind_group(0, &self.draw_bind_group, &[offset(*draw)]);
                    pass.set_bind_group(1, &self.glyphs.bind_group, &[]);
                    pass.set_vertex_buffer(0, t.buf.buf.slice(..));
                    pass.draw(0..6, 0..t.count);
                }
                Cmd::TerminalCached { draw, window } => {
                    let (Some(cache), Some(pipe), Some(t)) = (
                        self.glyph_cache.as_ref(),
                        cells_cached_pipe,
                        self.terminals.get(window),
                    ) else {
                        continue;
                    };
                    if t.count == 0 {
                        continue;
                    }
                    pass.set_pipeline(pipe);
                    pass.set_bind_group(0, &self.draw_bind_group, &[offset(*draw)]);
                    pass.set_bind_group(1, &cache.sample_bind_group, &[]);
                    pass.set_vertex_buffer(0, t.buf.buf.slice(..));
                    pass.draw(0..6, 0..t.count);
                }
                Cmd::TerminalOverflow { draw, window } => {
                    let Some(t) = self.terminals.get(window) else {
                        continue;
                    };
                    let Some(buf) = t.overflow_buf.as_ref() else {
                        continue;
                    };
                    if t.overflow_count == 0 {
                        continue;
                    }
                    pass.set_pipeline(cells_pipe);
                    pass.set_bind_group(0, &self.draw_bind_group, &[offset(*draw)]);
                    pass.set_bind_group(1, &self.glyphs.bind_group, &[]);
                    pass.set_vertex_buffer(0, buf.buf.slice(..));
                    pass.draw(0..6, 0..t.overflow_count);
                }
                Cmd::Quad { draw, texture } => {
                    let Some(bg) = self
                        .textures
                        .get(texture)
                        .and_then(|t| t.bind_group.as_ref())
                    else {
                        continue;
                    };
                    pass.set_pipeline(quad_pipe);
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
                    pass.set_pipeline(popup_pipe);
                    pass.set_bind_group(0, &self.draw_bind_group, &[offset(*draw)]);
                    pass.set_bind_group(1, bg, &[]);
                    pass.draw(0..6, 0..1);
                }
                Cmd::Overlay { draw, range } => {
                    let Some(p) = overlay_pipe else {
                        continue;
                    };
                    pass.set_pipeline(p);
                    pass.set_bind_group(0, &self.draw_bind_group, &[offset(*draw)]);
                    pass.set_vertex_buffer(0, self.shape_buf.buf.slice(..));
                    pass.draw(0..6, range.clone());
                }
            }
        }
    }
}

fn pick_glyph_cache_format(adapter: &wgpu::Adapter) -> Option<wgpu::TextureFormat> {
    let required_usages =
        wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING;
    for fmt in [
        wgpu::TextureFormat::R8Unorm,
        wgpu::TextureFormat::Rgba8Unorm,
    ] {
        let features = adapter.get_texture_format_features(fmt);
        if features.allowed_usages.contains(required_usages)
            && features
                .flags
                .contains(wgpu::TextureFormatFeatureFlags::FILTERABLE)
        {
            return Some(fmt);
        }
    }
    None
}

fn glyph_bake_draw_uniform(width: u16, height: u16, softness: f32) -> DrawUniform {
    let mut bake_draw = DrawUniform::new(
        hud_view_proj((f32::from(width), f32::from(height))),
        Mat4::IDENTITY,
        None,
        1.0,
        0.0,
        false,
    );
    // `FLAG_TARGET_SRGB` is clear during bake, so raw linear geometric coverage is baked at the
    // exact active `softness` filter width and sqrt-encoded in `R8Unorm` (`FLAG_BAKE_SQRT`) so
    // low coverages keep sub-LSB precision when `stage_cells_cached` applies `text_gamma < 1.0`.
    bake_draw.add_flags(FLAG_BAKE_SQRT);
    bake_draw.color = [1.0, softness, 0.0, 0.0];
    bake_draw
}

fn create_glyph_cache(
    gpu: &GpuContext,
    draw_bgl: &wgpu::BindGroupLayout,
    quad_bgl: &wgpu::BindGroupLayout,
    factory: &PipelineFactory<'_>,
    cells_module: &wgpu::ShaderModule,
    sampler: &wgpu::Sampler,
    text_softness: f32,
) -> Option<GlyphCacheGpu> {
    let format = pick_glyph_cache_format(&gpu.adapter)?;
    let max_dim = gpu.device.limits().max_texture_dimension_2d;
    let dim: u16 = if max_dim >= 1024 { 1024 } else { 512 };
    if u32::from(dim) > max_dim {
        return None;
    }

    let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("glyph-compose glyph coverage cache"),
        size: wgpu::Extent3d {
            width: u32::from(dim),
            height: u32::from(dim),
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let sample_bind_group = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("glyph-compose glyph coverage cache bg"),
        layout: quad_bgl,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
        ],
    });
    let bake_pipeline = factory.build_glyph_bake(cells_module, format);
    let bake_draw = glyph_bake_draw_uniform(dim, dim, text_softness);
    let bake_draw_buf = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("glyph-compose glyph cache bake uniform"),
        size: DRAW_UNIFORM_SIZE,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    gpu.queue
        .write_buffer(&bake_draw_buf, 0, bytemuck::bytes_of(&bake_draw));
    let bake_draw_bind_group = draw_bind_group(&gpu.device, draw_bgl, &bake_draw_buf);
    let bake_instances = GrowBuffer::new(
        &gpu.device,
        "glyph-compose glyph cache bakes",
        wgpu::BufferUsages::VERTEX,
        8 * 1024,
    );
    Some(GlyphCacheGpu {
        atlas: GlyphCacheAtlas::new(dim, dim),
        format,
        _texture: texture,
        view,
        sample_bind_group,
        bake_pipeline,
        bake_draw_buf,
        bake_draw_bind_group,
        bake_instances,
    })
}

/// Quantize a glyph cell's physical pixel dimensions using round-half-to-even so the CPU atlas
/// key matches `stage_cells_cached.wgsl`'s `round(abs(inst.rect.zw * draw.aux.xy) * scale)`.
fn quantize_glyph_px(
    rect_w: f32,
    rect_h: f32,
    aux_x: f32,
    aux_y: f32,
    scale: f32,
) -> Option<(u16, u16)> {
    if !(rect_w.is_finite()
        && rect_h.is_finite()
        && aux_x.is_finite()
        && aux_y.is_finite()
        && rect_w > 0.0
        && rect_h > 0.0
        && aux_x > 0.0
        && aux_y > 0.0)
    {
        return None;
    }
    let s = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let wf = ((rect_w * aux_x).abs() * s).round_ties_even().max(1.0);
    let hf = ((rect_h * aux_y).abs() * s).round_ties_even().max(1.0);
    if !wf.is_finite() || !hf.is_finite() || wf > f32::from(u16::MAX) || hf > f32::from(u16::MAX) {
        return None;
    }
    Some((wf as u16, hf as u16))
}

/// Partition raw `CellInstance`s into cached-atlas draws (packing `(ax | ay << 16)` into `slot`)
/// and analytic-Slug / colour-emoji overflow draws (`MODE_BITMAP` colour emojis and oversized
/// monochrome outlines above the cache's tile cap).
fn partition_cached_cells(
    raw: &[CellInstance],
    cell: (f32, f32),
    scale: f32,
    font_atlas: &glyph_font::FontAtlas,
    atlas: &mut GlyphCacheAtlas,
    cached_out: &mut Vec<CellInstance>,
    overflow_out: &mut Vec<CellInstance>,
) {
    for &inst in raw {
        if inst.kind != KIND_GLYPH {
            cached_out.push(inst);
            continue;
        }
        if inst.rect[2] <= 0.0 || inst.rect[3] <= 0.0 {
            continue;
        }
        // Colour emoji bitmaps (`MODE_BITMAP`) bypass the monochrome `R8Unorm` coverage cache and
        // draw through `stage_cells.wgsl` + `SparseEmojiTexture` in full RGBA colour.
        if font_atlas.is_bitmap_slot(inst.slot) {
            overflow_out.push(inst);
            continue;
        }
        if let Some((width_px, height_px)) =
            quantize_glyph_px(inst.rect[2], inst.rect[3], cell.0, cell.1, scale)
        {
            let key = GlyphCacheKey {
                slot: inst.slot,
                width_px,
                height_px,
            };
            if let Some(entry) = atlas.get_or_insert(key) {
                let mut cached = inst;
                cached.slot = entry.pack_xy();
                cached_out.push(cached);
                continue;
            }
        }
        overflow_out.push(inst);
    }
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
    emoji: &SparseEmojiTexture,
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
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::TextureView(emoji.view()),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: wgpu::BindingResource::Sampler(emoji.sampler()),
            },
            wgpu::BindGroupEntry {
                binding: 4,
                resource: emoji.params_buffer().as_entire_binding(),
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

/// Encode `slot_range` from `atlas` into `glyphs`'s shared 4×4 banded Slug buffers and upload
/// dirty regions, rebuilding `@group(1)` if either Slug texture grew.
fn sync_banded_slots(
    gpu: &GpuContext,
    glyph_bgl: &wgpu::BindGroupLayout,
    atlas: &glyph_font::FontAtlas,
    slot_range: Range<u32>,
    glyphs: &mut GlyphTextures,
) -> u64 {
    let (texels, rebind) = sync_banded_slots_raw(gpu, atlas, slot_range, glyphs);
    if rebind {
        glyphs.bind_group = glyph_bind_group(
            &gpu.device,
            glyph_bgl,
            &glyphs.curves,
            &glyphs.glyphmap,
            &glyphs.emoji,
        );
    }
    texels
}

/// Encode `slot_range` from `atlas` into `glyphs`'s shared 4×4 banded Slug buffers and upload
/// dirty regions. Returns `(texels_uploaded, texture_recreated)`.
fn sync_banded_slots_raw(
    gpu: &GpuContext,
    atlas: &glyph_font::FontAtlas,
    slot_range: Range<u32>,
    glyphs: &mut GlyphTextures,
) -> (u64, bool) {
    let dirty = glyphs.banded.sync_slots(atlas, slot_range);
    if !dirty.is_dirty() {
        return (0, false);
    }
    let mut rebind = false;
    let mut texels = 0u64;
    if dirty.curves.is_dirty() {
        texels += sync_texture(
            gpu,
            "glyph-compose banded slug curves",
            &dirty.curves,
            glyphs.banded.curve_texture(),
            &mut glyphs.curves,
            &mut rebind,
        );
    }
    if dirty.glyphmap.is_dirty() {
        texels += sync_texture(
            gpu,
            "glyph-compose banded slug glyphmap",
            &dirty.glyphmap,
            glyphs.banded.glyphmap_texture(),
            &mut glyphs.glyphmap,
            &mut rebind,
        );
    }
    (texels, rebind)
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

/// Wait for the GPU and read `color` (four bytes a texel) back, rows tightly packed.
fn read_pixels(gpu: &GpuContext, color: &wgpu::Texture) -> Result<Vec<u8>, String> {
    let size = color.size();
    let (width, height) = (size.width, size.height);
    let unpadded = width * 4;
    let padded =
        unpadded.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let readback = gpu.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("glyph-compose readback"),
        size: u64::from(padded) * u64::from(height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = gpu
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("glyph-compose readback"),
        });
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: color,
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
    gpu.device
        .poll(wgpu::PollType::Wait {
            submission_index: Some(submission),
            timeout: Some(READBACK_WAIT),
        })
        .map_err(|e| format!("GPU wait failed: {e}"))?;
    match rx.recv_timeout(READBACK_WAIT) {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(format!("readback map failed: {e}")),
        Err(e) => return Err(format!("readback map callback never ran: {e}")),
    }
    let data = slice
        .get_mapped_range()
        .map_err(|e| format!("readback get_mapped_range failed: {e}"))?;
    let mut pixels = Vec::with_capacity((unpadded * height) as usize);
    for row in 0..height {
        let start = (row * padded) as usize;
        pixels.extend_from_slice(&data[start..start + unpadded as usize]);
    }
    drop(data);
    readback.unmap();
    Ok(pixels)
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

    #[test]
    fn quantize_glyph_px_matches_wgsl_round_ties_even() {
        // Halfway ties round to even (matching WGSL `round`), never half-away-from-zero.
        assert_eq!(quantize_glyph_px(1.0, 1.0, 14.5, 15.5, 1.0), Some((14, 16)));
        // HiDPI scale factor scales physical pixel size cleanly.
        assert_eq!(quantize_glyph_px(2.0, 1.0, 8.0, 16.0, 2.0), Some((32, 32)));
        // Sub-pixel clamps to 1x1; non-positive / non-finite returns None.
        assert_eq!(quantize_glyph_px(0.2, 0.2, 1.0, 1.0, 1.0), Some((1, 1)));
        assert_eq!(quantize_glyph_px(0.0, 1.0, 10.0, 20.0, 1.0), None);
        assert_eq!(quantize_glyph_px(1.0, f32::NAN, 10.0, 20.0, 1.0), None);
    }

    #[test]
    fn banded_slug_encoder_packs_tight_bbox_and_descending_bands() {
        // Two diagonal curves spanning [0.1..0.5] and [0.4..0.9] inside the cell.
        let q = |v: f32| (v * 65535.0).round() as u32;
        let raw_curves = vec![
            q(0.1),
            q(0.2),
            q(0.3),
            q(0.4),
            q(0.5),
            q(0.6),
            0,
            0,
            q(0.4),
            q(0.3),
            q(0.7),
            q(0.5),
            q(0.9),
            q(0.8),
            0,
            0,
        ];
        let (bbox, words) = glyph_font::encode_banded_glyph_texels(&raw_curves, 0, 2, false);
        let bx0 = (bbox & 0xFF) as f32 / 255.0;
        let by0 = ((bbox >> 8) & 0xFF) as f32 / 255.0;
        let bx1 = ((bbox >> 16) & 0xFF) as f32 / 255.0;
        let by1 = ((bbox >> 24) & 0xFF) as f32 / 255.0;
        assert!(bx0 <= 0.11 && by0 <= 0.21 && bx1 >= 0.89 && by1 >= 0.79);
        assert!(words.len() >= 8 && words.len() % 4 == 0);
        // Check each H-band is sorted by descending max_x (low 16 bits of word 3).
        for b in 0..4 {
            let hdr = words[b];
            let start = (hdr & 0xFFFF) as usize;
            let count = (hdr >> 16) as usize;
            let mut prev_max_x = u32::MAX;
            for i in 0..count {
                let t = (2 + start + i) * 4;
                let max_x = words[t + 3] & 0xFFFF;
                assert!(
                    max_x <= prev_max_x,
                    "H-band {b} not descending: {max_x} > {prev_max_x}"
                );
                prev_max_x = max_x;
            }
        }
        // Check each V-band is sorted by descending max_y (high 16 bits of word 3).
        for b in 0..4 {
            let hdr = words[4 + b];
            let start = (hdr & 0xFFFF) as usize;
            let count = (hdr >> 16) as usize;
            let mut prev_max_y = u32::MAX;
            for i in 0..count {
                let t = (2 + start + i) * 4;
                let max_y = words[t + 3] >> 16;
                assert!(
                    max_y <= prev_max_y,
                    "V-band {b} not descending: {max_y} > {prev_max_y}"
                );
                prev_max_y = max_y;
            }
        }
        // Sprite domain stays [0, 0, 255, 255].
        let (sprite_bbox, _) = glyph_font::encode_banded_glyph_texels(&raw_curves, 0, 2, true);
        assert_eq!(sprite_bbox, 0xFFFF_0000);
    }

    #[test]
    fn banded_slug_coverage_matches_unbanded_oracle() {
        type V = (f32, f32);
        fn rot90(v: V) -> V {
            (v.1, -v.0)
        }
        fn compute_coverage(lo: f32, inv_w: f32, p0: V, p1: V, p2: V) -> f32 {
            let all_above = p0.1 > 0.0 && p1.1 > 0.0 && p2.1 > 0.0;
            let all_below = p0.1 < 0.0 && p1.1 < 0.0 && p2.1 < 0.0;
            let all_left = p0.0 <= lo && p1.0 <= lo && p2.0 <= lo;
            if all_above || all_below || all_left {
                return 0.0;
            }
            let a = (p0.0 - 2.0 * p1.0 + p2.0, p0.1 - 2.0 * p1.1 + p2.1);
            let b = (p0.0 - p1.0, p0.1 - p1.1);
            let c = p0;
            let (mut t0, mut t1, mut ok) = (-1.0f32, -1.0f32, true);
            if a.1.abs() >= 1e-5 {
                let r = b.1 * b.1 - a.1 * c.1;
                if r > 0.0 {
                    let s = r.sqrt();
                    let q = b.1 + if b.1 >= 0.0 { s } else { -s };
                    if b.1 >= 0.0 {
                        t0 = c.1 / q;
                        t1 = q / a.1;
                    } else {
                        t0 = q / a.1;
                        t1 = c.1 / q;
                    }
                } else {
                    ok = false;
                }
            } else {
                let d = p0.1 - p2.1;
                if d.abs() >= 1e-6 {
                    let t = p0.1 / d;
                    if p0.1 < p2.1 {
                        t1 = t;
                    } else {
                        t0 = t;
                    }
                } else {
                    ok = false;
                }
            }
            let mut res = 0.0;
            if ok {
                if (0.0..1.0).contains(&t0) {
                    let x = (a.0 * t0 - 2.0 * b.0) * t0 + c.0;
                    res += ((x - lo) * inv_w).clamp(0.0, 1.0);
                }
                if (0.0..1.0).contains(&t1) {
                    let x = (a.0 * t1 - 2.0 * b.0) * t1 + c.0;
                    res -= ((x - lo) * inv_w).clamp(0.0, 1.0);
                }
            }
            res
        }
        fn pixel_box(at0: V, fw: V, sprite: bool) -> (V, V, V, V, V) {
            let mut at = at0;
            let mut lo = (at.0 - 0.5 * fw.0, at.1 - 0.5 * fw.1);
            let mut hi = (at.0 + 0.5 * fw.0, at.1 + 0.5 * fw.1);
            if sprite {
                lo = (lo.0.max(0.0), lo.1.max(0.0));
                hi = (hi.0.min(1.0), hi.1.min(1.0));
                at = (at.0.clamp(1e-4, 1.0 - 1e-4), at.1.clamp(1e-4, 1.0 - 1e-4));
            }
            let inv_w = (1.0 / (hi.0 - lo.0).max(1e-6), 1.0 / (hi.1 - lo.1).max(1e-6));
            (at, (lo.0 - at.0, lo.1 - at.1), inv_w, lo, hi)
        }
        fn eval_unbanded(raw: &[u32], start: u32, count: u32, at0: V, fw: V, sprite: bool) -> f32 {
            let (at, lo, inv_w, _, _) = pixel_box(at0, fw, sprite);
            let mut cov = 0.0;
            for i in 0..count.min(512) {
                let b = ((start + i) * 8) as usize;
                let g = |k: usize| raw[b + k] as f32 / 65535.0;
                let p0 = (g(0) - at.0, g(1) - at.1);
                let p1 = (g(2) - at.0, g(3) - at.1);
                let p2 = (g(4) - at.0, g(5) - at.1);
                cov += compute_coverage(lo.0, inv_w.0, p0, p1, p2);
                cov += compute_coverage(lo.1, inv_w.1, rot90(p0), rot90(p1), rot90(p2));
            }
            (cov.abs() * 0.5).clamp(0.0, 1.0)
        }
        fn eval_banded(words: &[u32], bbox: u32, at0: V, fw: V, sprite: bool) -> f32 {
            let (at, lo, inv_w, lo_abs, hi) = pixel_box(at0, fw, sprite);
            let bb = if sprite { 0xFFFF_0000 } else { bbox };
            let bx0 = (bb & 0xFF) as f32 / 255.0;
            let by0 = ((bb >> 8) & 0xFF) as f32 / 255.0;
            let bx1 = ((bb >> 16) & 0xFF) as f32 / 255.0;
            let by1 = ((bb >> 24) & 0xFF) as f32 / 255.0;
            let mut cov = 0.0;
            if hi.0 >= bx0 && lo_abs.0 <= bx1 && hi.1 >= by0 && lo_abs.1 <= by1 {
                let tex = |i: usize| {
                    [
                        words[i * 4],
                        words[i * 4 + 1],
                        words[i * 4 + 2],
                        words[i * 4 + 3],
                    ]
                };
                let (hh, vh) = (tex(0), tex(1));
                let pt = |w: u32| {
                    (
                        (w & 0xFFFF) as f32 / 65535.0 - at.0,
                        (w >> 16) as f32 / 65535.0 - at.1,
                    )
                };
                let bh = (by1 - by0).max(1.0 / 255.0);
                let hb = ((at.1 - by0) / bh * 4.0).floor().clamp(0.0, 3.0) as usize;
                let (hs, hn) = ((hh[hb] & 0xFFFF) as usize, (hh[hb] >> 16).min(512) as usize);
                for i in 0..hn {
                    let t = tex(2 + hs + i);
                    if ((t[3] & 0xFFFF) as f32 / 65535.0) <= lo_abs.0 {
                        break;
                    }
                    cov += compute_coverage(lo.0, inv_w.0, pt(t[0]), pt(t[1]), pt(t[2]));
                }
                let bw = (bx1 - bx0).max(1.0 / 255.0);
                let vb = ((at.0 - bx0) / bw * 4.0).floor().clamp(0.0, 3.0) as usize;
                let (vs, vn) = ((vh[vb] & 0xFFFF) as usize, (vh[vb] >> 16).min(512) as usize);
                for i in 0..vn {
                    let t = tex(2 + vs + i);
                    if ((t[3] >> 16) as f32 / 65535.0) <= lo_abs.1 {
                        break;
                    }
                    cov += compute_coverage(
                        lo.1,
                        inv_w.1,
                        rot90(pt(t[0])),
                        rot90(pt(t[1])),
                        rot90(pt(t[2])),
                    );
                }
            }
            (cov.abs() * 0.5).clamp(0.0, 1.0)
        }

        let mut font = crate::fonts::load_stage_font(None).expect("bundled stage font loads");
        let fam = font.family;
        let sample_chars = [
            'A', 'g', 'W', 'M', '@', '#', '_', '0', '8', 'é', 'Ω', '─', '┼', '█', '⣿', '✓',
        ];
        let mut slots = Vec::new();
        for face in [glyph_font::Face::Regular, glyph_font::Face::Bold] {
            for &ch in &sample_chars {
                slots.push((ch, font.atlas.glyph(fam, face, ch)));
            }
        }
        let raw = font.atlas.curve_texture().data.to_vec();
        let footprints: [V; 3] = [(0.25, 0.125), (0.06, 0.03), (0.01, 0.005)];
        let grid = 23usize;
        let mut tested_glyphs = 0usize;
        let mut worst_diff = 0.0f32;
        for &(ch, slot) in &slots {
            let [start, count, mode, _arg] = font.atlas.map_entry(slot);
            if !((mode == 0 || mode == 3) && count > 0) {
                continue;
            }
            tested_glyphs += 1;
            let sprite = mode == 3;
            let (bbox, words) = glyph_font::encode_banded_glyph_texels(&raw, start, count, sprite);
            let bx0 = (bbox & 0xFF) as f32 / 255.0;
            let by0 = ((bbox >> 8) & 0xFF) as f32 / 255.0;
            let bx1 = ((bbox >> 16) & 0xFF) as f32 / 255.0;
            let by1 = ((bbox >> 24) & 0xFF) as f32 / 255.0;
            for &fw in &footprints {
                let pad_x = 0.06f32.max(fw.0);
                let pad_y = 0.06f32.max(fw.1);
                let (u0, u1) = ((bx0 - pad_x).clamp(0.0, 1.0), (bx1 + pad_x).clamp(0.0, 1.0));
                let (v0, v1) = ((by0 - pad_y).clamp(0.0, 1.0), (by1 + pad_y).clamp(0.0, 1.0));
                for iy in 0..grid {
                    for ix in 0..grid {
                        let at = (
                            (ix as f32 + 0.37) / grid as f32,
                            (iy as f32 + 0.61) / grid as f32,
                        );
                        let old = eval_unbanded(&raw, start, count, at, fw, sprite);
                        let banded = eval_banded(&words, bbox, at, fw, sprite);
                        let diff = (old - banded).abs();
                        worst_diff = worst_diff.max(diff);
                        assert!(
                            diff < 1e-4,
                            "glyph {ch:?} (sprite={sprite}) fw={fw:?} at={at:?}: old={old} banded={banded} diff={diff}"
                        );
                        if !sprite && (at.0 < u0 || at.0 > u1 || at.1 < v0 || at.1 > v1) {
                            assert!(
                                old < 1.0 / 255.0,
                                "cropped ink on {ch:?} fw={fw:?} at={at:?}: cov={old}"
                            );
                        }
                    }
                }
            }
            // Also probe directly beside every H/V band boundary and bbox edge at a fine
            // footprint so tight band EPS or rounded-up bbox bounds cannot hide between grid taps.
            let fine_fw: V = (0.002, 0.002);
            let bw = (bx1 - bx0).max(1.0 / 255.0);
            let bh = (by1 - by0).max(1.0 / 255.0);
            let deltas = [-2e-3f32, -1e-3, -1e-5, 1e-5, 1e-3, 2e-3];
            let sweep = 23usize;
            for k in 0..=4usize {
                let y_edge = by0 + (k as f32) * 0.25 * bh;
                let x_edge = bx0 + (k as f32) * 0.25 * bw;
                for &d in &deltas {
                    let y = (y_edge + d).clamp(1e-5, 1.0 - 1e-5);
                    let x = (x_edge + d).clamp(1e-5, 1.0 - 1e-5);
                    for s in 0..sweep {
                        let t = (s as f32 + 0.31) / sweep as f32;
                        for at in [(bx0 + t * bw, y), (x, by0 + t * bh)] {
                            let at = (at.0.clamp(1e-5, 1.0 - 1e-5), at.1.clamp(1e-5, 1.0 - 1e-5));
                            let old = eval_unbanded(&raw, start, count, at, fine_fw, sprite);
                            let banded = eval_banded(&words, bbox, at, fine_fw, sprite);
                            let diff = (old - banded).abs();
                            worst_diff = worst_diff.max(diff);
                            assert!(
                                diff < 1e-4,
                                "boundary probe {ch:?} (sprite={sprite}) k={k} d={d} at={at:?}: old={old} banded={banded} diff={diff}"
                            );
                        }
                    }
                }
            }
        }
        assert!(
            tested_glyphs >= 20,
            "expected >=20 glyphs, got {tested_glyphs}"
        );
        assert!(worst_diff < 1e-4, "worst_diff={worst_diff}");
    }
}
