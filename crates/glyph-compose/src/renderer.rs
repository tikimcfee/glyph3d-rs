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
use glyph_font::{TextureBacking, TextureDirty, TEXTURE_WIDTH, U32S_PER_TEXEL};
use glyph_gpu::gpu::GpuContext;
use glyph_port::{DebugOverlayFlags, StageShaderKind};
use glyph_ui::ThemeTokens;
use glyph_wm::{CameraProjection, WindowId};
use serde::{Deserialize, Serialize};

use crate::batch::{
    clamp_src_rect, floor_grid, floor_model, hud_view_proj, push_ui_rects, slab_model,
    src_rect_coverage, z, CellInstance, DrawUniform, ShapeInstance, StageFont, DRAW_UNIFORM_SIZE,
    FLAG_DEBUG_OVERDRAW, FLAG_FORCE_OPAQUE, FLAG_PREMULTIPLIED, FLAG_TEXTURE_SRGB_VALUES,
};
use crate::fonts::load_stage_font;
use crate::frame::{ComposeFrame, SurfaceOverlay, WindowContent, WindowDraw};
use crate::gpu_import;
use crate::shaders::{STAGE_CELLS_WGSL, STAGE_QUAD_WGSL, STAGE_SHAPES_WGSL};

mod debug;
mod pipelines;
mod reload;

use pipelines::{
    PipeKey, PipeMode, PipelineFactory, Pipelines, NORMAL_SET, OVERDRAW_SET, OVERLAY_KEY,
};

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
    /// Terminal instances drawn.
    pub terminal_instances: u32,
    /// Slug atlas texels uploaded (curves + glyph map).
    pub glyph_texels_uploaded: u64,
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

/// The atlas's two 4×4 banded Slug textures on the GPU and their bind group.
struct GlyphTextures {
    curves: wgpu::Texture,
    glyphmap: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    curve_data: Vec<u32>,
    curve_rows: u32,
    curve_texels: u32,
    curve_gen: u64,
    map_data: Vec<u32>,
    map_rows: u32,
    map_gen: u64,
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
    Terminal {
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
    quad_module: wgpu::ShaderModule,
    pipelines: HashMap<wgpu::TextureFormat, Pipelines>,
    /// Persistent Vulkan pipeline cache (`None` without `PIPELINE_CACHE`, e.g. on Metal).
    pipeline_cache: Option<wgpu::PipelineCache>,
    pipeline_cache_path: Option<PathBuf>,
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
            let curve_rows = 4u32;
            let map_rows = 2u32;
            let curve_data = vec![0u32; (TEXTURE_WIDTH * curve_rows * U32S_PER_TEXEL) as usize];
            let map_data = vec![0u32; (TEXTURE_WIDTH * map_rows * U32S_PER_TEXEL) as usize];
            let curves = create_uint_texture(
                gpu,
                "glyph-compose banded slug curves",
                Some(TextureBacking {
                    data: &curve_data,
                    width: TEXTURE_WIDTH,
                    height: curve_rows,
                    generation: 0,
                }),
            );
            let glyphmap = create_uint_texture(
                gpu,
                "glyph-compose banded slug glyphmap",
                Some(TextureBacking {
                    data: &map_data,
                    width: TEXTURE_WIDTH,
                    height: map_rows,
                    generation: 0,
                }),
            );
            let bind_group = glyph_bind_group(device, &glyph_bgl, &curves, &glyphmap);
            let mut g = GlyphTextures {
                curves,
                glyphmap,
                bind_group,
                curve_data,
                curve_rows,
                curve_texels: 0,
                curve_gen: 0,
                map_data,
                map_rows,
                map_gen: 0,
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

        let mut me = Self {
            target_format,
            textures: HashMap::new(),
            owned_textures: HashMap::new(),
            theme: ThemeTokens::default(),
            floor_grid: true,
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
            quad_module,
            pipelines: HashMap::new(),
            pipeline_cache,
            pipeline_cache_path,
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
        let factory = self.pipeline_factory(device);
        let mut rebuilt: Vec<(wgpu::TextureFormat, PipeKey, wgpu::RenderPipeline)> = Vec::new();
        for (format, pipes) in &self.pipelines {
            for key in pipes.0.keys().filter(|k| k.kind == kind) {
                rebuilt.push((*format, *key, factory.build(*key, &module, *format)));
            }
        }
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

    fn module(&self, kind: StageShaderKind) -> &wgpu::ShaderModule {
        match kind {
            StageShaderKind::Shapes => &self.shapes_module,
            StageShaderKind::Quad => &self.quad_module,
            StageShaderKind::Cells => &self.cells_module,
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
        self.render_inner(gpu, target, frame, false);
    }

    /// Core render implementation. When `preserve_state` is `true` (used by live offscreen
    /// `CaptureOutput`), onscreen `stats`, `last_dump`, `render_index`, and `gpu.profiler` state
    /// are preserved so captures do not skew live diagnostics or close profiler frames.
    fn render_inner(
        &mut self,
        gpu: &GpuContext,
        target: StageTarget<'_>,
        frame: &ComposeFrame<'_>,
        preserve_state: bool,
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
        let target_srgb = target.color_format.is_srgb();
        let scale = if target.scale_factor > 0.0 {
            target.scale_factor
        } else {
            1.0
        };
        let viewport = (target.width as f32 / scale, target.height as f32 / scale);
        let view_proj = frame.camera.view_proj(viewport);

        let mut plan = self.plan(gpu, frame, viewport, target_srgb);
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
        for (label, load, cmds) in [
            ("stage_world", wgpu::LoadOp::Clear(clear), &plan.world),
            ("stage_hud", wgpu::LoadOp::Load, &plan.hud),
        ] {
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
        self.try_render_to_rgba_inner(gpu, width, height, 1.0, frame, false)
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
        self.try_render_to_rgba_inner(gpu, width, height, scale_factor, frame, true)
    }

    fn try_render_to_rgba_inner(
        &mut self,
        gpu: &GpuContext,
        width: u32,
        height: u32,
        scale_factor: f32,
        frame: &ComposeFrame<'_>,
        preserve_state: bool,
    ) -> Result<Vec<u8>, String> {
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
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let color_view = color.create_view(&Default::default());
        let depth_view = glyph_gpu::create_depth(device, STAGE_DEPTH_FORMAT, width, height);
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
        device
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

    /// Encode and upload whatever glyphs the atlas added since the last sync into the
    /// 4×4 banded Slug textures (regrowing textures when needed).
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
            return;
        };
        if range.is_empty() {
            return;
        }
        let texels = sync_banded_slots(gpu, &self.glyph_bgl, &font.atlas, range, &mut self.glyphs);
        self.glyphs.synced_slots = n_slots;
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
        timestamp_writes: Option<wgpu::RenderPassTimestampWrites<'_>>,
    ) {
        let pipes = &self.pipelines[&target.color_format];
        let (mode, popup_mode) = if self.debug_overlay.overdraw {
            (PipeMode::Overdraw, PipeMode::Overdraw)
        } else {
            (PipeMode::Normal, PipeMode::NoDepthWrite)
        };
        let shapes_pipe = pipes.get(StageShaderKind::Shapes, mode);
        let cells_pipe = pipes.get(StageShaderKind::Cells, mode);
        let quad_pipe = pipes.get(StageShaderKind::Quad, mode);
        let popup_pipe = pipes.get(StageShaderKind::Quad, popup_mode);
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
                    store: wgpu::StoreOp::Store,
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

/// Encode one glyph's un-banded curves (`raw_curves`, 8 `u32` words per curve) into
/// a packed `u8` bounding box `[bx0, by0, bx1, by1]` and flat `Rgba32Uint` texel words
/// (`2` header texels + `4` H-bands + `4` V-bands, 1 texel / 16 B per curve entry).
fn encode_banded_glyph_texels(
    raw_curves: &[u32],
    curve_start: u32,
    curve_count: u32,
    full_cell_domain: bool,
) -> (u32, Vec<u32>) {
    #[derive(Clone, Copy)]
    struct C {
        p0x: u32,
        p0y: u32,
        p1x: u32,
        p1y: u32,
        p2x: u32,
        p2y: u32,
        min_x: u32,
        max_x: u32,
        min_y: u32,
        max_y: u32,
    }
    let n = curve_count.min(512) as usize;
    let mut curves = Vec::with_capacity(n);
    let mut gx0 = 65535u32;
    let mut gy0 = 65535u32;
    let mut gx1 = 0u32;
    let mut gy1 = 0u32;
    for i in 0..n {
        let base = ((curve_start as usize) + i) * 8;
        if base + 6 > raw_curves.len() {
            break;
        }
        let p0x = raw_curves[base] & 0xFFFF;
        let p0y = raw_curves[base + 1] & 0xFFFF;
        let p1x = raw_curves[base + 2] & 0xFFFF;
        let p1y = raw_curves[base + 3] & 0xFFFF;
        let p2x = raw_curves[base + 4] & 0xFFFF;
        let p2y = raw_curves[base + 5] & 0xFFFF;
        let min_x = p0x.min(p1x).min(p2x);
        let max_x = p0x.max(p1x).max(p2x);
        let min_y = p0y.min(p1y).min(p2y);
        let max_y = p0y.max(p1y).max(p2y);
        gx0 = gx0.min(min_x);
        gy0 = gy0.min(min_y);
        gx1 = gx1.max(max_x);
        gy1 = gy1.max(max_y);
        curves.push(C {
            p0x,
            p0y,
            p1x,
            p1y,
            p2x,
            p2y,
            min_x,
            max_x,
            min_y,
            max_y,
        });
    }
    let (bx0_u8, by0_u8, bx1_u8, by1_u8) = if full_cell_domain || curves.is_empty() {
        (0u32, 0u32, 255u32, 255u32)
    } else {
        let x0 = (gx0 / 257).min(255);
        let y0 = (gy0 / 257).min(255);
        let x1 = gx1.div_ceil(257).min(255).max(x0);
        let y1 = gy1.div_ceil(257).min(255).max(y0);
        (x0, y0, x1, y1)
    };
    let bbox_u32 = bx0_u8 | (by0_u8 << 8) | (bx1_u8 << 16) | (by1_u8 << 24);

    let bx0 = bx0_u8 as f32 / 255.0;
    let by0 = by0_u8 as f32 / 255.0;
    let bx1 = bx1_u8 as f32 / 255.0;
    let by1 = by1_u8 as f32 / 255.0;
    let bw = (bx1 - bx0).max(1.0 / 255.0);
    let bh = (by1 - by0).max(1.0 / 255.0);
    const EPS: f32 = 2e-4;

    let mut h_bands: [Vec<C>; 4] = Default::default();
    let mut v_bands: [Vec<C>; 4] = Default::default();

    for &c in &curves {
        if !(c.p0y == c.p1y && c.p1y == c.p2y) {
            let cy0 = c.min_y as f32 / 65535.0;
            let cy1 = c.max_y as f32 / 65535.0;
            for (b, band) in h_bands.iter_mut().enumerate() {
                let lo = if b == 0 {
                    f32::NEG_INFINITY
                } else {
                    by0 + (b as f32) * 0.25 * bh - EPS
                };
                let hi = if b == 3 {
                    f32::INFINITY
                } else {
                    by0 + ((b + 1) as f32) * 0.25 * bh + EPS
                };
                if cy1 >= lo && cy0 <= hi {
                    band.push(c);
                }
            }
        }
        if !(c.p0x == c.p1x && c.p1x == c.p2x) {
            let cx0 = c.min_x as f32 / 65535.0;
            let cx1 = c.max_x as f32 / 65535.0;
            for (b, band) in v_bands.iter_mut().enumerate() {
                let lo = if b == 0 {
                    f32::NEG_INFINITY
                } else {
                    bx0 + (b as f32) * 0.25 * bw - EPS
                };
                let hi = if b == 3 {
                    f32::INFINITY
                } else {
                    bx0 + ((b + 1) as f32) * 0.25 * bw + EPS
                };
                if cx1 >= lo && cx0 <= hi {
                    band.push(c);
                }
            }
        }
    }

    for band in &mut h_bands {
        band.sort_unstable_by_key(|a| std::cmp::Reverse(a.max_x));
    }
    for band in &mut v_bands {
        band.sort_unstable_by_key(|a| std::cmp::Reverse(a.max_y));
    }

    let total_entries: usize = h_bands.iter().chain(&v_bands).map(Vec::len).sum();
    let mut out = Vec::with_capacity((2 + total_entries) * 4);
    let mut h_hdr = [0u32; 4];
    let mut v_hdr = [0u32; 4];
    let mut cursor = 0u32;
    for (i, band) in h_bands.iter().enumerate() {
        let cnt = band.len() as u32;
        h_hdr[i] = (cursor & 0xFFFF) | ((cnt & 0xFFFF) << 16);
        cursor += cnt;
    }
    for (i, band) in v_bands.iter().enumerate() {
        let cnt = band.len() as u32;
        v_hdr[i] = (cursor & 0xFFFF) | ((cnt & 0xFFFF) << 16);
        cursor += cnt;
    }
    out.extend_from_slice(&h_hdr);
    out.extend_from_slice(&v_hdr);
    for band in h_bands.iter().chain(&v_bands) {
        for c in band {
            out.push(c.p0x | (c.p0y << 16));
            out.push(c.p1x | (c.p1y << 16));
            out.push(c.p2x | (c.p2y << 16));
            out.push(c.max_x | (c.max_y << 16));
        }
    }
    (bbox_u32, out)
}

/// Encode `slot_range` from `atlas` into `glyphs`'s 4×4 banded Slug buffers and upload dirty regions.
fn sync_banded_slots(
    gpu: &GpuContext,
    glyph_bgl: &wgpu::BindGroupLayout,
    atlas: &glyph_font::FontAtlas,
    slot_range: Range<u32>,
    glyphs: &mut GlyphTextures,
) -> u64 {
    if slot_range.is_empty() {
        return 0;
    }
    let raw_curves = atlas.curve_texture().data;
    let curve_lo = glyphs.curve_texels;
    let mut curve_grew = false;
    let mut map_grew = false;

    let need_map_texels = slot_range.end as usize;
    let cur_map_cap = (TEXTURE_WIDTH as usize) * (glyphs.map_rows as usize);
    if need_map_texels > cur_map_cap {
        let mut next_rows = glyphs.map_rows.max(1);
        while (TEXTURE_WIDTH as usize) * (next_rows as usize) < need_map_texels {
            next_rows *= 2;
        }
        glyphs.map_rows = next_rows;
        glyphs.map_data.resize(
            (TEXTURE_WIDTH as usize) * (next_rows as usize) * (U32S_PER_TEXEL as usize),
            0,
        );
        glyphs.map_gen += 1;
        map_grew = true;
    }

    for slot in slot_range.clone() {
        let entry = atlas.map_entry(slot);
        let [curve_start, curve_count, mode, arg] = entry;
        let mapped = if (mode == 0 || mode == 3) && curve_count > 0 {
            let (bbox_u32, texels) =
                encode_banded_glyph_texels(raw_curves, curve_start, curve_count, mode == 3);
            let n_texels = (texels.len() / 4) as u32;
            let base_texel = glyphs.curve_texels;
            let end_texel = base_texel + n_texels;
            let cur_curve_cap = TEXTURE_WIDTH * glyphs.curve_rows;
            if end_texel > cur_curve_cap {
                let mut next_rows = glyphs.curve_rows.max(1);
                while TEXTURE_WIDTH * next_rows < end_texel {
                    next_rows *= 2;
                }
                glyphs.curve_rows = next_rows;
                glyphs.curve_data.resize(
                    (TEXTURE_WIDTH as usize) * (next_rows as usize) * (U32S_PER_TEXEL as usize),
                    0,
                );
                glyphs.curve_gen += 1;
                curve_grew = true;
            }
            let dst_word = (base_texel as usize) * 4;
            glyphs.curve_data[dst_word..dst_word + texels.len()].copy_from_slice(&texels);
            glyphs.curve_texels = end_texel;
            [
                base_texel,
                curve_count,
                mode,
                if mode == 0 { bbox_u32 } else { arg },
            ]
        } else {
            entry
        };
        let dst = (slot as usize) * 4;
        glyphs.map_data[dst..dst + 4].copy_from_slice(&mapped);
    }

    let mut rebind = false;
    let mut texels = 0u64;
    let curve_hi = glyphs.curve_texels;
    if curve_grew || curve_hi > curve_lo {
        let dirty = TextureDirty {
            texel_range: (curve_hi > curve_lo).then_some(curve_lo..curve_hi),
            generation: glyphs.curve_gen,
            grew: curve_grew,
        };
        let backing = TextureBacking {
            data: &glyphs.curve_data,
            width: TEXTURE_WIDTH,
            height: glyphs.curve_rows,
            generation: glyphs.curve_gen,
        };
        texels += sync_texture(
            gpu,
            "glyph-compose banded slug curves",
            &dirty,
            backing,
            &mut glyphs.curves,
            &mut rebind,
        );
    }

    let map_dirty = TextureDirty {
        texel_range: Some(slot_range),
        generation: glyphs.map_gen,
        grew: map_grew,
    };
    let map_backing = TextureBacking {
        data: &glyphs.map_data,
        width: TEXTURE_WIDTH,
        height: glyphs.map_rows,
        generation: glyphs.map_gen,
    };
    texels += sync_texture(
        gpu,
        "glyph-compose banded slug glyphmap",
        &map_dirty,
        map_backing,
        &mut glyphs.glyphmap,
        &mut rebind,
    );

    if rebind {
        glyphs.bind_group =
            glyph_bind_group(&gpu.device, glyph_bgl, &glyphs.curves, &glyphs.glyphmap);
    }
    texels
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
        let (bbox, words) = encode_banded_glyph_texels(&raw_curves, 0, 2, false);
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
        let (sprite_bbox, _) = encode_banded_glyph_texels(&raw_curves, 0, 2, true);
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
            let (bbox, words) = encode_banded_glyph_texels(&raw, start, count, sprite);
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
